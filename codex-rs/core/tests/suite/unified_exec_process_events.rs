use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use codex_protocol::permissions::FileSystemAccessMode;
use core_test_support::startup::STARTUP_TIMEOUT;
use futures::SinkExt;
use futures::StreamExt;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message;

const CALL_ID: &str = "pushed-remote-process-events";
const POLL_CALL_ID: &str = "poll-remote-process-events";
const DRAIN_POLL_CALL_ID: &str = "poll-during-remote-drain";
const COMPLETE_OUTPUT: &str = "pushed remote output\n";
const RECOVERED_OUTPUT: &str = "recovered missing output\n";
const RETAINED_OUTPUT: &str = "retained output\n";
const REPLAY_OUTPUT_EVENT_COUNT: u64 = 1024;
const REPLAY_RETAINED_OUTPUT_SEQ: u64 = 800;

#[derive(Debug, Clone, Copy)]
#[cfg_attr(windows, allow(dead_code))]
enum PushedExecScenario {
    Complete,
    CredentialMasking,
    CredentialMaskingCustomProvidersUnsupported,
    CredentialMaskingUnsupportedShell,
    CredentialMaskingUnsupported,
    OutputAfterExit,
    OutputAfterRecoveredExit,
    OutputOpenAtDeadline,
    OutputOpenAtFinalPoll,
    OutputOpenWhenCancelled,
    OutputOpenWhenResumableCancelled,
    OutputOpenWhenTerminated,
    OutputOpenWhenTerminatedBeforeYield,
    CodexPath,
    CodexPathDefaultFeature,
    CodexPathDisabledFeature,
    CodexPathWithExplicitOverride,
    UnusableCodexPath,
    DirectDenied { output_closed: bool },
    DenyWin,
    DenyWinUnchanged,
    DenyOldLinux,
    DenyOldLinuxWithRoot(FileSystemAccessMode),
    DenyLinux,
    ElevatedPowerShell,
    RejectedLongWindowsDangerousCommand,
    SandboxedInterceptedPatch,
    SandboxedDirectPatch,
    SandboxedDirectPatchDenied,
    SandboxedDirectPatchRetry,
    UnsandboxedInterceptedPatch,
    FullDiskInterceptedPatch,
    LegacyExit,
    ReplayGap,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ManagedNetworkScenario {
    None,
    Enabled { policy_callbacks: bool },
    Disabled,
}

#[derive(Debug)]
struct PushedExecServerResult {
    process_read_requests: usize,
    process_start: Value,
}

async fn read_exec_server_json(
    websocket: &mut WebSocketStream<TcpStream>,
    wait: Duration,
) -> Value {
    loop {
        match timeout(wait, websocket.next())
            .await
            .expect("websocket read should not time out")
            .expect("websocket should stay open")
            .expect("websocket frame should read")
        {
            Message::Text(text) => {
                return serde_json::from_str(text.as_ref()).expect("valid JSON-RPC message");
            }
            Message::Binary(bytes) => {
                return serde_json::from_slice(bytes.as_ref()).expect("valid JSON-RPC message");
            }
            Message::Ping(_) | Message::Pong(_) => {}
            other => panic!("expected JSON-RPC message, got {other:?}"),
        }
    }
}

async fn send_exec_server_json(websocket: &mut WebSocketStream<TcpStream>, message: Value) {
    websocket
        .send(Message::Text(message.to_string().into()))
        .await
        .expect("exec-server message should send");
}

async fn accept_initialized_exec_server(listener: TcpListener) -> WebSocketStream<TcpStream> {
    let (stream, _) = listener.accept().await.expect("connection");
    let mut websocket = accept_async(stream).await.expect("websocket handshake");

    let initialize = read_exec_server_json(&mut websocket, Duration::from_secs(/*secs*/ 5)).await;
    assert_eq!(initialize["method"], "initialize");
    send_exec_server_json(
        &mut websocket,
        json!({
            "id": initialize["id"],
            "result": { "sessionId": "test-session" }
        }),
    )
    .await;
    let initialized = read_exec_server_json(&mut websocket, Duration::from_secs(/*secs*/ 5)).await;
    assert_eq!(initialized["method"], "initialized");

    websocket
}

async fn send_environment_info(
    websocket: &mut WebSocketStream<TcpStream>,
    scenario: PushedExecScenario,
) {
    let info = read_exec_server_json(websocket, STARTUP_TIMEOUT).await;
    assert_eq!(info["method"], "environment/info");
    respond_environment_info(websocket, &info["id"], scenario).await;
}

async fn respond_environment_info(
    websocket: &mut WebSocketStream<TcpStream>,
    id: &Value,
    scenario: PushedExecScenario,
) {
    let shell = if matches!(
        scenario,
        PushedExecScenario::DenyWin
            | PushedExecScenario::DenyWinUnchanged
            | PushedExecScenario::ElevatedPowerShell
            | PushedExecScenario::RejectedLongWindowsDangerousCommand
    ) {
        json!({ "name": "powershell", "path": "C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe" })
    } else if matches!(
        scenario,
        PushedExecScenario::CredentialMaskingUnsupportedShell
    ) {
        json!({ "name": "sh", "path": "/bin/sh" })
    } else if matches!(
        scenario,
        PushedExecScenario::CredentialMasking
            | PushedExecScenario::CredentialMaskingCustomProvidersUnsupported
            | PushedExecScenario::CredentialMaskingUnsupported
    ) {
        json!({ "name": "bash", "path": "/bin/bash" })
    } else {
        json!({ "name": "zsh", "path": "/bin/zsh" })
    };
    let platform_os = match scenario {
        PushedExecScenario::DenyWin
        | PushedExecScenario::DenyWinUnchanged
        | PushedExecScenario::RejectedLongWindowsDangerousCommand => Some("windows"),
        PushedExecScenario::DenyOldLinux
        | PushedExecScenario::DenyOldLinuxWithRoot(_)
        | PushedExecScenario::DenyLinux
        | PushedExecScenario::CredentialMasking
        | PushedExecScenario::CredentialMaskingCustomProvidersUnsupported
        | PushedExecScenario::CredentialMaskingUnsupportedShell
        | PushedExecScenario::CredentialMaskingUnsupported => Some("linux"),
        _ => None,
    };
    let mut capabilities = json!({ "networkProxyLaunch": true });
    if matches!(
        scenario,
        PushedExecScenario::CredentialMasking
            | PushedExecScenario::CredentialMaskingCustomProvidersUnsupported
            | PushedExecScenario::CredentialMaskingUnsupportedShell
    ) {
        capabilities["credentialMasking"] = json!(true);
    }
    if matches!(
        scenario,
        PushedExecScenario::DenyOldLinuxWithRoot(_) | PushedExecScenario::DenyLinux
    ) {
        capabilities["linuxRootWritePreservesDevices"] = json!(true);
    }
    if matches!(scenario, PushedExecScenario::DenyLinux) {
        capabilities["linuxApprovedRootWritePreservesRestrictions"] = json!(true);
    }
    let mut response = json!({
        "id": id,
        "result": {
            "shell": shell,
            "platformOs": platform_os,
            "capabilities": capabilities,
        }
    });
    if matches!(
        scenario,
        PushedExecScenario::CodexPath
            | PushedExecScenario::CodexPathDefaultFeature
            | PushedExecScenario::CodexPathDisabledFeature
            | PushedExecScenario::CodexPathWithExplicitOverride
    ) {
        response["result"]["prependPathDirs"] = json!([
            "file:///executor/codex-path",
            "file:///executor/extra-tools",
        ]);
    } else if matches!(scenario, PushedExecScenario::UnusableCodexPath) {
        response["result"]["prependPathDirs"] = json!(["file:///executor/codex%3Apath"]);
    }
    send_exec_server_json(websocket, response).await;
}

async fn serve_exec_with_pushed_events(
    listener: TcpListener,
    scenario: PushedExecScenario,
    process_started: Arc<AtomicBool>,
    output_ready: Arc<tokio::sync::Notify>,
    drain_read_ready: Arc<tokio::sync::Notify>,
) -> PushedExecServerResult {
    let unrestricted_patch = matches!(
        scenario,
        PushedExecScenario::UnsandboxedInterceptedPatch
            | PushedExecScenario::FullDiskInterceptedPatch
    );
    let mut websocket = accept_initialized_exec_server(listener).await;
    send_environment_info(&mut websocket, scenario).await;

    let process_start = loop {
        // The runtime may still be finishing local setup before its first tool call.
        let request = read_exec_server_json(&mut websocket, STARTUP_TIMEOUT).await;
        match request["method"].as_str() {
            Some("process/start") => {
                process_started.store(true, Ordering::SeqCst);
                break request;
            }
            Some("environment/info") => {
                respond_environment_info(&mut websocket, &request["id"], scenario).await;
            }
            Some("fs/getMetadata") => {
                send_exec_server_json(
                    &mut websocket,
                    json!({
                        "id": request["id"],
                        "error": { "code": -32004, "message": "not found" }
                    }),
                )
                .await;
            }
            Some("fs/readFile")
                if matches!(
                    scenario,
                    PushedExecScenario::SandboxedInterceptedPatch
                        | PushedExecScenario::SandboxedDirectPatch
                        | PushedExecScenario::SandboxedDirectPatchDenied
                        | PushedExecScenario::SandboxedDirectPatchRetry
                ) =>
            {
                if !request["params"]["sandbox"].is_null() {
                    assert_eq!(request["params"]["sandbox"]["cwd"], "file:///C:/workspace");
                    assert_eq!(
                        request["params"]["sandbox"]["workspaceRoots"],
                        json!(["file:///C:/workspace", "file:///D:/other-workspace"])
                    );
                    assert_eq!(
                        request["params"]["sandbox"]["windowsSandboxLevel"],
                        "restricted-token"
                    );
                }
                send_exec_server_json(
                    &mut websocket,
                    json!({
                        "id": request["id"],
                        "result": { "dataBase64": BASE64_STANDARD.encode("old\n") }
                    }),
                )
                .await;
            }
            Some("fs/readFile") if unrestricted_patch => {
                send_exec_server_json(
                    &mut websocket,
                    json!({
                        "id": request["id"],
                        "error": { "code": -32004, "message": "not found" }
                    }),
                )
                .await;
            }
            Some("fs/writeFile")
                if matches!(
                    scenario,
                    PushedExecScenario::SandboxedDirectPatchDenied
                        | PushedExecScenario::SandboxedDirectPatchRetry
                ) && !request["params"]["sandbox"].is_null() =>
            {
                send_exec_server_json(
                    &mut websocket,
                    json!({
                        "id": request["id"],
                        "error": { "code": -32600, "message": "Access is denied. (os error 5)" }
                    }),
                )
                .await;
                if matches!(scenario, PushedExecScenario::SandboxedDirectPatchDenied) {
                    return PushedExecServerResult {
                        process_read_requests: 0,
                        process_start: request,
                    };
                }
            }
            Some("fs/writeFile")
                if matches!(
                    scenario,
                    PushedExecScenario::SandboxedInterceptedPatch
                        | PushedExecScenario::SandboxedDirectPatch
                        | PushedExecScenario::SandboxedDirectPatchRetry
                        | PushedExecScenario::UnsandboxedInterceptedPatch
                        | PushedExecScenario::FullDiskInterceptedPatch
                ) =>
            {
                send_exec_server_json(&mut websocket, json!({ "id": request["id"], "result": {} }))
                    .await;
                return PushedExecServerResult {
                    process_read_requests: 0,
                    process_start: request,
                };
            }
            Some("fs/canonicalize") => {
                send_exec_server_json(
                    &mut websocket,
                    json!({
                        "id": request["id"],
                        "result": { "path": request["params"]["path"] }
                    }),
                )
                .await;
            }
            Some("fs/walk") => {
                send_exec_server_json(
                    &mut websocket,
                    json!({
                        "id": request["id"],
                        "result": { "entries": [], "errors": [], "truncated": false }
                    }),
                )
                .await;
            }
            method => panic!("unexpected exec-server request before process/start: {method:?}"),
        }
    };
    let process_id = process_start["params"]["processId"]
        .as_str()
        .expect("process/start should include processId")
        .to_string();

    let replay_output = |seq| -> &'static [u8] {
        match seq {
            1 => RECOVERED_OUTPUT.as_bytes(),
            REPLAY_RETAINED_OUTPUT_SEQ => RETAINED_OUTPUT.as_bytes(),
            _ => b"x",
        }
    };
    let replay_stream = |seq| if seq == 1 { "stderr" } else { "stdout" };
    if matches!(scenario, PushedExecScenario::ReplayGap) {
        // The process replay log retains 256 events. This burst is much larger
        // than both that log and the JSON-RPC event queue, so the reader must
        // apply enough notifications to evict seq 1 before it can read the
        // start response. The total output stays well below the server's 1 MiB
        // retained-output limit, making the subsequent read genuinely able to
        // recover every missing chunk.
        for seq in 1..=REPLAY_OUTPUT_EVENT_COUNT {
            send_exec_server_json(
                &mut websocket,
                json!({
                    "method": "process/output",
                    "params": {
                        "processId": &process_id,
                        "seq": seq,
                        "stream": replay_stream(seq),
                        "chunk": BASE64_STANDARD.encode(replay_output(seq)),
                    }
                }),
            )
            .await;
        }
        send_exec_server_json(
            &mut websocket,
            json!({
                "method": "process/exited",
                "params": {
                    "processId": &process_id,
                    "seq": REPLAY_OUTPUT_EVENT_COUNT + 1,
                    "exitCode": 0,
                    "sandboxDenied": false,
                }
            }),
        )
        .await;
    }

    send_exec_server_json(
        &mut websocket,
        json!({
            "id": process_start["id"],
            "result": { "processId": &process_id }
        }),
    )
    .await;

    let output_stays_open = matches!(
        scenario,
        PushedExecScenario::OutputOpenAtDeadline
            | PushedExecScenario::OutputOpenAtFinalPoll
            | PushedExecScenario::OutputOpenWhenCancelled
            | PushedExecScenario::OutputOpenWhenResumableCancelled
            | PushedExecScenario::OutputOpenWhenTerminated
            | PushedExecScenario::OutputOpenWhenTerminatedBeforeYield
    );
    if output_stays_open || matches!(scenario, PushedExecScenario::OutputAfterExit) {
        output_ready.notified().await;
    }
    let mut process_read_requests = 0;
    match scenario {
        PushedExecScenario::OutputAfterExit
        | PushedExecScenario::OutputAfterRecoveredExit
        | PushedExecScenario::OutputOpenAtDeadline
        | PushedExecScenario::OutputOpenAtFinalPoll
        | PushedExecScenario::OutputOpenWhenCancelled
        | PushedExecScenario::OutputOpenWhenResumableCancelled
        | PushedExecScenario::OutputOpenWhenTerminated
        | PushedExecScenario::OutputOpenWhenTerminatedBeforeYield => {
            send_exec_server_json(
                &mut websocket,
                json!({
                    "method": "process/output",
                    "params": {
                        "processId": &process_id,
                        "seq": 1,
                        "stream": "stdout",
                        "chunk": BASE64_STANDARD.encode("pushed "),
                    }
                }),
            )
            .await;
            let mut exit = json!({
                "method": "process/exited",
                "params": {
                    "processId": &process_id,
                    "seq": 2,
                    "exitCode": 0,
                }
            });
            if !matches!(scenario, PushedExecScenario::OutputAfterRecoveredExit) {
                exit["params"]["sandboxDenied"] = json!(false);
            }
            send_exec_server_json(&mut websocket, exit).await;
            if matches!(scenario, PushedExecScenario::OutputAfterRecoveredExit) {
                let read = read_exec_server_json(&mut websocket, STARTUP_TIMEOUT).await;
                assert_eq!(read["method"], "process/read");
                process_read_requests += 1;
                send_exec_server_json(
                    &mut websocket,
                    json!({
                        "id": read["id"],
                        "result": {
                            "chunks": [],
                            "nextSeq": 3,
                            "exited": true,
                            "exitCode": 0,
                            "closed": false,
                            "failure": null,
                            "sandboxDenied": false,
                        }
                    }),
                )
                .await;
            }
            if matches!(scenario, PushedExecScenario::OutputAfterExit) {
                // Keep the tail in transit until the initial collection yields.
                output_ready.notified().await;
            }
            // Model foreground output delayed in transit beyond the local post-exit grace.
            // An active final poll must also outlive the five-second background drain.
            tokio::time::sleep(
                if matches!(scenario, PushedExecScenario::OutputOpenAtFinalPoll) {
                    Duration::from_secs(6)
                } else {
                    Duration::from_millis(250)
                },
            )
            .await;
            if !matches!(scenario, PushedExecScenario::OutputOpenAtDeadline) {
                send_exec_server_json(
                    &mut websocket,
                    json!({
                        "method": "process/output",
                        "params": {
                            "processId": &process_id,
                            "seq": 3,
                            "stream": "stdout",
                            "chunk": BASE64_STANDARD.encode("remote output\n"),
                        }
                    }),
                )
                .await;
            }
            if !output_stays_open || matches!(scenario, PushedExecScenario::OutputOpenAtFinalPoll) {
                send_exec_server_json(
                    &mut websocket,
                    json!({
                        "method": "process/closed",
                        "params": { "processId": &process_id, "seq": 4 }
                    }),
                )
                .await;
            }
        }
        PushedExecScenario::Complete
        | PushedExecScenario::CredentialMasking
        | PushedExecScenario::CredentialMaskingCustomProvidersUnsupported
        | PushedExecScenario::CredentialMaskingUnsupportedShell
        | PushedExecScenario::CredentialMaskingUnsupported
        | PushedExecScenario::DenyWin
        | PushedExecScenario::DenyWinUnchanged
        | PushedExecScenario::DenyOldLinux
        | PushedExecScenario::DenyOldLinuxWithRoot(_)
        | PushedExecScenario::DenyLinux
        | PushedExecScenario::CodexPath
        | PushedExecScenario::CodexPathDefaultFeature
        | PushedExecScenario::CodexPathDisabledFeature
        | PushedExecScenario::CodexPathWithExplicitOverride
        | PushedExecScenario::UnusableCodexPath
        | PushedExecScenario::ElevatedPowerShell => {
            let encoded_output = BASE64_STANDARD.encode(COMPLETE_OUTPUT);
            for message in [
                json!({
                    "method": "process/output",
                    "params": {
                        "processId": &process_id,
                        "seq": 1,
                        "stream": "stdout",
                        "chunk": encoded_output,
                    }
                }),
                json!({
                    "method": "process/exited",
                    "params": {
                        "processId": &process_id,
                        "seq": 2,
                        "exitCode": 0,
                        "sandboxDenied": false,
                    }
                }),
                json!({
                    "method": "process/closed",
                    "params": { "processId": &process_id, "seq": 3 }
                }),
            ] {
                send_exec_server_json(&mut websocket, message).await;
            }
        }
        PushedExecScenario::RejectedLongWindowsDangerousCommand => {
            panic!("dangerous command must not reach the executor")
        }
        PushedExecScenario::DirectDenied { output_closed } => {
            send_exec_server_json(
                &mut websocket,
                json!({
                    "method": "process/exited",
                    "params": {
                        "processId": &process_id,
                        "seq": 1,
                        "exitCode": 1,
                        "sandboxDenied": true,
                    }
                }),
            )
            .await;
            if output_closed {
                send_exec_server_json(
                    &mut websocket,
                    json!({
                        "method": "process/closed",
                        "params": { "processId": &process_id, "seq": 2 }
                    }),
                )
                .await;
            }
        }
        PushedExecScenario::SandboxedInterceptedPatch
        | PushedExecScenario::SandboxedDirectPatch
        | PushedExecScenario::SandboxedDirectPatchDenied
        | PushedExecScenario::SandboxedDirectPatchRetry => {
            panic!("cross-platform sandboxed patches must use the remote filesystem")
        }
        PushedExecScenario::UnsandboxedInterceptedPatch
        | PushedExecScenario::FullDiskInterceptedPatch => {
            panic!("unsandboxed intercepted patches must write through the remote filesystem")
        }
        PushedExecScenario::LegacyExit => {
            send_exec_server_json(
                &mut websocket,
                json!({
                    "method": "process/exited",
                    "params": {
                        "processId": &process_id,
                        "seq": 1,
                        "exitCode": 1,
                    }
                }),
            )
            .await;
        }
        PushedExecScenario::ReplayGap => {}
    }

    let mut pending_drain_response = None;
    loop {
        let wait = if output_stays_open {
            STARTUP_TIMEOUT
        } else {
            Duration::from_secs(/*secs*/ 5)
        };
        let request = tokio::select! {
            request = read_exec_server_json(&mut websocket, wait) => request,
            _ = output_ready.notified(), if pending_drain_response.is_some() => {
                send_exec_server_json(
                    &mut websocket,
                    pending_drain_response.take().expect("pending final read"),
                ).await;
                continue;
            }
        };
        match request["method"].as_str() {
            Some("fs/getMetadata") => {
                // Starting the polling turn still needs filesystem metadata while the read waits.
                send_exec_server_json(
                    &mut websocket,
                    json!({
                        "id": request["id"],
                        "error": { "code": -32004, "message": "not found" }
                    }),
                )
                .await;
            }
            Some("process/read") => {
                process_read_requests += 1;
                let result = match scenario {
                    PushedExecScenario::OutputOpenAtDeadline => {
                        assert_eq!(request["params"]["afterSeq"], 2);
                        // Hold the final read until a later poll yields its buffered output.
                        // The tail remains recoverable even after that poll's deadline.
                        drain_read_ready.notify_one();
                        json!({
                            "chunks": [{
                                "seq": 3,
                                "stream": "stdout",
                                "chunk": BASE64_STANDARD.encode("remote output\n"),
                            }],
                            "nextSeq": 4,
                            "exited": true,
                            "exitCode": 0,
                            "closed": false,
                            "failure": null,
                            "sandboxDenied": false,
                        })
                    }
                    PushedExecScenario::OutputOpenWhenResumableCancelled => json!({
                        "chunks": [],
                        "nextSeq": 4,
                        "exited": true,
                        "exitCode": 0,
                        "closed": false,
                        "failure": null,
                        "sandboxDenied": false,
                    }),
                    PushedExecScenario::OutputAfterExit
                    | PushedExecScenario::OutputAfterRecoveredExit
                    | PushedExecScenario::OutputOpenAtFinalPoll
                    | PushedExecScenario::OutputOpenWhenCancelled
                    | PushedExecScenario::OutputOpenWhenTerminated
                    | PushedExecScenario::OutputOpenWhenTerminatedBeforeYield => {
                        panic!("unexpected read after the delayed-output sequence")
                    }
                    PushedExecScenario::Complete
                    | PushedExecScenario::CredentialMasking
                    | PushedExecScenario::CredentialMaskingCustomProvidersUnsupported
                    | PushedExecScenario::CredentialMaskingUnsupportedShell
                    | PushedExecScenario::CredentialMaskingUnsupported
                    | PushedExecScenario::CodexPath
                    | PushedExecScenario::CodexPathDefaultFeature
                    | PushedExecScenario::CodexPathDisabledFeature
                    | PushedExecScenario::CodexPathWithExplicitOverride
                    | PushedExecScenario::UnusableCodexPath => json!({
                        "chunks": [{
                            "seq": 1,
                            "stream": "stdout",
                            "chunk": BASE64_STANDARD.encode(COMPLETE_OUTPUT),
                        }],
                        "nextSeq": 4,
                        "exited": true,
                        "exitCode": 0,
                        "closed": true,
                        "failure": null,
                        "sandboxDenied": false,
                    }),
                    PushedExecScenario::DirectDenied { output_closed } => json!({
                        "chunks": [],
                        "nextSeq": if output_closed { 3 } else { 2 },
                        "exited": true,
                        "exitCode": 1,
                        "closed": output_closed,
                        "failure": null,
                        "sandboxDenied": true,
                    }),
                    PushedExecScenario::DenyWin
                    | PushedExecScenario::DenyWinUnchanged
                    | PushedExecScenario::DenyOldLinux
                    | PushedExecScenario::DenyOldLinuxWithRoot(_)
                    | PushedExecScenario::DenyLinux
                    | PushedExecScenario::ElevatedPowerShell => {
                        panic!("completed remote PowerShell must not read a remote process")
                    }
                    PushedExecScenario::RejectedLongWindowsDangerousCommand => {
                        panic!("dangerous command must not read a remote process")
                    }
                    PushedExecScenario::SandboxedInterceptedPatch
                    | PushedExecScenario::SandboxedDirectPatch
                    | PushedExecScenario::SandboxedDirectPatchDenied
                    | PushedExecScenario::SandboxedDirectPatchRetry => {
                        panic!("cross-platform sandboxed patches must not read a remote process")
                    }
                    PushedExecScenario::UnsandboxedInterceptedPatch
                    | PushedExecScenario::FullDiskInterceptedPatch => {
                        panic!("unsandboxed intercepted patches must not read a remote process")
                    }
                    PushedExecScenario::LegacyExit => json!({
                        "chunks": [],
                        "nextSeq": 3,
                        "exited": true,
                        "exitCode": 1,
                        "closed": true,
                        "failure": null,
                        "sandboxDenied": true,
                    }),
                    PushedExecScenario::ReplayGap => {
                        let chunks = (1..=REPLAY_OUTPUT_EVENT_COUNT)
                            .map(|seq| {
                                json!({
                                    "seq": seq,
                                    "stream": replay_stream(seq),
                                    "chunk": BASE64_STANDARD.encode(replay_output(seq)),
                                })
                            })
                            .collect::<Vec<_>>();
                        json!({
                            "chunks": chunks,
                            "nextSeq": REPLAY_OUTPUT_EVENT_COUNT + 2,
                            "exited": true,
                            "exitCode": 0,
                            "closed": false,
                            "failure": null,
                            "sandboxDenied": false,
                        })
                    }
                };
                let response = json!({ "id": request["id"], "result": result });
                if matches!(scenario, PushedExecScenario::OutputOpenAtDeadline) {
                    pending_drain_response = Some(response);
                } else {
                    send_exec_server_json(&mut websocket, response).await;
                }
                if matches!(scenario, PushedExecScenario::ReplayGap) && process_read_requests == 1 {
                    send_exec_server_json(
                        &mut websocket,
                        json!({
                            "method": "process/closed",
                            "params": {
                                "processId": &process_id,
                                "seq": REPLAY_OUTPUT_EVENT_COUNT + 2,
                            }
                        }),
                    )
                    .await;
                }
            }
            Some("process/terminate") => {
                send_exec_server_json(
                    &mut websocket,
                    json!({
                        "id": request["id"],
                        "result": { "running": false }
                    }),
                )
                .await;
                return PushedExecServerResult {
                    process_read_requests,
                    process_start,
                };
            }
            method => panic!("unexpected exec-server request: {method:?}"),
        }
    }
}

#[path = "network_approval_completion.rs"]
mod network_approval_completion;
