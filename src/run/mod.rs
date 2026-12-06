//! The TV: the loop that connects the remote, the tuner, the schedule, the
//! player and the banner. `surfcult run` drives it (see [`app::run`]);
//! `docs/reference/run.md` describes it for operators.
//!
//! [`Tv`] holds everything except the [`Store`], which the caller owns and
//! passes to each call. The loop writes only small rows to it: playback
//! history, substitutions and the viewer's settings. The library and the
//! schedules are written by the schedule upkeep (`src/run/upkeep.rs`), on its own
//! thread with its own connection in production. One [`Tv::step`] does what
//! is due at one moment:
//!
//! 1. writes the small rows that waited for the upkeep's lock
//!    ([`Store::flush_deferred`]) and reads the keys pressed since the last
//!    step ([`Input`]);
//! 2. reads the player's events, hands them to the tuner and the driver, and
//!    ticks the tuner;
//! 3. when the tuner's sequence has settled, on a program or on the stand-by
//!    card, hands the screen to the playback driver and shows the banner;
//! 4. lets the driver move the screen to the next event when one starts;
//! 5. clears the banner when its time is up, draws what of the guide or the
//!    menu is due, warms their full-screen drawings once a channel has
//!    settled, and shows, fades or hides the SCTV watermark ([`watermark`]);
//! 6. takes what the upkeep finished, and asks it to keep every channel's
//!    schedule filled when that is due.
//!
//! Nothing here reads the clock or sleeps: every call takes `now_ms`, so
//! tests drive the loop with a virtual clock, a
//! [`FakePlayer`](crate::player::FakePlayer) and a [`FakeInput`](crate::input::FakeInput).
//!
//! # The clock
//!
//! Until the system clock is trusted ([`clock_trusted`]) the TV shows the
//! clock slate ([`Slate::ClockNotSet`]), tunes nothing and writes no
//! schedule: a Pi without network time may think it is 1970, and both the
//! stored events and a new week would be read at the wrong time. Only the
//! quit key works. The clock is checked again every minute; once it is
//! trusted the TV starts as it would have: an upkeep is asked for and the
//! lowest channel is tuned. A clock that later loses its synchronization
//! does not bring the slate back; the schedules just wait for it (the upkeep
//! checks the clock itself before each one).
//!
//! # Schedules
//!
//! Each channel's sources are resolved into program pools from the library
//! cache in the store and its schedule is extended at startup, after every
//! sync that was written, after a web admin change and every hour, but only
//! while the clock is trusted (checked again every minute while it is not).
//! The upkeep does this away from the loop; the loop only says when, and has
//! the driver read the store again when a channel's schedule changed. At
//! startup the TV tunes at once: a channel whose schedule is not written yet
//! shows the stand-by card until the upkeep reports it. A sync that changed
//! the runtime of an item a channel's schedule plays, or removed one,
//! regenerates that channel instead, which keeps the next 30 minutes, and
//! records each program it replaced for a removed item as a substitution. A
//! channel with a source that cannot be resolved (nothing synced yet, or a
//! name the library does not have) is logged with the reason and skipped; it
//! shows the stand-by card once its stored events run out, and the other
//! channels keep working.

pub mod app;
mod clock;
mod covers;
mod driver;
mod guide;
mod live;
mod menu;
mod now;
mod streams;
#[cfg(test)]
mod tests;
mod upkeep;
mod watermark;

use std::collections::{HashMap, HashSet};
use std::thread::{self, JoinHandle};

use guide::{Guide, clock_with_seconds};
use live::Live;
use menu::{CRT_SETTING, Menu, crt_name, next_crt};
use watermark::Watermark;

use crate::clips::{Clip, ClipLibrary, jellyfin_folders};
use crate::config::{Channel, Config, Offline, Picture, Plan};
use crate::input::{Input, Key};
use crate::jellyfin::{JellyfinError, SyncReport};
use crate::library::profile::needs_transcode;
use crate::library::{MediaId, MediaSource};
use crate::live::{LiveFeeds, LiveStatuses, LiveVods, NoStatuses, NoVods, StreamlinkFeeds};
use crate::overlay::{self, DEFAULT_BANNER_MS};
use crate::paint::now_playing::NowPlaying;
use crate::paint::watermark::Form;
use crate::paint::{self, Crt, Image};
use crate::player::{Overlay, Player, PlayerEvent, Slate, Streams, VideoArea};
use crate::server::AdminCommand;
use crate::store::Store;
use crate::timeline::{Lookup, program_from};
use crate::tuner::{State, Timing, Tuner};

pub use clock::{CLOCK_ENV, trusted as clock_trusted};
pub use covers::{COVER_SIDE, Covers, JellyfinCovers};
use driver::{Context, Driver, ProgramStartContext};
pub use now::{day_lines, now_lines};
pub use streams::{JellyfinStreams, jellyfin as jellyfin_streams};
use upkeep::{Here, Inline, Job, Reply, Upkeep};

/// The loop's durations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    /// The tune-in sequence's durations, also used for the driver's start-up
    /// costs and late tolerance.
    pub timing: Timing,
    /// How long the banner stays up.
    pub banner_ms: i64,
    /// How often schedules are extended when nothing else asks for it.
    pub upkeep_every_ms: i64,
    /// How often an untrusted clock is checked again.
    pub clock_retry_ms: i64,
    /// How long a channel number waits for its next digit.
    pub entry_ms: i64,
    /// The CRT pass on the interface.
    pub crt: Crt,
    /// Whether the SCTV watermark shows.
    pub watermark: bool,
}

/// The overlay layer a music channel's picture is drawn in: the cover card,
/// or the now-playing line over the visualizer. It is under every other.
pub const PICTURE_LAYER: u8 = 0;

/// The streamlink a live channel runs when `SURFCULT_STREAMLINK` does not
/// name another, found on `PATH`.
pub const DEFAULT_STREAMLINK: &str = "streamlink";
/// At most this many covers are kept; past it the ones not wanted are
/// dropped.
const KEPT_COVERS: usize = 16;
/// When a song comes on a cover card, the covers of this many of the
/// channel's next songs are asked for too.
const PREFETCH_SONGS: usize = 3;
/// The overlay layer the SCTV watermark is drawn in.
pub const WATERMARK_LAYER: u8 = 8;
/// The overlay layer of the program guide's body, which never changes.
pub const GUIDE_LAYER: u8 = 1;
/// The overlay layer of the guide's slot times and date, over the body.
pub const GUIDE_HEADER_LAYER: u8 = 2;
/// The overlay layer of the guide's clock cell, over the header.
pub const GUIDE_CLOCK_LAYER: u8 = 3;
/// The overlay layer of the guide's channel rows, which scroll.
pub const GUIDE_ROWS_LAYER: u8 = 4;
/// The overlay layer of the guide's focused cell, over the rows.
pub const GUIDE_FOCUS_LAYER: u8 = 5;
/// The overlay layer of the guide's info panel, over the body.
pub const GUIDE_INFO_LAYER: u8 = 6;
/// Every layer the guide draws in.
const GUIDE_LAYERS: [u8; 6] = [
    GUIDE_LAYER,
    GUIDE_HEADER_LAYER,
    GUIDE_CLOCK_LAYER,
    GUIDE_ROWS_LAYER,
    GUIDE_FOCUS_LAYER,
    GUIDE_INFO_LAYER,
];
/// The overlay layer of the Picture menu's background.
pub const MENU_LAYER: u8 = 9;
/// The overlay layer of the Picture menu's list, over the background.
pub const MENU_LIST_LAYER: u8 = 10;

impl Default for Settings {
    fn default() -> Self {
        Self {
            timing: Timing::default(),
            banner_ms: DEFAULT_BANNER_MS,
            upkeep_every_ms: 60 * 60 * 1000,
            clock_retry_ms: 60 * 1000,
            entry_ms: 2000,
            crt: Crt::default(),
            watermark: true,
        }
    }
}

/// What the picture layer shows.
struct PictureShown {
    media: MediaId,
    picture: Picture,
    /// The id the cover was asked for, on a cover card.
    cover: Option<MediaId>,
    /// Whether the card was drawn before its cover arrived.
    waiting: bool,
}

/// How often the loop takes finished background clip probes.
const CLIPS_EVERY_MS: i64 = 5_000;

/// How often the neighbouring channels' streams are asked for again while a
/// channel is on, as their programs change.
const NEIGHBOURS_EVERY_MS: i64 = 5 * 60 * 1000;

/// How long after a channel settles the screens are warmed, so drawing them
/// does not compete with the channel change.
const WARM_AFTER_MS: i64 = 1_000;

const HOUR_MS: i64 = 60 * 60 * 1000;

/// The TV. See the module documentation.
pub struct Tv<P, I> {
    config: Config,
    /// Channel numbers in ascending order, for number entry.
    numbers: Vec<u32>,
    /// `numbers` less the live channels hidden while offline, for Up, Down
    /// and the guide. It changes only while the guide is closed.
    listed: Vec<u32>,
    /// Whether `listed` is due to be worked out again.
    relist: bool,
    tuner: Tuner<P>,
    input: I,
    driver: Driver,
    clips: ClipLibrary,
    streams: Box<dyn Streams>,
    /// The feed of the tuned live channel: streamlink on `PATH` unless
    /// [`set_feeds`](Self::set_feeds) gave another.
    feeds: Box<dyn LiveFeeds>,
    /// The tuned channel's screen while it is a live channel.
    live: Option<Live>,
    /// What the live channels show, for the guide and the banner: nothing
    /// known unless [`set_statuses`](Self::set_statuses) gave a source.
    statuses: Box<dyn LiveStatuses>,
    /// Past broadcasts for live channels with `offline = "vods"`: none
    /// unless [`set_vods`](Self::set_vods) gave a source.
    vods: Box<dyn LiveVods>,
    clock_trusted: Box<dyn FnMut() -> bool>,
    settings: Settings,
    channel: Option<u32>,
    /// When the tune that is on screen settled.
    settled_ms: i64,
    banner_pending: bool,
    banner_until_ms: Option<i64>,
    /// What the banner said the last time it was shown.
    banner_shown: Option<overlay::Banner>,
    /// The channel number being typed: its value, its digits and when it
    /// is tuned if no digit follows.
    entry: Option<(u32, usize, i64)>,
    /// The program guide, while it is open.
    guide: Option<Guide>,
    /// The Picture menu, while it is open.
    menu: Option<Menu>,
    /// The guide's body and the menu's background with the CRT pass, kept
    /// for each level: neither ever changes, and the pass over a whole screen
    /// is slow. [`warm_screens`](Self::warm_screens) draws them for the
    /// level in use before they are asked for.
    guide_bodies: Screens,
    menu_backgrounds: Screens,
    watermark: Watermark,
    /// What the watermark layer shows now: the form and opacity.
    watermark_shown: Option<(Form, f32)>,
    /// Each form drawn at full opacity with the CRT pass, made on first use.
    watermark_bitmaps: HashMap<Form, Overlay>,
    /// Where schedule upkeep runs: [`Inline`] unless
    /// [`set_upkeep`](Self::set_upkeep) gave another.
    upkeep: Box<dyn Upkeep>,
    /// When the next upkeep is due, or while the clock slate is up, the next
    /// clock check.
    upkeep_due_ms: i64,
    /// An upkeep's clip listing was asked for and has not come back. The
    /// keep that follows it covers any upkeep asked for meanwhile.
    listing: bool,
    /// The picture the player was last told to play programs with.
    picture: Option<Picture>,
    /// What the picture layer shows now.
    picture_shown: Option<PictureShown>,
    /// Where covers come from; none in tests unless a test gives one.
    covers: Option<Box<dyn Covers>>,
    /// Covers that arrived, by the id they were asked for.
    cover_images: HashMap<MediaId, Option<Image>>,
    /// Covers asked for that have not arrived.
    covers_asked: HashSet<MediaId>,
    /// The cover of the song on the cover card and of the next songs. A
    /// full cache keeps these.
    covers_wanted: Vec<MediaId>,
    /// When finished clip probes are next taken from the library.
    clips_due_ms: i64,
    /// When the streams of the neighbouring channels' programs are next
    /// asked for; `None` until a tune lands.
    neighbours_due_ms: Option<i64>,
    /// The clip issues already logged, so each is logged once.
    clip_issues: HashSet<String>,
    /// The clock slate is up until the clock is trusted.
    waiting_for_clock: bool,
    quit: bool,
}

impl<P: Player, I: Input> Tv<P, I> {
    /// A TV that plays `config`'s channels on `player`, reads keys from
    /// `input` and takes tune-in clips from the scanned pool
    /// `config.tune_in_pool` in `clips`. `streams` stops the transcodes of
    /// programs that leave the screen; `clock_trusted` says whether
    /// schedules may be written ([`clock_trusted`] in production).
    pub fn new(
        config: Config,
        player: P,
        input: I,
        clips: ClipLibrary,
        streams: Box<dyn Streams>,
        clock_trusted: Box<dyn FnMut() -> bool>,
        settings: Settings,
    ) -> Self {
        let tune_in: Vec<Clip> = clips
            .pool(&config.tune_in_pool)
            .map(|pool| pool.clips().to_vec())
            .unwrap_or_default();
        if tune_in.is_empty() && clips.pending() == 0 {
            eprintln!(
                "surfcult: the tune-in pool {:?} has no clips; a channel change goes straight to the program",
                config.tune_in_pool
            );
        }
        if clips.pending() > 0 {
            eprintln!("surfcult: probing {} new clips", clips.pending());
        }
        let mut numbers: Vec<u32> = config.channels.iter().map(|c| c.number).collect();
        numbers.sort_unstable();
        let upkeep = Box::new(Inline::new(&config));
        let mut tv = Self {
            config,
            listed: numbers.clone(),
            relist: false,
            numbers,
            tuner: Tuner::new(player, tune_in, settings.timing),
            input,
            driver: Driver::new(settings.timing),
            clips,
            streams,
            feeds: Box::new(StreamlinkFeeds::new(DEFAULT_STREAMLINK)),
            live: None,
            statuses: Box::new(NoStatuses),
            vods: Box::new(NoVods),
            clock_trusted,
            settings,
            channel: None,
            settled_ms: 0,
            banner_pending: false,
            banner_until_ms: None,
            banner_shown: None,
            entry: None,
            guide: None,
            menu: None,
            guide_bodies: Screens::default(),
            menu_backgrounds: Screens::default(),
            watermark: Watermark::default(),
            watermark_shown: None,
            watermark_bitmaps: HashMap::new(),
            upkeep,
            upkeep_due_ms: 0,
            listing: false,
            picture: None,
            picture_shown: None,
            covers: None,
            cover_images: HashMap::new(),
            covers_asked: HashSet::new(),
            covers_wanted: Vec::new(),
            clips_due_ms: 0,
            neighbours_due_ms: None,
            clip_issues: HashSet::new(),
            waiting_for_clock: false,
            quit: false,
        };
        tv.log_clip_issues();
        tv
    }

    /// Takes album covers for the cover card from `covers`. Without them
    /// the card shows the surfcult mark in place of a cover.
    pub fn set_covers(&mut self, covers: Box<dyn Covers>) {
        self.covers = Some(covers);
    }

    /// Opens live channels' streams with `feeds` in place of streamlink on
    /// `PATH`.
    pub fn set_feeds(&mut self, feeds: Box<dyn LiveFeeds>) {
        self.feeds = feeds;
    }

    /// Takes what the live channels show from `statuses`, such as a
    /// [`StatusWorker`](crate::live::StatusWorker).
    pub fn set_statuses(&mut self, statuses: Box<dyn LiveStatuses>) {
        self.statuses = statuses;
    }

    /// Runs schedule upkeep with `upkeep`, such as an
    /// `UpkeepThread`, instead of on the loop's
    /// thread. Call it before [`start`](Self::start).
    pub fn set_upkeep(&mut self, upkeep: Box<dyn Upkeep>) {
        self.upkeep = upkeep;
    }

    /// Shows the stand-by card, asks for an upkeep and tunes the lowest
    /// channel. While the clock is not trusted, shows the clock slate
    /// instead and does the rest once it is.
    pub fn start(&mut self, now_ms: i64, store: &mut Store) {
        self.load_viewer_settings(store);
        self.save_clip_probes(store);
        if !(self.clock_trusted)() {
            eprintln!(
                "surfcult: the clock is not synchronized; showing the clock slate until it is"
            );
            self.show_clock_slate();
            self.waiting_for_clock = true;
            self.upkeep_due_ms = now_ms.saturating_add(self.settings.clock_retry_ms);
            return;
        }
        if let Err(e) = self.tuner.player_mut().show_standby() {
            eprintln!("surfcult: cannot show the stand-by card: {e}");
        }
        self.begin(now_ms, store);
    }

    /// Takes live channels' past broadcasts from `vods`, such as a
    /// [`VodWorker`](crate::live::VodWorker).
    pub fn set_vods(&mut self, vods: Box<dyn LiveVods>) {
        self.vods = vods;
    }

    /// Asks for an upkeep and tunes the lowest channel without waiting for
    /// it. An [`Inline`] upkeep is done before the tune.
    fn begin(&mut self, now_ms: i64, store: &mut Store) {
        self.request_upkeep(now_ms, store);
        self.upkeep_replies(now_ms, store);
        if let Some(&first) = self.numbers.first() {
            self.tune(first);
            // Asks for the program's stream now rather than at the first step.
            self.tuner.tick(now_ms, store, store, self.streams.as_mut());
        } else {
            eprintln!("surfcult: the config has no channels");
        }
    }

    /// Does what is due at `now_ms`. See the module documentation.
    pub fn step(&mut self, now_ms: i64, store: &mut Store) {
        if let Err(e) = store.flush_deferred() {
            eprintln!("surfcult: {e}");
        }
        if self.waiting_for_clock {
            self.wait_for_clock(now_ms, store);
            return;
        }
        for key in self.input.poll(now_ms) {
            self.key(key, now_ms, store);
        }
        if let Some((number, _, due_ms)) = self.entry
            && now_ms >= due_ms
        {
            self.finish_entry(number);
        }
        self.pump(now_ms, store);
        self.settle(now_ms, store);
        if let Some(live) = &mut self.live
            && live.step(
                now_ms,
                self.feeds.as_mut(),
                self.vods.as_mut(),
                &mut self.tuner,
                self.settings.timing.live_start_ms,
            )
        {
            self.land_live(now_ms);
        }
        let mut cx = Context {
            player: self.tuner.player_mut(),
            store,
            clips: &self.clips,
            streams: self.streams.as_mut(),
            filler: filler(&self.config, &self.clips, self.channel),
        };
        self.driver.step(now_ms, &mut cx);
        if self.statuses.changed() {
            self.relist = true;
            if let Some(guide) = self.guide.as_mut() {
                // Redrawn with the new titles at once.
                guide.drawn_for = None;
            }
        }
        if self.relist && self.guide.is_none() {
            self.relist = false;
            self.listed = self
                .numbers
                .iter()
                .copied()
                .filter(|&n| !self.hidden(n))
                .collect();
        }
        self.banner(now_ms, store);
        self.draw_guide(now_ms, store);
        self.draw_menu();
        self.warm_screens(now_ms);
        self.show_picture(store);
        self.show_watermark(now_ms);
        if self.neighbours_due_ms.is_some_and(|due| now_ms >= due) {
            self.neighbours_due_ms = Some(now_ms.saturating_add(NEIGHBOURS_EVERY_MS));
            self.prefetch_neighbours(now_ms, store);
        }
        if now_ms >= self.clips_due_ms {
            self.clips_due_ms = now_ms.saturating_add(CLIPS_EVERY_MS);
            if self.clips.collect() {
                self.clips_changed(store);
            }
        }
        if now_ms >= self.upkeep_due_ms {
            self.request_upkeep(now_ms, store);
        }
        self.upkeep_replies(now_ms, store);
    }

    /// A step while the clock slate is up: only the quit key works, and once
    /// the clock is trusted the TV starts.
    fn wait_for_clock(&mut self, now_ms: i64, store: &mut Store) {
        for key in self.input.poll(now_ms) {
            if key == Key::Quit {
                self.quit = true;
            }
        }
        while let Some(event) = self.tuner.player_mut().poll_event() {
            if event == PlayerEvent::Restarted {
                self.show_clock_slate();
            }
        }
        // Syncs the upkeep thread applied meanwhile are logged.
        self.upkeep_replies(now_ms, store);
        if now_ms < self.upkeep_due_ms {
            return;
        }
        if (self.clock_trusted)() {
            eprintln!("surfcult: the clock is synchronized; starting");
            self.waiting_for_clock = false;
            self.begin(now_ms, store);
        } else {
            self.upkeep_due_ms = now_ms.saturating_add(self.settings.clock_retry_ms);
        }
    }

    fn show_clock_slate(&mut self) {
        if let Err(e) = self.tuner.player_mut().show_slate(Slate::ClockNotSet) {
            eprintln!("surfcult: cannot show the clock slate: {e}");
        }
    }

    /// A sync result was written to `store` at `now_ms` by something other
    /// than the upkeep thread, as tests do. The upkeep follows a written
    /// library as it does its own syncs: every schedule is extended, and a
    /// channel whose items changed runtime or left is regenerated.
    pub fn synced(
        &mut self,
        now_ms: i64,
        store: &mut Store,
        result: Result<SyncReport, JellyfinError>,
    ) {
        if let Ok(report) = &result
            && report.written
        {
            self.send_upkeep(Job::Library(report.changes.clone()), store);
        }
        self.sync_done(now_ms, store, result);
        self.upkeep_replies(now_ms, store);
    }

    /// Logs a sync's result, and asks for an upkeep when it wrote a new
    /// library. A failed sync is logged; the cache keeps the last good
    /// library. An unchanged library leaves the schedules as they were; the
    /// hourly upkeep keeps them filled.
    fn sync_done(
        &mut self,
        now_ms: i64,
        store: &mut Store,
        result: Result<SyncReport, JellyfinError>,
    ) {
        match result {
            Ok(report) => {
                eprintln!(
                    "surfcult: library synced: {} items, {} collections, {} skipped{}",
                    report.items,
                    report.collections,
                    report.skipped,
                    if report.written { "" } else { ", unchanged" }
                );
                let changes = &report.changes;
                if !changes.is_empty() {
                    eprintln!(
                        "surfcult: library changed: {} renamed, {} with a new runtime, {} gone",
                        changes.renamed.len(),
                        changes.resized.len(),
                        changes.vanished.len()
                    );
                }
                if report.written {
                    self.forget_guide_listings();
                    self.reload_jellyfin_clips(store);
                }
                // While the clock slate is up, the start asks for one.
                if report.written && !self.waiting_for_clock {
                    self.request_upkeep(now_ms, store);
                }
            }
            Err(e) => {
                eprintln!("surfcult: the library sync failed; keeping the cached library: {e}")
            }
        }
    }

    /// Whether the viewer asked to quit.
    pub fn quit_requested(&self) -> bool {
        self.quit
    }

    /// Stops the transcodes and the player. Dropping an `MpvPlayer` then
    /// ends MPV.
    pub fn shut_down(&mut self) {
        self.streams.stop_all();
        self.feeds.stop();
        self.live = None;
        if let Err(e) = self.tuner.stop() {
            eprintln!("surfcult: cannot stop the player: {e}");
        }
    }

    /// The channel tuned last.
    pub fn channel(&self) -> Option<u32> {
        self.channel
    }

    /// What the banner said the last time it was shown, if it was.
    pub fn banner_shown(&self) -> Option<&overlay::Banner> {
        self.banner_shown.as_ref()
    }

    /// The CRT filter in use.
    pub fn crt(&self) -> Crt {
        self.settings.crt
    }

    /// Carries out a request from the web admin, as the remote or the menu
    /// would. A channel the config does not have is ignored.
    pub fn admin(&mut self, command: AdminCommand, now_ms: i64, store: &mut Store) {
        match command {
            AdminCommand::Tune(channel) => {
                if self.numbers.contains(&channel) {
                    self.entry = None;
                    self.tune(channel);
                }
            }
            AdminCommand::SetCrt(crt) => self.choose_crt(crt, store),
            AdminCommand::Reconfigure(config) => self.reconfigure(*config, now_ms, store),
        }
    }

    /// Takes the channels of `config`, the file the web admin just wrote,
    /// and regenerates the schedule of each channel whose settings changed
    /// from 30 minutes on ([`crate::schedule::FREEZE_MS`]). The rest of `config` is
    /// the same as the running one; the server checks that.
    fn reconfigure(&mut self, config: Config, now_ms: i64, store: &mut Store) {
        let mut changed = Vec::new();
        for channel in &config.channels {
            if self.channel_config(channel.number) != Some(channel) {
                eprintln!(
                    "surfcult: channel {} changed in the web admin; regenerating its schedule",
                    channel.number
                );
                changed.push(channel.number);
            }
        }
        self.config.channels = config.channels;
        self.relist = true;
        self.forget_guide_listings();
        let channels = self.config.channels.clone();
        self.send_upkeep(Job::Reconfigure { channels, changed }, store);
        self.request_upkeep(now_ms, store);
        self.upkeep_replies(now_ms, store);
    }

    pub fn player(&self) -> &P {
        self.tuner.player()
    }

    pub fn player_mut(&mut self) -> &mut P {
        self.tuner.player_mut()
    }

    pub fn input_mut(&mut self) -> &mut I {
        &mut self.input
    }

    pub fn tuner_state(&self) -> &State {
        self.tuner.state()
    }

    fn key(&mut self, key: Key, now_ms: i64, store: &mut Store) {
        if self.menu.is_some() && self.menu_key(key, store) {
            return;
        }
        if self.guide.is_some() && self.guide_key(key, now_ms) {
            return;
        }
        match key {
            Key::Digit(d) => {
                let (number, digits, _) = self.entry.unwrap_or((0, 0, 0));
                let number = number.saturating_mul(10).saturating_add(u32::from(d));
                let digits = digits + 1;
                // The widest channel number, and at least two digits, ends
                // the entry without waiting.
                let width = self.numbers.last().map_or(0, |n| n.to_string().len());
                if digits >= width.max(2) {
                    self.finish_entry(number);
                } else {
                    self.entry = Some((number, digits, now_ms + self.settings.entry_ms));
                }
            }
            Key::Next | Key::Previous => {
                self.entry = None;
                if let Some(target) = self.neighbour(key == Key::Next) {
                    self.tune(target);
                }
            }
            Key::Banner => self.banner_pending = self.driver.following() || self.live.is_some(),
            Key::Quit => self.quit = true,
            Key::Guide => self.open_guide(now_ms),
            // Not used yet: the menu and the volume come later.
            Key::Menu => self.open_menu(),
            // Not used yet: the volume comes later.
            Key::Back | Key::Mute | Key::VolumeUp | Key::VolumeDown | Key::Left | Key::Right => {}
        }
    }

    /// Ends number entry: tunes `number` when there is such a channel and
    /// ignores it otherwise.
    fn finish_entry(&mut self, number: u32) {
        self.entry = None;
        if self.numbers.contains(&number) {
            self.tune(number);
        }
    }

    /// The listed channel after (or before) the current one, wrapping
    /// around. The current one need not be listed.
    fn neighbour(&self, up: bool) -> Option<u32> {
        let listed = &self.listed;
        match self.channel {
            None => listed.first(),
            Some(c) if up => listed.iter().find(|&&n| n > c).or(listed.first()),
            Some(c) => listed.iter().rev().find(|&&n| n < c).or(listed.last()),
        }
        .copied()
    }

    /// Whether channel `number` is a live channel hidden while offline
    /// that was offline when last checked.
    fn hidden(&self, number: u32) -> bool {
        self.channel_config(number).is_some_and(|c| {
            matches!(
                c.plan,
                Plan::Live {
                    offline: Offline::Hide,
                    ..
                }
            )
        }) && self.statuses.status(number).is_some_and(|s| !s.live)
    }

    fn tune(&mut self, channel: u32) {
        self.neighbours_due_ms = None;
        self.streams.stop_all();
        if self.live.take().is_some() {
            self.feeds.stop();
        }
        self.driver.leave();
        self.banner_pending = false;
        // Static replaces the screen, and the banner with it.
        self.banner_until_ms = None;
        self.watermark.leave();
        self.close_guide();
        self.close_menu();
        self.channel = Some(channel);
        let picture = self.channel_config(channel).and_then(|c| c.picture);
        if picture != self.picture {
            if let Err(e) = self.tuner.player_mut().set_picture(picture) {
                eprintln!("surfcult: cannot set the picture for channel {channel}: {e}");
            }
            self.picture = picture;
        }
        match self.channel_config(channel).map(|c| c.plan.clone()) {
            Some(Plan::Live {
                url,
                quality,
                offline,
            }) => {
                self.tuner.cancel();
                self.statuses.check(channel);
                let vods_login = (offline == Offline::Vods)
                    .then(|| crate::live::twitch_login(&url))
                    .flatten();
                self.live = Some(Live::tune(
                    channel,
                    &url,
                    &quality,
                    vods_login,
                    self.feeds.as_mut(),
                    self.tuner.player_mut(),
                ));
            }
            _ => self.tuner.tune(channel),
        }
    }

    /// The live channel on screen landed: on its stream, or on the OFF AIR
    /// card. Shows the banner.
    fn land_live(&mut self, now_ms: i64) {
        self.settled_ms = now_ms;
        self.banner_pending = true;
    }

    /// Hands the player's events to the tuner and the driver, then ticks the
    /// tuner.
    fn pump(&mut self, now_ms: i64, store: &mut Store) {
        while let Some(event) = self.tuner.player_mut().poll_event() {
            match event {
                PlayerEvent::Restarted => {
                    eprintln!("surfcult: the player was restarted; tuning the channel again");
                    self.streams.stop_all();
                    self.driver.leave();
                    self.banner_pending = false;
                    self.banner_until_ms = None;
                    // The restart took the overlays and the video area with
                    // it.
                    self.watermark.leave();
                    self.watermark_shown = None;
                    self.guide = None;
                    self.menu = None;
                }
                PlayerEvent::ProgramStarted {
                    position_ms,
                    duration_ms,
                } if self.driver.following() => {
                    let mut cx = ProgramStartContext {
                        player: self.tuner.player_mut(),
                        clips: &self.clips,
                        store,
                        filler: filler(&self.config, &self.clips, self.channel),
                    };
                    self.driver
                        .program_started(now_ms, position_ms, duration_ms, &mut cx);
                }
                PlayerEvent::Failed if self.driver.following() => {
                    let mut cx = Context {
                        player: self.tuner.player_mut(),
                        store,
                        clips: &self.clips,
                        streams: self.streams.as_mut(),
                        filler: filler(&self.config, &self.clips, self.channel),
                    };
                    self.driver.item_failed(now_ms, &mut cx);
                }
                _ => {}
            }
            if let Some(live) = &mut self.live
                && live.event(event, self.feeds.as_mut(), self.tuner.player_mut())
            {
                self.land_live(now_ms);
            }
            self.tuner.handle(event, now_ms);
            if event == PlayerEvent::Restarted
                && self.live.is_none()
                && *self.tuner.state() == State::Idle
                && let Err(e) = self.tuner.player_mut().show_standby()
            {
                eprintln!("surfcult: cannot show the stand-by card: {e}");
            }
        }
        self.tuner.tick(now_ms, store, store, self.streams.as_mut());
    }

    /// When the tuner's sequence has settled, gives the screen to the driver
    /// and asks for the banner.
    fn settle(&mut self, now_ms: i64, store: &mut Store) {
        if self.driver.following() {
            return;
        }
        match self.tuner.state().clone() {
            State::Live { channel } => {
                self.settled_ms = now_ms;
                self.driver.join_live(channel, now_ms, store);
                self.banner_pending = true;
                self.watermark.landed(now_ms);
                self.neighbours_due_ms = Some(now_ms);
            }
            State::Failed { channel, reason } => {
                self.settled_ms = now_ms;
                eprintln!("surfcult: channel {channel}: {reason}");
                if !reason.shows_standby()
                    && let Err(e) = self.tuner.player_mut().show_standby()
                {
                    eprintln!("surfcult: channel {channel}: cannot show the stand-by card: {e}");
                }
                self.driver.join_standby(channel, now_ms, store);
                self.banner_pending = true;
                self.watermark.landed(now_ms);
                self.neighbours_due_ms = Some(now_ms);
            }
            State::Idle
            | State::Static { .. }
            | State::ClipPlaying { .. }
            | State::AwaitingProgram { .. } => {}
        }
    }

    /// Shows the banner when it was asked for and clears it when its time is
    /// up.
    fn banner(&mut self, now_ms: i64, store: &Store) {
        if self.banner_pending {
            self.banner_pending = false;
            if let Some(channel) = self.channel.and_then(|n| self.channel_config(n)) {
                let tz = self.config.timezone;
                let banner = match (&channel.plan, &self.live) {
                    (Plan::Live { .. }, Some(live)) if live.rerun().is_some() => {
                        let title = live.rerun().unwrap_or_default();
                        overlay::rerun_banner(channel, title, now_ms, tz)
                    }
                    (Plan::Live { .. }, Some(live)) => {
                        let status = self.statuses.status(channel.number);
                        overlay::live_banner(channel, status.as_ref(), live.off_air(), now_ms, tz)
                    }
                    _ => overlay::banner(channel, store, now_ms, tz),
                };
                let bitmap = paint::finish(paint::banner::canvas(&banner), self.settings.crt);
                match self.tuner.player_mut().show_banner(&bitmap) {
                    Ok(()) => {
                        self.banner_until_ms = Some(now_ms.saturating_add(self.settings.banner_ms));
                        self.banner_shown = Some(banner);
                    }
                    Err(e) => eprintln!("surfcult: cannot show the banner: {e}"),
                }
            }
        }
        if self.banner_until_ms.is_some_and(|until| now_ms >= until) {
            self.banner_until_ms = None;
            if let Err(e) = self.tuner.player_mut().clear_banner() {
                eprintln!("surfcult: cannot clear the banner: {e}");
            }
        }
    }

    /// Applies the viewer's stored choices over the environment's defaults.
    /// A stored value that does not parse is logged and ignored.
    fn load_viewer_settings(&mut self, store: &Store) {
        match store.viewer_setting(CRT_SETTING) {
            Ok(Some(text)) => match Crt::parse(&text) {
                Some(crt) => self.apply_crt(crt),
                None => eprintln!("surfcult: ignoring the stored CRT filter {text:?}"),
            },
            Ok(None) => {}
            Err(e) => eprintln!("surfcult: cannot read the viewer's settings: {e}"),
        }
    }

    /// Uses `crt` for everything drawn from now on: the banner, the
    /// watermark, the guide and the menu.
    fn apply_crt(&mut self, crt: Crt) {
        self.settings.crt = crt;
        self.watermark_bitmaps.clear();
        if let Some(guide) = self.guide.as_mut() {
            guide.redraw();
        }
    }

    /// The viewer chose `crt`, in the menu or the web admin: use it, store
    /// it, and draw the menu again if it is open.
    fn choose_crt(&mut self, crt: Crt, store: &mut Store) {
        self.apply_crt(crt);
        if let Err(e) = store.set_viewer_setting(CRT_SETTING, &crt_name(crt).to_lowercase()) {
            eprintln!("surfcult: cannot store the CRT filter: {e}");
        }
        if let Some(menu) = self.menu.as_mut() {
            menu.stale = true;
        }
    }

    /// A key while the menu is open. Returns whether the menu used it; a
    /// key it does not use goes on to the usual handling.
    fn menu_key(&mut self, key: Key, store: &mut Store) -> bool {
        match key {
            Key::Banner => {
                self.choose_crt(next_crt(self.settings.crt), store);
                true
            }
            // One setting so far: nothing to move between.
            Key::Next | Key::Previous => true,
            Key::Menu | Key::Back => {
                self.close_menu();
                true
            }
            // The guide key or a channel number closes the menu and does
            // what it usually does.
            Key::Guide | Key::Digit(_) => {
                self.close_menu();
                false
            }
            _ => false,
        }
    }

    /// Opens the Picture menu over the whole screen. The guide closes, the
    /// banner goes, and the watermark hides while the menu is open.
    fn open_menu(&mut self) {
        self.close_guide();
        self.menu = Some(Menu::new());
        if self.banner_until_ms.take().is_some()
            && let Err(e) = self.tuner.player_mut().clear_banner()
        {
            eprintln!("surfcult: cannot clear the banner: {e}");
        }
    }

    /// Closes the menu, if it is open.
    fn close_menu(&mut self) {
        if self.menu.take().is_none() {
            return;
        }
        for layer in [MENU_LIST_LAYER, MENU_LAYER] {
            if let Err(e) = self.tuner.player_mut().clear_overlay(layer) {
                eprintln!("surfcult: cannot clear the menu: {e}");
            }
        }
    }

    /// Draws the menu when it is open and has changed: the list, and the
    /// background when the menu opens or the CRT level changes.
    fn draw_menu(&mut self) {
        let crt = self.settings.crt;
        let Some(menu) = self.menu.as_mut().filter(|m| m.stale) else {
            return;
        };
        let view = menu.view(crt);
        let player = self.tuner.player_mut();
        if menu.background != Some(crt) {
            let background = self
                .menu_backgrounds
                .at(crt, || paint::menu::draw_background(&view));
            match player.show_overlay(MENU_LAYER, background) {
                Ok(()) => menu.background = Some(crt),
                Err(e) => eprintln!("surfcult: cannot show the menu: {e}"),
            }
        }
        menu.stale = false;
        let list = paint::menu::draw_list(&view, crt);
        if let Err(e) = player.show_overlay(MENU_LIST_LAYER, &list) {
            eprintln!("surfcult: cannot show the menu: {e}");
        }
    }

    /// Once a channel has been on for [`WARM_AFTER_MS`], has the guide's
    /// body and then the menu's background drawn at the CRT level in use, on
    /// a thread of their own, so the first open does not wait for them.
    fn warm_screens(&mut self, now_ms: i64) {
        if !self.driver.following() || now_ms - self.settled_ms < WARM_AFTER_MS {
            return;
        }
        let crt = self.settings.crt;
        if self.guide_bodies.warm(crt, paint::guide::draw_body) {
            self.menu_backgrounds.warm(crt, move || {
                paint::menu::draw_background(&Menu::new().view(crt))
            });
        }
    }

    /// A key while the guide is open. Returns whether the guide used it;
    /// a key it does not use goes on to the usual handling.
    fn guide_key(&mut self, key: Key, now_ms: i64) -> bool {
        let count = self.listed.len();
        // A key during the scroll only stops it.
        if self
            .guide
            .as_mut()
            .is_some_and(|guide| guide.touch(now_ms, count))
        {
            return true;
        }
        match key {
            Key::Next | Key::Previous => {
                if let Some(guide) = self.guide.as_mut() {
                    guide.step(key == Key::Next, count);
                }
                true
            }
            Key::Left | Key::Right => {
                if let Some(guide) = self.guide.as_mut() {
                    guide.shift(key == Key::Right);
                }
                true
            }
            Key::Banner => {
                let target = self
                    .guide
                    .as_ref()
                    .and_then(|g| self.listed.get(g.focus()).copied());
                self.close_guide();
                if let Some(target) = target
                    && Some(target) != self.channel
                {
                    self.tune(target);
                }
                true
            }
            Key::Guide | Key::Back => {
                self.close_guide();
                true
            }
            // A channel number closes the guide and is entered as usual.
            Key::Digit(_) => {
                self.close_guide();
                false
            }
            _ => false,
        }
    }

    /// Has an open guide read the listings again the next time its focus or
    /// its grid moves: the schedule, the channels or the library changed.
    fn forget_guide_listings(&mut self) {
        if let Some(guide) = self.guide.as_mut() {
            guide.forget();
        }
    }

    /// Opens the guide on the channel being watched and moves the video
    /// into the top-right quarter. The banner goes; the watermark hides
    /// while the guide is open.
    fn open_guide(&mut self, now_ms: i64) {
        if self.listed.is_empty() {
            return;
        }
        // The channel being watched, or the next listed one when it is hidden.
        let index = self
            .channel
            .and_then(|c| self.listed.iter().position(|&n| n >= c))
            .unwrap_or(0);
        self.guide = Some(Guide::new(index, self.listed.len(), now_ms));
        let player = self.tuner.player_mut();
        if self.banner_until_ms.take().is_some()
            && let Err(e) = player.clear_banner()
        {
            eprintln!("surfcult: cannot clear the banner: {e}");
        }
        if let Err(e) = player.set_video_area(VideoArea::TopRight) {
            eprintln!("surfcult: cannot move the video for the guide: {e}");
        }
    }

    /// Closes the guide, if it is open, and gives the video the whole
    /// screen again.
    fn close_guide(&mut self) {
        if self.guide.take().is_none() {
            return;
        }
        let player = self.tuner.player_mut();
        for layer in GUIDE_LAYERS {
            if let Err(e) = player.clear_overlay(layer) {
                eprintln!("surfcult: cannot clear the guide: {e}");
            }
        }
        if let Err(e) = player.set_video_area(VideoArea::Full) {
            eprintln!("surfcult: cannot give the video the whole screen: {e}");
        }
    }

    /// Draws what of the open guide changed: the focused cell and the info
    /// panel when the focus moved, also the rows and the header when the
    /// grid moved to another half hour, the clock when its second changed,
    /// and the rows' and the focused cell's place when the rows scroll. A
    /// step with none of that to do may draw rows that are off screen.
    fn draw_guide(&mut self, now_ms: i64, store: &Store) {
        let Some(mut guide) = self.guide.take() else {
            return;
        };
        let timezone = self.config.timezone;
        let crt = self.settings.crt;
        let top = guide.top_row(now_ms, self.listed.len());
        if guide.drawn_for != Some((guide.from(now_ms), guide.focus())) {
            self.draw_guide_layers(&mut guide, top, now_ms, store);
        } else if guide.shown_row.is_some_and(|shown| shown != top) {
            let player = self.tuner.player_mut();
            if move_guide_rows(player, &mut guide, top, crt) {
                show_guide_focus(player, &mut guide, top, crt);
            }
        } else if let Some(shown) = guide.shown_row {
            fill_guide_rows(self.tuner.player_mut(), &mut guide, shown, now_ms, crt);
        }
        let clock = clock_with_seconds(now_ms, timezone);
        if guide.clock_drawn.as_deref() != Some(clock.as_str()) {
            let cell = paint::finish(paint::guide::draw_clock(&clock), crt);
            if let Err(e) = self
                .tuner
                .player_mut()
                .show_overlay(GUIDE_CLOCK_LAYER, &cell)
            {
                eprintln!("surfcult: cannot show the guide's clock: {e}");
            }
            guide.clock_drawn = Some(clock);
        }
        self.guide = Some(guide);
    }

    /// Draws the guide's layers other than the clock after the focus or the
    /// window changed, with the rows shown from their row `top`. The body is
    /// shown once, the header and the rows when they may differ.
    fn draw_guide_layers(&mut self, guide: &mut Guide, top: u32, now_ms: i64, store: &Store) {
        let crt = self.settings.crt;
        let from = guide.from(now_ms);
        let focus = guide.focus();
        let channels: Vec<&Channel> = self
            .listed
            .iter()
            .filter_map(|n| self.config.channels.iter().find(|c| c.number == *n))
            .collect();
        guide.set_live(
            channels
                .iter()
                .filter(|c| matches!(c.plan, Plan::Live { .. }))
                .map(|c| {
                    (
                        c.number,
                        overlay::live_title(self.statuses.status(c.number).as_ref()),
                    )
                })
                .collect(),
        );
        let (view, changed) = guide.view(&channels, store, now_ms, self.config.timezone);
        let view = view.clone();
        let player = self.tuner.player_mut();
        let opened = guide.backdrop.is_none();
        if opened {
            let body = self.guide_bodies.at(crt, paint::guide::draw_body);
            match player.show_overlay(GUIDE_LAYER, body) {
                Ok(()) => guide.backdrop = Some(paint::guide::backdrop(body)),
                Err(e) => eprintln!("surfcult: cannot show the guide: {e}"),
            }
        }
        if opened || changed.header {
            let header = paint::guide::draw_header(&view, crt);
            if let Err(e) = player.show_overlay(GUIDE_HEADER_LAYER, &header) {
                eprintln!("surfcult: cannot show the guide's header: {e}");
            }
            if let Some(backdrop) = guide.backdrop.as_mut() {
                paint::guide::under_rows(backdrop, &header);
            }
        }
        if changed.rows {
            guide.new_rows();
        }
        if guide.shown_row != Some(top) {
            move_guide_rows(player, guide, top, crt);
        }
        guide.focus_cells.clear();
        show_guide_focus(player, guide, top, crt);
        let info = paint::guide::draw_info(&view.info, crt);
        if let Err(e) = player.show_overlay(GUIDE_INFO_LAYER, &info) {
            eprintln!("surfcult: cannot show the guide's info panel: {e}");
        }
        guide.drawn_for = Some((from, focus));
    }

    /// Shows the watermark in the form and at the opacity due at `now_ms`,
    /// or clears it, when that changed since the last step.
    fn show_watermark(&mut self, now_ms: i64) {
        if !self.settings.watermark {
            return;
        }
        let want = if self.driver.following() && self.guide.is_none() && self.menu.is_none() {
            self.watermark.at(now_ms, self.driver.on_break())
        } else {
            None
        };
        if want == self.watermark_shown {
            return;
        }
        let result = match want {
            Some((form, opacity)) => {
                let crt = self.settings.crt;
                let base = self
                    .watermark_bitmaps
                    .entry(form)
                    .or_insert_with(|| paint::finish(paint::watermark::draw(form), crt));
                let mut bitmap = base.clone();
                paint::fade(&mut bitmap, opacity * paint::watermark::OPACITY);
                self.tuner
                    .player_mut()
                    .show_overlay(WATERMARK_LAYER, &bitmap)
            }
            None => self.tuner.player_mut().clear_overlay(WATERMARK_LAYER),
        };
        if let Err(e) = result {
            eprintln!("surfcult: cannot show the watermark: {e}");
        }
        // Recorded even after an error, so a broken player is not asked
        // again on every step.
        self.watermark_shown = want;
    }

    /// On a music channel, shows the picture of the song on screen in its
    /// layer: the cover card, redrawn when the cover arrives, or the
    /// now-playing line over the visualizer. Clears it for anything else on
    /// screen, and while the guide or the menu is open.
    fn show_picture(&mut self, store: &Store) {
        if let Some(covers) = self.covers.as_mut() {
            for (id, image) in covers.take() {
                self.covers_asked.remove(&id);
                if self.cover_images.len() >= KEPT_COVERS {
                    let wanted = &self.covers_wanted;
                    self.cover_images.retain(|kept, _| wanted.contains(kept));
                }
                self.cover_images.insert(id, image);
            }
        }
        let picture = self
            .channel
            .and_then(|n| self.channel_config(n))
            .and_then(|c| c.picture);
        let want = match picture {
            Some(picture) if self.guide.is_none() && self.menu.is_none() => {
                self.driver.program().map(|media| (picture, media.clone()))
            }
            _ => None,
        };
        let Some((picture, media)) = want else {
            if self.picture_shown.take().is_some()
                && let Err(e) = self.tuner.player_mut().clear_overlay(PICTURE_LAYER)
            {
                eprintln!("surfcult: cannot clear the music picture: {e}");
            }
            return;
        };
        let current = self
            .picture_shown
            .as_ref()
            .filter(|shown| shown.media == media && shown.picture == picture);
        let new_song = current.is_none();
        if let Some(shown) = current {
            let arrived = shown
                .cover
                .as_ref()
                .is_some_and(|id| self.cover_images.contains_key(id));
            if !shown.waiting || !arrived {
                return;
            }
        }
        let Ok(item) = store.resolve(&media) else {
            return;
        };
        let song = NowPlaying {
            artists: item.artists.join(", "),
            title: item.title,
            album: item.album,
        };
        let (canvas, cover, waiting) = match picture {
            Picture::Cover => {
                let id = item.album_id.unwrap_or(item.id);
                if new_song {
                    self.want_covers(&media, &id, store);
                }
                let image = self.cover_images.get(&id).cloned();
                let waiting = image.is_none() && self.covers.is_some();
                let card = paint::now_playing::card(&song, image.flatten().as_ref());
                (card, Some(id), waiting)
            }
            Picture::Visualizer => (paint::now_playing::line(&song), None, false),
        };
        let overlay = paint::finish(canvas, self.settings.crt);
        if let Err(e) = self
            .tuner
            .player_mut()
            .show_overlay(PICTURE_LAYER, &overlay)
        {
            eprintln!("surfcult: cannot show the music picture: {e}");
        }
        // Recorded even after an error, so a broken player is not asked
        // again on every step.
        self.picture_shown = Some(PictureShown {
            media,
            picture,
            cover,
            waiting,
        });
    }

    /// The song `media`, whose cover is `id`, has come on the cover card:
    /// asks for that cover first, then for those of the next
    /// [`PREFETCH_SONGS`] songs on the schedule, so each is likely here when
    /// its song starts. A cover that is kept, even as one that does not
    /// exist, or already asked for is not asked for again.
    fn want_covers(&mut self, media: &MediaId, id: &MediaId, store: &Store) {
        let Some(covers) = self.covers.as_mut() else {
            return;
        };
        let mut next: Vec<&MediaId> = Vec::with_capacity(PREFETCH_SONGS);
        for song in self.driver.programs_after() {
            if next.len() == PREFETCH_SONGS {
                break;
            }
            if song != media && !next.contains(&song) {
                next.push(song);
            }
        }
        let mut wanted = vec![id.clone()];
        for song in next {
            // A song the library does not have shows no card either.
            let Ok(item) = store.resolve(song) else {
                continue;
            };
            let id = item.album_id.unwrap_or(item.id);
            if !wanted.contains(&id) {
                wanted.push(id);
            }
        }
        for id in &wanted {
            if !self.cover_images.contains_key(id) && self.covers_asked.insert(id.clone()) {
                covers.request(id);
            }
        }
        self.covers_wanted = wanted;
    }

    /// Asks in the background for the streams of the programs on now on the
    /// channels above and below, so Up or Down finds them ready and static
    /// shows for a step at most. Only direct-play items: a transcode starts
    /// where it was asked for, and the viewer would get there later.
    fn prefetch_neighbours(&mut self, now_ms: i64, store: &Store) {
        let Some(channel) = self.channel else {
            return;
        };
        let at = now_ms.saturating_add_unsigned(self.settings.timing.direct_start_ms);
        for up in [true, false] {
            let Some(number) = self.neighbour(up).filter(|&n| n != channel) else {
                continue;
            };
            let Ok(events) = store.events_between(number, now_ms, at.saturating_add(HOUR_MS))
            else {
                continue;
            };
            if let Lookup::On {
                event, offset_ms, ..
            } = program_from(&events, at)
                && store
                    .resolve(&event.media_id)
                    .is_ok_and(|item| !needs_transcode(&item))
            {
                self.streams.prefetch(&event.media_id, offset_ms);
            }
        }
    }

    fn channel_config(&self, number: u32) -> Option<&Channel> {
        self.config.channels.iter().find(|c| c.number == number)
    }

    /// Asks for an upkeep: first the clip listing, unless one is on its way
    /// already, and the next upkeep is due an hour from now.
    fn request_upkeep(&mut self, now_ms: i64, store: &mut Store) {
        self.upkeep_due_ms = now_ms.saturating_add(self.settings.upkeep_every_ms);
        if !self.listing {
            self.listing = true;
            self.send_upkeep(Job::List(self.clips.dirs()), store);
        }
    }

    fn send_upkeep(&mut self, job: Job, store: &mut Store) {
        let here = Here {
            store,
            clock_trusted: &mut *self.clock_trusted,
        };
        self.upkeep.send(job, here);
    }

    /// Takes every reply the upkeep has ready, without waiting. A clip
    /// listing is taken into the clip library, whose pools then go with the
    /// keep; a keep that changed a schedule has the driver read the store
    /// again; a sync the upkeep thread applied is logged.
    fn upkeep_replies(&mut self, now_ms: i64, store: &mut Store) {
        while let Some(reply) = self.upkeep.poll() {
            match reply {
                Reply::Listed(listing) => {
                    self.listing = false;
                    // Clips added to or removed from a pool since the last
                    // upkeep count from here on. Unchanged files are not
                    // probed again; new and changed ones are probed in the
                    // background and join their pools when done.
                    let queued = self.clips.relist(listing);
                    if queued > 0 {
                        eprintln!("surfcult: probing {queued} new clips");
                    }
                    self.clips_changed(store);
                    let clips = self.clips.pools().to_vec();
                    self.send_upkeep(Job::Keep { now_ms, clips }, store);
                }
                Reply::Kept {
                    clock_trusted,
                    changed,
                } => {
                    if !clock_trusted {
                        self.upkeep_due_ms = now_ms.saturating_add(self.settings.clock_retry_ms);
                    }
                    if !changed.is_empty() {
                        self.driver.invalidate();
                        self.forget_guide_listings();
                    }
                }
                Reply::Synced(result) => self.sync_done(now_ms, store, result),
            }
        }
    }
}

impl<P: Player, I: Input> Tv<P, I> {
    /// Follows a change to the clip pools: stores the new probe results,
    /// logs new issues and gives the tuner the tune-in pool's clips.
    fn clips_changed(&mut self, store: &mut Store) {
        self.save_clip_probes(store);
        self.log_clip_issues();
        let tune_in = self
            .clips
            .pool(&self.config.tune_in_pool)
            .map(|pool| pool.clips().to_vec())
            .unwrap_or_default();
        self.tuner.set_tune_in(tune_in);
    }

    /// Gives the Jellyfin pools the clips the last sync stored. Does nothing
    /// without Jellyfin pools.
    fn reload_jellyfin_clips(&mut self, store: &mut Store) {
        if jellyfin_folders(&self.config.pools).is_empty() {
            return;
        }
        match store.jellyfin_clips() {
            Ok(synced) => {
                self.clips.set_jellyfin(synced);
                self.clips_changed(store);
            }
            Err(e) => eprintln!("surfcult: {e}; the Jellyfin pools keep their clips"),
        }
    }

    /// Has the upkeep store the probe results since the last call.
    fn save_clip_probes(&mut self, store: &mut Store) {
        let changes = self.clips.take_changes();
        if !changes.is_empty() {
            self.send_upkeep(Job::SaveProbes(changes), store);
        }
    }

    /// Logs each clip issue the first time it appears. An issue that goes
    /// away and comes back is logged again.
    fn log_clip_issues(&mut self) {
        let now: HashSet<String> = self.clips.issues().map(ToString::to_string).collect();
        for issue in now.difference(&self.clip_issues) {
            eprintln!("surfcult: clip skipped: {issue}");
        }
        self.clip_issues = now;
    }
}

/// Shows the guide's rows from their row `top`: by scrolling the whole
/// bitmap when the player has it, else by sending the rows on screen. Only a
/// guide with more rows than fit on screen is ever scrolled. Returns whether
/// the player did it.
fn move_guide_rows(player: &mut impl Player, guide: &mut Guide, top: u32, crt: Crt) -> bool {
    if guide.shown_row.is_some() && guide.rows_are_whole() {
        return match player.scroll_overlay(GUIDE_ROWS_LAYER, top, paint::guide::VISIBLE) {
            Ok(()) => {
                guide.shown_row = Some(top);
                true
            }
            Err(e) => {
                eprintln!("surfcult: cannot scroll the guide: {e}");
                false
            }
        };
    }
    let Some((part, all)) = guide.rows_window(top, crt) else {
        return false;
    };
    let result = player.show_overlay_rows(GUIDE_ROWS_LAYER, &part, 0, part.height);
    guide.shown_row = result.is_ok().then_some(top);
    if let Err(e) = result {
        eprintln!("surfcult: cannot show the guide's rows: {e}");
        return false;
    }
    if all {
        guide.rows_sent(true);
    }
    true
}

/// Draws a few of the guide's rows that are off screen, when one is due, and
/// once all are drawn sends the whole bitmap, showing from row `top` as the
/// screen does already.
fn fill_guide_rows(player: &mut impl Player, guide: &mut Guide, top: u32, now_ms: i64, crt: Crt) {
    let Some(whole) = guide.fill_rows(now_ms, top, crt) else {
        return;
    };
    let visible = paint::guide::VISIBLE.min(whole.height.saturating_sub(top));
    let result = player.show_overlay_rows(GUIDE_ROWS_LAYER, whole, top, visible);
    guide.rows_sent(result.is_ok());
    if let Err(e) = result {
        eprintln!("surfcult: cannot show the guide's rows: {e}");
    }
}

/// Puts the guide's focused cell over the rows shown from their row `top`,
/// or takes it away when it is not among them. The cell is drawn the first
/// time its row, or that row's copy, comes on screen.
fn show_guide_focus(player: &mut impl Player, guide: &mut Guide, top: u32, crt: Crt) {
    let row = guide
        .shown_view()
        .and_then(|view| paint::guide::focus_row(view, top));
    if let Some(row) = row
        && !guide.focus_cells.iter().any(|(drawn, _)| *drawn == row)
        && let Some(cell) = guide
            .shown_view()
            .and_then(|view| paint::guide::draw_focus(view, row, crt))
    {
        guide.focus_cells.push((row, cell));
    }
    let part = guide
        .focus_cells
        .iter()
        .find(|(drawn, _)| Some(*drawn) == row)
        .zip(guide.backdrop.as_ref())
        .and_then(|((_, cell), backdrop)| paint::guide::place_focus(cell, backdrop, top));
    let result = match &part {
        Some(part) => player.show_overlay(GUIDE_FOCUS_LAYER, part),
        None if guide.focus_shown => player.clear_overlay(GUIDE_FOCUS_LAYER),
        None => return,
    };
    match result {
        Ok(()) => guide.focus_shown = part.is_some(),
        Err(e) => eprintln!("surfcult: cannot show the guide's focus: {e}"),
    }
}

/// Full-screen drawings that never change, with the CRT pass at each level
/// they have been asked for or warmed at.
#[derive(Default)]
struct Screens {
    kept: Vec<(Crt, Overlay)>,
    /// The level being drawn ahead of time, and the thread that draws it.
    warming: Option<(Crt, JoinHandle<Overlay>)>,
}

impl Screens {
    /// The drawing at `crt`: the one kept, the one being warmed, once done,
    /// or `draw`'s with the pass.
    fn at(&mut self, crt: Crt, draw: impl FnOnce() -> paint::Canvas) -> &Overlay {
        if matches!(self.warming, Some((level, _)) if level == crt) {
            self.collect();
        }
        let index = self.index(crt).unwrap_or_else(|| {
            self.kept.push((crt, paint::finish(draw(), crt)));
            self.kept.len() - 1
        });
        &self.kept[index].1
    }

    /// Draws `draw`'s with the pass at `crt` on a thread of its own, unless
    /// it is kept or a thread is at work already. Never waits. Returns
    /// whether it is kept, so there is nothing left to do for this level.
    fn warm(&mut self, crt: Crt, draw: impl FnOnce() -> paint::Canvas + Send + 'static) -> bool {
        if matches!(&self.warming, Some((_, thread)) if thread.is_finished()) {
            self.collect();
        }
        if self.index(crt).is_some() {
            return true;
        }
        if self.warming.is_none() {
            // Without a thread it is drawn when it is first shown.
            self.warming = thread::Builder::new()
                .name("surfcult-warm".into())
                .spawn(move || paint::finish(draw(), crt))
                .ok()
                .map(|thread| (crt, thread));
        }
        false
    }

    fn index(&self, crt: Crt) -> Option<usize> {
        self.kept.iter().position(|(level, _)| *level == crt)
    }

    /// Keeps what the thread drew, waiting for it to finish.
    fn collect(&mut self) {
        if let Some((crt, thread)) = self.warming.take()
            && let Ok(drawn) = thread.join()
        {
            self.kept.push((crt, drawn));
        }
    }
}

/// The filler pool's clips of channel `number`, empty when it has none.
fn filler<'a>(config: &Config, clips: &'a ClipLibrary, number: Option<u32>) -> &'a [Clip] {
    number
        .and_then(|number| config.channels.iter().find(|c| c.number == number))
        .and_then(|channel| channel.filler.as_deref())
        .and_then(|pool| clips.pool(pool))
        .map_or(&[], |pool| pool.clips())
}
