//! "Start at login": the daemon's autostart entry in `~/.config/autostart`. A package may also
//! install it system-wide (`/etc/xdg/autostart`); a user entry with `Hidden=true` then turns it off.

use std::path::PathBuf;

const ENTRY: &str = include_str!("../../../data/glide-phone-autostart.desktop");
const NAME: &str = "glide-phone.desktop";

fn user_entry() -> Option<PathBuf> {
    Some(glide_config::config_home()?.join("autostart").join(NAME))
}

fn system_entry() -> bool {
    glide_config::system_config_dirs().iter().any(|dir| dir.join("autostart").join(NAME).is_file())
}

/// Whether the daemon starts at login: the user's own entry decides, else a system-wide one.
#[must_use]
pub fn enabled_in(user: Option<&str>, system: bool) -> bool {
    user.map_or(system, |text| {
        !text.lines().any(|line| matches!(line.trim(), "Hidden=true" | "X-GNOME-Autostart-enabled=false"))
    })
}

/// The user entry that gives `on`: `None` means no user entry at all.
#[must_use]
pub fn user_entry_for(on: bool, system: bool) -> Option<String> {
    match (on, system) {
        (true, true) | (false, false) => None,
        (true, false) => Some(ENTRY.to_string()),
        (false, true) => Some(format!("{}\nHidden=true\n", ENTRY.trim_end())),
    }
}

#[must_use]
pub fn enabled() -> bool {
    let user = user_entry().and_then(|path| std::fs::read_to_string(path).ok());
    enabled_in(user.as_deref(), system_entry())
}

/// Turns starting at login on or off for this user.
pub fn set(on: bool) -> std::io::Result<()> {
    let path = user_entry().ok_or_else(|| std::io::Error::other("no config folder"))?;
    match user_entry_for(on, system_entry()) {
        Some(text) => {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            glide_config::write_atomic(&path, text.as_bytes(), 0o644)
        }
        None => match std::fs::remove_file(&path) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err),
            _ => Ok(()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_user_entry_written_gives_the_state_asked_for() {
        for system in [false, true] {
            for on in [false, true] {
                assert_eq!(enabled_in(user_entry_for(on, system).as_deref(), system), on, "on={on} system={system}");
            }
        }
        assert!(!enabled_in(Some("[Desktop Entry]\nX-GNOME-Autostart-enabled=false\n"), true));
    }
}
