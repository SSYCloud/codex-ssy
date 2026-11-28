//! Password-repair admission. Native tokens require the disposable Windows Sandbox fixture.

use std::os::windows::io::FromRawHandle;
use std::os::windows::io::OwnedHandle;

use super::credentials_need_repair;
use crate::registered_runtime::registered_packages;
use anyhow::Result;
use anyhow::anyhow;
use codex_windows_sandbox::InstallationRecord;
use codex_windows_sandbox::RuntimeAccountRegistration;
use codex_windows_sandbox::RuntimeRegistration;
use codex_windows_sandbox::SandboxAccountCredentialMismatch;
use codex_windows_sandbox::SandboxRuntimeAccount;
use codex_windows_sandbox::SandboxRuntimeAccount::Offline;
use codex_windows_sandbox::SandboxRuntimeAccount::Online;
use codex_windows_sandbox::resolve_sid;
use codex_windows_sandbox::string_from_sid_bytes;
use codex_windows_sandbox::to_wide;
use pretty_assertions::assert_eq;
use windows_sys::Win32::Security::LOGON32_LOGON_INTERACTIVE;
use windows_sys::Win32::Security::LOGON32_PROVIDER_DEFAULT;
use windows_sys::Win32::Security::LogonUserW;

fn recorded_installation(accounts: &[SandboxRuntimeAccount]) -> InstallationRecord {
    InstallationRecord {
        user_sid: "S-1-5-21-0-0-0-1000".into(),
        codex_home: std::path::PathBuf::from(r"C:\codex-registered-test"),
        session_id: 0,
        desktop_installation: None,
        runtime: Some(RuntimeRegistration {
            package_family: "Codex.SandboxFixture_8wekyb3d8bbwe".into(),
            accounts: accounts
                .iter()
                .map(|&account| RuntimeAccountRegistration {
                    cleanup_logon_pending: false,
                    account,
                    user_sid: format!("test-{account:?}"),
                    alias_path: None,
                })
                .collect(),
            metadata_roots: Vec::new(),
            ready_package: None,
            retiring: None,
        }),
    }
}

#[test]
fn unrelated_errors_never_admit_password_repair() {
    for records in [vec![], vec![Offline], vec![Offline, Online]] {
        let record = recorded_installation(&records);
        for policy_failure in [Offline, Online] {
            let error = credentials_need_repair(
                &record,
                |account| {
                    if account == policy_failure {
                        Err(anyhow!("policy"))
                    } else {
                        Err(anyhow!(SandboxAccountCredentialMismatch))
                    }
                },
                registered_packages,
            )
            .unwrap_err();
            assert_eq!(error.to_string(), "policy");
        }
    }
}

#[test]
fn malformed_records_never_admit_password_repair() {
    for (accounts, expected) in [
        (
            vec![Offline, Offline],
            "runtime registration record contains duplicate accounts",
        ),
        (
            vec![Online, Online],
            "runtime registration record contains duplicate accounts",
        ),
        (
            vec![Offline, Online, Offline],
            "runtime registration record has too many accounts",
        ),
    ] {
        let error = credentials_need_repair(
            &recorded_installation(&accounts),
            |_| Err(anyhow!(SandboxAccountCredentialMismatch)),
            registered_packages,
        )
        .unwrap_err();
        assert_eq!(error.to_string(), expected);
    }
}

// Only in a disposable Windows Sandbox with newly created Offline/Online accounts.
// The fixture sets SANDBOX_REPAIR_TEST_GROUPS to healthy, administrator, or missing;
// never read or modify real credential stores.
