//! Replaces a channel's future after its config or the items it plays
//! changed, keeping what is about to air.

use std::collections::HashSet;

use super::extend::{extend, fill};
use super::sign_off::nights;
use super::{Extended, HORIZON_MS, ScheduleError};
use crate::clips::Pool;
use crate::config::{Channel, Source, Tz};
use crate::library::{LibraryChanges, MediaId, MediaItem};
use crate::store::{Store, Substitution};
use crate::timeline::{Event, EventKind};

/// How far ahead of `now` the schedule is frozen: 30 minutes. A regeneration
/// never changes an event that starts before `now` plus this.
pub const FREEZE_MS: i64 = 30 * 60 * 1000;

/// Regenerates `channel`'s schedule after the freeze point, `now_ms` plus
/// [`FREEZE_MS`], up to `now_ms` plus seven days. Takes the same arguments as
/// [`extend`](super::extend); call it when the channel's config or the
/// runtime of an item in its pools changed.
///
/// The new schedule starts at the boundary, the first place at or after the
/// freeze point where the generator can pick up exactly where the stored
/// schedule is:
///
/// - the start of a program (its first event, with `media_offset_ms` 0);
/// - a filler event that follows another filler event, which is a blocks
///   channel's uncovered time and not the padding of a break;
/// - an ident event that starts when a night off the air starts, which is the
///   sign-off clip;
/// - time with no events (a blocks channel's dead air, the gap before a
///   sign-off without filler, or the time off the air): its start, or the
///   freeze point if that falls inside it.
///
/// Every event before the boundary is kept as it is, including a program and
/// its breaks that run past the freeze point, so the show on screen and the
/// next half hour never change. In one transaction the events from the
/// boundary on are deleted and the new ones written
/// ([`Store::replace_events_from`]). The generator resumes from the stored
/// history before the boundary, as [`extend`](super::extend) does, so with
/// unchanged inputs the schedule comes out the same, and a changed runtime
/// changes only the events from the item's next slot after the boundary on.
///
/// When the stored schedule offers no boundary, because it ends before one,
/// the time after its end is filled as [`extend`](super::extend) fills it.
///
/// A pool with nothing playable replaces the future too: from the boundary on
/// the channel has filler, or no events at all, and the tuner shows the
/// stand-by card. The notes say why, for example
/// [`Note::NoPlayableItems`](super::Note::NoPlayableItems). This does not
/// follow from a failed library fetch: a failed sync leaves the library cache
/// as it was, and a source that matches nothing is an error before
/// `regenerate` runs. So an empty pool is a deliberate config change.
///
/// Does nothing unless `clock_trusted` is true.
pub fn regenerate(
    store: &mut Store,
    channel: &Channel,
    pools: &[(Source, Vec<MediaItem>)],
    clips: &[Pool],
    timezone: Tz,
    now_ms: i64,
    clock_trusted: bool,
) -> Result<Extended, ScheduleError> {
    if !clock_trusted {
        return Ok(Extended::ClockNotTrusted);
    }
    let horizon_ms = now_ms
        .checked_add(HORIZON_MS)
        .ok_or(ScheduleError::TimeOutOfRange)?;
    let freeze_ms = now_ms
        .checked_add(FREEZE_MS)
        .ok_or(ScheduleError::TimeOutOfRange)?;
    let n = channel.number;

    let stored = store.events_between(n, now_ms, i64::MAX)?;
    let sign_offs: Vec<i64> = match &channel.sign_off {
        Some(sign_off) => nights(sign_off, timezone, now_ms, horizon_ms)?
            .iter()
            .map(|night| night.start_ms)
            .collect(),
        None => Vec::new(),
    };
    let from_ms = boundary(&stored, &sign_offs, now_ms, freeze_ms).unwrap_or_else(|| {
        stored
            .last()
            .map_or(now_ms, |event| event.end_ms.max(now_ms))
    });
    if from_ms >= horizon_ms {
        return Ok(Extended::UpToDate { until_ms: from_ms });
    }

    let generated = fill(store, channel, pools, clips, timezone, from_ms, horizon_ms)?;
    store.replace_events_from(n, from_ms, &generated.events)?;
    Ok(Extended::Generated {
        from_ms,
        to_ms: horizon_ms,
        written: generated.events.len(),
        notes: generated.notes,
    })
}

/// The first place at or after `freeze_ms` in `stored`, the channel's events
/// that end after `now_ms`, where a regeneration can start. See
/// [`regenerate`]. `sign_offs` are the times the channel's nights off the air
/// start. `None` when the events end before one.
fn boundary(stored: &[Event], sign_offs: &[i64], now_ms: i64, freeze_ms: i64) -> Option<i64> {
    let mut previous: Option<&Event> = None;
    for event in stored {
        // Time with no events before `event` that reaches past the freeze point.
        let gap_ms = previous.map_or(now_ms, |p| p.end_ms).max(freeze_ms);
        if event.start_ms > gap_ms {
            return Some(gap_ms);
        }
        // A break's padding follows a break clip or a program, never filler.
        let uncovered = event.kind == EventKind::Filler
            && previous.is_some_and(|p| p.kind == EventKind::Filler);
        let signs_off = event.kind == EventKind::Ident && sign_offs.contains(&event.start_ms);
        if event.start_ms >= freeze_ms && (starts_program(event) || uncovered || signs_off) {
            return Some(event.start_ms);
        }
        previous = Some(event);
    }
    None
}

/// Whether `event` is the first event of a program. A program cut by breaks
/// continues in later events at higher offsets.
fn starts_program(event: &Event) -> bool {
    event.kind == EventKind::Program && event.media_offset_ms == 0
}

/// Keeps `channel`'s schedule in step with a library sync that made
/// `changes`. `pools` are resolved from the cache after the sync, so they
/// hold the new runtimes and not the items that left. The caller has checked
/// that the clock is trusted.
///
/// When an event from `now_ms` on plays an item whose runtime changed or that
/// left the library ([`LibraryChanges::affected`]), the channel is regenerated
/// ([`regenerate`]), so only events after the freeze point change. Each
/// program of an item that left and that the regeneration replaced is then
/// recorded as a [`Substitution`], with the media of the event that now
/// starts or runs at its time. A program inside the freeze point stays, and
/// fails when it is due to play. When nothing scheduled changed, the schedule
/// is only extended ([`extend`]). A renamed item needs nothing here:
/// [`Store::replace_library`] has already given its events the new id.
pub fn reschedule(
    store: &mut Store,
    channel: &Channel,
    pools: &[(Source, Vec<MediaItem>)],
    clips: &[Pool],
    timezone: Tz,
    now_ms: i64,
    changes: &LibraryChanges,
) -> Result<Extended, ScheduleError> {
    let n = channel.number;
    let before = store.events_between(n, now_ms, i64::MAX)?;
    let affected = changes.affected();
    if !before
        .iter()
        .any(|event| affected.contains(&event.media_id))
    {
        return extend(store, channel, pools, clips, timezone, now_ms, true);
    }
    let result = regenerate(store, channel, pools, clips, timezone, now_ms, true)?;
    let after = store.events_between(n, now_ms, i64::MAX)?;
    let vanished: HashSet<&MediaId> = changes.vanished.iter().collect();
    for event in &before {
        if !starts_program(event) || !vanished.contains(&event.media_id) {
            continue;
        }
        // `after` is sorted by start and its events do not overlap, so only
        // the last one starting by then can be this event or be on then.
        let started = after.partition_point(|e| e.start_ms <= event.start_ms);
        let latest = after[..started].last();
        if latest == Some(event) {
            continue;
        }
        let substitution = Substitution {
            channel: n,
            media_id: event.media_id.clone(),
            scheduled_ms: event.start_ms,
            replacement: latest
                .filter(|e| event.start_ms < e.end_ms)
                .map(|e| e.media_id.clone()),
        };
        store.record_substitution(&substitution, now_ms)?;
    }
    Ok(result)
}
