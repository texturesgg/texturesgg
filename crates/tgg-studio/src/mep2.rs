//! Read-only MEP-2 (Melee Game Status Protocol) observer powered by
//! `melee-status`.
//!
//! Discovers any running MEP-2 host on this machine (whether launched by
//! `tgg-studio`, `play.sh`, or another Melee port), streams live `session`,
//! `online`, `match`, and `replay` snapshots plus one-shot `match_ended` /
//! `replay_saved` events, and wakes the Rune UI whenever state changes.

use crate::companion::{Activity, Event, LiveMatch, LiveState, Online, OnlineState, RoomInfo};
use melee_status::{
    EventMessage, Message, StateMessage, StatusClient, discover_instances, discover_instances_in,
};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const DISCOVER_INTERVAL: Duration = Duration::from_millis(1000);
const READ_POLL_TIMEOUT: Duration = Duration::from_millis(250);
const MAX_QUEUED: usize = 32;

/// Background MEP-2 observer that tracks a reachable local Melee host
/// (preferring a launcher-pinned PID when set via [`Mep2Observer::prefer_pid`]).
pub struct Mep2Observer {
    stopped: Arc<AtomicBool>,
    dirty: Arc<AtomicBool>,
    preferred_pid: Arc<AtomicU32>,
    wake: Arc<(Mutex<u64>, Condvar)>,
    state: Arc<Mutex<Option<LiveState>>>,
    events: Arc<Mutex<VecDeque<Event>>>,
}

impl Mep2Observer {
    /// Starts observing the default platform MEP-2 registry directory.
    pub fn start(waker: Option<Arc<dyn Fn() + Send + Sync>>) -> Self {
        Self::start_inner(None, waker)
    }

    /// Starts observing a specific MEP-2 registry directory (for tests).
    #[cfg(test)]
    pub fn start_in(dir: PathBuf, waker: Option<Arc<dyn Fn() + Send + Sync>>) -> Self {
        Self::start_inner(Some(dir), waker)
    }

    fn start_inner(dir: Option<PathBuf>, waker: Option<Arc<dyn Fn() + Send + Sync>>) -> Self {
        let stopped = Arc::new(AtomicBool::new(false));
        let dirty = Arc::new(AtomicBool::new(false));
        let preferred_pid = Arc::new(AtomicU32::new(0));
        let wake = Arc::new((Mutex::new(0u64), Condvar::new()));
        let state: Arc<Mutex<Option<LiveState>>> = Arc::new(Mutex::new(None));
        let events: Arc<Mutex<VecDeque<Event>>> = Arc::new(Mutex::new(VecDeque::new()));

        let t_stopped = stopped.clone();
        let t_dirty = dirty.clone();
        let t_preferred_pid = preferred_pid.clone();
        let t_wake = wake.clone();
        let t_state = state.clone();
        let t_events = events.clone();

        let _ = std::thread::Builder::new()
            .name("mep2-observer".into())
            .spawn(move || {
                observer_loop(
                    dir,
                    &t_stopped,
                    &t_dirty,
                    &t_preferred_pid,
                    &t_wake,
                    &t_state,
                    &t_events,
                    waker.as_deref(),
                );
            });

        Self {
            stopped,
            dirty,
            preferred_pid,
            wake,
            state,
            events,
        }
    }

    /// Pin discovery to `pid` (e.g. from an authenticated MEP-3 `Hello`) and
    /// immediately wake the observer thread so attach/reconnect skips the idle
    /// discovery sleep. Pass `None` (or `Some(0)`) to track any reachable host.
    pub fn prefer_pid(&self, pid: Option<u32>) {
        let target = pid.unwrap_or(0);
        if self.preferred_pid.swap(target, Ordering::AcqRel) != target {
            notify_wake(&self.wake);
        }
    }

    /// Returns true once after any state, event, or connection change arrived.
    pub fn take_dirty(&self) -> bool {
        self.dirty.swap(false, Ordering::AcqRel)
    }

    /// Current live state snapshot from the observed MEP-2 host, if any.
    pub fn snapshot(&self) -> Option<LiveState> {
        self.state.lock().ok()?.clone()
    }

    /// Drains all pending one-shot MEP-2 events received since the last call.
    pub fn drain_events(&self) -> Vec<Event> {
        let Ok(mut guard) = self.events.lock() else {
            return Vec::new();
        };
        guard.drain(..).collect()
    }

    /// Signals the background observer thread to exit.
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Relaxed);
        notify_wake(&self.wake);
    }
}

fn notify_wake(wake: &(Mutex<u64>, Condvar)) {
    if let Ok(mut seq) = wake.0.lock() {
        *seq = seq.wrapping_add(1);
        wake.1.notify_all();
    }
}

impl Drop for Mep2Observer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn mark_dirty(dirty: &AtomicBool, waker: Option<&(dyn Fn() + Send + Sync)>) {
    dirty.store(true, Ordering::Release);
    if let Some(wake) = waker {
        wake();
    }
}

fn push_bounded<T>(queue: &mut VecDeque<T>, item: T) {
    if queue.len() >= MAX_QUEUED {
        queue.pop_front();
    }
    queue.push_back(item);
}

#[allow(clippy::too_many_arguments)]
fn observer_loop(
    dir: Option<PathBuf>,
    stopped: &AtomicBool,
    dirty: &AtomicBool,
    preferred_pid: &AtomicU32,
    wake: &(Mutex<u64>, Condvar),
    state: &Mutex<Option<LiveState>>,
    events: &Mutex<VecDeque<Event>>,
    waker: Option<&(dyn Fn() + Send + Sync)>,
) {
    while !stopped.load(Ordering::Relaxed) {
        let target_pid = preferred_pid.load(Ordering::Acquire);
        let discovered = match &dir {
            Some(path) => discover_instances_in(path),
            None => discover_instances(),
        };
        let mut candidates: Vec<_> = discovered.ok().into_iter().flatten().collect();
        if target_pid != 0 {
            // Prefer the launcher-pinned PID; fall back to any other host only
            // if the pinned host isn't in the registry yet (e.g. mid-startup).
            candidates.sort_by_key(|desc| u8::from(desc.pid != target_pid));
        }
        let connected = candidates.into_iter().find_map(|desc| {
            if target_pid != 0 && desc.pid != target_pid {
                return None;
            }
            StatusClient::connect(&desc).ok().map(|c| (desc.pid, c))
        });

        let Some((pid, mut client)) = connected else {
            wait_interruptible(DISCOVER_INTERVAL, stopped, wake);
            continue;
        };

        let _ = client.set_read_timeout(Some(READ_POLL_TIMEOUT));
        if let Ok(mut guard) = state.lock() {
            *guard = Some(LiveState {
                pid,
                updated_at: Some(Instant::now()),
                ..LiveState::default()
            });
        }
        mark_dirty(dirty, waker);

        while !stopped.load(Ordering::Relaxed) {
            let wanted = preferred_pid.load(Ordering::Acquire);
            if wanted != 0 && wanted != pid {
                break;
            }
            match client.next_message() {
                Ok(Some(msg)) => {
                    if apply_message(msg, state, events) {
                        mark_dirty(dirty, waker);
                    }
                }
                Ok(None) => break,
                Err(melee_status::Error::Io { source, .. })
                    if matches!(
                        source.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) =>
                {
                    continue;
                }
                Err(_) => break,
            }
        }

        if let Ok(mut guard) = state.lock()
            && guard.take().is_some()
        {
            mark_dirty(dirty, waker);
        }
    }
}

fn wait_interruptible(total: Duration, stopped: &AtomicBool, wake: &(Mutex<u64>, Condvar)) {
    let Ok(guard) = wake.0.lock() else {
        return;
    };
    if stopped.load(Ordering::Relaxed) {
        return;
    }
    let _ = wake.1.wait_timeout(guard, total);
}

fn map_online_state(s: &str) -> OnlineState {
    match s {
        "connecting" => OnlineState::Connecting,
        "signing-in" | "signing_in" => OnlineState::SigningIn,
        "choosing" => OnlineState::Choosing,
        "searching" => OnlineState::Searching,
        "matched" => OnlineState::Matched,
        "room-waiting" | "lobby_waiting" => OnlineState::RoomWaiting,
        "room-playing" | "lobby_playing" => OnlineState::RoomPlaying,
        "getting-mods" | "getting_mods" => OnlineState::GettingMods,
        "ended" => OnlineState::Ended,
        _ => OnlineState::Idle,
    }
}

fn apply_message(
    msg: Message,
    state: &Mutex<Option<LiveState>>,
    events: &Mutex<VecDeque<Event>>,
) -> bool {
    match msg {
        Message::Hello(hello) => {
            if let Ok(mut guard) = state.lock() {
                let live = guard.get_or_insert_with(LiveState::default);
                live.pid = hello.pid;
                live.caps = hello.caps;
                live.updated_at = Some(Instant::now());
            }
            true
        }
        Message::State(state_msg) => {
            let Ok(mut guard) = state.lock() else {
                return false;
            };
            let live = guard.get_or_insert_with(LiveState::default);
            match state_msg {
                StateMessage::Session(s) => {
                    live.activity = Activity::parse_mep2(&s.activity);
                    live.mod_set_id = s.profile.unwrap_or_default();
                    live.replay_path = s.replay_path.unwrap_or_default();
                    true
                }
                StateMessage::Online(o) => {
                    live.online = Online {
                        state: map_online_state(&o.state),
                        queue_label: o.queue.unwrap_or_default(),
                        search_ms: o.search_ms.unwrap_or(0),
                        players: o.players,
                        room: o
                            .lobby
                            .map(|l| RoomInfo {
                                code: String::new(),
                                link: String::new(),
                                host: l.host,
                                players: l.players,
                                max: u32::from(l.max),
                            })
                            .unwrap_or_default(),
                        signin: Default::default(),
                        why: o.reason.unwrap_or_default(),
                    };
                    live.updated_at = Some(Instant::now());
                    true
                }
                StateMessage::Match(m) => {
                    live.match_state = m.map(LiveMatch::from);
                    true
                }
                StateMessage::Replay(r) => {
                    if let Some(replay) = r {
                        live.replay_path = replay.path;
                        true
                    } else {
                        false
                    }
                }
                StateMessage::Unknown { .. } => false,
            }
        }
        Message::Event(ev) => {
            let mapped = match ev {
                EventMessage::MatchEnded(me) => {
                    Some(Event::MatchEnded(me.match_state.map(LiveMatch::from)))
                }
                EventMessage::ReplaySaved(rs) if !rs.path.is_empty() => Some(Event::ReplaySaved {
                    path: rs.path,
                    frames: 0,
                }),
                EventMessage::Restarting => {
                    if let Ok(mut guard) = state.lock()
                        && let Some(live) = guard.as_mut()
                    {
                        live.match_state = None;
                    }
                    return true;
                }
                _ => None,
            };
            if let Some(event) = mapped {
                if let Ok(mut q) = events.lock() {
                    push_bounded(&mut q, event);
                }
                return true;
            }
            false
        }
        Message::Unknown { .. } => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use melee_status::{
        CharacterRef, HostInfo, MatchEndReason, MatchEndedEvent, MatchState, PlayerKind,
        PlayerState, ReplaySavedEvent, SessionState, StageRef, StatusServer,
    };
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn mep2_observer_discovers_streams_and_clears_on_exit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut server = StatusServer::bind_in(
            dir.path(),
            HostInfo {
                name: "tgg-melee".into(),
                version: "0.2.0-test".into(),
            },
        )
        .expect("bind status server");

        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_c = wakes.clone();
        let observer = Mep2Observer::start_in(
            dir.path().to_path_buf(),
            Some(Arc::new(move || {
                wakes_c.fetch_add(1, Ordering::Relaxed);
            })),
        );

        server.set_session(SessionState {
            activity: "match".into(),
            profile: Some("default".into()),
            replay_path: None,
        });
        let m = MatchState {
            stage: StageRef::from_id(31),
            match_kind: "stock".into(),
            timer_secs: Some(460),
            time_limit_secs: Some(480),
            teams: false,
            paused: false,
            frame: Some(1200),
            players: vec![PlayerState {
                port: 1,
                kind: PlayerKind::Human,
                character: CharacterRef::from_id(2),
                costume: 0,
                stocks: 4,
                percent: 27,
                team: 0,
                tag: Some("P1".into()),
                connect_code: None,
            }],
        };
        server.set_match(Some(m.clone()), 1000);

        let mut saw_match = false;
        for i in 0..60 {
            server.poll(1000 + i * 20);
            if let Some(snap) = observer.snapshot()
                && snap.activity == Activity::Match
                && let Some(lm) = snap.match_state
            {
                assert_eq!(snap.mod_set_id, "default");
                assert_eq!(lm.stage_id, Some(31));
                assert_eq!(lm.display_stage(), "Battlefield");
                assert_eq!(lm.players.len(), 1);
                assert_eq!(lm.players[0].character_id, Some(2));
                assert_eq!(lm.players[0].percent, 27);
                saw_match = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(saw_match, "observer should stream live MEP-2 match state");
        assert!(wakes.load(Ordering::Relaxed) > 0, "observer must wake UI");
        assert!(observer.take_dirty());

        server
            .emit_event(EventMessage::MatchEnded(MatchEndedEvent {
                match_state: Some(m),
                winners: vec![1],
                end_reason: MatchEndReason::Stocks,
            }))
            .unwrap();
        server
            .emit_event(EventMessage::ReplaySaved(ReplaySavedEvent {
                path: "/tmp/mep2-game.slp".into(),
            }))
            .unwrap();

        let mut events = Vec::new();
        for i in 0..40 {
            server.poll(3000 + i * 20);
            events.extend(observer.drain_events());
            if events.len() >= 2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Event::MatchEnded(Some(lm)) if lm.stage_id == Some(31)))
        );
        assert!(
            events.iter().any(
                |e| matches!(e, Event::ReplaySaved { path, .. } if path == "/tmp/mep2-game.slp")
            )
        );

        drop(server);
        let mut cleared = false;
        for _ in 0..40 {
            if observer.snapshot().is_none() {
                cleared = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(cleared, "observer must clear state once host exits");
    }
}
