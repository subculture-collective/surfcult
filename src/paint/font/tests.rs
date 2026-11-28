use super::Font;

/// How `fit` cut before it read the text once: drop one character at a time
/// and measure the whole candidate again.
fn popped(font: &Font, text: &str, px: f32, tracking: f32, max_width: f32) -> String {
    if font.width(text, px, tracking) <= max_width {
        return text.to_string();
    }
    let mut cut: String = text.to_string();
    while !cut.is_empty() {
        cut.pop();
        let candidate = format!("{}…", cut.trim_end());
        if font.width(&candidate, px, tracking) <= max_width {
            return candidate;
        }
    }
    String::new()
}

#[test]
fn fit_cuts_long_titles_where_popping_characters_did() {
    let titles = [
        "",
        " ",
        "I",
        "The Extremely Long Title of a Film That Goes On and On Past the Edge of the Panel",
        "WWWWWWWWWWWWWWWWWWWWWWWWWWWWWW iiiiiiiiiiiiiiiiiiiiiiiiiiiiii",
        "   Spaces    in    runs,    and    at    both    ends    of    it       ",
        "Tabs\tand\u{a0}no-break\u{2003}em spaces\u{3000}count as spaces too",
        "Already… cut… with… ellipses……………………………",
        "Café Müller – Björk, Sigur Rós · Ágætis byrjun",
        // Characters the fonts lack are skipped.
        "東京 Nights 東京 Nights 東京 Nights 東京東京東京",
    ];
    for font in [Font::archivo(), Font::vcr()] {
        for title in titles {
            for tracking in [0.0, 0.5, 6.0, -3.0, -40.0] {
                // A spread of widths, and every few cuts' own width, where a
                // rounding difference would show.
                let cuts = title.char_indices().step_by(5).map(|(end, _)| {
                    let cut = format!("{}…", title[..end].trim_end());
                    font.width(&cut, 32.0, tracking)
                });
                let widths = [-2.0, 0.0, 15.0, 90.0, 250.0, 600.0, 2000.0]
                    .into_iter()
                    .chain(cuts);
                for max_width in widths {
                    assert_eq!(
                        font.fit(title, 32.0, tracking, max_width),
                        popped(&font, title, 32.0, tracking, max_width),
                        "{font:?} {title:?} tracked {tracking} in {max_width}"
                    );
                }
            }
        }
    }
}

#[test]
fn fit_drops_the_spaces_before_the_ellipsis() {
    let font = Font::vcr();
    // Room for `AB `, which loses its space, but not for `AB  C`.
    let room = font.width("AB  …", 30.0, 0.0);
    assert_eq!(font.fit("AB  CDEFGH", 30.0, 0.0, room), "AB…");
    assert_eq!(font.fit("ABCDEFGH", 30.0, 0.0, 1.0), "");
}
