//! `kdeconnect.sms.*`: the phone's text messages on this computer (KDE Connect's SMS app):
//! conversations, a thread's history and sending. A new message usually arrives as the phone's
//! SMS app notification with its reply action; only when none such shows up do we pop up our own.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};

use crate::plugins::contacts::number_key;
use crate::protocol::packet::NetworkPacket;

pub const PACKET_TYPE_SMS_MESSAGES: &str = "kdeconnect.sms.messages";
pub const PACKET_TYPE_SMS_REQUEST: &str = "kdeconnect.sms.request";
pub const PACKET_TYPE_SMS_REQUEST_CONVERSATIONS: &str = "kdeconnect.sms.request_conversations";
pub const PACKET_TYPE_SMS_REQUEST_CONVERSATION: &str = "kdeconnect.sms.request_conversation";
/// `Telephony.Sms.MESSAGE_TYPE_INBOX`.
pub const TYPE_INBOX: i64 = 1;
const MAX_PER_THREAD: usize = 500;
/// Conversations kept per phone.
pub const MAX_THREADS: usize = 1000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub uid: i64,
    pub thread: i64,
    pub date: i64,
    pub kind: i64,
    pub read: bool,
    pub body: String,
    pub addresses: Vec<String>,
    pub sub_id: i64,
}

impl Message {
    fn from_json(value: &Json) -> Option<Self> {
        let int = |key: &str| value.get(key).and_then(Json::as_i64);
        Some(Self {
            uid: int("_id")?,
            thread: int("thread_id")?,
            date: int("date").unwrap_or(0),
            kind: int("type").unwrap_or(0),
            read: int("read").unwrap_or(1) != 0,
            body: value.get("body").and_then(Json::as_str).unwrap_or_default().to_string(),
            addresses: value
                .get("addresses")
                .and_then(Json::as_array)
                .map(|a| a.iter().filter_map(|x| x.get("address")?.as_str().map(str::to_string)).collect())
                .unwrap_or_default(),
            sub_id: int("sub_id").unwrap_or(-1),
        })
    }

    #[must_use]
    pub fn incoming(&self) -> bool {
        self.kind == TYPE_INBOX
    }
}

/// One phone's messages, by thread, oldest first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Inbox {
    pub threads: BTreeMap<i64, Vec<Message>>,
    /// Newest message date seen; later incoming ones are announced.
    pub newest: i64,
    /// Set once the conversation list arrived, so the initial sync is not announced.
    pub synced: bool,
}

impl Inbox {
    /// Merges a `kdeconnect.sms.messages` packet and returns the new incoming messages.
    pub fn merge(&mut self, body: &Json) -> Vec<Message> {
        let Some(list) = body.get("messages").and_then(Json::as_array) else { return Vec::new() };
        let mut fresh = Vec::new();
        for message in list.iter().filter_map(Message::from_json) {
            if !self.threads.contains_key(&message.thread) && self.threads.len() >= MAX_THREADS {
                // Make room by dropping the conversation that was quiet the longest.
                let stalest = self
                    .threads
                    .iter()
                    .min_by_key(|(_, messages)| messages.last().map_or(i64::MIN, |m| m.date))
                    .map(|(id, _)| *id);
                if let Some(id) = stalest {
                    self.threads.remove(&id);
                }
            }
            let thread = self.threads.entry(message.thread).or_default();
            if let Some(known) = thread.iter_mut().find(|m| m.uid == message.uid) {
                known.read = message.read;
                continue;
            }
            if self.synced && message.incoming() && message.date > self.newest {
                fresh.push(message.clone());
            }
            self.newest = self.newest.max(message.date);
            thread.push(message);
            thread.sort_by_key(|m| m.date);
            if thread.len() > MAX_PER_THREAD {
                thread.drain(..thread.len() - MAX_PER_THREAD);
            }
        }
        fresh
    }

    /// Incoming messages of a conversation the phone has not marked read.
    #[must_use]
    pub fn unread(&self, thread: i64) -> usize {
        self.threads.get(&thread).map_or(0, |messages| messages.iter().filter(|m| m.incoming() && !m.read).count())
    }

    /// Conversations newest first: (thread, last message).
    #[must_use]
    pub fn conversations(&self) -> Vec<(i64, &Message)> {
        let mut out: Vec<(i64, &Message)> =
            self.threads.iter().filter_map(|(t, m)| m.last().map(|last| (*t, last))).collect();
        out.sort_by_key(|(_, m)| std::cmp::Reverse(m.date));
        out
    }

    /// The newest conversation with this number alone, however either is written.
    #[must_use]
    pub fn thread_with(&self, number: &str) -> Option<i64> {
        let key = number_key(number);
        self.conversations()
            .into_iter()
            .find(|(_, last)| matches!(last.addresses.as_slice(), [one] if number_key(one) == key))
            .map(|(thread, _)| thread)
    }
}

#[must_use]
pub fn request_conversations_packet() -> NetworkPacket {
    NetworkPacket::new(PACKET_TYPE_SMS_REQUEST_CONVERSATIONS, json!({}))
}

#[must_use]
pub fn request_thread_packet(thread: i64, count: i64) -> NetworkPacket {
    NetworkPacket::new(PACKET_TYPE_SMS_REQUEST_CONVERSATION, json!({ "threadID": thread, "numberToRequest": count }))
}

/// `kdeconnect.sms.request` (version 2: every recipient, the SIM to send from).
#[must_use]
pub fn send_packet(addresses: &[String], text: &str, sub_id: i64) -> NetworkPacket {
    let list: Vec<Json> = addresses.iter().map(|a| json!({ "address": a })).collect();
    NetworkPacket::new(
        PACKET_TYPE_SMS_REQUEST,
        json!({ "version": 2, "addresses": list, "messageBody": text, "subID": sub_id }),
    )
}

impl Inbox {
    /// The same inbox with only each thread's newest `per_thread` messages (for the window).
    #[must_use]
    pub fn recent(&self, per_thread: usize) -> Self {
        let threads = self
            .threads
            .iter()
            .map(|(id, messages)| (*id, messages[messages.len().saturating_sub(per_thread)..].to_vec()))
            .collect();
        Self { threads, newest: self.newest, synced: self.synced }
    }
}

/// Our "new message" popups: desktop id -> (device, recipients), so their reply goes out.
static POPUPS: std::sync::Mutex<Vec<(u32, String, Vec<String>)>> = std::sync::Mutex::new(Vec::new());
/// How long the messaging app's own notification has to reach this computer.
const MIRROR_GRACE: std::time::Duration = std::time::Duration::from_secs(3);
/// Older messages (a first sync, a phone that was offline) are never announced.
const ANNOUNCE_WITHIN_MS: i64 = 2 * 60 * 1000;

#[must_use]
pub fn reply_target(desktop_id: u32) -> Option<(String, Vec<String>)> {
    let popups = POPUPS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    popups.iter().find(|(id, ..)| *id == desktop_id).map(|(_, device, addresses)| (device.clone(), addresses.clone()))
}

/// The phone already shows this message as a mirrored notification with a reply field.
#[must_use]
pub fn mirrored_with_reply<'a>(
    notifications: impl IntoIterator<Item = &'a crate::plugins::notifications::ActiveNotification>, message: &Message,
) -> bool {
    let snippet: String = message.body.trim().chars().take(40).collect();
    !snippet.is_empty()
        && notifications
            .into_iter()
            .any(|n| n.request_reply_id.is_some() && (n.body.contains(&snippet) || n.title.contains(&snippet)))
}

/// A new incoming message: unless the messaging app's mirrored notification (which can be
/// replied to) shows up meanwhile, a popup of our own with a reply field.
pub fn announce(device_id: &str, message: Message, now_ms: i64) {
    if message.read || now_ms - message.date > ANNOUNCE_WITHIN_MS || tokio::runtime::Handle::try_current().is_err() {
        return;
    }
    let device = device_id.to_string();
    tokio::spawn(async move {
        tokio::time::sleep(MIRROR_GRACE).await;
        let Some(manager) = crate::ui::global_manager() else { return };
        if manager
            .lock()
            .await
            .devices
            .get(&device)
            .is_none_or(|phone| mirrored_with_reply(phone.notifications.values(), &message))
        {
            return;
        }
        let names = crate::plugins::contacts::names(&crate::plugins::contacts::book_dir(&device));
        let sender = message
            .addresses
            .iter()
            .map(|a| names.get(&number_key(a)).cloned().unwrap_or_else(|| a.clone()))
            .collect::<Vec<_>>()
            .join(", ");
        let summary = crate::i18n::t(crate::i18n::Key::SmsFrom).replace("{sender}", &sender);
        let popup = glide_sdk::system::Notification::new("glide-phone", summary)
            .body(&message.body)
            .icon("mail-message-new-symbolic")
            .reply(crate::i18n::t(crate::i18n::Key::Reply), crate::i18n::t(crate::i18n::Key::ReplyHint));
        if let Ok(id) = crate::plugins::notify(popup).await
            && id != 0
        {
            let mut popups = POPUPS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if popups.len() >= 64 {
                popups.remove(0);
            }
            popups.push((id, device, message.addresses));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_the_phone_mirrored_with_a_reply_field_gets_no_second_popup() {
        let message = Message::from_json(&sms(5, 7, 500, 1, "Зустрінемось о сьомій?")).unwrap();
        let mut mirrored = crate::plugins::notifications::ActiveNotification {
            id: "0|com.google.android.apps.messaging|1|null|10".into(),
            app_name: "Messages".into(),
            title: "Мама".into(),
            body: "Зустрінемось о сьомій?".into(),
            request_reply_id: Some("key".into()),
            actions: Vec::new(),
            seq: 1,
            icon_path: None,
            has_avatar: false,
            notified_desktop: true,
            time: 0,
        };
        assert!(mirrored_with_reply([&mirrored], &message));
        assert!(!mirrored_with_reply([], &message), "notifications off: our own popup");
        mirrored.request_reply_id = None;
        assert!(!mirrored_with_reply([&mirrored], &message), "mirrored but not repliable: our own popup");
        mirrored.request_reply_id = Some("key".into());
        mirrored.body = "Інше повідомлення".into();
        assert!(!mirrored_with_reply([&mirrored], &message), "another conversation");
    }

    #[test]
    fn a_message_read_on_the_phone_is_read_here_too() {
        let mut inbox = Inbox::default();
        let mut message = sms(5, 7, 500, TYPE_INBOX, "Привіт");
        inbox.merge(&json!({ "messages": [message.clone()] }));
        assert_eq!(inbox.unread(7), 1);
        message["read"] = json!(1);
        inbox.merge(&json!({ "messages": [message] }));
        assert_eq!((inbox.unread(7), inbox.threads[&7].len()), (0, 1));
    }

    fn sms(uid: i64, thread: i64, date: i64, kind: i64, body: &str) -> Json {
        json!({"_id": uid, "thread_id": thread, "date": date, "type": kind, "read": 0, "body": body,
               "addresses": [{"address": "+380501234567"}], "sub_id": 1, "event": 1})
    }

    #[test]
    fn a_number_finds_its_own_conversation_but_no_group() {
        let mut inbox = Inbox::default();
        let mut group = sms(2, 8, 900, 1, "усім");
        group["addresses"] = json!([{"address": "+380501234567"}, {"address": "+380000000000"}]);
        inbox.merge(&json!({"messages": [sms(1, 7, 100, 1, "привіт"), group]}));
        assert_eq!(inbox.thread_with("050 123-45-67"), Some(7));
        assert_eq!(inbox.thread_with("+380 00 000 00 00"), None);
    }

    #[test]
    fn unread_counts_only_incoming_messages_the_phone_has_not_read() {
        let mut inbox = Inbox::default();
        let mut read = sms(3, 7, 300, 1, "прочитане");
        read["read"] = json!(1);
        inbox.merge(&json!({"messages": [sms(1, 7, 100, 1, "привіт"), sms(2, 7, 200, 2, "моє"), read]}));
        assert_eq!(inbox.unread(7), 1);
        assert_eq!(inbox.unread(8), 0);
    }

    #[test]
    fn the_first_sync_is_quiet_and_later_incoming_messages_are_new() {
        let mut inbox = Inbox::default();
        assert!(inbox.merge(&json!({"messages": [sms(1, 7, 100, 1, "привіт")], "version": 2})).is_empty());
        inbox.synced = true;
        let fresh = inbox.merge(&json!({"messages": [sms(2, 7, 200, 1, "як справи?"), sms(1, 7, 100, 1, "привіт")]}));
        assert_eq!(fresh.len(), 1, "duplicates are ignored");
        assert_eq!(fresh[0].body, "як справи?");
        assert!(
            inbox.merge(&json!({"messages": [sms(3, 7, 300, 2, "добре")]})).is_empty(),
            "sent ones aren't announced"
        );
        assert_eq!(inbox.conversations()[0].1.body, "добре");
        let send = send_packet(&["+380501234567".into()], "ок", 1);
        assert_eq!(send.body["addresses"][0]["address"], "+380501234567");
        assert_eq!(send.body["version"], 2);
    }
}
