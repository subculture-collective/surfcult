//! A bitmap to draw the interface into.

use tiny_skia::{
    Color, FillRule, FilterQuality, GradientStop, LinearGradient, Paint, Path, Pixmap, PixmapPaint,
    Point, Rect, Shader, SpreadMode, Transform,
};

use super::Font;
use crate::player::Overlay;

/// A colour with straight (not premultiplied) alpha.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba {
    /// An opaque colour from `0xRRGGBB`.
    pub const fn hex(rgb: u32) -> Self {
        Self {
            r: (rgb >> 16) as u8,
            g: (rgb >> 8) as u8,
            b: rgb as u8,
            a: 255,
        }
    }

    /// The same colour with alpha `a`.
    pub const fn with_alpha(self, a: u8) -> Self {
        Self { a, ..self }
    }

    fn color(self) -> Color {
        Color::from_rgba8(self.r, self.g, self.b, self.a)
    }

    fn paint(self) -> Paint<'static> {
        let mut paint = Paint::default();
        paint.set_color(self.color());
        paint.anti_alias = true;
        paint
    }
}

/// A paint with a vertical gradient from `top` at `y` to `bottom` at
/// `y + h`.
fn vertical(y: f32, h: f32, top: Rgba, bottom: Rgba) -> Paint<'static> {
    let shader = LinearGradient::new(
        Point::from_xy(0.0, y),
        Point::from_xy(0.0, y + h),
        vec![
            GradientStop::new(0.0, top.color()),
            GradientStop::new(1.0, bottom.color()),
        ],
        SpreadMode::Pad,
        Transform::identity(),
    );
    Paint {
        shader: shader.unwrap_or(Shader::SolidColor(top.color())),
        anti_alias: true,
        ..Paint::default()
    }
}

/// A hard text shadow: the text again, `dx`, `dy` pixels away, in `color`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Shadow {
    pub dx: f32,
    pub dy: f32,
    pub color: Rgba,
}

/// A transparent bitmap `width` by `height` pixels that the interface is
/// drawn into. Coordinates are pixels from the top left, or, on a
/// [`Canvas::window`], from the top left of the drawing it is a window on.
/// Anything drawn outside the bitmap is clipped.
pub struct Canvas {
    pixmap: Pixmap,
    /// Where its top left goes on the screen.
    origin: (i32, i32),
    /// The drawing's coordinates of the bitmap's top left pixel, other than
    /// 0, 0 on a [`Canvas::window`].
    offset: (i32, i32),
}

impl Canvas {
    /// A transparent canvas. A zero side is made 1 pixel.
    pub fn new(width: u32, height: u32) -> Self {
        let pixmap = Pixmap::new(width.max(1), height.max(1)).expect("a canvas of at least 1x1");
        Self {
            pixmap,
            origin: (0, 0),
            offset: (0, 0),
        }
    }

    /// The canvas with its top left at `x`, `y` on the screen, where
    /// [`finish`](super::finish) puts its overlay. A new canvas is at 0, 0.
    pub fn at(mut self, x: i32, y: i32) -> Self {
        self.origin = (x, y);
        self
    }

    /// Where its top left goes on the screen.
    pub fn origin(&self) -> (i32, i32) {
        self.origin
    }

    /// The canvas's own pixels, premultiplied red, green, blue and alpha,
    /// without a copy.
    pub(super) fn into_rgba(self) -> Vec<u8> {
        self.pixmap.take()
    }

    /// Makes the pixels of a rectangle transparent again. What lies outside
    /// the canvas is ignored.
    pub(super) fn clear_rect(&mut self, x: u32, y: u32, w: u32, h: u32) {
        let (width, height) = (self.width(), self.height());
        let (left, right) = (x.min(width), x.saturating_add(w).min(width));
        let (left, right) = (left as usize * 4, right as usize * 4);
        let rows = self.pixmap.data_mut().chunks_exact_mut(width as usize * 4);
        for row in rows
            .take(y.saturating_add(h).min(height) as usize)
            .skip(y as usize)
        {
            row[left..right].fill(0);
        }
    }

    /// A transparent canvas showing the `width` by `height` pixels at `x`,
    /// `y` of a larger drawing, in the drawing's coordinates, so the code
    /// that draws the whole can draw a part of it ([`patch`](super::patch)).
    pub fn window(x: i32, y: i32, width: u32, height: u32) -> Self {
        Self {
            offset: (x, y),
            ..Self::new(width, height)
        }
    }

    /// The bitmap's coordinates of the drawing's `x`, `y`. Rectangles are
    /// moved this way rather than by a transform, which would anti-alias
    /// their edges differently.
    fn local(&self, x: f32, y: f32) -> (f32, f32) {
        (x - self.offset.0 as f32, y - self.offset.1 as f32)
    }

    /// What takes a path's drawing coordinates to bitmap pixels.
    fn shift(&self) -> Transform {
        Transform::from_translate(-self.offset.0 as f32, -self.offset.1 as f32)
    }

    pub fn width(&self) -> u32 {
        self.pixmap.width()
    }

    pub fn height(&self) -> u32 {
        self.pixmap.height()
    }

    /// Whether any of the rectangle from `left`, `top` to `right`, `bottom`
    /// is on the bitmap, so drawing it can be left out when not.
    pub fn shows(&self, left: f32, top: f32, right: f32, bottom: f32) -> bool {
        let (x, y) = (self.offset.0 as f32, self.offset.1 as f32);
        right > x && bottom > y && left < x + self.width() as f32 && top < y + self.height() as f32
    }

    /// Fills a rectangle. An empty or negative one draws nothing.
    pub fn fill_rect(&mut self, x: f32, y: f32, w: f32, h: f32, color: Rgba) {
        let (x, y) = self.local(x, y);
        if let Some(rect) = Rect::from_xywh(x, y, w, h) {
            self.pixmap
                .fill_rect(rect, &color.paint(), Transform::identity(), None);
        }
    }

    /// Fills a rectangle with a vertical gradient from `top` to `bottom`.
    pub fn fill_gradient(&mut self, x: f32, y: f32, w: f32, h: f32, top: Rgba, bottom: Rgba) {
        let (x, y) = self.local(x, y);
        let Some(rect) = Rect::from_xywh(x, y, w, h) else {
            return;
        };
        self.pixmap.fill_rect(
            rect,
            &vertical(y, h, top, bottom),
            Transform::identity(),
            None,
        );
    }

    /// Fills `path` with a vertical gradient from `top` at height `y` to
    /// `bottom` at `y + h`.
    pub fn fill_path_gradient(&mut self, path: &Path, y: f32, h: f32, top: Rgba, bottom: Rgba) {
        self.pixmap.fill_path(
            path,
            &vertical(y, h, top, bottom),
            FillRule::Winding,
            self.shift(),
            None,
        );
    }

    /// A bevelled cell: `fill`, with an `edge`-pixel light edge along the top
    /// and left and a dark one along the bottom and right.
    #[allow(clippy::too_many_arguments)]
    pub fn bevel(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        fill: Rgba,
        light: Rgba,
        dark: Rgba,
        edge: f32,
    ) {
        self.fill_rect(x, y, w, h, fill);
        self.fill_rect(x, y, w, edge, light);
        self.fill_rect(x, y, edge, h, light);
        self.fill_rect(x, y + h - edge, w, edge, dark);
        self.fill_rect(x + w - edge, y, edge, h, dark);
    }

    /// A `width`-pixel outline inside the rectangle, as the focus box.
    pub fn outline(&mut self, x: f32, y: f32, w: f32, h: f32, color: Rgba, width: f32) {
        self.fill_rect(x, y, w, width, color);
        self.fill_rect(x, y + h - width, w, width, color);
        self.fill_rect(x, y, width, h, color);
        self.fill_rect(x + w - width, y, width, h, color);
    }

    /// Fills `path`, moved and scaled by `transform`.
    pub fn fill_path(&mut self, path: &Path, color: Rgba, transform: Transform) {
        let transform = transform.post_concat(self.shift());
        self.pixmap
            .fill_path(path, &color.paint(), FillRule::Winding, transform, None);
    }

    /// Draws one line of `text` in `font` at `px`, with its baseline starting
    /// at `x`, `baseline`, and an optional hard shadow under it. Returns the
    /// text's width.
    #[allow(clippy::too_many_arguments)]
    pub fn text(
        &mut self,
        font: &Font,
        text: &str,
        px: f32,
        tracking: f32,
        x: f32,
        baseline: f32,
        color: Rgba,
        shadow: Option<Shadow>,
    ) -> f32 {
        if let Some(path) = font.outline(text, px, tracking, x, baseline) {
            if let Some(s) = shadow {
                self.fill_path(&path, s.color, Transform::from_translate(s.dx, s.dy));
            }
            self.fill_path(&path, color, Transform::identity());
        }
        font.width(text, px, tracking)
    }

    /// Draws `image` scaled to fill the rectangle `x`, `y`, `w`, `h`.
    pub fn image(&mut self, image: &Image, x: f32, y: f32, w: f32, h: f32) {
        let pixmap = &image.0;
        let sx = w / pixmap.width() as f32;
        let sy = h / pixmap.height() as f32;
        let paint = PixmapPaint {
            quality: FilterQuality::Bilinear,
            ..PixmapPaint::default()
        };
        self.pixmap.draw_pixmap(
            0,
            0,
            pixmap.as_ref(),
            &paint,
            Transform::from_row(sx, 0.0, 0.0, sy, x, y).post_concat(self.shift()),
            None,
        );
    }

    /// The pixel at the bitmap's `x`, `y` as premultiplied red, green, blue
    /// and alpha.
    pub fn pixel(&self, x: u32, y: u32) -> Option<[u8; 4]> {
        self.pixmap
            .pixel(x, y)
            .map(|p| [p.red(), p.green(), p.blue(), p.alpha()])
    }

    /// A copy of the canvas as an overlay with its top left at `x`, `y` on
    /// the screen: the same premultiplied pixels, reordered to blue, green,
    /// red, alpha, with no CRT pass. To show a canvas on the TV, use
    /// [`finish`](super::finish), which runs the pass and copies nothing.
    pub fn to_overlay(&self, x: i32, y: i32) -> Overlay {
        let mut bgra = self.pixmap.data().to_vec();
        for px in bgra.as_chunks_mut::<4>().0 {
            px.swap(0, 2);
        }
        Overlay {
            x,
            y,
            width: self.width(),
            height: self.height(),
            bgra,
        }
    }

    /// Encodes the canvas as a PNG, to look at a drawing in tests.
    #[cfg(test)]
    pub fn png(&self) -> Vec<u8> {
        self.pixmap.encode_png().expect("a PNG of the canvas")
    }
}

/// A decoded picture, such as an album cover, to draw with [`Canvas::image`].
#[derive(Clone)]
pub struct Image(Pixmap);

impl Image {
    /// Decodes a PNG file, or `None` when the bytes are not one.
    pub fn decode_png(bytes: &[u8]) -> Option<Self> {
        Pixmap::decode_png(bytes).ok().map(Self)
    }

    pub fn width(&self) -> u32 {
        self.0.width()
    }

    pub fn height(&self) -> u32 {
        self.0.height()
    }
}

impl std::fmt::Debug for Image {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Image({}x{})", self.width(), self.height())
    }
}
