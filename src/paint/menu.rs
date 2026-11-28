//! A TV settings menu in the Cable Grid design
//! (`docs/design/cable-grid.md#tv-screens`): a full-screen violet field,
//! the mark and an ochre heading band, a list panel of settings with the
//! focused row in the focus colour and yellow, a line describing the focused
//! setting, and the remote's keys along the bottom.
//!
//! It is drawn as two overlays: the background ([`draw_background`]), which
//! no setting changes, and the list with the line under it ([`draw_list`]),
//! a patch ([`patch`](super::patch)) over it.

use tiny_skia::{PathBuilder, Transform};

use super::palette::*;
use super::patch::{self, Area, REACH};
use super::{Canvas, Crt, Font, Shadow, mark};
use crate::player::Overlay;

/// What the menu shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuView {
    /// The heading, such as `PICTURE`.
    pub title: String,
    /// Each setting's name and value.
    pub rows: Vec<(String, String)>,
    /// The focused row.
    pub focus: usize,
    /// What the focused setting does, under the list.
    pub help: String,
    /// The keys, along the bottom.
    pub keys: String,
}

const LEFT: f32 = 96.0;
const RIGHT: f32 = 1824.0;
const HEAD_Y: f32 = 80.0;
const HEAD_H: f32 = 76.0;
const LIST_Y: f32 = 200.0;
const ROW_H: f32 = 76.0;
const PAD: f32 = 16.0;
const SCREEN: (u32, u32) = (1920, 1080);
/// From the list's bottom to the baseline of the line under it.
const HELP_DROP: f32 = 70.0;
/// How far that line and its shadow reach below the baseline.
const HELP_DESCENT: f32 = 16.0;

fn shadow() -> Option<Shadow> {
    Some(Shadow {
        dx: 3.0,
        dy: 3.0,
        color: SHADOW,
    })
}

/// The field, the heading and the keys: all but the list and its line.
fn paint_background(c: &mut Canvas, view: &MenuView) {
    let font = Font::archivo();
    let vcr = Font::vcr();
    c.fill_gradient(0.0, 0.0, 1920.0, 1080.0, FIELD_TOP, FIELD_BOTTOM);

    // The mark, then the heading band with a slanted right end.
    let scale = HEAD_H / mark::HEIGHT;
    let place = |dx: f32, dy: f32| {
        Transform::from_translate(-mark::LEFT, -mark::TOP)
            .post_scale(scale, scale)
            .post_translate(LEFT + dx, HEAD_Y + dy)
    };
    let shapes = mark::shapes();
    c.fill_path(&shapes, SHADOW, place(3.0, 3.0));
    c.fill_path(&shapes, YELLOW, place(0.0, 0.0));
    let band_x = LEFT + mark::WIDTH * scale + 24.0;
    let mut band = PathBuilder::new();
    band.move_to(band_x, HEAD_Y);
    band.line_to(RIGHT, HEAD_Y);
    band.line_to(RIGHT - 30.0, HEAD_Y + HEAD_H);
    band.line_to(band_x, HEAD_Y + HEAD_H);
    band.close();
    if let Some(band) = band.finish() {
        c.fill_path_gradient(&band, HEAD_Y, HEAD_H, OCHRE_TOP, OCHRE_BOTTOM);
    }
    c.text(
        &font,
        &view.title,
        48.0,
        1.0,
        band_x + 28.0,
        HEAD_Y + 55.0,
        OCHRE_INK,
        None,
    );

    // The keys along the bottom, under a rule.
    c.fill_rect(LEFT, 960.0, RIGHT - LEFT, 4.0, BEVEL_LIGHT);
    let w = vcr.width(&view.keys, 32.0, 0.0);
    c.text(
        &vcr,
        &view.keys,
        32.0,
        0.0,
        RIGHT - w,
        1012.0,
        WHITE,
        shadow(),
    );
}

/// The list panel's height.
fn list_height(view: &MenuView) -> f32 {
    view.rows.len() as f32 * ROW_H + 2.0 * PAD
}

/// The list and the line under it that describes the focused setting.
fn paint_list(c: &mut Canvas, view: &MenuView) {
    let font = Font::archivo();

    // The list.
    let list_h = list_height(view);
    c.bevel(
        LEFT,
        LIST_Y,
        RIGHT - LEFT,
        list_h,
        CELL,
        BEVEL_LIGHT,
        BEVEL_DARK,
        4.0,
    );
    for (i, (name, value)) in view.rows.iter().enumerate() {
        let y = LIST_Y + PAD + i as f32 * ROW_H;
        let focused = i == view.focus;
        if focused {
            c.bevel(
                LEFT + PAD,
                y,
                RIGHT - LEFT - 2.0 * PAD,
                ROW_H,
                FOCUS,
                BEVEL_LIGHT,
                BEVEL_DARK,
                3.0,
            );
        }
        let color = if focused { YELLOW } else { WHITE };
        c.text(
            &font,
            name,
            44.0,
            0.0,
            LEFT + 2.0 * PAD + 16.0,
            y + 54.0,
            color,
            shadow(),
        );
        let w = font.width(value, 44.0, 1.0);
        c.text(
            &font,
            value,
            44.0,
            1.0,
            RIGHT - 2.0 * PAD - 16.0 - w,
            y + 54.0,
            color,
            shadow(),
        );
    }

    // What the focused setting does.
    let help = font.fit(&view.help, 36.0, 0.0, RIGHT - LEFT);
    c.text(
        &font,
        &help,
        36.0,
        0.0,
        LEFT,
        LIST_Y + list_h + HELP_DROP,
        WHITE,
        shadow(),
    );
}

/// The background as a full-screen canvas, for [`finish`](super::finish).
pub fn draw_background(view: &MenuView) -> Canvas {
    let mut c = Canvas::new(SCREEN.0, SCREEN.1);
    paint_background(&mut c, view);
    c
}

/// The list and its line as an opaque patch with the CRT pass at `crt`, to go
/// over the background.
pub fn draw_list(view: &MenuView, crt: Crt) -> Overlay {
    let help_bottom = LIST_Y + list_height(view) + HELP_DROP + HELP_DESCENT;
    let area = Area::new(LEFT as i32, LIST_Y as i32, RIGHT as i32, help_bottom as i32).grown(REACH);
    let screen = Area::new(0, 0, SCREEN.0 as i32, SCREEN.1 as i32);
    patch::render(area, screen, (0, 0), crt, |c| {
        paint_background(c, view);
        paint_list(c, view);
    })
}

/// The whole menu as one canvas: what the two layers must look like
/// together.
#[cfg(test)]
pub(super) fn draw_whole(view: &MenuView) -> Canvas {
    let mut c = Canvas::new(SCREEN.0, SCREEN.1);
    paint_background(&mut c, view);
    paint_list(&mut c, view);
    c
}
