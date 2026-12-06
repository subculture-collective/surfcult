//! The channel banner: what it says when the viewer changes channel or
//! presses OK.
//!
//! [`banner`] reads the channel's schedule and the library from the
//! [`Store`] and returns a [`Banner`]: the channel's number and name, the
//! program on now with its local start and end time, or `OFF THE AIR` and
//! `NO SCHEDULE` when nothing is. The run loop draws it in the Cable Grid
//! design with [`paint::banner`](crate::paint::banner) and hands the bitmap
//! to [`Player::show_banner`](crate::player::Player::show_banner).

use chrono::{TimeZone, Timelike};

use crate::config::{Channel, Tz};
use crate::guide::{self, Cell, Window};
use crate::library::{MediaId, MediaSource};
use crate::live::LiveStatus;
use crate::schedule::HORIZON_MS;
use crate::store::Store;
use crate::timeline::{Lookup, lookup};

/// How long the banner stays up unless the config or the environment says
/// otherwise.
pub const DEFAULT_BANNER_MS: i64 = 5_000;

/// What the banner says. The run loop draws it; every field is plain text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Banner {
    pub number: u32,
    pub name: String,
    /// The program on now (`Series: Episode` for an episode), `NEXT: ...`
    /// during a break between programs, `OFF THE AIR` or `NO SCHEDULE`.
    pub title: String,
    /// Local start and end of that program, such as `19:00–19:30`, the time
    /// the channel comes back on (`BACK AT 06:00`), or empty.
    pub times: String,
    /// The local time of day when the banner was made, `HH:MM`.
    pub clock: String,
    /// The program after the one on now, `NEXT 19:30 Title`, or empty when
    /// nothing follows it in the next three hours or no program is on.
    pub next: String,
}

/// The banner for `channel` at `now_ms`, with times in `timezone`.
///
/// The program on now is the guide cell on now, so a program cut by breaks
/// shows its whole extent, also during a break inside it. During a break,
/// filler or ident between two programs the banner names the next program.
/// When nothing is on and something is scheduled later, it says
/// `OFF THE AIR` and when the channel comes back; when the stored schedule
/// has nothing more for the next seven days, `NO SCHEDULE`. A schedule that
/// cannot be read counts as none.
pub fn banner(channel: &Channel, store: &Store, now_ms: i64, timezone: Tz) -> Banner {
    let (title, times, next) = what_is_on(channel.number, store, now_ms, timezone);
    Banner {
        number: channel.number,
        name: channel.name.clone(),
        title,
        times,
        clock: clock(now_ms, timezone),
        next,
    }
}

/// The banner for live channel `channel` at `now_ms`: `OFF AIR` when
/// `off_air`, and otherwise the stream's title from `status` (`LIVE` when it
/// has none), `LIVE` where the times go and the category and author on the
/// second line.
pub fn live_banner(
    channel: &Channel,
    status: Option<&LiveStatus>,
    off_air: bool,
    now_ms: i64,
    timezone: Tz,
) -> Banner {
    let (title, times, next) = if off_air {
        ("OFF AIR".to_string(), String::new(), String::new())
    } else {
        let status = status.filter(|s| s.live);
        let title = status
            .map(|s| s.title.clone())
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| "LIVE".into());
        let about: Vec<&str> = status
            .iter()
            .flat_map(|s| [s.category.as_str(), s.author.as_str()])
            .filter(|t| !t.is_empty())
            .collect();
        (title, "LIVE".to_string(), about.join(" · "))
    };
    Banner {
        number: channel.number,
        name: channel.name.clone(),
        title,
        times,
        clock: clock(now_ms, timezone),
        next,
    }
}

/// The banner of a live channel playing a past broadcast while the stream
/// is offline: its title (`RERUN` when it has none) and `RERUN` where a
/// program's times go.
pub fn rerun_banner(channel: &Channel, title: &str, now_ms: i64, timezone: Tz) -> Banner {
    Banner {
        number: channel.number,
        name: channel.name.clone(),
        title: if title.is_empty() { "RERUN" } else { title }.to_string(),
        times: "RERUN".into(),
        clock: clock(now_ms, timezone),
        next: String::new(),
    }
}

/// What a live channel's guide cell says: the stream's title while it is
/// live, `OFF AIR` while it is not, and `LIVE` before the first check or for
/// a stream with no title.
pub fn live_title(status: Option<&LiveStatus>) -> String {
    match status {
        Some(s) if !s.live => "OFF AIR".into(),
        Some(s) if !s.title.is_empty() => s.title.clone(),
        _ => "LIVE".into(),
    }
}

fn what_is_on(channel: u32, store: &Store, now_ms: i64, timezone: Tz) -> (String, String, String) {
    let cells = guide::build(store, store, &[channel], Window::starting_at(now_ms))
        .ok()
        .and_then(|rows| rows.into_iter().next())
        .map(|row| row.cells)
        .unwrap_or_default();
    if let Some(cell) = cells
        .iter()
        .find(|c| c.start_ms <= now_ms && now_ms < c.end_ms)
    {
        let next = cells
            .iter()
            .find(|c| c.start_ms >= cell.end_ms)
            .map(|c| format!("NEXT {} {}", clock(c.start_ms, timezone), title(c, store)))
            .unwrap_or_default();
        return (title(cell, store), span(cell, timezone), next);
    }
    let clip_on = store
        .events_between(channel, now_ms, now_ms.saturating_add(1))
        .is_ok_and(|events| matches!(lookup(&events, now_ms), Lookup::On { .. }));
    if clip_on && let Some(next) = cells.iter().find(|c| c.start_ms > now_ms) {
        return (
            format!("NEXT: {}", title(next, store)),
            span(next, timezone),
            String::new(),
        );
    }
    let next_start = store
        .events_between(channel, now_ms, now_ms.saturating_add(HORIZON_MS))
        .ok()
        .and_then(|events| events.into_iter().find(|e| e.start_ms > now_ms))
        .map(|event| event.start_ms);
    match next_start {
        Some(at) => (
            "OFF THE AIR".into(),
            format!("BACK AT {}", clock(at, timezone)),
            String::new(),
        ),
        None => ("NO SCHEDULE".into(), String::new(), String::new()),
    }
}

fn title(cell: &Cell, media: &impl MediaSource) -> String {
    program_title(&cell.media_id, media)
}

/// The item's [`display_title`](crate::library::MediaItem::display_title):
/// its series' name first for an episode, its artists first for a music
/// video. A program the library does not have is `UNKNOWN PROGRAM`.
pub fn program_title(media_id: &MediaId, media: &impl MediaSource) -> String {
    match media.resolve(media_id) {
        Ok(item) => item.display_title(),
        Err(_) => "UNKNOWN PROGRAM".into(),
    }
}

/// What a guide cell shows: a music block's title, or the program's
/// [`program_title`].
pub fn cell_title(cell: &Cell, media: &impl MediaSource) -> String {
    match &cell.title {
        Some(title) if !cell.songs.is_empty() => title.clone(),
        _ => program_title(&cell.media_id, media),
    }
}

fn span(cell: &Cell, timezone: Tz) -> String {
    format!(
        "{}–{}",
        clock(cell.start_ms, timezone),
        clock(cell.end_ms, timezone)
    )
}

/// `at_ms` as the local time of day, `HH:MM` on a 24-hour clock.
pub fn clock(at_ms: i64, timezone: Tz) -> String {
    match timezone.timestamp_millis_opt(at_ms).single() {
        Some(local) => format!("{:02}:{:02}", local.hour(), local.minute()),
        None => "--:--".into(),
    }
}

#[cfg(test)]
mod tests;
