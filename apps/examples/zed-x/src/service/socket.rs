//! Live feeds over a WebSocket, for viewers whose network blocks the WebRTC UDP ports.

use std::{sync::Arc, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use axum::{
    extract::{
        State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::StatusCode,
    response::{IntoResponse, Response},
};
use futures_util::{SinkExt, StreamExt, future::select_all};
use serde::Deserialize;
use serde_json::json;
use tokio::{sync::broadcast::error::RecvError, time::timeout};

use super::{Service, webrtc};
use crate::media::{Codec, Unit};

const REQUEST: Duration = Duration::from_secs(10);
/// Longer than any capture deadline, so a stalled feed or viewer ends the stream.
const UNIT_DEADLINE: Duration = Duration::from_secs(3);
const CODEC_DATA: &[u8] = b"codec_data=(buffer)";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    feeds: Vec<String>,
    token: String,
}

pub(super) async fn upgrade(
    State(service): State<Arc<Service>>,
    upgrade: WebSocketUpgrade,
) -> Response {
    if service.rtc_range.is_none() {
        return StatusCode::NOT_FOUND.into_response();
    }
    upgrade.on_upgrade(move |mut socket| async move {
        if let Err(error) = serve(&service, &mut socket).await {
            tracing::info!(error = format!("{error:#}"), "WebSocket viewer ended");
            let message = json!({"error": error.to_string()}).to_string();
            let _ = timeout(UNIT_DEADLINE, socket.send(Message::Text(message.into()))).await;
        }
        let _ = timeout(Duration::from_secs(1), socket.send(Message::Close(None))).await;
    })
}

async fn serve(service: &Service, socket: &mut WebSocket) -> Result<()> {
    let Some(Message::Text(message)) = timeout(REQUEST, socket.recv())
        .await
        .context("waiting for the stream request")?
        .transpose()?
    else {
        return Ok(());
    };
    let Request { feeds, token } =
        serde_json::from_str(&message).context("malformed stream request")?;
    let (codec, feeds, cancelled) = webrtc::live_feeds(service, &feeds, &token)?;
    let tracks = feeds
        .iter()
        .map(|feed| {
            let config = feed
                .prelude()
                .and_then(|prelude| codec_data(prelude))
                .context("the camera feed has no decoder configuration")?;
            Ok(json!({
                "codec": codec_string(codec, &config)?,
                "description": config.iter().map(|byte| format!("{byte:02x}")).collect::<String>(),
            }))
        })
        .collect::<Result<Vec<_>>>()?;
    let (mut sink, mut incoming) = socket.split();
    timeout(
        UNIT_DEADLINE,
        sink.send(Message::Text(json!({"tracks": tracks}).to_string().into())),
    )
    .await??;
    let mut send = async |index: usize, unit: &Unit| -> Result<()> {
        let mut frame = Vec::with_capacity(10 + unit.data.len());
        frame.push(index as u8);
        frame.push(unit.keyframe.into());
        frame.extend_from_slice(&unit.pts.to_be_bytes());
        frame.extend_from_slice(&unit.data);
        timeout(UNIT_DEADLINE, sink.send(Message::Binary(frame.into())))
            .await
            .context("the viewer stopped reading")??;
        Ok(())
    };

    // Start every track at its latest keyframe so the browser decodes at once.
    let mut receivers = Vec::with_capacity(feeds.len());
    for (index, feed) in feeds.iter().enumerate() {
        let (units, gop) = feed.join();
        for unit in &gop {
            send(index, unit).await?;
        }
        receivers.push(units);
    }
    let mut synced = vec![true; receivers.len()];
    loop {
        let next = select_all(receivers.iter_mut().map(|units| Box::pin(units.recv())));
        let (result, index, _) = tokio::select! {
            next = timeout(UNIT_DEADLINE, next) => next.context("the camera feeds stopped")?,
            message = incoming.next() => match message {
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return Ok(()),
                Some(Ok(_)) => continue,
            },
            _ = cancelled.cancelled() => return Ok(()),
            _ = service.shutting_down.cancelled() => return Ok(()),
        };
        let unit = match result {
            Ok(unit) => unit,
            Err(RecvError::Lagged(skipped)) => {
                tracing::debug!(
                    feed = feeds[index].id,
                    skipped,
                    "WebSocket viewer fell behind"
                );
                // Skip what this viewer missed and resume at a keyframe.
                synced[index] = false;
                continue;
            }
            Err(RecvError::Closed) => bail!("the camera feed stopped"),
        };
        synced[index] |= unit.keyframe;
        if synced[index] {
            send(index, &unit).await?;
        }
    }
}

/// The avcC or hvcC record from the encoder's caps.
fn codec_data(prelude: &[u8]) -> Option<Vec<u8>> {
    let start = prelude
        .windows(CODEC_DATA.len())
        .position(|window| window == CODEC_DATA)?
        + CODEC_DATA.len();
    let hex: Vec<u8> = prelude[start..]
        .iter()
        .copied()
        .take_while(u8::is_ascii_hexdigit)
        .collect();
    let (pairs, []) = hex.as_chunks::<2>() else {
        return None;
    };
    if pairs.is_empty() {
        return None;
    }
    pairs
        .iter()
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
        .collect()
}

/// The RFC 6381 codec string for an avcC or hvcC record (ISO/IEC 14496-15).
fn codec_string(codec: Codec, config: &[u8]) -> Result<String> {
    match codec {
        Codec::H264 => {
            ensure!(config.len() >= 4, "short avcC record");
            Ok(format!(
                "avc1.{:02x}{:02x}{:02x}",
                config[1], config[2], config[3]
            ))
        }
        Codec::H265 => {
            ensure!(config.len() >= 13, "short hvcC record");
            let space = ["", "A", "B", "C"][usize::from(config[1] >> 6)];
            let tier = if config[1] & 0x20 == 0 { 'L' } else { 'H' };
            let compatibility = u32::from_be_bytes(config[2..6].try_into()?).reverse_bits();
            let mut name = format!(
                "hvc1.{space}{}.{compatibility:X}.{tier}{}",
                config[1] & 0x1f,
                config[12]
            );
            let constraints = &config[6..12];
            let used = constraints
                .iter()
                .rposition(|&byte| byte != 0)
                .map_or(0, |last| last + 1);
            for byte in &constraints[..used] {
                name.push_str(&format!(".{byte:X}"));
            }
            Ok(name)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_codec_data_from_caps() {
        let caps = b"video/x-h264, stream-format=(string)avc, codec_data=(buffer)01640033ffe1, level=(string)5.1\0";
        assert_eq!(
            codec_data(caps).as_deref(),
            Some(&[0x01, 0x64, 0x00, 0x33, 0xff, 0xe1][..])
        );
        assert_eq!(codec_data(b"codec_data=(buffer)abc,"), None);
        assert_eq!(codec_data(b"video/x-h264"), None);
    }

    #[test]
    fn names_codecs() -> Result<()> {
        assert_eq!(
            codec_string(Codec::H264, &[1, 0x64, 0x00, 0x33])?,
            "avc1.640033"
        );
        // Main profile, Main tier off, level 5.1, progressive-source constraint only.
        let hvcc = [1, 0x01, 0x60, 0, 0, 0, 0xb0, 0, 0, 0, 0, 0, 153];
        assert_eq!(codec_string(Codec::H265, &hvcc)?, "hvc1.1.6.L153.B0");
        assert!(codec_string(Codec::H265, &hvcc[..12]).is_err());
        Ok(())
    }
}
