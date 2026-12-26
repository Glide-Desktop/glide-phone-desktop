use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::protocol::packet::{NetworkPacket, PACKET_TYPE_CLIPBOARD};

/// Sent once on connect so the newer clipboard wins on both sides.
pub const PACKET_TYPE_CLIPBOARD_CONNECT: &str = "kdeconnect.clipboard.connect";

pub const MAX_CLIPBOARD_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardPayload {
    pub content: String,
    #[serde(default)]
    pub timestamp: Option<i64>,
}

#[must_use]
pub fn create_clipboard_packet(content: &str, timestamp: i64) -> NetworkPacket {
    NetworkPacket::new(PACKET_TYPE_CLIPBOARD, json!({ "content": content, "timestamp": timestamp }))
}

#[must_use]
pub fn create_connect_packet(content: &str, timestamp: i64) -> NetworkPacket {
    NetworkPacket::new(PACKET_TYPE_CLIPBOARD_CONNECT, json!({ "content": content, "timestamp": timestamp }))
}

pub fn handle_clipboard_packet(packet: &NetworkPacket) -> Result<ClipboardPayload, &'static str> {
    if packet.packet_type != PACKET_TYPE_CLIPBOARD && packet.packet_type != PACKET_TYPE_CLIPBOARD_CONNECT {
        return Err("unexpected clipboard packet");
    }
    let content = packet.body.get("content").and_then(serde_json::Value::as_str).ok_or("clipboard content missing")?;
    if content.len() > MAX_CLIPBOARD_BYTES {
        return Err("clipboard content exceeds size limit");
    }
    Ok(ClipboardPayload {
        content: content.to_string(),
        timestamp: packet.body.get("timestamp").and_then(serde_json::Value::as_i64),
    })
}

pub fn apply(content: &str) {
    if content.is_empty() || tokio::runtime::Handle::try_current().is_err() {
        return;
    }
    forget_image();
    let text = content.to_string();
    tokio::spawn(async move {
        if !crate::plugins::share::copy_text(&text).await {
            tracing::warn!("the phone's clipboard was not applied: wl-copy is missing or was refused");
        }
    });
}

/// What this computer's clipboard now holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalClip {
    Text(String),
    Image(&'static str, Vec<u8>),
    UnreadImage,
}

/// Watches this computer's clipboard (Wayland, `wl-paste --watch`) and reports each new
/// text, or image when there is no text, to `on_change`. Secrets from password managers
/// (`x-kde-passwordManagerHint`) are skipped, like KDE Connect does.
pub async fn watch(wants_images: impl AsyncFn() -> bool, on_change: impl Fn(LocalClip)) {
    // On each change: the offered types, then an empty line; the content is read once picked.
    let script = "cat >/dev/null; wl-paste -l 2>/dev/null; echo";
    loop {
        let child = tokio::process::Command::new("wl-paste")
            .args(["--watch", "sh", "-c", script])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn();
        let Ok(mut child) = child else {
            tracing::info!("wl-paste is not available; the computer's clipboard is not shared");
            return;
        };
        if let Some(stdout) = child.stdout.take() {
            use tokio::io::AsyncBufReadExt as _;
            let mut lines = tokio::io::BufReader::new(stdout).lines();
            let mut types = String::new();
            while let Ok(Some(line)) = lines.next_line().await {
                if !line.is_empty() {
                    types.push_str(&line);
                    types.push(' ');
                    continue;
                }
                match pick(&std::mem::take(&mut types)) {
                    Some(Pick::Text) => {
                        if let Some(bytes) = paste(&["--no-newline", "--type", "text"], MAX_CLIPBOARD_BYTES).await
                            && let Ok(text) = String::from_utf8(bytes)
                        {
                            forget_image();
                            on_change(LocalClip::Text(text));
                        }
                    }
                    Some(Pick::Image(_)) if !wants_images().await => on_change(LocalClip::UnreadImage),
                    Some(Pick::Image(mime)) => {
                        if let Some(bytes) = paste(&["--type", mime], MAX_IMAGE_BYTES).await {
                            on_change(LocalClip::Image(mime, bytes));
                        }
                    }
                    None => {}
                }
            }
        }
        let _ = child.wait().await;
        // The compositor went away or restarted: try again shortly.
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pick {
    Text,
    Image(&'static str),
}

/// What to share of a clipboard offering `types` (space separated): plain text first, then
/// an allowed image, then any other text (what `wl-paste --type text` picks).
fn pick(types: &str) -> Option<Pick> {
    let types: Vec<&str> = types.split_whitespace().collect();
    if types.contains(&"x-kde-passwordManagerHint") {
        return None;
    }
    if types.iter().any(|t| t.starts_with("text/plain") || matches!(*t, "UTF8_STRING" | "STRING" | "TEXT")) {
        return Some(Pick::Text);
    }
    if let Some(mime) = IMAGE_TYPES.iter().find(|mime| types.contains(mime)) {
        return Some(Pick::Image(mime));
    }
    types.iter().any(|t| t.starts_with("text/")).then_some(Pick::Text)
}

/// The clipboard content as `wl-paste args` gives it; nothing when empty or over `limit`.
async fn paste(args: &[&str], limit: usize) -> Option<Vec<u8>> {
    use tokio::io::AsyncReadExt as _;
    let mut child = tokio::process::Command::new("wl-paste")
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let mut out = Vec::new();
    let mut stdout = child.stdout.take()?.take(limit as u64 + 1);
    tokio::time::timeout(std::time::Duration::from_secs(5), stdout.read_to_end(&mut out)).await.ok()?.ok()?;
    if out.is_empty() || out.len() > limit {
        return None;
    }
    let _ = child.wait().await;
    Some(out)
}

/// `glide.clipboard.image`: an image copied on one side, its bytes as a payload (Glide only).
pub const PACKET_TYPE_CLIPBOARD_IMAGE: &str = "glide.clipboard.image";
pub const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;
pub const IMAGE_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/webp", "image/gif"];

/// SHA-256 of the image last sent or received, so an image never goes back where it came from.
static LAST_IMAGE: std::sync::Mutex<Option<Vec<u8>>> = std::sync::Mutex::new(None);

/// Remembers `bytes` as the clipboard image; false when it already was the last one.
pub fn remember_image(bytes: &[u8]) -> bool {
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes).as_ref().to_vec();
    let mut last = LAST_IMAGE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if last.as_ref() == Some(&digest) {
        return false;
    }
    *last = Some(digest);
    true
}

/// Text took the clipboard over: the same image copied again is new again.
pub fn forget_image() {
    *LAST_IMAGE.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
}

#[must_use]
pub fn create_image_packet(mime: &str, timestamp: i64) -> NetworkPacket {
    NetworkPacket::new(PACKET_TYPE_CLIPBOARD_IMAGE, json!({ "mime": mime, "timestamp": timestamp }))
}

/// The type of a received clipboard image: allowed, whole, within the size limit, and the
/// bytes really are that kind of image.
pub fn handle_image_packet(packet: &NetworkPacket, bytes: &[u8]) -> Result<&'static str, &'static str> {
    if packet.packet_type != PACKET_TYPE_CLIPBOARD_IMAGE {
        return Err("unexpected clipboard image packet");
    }
    let mime = packet.body.get("mime").and_then(serde_json::Value::as_str).unwrap_or_default();
    let mime = IMAGE_TYPES.into_iter().find(|allowed| *allowed == mime).ok_or("unsupported image type")?;
    if bytes.is_empty() || bytes.len() > MAX_IMAGE_BYTES {
        return Err("clipboard image size out of range");
    }
    if packet.payload_size.is_some_and(|size| usize::try_from(size).ok() != Some(bytes.len())) {
        return Err("clipboard image arrived incomplete");
    }
    let looks_right = match mime {
        "image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "image/jpeg" => bytes.starts_with(&[0xFF, 0xD8, 0xFF]),
        "image/webp" => bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP",
        _ => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
    };
    if looks_right { Ok(mime) } else { Err("clipboard image does not match its type") }
}

/// Sends a clipboard image to one phone, as a payload the way shared files go.
pub fn send_image(
    sender: crate::state::PacketSender, cert: crate::crypto::cert::IdentityCert, fingerprint: Option<String>,
    mime: &'static str, timestamp: i64, bytes: std::sync::Arc<[u8]>,
) {
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }
    tokio::spawn(async move {
        let Ok(listener) = crate::payload::PayloadListener::bind(&cert, fingerprint).await else { return };
        let size = bytes.len() as u64;
        let mut packet = create_image_packet(mime, timestamp);
        crate::payload::attach(&mut packet, size, listener.port());
        if sender.send(packet).is_ok() {
            listener.serve(&bytes[..], size, crate::payload::ACCEPT_TIMEOUT).await;
        }
    });
}

/// Puts an image from the phone on this computer's clipboard.
pub fn apply_image(mime: &'static str, bytes: Vec<u8>) {
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }
    tokio::spawn(async move {
        if !crate::plugins::share::wl_copy(&bytes, &["--type", mime]).await {
            tracing::warn!("the phone's clipboard image was not applied: wl-copy is missing or was refused");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_round_trip_preserves_timestamp() {
        let packet = create_clipboard_packet("Привіт", 42);
        assert_eq!(
            handle_clipboard_packet(&packet).unwrap(),
            ClipboardPayload { content: "Привіт".into(), timestamp: Some(42) }
        );
    }

    #[test]
    fn an_image_is_shared_only_when_there_is_no_text_and_never_a_secret() {
        assert_eq!(pick("image/png text/plain;charset=utf-8 text/plain"), Some(Pick::Text));
        assert_eq!(pick("image/png"), Some(Pick::Image("image/png")));
        assert_eq!(pick("text/html image/webp image/png"), Some(Pick::Image("image/png")), "a browser's Copy Image");
        assert_eq!(pick("image/jpeg x-kde-passwordManagerHint"), None);
        assert_eq!(pick("text/plain x-kde-passwordManagerHint"), None);
        assert_eq!(pick("image/bmp"), None, "only the agreed image types");
        assert_eq!(pick("text/uri-list"), Some(Pick::Text), "other text as before");
        assert_eq!(pick(""), None);
    }

    #[test]
    fn clipboard_images_round_trip_and_are_checked_on_arrival() {
        let png = b"\x89PNG\r\n\x1a\nrest-of-image".to_vec();
        let mut packet = create_image_packet("image/png", 7);
        assert_eq!(packet.packet_type, PACKET_TYPE_CLIPBOARD_IMAGE);
        assert_eq!(packet.body, json!({ "mime": "image/png", "timestamp": 7 }));
        crate::payload::attach(&mut packet, png.len() as u64, 1739);
        assert_eq!(handle_image_packet(&packet, &png), Ok("image/png"));
        assert!(handle_image_packet(&packet, &png[..10]).is_err(), "a cut-off transfer is not applied");
        assert!(handle_image_packet(&create_image_packet("image/jpeg", 7), &png).is_err(), "bytes must match the type");
        assert!(handle_image_packet(&create_image_packet("image/svg+xml", 7), b"<svg/>").is_err());
        assert!(handle_image_packet(&create_image_packet("image/gif", 7), b"GIF89a....").is_ok());
        assert!(handle_image_packet(&create_image_packet("image/webp", 7), b"RIFF\0\0\0\0WEBPVP8 ").is_ok());
        assert!(handle_image_packet(&create_image_packet("image/png", 7), &[]).is_err());
        assert!(handle_image_packet(&create_clipboard_packet("x", 1), &png).is_err());
    }

    #[test]
    fn the_last_image_never_goes_back_until_text_took_over() {
        let image = b"GIF89a-loop-test".as_slice();
        assert!(remember_image(image), "a new image is sent");
        assert!(!remember_image(image), "the image just received is not echoed back");
        forget_image();
        assert!(remember_image(image), "copied again after text: sent again");
    }
}
