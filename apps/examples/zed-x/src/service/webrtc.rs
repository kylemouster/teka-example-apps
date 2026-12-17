//! One `zed-x-rtc` sender per browser viewer, fed from the live encodes.

use std::{collections::BTreeSet, process::Stdio, sync::Arc, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use axum::{
    extract::{
        State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::StatusCode,
    response::{IntoResponse, Response},
};
use futures_util::future::try_join_all;
use parking_lot::Mutex;
use serde::Deserialize;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    net::unix::pipe::{OpenOptions, Sender},
    process::Command,
    sync::{broadcast::error::RecvError, watch},
    time::{Instant, timeout},
};
use tokio_util::sync::CancellationToken;

use super::Service;
use crate::media::{self, Codec, Feed, FeedState};

const MAX_SDP: usize = 32 * 1024;
const MAX_TRACKS: usize = 4;
const NEGOTIATION: Duration = Duration::from_secs(10);
const WRITE_DEADLINE: Duration = Duration::from_millis(750);
/// Longer than any capture deadline, so a stalled feed ends the viewer.
const UNIT_DEADLINE: Duration = Duration::from_secs(3);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Offer {
    sdp: String,
    feeds: Vec<String>,
    token: String,
}

/// A leased UDP port, returned to the pool on drop.
struct Port<'a> {
    value: u16,
    pool: &'a Mutex<BTreeSet<u16>>,
}

impl Drop for Port<'_> {
    fn drop(&mut self) {
        self.pool.lock().insert(self.value);
    }
}

pub(super) async fn upgrade(
    State(service): State<Arc<Service>>,
    upgrade: WebSocketUpgrade,
) -> Response {
    if service.rtc_range.is_none() {
        return StatusCode::NOT_FOUND.into_response();
    }
    upgrade
        .max_message_size(MAX_SDP + 4096)
        .on_upgrade(move |mut socket| async move {
            if let Err(error) = serve(&service, &mut socket).await {
                tracing::info!(error = format!("{error:#}"), "WebRTC viewer ended");
                let message = serde_json::json!({"error": error.to_string()}).to_string();
                let _ = timeout(WRITE_DEADLINE, socket.send(Message::Text(message.into()))).await;
            }
            let _ = timeout(Duration::from_secs(1), socket.send(Message::Close(None))).await;
        })
}

async fn serve(service: &Service, socket: &mut WebSocket) -> Result<()> {
    let Some(Message::Text(message)) = timeout(NEGOTIATION, socket.recv())
        .await
        .context("waiting for the WebRTC offer")?
        .transpose()?
    else {
        return Ok(());
    };
    let Offer { sdp, feeds, token } =
        serde_json::from_str(&message).context("malformed WebRTC offer")?;
    ensure!(
        (1..=MAX_SDP).contains(&sdp.len()),
        "invalid WebRTC offer length"
    );
    let (codec, tracks, cancelled) = live_feeds(service, &feeds, &token)?;
    let port = Port {
        value: service
            .rtc_ports
            .lock()
            .pop_first()
            .context("every WebRTC connection is in use")?,
        pool: &service.rtc_ports,
    };

    let directory = tempfile::Builder::new()
        .prefix("rtc-")
        .tempdir_in(&service.runtime_dir)?;
    let mut command = Command::new("zed-x-rtc");
    command.arg(port.value.to_string()).arg(codec.arg());
    let mut pipes = Vec::with_capacity(tracks.len());
    for index in 0..tracks.len() {
        let path = media::fifo(directory.path(), &index.to_string())?;
        // Holding the read end too lets the sender open its end before media flows.
        pipes.push(OpenOptions::new().read_write(true).open_sender(&path)?);
        command.arg(path);
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = media::spawn_group(&mut command)?;
    let mut input = child.stdin.take().context("WebRTC sender input")?;
    let output = child.stdout.take().context("WebRTC sender answer")?;
    let log = tokio::spawn(media::tail(
        child.stderr.take().context("WebRTC sender log")?,
    ));
    let (answered, ready) = watch::channel(false);

    let result = async {
        timeout(WRITE_DEADLINE, input.write_all(sdp.as_bytes()))
            .await
            .context("sending the WebRTC offer")??;
        drop(input);
        tokio::select! {
            result = try_join_all(tracks.into_iter().zip(pipes).map(|(feed, pipe)| {
                send(feed, pipe, ready.clone())
            })) => result.map(drop),
            _ = cancelled.cancelled() => Ok(()),
            _ = service.shutting_down.cancelled() => Ok(()),
            result = signal(socket, output, answered) => result,
            status = child.wait() => {
                ensure!(status?.success(), "the WebRTC sender failed");
                Ok(())
            }
        }
    }
    .await;
    let stopped = media::stop_group(&mut child).await;
    let detail = log.await.unwrap_or_default();
    if result.is_err() && !detail.is_empty() {
        tracing::warn!(detail, "WebRTC sender output");
    }
    result.and(stopped)
}

/// The viewer's requested live feeds, with the session codec and its cancellation.
pub(super) fn live_feeds(
    service: &Service,
    feeds: &[String],
    token: &str,
) -> Result<(Codec, Vec<Arc<Feed>>, CancellationToken)> {
    // The authenticated status response supplies this value to the same-origin app.
    // A cross-origin WebSocket can carry cookies but cannot read that response.
    ensure!(token == service.rtc_token, "missing video session token");
    ensure!(
        (1..=MAX_TRACKS).contains(&feeds.len()),
        "invalid video track count"
    );
    ensure!(
        feeds.iter().collect::<BTreeSet<_>>().len() == feeds.len(),
        "duplicate video track"
    );
    let data = service.data.lock();
    let session = data.session.as_ref().context("the camera feeds stopped")?;
    let tracks = feeds
        .iter()
        .map(|id| {
            session
                .feeds
                .iter()
                .find(|feed| &feed.id == id && feed.state() == FeedState::Live)
                .cloned()
                .context("the camera feed is not live")
        })
        .collect::<Result<Vec<_>>>()?;
    Ok((session.codec, tracks, session.cancel.clone()))
}

/// Relay the answer, then hold the connection until the browser leaves.
async fn signal(
    socket: &mut WebSocket,
    output: impl AsyncRead + Unpin,
    answered: watch::Sender<bool>,
) -> Result<()> {
    let mut answer = String::new();
    timeout(
        NEGOTIATION,
        output.take(MAX_SDP as u64 + 1).read_to_string(&mut answer),
    )
    .await
    .context("waiting for the WebRTC answer")??;
    ensure!(!answer.is_empty(), "the WebRTC sender rejected the offer");
    ensure!(answer.len() <= MAX_SDP, "invalid WebRTC answer length");
    let answer = serde_json::json!({"sdp": answer}).to_string();
    timeout(WRITE_DEADLINE, socket.send(Message::Text(answer.into()))).await??;
    answered.send_replace(true);
    while let Some(Ok(message)) = socket.recv().await {
        if matches!(message, Message::Close(_)) {
            break;
        }
    }
    Ok(())
}

/// Write one feed into its sender, starting at a keyframe.
async fn send(feed: Arc<Feed>, mut pipe: Sender, mut ready: watch::Receiver<bool>) -> Result<()> {
    let mut units = feed.subscribe();
    let prelude = feed.prelude().context("the camera feed is starting")?;
    timeout(NEGOTIATION, pipe.write_all(prelude)).await??;
    // The first keyframe gives the sender its RTP caps; streaming resumes at a later one.
    let mut primed = false;
    // The sender stops reading until the browser completes ICE and DTLS.
    let mut connecting_until = Instant::now() + NEGOTIATION;
    let mut synced = false;
    loop {
        let unit = match timeout(UNIT_DEADLINE, units.recv()).await {
            Ok(Ok(unit)) => unit,
            Ok(Err(RecvError::Lagged(skipped))) => {
                tracing::debug!(feed = feed.id, skipped, "WebRTC viewer fell behind");
                // Skip what this viewer missed and resume at a keyframe.
                synced = false;
                continue;
            }
            Ok(Err(RecvError::Closed)) | Err(_) => bail!("the camera feed stopped"),
        };
        synced |= unit.keyframe;
        if !synced {
            continue;
        }
        let deadline = if Instant::now() < connecting_until {
            NEGOTIATION
        } else {
            WRITE_DEADLINE
        };
        timeout(deadline, async {
            pipe.write_all(unit.header()).await?;
            pipe.write_all(&unit.data).await
        })
        .await
        .context("the WebRTC sender stopped accepting media")??;
        if !primed {
            // Every track must supply RTP caps before ICE gathering can begin.
            timeout(NEGOTIATION, ready.wait_for(|&answered| answered)).await??;
            primed = true;
            connecting_until = Instant::now() + NEGOTIATION;
            // Skip media queued during negotiation.
            units = units.resubscribe();
            synced = false;
        }
    }
}
