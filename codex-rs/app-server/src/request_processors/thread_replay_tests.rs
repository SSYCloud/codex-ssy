#![cfg(test)]
//! Checks stalled thread resume replay against the bounded outbound router.

use crate::outgoing_message::OutgoingMessage;
use crate::transport::QueuedOutgoingMessage;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::timeout;

async fn next_message(writer: &mut mpsc::Receiver<QueuedOutgoingMessage>) -> QueuedOutgoingMessage {
    timeout(Duration::from_secs(5), async {
        loop {
            let queued = writer.recv().await.expect("connection closed");
            if !matches!(queued.message, OutgoingMessage::AppServerNotification(_)) {
                return queued;
            }
        }
    })
    .await
    .expect("expected resume response or replayed request")
}
