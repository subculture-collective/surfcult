//! The CRT pass: scanlines, glow and a slight colour fringe, baked into an
//! interface overlay before the player shows it.
//!
//! MPV draws overlays after its shaders, so the video's own filters never
//! reach the interface, and the interface's look never reaches the video.
//! The pass runs only when the interface is redrawn, never per video frame.
//! See `docs/design/cable-grid.md#the-crt-pass`.
//!
//! The steps, in order:
//!
//! 1. a slight horizontal blur;
//! 2. the red channel moves left and the blue right (misconvergence);
//! 3. glow: a quarter-size copy, box-blurred twice, scaled back up and
//!    screened over the picture, so bright parts bloom past their edges;
//! 4. scanlines: in every 4 screen rows, the third and fourth are darkened.
//!    Only the colour is darkened, never the alpha, so the video does not
//!    show through in stripes.
//!
//! The run loop waits for the pass, so it makes two sweeps over the bitmap:
//! steps 1 and 2, which also shrink the picture for the glow, then steps 3 and
//! 4. A large bitmap is cut into bands of rows that run on their own threads.
//! Neither changes a byte of the output, which the tests pin.
//!
//! Scanlines follow the screen's rows, not the overlay's, so an overlay that
//! starts at a row that is not a multiple of 4 still lines up with the rest.
//! A scrolling overlay must move in steps of 4 rows for the same reason.

use std::sync::OnceLock;
use std::thread;

use crate::player::Overlay;

/// How strong the pass is. The viewer chooses; Heavy is the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Crt {
    #[default]
    Heavy,
    Light,
    /// No pass: the interface is shown as drawn.
    Off,
}

impl Crt {
    /// `heavy`, `light` or `off`, in any case.
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "heavy" => Some(Self::Heavy),
            "light" => Some(Self::Light),
            "off" => Some(Self::Off),
            _ => None,
        }
    }

    fn params(self) -> Option<Params> {
        match self {
            Self::Heavy => Some(Params {
                soften: 51,
                shift: 2,
                glow: 0.55,
                row2: 205,
                row3: 102,
            }),
            Self::Light => Some(Params {
                soften: 31,
                shift: 1,
                glow: 0.30,
                row2: 218,
                row3: 140,
            }),
            Self::Off => None,
        }
    }
}

/// One level's strengths. Weights and row factors are out of 256.
struct Params {
    /// The weight of each neighbour in the horizontal blur.
    soften: u16,
    /// How many pixels red moves left and blue moves right.
    shift: usize,
    /// How much of the glow is screened over the picture, 0 to 1.
    glow: f32,
    /// The brightness of the third row in every four.
    row2: u16,
    /// The brightness of the fourth row in every four.
    row3: u16,
}

/// The side of the square of pixels averaged into one glow pixel.
const GLOW_SCALE: usize = 4;
/// The radius of each box blur on the quarter-size copy.
const GLOW_RADIUS: usize = 2;
/// How many pixels one box blur averages.
const GLOW_BOX: usize = 2 * GLOW_RADIUS + 1;
/// How many rows of the quarter-size copy past its own a band reads: two
/// blurs reach [`GLOW_RADIUS`] rows each, and scaling back up reaches one.
const GLOW_REACH: usize = 2 * GLOW_RADIUS + 1;

/// The most bands a bitmap is cut into, one thread each. The Pi has four
/// cores, and this leaves one to MPV.
const MAX_BANDS: usize = 3;
/// The fewest pixels worth a thread of their own. The watermark and the
/// guide's clock are smaller, so they run on the caller's thread alone.
const BAND_PIXELS: usize = 64 * 1024;

/// How much room each channel value leaves for the glow screened over it:
/// `1 - value / 255`. A table is faster than dividing for every channel, and
/// multiplying by `1 / 255` would round differently.
const ROOM: [f32; 256] = {
    let mut room = [0.0; 256];
    let mut value = 0;
    while value < 256 {
        room[value] = 1.0 - value as f32 / 255.0;
        value += 1;
    }
    room
};

/// Runs the pass on `overlay` at `level`. An overlay whose pixel buffer does
/// not match its size is left alone. To draw and run the pass in one go, use
/// [`finish`](super::finish).
pub fn apply(overlay: &mut Overlay, level: Crt) {
    let Some(p) = level.params() else {
        return;
    };
    let (w, h) = (overlay.width as usize, overlay.height as usize);
    if w == 0 || h == 0 || overlay.bgra.len() != w * h * 4 {
        return;
    }
    run::<false>(&mut overlay.bgra, w, overlay.y, &p, bands(w * h));
}

/// Turns a canvas's pixels, red, green, blue and alpha, into an overlay's,
/// blue, green, red and alpha, with the pass run at `level`. `px` holds whole
/// rows `w` pixels wide, and `top` is its top row on the screen.
pub(super) fn apply_to_rgba(px: &mut [u8], w: usize, top: i32, level: Crt) {
    match level.params() {
        Some(p) => run::<true>(px, w, top, &p, bands(px.len() / 4)),
        None => {
            for pixel in px.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
        }
    }
}

/// How many bands to cut a bitmap of `pixels` into.
fn bands(pixels: usize) -> usize {
    // Asking costs system calls and file reads on Linux, so ask once.
    static CORES: OnceLock<usize> = OnceLock::new();
    let cores = *CORES.get_or_init(|| thread::available_parallelism().map_or(1, usize::from));
    (pixels / BAND_PIXELS).clamp(1, cores.min(MAX_BANDS))
}

/// The pass over `px`, in up to `bands` bands. The pixels come out blue,
/// green, red, alpha; with `RGBA` they go in red, green, blue, alpha.
fn run<const RGBA: bool>(px: &mut [u8], w: usize, top: i32, p: &Params, bands: usize) {
    let h = px.len() / (w * 4);
    let (sw, sh) = (w.div_ceil(GLOW_SCALE), h.div_ceil(GLOW_SCALE));
    // A band is a whole number of rows of the quarter-size copy.
    let band = sh.div_ceil(bands.max(1));
    let (band_bytes, band_sums) = (band * GLOW_SCALE * w * 4, band * sw * 4);
    // The quarter-size copy, as the sum of each square's pixels.
    let mut sums = vec![0u16; sw * sh * 4];
    in_parallel(
        px.chunks_mut(band_bytes).zip(sums.chunks_mut(band_sums)),
        |(rows, sums)| fringe::<RGBA>(rows, sums, w, p),
    );
    // A band's glow reads the sums of the bands beside it, so every band has
    // to finish the first sweep before any starts the second.
    let columns = Columns::new(w, sw);
    in_parallel(px.chunks_mut(band_bytes).enumerate(), |(i, rows)| {
        let first_row = i * band * GLOW_SCALE;
        light(rows, first_row, &sums, &columns, top, p);
    });
}

/// Calls `work` on every band at once, the last on the calling thread, and
/// returns when all are done.
fn in_parallel<T: Send>(bands: impl Iterator<Item = T>, work: impl Fn(T) + Sync) {
    let work = &work;
    thread::scope(|scope| {
        let mut bands = bands.peekable();
        while let Some(band) = bands.next() {
            if bands.peek().is_some() {
                scope.spawn(move || work(band));
            } else {
                work(band);
            }
        }
    });
}

/// The first sweep over one band: the blur along each row, the colour fringe,
/// and the row added into `sums`, the band's part of the quarter-size copy.
fn fringe<const RGBA: bool>(rows: &mut [u8], sums: &mut [u16], w: usize, p: &Params) {
    let stride = w.div_ceil(GLOW_SCALE) * 4;
    let mut soft = vec![0u8; w * 4];
    for (y, line) in rows.chunks_exact_mut(w * 4).enumerate() {
        // A clear row stays clear and adds nothing to the glow.
        if is_clear(line) {
            continue;
        }
        soften(line, &mut soft, p.soften);
        misconverge::<RGBA>(&soft, line, p.shift);
        shrink(line, &mut sums[y / GLOW_SCALE * stride..][..stride]);
    }
}

fn is_clear(bytes: &[u8]) -> bool {
    bytes
        .chunks(64)
        .all(|chunk| chunk.iter().fold(0, |all, &byte| all | byte) == 0)
}

/// Blurs the row `from` into `to` with the weights `side`, `256 - 2 * side`,
/// `side`. Outside the overlay counts as transparent. The sum fits in 16
/// bits, at most `255 * 256 + 128`.
fn soften(from: &[u8], to: &mut [u8], side: u16) {
    let centre = 256 - 2 * side;
    let weigh = |left: u8, here: u8, right: u8| {
        let sides = side * (u16::from(left) + u16::from(right));
        ((sides + centre * u16::from(here) + 128) >> 8) as u8
    };
    let end = from.len();
    if end > 4 {
        let inner = to[4..end - 4]
            .iter_mut()
            .zip(&from[..end - 8])
            .zip(&from[4..end - 4])
            .zip(&from[8..]);
        for (((to, &left), &here), &right) in inner {
            *to = weigh(left, here, right);
        }
        for c in 0..4 {
            to[c] = weigh(0, from[c], from[4 + c]);
            to[end - 4 + c] = weigh(from[end - 8 + c], from[end - 4 + c], 0);
        }
    } else {
        for c in 0..4 {
            to[c] = weigh(0, from[c], 0);
        }
    }
}

/// Writes `from` to `to` with red moved `shift` pixels left and blue `shift`
/// pixels right. Each pixel's alpha becomes the largest of the three it takes
/// colour from, so colour never exceeds alpha. `to` is blue, green, red,
/// alpha; with `RGBA`, `from` is red, green, blue, alpha.
fn misconverge<const RGBA: bool>(from: &[u8], to: &mut [u8], shift: usize) {
    let (from, _) = from.as_chunks::<4>();
    let (to, _) = to.as_chunks_mut::<4>();
    // Where blue and red are in a pixel of `from`, read as a number.
    let (blue_at, red_at) = if RGBA { (16, 0) } else { (0, 16) };
    // `before` is `shift` pixels to the left and `after` as far to the right.
    let mix = |before: [u8; 4], here: [u8; 4], after: [u8; 4]| {
        let [before, here, after] = [before, here, after].map(u32::from_le_bytes);
        let blue = (before >> blue_at) & 0xff;
        let green = here & 0xff00;
        let red = ((after >> red_at) & 0xff) << 16;
        let alpha = (before >> 24).max(here >> 24).max(after >> 24) << 24;
        (blue | green | red | alpha).to_le_bytes()
    };
    let w = to.len();
    if w > 2 * shift {
        let inner = to[shift..w - shift]
            .iter_mut()
            .zip(&from[..w - 2 * shift])
            .zip(&from[shift..w - shift])
            .zip(&from[2 * shift..]);
        for (((to, &before), &here), &after) in inner {
            *to = mix(before, here, after);
        }
    }
    let left_edge = 0..shift.min(w);
    let right_edge = w.saturating_sub(shift).max(shift)..w;
    for x in left_edge.chain(right_edge) {
        let before = x.checked_sub(shift).map_or([0; 4], |i| from[i]);
        let after = from.get(x + shift).copied().unwrap_or_default();
        to[x] = mix(before, from[x], after);
    }
}

/// Adds the row `line` into its row of the quarter-size sums. A square's sum
/// is at most `16 * 255`.
fn shrink(line: &[u8], sums: &mut [u16]) {
    let (sums, _) = sums.as_chunks_mut::<4>();
    let (squares, rest) = line.as_chunks::<{ GLOW_SCALE * 4 }>();
    for (sum, square) in sums.iter_mut().zip(squares) {
        for (c, sum) in sum.iter_mut().enumerate() {
            *sum += (0..GLOW_SCALE)
                .map(|i| u16::from(square[i * 4 + c]))
                .sum::<u16>();
        }
    }
    // A row whose width is not a multiple of the square ends in a part one.
    if let Some(last) = sums.get_mut(squares.len()) {
        for pixel in rest.as_chunks::<4>().0 {
            for (sum, &value) in last.iter_mut().zip(pixel) {
                *sum += u16::from(value);
            }
        }
    }
}

/// The quarter-size copy made from `sums` and blurred twice, along rows and
/// then columns, with a box of radius [`GLOW_RADIUS`]. A row is `stride`
/// numbers long. Outside the copy counts as transparent.
fn blur(sums: &[u16], stride: usize) -> Vec<f32> {
    let square = (GLOW_SCALE * GLOW_SCALE) as f32;
    let mut copy: Vec<f32> = sums.iter().map(|&sum| f32::from(sum) / square).collect();
    let mut next = vec![0f32; copy.len()];
    let clear = vec![0f32; stride];
    // One row with `GLOW_RADIUS` clear pixels at each end.
    let mut padded = vec![0f32; stride + (GLOW_BOX - 1) * 4];
    for _ in 0..2 {
        for row in copy.chunks_exact_mut(stride) {
            padded[GLOW_RADIUS * 4..][..stride].copy_from_slice(row);
            average(std::array::from_fn(|i| &padded[i * 4..][..stride]), row);
        }
        let height = copy.len() / stride;
        for (y, to) in next.chunks_exact_mut(stride).enumerate() {
            let rows = std::array::from_fn(|i| {
                (y + i)
                    .checked_sub(GLOW_RADIUS)
                    .filter(|&row| row < height)
                    .map_or(&clear[..], |row| &copy[row * stride..][..stride])
            });
            average(rows, to);
        }
        std::mem::swap(&mut copy, &mut next);
    }
    copy
}

/// Writes the mean of the rows in `from`, number by number, to `to`. They are
/// added in order, first to last: another order would round differently.
fn average(from: [&[f32]; GLOW_BOX], to: &mut [f32]) {
    let [a, b, c, d, e] = from.map(|row| &row[..to.len()]);
    for (i, to) in to.iter_mut().enumerate() {
        *to = (a[i] + b[i] + c[i] + d[i] + e[i]) / GLOW_BOX as f32;
    }
}

/// Where each column of the picture samples the quarter-size copy.
struct Columns {
    /// Each pixel's weight for the right-hand of its two samples.
    weights: Vec<f32>,
    /// The runs of pixels that sample the same two, left to right.
    runs: Vec<Run>,
}

/// The pixels before `end`, and after the run before, sample columns `left`
/// and `right` of the quarter-size copy.
struct Run {
    left: usize,
    right: usize,
    end: usize,
}

impl Columns {
    fn new(w: usize, sw: usize) -> Self {
        let mut weights = Vec::with_capacity(w);
        let mut runs: Vec<Run> = Vec::with_capacity(sw + 1);
        for x in 0..w {
            let (left, right, weight) = sample(x, sw);
            weights.push(weight);
            match runs.last_mut() {
                Some(run) if (run.left, run.right) == (left, right) => run.end = x + 1,
                _ => runs.push(Run {
                    left,
                    right,
                    end: x + 1,
                }),
            }
        }
        Self { weights, runs }
    }
}

/// The two places along one side of the quarter-size copy, `len` long, that
/// the picture's pixel `at` falls between, and the second one's weight.
fn sample(at: usize, len: usize) -> (usize, usize, f32) {
    let f = ((at as f32 + 0.5) / GLOW_SCALE as f32 - 0.5).clamp(0.0, (len - 1) as f32);
    let first = f.floor() as usize;
    (first, (first + 1).min(len - 1), f.fract())
}

/// The second sweep over one band: the glow screened over its rows, then the
/// scanlines. `first_row` is the band's first row in the bitmap, and `sums`
/// the whole quarter-size copy.
fn light(rows: &mut [u8], first_row: usize, sums: &[u16], columns: &Columns, top: i32, p: &Params) {
    let w = columns.weights.len();
    let stride = w.div_ceil(GLOW_SCALE) * 4;
    let sh = sums.len() / stride;
    // Blur only the part of the copy this band can see.
    let first_square = first_row / GLOW_SCALE;
    let squares = (rows.len() / (w * 4)).div_ceil(GLOW_SCALE);
    let from = first_square.saturating_sub(GLOW_REACH);
    let to = (first_square + squares + GLOW_REACH).min(sh);
    let glow = blur(&sums[from * stride..to * stride], stride);
    let mut line = vec![0f32; stride];
    for (y, pixels) in (first_row..).zip(rows.chunks_exact_mut(w * 4)) {
        // The copy's row at this height, interpolated once per row.
        let (above, below, weight) = sample(y, sh);
        let above = &glow[(above - from) * stride..][..stride];
        let below = &glow[(below - from) * stride..][..stride];
        for ((v, &above), &below) in line.iter_mut().zip(above).zip(below) {
            *v = (above * (1.0 - weight) + below * weight) * p.glow;
        }
        screen(pixels, line.as_chunks::<4>().0, columns);
        match (i64::from(top) + y as i64).rem_euclid(4) {
            2 => darken(pixels, p.row2),
            3 => darken(pixels, p.row3),
            _ => {}
        }
    }
}

/// Screens one row of the glow, still a quarter as wide, over a row of
/// pixels.
fn screen(pixels: &mut [u8], glow: &[[f32; 4]], columns: &Columns) {
    let (pixels, _) = pixels.as_chunks_mut::<4>();
    let mut start = 0;
    for run in &columns.runs {
        let range = start..run.end;
        start = run.end;
        let (left, right) = (glow[run.left], glow[run.right]);
        // With no glow at either sample, the pixels here are clear too, since
        // each one's own square is part of one of them. They stay clear.
        if left == [0.0; 4] && right == [0.0; 4] {
            continue;
        }
        let weights = &columns.weights[range.clone()];
        for (pixel, &weight) in pixels[range].iter_mut().zip(weights) {
            let lit: [i32; 4] = std::array::from_fn(|c| {
                let glow = left[c] * (1.0 - weight) + right[c] * weight;
                let value = pixel[c];
                round(f32::from(value) + glow * ROOM[usize::from(value)])
            });
            let alpha = lit[3].min(255);
            *pixel = [
                lit[0].min(alpha) as u8,
                lit[1].min(alpha) as u8,
                lit[2].min(alpha) as u8,
                alpha as u8,
            ];
        }
    }
}

/// `f32::round` for a number that is not negative, written out because on
/// x86-64 the standard one is a call into the C library.
fn round(v: f32) -> i32 {
    let down = v as i32;
    down + i32::from(v - down as f32 >= 0.5)
}

/// Darkens a row's colour to `factor` out of 256, and keeps its alpha.
fn darken(pixels: &mut [u8], factor: u16) {
    let factors = [factor, factor, factor, 256];
    for pixel in pixels.as_chunks_mut::<4>().0 {
        for (value, factor) in pixel.iter_mut().zip(factors) {
            *value = ((u16::from(*value) * factor + 128) >> 8) as u8;
        }
    }
}

#[cfg(test)]
mod tests;
