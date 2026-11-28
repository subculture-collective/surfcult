//! Drawing the TV's interface: the Cable Grid design in
//! `docs/design/cable-grid.md`.
//!
//! [`Canvas`] is a bitmap the interface is drawn into: flat and gradient
//! rectangles, bevelled cells, filled paths and text in the two fonts the
//! design uses ([`Font::archivo`] and [`Font::vcr`]), with the hard text
//! shadow. [`finish`] hands the result to the player as an
//! [`Overlay`](crate::player::Overlay).
//!
//! [`crt`] is the CRT pass, which [`finish`] runs on the way at the viewer's
//! chosen [`Crt`] level. It only ever touches the interface, never the video.
//!
//! [`patch`] draws one part of a screen with the CRT pass as it falls on the
//! whole, so a small change does not redraw it all.
//!
//! [`banner`] draws the channel banner and [`guide`] the program guide.
//! [`now_playing`] draws a music channel's picture: the cover card, or the
//! line over the visualizer. [`mark`] is the surfcult mark as a path, and [`watermark`] draws the
//! SCTV station bug from it. [`fade`] scales a finished overlay to an
//! opacity.
//!
//! The colours are the design's tokens, in [`palette`].

pub mod banner;
mod canvas;
pub mod crt;
mod font;
pub mod guide;
pub mod mark;
pub mod menu;
pub mod now_playing;
pub mod palette;
pub mod patch;
pub mod watermark;

pub use canvas::{Canvas, Image, Rgba, Shadow};
pub use crt::Crt;
pub use font::Font;

use crate::player::Overlay;

/// The canvas as an overlay at its place on the screen
/// ([`Canvas::at`]), with the CRT pass run at `crt`. The pixels are the same
/// as [`Canvas::to_overlay`] followed by [`crt::apply`], made without a copy
/// of the canvas.
pub fn finish(canvas: Canvas, crt: Crt) -> Overlay {
    let (x, y) = canvas.origin();
    let (width, height) = (canvas.width(), canvas.height());
    let mut bgra = canvas.into_rgba();
    crt::apply_to_rgba(&mut bgra, width as usize, y, crt);
    Overlay {
        x,
        y,
        width,
        height,
        bgra,
    }
}

/// Scales every pixel of `overlay` by `opacity`, from 0 (transparent) to 1
/// (as drawn). The pixels are premultiplied, so colour and alpha scale
/// together.
pub fn fade(overlay: &mut Overlay, opacity: f32) {
    let factor = (opacity.clamp(0.0, 1.0) * 256.0).round() as u32;
    for byte in &mut overlay.bgra {
        *byte = ((u32::from(*byte) * factor + 128) >> 8).min(255) as u8;
    }
}

#[cfg(test)]
mod tests;
