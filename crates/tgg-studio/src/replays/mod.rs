//! Replays: the player's Slippi and tgg-melee replays, newest first, each
//! saying whether it plays as is with the mods they have, or what it needs.
//! Play runs it with exactly the mods its game was played with, through
//! tgg-mod's profiles: as installed when they match, else in a folder of
//! its own (fetched and built, the player's mods untouched), after a review
//! of what it needs, and a yes for mods textures.gg doesn't vouch for.
//!
//! Reading the replays (their players, stage and the mods they need) is
//! disk only, on a job; then each is planned (`tgg_mod::plan_profile`) on
//! another, which asks textures.gg once per game version for the Slippi
//! mapping, that version's release and its catalog, keeping what it said
//! on disk for when it can't be reached. `actions` changes it; `view` draws the page and `review`
//! the dialog before a replay that needs a profile plays.

pub mod actions;
pub mod details;
pub mod review;
pub mod view;

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use tgg_mod::{Error, Prepared, Profile, ProfilePlan, Progress, ReplayInfo, SlippiMapping};

/// The most replays listed: the newest.
pub const MOST: usize = 300;

#[derive(Default)]
pub struct Replays {
    /// Where replays are looked for: a name, and the folder.
    pub folders: Vec<(String, PathBuf)>,
    pub items: Vec<Item>,
    pub scanning: bool,
    /// A new replay arrived while scanning: scan again once done.
    pub scan_again: bool,
    /// The replays have been read once this session.
    pub scanned: bool,
    /// textures.gg's Slippi mapping, as last fetched or kept.
    pub mapping: Option<SlippiMapping>,
    /// Planning the replays: asking textures.gg what each needs.
    pub refreshing: bool,
    /// The replays have been planned once this session.
    pub planned: bool,
    /// What's installed changed while they were being planned: plan again.
    pub plan_again: bool,
    /// A replay's review before it plays.
    pub review: Option<Review>,
    /// A replay's mods being fetched and its folder built.
    pub preparing: Option<Preparing>,
    /// The replay whose details show beside the list.
    pub selected: Option<PathBuf>,
    /// Replays' stats, once read: `None` while on their way.
    pub stats: std::collections::HashMap<
        PathBuf,
        Option<Result<Vec<tgg_app::replay_stats::PlayerStats>, String>>,
    >,
    /// What the player's looking for: names, codes, fighters, stages.
    pub search: rune::TextEdit,
    /// Only replays from this folder, by name; all when none.
    pub source: Option<String>,
    /// The replay whose mods are being checked against withdrawals.
    pub checking: Option<PathBuf>,
    /// The replays whose mods have been checked this session.
    pub checked: std::collections::HashSet<PathBuf>,
    /// Replay to launch as soon as the currently running game finishes quitting.
    pub relaunch: Option<PathBuf>,
}

/// A replay in the list.
pub struct Item {
    pub path: PathBuf,
    /// The folder it was found in, by name.
    pub source: String,
    /// Who played, on what, and who won.
    pub info: Option<ReplayInfo>,
    /// The mods its game was played with, or why that can't be read.
    pub profile: Result<Profile, String>,
    /// What playing it needs, once planned.
    pub plan: Option<ProfilePlan>,
    pub status: Status,
}

/// Whether a replay plays as is, and if not, what it needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    /// Not worked out yet: not planned, or textures.gg couldn't say.
    Unknown,
    /// The installed mods match it.
    AsIs,
    /// It needs mods fetched (`mods` of them, `size` bytes), or another
    /// tgg-melee version (`game`).
    Needs {
        mods: usize,
        size: u64,
        game: Option<String>,
    },
    /// tgg-melee `version`, which can't be had.
    NoGame(String),
    /// It can't be read.
    Unreadable(String),
}

impl Status {
    /// Whether some of what it was played with can't be had (it may not
    /// play as it was), else only minor codes (likely as played).
    pub fn of_missing(plan: &ProfilePlan) -> Option<bool> {
        if plan.missing.is_empty() {
            return None;
        }
        Some(plan.missing.iter().all(tgg_mod::Missing::is_minor))
    }
}

/// A replay's plan, shown before it plays.
pub struct Review {
    pub path: PathBuf,
    pub plan: ProfilePlan,
    /// Remember the yes for the publishers it asks about.
    pub remember: bool,
    /// What its mods' withdrawal changed, in the player's words, before it
    /// plays.
    pub notices: Vec<String>,
}

/// A replay's profile being prepared: its progress and cancel flag.
pub struct Preparing {
    pub path: PathBuf,
    pub progress: Arc<Mutex<Option<Progress>>>,
    pub cancel: Arc<AtomicBool>,
}

impl Preparing {
    /// How far along, from 0 to 1.
    pub fn fraction(&self) -> f32 {
        let Some(progress) = self
            .progress
            .lock()
            .ok()
            .and_then(|progress| progress.clone())
        else {
            return 0.0;
        };
        let within = progress
            .total
            .filter(|total| *total > 0)
            .map_or(0.0, |total| progress.bytes as f32 / total as f32);
        ((progress.step as f32 + within.min(1.0)) / progress.steps.max(1) as f32).clamp(0.0, 1.0)
    }
}

/// A replay's raw reading, before it's resolved.
pub struct Read {
    pub path: PathBuf,
    pub source: String,
    pub info: Option<ReplayInfo>,
    pub profile: Result<Profile, String>,
}

/// What a Replays job found.
pub enum Done {
    /// The replays in the folders, read.
    Scanned(Vec<Read>),
    /// The replays planned: each one's plan by its path, and the mapping
    /// as kept now.
    Refreshed {
        mapping: Option<SlippiMapping>,
        plans: Vec<(PathBuf, ProfilePlan)>,
    },
    /// A replay's profile, prepared to play.
    Prepared {
        path: PathBuf,
        profile_key: String,
        result: Box<Result<Prepared, Error>>,
    },
    /// A replay's stats, read from its frames.
    Stats {
        path: PathBuf,
        result: Result<Vec<tgg_app::replay_stats::PlayerStats>, String>,
    },
    /// What a replay's mods' withdrawal did, checked before it plays.
    Checked {
        path: PathBuf,
        result: Result<Vec<tgg_mod::WithdrawNotice>, String>,
    },
    /// A replay the player chose by its file, read and planned.
    Opened {
        read: Box<Read>,
        plan: Option<Box<ProfilePlan>>,
    },
}

impl Replays {
    /// The replays the filters show: from the folder chosen (or every one),
    /// matching each word searched in a player's name or code, a fighter,
    /// or the stage, without case.
    pub fn shown(&self) -> Vec<&Item> {
        let query = self.search.text.to_lowercase();
        let words: Vec<&str> = query.split_whitespace().collect();
        self.items
            .iter()
            .filter(|item| {
                self.source
                    .as_ref()
                    .is_none_or(|source| item.source == *source)
            })
            .filter(|item| {
                words.is_empty() || words.iter().all(|word| item.haystack().contains(word))
            })
            .collect()
    }
}

impl Item {
    /// What a search looks through, in lower case.
    fn haystack(&self) -> String {
        let Some(info) = &self.info else {
            return String::new();
        };
        let mut parts: Vec<String> = Vec::new();
        for player in &info.players {
            parts.extend(player.name.clone());
            parts.extend(player.code.clone());
            parts.extend(
                player
                    .character
                    .and_then(tgg_app::replays::character)
                    .map(|fighter| fighter.name().to_owned()),
            );
        }
        parts.extend(
            info.stage
                .and_then(tgg_app::replays::stage_name)
                .map(str::to_owned),
        );
        parts.join(" ").to_lowercase()
    }
}
