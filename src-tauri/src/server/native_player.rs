//! Server-side native playback sessions.
//!
//! A native-routed source is decoded by the mpv/libmpv player on the server and
//! encoded to a browser-playable HLS stream. The WebView never supplies an mpv
//! option, a command or an upstream URL. Rust writes every option into a private
//! config file and argv, and mpv opens only a loopback URL served by this
//! module. The browser gets a same-origin playlist URL owned by the signed-in
//! Remote-User subject.
//!
//! Limits: one process per session, a small global and per-user cap, an idle
//! timeout, a hard lifetime cap, and cleanup that kills the process and removes
//! its temporary directory. Server transcode through FFmpeg stays available as
//! the fallback when the mpv binary cannot be started.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, Extension, Path as AxumPath, Request, State};
use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use crate::error::{AppError, AppResult};
use crate::player::{
    FormatConfidence, PlaybackDecoder, PlaybackFormatHint, PlaybackKind, PlaybackPlan,
};
use crate::server::front_proxy::RemoteUser;
use crate::server::ServerState;

/// The generated CC0 test pattern compiled into the binary.
const NATIVE_FIXTURE: &[u8] = include_bytes!("fixtures/native-sample.mkv");
const NATIVE_FIXTURE_ADDRESS: &str = "native:fixture";

const MAX_STREAMS: usize = 4;
const MAX_STREAMS_PER_USER: usize = 2;
const IDLE_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_LIFETIME: Duration = Duration::from_secs(6 * 60 * 60);
const PLAYLIST_WAIT_STEPS: usize = 200;
const PLAYLIST_WAIT_STEP: Duration = Duration::from_millis(100);
const SEGMENT_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// A backstop for the whole encoded session folder. The per-segment cap alone
/// does not bound a folder because a live playlist can keep every segment. The
/// playlist window below and this cap together bound the disk a session can
/// use; a session over the cap is failed and removed by the sweep.
const SESSION_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Encoded segments kept in the live playlist. With two-second segments this
/// is thirty seconds of margin, and older segments are deleted from disk.
const HLS_WINDOW_SEGMENTS: usize = 15;
const INPUT_CHUNK_BYTES: u64 = 64 * 1024;
const INPUT_URL_PREFIX: &str = "/native-input/";

const MPV_BIN_ENV: &str = "MARQUEE_MPV_BIN";
const FFMPEG_BIN_ENV: &str = "MARQUEE_FFMPEG_BIN";

/// A browser playlist URL and its opaque server session id.
#[derive(Debug, Clone)]
pub struct NativeStream {
    pub session_id: String,
    pub playlist_url: String,
}

#[derive(Debug, Clone)]
enum Source {
    /// The CC0 test pattern. Materialized inside the session folder.
    Fixture,
    File(PathBuf),
    Upstream {
        url: String,
        headers: Vec<(String, String)>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Engine {
    Mpv,
    Ffmpeg,
}

struct Session {
    input_token: String,
    owner: String,
    created: Instant,
    last_access: Instant,
    dir: PathBuf,
    playlist: PathBuf,
    input_url: String,
    start_sec: f64,
    source: Source,
    child: Option<Child>,
    engine: Engine,
    fallback_tried: bool,
    failed: bool,
}

#[derive(Debug, Clone)]
struct Settings {
    bind_addr: SocketAddr,
    data_dir: PathBuf,
    mpv_bin: String,
    ffmpeg_bin: String,
    /// Set by `configure`. Startup configures once; a second call is a bug.
    configured: bool,
}

struct Inner {
    settings: Mutex<Settings>,
    sessions: Mutex<HashMap<String, Session>>,
    create_lock: Mutex<()>,
    client: reqwest::Client,
}

/// The managed native playback surface for the headless server.
#[derive(Clone)]
pub struct NativePlayback {
    inner: Arc<Inner>,
}

impl Default for NativePlayback {
    fn default() -> Self {
        Self::from_env()
    }
}

impl NativePlayback {
    pub fn from_env() -> Self {
        // The same environment names and defaults as the server config. The
        // real values arrive through `configure` at startup; these defaults
        // keep the standalone type usable before that.
        let bind_addr = std::env::var(crate::server::config::BIND_ADDR_ENV)
            .ok()
            .and_then(|raw| raw.trim().parse().ok())
            .unwrap_or_else(|| {
                crate::server::config::DEFAULT_BIND_ADDR
                    .parse()
                    .expect("default bind address")
            });
        let data_dir = crate::server::config::data_dir_from_env().join("native");
        let mpv_bin = std::env::var(MPV_BIN_ENV)
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "mpv".to_string());
        let ffmpeg_bin = std::env::var(FFMPEG_BIN_ENV)
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "ffmpeg".to_string());
        Self::with_settings(Settings {
            bind_addr,
            data_dir,
            mpv_bin,
            ffmpeg_bin,
            configured: false,
        })
    }

    fn with_settings(settings: Settings) -> Self {
        // No whole-request timeout: a media body can legitimately take longer
        // than any fixed limit. Only connecting is bounded. Redirects are
        // confined to the origin of the stored URL, so a stored header is
        // never replayed to a different host; a cross-origin redirect stops
        // and is answered as a failure.
        let client = crate::outbound::public()
            .connect_timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                let first = attempt.previous().first();
                match first {
                    Some(first)
                        if attempt.previous().len() < 5 && same_origin(first, attempt.url()) =>
                    {
                        attempt.follow()
                    }
                    _ => attempt.stop(),
                }
            }))
            .build()
            .expect("native upstream client");
        Self {
            inner: Arc::new(Inner {
                settings: Mutex::new(settings),
                sessions: Mutex::new(HashMap::new()),
                create_lock: Mutex::new(()),
                client,
            }),
        }
    }

    /// Use the server's real bind address and data directory. Called exactly
    /// once at startup before any session exists. The input route is served on
    /// loopback, so a bind that is neither loopback nor unspecified would make
    /// the encoder's input URL unreachable; that is refused loudly here rather
    /// than failing silently when the first stream starts.
    pub fn configure(&self, bind_addr: SocketAddr, data_dir: PathBuf) -> AppResult<()> {
        let ip = bind_addr.ip();
        if !ip.is_loopback() && !ip.is_unspecified() {
            return Err(AppError::native_load_failed(
                "The native input route needs a loopback or unspecified bind address.",
            ));
        }
        {
            let mut settings = lock(&self.inner.settings);
            if settings.configured {
                return Err(AppError::internal(
                    "The native playback settings were already configured.",
                ));
            }
            settings.bind_addr = bind_addr;
            settings.data_dir = data_dir;
            settings.configured = true;
        }
        self.remove_stale_dirs();
        Ok(())
    }

    /// Start the idle and lifetime reaper. The task lives as long as the
    /// server process.
    pub fn spawn_reaper(&self) {
        let playback = self.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(30));
            loop {
                ticker.tick().await;
                playback.sweep();
            }
        });
    }

    /// Rewrite every native variant to a same-origin HLS variant backed by a
    /// server session. The upstream URL and any upstream header stay on the
    /// server; the browser plan carries only the playlist path.
    pub fn prepare_plan(&self, owner: &str, plan: &mut PlaybackPlan) -> AppResult<()> {
        let native_indexes: Vec<usize> = plan
            .variants
            .iter()
            .enumerate()
            .filter(|(_, variant)| variant.decoder == PlaybackDecoder::Native)
            .map(|(index, _)| index)
            .collect();
        if native_indexes.is_empty() {
            return Ok(());
        }
        if native_indexes.len() != plan.variants.len() {
            // A mixed plan would force one header decision for both kinds:
            // clearing plan.headers breaks web variants that need them, and
            // keeping them would hand native upstream credentials to the
            // browser. No plan builder produces a mix today, so refuse it
            // rather than guess.
            return Err(AppError::playback_rejected(
                "A playback plan cannot mix native and web variants.",
            ));
        }

        let headers = plan
            .headers
            .iter()
            .map(|entry| (entry.name.clone(), entry.value.clone()))
            .collect::<Vec<_>>();
        let mut rewrites = Vec::new();
        for index in native_indexes {
            match source_from_plan_variant(&plan.variants[index].url, &headers)
                .and_then(|source| self.create_session(owner, source, 0.0))
            {
                Ok(stream) => rewrites.push((index, stream)),
                Err(error) => {
                    for (_, stream) in rewrites {
                        let _ = self.stop_owned(owner, &stream.session_id);
                    }
                    return Err(error);
                }
            }
        }

        for (index, stream) in rewrites {
            let variant = &mut plan.variants[index];
            variant.url = stream.playlist_url;
            variant.kind = PlaybackKind::Hls;
            variant.decoder = PlaybackDecoder::Web;
            variant.format = Some(PlaybackFormatHint {
                container: Some("hls".to_string()),
                video_codec: Some("h264".to_string()),
                audio_codec: Some("aac".to_string()),
                confidence: FormatConfidence::Known,
            });
            variant.native_session_id = None;
        }

        plan.kind = PlaybackKind::Hls;
        plan.headers.clear();
        if let Some(first) = plan.variants.first() {
            plan.url = first.url.clone();
        }
        Ok(())
    }

    /// Create a native session and start the encoder. The playlist may not
    /// exist yet; the playlist handler waits for it.
    fn create_session(
        &self,
        owner: &str,
        source: Source,
        start_sec: f64,
    ) -> AppResult<NativeStream> {
        let _creating = lock(&self.inner.create_lock);
        self.sweep();
        let settings = lock(&self.inner.settings).clone();
        self.check_limits(owner)?;

        let id = random_hex(16)?;
        let input_token = random_hex(32)?;
        let dir = settings.data_dir.join(&id);
        std::fs::create_dir_all(&dir).map_err(|_| {
            AppError::native_load_failed("The native session folder could not be made.")
        })?;
        if let Err(error) = set_private_dir(&dir) {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(error);
        }

        let source = match source {
            Source::Fixture => {
                let path = dir.join("source.mkv");
                if std::fs::write(&path, NATIVE_FIXTURE).is_err() {
                    let _ = std::fs::remove_dir_all(&dir);
                    return Err(AppError::native_load_failed(
                        "The native sample could not be written.",
                    ));
                }
                Source::File(path)
            }
            Source::File(path) => Source::File(path),
            Source::Upstream { url, headers } => {
                if let Err(error) = validate_upstream_url(&url) {
                    let _ = std::fs::remove_dir_all(&dir);
                    return Err(error);
                }
                for (name, value) in &headers {
                    if let Err(error) = validate_header(name, value) {
                        let _ = std::fs::remove_dir_all(&dir);
                        return Err(error);
                    }
                }
                Source::Upstream { url, headers }
            }
        };

        let playlist = dir.join("master.m3u8");
        // The input route is served by this process on loopback. configure()
        // guarantees the bind is loopback or unspecified, so 127.0.0.1 with
        // the configured port always reaches it.
        let input_url = format!(
            "http://127.0.0.1:{}{}{}/{}/media",
            settings.bind_addr.port(),
            INPUT_URL_PREFIX,
            id,
            input_token
        );
        if let Err(error) = validate_loopback_url(&input_url) {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(error);
        }

        if std::fs::write(dir.join("mpv.conf"), mpv_config()).is_err() {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(AppError::native_load_failed(
                "The native player config could not be written.",
            ));
        }

        let mut session = Session {
            input_token,
            owner: owner.to_string(),
            created: Instant::now(),
            last_access: Instant::now(),
            dir: dir.clone(),
            playlist,
            input_url,
            start_sec,
            source,
            child: None,
            engine: Engine::Mpv,
            fallback_tried: false,
            failed: false,
        };

        let spawned = spawn_mpv(&settings, &session, start_sec);
        match spawned {
            Ok(child) => session.child = Some(child),
            Err(_) => match spawn_ffmpeg(&settings, &session, start_sec) {
                Ok(child) => {
                    session.child = Some(child);
                    session.engine = Engine::Ffmpeg;
                    session.fallback_tried = true;
                }
                Err(_) => {
                    let _ = std::fs::remove_dir_all(&dir);
                    return Err(AppError::native_unavailable());
                }
            },
        }

        let playlist_url = format!("/native/{}/master.m3u8", id);
        lock(&self.inner.sessions).insert(id.clone(), session);
        Ok(NativeStream {
            session_id: id,
            playlist_url,
        })
    }

    fn check_limits(&self, owner: &str) -> AppResult<()> {
        let sessions = lock(&self.inner.sessions);
        let total = sessions.len();
        let for_owner = sessions
            .values()
            .filter(|session| session.owner == owner)
            .count();
        if total >= MAX_STREAMS || for_owner >= MAX_STREAMS_PER_USER {
            return Err(AppError::native_command_rejected(
                "Too many native streams are open. Stop one and try again.",
            ));
        }
        Ok(())
    }

    /// Kill and remove one session owned by this subject.
    pub fn stop_owned(&self, owner: &str, id: &str) -> AppResult<()> {
        if !is_session_id(id) {
            return Err(AppError::native_session_unknown());
        }
        let mut sessions = lock(&self.inner.sessions);
        let Some(session) = sessions.get(id) else {
            return Err(AppError::native_session_unknown());
        };
        if session.owner != owner {
            return Err(AppError::native_session_unknown());
        }
        if let Some(mut session) = sessions.remove(id) {
            stop_session(&mut session);
        }
        Ok(())
    }

    fn owned(&self, id: &str, owner: &str) -> bool {
        lock(&self.inner.sessions)
            .get(id)
            .is_some_and(|session| session.owner == owner)
    }

    /// Remove idle, expired, or finished sessions, fail sessions whose
    /// encoder died without ENDLIST, and fail sessions whose folder grew past
    /// the disk cap. Called by the reaper and on every new session.
    pub fn sweep(&self) {
        let now = Instant::now();
        let settings = lock(&self.inner.settings).clone();
        let mut sessions = lock(&self.inner.sessions);
        let mut doomed = Vec::new();
        for (id, session) in sessions.iter_mut() {
            let expired = now.duration_since(session.created) > MAX_LIFETIME;
            let idle = now.duration_since(session.last_access) > IDLE_TIMEOUT;
            let exited = session
                .child
                .as_mut()
                .and_then(|child| child.try_wait().ok().flatten())
                .is_some();
            let endlist = playlist_has_endlist(session);
            // M4: an encoder that exited without ENDLIST died mid-stream.
            // Retry FFmpeg once when the first engine was mpv; otherwise fail
            // the session, so a stale playlist is never served forever.
            if exited && !endlist {
                if session.engine == Engine::Mpv && !session.fallback_tried {
                    session.fallback_tried = true;
                    clear_stale_output(session);
                    match spawn_ffmpeg(&settings, session, session.start_sec) {
                        Ok(child) => {
                            session.child = Some(child);
                            session.engine = Engine::Ffmpeg;
                        }
                        Err(_) => session.failed = true,
                    }
                } else {
                    session.failed = true;
                }
            }
            // M3: the playlist window deletes old segments, and this backstop
            // fails a folder that still grew past the cap, for example
            // because an engine ignored the window.
            if !session.failed && session_dir_bytes(&session.dir) > SESSION_MAX_BYTES {
                session.failed = true;
            }
            let settled = session.last_access.elapsed() > Duration::from_secs(60);
            let finished = exited && endlist && settled;
            let failed = session.failed && settled;
            if expired || idle || finished || failed {
                doomed.push(id.clone());
            }
        }
        for id in doomed {
            if let Some(mut session) = sessions.remove(&id) {
                stop_session(&mut session);
            }
        }
    }

    fn remove_stale_dirs(&self) {
        let data_dir = lock(&self.inner.settings).data_dir.clone();
        let Ok(entries) = std::fs::read_dir(&data_dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if is_session_id(&name) && entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false)
            {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }

    fn input_target(&self, id: &str, token: &str) -> Option<Source> {
        let mut sessions = lock(&self.inner.sessions);
        let session = sessions.get_mut(id)?;
        if !constant_time_eq(session.input_token.as_bytes(), token.as_bytes()) {
            return None;
        }
        session.last_access = Instant::now();
        match &session.source {
            Source::Fixture => None,
            Source::File(path) => Some(Source::File(path.clone())),
            Source::Upstream { url, headers } => Some(Source::Upstream {
                url: url.clone(),
                headers: headers.clone(),
            }),
        }
    }

    async fn wait_playlist(&self, id: &str, owner: &str) -> PlaylistOutcome {
        for _ in 0..PLAYLIST_WAIT_STEPS {
            let failed = {
                let mut sessions = lock(&self.inner.sessions);
                match sessions.get_mut(id) {
                    None => return PlaylistOutcome::Unknown,
                    Some(session) if session.owner != owner => return PlaylistOutcome::Unknown,
                    Some(session) => {
                        let exited = session
                            .child
                            .as_mut()
                            .and_then(|child| child.try_wait().ok().flatten())
                            .is_some();
                        // Death is checked before the playlist is served: a
                        // playlist left behind by a dead encoder without
                        // ENDLIST is stale and must never be returned.
                        if exited && !playlist_has_endlist(session) {
                            if session.engine == Engine::Mpv && !session.fallback_tried {
                                session.fallback_tried = true;
                                clear_stale_output(session);
                                let settings = lock(&self.inner.settings).clone();
                                match spawn_ffmpeg(&settings, session, session.start_sec) {
                                    Ok(child) => {
                                        session.child = Some(child);
                                        session.engine = Engine::Ffmpeg;
                                    }
                                    Err(_) => session.failed = true,
                                }
                            } else {
                                session.failed = true;
                            }
                        }
                        if session.failed {
                            return PlaylistOutcome::Failed;
                        }
                        if let Some(bytes) = read_ready_playlist(session) {
                            session.last_access = Instant::now();
                            return PlaylistOutcome::Ready(bytes);
                        }
                        false
                    }
                }
            };
            if failed {
                return PlaylistOutcome::Failed;
            }
            tokio::time::sleep(PLAYLIST_WAIT_STEP).await;
        }
        PlaylistOutcome::Failed
    }

    fn segment(&self, id: &str, owner: &str, name: &str) -> Option<PathBuf> {
        if !is_playlist_asset(name) {
            return None;
        }
        let session = {
            let mut sessions = lock(&self.inner.sessions);
            let session = sessions.get_mut(id)?;
            if session.owner != owner {
                return None;
            }
            session.last_access = Instant::now();
            session.dir.clone()
        };
        let candidate = session.join(name);
        let canonical_dir = session.canonicalize().ok()?;
        let canonical = candidate.canonicalize().ok()?;
        if !canonical.starts_with(&canonical_dir) {
            return None;
        }
        let metadata = std::fs::metadata(&canonical).ok()?;
        if !metadata.is_file() || metadata.len() > SEGMENT_MAX_BYTES {
            return None;
        }
        Some(canonical)
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        let sessions = self
            .sessions
            .get_mut()
            .unwrap_or_else(|error| error.into_inner());
        for (_, mut session) in sessions.drain() {
            stop_session(&mut session);
        }
    }
}

enum PlaylistOutcome {
    Ready(Vec<u8>),
    Unknown,
    Failed,
}

fn source_from_plan_variant(url: &str, headers: &[(String, String)]) -> AppResult<Source> {
    if url == NATIVE_FIXTURE_ADDRESS {
        return Ok(Source::Fixture);
    }
    validate_upstream_url(url)?;
    Ok(Source::Upstream {
        url: url.to_string(),
        headers: headers.to_vec(),
    })
}

fn read_ready_playlist(session: &Session) -> Option<Vec<u8>> {
    let bytes = std::fs::read(&session.playlist).ok()?;
    let text = std::str::from_utf8(&bytes).ok()?;
    if !text.starts_with("#EXTM3U") {
        return None;
    }
    if !text.contains(".ts") && !text.contains("#EXT-X-ENDLIST") {
        return None;
    }
    Some(bytes)
}

/// The encoder wrote its final playlist. Without this marker an exited child
/// is a mid-stream death, not a finished stream.
fn playlist_has_endlist(session: &Session) -> bool {
    std::fs::read_to_string(&session.playlist)
        .map(|text| text.contains("#EXT-X-ENDLIST"))
        .unwrap_or(false)
}

/// Logical bytes held by one session folder. Cheap enough for the sweep: a
/// session holds a playlist and a bounded number of segments.
fn session_dir_bytes(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter_map(|entry| entry.metadata().ok())
        .filter(|metadata| metadata.is_file())
        .map(|metadata| metadata.len())
        .sum()
}

/// Drop encoded output left by a dead encoder before a retry. The source file
/// of a fixture lives in the same folder, so only playlist assets go.
fn clear_stale_output(session: &Session) {
    let _ = std::fs::remove_file(&session.playlist);
    let Ok(entries) = std::fs::read_dir(&session.dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if is_playlist_asset(&name) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn stop_session(session: &mut Session) {
    if let Some(mut child) = session.child.take() {
        let _ = child.kill();
        let _ = child.wait();
    }
    let _ = std::fs::remove_dir_all(&session.dir);
}

fn spawn_mpv(settings: &Settings, session: &Session, start_sec: f64) -> std::io::Result<Child> {
    let mut command = Command::new(&settings.mpv_bin);
    command
        .arg(format!("--config-dir={}", session.dir.display()))
        .arg("--config=yes")
        .arg(format!("--o={}", session.playlist.to_string_lossy()))
        .arg(format!("--start={:.3}", start_sec.clamp(0.0, 360_000.0)))
        .arg(&session.input_url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    hide_window(&mut command);
    command.spawn()
}

fn spawn_ffmpeg(settings: &Settings, session: &Session, start_sec: f64) -> std::io::Result<Child> {
    let mut command = ffmpeg_command(settings, session, start_sec);
    hide_window(&mut command);
    command.spawn()
}

/// The FFmpeg argv, split from spawning so a test can prove the seek lands
/// before the input without a real encoder.
fn ffmpeg_command(settings: &Settings, session: &Session, start_sec: f64) -> Command {
    let mut command = Command::new(&settings.ffmpeg_bin);
    command.args(["-hide_banner", "-nostdin", "-loglevel", "error", "-y"]);
    // Input seeking before -i is fast, and it matches the mpv --start path so
    // resuming a native stream starts at the requested second on either engine.
    if start_sec > 0.0 {
        command
            .arg("-ss")
            .arg(format!("{:.3}", start_sec.clamp(0.0, 360_000.0)));
    }
    command
        .args([
            "-i",
            session.input_url.as_str(),
            "-map",
            "0:v:0?",
            "-map",
            "0:a:0?",
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-crf",
            "23",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "48",
            "-keyint_min",
            "48",
            "-sc_threshold",
            "0",
            "-c:a",
            "aac",
            "-b:a",
            "128k",
            "-ac",
            "2",
            "-f",
            "hls",
            "-hls_time",
            "2",
        ])
        .arg("-hls_list_size")
        .arg(HLS_WINDOW_SEGMENTS.to_string())
        .arg("-hls_flags")
        .arg("delete_segments")
        .arg(&session.playlist)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

fn hide_window(command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = command;
    }
}

fn mpv_config() -> String {
    // Rust owns the whole surface. No user config, scripts, key bindings,
    // on-screen controls, extractor, external subtitles or resume state. The
    // output format and codecs are fixed so the browser receives H.264 and AAC
    // in HLS. Encoding options live in the [encoding] profile; mpv rejects the
    // output path in a config file, so only that path and the input URL are
    // argv.
    let ofopts =
        format!("ofopts=hls_time=2,hls_list_size={HLS_WINDOW_SEGMENTS},hls_flags=delete_segments");
    [
        "# Marquee Self-Hosted native session. Rust owns every option.",
        "config=yes",
        "terminal=no",
        "input-default-bindings=no",
        "input-vo-keyboard=no",
        "osc=no",
        "ytdl=no",
        "load-scripts=no",
        "autoload-files=no",
        "sub-auto=no",
        "audio-file-auto=no",
        "save-position-on-quit=no",
        "resume-playback=no",
        "hwdec=no",
        "vo=null",
        "ao=null",
        "",
        "[encoding]",
        "of=hls",
        ofopts.as_str(),
        "ovc=libx264",
        "ovcopts=preset=veryfast,crf=23,g=48,keyint_min=48,sc_threshold=0",
        "oac=aac",
        "oacopts=b=128k",
        "",
    ]
    .join("\n")
}

fn random_hex(bytes: usize) -> AppResult<String> {
    let mut value = vec![0u8; bytes];
    getrandom::getrandom(&mut value)
        .map_err(|_| AppError::internal("The native session could not be created."))?;
    let mut output = String::with_capacity(bytes * 2);
    for byte in value {
        use std::fmt::Write;
        let _ = write!(output, "{byte:02x}");
    }
    Ok(output)
}

pub fn is_session_id(value: &str) -> bool {
    value.len() == 32
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn is_input_token(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right) {
        diff |= a ^ b;
    }
    diff == 0
}

fn validate_header(name: &str, value: &str) -> AppResult<()> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return Err(AppError::playback_rejected(
            "The native source has an invalid request header.",
        ));
    }
    if value.len() > 1024 || value.contains(['\r', '\n']) {
        return Err(AppError::playback_rejected(
            "The native source has an invalid request header value.",
        ));
    }
    Ok(())
}

/// Only plain http on IPv4 loopback with a real port and the server's own
/// input route. No userinfo, query, fragment or control character.
pub fn validate_loopback_url(raw: &str) -> AppResult<()> {
    let invalid = || AppError::native_load_failed("The native stream address is not valid.");
    if raw.is_empty() || raw.len() > 2048 || raw.chars().any(char::is_control) {
        return Err(invalid());
    }
    let url = url::Url::parse(raw).map_err(|_| invalid())?;
    if url.scheme() != "http" || url.host_str() != Some("127.0.0.1") {
        return Err(invalid());
    }
    if url.port().is_none() || !url.username().is_empty() || url.password().is_some() {
        return Err(invalid());
    }
    if !url.path().starts_with(INPUT_URL_PREFIX)
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid());
    }
    let parts = url.path().trim_matches('/').split('/').collect::<Vec<_>>();
    if parts.len() != 4 || parts[0] != "native-input" || parts[3] != "media" {
        return Err(invalid());
    }
    if !is_session_id(parts[1]) || !is_input_token(parts[2]) {
        return Err(invalid());
    }
    Ok(())
}

/// Scheme, host and port must all match. Used by the redirect policy so a
/// stored request header is only ever replayed to the origin the plan named.
fn same_origin(left: &url::Url, right: &url::Url) -> bool {
    left.scheme() == right.scheme()
        && left.host_str() == right.host_str()
        && left.port_or_known_default() == right.port_or_known_default()
}

/// An upstream URL comes only from a plan built by Rust. The scheme must be
/// http or https, with a host and no userinfo.
pub fn validate_upstream_url(raw: &str) -> AppResult<()> {
    let invalid = || AppError::playback_rejected("The native source address is not valid.");
    if raw.is_empty() || raw.len() > 2048 || raw.chars().any(char::is_control) {
        return Err(invalid());
    }
    let url = url::Url::parse(raw).map_err(|_| invalid())?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(invalid());
    }
    if url.host().is_none() || !url.username().is_empty() || url.password().is_some() {
        return Err(invalid());
    }
    if url.fragment().is_some() {
        return Err(invalid());
    }
    Ok(())
}

fn is_playlist_asset(name: &str) -> bool {
    if name.len() < 4 || name.len() > 100 || name.starts_with('.') {
        return false;
    }
    if !name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    {
        return false;
    }
    name.ends_with(".ts") || name.ends_with(".m4s")
}

fn set_private_dir(path: &Path) -> AppResult<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = std::fs::metadata(path)
            .map_err(AppError::from)?
            .permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(path, permissions).map_err(AppError::from)?;
    }
    #[cfg(windows)]
    {
        // A session folder holds encoded media and the tokenized input URL.
        // Remove inherited access and grant the running account only.
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let user = std::env::var("USERNAME").map_err(|_| {
            AppError::native_load_failed("The native session folder could not be secured.")
        })?;
        let status = Command::new("icacls")
            .arg(path)
            .arg("/inheritance:r")
            .arg("/grant:r")
            .arg(format!("{user}:(OI)(CI)F"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .map_err(AppError::from)?;
        if !status.success() {
            return Err(AppError::native_load_failed(
                "The native session folder could not be secured.",
            ));
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
    }
    Ok(())
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

// HTTP handlers -----------------------------------------------------------------

pub async fn playlist_handler(
    State(state): State<Arc<ServerState>>,
    Extension(user): Extension<RemoteUser>,
    AxumPath(session_id): AxumPath<String>,
) -> Response {
    if !is_session_id(&session_id) || !state.app.native.owned(&session_id, &user.0) {
        return not_found();
    }
    match state.app.native.wait_playlist(&session_id, &user.0).await {
        PlaylistOutcome::Ready(bytes) => playlist_response(bytes),
        PlaylistOutcome::Unknown => not_found(),
        PlaylistOutcome::Failed => (
            StatusCode::BAD_GATEWAY,
            "The native stream did not become ready.",
        )
            .into_response(),
    }
}

pub async fn segment_handler(
    State(state): State<Arc<ServerState>>,
    Extension(user): Extension<RemoteUser>,
    AxumPath((session_id, name)): AxumPath<(String, String)>,
) -> Response {
    if !is_session_id(&session_id) {
        return not_found();
    }
    let Some(path) = state.app.native.segment(&session_id, &user.0, &name) else {
        return not_found();
    };
    // Stream the segment with backpressure instead of loading up to the
    // 64 MiB per-segment cap into memory.
    let metadata = match tokio::fs::metadata(&path).await {
        Ok(metadata) if metadata.is_file() => metadata,
        _ => return not_found(),
    };
    match range_body(&path, 0, metadata.len()).await {
        Ok(body) => {
            let mut response = Response::new(body);
            *response.status_mut() = StatusCode::OK;
            let headers = response.headers_mut();
            headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("video/mp2t"));
            headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            if let Ok(value) = HeaderValue::from_str(&metadata.len().to_string()) {
                headers.insert(header::CONTENT_LENGTH, value);
            }
            response
        }
        Err(_) => not_found(),
    }
}

/// The loopback-only input route. It is deliberately outside the front proxy
/// middleware: mpv has no way to send Remote-User proof. Access needs a loopback
/// peer, an exact 32 hex session id and a 64 hex per-session token.
pub async fn input_handler(
    State(state): State<Arc<ServerState>>,
    AxumPath((session_id, token)): AxumPath<(String, String)>,
    request: Request,
) -> Response {
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0);
    let Some(peer) = peer else {
        return forbidden();
    };
    input_response(&state.app.native, peer, &session_id, &token, request).await
}

/// The peer and token checks behind the loopback input route, split out so a
/// test can prove the accepted case as well as the refusals.
async fn input_response(
    native: &NativePlayback,
    peer: SocketAddr,
    session_id: &str,
    token: &str,
    request: Request,
) -> Response {
    if !peer.ip().is_loopback() {
        return forbidden();
    }
    if !is_session_id(session_id) || !is_input_token(token) {
        return forbidden();
    }
    let Some(target) = native.input_target(session_id, token) else {
        return forbidden();
    };
    match target {
        Source::Fixture => forbidden(),
        Source::File(path) => file_input(path, request).await,
        Source::Upstream { url, headers } => {
            upstream_input(&native.inner.client, &url, &headers, request).await
        }
    }
}

async fn file_input(path: PathBuf, request: Request) -> Response {
    if request.method() != Method::GET && request.method() != Method::HEAD {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let metadata = match tokio::fs::metadata(&path).await {
        Ok(value) if value.is_file() => value,
        _ => return not_found(),
    };
    let total = metadata.len();
    if total == 0 {
        return not_found();
    }
    let range = match parse_range(request.headers(), total) {
        Ok(value) => value,
        Err(status) => return range_error(status, total),
    };
    let (start, end) = range.unwrap_or((0, total.saturating_sub(1)));
    let length = end.saturating_sub(start) + 1;
    let body = if request.method() == Method::HEAD {
        Body::empty()
    } else {
        match range_body(&path, start, length).await {
            Ok(body) => body,
            Err(_) => return not_found(),
        }
    };
    let mut response = Response::new(body);
    *response.status_mut() = if range.is_some() {
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("video/x-matroska"),
    );
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Ok(value) = HeaderValue::from_str(&length.to_string()) {
        headers.insert(header::CONTENT_LENGTH, value);
    }
    if range.is_some() {
        if let Ok(value) = HeaderValue::from_str(&format!("bytes {start}-{end}/{total}")) {
            headers.insert(header::CONTENT_RANGE, value);
        }
    }
    response
}

/// A 416 carries the unsatisfied range shape so a player knows the real size.
fn range_error(status: StatusCode, total: u64) -> Response {
    let mut response = status.into_response();
    if status == StatusCode::RANGE_NOT_SATISFIABLE {
        if let Ok(value) = HeaderValue::from_str(&format!("bytes */{total}")) {
            response.headers_mut().insert(header::CONTENT_RANGE, value);
        }
    }
    response
}

async fn upstream_input(
    client: &reqwest::Client,
    url: &str,
    forwarded: &[(String, String)],
    request: Request,
) -> Response {
    if request.method() != Method::GET && request.method() != Method::HEAD {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    if validate_upstream_url(url).is_err() {
        return forbidden();
    }
    let method = if request.method() == Method::HEAD {
        reqwest::Method::HEAD
    } else {
        reqwest::Method::GET
    };
    let mut upstream = client.request(method, url);
    // Stored headers come from the plan and can carry credentials. They are
    // sent only to the origin the plan named: the client's redirect policy
    // stops any redirect that leaves that origin, so no stored header is ever
    // replayed to a different host.
    for (name, value) in forwarded {
        upstream = upstream.header(name, value);
    }
    if let Some(value) = request.headers().get(header::RANGE) {
        upstream = upstream.header(header::RANGE, value);
    }
    let response = match upstream.send().await {
        Ok(response) => response,
        Err(_) => return StatusCode::BAD_GATEWAY.into_response(),
    };
    let status = response.status();
    if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
        let mut rejected = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
        if let Some(value) = response.headers().get(header::CONTENT_RANGE) {
            if let Ok(value) = HeaderValue::from_bytes(value.as_bytes()) {
                rejected.headers_mut().insert(header::CONTENT_RANGE, value);
            }
        }
        return rejected;
    }
    if !status.is_success() && status != reqwest::StatusCode::PARTIAL_CONTENT {
        return StatusCode::BAD_GATEWAY.into_response();
    }
    if validate_upstream_url(response.url().as_str()).is_err() {
        return forbidden();
    }
    let mut builder = Response::builder()
        .status(StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY));
    for name in [
        header::CONTENT_TYPE,
        header::CONTENT_LENGTH,
        header::CONTENT_RANGE,
        header::ACCEPT_RANGES,
    ] {
        if let Some(value) = response.headers().get(&name) {
            if let Ok(value) = HeaderValue::from_bytes(value.as_bytes()) {
                builder = builder.header(name, value);
            }
        }
    }
    let body = if request.method() == Method::HEAD {
        Body::empty()
    } else {
        Body::from_stream(response.bytes_stream())
    };
    builder
        .header(header::CACHE_CONTROL, "no-store")
        .body(body)
        .unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response())
}

async fn range_body(path: &Path, start: u64, length: u64) -> std::io::Result<Body> {
    let mut file = tokio::fs::File::open(path).await?;
    file.seek(std::io::SeekFrom::Start(start)).await?;
    let stream = futures_util::stream::unfold((file, length), |(mut file, remaining)| async move {
        if remaining == 0 {
            return None;
        }
        let want = remaining.min(INPUT_CHUNK_BYTES) as usize;
        let mut buffer = vec![0u8; want];
        match file.read(&mut buffer).await {
            Ok(0) => None,
            Ok(read) => {
                buffer.truncate(read);
                Some((
                    Ok::<Bytes, std::io::Error>(Bytes::from(buffer)),
                    (file, remaining - read as u64),
                ))
            }
            Err(error) => Some((Err::<Bytes, std::io::Error>(error), (file, 0))),
        }
    });
    Ok(Body::from_stream(stream))
}

fn parse_range(
    headers: &axum::http::HeaderMap,
    total: u64,
) -> Result<Option<(u64, u64)>, StatusCode> {
    let Some(value) = headers.get(header::RANGE) else {
        return Ok(None);
    };
    let value = value
        .to_str()
        .map_err(|_| StatusCode::RANGE_NOT_SATISFIABLE)?;
    let Some(raw) = value.strip_prefix("bytes=") else {
        return Err(StatusCode::RANGE_NOT_SATISFIABLE);
    };
    if raw.contains(',') {
        return Err(StatusCode::RANGE_NOT_SATISFIABLE);
    }
    let (start_raw, end_raw) = raw
        .split_once('-')
        .ok_or(StatusCode::RANGE_NOT_SATISFIABLE)?;
    if start_raw.is_empty() {
        let suffix: u64 = end_raw
            .parse()
            .map_err(|_| StatusCode::RANGE_NOT_SATISFIABLE)?;
        if suffix == 0 {
            return Err(StatusCode::RANGE_NOT_SATISFIABLE);
        }
        let start = total.saturating_sub(suffix);
        return Ok(Some((start, total - 1)));
    }
    let start: u64 = start_raw
        .parse()
        .map_err(|_| StatusCode::RANGE_NOT_SATISFIABLE)?;
    if start >= total {
        return Err(StatusCode::RANGE_NOT_SATISFIABLE);
    }
    let end = if end_raw.is_empty() {
        total - 1
    } else {
        end_raw
            .parse::<u64>()
            .map_err(|_| StatusCode::RANGE_NOT_SATISFIABLE)?
            .min(total - 1)
    };
    if end < start {
        return Err(StatusCode::RANGE_NOT_SATISFIABLE);
    }
    Ok(Some((start, end)))
}

fn playlist_response(bytes: Vec<u8>) -> Response {
    let mut response = Response::new(Body::from(bytes));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/vnd.apple.mpegurl"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn not_found() -> Response {
    (StatusCode::NOT_FOUND, "Not found").into_response()
}

fn forbidden() -> Response {
    (StatusCode::FORBIDDEN, "Forbidden").into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorCode;

    fn test_playback(root: PathBuf) -> NativePlayback {
        NativePlayback::with_settings(Settings {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], 8787)),
            data_dir: root,
            mpv_bin: "marquee-definitely-missing-mpv".to_string(),
            ffmpeg_bin: "marquee-definitely-missing-ffmpeg".to_string(),
            configured: false,
        })
    }

    fn temp_root(name: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("marquee-native-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        root
    }

    #[test]
    fn loopback_input_urls_are_the_only_native_addresses() {
        assert!(validate_loopback_url(
            "http://127.0.0.1:8787/native-input/0123456789abcdef0123456789abcdef/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef/media"
        )
        .is_ok());
        for rejected in [
            "https://127.0.0.1:8787/native-input/0123456789abcdef0123456789abcdef/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef/media",
            "http://localhost:8787/native-input/0123456789abcdef0123456789abcdef/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef/media",
            "http://192.168.1.20:8787/native-input/0123456789abcdef0123456789abcdef/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef/media",
            "http://user:pass@127.0.0.1:8787/native-input/0123456789abcdef0123456789abcdef/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef/media",
            "http://127.0.0.1/native-input/0123456789abcdef0123456789abcdef/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef/media",
            "http://127.0.0.1:8787/media",
            "http://127.0.0.1:8787/native-input/0123456789abcdef0123456789abcdef/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef/media?x=1",
            "http://127.0.0.1:8787/native-input/0123456789abcdef0123456789abcdef/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef/media#frag",
            "file:///etc/passwd",
            "http://127.0.0.1:8787/native-input/../0123456789abcdef0123456789abcdef/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef/media",
        ] {
            assert!(
                validate_loopback_url(rejected).is_err(),
                "{rejected} must be refused"
            );
        }
    }

    #[test]
    fn upstream_native_urls_are_http_or_https_without_userinfo() {
        for accepted in [
            "https://media.example.org/film.mkv",
            "http://192.168.1.20:8096/videos/1/stream?api_key=server-side",
        ] {
            assert!(validate_upstream_url(accepted).is_ok(), "{accepted}");
        }
        for rejected in [
            "file:///etc/passwd",
            "data:video/mp4;base64,AAAA",
            "javascript:alert(1)",
            "https://user:pass@media.example.org/film.mkv",
            "https://media.example.org/film.mkv#fragment",
            "https://media.example.org/fi\nlm.mkv",
        ] {
            assert!(
                validate_upstream_url(rejected).is_err(),
                "{rejected} must be refused"
            );
        }
    }

    #[test]
    fn session_ids_tokens_and_playlist_names_are_closed_vocabularies() {
        assert!(is_session_id("0123456789abcdef0123456789abcdef"));
        assert!(!is_session_id("0123456789ABCDEF0123456789ABCDEF"));
        assert!(!is_session_id("0123456789abcdef"));
        assert!(is_input_token(
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        ));
        assert!(!is_input_token("0123456789abcdef"));
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));

        for name in ["master0.ts", "master10.ts", "init-1.m4s"] {
            assert!(is_playlist_asset(name), "{name}");
        }
        for name in [
            "../master0.ts",
            "..\\master0.ts",
            "master0.ts/../x",
            ".master0.ts",
            "master0.m3u8",
            "master0.ts?x=1",
        ] {
            assert!(!is_playlist_asset(name), "{name}");
        }
    }

    #[test]
    fn mpv_config_is_rust_owned_and_keeps_the_surface_closed() {
        let config = mpv_config();
        assert!(config.contains("[encoding]"));
        assert!(config.contains("of=hls"));
        assert!(config.contains("ovc=libx264"));
        assert!(config.contains("oac=aac"));
        assert!(config.contains(&format!("hls_list_size={HLS_WINDOW_SEGMENTS}")));
        assert!(config.contains("hls_flags=delete_segments"));
        assert!(!config.lines().any(|line| line.starts_with("o=")));
        for option in [
            "config=yes",
            "input-default-bindings=no",
            "input-vo-keyboard=no",
            "osc=no",
            "ytdl=no",
            "load-scripts=no",
            "autoload-files=no",
            "sub-auto=no",
            "audio-file-auto=no",
            "save-position-on-quit=no",
            "resume-playback=no",
            "hwdec=no",
        ] {
            assert!(config.contains(option), "{option} must stay set");
        }
    }

    #[test]
    fn a_web_plan_is_left_alone() {
        let root = temp_root("web-plan");
        let playback = test_playback(root.clone());
        let mut plan = crate::player::plan_for_title(crate::player::NIGHT_OF_THE_LIVING_DEAD_ID)
            .expect("film plan");
        let before = plan.clone();
        playback.prepare_plan("alice", &mut plan).expect("web plan");
        assert_eq!(plan, before);
        assert!(lock(&playback.inner.sessions).is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_native_plan_without_an_engine_fails_closed() {
        let root = temp_root("missing-engine");
        let playback = test_playback(root.clone());
        let mut plan =
            crate::player::plan_for_title(crate::player::NATIVE_SAMPLE_ID).expect("sample plan");
        let error = playback
            .prepare_plan("alice", &mut plan)
            .expect_err("no engine");
        assert_eq!(error.code, ErrorCode::NativeUnavailable);
        assert_eq!(plan.kind, PlaybackKind::Mkv);
        assert_eq!(plan.variants[0].decoder, PlaybackDecoder::Native);
        assert!(lock(&playback.inner.sessions).is_empty());
        if let Ok(entries) = std::fs::read_dir(&root) {
            assert_eq!(entries.count(), 0, "failed sessions leave no folder");
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn per_user_and_global_limits_are_enforced() {
        let root = temp_root("limits");
        let playback = test_playback(root.clone());
        for index in 0..MAX_STREAMS_PER_USER {
            let mut sessions = lock(&playback.inner.sessions);
            sessions.insert(
                format!("{index:032x}"),
                Session {
                    input_token: "0".repeat(64),
                    owner: "alice".to_string(),
                    created: Instant::now(),
                    last_access: Instant::now(),
                    dir: root.join(format!("{index:032x}")),
                    playlist: root.join("unused.m3u8"),
                    input_url: String::new(),
                    start_sec: 0.0,
                    source: Source::Fixture,
                    child: None,
                    engine: Engine::Mpv,
                    fallback_tried: false,
                    failed: false,
                },
            );
        }
        let error = playback.check_limits("alice").expect_err("per user cap");
        assert_eq!(error.code, ErrorCode::NativeCommandRejected);
        assert!(playback.check_limits("bob").is_ok());

        {
            let mut sessions = lock(&playback.inner.sessions);
            for index in MAX_STREAMS_PER_USER..MAX_STREAMS {
                sessions.insert(
                    format!("{index:032x}"),
                    Session {
                        input_token: "0".repeat(64),
                        owner: "bob".to_string(),
                        created: Instant::now(),
                        last_access: Instant::now(),
                        dir: root.join(format!("{index:032x}")),
                        playlist: root.join("unused.m3u8"),
                        input_url: String::new(),
                        start_sec: 0.0,
                        source: Source::Fixture,
                        child: None,
                        engine: Engine::Mpv,
                        fallback_tried: false,
                        failed: false,
                    },
                );
            }
        }
        let error = playback.check_limits("carol").expect_err("global cap");
        assert_eq!(error.code, ErrorCode::NativeCommandRejected);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn stop_is_owner_only() {
        let root = temp_root("stop-owner");
        let playback = test_playback(root.clone());
        {
            let mut sessions = lock(&playback.inner.sessions);
            sessions.insert(
                "0123456789abcdef0123456789abcdef".to_string(),
                Session {
                    input_token: "0".repeat(64),
                    owner: "alice".to_string(),
                    created: Instant::now(),
                    last_access: Instant::now(),
                    dir: root.join("0123456789abcdef0123456789abcdef"),
                    playlist: root.join("unused.m3u8"),
                    input_url: String::new(),
                    start_sec: 0.0,
                    source: Source::Fixture,
                    child: None,
                    engine: Engine::Mpv,
                    fallback_tried: false,
                    failed: false,
                },
            );
        }
        assert_eq!(
            playback
                .stop_owned("bob", "0123456789abcdef0123456789abcdef")
                .expect_err("other user")
                .code,
            ErrorCode::NativeSessionUnknown
        );
        assert!(playback.owned("0123456789abcdef0123456789abcdef", "alice"));
        playback
            .stop_owned("alice", "0123456789abcdef0123456789abcdef")
            .expect("owner stop");
        assert!(!playback.owned("0123456789abcdef0123456789abcdef", "alice"));
        let _ = std::fs::remove_dir_all(root);
    }

    use crate::jellyfin::mock::{MockJellyfin, Reply};
    use std::io::{Read, Write};
    use url::Url;

    const TEST_SESSION: &str = "0123456789abcdef0123456789abcdef";
    const TEST_INPUT_TOKEN: &str =
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn test_session(dir: PathBuf, source: Source) -> Session {
        Session {
            input_token: TEST_INPUT_TOKEN.to_string(),
            owner: "alice".to_string(),
            created: Instant::now(),
            last_access: Instant::now(),
            playlist: dir.join("master.m3u8"),
            input_url: format!(
                "http://127.0.0.1:8787/native-input/{TEST_SESSION}/{TEST_INPUT_TOKEN}/media"
            ),
            start_sec: 0.0,
            dir,
            source,
            child: None,
            engine: Engine::Mpv,
            fallback_tried: false,
            failed: false,
        }
    }

    fn insert_file_session(playback: &NativePlayback, source: PathBuf) -> PathBuf {
        let dir = lock(&playback.inner.settings).data_dir.join(TEST_SESSION);
        std::fs::create_dir_all(&dir).expect("session dir");
        lock(&playback.inner.sessions).insert(
            TEST_SESSION.to_string(),
            test_session(dir.clone(), Source::File(source)),
        );
        dir
    }

    fn input_request(range: Option<&str>) -> Request {
        let mut builder = Request::builder().uri(format!(
            "/native-input/{TEST_SESSION}/{TEST_INPUT_TOKEN}/media"
        ));
        if let Some(range) = range {
            builder = builder.header(header::RANGE, range);
        }
        builder.body(Body::empty()).expect("input request")
    }

    fn range_headers(value: &str) -> axum::http::HeaderMap {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(header::RANGE, HeaderValue::from_str(value).expect("range"));
        headers
    }

    #[test]
    fn parse_range_covers_suffix_open_ended_overflow_and_malformed_ranges() {
        let empty = axum::http::HeaderMap::new();
        assert_eq!(parse_range(&empty, 10).expect("no range"), None);
        assert_eq!(
            parse_range(&range_headers("bytes=0-4"), 10).expect("bounded"),
            Some((0, 4))
        );
        assert_eq!(
            parse_range(&range_headers("bytes=5-"), 10).expect("open ended"),
            Some((5, 9))
        );
        assert_eq!(
            parse_range(&range_headers("bytes=-4"), 10).expect("suffix"),
            Some((6, 9))
        );
        assert_eq!(
            parse_range(&range_headers("bytes=-20"), 10).expect("suffix over total"),
            Some((0, 9))
        );
        assert_eq!(
            parse_range(&range_headers("bytes=0-999"), 10).expect("end clamped"),
            Some((0, 9))
        );
        for bad in [
            "bytes=-0",
            "bytes=0-1,3-4",
            "bytes=5-3",
            "bytes=10-",
            "bytes=18446744073709551616-",
            "bytes=0-18446744073709551616",
            "items=0-1",
            "bytes=5",
        ] {
            assert_eq!(
                parse_range(&range_headers(bad), 10).expect_err(bad),
                StatusCode::RANGE_NOT_SATISFIABLE,
                "{bad}"
            );
        }
    }

    #[tokio::test]
    async fn loopback_input_serves_a_file_range_and_reports_416_shape() {
        let root = temp_root("loopback-input");
        let playback = test_playback(root.clone());
        std::fs::create_dir_all(&root).expect("root");
        let media = root.join("media.bin");
        std::fs::write(&media, b"0123456789").expect("media");
        let _dir = insert_file_session(&playback, media);
        let peer = SocketAddr::from(([127, 0, 0, 1], 5555));

        let response = input_response(
            &playback,
            peer,
            TEST_SESSION,
            TEST_INPUT_TOKEN,
            input_request(Some("bytes=2-5")),
        )
        .await;
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_RANGE)
                .and_then(|value| value.to_str().ok()),
            Some("bytes 2-5/10")
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("range body");
        assert_eq!(body.as_ref(), b"2345");

        let response = input_response(
            &playback,
            peer,
            TEST_SESSION,
            TEST_INPUT_TOKEN,
            input_request(Some("bytes=50-")),
        )
        .await;
        assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_RANGE)
                .and_then(|value| value.to_str().ok()),
            Some("bytes */10")
        );

        // Only a loopback peer with the exact session token reaches the file.
        let remote = SocketAddr::from(([192, 168, 1, 20], 5555));
        let response = input_response(
            &playback,
            remote,
            TEST_SESSION,
            TEST_INPUT_TOKEN,
            input_request(None),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let response = input_response(
            &playback,
            peer,
            TEST_SESSION,
            &"0".repeat(64),
            input_request(None),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let response = input_response(
            &playback,
            peer,
            "../escape",
            TEST_INPUT_TOKEN,
            input_request(None),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn segments_cannot_leave_the_session_folder() {
        let root = temp_root("segment-traversal");
        let playback = test_playback(root.clone());
        std::fs::create_dir_all(&root).expect("root");
        let dir = insert_file_session(&playback, root.join("media.bin"));
        std::fs::write(dir.join("master0.ts"), b"segment").expect("segment");
        std::fs::write(root.join("outside.ts"), b"secret").expect("outside");

        assert!(playback
            .segment(TEST_SESSION, "alice", "master0.ts")
            .is_some());
        assert!(playback
            .segment(TEST_SESSION, "bob", "master0.ts")
            .is_none());
        for name in [
            "../outside.ts",
            "..\\outside.ts",
            "master0.ts/../outside.ts",
            "%2e%2e/outside.ts",
        ] {
            assert!(
                playback.segment(TEST_SESSION, "alice", name).is_none(),
                "{name}"
            );
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn configure_refuses_a_bind_that_is_neither_loopback_nor_unspecified() {
        let root = temp_root("configure-bind");
        let playback = test_playback(root.clone());
        let error = playback
            .configure(
                SocketAddr::from(([192, 168, 1, 20], 8787)),
                root.join("native"),
            )
            .expect_err("non-loopback bind");
        assert_eq!(error.code, ErrorCode::NativeLoadFailed);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn configure_is_accepted_once_for_loopback_and_unspecified_binds() {
        for addr in [
            SocketAddr::from(([127, 0, 0, 1], 8787)),
            SocketAddr::from(([0, 0, 0, 0], 8787)),
        ] {
            let root = temp_root("configure-once");
            let playback = test_playback(root.clone());
            playback
                .configure(addr, root.join("native"))
                .expect("first configure");
            let error = playback
                .configure(addr, root.join("native"))
                .expect_err("second configure");
            assert_eq!(error.code, ErrorCode::Internal);
            let _ = std::fs::remove_dir_all(root);
        }
    }

    #[test]
    fn sweep_fails_and_removes_a_session_folder_over_the_disk_cap() {
        let root = temp_root("disk-cap");
        let playback = test_playback(root.clone());
        std::fs::create_dir_all(&root).expect("root");
        let dir = insert_file_session(&playback, root.join("media.bin"));
        std::fs::write(dir.join("master.m3u8"), "#EXTM3U\n#EXTINF:2,\n00000.ts\n")
            .expect("playlist");
        let segment = std::fs::File::create(dir.join("00000.ts")).expect("segment");
        segment
            .set_len(SESSION_MAX_BYTES + 1)
            .expect("sparse segment length");
        drop(segment);
        {
            let mut sessions = lock(&playback.inner.sessions);
            let session = sessions.get_mut(TEST_SESSION).expect("session");
            session.last_access = Instant::now() - Duration::from_secs(61);
        }
        playback.sweep();
        assert!(!lock(&playback.inner.sessions).contains_key(TEST_SESSION));
        assert!(!dir.exists(), "the over-cap folder is removed");
        let _ = std::fs::remove_dir_all(root);
    }

    fn exited_child() -> Child {
        let mut command = if cfg!(windows) {
            let mut command = Command::new("cmd");
            command.args(["/C", "exit", "0"]);
            command
        } else {
            let mut command = Command::new("sh");
            command.args(["-c", "exit 0"]);
            command
        };
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = command.spawn().expect("short lived child");
        child.wait().expect("child exit");
        child
    }

    #[tokio::test]
    async fn a_dead_encoder_without_endlist_is_failed_not_served_stale() {
        let root = temp_root("encoder-death");
        let playback = test_playback(root.clone());
        std::fs::create_dir_all(&root).expect("root");
        let dir = insert_file_session(&playback, root.join("media.bin"));
        std::fs::write(dir.join("master.m3u8"), "#EXTM3U\n#EXTINF:2,\n00000.ts\n")
            .expect("playlist");
        {
            let mut sessions = lock(&playback.inner.sessions);
            let session = sessions.get_mut(TEST_SESSION).expect("session");
            session.child = Some(exited_child());
            session.engine = Engine::Ffmpeg;
            session.fallback_tried = true;
        }
        assert!(matches!(
            playback.wait_playlist(TEST_SESSION, "alice").await,
            PlaylistOutcome::Failed
        ));
        {
            let mut sessions = lock(&playback.inner.sessions);
            let session = sessions.get_mut(TEST_SESSION).expect("session");
            assert!(session.failed);
            session.last_access = Instant::now() - Duration::from_secs(61);
        }
        playback.sweep();
        assert!(!lock(&playback.inner.sessions).contains_key(TEST_SESSION));
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn a_dead_mpv_encoder_gets_one_ffmpeg_retry_then_fails() {
        let root = temp_root("encoder-retry");
        let playback = test_playback(root.clone());
        std::fs::create_dir_all(&root).expect("root");
        let dir = insert_file_session(&playback, root.join("media.bin"));
        std::fs::write(dir.join("master.m3u8"), "#EXTM3U\n#EXTINF:2,\n00000.ts\n")
            .expect("playlist");
        {
            let mut sessions = lock(&playback.inner.sessions);
            let session = sessions.get_mut(TEST_SESSION).expect("session");
            session.child = Some(exited_child());
        }
        assert!(matches!(
            playback.wait_playlist(TEST_SESSION, "alice").await,
            PlaylistOutcome::Failed
        ));
        let sessions = lock(&playback.inner.sessions);
        let session = sessions.get(TEST_SESSION).expect("session");
        assert!(session.fallback_tried, "FFmpeg was retried once");
        assert!(session.failed, "the missing FFmpeg failed the session");
        drop(sessions);
        let _ = std::fs::remove_dir_all(root);
    }

    fn start_slow_server(delay: Duration, body: Vec<u8>) -> (Url, std::thread::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind slow server");
        let address = listener.local_addr().expect("slow address");
        let handle = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut request = [0u8; 2048];
                let read = stream.read(&mut request).unwrap_or(0);
                let head = String::from_utf8_lossy(&request[..read]).to_string();
                let range = head.lines().find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    if !name.eq_ignore_ascii_case("range") {
                        return None;
                    }
                    let value = value.trim().strip_prefix("bytes=")?;
                    let (start, end) = value.split_once('-')?;
                    let start: usize = start.parse().ok()?;
                    let end: usize = if end.is_empty() {
                        body.len().saturating_sub(1)
                    } else {
                        end.parse().ok()?
                    };
                    Some((start, end.min(body.len().saturating_sub(1))))
                });
                let (status, slice, extra) = match range {
                    Some((start, end)) if start < body.len() && end >= start => (
                        206,
                        body[start..=end].to_vec(),
                        format!("Content-Range: bytes {start}-{end}/{}\r\n", body.len()),
                    ),
                    _ => (200, body.clone(), String::new()),
                };
                let head = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: video/x-matroska\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n",
                    slice.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.flush();
                std::thread::sleep(delay);
                let _ = stream.write_all(&slice);
                let _ = stream.flush();
            }
        });
        (
            Url::parse(&format!("http://{address}/film.mkv")).expect("slow url"),
            handle,
        )
    }

    #[tokio::test]
    async fn a_slow_body_streams_through_the_shared_client() {
        let root = temp_root("slow-body-fast");
        let playback = test_playback(root.clone());
        let body = NATIVE_FIXTURE.to_vec();
        let (url, handle) = start_slow_server(Duration::from_millis(500), body.clone());
        let request = Request::builder()
            .uri(url.path())
            .header(header::RANGE, "bytes=4-7")
            .body(Body::empty())
            .expect("request");
        let response = upstream_input(&playback.inner.client, url.as_str(), &[], request).await;
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        let expected = format!("bytes 4-7/{}", body.len());
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_RANGE)
                .and_then(|value| value.to_str().ok()),
            Some(expected.as_str())
        );
        let received = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("slow body");
        assert_eq!(received.as_ref(), &body[4..8]);
        handle.join().expect("slow server");
        let _ = std::fs::remove_dir_all(root);
    }

    /// The old client had a 30 second whole-request timeout. A body that
    /// arrives after that must still complete; run with `cargo test -- --ignored`.
    #[tokio::test]
    #[ignore = "slow: takes 31 seconds to prove there is no whole-request timeout"]
    async fn a_body_slower_than_thirty_seconds_is_not_aborted() {
        let root = temp_root("slow-body");
        let playback = test_playback(root.clone());
        let body = NATIVE_FIXTURE.to_vec();
        let (url, handle) = start_slow_server(Duration::from_secs(31), body.clone());
        let request = Request::builder()
            .uri(url.path())
            .body(Body::empty())
            .expect("request");
        let response = upstream_input(&playback.inner.client, url.as_str(), &[], request).await;
        assert_eq!(response.status(), StatusCode::OK);
        let received = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("slow body");
        assert_eq!(received.len(), body.len());
        handle.join().expect("slow server");
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn redirects_never_replay_stored_headers_to_another_host() {
        let root = temp_root("redirect-host");
        let playback = test_playback(root.clone());
        let destination =
            MockJellyfin::start(|_| Reply::bytes(200, "video/mp4", b"stolen".to_vec()));
        let location = format!("{}stolen", destination.base_url());
        let source = MockJellyfin::start(move |_| {
            Reply::bytes_with_headers(
                302,
                "text/plain",
                Vec::new(),
                vec![("Location".to_string(), location.clone())],
            )
        });
        let request = Request::builder()
            .uri("/film.mkv")
            .body(Body::empty())
            .expect("request");
        let response = upstream_input(
            &playback.inner.client,
            source.base_url().as_str(),
            &[
                (
                    "Authorization".to_string(),
                    "Bearer stored-secret".to_string(),
                ),
                ("X-Custom-Token".to_string(), "stored-token".to_string()),
            ],
            request,
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert!(
            destination.requests().is_empty(),
            "a stored header must never reach another host"
        );
        let requests = source.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].headers.get("authorization").map(String::as_str),
            Some("Bearer stored-secret")
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn same_host_redirects_keep_the_stored_headers() {
        let root = temp_root("redirect-same-host");
        let playback = test_playback(root.clone());
        let server = MockJellyfin::start(|request| {
            if request.path == "/start" {
                Reply::bytes_with_headers(
                    302,
                    "text/plain",
                    Vec::new(),
                    vec![("Location".to_string(), "/final".to_string())],
                )
            } else if request.path == "/final" {
                Reply::bytes(200, "video/mp4", b"final".to_vec())
            } else {
                Reply::status(404)
            }
        });
        let request = Request::builder()
            .uri("/start")
            .body(Body::empty())
            .expect("request");
        let response = upstream_input(
            &playback.inner.client,
            &format!("{}start", server.base_url()),
            &[("X-Stored".to_string(), "kept".to_string())],
            request,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let requests = server.requests();
        assert_eq!(requests.len(), 2);
        for request in requests {
            assert_eq!(
                request.headers.get("x-stored").map(String::as_str),
                Some("kept")
            );
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn prepare_plan_rewrites_a_synthetic_native_variant_and_its_input_serves_the_harness_mkv()
    {
        let root = temp_root("synthetic-plan");
        let fake_engine = if cfg!(windows) { "cmd.exe" } else { "true" };
        let playback = NativePlayback::with_settings(Settings {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], 8787)),
            data_dir: root.join("native"),
            mpv_bin: fake_engine.to_string(),
            ffmpeg_bin: fake_engine.to_string(),
            configured: false,
        });
        let fixture = NATIVE_FIXTURE.to_vec();
        let upstream = MockJellyfin::start(move |request| {
            if request.headers.get("range").map(String::as_str) == Some("bytes=4-7") {
                Reply::bytes_with_headers(
                    206,
                    "video/x-matroska",
                    fixture[4..8].to_vec(),
                    vec![
                        (
                            "Content-Range".to_string(),
                            format!("bytes 4-7/{}", fixture.len()),
                        ),
                        ("Accept-Ranges".to_string(), "bytes".to_string()),
                    ],
                )
            } else {
                Reply::bytes(200, "video/x-matroska", fixture.clone())
            }
        });
        let mut plan =
            crate::player::plan_for_title(crate::player::NATIVE_SAMPLE_ID).expect("sample plan");
        plan.variants[0].url = format!("{}film.mkv", upstream.base_url());
        playback
            .prepare_plan("alice", &mut plan)
            .expect("synthetic native plan");
        assert_eq!(plan.kind, PlaybackKind::Hls);
        assert_eq!(plan.variants[0].decoder, PlaybackDecoder::Web);
        assert!(plan.variants[0].url.starts_with("/native/"));
        assert!(plan.headers.is_empty());
        let (id, token) = {
            let sessions = lock(&playback.inner.sessions);
            let (id, session) = sessions.iter().next().expect("session");
            assert!(session
                .input_url
                .starts_with("http://127.0.0.1:8787/native-input/"));
            assert!(validate_loopback_url(&session.input_url).is_ok());
            assert!(matches!(session.source, Source::Upstream { .. }));
            (id.clone(), session.input_token.clone())
        };
        let peer = SocketAddr::from(([127, 0, 0, 1], 5555));
        let request = Request::builder()
            .uri("/native-input/media")
            .header(header::RANGE, "bytes=4-7")
            .body(Body::empty())
            .expect("input request");
        let response = input_response(&playback, peer, &id, &token, request).await;
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("input body");
        assert_eq!(body.as_ref(), &NATIVE_FIXTURE[4..8]);
        playback.stop_owned("alice", &id).expect("stop");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn ffmpeg_seeks_before_the_input_and_keeps_the_playlist_window() {
        let root = temp_root("ffmpeg-args");
        let playback = test_playback(root.clone());
        let settings = lock(&playback.inner.settings).clone();
        let mut session = test_session(root.clone(), Source::Fixture);
        session.start_sec = 12.5;
        let command = ffmpeg_command(&settings, &session, session.start_sec);
        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let seek = args.iter().position(|arg| arg == "-ss").expect("-ss");
        assert_eq!(args[seek + 1], "12.500");
        let input = args.iter().position(|arg| arg == "-i").expect("-i");
        assert!(seek < input, "-ss must precede -i for input seeking");
        let window = args
            .iter()
            .position(|arg| arg == "-hls_list_size")
            .expect("-hls_list_size");
        assert_eq!(args[window + 1], HLS_WINDOW_SEGMENTS.to_string());
        assert!(args.iter().any(|arg| arg == "delete_segments"));

        let no_seek = ffmpeg_command(&settings, &session, 0.0);
        assert!(!no_seek.get_args().any(|arg| arg.to_string_lossy() == "-ss"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn mixed_native_and_web_plans_are_refused() {
        let root = temp_root("mixed-plan");
        let playback = test_playback(root.clone());
        let mut plan =
            crate::player::plan_for_title(crate::player::NATIVE_SAMPLE_ID).expect("sample plan");
        let mut web = plan.variants[0].clone();
        web.url = "https://media.example.org/film.mp4".to_string();
        web.decoder = PlaybackDecoder::Web;
        plan.variants.push(web);
        let error = playback
            .prepare_plan("alice", &mut plan)
            .expect_err("mixed plan");
        assert_eq!(error.code, ErrorCode::PlaybackRejected);
        assert!(lock(&playback.inner.sessions).is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn upstream_416_keeps_the_content_range_shape() {
        let root = temp_root("upstream-416");
        let playback = test_playback(root.clone());
        let server = MockJellyfin::start(|_| {
            Reply::bytes_with_headers(
                416,
                "video/mp4",
                Vec::new(),
                vec![("Content-Range".to_string(), "bytes */16".to_string())],
            )
        });
        let request = Request::builder()
            .uri("/film.mp4")
            .header(header::RANGE, "bytes=99-")
            .body(Body::empty())
            .expect("request");
        let response = upstream_input(
            &playback.inner.client,
            server.base_url().as_str(),
            &[],
            request,
        )
        .await;
        assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_RANGE)
                .and_then(|value| value.to_str().ok()),
            Some("bytes */16")
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(windows)]
    #[test]
    fn session_folders_are_private_on_windows() {
        let root = temp_root("private-dir");
        std::fs::create_dir_all(&root).expect("root");
        let dir = root.join("session");
        std::fs::create_dir_all(&dir).expect("dir");
        set_private_dir(&dir).expect("private dir");
        let output = Command::new("icacls").arg(&dir).output().expect("icacls");
        let text = String::from_utf8_lossy(&output.stdout).to_string();
        let user = std::env::var("USERNAME").expect("username");
        assert!(text.contains(&user), "{text}");
        for group in ["BUILTIN\\Users", "Everyone", "Authenticated Users"] {
            assert!(!text.contains(group), "{group} kept access: {text}");
        }
        let _ = std::fs::remove_dir_all(root);
    }
}
