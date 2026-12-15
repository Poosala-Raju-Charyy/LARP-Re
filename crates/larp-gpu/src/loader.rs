//! `LARP_LOADER=line`: the pipelines' progress as a line of text instead of
//! the bar at the top.
//!
//! While the title is held at its start the line stands in the bottom left
//! corner (a spinner, then "Precompiling shaders, please wait (x%)"); later
//! batches show it in the bottom right ("Compiling shaders (x%)"). Its
//! letters are the title's own font, read from the font library movie as
//! the title loads it ([`font_movie`]), so nothing of the title's ships with
//! larp; until it is read, only the spinner shows.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Sizes are given for a 1440 high output and scale with its height.
const AT_HEIGHT: f32 = 1440.0;
/// The title's button prompts' baseline and margin: 35 of 1440 from the
/// bottom and the side.
const PROMPT_MARGIN: f32 = 35.0;
/// Capitals are this much of the em in the title's art deco face.
const CAP_OF_EM: f32 = 0.71;

/// Whether `LARP_LOADER=line` is asked for, in place of the bar.
pub fn wanted() -> bool {
    static WANTED: OnceLock<bool> = OnceLock::new();
    *WANTED.get_or_init(|| larp_core::switch::exact_on("LARP_LOADER", "line"))
}

/// How tall the line's capitals are on a 1440 high output, pixels: small, as
/// other games' shader lines (the title's own button prompts' are 24).
const CAP_HEIGHT: f32 = 12.0;

/// The line's words: while the title is `held` the shaders are made ahead
/// of play (precompiled, also those from the cache); later batches are made
/// as play needs them.
fn line_words(held: bool, percent: u32) -> String {
    if held {
        format!("Precompiling shaders, please wait ({percent}%)")
    } else {
        format!("Compiling shaders ({percent}%)")
    }
}

/// The characters the line is written with.
const LINE_CHARS: &str = "Precompiling Compiling shaders, please wait (0123456789%)";

/// The end of the name the title's font library gives the font the line is
/// written in.
const FONT_NAME: &str = "_art_deco_regular";

/// The title's font for the line, once read from its font library.
static GAME_FONT: OnceLock<larp_formats::gfx::font::Font> = OnceLock::new();

/// Looks in a movie the title has loaded for its font ([`FONT_NAME`]) and
/// keeps the line's glyphs from the first that has them. Called for every
/// movie the streaming store hands over, on its thread, with the movie
/// readable for the call, until the font is read.
pub fn font_movie(bytes: &[u8]) {
    if GAME_FONT.get().is_some() || !wanted() {
        return;
    }
    // Only a movie that has the font's name in it is parsed: the others go
    // by with one scan of their bytes.
    let name = FONT_NAME.as_bytes();
    if !bytes.windows(name.len()).any(|w| w == name) {
        return;
    }
    let Some(movie) = larp_formats::gfx::Movie::parse(bytes) else {
        return;
    };
    let Some(font) = movie.font(FONT_NAME, LINE_CHARS) else {
        return;
    };
    let missing: String = LINE_CHARS
        .chars()
        .filter(|c| *c != ' ' && !font.glyphs.contains_key(c))
        .collect();
    if !missing.is_empty() {
        tracing::warn!(font = FONT_NAME, %missing, "loader: the title's font lacks letters of the line");
        return;
    }
    tracing::info!(
        font = FONT_NAME,
        glyphs = font.glyphs.len(),
        "loader: the line is written in the title's font"
    );
    let _ = GAME_FONT.set(font);
}

/// A line of text as its cover (0..1) and where its baseline is, rows down.
struct Caption {
    w: usize,
    h: usize,
    cover: Vec<f32>,
    baseline: usize,
}

/// Fills the outline `segments` (lines in pixels, even-odd) on a `w` x `h`
/// grid: four rows of samples to a pixel, each covering exactly across.
fn fill(w: usize, h: usize, segments: &[[f32; 4]]) -> Vec<f32> {
    const ROWS: usize = 4;
    let weight = 1.0 / ROWS as f32;
    let mut cover = vec![0.0f32; w * h];
    let mut xs: Vec<f32> = Vec::new();
    for sub in 0..h * ROWS {
        let y = (sub as f32 + 0.5) / ROWS as f32;
        xs.clear();
        for &[x0, y0, x1, y1] in segments {
            if (y0 <= y) != (y1 <= y) {
                xs.push(x0 + (y - y0) * (x1 - x0) / (y1 - y0));
            }
        }
        xs.sort_by(f32::total_cmp);
        let row = &mut cover[(sub / ROWS) * w..(sub / ROWS + 1) * w];
        for pair in xs.chunks_exact(2) {
            let (a, b) = (pair[0].clamp(0.0, w as f32), pair[1].clamp(0.0, w as f32));
            if b <= a {
                continue;
            }
            let (ia, ib) = (a as usize, b as usize);
            if ia == ib {
                row[ia.min(w - 1)] += (b - a) * weight;
                continue;
            }
            row[ia] += (ia as f32 + 1.0 - a) * weight;
            for v in &mut row[ia + 1..ib.min(w)] {
                *v += weight;
            }
            if ib < w {
                row[ib] += (b - ib as f32) * weight;
            }
        }
    }
    for v in &mut cover {
        *v = v.min(1.0);
    }
    cover
}

/// `text` in the title's font, its em `em` pixels; `None` until the font is read.
fn game_text(text: &str, em: f32) -> Option<Caption> {
    use larp_formats::gfx::{Edge, Point, font::EM};
    let font = GAME_FONT.get()?;
    let k = em / EM as f32;
    let ascent = if font.ascent > 0 {
        font.ascent as f32 * k
    } else {
        em * 0.9
    };
    let descent = if font.descent > 0 {
        font.descent as f32 * k
    } else {
        em * 0.25
    };
    let pad = 2.0;
    let baseline = (ascent + pad).ceil();
    let mut segments = Vec::new();
    let mut pen = pad;
    for c in text.chars() {
        let Some(g) = font.glyphs.get(&c) else {
            pen += em * 0.25;
            continue;
        };
        let at = |p: Point| (pen + p.x as f32 * k, baseline + p.y as f32 * k);
        for contour in &g.contours {
            let mut from = at(contour.start);
            for edge in &contour.edges {
                match *edge {
                    Edge::Line(to) => {
                        let to = at(to);
                        segments.push([from.0, from.1, to.0, to.1]);
                        from = to;
                    }
                    Edge::Curve { control, to } => {
                        let (c, to) = (at(control), at(to));
                        let mut last = from;
                        for i in 1..=8 {
                            let t = i as f32 / 8.0;
                            let u = 1.0 - t;
                            let p = (
                                u * u * from.0 + 2.0 * u * t * c.0 + t * t * to.0,
                                u * u * from.1 + 2.0 * u * t * c.1 + t * t * to.1,
                            );
                            segments.push([last.0, last.1, p.0, p.1]);
                            last = p;
                        }
                        from = to;
                    }
                }
            }
            // Closed whether or not the last edge came back.
            let start = at(contour.start);
            if (from.0 - start.0).abs() > 0.01 || (from.1 - start.1).abs() > 0.01 {
                segments.push([from.0, from.1, start.0, start.1]);
            }
        }
        pen += g.advance as f32 * k;
    }
    let (w, h) = (
        (pen + pad).ceil() as usize,
        (baseline + descent + pad).ceil() as usize,
    );
    Some(Caption {
        w,
        h,
        cover: fill(w, h, &segments),
        baseline: baseline as usize,
    })
}

/// What of the line changes only with its percent, for one side and output
/// height: where its parts stand, and the words' cover and shadow over the
/// whole picture. The spinner turns every tick and the fade only scales the
/// result, so a tick paints the spinner's columns alone over these.
struct Still {
    /// The side, the percent and the output's height they were made for.
    key: (bool, u32, u32),
    /// Whether the words are in (the font was read).
    words: bool,
    w: usize,
    h: usize,
    /// The spinner's box: from `lead` across `d` pixels, its middle `cap / 2`
    /// above `base`.
    lead: usize,
    d: usize,
    base: usize,
    cap: f32,
    blur: usize,
    cover: Vec<f32>,
    shadow: Vec<f32>,
}

/// The still parts last made: made again only when the percent, the side or
/// the output's height changes.
static STILL: Mutex<Option<Arc<Still>>> = Mutex::new(None);

/// Spreads `cover` (`w` x `h`) by a box blur of radius `r`, twice.
fn blurred(cover: &[f32], w: usize, h: usize, r: usize) -> Vec<f32> {
    let mut out = cover.to_vec();
    let r = r as isize;
    let mut across = vec![0.0f32; w * h];
    for _ in 0..2 {
        for y in 0..h {
            for x in 0..w {
                let (a, b) = (
                    (x as isize - r).max(0) as usize,
                    ((x as isize + r) as usize).min(w - 1),
                );
                across[y * w + x] =
                    out[y * w + a..=y * w + b].iter().sum::<f32>() / (2 * r + 1) as f32;
            }
        }
        for y in 0..h {
            for x in 0..w {
                let (a, b) = (
                    (y as isize - r).max(0) as usize,
                    ((y as isize + r) as usize).min(h - 1),
                );
                out[y * w + x] =
                    (a..=b).map(|yy| across[yy * w + x]).sum::<f32>() / (2 * r + 1) as f32;
            }
        }
    }
    out
}

/// The shadow under `cover` (`w` x `h`): moved down a little and spread.
fn shadow(cover: &[f32], w: usize, h: usize, blur: usize) -> Vec<f32> {
    let down = blur / 2;
    let mut moved = vec![0.0f32; w * h];
    for y in down..h {
        moved[y * w..(y + 1) * w].copy_from_slice(&cover[(y - down) * w..(y - down + 1) * w]);
    }
    blurred(&moved, w, h, blur)
}

/// The line's still parts for an output `height` high: a spinner's room and
/// the words, against the bottom left corner or, if `right`, the bottom
/// right one. The picture reaches the output's edges there, so its margins
/// are its own.
fn layout(height: u32, percent: u32, right: bool) -> Still {
    let s = height as f32 / AT_HEIGHT;
    let em = CAP_HEIGHT / CAP_OF_EM * s;
    let words = game_text(&line_words(!right, percent), em);
    let cap = (em * CAP_OF_EM).max(4.0);
    let margin = (PROMPT_MARGIN * s).round() as usize;
    let blur = ((3.0 * s).ceil() as usize).max(1);
    let gap = (cap * 0.9).round() as usize;
    // The spinner's width: a little over one and a half capitals (as other games' shader lines).
    let d = (cap * 1.25 * 1.25).round() as usize;
    let base = words.as_ref().map_or(0, |c| c.baseline).max(d) + 3 * blur;
    // The margin on the side the line stands against; room for the shadow on the other.
    let (lead, tail) = if right {
        (3 * blur, margin)
    } else {
        (margin, 3 * blur)
    };
    let (w, h) = (
        lead + d + words.as_ref().map_or(0, |c| gap + c.w) + tail,
        base + margin,
    );
    let mut cover = vec![0.0f32; w * h];
    if let Some(c) = &words {
        let (x0, y0) = (lead + d + gap, base - c.baseline);
        for y in 0..c.h.min(h - y0) {
            cover[(y0 + y) * w + x0..][..c.w].copy_from_slice(&c.cover[y * c.w..][..c.w]);
        }
    }
    let shadow = shadow(&cover, w, h, blur);
    Still {
        key: (right, percent, height),
        words: words.is_some(),
        w,
        h,
        lead,
        d,
        base,
        cap,
        blur,
        cover,
        shadow,
    }
}

/// The still parts for `height`, `percent` and `right`, made once for each.
fn still(height: u32, percent: u32, right: bool) -> Arc<Still> {
    let key = (right, percent, height);
    let mut last = STILL.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(made) = last.as_ref()
        && made.key == key
    {
        return made.clone();
    }
    let made = Arc::new(layout(height, percent, right));
    // Without the words they are made again until the font is read.
    if made.words {
        *last = Some(made.clone());
    }
    made
}

/// How much of the pixel at `x`, `y` the spinner covers, turned by `t`
/// (seconds): a faint ring with a bright arc going round, tapering behind.
fn spinner(st: &Still, t: f32, x: usize, y: usize) -> f32 {
    let (cx, cy) = (
        st.lead as f32 + st.d as f32 / 2.0,
        st.base as f32 - st.cap / 2.0,
    );
    let (r, thick) = (st.d as f32 / 2.0 - 1.0, (st.d as f32 * 0.13).max(1.5));
    let (dx, dy) = (x as f32 + 0.5 - cx, y as f32 + 0.5 - cy);
    let ring = (thick / 2.0 + 0.5 - ((dx * dx + dy * dy).sqrt() - (r - thick / 2.0)).abs())
        .clamp(0.0, 1.0);
    if ring <= 0.0 {
        return 0.0;
    }
    let head = (t * std::f32::consts::TAU * 1.1).rem_euclid(std::f32::consts::TAU);
    let behind = (head - dy.atan2(dx)).rem_euclid(std::f32::consts::TAU) / std::f32::consts::TAU;
    let arc = if behind < 0.35 {
        1.0 - behind / 0.35
    } else {
        0.0
    };
    ring * (0.22 + 0.78 * arc)
}

/// White `white` over its shadow `dark`, `solid` (0..1) over the frame:
/// premultiplied, then straight alpha in display values.
fn pixel(white: f32, dark: f32, solid: f32) -> [u8; 4] {
    let (white, dark) = (white * 0.95 * solid, (dark * 2.2).min(0.85) * solid);
    let a = white + dark * (1.0 - white);
    if a <= 1.0 / 512.0 {
        return [0; 4];
    }
    let c = ((white / a).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
    [c, c, c, (a.clamp(0.0, 1.0) * 255.0 + 0.5) as u8]
}

/// The line for an output `height` high at `percent`, the spinner turned by
/// `t` (seconds), white with a soft dark shadow, `solid` (0..1) over the
/// frame ([`layout`] says where). Only the spinner's columns are painted
/// and blurred here; the rest comes from [`still`].
fn paint(
    height: u32,
    percent: u32,
    t: f32,
    right: bool,
    solid: f32,
) -> Option<(u32, u32, Vec<[u8; 4]>)> {
    let st = still(height, percent.min(100), right);
    let (w, h) = (st.w, st.h);
    // The spinner's columns, with room for its shadow to spread both ways
    // (the blur's two passes reach twice its radius).
    let (x0, x1) = (
        st.lead.saturating_sub(2 * st.blur),
        (st.lead + st.d + 2 * st.blur).min(w),
    );
    let sw = x1 - x0;
    let mut spin = vec![0.0f32; sw * h];
    for y in 0..h {
        for x in x0..x1 {
            spin[y * sw + x - x0] = spinner(&st, t, x, y);
        }
    }
    // The blur is linear and the two covers do not meet, so the spinner's
    // shadow adds to the words'.
    let spin_shadow = shadow(&spin, sw, h, st.blur);
    let px = (0..w * h)
        .map(|i| {
            let (x, y) = (i % w, i / w);
            let (mut white, mut dark) = (st.cover[i], st.shadow[i]);
            if (x0..x1).contains(&x) {
                let j = y * sw + x - x0;
                white = white.max(spin[j]);
                dark += spin_shadow[j];
            }
            pixel(white, dark, solid)
        })
        .collect();
    Some((w as u32, h as u32, px))
}

/// Seconds since the line first showed.
fn now() -> f32 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f32()
}

/// The number of the line's last show. Held while the line is published or
/// taken away, so that a fade that a newer show overtook can neither paint
/// over the newer line nor take it away.
static NUMBER: Mutex<u64> = Mutex::new(0);
/// The output's height the overlay last asked the line for.
static HEIGHT: AtomicU32 = AtomicU32::new(0);

fn number() -> std::sync::MutexGuard<'static, u64> {
    NUMBER.lock().unwrap_or_else(|e| e.into_inner())
}

/// The line at `percent`, painted here (on the caller's thread) for the
/// output last drawn on, so that the present only copies the pixels:
/// painting there took milliseconds out of every frame the spinner turned.
fn prepare(percent: u32, right: bool, solid: f32) -> crate::overlay::Painter {
    let t = now();
    let last = HEIGHT.load(Ordering::Relaxed);
    let painted = if last == 0 {
        None
    } else {
        paint(last, percent, t, right, solid).map(|p| (last, Arc::new(p)))
    };
    Arc::new(move |_, h| {
        HEIGHT.store(h, Ordering::Relaxed);
        match &painted {
            Some((at, p)) if *at == h => Some((p.0, p.1, p.2.clone())),
            _ => paint(h, percent, t, right, solid),
        }
    })
}

/// Shows `painter`'s line as a new show, in place of any other; its number.
fn begin(painter: crate::overlay::Painter, right: bool) -> u64 {
    let mut number = number();
    *number += 1;
    crate::overlay::show_loader_text(painter, right);
    *number
}

/// Shows `painter`'s line if show `number` is still the last; whether it did.
fn fade_step(number: u64, painter: crate::overlay::Painter, right: bool) -> bool {
    let last = self::number();
    let current = *last == number;
    if current {
        crate::overlay::show_loader_text(painter, right);
    }
    current
}

/// Takes the line away if show `number` is still the last; whether it did.
fn end(number: u64) -> bool {
    let last = self::number();
    let current = *last == number;
    if current {
        crate::overlay::hide_loader_text();
    }
    current
}

/// Shows `made` of `of`: bottom left while the title is `held`, else bottom
/// right. Called again for each turn of the spinner.
pub(crate) fn show(made: u64, of: u64, held: bool) {
    let percent = if of == 0 {
        100
    } else {
        (made.min(of) * 100 / of) as u32
    };
    begin(prepare(percent, !held, 1.0), !held);
}

/// How long 100% stays before the line fades, and how long the fade takes.
const DONE_FOR: Duration = Duration::from_millis(300);
const FADE_FOR: Duration = Duration::from_millis(500);

/// Shows 100% for a moment, then fades the line out (unless shown again).
/// Called once the title has its input back, so the fade never holds it.
pub(crate) fn finish(held: bool) {
    let right = !held;
    let number = begin(prepare(100, right, 1.0), right);
    let ended = std::thread::Builder::new()
        .name("larp-loader-fade".into())
        .spawn(move || {
            std::thread::sleep(DONE_FOR);
            let from = Instant::now();
            loop {
                let gone = from.elapsed().as_secs_f32() / FADE_FOR.as_secs_f32();
                if gone >= 1.0 {
                    end(number);
                    return;
                }
                // Eased out: quick at first, settling at nothing.
                let painter = prepare(100, right, (1.0 - gone) * (1.0 - gone));
                if !fade_step(number, painter, right) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(33));
            }
        });
    if ended.is_err() {
        end(number);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use larp_formats::gfx::font::{EM, Font, Glyph};
    use larp_formats::gfx::{Contour, Edge, Point};

    /// Gives the line a font in which every glyph it uses is a box a capital high.
    fn boxes() {
        let p = |x, y| Point { x, y };
        let (w, h) = (EM / 2, EM * 7 / 10);
        let corners = [p(w, -h), p(w, 0), p(0, 0), p(0, -h)];
        let glyph = Glyph {
            contours: vec![Contour {
                start: p(0, -h),
                edges: corners.map(Edge::Line).to_vec(),
            }],
            advance: EM * 6 / 10,
        };
        let glyphs = "Precompiling shaders, please wait Compiling (0123456789%)"
            .chars()
            .filter(|c| *c != ' ')
            .map(|c| (c, glyph.clone()))
            .collect();
        let _ = GAME_FONT.set(Font {
            ascent: EM * 9 / 10,
            descent: EM / 4,
            glyphs,
        });
    }

    /// The line as it was painted before [`Still`]: the spinner drawn over
    /// the whole picture, and the shadow blurred from both together.
    fn paint_whole(height: u32, percent: u32, t: f32, right: bool, solid: f32) -> Vec<[u8; 4]> {
        let st = layout(height, percent, right);
        let mut cover = st.cover.clone();
        for y in 0..st.h {
            for x in 0..st.w {
                let v = &mut cover[y * st.w + x];
                *v = v.max(spinner(&st, t, x, y));
            }
        }
        let dark = shadow(&cover, st.w, st.h, st.blur);
        cover
            .iter()
            .zip(&dark)
            .map(|(&white, &dark)| pixel(white, dark, solid))
            .collect()
    }

    #[test]
    fn painting_the_spinner_alone_over_the_still_parts_gives_the_whole_line() {
        boxes();
        let first = still(1440, 42, true);
        assert!(first.words, "the words are in");
        assert!(
            Arc::ptr_eq(&first, &still(1440, 42, true)),
            "made once for a percent"
        );
        assert!(
            !Arc::ptr_eq(&first, &still(1440, 43, true)),
            "made again for the next"
        );
        for (height, percent, t, right, solid) in [
            (1440, 0, 0.0, false, 1.0),
            (1440, 42, 0.37, false, 1.0),
            (2160, 100, 1.9, true, 1.0),
            (1080, 57, 3.3, true, 0.4),
            (720, 5, 0.8, false, 1.0),
        ] {
            let (w, h, px) = paint(height, percent, t, right, solid).unwrap();
            let whole = paint_whole(height, percent, t, right, solid);
            assert_eq!(px.len(), whole.len());
            assert!(
                px.iter().any(|p| p[3] > 128),
                "something shows at {height} {percent}%"
            );
            for (i, (a, b)) in px.iter().zip(&whole).enumerate() {
                let off = (0..4).map(|k| a[k].abs_diff(b[k])).max().unwrap();
                assert!(
                    off <= 1,
                    "{w}x{h} at {height} {percent}% t={t}: pixel {i} {a:?}, whole {b:?}"
                );
            }
        }
    }

    /// A painter whose one pixel's alpha is `mark`.
    fn marked(mark: u8) -> crate::overlay::Painter {
        Arc::new(move |_, _| Some((1, 1, vec![[0, 0, 0, mark]])))
    }

    /// The marks of the lines shown bottom left and bottom right.
    fn marks() -> [Option<u8>; 2] {
        crate::overlay::loader_text().map(|p| p.and_then(|p| p(1, 1)).map(|(_, _, px)| px[0][3]))
    }

    #[test]
    fn a_fade_that_a_newer_show_overtook_neither_paints_nor_hides() {
        let _one = crate::overlay::LOADER_TEXT_TESTS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // A batch ends bottom right; its fade paints its next step.
        let ended = begin(marked(1), true);
        let step = marked(2);
        // A new batch shows bottom left before that step is published.
        let newer = begin(marked(3), false);
        assert!(!fade_step(ended, step, true), "the old step is not shown");
        assert!(!end(ended), "the old fade does not hide");
        assert_eq!(marks(), [Some(3), None], "the newer line stays");
        // The newer batch's own fade still runs to the end.
        assert!(fade_step(newer, marked(4), false));
        assert_eq!(marks(), [Some(4), None]);
        assert!(end(newer));
        assert_eq!(marks(), [None, None]);
    }
}
