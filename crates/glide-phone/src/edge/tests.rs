use std::sync::mpsc;

use super::*;

/// Puts the strip on the running compositor's right edge for a moment (don't touch that
/// edge meanwhile: it would take the cursor).
#[test]
#[ignore = "talks to the running compositor; run by hand"]
fn the_strip_appears_on_the_compositor() {
    let capture = EdgeCapture::start(Edge::Right, |event| eprintln!("{event:?}"));
    assert!(capture.is_some(), "layer-shell strip refused");
    std::thread::sleep(std::time::Duration::from_millis(300));
}

fn bodies(t: &mut Translator, events: &[Captured]) -> Vec<serde_json::Value> {
    events.iter().flat_map(|e| t.packets(e, Edge::Left)).map(|p| p.body).collect()
}

/// End to end on the running compositor with a virtual mouse: pushing the cursor into the
/// right edge hands it over, motion then arrives relative, and a release gives it back.
/// Moves the real cursor for about a second.
#[test]
#[ignore = "moves the real cursor; run by hand"]
fn pushing_into_the_edge_takes_the_cursor_until_released() {
    use crate::input::{Action, RemoteInput};
    use std::time::Duration;
    let (tx, rx) = mpsc::channel();
    let capture = EdgeCapture::start(Edge::Right, move |event| {
        let _ = tx.send(event);
    })
    .expect("strip");
    let mouse = RemoteInput::start();
    mouse.send(vec![Action::Move(1, 0)]); // creates the device
    std::thread::sleep(Duration::from_millis(1500)); // the compositor picks it up
    for _ in 0..20 {
        mouse.send(vec![Action::Move(400, 0)]);
        std::thread::sleep(Duration::from_millis(20));
    }
    let entered = rx.recv_timeout(Duration::from_secs(3)).expect("the edge noticed the cursor");
    assert!(matches!(entered, Captured::Entered { .. }), "{entered:?}");
    while rx.try_recv().is_ok() {}
    mouse.send(vec![Action::Move(-30, 5)]);
    let moved = rx.recv_timeout(Duration::from_secs(2)).expect("relative motion while captured");
    assert!(matches!(moved, Captured::Motion { dx, .. } if dx < 0.0), "{moved:?}");
    // The keyboard is taken too: Left Shift (harmless if it went elsewhere) arrives here.
    while rx.try_recv().is_ok() {}
    mouse.send(vec![Action::Press(42), Action::Release(42)]);
    let key = rx.recv_timeout(Duration::from_secs(2)).expect("a key while captured");
    assert!(matches!(key, Captured::Key { sym: xkb::keysyms::KEY_Shift_L, .. }), "{key:?}");
    capture.release(200);
    std::thread::sleep(Duration::from_millis(200));
    while rx.try_recv().is_ok() {}
    mouse.send(vec![Action::Move(-300, 0)]);
    std::thread::sleep(Duration::from_millis(300));
    assert!(rx.try_recv().is_err(), "after the release the cursor is this computer's again");
}

/// Taps one key on a virtual keyboard: `GLIDE_KEY=<linux key code>` (1 = Escape).
#[test]
#[ignore = "presses a real key; run by hand"]
fn tap_key() {
    use crate::input::{Action, RemoteInput};
    let code: u16 = std::env::var("GLIDE_KEY").ok().and_then(|k| k.parse().ok()).expect("GLIDE_KEY");
    let keyboard = RemoteInput::start();
    keyboard.send(vec![Action::Move(0, 0)]);
    std::thread::sleep(std::time::Duration::from_millis(1500)); // the compositor picks it up
    keyboard.send(vec![Action::Tap { code, modifiers: [None; 4] }]);
    std::thread::sleep(std::time::Duration::from_millis(300));
}

/// Moves the real cursor with a virtual mouse: `GLIDE_NUDGE="dx,dy,steps"` (for scripts).
#[test]
#[ignore = "moves the real cursor; run by hand"]
fn nudge_cursor() {
    use crate::input::{Action, RemoteInput};
    let spec = std::env::var("GLIDE_NUDGE").unwrap_or_else(|_| "0,0,0".into());
    let v: Vec<i32> = spec.split(',').filter_map(|n| n.trim().parse().ok()).collect();
    let [dx, dy, steps] = v[..] else { panic!("GLIDE_NUDGE=dx,dy,steps") };
    let mouse = RemoteInput::start();
    mouse.send(vec![Action::Move(0, 0)]);
    std::thread::sleep(std::time::Duration::from_millis(1500)); // the compositor picks it up
    for _ in 0..steps {
        mouse.send(vec![Action::Move(dx, dy)]);
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    std::thread::sleep(std::time::Duration::from_millis(300));
}

#[test]
fn pushing_back_past_the_entry_is_measured_against_the_edge() {
    assert!((into_phone(Edge::Right, 5.0, 9.0) - 5.0).abs() < f64::EPSILON);
    assert!((into_phone(Edge::Left, 5.0, 9.0) + 5.0).abs() < f64::EPSILON);
    assert!((into_phone(Edge::Top, 9.0, -4.0) - 4.0).abs() < f64::EPSILON);
    assert!((into_phone(Edge::Bottom, 9.0, -4.0) + 4.0).abs() < f64::EPSILON);
    // In 300, back 400: 100 short of the take-back; back 60 more crosses it.
    let depth = [300.0, -400.0].into_iter().map(|dx| into_phone(Edge::Right, dx, 0.0)).sum::<f64>();
    assert!(depth > -TAKE_BACK_PUSH);
    assert!(depth + into_phone(Edge::Right, -60.0, 0.0) <= -TAKE_BACK_PUSH);
}

#[test]
fn crossing_the_edge_tells_the_phone_where_to_enter() {
    let packets = Translator::default().packets(&Captured::Entered { along: 300 }, Edge::Left);
    assert_eq!(packets[0].packet_type, PACKET_TYPE_SHAREINPUTDEVICES_REQUEST);
    assert_eq!(packets[0].body, json!({ "exitEdge": 2, "deltax": 0, "deltay": 300 }));
    let top = Translator::default().packets(&Captured::Entered { along: 50 }, Edge::Top);
    assert_eq!(top[0].body, json!({ "exitEdge": 1, "deltax": 50, "deltay": 0 }));
    assert_eq!(Edge::parse("right"), Some(Edge::Right));
    assert_eq!(Edge::Bottom.kde(), 8);
}

#[test]
fn a_drag_that_is_cut_off_lets_go_on_the_phone() {
    let mut t = Translator::default();
    let press = Captured::Button { code: BTN_LEFT, pressed: true };
    bodies(&mut t, &[press, Captured::Motion { dx: 3.0, dy: 0.0 }]);
    assert_eq!(t.finish().expect("the phone lets go").body, json!({ "singlerelease": true }));
    assert!(t.finish().is_none(), "nothing is held any more");
}

#[test]
fn clicks_drags_and_scrolls_become_mousepad_requests() {
    let mut t = Translator::default();
    let press = Captured::Button { code: BTN_LEFT, pressed: true };
    let release = Captured::Button { code: BTN_LEFT, pressed: false };
    assert_eq!(bodies(&mut t, &[press.clone(), release.clone()]), [json!({ "singleclick": true })]);
    let drag = bodies(&mut t, &[press, Captured::Motion { dx: 3.0, dy: 1.5 }, release]);
    assert_eq!(drag, [json!({ "singlehold": true }), json!({ "dx": 3, "dy": 1 }), json!({ "singlerelease": true })]);
    // Fractions add up instead of each being rounded up by the phone (0.5 is left over).
    let fine = bodies(&mut t, &[Captured::Motion { dx: 0.4, dy: 0.0 }]);
    assert!(fine.is_empty(), "{fine:?}");
    assert_eq!(bodies(&mut t, &[Captured::Motion { dx: 0.0, dy: 0.6 }]), [json!({ "dx": 0, "dy": 1 })]);
    assert_eq!(
        bodies(&mut t, &[Captured::Button { code: BTN_RIGHT, pressed: true }, Captured::Scroll { dx: 0.0, dy: 10.0 }]),
        [json!({ "rightclick": true }), json!({ "scroll": true, "dx": 0.0, "dy": 10.0 })]
    );
}

#[test]
fn keys_become_text_special_keys_or_shortcuts() {
    let mut t = Translator::default();
    let key = |sym, text: &str, base: &str, ctrl| Captured::Key {
        sym,
        text: text.into(),
        base: base.into(),
        ctrl,
        alt: false,
        shift: false,
        logo: false,
    };
    let sent = bodies(
        &mut t,
        &[
            key(0x6ef, "ї", "ї", false),                      // Cyrillic text as typed
            key(xkb::keysyms::KEY_Return, "\r", "\r", false), // Enter
            key(xkb::keysyms::KEY_F5, "", "", false),
            key(0x63, "\u{3}", "c", true),                 // Ctrl+C
            key(xkb::keysyms::KEY_Shift_L, "", "", false), // a modifier alone: nothing
        ],
    );
    assert_eq!(
        sent,
        [
            json!({ "key": "ї" }),
            json!({ "specialKey": 12 }),
            json!({ "specialKey": 25 }),
            json!({ "key": "c", "ctrl": true }),
        ]
    );
}
