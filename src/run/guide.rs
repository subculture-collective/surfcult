//! The program guide screen: which channel has the focus, which rows are on
//! screen, and what the guide shows at a moment ([`Guide::view`]).
//!
//! The guide covers the current half hour and the two after it. The focus is
//! on a channel; its program on now (or its first program in the window) is
//! the focused cell, and the info panel describes it. The rows on screen
//! follow the focus. A music channel's cells are hour blocks
//! ([`guide::listings`]); on the block on now the info panel names the song
//! playing, and on a later one the block's artists and its times.
//!
//! After [`IDLE_MS`] without a key, the rows scroll upward on their own, 4
//! pixel rows every [`SCROLL_EVERY_MS`], and loop. The next key stops the
//! scroll and puts the rows back where the focus is; the key does nothing
//! else. Scrolling moves the player's offset into one tall bitmap of every
//! row ([`Guide::top_row`]), so nothing is drawn again.
//!
//! New rows reach the player as just those on screen. When the keys have been
//! quiet for [`FILL_AFTER_MS`], the rest of the tall bitmap is drawn, up to
//! four rows a step, and sent whole ([`RowsState`]). Until then, a scroll
//! draws the rows it brings on screen and sends the screenful.
//!
//! Reading the listings costs far more than moving the focus, so the guide
//! keeps them until the grid moves to another half hour, or the schedule
//! changes ([`Guide::forget`]). It also keeps each library item it has read
//! for as long as it is open.

use std::cell::RefCell;
use std::collections::HashMap;

use chrono::{Datelike, TimeZone, Timelike};

use crate::config::{Channel, Plan, Tz};
use crate::guide::{self, Window};
use crate::library::{Collection, MediaId, MediaItem, MediaKind, MediaSource, SourceError};
use crate::overlay::{cell_title, clock, program_title};
use crate::paint::Crt;
use crate::paint::guide::{GuideCell, GuideRow, GuideView, PITCH, ROWS, RowsBitmap};
use crate::player::Overlay;
use crate::store::Store;

/// The time each of the guide's three slots covers.
pub const SLOT_MS: i64 = 30 * 60 * 1000;
/// The time the whole grid covers.
pub const SPAN_MS: i64 = 3 * SLOT_MS;
/// How far ahead the guide can go: 24 hours, in half hours.
pub const MAX_LATER: i64 = 48;
/// How long the guide waits without a key before it draws the rows that are
/// off screen, so that a key pressed again soon does not wait for them.
pub const FILL_AFTER_MS: i64 = 300;
/// How long the guide waits without a key before it scrolls.
pub const IDLE_MS: i64 = 5_000;
/// How often a scroll step comes.
pub const SCROLL_EVERY_MS: i64 = 100;
/// The pixel rows a scroll step moves: a multiple of 4, so the CRT pass's
/// scanlines stay on the screen's rows.
pub const SCROLL_STEP: u32 = 4;

#[derive(Debug)]
pub(super) struct Guide {
    /// The index of the focused channel in the TV's channel numbers.
    focus: usize,
    /// The index of the first channel on screen.
    first: usize,
    /// The window start and the focus last drawn.
    pub(super) drawn_for: Option<(i64, usize)>,
    /// What is on screen under the rows, once the body is shown.
    pub(super) backdrop: Option<Overlay>,
    /// The focused cell as drawn ([`crate::paint::guide::draw_focus`]) for
    /// each copy of its row that has been on screen.
    pub(super) focus_cells: Vec<(usize, Overlay)>,
    /// Whether the focus layer shows anything.
    pub(super) focus_shown: bool,
    /// The clock text last drawn.
    pub(super) clock_drawn: Option<String>,
    /// The bitmap row the rows overlay starts at on screen now.
    pub(super) shown_row: Option<u32>,
    /// How much of the rows' bitmap is drawn and sent.
    rows: RowsState,
    /// When the last key came, or the guide opened.
    idle_since_ms: i64,
    /// How many half hours past the current one the grid starts.
    later: i64,
    /// What the guide shows, as last read.
    listing: Option<Listing>,
    /// The library items read since the guide opened.
    items: RefCell<HashMap<MediaId, MediaItem>>,
    /// What each live channel's row says, by channel number.
    live: HashMap<u32, String>,
}

/// How much of the tall bitmap of every channel's row is drawn and sent.
#[derive(Debug)]
enum RowsState {
    /// Nothing of the rows last read, at the CRT level in use.
    Undrawn,
    /// Some or all of it is drawn here; the player has only the rows on
    /// screen.
    Parts {
        bitmap: RowsBitmap,
        /// The player refused the whole bitmap, so it is not sent again.
        refused: bool,
    },
    /// The player has the whole bitmap, and can scroll it as it is.
    Whole,
}

/// The listings of one window.
#[derive(Debug)]
struct Listing {
    /// The window's start.
    from: i64,
    /// Whether to read it again before it is next shown.
    stale: bool,
    /// Each channel's cells, in the TV's order.
    cells: Vec<Vec<guide::Cell>>,
    /// What the screen shows: the rows as read, and the date, the info panel
    /// and the focus as of the last [`Guide::view`].
    view: GuideView,
}

/// The store's library, keeping each item it reads, so the guide reads each
/// one once however many cells and songs name it.
struct Remembered<'a> {
    store: &'a Store,
    items: &'a RefCell<HashMap<MediaId, MediaItem>>,
}

impl MediaSource for Remembered<'_> {
    fn list_items(&self) -> Result<Vec<MediaItem>, SourceError> {
        self.store.list_items()
    }

    fn resolve(&self, id: &MediaId) -> Result<MediaItem, SourceError> {
        if let Some(item) = self.items.borrow().get(id) {
            return Ok(item.clone());
        }
        let item = self.store.resolve(id)?;
        self.items.borrow_mut().insert(id.clone(), item.clone());
        Ok(item)
    }

    fn list_collections(&self) -> Result<Vec<Collection>, SourceError> {
        self.store.list_collections()
    }
}

impl Guide {
    /// A guide opened at `now_ms` with the focus on channel `index` of
    /// `count`.
    pub(super) fn new(index: usize, count: usize, now_ms: i64) -> Self {
        let mut guide = Self {
            focus: index.min(count.saturating_sub(1)),
            first: 0,
            drawn_for: None,
            backdrop: None,
            focus_cells: Vec::new(),
            focus_shown: false,
            clock_drawn: None,
            shown_row: None,
            rows: RowsState::Undrawn,
            idle_since_ms: now_ms,
            later: 0,
            listing: None,
            items: RefCell::new(HashMap::new()),
            live: HashMap::new(),
        };
        guide.follow(count);
        guide
    }

    /// Moves the grid half an hour later (`later`) or earlier, between now
    /// and [`MAX_LATER`] half hours ahead. Returns whether it moved.
    pub(super) fn shift(&mut self, later: bool) -> bool {
        let before = self.later;
        self.later = if later {
            (self.later + 1).min(MAX_LATER)
        } else {
            (self.later - 1).max(0)
        };
        self.later != before
    }

    /// Where the grid starts at `now_ms`: the current half hour, moved on
    /// by [`Guide::shift`].
    pub(super) fn from(&self, now_ms: i64) -> i64 {
        window_start(now_ms) + self.later * SLOT_MS
    }

    pub(super) fn focus(&self) -> usize {
        self.focus
    }

    /// Draws every layer again at the next step: the CRT filter changed.
    pub(super) fn redraw(&mut self) {
        self.drawn_for = None;
        self.backdrop = None;
        self.new_rows();
        self.clock_drawn = None;
    }

    /// The rows on screen are out of date: what is drawn of them is dropped.
    pub(super) fn new_rows(&mut self) {
        self.rows = RowsState::Undrawn;
        self.shown_row = None;
    }

    /// Whether the player has the whole bitmap of the rows.
    pub(super) fn rows_are_whole(&self) -> bool {
        matches!(self.rows, RowsState::Whole)
    }

    /// The rows on screen when they show from row `top` of their bitmap, to
    /// send in place of what the player has, drawing those not drawn yet,
    /// and whether that is the whole bitmap, as with [`ROWS`] channels or
    /// fewer. `None` before the first [`Guide::view`].
    pub(super) fn rows_window(&mut self, top: u32, crt: Crt) -> Option<(Overlay, bool)> {
        let rows = &self.listing.as_ref()?.view.rows;
        if !matches!(self.rows, RowsState::Parts { .. }) {
            self.rows = RowsState::Parts {
                bitmap: RowsBitmap::new(rows),
                refused: false,
            };
        }
        match &mut self.rows {
            RowsState::Parts { bitmap, .. } => {
                let part = bitmap.window(rows, top, crt);
                let all = bitmap.whole().is_some_and(|w| w.height == part.height);
                Some((part, all))
            }
            RowsState::Undrawn | RowsState::Whole => None,
        }
    }

    /// Once the keys have been quiet at `now_ms`, draws a few more of the
    /// rows that are off screen, nearest below row `top` first. Returns the
    /// whole bitmap, to send, when it is complete; then
    /// [`Guide::rows_sent`] says how that went.
    pub(super) fn fill_rows(&mut self, now_ms: i64, top: u32, crt: Crt) -> Option<&Overlay> {
        if now_ms - self.idle_since_ms < FILL_AFTER_MS {
            return None;
        }
        let rows = &self.listing.as_ref()?.view.rows;
        match &mut self.rows {
            RowsState::Parts {
                bitmap,
                refused: false,
            } => {
                bitmap.fill(rows, top, crt);
                bitmap.whole()
            }
            _ => None,
        }
    }

    /// The player took the whole bitmap (`taken`), which need not be kept
    /// here any more, or refused it.
    pub(super) fn rows_sent(&mut self, taken: bool) {
        if taken {
            self.rows = RowsState::Whole;
        } else if let RowsState::Parts { refused, .. } = &mut self.rows {
            *refused = true;
        }
    }

    /// The schedule, the channels or the library may have changed: reads
    /// them again when the focus or the grid next moves.
    /// Sets what each live channel's row says ([`live_title`](crate::overlay::live_title)),
    /// by channel number. A change reads the rows again before they are next
    /// shown.
    pub(super) fn set_live(&mut self, live: HashMap<u32, String>) {
        if live != self.live {
            self.live = live;
            if let Some(listing) = self.listing.as_mut() {
                listing.stale = true;
            }
        }
    }

    pub(super) fn forget(&mut self) {
        self.items.get_mut().clear();
        if let Some(listing) = self.listing.as_mut() {
            listing.stale = true;
        }
    }

    /// What the last [`Guide::view`] returned.
    pub(super) fn shown_view(&self) -> Option<&GuideView> {
        self.listing.as_ref().map(|listing| &listing.view)
    }

    /// Whether the rows are scrolling on their own at `now_ms`. Fewer
    /// channels than fit on screen never scroll.
    pub(super) fn scrolling(&self, now_ms: i64, count: usize) -> bool {
        count > ROWS && now_ms - self.idle_since_ms >= IDLE_MS
    }

    /// A key came at `now_ms`. Returns whether the rows were scrolling, in
    /// which case the key only stops them.
    pub(super) fn touch(&mut self, now_ms: i64, count: usize) -> bool {
        let was = self.scrolling(now_ms, count);
        self.idle_since_ms = now_ms;
        was
    }

    /// The bitmap row the rows overlay should start at on screen at
    /// `now_ms`: the focus's rows, or where the scroll has got to. The
    /// bitmap holds every channel's row and then the first [`ROWS`] again, so
    /// the loop has no seam.
    pub(super) fn top_row(&self, now_ms: i64, count: usize) -> u32 {
        let rest = self.first as u32 * PITCH;
        if !self.scrolling(now_ms, count) {
            return rest;
        }
        let steps = (now_ms - self.idle_since_ms - IDLE_MS) / SCROLL_EVERY_MS;
        let moved = u64::try_from(steps).unwrap_or(0) * u64::from(SCROLL_STEP);
        let loop_len = u64::from(count as u32 * PITCH);
        ((u64::from(rest) + moved) % loop_len) as u32
    }

    /// Moves the focus one row up (`up`) or down, stopping at the ends.
    /// Returns whether it moved.
    pub(super) fn step(&mut self, up: bool, count: usize) -> bool {
        let before = self.focus;
        self.focus = if up {
            self.focus.saturating_sub(1)
        } else {
            (self.focus + 1).min(count.saturating_sub(1))
        };
        self.follow(count);
        self.focus != before
    }

    /// Keeps the focused row on screen, and the screen full when it can be.
    fn follow(&mut self, count: usize) {
        if self.focus < self.first {
            self.first = self.focus;
        } else if self.focus >= self.first + ROWS {
            self.first = self.focus + 1 - ROWS;
        }
        self.first = self.first.min(count.saturating_sub(ROWS));
    }

    /// What the guide shows at `now_ms` for `channels` (in the TV's order),
    /// and how much of it is new since the last call. The listings are read
    /// only for a new window or after [`Guide::forget`]; otherwise only the
    /// focus and the info panel are worked out.
    pub(super) fn view(
        &mut self,
        channels: &[&Channel],
        store: &Store,
        now_ms: i64,
        timezone: Tz,
    ) -> (&GuideView, Changed) {
        let from = self.from(now_ms);
        let media = Remembered {
            store,
            items: &self.items,
        };
        let kept = self
            .listing
            .take()
            .filter(|listing| listing.from == from && !listing.stale);
        let rows = kept.is_none();
        let listing =
            self.listing.insert(kept.unwrap_or_else(|| {
                Listing::read(from, channels, store, &media, &self.live, timezone)
            }));
        let date = date(now_ms, timezone);
        let header = rows || listing.view.date != date;
        listing.view.date = date;
        listing.focus_on(self.focus, channels, &media, now_ms, timezone);
        (&listing.view, Changed { rows, header })
    }
}

/// What [`Guide::view`] found changed besides the focus and the info panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Changed {
    /// The channel rows were read again.
    pub(super) rows: bool,
    /// The slot times or the date may differ.
    pub(super) header: bool,
}

impl Listing {
    /// Reads the three half hours from `from`. A live channel's row is one
    /// cell across them that says what `live` has for it.
    fn read(
        from: i64,
        channels: &[&Channel],
        store: &Store,
        media: &Remembered<'_>,
        live: &HashMap<u32, String>,
        timezone: Tz,
    ) -> Self {
        let window = Window {
            from_ms: from,
            to_ms: from + SPAN_MS,
        };
        let built = guide::listings(store, media, channels, timezone, window);
        // Listings that could not be read are asked for again.
        let stale = built.is_err();
        let mut cells: Vec<Vec<guide::Cell>> = built
            .unwrap_or_default()
            .into_iter()
            .map(|row| row.cells)
            .collect();
        cells.resize_with(channels.len(), Vec::new);
        for (channel, cells) in channels.iter().zip(cells.iter_mut()) {
            if let Plan::Live { .. } = channel.plan {
                let title = live
                    .get(&channel.number)
                    .cloned()
                    .unwrap_or_else(|| "LIVE".into());
                *cells = vec![live_cell(channel.number, title, window)];
            }
        }
        let mut rows: Vec<GuideRow> = channels
            .iter()
            .zip(&cells)
            .map(|(channel, cells)| GuideRow {
                number: channel.number,
                name: channel.name.clone(),
                cells: cells
                    .iter()
                    .map(|cell| GuideCell {
                        title: match (&channel.plan, &cell.title) {
                            (Plan::Live { .. }, Some(title)) => title.clone(),
                            _ => cell_title(cell, media),
                        },
                        left: (cell.start_ms - from) as f32 / SPAN_MS as f32,
                        right: (cell.end_ms - from) as f32 / SPAN_MS as f32,
                        continues_before: cell.start_ms < from,
                        continues_after: cell.end_ms > from + SPAN_MS,
                        movie: media
                            .resolve(&cell.media_id)
                            .is_ok_and(|item| item.kind == MediaKind::Movie),
                    })
                    .collect(),
            })
            .collect();
        // The first ROWS again after every channel, for the loop.
        if rows.len() > ROWS {
            rows.extend_from_within(..ROWS);
        }
        Self {
            from,
            stale,
            cells,
            view: GuideView {
                info: Default::default(),
                slots: [0, 1, 2].map(|i| clock(from + i * SLOT_MS, timezone)),
                date: String::new(),
                rows,
                focus: None,
            },
        }
    }

    /// Puts the focus on channel `index`: its cell on at the grid's start,
    /// or now, and the info panel that describes it.
    fn focus_on(
        &mut self,
        index: usize,
        channels: &[&Channel],
        media: &Remembered<'_>,
        now_ms: i64,
        timezone: Tz,
    ) {
        // The focused cell is the program on at the grid's start, or now.
        let at = now_ms.max(self.from);
        let mut info_title = String::new();
        // A later music block's times, for the info panel.
        let mut info_times = None;
        self.view.focus = None;
        let cells = self.cells.get(index).filter(|cells| !cells.is_empty());
        if let Some(cells) = cells {
            let i = cells
                .iter()
                .position(|c| c.start_ms <= at && at < c.end_ms)
                .unwrap_or(0);
            let cell = &cells[i];
            self.view.focus = Some((index, i));
            info_title = self.view.rows[index].cells[i].title.clone();
            let on_now = cell.start_ms <= now_ms && now_ms < cell.end_ms;
            // On a music block on now, the song on now, or the next one
            // during a bump; on a later one, its times.
            let song = cell.songs.iter().find(|s| now_ms < s.end_ms);
            if on_now && let Some(song) = song {
                info_title = program_title(&song.media_id, media);
            } else if !on_now && !cell.songs.is_empty() {
                info_times = Some(format!(
                    "{}–{}",
                    clock(cell.start_ms, timezone),
                    clock(cell.end_ms, timezone)
                ));
            }
        }
        let focused = channels.get(index);
        let day = timezone
            .timestamp_millis_opt(now_ms)
            .single()
            .map(|l| weekday(l.weekday()))
            .unwrap_or_default();
        let info_title = if info_title.is_empty() {
            "NOTHING SCHEDULED".to_string()
        } else {
            format!("“{info_title}”")
        };
        self.view.info = [
            focused.map(|c| c.name.clone()).unwrap_or_default(),
            info_title,
            match info_times {
                Some(times) => format!("{day} {times}"),
                None => day.to_string(),
            },
            focused
                .map(|c| format!("Channel {}", c.number))
                .unwrap_or_default(),
        ];
    }
}

/// A live channel's one cell, across `window` and beyond it both ways.
fn live_cell(channel: u32, title: String, window: Window) -> guide::Cell {
    guide::Cell {
        media_id: MediaId::new(format!("live-{channel}")),
        start_ms: window.from_ms.saturating_sub(1),
        end_ms: window.to_ms.saturating_add(1),
        title: Some(title),
        description: None,
        genres: Vec::new(),
        songs: Vec::new(),
    }
}

/// The date row's text at `now_ms`, such as `Saturday November 28`.
fn date(now_ms: i64, timezone: Tz) -> String {
    timezone
        .timestamp_millis_opt(now_ms)
        .single()
        .map(|l| format!("{} {} {}", weekday(l.weekday()), month(l.month()), l.day()))
        .unwrap_or_default()
}

/// The start of the half hour `now_ms` is in.
pub(super) fn window_start(now_ms: i64) -> i64 {
    now_ms - now_ms.rem_euclid(SLOT_MS)
}

/// `now_ms` as `HH:MM:SS` in `timezone`, for the guide's clock.
pub(super) fn clock_with_seconds(now_ms: i64, timezone: Tz) -> String {
    match timezone.timestamp_millis_opt(now_ms).single() {
        Some(l) => format!("{:02}:{:02}:{:02}", l.hour(), l.minute(), l.second()),
        None => "--:--:--".into(),
    }
}

fn weekday(day: chrono::Weekday) -> &'static str {
    use chrono::Weekday::*;
    match day {
        Mon => "Monday",
        Tue => "Tuesday",
        Wed => "Wednesday",
        Thu => "Thursday",
        Fri => "Friday",
        Sat => "Saturday",
        Sun => "Sunday",
    }
}

fn month(month: u32) -> &'static str {
    [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ]
    .get(month.saturating_sub(1) as usize)
    .copied()
    .unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_focus_stops_at_the_ends_and_the_rows_follow_it() {
        let mut g = Guide::new(0, 6, 0);
        assert_eq!((g.focus, g.first), (0, 0));
        assert!(!g.step(true, 6), "already at the top");
        for _ in 0..4 {
            assert!(g.step(false, 6));
        }
        assert_eq!((g.focus, g.first), (4, 1));
        assert!(g.step(false, 6));
        assert!(!g.step(false, 6), "already at the bottom");
        assert_eq!((g.focus, g.first), (5, 2));
        for _ in 0..3 {
            g.step(true, 6);
        }
        assert_eq!((g.focus, g.first), (2, 2));
        g.step(true, 6);
        assert_eq!((g.focus, g.first), (1, 1));
    }

    #[test]
    fn opening_on_a_low_channel_fills_the_screen() {
        // The focus on the last of six channels shows the last four.
        let g = Guide::new(5, 6, 0);
        assert_eq!((g.focus, g.first), (5, 2));
        // Fewer channels than rows start at the top.
        let g = Guide::new(2, 3, 0);
        assert_eq!((g.focus, g.first), (2, 0));
    }

    #[test]
    fn the_window_starts_on_the_half_hour() {
        let half = SLOT_MS;
        assert_eq!(window_start(10 * half + 1), 10 * half);
        assert_eq!(window_start(10 * half), 10 * half);
        assert_eq!(clock_with_seconds(3_723_000, Tz::UTC), "01:02:03");
    }

    #[test]
    fn the_rows_scroll_after_five_seconds_without_a_key_and_loop() {
        let count = 6;
        let g = Guide::new(0, count, 1_000);
        assert_eq!(g.top_row(5_999, count), 0);
        assert!(!g.scrolling(5_999, count));
        assert!(g.scrolling(6_000, count));
        assert_eq!(g.top_row(6_099, count), 0);
        assert_eq!(g.top_row(6_100, count), SCROLL_STEP);
        assert_eq!(g.top_row(7_000, count), 10 * SCROLL_STEP);
        // Six rows of 92 pixels loop after 552 pixel rows: 138 steps.
        let loop_len = count as u32 * PITCH;
        assert_eq!(loop_len / SCROLL_STEP, 138);
        assert_eq!(g.top_row(6_000 + 138 * SCROLL_EVERY_MS, count), 0);
        assert_eq!(g.top_row(6_000 + 139 * SCROLL_EVERY_MS, count), SCROLL_STEP);
    }

    #[test]
    fn a_key_stops_the_scroll_and_the_wait_starts_again() {
        let count = 6;
        let mut g = Guide::new(0, count, 0);
        assert!(!g.touch(4_000, count), "not scrolling yet");
        assert!(!g.scrolling(8_999, count));
        assert!(g.touch(9_500, count), "the key stops the scroll");
        assert_eq!(g.top_row(9_500, count), 0, "back where the focus is");
        assert_eq!(g.top_row(14_499, count), 0);
        assert!(g.scrolling(14_500, count));
    }

    #[test]
    fn a_scroll_starts_from_the_rows_the_focus_put_on_screen() {
        let count = 6;
        let mut g = Guide::new(0, count, 0);
        for _ in 0..5 {
            g.step(false, count);
        }
        assert_eq!(g.top_row(0, count), 2 * PITCH);
        assert_eq!(g.top_row(5_100, count), 2 * PITCH + SCROLL_STEP);
    }

    #[test]
    fn four_channels_or_fewer_never_scroll() {
        let g = Guide::new(0, ROWS, 0);
        assert!(!g.scrolling(60_000, ROWS));
        assert_eq!(g.top_row(60_000, ROWS), 0);
    }

    #[test]
    fn left_and_right_move_the_grid_by_half_hours_between_now_and_a_day_ahead() {
        let mut g = Guide::new(0, 6, 0);
        let now = 10 * SLOT_MS + 5;
        assert_eq!(g.from(now), 10 * SLOT_MS);
        assert!(!g.shift(false), "not before now");
        assert!(g.shift(true));
        assert_eq!(g.from(now), 11 * SLOT_MS);
        for _ in 0..60 {
            g.shift(true);
        }
        assert_eq!(g.from(now), (10 + MAX_LATER) * SLOT_MS);
        assert!(!g.shift(true), "not past a day ahead");
        assert!(g.shift(false));
        assert_eq!(g.from(now), (10 + MAX_LATER - 1) * SLOT_MS);
    }

    #[test]
    fn the_info_panel_names_the_song_on_now_and_a_later_music_block_s_times() {
        use crate::config::{Mode, Picture, Plan};
        use crate::library::{MediaId, MediaItem};
        use crate::store::LibraryEntry;
        use crate::timeline::{Event, EventKind};

        const MINUTE: i64 = 60_000;
        // 2026-11-28 13:00 UTC.
        let hour = 1_795_870_800_000;
        assert_eq!(hour % (60 * MINUTE), 0);
        let mut store = Store::open_in_memory().unwrap();
        let mut events = Vec::new();
        let mut entries = Vec::new();
        for (i, artist) in ["The Clash", "Blondie"].iter().enumerate() {
            let mut item =
                MediaItem::new(format!("s{i}"), "Song", MediaKind::Song, 5 * MINUTE as u64);
            item.artists = vec![artist.to_string()];
            entries.push(LibraryEntry { item, path: None });
        }
        // Five-minute songs, The Clash then Blondie, for three hours.
        for n in 0..36 {
            events.push(Event {
                start_ms: hour + n * 5 * MINUTE,
                end_ms: hour + (n + 1) * 5 * MINUTE,
                media_id: MediaId::new(format!("s{}", n % 2)),
                media_offset_ms: 0,
                media_duration_ms: 5 * MINUTE as u64,
                kind: EventKind::Program,
            });
        }
        store.write_events(34, &events).unwrap();
        store.replace_library(&entries, &[], 0).unwrap();
        let channel = Channel {
            number: 34,
            name: "PUNK".into(),
            plan: Plan::Fixed {
                sources: Vec::new(),
                mode: Mode::Shuffle,
            },
            grid: None,
            breaks: None,
            between: None,
            filler: None,
            sign_off: None,
            picture: Some(Picture::Cover),
        };
        let now = hour + 7 * MINUTE;
        let mut g = Guide::new(0, 1, now);
        let (view, changed) = g.view(&[&channel], &store, now, Tz::UTC);
        assert!(changed.rows && changed.header);
        assert_eq!(view.info[1], "“Blondie – Song”");
        assert_eq!(view.info[2], "Saturday");
        let titles: Vec<&str> = view.rows[0]
            .cells
            .iter()
            .map(|c| c.title.as_str())
            .collect();
        assert_eq!(titles, vec!["The Clash · Blondie"; 2]);
        // Two half hours later the grid starts at 14:00, in a later block.
        g.shift(true);
        g.shift(true);
        let (view, changed) = g.view(&[&channel], &store, now, Tz::UTC);
        assert!(changed.rows, "a new window is read");
        assert_eq!(view.info[1], "“The Clash · Blondie”");
        assert_eq!(view.info[2], "Saturday 14:00–15:00");
    }

    #[test]
    fn the_listings_are_read_once_a_window_until_the_schedule_changes() {
        use crate::config::{Mode, Plan};
        use crate::store::LibraryEntry;
        use crate::timeline::{Event, EventKind};

        // Five past a half hour.
        let from = 2_000_000 * SLOT_MS;
        let now = from + 5 * 60_000;
        let mut store = Store::open_in_memory().unwrap();
        let entries: Vec<LibraryEntry> = ["first", "second"]
            .map(|id| LibraryEntry {
                item: MediaItem::new(id, id, MediaKind::Movie, SPAN_MS as u64),
                path: None,
            })
            .into();
        store.replace_library(&entries, &[], 0).unwrap();
        let program = |media: &str| Event {
            start_ms: from,
            end_ms: from + SPAN_MS,
            media_id: MediaId::new(media),
            media_offset_ms: 0,
            media_duration_ms: SPAN_MS as u64,
            kind: EventKind::Program,
        };
        let channels: Vec<Channel> = (1..=6)
            .map(|number| Channel {
                number,
                name: format!("CHANNEL {number}"),
                plan: Plan::Fixed {
                    sources: Vec::new(),
                    mode: Mode::Shuffle,
                },
                grid: None,
                breaks: None,
                between: None,
                filler: None,
                sign_off: None,
                picture: None,
            })
            .collect();
        for channel in &channels {
            store
                .write_events(channel.number, &[program("first")])
                .unwrap();
        }
        let channels: Vec<&Channel> = channels.iter().collect();
        let mut g = Guide::new(0, 6, now);
        let (view, changed) = g.view(&channels, &store, now, Tz::UTC);
        assert_eq!(
            changed,
            Changed {
                rows: true,
                header: true
            }
        );
        // Every channel, then the first four again.
        let numbers: Vec<u32> = view.rows.iter().map(|r| r.number).collect();
        assert_eq!(numbers, [1, 2, 3, 4, 5, 6, 1, 2, 3, 4]);
        assert_eq!(view.focus, Some((0, 0)));
        assert_eq!(view.info[3], "Channel 1");

        // The store changes under the open guide.
        store
            .replace_events_from(2, from, &[program("second")])
            .unwrap();
        g.step(false, 6);
        let (view, changed) = g.view(&channels, &store, now, Tz::UTC);
        assert_eq!(
            changed,
            Changed {
                rows: false,
                header: false
            }
        );
        assert_eq!(view.focus, Some((1, 0)));
        assert_eq!(view.info[1], "“first”", "as read before");
        assert_eq!(view.info[3], "Channel 2");

        // Told so, the guide reads them again.
        g.forget();
        let (view, changed) = g.view(&channels, &store, now, Tz::UTC);
        assert_eq!(
            changed,
            Changed {
                rows: true,
                header: true
            }
        );
        assert_eq!(view.info[1], "“second”");
    }

    #[test]
    fn a_live_channels_row_is_one_cell_that_says_what_is_on() {
        use crate::config::Config;

        let config = Config::parse(
            r#"
            timezone = "UTC"
            [[channel]]
            number = 40
            name = "LOFI"
            live = "https://twitch.tv/lofigirl"
            [[channel]]
            number = 41
            name = "QUIET"
            live = "https://twitch.tv/quiet"
            "#,
        )
        .unwrap();
        let channels: Vec<&Channel> = config.channels.iter().collect();
        let store = Store::open_in_memory().unwrap();
        let now = 2_000_000 * SLOT_MS + 60_000;
        let mut g = Guide::new(0, 2, now);
        g.set_live(HashMap::from([(40, "lofi radio".to_string())]));

        let (view, _) = g.view(&channels, &store, now, Tz::UTC);
        let rows: Vec<(&str, bool, bool)> = view
            .rows
            .iter()
            .flat_map(|row| &row.cells)
            .map(|c| (c.title.as_str(), c.continues_before, c.continues_after))
            .collect();
        // Without a title for it, a live channel says LIVE.
        assert_eq!(rows, [("lofi radio", true, true), ("LIVE", true, true)]);
        assert_eq!(view.info[1], "“lofi radio”");

        // A new title reads the rows again.
        g.set_live(HashMap::from([
            (40, "lofi radio".to_string()),
            (41, "OFF AIR".to_string()),
        ]));
        let (view, changed) = g.view(&channels, &store, now, Tz::UTC);
        assert!(changed.rows);
        assert_eq!(view.rows[1].cells[0].title, "OFF AIR");
    }
}
