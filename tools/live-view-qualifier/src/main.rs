use std::{
    collections::BTreeSet,
    fs,
    path::PathBuf,
    sync::{Arc, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use futures_util::StreamExt;
use livekit::{
    prelude::{RemoteTrack, Room, RoomEvent, RoomOptions},
    webrtc::video_stream::native::NativeVideoStream,
};
use reqwest::{Client, redirect::Policy};
use serde::{Deserialize, Serialize, de::Deserializer};
use sha2::{Digest, Sha256};
use tokio::{
    sync::{Barrier, watch},
    task::{JoinHandle, JoinSet},
    time::{Instant as TokioInstant, sleep_until, timeout, timeout_at},
};
use url::{Host, Url};
use uuid::Uuid;
use zeroize::Zeroizing;

const MAX_VIEWERS: usize = 50;
const MAX_TOKEN_AGE_SECONDS: u64 = 30;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const MEDIA_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_GRANT_RESPONSE_BYTES: usize = 64 * 1024;

struct Args {
    /// Proctoring API origin, for example http://127.0.0.1:8080 or an allowlisted staging HTTPS origin.
    api_base_url: String,

    /// Distinct synthetic or authorized review session IDs, one for each viewer.
    session_ids: Vec<Uuid>,

    /// Number of concurrent viewers (1–50); requires at least this many session IDs.
    viewers: usize,

    /// How long to hold each viewer connection; maximum two hours.
    duration_seconds: u64,

    /// Renew the lease and reconnect using the fresh short-lived LiveKit JWT.
    renew_every_seconds: u64,

    /// Permit only loopback API and LiveKit hosts (localhost, 127.0.0.1 or ::1).
    allow_loopback: bool,

    /// Permit HTTPS API and WSS LiveKit hosts listed by the corresponding flags.
    allow_staging: bool,

    /// Exact API hostname allowed in staging mode; repeat as needed.
    allow_api_hosts: Vec<String>,

    /// Exact LiveKit hostname allowed in staging mode; repeat as needed.
    allow_livekit_hosts: Vec<String>,
}

#[derive(Clone)]
enum TargetMode {
    Loopback,
    Staging {
        api_hosts: BTreeSet<String>,
        livekit_hosts: BTreeSet<String>,
    },
}

#[derive(Debug, Deserialize)]
struct LeaseGrant {
    lease_id: Uuid,
    session_id: Uuid,
    role: String,
    room: String,
    participant_identity: String,
    livekit_url: String,
    #[serde(deserialize_with = "zeroizing_string")]
    token: Zeroizing<String>,
    expires_at: i64,
    token_expires_at: i64,
}

fn zeroizing_string<'de, D>(deserializer: D) -> Result<Zeroizing<String>, D::Error>
where
    D: Deserializer<'de>,
{
    String::deserialize(deserializer).map(Zeroizing::new)
}

#[derive(Serialize)]
struct LeaseRequest {
    lease_id: Uuid,
}

#[derive(Clone)]
struct ApiClient {
    http: Client,
    base: String,
    reviewer_jwt: Arc<ReviewerTokenSource>,
}

#[derive(Clone)]
enum ReviewerTokenSource {
    Environment(Arc<Zeroizing<String>>),
    File(PathBuf),
}

impl ReviewerTokenSource {
    fn read(&self) -> Result<Zeroizing<String>, &'static str> {
        let token = match self {
            Self::Environment(value) => Zeroizing::new(value.to_string()),
            Self::File(path) => Zeroizing::new(
                fs::read_to_string(path).map_err(|_| "reviewer_token_file_read_failed")?,
            ),
        };
        let trimmed = Zeroizing::new(token.trim().to_owned());
        if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
            return Err("reviewer_token_malformed");
        }
        Ok(trimmed)
    }
}

impl ApiClient {
    fn new(base: Url, reviewer_jwt: ReviewerTokenSource) -> Result<Self, &'static str> {
        let http = Client::builder()
            .redirect(Policy::none())
            .timeout(Duration::from_secs(15))
            .no_proxy()
            .build()
            .map_err(|_| "api_client_setup_failed")?;
        Ok(Self {
            http,
            base: base.as_str().trim_end_matches('/').to_owned(),
            reviewer_jwt: Arc::new(reviewer_jwt),
        })
    }

    async fn acquire(
        &self,
        session_id: Uuid,
        lease_id: Uuid,
        cancel: &mut watch::Receiver<bool>,
    ) -> Result<(LeaseGrant, f64), &'static str> {
        let url = format!("{}/v1/sessions/{session_id}/live-view/leases", self.base);
        let reviewer_jwt = self.reviewer_jwt.read()?;
        let started = Instant::now();
        let response = tokio::select! {
            _ = cancelled(cancel) => return Err("run_cancelled"),
            result = self.http.post(url)
                .bearer_auth(reviewer_jwt.as_str())
                .json(&LeaseRequest { lease_id })
                .send() => result.map_err(|_| "lease_request_failed")?,
        };
        if !response.status().is_success() {
            return Err("lease_request_rejected");
        }
        let grant = parse_grant(response).await?;
        Ok((grant, millis(started.elapsed())))
    }

    async fn renew(
        &self,
        session_id: Uuid,
        lease_id: Uuid,
        cancel: &mut watch::Receiver<bool>,
    ) -> Result<(LeaseGrant, f64), &'static str> {
        let url = format!(
            "{}/v1/sessions/{session_id}/live-view/leases/{lease_id}/renew",
            self.base
        );
        let reviewer_jwt = self.reviewer_jwt.read()?;
        let started = Instant::now();
        let response = tokio::select! {
            _ = cancelled(cancel) => return Err("run_cancelled"),
            result = self.http.post(url)
                .bearer_auth(reviewer_jwt.as_str())
                .send() => result.map_err(|_| "lease_renewal_failed")?,
        };
        if !response.status().is_success() {
            return Err("lease_renewal_rejected");
        }
        let grant = parse_grant(response).await?;
        Ok((grant, millis(started.elapsed())))
    }

    async fn release(&self, session_id: Uuid, lease_id: Uuid) -> (Option<f64>, bool) {
        let url = format!(
            "{}/v1/sessions/{session_id}/live-view/leases/{lease_id}",
            self.base
        );
        let Ok(reviewer_jwt) = self.reviewer_jwt.read() else {
            return (None, false);
        };
        let started = Instant::now();
        match self
            .http
            .delete(url)
            .bearer_auth(reviewer_jwt.as_str())
            .send()
            .await
        {
            Ok(response) => (
                Some(millis(started.elapsed())),
                response.status().as_u16() == 204,
            ),
            Err(_) => (Some(millis(started.elapsed())), false),
        }
    }
}

async fn parse_grant(response: reqwest::Response) -> Result<LeaseGrant, &'static str> {
    if response
        .content_length()
        .is_some_and(|length| length > MAX_GRANT_RESPONSE_BYTES as u64)
    {
        return Err("lease_response_too_large");
    }
    let mut stream = response.bytes_stream();
    let mut body = Vec::with_capacity(1024);
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| "lease_response_read_failed")?;
        if body.len().saturating_add(chunk.len()) > MAX_GRANT_RESPONSE_BYTES {
            return Err("lease_response_too_large");
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).map_err(|_| "lease_response_invalid")
}

#[derive(Clone, Debug, Serialize)]
struct RenewalSample {
    lease_api_ms: Option<f64>,
    reconnect_ms: Option<f64>,
    first_track_ms_from_reconnect: Option<f64>,
    first_video_frame_ms_from_reconnect: Option<f64>,
    error: Option<&'static str>,
}

#[derive(Clone, Debug, Serialize)]
struct ViewerSample {
    session_ref: String,
    lease_ref: String,
    lease_api_ms: Option<f64>,
    connect_ms: Option<f64>,
    first_track_ms_from_connect: Option<f64>,
    first_video_frame_ms_from_connect: Option<f64>,
    renewals: Vec<RenewalSample>,
    release_api_ms: Option<f64>,
    release_confirmed: bool,
    error: Option<&'static str>,
    cleanup_error: Option<&'static str>,
}

impl ViewerSample {
    fn new(session_id: Uuid, lease_id: Uuid) -> Self {
        Self {
            session_ref: short_hash(session_id.as_bytes()),
            lease_ref: short_hash(lease_id.as_bytes()),
            lease_api_ms: None,
            connect_ms: None,
            first_track_ms_from_connect: None,
            first_video_frame_ms_from_connect: None,
            renewals: Vec::new(),
            release_api_ms: None,
            release_confirmed: false,
            error: None,
            cleanup_error: None,
        }
    }
}

struct ConnectedViewer {
    room: Room,
    frame_monitor: JoinHandle<()>,
    frame_stream_ended: tokio::sync::oneshot::Receiver<()>,
    connect_ms: f64,
    first_track_ms: f64,
    first_frame_ms: f64,
}

struct CommonWindow {
    ready: Barrier,
    start: OnceLock<(TokioInstant, u64)>,
}

impl CommonWindow {
    fn new(viewers: usize) -> Self {
        Self {
            ready: Barrier::new(viewers),
            start: OnceLock::new(),
        }
    }

    async fn wait_for_viewers(&self) -> TokioInstant {
        self.ready.wait().await;
        self.start
            .get_or_init(|| {
                let elapsed = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default();
                (TokioInstant::now(), elapsed.as_millis() as u64)
            })
            .0
    }
}

async fn cancelled(cancel: &mut watch::Receiver<bool>) {
    if *cancel.borrow() {
        return;
    }
    let _ = cancel.changed().await;
}

async fn connect_and_receive_video(
    grant: &LeaseGrant,
    session_id: Uuid,
    lease_id: Uuid,
    mode: &TargetMode,
    cancel: &mut watch::Receiver<bool>,
) -> Result<ConnectedViewer, &'static str> {
    validate_grant(grant, session_id, lease_id, mode)?;
    let connect_started = Instant::now();
    let room_result = tokio::select! {
        _ = cancelled(cancel) => return Err("run_cancelled"),
        result = timeout(CONNECT_TIMEOUT, Room::connect(
            &grant.livekit_url,
            grant.token.as_str(),
            RoomOptions::default(),
        )) => match result {
            Ok(Ok(value)) => value,
            Ok(Err(_)) => return Err("livekit_connect_failed"),
            Err(_) => return Err("livekit_connect_timed_out"),
        },
    };
    let (room, mut events) = room_result;
    let connect_ms = millis(connect_started.elapsed());
    let media_deadline = TokioInstant::now() + MEDIA_TIMEOUT;
    let (remote_video, first_track_ms) = loop {
        let event = tokio::select! {
            _ = cancelled(cancel) => {
                let _ = room.close().await;
                return Err("run_cancelled");
            },
            result = timeout_at(media_deadline, events.recv()) => match result {
                Ok(Some(event)) => event,
                Ok(None) => {
                    let _ = room.close().await;
                    return Err("livekit_event_stream_ended_before_video_track");
                }
                Err(_) => {
                    let _ = room.close().await;
                    return Err("no_published_video_track");
                }
            },
        };
        match event {
            RoomEvent::TrackSubscribed {
                track: RemoteTrack::Video(track),
                ..
            } => break (track, millis(connect_started.elapsed())),
            _ => {}
        }
    };

    let mut frames = NativeVideoStream::new(remote_video.rtc_track());
    let first_frame = tokio::select! {
        _ = cancelled(cancel) => {
            let _ = room.close().await;
            return Err("run_cancelled");
        },
        frame = timeout_at(media_deadline, frames.next()) => match frame {
            Ok(Some(frame)) if frame.buffer.width() > 0 && frame.buffer.height() > 0 => frame,
            Ok(Some(_)) => {
                let _ = room.close().await;
                return Err("invalid_published_video_frame");
            }
            Ok(None) => {
                let _ = room.close().await;
                return Err("published_video_stream_ended_before_frame");
            }
            Err(_) => {
                let _ = room.close().await;
                return Err("no_published_video_frame");
            }
        },
    };
    let _first_frame_dimensions = (first_frame.buffer.width(), first_frame.buffer.height());
    let first_frame_ms = millis(connect_started.elapsed());
    let (ended_tx, ended_rx) = tokio::sync::oneshot::channel();
    let frame_monitor = tokio::spawn(async move {
        while frames.next().await.is_some() {}
        let _ = ended_tx.send(());
    });

    Ok(ConnectedViewer {
        room,
        frame_monitor,
        frame_stream_ended: ended_rx,
        connect_ms,
        first_track_ms,
        first_frame_ms,
    })
}

fn validate_grant(
    grant: &LeaseGrant,
    session_id: Uuid,
    lease_id: Uuid,
    mode: &TargetMode,
) -> Result<(), &'static str> {
    if grant.session_id != session_id || grant.lease_id != lease_id || grant.role != "viewer" {
        return Err("lease_grant_binding_mismatch");
    }
    if grant.token.is_empty() || grant.room.is_empty() || grant.participant_identity.is_empty() {
        return Err("lease_grant_incomplete");
    }
    let now = unix_time();
    if grant.expires_at <= now
        || grant.token_expires_at <= now
        || grant.token_expires_at > grant.expires_at
        || grant.token_expires_at > now + MAX_TOKEN_AGE_SECONDS as i64 + 3
    {
        return Err("lease_grant_expiry_invalid");
    }
    validate_livekit_target(&grant.livekit_url, mode)
}

async fn run_viewer(
    client: ApiClient,
    mode: TargetMode,
    session_id: Uuid,
    duration: Duration,
    renew_every: Duration,
    window: Arc<CommonWindow>,
    cancel: watch::Receiver<bool>,
) -> ViewerSample {
    let lease_id = Uuid::new_v4();
    let mut sample = ViewerSample::new(session_id, lease_id);
    let mut cancel = cancel;
    let mut current_room: Option<ConnectedViewer> = None;

    let run_result: Result<(), &'static str> = async {
        let (mut grant, lease_api_ms) = client.acquire(session_id, lease_id, &mut cancel).await?;
        sample.lease_api_ms = Some(lease_api_ms);
        validate_grant(&grant, session_id, lease_id, &mode)?;

        let first_connection =
            connect_and_receive_video(&grant, session_id, lease_id, &mode, &mut cancel).await?;
        sample.connect_ms = Some(first_connection.connect_ms);
        sample.first_track_ms_from_connect = Some(first_connection.first_track_ms);
        sample.first_video_frame_ms_from_connect = Some(first_connection.first_frame_ms);
        current_room = Some(first_connection);

        // A slow viewer must not shorten the common observation interval.
        // Observe failures before the barrier so peers can be cancelled.
        let frame_end = &mut current_room.as_mut().expect("room connected before hold").frame_stream_ended;
        let started = tokio::select! {
            biased;
            _ = cancelled(&mut cancel) => return Err("run_cancelled"),
            _ = frame_end => return Err("published_video_stream_ended_before_common_window"),
            started = window.wait_for_viewers() => started,
        };
        let deadline = started + duration;
        let mut renew_at = TokioInstant::now() + renew_every;
        while TokioInstant::now() < deadline {
            tokio::select! {
                _ = cancelled(&mut cancel) => return Err("run_cancelled"),
                _ = sleep_until(deadline) => break,
                _ = sleep_until(renew_at) => {
                    let (next_grant, lease_api_ms) = client.renew(
                        session_id,
                        lease_id,
                        &mut cancel,
                    ).await?;
                    validate_grant(&next_grant, session_id, lease_id, &mode)?;
                    let old = current_room.take().expect("active room exists before renew");
                    let _ = old.room.close().await;
                    old.frame_monitor.abort();
                    let reconnect = connect_and_receive_video(
                        &next_grant,
                        session_id,
                        lease_id,
                        &mode,
                        &mut cancel,
                    ).await;
                    match reconnect {
                        Ok(next) => {
                            sample.renewals.push(RenewalSample {
                                lease_api_ms: Some(lease_api_ms),
                                reconnect_ms: Some(next.connect_ms),
                                first_track_ms_from_reconnect: Some(next.first_track_ms),
                                first_video_frame_ms_from_reconnect: Some(next.first_frame_ms),
                                error: None,
                            });
                            current_room = Some(next);
                            grant = next_grant;
                            renew_at = TokioInstant::now() + renew_every;
                        }
                        Err(error) => {
                            sample.renewals.push(RenewalSample {
                                lease_api_ms: Some(lease_api_ms),
                                reconnect_ms: None,
                                first_track_ms_from_reconnect: None,
                                first_video_frame_ms_from_reconnect: None,
                                error: Some(error),
                            });
                            return Err(error);
                        }
                    }
                }
                ended = &mut current_room.as_mut().expect("room connected before hold").frame_stream_ended => {
                    let _ = ended;
                    return Err("published_video_stream_ended_during_view");
                }
            }
        }
        let _ = grant;
        Ok(())
    }
    .await;

    if let Err(error) = run_result {
        sample.error = Some(error);
    }
    if let Some(room) = current_room.take() {
        let _ = room.room.close().await;
        room.frame_monitor.abort();
    }
    let (release_api_ms, confirmed) = client.release(session_id, lease_id).await;
    sample.release_api_ms = release_api_ms;
    sample.release_confirmed = confirmed;
    if !confirmed {
        sample.cleanup_error = Some("lease_release_unconfirmed");
    }
    sample
}

#[derive(Debug, Serialize)]
struct LatencySummary {
    samples: usize,
    p50_ms: Option<f64>,
    p95_ms: Option<f64>,
    p99_ms: Option<f64>,
}

fn summarize(mut values: Vec<f64>) -> LatencySummary {
    values.sort_by(f64::total_cmp);
    let percentile = |p: f64| {
        (!values.is_empty()).then(|| {
            let index = ((values.len() - 1) as f64 * p).ceil() as usize;
            round_ms(values[index])
        })
    };
    LatencySummary {
        samples: values.len(),
        p50_ms: percentile(0.50),
        p95_ms: percentile(0.95),
        p99_ms: percentile(0.99),
    }
}

#[derive(Debug, Serialize)]
struct RunReport {
    run_started_unix_seconds: i64,
    common_window_started_unix_ms: Option<u64>,
    target_mode: &'static str,
    requested_viewers: usize,
    requested_duration_seconds: u64,
    renew_every_seconds: u64,
    unique_sessions: usize,
    completed_viewers: usize,
    viewers_with_first_video_frame: usize,
    confirmed_releases: usize,
    qualification_claimed: bool,
    status: &'static str,
    latency_ms: LatencyReport,
    viewers: Vec<ViewerSample>,
}

#[derive(Debug, Serialize)]
struct LatencyReport {
    lease_api: LatencySummary,
    connect: LatencySummary,
    first_track_from_connect: LatencySummary,
    first_video_frame_from_connect: LatencySummary,
    renewal_api: LatencySummary,
    renewal_reconnect: LatencySummary,
    renewal_first_video_frame: LatencySummary,
    release_api: LatencySummary,
}

#[tokio::main]
async fn main() {
    if std::env::args_os()
        .skip(1)
        .eq([std::ffi::OsString::from("--livekit-licenses")])
    {
        print!(
            "{}\n{}\n{}",
            include_str!("../../../desktop/native/vendor/realtime/LIVEKIT-NOTICE"),
            include_str!("../../../desktop/native/vendor/realtime/LIVEKIT-LICENSE"),
            include_str!("../../../desktop/native/vendor/realtime/PBJSON-LICENSE")
        );
        return;
    }
    let args = match parse_args() {
        Ok(Some(args)) => args,
        Ok(None) => return,
        Err(error) => {
            eprintln!("live-view qualifier: {error}\n\n{}", usage());
            std::process::exit(2);
        }
    };
    let exit_code = match run(args).await {
        Ok(code) => code,
        Err(error) => {
            eprintln!("live-view qualifier: {error}");
            2
        }
    };
    std::process::exit(exit_code);
}

async fn run(args: Args) -> Result<i32, String> {
    validate_args(&args)?;
    let mode = target_mode(&args)?;
    let api_url = validate_api_target(&args.api_base_url, &mode).map_err(str::to_owned)?;
    let reviewer_jwt = load_reviewer_jwt()?;
    let client = ApiClient::new(api_url, reviewer_jwt).map_err(str::to_owned)?;
    let target_mode_name = if args.allow_loopback {
        "loopback"
    } else {
        "staging_allowlisted"
    };
    let run_started_unix_seconds = unix_time();
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let window = Arc::new(CommonWindow::new(args.viewers));
    let mut tasks = JoinSet::new();
    for (index, session_id) in args
        .session_ids
        .iter()
        .copied()
        .take(args.viewers)
        .enumerate()
    {
        let client = client.clone();
        let mode = mode.clone();
        let cancel = cancel_rx.clone();
        let window = window.clone();
        let duration = Duration::from_secs(args.duration_seconds);
        let renew_every = Duration::from_secs(args.renew_every_seconds);
        tasks.spawn(async move {
            let _ = index;
            run_viewer(
                client,
                mode,
                session_id,
                duration,
                renew_every,
                window,
                cancel,
            )
            .await
        });
    }

    let mut samples = Vec::with_capacity(args.viewers);
    let mut interrupted = false;
    while !tasks.is_empty() {
        tokio::select! {
            signal = tokio::signal::ctrl_c(), if !interrupted => {
                signal.map_err(|_| "could not listen for Ctrl-C".to_owned())?;
                interrupted = true;
                let _ = cancel_tx.send(true);
            }
            result = tasks.join_next() => {
                if let Some(Ok(sample)) = result {
                    if sample.error.is_some() || sample.cleanup_error.is_some() {
                        let _ = cancel_tx.send(true);
                    }
                    samples.push(sample);
                } else if result.is_some() {
                    let _ = cancel_tx.send(true);
                }
            }
        }
    }
    samples.sort_by(|left, right| left.session_ref.cmp(&right.session_ref));
    let completed_viewers = samples
        .iter()
        .filter(|sample| sample.error.is_none())
        .count();
    let viewers_with_first_video_frame = samples
        .iter()
        .filter(|sample| sample.first_video_frame_ms_from_connect.is_some())
        .count();
    let confirmed_releases = samples
        .iter()
        .filter(|sample| sample.release_confirmed)
        .count();
    let failed = interrupted
        || samples.len() != args.viewers
        || samples
            .iter()
            .any(|sample| sample.error.is_some() || sample.cleanup_error.is_some())
        || completed_viewers != args.viewers
        || viewers_with_first_video_frame != args.viewers
        || confirmed_releases != args.viewers;
    let report = build_report(
        run_started_unix_seconds,
        window.start.get().map(|(_, unix_ms)| *unix_ms),
        target_mode_name,
        &args,
        samples,
        completed_viewers,
        viewers_with_first_video_frame,
        confirmed_releases,
        if failed {
            "failed"
        } else {
            "completed_observation"
        },
    );
    println!(
        "{}",
        serde_json::to_string_pretty(&report).expect("serialize report")
    );
    Ok(if failed { 1 } else { 0 })
}

fn parse_args() -> Result<Option<Args>, String> {
    let mut api_base_url = None;
    let mut session_ids = Vec::new();
    let mut viewers = 50;
    let mut duration_seconds = 120;
    let mut renew_every_seconds = 15;
    let mut allow_loopback = false;
    let mut allow_staging = false;
    let mut allow_api_hosts = Vec::new();
    let mut allow_livekit_hosts = Vec::new();
    let mut arguments = std::env::args().skip(1);
    while let Some(argument) = arguments.next() {
        if argument == "--help" || argument == "-h" {
            println!("{}", usage());
            return Ok(None);
        }
        match argument.as_str() {
            "--api-base-url" => api_base_url = Some(next_value(&mut arguments, &argument)?),
            "--session-id" => {
                let value = next_value(&mut arguments, &argument)?;
                session_ids.push(
                    Uuid::parse_str(&value)
                        .map_err(|_| format!("invalid UUID passed to --session-id: {value}"))?,
                );
            }
            "--viewers" => {
                viewers = usize::try_from(parse_positive(
                    &next_value(&mut arguments, &argument)?,
                    &argument,
                )?)
                .map_err(|_| "--viewers is too large".to_owned())?;
            }
            "--duration-seconds" => {
                duration_seconds =
                    parse_positive(&next_value(&mut arguments, &argument)?, &argument)?
            }
            "--renew-every-seconds" => {
                renew_every_seconds =
                    parse_positive(&next_value(&mut arguments, &argument)?, &argument)?
            }
            "--allow-loopback" => allow_loopback = true,
            "--allow-staging" => allow_staging = true,
            "--allow-api-host" => allow_api_hosts.push(next_value(&mut arguments, &argument)?),
            "--allow-livekit-host" => {
                allow_livekit_hosts.push(next_value(&mut arguments, &argument)?)
            }
            _ => return Err(format!("unknown option: {argument}")),
        }
    }
    Ok(Some(Args {
        api_base_url: api_base_url.ok_or("--api-base-url is required")?,
        session_ids,
        viewers,
        duration_seconds,
        renew_every_seconds,
        allow_loopback,
        allow_staging,
        allow_api_hosts,
        allow_livekit_hosts,
    }))
}

fn next_value(
    arguments: &mut impl Iterator<Item = String>,
    option: &str,
) -> Result<String, String> {
    arguments
        .next()
        .ok_or_else(|| format!("{option} requires a value"))
}

fn parse_positive(value: &str, option: &str) -> Result<u64, String> {
    value
        .parse::<u64>()
        .ok()
        .filter(|value| *value > 0)
        .ok_or_else(|| format!("{option} must be a positive integer"))
}

fn usage() -> &'static str {
    "Usage: proctoring-live-view-qualifier --api-base-url URL --session-id UUID... \\
     --allow-loopback [--viewers N] [--duration-seconds N] [--renew-every-seconds N]\n\
     Staging: replace --allow-loopback with --allow-staging and pass exact \\
     --allow-api-host HOST and --allow-livekit-host HOST entries.\n\
     Reviewer JWT must be in PROCTORING_REVIEWER_JWT or PROCTORING_REVIEWER_JWT_FILE; \\
     it is never accepted on the command line."
}

fn validate_args(args: &Args) -> Result<(), String> {
    if args.allow_loopback == args.allow_staging {
        return Err("select exactly one target mode: --allow-loopback or --allow-staging".into());
    }
    if !(1..=MAX_VIEWERS).contains(&args.viewers) {
        return Err(format!("--viewers must be between 1 and {MAX_VIEWERS}"));
    }
    if args.session_ids.len() != args.viewers {
        return Err("provide exactly one distinct --session-id for each viewer".into());
    }
    let unique: BTreeSet<_> = args.session_ids.iter().copied().collect();
    if unique.len() != args.session_ids.len() {
        return Err("session IDs must be unique".into());
    }
    if args.duration_seconds == 0 || args.duration_seconds > 7_200 {
        return Err("--duration-seconds must be between 1 and 7200".into());
    }
    if args.renew_every_seconds == 0 || args.renew_every_seconds > 20 {
        return Err(
            "--renew-every-seconds must be between 1 and 20 to renew before token expiry".into(),
        );
    }
    if args.duration_seconds <= args.renew_every_seconds {
        return Err(
            "--duration-seconds must exceed --renew-every-seconds so at least one renewal is measured".into(),
        );
    }
    Ok(())
}

fn target_mode(args: &Args) -> Result<TargetMode, String> {
    if args.allow_loopback {
        if !args.allow_api_hosts.is_empty() || !args.allow_livekit_hosts.is_empty() {
            return Err("staging host allowlists cannot be used with --allow-loopback".into());
        }
        return Ok(TargetMode::Loopback);
    }
    if !args.allow_staging {
        return Err("select exactly one target mode: --allow-loopback or --allow-staging".into());
    }
    let api_hosts = canonical_hosts(&args.allow_api_hosts)?;
    let livekit_hosts = canonical_hosts(&args.allow_livekit_hosts)?;
    if api_hosts.is_empty() || livekit_hosts.is_empty() {
        return Err(
            "staging mode requires at least one --allow-api-host and --allow-livekit-host".into(),
        );
    }
    Ok(TargetMode::Staging {
        api_hosts,
        livekit_hosts,
    })
}

fn canonical_hosts(hosts: &[String]) -> Result<BTreeSet<String>, String> {
    hosts
        .iter()
        .map(|host| {
            let normalized = host.trim_end_matches('.').to_ascii_lowercase();
            if normalized.is_empty()
                || normalized != *host
                || normalized.contains('/')
                || normalized.contains('@')
                || normalized.contains(':')
            {
                return Err(format!("invalid exact hostname allowlist entry: {host}"));
            }
            Ok(normalized)
        })
        .collect()
}

fn validate_api_target(value: &str, mode: &TargetMode) -> Result<Url, &'static str> {
    if has_userinfo_delimiter(value) {
        return Err("api_url_must_not_contain_userinfo");
    }
    let url = Url::parse(value).map_err(|_| "api_url_invalid")?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !matches!(url.path(), "" | "/")
    {
        return Err("api_url_must_be_origin_only_http_or_https");
    }
    match mode {
        TargetMode::Loopback if is_loopback_host(url.host().expect("checked above")) => Ok(url),
        TargetMode::Staging { api_hosts, .. }
            if url.scheme() == "https"
                && url
                    .host_str()
                    .is_some_and(|host| api_hosts.contains(&host.to_ascii_lowercase())) =>
        {
            Ok(url)
        }
        TargetMode::Loopback => Err("api_target_not_loopback"),
        TargetMode::Staging { .. } => Err("api_target_not_allowlisted_https"),
    }
}

fn validate_livekit_target(value: &str, mode: &TargetMode) -> Result<(), &'static str> {
    if has_userinfo_delimiter(value) {
        return Err("livekit_url_must_not_contain_userinfo");
    }
    let url = Url::parse(value).map_err(|_| "livekit_url_invalid")?;
    if !matches!(url.scheme(), "ws" | "wss")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("livekit_url_invalid");
    }
    match mode {
        TargetMode::Loopback
            if matches!(url.scheme(), "ws" | "wss")
                && is_loopback_host(url.host().expect("checked above")) =>
        {
            Ok(())
        }
        TargetMode::Staging { livekit_hosts, .. }
            if url.scheme() == "wss"
                && url
                    .host_str()
                    .is_some_and(|host| livekit_hosts.contains(&host.to_ascii_lowercase())) =>
        {
            Ok(())
        }
        TargetMode::Loopback => Err("livekit_target_not_loopback"),
        TargetMode::Staging { .. } => Err("livekit_target_not_allowlisted_wss"),
    }
}

fn has_userinfo_delimiter(value: &str) -> bool {
    value
        .split_once("://")
        .and_then(|(_, remainder)| remainder.split(['/', '?', '#']).next())
        .is_none_or(|authority| authority.contains('@'))
}

fn is_loopback_host(host: Host<&str>) -> bool {
    match host {
        Host::Domain(domain) => domain.eq_ignore_ascii_case("localhost"),
        Host::Ipv4(ip) => ip.is_loopback(),
        Host::Ipv6(ip) => ip.is_loopback(),
    }
}

fn load_reviewer_jwt() -> Result<ReviewerTokenSource, String> {
    let source = match (
        std::env::var("PROCTORING_REVIEWER_JWT").ok(),
        std::env::var_os("PROCTORING_REVIEWER_JWT_FILE").map(PathBuf::from),
    ) {
        (Some(_), Some(_)) => {
            return Err(
                "set only one of PROCTORING_REVIEWER_JWT or PROCTORING_REVIEWER_JWT_FILE".into(),
            );
        }
        (Some(token), None) => ReviewerTokenSource::Environment(Arc::new(Zeroizing::new(token))),
        (None, Some(path)) => ReviewerTokenSource::File(path),
        (None, None) => {
            return Err(
                "set reviewer JWT in PROCTORING_REVIEWER_JWT or PROCTORING_REVIEWER_JWT_FILE"
                    .into(),
            );
        }
    };
    source
        .read()
        .map_err(|_| "reviewer JWT is empty, unreadable, or malformed".to_owned())?;
    Ok(source)
}

fn build_report(
    run_started_unix_seconds: i64,
    common_window_started_unix_ms: Option<u64>,
    target_mode: &'static str,
    args: &Args,
    viewers: Vec<ViewerSample>,
    completed_viewers: usize,
    viewers_with_first_video_frame: usize,
    confirmed_releases: usize,
    status: &'static str,
) -> RunReport {
    let values =
        |f: fn(&ViewerSample) -> Option<f64>| viewers.iter().filter_map(f).collect::<Vec<_>>();
    let renewal_values = |f: fn(&RenewalSample) -> Option<f64>| {
        viewers
            .iter()
            .flat_map(|viewer| viewer.renewals.iter().filter_map(f))
            .collect::<Vec<_>>()
    };
    let latency_ms = LatencyReport {
        lease_api: summarize(values(|sample| sample.lease_api_ms)),
        connect: summarize(values(|sample| sample.connect_ms)),
        first_track_from_connect: summarize(values(|sample| sample.first_track_ms_from_connect)),
        first_video_frame_from_connect: summarize(values(|sample| {
            sample.first_video_frame_ms_from_connect
        })),
        renewal_api: summarize(renewal_values(|sample| sample.lease_api_ms)),
        renewal_reconnect: summarize(renewal_values(|sample| sample.reconnect_ms)),
        renewal_first_video_frame: summarize(renewal_values(|sample| {
            sample.first_video_frame_ms_from_reconnect
        })),
        release_api: summarize(values(|sample| sample.release_api_ms)),
    };
    RunReport {
        run_started_unix_seconds,
        common_window_started_unix_ms,
        target_mode,
        requested_viewers: args.viewers,
        requested_duration_seconds: args.duration_seconds,
        renew_every_seconds: args.renew_every_seconds,
        unique_sessions: args.viewers,
        completed_viewers,
        viewers_with_first_video_frame,
        confirmed_releases,
        qualification_claimed: false,
        status,
        latency_ms,
        viewers,
    }
}

fn unix_time() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn short_hash(value: &[u8]) -> String {
    let digest = Sha256::digest(value);
    digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn millis(duration: Duration) -> f64 {
    round_ms(duration.as_secs_f64() * 1_000.0)
}

fn round_ms(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    #[tokio::test]
    async fn viewers_share_a_window_only_after_all_are_ready() {
        let window = Arc::new(CommonWindow::new(2));
        let first = tokio::spawn({
            let window = window.clone();
            async move { window.wait_for_viewers().await }
        });
        tokio::task::yield_now().await;
        assert!(window.start.get().is_none());
        assert!(!first.is_finished());

        let second = window.wait_for_viewers().await;
        assert_eq!(second, first.await.unwrap());
        assert_eq!(second, window.start.get().unwrap().0);
    }

    fn loopback() -> TargetMode {
        TargetMode::Loopback
    }

    #[test]
    fn accepts_loopback_only_and_rejects_external_urls() {
        assert!(validate_api_target("http://127.0.0.1:8080", &loopback()).is_ok());
        assert!(validate_api_target("http://[::1]:8080", &loopback()).is_ok());
        assert!(validate_api_target("http://localhost:8080", &loopback()).is_ok());
        assert!(validate_api_target("http://@localhost:8080", &loopback()).is_err());
        assert!(validate_api_target("http://user@localhost:8080", &loopback()).is_err());
        assert_eq!(
            validate_api_target("https://example.com", &loopback()).unwrap_err(),
            "api_target_not_loopback"
        );
        assert!(validate_api_target("http://127.0.0.1/path", &loopback()).is_err());
    }

    #[test]
    fn staging_requires_exact_https_and_wss_host_allowlists() {
        let mode = TargetMode::Staging {
            api_hosts: BTreeSet::from(["api.staging.example".into()]),
            livekit_hosts: BTreeSet::from(["live.staging.example".into()]),
        };
        assert!(validate_api_target("https://api.staging.example", &mode).is_ok());
        assert!(validate_api_target("https://@api.staging.example", &mode).is_err());
        assert!(validate_livekit_target("wss://live.staging.example", &mode).is_ok());
        assert!(validate_livekit_target("wss://@live.staging.example", &mode).is_err());
        assert!(validate_api_target("https://api.staging.example.evil", &mode).is_err());
        assert!(validate_api_target("http://api.staging.example", &mode).is_err());
        assert!(validate_livekit_target("ws://live.staging.example", &mode).is_err());
    }

    #[test]
    fn viewer_count_is_bounded_and_requires_distinct_session_ids() {
        let args = Args {
            api_base_url: "http://127.0.0.1:8080".into(),
            session_ids: vec![Uuid::nil()],
            viewers: 2,
            duration_seconds: 30,
            renew_every_seconds: 15,
            allow_loopback: true,
            allow_staging: false,
            allow_api_hosts: vec![],
            allow_livekit_hosts: vec![],
        };
        assert!(validate_args(&args).is_err());
    }

    #[test]
    fn run_must_be_long_enough_to_measure_a_renewal() {
        let args = Args {
            api_base_url: "http://127.0.0.1:8080".into(),
            session_ids: vec![Uuid::nil()],
            viewers: 1,
            duration_seconds: 15,
            renew_every_seconds: 15,
            allow_loopback: true,
            allow_staging: false,
            allow_api_hosts: vec![],
            allow_livekit_hosts: vec![],
        };
        assert!(validate_args(&args).is_err());
    }

    #[test]
    fn both_or_neither_target_modes_are_rejected() {
        let mut args = Args {
            api_base_url: "http://127.0.0.1:8080".into(),
            session_ids: vec![Uuid::nil()],
            viewers: 1,
            duration_seconds: 30,
            renew_every_seconds: 15,
            allow_loopback: false,
            allow_staging: false,
            allow_api_hosts: vec![],
            allow_livekit_hosts: vec![],
        };
        assert!(validate_args(&args).is_err());
        args.allow_loopback = true;
        args.allow_staging = true;
        assert!(validate_args(&args).is_err());
    }

    #[tokio::test]
    async fn api_client_does_not_follow_redirects() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let fake_server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 2048];
            let _ = stream.read(&mut request).await.unwrap();
            stream
                .write_all(
                    b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:9/redirected\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
        });
        let client = ApiClient::new(
            Url::parse(&format!("http://{address}")).unwrap(),
            ReviewerTokenSource::Environment(Arc::new(Zeroizing::new("fake-test-token".into()))),
        )
        .unwrap();
        let (_cancel_tx, mut cancel_rx) = watch::channel(false);
        let result = client
            .acquire(Uuid::new_v4(), Uuid::new_v4(), &mut cancel_rx)
            .await;
        assert!(matches!(result, Err("lease_request_rejected")));
        fake_server.await.unwrap();
    }
}
