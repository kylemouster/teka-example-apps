mod socket;
mod status;
mod webrtc;

use std::{
    collections::BTreeSet,
    ops::RangeInclusive,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::{
        DefaultBodyLimit, Path as RoutePath, Request, State, WebSocketUpgrade,
        rejection::JsonRejection,
    },
    http::{StatusCode, Uri, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures_util::future::join_all;
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::TokioExecutor,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    sync::Mutex as AsyncMutex,
    task::{JoinHandle, JoinSet},
    time::{Instant, sleep, timeout},
};
use tokio_util::{io::ReaderStream, sync::CancellationToken};

use crate::{
    camera::{self, ArgusSensor, Camera, Mode},
    media::{self, Codec, Feed, FeedState},
    recording::{DURATIONS, Recorder},
};
use status::StatusStream;

const STOP_TIMEOUT: Duration = Duration::from_secs(8);
const ARGUS_RETRY: Duration = Duration::from_secs(10);
/// Each 1920×1200 feed at 30 fps takes about 1.2 of the Orin Nano's six cores.
const SOFTWARE_PIXEL_RATE: u64 = 2 * 1920 * 1200 * 30;
const CAPTURE_FAILED: &str =
    "Camera capture failed. Start again, or restart the appliance if this persists.";

pub struct Config {
    pub state_dir: PathBuf,
    pub runtime_dir: PathBuf,
    pub runtime_url: String,
    /// Set only on Jetson builds, which ship the native media helpers.
    pub rtc_ports: Option<RangeInclusive<u16>>,
}

/// One camera's capture mode and enabled feeds.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct CameraSelection {
    id: String,
    mode: Mode,
    feeds: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
struct Selection {
    cameras: Vec<CameraSelection>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StartRequest {
    cameras: Vec<CameraSelection>,
    /// The controlling browser can receive H.265 over WebRTC.
    h265: bool,
}

struct Session {
    codec: Codec,
    feeds: Vec<Arc<Feed>>,
    cancel: CancellationToken,
    task: JoinHandle<()>,
}

#[derive(Default)]
struct Argus {
    guids: BTreeSet<u32>,
    sensors: Vec<ArgusSensor>,
    failed_at: Option<Instant>,
}

struct Data {
    selection: Selection,
    cameras: Result<Vec<Camera>, &'static str>,
    argus: Argus,
    session: Option<Session>,
    generation: u64,
    error: Option<&'static str>,
}

impl Data {
    fn state(&self) -> &'static str {
        match &self.session {
            Some(session)
                if session
                    .feeds
                    .iter()
                    .any(|feed| feed.state() == FeedState::Starting) =>
            {
                "STARTING"
            }
            Some(_) => "STREAMING",
            None if self.error.is_some() => "ERROR",
            None => "IDLE",
        }
    }
}

pub struct Service {
    data: Mutex<Data>,
    operations: AsyncMutex<()>,
    shutting_down: CancellationToken,
    cards: StatusStream,
    status: StatusStream,
    recorder: Recorder,
    state_dir: PathBuf,
    runtime_dir: PathBuf,
    rtc_range: Option<RangeInclusive<u16>>,
    rtc_ports: Mutex<BTreeSet<u16>>,
    rtc_token: String,
    access: Access,
    software: bool,
}

struct Access {
    url: Option<Uri>,
    client: Client<HttpConnector, Body>,
    cached: AsyncMutex<Option<(Instant, bool)>>,
}

impl Access {
    /// Mission Control reports whether it enforces sign-in.
    async fn open_mode(&self) -> bool {
        let mut cached = self.cached.lock().await;
        if let Some((time, open)) = *cached
            && time.elapsed() < Duration::from_secs(5)
        {
            return open;
        }
        let open = timeout(Duration::from_secs(2), async {
            let response = self.client.get(self.url.clone()?).await.ok()?;
            if !response.status().is_success() {
                return None;
            }
            let body = to_bytes(Body::new(response.into_body()), 16 * 1024)
                .await
                .ok()?;
            serde_json::from_slice::<Value>(&body).ok()?["enforcement"].as_bool()
        })
        .await
        .is_ok_and(|enforcement| enforcement == Some(false));
        *cached = Some((Instant::now(), open));
        open
    }
}

fn read_selection(path: &Path) -> Selection {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|error| {
            tracing::warn!(%error, "ignoring the saved camera selection");
            Selection::default()
        }),
        Err(_) => Selection::default(),
    }
}

impl Service {
    pub fn new(config: Config) -> Arc<Self> {
        let selection = read_selection(&config.state_dir.join("selection.json"));
        Arc::new(Self {
            data: Mutex::new(Data {
                selection,
                cameras: Err("Camera discovery is starting."),
                argus: Argus::default(),
                session: None,
                generation: 0,
                error: None,
            }),
            operations: AsyncMutex::new(()),
            shutting_down: CancellationToken::new(),
            cards: StatusStream::new(
                |service| json!({"type": "STATUS", "summary": service.summary()}),
            ),
            status: StatusStream::new(
                |service| json!({"type": "SNAPSHOT", "data": service.snapshot()}),
            ),
            recorder: Recorder::new(config.runtime_dir.clone()),
            state_dir: config.state_dir,
            runtime_dir: config.runtime_dir,
            rtc_ports: Mutex::new(config.rtc_ports.clone().into_iter().flatten().collect()),
            rtc_range: config.rtc_ports,
            rtc_token: uuid::Uuid::new_v4().to_string(),
            access: Access {
                url: format!(
                    "{}/api/v1/auth/status",
                    config.runtime_url.trim_end_matches('/')
                )
                .parse()
                .ok(),
                client: Client::builder(TokioExecutor::new()).build_http(),
                cached: AsyncMutex::new(None),
            },
            // The Orin Nano has no NVENC.
            software: !Path::new("/dev/v4l2-nvenc").exists(),
        })
    }

    pub fn router(self: Arc<Self>) -> Router {
        let api = Router::new()
            .route("/status", get(state))
            .route("/status/stream", get(status_stream))
            .route("/start", post(start))
            .route("/stop", post(stop))
            .route("/record", post(record))
            .route("/recordings/{file}", get(download))
            .route("/streams/webrtc", get(webrtc::upgrade))
            .route("/streams/websocket", get(socket::upgrade))
            .route_layer(middleware::from_fn_with_state(self.clone(), authorize))
            .route(
                "/health",
                get(|| async { Json(json!({"ok": true, "app": "teka-zed-x"})) }),
            )
            .route("/cards/stream", get(cards));
        Router::new()
            .nest("/api/v1", api)
            .layer(DefaultBodyLimit::max(16 * 1024))
            .with_state(self)
    }

    pub fn start_discovery(self: &Arc<Self>) {
        let service = self.clone();
        tokio::spawn(async move {
            service
                .shutting_down
                .run_until_cancelled(async {
                    loop {
                        service.refresh().await;
                        service.publish();
                        sleep(Duration::from_secs(2)).await;
                    }
                })
                .await;
        });
    }

    pub async fn close(&self) {
        self.shutting_down.cancel();
        let _operation = self.operations.lock().await;
        if let Err(error) = self.stop_session().await {
            tracing::error!(error, "camera shutdown incomplete");
        }
        self.recorder.close().await;
    }

    fn publish(&self) {
        self.cards.sample(self);
        self.status.sample(self);
    }

    async fn refresh(&self) {
        if self.rtc_range.is_none() {
            self.data.lock().cameras = Err("This appliance has no camera support.");
            return;
        }
        if self.data.lock().session.is_some() {
            return;
        }
        let discovered =
            tokio::task::spawn_blocking(|| camera::discover(&camera::Sysfs::default())).await;
        let mut cameras = match discovered {
            Ok(Ok(cameras)) => cameras,
            Ok(Err(error)) => {
                tracing::warn!(error = format!("{error:#}"), "camera discovery failed");
                self.data.lock().cameras =
                    Err("Could not read the camera topology. Check the camera BSP.");
                return;
            }
            Err(error) => {
                tracing::error!(%error, "camera discovery task failed");
                return;
            }
        };
        let guids: BTreeSet<_> = cameras
            .iter()
            .flat_map(|camera| &camera.feeds)
            .filter(|feed| feed.detected)
            .map(|feed| feed.guid)
            .collect();
        // Ask Argus again only when the sensors change, or to retry a failure.
        let stale = {
            let data = self.data.lock();
            data.argus.guids != guids
                || data
                    .argus
                    .failed_at
                    .is_some_and(|time| time.elapsed() > ARGUS_RETRY)
        };
        if stale && !guids.is_empty() {
            let argus = match media::argus_modes().await {
                Ok(sensors) => Argus {
                    guids,
                    sensors,
                    failed_at: None,
                },
                Err(error) => {
                    tracing::warn!(error = format!("{error:#}"), "Argus sensor listing failed");
                    Argus {
                        guids,
                        failed_at: Some(Instant::now()),
                        ..Argus::default()
                    }
                }
            };
            self.data.lock().argus = argus;
        }
        let mut data = self.data.lock();
        if data.session.is_none() {
            let modes: &[Mode] = if self.software {
                &Mode::SOFTWARE
            } else {
                &Mode::HARDWARE
            };
            for camera in &mut cameras {
                camera.set_modes(&data.argus.sensors, modes);
            }
            data.cameras = Ok(cameras);
        }
    }

    fn snapshot(&self) -> Value {
        let data = self.data.lock();
        let state = data.state();
        let session = data.session.as_ref().map(|session| {
            let feeds: Vec<_> = session.feeds.iter().map(|feed| feed.status()).collect();
            json!({
                "codec": session.codec, "feeds": feeds,
                "webrtc_token": self.rtc_token,
                "rtc_ports": self.rtc_range.as_ref().map(|range| [range.start(), range.end()]),
            })
        });
        let (cameras, discovery_error) = match &data.cameras {
            Ok(cameras) => (cameras.as_slice(), None),
            Err(error) => (&[][..], Some(error)),
        };
        json!({
            "state": state, "error": data.error,
            "discovery_error": discovery_error,
            "software_encoding": self.software,
            "argus_error": data.argus.failed_at.map(|_| "Argus cannot list the cameras. Restart the appliance if this persists."),
            "cameras": cameras, "selection": data.selection, "session": session,
            "recording": self.recorder.snapshot(),
        })
    }

    fn summary(&self) -> String {
        let data = self.data.lock();
        let state = data.state();
        let Ok(cameras) = &data.cameras else {
            return "Camera discovery unavailable".into();
        };
        let count = cameras.iter().filter(|camera| camera.detected()).count();
        let noun = if count == 1 { "camera" } else { "cameras" };
        format!("{count} {noun} · {}", state.to_lowercase())
    }

    async fn start(self: &Arc<Self>, request: StartRequest) -> Result<(), ApiError> {
        let _operation = self.operations.lock().await;
        if self.rtc_range.is_none() {
            return Err(ApiError::conflict("This appliance has no camera support."));
        }
        if self.shutting_down.is_cancelled() {
            return Err(ApiError::conflict("The camera service is shutting down."));
        }
        if self.recorder.in_progress() {
            return Err(ApiError::conflict("Wait for the recording to finish."));
        }
        let feeds: Vec<_> = {
            let data = self.data.lock();
            let cameras = data
                .cameras
                .as_ref()
                .map_err(|_| ApiError::conflict("Camera discovery is unavailable. Try again."))?;
            let mut ids = BTreeSet::new();
            let mut feeds = Vec::new();
            for selection in &request.cameras {
                if !ids.insert(&selection.id) {
                    return Err(ApiError::bad("Select each camera once."));
                }
                let camera = cameras
                    .iter()
                    .find(|camera| camera.id == selection.id)
                    .ok_or_else(|| ApiError::bad("A selected camera is unavailable."))?;
                if !camera.detected() {
                    return Err(ApiError::conflict(format!(
                        "{} is not detected.",
                        camera.label
                    )));
                }
                if !camera.modes.contains(&selection.mode) {
                    return Err(ApiError::bad(format!(
                        "{} does not offer that mode.",
                        camera.label
                    )));
                }
                let enabled: BTreeSet<_> = selection.feeds.iter().map(String::as_str).collect();
                if enabled.is_empty() {
                    return Err(ApiError::bad(format!("Enable a {} sensor.", camera.label)));
                }
                if enabled.len() != selection.feeds.len()
                    || !enabled
                        .iter()
                        .all(|name| camera.feeds.iter().any(|feed| feed.name == *name))
                {
                    return Err(ApiError::bad(format!(
                        "Select each {} sensor once.",
                        camera.label
                    )));
                }
                // Camera feed order keeps track order stable whatever the request order.
                feeds.extend(
                    camera
                        .feeds
                        .iter()
                        .filter(|feed| enabled.contains(feed.name))
                        .map(|feed| {
                            Arc::new(Feed::new(
                                format!("{}-{}", camera.id, feed.name),
                                camera.id.clone(),
                                feed.name,
                                format!(
                                    "connector{}-{}-{}",
                                    camera.port + 1,
                                    camera.model,
                                    feed.name
                                ),
                                feed.guid,
                                selection.mode,
                            ))
                        }),
                );
            }
            if feeds.is_empty() {
                return Err(ApiError::bad("Select a camera."));
            }
            let synced: BTreeSet<_> = request
                .cameras
                .iter()
                .map(|selection| selection.mode)
                .filter(|mode| mode.frame_synced())
                .collect();
            if synced.len() > 1 {
                return Err(ApiError::bad(
                    "Cameras at 1920×1200 share frame sync. Run them all at the same rate.",
                ));
            }
            feeds
        };
        let pixel_rate: u64 = feeds
            .iter()
            .map(|feed| {
                let (width, height) = feed.mode.size();
                u64::from(width * height) * u64::from(feed.mode.fps())
            })
            .sum();
        if self.software && pixel_rate > SOFTWARE_PIXEL_RATE {
            return Err(ApiError::bad(
                "Software encoding sustains two 1920×1200 feeds at 30 fps. Use 15 fps or 960×600 for more.",
            ));
        }
        // NVENC cannot produce conformant H.265 at 120 fps.
        let codec =
            if request.h265 && !self.software && feeds.iter().all(|feed| feed.mode.fps() <= 60) {
                Codec::H265
            } else {
                Codec::H264
            };
        self.stop_session().await.map_err(ApiError::conflict)?;
        let selection = Selection {
            cameras: request.cameras,
        };
        self.save(&selection).await.map_err(ApiError::internal)?;

        let mut data = self.data.lock();
        data.generation += 1;
        data.selection = selection;
        data.error = None;
        let cancel = CancellationToken::new();
        let task = tokio::spawn(self.clone().run_session(
            data.generation,
            feeds.clone(),
            codec,
            cancel.clone(),
        ));
        data.session = Some(Session {
            codec,
            feeds,
            cancel,
            task,
        });
        Ok(())
    }

    async fn save(&self, selection: &Selection) -> anyhow::Result<()> {
        tokio::fs::create_dir_all(&self.state_dir).await?;
        let temporary = self.state_dir.join("selection.json.tmp");
        tokio::fs::write(&temporary, serde_json::to_vec(selection)?).await?;
        tokio::fs::rename(temporary, self.state_dir.join("selection.json")).await?;
        Ok(())
    }

    async fn run_session(
        self: Arc<Self>,
        generation: u64,
        feeds: Vec<Arc<Feed>>,
        codec: Codec,
        cancel: CancellationToken,
    ) {
        let mut cameras = JoinSet::new();
        let mut ids: Vec<_> = feeds.iter().map(|feed| feed.camera.clone()).collect();
        ids.dedup();
        for id in ids {
            let feeds: Vec<_> = feeds
                .iter()
                .filter(|feed| feed.camera == id)
                .cloned()
                .collect();
            let (cancel, service) = (cancel.clone(), self.clone());
            cameras.spawn(async move { service.run_camera(&feeds, codec, &cancel).await });
        }
        while cameras.join_next().await.is_some() {}
        if cancel.is_cancelled() {
            return;
        }
        let mut data = self.data.lock();
        if data.generation == generation {
            data.session = None;
            data.error = Some(CAPTURE_FAILED);
        }
    }

    /// Stream one camera's feeds until the session stops or any feed fails.
    async fn run_camera(&self, feeds: &[Arc<Feed>], codec: Codec, cancel: &CancellationToken) {
        let stop = cancel.child_token();
        let codec = if self.software { "x264" } else { codec.arg() };
        let results = join_all(feeds.iter().map(|feed| async {
            let result = media::capture(feed, codec, &stop).await;
            stop.cancel();
            result.map_err(|error| (feed.id.as_str(), error))
        }))
        .await;
        if cancel.is_cancelled() {
            return;
        }
        for (feed, error) in results.into_iter().filter_map(Result::err) {
            tracing::error!(feed, error = format!("{error:#}"), "camera feed failed");
        }
        for feed in feeds {
            feed.mark_lost();
        }
        self.recorder
            .interrupt("A camera stopped during the recording.");
    }

    async fn stop_session(&self) -> Result<(), &'static str> {
        let Some(mut session) = self.data.lock().session.take() else {
            return Ok(());
        };
        self.recorder
            .interrupt("The feeds stopped during the recording.");
        session.cancel.cancel();
        if timeout(STOP_TIMEOUT, &mut session.task).await.is_err() {
            const BUSY: &str = "A camera has not released its capture. Try stopping again.";
            self.data.lock().session = Some(session);
            return Err(BUSY);
        }
        Ok(())
    }

    async fn record(&self, duration: u32) -> Result<(), ApiError> {
        if !DURATIONS.contains(&duration) {
            return Err(ApiError::bad("Choose a duration from 10 to 60 seconds."));
        }
        let _operation = self.operations.lock().await;
        let data = self.data.lock();
        let session = data
            .session
            .as_ref()
            .filter(|_| data.state() == "STREAMING")
            .ok_or_else(|| ApiError::conflict("Start the camera feeds to record."))?;
        // A lost camera leaves the session streaming, so record the feeds that are still live.
        let feeds: Vec<_> = session
            .feeds
            .iter()
            .filter(|feed| feed.state() == FeedState::Live)
            .cloned()
            .collect();
        if feeds.is_empty() {
            return Err(ApiError::conflict("Start the camera feeds to record."));
        }
        self.recorder
            .start(feeds, session.codec, duration)
            .map_err(ApiError::conflict)
    }
}

struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    fn bad(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: message.into(),
        }
    }

    fn conflict(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            message: message.into(),
        }
    }

    fn internal(error: anyhow::Error) -> Self {
        tracing::error!(error = format!("{error:#}"), "camera request failed");
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "The camera request could not be completed. Try again.".into(),
        }
    }
}

fn respond(service: &Service, status: StatusCode, result: Result<(), ApiError>) -> Response {
    service.publish();
    let mut snapshot = service.snapshot();
    match result {
        Ok(()) => (status, Json(snapshot)).into_response(),
        Err(error) => {
            snapshot["error"] = json!(error.message);
            (error.status, Json(snapshot)).into_response()
        }
    }
}

async fn authorize(State(service): State<Arc<Service>>, request: Request, next: Next) -> Response {
    let signed = request
        .headers()
        .get("X-Teka-Principal-Id")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|id| !id.trim().is_empty());
    if signed || service.access.open_mode().await {
        return next.run(request).await;
    }
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({"error": "Sign in required."})),
    )
        .into_response()
}

async fn state(State(service): State<Arc<Service>>) -> Json<Value> {
    Json(service.snapshot())
}

async fn start(
    State(service): State<Arc<Service>>,
    body: Result<Json<StartRequest>, JsonRejection>,
) -> Response {
    let result = match body {
        Ok(Json(request)) => service.start(request).await,
        Err(_) => Err(ApiError::bad("Select cameras, sensors and capture modes.")),
    };
    respond(&service, StatusCode::OK, result)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

async fn stop(
    State(service): State<Arc<Service>>,
    body: Result<Json<Empty>, JsonRejection>,
) -> Response {
    let result = match body {
        Ok(_) => {
            let _operation = service.operations.lock().await;
            service.data.lock().error = None;
            service.stop_session().await.map_err(ApiError::conflict)
        }
        Err(_) => Err(ApiError::bad("Stop expects an empty object.")),
    };
    respond(&service, StatusCode::OK, result)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordRequest {
    duration: u32,
}

async fn record(
    State(service): State<Arc<Service>>,
    body: Result<Json<RecordRequest>, JsonRejection>,
) -> Response {
    let result = match body {
        Ok(Json(RecordRequest { duration })) => service.record(duration).await,
        Err(_) => Err(ApiError::bad("Choose a duration from 10 to 60 seconds.")),
    };
    respond(&service, StatusCode::ACCEPTED, result)
}

async fn download(
    State(service): State<Arc<Service>>,
    RoutePath(name): RoutePath<String>,
) -> Response {
    let (file, length) = match service.recorder.download(&name).await {
        Ok(Some(found)) => found,
        Ok(None) => {
            return (StatusCode::NOT_FOUND, "Recording is no longer available.").into_response();
        }
        Err(error) => {
            return respond(
                &service,
                StatusCode::OK,
                Err(ApiError::internal(error.into())),
            );
        }
    };
    (
        [
            (header::CONTENT_TYPE, "video/x-matroska".to_owned()),
            (header::CONTENT_LENGTH, length.to_string()),
            (header::CACHE_CONTROL, "no-store".to_owned()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{name}\""),
            ),
        ],
        Body::from_stream(ReaderStream::with_capacity(file, 256 * 1024)),
    )
        .into_response()
}

async fn cards(State(service): State<Arc<Service>>, upgrade: WebSocketUpgrade) -> Response {
    service.cards.upgrade(&service, upgrade)
}

async fn status_stream(State(service): State<Arc<Service>>, upgrade: WebSocketUpgrade) -> Response {
    service.status.upgrade(&service, upgrade)
}

#[cfg(test)]
mod tests {
    use axum::http::Request;
    use tower::ServiceExt;

    use super::*;

    fn service(media: bool) -> (tempfile::TempDir, Arc<Service>) {
        let temp = tempfile::tempdir().unwrap();
        let mut service = Service::new(Config {
            state_dir: temp.path().join("state"),
            runtime_dir: temp.path().into(),
            runtime_url: "http://127.0.0.1:9".into(),
            rtc_ports: media.then_some(49180..=49183),
        });
        Arc::get_mut(&mut service).unwrap().software = false;
        (temp, service)
    }

    async fn post(
        router: &Router,
        endpoint: &str,
        body: &str,
        signed: bool,
    ) -> (StatusCode, Value) {
        let mut request = Request::post(format!("/api/v1/{endpoint}"))
            .header(header::CONTENT_TYPE, "application/json");
        if signed {
            request = request.header("X-Teka-Principal-Id", "operator");
        }
        let response = router
            .clone()
            .oneshot(request.body(Body::from(body.to_owned())).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }

    fn stereo(port: u32, modes: Vec<Mode>) -> Camera {
        Camera {
            id: format!("port{port}"),
            label: format!("ZED X · connector {}", port + 1),
            model: "zed-x".into(),
            sensor: "AR0234",
            port,
            feeds: ["left", "right"]
                .into_iter()
                .zip(0..)
                .map(|(name, index)| camera::Feed {
                    name,
                    guid: port * 2 + index,
                    detected: true,
                })
                .collect(),
            modes,
        }
    }

    #[tokio::test]
    async fn requires_sign_in_and_validates_requests() {
        let (_temp, service) = service(true);
        *service.access.cached.lock().await = Some((Instant::now(), false));
        service.data.lock().cameras = Ok(vec![
            stereo(0, vec![Mode::Hd1200At60]),
            stereo(1, vec![Mode::Hd1200At30]),
        ]);
        let router = service.clone().router();
        let request =
            r#"{"cameras":[{"id":"port0","mode":"HD1200_60","feeds":["left"]}],"h265":true}"#;
        assert_eq!(
            post(&router, "start", request, false).await.0,
            StatusCode::UNAUTHORIZED
        );
        for body in [
            r#"{"cameras":[{"id":"port0","mode":"HD1080_30","feeds":["left"]}],"h265":true}"#,
            r#"{"cameras":[{"id":"port1","mode":"HD1200_60","feeds":["left"]}],"h265":true}"#,
            r#"{"cameras":[{"id":"port0","mode":"HD1200_60","feeds":["left"]},{"id":"port0","mode":"HD1200_60","feeds":["right"]}],"h265":true}"#,
            r#"{"cameras":[{"id":"port0","mode":"HD1200_60","feeds":[]}],"h265":true}"#,
            r#"{"cameras":[{"id":"port0","mode":"HD1200_60","feeds":["left","left"]}],"h265":true}"#,
            r#"{"cameras":[{"id":"port0","mode":"HD1200_60","feeds":["mono"]}],"h265":true}"#,
            r#"{"cameras":[],"h265":true}"#,
            r#"{"cameras":[{"id":"port0","mode":"HD1200_60","feeds":["left"]},{"id":"port1","mode":"HD1200_30","feeds":["left"]}],"h265":true}"#,
            r#"{"cameras":[{"id":"port0","mode":"HD1200_60","feeds":["left"]}]}"#,
        ] {
            let (actual, state) = post(&router, "start", body, true).await;
            assert_eq!(actual, StatusCode::BAD_REQUEST, "{body}: {state}");
            assert!(state["error"].is_string() && state["session"].is_null());
        }
        for body in [
            r#"{"duration":9}"#,
            r#"{"duration":61}"#,
            r#"{"duration":10.5}"#,
        ] {
            assert_eq!(
                post(&router, "record", body, true).await.0,
                StatusCode::BAD_REQUEST
            );
        }
        let (status, state) = post(&router, "record", r#"{"duration":10}"#, true).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(state["recording"]["status"], "IDLE");
    }

    #[tokio::test]
    async fn bounds_software_encoding_to_h264_within_the_cpu_budget() {
        let (_temp, mut service) = service(true);
        Arc::get_mut(&mut service).unwrap().software = true;
        service.data.lock().cameras = Ok(vec![
            stereo(0, Mode::SOFTWARE.to_vec()),
            stereo(1, Mode::SOFTWARE.to_vec()),
        ]);
        let router = service.clone().router();
        let both = |mode| {
            format!(
                r#"{{"cameras":[{{"id":"port0","mode":"{mode}","feeds":["left","right"]}},{{"id":"port1","mode":"{mode}","feeds":["left","right"]}}],"h265":true}}"#
            )
        };
        let (status, state) = post(&router, "start", &both("HD1200_30"), true).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{state}");
        let (status, state) = post(&router, "start", &both("HD1200_15"), true).await;
        assert_eq!(status, StatusCode::OK, "{state}");
        assert_eq!(state["session"]["codec"], "H264");
        assert_eq!(state["software_encoding"], true);
        post(&router, "stop", "{}", true).await;
        service.close().await;
    }

    #[tokio::test]
    async fn starts_mixed_modes_persists_and_falls_back_to_h264_at_120_fps() {
        let (temp, service) = service(true);
        service.data.lock().cameras = Ok(vec![
            stereo(0, Mode::HARDWARE.to_vec()),
            stereo(1, vec![Mode::Hd1200At60, Mode::SvgaAt120]),
        ]);
        let router = service.clone().router();
        let mixed = r#"{"cameras":[{"id":"port1","mode":"HD1200_60","feeds":["right","left"]},{"id":"port0","mode":"SVGA_120","feeds":["right"]}],"h265":true}"#;
        let (status, state) = post(&router, "start", mixed, true).await;
        assert_eq!(status, StatusCode::OK, "{state}");
        assert_eq!(state["session"]["codec"], "H264");
        let feeds: Vec<_> = state["session"]["feeds"]
            .as_array()
            .unwrap()
            .iter()
            .map(|feed| (feed["id"].as_str().unwrap(), feed["mode"].as_str().unwrap()))
            .collect();
        assert_eq!(
            feeds,
            [
                ("port1-left", "HD1200_60"),
                ("port1-right", "HD1200_60"),
                ("port0-right", "SVGA_120"),
            ]
        );
        let saved = read_selection(&temp.path().join("state/selection.json"));
        assert_eq!(
            saved.cameras,
            serde_json::from_str::<StartRequest>(mixed).unwrap().cameras
        );

        let (_, state) = post(
            &router,
            "start",
            r#"{"cameras":[{"id":"port0","mode":"HD1200_60","feeds":["left","right"]}],"h265":true}"#,
            true,
        )
        .await;
        assert_eq!(state["session"]["codec"], "H265");
        let (status, state) = post(&router, "stop", "{}", true).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(state["state"], "IDLE");
        service.close().await;
    }
}
