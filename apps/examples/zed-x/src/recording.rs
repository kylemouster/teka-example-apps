//! Records the live encode of every feed into one seekable MKV.

use std::{
    ffi::OsString,
    mem,
    ops::RangeInclusive,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use futures_util::future::try_join_all;
use parking_lot::Mutex;
use serde::Serialize;
use tempfile::TempDir;
use tokio::{
    fs::File,
    io::AsyncWriteExt,
    net::unix::pipe::{OpenOptions, Sender},
    process::Command,
    sync::{
        broadcast::{self, error::RecvError},
        oneshot,
    },
    task::JoinHandle,
    time::timeout,
};

use crate::media::{Codec, Feed, Unit, fifo, spawn_group, stop_group, tail};

pub const DURATIONS: RangeInclusive<u32> = 10..=60;
const MUX_TIMEOUT: Duration = Duration::from_secs(15);
const STORAGE_FAILURE: &str = "Could not save the recording. Check available storage and retry.";
const FEED_FAILURE: &str = "A camera feed stopped during the recording. Restart and retry.";
const MUX_FAILURE: &str = "Could not package the recording. Restart and retry.";

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Status {
    #[default]
    Idle,
    Recording,
    Finalizing,
    Ready,
    Error,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct ClipDetails {
    started_at_unix: i64,
    duration: u32,
    codec: Codec,
    tracks: usize,
}

#[derive(Debug, Serialize)]
pub struct Snapshot {
    pub status: Status,
    pub duration: Option<u32>,
    pub elapsed: u32,
    pub error: Option<String>,
    pub download_url: Option<String>,
    pub clip: Option<ClipDetails>,
}

struct Clip {
    name: String,
    details: ClipDetails,
    directory: TempDir,
}

struct Active {
    interrupt: Option<oneshot::Sender<&'static str>>,
    handle: JoinHandle<()>,
}

#[derive(Default)]
enum Task {
    #[default]
    Idle,
    Running(Active),
    Closed,
}

#[derive(Default)]
struct State {
    status: Status,
    duration: Option<u32>,
    elapsed: u32,
    error: Option<String>,
    task: Task,
    clip: Option<Arc<Clip>>,
}

#[derive(Clone)]
pub struct Recorder {
    state: Arc<Mutex<State>>,
    directory: PathBuf,
}

impl Recorder {
    pub fn new(directory: PathBuf) -> Self {
        Self {
            state: Arc::default(),
            directory,
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        let state = self.state.lock();
        Snapshot {
            status: state.status,
            duration: state.duration,
            elapsed: state.elapsed,
            error: state.error.clone(),
            download_url: state
                .clip
                .as_ref()
                .map(|clip| format!("recordings/{}", clip.name)),
            clip: state.clip.as_ref().map(|clip| clip.details),
        }
    }

    pub fn in_progress(&self) -> bool {
        matches!(
            self.state.lock().status,
            Status::Recording | Status::Finalizing
        )
    }

    pub fn start(
        &self,
        feeds: Vec<Arc<Feed>>,
        codec: Codec,
        duration: u32,
    ) -> Result<(), &'static str> {
        let mut state = self.state.lock();
        match &state.task {
            Task::Closed => return Err("The recorder is shutting down."),
            Task::Running(active) if !active.handle.is_finished() => {
                return Err("A recording is already in progress.");
            }
            _ => (),
        }
        let (interrupt, interrupted) = oneshot::channel();
        let request = Request {
            feeds,
            codec,
            duration,
            started_at: SystemTime::now().into(),
        };
        state.status = Status::Recording;
        state.duration = Some(duration);
        state.elapsed = 0;
        state.error = None;
        state.task = Task::Running(Active {
            interrupt: Some(interrupt),
            handle: tokio::spawn(self.clone().run(request, interrupted)),
        });
        Ok(())
    }

    pub fn interrupt(&self, message: &'static str) {
        if let Task::Running(active) = &mut self.state.lock().task
            && let Some(sender) = active.interrupt.take()
        {
            let _ = sender.send(message);
        }
    }

    pub async fn download(&self, name: &str) -> std::io::Result<Option<(File, u64)>> {
        let Some(clip) = self
            .state
            .lock()
            .clip
            .clone()
            .filter(|clip| clip.name == name)
        else {
            return Ok(None);
        };
        // The clip keeps its directory alive while opening; the open file outlives both.
        let file = File::open(clip.directory.path().join(&clip.name)).await?;
        let length = file.metadata().await?.len();
        Ok(Some((file, length)))
    }

    pub async fn close(&self) {
        let task = {
            let mut state = self.state.lock();
            state.clip = None;
            mem::replace(&mut state.task, Task::Closed)
        };
        if let Task::Running(mut active) = task {
            if let Some(sender) = active.interrupt.take() {
                let _ = sender.send("The recorder is shutting down.");
            }
            if let Err(error) = active.handle.await {
                tracing::error!(%error, "recording task failed");
            }
        }
    }

    async fn run(self, request: Request, interrupted: oneshot::Receiver<&'static str>) {
        let result = tokio::select! {
            biased;
            // A dropped sender means the recording no longer depends on the feeds.
            Ok(reason) = interrupted => Err(reason),
            result = self.record(&request) => result,
        };
        let mut state = self.state.lock();
        if matches!(state.task, Task::Closed) {
            return;
        }
        state.task = Task::Idle;
        match result {
            Ok(clip) => {
                state.status = Status::Ready;
                state.clip = Some(Arc::new(clip));
            }
            Err(message) => {
                state.status = Status::Error;
                state.error = Some(message.into());
            }
        }
    }

    async fn record(&self, request: &Request) -> Result<Clip, &'static str> {
        let storage = |error: anyhow::Error| {
            tracing::error!(error = format!("{error:#}"), "recording storage failed");
            STORAGE_FAILURE
        };
        let directory = tempfile::Builder::new()
            .prefix("recording-")
            .tempdir_in(&self.directory)
            .map_err(|error| storage(error.into()))?;
        let name = request.file_name();
        let output = directory.path().join(&name);
        let mut command = Command::new("gst-launch-1.0");
        command
            .args([
                "-q",
                "matroskamux",
                "name=mux",
                "offset-to-zero=true",
                "!",
                "filesink",
            ])
            .arg(location(&output))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut tracks = Vec::new();
        for (index, feed) in request.feeds.iter().enumerate() {
            let path = fifo(directory.path(), &index.to_string()).map_err(storage)?;
            // Holding both ends lets GStreamer open the pipe before media arrives.
            let track = OpenOptions::new().read_write(true).open_sender(&path);
            tracks.push(track.map_err(|error| storage(error.into()))?);
            command
                .arg("filesrc")
                .arg(location(&path))
                .args(["!", "gdpdepay", "!", "taginject"])
                // gst-launch escapes spaces in every argument, so titles have none.
                .arg(format!("tags=title={}", feed.title))
                .args(["!", &format!("mux.video_{index}")]);
        }
        let mut mux = spawn_group(&mut command).map_err(|error| storage(error.into()))?;
        let log = tokio::spawn(tail(mux.stderr.take().expect("piped mux log")));
        // Start every track at its latest keyframe so each covers the whole request, and
        // rebase them onto one timeline from the earliest of those keyframes.
        let joined: Vec<_> = request.feeds.iter().map(|feed| feed.join()).collect();
        let latest = joined
            .iter()
            .filter_map(|(_, gop)| gop.last())
            .map(|unit| unit.pts);
        let end = latest.max().unwrap_or(0) + u64::from(request.duration) * 1_000_000_000;
        let zero = joined
            .iter()
            .filter_map(|(_, gop)| gop.first())
            .map(|unit| unit.pts)
            .min()
            .unwrap_or(0);
        let tracks = request
            .feeds
            .iter()
            .zip(joined)
            .zip(tracks)
            .map(|((feed, joined), track)| {
                self.write_track(feed, joined, track, zero, end, request.duration)
            });
        let limit = Duration::from_secs(u64::from(request.duration) + 6);
        let failure = tokio::select! {
            written = timeout(limit, try_join_all(tracks)) => match written {
                Ok(Ok(_)) => None,
                Ok(Err(error)) => Some((error, FEED_FAILURE)),
                Err(_) => Some((anyhow::anyhow!("feeds did not reach the recording duration in time"), FEED_FAILURE)),
            },
            status = mux.wait() => Some((anyhow::anyhow!("muxer exited early: {status:?}"), MUX_FAILURE)),
        };
        if let Some((error, message)) = failure {
            let _ = stop_group(&mut mux).await;
            let detail = log.await.unwrap_or_default();
            tracing::warn!(error = format!("{error:#}"), detail, "recording failed");
            return Err(message);
        }

        {
            let mut state = self.state.lock();
            state.status = Status::Finalizing;
            // Stopping the feeds now cannot spoil the recording.
            if let Task::Running(active) = &mut state.task {
                active.interrupt = None;
            }
        }
        let muxed = async {
            let status = timeout(MUX_TIMEOUT, mux.wait())
                .await
                .context("muxer did not finish")??;
            ensure!(status.success(), "muxer exited with {status}");
            ensure!(
                tokio::fs::metadata(&output).await?.len() != 0,
                "muxer wrote nothing"
            );
            Ok(())
        }
        .await;
        if let Err(error) = muxed {
            let _ = stop_group(&mut mux).await;
            let detail = log.await.unwrap_or_default();
            tracing::error!(error = format!("{error:#}"), detail, "recording mux failed");
            return Err(MUX_FAILURE);
        }
        Ok(Clip {
            name,
            details: ClipDetails {
                started_at_unix: request.started_at.timestamp(),
                duration: request.duration,
                codec: request.codec,
                tracks: request.feeds.len(),
            },
            directory,
        })
    }

    /// Write one track from its first keyframe until `end`, with times relative to `zero`.
    async fn write_track(
        &self,
        feed: &Feed,
        (mut units, gop): (broadcast::Receiver<Arc<Unit>>, Vec<Arc<Unit>>),
        mut track: Sender,
        zero: u64,
        end: u64,
        duration: u32,
    ) -> Result<()> {
        track
            .write_all(feed.prelude().context("feed is not live")?)
            .await?;
        let mut gop = gop.into_iter();
        loop {
            let unit = match gop.next() {
                Some(unit) => unit,
                None => match units.recv().await {
                    Ok(unit) => unit,
                    Err(RecvError::Lagged(_)) => {
                        bail!("{}: storage fell behind the camera", feed.id)
                    }
                    Err(RecvError::Closed) => bail!("{}: camera feed ended", feed.id),
                },
            };
            if unit.pts >= end {
                // Dropping the pipe ends the track.
                return Ok(());
            }
            let pts = unit.pts - zero;
            track.write_all(&unit.header_at(pts)).await?;
            track.write_all(&unit.data).await?;
            let mut state = self.state.lock();
            let elapsed = (end - unit.pts) / 1_000_000_000;
            state.elapsed = state.elapsed.max(duration.saturating_sub(elapsed as u32));
        }
    }
}

struct Request {
    feeds: Vec<Arc<Feed>>,
    codec: Codec,
    duration: u32,
    started_at: DateTime<Utc>,
}

impl Request {
    /// Recordings run one at a time for at least ten seconds, so the start second is unique.
    fn file_name(&self) -> String {
        format!("zed-x-{}.mkv", self.started_at.format("%Y-%m-%d_%H-%M-%SZ"))
    }
}

fn location(path: &Path) -> OsString {
    let mut value = OsString::from("location=");
    value.push(path);
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_recordings_by_utc_start() {
        let request = Request {
            feeds: Vec::new(),
            codec: Codec::H265,
            duration: 10,
            started_at: "2026-12-04T18:07:09+02:00".parse().unwrap(),
        };
        assert_eq!(request.file_name(), "zed-x-2026-12-04_16-07-09Z.mkv");
    }

    #[tokio::test]
    async fn a_failed_recording_keeps_the_previous_clip() {
        let directory = tempfile::tempdir().unwrap();
        tokio::fs::write(directory.path().join("old.mkv"), b"clip")
            .await
            .unwrap();
        let recorder = Recorder::new(std::env::temp_dir());
        recorder.state.lock().clip = Some(Arc::new(Clip {
            name: "old.mkv".into(),
            details: ClipDetails {
                started_at_unix: 0,
                duration: 42,
                codec: Codec::H264,
                tracks: 2,
            },
            directory,
        }));
        recorder.start(Vec::new(), Codec::H264, 10).unwrap();
        assert!(recorder.start(Vec::new(), Codec::H264, 10).is_err());
        recorder.interrupt("Camera stopped.");
        let snapshot = timeout(Duration::from_secs(5), async {
            loop {
                let snapshot = recorder.snapshot();
                if snapshot.status == Status::Error {
                    break snapshot;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(snapshot.download_url.as_deref(), Some("recordings/old.mkv"));
        assert!(recorder.download("../old.mkv").await.unwrap().is_none());
        assert!(recorder.download("old.mkv").await.unwrap().is_some());
        recorder.close().await;
        assert!(recorder.download("old.mkv").await.unwrap().is_none());
    }
}
