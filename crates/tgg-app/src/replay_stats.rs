//! A replay's stats, from its frames: for a game of two players, each
//! one's kills, damage dealt, openings (and openings per kill), L-cancel
//! rate and actions per minute. The list never reads frames; these are read
//! for one replay when the player opens it.
//!
//! The definitions are simple ones in Slippi's spirit, not its exact
//! conversion logic: an opening is the opponent taking damage after a
//! stretch without any; an action is a button newly pressed.

use std::path::Path;

/// Frames without damage before a hit counts as a new opening.
const OPENING_GAP: usize = 45;
/// Frames in a minute.
const MINUTE: f32 = 60.0 * 60.0;

/// One player's stats.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PlayerStats {
    /// The port, 0-based.
    pub port: u8,
    pub stocks_left: u8,
    pub kills: u32,
    pub damage_dealt: f32,
    pub openings: u32,
    /// L-cancels landed and missed.
    pub l_cancels: (u32, u32),
    pub actions_per_minute: f32,
}

impl PlayerStats {
    /// Openings per kill, when there was a kill.
    pub fn openings_per_kill(&self) -> Option<f32> {
        (self.kills > 0).then(|| self.openings as f32 / self.kills as f32)
    }

    /// The share of L-cancels landed, when there were any.
    pub fn l_cancel_rate(&self) -> Option<f32> {
        let (landed, missed) = self.l_cancels;
        let all = landed + missed;
        (all > 0).then(|| landed as f32 / all as f32)
    }
}

/// The stats of the two-player game in the replay at `path`; none for a
/// game of more or fewer players.
pub fn replay_stats(path: &Path) -> Result<Vec<PlayerStats>, String> {
    let replay = melee_replay::parse_replay_file(path).map_err(|error| error.to_string())?;
    let ports: Vec<usize> = (0..melee_replay::MAX_PORTS)
        .filter(|&port| replay.start.game_info.players[port].is_active())
        .collect();
    if ports.len() != 2 {
        return Ok(Vec::new());
    }
    let frames = replay.frames.len();
    let mut stats: Vec<PlayerStats> = ports
        .iter()
        .map(|&port| PlayerStats {
            port: port as u8,
            stocks_left: replay
                .frames
                .iter()
                .rev()
                .find_map(|frame| frame.post[port][0].map(|post| post.stocks_remaining))
                .unwrap_or(0),
            ..Default::default()
        })
        .collect();
    for me in 0..2 {
        let them_port = ports[1 - me];
        let mut quiet = OPENING_GAP;
        let mut prev_them: Option<(f32, u8)> = None;
        for frame in &replay.frames {
            let Some(post) = frame.post[them_port][0] else {
                continue;
            };
            if let Some((prev_percent, prev_stocks)) = prev_them {
                if post.stocks_remaining < prev_stocks {
                    stats[me].kills += 1;
                    quiet = OPENING_GAP;
                } else {
                    let gained = post.percent - prev_percent;
                    if gained > 0.0 {
                        stats[me].damage_dealt += gained;
                        if quiet >= OPENING_GAP {
                            stats[me].openings += 1;
                        }
                        quiet = 0;
                    } else {
                        quiet += 1;
                    }
                }
            }
            prev_them = Some((post.percent, post.stocks_remaining));
        }
        let my_port = ports[me];
        let mut prev_l_cancel: Option<u8> = None;
        let mut prev_buttons: Option<u16> = None;
        let mut presses: u32 = 0;
        for frame in &replay.frames {
            if let Some(curr) = frame.post[my_port][0].and_then(|post| post.l_cancel_status) {
                // Each landing holds its value for a few frames: count where it changes.
                if let Some(prev) = prev_l_cancel
                    && curr != prev
                {
                    match curr {
                        1 => stats[me].l_cancels.0 += 1,
                        2 => stats[me].l_cancels.1 += 1,
                        _ => {}
                    }
                }
                prev_l_cancel = Some(curr);
            }
            if let Some(pre) = frame.pre[my_port][0] {
                if let Some(prev) = prev_buttons {
                    presses += (pre.physical_buttons & !prev).count_ones();
                }
                prev_buttons = Some(pre.physical_buttons);
            }
        }
        let minutes = frames as f32 / MINUTE;
        stats[me].actions_per_minute = if minutes > 0.0 {
            presses as f32 / minutes
        } else {
            0.0
        };
    }
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use melee_replay::{
        FIRST_FRAME, Frame, GameStart, PostFrame, PreFrame, Replay, ReplayFormat, ReplayMetadata,
        write_slp_to_vec,
    };

    fn two_player_replay() -> Replay {
        let mut start = GameStart::default();
        start.game_info.players[0].slot_type = 0;
        start.game_info.players[0].stocks = 4;
        start.game_info.players[1].slot_type = 0;
        start.game_info.players[1].stocks = 4;
        start.sync_raw_game_info();

        let mut frames = Vec::new();
        for i in 0..60 {
            let mut frame = Frame::empty(FIRST_FRAME + i);
            // Port 0 presses A on frame 10 and B on frame 20; lands one L-cancel (held 3 frames)
            // and misses one L-cancel (held 2 frames).
            let mut p0_pre = PreFrame::default();
            if i == 10 {
                p0_pre.physical_buttons = 0x0100;
            } else if i == 20 {
                p0_pre.physical_buttons = 0x0200;
            }
            let mut p0_post = PostFrame {
                stocks_remaining: 4,
                l_cancel_status: Some(0),
                ..Default::default()
            };
            if (5..8).contains(&i) {
                p0_post.l_cancel_status = Some(1);
            } else if (30..32).contains(&i) {
                p0_post.l_cancel_status = Some(2);
            }

            // Port 1 takes 12.5% on frame 10, another 8.0% on frame 15 (same opening),
            // and loses a stock on frame 40.
            let p1_pre = PreFrame::default();
            let p1_post = PostFrame {
                percent: if i < 10 {
                    0.0
                } else if i < 15 {
                    12.5
                } else if i < 40 {
                    20.5
                } else {
                    0.0
                },
                stocks_remaining: if i < 40 { 4 } else { 3 },
                l_cancel_status: Some(0),
                ..Default::default()
            };

            frame.pre[0][0] = Some(p0_pre);
            frame.post[0][0] = Some(p0_post);
            frame.pre[1][0] = Some(p1_pre);
            frame.post[1][0] = Some(p1_post);
            frames.push(frame);
        }

        Replay {
            format: ReplayFormat::Slp,
            start,
            frames,
            end: None,
            gecko_codes: Vec::new(),
            metadata: Some(ReplayMetadata::default()),
        }
    }

    #[test]
    fn computes_stats_and_ignores_extra_ubjson_metadata_arrays() {
        let mut bytes = write_slp_to_vec(&two_player_replay()).expect("serialize replay");
        // Append a `tgg` key carrying an array inside metadata (like tgg-melee does)
        // by replacing the trailing `}}` (metadata close + root close).
        assert!(bytes.ends_with(b"}}"));
        bytes.truncate(bytes.len() - 2);
        bytes.extend_from_slice(b"U\x03tgg{U\x04mods[S\x03fooS\x03bar]}}");

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("tgg.slp");
        std::fs::write(&path, &bytes).expect("write");

        let stats = super::replay_stats(&path).expect("reads tgg replay");
        assert_eq!(stats.len(), 2);
        assert_eq!(stats[0].port, 0);
        assert_eq!(stats[0].stocks_left, 4);
        assert_eq!(stats[0].kills, 1);
        assert!((stats[0].damage_dealt - 20.5).abs() < 1e-4);
        assert_eq!(stats[0].openings, 1);
        assert_eq!(stats[0].l_cancels, (1, 1));
        assert!(stats[0].actions_per_minute > 0.0);
        assert_eq!(stats[1].port, 1);
        assert_eq!(stats[1].stocks_left, 3);
        assert_eq!(stats[1].kills, 0);
    }

    #[test]
    fn reads_unfinalized_live_replay_with_zero_raw_length() {
        let mut bytes = write_slp_to_vec(&two_player_replay()).expect("serialize replay");
        // Strip metadata and zero the 4-byte raw length header (live recording in progress).
        let raw_len = u32::from_be_bytes(bytes[11..15].try_into().unwrap()) as usize;
        bytes.truncate(15 + raw_len);
        bytes[11..15].copy_from_slice(&0u32.to_be_bytes());

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("live.slp");
        std::fs::write(&path, &bytes).expect("write");

        let stats = super::replay_stats(&path).expect("reads live replay");
        assert_eq!(stats.len(), 2);
        assert_eq!(stats[0].kills, 1);
    }

    #[test]
    fn non_two_player_replay_returns_empty() {
        let mut replay = two_player_replay();
        replay.start.game_info.players[2].slot_type = 0;
        replay.start.sync_raw_game_info();
        let bytes = write_slp_to_vec(&replay).expect("serialize replay");

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("three_player.slp");
        std::fs::write(&path, &bytes).expect("write");

        let stats = super::replay_stats(&path).expect("reads 3p replay");
        assert!(stats.is_empty());
    }

    /// A real game from the corpus, when it's on this machine: ciao's
    /// three-stock Peach win over Krowten's Fox on Pokémon Stadium.
    #[test]
    fn a_real_game_reads_as_it_was_played() {
        // `$TGG_SLP_CORPUS`, else beside the core checkout (or a worktree of it).
        let here = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let corpus = std::env::var_os("TGG_SLP_CORPUS")
            .map(std::path::PathBuf::from)
            .into_iter()
            .chain(["../../../slp-corpus", "../../../../../../slp-corpus"].map(|up| here.join(up)))
            .find(|folder| folder.is_dir());
        let Some(path) = corpus.map(|corpus| corpus.join("friends2/Game_20260815T011035.slp"))
        else {
            return;
        };
        let stats = super::replay_stats(&path).expect("it reads");
        assert_eq!(stats.len(), 2);
        let (peach, fox) = (&stats[0], &stats[1]);
        assert_eq!(peach.kills, 4, "Peach took all four of Fox's stocks");
        assert_eq!(fox.kills, 1, "and lost one");
        assert_eq!(peach.stocks_left, 3);
        assert!(
            peach.damage_dealt > 300.0 && peach.openings > peach.kills,
            "{peach:?}"
        );
        assert!(peach.actions_per_minute > 30.0, "{peach:?}");
    }
}
