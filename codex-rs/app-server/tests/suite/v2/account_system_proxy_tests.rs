//! Browser login must finish enterprise bootstrap when only the system proxy can reach it.

use std::time::Duration;

const TEST_NAME: &str =
    "suite::v2::account_system_proxy::browser_login_bootstraps_through_system_proxy";
const TEST_MODE: &str = "CODEX_APP_SERVER_SYSTEM_PROXY_TEST_MODE";
const BLOCKED_ORIGIN: &str = "http://127.0.0.1:0";
const READ_TIMEOUT: Duration = Duration::from_secs(60);
