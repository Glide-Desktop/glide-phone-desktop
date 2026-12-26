//! Glide only: new screenshots taken on this computer go to the phones (off until the user
//! turns it on), the counterpart of the phone's screenshot sync. Glide saves them into the
//! Pictures folder as `glide-screenshot-*.png`; other tools use `Pictures/Screenshots`.

use std::collections::HashSet;
use std::ffi::{CString, OsStr};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::io::unix::AsyncFd;

use crate::discovery::network::{read_ready, when_ready};

const RETRY: Duration = Duration::from_secs(30);
const NEW_FOLDER_SETTLES: Duration = Duration::from_secs(1);
const WRITTEN: u32 = libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO;
const REMOVED: u32 = libc::IN_DELETE | libc::IN_MOVED_FROM;
const EVENT_HEADER: usize = 16;

/// The Pictures folder: `XDG_PICTURES_DIR`, `user-dirs.dirs`, else `~/Pictures` (as Glide does).
#[must_use]
pub fn pictures_dir() -> Option<PathBuf> {
    user_dir("XDG_PICTURES_DIR", "Pictures")
}

pub(crate) fn user_dir(key: &str, fallback: &str) -> Option<PathBuf> {
    let home = glide_config::home()?;
    if let Some(dir) = std::env::var_os(key) {
        return Some(PathBuf::from(dir));
    }
    let config = std::env::var_os("XDG_CONFIG_HOME").map_or_else(|| home.join(".config"), PathBuf::from);
    let user_dirs = std::fs::read_to_string(config.join("user-dirs.dirs")).unwrap_or_default();
    Some(dir_from(&user_dirs, key, &home).unwrap_or_else(|| home.join(fallback)))
}

fn dir_from(user_dirs: &str, key: &str, home: &Path) -> Option<PathBuf> {
    let value = user_dirs
        .lines()
        .find_map(|line| line.trim().strip_prefix(key)?.strip_prefix('='))?
        .trim()
        .trim_matches('"')
        .to_string();
    if let Some(rest) = value.strip_prefix("$HOME") {
        Some(home.join(rest.trim_start_matches('/')))
    } else {
        value.starts_with('/').then(|| PathBuf::from(value))
    }
}

/// Whether `path` (found in `dir`) is a screenshot.
#[must_use]
pub fn is_screenshot(path: &Path, in_screenshots_folder: bool) -> bool {
    let name = path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    let image = [".png", ".jpg", ".jpeg", ".webp"].iter().any(|ext| name.ends_with(ext));
    image && (in_screenshots_folder || name.starts_with("glide-screenshot-") || name.starts_with("screenshot"))
}

fn screenshots_in(dir: &Path, in_screenshots_folder: bool) -> HashSet<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else { return HashSet::new() };
    entries.flatten().map(|entry| entry.path()).filter(|path| is_screenshot(path, in_screenshots_folder)).collect()
}

fn is_written(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() > 0)
}

fn inotify() -> std::io::Result<AsyncFd<OwnedFd>> {
    // SAFETY: `inotify_init1` takes no pointers; a negative return is checked below.
    let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if raw < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `raw` is a freshly created descriptor nobody else owns.
    when_ready(unsafe { OwnedFd::from_raw_fd(raw) })
}

fn follow_folder(events: &AsyncFd<OwnedFd>, dir: &Path) -> std::io::Result<i32> {
    let path = CString::new(dir.as_os_str().as_bytes())?;
    let mask = WRITTEN | REMOVED | libc::IN_CREATE | libc::IN_ONLYDIR;
    // SAFETY: the descriptor is a live inotify one and `path` is NUL-terminated.
    let folder = unsafe { libc::inotify_add_watch(events.as_raw_fd(), path.as_ptr(), mask) };
    if folder < 0 { Err(std::io::Error::last_os_error()) } else { Ok(folder) }
}

fn parse_events(mut buffer: &[u8]) -> Vec<(i32, u32, &OsStr)> {
    let mut events = Vec::new();
    while let Some((header, rest)) = buffer.split_at_checked(EVENT_HEADER) {
        let field = |at: usize| [header[at], header[at + 1], header[at + 2], header[at + 3]];
        let Some((name, next)) = rest.split_at_checked(u32::from_ne_bytes(field(12)) as usize) else { break };
        let name = name.split(|byte| *byte == 0).next().unwrap_or_default();
        events.push((i32::from_ne_bytes(field(0)), u32::from_ne_bytes(field(4)), OsStr::from_bytes(name)));
        buffer = next;
    }
    events
}

async fn follow(pictures: &Path, new_screenshot: &impl Fn(PathBuf)) -> std::io::Result<()> {
    let screenshots = pictures.join("Screenshots");
    let events = inotify()?;
    let main = follow_folder(&events, pictures)?;
    let mut inner = follow_folder(&events, &screenshots).ok();
    let mut known = screenshots_in(pictures, false);
    known.extend(screenshots_in(&screenshots, true));
    let mut buffer = [0; 4096];
    loop {
        let read = read_ready(&events, &mut buffer).await?;
        for (folder, what, name) in parse_events(&buffer[..read]) {
            let in_screenshots_folder = inner == Some(folder);
            if what & libc::IN_IGNORED != 0 {
                if in_screenshots_folder {
                    inner = None;
                } else if folder == main {
                    return Err(std::io::ErrorKind::NotFound.into());
                }
                continue;
            }
            if !in_screenshots_folder && folder != main {
                continue;
            }
            let path = if in_screenshots_folder { screenshots.join(name) } else { pictures.join(name) };
            if inner.is_none() && path == screenshots {
                inner = follow_folder(&events, &screenshots).ok();
                tokio::time::sleep(NEW_FOLDER_SETTLES).await;
                for path in screenshots_in(&screenshots, true) {
                    if is_written(&path) && known.insert(path.clone()) {
                        new_screenshot(path);
                    }
                }
            } else if what & REMOVED != 0 {
                known.remove(&path);
            } else if what & WRITTEN != 0
                && is_screenshot(&path, in_screenshots_folder)
                && is_written(&path)
                && known.insert(path.clone())
            {
                new_screenshot(path);
            }
        }
    }
}

/// Calls `new_screenshot` for every screenshot that appears in `pictures` (or its Screenshots
/// folder), once it is written.
pub async fn watch(pictures: PathBuf, new_screenshot: impl Fn(PathBuf)) {
    loop {
        if let Err(err) = follow(&pictures, &new_screenshot).await {
            tracing::debug!(%err, folder = %pictures.display(), "cannot follow new screenshots; trying again");
        }
        tokio::time::sleep(RETRY).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screenshots_are_told_apart_from_other_pictures() {
        assert!(is_screenshot(Path::new("/p/glide-screenshot-1700.png"), false));
        assert!(is_screenshot(Path::new("/p/Screenshot From 2026-11-18.png"), false));
        assert!(!is_screenshot(Path::new("/p/wallpaper.png"), false));
        assert!(is_screenshot(Path::new("/p/Screenshots/anything.jpg"), true));
        assert!(!is_screenshot(Path::new("/p/Screenshots/notes.txt"), true));
    }

    #[test]
    fn a_folder_with_another_name_is_found_in_user_dirs() {
        let text = "# comment\nXDG_DOWNLOAD_DIR=\"$HOME/Завантаження\"\nXDG_PICTURES_DIR=\"/data/photos\"\n";
        let dir = |key| dir_from(text, key, Path::new("/home/me"));
        assert_eq!(dir("XDG_DOWNLOAD_DIR"), Some("/home/me/Завантаження".into()));
        assert_eq!(dir("XDG_PICTURES_DIR"), Some("/data/photos".into()));
        assert_eq!(dir("XDG_MUSIC_DIR"), None);
    }

    #[tokio::test]
    async fn only_new_finished_screenshots_are_reported() {
        let dir = std::env::temp_dir().join(format!("glide-shots-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("glide-screenshot-1.png"), b"old").unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let watcher = tokio::spawn(watch(dir.clone(), move |p: PathBuf| {
            let _ = tx.send(p.file_name().unwrap().to_owned());
        }));
        tokio::time::sleep(Duration::from_millis(80)).await;
        let mut next = async || tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.expect("reported");
        std::fs::write(dir.join("glide-screenshot-1.png"), b"old, edited").unwrap();
        std::fs::write(dir.join("wallpaper.png"), b"not a screenshot").unwrap();
        let mut slow = std::fs::File::create(dir.join("glide-screenshot-2.png")).unwrap();
        std::io::Write::write_all(&mut slow, b"half").unwrap();
        std::fs::write(dir.join("part.tmp"), b"whole").unwrap();
        std::fs::rename(dir.join("part.tmp"), dir.join("glide-screenshot-3.png")).unwrap();
        assert_eq!(next().await.unwrap(), "glide-screenshot-3.png", "the second one is still being written");
        drop(slow);
        assert_eq!(next().await.unwrap(), "glide-screenshot-2.png");
        std::fs::create_dir(dir.join("Screenshots")).unwrap();
        std::fs::write(dir.join("Screenshots/any.png"), b"in the folder made later").unwrap();
        assert_eq!(next().await.unwrap(), "any.png");
        std::fs::remove_file(dir.join("glide-screenshot-2.png")).unwrap();
        std::fs::write(dir.join("glide-screenshot-2.png"), b"a new one with the old name").unwrap();
        assert_eq!(next().await.unwrap(), "glide-screenshot-2.png");
        watcher.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
