use super::typing_diff;

#[test]
fn typing_sends_only_what_changed_at_the_end() {
    assert_eq!(typing_diff("Прив", "Привіт"), (0, "іт".into()));
    assert_eq!(typing_diff("Привіт", "При"), (3, String::new()));
    assert_eq!(typing_diff("abc", "abX"), (1, "X".into()));
    assert_eq!(typing_diff("", ""), (0, String::new()));
}
