//! A rectangle of a larger drawing, with the CRT pass as it falls on the
//! whole of it.
//!
//! The pass costs the Pi most of the time a redraw takes, in proportion to
//! the pixels it covers. When only part of a screen changes, [`render`] draws
//! and passes that part alone, and the player shows it in a layer of its own
//! over the rest. The pass carries colour at most [`REACH`] pixels, so a
//! patch rendered with that much around it, and then cut out, has the pixels
//! the pass on the whole drawing would have given it: the same glow at its
//! edges and the same scanlines.

use super::{Canvas, Crt, finish};
use crate::player::Overlay;

/// The furthest, in pixels, the CRT pass takes colour from one pixel to
/// another: the blur, the misconvergence and the glow together.
pub const REACH: i32 = 24;

/// The side of the squares the pass's glow averages. A window must start a
/// whole number of them into the drawing for its glow to match.
const GLOW_GRID: i32 = 4;

/// A rectangle of whole pixels, from `left`, `top` up to but not including
/// `right`, `bottom`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Area {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Area {
    pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    /// The area with `by` more pixels on every side.
    pub fn grown(self, by: i32) -> Self {
        Self::new(
            self.left - by,
            self.top - by,
            self.right + by,
            self.bottom + by,
        )
    }

    /// The pixels both areas have; empty when they have none.
    pub fn within(self, other: Self) -> Self {
        let left = self.left.max(other.left);
        let top = self.top.max(other.top);
        Self::new(
            left,
            top,
            self.right.min(other.right).max(left),
            self.bottom.min(other.bottom).max(top),
        )
    }

    pub fn width(self) -> u32 {
        (self.right - self.left).max(0) as u32
    }

    pub fn height(self) -> u32 {
        (self.bottom - self.top).max(0) as u32
    }
}

/// The pixels of `area` of a drawing that covers `bounds`, after the CRT
/// pass at `crt`. `draw` draws the drawing, in its own coordinates, into a
/// window on it. `screen` is where the drawing's own 0, 0 is on the screen,
/// which places the overlay and its scanlines. The part of `area` outside
/// `bounds` is left out.
pub fn render(
    area: Area,
    bounds: Area,
    screen: (i32, i32),
    crt: Crt,
    draw: impl FnOnce(&mut Canvas),
) -> Overlay {
    let area = area.within(bounds);
    let mut window = area.grown(REACH).within(bounds);
    // Back to the glow's grid, counted from where the drawing starts.
    window.left -= (window.left - bounds.left).rem_euclid(GLOW_GRID);
    window.top -= (window.top - bounds.top).rem_euclid(GLOW_GRID);
    let mut canvas = Canvas::window(window.left, window.top, window.width(), window.height())
        .at(screen.0 + window.left, screen.1 + window.top);
    draw(&mut canvas);
    crop(
        &finish(canvas, crt),
        Area::new(
            screen.0 + area.left,
            screen.1 + area.top,
            screen.0 + area.right,
            screen.1 + area.bottom,
        ),
    )
}

/// The part of `overlay` in `area` of the screen, as an overlay of its own.
pub fn crop(overlay: &Overlay, area: Area) -> Overlay {
    let own = Area::new(
        overlay.x,
        overlay.y,
        overlay.x + overlay.width as i32,
        overlay.y + overlay.height as i32,
    );
    let area = area.within(own);
    let (width, height) = (area.width() as usize, area.height() as usize);
    let stride = overlay.width as usize * 4;
    let mut bgra = Vec::with_capacity(width * height * 4);
    for y in 0..height {
        let start =
            ((area.top - own.top) as usize + y) * stride + (area.left - own.left) as usize * 4;
        bgra.extend_from_slice(&overlay.bgra[start..start + width * 4]);
    }
    Overlay {
        x: area.left,
        y: area.top,
        width: area.width(),
        height: area.height(),
        bgra,
    }
}

/// `over` as it looks on top of `under`, which must cover all of it. Where
/// `under` is opaque the result is opaque, and showing it in a layer above
/// both changes nothing beside what `over` changes.
pub fn flatten(over: &mut Overlay, under: &Overlay) {
    let (dx, dy) = (over.x - under.x, over.y - under.y);
    debug_assert!(
        dx >= 0
            && dy >= 0
            && dx as u32 + over.width <= under.width
            && dy as u32 + over.height <= under.height,
        "{over:?} is not inside {under:?}"
    );
    let stride = under.width as usize * 4;
    for (y, line) in over
        .bgra
        .chunks_exact_mut((over.width as usize * 4).max(4))
        .enumerate()
    {
        let start = (dy as usize + y) * stride + dx as usize * 4;
        let below = &under.bgra[start..start + line.len()];
        for (top, bottom) in line
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(below.as_chunks::<4>().0)
        {
            let rest = 255 - u32::from(top[3]);
            if rest == 0 {
                continue;
            }
            for (t, b) in top.iter_mut().zip(bottom) {
                *t = (u32::from(*t) + (u32::from(*b) * rest + 127) / 255).min(255) as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paint::palette::{FOCUS, WHITE, YELLOW};
    use crate::paint::{Font, Rgba};

    /// A gradient, a bevelled cell with fractional edges and some text.
    fn drawing(c: &mut Canvas) {
        c.fill_gradient(0.0, 0.0, 200.0, 160.0, FOCUS, Rgba::hex(0x0e0833));
        c.bevel(40.3, 30.0, 90.4, 50.0, FOCUS, WHITE, YELLOW, 3.0);
        c.outline(100.7, 90.0, 60.5, 40.0, YELLOW, 6.0);
        c.text(
            &Font::archivo(),
            "Patch",
            34.0,
            0.0,
            52.6,
            118.0,
            WHITE,
            None,
        );
    }

    #[test]
    fn a_patch_has_the_pixels_of_the_pass_over_the_whole_drawing() {
        let bounds = Area::new(0, 0, 200, 160);
        // The drawing starts partway down the screen, off the scanlines' grid.
        let screen = (7, 13);
        let mut canvas = Canvas::new(200, 160).at(screen.0, screen.1);
        drawing(&mut canvas);
        let whole = finish(canvas, Crt::Heavy);
        // In the middle, at odd places, and over each edge.
        for area in [
            Area::new(61, 47, 119, 101),
            Area::new(-10, -10, 55, 41),
            Area::new(130, 101, 260, 220),
        ] {
            let patch = render(area, bounds, screen, Crt::Heavy, drawing);
            let inside = area.within(bounds);
            assert_eq!(
                (patch.width, patch.height),
                (inside.width(), inside.height())
            );
            let expected = crop(
                &whole,
                Area::new(
                    patch.x,
                    patch.y,
                    patch.x + patch.width as i32,
                    patch.y + patch.height as i32,
                ),
            );
            let apart = patch
                .bgra
                .iter()
                .zip(&expected.bgra)
                .map(|(a, b)| a.abs_diff(*b))
                .max();
            assert!(apart <= Some(2), "{area:?} differs by up to {apart:?}");
        }
    }

    #[test]
    fn flattening_lays_a_part_over_what_is_under_it() {
        let under = Overlay {
            x: 0,
            y: 0,
            width: 2,
            height: 2,
            bgra: [100, 100, 100, 255].repeat(4),
        };
        // Clear on the left, half-covering on the right.
        let mut over = Overlay {
            x: 0,
            y: 1,
            width: 2,
            height: 1,
            bgra: vec![0, 0, 0, 0, 0, 0, 128, 128],
        };
        flatten(&mut over, &under);
        assert_eq!(over.bgra, [100, 100, 100, 255, 50, 50, 178, 255]);
    }
}
