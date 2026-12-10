use super::{account, credentials, uuid_of};
use serde_json::json;

#[test]
fn the_uuid_of_a_user_line_is_read() {
    let line = json!({"type": "user", "uuid": "u-1", "message": {"role": "user"}}).to_string();
    assert_eq!(uuid_of(&line).as_deref(), Some("u-1"));
    assert_eq!(uuid_of(r#"{"type":"user"}"#), None);
    assert_eq!(uuid_of(r#"{"uuid": ""}"#), None);
}

#[test]
fn a_claude_login_is_its_account_its_key_or_its_refresh_token() {
    let said = json!({"oauthAccount": {"accountUuid": "a"}, "numStartups": 4});
    assert_eq!(account(&said), Some("a"));
    assert_eq!(account(&json!({"numStartups": 5})), Some(""));
    // A key login is told by its key.
    assert_eq!(account(&json!({"primaryApiKey": "k1"})), Some("k1"));
    let said = json!({"claudeAiOauth": {"refreshToken": "r1", "accessToken": "a1"}});
    assert_eq!(credentials(&said), Some("r1"));
    assert_eq!(credentials(&json!({})), Some(""));
}
