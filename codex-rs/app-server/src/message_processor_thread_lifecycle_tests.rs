//! Exercises client attachment, approval routing, and cleanup across thread creation.


use super::ConnectionSessionState;
use super::MessageProcessor;
use crate::outgoing_message::ConnectionId;
use crate::transport::AppServerTransport;
use std::sync::Arc;

async fn send_request(
    processor: &Arc<MessageProcessor>,
    connection_id: ConnectionId,
    session: &Arc<ConnectionSessionState>,
    request: serde_json::Value,
) {
    processor
        .process_request(
            connection_id,
            serde_json::from_value(request).expect("JSON-RPC request"),
            &AppServerTransport::WebSocket {
                bind_address: "127.0.0.1:0".parse().expect("loopback address"),
            },
            Arc::clone(session),
        )
        .await;
}
