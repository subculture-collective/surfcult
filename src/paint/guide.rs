//! The program guide in the Cable Grid design
//! (`docs/design/cable-grid.md#tv-screens`), drawn from a [`GuideView`]
//! the run loop builds.
//!
//! The top-left quarter is the info panel for the focused program; the
//! top-right quarter is left clear, where the player draws the video
//! ([`VideoArea::TopRight`](crate::player::VideoArea::TopRight)). The bottom
//! half is the grid: a header of three half-hour slots, a date row, and
//! [`ROWS`] channel rows.
//!
//! The screen is drawn in parts, each its own overlay, so a change redraws
//! only what it changes:
//!
//! - the body ([`draw_body`]), which is the same every time;
//! - the slot times and the date ([`draw_header`]);
//! - the clock cell ([`draw_clock`]), which ticks;
//! - every channel row, none of them in focus ([`RowsBitmap`]), which can
//!   scroll;
//! - the focused cell ([`draw_focus`]), put over the rows where they are
//!   scrolled to ([`place_focus`]);
//! - the info panel ([`draw_info`]).
//!
//! The header, the focused cell, the info panel and the rows are patches
//! ([`patch`](super::patch)): they have the pixels a CRT pass over the whole
//! would give them. The body and the clock come before the pass, which the
//! caller runs; the patches have had it.
//!
//! Only [`ROWS`] rows show at a time, and drawing every channel's takes
//! several times as long, so the rows' bitmap is drawn as it is needed.
//! [`RowsBitmap::window`] draws only the rows on screen that are not drawn
//! yet, so a scroll never shows a blank row. [`RowsBitmap::fill`] draws up
//! to [`ROWS`] more, for the caller to call on later steps until the bitmap
//! is whole and can be scrolled as it is. Each row is a patch, so the order
//! they are drawn in makes no difference.

use std::ops::Range;

use tiny_skia::PathBuilder;

use super::palette::*;
use super::patch::{self, Area, REACH};
use super::{Canvas, Crt, Font, Rgba, Shadow};
use crate::player::Overlay;

/// The number of channel rows on screen.
pub const ROWS: usize = 4;

const SCREEN: (f32, f32) = (1920.0, 1080.0);
/// The grid's left edge and width, inside the 5% margin a TV may cut off.
const GRID_X: f32 = 96.0;
const GRID_W: f32 = 1728.0;
const CHANNEL_W: f32 = 280.0;
const GAP: f32 = 6.0;
const HEADER_Y: f32 = 556.0;
const HEADER_H: f32 = 52.0;
const DATE_Y: f32 = 614.0;
const DATE_H: f32 = 40.0;
const ROWS_Y: f32 = 660.0;
const ROW_H: f32 = 86.0;
/// The distance from one row's top to the next's, a multiple of 4.
pub const PITCH: u32 = 92;
/// The height of the rows on screen.
pub const VISIBLE: u32 = ROWS as u32 * PITCH;
const EDGE: f32 = 3.0;
const MARGIN: u32 = 16;
/// The slots' left edge and width, from the grid's left edge.
const SLOTS_X: f32 = CHANNEL_W + GAP;
const SLOTS_W: f32 = GRID_W - CHANNEL_W - GAP;

const SCREEN_AREA: Area = Area::new(0, 0, SCREEN.0 as i32, SCREEN.1 as i32);
/// The info panel's lines and their glow, inside its quarter.
const INFO_AREA: Area = Area::new(72, 100, 960, 452);
/// The slot times, the date and their glow, right of the clock's cell.
const HEADER_AREA: Area = Area::new(356, 544, 1848, 684);
/// The part of the screen the rows show in.
const ROWS_AREA: Area = Area::new(
    GRID_X as i32,
    ROWS_Y as i32,
    (GRID_X + GRID_W) as i32,
    ROWS_Y as i32 + VISIBLE as i32,
);

/// What one program cell shows.
#[derive(Debug, Clone, PartialEq)]
pub struct GuideCell {
    pub title: String,
    /// Where the cell starts and ends across the three slots, 0 to 1.
    pub left: f32,
    pub right: f32,
    /// The program started before the grid's first slot.
    pub continues_before: bool,
    /// The program ends after the grid's last slot.
    pub continues_after: bool,
    pub movie: bool,
}

/// One channel row.
#[derive(Debug, Clone, PartialEq)]
pub struct GuideRow {
    pub number: u32,
    pub name: String,
    pub cells: Vec<GuideCell>,
}

/// Everything the guide shows, already worked out.
#[derive(Debug, Clone, PartialEq)]
pub struct GuideView {
    /// The info panel's lines, top to bottom: the channel, the program, the
    /// day and the channel number. The second is set in yellow.
    pub info: [String; 4],
    /// The three slots' start times.
    pub slots: [String; 3],
    /// The date row's text.
    pub date: String,
    /// Every channel's row, in order; a [`RowsBitmap`] draws them.
    pub rows: Vec<GuideRow>,
    /// The focused cell: its row in `rows` and its place in that row.
    pub focus: Option<(usize, usize)>,
}

fn shadow() -> Option<Shadow> {
    Some(Shadow {
        dx: 3.0,
        dy: 3.0,
        color: SHADOW,
    })
}

fn bevel(c: &mut Canvas, x: f32, y: f32, w: f32, h: f32, fill: Rgba) {
    c.bevel(x, y, w, h, fill, BEVEL_LIGHT, BEVEL_DARK, EDGE);
}

#[allow(clippy::too_many_arguments)]
fn centred(
    c: &mut Canvas,
    font: &Font,
    text: &str,
    px: f32,
    x: f32,
    w: f32,
    baseline: f32,
    color: Rgba,
) {
    let text = font.fit(text, px, 0.0, w - 16.0);
    let tw = font.width(&text, px, 0.0);
    c.text(
        font,
        &text,
        px,
        0.0,
        x + (w - tw) / 2.0,
        baseline,
        color,
        shadow(),
    );
}

/// What of the guide never changes: the fields behind the info panel and the
/// grid, and the header's and the date row's empty cells.
fn paint_background(c: &mut Canvas) {
    let (sw, sh) = SCREEN;

    // Behind the info panel in the top-left quarter.
    c.fill_gradient(0.0, 0.0, sw / 2.0, sh / 2.0, FIELD_TOP, FIELD_BOTTOM);
    // The bottom half behind the grid.
    c.fill_gradient(0.0, sh / 2.0, sw, sh / 2.0, FIELD_BOTTOM, BEVEL_DARK);

    // The header: the clock's place, then the three slots.
    for i in 0..3 {
        let (x, w) = slot(i);
        bevel(c, x, HEADER_Y, w, HEADER_H, CELL);
    }
    let slots_x = GRID_X + SLOTS_X;
    bevel(c, GRID_X, DATE_Y, CHANNEL_W, DATE_H, CELL);
    bevel(c, slots_x, DATE_Y, SLOTS_W, DATE_H, CELL);
}

/// The left edge and width of the header's slot `i`.
fn slot(i: usize) -> (f32, f32) {
    let width = (SLOTS_W - 2.0 * GAP) / 3.0;
    (GRID_X + SLOTS_X + i as f32 * (width + GAP), width)
}

/// The slot times and the date, in their cells.
fn paint_header(c: &mut Canvas, view: &GuideView) {
    let font = Font::archivo();
    for (i, time) in view.slots.iter().enumerate() {
        let (x, w) = slot(i);
        centred(c, &font, time, 34.0, x, w, HEADER_Y + 39.0, YELLOW);
    }
    centred(
        c,
        &font,
        &view.date,
        28.0,
        GRID_X + SLOTS_X,
        SLOTS_W,
        DATE_Y + 31.0,
        YELLOW,
    );
}

/// The info panel's lines.
fn paint_info(c: &mut Canvas, info: &[String; 4]) {
    let font = Font::archivo();
    for (i, line) in info.iter().enumerate() {
        let color = if i == 1 { YELLOW } else { WHITE };
        centred(
            c,
            &font,
            line,
            52.0,
            GRID_X,
            SCREEN.0 / 2.0 - GRID_X,
            170.0 + 80.0 * i as f32,
            color,
        );
    }
}

/// The video's quarter is cleared last, so nothing drawn spills into it.
fn clear_video(c: &mut Canvas) {
    let (qw, qh) = ((SCREEN.0 / 2.0) as u32, (SCREEN.1 / 2.0) as u32);
    c.clear_rect(qw, 0, qw, qh);
}

/// The part of the guide that is the same every time, as a full-screen
/// canvas for [`finish`](super::finish), with the top-right quarter clear for
/// the video.
pub fn draw_body() -> Canvas {
    let mut c = Canvas::new(SCREEN.0 as u32, SCREEN.1 as u32);
    paint_background(&mut c);
    clear_video(&mut c);
    c
}

/// The body with the header and the info panel drawn into it, before the CRT
/// pass: what the layers must look like together.
#[cfg(test)]
pub(super) fn draw_whole(view: &GuideView) -> Canvas {
    let mut c = Canvas::new(SCREEN.0 as u32, SCREEN.1 as u32);
    paint_background(&mut c);
    paint_header(&mut c, view);
    paint_info(&mut c, &view.info);
    clear_video(&mut c);
    c
}

/// The slot times and the date as a patch with the CRT pass at `crt`, to go
/// over the body and under the clock and the rows.
pub fn draw_header(view: &GuideView, crt: Crt) -> Overlay {
    patch::render(HEADER_AREA, SCREEN_AREA, (0, 0), crt, |c| {
        paint_background(c);
        paint_header(c, view);
    })
}

/// The info panel's lines as an opaque patch with the CRT pass at `crt`, to
/// go over the body.
pub fn draw_info(info: &[String; 4], crt: Crt) -> Overlay {
    patch::render(INFO_AREA, SCREEN_AREA, (0, 0), crt, |c| {
        paint_background(c);
        paint_info(c, info);
    })
}

/// The part of `body`, after the CRT pass, that the rows show over.
/// [`under_rows`] adds the header to it.
pub fn backdrop(body: &Overlay) -> Overlay {
    patch::crop(body, ROWS_AREA)
}

/// Puts the part of `header` that the rows show over into `backdrop`, which
/// is then what is on screen under them.
pub fn under_rows(backdrop: &mut Overlay, header: &Overlay) {
    let shared = patch::crop(header, ROWS_AREA);
    let stride = backdrop.width as usize * 4;
    let (dx, dy) = (shared.x - backdrop.x, shared.y - backdrop.y);
    for (y, line) in shared
        .bgra
        .chunks_exact((shared.width as usize * 4).max(4))
        .enumerate()
    {
        let start = (dy as usize + y) * stride + dx as usize * 4;
        backdrop.bgra[start..start + line.len()].copy_from_slice(line);
    }
}

/// Where a cell is across the rows' bitmap: its left edge and width, or
/// `None` when it is too narrow to draw.
fn cell_span(cell: &GuideCell) -> Option<(f32, f32)> {
    let x = SLOTS_X + cell.left.clamp(0.0, 1.0) * SLOTS_W;
    let w = (cell.right.clamp(0.0, 1.0) - cell.left.clamp(0.0, 1.0)) * SLOTS_W - GAP;
    (w >= 4.0).then_some((x, w))
}

/// The rows, from the top left of their bitmap. `focus` names a channel's
/// number and one of its cells, which is drawn in the focus colour and
/// outlined, in each copy of the channel's row. What the canvas does not show
/// is skipped.
fn paint_rows(c: &mut Canvas, rows: &[GuideRow], focus: Option<(u32, usize)>) {
    let font = Font::archivo();
    for (r, row) in rows.iter().enumerate() {
        let y = r as f32 * PITCH as f32;
        if !c.shows(0.0, y, GRID_W, y + PITCH as f32) {
            continue;
        }
        if c.shows(0.0, y, CHANNEL_W, y + ROW_H) {
            bevel(c, 0.0, y, CHANNEL_W, ROW_H, CELL);
            centred(
                c,
                &font,
                &format!("{:02}", row.number),
                32.0,
                0.0,
                CHANNEL_W,
                y + 38.0,
                YELLOW,
            );
            centred(c, &font, &row.name, 26.0, 0.0, CHANNEL_W, y + 72.0, YELLOW);
        }
        for (i, cell) in row.cells.iter().enumerate() {
            let Some((x, w)) = cell_span(cell) else {
                continue;
            };
            if !c.shows(x, y, x + w, y + ROW_H) {
                continue;
            }
            let focused = focus == Some((row.number, i));
            let fill = match (focused, cell.movie) {
                (true, _) => FOCUS,
                (false, true) => MOVIE,
                (false, false) => SERIES,
            };
            bevel(c, x, y, w, ROW_H, fill);
            let left = if cell.continues_before { 30.0 } else { 14.0 };
            let right = if cell.continues_after { 34.0 } else { 14.0 };
            if cell.continues_before {
                arrow(c, x + 8.0, y + ROW_H / 2.0, -1.0);
            }
            if cell.continues_after {
                arrow(c, x + w - 8.0, y + ROW_H / 2.0, 1.0);
            }
            let room = w - left - right;
            let title = font.fit(&cell.title, 34.0, 0.0, room.max(0.0));
            // A sliver of a cell gets no title rather than a lone ellipsis.
            if title.chars().count() > 3 {
                c.text(
                    &font,
                    &title,
                    34.0,
                    0.0,
                    x + left,
                    y + 55.0,
                    WHITE,
                    shadow(),
                );
            }
            if focused {
                c.outline(x, y, w, ROW_H, YELLOW, 6.0);
            }
        }
    }
}

/// The height of the rows' bitmap for `rows`.
fn rows_height(rows: &[GuideRow]) -> u32 {
    (rows.len() as u32).max(1) * PITCH
}

/// The channel rows, one under another, none of them in focus, as one canvas
/// with its top left at the first row's place on the screen: what a
/// [`RowsBitmap`] must look like after the CRT pass.
#[cfg(test)]
pub(super) fn draw_rows(rows: &[GuideRow]) -> Canvas {
    let mut c = Canvas::new(GRID_W as u32, rows_height(rows));
    paint_rows(&mut c, rows, None);
    c.at(GRID_X as i32, ROWS_Y as i32)
}

/// The bitmap of every channel row, none of them in focus, with the CRT pass,
/// drawn a few rows at a time. The guide shows [`VISIBLE`] rows of it. Rows
/// are [`PITCH`] pixels apart, a multiple of 4, so showing it from further
/// down by whole scroll steps keeps the CRT pass's scanlines on the screen's
/// rows. Every call takes the same rows and level.
#[derive(Debug)]
pub struct RowsBitmap {
    /// The whole bitmap, clear where not drawn, placed as when it shows from
    /// its top.
    whole: Overlay,
    /// Which rows are in it.
    drawn: Vec<bool>,
}

impl RowsBitmap {
    /// A bitmap for `rows`, with none of them drawn.
    pub fn new(rows: &[GuideRow]) -> Self {
        let (width, height) = (GRID_W as u32, rows_height(rows));
        Self {
            whole: Overlay {
                x: GRID_X as i32,
                y: ROWS_Y as i32,
                width,
                height,
                bgra: vec![0; width as usize * height as usize * 4],
            },
            drawn: vec![false; rows.len()],
        }
    }

    /// What is on screen when the rows show from `first_row` of the bitmap,
    /// as an overlay of its own at its place. The rows in it that are not
    /// drawn yet are drawn first: [`ROWS`] of them at most, or one more when
    /// `first_row` is partway down a row.
    pub fn window(&mut self, rows: &[GuideRow], first_row: u32, crt: Crt) -> Overlay {
        let height = VISIBLE.min(self.whole.height.saturating_sub(first_row));
        let last = (first_row + height).div_ceil(PITCH) as usize;
        let mut at = (first_row / PITCH) as usize;
        while let Some(run) = self.missing(at..last, usize::MAX) {
            at = run.end;
            self.draw(rows, run, crt);
        }
        let top = self.whole.y + first_row as i32;
        let mut part = patch::crop(
            &self.whole,
            Area::new(
                self.whole.x,
                top,
                self.whole.x + self.whole.width as i32,
                top + height as i32,
            ),
        );
        part.y = ROWS_Y as i32;
        part
    }

    /// Draws up to [`ROWS`] rows that follow one another and are not drawn
    /// yet: the first from the row at `first_row` of the bitmap down, then
    /// from the top.
    pub fn fill(&mut self, rows: &[GuideRow], first_row: u32, crt: Crt) {
        let from = ((first_row / PITCH) as usize).min(self.drawn.len());
        let run = self
            .missing(from..self.drawn.len(), ROWS)
            .or_else(|| self.missing(0..from, ROWS));
        if let Some(run) = run {
            self.draw(rows, run, crt);
        }
    }

    /// The whole bitmap, once every row is drawn.
    pub fn whole(&self) -> Option<&Overlay> {
        self.drawn.iter().all(|&drawn| drawn).then_some(&self.whole)
    }

    /// Whether row `row` is in the bitmap.
    #[cfg(test)]
    pub(super) fn is_drawn(&self, row: usize) -> bool {
        self.drawn[row]
    }

    /// The first run of at most `most` rows in `among` that are not drawn.
    fn missing(&self, among: Range<usize>, most: usize) -> Option<Range<usize>> {
        let end = among.end.min(self.drawn.len());
        let start = (among.start..end).find(|&row| !self.drawn[row])?;
        let len = self.drawn[start..end]
            .iter()
            .take(most)
            .take_while(|&&drawn| !drawn)
            .count();
        Some(start..start + len)
    }

    /// Draws the rows `run`, which start on the glow's grid, as a patch and
    /// puts it into the bitmap.
    fn draw(&mut self, rows: &[GuideRow], run: Range<usize>, crt: Crt) {
        let width = self.whole.width as i32;
        let part = patch::render(
            Area::new(
                0,
                run.start as i32 * PITCH as i32,
                width,
                run.end as i32 * PITCH as i32,
            ),
            Area::new(0, 0, width, self.whole.height as i32),
            (self.whole.x, self.whole.y),
            crt,
            |c| paint_rows(c, rows, None),
        );
        let start = (part.y - self.whole.y) as usize * width as usize * 4;
        self.whole.bgra[start..start + part.bgra.len()].copy_from_slice(&part.bgra);
        self.drawn[run].fill(true);
    }
}

/// The row of `view` that shows the focus while the rows show from
/// `first_row` of their bitmap: the focused row or, with fewer than
/// [`ROWS`] channels before it, its copy in the bitmap's repeat of the first
/// rows. `None` when neither the cell nor its glow is on screen.
pub fn focus_row(view: &GuideView, first_row: u32) -> Option<usize> {
    let (focused, _) = view.focus?;
    let number = view.rows.get(focused)?.number;
    let shown = i64::from(first_row)..i64::from(first_row) + i64::from(VISIBLE);
    let overlap = |top: i64, bottom: i64| (bottom.min(shown.end) - top.max(shown.start)).max(0);
    view.rows
        .iter()
        .enumerate()
        .filter(|(_, row)| row.number == number)
        .map(|(at, _)| {
            let top = at as i64 * i64::from(PITCH);
            let bottom = top + ROW_H as i64;
            let reach = i64::from(REACH);
            (
                overlap(top, bottom),
                overlap(top - reach, bottom + reach),
                at,
            )
        })
        .filter(|&(_, glow, _)| glow > 0)
        .max()
        .map(|(_, _, at)| at)
}

/// The focused cell of `view` in the focus colour, with what is around it as
/// far as it glows: a patch of the rows' bitmap at `row`, the focused row or
/// its copy ([`focus_row`]), with the CRT pass at `crt`, placed as when the
/// bitmap shows from its top. [`place_focus`] puts it on screen. `None` when
/// no cell has the focus or it is too narrow to draw.
pub fn draw_focus(view: &GuideView, row: usize, crt: Crt) -> Option<Overlay> {
    let (_, i) = view.focus?;
    let focused = view.rows.get(row)?;
    let (x, w) = cell_span(focused.cells.get(i)?)?;
    let top = row as i32 * PITCH as i32;
    let cell = Area::new(
        x.floor() as i32,
        top,
        (x + w).ceil() as i32,
        top + ROW_H as i32,
    );
    let bounds = Area::new(0, 0, GRID_W as i32, rows_height(&view.rows) as i32);
    Some(patch::render(
        cell.grown(REACH),
        bounds,
        (GRID_X as i32, ROWS_Y as i32),
        crt,
        |c| paint_rows(c, &view.rows, Some((focused.number, i))),
    ))
}

/// The rows with the focused cell drawn into them, before the CRT pass: what
/// the rows and the focus layer must look like together.
#[cfg(test)]
pub(super) fn draw_whole_rows(view: &GuideView) -> Canvas {
    let focus = view.focus.map(|(r, i)| (view.rows[r].number, i));
    let mut c = Canvas::new(GRID_W as u32, rows_height(&view.rows));
    paint_rows(&mut c, &view.rows, focus);
    c.at(GRID_X as i32, ROWS_Y as i32)
}

/// What the focus layer shows while the rows show from `first_row` of their
/// bitmap: the part of `focus` ([`draw_focus`]) that is among the rows on
/// screen, flattened onto `backdrop` so that it is opaque and covers the
/// same cell without focus. `None` when none of it is on screen.
pub fn place_focus(focus: &Overlay, backdrop: &Overlay, first_row: u32) -> Option<Overlay> {
    // Where the patch and the screen are, in the rows' bitmap.
    let top = i64::from(focus.y) - ROWS_Y as i64;
    let first_row = i64::from(first_row);
    let from = top.max(first_row);
    let to = (top + i64::from(focus.height)).min(first_row + i64::from(VISIBLE));
    if from >= to {
        return None;
    }
    let mut part = patch::crop(
        focus,
        Area::new(
            focus.x,
            focus.y + (from - top) as i32,
            focus.x + focus.width as i32,
            focus.y + (to - top) as i32,
        ),
    );
    part.y = ROWS_Y as i32 + (from - first_row) as i32;
    patch::flatten(&mut part, backdrop);
    Some(part)
}

/// A continuation arrow at `x`, `y`, pointing left (`dir` -1) or right (1).
fn arrow(c: &mut Canvas, x: f32, y: f32, dir: f32) {
    let mut pb = PathBuilder::new();
    pb.move_to(x, y - 20.0);
    pb.line_to(x + 14.0 * dir, y);
    pb.line_to(x, y + 20.0);
    pb.line_to(x + 4.0 * dir, y);
    pb.close();
    if let Some(path) = pb.finish() {
        c.fill_path(&path, WHITE, tiny_skia::Transform::identity());
    }
}

/// The clock cell at the head of the grid, showing `clock`, as its own
/// small canvas at its place.
pub fn draw_clock(clock: &str) -> Canvas {
    let vcr = Font::vcr();
    let m = MARGIN as f32;
    let mut c = Canvas::new(
        CHANNEL_W as u32 + 2 * MARGIN + 3,
        HEADER_H as u32 + 2 * MARGIN + 3,
    );
    bevel(&mut c, m, m, CHANNEL_W, HEADER_H, CELL);
    let px = 32.0;
    let w = vcr.width(clock, px, 0.0);
    let baseline = m + (HEADER_H + vcr.cap_height(px)) / 2.0;
    c.text(
        &vcr,
        clock,
        px,
        0.0,
        m + (CHANNEL_W - w) / 2.0,
        baseline,
        WHITE,
        shadow(),
    );
    c.at(
        GRID_X as i32 - MARGIN as i32,
        HEADER_Y as i32 - MARGIN as i32,
    )
}
