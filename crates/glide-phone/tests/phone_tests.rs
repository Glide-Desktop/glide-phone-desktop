use glide_phone::config::PhoneConfig;
use glide_phone::crypto::cert::{IdentityCert, compute_fingerprint};
use glide_phone::plugins::battery::{THRESHOLD_BATTERY_LOW, THRESHOLD_NONE, handle_battery_packet};
use glide_phone::plugins::find_device::create_ring_packet;
use glide_phone::plugins::notifications::{
    create_action_packet, create_reply_packet, create_request_packet, handle_notification_packet,
};
use glide_phone::protocol::identity::{DeviceType, IdentityBody, PROTOCOL_VERSION};
use glide_phone::protocol::packet::{
    NetworkPacket, PACKET_TYPE_BATTERY, PACKET_TYPE_CLIPBOARD, PACKET_TYPE_FINDMYPHONE_REQUEST,
    PACKET_TYPE_NOTIFICATION, PACKET_TYPE_PAIR,
};
use glide_phone::protocol::pair::{PairBody, PairState};
use glide_phone::state::PhoneManager;
use serde_json::json;
use std::collections::HashMap;

#[test]
fn packet_serialization_roundtrip() {
    let packet = NetworkPacket::new(PACKET_TYPE_PAIR, json!({ "pair": true }));
    let serialized = packet.serialize().expect("serialize packet");
    assert!(serialized.ends_with('\n'));

    let deserialized = NetworkPacket::parse(&serialized).expect("parse packet");
    assert_eq!(deserialized.packet_type, PACKET_TYPE_PAIR);
    assert_eq!(deserialized.body["pair"], true);
}

#[test]
fn identity_packet_roundtrip() {
    let identity = IdentityBody {
        device_id: "test-device-123".to_string(),
        device_name: "Pixel 9".to_string(),
        device_type: DeviceType::Phone,
        protocol_version: PROTOCOL_VERSION,
        tcp_port: Some(1716),
        target_device_id: None,
        target_protocol_version: None,
        incoming_capabilities: vec!["kdeconnect.battery".to_string()],
        outgoing_capabilities: vec!["kdeconnect.battery".to_string()],
        glide_protocol: None,
    };

    let packet = identity.to_packet().expect("to packet");
    let parsed = IdentityBody::from_packet(&packet).expect("from packet");

    assert_eq!(parsed.device_id, "test-device-123");
    assert_eq!(parsed.device_name, "Pixel 9");
    assert_eq!(parsed.device_type, DeviceType::Phone);
    assert_eq!(parsed.tcp_port, Some(1716));
}

#[test]
fn android_string_target_protocol_version_is_accepted() {
    for version in [json!("8"), json!(8)] {
        let packet = NetworkPacket::new(
            "kdeconnect.identity",
            json!({"deviceId": "phone", "protocolVersion": 8, "targetProtocolVersion": version}),
        );
        assert_eq!(IdentityBody::from_packet(&packet).unwrap().target_protocol_version, Some(8));
    }
    let packet = NetworkPacket::new(
        "kdeconnect.identity",
        json!({"deviceId": "phone", "protocolVersion": 8, "targetProtocolVersion": "invalid"}),
    );
    assert!(IdentityBody::from_packet(&packet).is_err());
}

#[test]
fn advertised_tcp_range_is_accepted_by_kde_connect() {
    assert_eq!(glide_phone::protocol::identity::MIN_TCP_PORT, 1716);
}

#[tokio::test]
async fn malformed_discovery_datagram_does_not_stop_discovery() {
    use glide_phone::discovery::udp::receive_discovery_packet;
    use tokio::net::UdpSocket;

    let receiver = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let sender = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = receiver.local_addr().unwrap();
    sender.send_to(&[0xff], address).await.unwrap();
    assert!(receive_discovery_packet(&receiver, "local").await.unwrap().is_none());
    let packet = IdentityBody::new_discovery_packet("phone", "Pixel", 1716).unwrap();
    sender.send_to(packet.serialize().unwrap().as_bytes(), address).await.unwrap();
    assert_eq!(receive_discovery_packet(&receiver, "local").await.unwrap().unwrap().identity.device_id, "phone");
}

#[test]
fn pair_body_packets() {
    let pair_req = PairBody::new(true);
    let pkt = pair_req.to_packet().expect("pair to packet");
    assert_eq!(pkt.packet_type, PACKET_TYPE_PAIR);
    let parsed = PairBody::from_packet(&pkt).expect("parse pair packet");
    assert!(parsed.pair);

    let pair_reject = PairBody::new(false);
    let rej_pkt = pair_reject.to_packet().expect("reject to packet");
    let rej_parsed = PairBody::from_packet(&rej_pkt).expect("parse reject packet");
    assert!(!rej_parsed.pair);
}

#[test]
fn certificate_generation_and_fingerprint() {
    let cert = IdentityCert::generate("Test Device").expect("generate cert");
    assert!(!cert.cert_pem.is_empty());
    assert!(!cert.key_pem.is_empty());
    assert!(!cert.cert_der.is_empty());
    assert!(!cert.fingerprint.is_empty());

    let fp = compute_fingerprint(&cert.cert_der);
    assert_eq!(fp, cert.fingerprint);
    assert_eq!(fp.split(':').count(), 32);
}

#[test]
fn battery_packet_parsing() {
    let packet = NetworkPacket::new(
        PACKET_TYPE_BATTERY,
        json!({
            "currentCharge": 85,
            "isCharging": true,
            "thresholdEvent": THRESHOLD_NONE,
        }),
    );

    let state = handle_battery_packet(&packet).expect("handle battery");
    assert_eq!(state.charge, 85);
    assert!(state.is_charging);
    assert!(!state.is_low);

    let low_packet = NetworkPacket::new(
        PACKET_TYPE_BATTERY,
        json!({
            "currentCharge": 12,
            "isCharging": false,
            "thresholdEvent": THRESHOLD_BATTERY_LOW,
        }),
    );
    let low_state = handle_battery_packet(&low_packet).expect("handle low battery");
    assert_eq!(low_state.charge, 12);
    assert!(!low_state.is_charging);
    assert!(low_state.is_low);
}

#[test]
fn notification_packet_handling_and_cancellation() {
    let mut active = HashMap::new();
    let packet = NetworkPacket::new(
        PACKET_TYPE_NOTIFICATION,
        json!({
            "id": "org.kde.kdeconnect_tp::notif-42",
            "appName": "Signal",
            "title": "Alice",
            "text": "Hello world!",
            "requestReplyId": "reply-42",
            "actions": ["Mark as read"],
        }),
    );

    let event = handle_notification_packet("Phone", &packet, &mut active).expect("handle notif");
    assert!(event.is_some());
    assert_eq!(active.len(), 1);
    assert!(active.contains_key("notif-42"));

    let cancel_packet = NetworkPacket::new(
        PACKET_TYPE_NOTIFICATION,
        json!({
            "id": "org.kde.kdeconnect_tp::notif-42",
            "isCancel": true,
        }),
    );
    let cancel_event = handle_notification_packet("Phone", &cancel_packet, &mut active).expect("cancel notif");
    assert!(cancel_event.is_some());
    assert!(active.is_empty());
}

#[test]
fn notification_deduplication_prevents_repeated_alerts() {
    use glide_phone::plugins::notifications::handle_notification_packet_with_history;

    let mut active = HashMap::new();
    let mut history = HashMap::new();
    let packet = NetworkPacket::new(
        PACKET_TYPE_NOTIFICATION,
        json!({
            "id": "org.kde.kdeconnect_tp::notif-100",
            "appName": "Telegram",
            "title": "Alice",
            "text": "Hello once",
        }),
    );

    let first = handle_notification_packet_with_history("Phone", &packet, &mut active, &mut history)
        .expect("first notification");
    assert!(first.is_some());
    assert_eq!(active.len(), 1);

    let duplicate = handle_notification_packet_with_history("Phone", &packet, &mut active, &mut history)
        .expect("duplicate notification");
    assert!(duplicate.is_none());
    assert_eq!(active.len(), 1);

    let summary_duplicate = NetworkPacket::new(
        PACKET_TYPE_NOTIFICATION,
        json!({
            "id": "org.kde.kdeconnect_tp::notif-100-summary",
            "appName": "Telegram",
            "title": "Alice",
            "text": "Hello once",
        }),
    );
    let summary = handle_notification_packet_with_history("Phone", &summary_duplicate, &mut active, &mut history)
        .expect("summary duplicate");
    assert!(summary.is_none());
    assert_eq!(active.len(), 1);

    let updated = NetworkPacket::new(
        PACKET_TYPE_NOTIFICATION,
        json!({
            "id": "org.kde.kdeconnect_tp::notif-100",
            "appName": "Telegram",
            "title": "Alice",
            "text": "Hello twice",
        }),
    );
    let second = handle_notification_packet_with_history("Phone", &updated, &mut active, &mut history)
        .expect("updated notification");
    assert!(second.is_some());
    assert_eq!(active["notif-100"].body, "Hello twice");
    assert!(active["notif-100"].icon_path.as_deref().is_some_and(|p| std::path::Path::new(p).is_file()));
}

#[test]
fn badged_notification_icon_renders_96x96_png_with_phone_overlay() {
    use glide_phone::plugins::notifications::build_badged_notification_icon;

    let path = build_badged_notification_icon("Telegram", None, Some("test-hash-1")).expect("icon path");
    let png_bytes = std::fs::read(&path).expect("read png");
    let rendered = glide_paint::render_png(&png_bytes, 96).expect("decode 96x96 png");
    assert_eq!(rendered.len(), 96 * 96 * 4);
    let badge_idx = (73 * 96 + 73) * 4;
    assert_eq!(rendered[badge_idx + 3], 255, "bottom-right phone badge must be opaque");
}

#[test]
fn silhouette_payload_is_not_treated_as_avatar_and_avatar_packet_upgrades_summary() {
    use glide_paint::Painter;
    use glide_phone::plugins::notifications::{
        handle_notification_packet_with_payload, is_silhouette_bgra, payload_is_rich_avatar,
    };
    use glide_theme::Color;

    let mut silhouette_bgra = vec![0u8; 96 * 96 * 4];
    Painter::fill_rounded_rect_over(&mut silhouette_bgra, 96, 96, 30, 30, 36, 36, 1, Color([1.0, 1.0, 1.0, 1.0]), 8.0);
    assert!(is_silhouette_bgra(&silhouette_bgra));
    let silhouette_png = glide_desktop::image::Image::from_bgra(96, 96, silhouette_bgra).unwrap().png().unwrap();
    assert!(!payload_is_rich_avatar(Some(&silhouette_png)));

    let mut avatar_bgra = vec![0u8; 96 * 96 * 4];
    Painter::fill_rounded_rect_over(&mut avatar_bgra, 96, 96, 8, 8, 80, 80, 1, Color([0.92, 0.45, 0.28, 1.0]), 40.0);
    Painter::fill_rounded_rect_over(&mut avatar_bgra, 96, 96, 28, 24, 40, 40, 1, Color([0.20, 0.68, 0.88, 1.0]), 20.0);
    assert!(!is_silhouette_bgra(&avatar_bgra));
    let avatar_png = glide_desktop::image::Image::from_bgra(96, 96, avatar_bgra).unwrap().png().unwrap();
    assert!(payload_is_rich_avatar(Some(&avatar_png)));
    // A flat-coloured avatar filling the square (letter-less placeholder, solid photo) is an
    // avatar too, not an app glyph; seen live with a real phone.
    let mut flat_bgra = vec![0u8; 96 * 96 * 4];
    Painter::fill_rounded_rect_over(&mut flat_bgra, 96, 96, 0, 0, 96, 96, 1, Color([0.9, 0.08, 0.12, 1.0]), 0.0);
    let flat_png = glide_desktop::image::Image::from_bgra(96, 96, flat_bgra).unwrap().png().unwrap();
    assert!(payload_is_rich_avatar(Some(&flat_png)));

    let mut active = HashMap::new();
    let mut history = HashMap::new();

    let summary_pkt = NetworkPacket::new(
        PACKET_TYPE_NOTIFICATION,
        json!({
            "id": "org.kde.kdeconnect_tp::tg-summary-1",
            "appName": "Telegram",
            "title": "Олена",
            "text": "Привіт з телефону!",
            "silent": true,
        }),
    );
    let first = handle_notification_packet_with_payload(
        "Pixel",
        &summary_pkt,
        Some(&silhouette_png),
        &mut active,
        &mut history,
    )
    .expect("summary packet");
    assert!(first.is_some());
    assert!(!active["tg-summary-1"].has_avatar);
    let summary_icon = active["tg-summary-1"].icon_path.clone().expect("summary icon");
    let summary_icon_bytes = std::fs::read(&summary_icon).expect("read summary icon");
    let summary_decoded = glide_paint::render_png(&summary_icon_bytes, 96).expect("decode summary icon");
    assert!(!is_silhouette_bgra(&summary_decoded), "rendered app fallback icon must not be a bare silhouette");

    let child_pkt = NetworkPacket::new(
        PACKET_TYPE_NOTIFICATION,
        json!({
            "id": "org.kde.kdeconnect_tp::tg-child-1",
            "appName": "Telegram",
            "title": "Олена",
            "text": "Привіт з телефону!",
            "requestReplyId": "reply-uuid-1",
            "silent": true,
        }),
    );
    let upgraded =
        handle_notification_packet_with_payload("Pixel", &child_pkt, Some(&avatar_png), &mut active, &mut history)
            .expect("child avatar packet");
    assert!(upgraded.is_some(), "child notification with rich avatar must upgrade existing summary notification");
    assert_eq!(active.len(), 1);
    assert!(active["tg-child-1"].has_avatar);
    assert_eq!(active["tg-child-1"].request_reply_id.as_deref(), Some("reply-uuid-1"));
    assert_ne!(active["tg-child-1"].icon_path.as_deref(), Some(summary_icon.as_str()));

    let avatar_icon = active["tg-child-1"].icon_path.clone().expect("avatar icon");
    let late_summary = handle_notification_packet_with_payload(
        "Pixel",
        &summary_pkt,
        Some(&silhouette_png),
        &mut active,
        &mut history,
    )
    .expect("late summary");
    assert!(late_summary.is_none());
    assert!(active["tg-child-1"].has_avatar);
    assert_eq!(active["tg-child-1"].icon_path.as_deref(), Some(avatar_icon.as_str()));
}

#[test]
fn avatar_classification_distinguishes_stencils_from_all_avatars() {
    use glide_paint::Painter;
    use glide_phone::plugins::notifications::{is_silhouette_bgra, payload_is_rich_avatar};
    use glide_theme::Color;

    let mut plane_stencil = vec![0u8; 96 * 96 * 4];
    Painter::fill_rounded_rect_over(&mut plane_stencil, 96, 96, 30, 30, 36, 36, 1, Color([1.0, 1.0, 1.0, 1.0]), 8.0);
    assert!(is_silhouette_bgra(&plane_stencil));
    let plane_png = glide_desktop::image::Image::from_bgra(96, 96, plane_stencil).unwrap().png().unwrap();
    assert!(!payload_is_rich_avatar(Some(&plane_png)));

    let mut grey_stencil = vec![0u8; 96 * 96 * 4];
    Painter::fill_rounded_rect_over(&mut grey_stencil, 96, 96, 28, 28, 40, 40, 1, Color([0.65, 0.65, 0.65, 1.0]), 6.0);
    assert!(is_silhouette_bgra(&grey_stencil));

    let mut circular_photo = vec![0u8; 96 * 96 * 4];
    Painter::fill_rounded_rect_over(&mut circular_photo, 96, 96, 6, 6, 84, 84, 1, Color([0.22, 0.44, 0.88, 1.0]), 42.0);
    Painter::fill_rounded_rect_over(
        &mut circular_photo,
        96,
        96,
        20,
        20,
        48,
        48,
        1,
        Color([0.94, 0.72, 0.55, 1.0]),
        24.0,
    );
    assert!(!is_silhouette_bgra(&circular_photo));
    let photo_png = glide_desktop::image::Image::from_bgra(96, 96, circular_photo).unwrap().png().unwrap();
    assert!(payload_is_rich_avatar(Some(&photo_png)));

    let mut dark_photo = vec![0u8; 96 * 96 * 4];
    Painter::fill_rounded_rect_over(&mut dark_photo, 96, 96, 8, 8, 80, 80, 1, Color([0.10, 0.12, 0.18, 1.0]), 40.0);
    Painter::fill_rounded_rect_over(&mut dark_photo, 96, 96, 30, 24, 36, 36, 1, Color([0.30, 0.24, 0.20, 1.0]), 18.0);
    assert!(!is_silhouette_bgra(&dark_photo));
    let dark_png = glide_desktop::image::Image::from_bgra(96, 96, dark_photo).unwrap().png().unwrap();
    assert!(payload_is_rich_avatar(Some(&dark_png)));

    let mut whatsapp_default = vec![0u8; 96 * 96 * 4];
    Painter::fill_rounded_rect_over(
        &mut whatsapp_default,
        96,
        96,
        6,
        6,
        84,
        84,
        1,
        Color([0.38, 0.46, 0.50, 1.0]),
        42.0,
    );
    Painter::fill_rounded_rect_over(
        &mut whatsapp_default,
        96,
        96,
        28,
        24,
        40,
        40,
        1,
        Color([0.81, 0.85, 0.86, 1.0]),
        20.0,
    );
    assert!(!is_silhouette_bgra(&whatsapp_default));
    let wa_png = glide_desktop::image::Image::from_bgra(96, 96, whatsapp_default).unwrap().png().unwrap();
    assert!(payload_is_rich_avatar(Some(&wa_png)));

    let mut telegram_monogram = vec![0u8; 96 * 96 * 4];
    Painter::fill_rounded_rect_over(
        &mut telegram_monogram,
        96,
        96,
        6,
        6,
        84,
        84,
        1,
        Color([0.14, 0.51, 0.80, 1.0]),
        42.0,
    );
    Painter::fill_rounded_rect_over(
        &mut telegram_monogram,
        96,
        96,
        34,
        32,
        28,
        30,
        1,
        Color([1.0, 1.0, 1.0, 1.0]),
        4.0,
    );
    assert!(!is_silhouette_bgra(&telegram_monogram));
    let tg_png = glide_desktop::image::Image::from_bgra(96, 96, telegram_monogram).unwrap().png().unwrap();
    assert!(payload_is_rich_avatar(Some(&tg_png)));
}

#[test]
fn whatsapp_group_summary_and_child_notification_merging() {
    use glide_paint::Painter;
    use glide_phone::plugins::notifications::handle_notification_packet_with_payload;
    use glide_theme::Color;

    let mut avatar_bgra = vec![0u8; 96 * 96 * 4];
    Painter::fill_rounded_rect_over(&mut avatar_bgra, 96, 96, 6, 6, 84, 84, 1, Color([0.15, 0.83, 0.40, 1.0]), 42.0);
    Painter::fill_rounded_rect_over(&mut avatar_bgra, 96, 96, 24, 24, 48, 48, 1, Color([0.94, 0.72, 0.55, 1.0]), 24.0);
    let avatar_png = glide_desktop::image::Image::from_bgra(96, 96, avatar_bgra).unwrap().png().unwrap();

    let mut active = HashMap::new();
    let mut history = HashMap::new();

    let group_summary = NetworkPacket::new(
        PACKET_TYPE_NOTIFICATION,
        json!({
            "id": "org.kde.kdeconnect_tp::0|com.whatsapp|1|null|12345@s.whatsapp.net",
            "appName": "WhatsApp",
            "title": "WhatsApp",
            "text": "2 new messages",
            "silent": true,
        }),
    );

    let summary_ev = handle_notification_packet_with_payload("Pixel", &group_summary, None, &mut active, &mut history)
        .expect("summary event");
    assert!(summary_ev.is_some());
    assert_eq!(active.len(), 1);
    let summary_key = "0|com.whatsapp|1|null|12345@s.whatsapp.net";
    let child_key = "0|com.whatsapp|1|12345@s.whatsapp.net";
    assert!(!active[summary_key].has_avatar);

    let child_msg = NetworkPacket::new(
        PACKET_TYPE_NOTIFICATION,
        json!({
            "id": "org.kde.kdeconnect_tp::0|com.whatsapp|1|12345@s.whatsapp.net",
            "appName": "WhatsApp",
            "title": "Mary",
            "text": "Hello, how are you?",
            "requestReplyId": "reply-wa-1",
            "actions": ["Mark as read"],
            "silent": false,
        }),
    );

    let child_ev =
        handle_notification_packet_with_payload("Pixel", &child_msg, Some(&avatar_png), &mut active, &mut history)
            .expect("child event");
    assert!(child_ev.is_some());
    assert_eq!(active.len(), 1);
    assert!(active[child_key].has_avatar);
    assert_eq!(active[child_key].title, "Mary");
    assert_eq!(active[child_key].body, "Hello, how are you?");
    assert_eq!(active[child_key].request_reply_id.as_deref(), Some("reply-wa-1"));
    assert_eq!(active[child_key].actions, vec!["Mark as read".to_string()]);

    let late_summary =
        handle_notification_packet_with_payload("Pixel", &group_summary, None, &mut active, &mut history)
            .expect("late summary");
    assert!(late_summary.is_none());
    assert_eq!(active.len(), 1);
    assert!(active[child_key].has_avatar);
    assert_eq!(active[child_key].title, "Mary");
}

#[test]
fn payload_hash_caches_and_reuses_raw_payload_when_payload_png_omitted() {
    use glide_paint::Painter;
    use glide_phone::plugins::notifications::handle_notification_packet_with_payload;
    use glide_theme::Color;

    let mut avatar_bgra = vec![0u8; 96 * 96 * 4];
    Painter::fill_rounded_rect_over(&mut avatar_bgra, 96, 96, 6, 6, 84, 84, 1, Color([0.80, 0.20, 0.30, 1.0]), 42.0);
    Painter::fill_rounded_rect_over(&mut avatar_bgra, 96, 96, 26, 26, 44, 44, 1, Color([0.96, 0.75, 0.50, 1.0]), 22.0);
    let avatar_png = glide_desktop::image::Image::from_bgra(96, 96, avatar_bgra).unwrap().png().unwrap();

    let mut active = HashMap::new();
    let mut history = HashMap::new();

    let pkt1 = NetworkPacket::new(
        PACKET_TYPE_NOTIFICATION,
        json!({
            "id": "org.kde.kdeconnect_tp::cache-notif-1",
            "appName": "Signal",
            "title": "David",
            "text": "Message one",
            "payloadHash": "testuniquehash12345",
        }),
    );
    let ev1 = handle_notification_packet_with_payload("Pixel", &pkt1, Some(&avatar_png), &mut active, &mut history)
        .expect("packet 1");
    assert!(ev1.is_some());
    assert!(active["cache-notif-1"].has_avatar);
    let cached_icon_path = active["cache-notif-1"].icon_path.clone().expect("icon path");

    let pkt2 = NetworkPacket::new(
        PACKET_TYPE_NOTIFICATION,
        json!({
            "id": "org.kde.kdeconnect_tp::cache-notif-2",
            "appName": "Signal",
            "title": "David",
            "text": "Message two",
            "payloadHash": "testuniquehash12345",
        }),
    );
    let ev2 =
        handle_notification_packet_with_payload("Pixel", &pkt2, None, &mut active, &mut history).expect("packet 2");
    assert!(ev2.is_some());
    assert!(active["cache-notif-2"].has_avatar);
    assert_eq!(active["cache-notif-2"].icon_path.as_deref(), Some(cached_icon_path.as_str()));
}

#[test]
fn notification_outgoing_packets() {
    let reply = create_reply_packet("reply-1", "Thanks!");
    assert_eq!(reply.body["requestReplyId"], "reply-1");
    assert_eq!(reply.body["message"], "Thanks!");

    let action = create_action_packet("act-1", "Archive");
    assert_eq!(action.body["key"], "act-1");
    assert_eq!(action.body["action"], "Archive");

    let req = create_request_packet();
    assert_eq!(req.body["request"], true);
}

#[test]
fn find_my_phone_packet() {
    let pkt = create_ring_packet();
    assert_eq!(pkt.packet_type, PACKET_TYPE_FINDMYPHONE_REQUEST);
}

#[test]
fn a_flood_of_made_up_devices_cannot_grow_the_device_list_without_bound() {
    use glide_phone::config::PairedDevice;
    use glide_phone::state::MAX_KNOWN_DEVICES;
    let cert = IdentityCert::generate("local_1234567890123456789012345678").expect("cert");
    let paired = PairedDevice {
        id: "paired_phone".to_string(),
        name: "Pixel".to_string(),
        fingerprint: "ab".to_string(),
        last_seen: None,
    };
    let config = PhoneConfig {
        device_id: "local_1234567890123456789012345678".to_string(),
        device_name: "Laptop".to_string(),
        cert_pem: cert.cert_pem.clone(),
        key_pem: cert.key_pem.clone(),
        cert_der: cert.cert_der.clone(),
        key_der: cert.key_der.clone(),
        paired_devices: HashMap::from([(paired.id.clone(), paired)]),
        config_path: None,
    };
    let mut manager = PhoneManager::new(config, cert);
    let admitted = (0..MAX_KNOWN_DEVICES * 4)
        .filter(|index| manager.register_discovered(format!("fake_{index}"), "Fake", DeviceType::Phone))
        .count();
    assert_eq!(manager.devices.len(), MAX_KNOWN_DEVICES);
    assert_eq!(admitted, MAX_KNOWN_DEVICES - 1, "the paired phone holds one place");
    assert!(manager.register_discovered("fake_0".to_string(), "Renamed", DeviceType::Phone));
    assert!(manager.register_discovered("paired_phone".to_string(), "Pixel", DeviceType::Phone));
}

#[test]
fn a_name_from_the_network_is_shown_as_one_short_line() {
    use glide_phone::state::MAX_DEVICE_NAME_CHARS;
    let cert = IdentityCert::generate("local_1234567890123456789012345678").expect("cert");
    let mut manager = PhoneManager::new(local_config(&cert, Vec::new()), cert);

    assert!(manager.register_discovered("phone_a".to_string(), " Pixel\n9\u{7}\tPro ", DeviceType::Phone));
    assert_eq!(manager.devices["phone_a"].name, "Pixel 9 Pro");

    assert!(manager.register_discovered("phone_b".to_string(), &"я".repeat(5000), DeviceType::Phone));
    assert_eq!(manager.devices["phone_b"].name.chars().count(), MAX_DEVICE_NAME_CHARS);

    assert!(manager.register_discovered("phone_c".to_string(), "\n\n", DeviceType::Phone));
    assert_eq!(manager.devices["phone_c"].name, "Device");

    for id in ["", "two words", "line\nbreak", &"x".repeat(4096)] {
        assert!(!manager.register_discovered(id.to_string(), "Fake", DeviceType::Phone), "{id:?}");
    }
    assert_eq!(manager.devices.len(), 3);
}

fn local_config(cert: &IdentityCert, paired: Vec<glide_phone::config::PairedDevice>) -> PhoneConfig {
    PhoneConfig {
        device_id: "local_1234567890123456789012345678".to_string(),
        device_name: "Laptop".to_string(),
        cert_pem: cert.cert_pem.clone(),
        key_pem: cert.key_pem.clone(),
        cert_der: cert.cert_der.clone(),
        key_der: cert.key_der.clone(),
        paired_devices: paired.into_iter().map(|device| (device.id.clone(), device)).collect(),
        config_path: None,
    }
}

#[test]
fn a_phone_saved_as_paired_without_its_certificate_is_not_trusted() {
    use glide_phone::config::PairedDevice;
    let cert = IdentityCert::generate("local_1234567890123456789012345678").expect("cert");
    let paired = |id: &str, fingerprint: &str| PairedDevice {
        id: id.to_string(),
        name: "Pixel".to_string(),
        fingerprint: fingerprint.to_string(),
        last_seen: None,
    };
    let mut manager = PhoneManager::new(local_config(&cert, vec![paired("pinned", "AA"), paired("blank", "")]), cert);
    assert_eq!(manager.devices["pinned"].pair_state, PairState::Paired);
    assert!(!manager.devices.contains_key("blank") && !manager.config.paired_devices.contains_key("blank"));

    manager.register_discovered("blank".to_string(), "Pixel", DeviceType::Phone);
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
    manager.register_connection("blank".to_string(), sender, Some("EE".to_string()));
    assert_eq!(manager.devices["blank"].pair_state, PairState::Unpaired, "any certificate used to pass as paired");
    let notification = NetworkPacket::new(PACKET_TYPE_NOTIFICATION, json!({"id": "n", "appName": "A", "title": "T"}));
    manager.handle_packet("blank", &notification).expect("handled");
    assert!(manager.devices["blank"].notifications.is_empty());
}

#[test]
fn a_device_that_only_finished_the_handshake_is_sent_nothing_but_pairing() {
    let cert = IdentityCert::generate("local_1234567890123456789012345678").expect("cert");
    let mut manager = PhoneManager::new(local_config(&cert, Vec::new()), cert);
    manager.register_discovered("stranger".to_string(), "Nearby", DeviceType::Phone);
    let (sender, mut sent) = tokio::sync::mpsc::unbounded_channel();
    manager.register_connection("stranger".to_string(), sender, Some("AA".to_string()));

    assert!(manager.set_clipboard("stranger", "hunter2").is_err(), "the clipboard stays on this machine");
    assert!(manager.share_text("stranger", "a note").is_err());
    assert!(manager.share_url("stranger", "https://example.com/private").is_err());
    assert!(manager.ring_phone("stranger").is_err());
    let _ = manager.reply_notification("stranger", "reply-1", "on my way");
    let _ = manager.trigger_notification_action("stranger", "key", "Open");
    assert!(sent.try_recv().is_err(), "nothing went out to an unpaired device");
    assert_eq!(manager.clipboard_text(), None);

    manager.accept_pair("stranger", String::new()).expect("a pair request is still sent");
    assert_eq!(sent.try_recv().expect("the request").packet_type, PACKET_TYPE_PAIR);
    manager.handle_packet("stranger", &PairBody::accept().to_packet().unwrap()).expect("accepted");
    while sent.try_recv().is_ok() {}
    manager.set_clipboard("stranger", "now shared").expect("a paired phone gets the clipboard");
    assert_eq!(sent.try_recv().expect("the clipboard").packet_type, PACKET_TYPE_CLIPBOARD);
}

#[test]
fn a_phone_that_still_thinks_it_is_paired_is_told_once_per_link() {
    let cert = IdentityCert::generate("local_1234567890123456789012345678").expect("cert");
    let mut manager = PhoneManager::new(local_config(&cert, Vec::new()), cert);
    manager.register_discovered("phone".into(), "Pixel", DeviceType::Phone);
    let battery = NetworkPacket::new(PACKET_TYPE_BATTERY, json!({ "currentCharge": 50, "isCharging": false }));
    let pairs = |answer: Option<NetworkPacket>| answer.map(|packet| PairBody::from_packet(&packet).unwrap().pair);
    for _ in 0..2 {
        let (sender, _received) = tokio::sync::mpsc::unbounded_channel();
        manager.register_connection("phone".into(), sender, Some("AA".into()));
        assert_eq!(pairs(manager.handle_packet("phone", &battery).unwrap()), Some(false));
        assert_eq!(pairs(manager.handle_packet("phone", &battery).unwrap()), None);
    }
    let (sender, _received) = tokio::sync::mpsc::unbounded_channel();
    manager.register_connection("phone".into(), sender, Some("AA".into()));
    manager.accept_pair("phone", String::new()).unwrap();
    assert_eq!(pairs(manager.handle_packet("phone", &battery).unwrap()), None, "the pairing under way goes on");
}

#[test]
fn a_phone_that_announces_itself_over_a_link_it_may_have_lost_is_answered() {
    let cert = IdentityCert::generate("local_1234567890123456789012345678").expect("cert");
    let mut manager = PhoneManager::new(local_config(&cert, Vec::new()), cert);
    manager.register_discovered("phone".into(), "Pixel", DeviceType::Phone);
    assert!(manager.answers_announcement("phone", true), "not connected yet");
    let (sender, _received) = tokio::sync::mpsc::unbounded_channel();
    manager.register_connection("phone".into(), sender, Some("AA".into()));
    assert!(!manager.answers_announcement("phone", false), "KDE Connect would open a second link each time");
    assert!(manager.answers_announcement("phone", true), "its old link may be dead");
    assert!(!manager.answers_announcement("phone", true), "a live phone answers back, and that ends there");
    let (sender, _received) = tokio::sync::mpsc::unbounded_channel();
    manager.register_connection("phone".into(), sender, Some("AA".into()));
    assert!(manager.answers_announcement("phone", true));
}

#[test]
fn a_paired_phone_that_asks_to_pair_again_lost_the_old_pairing() {
    for explicit in [false, true] {
        let local = IdentityCert::generate("local").unwrap();
        let phone = IdentityCert::generate("phone").unwrap();
        let mut manager = PhoneManager::new(local_config(&local, Vec::new()), local);
        manager.register_discovered("phone".into(), "Phone", DeviceType::Phone);
        manager.accept_pair("phone", phone.fingerprint.clone()).unwrap();
        let (sender, _received) = tokio::sync::mpsc::unbounded_channel();
        manager.register_connection("phone".into(), sender, Some(phone.fingerprint.clone()));
        manager.set_peer_certificate("phone", phone.cert_der.clone());
        manager.set_explicit_pairing("phone", explicit);
        manager.handle_packet("phone", &PairBody::accept().to_packet().unwrap()).unwrap();
        assert_eq!(manager.devices["phone"].pair_state, PairState::Paired, "a late confirmation changes nothing");
        let request = PairBody { pair_id: Some(42), ..PairBody::request() }.to_packet().unwrap();
        manager.handle_packet("phone", &request).unwrap();
        assert_eq!(manager.devices["phone"].pair_state, PairState::RequestedByPeer);
        assert!(manager.config.paired_devices.is_empty(), "it has to be confirmed again");
    }
}

#[tokio::test]
async fn work_for_the_phones_runs_only_while_one_is_here() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static RUNNING: AtomicUsize = AtomicUsize::new(0);
    struct Running;
    impl Drop for Running {
        fn drop(&mut self) {
            RUNNING.fetch_sub(1, Ordering::SeqCst);
        }
    }
    let settled = async |expected| {
        for _ in 0..200 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            if RUNNING.load(Ordering::SeqCst) == expected {
                return true;
            }
        }
        false
    };
    let cert = IdentityCert::generate("local_1234567890123456789012345678").expect("cert");
    let manager = std::sync::Arc::new(tokio::sync::Mutex::new(PhoneManager::new(local_config(&cert, vec![]), cert)));
    tokio::spawn(glide_phone::state::run_while(manager.clone(), PhoneManager::has_paired_connection, || async {
        RUNNING.fetch_add(1, Ordering::SeqCst);
        let _running = Running;
        std::future::pending::<()>().await;
    }));
    let changed = manager.lock().await.notify.clone();
    let seen = changed.notified();
    tokio::pin!(seen);
    seen.as_mut().enable();
    manager.lock().await.register_discovered("phone".into(), "Phone", DeviceType::Phone);
    tokio::time::timeout(std::time::Duration::from_secs(1), seen).await.expect("a new phone is a change");
    for _ in 0..2 {
        let (sender, _received) = tokio::sync::mpsc::unbounded_channel();
        let own = sender.downgrade();
        manager.lock().await.register_connection("phone".into(), sender, Some("AA".into()));
        manager.lock().await.accept_pair("phone", "AA".into()).unwrap();
        assert!(settled(1).await, "a paired phone came");
        manager.lock().await.unregister_connection("phone", &own);
        assert!(settled(0).await, "it left");
    }
}

#[test]
fn a_certificate_that_changes_while_pairing_starts_the_pairing_over() {
    let cert = IdentityCert::generate("local_1234567890123456789012345678").expect("cert");
    let mut manager = PhoneManager::new(local_config(&cert, Vec::new()), cert);
    manager.register_discovered("phone_1".to_string(), "Pixel", DeviceType::Phone);
    let (shown, _shown_receiver) = tokio::sync::mpsc::unbounded_channel();
    manager.register_connection("phone_1".to_string(), shown, Some("AA".to_string()));
    manager.accept_pair("phone_1", String::new()).expect("requested");
    assert_eq!(manager.devices["phone_1"].pair_state, PairState::RequestedByLocal);
    assert!(manager.presents("phone_1", Some("AA")) && !manager.presents("phone_1", Some("EE")));
    assert!(!manager.presents("phone_1", None) && !manager.presents("unknown", Some("AA")));

    let (impostor, _impostor_receiver) = tokio::sync::mpsc::unbounded_channel();
    manager.register_connection("phone_1".to_string(), impostor, Some("EE".to_string()));
    assert_eq!(manager.devices["phone_1"].pair_state, PairState::Unpaired);
    manager.handle_packet("phone_1", &PairBody::accept().to_packet().unwrap()).expect("handled");
    assert!(manager.config.paired_devices.is_empty(), "the swapped certificate is never pinned by the old request");
}

#[test]
fn glide_pairing_waits_for_both_confirmations_in_either_order() {
    for phone_first in [false, true] {
        let local = IdentityCert::generate("local").unwrap();
        let phone = IdentityCert::generate("phone").unwrap();
        let mut manager = PhoneManager::new(local_config(&local, Vec::new()), local);
        manager.register_discovered("phone".into(), "Phone", DeviceType::Phone);
        let (sender, mut received) = tokio::sync::mpsc::unbounded_channel();
        manager.register_connection("phone".into(), sender, Some(phone.fingerprint.clone()));
        manager.set_peer_certificate("phone", phone.cert_der.clone());
        manager.set_explicit_pairing("phone", true);
        let request = PairBody { pair_id: Some(42), ..PairBody::request() }.to_packet().unwrap();
        let confirmation = PairBody { pair_id: Some(42), ..PairBody::accept() }.to_packet().unwrap();
        manager.handle_packet("phone", &request).unwrap();
        assert_eq!(manager.devices["phone"].pair_state, PairState::RequestedByPeer);
        assert!(manager.sorted_cards()[0].verification_code.is_some());
        if phone_first {
            manager.handle_packet("phone", &confirmation).unwrap();
        } else {
            manager.accept_pair("phone", String::new()).unwrap();
            assert!(PairBody::from_packet(&received.try_recv().unwrap()).unwrap().pair);
        }
        assert!(!manager.config.paired_devices.contains_key("phone"), "one confirmation must not pair");
        if phone_first {
            manager.accept_pair("phone", String::new()).unwrap();
        } else {
            manager.handle_packet("phone", &confirmation).unwrap();
        }
        assert_eq!(manager.devices["phone"].pair_state, PairState::Paired);
        assert_eq!(manager.config.paired_devices["phone"].fingerprint, phone.fingerprint);
    }
}

#[test]
fn locally_initiated_glide_pairing_requires_separate_confirmation() {
    let local = IdentityCert::generate("local").unwrap();
    let phone = IdentityCert::generate("phone").unwrap();
    let mut manager = PhoneManager::new(local_config(&local, Vec::new()), local);
    manager.register_discovered("phone".into(), "Phone", DeviceType::Phone);
    let (sender, mut received) = tokio::sync::mpsc::unbounded_channel();
    manager.register_connection("phone".into(), sender, Some(phone.fingerprint.clone()));
    manager.set_peer_certificate("phone", phone.cert_der);
    manager.set_explicit_pairing("phone", true);
    manager.accept_pair("phone", String::new()).unwrap();
    let request = PairBody::from_packet(&received.try_recv().unwrap()).unwrap();
    assert!(request.timestamp.is_some());
    let response = PairBody { pair_id: request.pair_id, ..PairBody::accept() }.to_packet().unwrap();
    manager.handle_packet("phone", &response).unwrap();
    assert_eq!(manager.devices["phone"].pair_state, PairState::RequestedByLocal);
    assert!(!manager.config.paired_devices.contains_key("phone"));
    manager.accept_pair("phone", String::new()).unwrap();
    assert_eq!(manager.devices["phone"].pair_state, PairState::Paired);
}

#[test]
fn outdated_glide_phone_cannot_be_newly_paired() {
    let cert = IdentityCert::generate("local").unwrap();
    let mut manager = PhoneManager::new(local_config(&cert, Vec::new()), cert);
    manager.register_discovered("phone".into(), "Phone", DeviceType::Phone);
    let (sender, mut received) = tokio::sync::mpsc::unbounded_channel();
    manager.register_connection("phone".into(), sender, Some("fingerprint".into()));
    manager.set_outdated_glide_peer("phone", true);
    assert!(manager.accept_pair("phone", String::new()).is_err());
    manager.handle_packet("phone", &PairBody::request().to_packet().unwrap()).unwrap();
    assert!(!PairBody::from_packet(&received.try_recv().unwrap()).unwrap().pair);
    assert_eq!(manager.devices["phone"].pair_state, PairState::Unpaired);
    assert!(manager.config.paired_devices.is_empty());
}

#[test]
fn discovery_expiry_keeps_paired_and_connected_devices() {
    let cert = IdentityCert::generate("local").unwrap();
    let mut manager = PhoneManager::new(local_config(&cert, Vec::new()), cert);
    for id in ["offline", "connected", "paired"] {
        manager.register_discovered(id.into(), id, DeviceType::Phone);
    }
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
    manager.register_connection("connected".into(), sender, Some("fingerprint".into()));
    manager.accept_pair("paired", "fingerprint".into()).unwrap();
    manager.expire_discovered(std::time::Duration::ZERO);
    assert!(!manager.devices.contains_key("offline"));
    assert!(manager.devices.contains_key("connected"));
    assert!(manager.devices.contains_key("paired"));
    assert!(manager.config.paired_devices.contains_key("paired"));
}

#[test]
fn forgotten_offline_device_without_discovery_is_expired() {
    use glide_phone::config::PairedDevice;
    let cert = IdentityCert::generate("local").unwrap();
    let saved =
        PairedDevice { id: "old".into(), name: "Old phone".into(), fingerprint: "fingerprint".into(), last_seen: None };
    let mut manager = PhoneManager::new(local_config(&cert, vec![saved]), cert);
    manager.reject_pair("old").unwrap();
    manager.expire_discovered(std::time::Duration::from_mins(1));
    assert!(!manager.devices.contains_key("old"));
}

#[test]
fn changed_certificate_invalidates_both_explicit_confirmations() {
    let local = IdentityCert::generate("local").unwrap();
    let phone = IdentityCert::generate("phone").unwrap();
    let replacement = IdentityCert::generate("replacement").unwrap();
    let mut manager = PhoneManager::new(local_config(&local, Vec::new()), local);
    manager.register_discovered("phone".into(), "Phone", DeviceType::Phone);
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
    manager.register_connection("phone".into(), sender, Some(phone.fingerprint.clone()));
    manager.set_peer_certificate("phone", phone.cert_der);
    manager.set_explicit_pairing("phone", true);
    let request = manager.accept_pair("phone", String::new()).unwrap();
    manager.accept_pair("phone", String::new()).unwrap();
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
    manager.register_connection("phone".into(), sender, Some(replacement.fingerprint));
    manager.set_peer_certificate("phone", replacement.cert_der);
    let old_id = PairBody::from_packet(&request).unwrap().pair_id;
    manager.handle_packet("phone", &PairBody { pair_id: old_id, ..PairBody::accept() }.to_packet().unwrap()).unwrap();
    assert_eq!(manager.devices["phone"].pair_state, PairState::Unpaired);
    assert!(!manager.config.paired_devices.contains_key("phone"));
}

#[test]
fn replaced_connection_cannot_process_packets() {
    let local = IdentityCert::generate("local").unwrap();
    let mut manager = PhoneManager::new(local_config(&local, Vec::new()), local);
    manager.register_discovered("phone".into(), "Phone", DeviceType::Phone);
    let (old, _old_receiver) = tokio::sync::mpsc::unbounded_channel();
    let old_sender = old.downgrade();
    manager.register_connection("phone".into(), old, Some("same certificate".into()));
    let (new, _new_receiver) = tokio::sync::mpsc::unbounded_channel();
    let new_sender = new.downgrade();
    manager.register_connection("phone".into(), new, Some("same certificate".into()));
    assert!(!manager.owns_connection("phone", &old_sender));
    assert!(manager.owns_connection("phone", &new_sender));
    manager.unregister_connection("phone", &old_sender);
    assert!(manager.is_connected("phone"));
}

#[test]
fn delayed_responses_do_not_confirm_or_cancel_a_new_pairing_attempt() {
    let local = IdentityCert::generate("local").unwrap();
    let phone = IdentityCert::generate("phone").unwrap();
    let mut manager = PhoneManager::new(local_config(&local, Vec::new()), local);
    manager.register_discovered("phone".into(), "Phone", DeviceType::Phone);
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
    manager.register_connection("phone".into(), sender, Some(phone.fingerprint));
    manager.set_peer_certificate("phone", phone.cert_der);
    manager.set_explicit_pairing("phone", true);
    let old = PairBody::from_packet(&manager.accept_pair("phone", String::new()).unwrap()).unwrap().pair_id;
    manager.reject_pair("phone").unwrap();
    let current = PairBody::from_packet(&manager.accept_pair("phone", String::new()).unwrap()).unwrap().pair_id;
    assert_ne!(old, current);
    manager.accept_pair("phone", String::new()).unwrap();
    for response in [PairBody::accept(), PairBody::reject()] {
        manager.handle_packet("phone", &PairBody { pair_id: old, ..response }.to_packet().unwrap()).unwrap();
        assert_eq!(manager.devices["phone"].pair_state, PairState::RequestedByLocal);
    }
    manager.handle_packet("phone", &PairBody { pair_id: current, ..PairBody::accept() }.to_packet().unwrap()).unwrap();
    assert_eq!(manager.devices["phone"].pair_state, PairState::Paired);
}

#[test]
fn pairing_is_rejected_if_it_cannot_be_saved() {
    let local = IdentityCert::generate("local").unwrap();
    let phone = IdentityCert::generate("phone").unwrap();
    let mut config = local_config(&local, Vec::new());
    config.config_path = Some("/dev/null/phone.json".into());
    let mut manager = PhoneManager::new(config, local);
    manager.register_discovered("phone".into(), "Phone", DeviceType::Phone);
    let (sender, mut received) = tokio::sync::mpsc::unbounded_channel();
    manager.register_connection("phone".into(), sender, Some(phone.fingerprint));
    manager.set_peer_certificate("phone", phone.cert_der);
    manager.set_explicit_pairing("phone", true);
    manager
        .handle_packet("phone", &PairBody { pair_id: Some(42), ..PairBody::request() }.to_packet().unwrap())
        .unwrap();
    manager.handle_packet("phone", &PairBody { pair_id: Some(42), ..PairBody::accept() }.to_packet().unwrap()).unwrap();
    assert!(manager.accept_pair("phone", String::new()).is_err());
    assert_eq!(manager.devices["phone"].pair_state, PairState::Unpaired);
    assert!(!manager.config.paired_devices.contains_key("phone"));
    assert!(PairBody::from_packet(&received.try_recv().unwrap()).unwrap().pair);
    assert!(!PairBody::from_packet(&received.try_recv().unwrap()).unwrap().pair);
}

#[test]
fn phone_manager_pairing_and_state() {
    let cert = IdentityCert::generate("local_1234567890123456789012345678").expect("cert");
    let mut manager = PhoneManager::new(local_config(&cert, Vec::new()), cert);
    manager.register_discovered("phone_1".to_string(), "Pixel", DeviceType::Phone);

    let dev = manager.devices.get("phone_1").expect("device exists");
    assert_eq!(dev.pair_state, PairState::Unpaired);
    let unpaired_presenter = NetworkPacket::new("kdeconnect.mousepad.request", json!({"specialKey": 9}));
    manager.handle_packet("phone_1", &unpaired_presenter).unwrap();
    assert_eq!(manager.take_presenter_event(), None);

    let unsolicited = PairBody::accept().to_packet().unwrap();
    manager.handle_packet("phone_1", &unsolicited).unwrap();
    assert_eq!(manager.devices["phone_1"].pair_state, PairState::Unpaired);

    let _req_pkt = manager.accept_pair("phone_1", String::new()).expect("request pair from local");
    assert_eq!(manager.devices["phone_1"].pair_state, PairState::RequestedByLocal);

    let pair_req = NetworkPacket::new(PACKET_TYPE_PAIR, json!({ "pair": true }));
    manager.handle_packet("phone_1", &pair_req).expect("handled");
    assert_eq!(
        manager.devices["phone_1"].pair_state,
        PairState::RequestedByLocal,
        "an acceptance before any certificate was seen pairs with nobody"
    );
    assert!(manager.config.paired_devices.is_empty());

    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    let old_sender = sender.downgrade();
    manager.register_connection("phone_1".to_string(), sender, Some("AA:BB:CC".to_string()));
    manager.send_pending_pair_request("phone_1");
    let pending = receiver.try_recv().expect("queued request sent on connection");
    assert!(PairBody::from_packet(&pending).unwrap().pair);

    let (replacement, _replacement_receiver) = tokio::sync::mpsc::unbounded_channel();
    let replacement_sender = replacement.downgrade();
    manager.register_connection("phone_1".to_string(), replacement, Some("AA:BB:CC".to_string()));
    manager.unregister_connection("phone_1", &old_sender);
    assert!(manager.is_connected("phone_1"));
    manager.unregister_connection("phone_1", &replacement_sender);
    assert!(!manager.is_connected("phone_1"));

    let _ = manager.handle_packet("phone_1", &pair_req).expect("handle pair");
    assert_eq!(manager.devices["phone_1"].pair_state, PairState::Unpaired);
    assert!(!manager.config.paired_devices.contains_key("phone_1"), "a disconnected request cannot be accepted");

    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
    manager.register_connection("phone_1".to_string(), sender, Some("AA:BB:CC".to_string()));
    manager.accept_pair("phone_1", String::new()).expect("request again");
    let _ = manager.handle_packet("phone_1", &pair_req).expect("handle pair");
    assert_eq!(manager.config.paired_devices["phone_1"].fingerprint, "AA:BB:CC");
    assert_eq!(manager.devices["phone_1"].pair_state, PairState::Paired);
    assert!(manager.config.paired_devices.contains_key("phone_1"));

    let _ = manager.reject_pair("phone_1").expect("reject pair");
    assert_eq!(manager.devices["phone_1"].pair_state, PairState::Unpaired);
    assert!(!manager.config.paired_devices.contains_key("phone_1"));

    let pair_req_from_peer = NetworkPacket::new(PACKET_TYPE_PAIR, json!({ "pair": true, "timestamp": 1_730_000_000 }));
    let _ = manager.handle_packet("phone_1", &pair_req_from_peer).expect("handle peer pair request");
    assert_eq!(manager.devices["phone_1"].pair_state, PairState::RequestedByPeer);

    let _accept_pkt = manager.accept_pair("phone_1", "AA:BB:CC".to_string()).expect("accept pair");
    assert_eq!(manager.devices["phone_1"].pair_state, PairState::Paired);
    assert_eq!(manager.config.paired_devices["phone_1"].fingerprint, "AA:BB:CC");

    manager.register_discovered("phone_2".to_string(), "Second", DeviceType::Phone);
    manager.accept_pair("phone_2", "CC:DD".to_string()).unwrap();
    let (first, _first_receiver) = tokio::sync::mpsc::unbounded_channel();
    let first_weak = first.downgrade();
    manager.register_connection("phone_1".to_string(), first, None);
    let (second, _second_receiver) = tokio::sync::mpsc::unbounded_channel();
    manager.register_connection("phone_2".to_string(), second, None);
    let first_move = NetworkPacket::new("kdeconnect.presenter", json!({"dx": 0.1, "dy": 0.0}));
    let second_move = NetworkPacket::new("kdeconnect.presenter", json!({"dx": 0.2, "dy": 0.0}));
    manager.handle_packet("phone_1", &first_move).unwrap();
    let (replacement, _replacement_receiver) = tokio::sync::mpsc::unbounded_channel();
    let replacement_weak = replacement.downgrade();
    manager.register_connection("phone_1".to_string(), replacement, None);
    manager.unregister_connection("phone_1", &first_weak);
    manager.handle_packet("phone_2", &second_move).unwrap();
    manager.handle_packet("phone_2", &second_move).unwrap();
    let next_slide = NetworkPacket::new("kdeconnect.mousepad.request", json!({"specialKey": 9}));
    manager.handle_packet("phone_2", &next_slide).unwrap();
    manager.handle_packet("phone_2", &second_move).unwrap();
    manager.unregister_connection("phone_1", &replacement_weak);
    assert_eq!(manager.take_presenter_event(), Some(glide_phone::PresenterEvent::Move { dx: 0.4, dy: 0.0 }));
    assert_eq!(manager.take_presenter_event(), Some(glide_phone::PresenterEvent::Key { code: 109, ctrl: false }));
    assert_eq!(manager.take_presenter_event(), Some(glide_phone::PresenterEvent::Move { dx: 0.2, dy: 0.0 }));
    assert_eq!(manager.take_presenter_event(), None);
    manager.handle_packet("phone_2", &next_slide).unwrap();
    manager.reject_pair("phone_2").unwrap();
    assert_eq!(manager.take_presenter_event(), None);
    manager.accept_pair("phone_2", "CC:DD".to_string()).unwrap();
    manager.handle_packet("phone_2", &next_slide).unwrap();
    manager.handle_packet("phone_2", &PairBody::reject().to_packet().unwrap()).unwrap();
    assert_eq!(manager.take_presenter_event(), None);

    let notif_pkt = NetworkPacket::new(
        PACKET_TYPE_NOTIFICATION,
        json!({
            "id": "notif-99",
            "appName": "Telegram",
            "title": "Bob",
            "text": "Hi!",
        }),
    );
    let _ = manager.handle_packet("phone_1", &notif_pkt).expect("add notif");
    assert!(manager.devices["phone_1"].notifications.contains_key("notif-99"));

    let dismiss_pkt = manager.dismiss_notification("phone_1", "notif-99").expect("dismiss notif");
    assert_eq!(dismiss_pkt.body["cancel"], "notif-99");
    assert!(!manager.devices["phone_1"].notifications.contains_key("notif-99"));

    let ring_pkt = manager.ring_phone("phone_1").expect("ring phone");
    assert_eq!(ring_pkt.packet_type, PACKET_TYPE_FINDMYPHONE_REQUEST);
}

#[test]
fn config_persists_certificate_and_device_id() {
    let temp_path = std::env::temp_dir().join(format!("glide_phone_test_{}.json", std::process::id()));
    let _ = std::fs::remove_file(&temp_path);

    let (mut cfg1, cert1) = PhoneConfig::load_or_generate(&temp_path).expect("generate config");
    assert_eq!(cfg1.device_id.len(), 32);
    assert!(!cfg1.cert_der.is_empty());
    assert!(!cfg1.key_der.is_empty());
    let expected_name = cfg1.device_name.clone();
    cfg1.device_name = "old name".to_string();
    cfg1.save(&temp_path).expect("save old name");

    let (cfg2, cert2) = PhoneConfig::load_or_generate(&temp_path).expect("reload config");
    assert_eq!(cfg1.device_id, cfg2.device_id);
    assert_eq!(cfg2.device_name, expected_name);
    let persisted: PhoneConfig =
        serde_json::from_str(&std::fs::read_to_string(&temp_path).expect("read config")).expect("parse config");
    assert_eq!(persisted.device_name, expected_name);
    assert_eq!(cert1.fingerprint, cert2.fingerprint);
    assert_eq!(cert1.cert_der, cert2.cert_der);
    assert_eq!(cert1.key_der, cert2.key_der);

    let _ = std::fs::remove_file(&temp_path);
}

#[tokio::test]
async fn phone_daemon_dbus_api() {
    use glide_phone::daemon::PhoneDaemon;
    use std::sync::Arc;
    use tokio::sync::Mutex;

    let cert = IdentityCert::generate("local_1234567890123456789012345678").expect("cert");
    let config = PhoneConfig {
        device_id: "local_1234567890123456789012345678".to_string(),
        device_name: "Laptop".to_string(),
        cert_pem: cert.cert_pem.clone(),
        key_pem: cert.key_pem.clone(),
        cert_der: cert.cert_der.clone(),
        key_der: cert.key_der.clone(),
        paired_devices: HashMap::new(),
        config_path: None,
    };

    let mut manager = PhoneManager::new(config, cert);
    manager.register_discovered("phone_1".to_string(), "Pixel", DeviceType::Phone);

    let shared = Arc::new(Mutex::new(manager));
    let daemon = PhoneDaemon::new(shared.clone());

    let json_list = daemon.list_devices_json().await;
    assert!(json_list.contains("Pixel"));

    {
        let mut mgr = shared.lock().await;
        let _ = mgr.accept_pair("phone_1", "FINGERPRINT".to_string());
        let notif_pkt = NetworkPacket::new(
            PACKET_TYPE_NOTIFICATION,
            serde_json::json!({
                "id": "notif-1",
                "appName": "Telegram",
                "title": "Alice",
                "text": "Hello",
            }),
        );
        let _ = mgr.handle_packet("phone_1", &notif_pkt);
    }

    assert!(daemon.clear_notifications("phone_1").await);
    assert!(!daemon.clear_notifications("phone_1").await);

    {
        let mut mgr = shared.lock().await;
        let packet = NetworkPacket::new("kdeconnect.mousepad.request", json!({"specialKey": 9}));
        mgr.handle_packet("phone_1", &packet).unwrap();
    }
    let event = daemon.take_presenter_event().await;
    assert_eq!(
        serde_json::from_str::<glide_phone::PresenterEvent>(&event).unwrap(),
        glide_phone::PresenterEvent::Key { code: 109, ctrl: false }
    );
    assert!(daemon.take_presenter_event().await.is_empty());

    if let Some(bus) = glide_app::test_bus::private_bus() {
        let server = zbus::connection::Builder::address(bus.address.as_str())
            .name("org.glide.Phone")
            .serve_at("/org/glide/Phone", PhoneDaemon::new(shared.clone()))
            .build()
            .await
            .unwrap();
        {
            let mut mgr = shared.lock().await;
            mgr.handle_packet("phone_1", &NetworkPacket::new("kdeconnect.presenter", json!({"dx": 0.25, "dy": -0.5})))
                .unwrap();
        }
        let client = zbus::connection::Builder::address(bus.address.as_str()).build().await.unwrap();
        let reply = client
            .call_method(
                Some("org.glide.Phone"),
                "/org/glide/Phone",
                Some("org.glide.Phone"),
                "TakePresenterEvent",
                &(),
            )
            .await
            .unwrap();
        let event: String = reply.body().deserialize().unwrap();
        assert_eq!(
            serde_json::from_str::<glide_phone::PresenterEvent>(&event).unwrap(),
            glide_phone::PresenterEvent::Move { dx: 0.25, dy: -0.5 }
        );
        drop(server);
    }

    {
        let mut mgr = shared.lock().await;
        let ring_req = NetworkPacket::new(PACKET_TYPE_FINDMYPHONE_REQUEST, serde_json::json!({}));
        let _ = mgr.handle_packet("phone_1", &ring_req);
    }

    assert!(daemon.is_ringing().await);
    let _ = daemon.stop_alarm("").await;
    assert!(!daemon.is_ringing().await);
}

#[tokio::test]
async fn tcp_tls_v8_role_inversion_handshake() {
    let cert_a = IdentityCert::generate("device_a_0123456789abcdef01234567").expect("cert a");
    let config_a = PhoneConfig {
        device_id: "device_a_0123456789abcdef01234567".to_string(),
        device_name: "Glide Desktop".to_string(),
        cert_pem: cert_a.cert_pem.clone(),
        key_pem: cert_a.key_pem.clone(),
        cert_der: cert_a.cert_der.clone(),
        key_der: cert_a.key_der.clone(),
        paired_devices: HashMap::new(),
        config_path: None,
    };

    let cert_b = IdentityCert::generate("device_b_0123456789abcdef01234567").expect("cert b");
    let fp_b = cert_b.fingerprint.clone();
    let config_b = PhoneConfig {
        device_id: "device_b_0123456789abcdef01234567".to_string(),
        device_name: "Pixel Phone".to_string(),
        cert_pem: cert_b.cert_pem.clone(),
        key_pem: cert_b.key_pem.clone(),
        cert_der: cert_b.cert_der.clone(),
        key_der: cert_b.key_der.clone(),
        paired_devices: HashMap::new(),
        config_path: None,
    };

    let (service_a, listener_a) = glide_phone::service::PhoneService::bind(config_a, cert_a).await.expect("bind a");
    let port_a = service_a.tcp_port();
    assert!(port_a >= 1716);
    let mgr_a = service_a.manager();

    let (service_b, _listener_b) = glide_phone::service::PhoneService::bind(config_b, cert_b).await.expect("bind b");
    let mgr_b = service_b.manager();

    tokio::spawn(async move {
        if let Ok((stream, addr)) = listener_a.accept().await {
            let _ = service_a.handle_incoming_connection(stream, addr).await;
        }
    });

    tokio::spawn(async move {
        let target: std::net::SocketAddr = format!("127.0.0.1:{port_a}").parse().unwrap();
        let _ = service_b.connect_to_peer(target, port_a, "device_a_0123456789abcdef01234567".to_string()).await;
    });

    for _ in 0..40 {
        {
            let guard_a = mgr_a.lock().await;
            let guard_b = mgr_b.lock().await;
            if guard_a.is_connected("device_b_0123456789abcdef01234567")
                && guard_b.is_connected("device_a_0123456789abcdef01234567")
            {
                assert_eq!(
                    guard_a.devices["device_b_0123456789abcdef01234567"].peer_fingerprint.as_deref(),
                    Some(fp_b.as_str())
                );
                return;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }

    panic!("TCP + inverted TLS handshake did not complete in time");
}

#[tokio::test]
async fn android_style_string_version_completes_incoming_handshake() {
    use glide_phone::link::framed::PacketStream;
    use std::sync::Arc;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpStream;
    use tokio_rustls::TlsAcceptor;

    let local_id = "desktop_0123456789abcdef01234567";
    let phone_id = "phone_0123456789abcdef0123456789";
    let desktop = IdentityCert::generate(local_id).unwrap();
    let phone = IdentityCert::generate(phone_id).unwrap();
    let config = PhoneConfig {
        device_id: local_id.to_string(),
        device_name: "Desktop".to_string(),
        cert_pem: desktop.cert_pem.clone(),
        key_pem: desktop.key_pem.clone(),
        cert_der: desktop.cert_der.clone(),
        key_der: desktop.key_der.clone(),
        paired_devices: HashMap::new(),
        config_path: None,
    };
    let (service, listener) = glide_phone::service::PhoneService::bind(config, desktop).await.unwrap();
    let manager = service.manager();
    let address = format!("127.0.0.1:{}", service.tcp_port());
    let task = tokio::spawn(async move {
        let (stream, addr) = listener.accept().await.unwrap();
        service.handle_incoming_connection(stream, addr).await
    });
    let mut stream = TcpStream::connect(address).await.unwrap();
    let initial = NetworkPacket::new(
        "kdeconnect.identity",
        json!({"deviceId": phone_id, "deviceName": "Pixel", "protocolVersion": 8,
            "targetDeviceId": local_id, "targetProtocolVersion": "8"}),
    );
    stream.write_all(initial.serialize().unwrap().as_bytes()).await.unwrap();
    let server = glide_phone::crypto::tls::make_server_config(&phone, None).unwrap();
    let tls = TlsAcceptor::from(Arc::new(server)).accept(stream).await.unwrap();
    let mut packets = PacketStream::new(tls);
    let identity = IdentityBody {
        device_id: phone_id.to_string(),
        device_name: "Pixel".to_string(),
        device_type: DeviceType::Phone,
        protocol_version: PROTOCOL_VERSION,
        tcp_port: None,
        target_device_id: None,
        target_protocol_version: None,
        incoming_capabilities: vec![],
        outgoing_capabilities: vec![],
        glide_protocol: None,
    };
    packets.send_packet(&identity.to_packet().unwrap()).await.unwrap();
    assert_eq!(packets.next_packet().await.unwrap().unwrap().packet_type, "kdeconnect.identity");
    for _ in 0..40 {
        if manager.lock().await.is_connected(phone_id) {
            drop(packets);
            task.await.unwrap().unwrap();
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("Android-style handshake did not complete");
}

#[tokio::test]
async fn tls_rejects_certificate_without_matching_private_key() {
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
    use rustls::server::{ClientHello, ResolvesServerCert};
    use rustls::sign::CertifiedKey;
    use std::sync::Arc;
    use tokio::net::{TcpListener, TcpStream};
    use tokio_rustls::{TlsAcceptor, TlsConnector};

    #[derive(Debug)]
    struct Resolver(Arc<CertifiedKey>);
    impl ResolvesServerCert for Resolver {
        fn resolve(&self, _: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
            Some(self.0.clone())
        }
    }

    let attacker = IdentityCert::generate("attacker_0123456789abcdef0123456").unwrap();
    let victim = IdentityCert::generate("victim_0123456789abcdef012345678").unwrap();
    let key = PrivateKeyDer::Pkcs8(attacker.key_der.clone().into());
    let signing_key = rustls::crypto::aws_lc_rs::sign::any_supported_type(&key).unwrap();
    let forged = CertifiedKey::new(vec![CertificateDer::from(victim.cert_der.clone())], signing_key);
    let server = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(Resolver(Arc::new(forged))));
    let client = glide_phone::crypto::tls::make_client_config(&attacker, Some(victim.fingerprint)).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let _ = TlsAcceptor::from(Arc::new(server)).accept(socket).await;
    });
    let stream = TcpStream::connect(address).await.unwrap();
    let result =
        TlsConnector::from(Arc::new(client)).connect(ServerName::try_from("kdeconnect").unwrap(), stream).await;
    assert!(result.is_err(), "a pinned certificate must not authenticate without its private key");
    server_task.await.unwrap();
}

#[test]
fn identity_marks_glide_and_kde_peers_apart() {
    // A KDE Connect phone sends no marker and still parses.
    let kde = NetworkPacket::new(
        "kdeconnect.identity",
        serde_json::json!({"deviceId": "kde_phone_1234567890abcdef1234567890", "deviceName": "KDE", "protocolVersion": 8}),
    );
    assert_eq!(IdentityBody::from_packet(&kde).expect("kde identity").glide_protocol, None);
    // Every identity we send carries it, before TLS too.
    let discovery = IdentityBody::new_discovery_packet("id", "Desk", 1716).expect("discovery");
    assert_eq!(discovery.body["glideProtocol"], glide_phone::protocol::identity::GLIDE_PROTOCOL);
    let dial = IdentityBody::new_connection_packet("id", "Desk", "peer").expect("dial");
    assert_eq!(dial.body["glideProtocol"], glide_phone::protocol::identity::GLIDE_PROTOCOL);
}

#[tokio::test]
async fn a_payload_is_served_only_to_the_pinned_phone() {
    use glide_phone::crypto::tls::make_client_config;
    use glide_phone::payload::{MAX_PAYLOAD_PORT, MIN_PAYLOAD_PORT, PayloadListener};
    use tokio::io::AsyncReadExt as _;

    let desktop = IdentityCert::generate("desktop_123456789012345678901234567").expect("desktop cert");
    let phone = IdentityCert::generate("phone_1234567890123456789012345678901").expect("phone cert");
    let stranger = IdentityCert::generate("other_1234567890123456789012345678901").expect("other cert");
    let bytes: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();

    let fetch = |cert: IdentityCert, port: u16| {
        let desktop_fp = compute_fingerprint(&desktop.cert_der);
        async move {
            let config = make_client_config(&cert, Some(desktop_fp)).ok()?;
            let connector = tokio_rustls::TlsConnector::from(std::sync::Arc::new(config));
            let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.ok()?;
            let name = rustls::pki_types::ServerName::try_from("kdeconnect").ok()?;
            let mut tls = connector.connect(name, tcp).await.ok()?;
            let mut out = Vec::new();
            tls.read_to_end(&mut out).await.ok()?;
            Some(out)
        }
    };

    // The pinned phone gets every byte, and the listener reports success.
    let listener = PayloadListener::bind(&desktop, Some(compute_fingerprint(&phone.cert_der))).await.expect("bind");
    let port = listener.port();
    assert!((MIN_PAYLOAD_PORT..=MAX_PAYLOAD_PORT).contains(&port));
    let size = bytes.len() as u64;
    let serving =
        tokio::spawn(listener.serve(std::io::Cursor::new(bytes.clone()), size, std::time::Duration::from_secs(5)));
    assert_eq!(fetch(phone.clone(), port).await.as_deref(), Some(bytes.as_slice()));
    assert!(serving.await.expect("join"));

    // A stranger connecting first doesn't take the slot: the phone still gets the file.
    let listener = PayloadListener::bind(&desktop, Some(compute_fingerprint(&phone.cert_der))).await.expect("bind");
    let port = listener.port();
    let serving =
        tokio::spawn(listener.serve(std::io::Cursor::new(bytes.clone()), size, std::time::Duration::from_secs(5)));
    assert!(fetch(stranger.clone(), port).await.is_none_or(|got| got.is_empty()));
    assert_eq!(fetch(phone, port).await.as_deref(), Some(bytes.as_slice()));
    assert!(serving.await.expect("join"));

    // Anyone else is refused during the handshake and nothing is sent.
    let listener = PayloadListener::bind(
        &desktop,
        Some(compute_fingerprint(&IdentityCert::generate("x_12345678901234567890123456789012").unwrap().cert_der)),
    )
    .await
    .expect("bind");
    let port = listener.port();
    let serving =
        tokio::spawn(listener.serve(std::io::Cursor::new(vec![1u8; 10]), 10, std::time::Duration::from_secs(5)));
    assert!(fetch(stranger, port).await.is_none_or(|got| got.is_empty()));
    assert!(!serving.await.expect("join"));
}

#[test]
fn a_shared_file_is_announced_like_kde_connect() {
    let dir = std::env::temp_dir().join(format!("glide-share-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("фото.jpg");
    std::fs::write(&path, b"12345").unwrap();
    let mut packet = glide_phone::payload::share_file_packet(&path, 2, 9);
    glide_phone::payload::attach(&mut packet, 5, 1740);
    assert_eq!(packet.packet_type, "kdeconnect.share.request");
    assert_eq!(packet.body["filename"], "фото.jpg");
    assert_eq!(packet.body["numberOfFiles"], 2);
    assert_eq!(packet.body["totalPayloadSize"], 9);
    assert!(packet.body["lastModified"].as_u64().is_some());
    assert_eq!(packet.payload_size, Some(5));
    assert_eq!(packet.payload_transfer_info.as_ref().unwrap()["port"], 1740);
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn the_phone_lists_runs_and_reads_the_output_of_commands() {
    use glide_phone::plugins::runcommand::{
        Commands, PACKET_TYPE_RUNCOMMAND, PACKET_TYPE_RUNCOMMAND_OUTPUT, PACKET_TYPE_RUNCOMMAND_REQUEST,
    };
    let dir = std::env::temp_dir().join(format!("glide-commands-{}", std::process::id()));
    let path = dir.join("phone-commands.json");
    let mut commands = Commands::load(Some(path.clone()));
    let key = commands.add("Привіт", "echo hello; echo oops >&2; exit 3");

    // The list survives a restart and is sent as a JSON string like KDE Connect does.
    let reloaded = Commands::load(Some(path));
    let list = reloaded.list_packet();
    assert_eq!(list.packet_type, PACKET_TYPE_RUNCOMMAND);
    let parsed: serde_json::Value = serde_json::from_str(list.body["commandList"].as_str().unwrap()).unwrap();
    assert_eq!(parsed[&key]["name"], "Привіт");
    assert_eq!(list.body["canAddCommand"], true);

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let ask = |body| NetworkPacket::new(PACKET_TYPE_RUNCOMMAND_REQUEST, body);
    assert!(!reloaded.handle_request(&ask(json!({"requestCommandList": true})), Some(&tx)));
    assert_eq!(rx.recv().await.unwrap().packet_type, PACKET_TYPE_RUNCOMMAND);
    assert!(reloaded.handle_request(&ask(json!({"setup": true})), Some(&tx)));

    reloaded.handle_request(&ask(json!({"key": key})), Some(&tx));
    let mut started = false;
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let finished = loop {
        let packet = tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv()).await.unwrap().unwrap();
        assert_eq!(packet.packet_type, PACKET_TYPE_RUNCOMMAND_OUTPUT);
        let body = packet.body;
        if body["commandStarted"] == true {
            started = true;
        }
        if let Some(lines) = body["stdout"].as_array() {
            out.extend(lines.iter().map(|l| l.as_str().unwrap().to_string()));
        }
        if let Some(lines) = body["stderr"].as_array() {
            err.extend(lines.iter().map(|l| l.as_str().unwrap().to_string()));
        }
        if body["commandFinished"] == true {
            break body;
        }
    };
    assert!(started);
    assert_eq!(out, ["hello"]);
    assert_eq!(err, ["oops"]);
    assert_eq!(finished["success"], false);
    commands.remove(&key);
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn the_computers_clipboard_follows_to_paired_phones_and_newer_wins_on_connect() {
    use glide_phone::config::PairedDevice;
    use glide_phone::plugins::clipboard::PACKET_TYPE_CLIPBOARD_CONNECT;
    let cert = IdentityCert::generate("local_1234567890123456789012345678").expect("cert");
    let paired = PairedDevice { id: "pinned".into(), name: "Pixel".into(), fingerprint: "AA".into(), last_seen: None };
    let mut manager = PhoneManager::new(local_config(&cert, vec![paired]), cert);
    let (sender, mut sent) = tokio::sync::mpsc::unbounded_channel();
    manager.register_connection("pinned".to_string(), sender, Some("AA".to_string()));
    while sent.try_recv().is_ok() {} // the greeting

    manager.local_clipboard_changed("скопійовано".to_string());
    let packet = sent.try_recv().expect("clipboard sent");
    assert_eq!(packet.packet_type, PACKET_TYPE_CLIPBOARD);
    assert_eq!(packet.body["content"], "скопійовано");
    manager.local_clipboard_changed("скопійовано".to_string());
    assert!(sent.try_recv().is_err(), "an unchanged clipboard is not resent");

    // A reconnect offers ours with its timestamp.
    let (sender, mut sent) = tokio::sync::mpsc::unbounded_channel();
    manager.register_connection("pinned".to_string(), sender, Some("AA".to_string()));
    let greeting: Vec<_> = std::iter::from_fn(|| sent.try_recv().ok()).collect();
    let connect = greeting.iter().find(|p| p.packet_type == PACKET_TYPE_CLIPBOARD_CONNECT).expect("connect packet");
    assert!(connect.body["timestamp"].as_i64().unwrap() > 0);

    // The phone's connect clipboard with an unknown timestamp never replaces ours.
    let stale = NetworkPacket::new(PACKET_TYPE_CLIPBOARD_CONNECT, json!({"content": "old", "timestamp": 0}));
    manager.handle_packet("pinned", &stale).expect("handled");
    assert_eq!(manager.clipboard_text().as_deref(), Some("скопійовано"));

    // Copied on the phone just now: taken even when the phone's clock is behind.
    let copied = NetworkPacket::new(PACKET_TYPE_CLIPBOARD, json!({"content": "new", "timestamp": 5}));
    manager.handle_packet("pinned", &copied).expect("handled");
    assert_eq!(manager.clipboard_text().as_deref(), Some("new"));
}

#[tokio::test]
async fn clipboard_images_go_only_to_phones_that_share_them() {
    use glide_phone::config::PairedDevice;
    use glide_phone::plugins::clipboard::PACKET_TYPE_CLIPBOARD_IMAGE;
    let cert = IdentityCert::generate("local_1234567890123456789012345678").expect("cert");
    let paired = PairedDevice { id: "pinned".into(), name: "Pixel".into(), fingerprint: "AA".into(), last_seen: None };
    let mut manager = PhoneManager::new(local_config(&cert, vec![paired]), cert);
    let (sender, mut sent) = tokio::sync::mpsc::unbounded_channel();
    manager.register_connection("pinned".to_string(), sender, Some("AA".to_string()));
    while sent.try_recv().is_ok() {} // the greeting

    manager.local_clipboard_image("image/png", b"\x89PNG\r\n\x1a\nkde-connect-phone".to_vec());
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(
        std::iter::from_fn(|| sent.try_recv().ok()).all(|p| p.packet_type != PACKET_TYPE_CLIPBOARD_IMAGE),
        "a phone that never said it takes images gets none"
    );

    manager.remember_image_clipboard_peer("pinned", true);
    let image = b"\x89PNG\r\n\x1a\nglide-phone".to_vec();
    manager.local_clipboard_image("image/png", image.clone());
    let packet = tokio::time::timeout(std::time::Duration::from_secs(5), sent.recv())
        .await
        .expect("sent in time")
        .expect("a packet");
    assert_eq!(packet.packet_type, PACKET_TYPE_CLIPBOARD_IMAGE);
    assert_eq!(packet.body["mime"], "image/png");
    assert!(packet.body["timestamp"].as_i64().unwrap() > 0);
    assert_eq!(packet.payload_size, Some(image.len() as i64));
    assert!(packet.payload_transfer_info.as_ref().and_then(|info| info.get("port")).is_some());
    manager.local_clipboard_image("image/png", image);
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(sent.try_recv().is_err(), "the same image is not sent twice");
}

#[test]
fn a_clipboard_image_is_taken_only_from_a_phone_that_shares_them() {
    use glide_phone::config::PairedDevice;
    use glide_phone::plugins::clipboard::create_image_packet;
    let cert = IdentityCert::generate("local_1234567890123456789012345678").expect("cert");
    let paired = PairedDevice { id: "pinned".into(), name: "Pixel".into(), fingerprint: "AA".into(), last_seen: None };
    let mut manager = PhoneManager::new(local_config(&cert, vec![paired]), cert);
    let (sender, _sent) = tokio::sync::mpsc::unbounded_channel();
    manager.register_connection("pinned".to_string(), sender, Some("AA".to_string()));
    manager.local_clipboard_changed("текст".to_string());

    let image = b"GIF89a-from-the-phone".to_vec();
    let packet = create_image_packet("image/gif", 1);
    manager.handle_packet_with_payload("pinned", &packet, Some(&image)).expect("handled");
    assert_eq!(manager.clipboard_text().as_deref(), Some("текст"), "ignored: the phone never offered images");

    manager.remember_image_clipboard_peer("pinned", true);
    manager.handle_packet_with_payload("pinned", &packet, Some(&image)).expect("handled");
    assert_eq!(manager.clipboard_text(), None, "the image took the clipboard over");
}

#[allow(clippy::unused_self, clippy::needless_pass_by_value)] // zbus interface signatures
mod fake_player {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use zbus::{ObjectPath, OwnedVariant, Variant};

    pub struct Root;
    #[zbus::interface(name = "org.mpris.MediaPlayer2")]
    impl Root {
        #[zbus(property)]
        fn identity(&self) -> String {
            "Плеєр".into()
        }
    }

    pub struct Player {
        pub calls: Arc<Mutex<Vec<String>>>,
        pub volume: Arc<Mutex<f64>>,
    }
    #[zbus::interface(name = "org.mpris.MediaPlayer2.Player")]
    impl Player {
        fn play_pause(&self) {
            self.calls.lock().unwrap().push("PlayPause".into());
        }
        fn next(&self) {
            self.calls.lock().unwrap().push("Next".into());
        }
        fn set_position(&self, track: ObjectPath<'_>, position: i64) {
            self.calls.lock().unwrap().push(format!("SetPosition {track} {position}"));
        }
        #[zbus(property)]
        fn metadata(&self) -> HashMap<String, OwnedVariant> {
            let mut map = HashMap::new();
            map.insert("xesam:title".into(), OwnedVariant::try_from(Variant::from("Пісня")).unwrap());
            map.insert("xesam:artist".into(), OwnedVariant::try_from(Variant::from(vec!["Гурт"])).unwrap());
            map.insert("mpris:length".into(), OwnedVariant::from(240_000_000i64));
            map.insert("mpris:artUrl".into(), OwnedVariant::try_from(Variant::from(super::FAKE_ART_URL)).unwrap());
            map.insert(
                "mpris:trackid".into(),
                OwnedVariant::try_from(Variant::from(ObjectPath::try_from("/track/1").unwrap())).unwrap(),
            );
            map
        }
        #[zbus(property)]
        fn playback_status(&self) -> String {
            "Playing".into()
        }
        #[zbus(property)]
        fn position(&self) -> i64 {
            30_000_000
        }
        #[zbus(property)]
        fn can_play(&self) -> bool {
            true
        }
        #[zbus(property)]
        fn can_pause(&self) -> bool {
            true
        }
        #[zbus(property)]
        fn can_go_next(&self) -> bool {
            true
        }
        #[zbus(property)]
        fn can_go_previous(&self) -> bool {
            false
        }
        #[zbus(property)]
        fn can_seek(&self) -> bool {
            true
        }
        #[zbus(property)]
        fn volume(&self) -> f64 {
            *self.volume.lock().unwrap()
        }
        #[zbus(property)]
        fn set_volume(&self, value: f64) {
            *self.volume.lock().unwrap() = value;
        }
    }
}

const FAKE_ART_URL: &str = "file:///tmp/glide-phone-test-fake-art.png";

#[tokio::test]
async fn the_phone_sees_and_controls_this_computers_media_players() {
    use glide_phone::plugins::mpris::{Sink, handle_request, list_packet, refresh, state_packet};
    let Some(bus) = glide_app::test_bus::private_bus() else { return };
    let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let volume = std::sync::Arc::new(std::sync::Mutex::new(0.5));
    let fake = zbus::connection::Builder::address(bus.address.as_str())
        .name("org.mpris.MediaPlayer2.fake")
        .serve_at("/org/mpris/MediaPlayer2", fake_player::Root)
        .serve_at("/org/mpris/MediaPlayer2", fake_player::Player { calls: calls.clone(), volume: volume.clone() })
        .build()
        .await
        .unwrap();
    let conn = zbus::connection::Builder::address(bus.address.as_str()).build().await.unwrap();

    let names = refresh(&conn).await;
    assert_eq!(names, ["Плеєр"]);
    assert_eq!(list_packet(&names).body["playerList"][0], "Плеєр");

    let state = state_packet(&conn, "Плеєр").await.expect("state").body;
    assert_eq!(state["title"], "Пісня");
    assert_eq!(state["artist"], "Гурт");
    assert_eq!(state["length"], 240_000);
    assert_eq!(state["pos"], 30_000);
    assert_eq!(state["isPlaying"], true);
    assert_eq!(state["canGoPrevious"], false);
    assert_eq!(state["volume"], 50);

    let cert = IdentityCert::generate("desktop_123456789012345678901234567").unwrap();
    let (sender, mut sent) = tokio::sync::mpsc::unbounded_channel();
    let sink = Sink { sender, cert, fingerprint: None };
    handle_request(&conn, &json!({"player": "Плеєр", "action": "PlayPause"}), &sink).await;
    handle_request(&conn, &json!({"player": "Плеєр", "setVolume": 80}), &sink).await;
    handle_request(&conn, &json!({"player": "Плеєр", "SetPosition": 1500}), &sink).await;
    assert_eq!(*calls.lock().unwrap(), ["PlayPause", "SetPosition /track/1 1500000"]);
    let (report, mut reports) = tokio::sync::mpsc::unbounded_channel();
    let watcher = tokio::spawn(glide_phone::plugins::mpris::watch(conn.clone(), move |packet| {
        let _ = report.send(packet);
    }));
    let seek = async || {
        for _ in 0..3 {
            let position = (30_000_000i64,);
            let (path, player) = ("/org/mpris/MediaPlayer2", "org.mpris.MediaPlayer2.Player");
            fake.emit_signal(None::<()>, path, player, "Seeked", &position).await.unwrap();
        }
    };
    let mut reported = None;
    for _ in 0..20 {
        seek().await;
        let wait = std::time::Duration::from_millis(500);
        if let Ok(packet) = tokio::time::timeout(wait, reports.recv()).await {
            reported = packet;
            break;
        }
    }
    assert_eq!(reported.expect("a seek is reported").body["pos"], 30_000);
    seek().await;
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    assert!(reports.try_recv().is_ok());
    assert!(reports.try_recv().is_err(), "a burst is one packet");
    watcher.abort();
    assert!((*volume.lock().unwrap() - 0.8).abs() < 1e-9);
    assert_eq!(sent.try_recv().expect("state after the action").body["player"], "Плеєр");
    handle_request(&conn, &json!({"requestPlayerList": true}), &sink).await;
    let mut got_list = false;
    while let Ok(packet) = sent.try_recv() {
        got_list |= packet.body.get("playerList").is_some();
    }
    assert!(got_list);
    // The player's own art goes to the phone as a payload.
    std::fs::write(FAKE_ART_URL.trim_start_matches("file://"), b"png").unwrap();
    let serving = tokio::spawn({
        let (conn, sink) =
            (conn.clone(), Sink { sender: sink.sender.clone(), cert: sink.cert.clone(), fingerprint: None });
        async move { handle_request(&conn, &json!({"player": "Плеєр", "albumArtUrl": FAKE_ART_URL}), &sink).await }
    });
    let announced = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Some(p) = sent.recv().await
                && p.body.get("transferringAlbumArt").is_some()
            {
                return p;
            }
        }
    })
    .await
    .expect("the player's art is offered");
    assert_eq!(announced.body["albumArtUrl"], FAKE_ART_URL);
    assert_eq!(announced.payload_size, Some(3));
    serving.abort();
    // The phone can't make us send a file the player doesn't show as its art.
    handle_request(&conn, &json!({"player": "Плеєр", "albumArtUrl": "file:///etc/hostname"}), &sink).await;
    assert!(
        std::iter::from_fn(|| sent.try_recv().ok()).all(|p| p.body.get("transferringAlbumArt").is_none()),
        "no art payload for a made-up URL"
    );
}

#[tokio::test]
async fn the_phones_players_are_mirrored_and_driven_from_this_computer() {
    use glide_phone::config::PairedDevice;
    use glide_phone::plugins::remote_media::{Exported, PACKET_TYPE_MPRIS_REQUEST};
    let cert = IdentityCert::generate("local_1234567890123456789012345678").expect("cert");
    let paired = PairedDevice { id: "pinned".into(), name: "Pixel".into(), fingerprint: "AA".into(), last_seen: None };
    let mut manager = PhoneManager::new(local_config(&cert, vec![paired]), cert);
    let (sender, mut sent) = tokio::sync::mpsc::unbounded_channel();
    manager.register_connection("pinned".to_string(), sender.clone(), Some("AA".to_string()));
    while sent.try_recv().is_ok() {}

    manager
        .handle_packet("pinned", &NetworkPacket::new("kdeconnect.mpris", json!({"playerList": ["Spotify"]})))
        .unwrap();
    let ask = std::iter::from_fn(|| sent.try_recv().ok())
        .find(|p| p.packet_type == PACKET_TYPE_MPRIS_REQUEST)
        .expect("state requested for the new player");
    assert_eq!(ask.packet_type, PACKET_TYPE_MPRIS_REQUEST);
    assert_eq!(ask.body["requestNowPlaying"], true);
    let state = json!({"player": "Spotify", "title": "Пісня", "isPlaying": true, "albumArtUrl": "kdeArtHash://x"});
    manager.handle_packet("pinned", &NetworkPacket::new("kdeconnect.mpris", state)).unwrap();
    let mut next_request = || loop {
        match sent.try_recv() {
            Ok(packet) if packet.packet_type == PACKET_TYPE_MPRIS_REQUEST => break Some(packet),
            Ok(_) => {}
            Err(_) => break None,
        }
    };
    assert_eq!(next_request().expect("art requested").body["albumArtUrl"], "kdeArtHash://x");
    assert_eq!(manager.phone_media["pinned"]["Spotify"].title, "Пісня");
    assert!(manager.control_phone_media("pinned", "Spotify", json!({"action": "Next"})));
    assert_eq!(next_request().unwrap().body, json!({"action": "Next", "player": "Spotify"}));

    // Published as an MPRIS player, the desktop's media controls reach the phone.
    let Some(bus) = glide_app::test_bus::private_bus() else { return };
    let player = manager.phone_media["pinned"]["Spotify"].clone();
    let export = Exported::publish(Some(&bus.address), "pinned", "Pixel", &player, sender).await.expect("publish");
    let client = zbus::connection::Builder::address(bus.address.as_str()).build().await.unwrap();
    let dbus = zbus::fdo::DBusProxy::new(&client).await.unwrap();
    let name = dbus
        .list_names()
        .await
        .unwrap()
        .into_iter()
        .map(|n| n.to_string())
        .find(|n| n.starts_with("org.mpris.MediaPlayer2.glidephone."))
        .expect("exported player");
    let proxy =
        zbus::Proxy::new(&client, name, "/org/mpris/MediaPlayer2", "org.mpris.MediaPlayer2.Player").await.unwrap();
    assert_eq!(proxy.get_property::<String>("PlaybackStatus").await.unwrap(), "Playing");
    proxy.call_method("PlayPause", &()).await.unwrap();
    let request = loop {
        let packet = sent.recv().await.unwrap();
        if packet.packet_type == PACKET_TYPE_MPRIS_REQUEST {
            break packet;
        }
    };
    assert_eq!(request.body, json!({"action": "PlayPause", "player": "Spotify"}));

    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .path("/org/mpris/MediaPlayer2")
        .build()
        .unwrap();
    let mut signals = zbus::MessageStream::for_match_rule(rule, &client, None).await.unwrap();
    let mut next_signal = async || {
        use futures_util::StreamExt as _;
        let signal = tokio::time::timeout(std::time::Duration::from_secs(5), signals.next()).await;
        let message = signal.expect("a signal").unwrap().unwrap();
        let member = message.header().member().unwrap().to_string();
        let changed = message
            .body()
            .deserialize::<(String, HashMap<String, zbus::OwnedVariant>, Vec<String>)>()
            .map(|(_, changed, _)| changed.into_keys().collect::<Vec<_>>())
            .unwrap_or_default();
        (member, changed)
    };
    let mut state = player;
    state.position_at = Some(std::time::Instant::now());
    export.update(&state).await;
    state.can_pause = false;
    export.update(&state).await;
    assert_eq!(next_signal().await, ("PropertiesChanged".into(), vec!["CanPause".to_string()]), "only what changed");
    state.position += 60_000;
    export.update(&state).await;
    assert_eq!(next_signal().await.0, "Seeked");
}

#[tokio::test]
async fn this_computers_notifications_are_picked_up_for_the_phone() {
    use glide_phone::plugins::send_notifications::watch_bus;
    let Some(bus) = glide_app::test_bus::private_bus() else { return };
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(watch_bus(Some(bus.address.clone()), move |n| {
        let _ = tx.send(n);
    }));
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let app = zbus::connection::Builder::address(bus.address.as_str()).build().await.unwrap();
    let hints: std::collections::HashMap<&str, zbus::Variant<'_>> = std::collections::HashMap::new();
    for (name, summary) in [("glide-phone", "from the phone"), ("Firefox", "Завантажено")] {
        // Nobody serves the name on this bus; the monitor still sees the call.
        let _ = app
            .call_method(
                Some("org.freedesktop.Notifications"),
                "/org/freedesktop/Notifications",
                Some("org.freedesktop.Notifications"),
                "Notify",
                &(name, 0u32, "", summary, "файл.zip", Vec::<&str>::new(), &hints, -1i32),
            )
            .await;
    }
    let got = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv()).await.expect("seen").unwrap();
    assert_eq!(got.app, "Firefox");
    assert_eq!(got.summary, "Завантажено");
    assert!(rx.try_recv().is_err(), "our own notification is not forwarded");
}

#[test]
fn this_computer_drives_the_phone_and_pings_it() {
    use glide_phone::config::PairedDevice;
    let cert = IdentityCert::generate("local_1234567890123456789012345678").expect("cert");
    let paired = PairedDevice { id: "pinned".into(), name: "Pixel".into(), fingerprint: "AA".into(), last_seen: None };
    let mut manager = PhoneManager::new(local_config(&cert, vec![paired]), cert);
    assert!(manager.control_phone_input("pinned", json!({"dx": 1})).is_err(), "not connected yet");
    let (sender, mut sent) = tokio::sync::mpsc::unbounded_channel();
    manager.register_connection("pinned".to_string(), sender, Some("AA".to_string()));
    while sent.try_recv().is_ok() {}
    manager.control_phone_input("pinned", json!({"key": "Привіт"})).unwrap();
    let packet = sent.try_recv().unwrap();
    assert_eq!(packet.packet_type, "kdeconnect.mousepad.request");
    assert_eq!(packet.body["key"], "Привіт");
    assert!(manager.control_phone_input("pinned", json!("not an object")).is_err());
    manager.ping("pinned").unwrap();
    assert_eq!(sent.try_recv().unwrap().packet_type, "kdeconnect.ping");
}

#[test]
fn a_paired_phone_is_greeted_by_every_plugin() {
    use glide_phone::config::PairedDevice;
    let cert = IdentityCert::generate("local_1234567890123456789012345678").expect("cert");
    let paired = PairedDevice { id: "pinned".into(), name: "Pixel".into(), fingerprint: "AA".into(), last_seen: None };
    let mut manager = PhoneManager::new(local_config(&cert, vec![paired]), cert);
    let (sender, mut sent) = tokio::sync::mpsc::unbounded_channel();
    manager.register_connection("pinned".to_string(), sender, Some("AA".to_string()));
    let types: Vec<String> = std::iter::from_fn(|| sent.try_recv().ok()).map(|p| p.packet_type).collect();
    for expected in [
        "kdeconnect.runcommand",
        "kdeconnect.mousepad.keyboardstate",
        "kdeconnect.contacts.request_all_uids_timestamps",
        "glide.wol",
        "kdeconnect.sms.request_conversations",
    ] {
        assert!(types.iter().any(|t| t == expected), "{expected} missing from {types:?}");
    }
}

#[tokio::test]
async fn a_second_daemon_cannot_take_the_bus_name_and_learns_it_at_once() {
    use glide_phone::daemon::start_dbus_service_on;
    let Some(bus) = glide_app::test_bus::private_bus() else { return };
    let cert = IdentityCert::generate("local_1234567890123456789012345678").expect("cert");
    let manager =
        std::sync::Arc::new(tokio::sync::Mutex::new(PhoneManager::new(local_config(&cert, Vec::new()), cert)));
    let builder = || zbus::connection::Builder::address(bus.address.as_str());
    let _first = start_dbus_service_on(builder(), manager.clone()).await.expect("the first daemon gets the name");
    let second = tokio::time::timeout(std::time::Duration::from_secs(5), start_dbus_service_on(builder(), manager))
        .await
        .expect("answered promptly, not queued");
    assert!(second.is_err(), "the second daemon must fail so main() exits");
}

#[test]
fn a_paired_phone_that_went_away_is_called_back_where_it_was() {
    use glide_phone::config::PairedDevice;
    let cert = IdentityCert::generate("local_1234567890123456789012345678").expect("cert");
    let paired = PairedDevice { id: "pinned".into(), name: "Pixel".into(), fingerprint: "AA".into(), last_seen: None };
    let mut manager = PhoneManager::new(local_config(&cert, vec![paired]), cert);
    let (sender, _sent) = tokio::sync::mpsc::unbounded_channel();
    manager.register_connection("pinned".to_string(), sender.clone(), Some("AA".to_string()));
    let ip: std::net::IpAddr = "192.168.1.72".parse().unwrap();
    manager.remember_address("pinned", ip);
    assert!(manager.away_paired_addresses().is_empty(), "connected now");
    manager.unregister_connection("pinned", &sender.downgrade());
    assert_eq!(manager.away_paired_addresses(), [ip]);
}

#[test]
fn the_cursor_goes_over_to_the_phone_at_the_edge_and_comes_back() {
    use glide_phone::config::PairedDevice;
    use glide_phone::edge::{Captured, Edge};
    let cert = IdentityCert::generate("local_1234567890123456789012345678").expect("cert");
    let paired = PairedDevice { id: "pinned".into(), name: "Pixel".into(), fingerprint: "AA".into(), last_seen: None };
    let mut manager = PhoneManager::new(local_config(&cert, vec![paired]), cert);
    let (sender, mut sent) = tokio::sync::mpsc::unbounded_channel();
    manager.register_connection("pinned".to_string(), sender, Some("AA".to_string()));
    let mut drain = || std::iter::from_fn(|| sent.try_recv().ok()).collect::<Vec<_>>();
    drain();

    // Off: nothing happens at the edge.
    manager.on_captured(&Captured::Entered { along: 10 });
    assert!(drain().is_empty());

    // On, but the phone doesn't take the cursor: nothing is sent to it either.
    assert!(manager.set_share_input_edge(Some(Edge::Left)));
    manager.on_captured(&Captured::Entered { along: 10 });
    assert!(drain().is_empty());

    // A phone that takes it gets where to enter, then the motion.
    manager.remember_input_receiver("pinned", true);
    manager.on_captured(&Captured::Entered { along: 300 });
    manager.on_captured(&Captured::Motion { dx: -4.0, dy: 2.0 });
    let got = drain();
    assert_eq!(got[0].packet_type, "kdeconnect.shareinputdevices.request");
    assert_eq!(got[0].body, json!({ "exitEdge": 2, "deltax": 0, "deltay": 300 }));
    assert_eq!(got[1].packet_type, "kdeconnect.mousepad.request");
    assert_eq!(got[1].body, json!({ "dx": -4, "dy": 2 }));

    // The phone hands it back: further input stays here.
    let back = NetworkPacket::new("kdeconnect.shareinputdevices", json!({ "releaseDeltax": 0, "releaseDeltay": 280 }));
    manager.handle_packet("pinned", &back).expect("handled");
    manager.on_captured(&Captured::Motion { dx: 1.0, dy: 1.0 });
    assert!(drain().is_empty());

    // The strip is gone (its screen went away): the phone no longer has the cursor.
    manager.on_captured(&Captured::Entered { along: 1 });
    drain();
    manager.on_captured(&Captured::Closed);
    manager.on_captured(&Captured::Motion { dx: 1.0, dy: 1.0 });
    assert!(drain().is_empty());
    assert!(manager.set_share_input_edge(None));
    assert_eq!(manager.share_input_edge(), None);
}

/// The top-bar applet (glide-shell, crates/glide-compositor/src/phone_applet.rs) reads
/// `ListDevicesJson` every 2 s and on `StateChanged`. This parses our output by its rules (same
/// fields, same choice of device) so a change on this side can't silently break it.
#[test]
fn the_top_bar_applet_sees_every_battery_change() {
    use glide_phone::config::PairedDevice;
    #[derive(serde::Deserialize)]
    struct WireBattery {
        #[serde(alias = "current_charge")]
        charge: i32,
        #[serde(default)]
        is_charging: bool,
    }
    #[derive(serde::Deserialize)]
    struct WireDevice {
        id: String,
        #[serde(default)]
        connected: bool,
        #[serde(default)]
        pair_state: String,
        #[serde(default)]
        battery: Option<WireBattery>,
    }
    fn applet(json: &str) -> Option<(String, Option<i32>, bool)> {
        let devices: Vec<WireDevice> = serde_json::from_str(json).ok()?;
        let priority = |d: &WireDevice| match (d.pair_state.as_str(), d.connected) {
            ("RequestedByPeer", _) => Some(3),
            ("Paired", true) => Some(2),
            ("Paired", false) => Some(1),
            _ => None,
        };
        let chosen = devices.into_iter().filter_map(|d| Some((priority(&d)?, d))).max_by_key(|(p, _)| *p)?.1;
        Some((chosen.id, chosen.battery.as_ref().map(|b| b.charge), chosen.battery.is_some_and(|b| b.is_charging)))
    }
    let cert = IdentityCert::generate("local_1234567890123456789012345678").expect("cert");
    let phone = PairedDevice { id: "pixel".into(), name: "Pixel".into(), fingerprint: "AA".into(), last_seen: None };
    let old = PairedDevice { id: "old_phone".into(), name: "Old".into(), fingerprint: "BB".into(), last_seen: None };
    let mut manager = PhoneManager::new(local_config(&cert, vec![old, phone]), cert);
    let (sender, _sent) = tokio::sync::mpsc::unbounded_channel();
    manager.register_connection("pixel".to_string(), sender, Some("AA".to_string()));
    let battery = |charge: i32, charging: bool| {
        NetworkPacket::new(
            "kdeconnect.battery",
            json!({ "currentCharge": charge, "isCharging": charging, "thresholdEvent": 0 }),
        )
    };
    let shown = |m: &PhoneManager| applet(&serde_json::to_string(&m.sorted_cards()).unwrap());
    manager.handle_packet("pixel", &battery(42, true)).expect("battery");
    assert_eq!(shown(&manager), Some(("pixel".into(), Some(42), true)));
    manager.handle_packet("pixel", &battery(41, false)).expect("battery");
    assert_eq!(shown(&manager), Some(("pixel".into(), Some(41), false)), "the connected phone, its new level");
}

/// Found against the real KDE Connect Android: `ShareFiles` over D-Bus panicked ("no reactor
/// running") because zbus ran handlers on its own thread. They now run on tokio.
#[tokio::test(flavor = "multi_thread")]
async fn files_can_be_shared_over_dbus() {
    use glide_phone::config::PairedDevice;
    use glide_phone::daemon::start_dbus_service_on;
    let Some(bus) = glide_app::test_bus::private_bus() else { return };
    let cert = IdentityCert::generate("local_1234567890123456789012345678").expect("cert");
    let paired = PairedDevice { id: "pinned".into(), name: "Pixel".into(), fingerprint: "AA".into(), last_seen: None };
    let manager =
        std::sync::Arc::new(tokio::sync::Mutex::new(PhoneManager::new(local_config(&cert, vec![paired]), cert)));
    let (sender, mut sent) = tokio::sync::mpsc::unbounded_channel();
    manager.lock().await.register_connection("pinned".to_string(), sender, Some("AA".to_string()));
    let builder = || zbus::connection::Builder::address(bus.address.as_str());
    let _daemon = start_dbus_service_on(builder(), manager.clone()).await.expect("daemon");
    let client = builder().build().await.expect("client");
    let file = std::env::temp_dir().join(format!("glide-dbus-share-{}.txt", std::process::id()));
    std::fs::write(&file, b"hello").unwrap();
    let reply = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        client.call_method(
            Some("org.glide.Phone"),
            "/org/glide/Phone",
            Some("org.glide.Phone"),
            "ShareFiles",
            &("pinned", vec![file.to_string_lossy().into_owned()]),
        ),
    )
    .await
    .expect("an answer, not a hang")
    .expect("call");
    assert!(reply.body().deserialize::<bool>().unwrap());
    let packet = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Some(p) = sent.recv().await
                && p.packet_type == "kdeconnect.share.request"
            {
                return p;
            }
        }
    })
    .await
    .expect("the file is offered to the phone");
    assert_eq!(packet.payload_size, Some(5));
    let _ = std::fs::remove_file(&file);
}

/// Glide only: the computer asks for the phone's volumes, shows them, and sets them.
#[test]
fn the_computer_sets_the_phones_own_volumes() {
    use glide_phone::config::PairedDevice;
    let cert = IdentityCert::generate("local_1234567890123456789012345678").expect("cert");
    let paired = PairedDevice { id: "pinned".into(), name: "Pixel".into(), fingerprint: "AA".into(), last_seen: None };
    let mut manager = PhoneManager::new(local_config(&cert, vec![paired]), cert);
    let (sender, mut sent) = tokio::sync::mpsc::unbounded_channel();
    manager.register_connection("pinned".to_string(), sender, Some("AA".to_string()));
    manager.remember_volume_receiver("pinned", true);
    let mut drain = || std::iter::from_fn(|| sent.try_recv().ok()).collect::<Vec<_>>();
    drain();
    manager.greet("pinned");
    assert!(
        drain().iter().any(|p| p.packet_type == "kdeconnect.systemvolume.request" && p.body["requestSinks"] == true),
        "the greeting asks for the phone's volumes"
    );
    let list = NetworkPacket::new(
        "kdeconnect.systemvolume",
        json!({ "sinkList": [{ "name": "phone.media", "description": "Медіа", "volume": 30, "maxVolume": 100, "muted": false }] }),
    );
    manager.handle_packet("pinned", &list).expect("handled");
    assert_eq!(manager.phone_volumes["pinned"][0].volume, 30);
    manager.set_phone_volume("pinned", "phone.media", 80).expect("set");
    manager.set_phone_muted("pinned", "phone.media", true).expect("mute");
    let out = drain();
    assert_eq!(out[0].body, json!({ "name": "phone.media", "volume": 80 }));
    assert_eq!(out[1].body, json!({ "name": "phone.media", "muted": true }));
    assert!(manager.set_phone_volume("pinned", "phone.unknown", 1).is_err());
}

/// Glide only: the phone may browse this computer's files only once the user allows it.
#[test]
fn the_phone_browses_this_computers_files_only_when_allowed() {
    use glide_phone::config::PairedDevice;
    let cert = IdentityCert::generate("local_1234567890123456789012345678").expect("cert");
    let paired = PairedDevice { id: "pinned".into(), name: "Pixel".into(), fingerprint: "AA".into(), last_seen: None };
    let mut manager = PhoneManager::new(local_config(&cert, vec![paired]), cert);
    let (sender, mut sent) = tokio::sync::mpsc::unbounded_channel();
    manager.register_connection("pinned".to_string(), sender, Some("AA".to_string()));
    let mut drain = || std::iter::from_fn(|| sent.try_recv().ok()).collect::<Vec<_>>();
    drain();
    let ask = NetworkPacket::new("glide.files.request", json!({ "path": "" }));
    assert!(!manager.computer_files_allowed(), "off by default");
    manager.handle_packet("pinned", &ask).expect("handled");
    let answer = drain().into_iter().find(|p| p.packet_type == "glide.files").expect("an answer");
    assert_eq!(answer.body["error"], "off");
    manager.set_computer_files_allowed(true);
    manager.handle_packet("pinned", &ask).expect("handled");
    let answer = drain().into_iter().find(|p| p.packet_type == "glide.files").expect("an answer");
    assert!(answer.body.get("entries").is_some() || answer.body["error"] == "missing", "{:?}", answer.body);
    let secret = NetworkPacket::new("glide.files.request", json!({ "path": ".ssh/id_ed25519", "fetch": true }));
    manager.handle_packet("pinned", &secret).expect("handled");
    let answer = drain().into_iter().find(|p| p.packet_type == "glide.files").expect("refused");
    assert_eq!(answer.body["error"], "missing");
}

/// Glide only: a screenshot taken here goes to the phone, once the user turned that on.
#[tokio::test]
async fn screenshots_taken_here_go_to_the_phone_when_wanted() {
    use glide_phone::config::PairedDevice;
    let cert = IdentityCert::generate("local_1234567890123456789012345678").expect("cert");
    let paired = PairedDevice { id: "pinned".into(), name: "Pixel".into(), fingerprint: "AA".into(), last_seen: None };
    let mut manager = PhoneManager::new(local_config(&cert, vec![paired]), cert);
    let (sender, mut sent) = tokio::sync::mpsc::unbounded_channel();
    manager.register_connection("pinned".to_string(), sender, Some("AA".to_string()));
    while sent.try_recv().is_ok() {}
    let shot = std::env::temp_dir().join(format!("glide-screenshot-{}.png", std::process::id()));
    std::fs::write(&shot, b"\x89PNG").unwrap();
    manager.screenshot_taken(&shot);
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(
        std::iter::from_fn(|| sent.try_recv().ok()).all(|p| p.packet_type != "kdeconnect.share.request"),
        "off by default"
    );
    manager.set_send_screenshots(true);
    manager.screenshot_taken(&shot);
    let offer = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if let Some(p) = sent.recv().await
                && p.packet_type == "kdeconnect.share.request"
            {
                return p;
            }
        }
    })
    .await
    .expect("the screenshot is offered");
    assert!(offer.body["filename"].as_str().unwrap().starts_with("glide-screenshot-"));
    let _ = std::fs::remove_file(&shot);
}

/// Glide only: the computer lists the phone's own actions and runs one.
#[test]
fn the_computer_runs_the_phones_actions() {
    use glide_phone::config::PairedDevice;
    let cert = IdentityCert::generate("local_1234567890123456789012345678").expect("cert");
    let paired = PairedDevice { id: "pinned".into(), name: "Pixel".into(), fingerprint: "AA".into(), last_seen: None };
    let mut manager = PhoneManager::new(local_config(&cert, vec![paired]), cert);
    let (sender, mut sent) = tokio::sync::mpsc::unbounded_channel();
    manager.register_connection("pinned".to_string(), sender, Some("AA".to_string()));
    manager.remember_action_receiver("pinned", true);
    let mut drain = || std::iter::from_fn(|| sent.try_recv().ok()).collect::<Vec<_>>();
    drain();
    manager.greet("pinned");
    assert!(
        drain()
            .iter()
            .any(|p| p.packet_type == "kdeconnect.runcommand.request" && p.body["requestCommandList"] == true)
    );
    let list = json!({ "lock": { "name": "Заблокувати телефон", "command": "lock" }, "torch": { "name": "Ліхтарик", "command": "torch" } });
    let packet =
        NetworkPacket::new("kdeconnect.runcommand", json!({ "commandList": list.to_string(), "canAddCommand": false }));
    manager.handle_packet("pinned", &packet).expect("handled");
    assert_eq!(manager.phone_actions["pinned"].len(), 2);
    manager.run_phone_action("pinned", "torch").expect("run");
    assert_eq!(drain()[0].body, json!({ "key": "torch" }));
    assert!(manager.run_phone_action("pinned", "rm -rf").is_err(), "only actions the phone offered");
}

/// The window answers a phone notification over D-Bus only when the phone takes a reply to it.
#[tokio::test]
async fn the_window_replies_to_a_repliable_notification() {
    use glide_phone::config::PairedDevice;
    use glide_phone::daemon::PhoneDaemon;
    let cert = IdentityCert::generate("local_1234567890123456789012345678").expect("cert");
    let paired = PairedDevice { id: "pinned".into(), name: "Pixel".into(), fingerprint: "AA".into(), last_seen: None };
    let mut manager = PhoneManager::new(local_config(&cert, vec![paired]), cert);
    let (sender, mut sent) = tokio::sync::mpsc::unbounded_channel();
    manager.register_connection("pinned".to_string(), sender, Some("AA".to_string()));
    let chat = json!({"id": "chat", "appName": "Telegram", "title": "Olena", "text": "Hi", "requestReplyId": "r-1"});
    manager.handle_packet("pinned", &NetworkPacket::new(PACKET_TYPE_NOTIFICATION, chat)).expect("chat");
    let plain = json!({"id": "plain", "appName": "Mail", "title": "News", "text": "Read me"});
    manager.handle_packet("pinned", &NetworkPacket::new(PACKET_TYPE_NOTIFICATION, plain)).expect("plain");
    while sent.try_recv().is_ok() {}
    let daemon = PhoneDaemon::new(std::sync::Arc::new(tokio::sync::Mutex::new(manager)));

    assert!(!daemon.reply_notification("pinned", "plain", "ok").await, "this one takes no reply");
    assert!(!daemon.reply_notification("pinned", "chat", "  ").await, "an empty reply isn't sent");
    assert!(!daemon.reply_notification("stranger", "chat", "ok").await);
    assert!(sent.try_recv().is_err());
    assert!(daemon.reply_notification("pinned", "chat", "on my way").await);
    let reply = sent.try_recv().expect("the reply goes to the phone");
    assert_eq!(reply.body["requestReplyId"], "r-1");
    assert_eq!(reply.body["message"], "on my way");
}

/// What the window shows besides the protocol state: the call on the phone (and muting it),
/// the last clipboard sync, which app the phone runs, and when it was last seen.
// A plain test: without a runtime the call shows no desktop popup and pauses no real player.
#[test]
fn the_window_sees_calls_clipboard_syncs_and_last_seen() {
    use glide_phone::config::PairedDevice;
    use glide_phone::plugins::telephony::Call;
    let cert = IdentityCert::generate("local_1234567890123456789012345678").expect("cert");
    let paired = PairedDevice { id: "pinned".into(), name: "Pixel".into(), fingerprint: "AA".into(), last_seen: None };
    let mut manager = PhoneManager::new(local_config(&cert, vec![paired]), cert);
    let (sender, mut sent) = tokio::sync::mpsc::unbounded_channel();
    let weak = sender.downgrade();
    manager.register_connection("pinned".to_string(), sender, Some("AA".to_string()));
    manager.remember_app("pinned", true);
    let card = |manager: &PhoneManager| manager.sorted_cards().into_iter().find(|c| c.id == "pinned").unwrap();

    let ringing = json!({"event": "ringing", "contactName": "Olena", "phoneNumber": "+380"});
    manager.handle_packet("pinned", &NetworkPacket::new("kdeconnect.telephony", ringing)).expect("call");
    assert_eq!(card(&manager).call, Some(Call::Ringing { caller: "Olena".into() }));
    assert_eq!(card(&manager).glide, Some(true));
    while sent.try_recv().is_ok() {}
    assert!(manager.mute_call("pinned"));
    assert_eq!(sent.try_recv().expect("mute").packet_type, "kdeconnect.telephony.request_mute");
    let ended = json!({"event": "talking", "isCancel": true});
    manager.handle_packet("pinned", &NetworkPacket::new("kdeconnect.telephony", ended)).expect("end");
    assert_eq!(card(&manager).call, None, "the banner goes once the call ends");

    manager.local_clipboard_changed("hello".into());
    assert_eq!(card(&manager).clipboard_sync.map(|(from_phone, _)| from_phone), Some(false));
    assert_eq!(card(&manager).last_seen, None);
    manager.unregister_connection("pinned", &weak);
    assert!(card(&manager).last_seen.is_some(), "a paired phone that goes away is remembered as last seen");
    assert!(!manager.mute_call("pinned"), "nothing goes to a phone that is away");
}

/// The Contacts app calls and writes from the phone: only one that is here and says it can, and
/// only to numbers.
#[tokio::test(flavor = "multi_thread")]
async fn the_phone_calls_and_writes_to_numbers_for_other_apps() {
    use glide_phone::client::PhoneDaemonProxyBlocking;
    use glide_phone::config::PairedDevice;
    use glide_phone::daemon::start_dbus_service_on;
    const NUMBER: &str = "+380 00 123 45 67";
    let Some(bus) = glide_app::test_bus::private_bus() else { return };
    let cert = IdentityCert::generate("local_1234567890123456789012345678").expect("cert");
    let paired = PairedDevice { id: "pinned".into(), name: "Pixel".into(), fingerprint: "AA".into(), last_seen: None };
    let manager =
        std::sync::Arc::new(tokio::sync::Mutex::new(PhoneManager::new(local_config(&cert, vec![paired]), cert)));
    let builder = zbus::connection::Builder::address(bus.address.as_str());
    let _daemon = start_dbus_service_on(builder, manager.clone()).await.expect("daemon");
    let address = bus.address.clone();
    let client = tokio::task::spawn_blocking(move || {
        PhoneDaemonProxyBlocking::on(glide_bus::connection::Builder::address(address.as_str()).unwrap()).unwrap()
    })
    .await
    .unwrap();
    let ask = async |device: &'static str, number: &'static str| {
        let client = client.clone();
        tokio::task::spawn_blocking(move || {
            let cards: serde_json::Value = serde_json::from_str(&client.list_devices_json().unwrap()).unwrap();
            let shown = |key: &str| cards[0][key].as_bool().unwrap();
            // A `true` from `compose_sms` would start the real window.
            let writes = shown("can_sms") && glide_phone::plugins::telephony::is_number(number);
            assert!(writes || !client.compose_sms(device, number).unwrap());
            (shown("can_dial"), shown("can_sms"), client.dial(device, number).unwrap())
        })
        .await
        .unwrap()
    };
    let identity = |incoming: &[&str]| {
        let body = json!({"deviceId": "pinned", "protocolVersion": 8, "incomingCapabilities": incoming});
        NetworkPacket::new("kdeconnect.identity", body)
    };
    let both = ["glide.telephony.dial", "kdeconnect.sms.request"].map(str::to_string);
    manager.lock().await.remember_call_features("pinned", &both);
    assert_eq!(ask("pinned", NUMBER).await, (false, false, false), "the phone is away");

    let (sender, mut sent) = tokio::sync::mpsc::unbounded_channel();
    let weak = sender.downgrade();
    manager.lock().await.register_connection("pinned".to_string(), sender, Some("AA".to_string()));
    let mut dialled = || {
        std::iter::from_fn(|| sent.try_recv().ok()).find(|p| p.packet_type == "glide.telephony.dial").map(|p| p.body)
    };
    assert_eq!(ask("pinned", NUMBER).await, (true, true, true));
    assert_eq!(dialled(), Some(json!({ "number": NUMBER })));
    assert!(!ask("pinned", "tel:112").await.2);
    assert!(!ask("stranger", "112").await.2);
    assert_eq!(dialled(), None);

    assert!(!manager.lock().await.request_compose_sms("pinned", "Marta"));
    assert!(manager.lock().await.request_compose_sms("pinned", NUMBER));
    let window = client.clone();
    let (first, second) =
        tokio::task::spawn_blocking(move || (window.take_compose_sms().unwrap(), window.take_compose_sms().unwrap()))
            .await
            .unwrap();
    assert_eq!(first, ("pinned".to_string(), NUMBER.to_string()));
    assert_eq!(second, Default::default(), "the window starts it once");

    manager.lock().await.handle_packet("pinned", &identity(&["kdeconnect.sms.request"])).unwrap();
    assert_eq!(ask("pinned", NUMBER).await, (false, true, false), "calls were switched off on the phone");
    manager.lock().await.handle_packet("pinned", &identity(&["glide.telephony.dial"])).unwrap();
    assert_eq!(ask("pinned", NUMBER).await, (true, false, true), "and texting instead");
    manager.lock().await.unregister_connection("pinned", &weak);
    assert_eq!(ask("pinned", NUMBER).await, (false, false, false));
}
