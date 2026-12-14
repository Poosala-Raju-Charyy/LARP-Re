//! The prompt icon sets embedded at build time (`assets/prompts`, whose
//! README is the folder contract): each file a drawing of one key, mouse
//! button or combination, read into twips once a set is chosen.

use std::collections::HashMap;
use std::ffi::OsStr;

use larp_formats::gfx::{Contour, Point};

use super::CELL_TWIPS;
use super::svg::{self, Fill};

include!(concat!(env!("OUT_DIR"), "/prompt_sets.rs"));

/// The name that asks for no set: the drawn white cap with the host's
/// lettering, which is also what is drawn when no set is asked for.
pub(crate) const CLASSIC: &str = "classic";
/// A file's units: 64 across one cell.
const UNITS_PER_CELL: f64 = 64.0;

/// One fill of a drawing, in twips.
#[derive(Debug)]
pub(crate) struct Layer {
    pub(crate) rgba: [u8; 4],
    pub(crate) contours: Vec<Contour>,
}

/// One file of a set: what the icon's first shape and its second become.
#[derive(Debug)]
pub(crate) struct Drawing {
    pub(crate) back: Layer,
    pub(crate) front: Layer,
}

/// A set's drawings, by file name without `.svg`.
#[derive(Debug)]
pub(crate) struct IconSet {
    pub(crate) name: &'static str,
    drawings: HashMap<&'static str, Drawing>,
}

impl IconSet {
    /// The set of `files`. The build script has read every file already, so
    /// one that does not read here is only warned of and left out.
    pub(crate) fn read(name: &'static str, files: &[(&'static str, &str)]) -> Self {
        let mut drawings = HashMap::new();
        for &(file, text) in files {
            match svg::parse(text) {
                Ok(icon) => {
                    drawings.insert(file, Drawing { back: twips(&icon.back), front: twips(&icon.front) });
                }
                Err(error) => tracing::warn!(set = name, file, %error, "prompts: icon file not read"),
            }
        }
        Self { name, drawings }
    }

    pub(crate) fn drawing(&self, file: &str) -> Option<&Drawing> {
        self.drawings.get(file)
    }
}

/// A fill in twips: 64 file units are one 1280-twip cell.
fn twips(fill: &Fill) -> Layer {
    let scale = f64::from(CELL_TWIPS) / UNITS_PER_CELL;
    // The build script checked the viewBox, so points are near one cell.
    #[expect(clippy::cast_possible_truncation, reason = "a position near one icon cell")]
    let point = |[x, y]: svg::SvgPoint| Point { x: (x * scale).round() as i32, y: (y * scale).round() as i32 };
    Layer { rgba: fill.rgba, contours: fill.contours.iter().map(|contour| contour.map(point)).collect() }
}

/// The set [`chosen`] picks from the build's sets, read.
pub(crate) fn read_chosen(asked: Option<&OsStr>) -> Option<IconSet> {
    let name = chosen(asked, SETS)?;
    let &(_, files) = SETS.iter().find(|&&(set, _)| set == name)?;
    Some(IconSet::read(name, files))
}

/// The set `asked` names (`LARP_PROMPT_ICONS`), `None` for classic. Unset,
/// empty or `classic` is classic; an unknown name is warned of and read as
/// unset.
pub(crate) fn chosen(
    asked: Option<&OsStr>,
    sets: &[(&'static str, &[(&'static str, &str)])],
) -> Option<&'static str> {
    let names: Vec<&'static str> = sets.iter().map(|&(set, _)| set).chain([CLASSIC]).collect();
    larp_core::switch::word_in("LARP_PROMPT_ICONS", asked, &names).filter(|&name| name != CLASSIC)
}

#[cfg(test)]
mod tests {
    use larp_formats::gfx::{Edge, Point};

    use super::{CLASSIC, IconSet, TEST_SET, chosen};

    #[test]
    fn sixty_four_units_are_one_cell_of_1280_twips() {
        let set = IconSet::read("test", TEST_SET);
        let key = set.drawing("key_f").expect("the test set has key_f");
        // The back is the whole cell, 0 to 64 units, drawn clockwise.
        assert_eq!(key.back.contours[0].start, Point { x: 0, y: 0 });
        assert_eq!(key.back.contours[0].edges[0], Edge::Line(Point { x: 1280, y: 0 }));
        assert_eq!(key.back.contours[0].edges[1], Edge::Line(Point { x: 1280, y: 1280 }));
        // 12.5 units are 250 twips.
        assert!(key.front.contours.iter().flat_map(|c| c.points()).any(|p| p == Point { x: 250, y: 250 }));
        assert_eq!(set.drawing("key_g").map(|_| ()), None);
    }

    #[test]
    fn a_path_of_many_straight_segments_is_drawn_whole() {
        // 600 segments around a circle, as a file with flattened curves has them.
        let mut d = String::from("M 54 32");
        for step in 1..600 {
            let angle = f64::from(step) * std::f64::consts::TAU / 600.0;
            d.push_str(&format!(" L {:.3} {:.3}", 32.0 + 22.0 * angle.cos(), 32.0 + 22.0 * angle.sin()));
        }
        d.push_str(" Z");
        let file = format!(
            "<svg viewBox=\"0 0 64 64\"><path id=\"back\" fill=\"#fff\" d=\"M0 0 L64 0 L64 64 Z\"/>\
             <path id=\"front\" fill=\"#000\" d=\"{d}\"/></svg>"
        );
        assert!(file.len() > 8000, "{}", file.len());
        let set = IconSet::read("many", &[("key_o", &file)]);
        let front = &set.drawing("key_o").expect("read").front;
        assert_eq!(front.contours[0].edges.len(), 600);
        let body = larp_formats::gfx::shape(1, front.rgba, &front.contours).expect("written whole");
        // What the shape adds to a movie: 1081 bytes when measured, under 2 a segment.
        let movie = super::super::fixtures::movie(&[1], &[], &[]);
        let replaced = larp_formats::gfx::Movie::parse(&movie).unwrap().replace_shapes(&[body]).unwrap();
        let grown = replaced.len() - movie.len();
        assert!((600..2400).contains(&grown), "{grown}");
    }

    #[test]
    fn classic_unless_a_set_of_the_build_is_asked_for() {
        let sets: &[(&str, &[(&str, &str)])] = &[("hud", &[])];
        let asked = |value: &'static str| Some(std::ffi::OsStr::new(value));
        assert_eq!(chosen(None, sets), None);
        assert_eq!(chosen(asked(" "), sets), None);
        assert_eq!(chosen(asked(" HUD "), sets), Some("hud"));
        assert_eq!(chosen(asked(CLASSIC), sets), None);
        assert_eq!(chosen(asked("neon"), sets), None, "unknown: classic");
        assert_eq!(chosen(asked("hud"), &[]), None);
    }
}
