//! Opt-in checks of the persisted Secure Enclave signing and cancellation path.
#![cfg(target_os = "macos")]

use codex_user_verification::UserVerificationProvider;
use codex_user_verification::UserVerificationRequestGuard;
use std::sync::Arc;

const TEST_IDENTITY: &str = "codex-user-verification-hardware-test";

struct TestKey(Arc<dyn UserVerificationProvider>);

impl Drop for TestKey {
    fn drop(&mut self) {
        let deleted = self.0.delete(&UserVerificationRequestGuard::default());
        if !std::thread::panicking() {
            assert!(deleted.is_ok(), "delete the test credential: {deleted:?}");
        }
    }
}
