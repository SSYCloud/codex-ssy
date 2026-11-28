//! Exercise native name resolution and ordinary TCP through the two-stage Linux launcher.

use super::*;
use codex_utils_cargo_bin::runfiles;
use pretty_assertions::assert_eq;
use socks5_protocol::CommandRequest;
use socks5_protocol::sync::FromIO;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;

#[tokio::test]
async fn transparent_tcp_rejects_incompatible_options_and_untrusted_proxy_ports() {
    let incompatible = "transparent TCP requires managed networking, bubblewrap, and procfs";
    let untrusted = "outside the managed sandbox context";
    let mut env = create_env_from_core_vars();
    strip_proxy_env(&mut env);
    env.insert("ALL_PROXY".into(), "socks5h://127.0.0.1:32101".into());
    for (context, extra, reason) in [
        (None, None, incompatible),
        (Some("{}"), Some("--use-legacy-landlock"), incompatible),
        (Some("{}"), Some("--inherit-pid-namespace"), untrusted),
        (Some("{}"), Some("--no-proc"), incompatible),
        (Some("{}"), None, untrusted),
        (Some(r#"{"loopbackPorts":[32102]}"#), None, untrusted),
    ] {
        let mut options = vec!["--transparent-tcp"];
        options.extend(extra);
        let output = linux_sandbox_command_with_options(
            &["true"],
            &PermissionProfile::read_only(),
            context,
            env.clone(),
            &options,
        )
        .output()
        .await
        .unwrap();
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(reason),
            "{output:?}"
        );
    }
}
