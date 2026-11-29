# Drawing the interface

The code is in `src/paint/`. It draws the TV's interface in the Cable Grid design ([cable-grid.md](../design/cable-grid.md)) into bitmaps the player shows as overlays, and runs the CRT pass on them. The SCTV watermark, the channel banner, the program guide, the Picture menu and a music channel's cover card draw with it.

## Canvas

`Canvas::new(width, height)` is a transparent bitmap. Coordinates are pixels from the top left, and anything outside is clipped. `Canvas::window(x, y, width, height)` is a bitmap of one part of a larger drawing: calls take the drawing's coordinates, and `shows` says whether a rectangle of it is on the bitmap.

| Call | What it draws |
| --- | --- |
| `fill_rect` | A flat rectangle. |
| `fill_gradient` | A rectangle with a vertical gradient, for the violet field and the ochre band. |
| `bevel` | A bevelled cell: a fill, a light edge along the top and left, a dark one along the bottom and right. |
| `outline` | An outline inside a rectangle, for the yellow focus box. |
| `fill_path` | A `tiny_skia::Path` with a transform, for the mark. |
| `text` | One line of text with an optional hard `Shadow`, returning its width. |
| `image` | A decoded `Image` (`Image::decode_png`) scaled with bilinear filtering to fill a rectangle, for album covers. |

`paint::finish(canvas, level)` turns a canvas into a `player::Overlay`: premultiplied blue, green, red and alpha, as MPV's `overlay-add` takes it, with the CRT pass run at `level`. It reuses the canvas's pixels instead of copying them. The overlay goes where the canvas says it does: `canvas.at(x, y)` sets that place, and a new canvas is at 0, 0. The drawing functions below return canvases already in place, except `banner::draw`.

`to_overlay(x, y)` copies a canvas into an overlay at `x`, `y` with no pass, and keeps the canvas.

Colours are `Rgba` with straight alpha; the design's tokens are the constants in `paint::palette`.

## Fonts

`Font::archivo()` is Archivo Narrow Bold, for titles, labels and headings. `Font::vcr()` is VCR OSD Mono, for clocks and menu footers. Both are compiled in from `assets/fonts/` (sources and licences in its README). `width` measures a line, `fit` cuts one to a width with an ellipsis, `cap_height` gives the height of a capital, and `outline` turns a line into a path. Characters a font lacks are skipped, and kerning is not applied.

## The CRT pass

`paint::finish` runs the pass on a canvas, and `paint::crt::apply(&mut overlay, level)` on an overlay. The two give the same bytes. `Crt` is `Heavy` (the default), `Light` or `Off`; `Crt::parse` reads `heavy`, `light` or `off` in any case. Off leaves the overlay as drawn.

| Step | Heavy | Light |
| --- | --- | --- |
| Horizontal blur, weight of each neighbour | 51/256 | 31/256 |
| Red left, blue right | 2 px | 1 px |
| Glow: a quarter-size copy, box-blurred (radius 2) twice each way, scaled back up and screened over | 55% | 30% |
| Third and fourth row in every four screen rows | 80%, 40% | 85%, 55% |

- Scanlines follow the screen's rows: the overlay's `y` sets their phase, so an overlay anywhere on the screen lines up with the others. A bitmap that scrolls must move in steps of 4 rows.
- Scanlines darken colour only. Alpha stays, so the video never shows through in stripes.
- Glow can raise the alpha of transparent pixels near the interface, so it spills a few pixels onto the video. Leave a margin of about 16 pixels around a small overlay such as the watermark for it.
- Every step keeps colour at or below alpha. An overlay whose buffer does not match its size is left alone.

The run loop waits for the pass, so it is written for speed:

- It makes two sweeps over the bitmap. The first blurs each row, moves red and blue apart and adds the row into the quarter-size copy. The second screens the glow over each row and darkens the scanlines. `finish` swaps red and blue during the first sweep.
- A clear row costs one check in the first sweep, and the second sweep skips pixels that no glow reaches.
- A large bitmap is cut into up to three bands of rows, each on its own thread, which leaves one of the Pi's four cores to MPV. A band needs at least 65,536 pixels, so the watermark and the guide's clock stay on one thread. Each band blurs only the part of the quarter-size copy it can see.
- None of this changes the output. `src/paint/crt/tests.rs` pins the hashes of the first, one-step-at-a-time version at Heavy and Light.

Median times in a release build on an Intel i7-12700H at Heavy, before and after the rewrite. "One core" is the same build under `taskset -c 0`. Other builds were running, so a median can move by a few milliseconds between runs.

| Bitmap | Before | Three bands | One core |
| --- | --- | --- | --- |
| The opaque 1920x1080 menu | 47 ms | 11 ms | 19 ms |
| A partly clear 1920x1080 test bitmap | 48 ms | 5 ms | 8 ms |
| The banner, 1763x211 | 8.4 ms | 2.4 ms | 3.2 ms |
| The watermark, 270x107 | 0.67 ms | 0.23 ms | 0.23 ms |

The pass has not been measured on the Pi 4B, which is several times slower. It runs only when the interface is redrawn, never per video frame. To measure: `cargo test --release --lib paint::crt::tests::timing -- --ignored --nocapture`.

## Patches

The pass costs most of a redraw, in proportion to the pixels it covers, so a screen that changes in one place redraws only that place, as an overlay of its own. `paint::patch::render(area, bounds, screen, level, draw)` returns the pixels the pass over the whole drawing would give `area`: the same glow at its edges and the same scanlines. `draw` draws the drawing into a window on it that reaches `patch::REACH` (24 px) past the area on every side, as far as the pass carries colour, starts a whole number of 4 px squares (the glow's) into the drawing and stays inside `bounds`. The window gets the pass and is cut to the area.

An opaque patch can lie in a layer over the drawing it is part of. `patch::flatten(over, under)` lays a part that is not opaque onto what is under it, so the result is opaque too and shows exactly what the two did. `patch::crop` cuts a rectangle out of an overlay.

## The banner

`paint::banner::draw(&banner)` returns the channel banner as an overlay across the bottom of a 1920x1080 screen, before the CRT pass, and `paint::banner::canvas(&banner)` returns it as a canvas for `finish`. The band is 176 px tall, 96 px in from each side and 86 px up from the bottom (`banner::LEFT`, `BOTTOM`, `HEIGHT`), with a 16 px transparent margin (`banner::MARGIN`) for the glow.

| Part | Contents |
| --- | --- |
| Channel cell, 276 px | The number with two digits at 108 px and the name at 34 px, yellow with the hard shadow, centred |
| Main panel | The violet field; an ochre strip 56 px tall with a slanted right end, carrying `times` at 32 px in ochre ink; the title at 64 px in white, or at 54 px and higher with `next` under it at 30 px in yellow |
| Clock cell | `clock` in VCR OSD Mono at 46 px, centred |

Text that does not fit is cut with an ellipsis (`Font::fit`).

## The guide

The run loop builds a `GuideView` from the schedule (`run::guide`): the info panel's lines, the slot times, the date, every channel's row and which cell has the focus. The screen is drawn in parts, so a key redraws only what it changes ([run.md](run.md#the-guide) lists their layers):

| Call | What it returns |
| --- | --- |
| `draw_body()` | a full-screen canvas of what never changes: the fields and the header's and date row's empty cells |
| `draw_header(&view, level)` | a patch with the slot times and the date |
| `draw_info(&view.info, level)` | an opaque patch with the info panel's lines |
| `RowsBitmap::new(&view.rows)` | the bitmap of every row, none of them in focus, still to be drawn |
| `RowsBitmap::window(&view.rows, first_row, level)` | a patch with the rows on screen when the bitmap shows from `first_row`, after drawing those not drawn yet |
| `RowsBitmap::fill(&view.rows, first_row, level)` | nothing; draws up to four more rows that follow one another, those from `first_row` down first |
| `RowsBitmap::whole()` | the whole bitmap, once every row is drawn |
| `focus_row(&view, first_row)` | which row shows the focus when the rows show from `first_row` of their bitmap: the focused row or its copy among the repeated first rows |
| `draw_focus(&view, row, level)` | a patch of the rows' bitmap round the focused cell in that row |
| `place_focus(&patch, &backdrop, first_row)` | the part of that patch among the rows on screen, flattened onto the backdrop |
| `backdrop(&body)`, `under_rows(&mut backdrop, &header)` | what is on screen under the rows: that part of the body and the header, after the pass |
| `draw_clock(text)` | a small canvas with the clock cell |

The patches, the rows among them, have had the pass; the canvases get it from `finish`.

| Part | Where | Contents |
| --- | --- | --- |
| Info panel | the top-left quarter, on the violet field | four centred lines at 52 px: the channel, the focused program in quotes (yellow), the day, `Channel N` |
| Video | the top-right quarter | left transparent for the picture |
| Header | y 556, 52 px tall | the clock's cell, then three half-hour slots in yellow |
| Date row | y 614, 40 px tall | the date across the slots |
| Rows | from y 660, four rows 86 px tall | a channel cell (two-digit number and name in yellow) and program cells: series blue, films maroon, the focused one in the focus colour with a 6 px yellow outline. A program that runs past an edge gets a white arrow there |

The grid runs from 96 px to 1824 px across, inside the area a TV may cut off. Titles that do not fit are cut with an ellipsis, and a sliver of a cell gets no title. A `RowsBitmap` has every row in one bitmap at the grid's place, 92 px apart (`guide::PITCH`, a multiple of 4), so the guide can show four of them (`guide::VISIBLE`, 368 px) and scroll through the rest. It is drawn a few rows at a time, as patches, because only four show ([run.md](run.md#the-guides-rows) says when), and the order makes no difference to its pixels. The clock cell is set in VCR OSD Mono.

### Timings

Median times of a key's whole step in a release build on an Intel i7-12700H, with twelve channels at Heavy and no MPV, so without writing the bitmaps for it. "Before" drew every row at each open and each move in time, and drew the full-screen backgrounds when first asked for.

| Key | Before | Now |
| --- | --- | --- |
| First guide open | 53 ms | 23 ms |
| Later guide opens | 34 ms | 18 ms |
| Left or Right | 34 ms | 18 ms |
| Up or Down, on screen | 5.4 ms | 5.4 ms |
| Up or Down that scrolls | 5.4 ms | 5.4 ms |
| Up or Down that scrolls to a row not drawn yet | 5.1 ms | 7.8 ms |
| First Picture menu open | 32 ms | 13 ms |

The first opens come after the TV was idle for a second, which slows the next step a little: a later guide open after the same wait takes 25 ms. After an open or a move in time, the longest step that draws the other rows took 7.6 ms. To measure: `cargo test --release --lib run::tests::time_the_guide -- --ignored --nocapture`.

## The menu

The menu, a `MenuView`, is drawn in two parts. `paint::menu::draw_background(&view)` is a full-screen, opaque canvas of what no setting changes, and `paint::menu::draw_list(&view, level)` is an opaque patch over it with the list and the line under it. Together they show: the violet field; the mark in yellow beside an ochre heading band with a slanted end (the title at 48 px); a bevelled list panel with a 76 px row per setting, its name on the left and its value on the right at 44 px, the focused row in the focus colour and yellow; a line under the list describing the focused setting; and the keys in VCR OSD Mono under a rule at the bottom.

## The music picture

`paint::now_playing` draws a music channel's picture for one song, a `NowPlaying` (title, the artists joined with commas, and the album when there is one).

- `card(song, cover)` is the cover card: a full-screen 1920x1080 canvas, opaque everywhere, so nothing of the player shows through. The violet field gradient fills it. The cover sits centred in a 440 px box from y 96, in a bevelled `cell` frame, scaled to fit and keeping its shape; without a cover the frame holds the mark in yellow. Under it, an ochre band 1120 px wide with slanted ends carries the artists in Archivo Narrow at 38 px in ochre ink. Under that comes the title at 72 px in white and the album at 38 px in yellow, both centred with the hard 3 px shadow. Text that does not fit is cut with an ellipsis. Everything stays above y 800, clear of the channel banner, which starts at y 818.
- `line(song)` is the now-playing line over the visualizer: an ochre band across the top of the screen inside the 5% margin (from 96, 54, 1728 by 64 px, its right end slanted), with `Artists – Title · Album` in ochre ink at 38 px, and a 16 px transparent margin for the CRT pass.

## The mark

`paint::mark::shapes()` is the Guide Wave with SC as its middle row, as one path on the 64-unit grid of `assets/brand/mark.svg`. The shapes run from (`mark::LEFT`, `mark::TOP`) = (9, 11) and are `mark::WIDTH` by `mark::HEIGHT` = 47 by 42 units.

## The watermark

`paint::watermark::draw(form)` returns the SCTV bug at full opacity as a canvas at its place on a 1920x1080 screen:

| Form | Shape | Size |
| --- | --- | --- |
| `Form::Beside` | the mark, then SCTV with a capital height of 24 of the mark's 42 units, tracked 0.04 em | 72 px tall |
| `Form::Under` | the mark, then SCTV 11 units tall and tracked 0.14 em under it, centred | about 100 px tall |

Both are white with a black shadow at 50% alpha, 3 px right and down. The bug's right edge is 96 px from the screen's right edge and its top 86 px from the top. The bitmap has a transparent margin of 16 px (`watermark::MARGIN`) round it for the CRT pass's glow.

`paint::fade(&mut overlay, opacity)` scales every byte of an overlay, colour and alpha together; the run loop uses it to show the bug at `watermark::OPACITY` (60%) and to fade it. When and which form shows is in [run.md](run.md#the-watermark).

## Tests

`src/paint/crt/tests.rs` checks the pass's pinned output, that cutting a bitmap into bands changes nothing, and that `finish` matches `to_overlay` followed by `crt::apply`. `src/paint/font/tests.rs` checks where `Font::fit` cuts long lines against the slower way it replaced.

`src/paint/tests.rs` checks the fonts, text placement and shadows, bevels, gradients, the overlay's byte order, and the pass: Off, transparency, the scanline rows and their phase, Heavy against Light, glow reach, the colour fringe and premultiplied output; the mark's bounds, the watermark's size, position and clear margin, fading, the banner's place and a long title cut with an ellipsis. With `SURFCULT_PAINT_PREVIEW=<dir>`, `cargo test --lib paint::tests::preview` also writes a sample drawing as `paint-flat.png`, `paint-heavy.png` and `paint-light.png` to look at, and `paint::tests::preview_watermark` writes both watermark forms over a sample picture with the pass at Heavy and Off, `paint::tests::preview_banner` writes the banner, `paint::tests::preview_guide` writes the guide over a picture in the video's quarter, `paint::tests::preview_menu` writes the menu, and `paint::tests::preview_now_playing` writes the cover card with a sample cover at Heavy, the card without a cover and with a title cut short, and the now-playing line. The tests also check the card's size, opacity, the cover's place and shape, the mark without one, the band, the clear area under it and the line's place.

Rows drawn a few at a time, at any place in the bitmap, are compared with all of them passed at once, to within 2 levels, and filling is checked to draw four rows at most, from the screen down. The guide's and the menu's layers are put together as MPV would and compared with each screen drawn in one piece and passed whole, to within 2 levels: one scrolled guide and the menu at Heavy in every run. `cargo test --release --lib paint:: -- --ignored the_guide` also compares every cell in focus at every level and whole loops of the scroll; run it after changing the guide's drawing or the pass. `src/paint/patch.rs` checks a patch against the same rectangle of the whole, and flattening.
