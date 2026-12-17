//! Encoded feeds from the native Argus helper and the processes that carry them.

use std::{
    collections::VecDeque,
    io,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, OnceLock},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use nix::{
    sys::{
        signal::{Signal, killpg},
        stat::Mode as Permissions,
    },
    unistd::{Pid, mkfifo},
};
use parking_lot::Mutex;
use serde::Serialize;
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{Child, Command},
    sync::broadcast,
    time::{Instant, timeout},
};
use tokio_util::{bytes::Bytes, sync::CancellationToken};

use crate::camera::Mode;

/// GStreamer data protocol 1.0 header, as `gdppay` writes it.
pub const GDP_HEADER: usize = 62;
const GDP_BUFFER: u16 = 1;
const GDP_CAPS: u16 = 2;
const GDP_FIRST_EVENT: u16 = 64;
const MAX_UNIT: usize = 8 * 1024 * 1024;
const MAX_PRELUDE: usize = 256 * 1024;
/// The helper owns per-frame deadlines; this only bounds a hung pipe.
const READ_TIMEOUT: Duration = Duration::from_secs(12);
const RATE_WINDOW: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub enum Codec {
    H264,
    H265,
}

impl Codec {
    pub fn arg(self) -> &'static str {
        match self {
            Self::H264 => "h264",
            Self::H265 => "h265",
        }
    }
}

/// One encoded access unit.
pub struct Unit {
    header: [u8; GDP_HEADER],
    pub data: Bytes,
    /// Sensor timestamp in nanoseconds.
    pub pts: u64,
    pub keyframe: bool,
}

impl Unit {
    /// GDP header with the presentation and decode times replaced.
    pub fn header_at(&self, pts: u64) -> [u8; GDP_HEADER] {
        let mut header = self.header;
        // `gdppay crc-header=false` leaves the header editable.
        header[10..18].copy_from_slice(&pts.to_be_bytes());
        header[44..52].copy_from_slice(&pts.to_be_bytes());
        header
    }

    pub fn header(&self) -> &[u8] {
        &self.header
    }
}

enum Packet {
    /// Caps and events that set up a decoder, with their headers.
    Setup(Vec<u8>),
    Unit(Unit),
}

async fn read_packet(reader: &mut (impl AsyncRead + Unpin)) -> Result<Packet> {
    let mut header = [0; GDP_HEADER];
    reader.read_exact(&mut header).await?;
    ensure!(
        header[..2] == [1, 0],
        "unsupported GStreamer data protocol version"
    );
    let kind = u16::from_be_bytes([header[4], header[5]]);
    let length = u32::from_be_bytes(header[6..10].try_into()?) as usize;
    ensure!(length <= MAX_UNIT, "encoded packet exceeds its size limit");
    let mut data = vec![0; length];
    reader.read_exact(&mut data).await?;
    match kind {
        GDP_BUFFER => {
            let pts = u64::from_be_bytes(header[10..18].try_into()?);
            ensure!(
                pts != u64::MAX && length != 0,
                "encoder emitted an untimed buffer"
            );
            // GST_BUFFER_FLAG_DELTA_UNIT
            let keyframe = u16::from_be_bytes([header[42], header[43]]) & 0x2000 == 0;
            Ok(Packet::Unit(Unit {
                header,
                data: data.into(),
                pts,
                keyframe,
            }))
        }
        GDP_CAPS | GDP_FIRST_EVENT.. => {
            let mut setup = header.to_vec();
            setup.append(&mut data);
            Ok(Packet::Setup(setup))
        }
        _ => bail!("unexpected GStreamer data protocol packet"),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum FeedState {
    Starting,
    Live,
    Lost,
}

struct Sample {
    at: Instant,
    pts: u64,
    bytes: usize,
}

#[derive(Default)]
struct Stats {
    lost: bool,
    samples: VecDeque<Sample>,
    /// Units since the latest keyframe, so a recording can start without waiting for one.
    gop: Vec<Arc<Unit>>,
}

#[derive(Serialize)]
pub struct FeedStatus {
    pub id: String,
    pub camera: String,
    pub name: &'static str,
    pub mode: Mode,
    pub width: u32,
    pub height: u32,
    pub state: FeedState,
    pub capture_fps: Option<f64>,
    pub bitrate: Option<f64>,
}

/// A live encoded feed shared by viewers and the recorder.
pub struct Feed {
    pub id: String,
    pub camera: String,
    pub name: &'static str,
    /// Recording track title, without spaces.
    pub title: String,
    pub guid: u32,
    pub mode: Mode,
    /// Decoder setup sent ahead of the first unit.
    prelude: OnceLock<Bytes>,
    units: broadcast::Sender<Arc<Unit>>,
    stats: Mutex<Stats>,
}

impl Feed {
    pub fn new(
        id: String,
        camera: String,
        name: &'static str,
        title: String,
        guid: u32,
        mode: Mode,
    ) -> Self {
        Self {
            id,
            camera,
            name,
            title,
            guid,
            mode,
            prelude: OnceLock::new(),
            // About a second of media; slower subscribers are dropped instead of stalling capture.
            units: broadcast::Sender::new(mode.fps() as usize),
            stats: Mutex::default(),
        }
    }

    pub fn prelude(&self) -> Option<&Bytes> {
        self.prelude.get()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Arc<Unit>> {
        self.units.subscribe()
    }

    pub fn state(&self) -> FeedState {
        let stats = self.stats.lock();
        if stats.lost {
            FeedState::Lost
        } else if stats.samples.is_empty() {
            FeedState::Starting
        } else {
            FeedState::Live
        }
    }

    pub fn mark_lost(&self) {
        self.stats.lock().lost = true;
    }

    fn publish(&self, unit: Unit) {
        let now = Instant::now();
        let unit = Arc::new(unit);
        let mut stats = self.stats.lock();
        let samples = &mut stats.samples;
        while samples
            .front()
            .is_some_and(|sample| now - sample.at > RATE_WINDOW)
        {
            samples.pop_front();
        }
        samples.push_back(Sample {
            at: now,
            pts: unit.pts,
            bytes: unit.data.len(),
        });
        if unit.keyframe {
            stats.gop.clear();
        }
        stats.gop.push(unit.clone());
        // Sending under the lock keeps `join` exact. Units sent without subscribers are dropped.
        let _ = self.units.send(unit);
    }

    /// Subscribe, with the units since the latest keyframe that precede the subscription.
    pub fn join(&self) -> (broadcast::Receiver<Arc<Unit>>, Vec<Arc<Unit>>) {
        let stats = self.stats.lock();
        (self.units.subscribe(), stats.gop.clone())
    }

    pub fn status(&self) -> FeedStatus {
        let state = self.state();
        let stats = self.stats.lock();
        let window = stats.samples.front().zip(stats.samples.back());
        let live = state == FeedState::Live;
        let rate = |span: f64, value: f64| (live && span > 0.0).then(|| value / span);
        let (width, height) = self.mode.size();
        FeedStatus {
            id: self.id.clone(),
            camera: self.camera.clone(),
            name: self.name,
            mode: self.mode,
            width,
            height,
            state,
            capture_fps: window.and_then(|(first, last)| {
                let fps = rate(
                    (last.pts - first.pts) as f64 / 1e9,
                    (stats.samples.len() - 1) as f64,
                )?;
                Some((fps * 10.0).round() / 10.0)
            }),
            bitrate: window.and_then(|(first, last)| {
                let bytes: usize = stats
                    .samples
                    .iter()
                    .skip(1)
                    .map(|sample| sample.bytes)
                    .sum();
                rate((last.at - first.at).as_secs_f64(), bytes as f64 * 8.0)
            }),
        }
    }
}

pub fn spawn_group(command: &mut Command) -> io::Result<Child> {
    command.process_group(0).kill_on_drop(true).spawn()
}

/// Stop a process group, escalating to SIGKILL after a grace period.
pub async fn stop_group(child: &mut Child) -> Result<()> {
    let Some(id) = child.id() else {
        return Ok(());
    };
    let group = Pid::from_raw(i32::try_from(id)?);
    let _ = killpg(group, Signal::SIGTERM);
    if let Ok(status) = timeout(Duration::from_secs(5), child.wait()).await {
        status?;
        return Ok(());
    }
    let _ = killpg(group, Signal::SIGKILL);
    // Hold the camera until the kernel releases it.
    child.wait().await?;
    Ok(())
}

pub fn fifo(directory: &Path, name: &str) -> Result<PathBuf> {
    let path = directory.join(name);
    mkfifo(&path, Permissions::S_IRUSR | Permissions::S_IWUSR)?;
    Ok(path)
}

/// The tail of a child's diagnostics, for the service log.
pub async fn tail(mut reader: impl AsyncRead + Unpin) -> String {
    let mut log = VecDeque::new();
    let mut chunk = [0; 1024];
    while let Ok(count @ 1..) = reader.read(&mut chunk).await {
        log.extend(&chunk[..count]);
        log.drain(..log.len().saturating_sub(4096));
    }
    String::from_utf8_lossy(log.make_contiguous())
        .trim()
        .to_owned()
}

/// Run the Argus helper for one feed until it fails or `stop` is cancelled.
pub async fn capture(feed: &Feed, codec: &str, stop: &CancellationToken) -> Result<()> {
    let (width, height) = feed.mode.size();
    let mut command = Command::new("zed-x-argus");
    command
        .arg("capture")
        .arg(feed.guid.to_string())
        .arg(width.to_string())
        .arg(height.to_string())
        .arg(feed.mode.fps().to_string())
        .arg(codec)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = spawn_group(&mut command)?;
    let mut media = child.stdout.take().context("capture output")?;
    let log = tokio::spawn(tail(child.stderr.take().context("capture log")?));
    let stream = async {
        let mut prelude = Vec::new();
        loop {
            match timeout(READ_TIMEOUT, read_packet(&mut media)).await?? {
                Packet::Setup(mut setup) if feed.prelude.get().is_none() => {
                    ensure!(
                        prelude.len() + setup.len() <= MAX_PRELUDE,
                        "encoder setup is too large"
                    );
                    prelude.append(&mut setup);
                }
                // Later events need no forwarding; caps never change mid-stream.
                Packet::Setup(_) => (),
                Packet::Unit(unit) => {
                    if feed.prelude.get().is_none() {
                        ensure!(unit.keyframe, "encoder started without a keyframe");
                        let _ = feed.prelude.set(std::mem::take(&mut prelude).into());
                    }
                    feed.publish(unit);
                }
            }
        }
    };
    let result = tokio::select! {
        _ = stop.cancelled() => Ok(()),
        result = stream => result,
    };
    let stopped = stop_group(&mut child).await;
    let detail = log.await.unwrap_or_default();
    if !detail.is_empty() {
        tracing::warn!(feed = feed.id, detail, "camera helper output");
    }
    result.and(stopped)
}

/// Argus sensors and their modes.
pub async fn argus_modes() -> Result<Vec<crate::camera::ArgusSensor>> {
    let output = timeout(
        Duration::from_secs(10),
        Command::new("zed-x-argus")
            .arg("modes")
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("Argus did not list its sensors in time")??;
    ensure!(
        output.status.success(),
        "Argus sensor listing failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    // Argus logs to stdout; sensors are the JSON lines.
    String::from_utf8(output.stdout)?
        .lines()
        .filter(|line| line.starts_with('{'))
        .map(|line| Ok(serde_json::from_str(line)?))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(kind: u16, flags: u16, pts: u64, payload: &[u8]) -> Vec<u8> {
        let mut header = [0; GDP_HEADER];
        header[0] = 1;
        header[4..6].copy_from_slice(&kind.to_be_bytes());
        header[6..10].copy_from_slice(&u32::try_from(payload.len()).unwrap().to_be_bytes());
        header[10..18].copy_from_slice(&pts.to_be_bytes());
        header[42..44].copy_from_slice(&flags.to_be_bytes());
        [&header[..], payload].concat()
    }

    #[tokio::test]
    async fn parses_setup_and_access_units() -> Result<()> {
        let stream = [
            packet(GDP_CAPS, 0, u64::MAX, b"video/x-h264"),
            packet(GDP_FIRST_EVENT + 2, 0, u64::MAX, b"segment"),
            packet(GDP_BUFFER, 0, 1_000, b"idr"),
            packet(GDP_BUFFER, 0x2000, 2_000, b"p"),
        ]
        .concat();
        let mut reader = &stream[..];
        let Packet::Setup(caps) = read_packet(&mut reader).await? else {
            bail!("expected caps")
        };
        assert_eq!(&caps[GDP_HEADER..], b"video/x-h264");
        assert!(matches!(read_packet(&mut reader).await?, Packet::Setup(_)));
        let Packet::Unit(idr) = read_packet(&mut reader).await? else {
            bail!("expected a unit")
        };
        assert!(idr.keyframe && idr.pts == 1_000 && idr.data[..] == b"idr"[..]);
        let rebased = idr.header_at(42);
        assert_eq!(rebased[10..18], 42u64.to_be_bytes());
        assert_eq!(rebased[44..52], 42u64.to_be_bytes());
        let Packet::Unit(delta) = read_packet(&mut reader).await? else {
            bail!("expected a unit")
        };
        assert!(!delta.keyframe);
        assert!(read_packet(&mut reader).await.is_err());
        Ok(())
    }

    #[test]
    fn reports_capture_rate_from_sensor_time() {
        let feed = Feed::new(
            "port0-left".into(),
            "port0".into(),
            "left",
            String::new(),
            0,
            Mode::Hd1200At60,
        );
        assert_eq!(feed.state(), FeedState::Starting);
        for frame in 0..31u64 {
            feed.publish(Unit {
                header: [0; GDP_HEADER],
                data: Bytes::from_static(b"au"),
                pts: 5_000_000_000 + frame * 1_000_000_000 / 60,
                keyframe: frame == 0,
            });
        }
        let status = feed.status();
        assert_eq!(status.state, FeedState::Live);
        let (mut units, gop) = feed.join();
        assert_eq!(gop.len(), 31);
        feed.publish(Unit {
            header: [0; GDP_HEADER],
            data: Bytes::from_static(b"au"),
            pts: 6_000_000_000,
            keyframe: true,
        });
        assert_eq!(
            units.try_recv().map(|unit| unit.pts).ok(),
            Some(6_000_000_000)
        );
        assert_eq!(feed.join().1.len(), 1);
        assert_eq!(status.capture_fps, Some(60.0));
        feed.mark_lost();
        assert_eq!(feed.status().capture_fps, None);
    }
}
