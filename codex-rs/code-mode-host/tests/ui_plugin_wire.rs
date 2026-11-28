//! Exercises the child protocol without the parent supervisor or session APIs.

use anyhow::Context;
use codex_plugin_host::PluginProcess;
use codex_plugin_host::protocol::Packet;
use futures::SinkExt;
use futures::StreamExt;

async fn send(
    child: &mut PluginProcess,
    instance: u64,
    message: serde_json::Value,
) -> anyhow::Result<()> {
    let (input, _) = child.pipes();
    input
        .send(serde_json::to_vec(&Packet { instance, message })?.into())
        .await?;
    Ok(())
}

async fn receive(child: &mut PluginProcess) -> anyhow::Result<(u64, serde_json::Value)> {
    let (_, output) = child.pipes();
    let packet: Packet<serde_json::Value> = serde_json::from_slice(
        &output
            .next()
            .await
            .context("plugin child closed stdout")??,
    )?;
    Ok((packet.instance, packet.message))
}
