//! Exercise recommended-plugin metadata after resuming with another account.

use super::*;
use base64::Engine;

fn actor_token(actor: &str) -> String {
    let claims = json!({
        "exp": 4_102_444_800_u64,
        "session_id": format!("session-{actor}"),
        "iss": "https://auth.openai.com",
        "https://api.openai.com/auth": {
            "chatgpt_user_id": format!("user-{actor}"),
            "chatgpt_account_id": format!("account-{actor}"),
        },
    });
    format!(
        "e30.{}.c2ln",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string())
    )
}
