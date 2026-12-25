use std::path::PathBuf;

use super::announces_usable_port;
use super::payload::{create_unique, save_stream_into};
use super::session::send_heartbeat;
use crate::link::framed::PacketStream;
use crate::protocol::identity::{MAX_TCP_PORT, MIN_TCP_PORT};

#[tokio::test]
async fn heartbeat_sends_a_packet_and_rejects_stale_connections() {
    let (sender, receiver) = tokio::io::duplex(1024);
    let mut sender = PacketStream::new(sender);
    let mut receiver = PacketStream::new(receiver);
    send_heartbeat(&mut sender, tokio::time::Instant::now()).await.unwrap();
    assert_eq!(
        receiver.next_packet().await.unwrap().unwrap().packet_type,
        crate::protocol::packet::PACKET_TYPE_HEARTBEAT
    );
    assert!(
        send_heartbeat(&mut sender, tokio::time::Instant::now() - tokio::time::Duration::from_secs(30)).await.is_err()
    );
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("glide-phone-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

#[test]
fn a_shared_file_never_replaces_one_that_is_already_there() {
    let dir = scratch("unique");
    let (_, first) = create_unique(&dir, "photo.jpg").expect("first");
    let (_, second) = create_unique(&dir, "photo.jpg").expect("second");
    let (_, bare) = create_unique(&dir, "notes").expect("no extension");
    let (_, bare_again) = create_unique(&dir, "notes").expect("no extension, taken");
    assert_eq!(first, dir.join("photo.jpg"));
    assert_eq!(second, dir.join("photo (1).jpg"));
    assert_eq!((bare, bare_again), (dir.join("notes"), dir.join("notes (1)")));
    std::os::unix::fs::symlink(dir.join("elsewhere"), dir.join("link.txt")).expect("symlink");
    let (_, beside) = create_unique(&dir, "link.txt").expect("a dangling link is not written through");
    assert_eq!(beside, dir.join("link (1).txt"));
    assert!(!dir.join("elsewhere").exists());
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[tokio::test]
async fn a_transfer_that_stops_short_of_its_announced_size_leaves_no_file() {
    let dir = scratch("short");
    let mut whole: &[u8] = b"0123456789";
    let kept = save_stream_into(&mut whole, 10, true, &dir, "a.bin").await.expect("complete");
    assert_eq!(std::fs::read(&kept).expect("kept"), b"0123456789");
    let mut short: &[u8] = b"01234";
    assert_eq!(save_stream_into(&mut short, 10, true, &dir, "b.bin").await, None);
    assert!(!dir.join("b.bin").exists(), "the partial file is removed");
    let mut unsized_stream: &[u8] = b"01234";
    let open_ended = save_stream_into(&mut unsized_stream, 1024, false, &dir, "c.bin").await.expect("until EOF");
    assert_eq!(std::fs::read(open_ended).expect("kept"), b"01234");
    let mut long: &[u8] = b"0123456789";
    let capped = save_stream_into(&mut long, 4, true, &dir, "d.bin").await.expect("capped");
    assert_eq!(std::fs::read(capped).expect("kept"), b"0123", "never more than the announced size");
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn a_peer_is_only_dialled_on_a_port_of_the_protocol_range() {
    assert!(announces_usable_port(None), "a peer without a port is answered over UDP");
    assert!(announces_usable_port(Some(MIN_TCP_PORT)) && announces_usable_port(Some(MAX_TCP_PORT)));
    for foreign in [22, 80, 1715, 1765, 6379] {
        assert!(!announces_usable_port(Some(foreign)), "{foreign}");
    }
}

#[tokio::test]
async fn a_certificate_other_than_the_paired_one_is_not_admitted() {
    use crate::config::{PairedDevice, PhoneConfig};
    use crate::crypto::cert::IdentityCert;
    let id = "0123456789abcdef0123456789abcdef";
    let certs = ["ours", "paired", "stranger"].map(|name| IdentityCert::generate(name).unwrap());
    let [ours, paired, stranger] = certs;
    let known =
        PairedDevice { id: id.into(), name: "Pixel".into(), fingerprint: paired.fingerprint.clone(), last_seen: None };
    let config = PhoneConfig {
        device_id: "local_1234567890123456789012345678".into(),
        device_name: "Laptop".into(),
        cert_pem: ours.cert_pem.clone(),
        key_pem: ours.key_pem.clone(),
        cert_der: ours.cert_der.clone(),
        key_der: ours.key_der.clone(),
        paired_devices: [(id.to_string(), known)].into(),
        config_path: None,
    };
    let manager = std::sync::Arc::new(tokio::sync::Mutex::new(crate::state::PhoneManager::new(config, ours)));
    let service = super::PhoneService { manager: manager.clone(), tcp_port: 0 };
    let identity = service.local_identity(id.into(), "Pixel".into());
    let (sender, _sent) = tokio::sync::mpsc::unbounded_channel();
    assert!(service.admit(&identity, sender.clone(), stranger.cert_der).await.is_none());
    assert!(!manager.lock().await.is_connected(id));
    assert_eq!(service.admit(&identity, sender, paired.cert_der).await, Some((true, "Pixel".into())));
}
