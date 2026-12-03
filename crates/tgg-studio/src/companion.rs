//! Two-way MEP-3 (`melee-handoff`) launcher bridge between `tgg-studio` and a
//! running `tgg-melee` process (`MEP3_HANDOFF=tcp://127.0.0.1:<port>#<token>`).
//!
//! Studio binds an ephemeral loopback TCP [`HandoffControllerListener`] with an
//! OS CSPRNG bearer token and passes `MEP3_HANDOFF` to the launched game.
//! `tgg-melee` connects outbound on startup (and reconnects automatically across
//! `tgg_restart_with`), authenticates via mutual MEP-3 `hello`, receives typed
//! MEP-3 commands, replies with structured `ack`s, and sends launcher-only
//! private events (`restarting`, `x.tgg.online_private`). Public live state
//! (`session`, `online`, `match`, `replay`, `match_ended`, `replay_saved`) is
//! observed separately over read-only MEP-2 (`melee-status`) and merged in
//! [`Companion::merge_live`].

use melee_handoff::{
    Capability, ClientInfo, Command as HandoffCommand, HandoffAction, HandoffController,
    HandoffControllerListener, HandoffControllerWriter, HandoffMessage, RoomRole,
};
use serde::Deserialize;
use std::collections::VecDeque;
use std::ffi::OsString;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long Studio holds onto the last live state while `tgg-melee` replaces
/// itself via `tgg_restart_with` and reconnects on the same MEP-3 listener.
const RESTART_GRACE: Duration = Duration::from_secs(12);
/// How long an accepted socket has to finish the MEP-3 `hello` handshake.
const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
/// Poll interval for the non-blocking accept loop so `stop()`/`Drop` exits promptly.
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(20);
/// Read timeout on an authenticated MEP-3 stream so `stop()`/`Drop` exits promptly.
const READ_POLL_TIMEOUT: Duration = Duration::from_millis(250);
/// Write timeout for outbound MEP-3 commands.
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
/// Bound on buffered unread error acks if the UI is paused.
const MAX_QUEUED: usize = 32;

/// Live state reported by the running `tgg-melee` process (merged from MEP-2
/// public status and MEP-3 authenticated session metadata/private online state).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LiveState {
    pub pid: u32,
    pub mod_set_id: String,
    /// Capabilities advertised by the game and its loaded mods in `hello`.
    pub caps: Vec<String>,
    pub activity: Activity,
    /// Active replay file path when `activity == Activity::Replay`, else empty.
    pub replay_path: String,
    pub online: Online,
    /// Live match telemetry while in a match, training, or replay, else `None`.
    pub match_state: Option<LiveMatch>,
    /// When `online.state` last entered `Searching`, used to tick the timer
    /// locally from `online.search_ms` without per-second network traffic.
    pub updated_at: Option<Instant>,
}

impl LiveState {
    /// Whether the connected game advertised capability `cap` in `hello`.
    ///
    /// Also maps standard MEP-3 capability keys (`"load_replay"` -> `"replay"`,
    /// `"join_room"` / `"set_online"` -> `"online"`).
    pub fn has_cap(&self, cap: &str) -> bool {
        if self.caps.iter().any(|c| c == cap) {
            return true;
        }
        match cap {
            "replay" => self.caps.iter().any(|c| c == "load_replay"),
            "online" => self
                .caps
                .iter()
                .any(|c| c == "join_room" || c == "set_online"),
            _ => false,
        }
    }

    /// Elapsed search seconds while `online.state == OnlineState::Searching`.
    pub fn search_secs(&self) -> u64 {
        let base_ms = self.online.search_ms;
        let extra_ms = self
            .updated_at
            .map(|at| at.elapsed().as_millis() as u64)
            .unwrap_or(0);
        (base_ms + extra_ms) / 1000
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Activity {
    #[default]
    Menu,
    Match,
    Training,
    Replay,
}

impl Activity {
    pub(crate) fn parse_mep2(s: &str) -> Self {
        match s {
            "match" => Self::Match,
            "training" => Self::Training,
            "replay" => Self::Replay,
            _ => Self::Menu,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OnlineState {
    #[default]
    Idle,
    Connecting,
    SigningIn,
    Choosing,
    Searching,
    Matched,
    RoomWaiting,
    RoomPlaying,
    GettingMods,
    Ended,
}

impl OnlineState {
    pub fn is_queue(self) -> bool {
        matches!(
            self,
            Self::Connecting | Self::SigningIn | Self::Choosing | Self::Searching | Self::Matched
        )
    }

    pub fn is_room(self) -> bool {
        matches!(
            self,
            Self::RoomWaiting | Self::RoomPlaying | Self::GettingMods
        )
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Online {
    pub state: OnlineState,
    pub queue_label: String,
    pub search_ms: u64,
    /// Other players in a matched online session.
    pub players: Vec<String>,
    pub room: RoomInfo,
    pub signin: SigninInfo,
    pub why: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RoomInfo {
    pub code: String,
    pub link: String,
    pub host: String,
    pub players: Vec<String>,
    pub max: u32,
}

impl RoomInfo {
    pub fn count(&self) -> String {
        let players = self.players.len();
        match self.max {
            0 => players.to_string(),
            max => format!("{players} of {max} players"),
        }
    }

    pub fn invite(&self) -> Option<String> {
        match crate::links::parse(&self.link)? {
            crate::links::Link::Join(code) => Some(crate::links::invite(&code)),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct SigninInfo {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub code: String,
}

/// Private room invite and sign-in details delivered over the authenticated
/// MEP-3 channel (`x.tgg.online_private`), intentionally excluded from public
/// MEP-2 status streams.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct PrivateOnline {
    #[serde(default)]
    pub room_code: String,
    #[serde(default)]
    pub room_link: String,
    #[serde(default)]
    pub signin_url: String,
    #[serde(default)]
    pub signin_code: String,
}

/// Authenticated MEP-3 host session metadata held by [`Companion`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Mep3Session {
    pub pid: u32,
    pub caps: Vec<String>,
    pub private_online: PrivateOnline,
    pub updated_at: Option<Instant>,
}

/// Live match snapshot pushed over MEP-2 while in a match, training, or replay.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LiveMatch {
    pub stage: String,
    pub stage_name: String,
    pub stage_id: Option<u16>,
    pub match_kind: String,
    pub timer_secs: Option<u32>,
    pub time_limit: u32,
    pub teams: bool,
    pub paused: bool,
    pub players: Vec<LivePlayer>,
}

impl LiveMatch {
    /// Human-readable stage name (prefers the game's registry name, falls back
    /// to canonical Melee stage metadata via `melee-status` or raw content id).
    pub fn display_stage(&self) -> String {
        if !self.stage_name.is_empty() {
            return self.stage_name.clone();
        }
        if let Some((_, name)) = self.stage_id.and_then(melee_status::stage_info) {
            return name.to_owned();
        }
        if let Some(name) = self.stage_id.and_then(tgg_app::replays::stage_name) {
            return name.to_owned();
        }
        self.stage.clone()
    }
}

impl From<melee_status::MatchState> for LiveMatch {
    fn from(m: melee_status::MatchState) -> Self {
        Self {
            stage: m.stage.slug,
            stage_name: m.stage.name.unwrap_or_default(),
            stage_id: Some(m.stage.id),
            match_kind: m.match_kind,
            timer_secs: m.timer_secs,
            time_limit: m.time_limit_secs.unwrap_or(0),
            teams: m.teams,
            paused: m.paused,
            players: m.players.into_iter().map(LivePlayer::from).collect(),
        }
    }
}

impl From<melee_status::PlayerState> for LivePlayer {
    fn from(p: melee_status::PlayerState) -> Self {
        let kind = match p.kind {
            melee_status::PlayerKind::Human => "human",
            melee_status::PlayerKind::Cpu => "cpu",
            melee_status::PlayerKind::Demo => "demo",
        };
        Self {
            port: p.port,
            kind: kind.to_owned(),
            character: p.character.slug,
            character_id: u8::try_from(p.character.id).ok(),
            costume: p.costume,
            stocks: u8::try_from(p.stocks).unwrap_or(u8::MAX),
            percent: u32::from(p.percent),
            team: p.team,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LivePlayer {
    pub port: u8,
    pub kind: String,
    pub character: String,
    pub character_id: Option<u8>,
    pub costume: u8,
    pub stocks: u8,
    pub percent: u32,
    pub team: u8,
}

impl LivePlayer {
    pub fn display_character(&self) -> String {
        if let Some(name) = self
            .character_id
            .and_then(|id| melee_status::character_name(u16::from(id)))
        {
            return name.to_owned();
        }
        if let Some(ch) = self.character_id.and_then(tgg_app::replays::character) {
            return ch.name().to_owned();
        }
        if let Some((_, slug)) = self.character.split_once('/') {
            return slug.to_owned();
        }
        if !self.character.is_empty() {
            return self.character.clone();
        }
        format!("P{}", self.port)
    }
}

/// One-shot public events streamed from the running game over MEP-2.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    MatchEnded(Option<LiveMatch>),
    ReplaySaved { path: String, frames: u32 },
}

/// Commands Studio can send to the running `tgg-melee` process over MEP-3.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    Focus,
    Quit,
    LeaveMatch,
    StartSearch { mode: String },
    StopSearch,
    HostRoom,
    JoinRoom { code: String },
    LeaveRoom,
    LoadReplay { path: String },
}

impl Command {
    fn to_mep3(&self, id: u32) -> HandoffCommand {
        let (need, action) = match self {
            Self::Focus => (vec![Capability::Focus], HandoffAction::Focus),
            Self::Quit => (vec![Capability::Quit], HandoffAction::Quit),
            Self::LoadReplay { path } => (
                vec![Capability::LoadReplay],
                HandoffAction::LoadReplay {
                    path: path.clone(),
                    start_frame: None,
                    takeover_frame: None,
                    takeover_port: None,
                },
            ),
            Self::HostRoom => (
                vec![Capability::JoinRoom],
                HandoffAction::JoinRoom {
                    room_id: "new".to_owned(),
                    role: RoomRole::Host,
                    endpoint: None,
                },
            ),
            Self::JoinRoom { code } => (
                vec![Capability::JoinRoom],
                HandoffAction::JoinRoom {
                    room_id: code.clone(),
                    role: RoomRole::Player,
                    endpoint: None,
                },
            ),
            Self::StartSearch { mode } => (
                vec![Capability::SetOnline],
                HandoffAction::SetOnline {
                    state: "searching".to_owned(),
                    queue: Some(mode.clone()),
                },
            ),
            Self::StopSearch => (
                vec![Capability::SetOnline],
                HandoffAction::SetOnline {
                    state: "stop_search".to_owned(),
                    queue: None,
                },
            ),
            Self::LeaveRoom => (
                vec![Capability::SetOnline],
                HandoffAction::SetOnline {
                    state: "leave_room".to_owned(),
                    queue: None,
                },
            ),
            Self::LeaveMatch => (
                vec![Capability::SetOnline],
                HandoffAction::SetOnline {
                    state: "leave_match".to_owned(),
                    queue: None,
                },
            ),
        };
        HandoffCommand {
            id: id.to_string(),
            need,
            action,
        }
    }
}

/// Command acknowledgment from the game, queued when `ok == false` so a
/// following `ok: true` ack (e.g. `Focus`) never overwrites an error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ack {
    pub id: String,
    pub ok: bool,
    pub reason: String,
}

/// MEP-3 loopback TCP controller listener owned by `App` for the lifetime of a
/// launched `tgg-melee` session.
pub struct Companion {
    handoff_env: String,
    stopped: Arc<AtomicBool>,
    dirty: Arc<AtomicBool>,
    next_id: AtomicU32,
    writer: Arc<Mutex<Option<HandoffControllerWriter>>>,
    session: Arc<Mutex<Option<Mep3Session>>>,
    restart_hold: Arc<Mutex<Option<LiveState>>>,
    error_acks: Arc<Mutex<VecDeque<Ack>>>,
    restarting_until: Arc<Mutex<Option<Instant>>>,
}

impl Companion {
    /// Start a MEP-3 controller listener on an ephemeral loopback TCP port.
    pub fn start(waker: Option<Arc<dyn Fn() + Send + Sync>>) -> Result<Self, String> {
        Self::start_with_hello_timeout(waker, HELLO_TIMEOUT)
    }

    fn start_with_hello_timeout(
        waker: Option<Arc<dyn Fn() + Send + Sync>>,
        hello_timeout: Duration,
    ) -> Result<Self, String> {
        let listener = HandoffControllerListener::bind_loopback_tcp()
            .map_err(|e| format!("mep3 bind: {e}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("mep3 nonblocking: {e}"))?;
        let handoff_env = listener.handoff_env().to_owned();

        let stopped = Arc::new(AtomicBool::new(false));
        let dirty = Arc::new(AtomicBool::new(false));
        let writer: Arc<Mutex<Option<HandoffControllerWriter>>> = Arc::new(Mutex::new(None));
        let session: Arc<Mutex<Option<Mep3Session>>> = Arc::new(Mutex::new(None));
        let restart_hold: Arc<Mutex<Option<LiveState>>> = Arc::new(Mutex::new(None));
        let error_acks: Arc<Mutex<VecDeque<Ack>>> = Arc::new(Mutex::new(VecDeque::new()));
        let restarting_until: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));

        let t_stopped = stopped.clone();
        let t_dirty = dirty.clone();
        let t_writer = writer.clone();
        let t_session = session.clone();
        let t_hold = restart_hold.clone();
        let t_acks = error_acks.clone();
        let t_restart = restarting_until.clone();

        let controller_info = ClientInfo {
            name: "tgg-studio".to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
        };

        std::thread::Builder::new()
            .name("mep3-handoff".into())
            .spawn(move || {
                while !t_stopped.load(Ordering::Relaxed) {
                    match listener.accept(controller_info.clone(), Some(hello_timeout)) {
                        Ok(controller) => {
                            handle_controller(
                                controller,
                                &t_stopped,
                                &t_dirty,
                                &t_writer,
                                &t_session,
                                &t_hold,
                                &t_acks,
                                &t_restart,
                                waker.as_deref(),
                            );
                        }
                        Err(melee_handoff::Error::Io { source, .. })
                            if source.kind() == std::io::ErrorKind::WouldBlock =>
                        {
                            std::thread::sleep(ACCEPT_POLL_INTERVAL);
                        }
                        Err(_) => {
                            // Stalled/garbage/unauthorized pre-hello connection or transient error.
                        }
                    }
                }
            })
            .map_err(|e| format!("mep3 thread: {e}"))?;

        Ok(Self {
            handoff_env,
            stopped,
            dirty,
            next_id: AtomicU32::new(1),
            writer,
            session,
            restart_hold,
            error_acks,
            restarting_until,
        })
    }

    /// Environment variable (`MEP3_HANDOFF`) to pass to `tgg-melee`.
    pub fn env_var(&self) -> (String, OsString) {
        (
            melee_handoff::HANDOFF_ENV_VAR.to_owned(),
            self.handoff_env.clone().into(),
        )
    }

    /// Whether a `tgg_restart_with` handoff is currently within its grace window.
    pub fn is_restarting(&self) -> bool {
        let Ok(mut guard) = self.restarting_until.lock() else {
            return false;
        };
        if let Some(deadline) = *guard {
            if Instant::now() < deadline {
                return true;
            }
            *guard = None;
            let disconnected = self.writer.lock().ok().is_none_or(|w| w.is_none());
            if disconnected {
                let mut cleared = false;
                if let Ok(mut s) = self.session.lock()
                    && s.take().is_some()
                {
                    cleared = true;
                }
                if let Ok(mut hold) = self.restart_hold.lock()
                    && hold.take().is_some()
                {
                    cleared = true;
                }
                if cleared {
                    self.dirty.store(true, Ordering::Release);
                }
            }
        }
        false
    }

    /// Returns true once after any MEP-3 event, error ack, or connection
    /// change arrived from `tgg-melee` since the last poll.
    pub fn take_dirty(&self) -> bool {
        let _ = self.is_restarting();
        self.dirty.swap(false, Ordering::AcqRel)
    }

    /// True if a `tgg-melee` process is currently connected or mid-restart handoff.
    pub fn has_live_connection(&self) -> bool {
        if self.stopped.load(Ordering::Relaxed) {
            return false;
        }
        self.writer.lock().ok().is_some_and(|w| w.is_some()) || self.is_restarting()
    }

    /// Block on a worker thread until a restarted `tgg-melee` disconnects (or
    /// the restart grace window expires / `stop` is requested).
    pub fn wait_until_disconnected(&self, stop: &AtomicBool) {
        while !stop.load(Ordering::Relaxed) && self.has_live_connection() {
            std::thread::sleep(Duration::from_millis(200));
        }
        if stop.load(Ordering::Relaxed) {
            let _ = self.send(Command::Quit);
        }
    }

    /// OS PID of the currently authenticated MEP-3 host, if known.
    pub fn connected_pid(&self) -> Option<u32> {
        let _ = self.is_restarting();
        self.session
            .lock()
            .ok()
            .and_then(|s| s.as_ref().map(|sess| sess.pid))
            .filter(|&pid| pid != 0)
    }

    /// Current authenticated MEP-3 session metadata, if connected or restarting.
    #[cfg(test)]
    pub fn session(&self) -> Option<Mep3Session> {
        let _ = self.is_restarting();
        self.session.lock().ok()?.clone()
    }

    /// Merge read-only MEP-2 public live state with this MEP-3 session's
    /// authenticated metadata (`pid`, `caps`), private online details
    /// (`room.code`, `room.link`, `signin.url`, `signin.code`), and
    /// `tgg_restart_with` restart-grace cache.
    pub fn merge_live(&self, mep2: Option<LiveState>) -> Option<LiveState> {
        let restarting = self.is_restarting();
        if restarting {
            if let Ok(hold) = self.restart_hold.lock()
                && let Some(mut cached) = hold.clone()
            {
                cached.match_state = None;
                return Some(cached);
            }
            if let Some(sess) = self.session.lock().ok().and_then(|s| s.clone()) {
                let mut live = overlay_session(mep2, &sess);
                live.match_state = None;
                return Some(live);
            }
            return mep2;
        }

        let Some(sess) = self.session.lock().ok().and_then(|s| s.clone()) else {
            return mep2;
        };

        let matching_mep2 = mep2.filter(|m| sess.pid == 0 || m.pid == 0 || m.pid == sess.pid);
        let has_mep2 = matching_mep2.is_some();
        let live = overlay_session(matching_mep2, &sess);

        if let Ok(mut hold) = self.restart_hold.lock()
            && (has_mep2 || hold.is_none())
        {
            *hold = Some(live.clone());
        }
        Some(live)
    }

    /// Pop the oldest failed command ack, if any.
    pub fn take_error_ack(&self) -> Option<Ack> {
        self.error_acks.lock().ok()?.pop_front()
    }

    /// Send a MEP-3 command to the connected game. Returns `true` if written.
    pub fn send(&self, cmd: Command) -> bool {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let handoff_cmd = cmd.to_mep3(id);
        let Ok(mut guard) = self.writer.lock() else {
            return false;
        };
        let Some(writer) = guard.as_mut() else {
            return false;
        };
        writer.send_command_async(&handoff_cmd).is_ok()
    }

    /// Shut down the listener and drop any active connection.
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Relaxed);
        if let Ok(mut guard) = self.restarting_until.lock() {
            *guard = None;
        }
        if let Ok(mut guard) = self.writer.lock() {
            *guard = None;
        }
        if let Ok(mut guard) = self.session.lock() {
            *guard = None;
        }
        if let Ok(mut guard) = self.restart_hold.lock() {
            *guard = None;
        }
    }
}

impl Drop for Companion {
    fn drop(&mut self) {
        self.stop();
    }
}

fn overlay_session(mep2: Option<LiveState>, sess: &Mep3Session) -> LiveState {
    let mut live = match mep2 {
        Some(mut m) => {
            if sess.pid != 0 {
                m.pid = sess.pid;
            }
            let mut caps = sess.caps.clone();
            for cap in m.caps {
                if !caps.contains(&cap) {
                    caps.push(cap);
                }
            }
            m.caps = caps;
            m
        }
        None => LiveState {
            pid: sess.pid,
            caps: sess.caps.clone(),
            updated_at: sess.updated_at,
            ..LiveState::default()
        },
    };
    live.online.room.code = sess.private_online.room_code.clone();
    live.online.room.link = sess.private_online.room_link.clone();
    live.online.signin.url = sess.private_online.signin_url.clone();
    live.online.signin.code = sess.private_online.signin_code.clone();
    live
}

fn push_bounded<T>(queue: &mut VecDeque<T>, item: T) {
    if queue.len() >= MAX_QUEUED {
        queue.pop_front();
    }
    queue.push_back(item);
}

fn mark_dirty(dirty: &AtomicBool, waker: Option<&(dyn Fn() + Send + Sync)>) {
    dirty.store(true, Ordering::Release);
    if let Some(wake) = waker {
        wake();
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_controller(
    controller: HandoffController,
    stopped: &AtomicBool,
    dirty: &AtomicBool,
    writer: &Mutex<Option<HandoffControllerWriter>>,
    session: &Mutex<Option<Mep3Session>>,
    restart_hold: &Mutex<Option<LiveState>>,
    error_acks: &Mutex<VecDeque<Ack>>,
    restarting_until: &Mutex<Option<Instant>>,
    waker: Option<&(dyn Fn() + Send + Sync)>,
) {
    let (mut reader, write_half) = controller.split();
    let _ = reader.set_read_timeout(Some(READ_POLL_TIMEOUT));
    let _ = write_half.set_write_timeout(Some(WRITE_TIMEOUT));

    let pid = reader.peer_hello().pid.unwrap_or(0);
    let caps: Vec<String> = reader
        .peer_hello()
        .capabilities
        .iter()
        .map(|c| c.as_str().to_owned())
        .collect();

    if let Ok(mut r) = restarting_until.lock() {
        *r = None;
    }
    if let Ok(mut hold) = restart_hold.lock() {
        *hold = None;
    }
    if let Ok(mut s) = session.lock() {
        *s = Some(Mep3Session {
            pid,
            caps,
            private_online: PrivateOnline::default(),
            updated_at: Some(Instant::now()),
        });
    }
    if let Ok(mut w) = writer.lock() {
        *w = Some(write_half);
    }
    mark_dirty(dirty, waker);

    let mut restarting = false;

    while !stopped.load(Ordering::Relaxed) {
        match reader.next_message() {
            Ok(Some(HandoffMessage::Ack(ack))) => {
                if !ack.ok {
                    let reason = ack
                        .message
                        .filter(|m| !m.is_empty())
                        .unwrap_or_else(|| ack.code.as_str().to_owned());
                    if let Ok(mut a) = error_acks.lock() {
                        push_bounded(
                            &mut a,
                            Ack {
                                id: ack.id,
                                ok: false,
                                reason,
                            },
                        );
                    }
                    mark_dirty(dirty, waker);
                }
            }
            Ok(Some(HandoffMessage::Event(ev))) => match ev.event.as_str() {
                "restarting" => {
                    restarting = true;
                    if let Ok(mut r) = restarting_until.lock() {
                        *r = Some(Instant::now() + RESTART_GRACE);
                    }
                    if let Ok(mut hold) = restart_hold.lock()
                        && let Some(live) = hold.as_mut()
                    {
                        live.match_state = None;
                    }
                    mark_dirty(dirty, waker);
                    break;
                }
                "x.tgg.online_private" => {
                    if let Ok(private) = serde_json::from_value::<PrivateOnline>(ev.data)
                        && let Ok(mut s) = session.lock()
                        && let Some(sess) = s.as_mut()
                    {
                        sess.private_online = private;
                        mark_dirty(dirty, waker);
                    }
                }
                _ => {}
            },
            Ok(Some(HandoffMessage::Hello(_) | HandoffMessage::Command(_))) => {}
            Ok(None) => break,
            Err(melee_handoff::Error::Io { source, .. })
                if matches!(
                    source.kind(),
                    std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(_) => break,
        }
    }

    if let Ok(mut w) = writer.lock() {
        *w = None;
    }

    let was_getting_mods = restart_hold.lock().ok().is_some_and(|h| {
        h.as_ref()
            .is_some_and(|l| l.online.state == OnlineState::GettingMods)
    });
    let keep_for_restart = restarting || was_getting_mods;
    if keep_for_restart && !stopped.load(Ordering::Relaxed) {
        if let Ok(mut r) = restarting_until.lock() {
            *r = Some(Instant::now() + RESTART_GRACE);
        }
        if let Ok(mut hold) = restart_hold.lock()
            && let Some(live) = hold.as_mut()
        {
            live.match_state = None;
        }
    } else {
        if let Ok(mut s) = session.lock() {
            *s = None;
        }
        if let Ok(mut hold) = restart_hold.lock() {
            *hold = None;
        }
    }
    mark_dirty(dirty, waker);
}

#[cfg(test)]
mod tests {
    use super::*;
    use melee_handoff::{
        Ack as HandoffAck, AckCode, HandoffEndpoint, HandoffEvent, HandoffHost, parse_handoff_env,
    };
    use std::io::Write;
    use std::net::TcpStream;

    fn test_caps() -> Vec<Capability> {
        vec![
            Capability::Focus,
            Capability::Quit,
            Capability::LoadReplay,
            Capability::JoinRoom,
            Capability::SetOnline,
            Capability::Other("online".into()),
            Capability::Other("replay".into()),
            Capability::Other("replay_record".into()),
        ]
    }

    fn connect_host(env_val: &str, caps: Vec<Capability>) -> HandoffHost {
        let mut host = HandoffHost::connect_env(
            env_val,
            ClientInfo {
                name: "tgg-melee".into(),
                version: "0.2.0-test".into(),
            },
            caps,
        )
        .expect("connect host");
        for _ in 0..80 {
            host.poll();
            if host.controller_count() > 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(host.controller_count(), 1, "host authenticated controller");
        host
    }

    fn next_cmd(host: &mut HandoffHost) -> melee_handoff::PendingCommand {
        for _ in 0..80 {
            host.poll();
            if let Some(cmd) = host.next_command() {
                return cmd;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("expected MEP-3 command on host");
    }

    #[test]
    fn handshake_commands_private_online_and_error_ack_queue() {
        let server = Companion::start(None).expect("start companion");
        let (key, val) = server.env_var();
        assert_eq!(key, "MEP3_HANDOFF");
        let env_str = val.to_string_lossy().into_owned();
        assert!(parse_handoff_env(&env_str).is_ok());

        let mut host = connect_host(&env_str, test_caps());

        let mut sess = None;
        for _ in 0..40 {
            if let Some(s) = server.session() {
                sess = Some(s);
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let s = sess.expect("authenticated MEP-3 session");
        assert_eq!(s.pid, std::process::id());

        // Emitting private online details + unknown x.* event overlays cleanly on MEP-2 state.
        let unknown = HandoffEvent::new("x.future.ignored", serde_json::json!({"ok": true}))
            .expect("unknown event");
        assert_eq!(host.emit_event(&unknown), 1);
        let priv_ev = HandoffEvent::new(
            "x.tgg.online_private",
            serde_json::json!({
                "room_code": "KFXD",
                "room_link": "textures-gg://join/KFXD",
                "signin_url": "https://textures.gg/device",
                "signin_code": "WXYZ-1234",
            }),
        )
        .expect("private online event");
        assert_eq!(host.emit_event(&priv_ev), 1);

        let mut got_private = false;
        for _ in 0..40 {
            if server
                .session()
                .is_some_and(|s| s.private_online.room_code == "KFXD")
            {
                got_private = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(got_private, "received x.tgg.online_private");

        let mep2_public = LiveState {
            pid: std::process::id(),
            mod_set_id: "abc".into(),
            caps: vec!["match".into()],
            activity: Activity::Menu,
            replay_path: String::new(),
            online: Online {
                state: OnlineState::RoomWaiting,
                room: RoomInfo {
                    host: "saavy".into(),
                    players: vec!["saavy".into()],
                    max: 4,
                    ..Default::default()
                },
                ..Default::default()
            },
            match_state: None,
            updated_at: Some(Instant::now()),
        };
        let merged = server.merge_live(Some(mep2_public)).expect("merged state");
        assert_eq!(merged.mod_set_id, "abc");
        assert!(merged.has_cap("online"));
        assert!(merged.has_cap("replay"));
        assert!(merged.has_cap("replay_record"));
        assert!(merged.has_cap("match"));
        assert_eq!(merged.online.room.host, "saavy");
        assert_eq!(merged.online.room.code, "KFXD");
        assert_eq!(merged.online.room.link, "textures-gg://join/KFXD");
        assert_eq!(merged.online.signin.url, "https://textures.gg/device");
        assert_eq!(merged.online.signin.code, "WXYZ-1234");

        // Verify all MEP-3 command mappings.
        assert!(server.send(Command::LoadReplay {
            path: "/tmp/next.slp".into(),
        }));
        let pending = next_cmd(&mut host);
        assert_eq!(pending.command.need, vec![Capability::LoadReplay]);
        assert_eq!(
            pending.command.action,
            HandoffAction::LoadReplay {
                path: "/tmp/next.slp".into(),
                start_frame: None,
                takeover_frame: None,
                takeover_port: None,
            }
        );

        // Failed ack followed immediately by ok: true ack (e.g. Focus) MUST preserve the error!
        host.send_ack(
            pending.conn_id,
            HandoffAck::err(pending.command.id, AckCode::Rejected, Some("in-match")),
        )
        .unwrap();
        assert!(server.send(Command::Focus));
        let focus_cmd = next_cmd(&mut host);
        assert_eq!(focus_cmd.command.action, HandoffAction::Focus);
        assert_eq!(focus_cmd.command.need, vec![Capability::Focus]);
        host.send_ack(
            focus_cmd.conn_id,
            HandoffAck::ok(focus_cmd.command.id, None::<&str>, None),
        )
        .unwrap();

        let mut err = None;
        for _ in 0..40 {
            if let Some(a) = server.take_error_ack() {
                err = Some(a);
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let err = err.expect("error ack preserved");
        assert_eq!(err.id, "1");
        assert!(!err.ok);
        assert_eq!(err.reason, "in-match");
        assert!(server.take_error_ack().is_none());

        // Check remaining command mappings.
        assert!(server.send(Command::HostRoom));
        let host_room = next_cmd(&mut host);
        assert_eq!(host_room.command.need, vec![Capability::JoinRoom]);
        assert_eq!(
            host_room.command.action,
            HandoffAction::JoinRoom {
                room_id: "new".into(),
                role: RoomRole::Host,
                endpoint: None,
            }
        );

        assert!(server.send(Command::JoinRoom {
            code: "KFXD".into()
        }));
        let join_room = next_cmd(&mut host);
        assert_eq!(join_room.command.need, vec![Capability::JoinRoom]);
        assert_eq!(
            join_room.command.action,
            HandoffAction::JoinRoom {
                room_id: "KFXD".into(),
                role: RoomRole::Player,
                endpoint: None,
            }
        );

        assert!(server.send(Command::StartSearch { mode: "vs".into() }));
        let search = next_cmd(&mut host);
        assert_eq!(search.command.need, vec![Capability::SetOnline]);
        assert_eq!(
            search.command.action,
            HandoffAction::SetOnline {
                state: "searching".into(),
                queue: Some("vs".into()),
            }
        );

        assert!(server.send(Command::StopSearch));
        assert_eq!(
            next_cmd(&mut host).command.action,
            HandoffAction::SetOnline {
                state: "stop_search".into(),
                queue: None,
            }
        );

        assert!(server.send(Command::LeaveRoom));
        assert_eq!(
            next_cmd(&mut host).command.action,
            HandoffAction::SetOnline {
                state: "leave_room".into(),
                queue: None,
            }
        );

        assert!(server.send(Command::LeaveMatch));
        assert_eq!(
            next_cmd(&mut host).command.action,
            HandoffAction::SetOnline {
                state: "leave_match".into(),
                queue: None,
            }
        );

        assert!(server.send(Command::Quit));
        let quit = next_cmd(&mut host);
        assert_eq!(quit.command.need, vec![Capability::Quit]);
        assert_eq!(quit.command.action, HandoffAction::Quit);
    }

    #[test]
    fn restart_handoff_preserves_state_across_reconnect() {
        let server = Companion::start(None).expect("start companion");
        let (_, val) = server.env_var();
        let env_str = val.to_string_lossy().into_owned();

        // First process connects, reports getting-mods via MEP-2 + private code via MEP-3,
        // emits `restarting`, and drops.
        {
            let mut host = connect_host(&env_str, test_caps());
            let priv_ev = HandoffEvent::new(
                "x.tgg.online_private",
                serde_json::json!({ "room_code": "KFXD" }),
            )
            .unwrap();
            assert_eq!(host.emit_event(&priv_ev), 1);

            for _ in 0..40 {
                if server
                    .session()
                    .is_some_and(|s| s.private_online.room_code == "KFXD")
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }

            let getting_mods = LiveState {
                pid: std::process::id(),
                mod_set_id: "old".into(),
                online: Online {
                    state: OnlineState::GettingMods,
                    room: RoomInfo {
                        host: "saavy".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                ..Default::default()
            };
            let merged = server.merge_live(Some(getting_mods)).expect("merged");
            assert_eq!(merged.online.state, OnlineState::GettingMods);
            assert_eq!(merged.online.room.code, "KFXD");

            let restarting = HandoffEvent::new("restarting", serde_json::json!({})).unwrap();
            assert_eq!(host.emit_event(&restarting), 1);
            std::thread::sleep(Duration::from_millis(30));
        }

        for _ in 0..40 {
            if server.is_restarting() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(server.is_restarting());
        assert!(server.has_live_connection());
        let held = server
            .merge_live(None)
            .expect("state preserved during restart");
        assert_eq!(held.online.state, OnlineState::GettingMods);
        assert_eq!(held.online.room.host, "saavy");
        assert_eq!(held.online.room.code, "KFXD");

        // Replacement process reconnects on the same MEP3_HANDOFF listener.
        let mut next = connect_host(&env_str, test_caps());
        let priv_ev = HandoffEvent::new(
            "x.tgg.online_private",
            serde_json::json!({ "room_code": "KFXD" }),
        )
        .unwrap();
        assert_eq!(next.emit_event(&priv_ev), 1);

        for _ in 0..40 {
            if !server.is_restarting()
                && server
                    .session()
                    .is_some_and(|s| s.private_online.room_code == "KFXD")
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!server.is_restarting());
        let reconnected = server
            .merge_live(Some(LiveState {
                pid: std::process::id(),
                mod_set_id: "host_set".into(),
                online: Online {
                    state: OnlineState::RoomWaiting,
                    room: RoomInfo {
                        host: "saavy".into(),
                        players: vec!["saavy".into(), "me".into()],
                        max: 4,
                        ..Default::default()
                    },
                    ..Default::default()
                },
                ..Default::default()
            }))
            .expect("reconnected state");
        assert_eq!(reconnected.mod_set_id, "host_set");
        assert_eq!(reconnected.online.state, OnlineState::RoomWaiting);
        assert_eq!(reconnected.online.room.code, "KFXD");
        assert_eq!(reconnected.online.room.players, vec!["saavy", "me"]);
    }

    #[test]
    fn stalled_or_garbage_pre_hello_client_does_not_block_real_game() {
        let server = Companion::start_with_hello_timeout(None, Duration::from_millis(60))
            .expect("start companion");
        let (_, val) = server.env_var();
        let env_str = val.to_string_lossy().into_owned();
        let target = parse_handoff_env(&env_str).expect("parse env");
        let HandoffEndpoint::Tcp(addr) = target.endpoint else {
            panic!("expected loopback TCP endpoint");
        };

        // 1. Stalled socket that never sends hello must time out.
        let _stalled = TcpStream::connect(addr).expect("connect stalled");

        // 2. Non-JSON garbage before hello must be rejected immediately.
        let mut garbage = TcpStream::connect(addr).expect("connect garbage");
        writeln!(garbage, "not json").unwrap();

        // 3. Real MEP-3 host connects after both and authenticates cleanly.
        let mut host = connect_host(&env_str, vec![Capability::Focus]);

        // 4. After hello, an idle game stays connected past the 60 ms hello timeout.
        std::thread::sleep(Duration::from_millis(120));
        assert!(
            server.has_live_connection(),
            "authed connection stays alive past hello timeout"
        );
        assert!(server.send(Command::Focus));
        assert_eq!(next_cmd(&mut host).command.action, HandoffAction::Focus);
    }

    #[test]
    fn has_cap_recognizes_standard_mep3_capability_aliases() {
        let live = LiveState {
            caps: vec!["load_replay".into(), "join_room".into()],
            ..Default::default()
        };
        assert!(live.has_cap("replay"));
        assert!(live.has_cap("load_replay"));
        assert!(live.has_cap("online"));
        assert!(live.has_cap("join_room"));
        assert!(!live.has_cap("replay_record"));
    }
}
