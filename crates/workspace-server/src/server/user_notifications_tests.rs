use super::*;

#[test]
fn cursor_is_typed_workspace_account_bound_and_bounded() {
    let c = cursor("w", "a", "after", 7, Some(12)).unwrap();
    assert_eq!(decode(&c, "w", "a", "after").unwrap().position, 7);
    assert!(decode(&c, "other", "a", "after").is_err());
    assert!(decode(&c, "w", "other", "after").is_err());
    assert!(decode(&c, "w", "a", "older").is_err());
    assert!(decode(&"x".repeat(4097), "w", "a", "after").is_err());
    assert!(
        decode(
            &cursor("w", "a", "after", 8, Some(7)).unwrap(),
            "w",
            "a",
            "after"
        )
        .is_err()
    );
}
