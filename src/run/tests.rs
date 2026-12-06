//! The loop and the playback driver, driven by hand with a virtual clock: a
//! `FakePlayer` (wrapped so single programs, or all of them, can fail as a
//! Jellyfin error or outage would), a `FakeInput`, an in-memory `Store` whose library cache is the
//! media source, as in production, and clip pools scanned from a temporary
//! directory with a fake prober. Nothing sleeps, except to give a warming
//! thread time and in the ignored timing test, and nothing needs MPV,
//! Jellyfin or ffprobe.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use tempfile::TempDir;

use super::guide::{FILL_AFTER_MS, SCROLL_EVERY_MS};
use super::*;
use crate::clips::{ClipSource, ProbeError, Prober};
use crate::config::Tz;
use crate::input::FakeInput;
use crate::library::{
    AudioStream, Collection, LibraryChanges, MediaId, MediaItem, MediaKind, VideoStream,
};
use crate::live::{FakeFeeds, FakeStatuses, FakeVods, Feed, FeedCall, LiveStatus, Vod, VodAnswer};
use crate::overlay::{Banner, clock};
use crate::player::{
    Command, FakePlayer, FakeStreams, Overlay, Picture, PlayerError, Slate, Stream, VideoArea,
    VirtualClock,
};
use crate::store::{LibraryEntry, Substitution};
use crate::timeline::{Event, EventKind};

/// A local clip at `path`, as the player is given it.
fn file(path: impl Into<std::path::PathBuf>) -> ClipSource {
    ClipSource::File(path.into())
}

const T: i64 = 1_800_000_000_000;
const MIN: i64 = 60_000;
const TUNE_IN_MS: i64 = 1_200;

/// A `FakePlayer` whose programs in `broken` fail to load, as when Jellyfin
/// cannot play them, and whose programs all fail as unreachable while
/// `down` is set. Nothing is recorded for a failed command.
struct TestPlayer {
    fake: FakePlayer,
    broken: HashSet<MediaId>,
    down: bool,
}

impl TestPlayer {
    fn check(&self, media: &MediaId) -> Result<(), PlayerError> {
        if self.down {
            Err(PlayerError::unreachable("Jellyfin is unreachable"))
        } else if self.broken.contains(media) {
            Err(PlayerError::new(format!("Jellyfin cannot play {media}")))
        } else {
            Ok(())
        }
    }
}

impl Player for TestPlayer {
    fn show_static(&mut self) -> Result<(), PlayerError> {
        self.fake.show_static()
    }
    fn show_standby(&mut self) -> Result<(), PlayerError> {
        self.fake.show_standby()
    }
    fn show_slate(&mut self, slate: Slate) -> Result<(), PlayerError> {
        self.fake.show_slate(slate)
    }
    fn play_clip(&mut self, clip: &ClipSource) -> Result<(), PlayerError> {
        self.fake.play_clip(clip)
    }
    fn queue_program(
        &mut self,
        media: &MediaId,
        stream: &Stream,
        start_ms: u64,
    ) -> Result<(), PlayerError> {
        self.check(media)?;
        self.fake.queue_program(media, stream, start_ms)
    }
    fn play_program(
        &mut self,
        media: &MediaId,
        stream: &Stream,
        start_ms: u64,
    ) -> Result<(), PlayerError> {
        self.check(media)?;
        self.fake.play_program(media, stream, start_ms)
    }
    fn queue_clip(&mut self, clip: &ClipSource) -> Result<(), PlayerError> {
        self.fake.queue_clip(clip)
    }
    fn loop_clip(&mut self, clip: &ClipSource) -> Result<(), PlayerError> {
        self.fake.loop_clip(clip)
    }
    fn queue_looping_clip(&mut self, clip: &ClipSource) -> Result<(), PlayerError> {
        self.fake.queue_looping_clip(clip)
    }
    fn seek(&mut self, position_ms: u64) -> Result<(), PlayerError> {
        self.fake.seek(position_ms)
    }
    fn stop(&mut self) -> Result<(), PlayerError> {
        self.fake.stop()
    }
    fn show_overlay(&mut self, id: u8, overlay: &Overlay) -> Result<(), PlayerError> {
        self.fake.show_overlay(id, overlay)
    }
    fn clear_overlay(&mut self, id: u8) -> Result<(), PlayerError> {
        self.fake.clear_overlay(id)
    }
    fn show_banner(&mut self, banner: &Overlay) -> Result<(), PlayerError> {
        self.fake.show_banner(banner)
    }
    fn clear_banner(&mut self) -> Result<(), PlayerError> {
        self.fake.clear_banner()
    }
    fn set_video_area(&mut self, area: VideoArea) -> Result<(), PlayerError> {
        self.fake.set_video_area(area)
    }
    fn set_picture(&mut self, picture: Option<Picture>) -> Result<(), PlayerError> {
        self.fake.set_picture(picture)
    }
    fn show_overlay_rows(
        &mut self,
        id: u8,
        overlay: &Overlay,
        first_row: u32,
        rows: u32,
    ) -> Result<(), PlayerError> {
        self.fake.show_overlay_rows(id, overlay, first_row, rows)
    }
    fn scroll_overlay(&mut self, id: u8, first_row: u32, rows: u32) -> Result<(), PlayerError> {
        self.fake.scroll_overlay(id, first_row, rows)
    }
    fn poll_event(&mut self) -> Option<PlayerEvent> {
        self.fake.poll_event()
    }
}

/// Clip lengths by file name.
struct Lengths(HashMap<&'static str, u64>);

impl Prober for Lengths {
    fn duration(&self, path: &Path) -> Result<Duration, ProbeError> {
        let name = path.file_name().unwrap().to_str().unwrap();
        self.0
            .get(name)
            .map(|ms| Duration::from_millis(*ms))
            .ok_or_else(|| ProbeError::Unparseable(format!("{name} is not a test clip")))
    }
}

const CLIPS: [(&str, &str, u64); 5] = [
    ("tune", "tune.mp4", TUNE_IN_MS as u64),
    ("ads", "ad1.mp4", 30_000),
    ("ads", "ad2.mp4", 30_000),
    ("ads", "pad.mp4", 10_000),
    ("filler", "filler.mp4", 60_000),
];

fn item(id: &str, title: &str, codec: &str) -> MediaItem {
    let mut item = MediaItem::new(id, title, MediaKind::Movie, 60 * MIN as u64);
    item.video.push(VideoStream {
        codec: codec.into(),
        width: 1920,
        height: 1080,
        bit_depth: Some(8),
    });
    item.audio.push(AudioStream {
        codec: "aac".into(),
        channels: 2,
        language: None,
    });
    item
}

struct Rig {
    tv: Tv<TestPlayer, FakeInput>,
    store: Store,
    clock: VirtualClock,
    stops: Rc<Cell<usize>>,
    trusted: Rc<Cell<bool>>,
    _dir: TempDir,
}

impl Rig {
    /// Channels 7, 3 and 5 (in that config order), all playing the
    /// collection `Cartoons`, except that `five_source` replaces channel 5's
    /// source. The library has `show` and `movie` (direct play) and `tc`
    /// (a transcode); `Cartoons` holds `show`. The clock is trusted, so
    /// startup extends the schedules written before it.
    fn new() -> Self {
        Self::with_five("jellyfin_collection = \"Cartoons\"")
    }

    fn with_five(five_source: &str) -> Self {
        Self::build(five_source, false, "")
    }

    /// As [`Rig::new`], with channel 3 a music channel with `picture`. The
    /// library also has `song`, on album `alb`, and `single`, on none.
    fn music(picture: &str) -> Self {
        Self::build(
            "jellyfin_collection = \"Cartoons\"",
            false,
            &format!("picture = \"{picture}\""),
        )
    }

    /// As [`Rig::new`], with the SCTV watermark on.
    fn watermarked() -> Self {
        Self::build("jellyfin_collection = \"Cartoons\"", true, "")
    }

    /// As [`Rig::new`], with the clips probed on a background thread as
    /// `surfcult run` does, so no pool has clips at startup.
    fn probing_in_background() -> Self {
        Self::build_with("jellyfin_collection = \"Cartoons\"", false, "", true, "")
    }

    /// As [`Rig::new`], with live channel 9 on `https://twitch.tv/nine` at
    /// `720p,best`, whose feeds the returned [`FakeFeeds`] steers.
    fn live() -> (Self, FakeFeeds) {
        Self::live_with("")
    }

    /// As [`Rig::live`], with `extra` keys on channel 9.
    fn live_with(extra: &str) -> (Self, FakeFeeds) {
        let mut rig = Self::build_with(
            "jellyfin_collection = \"Cartoons\"",
            false,
            "",
            false,
            &format!(
                "[[channel]]\nnumber = 9\nname = \"NINE\"\nlive = \"https://twitch.tv/nine\"\nquality = \"720p,best\"\n{extra}"
            ),
        );
        let feeds = FakeFeeds::new();
        rig.tv.set_feeds(Box::new(feeds.clone()));
        (rig, feeds)
    }

    fn build(five_source: &str, watermark: bool, three_extra: &str) -> Self {
        Self::build_with(five_source, watermark, three_extra, false, "")
    }

    fn build_with(
        five_source: &str,
        watermark: bool,
        three_extra: &str,
        background: bool,
        more_channels: &str,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        for (pool, file, _) in CLIPS {
            let pool = dir.path().join(pool);
            std::fs::create_dir_all(&pool).unwrap();
            std::fs::write(pool.join(file), b"clip").unwrap();
        }
        let root = dir.path().display();
        let text = format!(
            r#"
            timezone = "UTC"
            tune_in_pool = "tune"
            [[channel]]
            number = 7
            name = "SEVEN"
            source = {{ jellyfin_collection = "Cartoons" }}
            mode = "sequential"
            filler = "filler"
            [[channel]]
            number = 3
            name = "THREE"
            source = {{ jellyfin_collection = "Cartoons" }}
            mode = "sequential"
            {three_extra}
            [[channel]]
            number = 5
            name = "FIVE"
            source = {{ {five_source} }}
            mode = "sequential"
            {more_channels}
            [[interstitial_pool]]
            name = "tune"
            path = "{root}/tune"
            [[interstitial_pool]]
            name = "ads"
            path = "{root}/ads"
            [[interstitial_pool]]
            name = "filler"
            path = "{root}/filler"
            "#
        );
        let config = Config::parse(&text).unwrap();
        let mut lengths = Lengths(CLIPS.iter().map(|(_, f, ms)| (*f, *ms)).collect());
        // A clip no pool has at startup, for tests that add it later.
        lengths.0.insert("late.mp4", 20_000);
        let clips = if background {
            ClipLibrary::start(&config.pools, lengths, Vec::new(), 1)
        } else {
            ClipLibrary::scan(&config.pools, lengths)
        };
        // A Jellyfin pool is not synced yet; every local clip is readable.
        assert_eq!(
            clips
                .issues()
                .filter(|issue| !matches!(issue.kind, crate::clips::IssueKind::Jellyfin(_)))
                .count(),
            0
        );

        let mut store = Store::open_in_memory().unwrap();
        let entries: Vec<LibraryEntry> = [
            item("show", "The Show", "hevc"),
            item("movie", "The Movie", "h264"),
            item("tc", "Transcoded", "av1"),
            MediaItem {
                artists: vec!["The Band".into()],
                album: Some("The Record".into()),
                album_id: Some(MediaId::new("alb")),
                ..MediaItem::new("song", "The Song", MediaKind::Song, 4 * MIN as u64)
            },
            MediaItem::new("single", "The Single", MediaKind::Song, 3 * MIN as u64),
        ]
        .into_iter()
        .map(|item| LibraryEntry { item, path: None })
        .collect();
        let cartoons = Collection {
            name: "Cartoons".into(),
            members: vec![MediaId::new("show")],
        };
        store.replace_library(&entries, &[cartoons], 0).unwrap();

        let clock = VirtualClock::new(T);
        let player = TestPlayer {
            fake: FakePlayer::new(clock.clone()),
            broken: HashSet::new(),
            down: false,
        };
        // Each stream lookup takes 500 ms.
        let streams = FakeStreams::new(clock.clone());
        let stops = streams.stops();
        let trusted = Rc::new(Cell::new(true));
        let trust = trusted.clone();
        let tv = Tv::new(
            config,
            player,
            FakeInput::new(),
            clips,
            Box::new(streams),
            Box::new(move || trust.get()),
            Settings {
                watermark,
                // The pass has its own tests; in a debug build it is slow.
                crt: Crt::Off,
                ..Settings::default()
            },
        );
        Self {
            tv,
            store,
            clock,
            stops,
            trusted,
            _dir: dir,
        }
    }

    /// Moves the store to a database file in the rig's directory, with the
    /// same library, its small writes deferred as `surfcult run` has them,
    /// and returns the file's path for a second connection.
    fn move_to_file(&mut self) -> std::path::PathBuf {
        let path = self._dir.path().join("tv.db");
        let mut file = Store::open(&path).unwrap();
        let entries = self.store.library_items().unwrap();
        let collections = self.store.library_collections().unwrap();
        file.replace_library(&entries, &collections, 0).unwrap();
        file.defer_busy_writes().unwrap();
        self.store = file;
        path
    }

    /// The canonical path of a test clip, which is its media id.
    fn clip(&self, file: &str) -> String {
        let pool = CLIPS.iter().find(|(_, f, _)| *f == file).unwrap().0;
        let path = self._dir.path().join(pool).join(file);
        path.canonicalize().unwrap().to_str().unwrap().to_string()
    }

    fn write(&mut self, channel: u32, events: &[Event]) {
        self.store.write_events(channel, events).unwrap();
    }

    fn start(&mut self) {
        self.clock.set(T);
        self.tv.start(T, &mut self.store);
    }

    fn step(&mut self, at_ms: i64) {
        self.clock.set(at_ms);
        self.tv.step(at_ms, &mut self.store);
    }

    fn press(&mut self, key: Key, at_ms: i64) {
        self.tv.input_mut().push(key);
        self.step(at_ms);
    }

    fn fake(&mut self) -> &mut FakePlayer {
        &mut self.tv.player_mut().fake
    }

    fn commands(&self) -> Vec<Command> {
        self.tv.player().fake.commands()
    }

    /// The commands since the last call.
    fn take(&mut self) -> Vec<Command> {
        let commands = self.commands();
        self.fake().clear();
        commands
    }

    /// Runs the tune-in sequence that began with a key press (or the start)
    /// at `pressed_ms`: static for 0.5 s, the 1.2 s clip, then the program
    /// reports its start at the position it was queued at. Returns the
    /// commands from the clip on, through the banner.
    fn go_live(&mut self, pressed_ms: i64) -> Vec<Command> {
        let clip_at = pressed_ms + 500;
        self.step(clip_at);
        let queued = self.commands().into_iter().find_map(|c| match c {
            Command::QueueProgram { start_ms, .. } => Some(start_ms),
            _ => None,
        });
        let ends = clip_at + TUNE_IN_MS;
        self.fake().clip_ended();
        if let Some(start_ms) = queued {
            self.fake().program_started(start_ms);
        }
        self.step(ends);
        self.take()
    }

    fn history(&self, channel: u32) -> Vec<(String, i64, String)> {
        let mut rows: Vec<_> = self
            .store
            .playback_history(channel, 100)
            .unwrap()
            .into_iter()
            .map(|r| (r.media_id.to_string(), r.started_at_ms, r.outcome))
            .collect();
        rows.reverse();
        rows
    }
}

fn event(start_ms: i64, end_ms: i64, media: &str, offset_ms: u64, kind: EventKind) -> Event {
    Event {
        start_ms,
        end_ms,
        media_id: MediaId::new(media),
        media_offset_ms: offset_ms,
        media_duration_ms: 60 * MIN as u64,
        kind,
    }
}

fn program(start_ms: i64, end_ms: i64, media: &str, offset_ms: u64) -> Event {
    event(start_ms, end_ms, media, offset_ms, EventKind::Program)
}

fn queue(media: &str, start_ms: i64) -> Command {
    Command::QueueProgram {
        media_id: MediaId::new(media),
        start_ms: u64::try_from(start_ms).unwrap(),
    }
}

fn play(media: &str, start_ms: i64) -> Command {
    Command::PlayProgram {
        media_id: MediaId::new(media),
        start_ms: u64::try_from(start_ms).unwrap(),
    }
}

/// A program on every channel from 10 minutes before `T` for an hour.
fn hour_everywhere(rig: &mut Rig) {
    for n in [3, 5, 7] {
        rig.write(n, &[program(T - 10 * MIN, T + 50 * MIN, "show", 0)]);
    }
}

/// The banners `commands` showed. The player gets only pixels, so what a
/// banner said comes from the TV, which keeps the last one; `commands` may
/// show one at most.
fn banners(rig: &Rig, commands: &[Command]) -> Vec<Banner> {
    let shown = commands
        .iter()
        .filter(|c| **c == Command::ShowBanner)
        .count();
    assert!(shown <= 1, "{commands:?}");
    rig.tv
        .banner_shown()
        .cloned()
        .into_iter()
        .take(shown)
        .collect()
}

#[test]
fn up_and_down_wrap_around_the_channel_numbers_in_order() {
    let mut rig = Rig::new();
    hour_everywhere(&mut rig);
    rig.start();
    // The lowest number first, whatever the config order.
    assert_eq!(rig.tv.channel(), Some(3));
    let mut seen = Vec::new();
    for (i, key) in [
        Key::Next,
        Key::Next,
        Key::Next,
        Key::Previous,
        Key::Previous,
    ]
    .into_iter()
    .enumerate()
    {
        rig.press(key, T + 10_000 * (i as i64 + 1));
        seen.push(rig.tv.channel().unwrap());
    }
    assert_eq!(seen, [5, 7, 3, 7, 5]);
    // Every change starts with static.
    let statics = rig
        .commands()
        .iter()
        .filter(|c| **c == Command::ShowStatic)
        .count();
    assert_eq!(statics, 6);
}

#[test]
fn the_neighbouring_channels_direct_play_streams_are_fetched_ahead_so_up_and_down_skip_the_wait() {
    let mut rig = Rig::new();
    rig.write(3, &[program(T - 10 * MIN, T + 50 * MIN, "show", 0)]);
    rig.write(5, &[program(T - 10 * MIN, T + 50 * MIN, "movie", 0)]);
    rig.write(7, &[program(T - 10 * MIN, T + 50 * MIN, "tc", 0)]);
    rig.start();
    rig.go_live(T);
    rig.step(T + 5_000);
    rig.take();
    // Channel 5's movie direct-plays and was asked for on landing: the clip
    // follows static in the same step.
    rig.press(Key::Next, T + 10_000);
    let commands = rig.take();
    assert_eq!(commands[0], Command::ShowStatic);
    assert!(matches!(commands[1], Command::PlayClip(_)), "{commands:?}");
    rig.go_live(T + 9_500);
    rig.step(T + 15_000);
    rig.take();
    // Channel 7's transcode was not asked for ahead: static stays up while
    // it is looked up.
    rig.press(Key::Next, T + 20_000);
    assert_eq!(rig.take(), [Command::ShowStatic]);
    rig.step(T + 20_500);
    assert!(matches!(rig.take()[0], Command::PlayClip(_)));
}

#[test]
fn a_tune_shows_static_a_tune_in_clip_the_program_at_its_live_position_and_the_banner() {
    let mut rig = Rig::new();
    hour_everywhere(&mut rig);
    rig.start();
    assert_eq!(rig.take(), [Command::ShowStandby, Command::ShowStatic]);
    let live = rig.go_live(T);
    let tune_in = Path::new(&rig.clip("tune.mp4")).to_path_buf();
    // Queued for the moment the clip ends: 10 minutes into the program, plus
    // the static and the clip.
    let at_clip_end = 10 * MIN + 500 + TUNE_IN_MS;
    assert_eq!(
        live,
        [
            Command::PlayClip(tune_in.into()),
            queue("show", at_clip_end),
            Command::ShowBanner,
        ]
    );
    assert_eq!(
        rig.tv.banner_shown(),
        Some(&Banner {
            number: 3,
            name: "THREE".into(),
            title: "The Show".into(),
            times: format!(
                "{}–{}",
                clock(T - 10 * MIN, Tz::UTC),
                clock(T + 50 * MIN, Tz::UTC)
            ),
            clock: clock(T + 500 + TUNE_IN_MS, Tz::UTC),
            next: format!("NEXT {} The Show", clock(T + 50 * MIN, Tz::UTC)),
        })
    );
    assert_eq!(
        rig.history(3),
        [("show".into(), T + 500 + TUNE_IN_MS, "played".into())]
    );
}

#[test]
fn the_banner_clears_after_its_timeout_and_ok_shows_it_again() {
    let mut rig = Rig::new();
    hour_everywhere(&mut rig);
    rig.start();
    rig.go_live(T);
    let shown = T + 500 + TUNE_IN_MS;
    rig.step(shown + 4_999);
    assert_eq!(rig.take(), []);
    rig.step(shown + 5_000);
    assert_eq!(rig.take(), [Command::ClearBanner]);
    rig.press(Key::Banner, shown + 20_000);
    let again = rig.take();
    assert_eq!(banners(&rig, &again).len(), 1);
    rig.step(shown + 25_000);
    assert_eq!(rig.take(), [Command::ClearBanner]);
}

#[test]
fn switching_away_and_back_resumes_at_the_live_position() {
    let mut rig = Rig::new();
    hour_everywhere(&mut rig);
    rig.start();
    rig.go_live(T);
    rig.press(Key::Next, T + MIN);
    rig.go_live(T + MIN);
    rig.press(Key::Previous, T + 5 * MIN);
    let back = rig.go_live(T + 5 * MIN);
    // Fifteen minutes in (plus the clip), not where the viewer left and not
    // from the start. Channel 3 is next to channel 5 and its stream was
    // fetched ahead, so the clip followed static at once.
    assert!(
        back.contains(&queue("show", 15 * MIN + TUNE_IN_MS)),
        "{back:?}"
    );
    // Each channel change stopped the streams of the program before it.
    assert!(rig.stops.get() >= 3);
}

/// `show` 11 minutes from `T - 10 min`, two 30 s ads, then `show` again
/// from 11 minutes in.
fn cut_by_a_break(rig: &mut Rig) -> Vec<Event> {
    let (ad1, ad2) = (rig.clip("ad1.mp4"), rig.clip("ad2.mp4"));
    let events = vec![
        program(T - 10 * MIN, T + MIN, "show", 0),
        event(T + MIN, T + MIN + 30_000, &ad1, 0, EventKind::Break),
        event(T + MIN + 30_000, T + 2 * MIN, &ad2, 0, EventKind::Break),
        program(T + 2 * MIN, T + 10 * MIN, "show", 11 * MIN as u64),
    ];
    rig.write(3, &events);
    events
}

#[test]
fn clips_of_a_synced_jellyfin_pool_play_and_queue_by_their_ids() {
    let mut rig = Rig::build_with(
        "jellyfin_collection = \"Cartoons\"",
        false,
        "",
        false,
        "[[interstitial_pool]]\nname = \"jf\"\njellyfin = \"Interstitials/ads\"",
    );
    let jf = |id: &str| crate::clips::JellyfinItem {
        id: MediaId::new(id),
        name: format!("/interstitials/ads/{id}.mp4"),
        duration: Some(Duration::from_secs(30)),
    };
    let entries = rig.store.library_items().unwrap();
    let collections = rig.store.library_collections().unwrap();
    let folder = crate::clips::JellyfinFolder {
        folder: "Interstitials/ads".into(),
        problem: None,
        items: vec![jf("jf1"), jf("jf2")],
    };
    rig.store
        .replace_library_and_clips(&entries, &collections, &[folder], 0)
        .unwrap();
    // What the loop does when the upkeep reports a written sync.
    rig.tv.reload_jellyfin_clips(&mut rig.store);
    assert_eq!(rig.tv.clips.pool("jf").unwrap().clips().len(), 2);

    rig.write(
        3,
        &[
            program(T - 10 * MIN, T + MIN, "show", 0),
            event(T + MIN, T + MIN + 30_000, "jf1", 0, EventKind::Break),
            event(T + MIN + 30_000, T + 2 * MIN, "jf2", 0, EventKind::Break),
            program(T + 2 * MIN, T + 10 * MIN, "show", 11 * MIN as u64),
        ],
    );
    rig.start();
    rig.go_live(T);
    rig.step(T + MIN - 1);
    rig.take();
    rig.step(T + MIN);
    let jellyfin = |id: &str| ClipSource::Jellyfin(MediaId::new(id));
    assert_eq!(
        rig.take(),
        [
            Command::PlayClip(jellyfin("jf1")),
            Command::QueueClip(jellyfin("jf2"))
        ]
    );
}

#[test]
fn a_program_cut_by_breaks_plays_its_segments_and_break_clips_in_order() {
    let mut rig = Rig::new();
    cut_by_a_break(&mut rig);
    rig.start();
    rig.go_live(T);
    let (ad1, ad2) = (rig.clip("ad1.mp4"), rig.clip("ad2.mp4"));
    rig.step(T + MIN - 1);
    assert_eq!(rig.take(), [Command::ClearBanner]);
    // The program is cut at the break; the second ad is queued behind the
    // first, which ends exactly at its event's end.
    rig.step(T + MIN);
    assert_eq!(
        rig.take(),
        [
            Command::PlayClip(file(ad1.clone())),
            Command::QueueClip(file(ad2.clone()))
        ]
    );
    // MPV moves on by itself: nothing at the boundary except queueing the
    // rest of the program behind the second ad, at the next segment's offset.
    rig.step(T + MIN + 30_000);
    assert_eq!(rig.take(), [queue("show", 11 * MIN)]);
    rig.step(T + 2 * MIN);
    assert_eq!(rig.take(), []);
    // It started 2 s late, so it seeks once to the live position.
    rig.fake().program_started(11 * MIN as u64);
    rig.step(T + 2 * MIN + 2_000);
    assert_eq!(rig.take(), [Command::Seek(11 * MIN as u64 + 2_000)]);
    let played: Vec<_> = rig
        .history(3)
        .into_iter()
        .map(|(m, at, _)| (m, at))
        .collect();
    assert_eq!(
        played,
        [
            ("show".into(), T + 500 + TUNE_IN_MS),
            (ad1, T + MIN),
            (ad2, T + MIN + 30_000),
            ("show".into(), T + 2 * MIN),
        ]
    );
}

#[test]
fn a_pad_longer_than_its_clip_loops_the_clip_until_the_next_event() {
    let mut rig = Rig::new();
    let (ad1, ad2) = (rig.clip("ad1.mp4"), rig.clip("ad2.mp4"));
    // Both clips are 30 s. The break's pad repeats ad2 for 90 s, and a
    // second pad, on its own, repeats ad1 for 2 minutes.
    rig.write(
        3,
        &[
            program(T - 10 * MIN, T + MIN, "show", 0),
            event(T + MIN, T + MIN + 30_000, &ad1, 0, EventKind::Break),
            event(T + MIN + 30_000, T + 3 * MIN, &ad2, 0, EventKind::Ident),
            program(T + 3 * MIN, T + 10 * MIN, "show", 11 * MIN as u64),
            event(T + 10 * MIN, T + 12 * MIN, &ad1, 0, EventKind::Ident),
            program(T + 12 * MIN, T + 20 * MIN, "show", 18 * MIN as u64),
        ],
    );
    rig.start();
    rig.go_live(T);
    rig.step(T + MIN - 1);
    rig.take();
    // The pad is queued to loop, so MPV never runs out of it.
    rig.step(T + MIN);
    assert_eq!(
        rig.take(),
        [
            Command::PlayClip(file(ad1.clone())),
            Command::QueueLoopingClip(file(ad2.clone()))
        ]
    );
    // Nothing is queued behind a looping clip: the program replaces it.
    rig.step(T + MIN + 30_000);
    assert_eq!(rig.take(), []);
    rig.step(T + 3 * MIN);
    assert_eq!(rig.take(), [play("show", 11 * MIN)]);
    rig.step(T + 10 * MIN);
    assert_eq!(rig.take(), [Command::LoopClip(file(ad1))]);
    rig.step(T + 12 * MIN);
    assert_eq!(rig.take(), [play("show", 18 * MIN)]);
}

#[test]
fn a_late_loop_replaces_a_stale_queue_with_what_is_on_now() {
    let mut rig = Rig::new();
    cut_by_a_break(&mut rig);
    rig.start();
    rig.go_live(T);
    rig.step(T + MIN);
    rig.take();
    // The loop stalled (a watchdog restart blocks for seconds) past the
    // second ad and the queue behind it: the program is played where it is now.
    rig.step(T + 2 * MIN + 3_000);
    let commands = rig.take();
    assert_eq!(commands, [play("show", 11 * MIN + 3_000)]);
}

#[test]
fn a_gap_shows_the_card_and_the_next_program_starts_on_time() {
    let mut rig = Rig::new();
    rig.write(
        3,
        &[
            program(T - 10 * MIN, T + MIN, "show", 0),
            program(T + 5 * MIN, T + 50 * MIN, "movie", 0),
            program(T + 50 * MIN, T + 55 * MIN, "show", 0),
            program(T + 60 * MIN, T + 90 * MIN, "tc", 0),
        ],
    );
    rig.start();
    rig.go_live(T);
    rig.step(T + 30_000);
    rig.take();
    rig.step(T + MIN);
    assert_eq!(rig.take(), [Command::ShowStandby]);
    // A direct-play program is started its start-up time (1 s) early, at
    // its first frame, so it is on screen when its event starts.
    rig.step(T + 5 * MIN - 1_001);
    assert_eq!(rig.take(), []);
    rig.step(T + 5 * MIN - 1_000);
    assert_eq!(rig.take(), [play("movie", 0)]);
    rig.step(T + 5 * MIN);
    assert_eq!(rig.take(), []);
    // Program to program replaces at the boundary.
    rig.step(T + 50 * MIN);
    assert_eq!(rig.take(), [play("show", 0)]);
    rig.step(T + 55 * MIN);
    assert_eq!(rig.take(), [Command::ShowStandby]);
    // A transcode gets 7 s.
    rig.step(T + 60 * MIN - 7_000);
    assert_eq!(rig.take(), [play("tc", 0)]);
}

#[test]
fn a_tune_into_a_gap_shows_the_card_with_off_the_air_and_follows_on() {
    let mut rig = Rig::new();
    rig.write(3, &[program(T + 5 * MIN, T + 50 * MIN, "movie", 0)]);
    rig.start();
    // There is nothing to look up, so the card follows static at once.
    assert_eq!(rig.take().last(), Some(&Command::ShowStandby));
    rig.step(T + 500);
    let commands = rig.take();
    assert_eq!(
        banners(&rig, &commands),
        [Banner {
            number: 3,
            name: "THREE".into(),
            title: "OFF THE AIR".into(),
            times: format!("BACK AT {}", clock(T + 5 * MIN, Tz::UTC)),
            clock: clock(T + 500, Tz::UTC),
            next: String::new(),
        }]
    );
    rig.step(T + 10_000);
    assert_eq!(rig.take(), [Command::ClearBanner]);
    rig.step(T + 5 * MIN - 1_000);
    assert_eq!(rig.take(), [play("movie", 0)]);
}

#[test]
fn an_unplayable_program_without_filler_shows_the_card_and_the_loop_goes_on() {
    let mut rig = Rig::new();
    rig.write(
        3,
        &[
            program(T - 10 * MIN, T + MIN, "show", 0),
            program(T + MIN, T + 2 * MIN, "tc", 0),
            program(T + 2 * MIN, T + 3 * MIN, "movie", 0),
        ],
    );
    hour_on(&mut rig, 5);
    rig.tv.player_mut().broken.insert(MediaId::new("tc"));
    rig.start();
    rig.go_live(T);
    rig.step(T + 30_000);
    rig.take();
    rig.step(T + MIN);
    assert_eq!(rig.take(), [Command::ShowStandby]);
    assert_eq!(rig.history(3)[1], ("tc".into(), T + MIN, "failed".into()));
    let substitution = Substitution {
        channel: 3,
        media_id: MediaId::new("tc"),
        scheduled_ms: T + MIN,
        replacement: None,
    };
    assert_eq!(rig.store.substitutions(3).unwrap(), [substitution]);
    // The next event plays as usual, and keys still work.
    rig.step(T + 2 * MIN);
    assert_eq!(rig.take(), [play("movie", 0)]);
    rig.press(Key::Next, T + 2 * MIN + 10_000);
    assert_eq!(rig.take()[0], Command::ShowStatic);
}

fn hour_on(rig: &mut Rig, channel: u32) {
    rig.write(channel, &[program(T - 10 * MIN, T + 50 * MIN, "show", 0)]);
}

#[test]
fn a_tune_the_player_refuses_shows_the_card_and_tries_the_program_without_a_clip() {
    let mut rig = Rig::new();
    hour_everywhere(&mut rig);
    rig.tv.player_mut().broken.insert(MediaId::new("show"));
    rig.start();
    rig.take();
    rig.step(T + 500);
    let commands = rig.take();
    // The tuner played the clip, then could not queue the program: the loop
    // shows the card, the driver tries the program once more, fails again
    // and leaves the card up until the event ends.
    assert_eq!(
        commands[..3],
        [
            Command::PlayClip(file(rig.clip("tune.mp4"))),
            Command::ShowStandby,
            Command::ShowStandby,
        ]
    );
    assert_eq!(banners(&rig, &commands).len(), 1);
    rig.press(Key::Next, T + 10_000);
    assert_eq!(rig.tv.channel(), Some(5));
}

#[test]
fn a_restarted_player_tunes_again_and_shows_the_banner_again() {
    let mut rig = Rig::new();
    hour_everywhere(&mut rig);
    rig.start();
    rig.go_live(T);
    rig.fake().restarted();
    rig.step(T + MIN);
    assert_eq!(rig.commands()[0], Command::ShowStatic);
    let live = rig.go_live(T + MIN);
    assert_eq!(banners(&rig, &live).len(), 1);
}

#[test]
fn startup_skips_a_channel_whose_source_cannot_be_resolved() {
    let mut rig = Rig::with_five("jellyfin_series = \"Not In The Library\"");
    rig.trusted.set(true);
    rig.start();
    assert!(rig.store.schedule_end_ms(3).unwrap().is_some());
    assert!(rig.store.schedule_end_ms(7).unwrap().is_some());
    assert_eq!(rig.store.schedule_end_ms(5).unwrap(), None);
    // Channel 3 plays; channel 5 shows the card; channel 7 plays.
    let live = rig.go_live(T);
    assert!(
        live.iter()
            .any(|c| matches!(c, Command::QueueProgram { .. }))
    );
    rig.press(Key::Next, T + MIN);
    rig.step(T + MIN + 500);
    let five = rig.take();
    assert_eq!(five[1], Command::ShowStandby, "{five:?}");
    assert_eq!(banners(&rig, &five)[0].title, "NO SCHEDULE");
    rig.press(Key::Next, T + 2 * MIN);
    let seven = rig.go_live(T + 2 * MIN);
    assert!(
        seven
            .iter()
            .any(|c| matches!(c, Command::QueueProgram { .. }))
    );
}

#[test]
fn an_untrusted_clock_shows_the_slate_and_writes_nothing_until_it_is_trusted() {
    let mut rig = Rig::new();
    // Events stored before a reboot are not played at an untrusted time.
    hour_everywhere(&mut rig);
    rig.trusted.set(false);
    rig.start();
    assert_eq!(rig.take(), [Command::ShowSlate(Slate::ClockNotSet)]);
    let stored = rig.store.schedule_end_ms(3).unwrap();
    // Channel keys do nothing; the minute's check finds it still untrusted.
    rig.press(Key::Next, T + 10_000);
    rig.step(T + MIN);
    assert_eq!(rig.take(), []);
    assert_eq!(rig.tv.channel(), None);
    assert_eq!(rig.store.schedule_end_ms(3).unwrap(), stored);
    // A restarted player gets the slate back.
    rig.fake().restarted();
    rig.step(T + MIN + 10_000);
    assert_eq!(rig.take(), [Command::ShowSlate(Slate::ClockNotSet)]);
    // The clock synchronizes: the next check writes the schedules and tunes
    // the lowest channel.
    rig.trusted.set(true);
    rig.step(T + 2 * MIN);
    assert!(rig.store.schedule_end_ms(3).unwrap() > stored);
    assert_eq!(rig.take(), [Command::ShowStatic]);
    assert_eq!(rig.tv.channel(), Some(3));
    let live = rig.go_live(T + 2 * MIN);
    assert!(live.contains(&queue("show", 12 * MIN + 500 + TUNE_IN_MS)));
}

/// Tunes channel 7, which has the filler pool, with `events` on it, and
/// goes live on its first program.
fn on_seven(rig: &mut Rig, events: &[Event]) {
    rig.write(3, &[program(T - 10 * MIN, T + 50 * MIN, "show", 0)]);
    rig.write(7, events);
    rig.start();
    rig.go_live(T);
    rig.press(Key::Previous, T + 10_000);
    rig.go_live(T + 10_000);
    assert_eq!(rig.tv.channel(), Some(7));
    rig.step(T + 30_000);
    rig.take();
}

#[test]
fn an_unplayable_program_is_replaced_by_filler_and_the_next_item_plays() {
    let mut rig = Rig::new();
    on_seven(
        &mut rig,
        &[
            program(T - 10 * MIN, T + MIN, "show", 0),
            program(T + MIN, T + 3 * MIN + 30_000, "tc", 0),
            program(T + 3 * MIN + 30_000, T + 5 * MIN, "movie", 0),
        ],
    );
    rig.tv.player_mut().broken.insert(MediaId::new("tc"));
    let filler = rig.clip("filler.mp4");
    // Jellyfin refuses `tc`: its time is filled with the 60 s filler clip,
    // whole, then cut at the event's end.
    rig.step(T + MIN);
    assert_eq!(
        rig.take(),
        [
            Command::PlayClip(file(filler.clone())),
            Command::QueueClip(file(filler.clone()))
        ]
    );
    rig.step(T + 2 * MIN);
    assert_eq!(rig.take(), [Command::QueueClip(file(filler.clone()))]);
    rig.step(T + 3 * MIN);
    assert_eq!(rig.take(), []);
    rig.step(T + 3 * MIN + 30_000);
    assert_eq!(rig.take(), [play("movie", 0)]);
    let history = rig.history(7);
    assert_eq!(history[1], ("tc".into(), T + MIN, "failed".into()));
    assert_eq!(history[2], (filler.clone(), T + MIN, "played".into()));
    assert_eq!(
        rig.store.substitutions(7).unwrap(),
        [Substitution {
            channel: 7,
            media_id: MediaId::new("tc"),
            scheduled_ms: T + MIN,
            replacement: Some(MediaId::new(filler)),
        }]
    );
}

#[test]
fn a_program_that_fails_twice_on_screen_is_replaced_by_filler() {
    let mut rig = Rig::new();
    on_seven(
        &mut rig,
        &[
            program(T - 10 * MIN, T + MIN, "show", 0),
            program(T + MIN, T + 3 * MIN, "movie", 0),
        ],
    );
    rig.step(T + MIN);
    assert_eq!(rig.take(), [play("movie", 0)]);
    // The stream breaks off: it is tried once more at the live position.
    rig.fake().failed();
    rig.step(T + MIN + 5_000);
    assert_eq!(rig.take(), [play("movie", 5_000)]);
    // It fails again, so filler takes the rest of its time.
    rig.fake().failed();
    rig.step(T + MIN + 6_000);
    let filler = rig.clip("filler.mp4");
    assert_eq!(rig.take(), [Command::PlayClip(file(filler))]);
    assert_eq!(rig.store.substitutions(7).unwrap().len(), 1);
    // Reading the schedule again does not try it again.
    rig.tv.synced(
        T + MIN + 7_000,
        &mut rig.store,
        Ok(SyncReport {
            items: 3,
            collections: 1,
            skipped: 0,
            changes: LibraryChanges::default(),
            written: true,
        }),
    );
    rig.step(T + MIN + 7_020);
    assert_eq!(rig.take(), []);
}

#[test]
fn with_jellyfin_unreachable_the_slate_shows_clips_play_and_programs_come_back() {
    let mut rig = Rig::new();
    let ad1 = rig.clip("ad1.mp4");
    on_seven(
        &mut rig,
        &[
            program(T - 10 * MIN, T + MIN, "show", 0),
            program(T + MIN, T + 4 * MIN, "movie", 0),
            event(T + 4 * MIN, T + 4 * MIN + 30_000, &ad1, 0, EventKind::Break),
            program(T + 4 * MIN + 30_000, T + 10 * MIN, "movie", 3 * MIN as u64),
        ],
    );
    rig.tv.player_mut().down = true;
    rig.step(T + MIN);
    assert_eq!(
        rig.take(),
        [Command::ShowSlate(Slate::TechnicalDifficulties)]
    );
    // A minute later it is tried again, quietly; still down.
    rig.step(T + 2 * MIN);
    assert_eq!(rig.take(), []);
    // The break's clip is local and plays.
    rig.step(T + 4 * MIN);
    assert_eq!(rig.take(), [Command::PlayClip(file(ad1.clone()))]);
    rig.step(T + 4 * MIN + 30_000);
    assert_eq!(
        rig.take(),
        [Command::ShowSlate(Slate::TechnicalDifficulties)]
    );
    // Jellyfin is back: the next retry looks the program up in the
    // background, the slate staying up meanwhile, and plays it at its live
    // position.
    rig.tv.player_mut().down = false;
    rig.step(T + 5 * MIN + 30_000);
    assert_eq!(rig.take(), []);
    rig.step(T + 5 * MIN + 30_500);
    assert_eq!(rig.take(), [play("movie", 4 * MIN + 500)]);
    let outcomes: Vec<_> = rig.history(7).into_iter().skip(1).collect();
    assert_eq!(
        outcomes,
        [
            ("movie".into(), T + MIN, "failed".into()),
            (ad1, T + 4 * MIN, "played".into()),
            ("movie".into(), T + 4 * MIN + 30_000, "failed".into()),
            ("movie".into(), T + 5 * MIN + 30_500, "played".into()),
        ]
    );
    assert_eq!(rig.store.substitutions(7).unwrap(), []);
}

#[test]
fn a_sync_that_changes_a_scheduled_runtime_regenerates_after_the_freeze() {
    let mut rig = Rig::new();
    rig.trusted.set(true);
    rig.start();
    let before = rig.store.events_between(3, T, i64::MAX).unwrap();
    assert_eq!((before[0].start_ms, before[0].end_ms), (T, T + 60 * MIN));

    // Tdarr replaced `show` with a 30-minute file under the same id.
    let mut shorter = item("show", "The Show", "hevc");
    shorter.runtime_ms = 30 * MIN as u64;
    let entries: Vec<LibraryEntry> = [
        shorter,
        item("movie", "The Movie", "h264"),
        item("tc", "Transcoded", "av1"),
    ]
    .into_iter()
    .map(|item| LibraryEntry { item, path: None })
    .collect();
    let cartoons = Collection {
        name: "Cartoons".into(),
        members: vec![MediaId::new("show")],
    };
    let changes = rig.store.replace_library(&entries, &[cartoons], 1).unwrap();
    assert_eq!(changes.resized, [MediaId::new("show")]);
    let report = SyncReport {
        items: 3,
        collections: 1,
        skipped: 0,
        changes,
        written: true,
    };
    rig.tv.synced(T + MIN, &mut rig.store, Ok(report));

    let after = rig.store.events_between(3, T, i64::MAX).unwrap();
    // The program on screen is frozen; the next one has the new runtime.
    assert_eq!(after[0], before[0]);
    assert_eq!(
        (after[1].start_ms, after[1].end_ms),
        (T + 60 * MIN, T + 90 * MIN)
    );
    assert_eq!(after[1].media_duration_ms, 30 * MIN as u64);
}

#[test]
fn one_digit_tunes_when_no_second_digit_comes() {
    let mut rig = Rig::new();
    hour_everywhere(&mut rig);
    rig.start();
    assert_eq!(rig.tv.channel(), Some(3));
    rig.press(Key::Digit(5), T + 10_000);
    rig.step(T + 11_999);
    assert_eq!(rig.tv.channel(), Some(3));
    rig.step(T + 12_000);
    assert_eq!(rig.tv.channel(), Some(5));
}

#[test]
fn two_digits_tune_at_once() {
    let mut rig = Rig::new();
    hour_everywhere(&mut rig);
    rig.start();
    rig.press(Key::Digit(0), T + 10_000);
    assert_eq!(rig.tv.channel(), Some(3));
    rig.press(Key::Digit(7), T + 11_000);
    assert_eq!(rig.tv.channel(), Some(7));
    // The entry is over: a later wait tunes nothing else.
    rig.step(T + 20_000);
    assert_eq!(rig.tv.channel(), Some(7));
}

#[test]
fn each_digit_restarts_the_wait() {
    let mut rig = Rig::new();
    hour_everywhere(&mut rig);
    rig.start();
    // 1 then 5 is channel 15, which does not exist: nothing changes.
    rig.press(Key::Digit(1), T + 10_000);
    rig.press(Key::Digit(5), T + 11_500);
    rig.step(T + 20_000);
    assert_eq!(rig.tv.channel(), Some(3));
    // The wait starts again at each digit.
    rig.press(Key::Digit(0), T + 30_000);
    rig.step(T + 31_999);
    assert_eq!(rig.tv.channel(), Some(3));
    rig.press(Key::Digit(5), T + 32_500);
    assert_eq!(rig.tv.channel(), Some(5));
}

#[test]
fn an_unknown_channel_number_is_ignored() {
    let mut rig = Rig::new();
    hour_everywhere(&mut rig);
    rig.start();
    rig.go_live(T);
    rig.step(T + 9_000);
    rig.take();
    rig.press(Key::Digit(9), T + 10_000);
    rig.step(T + 13_000);
    assert_eq!(rig.tv.channel(), Some(3));
    assert_eq!(rig.take(), []);
}

#[test]
fn a_channel_key_ends_number_entry() {
    let mut rig = Rig::new();
    hour_everywhere(&mut rig);
    rig.start();
    rig.press(Key::Digit(7), T + 10_000);
    rig.press(Key::Next, T + 10_500);
    assert_eq!(rig.tv.channel(), Some(5));
    rig.step(T + 13_000);
    assert_eq!(rig.tv.channel(), Some(5));
}

#[test]
fn keys_without_a_use_yet_do_nothing() {
    let mut rig = Rig::new();
    hour_everywhere(&mut rig);
    rig.start();
    rig.go_live(T);
    rig.step(T + 9_000);
    rig.take();
    for key in [Key::Back, Key::Mute, Key::VolumeUp, Key::VolumeDown] {
        rig.press(key, T + 10_000);
    }
    assert_eq!(rig.tv.channel(), Some(3));
    assert_eq!(rig.take(), []);
}

/// The watermark layer's commands, with the width of each bitmap shown (the
/// beside form is wider than the under form) or `None` for a clear.
fn watermark(commands: &[Command]) -> Vec<Option<u32>> {
    commands
        .iter()
        .filter_map(|c| match c {
            Command::ShowOverlay { id, width, .. } if *id == WATERMARK_LAYER => Some(Some(*width)),
            Command::ClearOverlay(id) if *id == WATERMARK_LAYER => Some(None),
            _ => None,
        })
        .collect()
}

#[test]
fn the_watermark_shows_on_landing_holds_three_seconds_and_fades_out() {
    let mut rig = Rig::watermarked();
    hour_everywhere(&mut rig);
    rig.start();
    let live = rig.go_live(T);
    let shown = T + 500 + TUNE_IN_MS;
    let first = watermark(&live);
    assert_eq!(first.len(), 1, "{live:?}");
    let beside = first[0].unwrap();
    rig.step(shown + 2_999);
    assert_eq!(watermark(&rig.take()), []);
    // The fade redraws in eighths: the first step down is an eighth of the
    // way into the fade.
    rig.step(shown + 3_125);
    assert_eq!(watermark(&rig.take()), [Some(beside)]);
    rig.step(shown + 3_999);
    assert_eq!(watermark(&rig.take()), [Some(beside)]);
    rig.step(shown + 4_000);
    assert_eq!(watermark(&rig.take()), [None]);
    rig.step(shown + 10_000);
    assert_eq!(watermark(&rig.take()), []);
}

#[test]
fn the_watermark_stays_through_a_break_in_its_under_form() {
    let mut rig = Rig::watermarked();
    cut_by_a_break(&mut rig);
    rig.start();
    let live = rig.go_live(T);
    let beside = watermark(&live)[0].unwrap();
    // The break starts a minute in.
    rig.step(T + MIN);
    let under = watermark(&rig.take());
    assert_eq!(under.len(), 1);
    let under = under[0].unwrap();
    assert!(under < beside, "the under form is narrower");
    rig.fake().clip_ended();
    rig.step(T + MIN + 30_000);
    rig.step(T + MIN + 50_000);
    assert_eq!(
        watermark(&rig.take()),
        [],
        "no change while the break lasts"
    );
    // The program comes back at two minutes: the under form fades out.
    rig.step(T + 2 * MIN);
    rig.step(T + 2 * MIN + 500);
    assert_eq!(watermark(&rig.take()), [Some(under)]);
    rig.step(T + 2 * MIN + 1_000);
    assert_eq!(watermark(&rig.take()), [None]);
}

#[test]
fn a_channel_change_takes_the_watermark_away() {
    let mut rig = Rig::watermarked();
    hour_everywhere(&mut rig);
    rig.start();
    rig.go_live(T);
    rig.take();
    rig.press(Key::Next, T + 1_000);
    assert_eq!(watermark(&rig.take()), [None]);
}

#[test]
fn the_watermark_is_off_when_the_settings_say_so() {
    let mut rig = Rig::new();
    hour_everywhere(&mut rig);
    rig.start();
    let live = rig.go_live(T);
    assert_eq!(watermark(&live), []);
}

/// The guide's commands: its layers shown or cleared, and the video area.
fn guide_commands(commands: &[Command]) -> Vec<Command> {
    commands
        .iter()
        .filter(|c| match c {
            Command::ShowOverlay { id, .. }
            | Command::ShowOverlayRows { id, .. }
            | Command::ScrollOverlay { id, .. }
            | Command::ClearOverlay(id) => GUIDE_LAYERS.contains(id),
            Command::SetVideoArea(_) => true,
            _ => false,
        })
        .cloned()
        .collect()
}

/// What each command did to a guide layer, in order: `+` sent a bitmap, `>`
/// scrolled one and `-` cleared one.
fn guide_draws(commands: &[Command]) -> Vec<(char, u8)> {
    guide_commands(commands)
        .iter()
        .filter_map(|c| match c {
            Command::ShowOverlay { id, .. } | Command::ShowOverlayRows { id, .. } => {
                Some(('+', *id))
            }
            Command::ScrollOverlay { id, .. } => Some(('>', *id)),
            Command::ClearOverlay(id) => Some(('-', *id)),
            _ => None,
        })
        .collect()
}

/// The guide's layers cleared, and the video back on the whole screen.
fn guide_closed() -> Vec<Command> {
    GUIDE_LAYERS
        .map(Command::ClearOverlay)
        .into_iter()
        .chain([Command::SetVideoArea(VideoArea::Full)])
        .collect()
}

/// What a move of the focus draws.
const FOCUS_MOVE: [(char, u8); 2] = [('+', GUIDE_FOCUS_LAYER), ('+', GUIDE_INFO_LAYER)];

fn shown(layer: u8, commands: &[Command]) -> usize {
    commands
        .iter()
        .filter(|c| matches!(c, Command::ShowOverlay { id, .. } if *id == layer))
        .count()
}

#[test]
fn the_guide_key_opens_the_guide_with_the_video_in_the_corner() {
    let mut rig = Rig::new();
    hour_everywhere(&mut rig);
    rig.start();
    rig.go_live(T);
    rig.step(T + 9_000);
    rig.take();
    rig.press(Key::Guide, T + 10_000);
    let commands = rig.take();
    let guide = guide_commands(&commands);
    assert_eq!(guide[0], Command::SetVideoArea(VideoArea::TopRight));
    assert_eq!(
        guide[1],
        Command::ShowOverlay {
            id: GUIDE_LAYER,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080
        }
    );
    assert_eq!(
        guide_draws(&commands),
        [
            ('+', GUIDE_LAYER),
            ('+', GUIDE_HEADER_LAYER),
            ('+', GUIDE_ROWS_LAYER),
            ('+', GUIDE_FOCUS_LAYER),
            ('+', GUIDE_INFO_LAYER),
            ('+', GUIDE_CLOCK_LAYER),
        ]
    );
    // The clock ticks on its own layer; the body is not drawn again.
    rig.step(T + 10_500);
    assert_eq!(guide_commands(&rig.take()), []);
    rig.step(T + 11_000);
    let tick = rig.take();
    assert_eq!(guide_draws(&tick), [('+', GUIDE_CLOCK_LAYER)]);
}

#[test]
fn up_and_down_move_the_focus_and_ok_tunes_the_focused_channel() {
    let mut rig = Rig::new();
    hour_everywhere(&mut rig);
    rig.start();
    rig.go_live(T);
    rig.press(Key::Guide, T + 10_000);
    rig.take();
    // The focus starts on channel 3, the top row: Up does nothing.
    rig.press(Key::Next, T + 10_200);
    assert_eq!(guide_draws(&rig.take()), []);
    // A move draws the focused cell and the info panel, and no more.
    rig.press(Key::Previous, T + 10_400);
    let moved = rig.take();
    assert_eq!(guide_draws(&moved), FOCUS_MOVE);
    for command in &moved {
        if let Command::ShowOverlay { width, height, .. } = command {
            assert!(width * height < 400_000, "{command:?} is not a small part");
        }
    }
    rig.press(Key::Previous, T + 10_600);
    rig.take();
    assert_eq!(rig.tv.channel(), Some(3), "moving the focus does not tune");
    rig.press(Key::Banner, T + 11_000);
    let commands = rig.take();
    assert_eq!(guide_commands(&commands), guide_closed());
    assert!(commands.contains(&Command::ShowStatic), "{commands:?}");
    assert_eq!(rig.tv.channel(), Some(7));
}

#[test]
fn back_closes_the_guide_without_tuning() {
    let mut rig = Rig::new();
    hour_everywhere(&mut rig);
    rig.start();
    rig.go_live(T);
    rig.press(Key::Guide, T + 10_000);
    rig.press(Key::Previous, T + 10_200);
    rig.take();
    rig.press(Key::Back, T + 11_000);
    let commands = rig.take();
    assert_eq!(guide_commands(&commands), guide_closed());
    assert!(!commands.contains(&Command::ShowStatic));
    assert_eq!(rig.tv.channel(), Some(3));
    // Up and Down change channel again once the guide is closed.
    rig.press(Key::Next, T + 12_000);
    assert_eq!(rig.tv.channel(), Some(5));
}

#[test]
fn opening_the_guide_takes_the_banner_away() {
    let mut rig = Rig::new();
    hour_everywhere(&mut rig);
    rig.start();
    rig.go_live(T);
    rig.take();
    rig.press(Key::Guide, T + 3_000);
    let commands = rig.take();
    assert!(commands.contains(&Command::ClearBanner), "{commands:?}");
    // The banner's timeout has nothing left to clear.
    rig.step(T + 20_000);
    assert!(!rig.take().contains(&Command::ClearBanner));
}

#[test]
fn the_watermark_hides_while_the_guide_is_open() {
    let mut rig = Rig::watermarked();
    hour_everywhere(&mut rig);
    rig.start();
    rig.go_live(T);
    rig.take();
    rig.press(Key::Guide, T + 2_000);
    assert_eq!(watermark(&rig.take()), [None]);
}

#[test]
fn the_guide_shows_its_rows_from_a_tall_bitmap_and_three_channels_never_scroll() {
    let mut rig = Rig::new();
    hour_everywhere(&mut rig);
    rig.start();
    rig.go_live(T);
    rig.take();
    rig.press(Key::Guide, T + 10_000);
    let rows: Vec<Command> = guide_commands(&rig.take())
        .into_iter()
        .filter(|c| matches!(c, Command::ShowOverlayRows { .. }))
        .collect();
    // Three channels: three rows of 92, all on screen, no repeat for a loop.
    assert_eq!(
        rows,
        [Command::ShowOverlayRows {
            id: GUIDE_ROWS_LAYER,
            x: 96,
            y: 660,
            width: 1728,
            height: 3 * 92,
            first_row: 0,
            rows: 3 * 92,
        }]
    );
    // Well past the idle time, nothing scrolls.
    rig.step(T + 30_000);
    let later = rig.take();
    assert!(
        !later
            .iter()
            .any(|c| matches!(c, Command::ScrollOverlay { .. }))
    );
}

/// A [`Rig`] with channels 3, 5, 7, 9, 11 and 13, so the guide scrolls.
fn six_channels() -> Rig {
    let more: String = [9, 11, 13]
        .map(|number| {
            format!(
                "\n[[channel]]\nnumber = {number}\nname = \"MORE {number}\"\n\
                 source = {{ jellyfin_collection = \"Cartoons\" }}\nmode = \"sequential\""
            )
        })
        .concat();
    let mut rig = Rig::build("jellyfin_collection = \"Cartoons\"", false, &more);
    for n in [3, 5, 7, 9, 11, 13] {
        rig.write(n, &[program(T - 10 * MIN, T + 50 * MIN, "show", 0)]);
    }
    rig
}

/// Every command that sent rows of the guide to the player: the bitmap's
/// height, and the first row and the number of rows it shows.
fn rows_sent(commands: &[Command]) -> Vec<(u32, u32, u32)> {
    commands
        .iter()
        .filter_map(|c| match c {
            Command::ShowOverlayRows {
                id,
                height,
                first_row,
                rows,
                ..
            } if *id == GUIDE_ROWS_LAYER => Some((*height, *first_row, *rows)),
            _ => None,
        })
        .collect()
}

/// A screenful of the guide's rows, and the whole bitmap of six channels'
/// rows and the first four again, shown from its top.
const SCREENFUL: (u32, u32, u32) = (368, 0, 368);
const SIX_WHOLE: (u32, u32, u32) = (10 * 92, 0, 368);

/// Steps the TV twice once the keys have been quiet since `key_ms`: six
/// channels' rows are then whole.
fn fill_guide(rig: &mut Rig, key_ms: i64) {
    rig.step(key_ms + FILL_AFTER_MS);
    rig.step(key_ms + FILL_AFTER_MS + 20);
}

#[test]
fn the_guide_sends_the_rows_on_screen_first_and_the_rest_when_the_keys_are_quiet() {
    let mut rig = six_channels();
    rig.start();
    rig.go_live(T);
    rig.take();
    rig.press(Key::Guide, T + 10_000);
    assert_eq!(rows_sent(&rig.take()), [SCREENFUL]);
    // Not while a key may follow.
    rig.step(T + 10_000 + FILL_AFTER_MS - 20);
    assert_eq!(rows_sent(&rig.take()), []);
    // Four more rows in one step, the last two in the next, and the whole
    // bitmap once they are drawn.
    rig.step(T + 10_000 + FILL_AFTER_MS);
    assert_eq!(rows_sent(&rig.take()), []);
    rig.step(T + 10_000 + FILL_AFTER_MS + 20);
    assert_eq!(rows_sent(&rig.take()), [SIX_WHOLE]);
    rig.step(T + 10_000 + FILL_AFTER_MS + 40);
    assert_eq!(rows_sent(&rig.take()), []);
    // Another half hour: the screenful first again, then the rest.
    rig.press(Key::Right, T + 11_000);
    assert_eq!(rows_sent(&rig.take()), [SCREENFUL]);
    fill_guide(&mut rig, T + 11_000);
    assert_eq!(rows_sent(&rig.take()), [SIX_WHOLE]);
}

#[test]
fn a_scroll_before_the_rows_are_whole_sends_the_screenful_it_shows() {
    let mut rig = six_channels();
    rig.start();
    rig.go_live(T);
    rig.press(Key::Guide, T + 10_000);
    for i in 1..4 {
        rig.press(Key::Previous, T + 10_000 + i * 20);
    }
    rig.take();
    // The fifth row comes on screen: one screenful, with nothing to scroll.
    rig.press(Key::Previous, T + 10_200);
    let commands = rig.take();
    assert_eq!(
        guide_draws(&commands),
        [('+', GUIDE_ROWS_LAYER), FOCUS_MOVE[0], FOCUS_MOVE[1]]
    );
    assert_eq!(rows_sent(&commands), [SCREENFUL]);
    // The whole bitmap then shows from where the screen is, one row down.
    fill_guide(&mut rig, T + 10_200);
    assert_eq!(rows_sent(&rig.take()), [(10 * 92, 92, 368)]);
}

#[test]
fn a_scroll_on_its_own_before_the_rows_are_whole_sends_what_it_shows() {
    let mut rig = six_channels();
    rig.start();
    rig.go_live(T);
    rig.press(Key::Guide, T + 10_000);
    rig.take();
    // No step between the key and the first step of the scroll: partway
    // down a row, five rows show in part.
    rig.step(T + 15_100);
    let first = rig.take();
    assert_eq!(
        guide_draws(&first)[..2],
        [('+', GUIDE_ROWS_LAYER), ('+', GUIDE_FOCUS_LAYER)]
    );
    assert_eq!(rows_sent(&first), [SCREENFUL]);
    // The next steps draw the rest and send it from where the scroll is.
    rig.step(T + 15_120);
    rig.step(T + 15_140);
    assert_eq!(rows_sent(&rig.take()), [(10 * 92, 4, 368)]);
    rig.step(T + 15_200);
    assert_eq!(guide_draws(&rig.take())[0], ('>', GUIDE_ROWS_LAYER));
}

#[test]
fn moving_past_the_last_row_scrolls_the_rows_without_drawing_them() {
    let mut rig = six_channels();
    rig.start();
    rig.go_live(T);
    rig.press(Key::Guide, T + 10_000);
    fill_guide(&mut rig, T + 10_000);
    for i in 1..4 {
        rig.press(Key::Previous, T + 10_400 + i * 20);
    }
    rig.take();
    // The fifth row comes on screen.
    rig.press(Key::Previous, T + 10_600);
    assert_eq!(
        guide_draws(&rig.take()),
        [('>', GUIDE_ROWS_LAYER), FOCUS_MOVE[0], FOCUS_MOVE[1]]
    );
}

#[test]
fn the_focus_goes_with_the_rows_when_they_scroll_on_their_own() {
    let mut rig = six_channels();
    rig.start();
    rig.go_live(T);
    rig.press(Key::Guide, T + 10_000);
    fill_guide(&mut rig, T + 10_000);
    rig.take();
    let focus_at = |commands: &[Command]| {
        commands.iter().rev().find_map(|c| match c {
            Command::ShowOverlay { id, y, height, .. } if *id == GUIDE_FOCUS_LAYER => {
                Some((*y, *height))
            }
            Command::ClearOverlay(id) if *id == GUIDE_FOCUS_LAYER => Some((0, 0)),
            _ => None,
        })
    };
    // The first step of the scroll: the focus, on the top row, loses the
    // 4 pixels that left the screen.
    rig.step(T + 15_100);
    let first = rig.take();
    assert_eq!(
        guide_draws(&first)[..2],
        [('>', GUIDE_ROWS_LAYER), ('+', GUIDE_FOCUS_LAYER)]
    );
    assert_eq!(shown(GUIDE_INFO_LAYER, &first), 0);
    assert_eq!(focus_at(&first), Some((660, 106)));
    // Once the row and its glow have gone, so has the focus.
    rig.step(T + 18_000);
    assert_eq!(focus_at(&rig.take()), Some((0, 0)));
    // The channel comes round again at the bottom, in the repeated rows.
    // 92 steps in the screen starts at row 368 of the bitmap; the copy is at
    // row 552, its glow 24 above that.
    rig.step(T + 15_000 + 92 * SCROLL_EVERY_MS);
    assert_eq!(focus_at(&rig.take()), Some((660 + 528 - 368, 134)));
    // A key stops the scroll: the focus is back where it was.
    rig.press(Key::Previous, T + 25_000);
    assert_eq!(focus_at(&rig.take()), Some((660, 110)));
}

#[test]
fn a_new_crt_filter_draws_the_open_guide_again() {
    let mut rig = Rig::new();
    hour_everywhere(&mut rig);
    rig.start();
    rig.go_live(T);
    rig.press(Key::Guide, T + 10_000);
    rig.take();
    rig.tv
        .admin(AdminCommand::SetCrt(Crt::Light), T + 10_100, &mut rig.store);
    rig.step(T + 10_100);
    let commands = rig.take();
    for layer in GUIDE_LAYERS {
        assert!(
            guide_draws(&commands).contains(&('+', layer)),
            "layer {layer}: {commands:?}"
        );
    }
}

#[test]
fn a_new_library_reaches_the_open_guide_at_the_next_move() {
    let mut rig = Rig::new();
    hour_everywhere(&mut rig);
    rig.start();
    rig.go_live(T);
    rig.press(Key::Guide, T + 10_000);
    rig.take();
    let written = SyncReport {
        items: 5,
        collections: 1,
        skipped: 0,
        written: true,
        changes: LibraryChanges::default(),
    };
    rig.tv.synced(T + 10_100, &mut rig.store, Ok(written));
    rig.step(T + 10_120);
    assert_eq!(guide_draws(&rig.take()), []);
    rig.press(Key::Previous, T + 10_200);
    assert!(
        guide_draws(&rig.take()).contains(&('+', GUIDE_ROWS_LAYER)),
        "the rows are read and drawn again"
    );
}

/// The level `screens` is drawing ahead of time, and the levels it keeps.
fn warmed(screens: &Screens) -> (Option<Crt>, Vec<Crt>) {
    (
        screens.warming.as_ref().map(|(level, _)| *level),
        screens.kept.iter().map(|(level, _)| *level).collect(),
    )
}

/// Steps the TV from `at_ms` until `done`, giving the warming threads time.
fn step_until(rig: &mut Rig, at_ms: i64, done: impl Fn(&Rig) -> bool) {
    for _ in 0..3_000 {
        rig.step(at_ms);
        if done(rig) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("not done after 30 s");
}

#[test]
fn the_screens_are_warmed_once_a_channel_has_settled() {
    let mut rig = Rig::new();
    hour_everywhere(&mut rig);
    rig.start();
    rig.go_live(T);
    // The tune settled 1.7 s after the start. Nothing is drawn for a second.
    rig.step(T + 2_600);
    assert_eq!(warmed(&rig.tv.guide_bodies), (None, vec![]));
    rig.take();
    // Then the guide's body, and the menu's background after it, with
    // nothing shown.
    rig.step(T + 2_700);
    assert_eq!(warmed(&rig.tv.guide_bodies), (Some(Crt::Off), vec![]));
    assert_eq!(warmed(&rig.tv.menu_backgrounds), (None, vec![]));
    step_until(&mut rig, T + 2_700, |rig| {
        !rig.tv.menu_backgrounds.kept.is_empty()
    });
    assert_eq!(warmed(&rig.tv.guide_bodies), (None, vec![Crt::Off]));
    assert_eq!(warmed(&rig.tv.menu_backgrounds), (None, vec![Crt::Off]));
    assert_eq!(guide_commands(&rig.take()), []);
    // A new CRT level is warmed the same way.
    rig.tv
        .admin(AdminCommand::SetCrt(Crt::Light), T + 3_000, &mut rig.store);
    step_until(&mut rig, T + 3_000, |rig| {
        rig.tv.menu_backgrounds.kept.len() == 2
    });
    assert_eq!(
        warmed(&rig.tv.guide_bodies),
        (None, vec![Crt::Off, Crt::Light])
    );
}

#[test]
fn nothing_is_warmed_during_a_channel_change() {
    let mut rig = Rig::new();
    hour_everywhere(&mut rig);
    rig.start();
    rig.step(T + 400);
    rig.go_live(T);
    // The next channel is tuned before the first was on for a second.
    rig.press(Key::Next, T + 2_000);
    rig.step(T + 3_000);
    assert_eq!(warmed(&rig.tv.guide_bodies), (None, vec![]));
}

#[test]
fn a_screen_asked_for_while_it_warms_is_not_drawn_again() {
    let mut screens = Screens::default();
    let (go, held) = std::sync::mpsc::channel::<()>();
    assert!(!screens.warm(Crt::Off, move || {
        held.recv().unwrap();
        paint::Canvas::new(8, 4)
    }));
    // One thread at a time.
    assert!(!screens.warm(Crt::Light, || panic!("not while another is drawn")));
    assert_eq!(warmed(&screens), (Some(Crt::Off), vec![]));
    go.send(()).unwrap();
    let drawn = screens.at(Crt::Off, || panic!("the thread draws it"));
    assert_eq!((drawn.width, drawn.height), (8, 4));
    assert!(screens.warm(Crt::Off, || panic!("it is kept")));
}

fn menu_shown(commands: &[Command]) -> usize {
    shown(MENU_LAYER, commands)
}

#[test]
fn the_menu_key_opens_the_picture_menu_and_ok_steps_the_crt_filter() {
    let mut rig = Rig::new();
    hour_everywhere(&mut rig);
    rig.start();
    rig.go_live(T);
    rig.take();
    rig.press(Key::Menu, T + 10_000);
    let commands = rig.take();
    assert_eq!(menu_shown(&commands), 1);
    assert_eq!(shown(MENU_LIST_LAYER, &commands), 1);
    assert!(commands.contains(&Command::ClearBanner), "{commands:?}");
    // The rig starts at Off (its settings): OK goes on to Heavy.
    rig.press(Key::Banner, T + 11_000);
    let commands = rig.take();
    assert_eq!(rig.tv.crt(), Crt::Heavy);
    assert_eq!(menu_shown(&commands), 1, "drawn again with the new level");
    assert_eq!(
        rig.store.viewer_setting("crt").unwrap().as_deref(),
        Some("heavy")
    );
    rig.press(Key::Banner, T + 12_000);
    rig.take();
    assert_eq!(rig.tv.crt(), Crt::Light);
    assert_eq!(
        rig.store.viewer_setting("crt").unwrap().as_deref(),
        Some("light")
    );
    // Up and Down have nothing to move between, and change no channel.
    rig.press(Key::Next, T + 13_000);
    assert_eq!(rig.take(), []);
    assert_eq!(rig.tv.channel(), Some(3));
    rig.press(Key::Back, T + 14_000);
    assert_eq!(
        rig.take(),
        [
            Command::ClearOverlay(MENU_LIST_LAYER),
            Command::ClearOverlay(MENU_LAYER),
        ]
    );
    // Closed: Up changes channel again.
    rig.press(Key::Next, T + 15_000);
    assert_eq!(rig.tv.channel(), Some(5));
}

#[test]
fn a_stored_crt_filter_wins_over_the_default_at_start() {
    let mut rig = Rig::new();
    rig.store.set_viewer_setting("crt", "light").unwrap();
    rig.start();
    assert_eq!(rig.tv.crt(), Crt::Light);
}

#[test]
fn the_guide_key_in_the_menu_closes_it_and_opens_the_guide() {
    let mut rig = Rig::new();
    hour_everywhere(&mut rig);
    rig.start();
    rig.go_live(T);
    rig.press(Key::Menu, T + 10_000);
    rig.take();
    rig.press(Key::Guide, T + 11_000);
    let commands = rig.take();
    assert_eq!(commands[0], Command::ClearOverlay(MENU_LIST_LAYER));
    assert_eq!(commands[1], Command::ClearOverlay(MENU_LAYER));
    assert!(commands.contains(&Command::SetVideoArea(VideoArea::TopRight)));
}

#[test]
fn the_watermark_hides_while_the_menu_is_open() {
    let mut rig = Rig::watermarked();
    hour_everywhere(&mut rig);
    rig.start();
    rig.go_live(T);
    rig.take();
    rig.press(Key::Menu, T + 1_000);
    assert_eq!(watermark(&rig.take()), [None]);
}

#[test]
fn right_and_left_move_the_guide_through_time() {
    let mut rig = Rig::new();
    hour_everywhere(&mut rig);
    rig.start();
    rig.go_live(T);
    rig.press(Key::Guide, T + 10_000);
    rig.take();
    // The slot times, the rows, the focus and the info panel; not the body.
    let shifted = [
        ('+', GUIDE_HEADER_LAYER),
        ('+', GUIDE_ROWS_LAYER),
        ('+', GUIDE_FOCUS_LAYER),
        ('+', GUIDE_INFO_LAYER),
    ];
    let drawn = |commands: Vec<Command>| -> Vec<(char, u8)> {
        let mut drawn = guide_draws(&commands);
        drawn.retain(|(_, layer)| *layer != GUIDE_CLOCK_LAYER);
        drawn
    };
    rig.press(Key::Right, T + 10_200);
    assert_eq!(drawn(rig.take()), shifted, "drawn for the next half hour");
    rig.press(Key::Left, T + 10_400);
    assert_eq!(drawn(rig.take()), shifted, "and back");
    rig.press(Key::Left, T + 10_600);
    assert_eq!(drawn(rig.take()), [], "not before now");
    assert_eq!(rig.tv.channel(), Some(3));
}

#[test]
fn left_and_right_do_nothing_outside_the_guide() {
    let mut rig = Rig::new();
    hour_everywhere(&mut rig);
    rig.start();
    rig.go_live(T);
    rig.step(T + 9_000);
    rig.take();
    rig.press(Key::Left, T + 10_000);
    rig.press(Key::Right, T + 10_500);
    assert_eq!(rig.take(), []);
    assert_eq!(rig.tv.channel(), Some(3));
}

/// Times the guide's keys with twelve channels and the CRT pass at Heavy,
/// without MPV, and the longest step in the second after each.
#[test]
#[ignore = "timing: cargo test --release --lib run::tests::time_the_guide -- --ignored --nocapture"]
fn time_the_guide() {
    use std::time::Instant;

    const RUNS: usize = 15;
    let twelve = || {
        let more: String = (9..=25)
            .step_by(2)
            .map(|number| {
                format!(
                    "\n[[channel]]\nnumber = {number}\nname = \"MORE {number}\"\n\
                     source = {{ jellyfin_collection = \"Cartoons\" }}\nmode = \"sequential\""
                )
            })
            .collect();
        let mut rig = Rig::build("jellyfin_collection = \"Cartoons\"", false, &more);
        for n in (3..=25).step_by(2) {
            let events: Vec<Event> = (-1..12)
                .map(|i| {
                    let start = T + i * 20 * MIN;
                    program(start, start + 20 * MIN, "show", 0)
                })
                .collect();
            rig.write(n, &events);
        }
        rig.tv.settings.crt = Crt::Heavy;
        rig.start();
        rig.go_live(T);
        rig
    };
    let timed = |rig: &mut Rig, key: Key, at: i64| {
        let from = Instant::now();
        rig.press(key, at);
        from.elapsed().as_secs_f64() * 1000.0
    };
    // The longest of the steps in the second after `at`.
    let after = |rig: &mut Rig, at: i64| {
        (1..=50)
            .map(|i| {
                let from = Instant::now();
                rig.step(at + i * 20);
                from.elapsed().as_secs_f64() * 1000.0
            })
            .fold(0.0, f64::max)
    };
    let mut times: Vec<(&str, Vec<f64>)> = Vec::new();
    let mut note = |name: &'static str, ms: f64| match times.iter_mut().find(|(n, _)| *n == name) {
        Some((_, all)) => all.push(ms),
        None => times.push((name, vec![ms])),
    };
    // The TV has been on the channel a while, and then idle for half a
    // second, which also lets the screens warm.
    let idle = |rig: &mut Rig, at: i64| {
        rig.step(at);
        std::thread::sleep(Duration::from_millis(500));
        rig.step(at + 20);
        std::thread::sleep(Duration::from_millis(500));
    };
    for _ in 0..5 {
        let mut rig = twelve();
        idle(&mut rig, T + 9_000);
        note("first guide open", timed(&mut rig, Key::Guide, T + 10_000));
        note("  longest step after it", after(&mut rig, T + 10_000));
        rig.press(Key::Back, T + 12_000);
        idle(&mut rig, T + 13_000);
        note(
            "cached guide open after the same idle",
            timed(&mut rig, Key::Guide, T + 14_000),
        );
        let mut rig = twelve();
        idle(&mut rig, T + 9_000);
        note("first menu open", timed(&mut rig, Key::Menu, T + 10_000));
        rig.press(Key::Back, T + 12_000);
        idle(&mut rig, T + 13_000);
        note(
            "cached menu open after the same idle",
            timed(&mut rig, Key::Menu, T + 14_000),
        );
    }
    let mut rig = twelve();
    rig.press(Key::Guide, T + 10_000);
    let mut at = T + 12_000;
    for _ in 0..RUNS {
        rig.press(Key::Back, at);
        note("cached guide open", timed(&mut rig, Key::Guide, at + 100));
        note("  longest step after it", after(&mut rig, at + 100));
        at += 2_000;
    }
    for _ in 0..RUNS {
        for key in [Key::Right, Key::Left] {
            note("Left/Right", timed(&mut rig, key, at));
            note("  longest step after it", after(&mut rig, at));
            at += 2_000;
        }
    }
    for _ in 0..RUNS {
        // Down three rows on screen, then one that scrolls, and back.
        for i in 0..3 {
            note(
                "Up/Down on screen",
                timed(&mut rig, Key::Previous, at + i * 20),
            );
        }
        note(
            "Up/Down that scrolls",
            timed(&mut rig, Key::Previous, at + 100),
        );
        for i in 0..4 {
            rig.press(Key::Next, at + 200 + i * 20);
        }
        at += 2_000;
    }
    // Down past the screen while the new rows are all that is drawn.
    for _ in 0..RUNS {
        rig.press(Key::Right, at);
        for i in 1..4 {
            rig.press(Key::Previous, at + i * 20);
        }
        note(
            "Up/Down that scrolls, right after Left/Right",
            timed(&mut rig, Key::Previous, at + 100),
        );
        for i in 0..4 {
            rig.press(Key::Next, at + 200 + i * 20);
        }
        rig.press(Key::Left, at + 400);
        at += 2_000;
    }
    for (name, mut all) in times {
        all.sort_by(f64::total_cmp);
        println!(
            "{name:<46} median {:6.2} ms, most {:6.2} ms",
            all[all.len() / 2],
            all[all.len() - 1]
        );
    }
}

#[test]
fn the_web_admin_tunes_known_channels_and_sets_the_crt_filter() {
    let mut rig = Rig::new();
    hour_everywhere(&mut rig);
    rig.start();
    rig.go_live(T);
    rig.take();
    rig.tv
        .admin(AdminCommand::Tune(7), T + 10_000, &mut rig.store);
    assert_eq!(rig.tv.channel(), Some(7));
    assert!(rig.take().contains(&Command::ShowStatic));
    rig.tv
        .admin(AdminCommand::Tune(42), T + 11_000, &mut rig.store);
    assert_eq!(rig.tv.channel(), Some(7), "an unknown channel is ignored");
    rig.tv
        .admin(AdminCommand::SetCrt(Crt::Light), T + 12_000, &mut rig.store);
    assert_eq!(rig.tv.crt(), Crt::Light);
    assert_eq!(
        rig.store.viewer_setting("crt").unwrap().as_deref(),
        Some("light")
    );
}

#[test]
fn upkeep_picks_up_clips_added_to_a_pool_while_running() {
    let mut rig = Rig::new();
    rig.start();
    let names = |rig: &Rig| -> Vec<String> {
        rig.tv
            .clips
            .pool("filler")
            .unwrap()
            .clips()
            .iter()
            .map(|clip| {
                let ClipSource::File(path) = &clip.source else {
                    panic!("a local clip");
                };
                path.file_name().unwrap().to_string_lossy().into_owned()
            })
            .collect()
    };
    assert_eq!(names(&rig), ["filler.mp4"]);

    std::fs::write(rig._dir.path().join("filler/late.mp4"), b"clip").unwrap();
    rig.step(T + MIN);
    assert_eq!(names(&rig), ["filler.mp4"], "not before the next upkeep");

    rig.step(T + 60 * MIN);
    assert_eq!(names(&rig), ["filler.mp4", "late.mp4"]);
}

#[test]
fn clips_probed_in_the_background_reach_the_tuner_and_the_store() {
    let mut rig = Rig::probing_in_background();
    hour_everywhere(&mut rig);
    rig.start();
    assert!(rig.tv.clips.pool("tune").unwrap().clips().is_empty());
    let mut at = T;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while rig.tv.clips.pending() > 0 || rig.tv.clips.pool("tune").unwrap().clips().is_empty() {
        assert!(
            std::time::Instant::now() < deadline,
            "probes did not finish"
        );
        std::thread::sleep(std::time::Duration::from_millis(2));
        at += 5_000;
        rig.step(at);
    }
    assert_eq!(rig.store.clip_probes().unwrap().len(), CLIPS.len());

    rig.take();
    rig.press(Key::Next, at);
    let live = rig.go_live(at);
    let tune_in = Path::new(&rig.clip("tune.mp4")).to_path_buf();
    assert!(
        live.contains(&Command::PlayClip(tune_in.into())),
        "{live:?}"
    );
}

#[test]
fn a_channel_changed_in_the_web_admin_is_regenerated_after_the_freeze() {
    let mut rig = Rig::new();
    rig.start();
    let before = rig.store.events_between(3, T, i64::MAX).unwrap();
    let seven = rig.store.events_between(7, T, i64::MAX).unwrap();

    let mut config = rig.tv.config.clone();
    let three = config.channels.iter_mut().find(|c| c.number == 3).unwrap();
    three.name = "TRES".into();
    three.grid = Some(Duration::from_secs(90 * 60));
    rig.tv.admin(
        AdminCommand::Reconfigure(Box::new(config)),
        T + MIN,
        &mut rig.store,
    );

    assert_eq!(rig.tv.channel_config(3).unwrap().name, "TRES");
    let after = rig.store.events_between(3, T, i64::MAX).unwrap();
    // The program on screen is frozen; from the freeze on the grid applies.
    assert_eq!(after[0], before[0]);
    assert_ne!(after, before);
    assert!(
        after[1..]
            .iter()
            .filter(|e| e.kind == EventKind::Program)
            .all(|e| e.start_ms % (90 * MIN) == 0),
        "{after:?}"
    );
    // A channel that did not change keeps its schedule, extended as usual.
    let seven_after = rig.store.events_between(7, T, i64::MAX).unwrap();
    assert_eq!(seven_after[..seven.len()], seven[..]);
}

#[test]
fn a_change_made_before_the_clock_is_trusted_waits_for_it() {
    let mut rig = Rig::new();
    rig.start();
    let before = rig.store.events_between(3, T, i64::MAX).unwrap();
    rig.trusted.set(false);
    let mut config = rig.tv.config.clone();
    config.channels[1].grid = Some(Duration::from_secs(90 * 60));
    rig.tv.admin(
        AdminCommand::Reconfigure(Box::new(config)),
        T + MIN,
        &mut rig.store,
    );
    assert_eq!(rig.store.events_between(3, T, i64::MAX).unwrap(), before);
    rig.trusted.set(true);
    rig.tv.step(T + 2 * MIN, &mut rig.store);
    assert_ne!(rig.store.events_between(3, T, i64::MAX).unwrap(), before);
}

// ---- music channels -----------------------------------------------------

type Answers = Vec<(MediaId, Option<Image>)>;

/// Covers whose requests a test reads and whose answers it sends.
#[derive(Clone, Default)]
struct TestCovers {
    asked: Rc<std::cell::RefCell<Vec<MediaId>>>,
    answers: Rc<std::cell::RefCell<Answers>>,
}

impl Covers for TestCovers {
    fn request(&mut self, id: &MediaId) {
        self.asked.borrow_mut().push(id.clone());
    }
    fn take(&mut self) -> Vec<(MediaId, Option<Image>)> {
        self.answers.borrow_mut().drain(..).collect()
    }
}

fn picture_layer(commands: &[Command]) -> Vec<Command> {
    commands
        .iter()
        .filter(|c| {
            matches!(
                c,
                Command::ShowOverlay {
                    id: PICTURE_LAYER,
                    ..
                } | Command::ClearOverlay(PICTURE_LAYER)
            )
        })
        .cloned()
        .collect()
}

const CARD: Command = Command::ShowOverlay {
    id: PICTURE_LAYER,
    x: 0,
    y: 0,
    width: 1920,
    height: 1080,
};

/// A PNG of one blue pixel, as Jellyfin would send a cover.
fn cover_png() -> Image {
    let mut canvas = paint::Canvas::new(1, 1);
    canvas.fill_rect(0.0, 0.0, 1.0, 1.0, paint::Rgba::hex(0x0000ff));
    Image::decode_png(&canvas.png()).unwrap()
}

#[test]
fn a_cover_channel_shows_the_card_for_each_song_and_hides_it_for_a_break() {
    let mut rig = Rig::music("cover");
    let covers = TestCovers::default();
    rig.tv.set_covers(Box::new(covers.clone()));
    let ad1 = rig.clip("ad1.mp4");
    rig.write(
        3,
        &[
            program(T - 10 * MIN, T + MIN, "song", 0),
            event(T + MIN, T + MIN + 30_000, &ad1, 0, EventKind::Break),
            program(T + MIN + 30_000, T + 50 * MIN, "single", 0),
        ],
    );
    rig.start();
    let started = rig.commands();
    assert!(started.contains(&Command::SetPicture(Some(Picture::Cover))));
    // Static and the tune-in clip have no card.
    rig.step(T + 500);
    assert_eq!(picture_layer(&rig.commands()), []);

    let live = rig.go_live(T);
    // The card shows as soon as the song is on, with the mark until the
    // cover arrives; the cover is asked for by the album's id.
    assert_eq!(picture_layer(&live), [CARD]);
    // The next song's cover is asked for with it, after it.
    assert_eq!(
        *covers.asked.borrow(),
        [MediaId::new("alb"), MediaId::new("single")]
    );
    rig.step(T + 3_000);
    assert_eq!(picture_layer(&rig.take()), []);
    covers
        .answers
        .borrow_mut()
        .push((MediaId::new("alb"), Some(cover_png())));
    rig.step(T + 3_020);
    assert_eq!(picture_layer(&rig.take()), [CARD], "redrawn with the cover");
    rig.step(T + 3_040);
    assert_eq!(picture_layer(&rig.take()), []);

    // The break clip plays without the card.
    rig.step(T + MIN);
    let at_break = rig.take();
    assert!(
        at_break.contains(&Command::PlayClip(file(ad1))),
        "{at_break:?}"
    );
    assert_eq!(
        picture_layer(&at_break),
        [Command::ClearOverlay(PICTURE_LAYER)]
    );
    // The next song gets its own card. With no album its cover is its own
    // image, already asked for.
    rig.step(T + MIN + 30_000);
    rig.fake().program_started(0);
    rig.step(T + MIN + 30_020);
    assert_eq!(picture_layer(&rig.take()), [CARD]);
    assert_eq!(
        *covers.asked.borrow(),
        [MediaId::new("alb"), MediaId::new("single")]
    );
    // The guide hides it.
    rig.press(Key::Guide, T + 2 * MIN);
    assert_eq!(
        picture_layer(&rig.take()),
        [Command::ClearOverlay(PICTURE_LAYER)]
    );
}

/// Replaces the library with songs, each `(id, album id)`.
fn songs(rig: &mut Rig, songs: &[(&str, &str)]) {
    let entries: Vec<LibraryEntry> = songs
        .iter()
        .map(|(id, album)| LibraryEntry {
            item: MediaItem {
                album_id: Some(MediaId::new(*album)),
                ..MediaItem::new(*id, *id, MediaKind::Song, 4 * MIN as u64)
            },
            path: None,
        })
        .collect();
    rig.store.replace_library(&entries, &[], 0).unwrap();
}

#[test]
fn a_song_asks_for_the_covers_of_the_next_three_songs_once() {
    let mut rig = Rig::music("cover");
    let covers = TestCovers::default();
    rig.tv.set_covers(Box::new(covers.clone()));
    songs(
        &mut rig,
        &[
            ("s1", "a1"),
            ("s2", "a2"),
            ("s3", "a2"),
            ("s4", "a3"),
            ("s5", "a4"),
        ],
    );
    let ad1 = rig.clip("ad1.mp4");
    rig.write(
        3,
        &[
            program(T - MIN, T + MIN, "s1", 0),
            event(T + MIN, T + MIN + 30_000, &ad1, 0, EventKind::Break),
            // The rest of the song on screen is not one of the next songs.
            program(T + MIN + 30_000, T + 2 * MIN, "s1", 2 * MIN as u64),
            program(T + 2 * MIN, T + 6 * MIN, "s2", 0),
            program(T + 6 * MIN, T + 10 * MIN, "s3", 0),
            program(T + 10 * MIN, T + 14 * MIN, "s4", 0),
            program(T + 14 * MIN, T + 18 * MIN, "s5", 0),
        ],
    );
    rig.start();
    rig.go_live(T);
    let ids = |names: &[&str]| names.iter().map(|n| MediaId::new(*n)).collect::<Vec<_>>();
    // s2, s3 (on s2's album) and s4; s5 is further off.
    assert_eq!(*covers.asked.borrow(), ids(&["a1", "a2", "a3"]));

    // a1 arrives; a2 does not exist.
    covers.answers.borrow_mut().extend([
        (MediaId::new("a1"), Some(cover_png())),
        (MediaId::new("a2"), None),
    ]);
    rig.step(T + 3_000);
    rig.take();

    // At s2 only s5's cover is new. a3 is still on its way, and a2 is not
    // asked for again though its song has the mark.
    rig.step(T + MIN);
    rig.step(T + MIN + 30_000);
    rig.step(T + 2 * MIN);
    rig.fake().program_started(0);
    rig.step(T + 2 * MIN + 20);
    assert_eq!(*covers.asked.borrow(), ids(&["a1", "a2", "a3", "a4"]));
    rig.take();
    rig.press(Key::Guide, T + 3 * MIN);
    rig.press(Key::Back, T + 3 * MIN + 20);
    assert_eq!(picture_layer(&rig.take()).last(), Some(&CARD));
    assert_eq!(*covers.asked.borrow(), ids(&["a1", "a2", "a3", "a4"]));
}

#[test]
fn a_full_cover_cache_keeps_the_covers_on_screen_and_coming_up() {
    let mut rig = Rig::music("cover");
    let covers = TestCovers::default();
    rig.tv.set_covers(Box::new(covers.clone()));
    rig.write(
        3,
        &[
            program(T - MIN, T + 10 * MIN, "song", 0),
            program(T + 10 * MIN, T + 20 * MIN, "single", 0),
        ],
    );
    rig.start();
    rig.go_live(T);
    covers.answers.borrow_mut().extend([
        (MediaId::new("alb"), Some(cover_png())),
        (MediaId::new("single"), Some(cover_png())),
    ]);
    rig.step(T + 3_000);
    // Late answers for covers no longer wanted fill the cache past its cap.
    covers
        .answers
        .borrow_mut()
        .extend((0..2 * KEPT_COVERS).map(|n| (MediaId::new(format!("old{n}")), None)));
    rig.step(T + 3_020);
    assert!(rig.tv.cover_images.len() <= KEPT_COVERS);
    for id in ["alb", "single"] {
        assert!(rig.tv.cover_images[&MediaId::new(id)].is_some(), "{id}");
    }
}

#[test]
fn a_visualizer_channel_shows_the_now_playing_line() {
    let mut rig = Rig::music("visualizer");
    rig.write(3, &[program(T - 10 * MIN, T + 50 * MIN, "song", 0)]);
    rig.start();
    assert!(
        rig.commands()
            .contains(&Command::SetPicture(Some(Picture::Visualizer)))
    );

    let live = rig.go_live(T);

    let shown = picture_layer(&live);
    let [Command::ShowOverlay { x, y, width, .. }] = shown[..] else {
        panic!("{shown:?}");
    };
    assert_eq!((x, y), (80, 38));
    assert!(width < 1920, "a line, not a card");
}

#[test]
fn tuning_from_a_music_channel_to_a_video_channel_puts_the_picture_back() {
    let mut rig = Rig::music("cover");
    hour_everywhere(&mut rig);
    rig.start();
    rig.go_live(T);
    rig.press(Key::Next, T + MIN);
    let commands = rig.take();
    assert!(
        commands.contains(&Command::SetPicture(None)),
        "{commands:?}"
    );
    // Going on to another video channel sends nothing more.
    rig.go_live(T + MIN);
    rig.press(Key::Next, T + 2 * MIN);
    assert!(
        !rig.take()
            .iter()
            .any(|c| matches!(c, Command::SetPicture(_)))
    );
}

#[test]
fn the_tv_tunes_before_the_upkeep_thread_writes_and_plays_the_schedule_once_it_has() {
    let mut rig = Rig::new();
    let path = rig.move_to_file();
    // The thread's clock check waits for the test, so the tune comes first.
    let (release, released) = std::sync::mpsc::channel::<()>();
    let thread = upkeep::UpkeepThread::spawn(
        Store::open(&path).unwrap(),
        &rig.tv.config,
        None,
        Box::new(move || released.recv().is_ok()),
    )
    .unwrap();
    rig.tv.set_upkeep(Box::new(thread));
    rig.start();
    assert_eq!(rig.tv.channel(), Some(3));
    assert_eq!(rig.store.schedule_end_ms(3).unwrap(), None);
    rig.step(T + 500);
    assert!(rig.take().contains(&Command::ShowStandby));

    release.send(()).unwrap();
    let mut at = T + 500;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let plays_show = |c: &Command| matches!(c, Command::PlayProgram { media_id, .. } if media_id.as_str() == "show");
    while !rig.commands().iter().any(plays_show) {
        assert!(
            std::time::Instant::now() < deadline,
            "the schedule did not reach the TV: {:?}",
            rig.commands()
        );
        std::thread::sleep(std::time::Duration::from_millis(2));
        at += 20;
        rig.step(at);
    }
    assert!(rig.store.schedule_end_ms(3).unwrap().is_some());
}

// Live channels.

fn live_stream() -> Feed {
    Feed::Live(Stream::new("http://127.0.0.1:39011/"))
}

fn tune_clip_then_live(commands: &[Command]) -> bool {
    let screen: Vec<&Command> = commands
        .iter()
        .filter(|c| !matches!(c, Command::ShowBanner | Command::ClearBanner))
        .collect();
    matches!(
        screen[..],
        [Command::PlayClip(_), Command::QueueProgram { media_id, start_ms: 0 }]
            if *media_id == MediaId::new("live-9")
    )
}

/// The rig on channel 3's program, then tuned to live channel 9: static
/// and its feed, with the commands and calls before taken.
fn on_live_nine() -> (Rig, FakeFeeds) {
    let (mut rig, feeds) = Rig::live();
    hour_everywhere(&mut rig);
    rig.start();
    rig.go_live(T);
    rig.take();
    rig.tv.tune(9);
    rig.step(T + 5_000);
    (rig, feeds)
}

#[test]
fn a_live_channel_plays_its_stream_behind_a_tune_in_clip() {
    let (mut rig, feeds) = on_live_nine();
    let commands = rig.take();
    assert!(commands.contains(&Command::ShowStatic), "{commands:?}");
    assert!(!commands.contains(&Command::ShowStandby), "{commands:?}");
    assert_eq!(
        feeds.take_calls(),
        [FeedCall::Watch {
            channel: 9,
            url: "https://twitch.tv/nine".into(),
            quality: "720p,best".into(),
        }]
    );

    // Static stays up while the feed starts.
    rig.step(T + 6_000);
    assert_eq!(rig.take(), []);

    feeds.set(live_stream());
    rig.step(T + 7_000);
    let commands = rig.take();
    assert!(tune_clip_then_live(&commands), "{commands:?}");

    rig.fake().clip_ended();
    rig.fake().program_started(0);
    rig.step(T + 9_000);
    let commands = rig.take();
    assert!(commands.contains(&Command::ShowBanner), "{commands:?}");
    assert!(!commands.iter().any(|c| matches!(c, Command::Seek(_))));
}

#[test]
fn an_offline_channel_shows_off_air_until_it_goes_live() {
    let (mut rig, feeds) = on_live_nine();
    rig.take();
    feeds.set(Feed::Offline);
    rig.step(T + 6_000);
    let commands = rig.take();
    assert_eq!(
        commands[0],
        Command::ShowSlate(Slate::OffAir),
        "{commands:?}"
    );
    assert!(commands.contains(&Command::ShowBanner), "{commands:?}");

    // The banner goes; nothing else changes while the channel is offline.
    rig.step(T + 30_000);
    assert_eq!(rig.take(), [Command::ClearBanner]);

    feeds.set(live_stream());
    rig.step(T + 40_000);
    assert!(tune_clip_then_live(&rig.take()));
}

#[test]
fn a_stream_that_ends_shows_off_air_and_starts_a_new_feed() {
    let (mut rig, feeds) = on_live_nine();
    feeds.set(live_stream());
    rig.step(T + 6_000);
    rig.fake().clip_ended();
    rig.fake().program_started(0);
    rig.step(T + 8_000);
    rig.take();
    feeds.take_calls();

    rig.fake().program_ended();
    rig.step(T + 60_000);
    assert_eq!(rig.take()[0], Command::ShowSlate(Slate::OffAir));
    assert!(matches!(
        &feeds.take_calls()[..],
        [FeedCall::Stop, FeedCall::Watch { channel: 9, .. }]
    ));

    // The new feed finds the stream live again.
    feeds.set(live_stream());
    rig.step(T + 61_000);
    assert!(tune_clip_then_live(&rig.take()));
}

#[test]
fn a_failed_feed_shows_off_air_and_is_tried_again_a_minute_later() {
    let (mut rig, feeds) = on_live_nine();
    rig.take();
    feeds.take_calls();
    feeds.set(Feed::Failed("cannot start streamlink".into()));
    rig.step(T + 6_000);
    assert_eq!(rig.take()[0], Command::ShowSlate(Slate::OffAir));

    rig.step(T + 6_000 + live::RETRY_MS - 1);
    assert_eq!(feeds.take_calls(), []);
    rig.step(T + 6_000 + live::RETRY_MS);
    assert!(matches!(
        &feeds.take_calls()[..],
        [FeedCall::Stop, FeedCall::Watch { channel: 9, .. }]
    ));
    feeds.set(live_stream());
    rig.step(T + 7_000 + live::RETRY_MS);
    assert!(tune_clip_then_live(&rig.take()));
}

#[test]
fn an_ad_break_shows_a_card_for_its_length_then_the_stream_again() {
    let (mut rig, feeds) = on_live_nine();
    feeds.set(live_stream());
    rig.step(T + 6_000);
    rig.fake().clip_ended();
    rig.fake().program_started(0);
    rig.step(T + 8_000);
    rig.take();

    feeds.set_break(90);
    rig.step(T + 10_000);
    assert_eq!(rig.take(), [Command::ShowSlate(Slate::AdBreak)]);
    // The program the card replaced ending changes nothing.
    rig.fake().program_ended();
    rig.step(T + 99_999);
    let commands = rig.take();
    assert!(
        commands.iter().all(|c| *c == Command::ClearBanner),
        "{commands:?}"
    );
    rig.step(T + 100_000);
    assert!(tune_clip_then_live(&rig.take()));

    // The same break reported again on the new connection is ignored.
    feeds.set_break(90);
    rig.step(T + 100_000 + live::BREAK_GRACE_MS - 1);
    assert!(!rig.take().contains(&Command::ShowSlate(Slate::AdBreak)));
    rig.fake().clip_ended();
    rig.fake().program_started(0);
    feeds.set_break(30);
    rig.step(T + 100_000 + live::BREAK_GRACE_MS);
    let commands = rig.take();
    assert!(
        commands.contains(&Command::ShowSlate(Slate::AdBreak)),
        "{commands:?}"
    );
}

#[test]
fn an_offline_channel_with_vods_plays_its_past_broadcasts_until_it_is_live() {
    let (mut rig, feeds) = Rig::live_with("offline = \"vods\"");
    let vods = FakeVods::new();
    rig.tv.set_vods(Box::new(vods.clone()));
    hour_everywhere(&mut rig);
    rig.start();
    rig.go_live(T);
    rig.tv.tune(9);
    rig.step(T + 5_000);
    rig.take();
    let vod = |index, title: &str| VodAnswer {
        channel: 9,
        index,
        vod: Some(Vod {
            stream: Stream::new(format!("https://vod/{index}.m3u8")),
            title: title.into(),
        }),
    };
    let plays_vod = |commands: &[Command], index: usize| {
        commands.iter().any(|c| {
            matches!(c, Command::QueueProgram { media_id, start_ms: 0 }
                if *media_id == MediaId::new(format!("vod-9-{index}")))
        })
    };

    // Offline: the card, and the newest past broadcast is asked for once.
    feeds.set(Feed::Offline);
    rig.step(T + 6_000);
    assert_eq!(rig.take()[0], Command::ShowSlate(Slate::OffAir));
    rig.step(T + 7_000);
    assert_eq!(vods.take_wanted(), [(9, "nine".to_string(), 0)]);

    vods.answer(vod(0, "Last night"));
    rig.step(T + 8_000);
    assert!(plays_vod(&rig.take(), 0));
    rig.fake().clip_ended();
    rig.fake().program_started(0);
    rig.step(T + 10_000);
    let banner = rig.tv.banner_shown().unwrap();
    assert_eq!(
        (banner.title.as_str(), banner.times.as_str()),
        ("Last night", "RERUN")
    );

    // It ends: the next older one.
    rig.take();
    rig.fake().program_ended();
    rig.step(T + 20_000);
    assert_eq!(rig.take()[0], Command::ShowSlate(Slate::OffAir));
    assert_eq!(vods.take_wanted(), [(9, "nine".to_string(), 1)]);
    // There is none: back to the newest.
    vods.answer(VodAnswer {
        channel: 9,
        index: 1,
        vod: None,
    });
    rig.step(T + 21_000);
    assert_eq!(vods.take_wanted(), [(9, "nine".to_string(), 0)]);
    vods.answer(vod(0, "Last night"));
    rig.step(T + 22_000);
    assert!(plays_vod(&rig.take(), 0));

    // The stream goes live: it replaces the past broadcast.
    feeds.set(live_stream());
    rig.step(T + 23_000);
    assert!(tune_clip_then_live(&rig.take()));
}

#[test]
fn leaving_a_live_channel_stops_its_feed_and_a_restart_starts_a_new_one() {
    let (mut rig, feeds) = on_live_nine();
    feeds.set(live_stream());
    rig.step(T + 6_000);
    feeds.take_calls();
    rig.take();

    rig.fake().restarted();
    rig.step(T + 7_000);
    let commands = rig.take();
    assert!(commands.contains(&Command::ShowStatic), "{commands:?}");
    assert!(!commands.contains(&Command::ShowStandby), "{commands:?}");
    assert!(matches!(
        &feeds.take_calls()[..],
        [FeedCall::Stop, FeedCall::Watch { channel: 9, .. }]
    ));

    // Up from 9 wraps to 3, a scheduled channel.
    rig.press(Key::Next, T + 8_000);
    assert_eq!(feeds.take_calls(), [FeedCall::Stop]);
    assert_eq!(feeds.watching(), None);
    assert_eq!(rig.tv.channel(), Some(3));
}

#[test]
fn a_live_channels_banner_names_the_stream_and_a_tune_checks_it() {
    let (mut rig, feeds) = Rig::live();
    let statuses = FakeStatuses::new();
    rig.tv.set_statuses(Box::new(statuses.clone()));
    statuses.set(
        9,
        LiveStatus {
            live: true,
            title: "lofi radio".into(),
            author: "LofiGirl".into(),
            category: "Music".into(),
        },
    );
    hour_everywhere(&mut rig);
    rig.start();
    rig.go_live(T);
    rig.tv.tune(9);
    assert_eq!(statuses.take_checks(), [9]);

    feeds.set(live_stream());
    rig.step(T + 6_000);
    rig.fake().clip_ended();
    rig.fake().program_started(0);
    rig.step(T + 8_000);
    let banner = rig.tv.banner_shown().unwrap();
    assert_eq!(
        (
            banner.title.as_str(),
            banner.times.as_str(),
            banner.next.as_str()
        ),
        ("lofi radio", "LIVE", "Music · LofiGirl")
    );

    // The stream ends: the banner of the OFF AIR card says so.
    rig.fake().program_ended();
    feeds.set(Feed::Offline);
    rig.step(T + 20_000);
    rig.press(Key::Banner, T + 21_000);
    assert_eq!(rig.tv.banner_shown().unwrap().title, "OFF AIR");
}

#[test]
fn a_hidden_live_channel_is_skipped_while_offline() {
    let (mut rig, _feeds) = Rig::live_with("offline = \"hide\"");
    let statuses = FakeStatuses::new();
    rig.tv.set_statuses(Box::new(statuses.clone()));
    let status = |live| LiveStatus {
        live,
        ..LiveStatus::default()
    };
    hour_everywhere(&mut rig);
    rig.start();
    rig.go_live(T);
    assert_eq!(rig.tv.channel(), Some(3));

    // Before the first check it is listed.
    rig.press(Key::Previous, T + 5_000);
    assert_eq!(rig.tv.channel(), Some(9));
    statuses.set(9, status(false));
    rig.step(T + 6_000);
    rig.press(Key::Previous, T + 7_000);
    assert_eq!(rig.tv.channel(), Some(7));
    rig.press(Key::Next, T + 8_000);
    assert_eq!(rig.tv.channel(), Some(3));
    rig.press(Key::Previous, T + 9_000);
    assert_eq!(rig.tv.channel(), Some(7));

    // Its number still tunes it, and Up from it goes on.
    rig.tv.tune(9);
    rig.press(Key::Next, T + 10_000);
    assert_eq!(rig.tv.channel(), Some(3));

    // Going live while the guide is open lists it once the guide closes.
    rig.press(Key::Previous, T + 11_000);
    rig.press(Key::Guide, T + 12_000);
    statuses.set(9, status(true));
    rig.step(T + 13_000);
    rig.press(Key::Guide, T + 14_000);
    rig.press(Key::Next, T + 16_000);
    assert_eq!(rig.tv.channel(), Some(9));
}
