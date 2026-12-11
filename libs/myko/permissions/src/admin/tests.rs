#![allow(clippy::panic_in_result_fn, reason = "assertions report test failures")]

use super::*;

#[test]
fn configured_email_is_normalized_and_matches_without_case() -> PermissionResult<()> {
    let email = AdminEmail::new(" Owner@Example.COM ")?;
    assert!(email.matches_email("owner@example.com"));
    assert!(!email.matches_email("other@example.com"));
    assert!(AdminEmail::new("not an email").is_err());
    Ok(())
}
