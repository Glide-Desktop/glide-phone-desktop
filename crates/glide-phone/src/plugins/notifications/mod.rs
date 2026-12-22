mod app_icon;
mod desktop;
mod icon;
mod incoming;
#[cfg(test)]
mod tests;

use serde::{Deserialize, Serialize};
use serde_json::json;

pub use self::desktop::{PopupReaction, popup_reaction, watch_popups};
pub use self::icon::{build_badged_notification_icon, is_silhouette_bgra, payload_is_rich_avatar};
pub use self::incoming::{
    MAX_ACTIVE_NOTIFICATIONS, handle_notification_packet, handle_notification_packet_with_history,
    handle_notification_packet_with_payload,
};
use crate::protocol::packet::{
    NetworkPacket, PACKET_TYPE_NOTIFICATION_ACTION, PACKET_TYPE_NOTIFICATION_REPLY, PACKET_TYPE_NOTIFICATION_REQUEST,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationPayload {
    pub id: String,
    #[serde(rename = "appName", default)]
    pub app_name: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub ticker: Option<String>,
    #[serde(rename = "isCancel", default)]
    pub is_cancel: bool,
    #[serde(default)]
    pub dismissable: Option<bool>,
    #[serde(default)]
    pub silent: Option<bool>,
    #[serde(rename = "requestReplyId", default)]
    pub request_reply_id: Option<String>,
    #[serde(default)]
    pub actions: Vec<String>,
    #[serde(rename = "payloadHash", default)]
    pub payload_hash: Option<String>,
    /// When the phone posted it, in milliseconds (a string from KDE Connect and Glide Phone).
    #[serde(default)]
    pub time: Option<serde_json::Value>,
}

impl NotificationPayload {
    pub fn from_packet(packet: &NetworkPacket) -> Result<Self, serde_json::Error> {
        serde_json::from_value(packet.body.clone())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveNotification {
    pub id: String,
    pub app_name: String,
    pub title: String,
    pub body: String,
    pub request_reply_id: Option<String>,
    pub actions: Vec<String>,
    #[serde(default)]
    pub seq: u64,
    #[serde(default)]
    pub icon_path: Option<String>,
    #[serde(default)]
    pub has_avatar: bool,
    #[serde(default)]
    pub notified_desktop: bool,
    /// When the phone posted it (milliseconds since the epoch), else when it arrived here.
    #[serde(default)]
    pub time: i64,
}

/// The posting time the phone sent (milliseconds since the epoch), if it is a usable one.
#[must_use]
pub fn posted_at(time: Option<&serde_json::Value>) -> Option<i64> {
    let millis = match time? {
        serde_json::Value::String(text) => text.trim().parse().ok()?,
        value => value.as_i64()?,
    };
    (millis > 0).then_some(millis)
}

/// A one-time code (4 to 8 digits, maybe split by a space or dash) in a message that says it
/// is one: "code", "код", "OTP", "пароль"… Returns the digits to copy.
#[must_use]
pub fn one_time_code(text: &str) -> Option<String> {
    const WORDS: [&str; 12] = [
        "code",
        "код",
        "otp",
        "password",
        "пароль",
        "pin",
        "verif",
        "підтвердж",
        "2fa",
        "one-time",
        "одноразов",
        "passcode",
    ];
    let lower = text.to_lowercase();
    if !WORDS.iter().any(|word| lower.contains(word)) {
        return None;
    }
    let chars: Vec<char> = text.chars().collect();
    let mut at = 0;
    while at < chars.len() {
        if !chars[at].is_ascii_digit() || (at > 0 && chars[at - 1].is_alphanumeric()) {
            at += 1;
            continue;
        }
        let mut digits = String::new();
        let mut end = at;
        while end < chars.len() {
            if chars[end].is_ascii_digit() {
                digits.push(chars[end]);
            } else if !(matches!(chars[end], ' ' | '-')
                && chars.get(end + 1).is_some_and(char::is_ascii_digit)
                && end > 0
                && chars[end - 1].is_ascii_digit())
            {
                break;
            }
            end += 1;
        }
        let glued = chars.get(end).is_some_and(|c| c.is_alphanumeric());
        if (4..=8).contains(&digits.len()) && !glued {
            return Some(digits);
        }
        at = end.max(at + 1);
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotificationEvent {
    Added(ActiveNotification),
    Dismissed(String),
}

#[must_use]
pub fn create_reply_packet(reply_id: &str, message: &str) -> NetworkPacket {
    NetworkPacket::new(
        PACKET_TYPE_NOTIFICATION_REPLY,
        json!({
            "requestReplyId": reply_id,
            "message": message,
        }),
    )
}

#[must_use]
pub fn create_action_packet(key: &str, action: &str) -> NetworkPacket {
    NetworkPacket::new(
        PACKET_TYPE_NOTIFICATION_ACTION,
        json!({
            "key": key,
            "action": action,
        }),
    )
}

#[must_use]
pub fn create_request_packet() -> NetworkPacket {
    NetworkPacket::new(
        PACKET_TYPE_NOTIFICATION_REQUEST,
        json!({
            "request": true,
        }),
    )
}

#[must_use]
pub fn create_dismiss_packet(notif_id: &str) -> NetworkPacket {
    NetworkPacket::new(
        PACKET_TYPE_NOTIFICATION_REQUEST,
        json!({
            "cancel": notif_id,
        }),
    )
}
