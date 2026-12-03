//! Keeps a channel's week filled: reads the stored schedule, calls `generate`
//! or `generate_blocks` and writes the new events in one transaction.

use std::collections::HashSet;

use super::blocks::{Span, spans};
use super::breaks::{BetweenPlan, ClipPool, Interlude, memory_ms};
use super::sign_off::{clip as sign_off_clip, nights};
use super::{
    BreakPlan, Generated, Lane, Layout, Note, Params, Resume, ScheduleError, SourcePool,
    cooling_target, generate, generate_blocks, generate_fixed,
};
use crate::clips::Pool;
use crate::config::{self, Channel, ClipKind, Mode, Plan, PoolUse, Source, Tz, WeightedSource};
use crate::library::{MediaId, MediaItem};
use crate::store::Store;
use crate::timeline::EventKind;

/// How far ahead of `now` a channel's schedule is kept filled: seven days.
pub const HORIZON_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// What [`extend`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Extended {
    /// The caller said the clock is not trusted, so nothing was read or written.
    ClockNotTrusted,
    /// The stored schedule already reaches seven days past `now`.
    UpToDate { until_ms: i64 },
    /// Events for `[from_ms, to_ms)` were generated and `written` of them stored.
    Generated {
        from_ms: i64,
        to_ms: i64,
        written: usize,
        notes: Vec<Note>,
    },
}

/// Fills `channel`'s schedule up to `now_ms` plus seven days.
///
/// `pools` holds the program pool of each source the channel's plan names
/// ([`Plan::sources`]), each resolved with
/// [`library::resolve_pool`](crate::library::resolve_pool). A source that is
/// not there counts as an empty pool. `timezone` is the config's time zone,
/// in which a blocks channel's times and a sign-off's times are read; other
/// channels ignore it.
///
/// `clips` are the scanned clip pools, usually
/// [`ClipLibrary::pools`](crate::clips::ClipLibrary::pools). The pools the
/// channel's breaks and `between` draw from, its `breaks.pad` pool, its
/// `filler` pool and its sign-off pool are looked up there by name; a pool
/// that is not there counts as empty. A channel without breaks, `between`,
/// blocks or a sign-off ignores `clips`.
///
/// Does nothing unless `clock_trusted` is true: a Pi whose clock has not
/// synchronized must not store a wrong week. Starts at the later of `now_ms`
/// and the end of the last stored event, so repeated calls extend the schedule
/// without gaps. Where to continue comes from the channel's stored program
/// events, and the new events are its only write, so a crash cannot leave the
/// schedule and the resume point disagreeing.
pub fn extend(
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
    let n = channel.number;

    // The end of the last stored event is where to continue; one row of the
    // primary key, not the stored week.
    let from_ms = store
        .schedule_end_ms(n)?
        .map_or(now_ms, |end| end.max(now_ms));
    if from_ms >= horizon_ms {
        return Ok(Extended::UpToDate { until_ms: from_ms });
    }

    let generated = fill(store, channel, pools, clips, timezone, from_ms, horizon_ms)?;
    if !generated.events.is_empty() {
        store.write_events(n, &generated.events)?;
    }
    Ok(Extended::Generated {
        from_ms,
        to_ms: horizon_ms,
        written: generated.events.len(),
        notes: generated.notes,
    })
}

/// Generates `channel`'s events for `[from_ms, horizon_ms)`, resuming from the
/// stored history before `from_ms`: its programs and its recent break clips.
/// Writes nothing. [`extend`] and [`regenerate`](super::regenerate) differ
/// only in where they start and how they write the result.
pub(super) fn fill(
    store: &Store,
    channel: &Channel,
    pools: &[(Source, Vec<MediaItem>)],
    clips: &[Pool],
    timezone: Tz,
    from_ms: i64,
    horizon_ms: i64,
) -> Result<Generated, ScheduleError> {
    let n = channel.number;
    let clips_of = |name: &str| {
        clips
            .iter()
            .find(|pool| pool.name() == name)
            .map_or(&[][..], Pool::clips)
    };
    let breaks = channel.breaks.as_ref().map(|breaks| BreakPlan {
        every_ms: millis(breaks.every),
        length_ms: millis(breaks.length),
        fill: interlude(&breaks.fill, clips),
        idents: breaks.pad.as_deref().map_or(&[][..], clips_of),
        filler: channel.filler.as_deref().map_or(&[][..], clips_of),
    });
    let between = channel.between.as_ref().map(|between| BetweenPlan {
        length_ms: between.length.map(millis),
        fill: interlude(&between.fill, clips),
    });
    // Each rotation continues after its pool's newest clip already stored,
    // and each repeat limit counts from a clip's last airing. A clip that
    // started more than `memory_ms` (ROTATION_MEMORY_MS or the longest
    // repeat_after, whichever is longer) before `from_ms` cannot affect the
    // result: every new draw starts at or after `from_ms`, so the rotation
    // starts again at the first clip and the limit has passed either way.
    // Reading only that window keeps a channel that never stored a clip from
    // walking its whole history.
    let aired = if breaks.is_some() || between.is_some() {
        let memory = memory_ms(breaks.as_ref(), between.as_ref());
        store.clips_between(n, from_ms.saturating_sub(memory), from_ms)?
    } else {
        Vec::new()
    };
    let filler = channel.filler.as_deref().map_or(&[][..], clips_of);
    let grid = channel.grid.map(millis);

    // The nights off the air and the clip that starts each. Where the last
    // stored event ends, and what it is, tells a run that starts in the gap
    // before a sign-off from one that starts after a program.
    // `between` reads it too: it plays before the run's first program when
    // the last stored event is a program that ends where the run starts.
    let (nights, sign_off) = match &channel.sign_off {
        Some(config) => (
            nights(config, timezone, from_ms, horizon_ms)?,
            sign_off_clip(clips_of(&config.pool), config.clip.as_deref()),
        ),
        None => (Vec::new(), None),
    };
    let last_event = if channel.sign_off.is_some() || between.is_some() {
        store
            .last_event_before(n, from_ms)?
            .map(|event| (event.end_ms, event.kind))
    } else {
        None
    };

    let generated = match &channel.plan {
        Plan::Fixed { sources, mode } => {
            let lane = lane_of(pools, *mode, sources);
            // Sequential needs only the last earlier program. Shuffle needs
            // the programs back to the N - k distinct pool items cooling
            // down, and weighted the same for each of its sources.
            let recent = if *mode == Mode::Sequential {
                store.last_program_before(n, from_ms)?.into_iter().collect()
            } else {
                recent_history(store, n, std::slice::from_ref(&lane), from_ms)?
            };
            let resume = Resume {
                recent,
                aired,
                last_event,
            };
            if channel.sign_off.is_none() {
                let params = Params {
                    channel: n,
                    mode: *mode,
                    breaks,
                    between,
                    grid_ms: grid,
                    filler,
                };
                generate(&params, &lane.sources, &resume, from_ms, horizon_ms)?
            } else {
                // One lane over all time, cut by the nights off the air, with
                // the filler pool for the gap before each sign-off.
                let layout = Layout {
                    channel: n,
                    breaks,
                    between,
                    grid_ms: grid,
                    lanes: vec![lane],
                    default: None,
                    spans: vec![Span {
                        start_ms: i64::MIN,
                        end_ms: i64::MAX,
                        block: Some(0),
                    }],
                    filler,
                    nights,
                    sign_off,
                };
                generate_fixed(&layout, &resume, from_ms, horizon_ms)?
            }
        }
        Plan::Blocks { blocks, default } => {
            let mut lanes: Vec<Lane<'_>> = blocks
                .iter()
                .map(|block| lane_of(pools, block.mode, &block.sources))
                .collect();
            let default = default.as_ref().map(|lineup| {
                lanes.push(lane_of(pools, lineup.mode, &lineup.sources));
                lanes.len() - 1
            });
            let recent = recent_history(store, n, &lanes, from_ms)?;
            let layout = Layout {
                channel: n,
                breaks,
                between,
                grid_ms: grid,
                spans: spans(blocks, timezone, from_ms, horizon_ms)?,
                lanes,
                default,
                filler,
                nights,
                sign_off,
            };
            let resume = Resume {
                recent,
                aired,
                last_event,
            };
            generate_blocks(&layout, &resume, from_ms, horizon_ms)?
        }
        // A live channel plays its stream, so it has no events.
        Plan::Live { .. } => Generated {
            events: Vec::new(),
            cursor: None,
            notes: Vec::new(),
        },
    };
    Ok(generated)
}

/// A lineup's lane: each of its sources with its weight and its pool in
/// `pools`. A source with no pool there counts as empty.
pub(super) fn lane_of<'a>(
    pools: &'a [(Source, Vec<MediaItem>)],
    mode: Mode,
    sources: &'a [WeightedSource],
) -> Lane<'a> {
    Lane {
        mode,
        sources: sources
            .iter()
            .map(|entry| SourcePool {
                source: &entry.source,
                weight: entry.weight,
                items: pools
                    .iter()
                    .find(|(pooled, _)| pooled == &entry.source)
                    .map_or(&[][..], |(_, items)| items.as_slice()),
            })
            .collect(),
    }
}

/// The generator's view of the pools `fill` draws from, their clips looked
/// up in `clips` by name.
fn interlude<'a>(fill: &'a config::Interlude, clips: &'a [Pool]) -> Interlude<'a> {
    let pool_of = |pool: &'a PoolUse| ClipPool {
        name: &pool.name,
        clips: clips
            .iter()
            .find(|scanned| scanned.name() == pool.name)
            .map_or(&[][..], Pool::clips),
        rotation: pool.rotation,
        repeat_after_ms: pool
            .repeat_after
            .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX)),
        kind: event_kind(pool.kind),
    };
    Interlude {
        pools: fill
            .pools
            .iter()
            .map(|entry| (pool_of(&entry.pool), entry.weight))
            .collect(),
        open: fill.open.as_ref().map(pool_of),
        close: fill.close.as_ref().map(pool_of),
    }
}

/// The event kind a pool's clips are scheduled as.
fn event_kind(kind: ClipKind) -> EventKind {
    match kind {
        ClipKind::Commercial | ClipKind::Trailer => EventKind::Break,
        ClipKind::Bump | ClipKind::Stinger | ClipKind::Ident => EventKind::Ident,
        ClipKind::Filler => EventKind::Filler,
    }
}

/// A configured duration in whole milliseconds. Config durations are whole
/// seconds or more, so nothing is lost.
fn millis(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// The fewest rows one read of [`recent_history`] asks for.
const HISTORY_PAGE: usize = 256;

/// Reads `channel`'s programs before `before_ms`, newest first, until every
/// lane has what it resumes from, or the history ends: a shuffle lane the
/// N - k distinct pool items it keeps cooling down, a weighted lane the same
/// for each of its sources' pools, and a sequential lane one program from its
/// pool. Every run therefore sees what an unbroken run would.
///
/// A row adds at most one item to a pool, so each page asks for as many rows
/// as the pool furthest from its target still lacks, and no fewer than
/// [`HISTORY_PAGE`]: it never reads more than a page past what it needs,
/// however large the pools are. It reads on past programs cut into several
/// events and ids from other pools or no longer in any, and reads the whole
/// history when it never satisfies some pool, for example a block whose pool
/// has not played yet.
fn recent_history(
    store: &Store,
    channel: u32,
    lanes: &[Lane<'_>],
    before_ms: i64,
) -> Result<Vec<MediaId>, ScheduleError> {
    // For each pool: the ids it counts, how many distinct ones it needs, and
    // those found so far.
    let mut needs: Vec<(HashSet<&str>, usize, HashSet<&str>)> = Vec::new();
    for lane in lanes {
        match lane.mode {
            Mode::Shuffle => needs.push({
                let (ids, target) = cooling_target(lane.items());
                (ids, target, HashSet::new())
            }),
            Mode::Weighted => {
                for entry in &lane.sources {
                    let (ids, target) = cooling_target(entry.items.iter());
                    needs.push((ids, target, HashSet::new()));
                }
            }
            Mode::Sequential => {
                let ids: HashSet<&str> = lane.items().map(|item| item.id.as_str()).collect();
                let target = ids.len().min(1);
                needs.push((ids, target, HashSet::new()));
            }
        }
    }
    let mut recent = Vec::new();
    let mut bound = before_ms;
    loop {
        let lacking = needs
            .iter()
            .map(|(_, target, found)| target.saturating_sub(found.len()))
            .max()
            .unwrap_or(0);
        if lacking == 0 {
            break;
        }
        let page = u32::try_from(lacking.max(HISTORY_PAGE)).unwrap_or(u32::MAX);
        let rows = store.recent_programs_before(channel, bound, page)?;
        let full = rows.len() == page as usize;
        for (start_ms, id) in rows {
            bound = start_ms;
            for (ids, _, found) in &mut needs {
                if let Some(&pooled) = ids.get(id.as_str()) {
                    found.insert(pooled);
                }
            }
            recent.push(id);
        }
        if !full {
            break;
        }
    }
    Ok(recent)
}
