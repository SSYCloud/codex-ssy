//! Two real agents share the detached board through ordinary HTTP MCP configuration.

use pretty_assertions::assert_eq;
use std::sync::Arc;
use tokio::io::AsyncBufReadExt;

#[path = "../../../message-board/tests/common/mod.rs"]
mod board_host;

#[derive(Clone, Copy, PartialEq, Eq)]
enum BoardMode {
    Config,
    Plugin,
    InMemory,
    Feature,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_shutdown_releases_factory_with_keep_alive_connection() -> anyhow::Result<()> {
    use codex_message_board::MessageBoardHost;
    use tokio::io::AsyncWriteExt;
    use tokio_util::sync::CancellationToken;

    // Exercise the cross-worker race between connection completion and service drop.
    for iteration in 0..256 {
        let caller = codex_protocol::ThreadId::new();
        let host = Arc::new(board_host::Host {
            members: [(caller, codex_protocol::AgentPath::root())].into(),
            clock: Default::default(),
            fail_clock: Default::default(),
            agent_path_calls: Default::default(),
            active: Default::default(),
            fail_notifications: Default::default(),
            notifications: Default::default(),
        });
        let host_state = Arc::downgrade(&host);
        let board = Arc::new(codex_message_board::InMemoryAgentMessageBoard::new(
            caller.into(),
            host.clone(),
        ));
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        let address = listener.local_addr()?;
        let cancellation = CancellationToken::new();
        let shutdown = cancellation.clone();
        let connection = tokio::spawn(async move {
            let _shutdown = shutdown.drop_guard();
            let mut stream = tokio::net::TcpStream::connect(address).await?;
            // An unauthenticated request retains the HTTP service without ever
            // creating an MCP handler. HTTP/1.1 keeps this connection alive.
            stream
                .write_all(b"GET /mcp HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .await?;
            let mut stream = tokio::io::BufReader::new(stream);
            let mut line = String::new();
            stream.read_line(&mut line).await?;
            assert_eq!(line, "HTTP/1.1 401 Unauthorized\r\n");
            while line != "\r\n" {
                line.clear();
                anyhow::ensure!(
                    stream.read_line(&mut line).await? != 0,
                    "incomplete response"
                );
            }
            // The completed task retains the open socket until shutdown returns.
            Ok::<_, anyhow::Error>(stream)
        });
        codex_message_board_mcp::serve_http(
            listener,
            "keep-alive-test-token".into(),
            rmcp::transport::StreamableHttpServerConfig::default()
                .with_cancellation_token(cancellation),
            move |caller, _session_id| {
                let host = host.clone();
                let board = board.clone();
                async move {
                    let path = host.agent_path(caller).await.map_err(|error| {
                        rmcp::ErrorData::invalid_params(error.to_string(), /*data*/ None)
                    })?;
                    Ok(codex_message_board_mcp::MessageBoardMcpServer::new(
                        &codex_message_board::MessageBoardTool::DISCUSSION,
                        board,
                        caller,
                        path,
                    ))
                }
            },
        )
        .await?;
        assert!(
            host_state.upgrade().is_none(),
            "factory retained the board on iteration {iteration}",
        );
        drop(connection.await??);
    }
    Ok(())
}
