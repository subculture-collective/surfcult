//! A live channel on screen: its stream when it is live, the OFF AIR card
//! when it is not.
//!
//! A live channel has no schedule, so neither the tuner's sequence nor the
//! playback driver applies. The loop keeps one [`Live`] for the tuned live
//! channel and calls [`Live::step`] every step and [`Live::event`] for each
//! player event:
//!
//! ```text
//! tune        static; the feed starts (LiveFeeds::watch)
//! feed live   the tune-in clip, with the stream queued behind it
//! started     the stream is on screen
//! offline     the OFF AIR card; the stream plays when the feed goes live
//! ended       the stream ended or failed: the OFF AIR card and a new feed
//! failed feed the OFF AIR card; a new feed after RETRY_MS
//! ad break   the WE'LL BE RIGHT BACK card for the break's length, then the tune-in
//!            clip and the stream again
//! ```
//!
//! A new feed after a stream ends finds the channel offline or live again,
//! so a stream that broke off comes back by itself.
//!
//! With `offline = "vods"`, the OFF AIR card asks [`LiveVods`] for the
//! channel's most recent past broadcast and plays it behind the tune-in
//! clip, then the next older one, wrapping after [`VODS_KEPT`]. The stream
//! replaces it as soon as the feed finds it live.

use crate::library::MediaId;
use crate::live::{Feed, LiveFeeds, LiveVods, VODS_KEPT, Vod};
use crate::player::{Player, PlayerEvent, Slate, Stream};
use crate::tuner::Tuner;

/// How long after a feed failed a new one starts.
pub(super) const RETRY_MS: i64 = 60_000;

/// How long after the stream comes back from an ad break another break is
/// ignored. Opening the stream again may report the same break, which is
/// still in Twitch's playlist.
pub(super) const BREAK_GRACE_MS: i64 = 30_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Static, while the feed finds the stream.
    Static,
    /// The tune-in clip or the stream's start-up; the stream is on its way.
    Starting,
    /// The stream is on screen.
    Playing,
    /// The OFF AIR card.
    OffAir,
    /// The ad break card, until the stream plays again at this time.
    AdBreak { until_ms: i64 },
    /// The tune-in clip or a past broadcast's start-up.
    VodStarting,
    /// A past broadcast is on screen.
    VodPlaying,
}

pub(super) struct Live {
    channel: u32,
    url: String,
    quality: String,
    phase: Phase,
    /// When a failed feed is started again.
    retry_ms: Option<i64>,
    /// The last failure logged, so a feed that keeps failing logs once.
    logged: Option<String>,
    /// The stream last played, to play again after an ad break.
    stream: Option<Stream>,
    /// When the stream last came back from an ad break.
    resumed_ms: Option<i64>,
    /// The Twitch login whose past broadcasts play while offline, when the
    /// channel has `offline = "vods"`.
    vods_login: Option<String>,
    /// Which past broadcast plays next, 0 for the most recent.
    vod_index: usize,
    /// Whether an answer from [`LiveVods`] is awaited.
    vod_wanted: bool,
    /// When past broadcasts are asked for again after none could be had.
    vod_retry_ms: Option<i64>,
    /// The title of the past broadcast on screen.
    vod_title: String,
}

impl Live {
    /// Tunes live channel `channel`: static, and its feed starts.
    /// `vods_login` is the Twitch channel whose past broadcasts play while
    /// it is offline, if any.
    pub(super) fn tune(
        channel: u32,
        url: &str,
        quality: &str,
        vods_login: Option<&str>,
        feeds: &mut dyn LiveFeeds,
        player: &mut impl Player,
    ) -> Self {
        feeds.watch(channel, url, quality);
        show(channel, player.show_static());
        Self {
            channel,
            url: url.to_string(),
            quality: quality.to_string(),
            phase: Phase::Static,
            retry_ms: None,
            logged: None,
            stream: None,
            resumed_ms: None,
            vods_login: vods_login.map(str::to_string),
            vod_index: 0,
            vod_wanted: false,
            vod_retry_ms: None,
            vod_title: String::new(),
        }
    }

    /// Whether the OFF AIR card is on screen.
    pub(super) fn off_air(&self) -> bool {
        self.phase == Phase::OffAir
    }

    /// The title of the past broadcast on screen, if one is.
    pub(super) fn rerun(&self) -> Option<&str> {
        matches!(self.phase, Phase::VodStarting | Phase::VodPlaying).then_some(&*self.vod_title)
    }

    /// Follows the feed at `now_ms`. Returns `true` when the screen has just
    /// landed on the stream's start-up or the OFF AIR card from static.
    pub(super) fn step<P: Player>(
        &mut self,
        now_ms: i64,
        feeds: &mut dyn LiveFeeds,
        vods: &mut dyn LiveVods,
        tuner: &mut Tuner<P>,
        live_start_ms: u64,
    ) -> bool {
        self.follow_vods(now_ms, vods, tuner, live_start_ms);
        if self.retry_ms.is_some_and(|at| now_ms >= at) {
            self.retry_ms = None;
            self.restart(feeds);
        }
        // A break counts only while the stream is on its way or on screen.
        if let Some(seconds) = feeds.take_break()
            && matches!(self.phase, Phase::Starting | Phase::Playing)
            && self
                .resumed_ms
                .is_none_or(|at| now_ms.saturating_sub(at) >= BREAK_GRACE_MS)
        {
            show(self.channel, tuner.player_mut().show_slate(Slate::AdBreak));
            self.phase = Phase::AdBreak {
                until_ms: now_ms.saturating_add(i64::from(seconds) * 1_000),
            };
            return false;
        }
        if let Phase::AdBreak { until_ms } = self.phase
            && now_ms >= until_ms
            && let Some(stream) = self.stream.clone()
        {
            self.resumed_ms = Some(now_ms);
            self.play(&stream, tuner, live_start_ms);
            return false;
        }
        match (self.phase, feeds.poll()) {
            (
                Phase::Static | Phase::OffAir | Phase::VodStarting | Phase::VodPlaying,
                Feed::Live(stream),
            ) => {
                self.logged = None;
                self.play(&stream, tuner, live_start_ms);
                false
            }
            (Phase::Static, Feed::Offline) => {
                self.show_off_air(tuner.player_mut());
                true
            }
            (phase, Feed::Failed(why)) if self.retry_ms.is_none() => {
                if self.logged.as_ref() != Some(&why) {
                    eprintln!("surfcult: channel {}: {why}", self.channel);
                    self.logged = Some(why);
                }
                self.retry_ms = Some(now_ms.saturating_add(RETRY_MS));
                // The card or a past broadcast stays.
                if matches!(
                    phase,
                    Phase::OffAir | Phase::VodStarting | Phase::VodPlaying
                ) {
                    return false;
                }
                // A failure while the stream plays also ends the stream.
                self.show_off_air(tuner.player_mut());
                phase == Phase::Static
            }
            _ => false,
        }
    }

    /// Acts on a player event. Returns `true` when the stream has just
    /// started.
    pub(super) fn event(
        &mut self,
        event: PlayerEvent,
        feeds: &mut dyn LiveFeeds,
        player: &mut impl Player,
    ) -> bool {
        match (event, self.phase) {
            (PlayerEvent::ProgramStarted { .. }, Phase::Starting) => {
                self.phase = Phase::Playing;
                true
            }
            (PlayerEvent::ProgramStarted { .. }, Phase::VodStarting) => {
                self.phase = Phase::VodPlaying;
                true
            }
            (
                PlayerEvent::ProgramEnded | PlayerEvent::Failed,
                Phase::VodStarting | Phase::VodPlaying,
            ) => {
                // The card until the next older one is ready.
                self.vod_index = (self.vod_index + 1) % VODS_KEPT;
                self.show_off_air(player);
                false
            }
            (PlayerEvent::ProgramEnded | PlayerEvent::Failed, Phase::Starting | Phase::Playing) => {
                eprintln!("surfcult: channel {}: the stream ended", self.channel);
                self.show_off_air(player);
                self.restart(feeds);
                false
            }
            (PlayerEvent::Restarted, _) => {
                // The new player has nothing on screen and the stream's
                // server lost its client: start again from static.
                self.restart(feeds);
                show(self.channel, player.show_static());
                self.phase = Phase::Static;
                false
            }
            _ => false,
        }
    }

    fn play<P: Player>(&mut self, stream: &Stream, tuner: &mut Tuner<P>, live_start_ms: u64) {
        self.stream = Some(stream.clone());
        let clip = tuner.tune_in_clip(live_start_ms).map(|c| c.source.clone());
        let media = MediaId::new(format!("live-{}", self.channel));
        let player = tuner.player_mut();
        let played = match &clip {
            Some(path) => player
                .play_clip(path)
                .and_then(|()| player.queue_program(&media, stream, 0)),
            None => player.play_program(&media, stream, 0),
        };
        match played {
            Ok(()) => self.phase = Phase::Starting,
            Err(e) => {
                eprintln!(
                    "surfcult: channel {}: cannot play the stream: {e}",
                    self.channel
                );
                self.show_off_air(player);
            }
        }
    }

    /// Asks for a past broadcast while the OFF AIR card shows, and plays
    /// the one that comes.
    fn follow_vods<P: Player>(
        &mut self,
        now_ms: i64,
        vods: &mut dyn LiveVods,
        tuner: &mut Tuner<P>,
        live_start_ms: u64,
    ) {
        let Some(login) = self.vods_login.clone() else {
            return;
        };
        while let Some(answer) = vods.take() {
            if answer.channel != self.channel || answer.index != self.vod_index {
                continue;
            }
            self.vod_wanted = false;
            match answer.vod {
                Some(vod) if self.phase == Phase::OffAir => {
                    self.play_vod(&vod, tuner, live_start_ms);
                }
                // The stream came back first.
                Some(_) => {}
                // Past the oldest: start again from the newest.
                None if self.vod_index > 0 => self.vod_index = 0,
                None => self.vod_retry_ms = Some(now_ms.saturating_add(RETRY_MS)),
            }
        }
        if self.vod_retry_ms.is_some_and(|at| now_ms >= at) {
            self.vod_retry_ms = None;
        }
        if self.phase == Phase::OffAir && !self.vod_wanted && self.vod_retry_ms.is_none() {
            vods.want(self.channel, &login, &self.quality, self.vod_index);
            self.vod_wanted = true;
        }
    }

    fn play_vod<P: Player>(&mut self, vod: &Vod, tuner: &mut Tuner<P>, live_start_ms: u64) {
        let clip = tuner.tune_in_clip(live_start_ms).map(|c| c.source.clone());
        let media = MediaId::new(format!("vod-{}-{}", self.channel, self.vod_index));
        let player = tuner.player_mut();
        let played = match &clip {
            Some(path) => player
                .play_clip(path)
                .and_then(|()| player.queue_program(&media, &vod.stream, 0)),
            None => player.play_program(&media, &vod.stream, 0),
        };
        match played {
            Ok(()) => {
                self.vod_title.clone_from(&vod.title);
                self.phase = Phase::VodStarting;
            }
            Err(e) => {
                eprintln!(
                    "surfcult: channel {}: cannot play a past broadcast: {e}",
                    self.channel
                );
                self.vod_index = (self.vod_index + 1) % VODS_KEPT;
            }
        }
    }

    fn show_off_air(&mut self, player: &mut impl Player) {
        show(self.channel, player.show_slate(Slate::OffAir));
        self.phase = Phase::OffAir;
    }

    /// A new feed in place of the watched one.
    fn restart(&mut self, feeds: &mut dyn LiveFeeds) {
        feeds.stop();
        feeds.watch(self.channel, &self.url, &self.quality);
    }
}

fn show(channel: u32, shown: Result<(), crate::player::PlayerError>) {
    if let Err(e) = shown {
        eprintln!("surfcult: channel {channel}: {e}");
    }
}
