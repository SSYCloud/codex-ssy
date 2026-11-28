//! Exercise the production client against copied helper packages and startup libraries.

mod common;

use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use codex_install_context::CodexPackageLayout;
use codex_install_context::InstallContext;
use codex_realtime_webrtc::SessionDescription;
use codex_realtime_webrtc::VoiceHost;
use codex_utils_cargo_bin::cargo_bin;
use common::voice_host_command;
use futures::future::BoxFuture;
use pretty_assertions::assert_eq;
use tokio::sync::Notify;
use tokio::sync::mpsc;
use tokio::time::timeout;
use webrtc::data_channel::DataChannel;
use webrtc::peer_connection::MediaEngine;
use webrtc::peer_connection::PeerConnection;
use webrtc::peer_connection::PeerConnectionBuilder;
use webrtc::peer_connection::PeerConnectionEventHandler;
use webrtc::peer_connection::RTCIceConnectionState;
use webrtc::peer_connection::RTCIceGatheringState;
use webrtc::peer_connection::RTCPeerConnectionState;
use webrtc::peer_connection::RTCSessionDescription;
use webrtc::peer_connection::SettingEngine;

const DEADLINE: Duration = Duration::from_secs(/*secs*/ 10);

async fn build_commit() -> Result<String> {
    let output = timeout(
        DEADLINE,
        voice_host_command()?
            .arg("--build-commit")
            .kill_on_drop(true)
            .output(),
    )
    .await??;
    assert!(output.status.success());
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn install_startup_libraries(runtime: &Path) -> Result<()> {
    if !cfg!(any(
        target_os = "macos",
        all(target_os = "linux", target_env = "gnu"),
        all(windows, target_env = "msvc")
    )) {
        return Ok(());
    }
    let source = if codex_utils_cargo_bin::runfiles_available() {
        let resource = format!(
            "../../third_party/voice/native_link_{}_{}/runtime.json",
            std::env::consts::OS,
            std::env::consts::ARCH
        );
        codex_utils_cargo_bin::find_resource!(resource)?
            .parent()
            .context("runtime parent")?
            .to_owned()
    } else {
        std::env::var_os("CODEX_TEST_VOICE_RUNTIME")
            .map(PathBuf::from)
            .context("prepared runtime required for installed helper tests")?
    };
    let libraries = if cfg!(windows) { "bin" } else { "lib" };
    let destination = runtime.join(libraries);
    fs::create_dir_all(&destination)?;
    for entry in fs::read_dir(source.join(libraries))? {
        let entry = entry?;
        // Windows keeps plugins beside startup DLLs. Omit one required plugin
        // so this startup-only fixture cannot initialize the audio runtime.
        if cfg!(windows) && entry.file_name() == "gstcoreelements.dll" {
            continue;
        }
        if entry.path().is_file() {
            fs::copy(entry.path(), destination.join(entry.file_name()))?;
        }
    }
    Ok(())
}

fn install_helper(root: &Path) -> Result<CodexPackageLayout> {
    let bin = root.join("bin");
    let helper_dir = root.join("codex-resources/voice/bin");
    fs::create_dir_all(&bin)?;
    fs::create_dir_all(&helper_dir)?;
    fs::write(root.join("codex-package.json"), "{}")?;
    let app = bin.join(if cfg!(windows) { "codex.exe" } else { "codex" });
    fs::write(&app, [])?;
    let source = cargo_bin("codex-voice-host")?;
    let helper = helper_dir.join(source.file_name().context("helper binary file name")?);
    codex_utils_cargo_bin::copy_executable(&source, &helper)?;
    install_startup_libraries(helper_dir.parent().context("helper runtime directory")?)?;
    InstallContext::from_exe(
        /*is_macos*/ cfg!(target_os = "macos"),
        Some(&app),
        /*method_override*/ None,
    )
    .package_layout
    .context("package layout")
}

#[tokio::test]
async fn installed_client_rejects_mixed_builds_and_missing_helper() -> Result<()> {
    let directory = tempfile::Builder::new()
        .prefix("voice package ")
        .tempdir()?;
    let package = install_helper(directory.path())?;
    let bin = directory.path().join("bin");
    let source = cargo_bin("codex-voice-host")?;
    let helper = directory
        .path()
        .join("codex-resources/voice/bin")
        .join(source.file_name().context("helper binary file name")?);
    VoiceHost::connect(&package, &build_commit().await?)
        .await?
        .close()
        .await?;
    assert!(VoiceHost::connect(&package, "wrong-build").await.is_err());
    // Startup libraries permit handshakes; missing native plugins prevent readiness.
    let host = VoiceHost::connect(&package, &build_commit().await?).await?;
    assert!(host.initialize_runtime().await.is_err());
    // The same executable elsewhere in the package must not become a fallback.
    fs::rename(&helper, bin.join(source.file_name().unwrap()))?;
    assert!(
        VoiceHost::connect(&package, &build_commit().await?)
            .await
            .is_err()
    );
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&source, &helper)?;
        assert!(
            VoiceHost::connect(&package, &build_commit().await?)
                .await
                .is_err()
        );
    }
    Ok(())
}

// Linux permits raw-byte filenames; macOS filesystems reject this name themselves.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn installed_client_accepts_non_utf8_package_path() -> Result<()> {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let directory = tempfile::tempdir()?;
    let root = directory
        .path()
        .join(OsString::from_vec(b"voice-\xff".to_vec()));
    let bin = root.join("bin");
    let helper_dir = root.join("codex-resources/voice/bin");
    fs::create_dir_all(&bin)?;
    fs::create_dir_all(&helper_dir)?;
    fs::write(root.join("codex-package.json"), "{}")?;
    let app = bin.join("codex");
    fs::write(&app, [])?;
    let source = cargo_bin("codex-voice-host")?;
    codex_utils_cargo_bin::copy_executable(&source, &helper_dir.join(source.file_name().unwrap()))?;
    install_startup_libraries(helper_dir.parent().unwrap())?;
    let package = InstallContext::from_exe(
        /*is_macos*/ cfg!(target_os = "macos"),
        Some(&app),
        /*method_override*/ None,
    )
    .package_layout
    .context("package layout")?;
    VoiceHost::connect(&package, &build_commit().await?)
        .await?
        .close()
        .await
}

enum RemoteState {
    Ice(RTCIceConnectionState),
    Peer(RTCPeerConnectionState),
    Channel,
}

struct RemoteEvents {
    channels: mpsc::Sender<Arc<dyn DataChannel>>,
    gathered: Arc<Notify>,
    diagnostics: mpsc::Sender<(Duration, RemoteState)>,
    started: Instant,
}

impl RemoteEvents {
    fn record(&self, state: RemoteState) {
        // Keep only the first 32 events; diagnostics must never wait on the connection driver.
        let _ = self.diagnostics.try_send((self.started.elapsed(), state));
    }
}

impl PeerConnectionEventHandler for RemoteEvents {
    fn on_ice_connection_state_change<'a, 'async_trait>(
        &'a self,
        state: RTCIceConnectionState,
    ) -> BoxFuture<'async_trait, ()>
    where
        'a: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.record(RemoteState::Ice(state)) })
    }

    fn on_connection_state_change<'a, 'async_trait>(
        &'a self,
        state: RTCPeerConnectionState,
    ) -> BoxFuture<'async_trait, ()>
    where
        'a: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.record(RemoteState::Peer(state)) })
    }

    fn on_data_channel<'a, 'async_trait>(
        &'a self,
        channel: Arc<dyn DataChannel>,
    ) -> BoxFuture<'async_trait, ()>
    where
        'a: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            self.record(RemoteState::Channel);
            assert!(
                self.channels.try_send(channel).is_ok(),
                "receiver must accept the event channel"
            );
        })
    }

    fn on_ice_gathering_state_change<'a, 'async_trait>(
        &'a self,
        state: RTCIceGatheringState,
    ) -> BoxFuture<'async_trait, ()>
    where
        'a: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            if state == RTCIceGatheringState::Complete {
                self.gathered.notify_one();
            }
        })
    }
}
