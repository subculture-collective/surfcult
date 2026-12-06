//! `channels.toml`: the source of truth for channels, rules and breaks.
//!
//! [`Config::load`] parses the file and checks it. It reads no media and does
//! not look at the filesystem beyond the file itself; sources are resolved
//! against Jellyfin elsewhere.

mod duration;
pub mod edit;
mod raw;

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub use chrono_tz::Tz;
use serde::Deserialize;

pub use crate::input::KeyMap;
use crate::library::Plays;
pub use crate::player::Filter;
use crate::player::{DEFAULT_GLITCH_EVERY, DEFAULT_STANDBY_FILTERS};

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub timezone: Tz,
    pub channels: Vec<Channel>,
    pub pools: Vec<InterstitialPool>,
    pub display: Display,
    /// The interstitial pool the tuner draws tune-in clips from, the
    /// top-level `tune_in_pool` key ([`DEFAULT_TUNE_IN_POOL`] when it is not
    /// set). A pool named by the key must exist; the default need not.
    pub tune_in_pool: String,
    /// The optional `[keys]` table over the default keys.
    pub keys: KeyMap,
}

/// The tune-in pool's name when `tune_in_pool` is not set.
pub const DEFAULT_TUNE_IN_POOL: &str = "tune-in";

/// The optional `[display]` table: which display filters are on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Display {
    /// Filters on everything on screen: programs, clips, static and the
    /// stand-by card.
    pub filters: Vec<Filter>,
    /// Filters the stand-by card adds while it shows. One that is also in
    /// `filters` is applied once.
    pub standby_filters: Vec<Filter>,
    /// The mean time between two glitches of the stand-by card's text.
    pub glitch_every: Duration,
}

/// No global filters; the CRT shader and the glitch on the stand-by card,
/// glitching about every 20 seconds.
impl Default for Display {
    fn default() -> Self {
        Self {
            filters: Vec::new(),
            standby_filters: DEFAULT_STANDBY_FILTERS.to_vec(),
            glitch_every: DEFAULT_GLITCH_EVERY,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Channel {
    pub number: u32,
    pub name: String,
    pub plan: Plan,
    /// Programs start on this grid and gaps are filled.
    pub grid: Option<Duration>,
    pub breaks: Option<Breaks>,
    /// The clips placed between two programs.
    pub between: Option<Between>,
    /// Pool used to pad commercial breaks the break pools leave short when
    /// the `breaks.pad` pool has no clip, fill
    /// grid gaps and play the time a blocks channel has no block or default
    /// for.
    pub filler: Option<String>,
    /// The broadcast that ends each night and the time off the air after it.
    pub sign_off: Option<SignOff>,
    /// What the screen shows while a song plays. A channel with a picture
    /// plays songs and nothing else; a channel without one plays videos.
    pub picture: Option<Picture>,
}

impl Channel {
    /// Whether the channel plays songs or videos, from its `picture`.
    pub fn plays(&self) -> Plays {
        match self.picture {
            Some(_) => Plays::Songs,
            None => Plays::Videos,
        }
    }
}

/// A music channel's `picture` key: what is on screen while a song plays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Picture {
    /// The album cover with the artist, title and album.
    Cover,
    /// A picture MPV draws from the sound, with a now-playing line.
    Visualizer,
}

/// A channel's nightly sign-off: one clip that starts at `at_minute`, after
/// which the channel is off the air until `until_minute`.
///
/// Times are minutes after midnight (0 to 1439) in the config time zone. The
/// channel comes back on the air the next morning when `until_minute` is not
/// after `at_minute`, and the same day otherwise. The two are never equal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignOff {
    pub at_minute: u16,
    pub until_minute: u16,
    /// The interstitial pool the clip comes from.
    pub pool: String,
    /// A plain file name in `pool`. Without one, or when the pool has no
    /// such clip, the pool's first clip plays.
    pub clip: Option<String>,
}

/// What a channel plays: one source in one mode, time-of-day blocks that
/// each have their own, or a livestream.
#[derive(Debug, Clone, PartialEq)]
pub enum Plan {
    Fixed {
        /// One source, with weight 1, unless the mode is `weighted`.
        sources: Vec<WeightedSource>,
        mode: Mode,
    },
    /// Time-of-day blocks. Time no block covers plays `default` when there is
    /// one, and otherwise the channel's `filler` pool.
    Blocks {
        blocks: Vec<Block>,
        default: Option<Lineup>,
    },
    /// A livestream that streamlink opens, such as a Twitch channel. It has
    /// no schedule: the channel shows the stream while it is live.
    Live {
        /// An `http` or `https` URL.
        url: String,
        /// streamlink's list of stream names, best first, such as
        /// `1080p,720p,best` ([`DEFAULT_LIVE_QUALITY`] when not set).
        quality: String,
        /// What the channel does while the stream is offline.
        offline: Offline,
    },
}

/// A live channel's `quality` when it is not set.
pub const DEFAULT_LIVE_QUALITY: &str = "best";

/// What a live channel does while its stream is offline: the `offline` key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Offline {
    /// `card`: it shows the stand-by card with OFF AIR.
    #[default]
    Card,
    /// `hide`: Up, Down and the guide skip it. Its number still tunes it.
    Hide,
    /// `vods`: it plays the Twitch channel's recent past broadcasts, newest
    /// first, until the stream is live again.
    Vods,
}

impl Plan {
    /// The distinct sources the plan plays, in config order: the ones the
    /// caller resolves into program pools.
    pub fn sources(&self) -> Vec<&Source> {
        let all: Vec<&Source> = match self {
            Self::Fixed { sources, .. } => sources.iter().map(|entry| &entry.source).collect(),
            Self::Blocks { blocks, default } => blocks
                .iter()
                .flat_map(|block| &block.sources)
                .chain(default.iter().flat_map(|lineup| &lineup.sources))
                .map(|entry| &entry.source)
                .collect(),
            Self::Live { .. } => Vec::new(),
        };
        let mut distinct: Vec<&Source> = Vec::new();
        for source in all {
            if !distinct.contains(&source) {
                distinct.push(source);
            }
        }
        distinct
    }
}

/// A source and its share of the picks in a `weighted` lineup. A pick chooses
/// a source with probability proportional to its weight, a whole number of at
/// least 1, and then an item from that source. Every source of a lineup in
/// another mode has weight 1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WeightedSource {
    pub source: Source,
    pub weight: u32,
}

impl WeightedSource {
    /// A source with weight 1.
    pub fn new(source: Source) -> Self {
        Self { source, weight: 1 }
    }
}

/// The sources played in a mode: a blocks channel's `default`. There is
/// exactly one source unless the mode is `weighted`, which has one or more.
#[derive(Debug, Clone, PartialEq)]
pub struct Lineup {
    pub sources: Vec<WeightedSource>,
    pub mode: Mode,
}

/// Where a channel's items come from in Jellyfin.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    JellyfinLibrary(String),
    JellyfinCollection(String),
    JellyfinTag(String),
    JellyfinGenre(String),
    JellyfinSeries(String),
}

/// How items are ordered. A channel's `mode = "blocks"` is a [`Plan::Blocks`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Sequential,
    Shuffle,
    Weighted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Day {
    Mon,
    Tue,
    Wed,
    Thu,
    Fri,
    Sat,
    Sun,
}

/// A time-of-day window with its own sources and mode.
///
/// Times are minutes after midnight in the config time zone. `end_minute` may be
/// 1440 (24:00); a block does not wrap past midnight. `days` are the local
/// days the block starts on.
#[derive(Debug, Clone, PartialEq)]
pub struct Block {
    pub days: Vec<Day>,
    pub start_minute: u16,
    pub end_minute: u16,
    /// One source, with weight 1, unless the mode is `weighted`.
    pub sources: Vec<WeightedSource>,
    pub mode: Mode,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Breaks {
    pub every: Duration,
    pub length: Duration,
    /// What fills each break: its opening clip, the weighted pools and its
    /// closing clip.
    pub fill: Interlude,
    /// The pool of idents and slates that pads a break's shortfall before the
    /// channel's `filler` pool does.
    pub pad: Option<String>,
}

/// A channel's `between` key: what plays between two programs.
#[derive(Debug, Clone, PartialEq)]
pub struct Between {
    /// `None` places one clip from the pools; a length is filled like a
    /// break, padded like one.
    pub length: Option<Duration>,
    pub fill: Interlude,
}

/// The clips of one break or one `between`: one clip from `open`, clips
/// drawn from `pools` by weight, then one clip from `close`.
#[derive(Debug, Clone, PartialEq)]
pub struct Interlude {
    /// At least one pool, each named once. `pool = "ads"` is
    /// `pools = [{ pool = "ads" }]`.
    pub pools: Vec<WeightedPool>,
    pub open: Option<PoolUse>,
    pub close: Option<PoolUse>,
}

/// A pool and its share of the draws, a whole number of at least 1.
#[derive(Debug, Clone, PartialEq)]
pub struct WeightedPool {
    pub pool: PoolUse,
    pub weight: u32,
}

/// An interstitial pool named by a channel, with the settings of its
/// `[[interstitial_pool]]` copied in, so the channel alone says how its
/// clips are drawn and a change to a pool changes the channels that use it.
#[derive(Debug, Clone, PartialEq)]
pub struct PoolUse {
    pub name: String,
    pub kind: ClipKind,
    pub rotation: Rotation,
    pub repeat_after: Option<Duration>,
}

/// What a pool's clips are, its `kind` key. It decides the event kind they
/// are scheduled as: commercials and trailers are breaks, which show the
/// watermark; bumps, stingers and idents are idents, which do not; filler is
/// filler.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipKind {
    Commercial,
    Trailer,
    Bump,
    Stinger,
    Ident,
    Filler,
}

impl ClipKind {
    pub const ALL: [Self; 6] = [
        Self::Commercial,
        Self::Trailer,
        Self::Bump,
        Self::Stinger,
        Self::Ident,
        Self::Filler,
    ];

    /// The name `kind` takes in `channels.toml`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Commercial => "commercial",
            Self::Trailer => "trailer",
            Self::Bump => "bump",
            Self::Stinger => "stinger",
            Self::Ident => "ident",
            Self::Filler => "filler",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.name() == name)
    }
}

/// The order a pool's clips are drawn in when it fills breaks, its
/// `rotation` key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Rotation {
    /// Pool order, continuing after the channel's last break clip.
    #[default]
    Order,
    /// A new random order for each break, seeded from the channel and the
    /// break's start.
    Shuffle,
}

/// Where a pool's clips come from: its `path` or its `jellyfin` key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PoolSource {
    /// A directory of local files.
    Dir(PathBuf),
    /// A Jellyfin folder: a library name, then `/` and the folder names
    /// inside it, such as `Interstitials/commercials-90s`. A library name
    /// alone means the whole library.
    Jellyfin(String),
}

impl PoolSource {
    /// The local directory, for a `path` pool.
    pub fn dir(&self) -> Option<&Path> {
        match self {
            Self::Dir(dir) => Some(dir),
            Self::Jellyfin(_) => None,
        }
    }
}

impl fmt::Display for PoolSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Dir(dir) => write!(f, "{}", dir.display()),
            Self::Jellyfin(folder) => write!(f, "Jellyfin {folder}"),
        }
    }
}

/// A named set of short clips: a local directory or a Jellyfin folder.
#[derive(Debug, Clone, PartialEq)]
pub struct InterstitialPool {
    pub name: String,
    pub source: PoolSource,
    /// What the clips are. Without a `kind` key, `commercial` for a pool a
    /// channel's `breaks` draws from (`breaks.pool` or `breaks.pools`) and
    /// `filler` for any other.
    pub kind: ClipKind,
    /// The order the clips are drawn in when breaks or `between` draw from
    /// the pool.
    pub rotation: Rotation,
    /// On one channel, a clip from this pool is not drawn for a break or
    /// `between` again until this long after its last airing started. `None` sets no limit
    /// beyond once per break.
    pub repeat_after: Option<Duration>,
}

/// One thing wrong with the file, located by its TOML key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    /// For example `channel[1].mode`. Indexes count from zero.
    pub field: String,
    pub message: String,
}

#[derive(Debug)]
pub enum ConfigError {
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    /// The text is not valid TOML or has the wrong shape. The message carries
    /// the line and the key.
    Parse(String),
    Invalid(Vec<Problem>),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read { path, source } => write!(f, "cannot read {}: {source}", path.display()),
            Self::Parse(message) => f.write_str(message.trim_end()),
            Self::Invalid(problems) => {
                for (i, problem) in problems.iter().enumerate() {
                    if i > 0 {
                        writeln!(f)?;
                    }
                    write!(f, "{}: {}", problem.field, problem.message)?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for ConfigError {}

impl Config {
    /// Reads and checks a `channels.toml` file.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        Self::parse(&text)
    }

    /// Parses and checks `channels.toml` text.
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let raw: raw::RawConfig =
            toml::from_str(text).map_err(|e| ConfigError::Parse(e.to_string()))?;
        raw.into_config().map_err(ConfigError::Invalid)
    }
}

#[cfg(test)]
mod tests;
