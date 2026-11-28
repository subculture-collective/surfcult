use super::{Crt, MAX_BANDS, apply, bands, run};
use crate::paint::palette::{FIELD_BOTTOM, FIELD_TOP, WHITE, YELLOW};
use crate::paint::{Canvas, Font, Rgba, finish};
use crate::player::Overlay;

/// A repeatable stream of numbers for the fixtures (xorshift).
struct Random(u64);

impl Random {
    fn below(&mut self, n: u32) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % u64::from(n)) as u32
    }

    /// A premultiplied pixel: no colour above its alpha.
    fn pixel(&mut self, alpha: u32) -> [u8; 4] {
        let mut channel = || self.below(alpha + 1) as u8;
        [channel(), channel(), channel(), alpha as u8]
    }
}

/// A transparent overlay with flat and noisy rectangles on it, some opaque and
/// some not, some touching the edges. The top-right quarter stays clear, as in
/// the guide. It is built by hand, so it is the same on every machine.
fn fixture(width: u32, height: u32, y: i32, seed: u64) -> Overlay {
    let mut random = Random(seed);
    let (w, h) = (width as usize, height as usize);
    let mut bgra = vec![0u8; w * h * 4];
    for i in 0..24 {
        let (rw, rh) = (
            1 + random.below(width / 3 + 1) as usize,
            1 + random.below(height / 3 + 1) as usize,
        );
        let (left, top) = match i {
            0 => (0, 0),
            1 => (w.saturating_sub(rw), h.saturating_sub(rh)),
            _ => (random.below(width) as usize, random.below(height) as usize),
        };
        let alpha = match i % 4 {
            0 | 1 => 255,
            2 => 128,
            _ => random.below(256),
        };
        let flat = random.pixel(alpha);
        for row in top..(top + rh).min(h) {
            for column in left..(left + rw).min(w) {
                let pixel = if i % 3 == 0 {
                    random.pixel(alpha)
                } else {
                    flat
                };
                bgra[(row * w + column) * 4..][..4].copy_from_slice(&pixel);
            }
        }
    }
    for row in 0..h / 2 {
        bgra[(row * w + w / 2) * 4..(row + 1) * w * 4].fill(0);
    }
    Overlay {
        x: 0,
        y,
        width,
        height,
        bgra,
    }
}

/// FNV-1a, which stays the same across Rust releases.
fn hash(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Width, height, top row, then the output's hash at Heavy and at Light:
/// a full screen, the banner's size, the watermark's and two odd small ones.
/// The hashes came from the first version of the pass, which worked one step
/// and one pixel at a time. A faster one has to give the same bytes; change
/// them only to change the look.
const PINNED: [(u32, u32, i32, u64, u64); 5] = [
    (1920, 1080, 0, 0x366b_1a9a_14be_8c4f, 0xc999_a00b_4727_eee1),
    (1763, 211, 802, 0xea0e_88f3_555a_284f, 0xcf49_eb63_9e21_30ca),
    (260, 140, 70, 0xa1c4_7174_848e_9ece, 0x6f24_7de3_02f9_a766),
    (13, 7, -3, 0xb177_6b6d_3bc7_12b5, 0xe711_7059_631f_8a24),
    (1, 5, 2, 0xe5a5_247f_13fd_023c, 0xc9b9_b349_3897_03cf),
];

#[test]
fn the_output_is_pinned() {
    let mut got = PINNED;
    for (case, row) in got.iter_mut().enumerate() {
        let (width, height, y) = (row.0, row.1, row.2);
        for (level, slot) in [(Crt::Heavy, &mut row.3), (Crt::Light, &mut row.4)] {
            let mut overlay = fixture(width, height, y, 0x5eed + case as u64);
            apply(&mut overlay, level);
            *slot = hash(&overlay.bgra);
        }
    }
    assert_eq!(got, PINNED, "{got:#x?}");
}

#[test]
fn cutting_into_bands_changes_nothing() {
    // Heights round and between the four-row squares, so that some bands end
    // in a part one, some have no rows at all, and the narrow ones are all
    // edge.
    let sizes = (1..=13).flat_map(|w| [1, 3, 4, 5, 12, 13, 41].map(|h| (w, h)));
    for (width, height) in sizes.chain([(64, 100), (131, 67), (640, 203)]) {
        for level in [Crt::Heavy, Crt::Light] {
            let p = level.params().unwrap();
            let input = fixture(width, height, -2, u64::from(width * 1000 + height));
            let mut whole = input.clone();
            run::<false>(&mut whole.bgra, width as usize, input.y, &p, 1);
            for count in 2..=MAX_BANDS + 1 {
                let mut cut = input.clone();
                run::<false>(&mut cut.bgra, width as usize, input.y, &p, count);
                assert!(
                    cut == whole,
                    "{width}x{height} in {count} bands at {level:?}"
                );
            }
        }
    }
}

#[test]
fn only_a_large_bitmap_is_cut_into_bands() {
    // The watermark and the guide's clock.
    assert_eq!(bands(260 * 140), 1);
    assert_eq!(bands(247 * 87), 1);
    assert!(bands(1920 * 1080) <= MAX_BANDS);
}

/// A canvas with shapes, soft edges and text on it, partly transparent.
fn drawing(width: u32, height: u32) -> Canvas {
    let (w, h) = (width as f32, height as f32);
    let mut canvas = Canvas::new(width, height);
    canvas.fill_gradient(0.0, h / 3.0, w / 2.0, h / 2.0, FIELD_TOP, FIELD_BOTTOM);
    canvas.fill_rect(w / 3.0 + 0.5, 1.5, w / 3.0, h / 4.0, YELLOW.with_alpha(130));
    canvas.fill_rect(w - 3.0, 0.0, 3.0, h, Rgba::hex(0x2060ff));
    let font = Font::archivo();
    canvas.text(&font, "SCTV 4", h / 3.0, 0.0, 2.0, h - 4.0, WHITE, None);
    canvas
}

#[test]
fn finish_matches_the_copy_then_the_pass() {
    for (width, height) in [(1, 1), (3, 9), (321, 131), (701, 197)] {
        for level in [Crt::Heavy, Crt::Light, Crt::Off] {
            let mut expected = drawing(width, height).to_overlay(5, 7);
            apply(&mut expected, level);
            let got = finish(drawing(width, height).at(5, 7), level);
            assert!(got == expected, "{width}x{height} at {level:?}");
        }
    }
}

#[test]
fn clear_rect_empties_only_its_rectangle() {
    let mut canvas = Canvas::new(8, 6);
    canvas.fill_rect(0.0, 0.0, 8.0, 6.0, WHITE);
    canvas.clear_rect(5, 1, 100, 2);
    for y in 0..6 {
        for x in 0..8 {
            let cleared = x >= 5 && (1..3).contains(&y);
            let alpha = canvas.pixel(x, y).unwrap()[3];
            assert_eq!(alpha, if cleared { 0 } else { 255 }, "{x}, {y}");
        }
    }
}

/// Prints how long the pass and `Font::fit` take. Run it in a release build;
/// under `taskset -c 0` it shows the pass on one thread:
/// `cargo test --release --lib paint::crt::tests::timing -- --ignored --nocapture`.
#[test]
#[ignore = "prints timings; run in a release build"]
fn timing() {
    use std::hint::black_box;
    use std::time::Instant;

    use crate::paint::{banner, menu, watermark};

    fn report<T>(name: &str, mut setup: impl FnMut() -> T, mut run: impl FnMut(T)) {
        let mut times: Vec<f64> = (0..41)
            .map(|_| {
                let input = setup();
                let start = Instant::now();
                run(input);
                start.elapsed().as_secs_f64() * 1000.0
            })
            .collect();
        times.sort_by(f64::total_cmp);
        println!(
            "{name}: median {:.3} ms, best {:.3} ms",
            times[20], times[0]
        );
    }

    let sample = crate::overlay::Banner {
        number: 4,
        name: "MATINEE".into(),
        title: "The Long Coast".into(),
        times: "20:30–22:25".into(),
        clock: "21:16".into(),
        next: "NEXT 22:25 Night Matinee".into(),
    };
    let menu_view = menu::MenuView {
        title: "PICTURE".into(),
        rows: vec![("CRT filter".into(), "Heavy".into())],
        focus: 0,
        help: "Scanlines, glow and a colour fringe on the interface".into(),
        keys: "OK CHANGE   BACK CLOSE".into(),
    };
    for (name, width, height, y) in [
        ("fixture 1920x1080", 1920, 1080, 0),
        ("fixture 1763x211", 1763, 211, 802),
        ("fixture 260x140", 260, 140, 70),
    ] {
        let input = fixture(width, height, y, 0x5eed);
        report(
            &format!("pass, {name}"),
            || input.clone(),
            |mut o| {
                apply(&mut o, Crt::Heavy);
                black_box(o);
            },
        );
    }
    for (name, overlay) in [
        ("menu", finish(menu::draw_whole(&menu_view), Crt::Off)),
        ("banner", banner::draw(&sample)),
        (
            "watermark",
            finish(watermark::draw(watermark::Form::Beside), Crt::Off),
        ),
    ] {
        report(
            &format!("pass, {name} {}x{}", overlay.width, overlay.height),
            || overlay.clone(),
            |mut o| {
                apply(&mut o, Crt::Heavy);
                black_box(o);
            },
        );
    }
    let gradient = || {
        let mut canvas = Canvas::new(1920, 1080);
        canvas.fill_gradient(0.0, 0.0, 1920.0, 1080.0, FIELD_TOP, FIELD_BOTTOM);
        canvas
    };
    report(
        "to_overlay and pass, gradient canvas 1920x1080",
        gradient,
        |canvas| {
            let mut o = canvas.to_overlay(0, 0);
            apply(&mut o, Crt::Heavy);
            black_box(o);
        },
    );
    report("finish, gradient canvas 1920x1080", gradient, |canvas| {
        black_box(finish(canvas, Crt::Heavy));
    });
    let font = Font::archivo();
    for length in [80, 400] {
        let title: String = "The Extremely Long Title of a Film "
            .chars()
            .cycle()
            .take(length)
            .collect();
        report(
            &format!("Font::fit x100, {length} characters into 600 px"),
            || (),
            |()| {
                for _ in 0..100 {
                    black_box(font.fit(black_box(&title), 64.0, 0.0, 600.0));
                }
            },
        );
    }
}
