use super::{typing_diff, whole_pixels};

#[test]
fn slow_motion_on_the_pad_adds_up_to_whole_pixels() {
    use glide_sdk::iced::Vector;
    let mut rest = Vector::ZERO;
    let sent: Vec<(i64, i64)> = (0..4).map(|_| whole_pixels(&mut rest, Vector::new(0.5, -0.25))).collect();
    assert_eq!(sent, [(0, 0), (1, 0), (0, 0), (1, -1)]);
    assert_eq!(rest, Vector::ZERO);
}

#[test]
fn typing_sends_only_what_changed_at_the_end() {
    assert_eq!(typing_diff("Прив", "Привіт"), (0, "іт".into()));
    assert_eq!(typing_diff("Привіт", "При"), (3, String::new()));
    assert_eq!(typing_diff("abc", "abX"), (1, "X".into()));
    assert_eq!(typing_diff("", ""), (0, String::new()));
}
