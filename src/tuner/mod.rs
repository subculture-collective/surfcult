//! The tuner: what happens on screen when the viewer changes channel.
//!
//! # The sequence
//!
//! Times are in milliseconds after the key press. `L` is the length of the
//! tune-in clip.
//!
//! ```text
//! t=0        tune(channel)        player: show static
//!            tick                 ask for the program's stream (Streams::request)
//! t=s        tick, stream ready   player: play the clip
//!                                 player: queue the program for time s+L
//!                                         at its offset, behind the clip
//!                                 (the player opens it early while the clip plays)
//! t=s+L      clip ends            the queued program starts
//! t=s+L+d    program started      if it started late, one seek to the live position
//! ```
//!
//! Static only covers the stream lookup: `s` is however long the lookup
//! takes, often a single step when the stream was fetched ahead (the
//! neighbouring channels' programs are). The program is planned again at
//! each tick while static shows, so its offset is right for the moment the
//! clip starts.
//!
//! The program is queued rather than preloaded paused, because one MPV process
//! cannot hold a second file paused (ADR 0001, decision 5). The program and
//! its offset come from [`program_from`](crate::timeline::program_from) at the
//! moment the clip ends, not when the key was pressed. If a break is on then,
//! the program after the break is queued at its event's `media_offset_ms`.
//!
//! # No clock, no I/O of its own
//!
//! [`Tuner`] never reads the system clock and never sleeps. Every method that
//! depends on time takes `now_ms`, in Unix epoch milliseconds, and a caller
//! drives it with four things:
//!
//! - [`Tuner::tune`] when the viewer picks a channel;
//! - [`Tuner::tick`] at every step of the loop;
//! - [`Tuner::clip_ended`] and [`Tuner::program_started`] when the player says
//!   so. [`Tuner::pump`] reads those from [`Player::poll_event`] and ticks.
//!
//! The tuner owns its [`Player`], the screen. It does not own the schedule,
//! the library or the network: [`Tuner::tick`] and [`Tuner::pump`] take a
//! [`Store`] to read the channel's events, a [`MediaSource`] to look up each
//! program's codecs and [`Streams`] to look up its stream without waiting. In production the caller passes the same `&store` for both and
//! keeps ownership of it, so it can extend schedules and sync the library
//! between calls. Tests use [`FakePlayer`](crate::player::FakePlayer), an
//! in-memory store and a
//! [`FakeMediaSource`](crate::library::FakeMediaSource), and move a virtual
//! clock by hand.
//!
//! [`Tuner::state`] says where the sequence is. A caller never has to wait for
//! the program to start: a slow transcode just keeps the state at
//! [`State::AwaitingProgram`]. A clip or program the player reports as
//! [`PlayerEvent::Failed`] ends the sequence with [`Reason::Player`]; a
//! program that never starts and never fails keeps the state where it is.
//!
//! # Which clip
//!
//! The clip is chosen from the tune-in pool when the clip starts. It is the
//! shortest clip at least as long as the expected start-up cost of the
//! program, or the longest clip if none is that long. The cost is
//! [`Timing::direct_start_ms`] (about 1 s) when the item direct-plays and
//! [`Timing::transcode_start_ms`] (about 7 s) when
//! [`needs_transcode`](crate::library::profile::needs_transcode) says Jellyfin
//! must transcode it (ADR 0001).
//!
//! The program depends on the clip's length and the clip depends on the
//! program, so the tuner tries twice. It plans with the direct-play cost. If
//! the program found that way needs a transcode, it plans again with the
//! transcode cost and keeps that plan, even if the program found the second
//! time would have direct-played. A longer clip costs nothing but a few
//! seconds of tune-in.
//!
//! # When the clip ends inside a break
//!
//! If a break, filler or ident event is on at the time the clip ends, the clip
//! stands in for the break: no second clip is played. The tuner queues the
//! first program event after the break (a break may be several events in a
//! row) at the offset where that event starts.
//! [`timeline::program_from`](crate::timeline::program_from) owns this rule,
//! so the guide can ask the same question. That program starts when the clip
//! ends, which is earlier than the schedule says, by at most the time left in
//! the break. The tuner does not correct this: it only corrects a program that
//! is behind. The next event boundary puts the screen back on the schedule.
//!
//! A filler stretch can be far longer than a break: a blocks channel plays its
//! filler pool through time no block covers. If the program after the run
//! starts more than [`Timing::max_early_ms`] (10 minutes) after the clip
//! ends, the tuner does not queue it hours early. It shows the stand-by card
//! with [`Reason::NoProgramSoon`]. The tuner cannot play filler clips itself
//! yet.
//! A stretch that runs past the hour of schedule the tuner reads has no
//! program in view at all and ends on [`Reason::Gap`] with no next start.
//!
//! # A late start
//!
//! When the player reports the program started, the tuner looks up the live
//! position for that moment. If the program is behind it by more than
//! [`Timing::late_tolerance_ms`] (500 ms), the tuner issues one seek to the
//! live position. It never seeks a second time, never seeks backwards, and
//! does not seek when the live event is no longer that program (a break, a gap
//! or another item).
//!
//! # Cancelling
//!
//! A second [`Tuner::tune`] replaces the sequence in progress. It shows static,
//! which also clears the player's queue, and drops the plan, so nothing from
//! the first sequence is issued afterwards. A [`Player`] must not report the
//! end of a clip that a command replaced; see its documentation.
//!
//! # When there is nothing to show
//!
//! The tuner never panics. It sets [`State::Failed`] with a [`Reason`].
//!
//! When the schedule has nothing to play it shows the stand-by card
//! ([`Player::show_standby`]) in place of static:
//!
//! - the schedule has no events from now to an hour after the clip ends
//!   ([`Reason::NoEvents`]);
//! - nothing is scheduled when the clip ends, or nothing follows the break
//!   ([`Reason::Gap`]);
//! - a break, filler or ident run is on when the clip ends and the next
//!   program starts more than [`Timing::max_early_ms`] later
//!   ([`Reason::NoProgramSoon`]);
//! - the media source cannot look up the program ([`Reason::Media`]).
//!
//! It leaves static up when
//!
//! - the tune-in pool has no clip ([`Reason::NoTuneInClip`]);
//! - the schedule cannot be read ([`Reason::Schedule`]);
//! - the program's stream cannot be looked up, or the player rejects a
//!   command ([`Reason::Player`]), including the stand-by card itself. [`crate::player::MpvPlayer`] shows static in
//!   place of a card that MPV refused in part.
//!
//! The screen stays as it is until the next [`Tuner::tune`]. The tuner does
//! not retry.
//!
//! # When the player restarts
//!
//! If the player reports [`PlayerEvent::Restarted`] (MPV died and its
//! watchdog started a new one), the tuner tunes the current channel again, as
//! if the viewer had picked it: static, a tune-in clip, then the program at
//! its live position. This also applies after a failure, since a dead MPV is
//! a common reason for one. The schedule lives in the store, so nothing about
//! it is lost.

mod plan;
#[cfg(test)]
mod tests;

use std::fmt;

use crate::clips::Clip;
use crate::library::profile::needs_transcode;
use crate::library::{MediaId, MediaSource};
use crate::player::{Player, PlayerError, PlayerEvent, Streams};
use crate::store::{Store, StoreError};
use crate::timeline::{Event, EventKind, Lookup, lookup};

use plan::{Target, choose_clip, millis, program_at};

/// How far past the end of the clip the tuner reads the schedule. It covers a
/// whole break after the clip and the live-position lookup when the program
/// starts.
const SCHEDULE_WINDOW_MS: i64 = 60 * 60 * 1000;

/// The durations the sequence uses. [`Timing::default`] is what the design
/// and ADR 0001 say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    /// Expected time from queueing to picture for a program that direct-plays.
    pub direct_start_ms: u64,
    /// The same for a program Jellyfin must transcode.
    pub transcode_start_ms: u64,
    /// The same for a live channel's stream from its local server.
    pub live_start_ms: u64,
    /// How far behind the live position a program may start without a seek.
    pub late_tolerance_ms: u64,
    /// How long before its scheduled start a program after a break may be
    /// queued. A longer filler stretch is not treated as a break.
    pub max_early_ms: u64,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            direct_start_ms: 1_000,
            transcode_start_ms: 7_000,
            // Measured 3.0 s on the Pi for a 1080p30 Twitch stream.
            live_start_ms: 4_000,
            late_tolerance_ms: 500,
            max_early_ms: 10 * 60 * 1000,
        }
    }
}

/// Why a sequence ended without a program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason {
    /// The tune-in pool has no clip.
    NoTuneInClip,
    /// The schedule has no events in the window.
    NoEvents,
    /// Nothing is scheduled when the clip ends, or nothing follows the break
    /// the clip stands in for. `next_start_ms` is when the next event starts,
    /// if the schedule has one.
    Gap { next_start_ms: Option<i64> },
    /// A break, filler or ident is on when the clip ends and the program
    /// after it starts at `next_program_ms`, more than
    /// [`Timing::max_early_ms`] later.
    NoProgramSoon { next_program_ms: i64 },
    /// The schedule could not be read.
    Schedule(StoreError),
    /// The media source could not describe the program.
    Media(String),
    /// The player rejected a command.
    Player(String),
}

impl Reason {
    /// Whether a sequence that ends for this reason shows the stand-by card:
    /// the schedule has nothing to play, or the item cannot be looked up.
    /// Other failures leave static up.
    pub fn shows_standby(&self) -> bool {
        matches!(
            self,
            Self::NoEvents | Self::Gap { .. } | Self::NoProgramSoon { .. } | Self::Media(_)
        )
    }
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoTuneInClip => f.write_str("the tune-in pool has no clip"),
            Self::NoEvents => f.write_str("the channel has no scheduled events"),
            Self::Gap {
                next_start_ms: Some(at),
            } => write!(f, "nothing is scheduled until {at}"),
            Self::Gap {
                next_start_ms: None,
            } => f.write_str("nothing is scheduled"),
            Self::NoProgramSoon { next_program_ms } => {
                write!(f, "no program starts until {next_program_ms}")
            }
            Self::Schedule(error) => write!(f, "cannot read the schedule: {error}"),
            Self::Media(why) => write!(f, "cannot look up the program: {why}"),
            Self::Player(why) => write!(f, "the player failed: {why}"),
        }
    }
}

/// Where the tuner is in the sequence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    /// Nothing has been tuned, or the tuner was stopped.
    Idle,
    /// Static is on screen while the program's stream is looked up. The
    /// clip starts when it is ready.
    Static { channel: u32 },
    /// The tune-in clip is playing and the program is queued behind it.
    ClipPlaying { channel: u32 },
    /// The clip has ended. The program has not reported that it started.
    AwaitingProgram { channel: u32 },
    /// The program started. The sequence is over.
    Live { channel: u32 },
    /// The sequence ended without a program, for this reason. The screen
    /// shows the stand-by card when the schedule has nothing to play or the
    /// item cannot be looked up, and static otherwise.
    Failed { channel: u32, reason: Reason },
}

/// What the tuner knows about the program it queued.
struct Plan {
    /// The channel's events from the start of the clip on.
    events: Vec<Event>,
    media_id: MediaId,
}

/// The result of planning a clip, before anything is sent to the player.
struct Planned {
    clip: Clip,
    events: Vec<Event>,
    target: Target,
    needs_transcode: bool,
}

pub struct Tuner<P> {
    player: P,
    tune_in: Vec<Clip>,
    timing: Timing,
    state: State,
    plan: Option<Plan>,
}

impl<P: Player> Tuner<P> {
    /// A tuner that picks tune-in clips from `tune_in`, which is usually
    /// [`Pool::clips`](crate::clips::Pool::clips) of the configured tune-in
    /// pool.
    pub fn new(player: P, tune_in: Vec<Clip>, timing: Timing) -> Self {
        Self {
            player,
            tune_in,
            timing,
            state: State::Idle,
            plan: None,
        }
    }

    /// Replaces the clips tune-ins are picked from, for when the tune-in
    /// pool changes. A tune-in already playing goes on.
    pub fn set_tune_in(&mut self, tune_in: Vec<Clip>) {
        self.tune_in = tune_in;
    }

    pub fn state(&self) -> &State {
        &self.state
    }

    pub fn player(&self) -> &P {
        &self.player
    }

    pub fn player_mut(&mut self) -> &mut P {
        &mut self.player
    }

    /// The viewer picked `channel`. Shows static and starts the sequence;
    /// the next [`Tuner::tick`] asks for the program's stream. A sequence already running is cancelled.
    pub fn tune(&mut self, channel: u32) {
        self.plan = None;
        self.state = match self.player.show_static() {
            Ok(()) => State::Static { channel },
            Err(e) => failed(channel, e),
        };
    }

    /// Does what is due at `now_ms`: while static shows, plans the program,
    /// reading the channel's events from `store` and the program's codecs
    /// from `media`, asks `streams` for its stream and starts the clip once
    /// the stream is ready, or shows the stand-by card when there is nothing
    /// to play. With nothing due it does nothing.
    pub fn tick(
        &mut self,
        now_ms: i64,
        store: &Store,
        media: &impl MediaSource,
        streams: &mut dyn Streams,
    ) {
        if let State::Static { channel } = self.state {
            self.state = match self.start_clip(channel, now_ms, store, media, streams) {
                Ok(false) => return,
                Ok(true) => State::ClipPlaying { channel },
                Err(reason) if reason.shows_standby() => match self.player.show_standby() {
                    Ok(()) => State::Failed { channel, reason },
                    Err(e) => failed(channel, e),
                },
                Err(reason) => State::Failed { channel, reason },
            };
        }
    }

    /// The tune-in clip reached its end. Ignored unless a clip is playing.
    pub fn clip_ended(&mut self) {
        if let State::ClipPlaying { channel } = self.state {
            self.state = State::AwaitingProgram { channel };
        }
    }

    /// The queued program is on screen at `position_ms`. If it is behind the
    /// live position by more than the tolerance, seeks to the live position
    /// once. Ignored unless a program is expected.
    pub fn program_started(&mut self, now_ms: i64, position_ms: u64) {
        let (State::ClipPlaying { channel } | State::AwaitingProgram { channel }) = self.state
        else {
            return;
        };
        let Some(plan) = self.plan.take() else {
            return;
        };
        let live = match lookup(&plan.events, now_ms) {
            Lookup::On {
                event, offset_ms, ..
            } if event.kind == EventKind::Program && event.media_id == plan.media_id => {
                Some(offset_ms)
            }
            _ => None,
        };
        let seek =
            live.filter(|live| *live > position_ms.saturating_add(self.timing.late_tolerance_ms));
        self.state = match seek.map(|live| self.player.seek(live)) {
            Some(Err(e)) => failed(channel, e),
            Some(Ok(())) | None => State::Live { channel },
        };
    }

    /// Passes one player event on to the matching method.
    pub fn handle(&mut self, event: PlayerEvent, now_ms: i64) {
        match event {
            PlayerEvent::ClipEnded => self.clip_ended(),
            PlayerEvent::ProgramStarted { position_ms, .. } => {
                self.program_started(now_ms, position_ms)
            }
            PlayerEvent::Failed => self.failed(),
            PlayerEvent::Restarted => self.restarted(),
            // The driver replaces a program at its event's end.
            PlayerEvent::ProgramEnded => {}
        }
    }

    /// The clip or the program of the sequence could not be played. Ends the
    /// sequence with [`Reason::Player`]; ignored once it is over.
    pub fn failed(&mut self) {
        if let State::ClipPlaying { channel } | State::AwaitingProgram { channel } = self.state {
            self.plan = None;
            self.state = State::Failed {
                channel,
                reason: Reason::Player("the clip or program could not be played".into()),
            };
        }
    }

    /// The player lost everything on screen. Tunes the channel again from
    /// the start of the sequence, so the program comes back at its live
    /// position; the schedule is in the store and is not touched. Ignored
    /// when nothing is tuned.
    pub fn restarted(&mut self) {
        let channel = match &self.state {
            State::Idle => return,
            State::Static { channel, .. }
            | State::ClipPlaying { channel }
            | State::AwaitingProgram { channel }
            | State::Live { channel }
            | State::Failed { channel, .. } => *channel,
        };
        self.tune(channel);
    }

    /// Hands every pending player event to [`Tuner::handle`], then ticks.
    pub fn pump(
        &mut self,
        now_ms: i64,
        store: &Store,
        media: &impl MediaSource,
        streams: &mut dyn Streams,
    ) {
        while let Some(event) = self.player.poll_event() {
            self.handle(event, now_ms);
        }
        self.tick(now_ms, store, media, streams);
    }

    /// Drops any sequence without a player command, for when the caller
    /// takes the screen itself, as for a live channel.
    pub fn cancel(&mut self) {
        self.plan = None;
        self.state = State::Idle;
    }

    /// The tune-in clip for a program that takes `start_cost_ms` to start:
    /// the shortest clip at least that long, or the longest.
    pub fn tune_in_clip(&self, start_cost_ms: u64) -> Option<&Clip> {
        choose_clip(&self.tune_in, start_cost_ms)
    }

    /// Cancels any sequence and stops the player.
    pub fn stop(&mut self) -> Result<(), PlayerError> {
        self.plan = None;
        self.state = State::Idle;
        self.player.stop()
    }

    /// Plans the clip and the program at `now_ms` and asks for the
    /// program's stream. Once the stream is ready, plays the clip and queues
    /// the program behind it and returns `true`; until then returns `false`
    /// and static stays up.
    fn start_clip(
        &mut self,
        channel: u32,
        now_ms: i64,
        store: &Store,
        media: &impl MediaSource,
        streams: &mut dyn Streams,
    ) -> Result<bool, Reason> {
        let mut planned =
            self.plan_clip(channel, now_ms, self.timing.direct_start_ms, store, media)?;
        if planned.needs_transcode {
            planned = self.plan_clip(
                channel,
                now_ms,
                self.timing.transcode_start_ms,
                store,
                media,
            )?;
        }
        let Planned {
            clip,
            events,
            target,
            ..
        } = planned;
        if !streams.request(&target.media_id, target.offset_ms) {
            return Ok(false);
        }
        let stream = streams
            .take(&target.media_id, target.offset_ms)
            .map_err(|e| Reason::Player(e.to_string()))?;
        self.player
            .play_clip(&clip.source)
            .map_err(|e| Reason::Player(e.to_string()))?;
        self.player
            .queue_program(&target.media_id, &stream, target.offset_ms)
            .map_err(|e| Reason::Player(e.to_string()))?;
        self.plan = Some(Plan {
            events,
            media_id: target.media_id,
        });
        Ok(true)
    }

    /// Picks the clip for `start_cost_ms` and the program that goes behind it,
    /// for a clip that starts at `now_ms`. Sends nothing to the player.
    fn plan_clip(
        &self,
        channel: u32,
        now_ms: i64,
        start_cost_ms: u64,
        store: &Store,
        media: &impl MediaSource,
    ) -> Result<Planned, Reason> {
        let clip = choose_clip(&self.tune_in, start_cost_ms).ok_or(Reason::NoTuneInClip)?;
        let ends_at_ms = now_ms.saturating_add_unsigned(millis(clip));
        let events = store
            .events_between(
                channel,
                now_ms,
                ends_at_ms.saturating_add(SCHEDULE_WINDOW_MS),
            )
            .map_err(Reason::Schedule)?;
        let target = program_at(&events, ends_at_ms, self.timing.max_early_ms)?;
        let item = media
            .resolve(&target.media_id)
            .map_err(|e| Reason::Media(e.to_string()))?;
        Ok(Planned {
            clip: clip.clone(),
            events,
            target,
            needs_transcode: needs_transcode(&item),
        })
    }
}

fn failed(channel: u32, error: PlayerError) -> State {
    State::Failed {
        channel,
        reason: Reason::Player(error.to_string()),
    }
}
