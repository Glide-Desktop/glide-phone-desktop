//! `kdeconnect.mpris`: this computer's media players for the phone (KDE Connect's
//! `MprisControl` on the desktop): the player list, now-playing state, controls, volume,
//! loop/shuffle, seeking and album art, all through MPRIS on the session bus.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::num::NonZeroUsize;
use std::sync::OnceLock;

use futures_util::StreamExt as _;
use serde_json::{Map, Value as Json, json};
use tokio::sync::Mutex;
use zbus::{Connection, MatchRule, MessageStream, OwnedVariant, Proxy, Variant};

use crate::protocol::packet::NetworkPacket;

pub const PACKET_TYPE_MPRIS: &str = "kdeconnect.mpris";
pub const PACKET_TYPE_MPRIS_REQUEST: &str = "kdeconnect.mpris.request";
const PREFIX: &str = "org.mpris.MediaPlayer2.";
const PATH: &str = "/org/mpris/MediaPlayer2";
const PLAYER: &str = "org.mpris.MediaPlayer2.Player";
const ROOT: &str = "org.mpris.MediaPlayer2";
const MAX_ART_BYTES: u64 = 8 * 1024 * 1024;
const BURST: std::time::Duration = std::time::Duration::from_millis(100);

#[derive(Default)]
struct Players {
    /// Shown name -> bus name. Names come from `Identity`, made unique like KDE Connect.
    by_name: BTreeMap<String, String>,
    /// Unique bus name (signal sender) -> well-known bus name.
    owners: HashMap<String, String>,
}

/// Known players per bus (keyed by the bus's GUID), so separate buses never mix.
fn registry() -> &'static Mutex<HashMap<String, Players>> {
    static PLAYERS: OnceLock<Mutex<HashMap<String, Players>>> = OnceLock::new();
    PLAYERS.get_or_init(Mutex::default)
}

fn bus_key(conn: &Connection) -> String {
    conn.server_guid().to_string()
}

/// The session bus, shared by every MPRIS task.
pub async fn session() -> Option<Connection> {
    static SESSION: tokio::sync::OnceCell<Option<Connection>> = tokio::sync::OnceCell::const_new();
    SESSION.get_or_init(|| async { Connection::session().await.ok() }).await.clone()
}

/// Where packets for one phone go; art needs the payload channel.
pub struct Sink {
    pub sender: crate::state::PacketSender,
    pub cert: crate::crypto::cert::IdentityCert,
    pub fingerprint: Option<String>,
}

async fn proxy<'a>(conn: &Connection, bus: &'a str, iface: &'a str) -> zbus::Result<Proxy<'a>> {
    Proxy::new(conn, bus.to_string(), PATH, iface).await
}

/// Rebuilds the player list from the bus and returns the shown names.
pub async fn refresh(conn: &Connection) -> Vec<String> {
    let Ok(dbus) = zbus::fdo::DBusProxy::new(conn).await else { return Vec::new() };
    let names = dbus.list_names().await.unwrap_or_default();
    let mut by_name = BTreeMap::new();
    let mut owners = HashMap::new();
    // Our own exports of the phone's players are not this computer's players.
    let ours = format!("{PREFIX}glidephone.");
    for name in
        names.iter().map(ToString::to_string).filter(|name| name.starts_with(PREFIX) && !name.starts_with(&ours))
    {
        let identity = match proxy(conn, &name, ROOT).await {
            Ok(p) => p.get_property::<String>("Identity").await.ok(),
            Err(_) => None,
        }
        .filter(|identity| !identity.trim().is_empty())
        .unwrap_or_else(|| name.trim_start_matches(PREFIX).split('.').next().unwrap_or("player").to_string());
        let mut shown = identity.clone();
        let mut n = 2;
        while by_name.contains_key(&shown) {
            shown = format!("{identity} [{n}]");
            n += 1;
        }
        if let Ok(bus_name) = zbus::names::BusName::try_from(name.as_str())
            && let Ok(owner) = dbus.get_name_owner(bus_name).await
        {
            owners.insert(owner.to_string(), name.clone());
        }
        by_name.insert(shown, name);
    }
    let shown: Vec<String> = by_name.keys().cloned().collect();
    registry().lock().await.insert(bus_key(conn), Players { by_name, owners });
    shown
}

#[must_use]
pub fn list_packet(names: &[String]) -> NetworkPacket {
    NetworkPacket::new(PACKET_TYPE_MPRIS, json!({ "playerList": names, "supportAlbumArtPayload": true }))
}

async fn bus_of(conn: &Connection, name: &str) -> Option<String> {
    registry().lock().await.get(&bus_key(conn))?.by_name.get(name).cloned()
}

async fn name_of_owner(conn: &Connection, owner: &str) -> Option<String> {
    let guard = registry().lock().await;
    let players = guard.get(&bus_key(conn))?;
    let bus = players.owners.get(owner)?;
    players.by_name.iter().find(|(_, b)| *b == bus).map(|(name, _)| name.clone())
}

fn text(value: &Variant<'_>) -> Option<String> {
    match value {
        Variant::Str(s) => Some(s.to_string()),
        Variant::ObjectPath(p) => Some(p.to_string()),
        Variant::Variant(inner) => text(inner),
        Variant::Array(items) => {
            let parts: Vec<String> = items.iter().filter_map(text).collect();
            (!parts.is_empty()).then(|| parts.join(", "))
        }
        _ => None,
    }
}

fn number(value: &Variant<'_>) -> Option<i64> {
    match value {
        Variant::I64(v) => Some(*v),
        Variant::U64(v) => i64::try_from(*v).ok(),
        Variant::I32(v) => Some(i64::from(*v)),
        Variant::U32(v) => Some(i64::from(*v)),
        Variant::F64(v) => Some(*v as i64),
        Variant::Variant(inner) => number(inner),
        _ => None,
    }
}

/// The now-playing packet for `name` (`MprisControlPlugin::sendPlayerStatus`).
pub async fn state_packet(conn: &Connection, name: &str) -> Option<NetworkPacket> {
    let bus = bus_of(conn, name).await?;
    let reply = conn
        .call_method(Some(bus.as_str()), PATH, Some("org.freedesktop.DBus.Properties"), "GetAll", &(PLAYER,))
        .await
        .ok()?;
    let player: HashMap<String, OwnedVariant> = reply.body().deserialize().ok()?;
    let is = |property: &str| match player.get(property).map(|value| &**value) {
        Some(Variant::Bool(value)) => Some(*value),
        _ => None,
    };
    let string = |property: &str| player.get(property).and_then(|value| text(value));
    let mut body = Map::new();
    body.insert("player".into(), json!(name));
    if let Some(Variant::Dict(dict)) = player.get("Metadata").map(|value| &**value) {
        let mut fields: HashMap<String, &Variant<'_>> = HashMap::new();
        for (key, value) in dict.iter() {
            if let Some(key) = text(key) {
                fields.insert(key, value);
            }
        }
        let get = |key: &str| fields.get(key).and_then(|value| text(value));
        body.insert("title".into(), json!(get("xesam:title").unwrap_or_default()));
        body.insert("artist".into(), json!(get("xesam:artist").unwrap_or_default()));
        body.insert("album".into(), json!(get("xesam:album").unwrap_or_default()));
        body.insert("url".into(), json!(get("xesam:url").unwrap_or_default()));
        body.insert("albumArtUrl".into(), json!(get("mpris:artUrl").unwrap_or_default()));
        let length = fields.get("mpris:length").and_then(|value| number(value)).unwrap_or(-1);
        body.insert("length".into(), json!(if length > 0 { length / 1000 } else { -1 }));
    }
    body.insert("isPlaying".into(), json!(string("PlaybackStatus").as_deref() == Some("Playing")));
    if let Some(position) = player.get("Position").and_then(|value| number(value)) {
        body.insert("pos".into(), json!(position / 1000));
    }
    for (property, key) in [
        ("CanPlay", "canPlay"),
        ("CanPause", "canPause"),
        ("CanGoNext", "canGoNext"),
        ("CanGoPrevious", "canGoPrevious"),
        ("CanSeek", "canSeek"),
    ] {
        body.insert(key.into(), json!(is(property).unwrap_or(false)));
    }
    let volume = match player.get("Volume").map(|value| &**value) {
        Some(Variant::F64(volume)) => (volume * 100.0).round() as i64,
        _ => -1,
    };
    body.insert("volume".into(), json!(volume));
    if let Some(loop_status) = string("LoopStatus") {
        body.insert("loopStatus".into(), json!(loop_status));
    }
    if let Some(shuffle) = is("Shuffle") {
        body.insert("shuffle".into(), json!(shuffle));
    }
    Some(NetworkPacket::new(PACKET_TYPE_MPRIS, Json::Object(body)))
}

/// Applies a phone's `kdeconnect.mpris.request` and answers it.
pub async fn handle_request(conn: &Connection, body: &Json, sink: &Sink) {
    if body.get("requestPlayerList").and_then(Json::as_bool).unwrap_or(false) {
        let names = refresh(conn).await;
        let _ = sink.sender.send(list_packet(&names));
    }
    let Some(name) = body.get("player").and_then(Json::as_str) else { return };
    let Some(bus) = bus_of(conn, name).await else { return };
    let Ok(player) = proxy(conn, &bus, PLAYER).await else { return };
    if let Some(action) = body.get("action").and_then(Json::as_str)
        && matches!(action, "Play" | "Pause" | "PlayPause" | "Next" | "Previous" | "Stop")
    {
        let _ = player.call_method(action, &()).await;
    }
    if let Some(volume) = body.get("setVolume").and_then(Json::as_i64) {
        let _ = player.set_property("Volume", (volume.clamp(0, 100) as f64) / 100.0).await;
    }
    if let Some(offset) = body.get("Seek").and_then(Json::as_i64) {
        let _ = player.call_method("Seek", &(offset,)).await; // microseconds
    }
    if let Some(position) = body.get("SetPosition").and_then(Json::as_i64) {
        set_position(&player, position).await;
    }
    if let Some(status) = body.get("setLoopStatus").and_then(Json::as_str)
        && matches!(status, "None" | "Track" | "Playlist")
    {
        let _ = player.set_property("LoopStatus", status).await;
    }
    if let Some(shuffle) = body.get("setShuffle").and_then(Json::as_bool) {
        let _ = player.set_property("Shuffle", shuffle).await;
    }
    if let Some(url) = body.get("albumArtUrl").and_then(Json::as_str)
        && current_art_url(&player).await.as_deref() == Some(url)
    {
        // Only the art the player itself shows; never a path the phone made up.
        send_album_art(name, url, sink).await;
    }
    let wants_state = body.get("requestNowPlaying").and_then(Json::as_bool).unwrap_or(false)
        || body.get("requestVolume").and_then(Json::as_bool).unwrap_or(false)
        || body.get("action").is_some()
        || body.get("SetPosition").is_some()
        || body.get("Seek").is_some();
    if wants_state && let Some(packet) = state_packet(conn, name).await {
        let _ = sink.sender.send(packet);
    }
}

/// `SetPosition` takes the current track id and an absolute position in microseconds.
async fn set_position(player: &Proxy<'_>, position_ms: i64) {
    let Ok(metadata) = player.get_property::<OwnedVariant>("Metadata").await else { return };
    let Variant::Dict(dict) = &*metadata else { return };
    let track = dict.iter().find(|(key, _)| text(key).as_deref() == Some("mpris:trackid")).and_then(|(_, v)| text(v));
    if let Some(track) = track
        && let Ok(path) = zbus::ObjectPath::try_from(track.as_str())
    {
        let _ = player.call_method("SetPosition", &(path, position_ms.max(0).saturating_mul(1000))).await;
    }
}

/// The player's own `mpris:artUrl` right now.
async fn current_art_url(player: &Proxy<'_>) -> Option<String> {
    let metadata = player.get_property::<OwnedVariant>("Metadata").await.ok()?;
    let Variant::Dict(dict) = &*metadata else { return None };
    dict.iter().find(|(key, _)| text(key).as_deref() == Some("mpris:artUrl")).and_then(|(_, v)| text(v))
}

/// Local art (`file://`) goes to the phone as a payload, like `AlbumArtCache` expects.
static SENDING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// One running album art transfer; frees its place when dropped.
struct Slot;
impl Drop for Slot {
    fn drop(&mut self) {
        SENDING.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

async fn send_album_art(name: &str, url: &str, sink: &Sink) {
    let Some(path) = url.strip_prefix("file://").map(|p| glide_sdk::chooser::uri_path(&format!("file://{p}"))) else {
        return; // http(s) art the phone downloads itself
    };
    let Some(path) = path else { return };
    let Ok(meta) = tokio::fs::metadata(&path).await else { return };
    if !meta.is_file() || meta.len() > MAX_ART_BYTES {
        return;
    }
    // A few transfers at a time, so repeated requests can't hold every payload port.
    if SENDING.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= 3 {
        SENDING.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        return;
    }
    let _slot = Slot;
    let Ok(file) = tokio::fs::File::open(&path).await else { return };
    let Ok(listener) = crate::payload::PayloadListener::bind(&sink.cert, sink.fingerprint.clone()).await else {
        return;
    };
    let mut packet = NetworkPacket::new(
        PACKET_TYPE_MPRIS,
        json!({ "player": name, "transferringAlbumArt": true, "albumArtUrl": url }),
    );
    crate::payload::attach(&mut packet, meta.len(), listener.port());
    if sink.sender.send(packet).is_ok() {
        listener.serve(file, meta.len(), crate::payload::ACCEPT_TIMEOUT).await;
    }
}

/// Follows players appearing, leaving and changing; `on_packet` gets what to send.
pub async fn watch(conn: Connection, on_packet: impl Fn(NetworkPacket)) {
    let owners = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("org.freedesktop.DBus")
        .member("NameOwnerChanged")
        .arg0ns("org.mpris.MediaPlayer2")
        .build();
    let changes = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("org.freedesktop.DBus.Properties")
        .member("PropertiesChanged")
        .path(PATH)
        .build();
    let seeks = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(PLAYER)
        .member("Seeked")
        .path(PATH)
        .build();
    let (Ok(owners), Ok(changes), Ok(seeks)) = (owners, changes, seeks) else { return };
    let (Ok(owners), Ok(changes), Ok(seeks)) = (
        MessageStream::for_match_rule(owners, &conn, NonZeroUsize::new(64)).await,
        MessageStream::for_match_rule(changes, &conn, NonZeroUsize::new(256)).await,
        MessageStream::for_match_rule(seeks, &conn, NonZeroUsize::new(64)).await,
    ) else {
        return;
    };
    refresh(&conn).await;
    let changes = futures_util::stream::select(changes, seeks);
    let mut events = futures_util::stream::select(owners.map(|m| (true, m)), changes.map(|m| (false, m)));
    while let Some(first) = events.next().await {
        let mut burst = vec![first];
        let settled = tokio::time::sleep(BURST);
        tokio::pin!(settled);
        loop {
            tokio::select! {
                () = &mut settled => break,
                Some(event) = events.next() => burst.push(event),
            }
        }
        if burst.iter().any(|(owner_change, message)| *owner_change && message.is_ok()) {
            on_packet(list_packet(&refresh(&conn).await));
        }
        let players: BTreeSet<String> = burst
            .iter()
            .filter(|(owner_change, _)| !owner_change)
            .filter_map(|(_, message)| Some(message.as_ref().ok()?.header().sender()?.to_string()))
            .collect();
        for sender in players {
            if let Some(name) = name_of_owner(&conn, &sender).await
                && let Some(packet) = state_packet(&conn, &name).await
            {
                on_packet(packet);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_values_are_read_like_kde_connect() {
        let artists = Variant::from(vec!["A", "B"]);
        assert_eq!(text(&artists).as_deref(), Some("A, B"));
        assert_eq!(number(&Variant::U64(180_000_000)), Some(180_000_000));
        assert_eq!(number(&Variant::Variant(Box::new(Variant::I64(5)))), Some(5));
        let list = list_packet(&["VLC".into()]);
        assert_eq!(list.body["playerList"][0], "VLC");
        assert_eq!(list.body["supportAlbumArtPayload"], true);
    }
}
