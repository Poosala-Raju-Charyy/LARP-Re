//! The files of a prompt icon set (`assets/prompts/README.md`): SVG cut down
//! to what a prompt icon is, two solid paths named `back` and `front`. The
//! build script reads every file with this module too, so a file that breaks
//! the contract fails the build with the file's name.
//!
//! Only the path commands M, L, Q and Z (and their relative forms) are read.
//! Holes go by the even-odd rule: a contour inside an odd number of others is
//! a hole. Nothing here knows of the movie; the caller scales the points.

use larp_formats::gfx::{Contour, Edge};

/// A point in the file's units, y down.
pub(crate) type SvgPoint = [f64; 2];

/// The file names an icon set may have, without `.svg`.
// `allow`, not `expect`: the build script compiles this file too and uses it.
#[cfg_attr(not(test), allow(dead_code, reason = "the build script checks the names; the crate looks files up by name"))]
pub(crate) const FILE_NAMES: &[&str] = &[
    "key_a", "key_b", "key_c", "key_d", "key_e", "key_f", "key_g", "key_h", "key_i", "key_j",
    "key_k", "key_l", "key_m", "key_n", "key_o", "key_p", "key_q", "key_r", "key_s", "key_t",
    "key_u", "key_v", "key_w", "key_x", "key_y", "key_z", "key_0", "key_1", "key_2", "key_3",
    "key_4", "key_5", "key_6", "key_7", "key_8", "key_9", "key_f1", "key_f2", "key_f3", "key_f4",
    "key_f5", "key_f6", "key_f7", "key_f8", "key_f9", "key_f10", "key_f11", "key_f12",
    "key_shift", "key_ctrl", "key_alt", "key_caps", "key_tab", "key_esc", "key_space",
    "key_enter", "key_backspace", "key_up", "key_down", "key_left", "key_right", "key_pgup",
    "key_pgdn", "key_home", "key_end", "key_ins", "key_del", "key_comma", "key_period",
    "key_slash", "key_semicolon", "key_apostrophe", "key_bracketleft", "key_bracketright",
    "key_backslash", "key_minus", "key_equal", "key_grave", "mouse_left", "mouse_right",
    "mouse_middle", "mouse_4", "mouse_5", "mouse_move",
    "mouse_move_h", "mouse_move_v", "combo_wasd", "combo_arrows", "combo_ad", "combo_ws",
    "combo_qe", "combo_leftright", "combo_updown",
];

/// One path: its colour and its contours, outer ones clockwise on the screen
/// and holes the other way, as `gfx::shape` wants them.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Fill {
    pub(crate) rgba: [u8; 4],
    pub(crate) contours: Vec<Contour<SvgPoint>>,
}

/// An icon file: the size its `viewBox` gives, and its two paths.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Icon {
    pub(crate) size: [f64; 2],
    pub(crate) back: Fill,
    pub(crate) front: Fill,
}

/// Elements that draw something this reader would leave out.
const DRAWING_ELEMENTS: &[&str] = &[
    "rect", "circle", "ellipse", "line", "polyline", "polygon", "text", "tspan", "image", "use",
];

/// Reads an icon file.
pub(crate) fn parse(text: &str) -> Result<Icon, String> {
    let mut size = None;
    let (mut back, mut front) = (None, None);
    for element in elements(text)? {
        if element.attribute("transform").is_some() {
            return Err(format!("<{}> has a transform; apply it to the points", element.name));
        }
        match element.name {
            "svg" => size = Some(view_box(&element)?),
            "path" => {
                let id = element.attribute("id").unwrap_or_default();
                let slot = match id {
                    "back" => &mut back,
                    "front" => &mut front,
                    _ => return Err(format!("a path with id `{id}`: only `back` and `front`")),
                };
                if slot.is_some() {
                    return Err(format!("two paths with id `{id}`"));
                }
                *slot = Some(fill(&element).map_err(|e| format!("path `{id}`: {e}"))?);
            }
            name if DRAWING_ELEMENTS.contains(&name) => {
                return Err(format!("<{name}>: only the two paths are drawn"));
            }
            _ => {}
        }
    }
    Ok(Icon {
        size: size.ok_or("no <svg> with a viewBox")?,
        back: back.ok_or("no path with id `back`")?,
        front: front.ok_or("no path with id `front`")?,
    })
}

/// A start tag: its name and its attributes as written.
struct Element<'a> {
    name: &'a str,
    attributes: Vec<(&'a str, &'a str)>,
}

impl<'a> Element<'a> {
    fn attribute(&self, name: &str) -> Option<&'a str> {
        self.attributes
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| *value)
    }
}

/// The start tags of `text`, past comments, declarations and end tags.
fn elements(text: &str) -> Result<Vec<Element<'_>>, String> {
    let mut found = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find('<') {
        rest = &rest[at..];
        let skip_to = |end: &str| rest.find(end).map(|i| i + end.len());
        let skipped = if rest.starts_with("<!--") {
            skip_to("-->")
        } else if rest.starts_with("<?") {
            skip_to("?>")
        } else if rest.starts_with("<!") || rest.starts_with("</") {
            skip_to(">")
        } else {
            None
        };
        if let Some(end) = skipped {
            rest = &rest[end..];
            continue;
        }
        let end = tag_end(rest).ok_or("a tag that does not end")?;
        found.push(element(rest[1..end].trim_end_matches('/'))?);
        rest = &rest[end + 1..];
    }
    Ok(found)
}

/// Where the `>` of the tag at the start of `text` is, past quoted values.
fn tag_end(text: &str) -> Option<usize> {
    let mut quote = None;
    for (i, c) in text.char_indices() {
        match (quote, c) {
            (None, '"' | '\'') => quote = Some(c),
            (Some(q), _) if c == q => quote = None,
            (None, '>') => return Some(i),
            _ => {}
        }
    }
    None
}

/// A start tag's inside: a name, then `name="value"` pairs.
fn element(inside: &str) -> Result<Element<'_>, String> {
    let inside = inside.trim();
    let name_end = inside.find(char::is_whitespace).unwrap_or(inside.len());
    let (name, mut rest) = inside.split_at(name_end);
    let mut attributes = Vec::new();
    loop {
        rest = rest.trim_start();
        if rest.is_empty() {
            break;
        }
        let (key, after) = rest
            .split_once('=')
            .ok_or_else(|| format!("<{name}>: an attribute without a value"))?;
        let after = after.trim_start();
        let quote = after
            .chars()
            .next()
            .filter(|c| matches!(c, '"' | '\''))
            .ok_or_else(|| format!("<{name}>: an attribute value without quotes"))?;
        let value_end = after[1..]
            .find(quote)
            .ok_or_else(|| format!("<{name}>: an attribute value that does not end"))?;
        attributes.push((key.trim(), &after[1..=value_end]));
        rest = &after[value_end + 2..];
    }
    Ok(Element { name, attributes })
}

/// The width and height of `<svg>`'s viewBox, which must start at 0 0.
fn view_box(svg: &Element) -> Result<[f64; 2], String> {
    let text = svg.attribute("viewBox").ok_or("<svg> has no viewBox")?;
    match numbers(text)?.as_slice() {
        [x, y, width, height] if *x == 0.0 && *y == 0.0 && *width > 0.0 && *height > 0.0 => {
            Ok([*width, *height])
        }
        _ => Err(format!("viewBox `{text}`: it must be `0 0 width height`")),
    }
}

/// A path element's fill: its colour and its outline.
fn fill(path: &Element) -> Result<Fill, String> {
    // A `style` attribute's declarations count as attributes of their own.
    let style: Vec<(&str, &str)> = path
        .attribute("style")
        .unwrap_or_default()
        .split(';')
        .filter_map(|declaration| {
            let (key, value) = declaration.split_once(':')?;
            Some((key.trim(), value.trim()))
        })
        .collect();
    let property = |name: &str| {
        style
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| *value)
            .or_else(|| path.attribute(name))
    };
    if property("stroke").is_some_and(|stroke| stroke != "none") {
        return Err("it has a stroke; convert the stroke to a fill".to_owned());
    }
    if property("fill-rule").is_some_and(|rule| rule != "evenodd") {
        return Err("fill-rule must be evenodd".to_owned());
    }
    let mut rgba = colour(property("fill").ok_or("no fill")?)?;
    for opacity in ["fill-opacity", "opacity"].into_iter().filter_map(property) {
        let share: f64 = opacity
            .parse()
            .ok()
            .filter(|share| (0.0..=1.0).contains(share))
            .ok_or_else(|| format!("opacity `{opacity}` is not between 0 and 1"))?;
        // A share of 0 to 1 of a byte, so the conversion keeps the value.
        rgba[3] = (f64::from(rgba[3]) * share).round() as u8;
    }
    let contours = path_data(path.attribute("d").ok_or("no d")?)?;
    Ok(Fill {
        rgba,
        contours: even_odd(contours),
    })
}

/// `#rgb`, `#rrggbb`, `black` or `white`, opaque.
fn colour(text: &str) -> Result<[u8; 4], String> {
    let bad = || format!("fill `{text}`: give it as #rrggbb");
    let hex = match text {
        "black" => "000000".to_owned(),
        "white" => "ffffff".to_owned(),
        _ => match text.strip_prefix('#').ok_or_else(bad)? {
            short if short.len() == 3 => short.chars().flat_map(|c| [c, c]).collect(),
            long if long.len() == 6 => long.to_owned(),
            _ => return Err(bad()),
        },
    };
    let byte = |at: usize| u8::from_str_radix(hex.get(at..at + 2).ok_or_else(bad)?, 16).map_err(|_| bad());
    Ok([byte(0)?, byte(2)?, byte(4)?, 0xFF])
}

/// The numbers of `text`, separated by spaces or commas.
fn numbers(text: &str) -> Result<Vec<f64>, String> {
    let mut reader = Reader { text, at: 0 };
    let mut found = Vec::new();
    while reader.more() {
        found.push(reader.number()?);
    }
    Ok(found)
}

/// Reads path data and numbers.
struct Reader<'a> {
    text: &'a str,
    at: usize,
}

impl Reader<'_> {
    fn skip_separators(&mut self) {
        let rest = &self.text[self.at..];
        let trimmed = rest.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == ',');
        self.at += rest.len() - trimmed.len();
    }

    /// Whether anything but separators is left.
    fn more(&mut self) -> bool {
        self.skip_separators();
        self.at < self.text.len()
    }

    fn peek(&mut self) -> Option<char> {
        self.skip_separators();
        self.text[self.at..].chars().next()
    }

    /// A number as SVG writes them: a sign, digits with at most one point,
    /// and an exponent; `1.5.5` is two numbers and `-1-2` too.
    fn number(&mut self) -> Result<f64, String> {
        self.skip_separators();
        let bytes = self.text.as_bytes();
        let start = self.at;
        let mut at = start;
        let digits = |at: &mut usize| {
            let from = *at;
            while bytes.get(*at).is_some_and(u8::is_ascii_digit) {
                *at += 1;
            }
            *at > from
        };
        if matches!(bytes.get(at), Some(b'+' | b'-')) {
            at += 1;
        }
        let mut any = digits(&mut at);
        if bytes.get(at) == Some(&b'.') {
            at += 1;
            any |= digits(&mut at);
        }
        if any && matches!(bytes.get(at), Some(b'e' | b'E')) {
            let mut exponent = at + 1;
            if matches!(bytes.get(exponent), Some(b'+' | b'-')) {
                exponent += 1;
            }
            if digits(&mut exponent) {
                at = exponent;
            }
        }
        let text = &self.text[start..at];
        let value = text
            .parse()
            .ok()
            .filter(|_| any)
            .filter(|value: &f64| value.is_finite())
            .ok_or_else(|| format!("a number expected at `{}`", self.rest()))?;
        self.at = at;
        Ok(value)
    }

    fn point(&mut self) -> Result<SvgPoint, String> {
        Ok([self.number()?, self.number()?])
    }

    /// What is left, shortened, for an error.
    fn rest(&self) -> String {
        self.text[self.at..].chars().take(12).collect()
    }
}

/// The contours of a path's `d`, each closed.
fn path_data(d: &str) -> Result<Vec<Contour<SvgPoint>>, String> {
    let mut reader = Reader { text: d, at: 0 };
    let mut contours: Vec<Contour<SvgPoint>> = Vec::new();
    let mut open: Option<Contour<SvgPoint>> = None;
    let mut pen = [0.0, 0.0];
    let mut command = None;
    let close = |open: &mut Option<Contour<SvgPoint>>, contours: &mut Vec<Contour<SvgPoint>>| {
        if let Some(mut contour) = open.take().filter(|contour| !contour.edges.is_empty()) {
            if contour.edges.last().map(|edge| edge.points()[1]) != Some(contour.start) {
                contour.edges.push(Edge::Line(contour.start));
            }
            contours.push(contour);
        }
    };
    while let Some(next) = reader.peek() {
        if next.is_ascii_alphabetic() {
            reader.at += 1;
            if !"MmLlQqZz".contains(next) {
                return Err(format!(
                    "path command `{next}`: only M, L, Q and Z (convert curves to quadratics or lines)"
                ));
            }
            command = Some(next);
        }
        let relative = command.is_some_and(|c| c.is_ascii_lowercase());
        let from = if relative { pen } else { [0.0, 0.0] };
        let at = |[x, y]: SvgPoint| [from[0] + x, from[1] + y];
        match command.ok_or_else(|| format!("path data starts with `{}`", reader.rest()))? {
            'M' | 'm' => {
                close(&mut open, &mut contours);
                pen = at(reader.point()?);
                open = Some(Contour { start: pen, edges: Vec::new() });
                // Pairs after a move are lines.
                command = Some(if relative { 'l' } else { 'L' });
            }
            'L' | 'l' => {
                let to = at(reader.point()?);
                open.get_or_insert(Contour { start: pen, edges: Vec::new() })
                    .edges
                    .push(Edge::Line(to));
                pen = to;
            }
            'Q' | 'q' => {
                let control = at(reader.point()?);
                let to = at(reader.point()?);
                open.get_or_insert(Contour { start: pen, edges: Vec::new() })
                    .edges
                    .push(Edge::Curve { control, to });
                pen = to;
            }
            _ => {
                // Z: the pen goes back to the contour's start.
                if let Some(contour) = &open {
                    pen = contour.start;
                }
                close(&mut open, &mut contours);
                command = None;
                if reader.peek().is_some_and(|c| !c.is_ascii_alphabetic()) {
                    return Err(format!("numbers after Z at `{}`", reader.rest()));
                }
            }
        }
    }
    close(&mut open, &mut contours);
    Ok(contours)
}

/// A contour as a polygon, each curve as a few lines.
fn polygon(contour: &Contour<SvgPoint>) -> Vec<SvgPoint> {
    const STEPS: u32 = 8;
    let mut points = vec![contour.start];
    let mut from = contour.start;
    for edge in &contour.edges {
        match *edge {
            Edge::Line(to) => points.push(to),
            Edge::Curve { control, to } => {
                for step in 1..=STEPS {
                    let t = f64::from(step) / f64::from(STEPS);
                    let along = |axis: usize| {
                        (1.0 - t) * (1.0 - t) * from[axis]
                            + 2.0 * (1.0 - t) * t * control[axis]
                            + t * t * to[axis]
                    };
                    points.push([along(0), along(1)]);
                }
            }
        }
        from = edge.points()[1];
    }
    points
}

/// Twice the polygon's area, positive when it runs clockwise on the screen
/// (y down).
fn clockwise_area(points: &[SvgPoint]) -> f64 {
    points
        .iter()
        .zip(points.iter().cycle().skip(1))
        .map(|(a, b)| a[0] * b[1] - b[0] * a[1])
        .sum()
}

/// Whether `point` is inside `polygon`, by the even-odd rule.
fn inside(point: SvgPoint, polygon: &[SvgPoint]) -> bool {
    let mut odd = false;
    for (a, b) in polygon.iter().zip(polygon.iter().cycle().skip(1)) {
        if (a[1] > point[1]) != (b[1] > point[1]) {
            let x = a[0] + (point[1] - a[1]) / (b[1] - a[1]) * (b[0] - a[0]);
            if point[0] < x {
                odd = !odd;
            }
        }
    }
    odd
}

/// The contour the other way round.
fn reversed(contour: &Contour<SvgPoint>) -> Contour<SvgPoint> {
    let mut ends = vec![contour.start];
    ends.extend(contour.edges.iter().map(|edge| edge.points()[1]));
    let edges = contour
        .edges
        .iter()
        .enumerate()
        .rev()
        .map(|(i, edge)| match *edge {
            Edge::Line(_) => Edge::Line(ends[i]),
            Edge::Curve { control, .. } => Edge::Curve { control, to: ends[i] },
        })
        .collect();
    Contour { start: ends[ends.len() - 1], edges }
}

/// `contours` with each one inside an even number of others clockwise and
/// each inside an odd number the other way: the even-odd rule's fill as
/// `gfx::shape` draws it.
fn even_odd(contours: Vec<Contour<SvgPoint>>) -> Vec<Contour<SvgPoint>> {
    let polygons: Vec<Vec<SvgPoint>> = contours.iter().map(polygon).collect();
    contours
        .into_iter()
        .enumerate()
        .map(|(i, contour)| {
            let depth = polygons
                .iter()
                .enumerate()
                .filter(|&(j, other)| j != i && inside(contour.start, other))
                .count();
            let clockwise = clockwise_area(&polygons[i]) > 0.0;
            if clockwise == (depth % 2 == 0) { contour } else { reversed(&contour) }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use larp_formats::gfx::{Contour, Edge};

    use super::{SvgPoint, clockwise_area, even_odd, numbers, parse, path_data, polygon};

    fn lines(start: SvgPoint, to: &[SvgPoint]) -> Contour<SvgPoint> {
        Contour { start, edges: to.iter().map(|&to| Edge::Line(to)).collect() }
    }

    fn file(back: &str, front: &str) -> String {
        format!(
            "<?xml version=\"1.0\"?>\n<!-- made by hand -->\n<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 64 64\">\
             <title>a</title><path id=\"back\" fill=\"#fff\" fill-rule=\"evenodd\" d=\"{back}\"/>\
             <path id='front' style='fill:#102030;fill-opacity:0.5' d='{front}'/></svg>"
        )
    }

    #[test]
    fn absolute_and_relative_commands_give_the_same_contour() {
        let absolute = path_data("M 10 10 L 20 10 Q 30 10 30 20 L 10 20 Z").unwrap();
        let relative = path_data("m10,10 l10,0 q10,0 10,10 l-20,0 z").unwrap();
        let expected = Contour {
            start: [10.0, 10.0],
            edges: vec![
                Edge::Line([20.0, 10.0]),
                Edge::Curve { control: [30.0, 10.0], to: [30.0, 20.0] },
                Edge::Line([10.0, 20.0]),
                Edge::Line([10.0, 10.0]),
            ],
        };
        assert_eq!(absolute, relative);
        assert_eq!(absolute, [expected]);
    }

    #[test]
    fn pairs_after_a_move_are_lines_and_numbers_may_run_together() {
        assert_eq!(
            path_data("M0 0 10 0 10-10.5.5 0z").unwrap(),
            [lines([0.0, 0.0], &[[10.0, 0.0], [10.0, -10.5], [0.5, 0.0], [0.0, 0.0]])]
        );
        assert_eq!(path_data("m1 1 2 0 0 2z").unwrap()[0].edges[1], Edge::Line([3.0, 3.0]));
        assert_eq!(numbers("1e2,-3E-1 +.5").unwrap(), [100.0, -0.3, 0.5]);
    }

    #[test]
    fn an_unclosed_contour_is_closed_and_a_second_move_starts_another() {
        let contours = path_data("M0 0 L4 0 L4 4 M10 10 L14 10 L14 14 Z").unwrap();
        assert_eq!(contours.len(), 2);
        assert_eq!(contours[0].edges.last(), Some(&Edge::Line([0.0, 0.0])));
        assert_eq!(contours[1].start, [10.0, 10.0]);
        // After Z, a relative move is from the contour's start.
        let after_z = path_data("m10 10 l4 0 l0 4 z m1 1 l1 0 l0 1 z").unwrap();
        assert_eq!(after_z[1].start, [11.0, 11.0]);
    }

    #[test]
    fn commands_other_than_m_l_q_z_are_refused_by_name() {
        for (d, command) in [("M0 0 C1 1 2 2 3 3Z", 'C'), ("M0 0 H4 V4Z", 'H'), ("M0 0 A1 1 0 0 1 4 4", 'A'), ("M0 0 t4 4", 't')] {
            let error = path_data(d).unwrap_err();
            assert!(error.contains(&format!("`{command}`")), "{d}: {error}");
        }
        assert!(path_data("10 10 L 4 4").unwrap_err().contains("starts with"));
        assert!(path_data("M0 0 L4").unwrap_err().contains("number expected"));
        assert!(path_data("M0 0 L4 4 Z 5").unwrap_err().contains("after Z"));
    }

    #[test]
    fn holes_run_against_their_outline_whatever_way_they_were_drawn() {
        // A square with a square hole and an island in the hole, all drawn
        // the same way round (anticlockwise on the screen).
        let square = |low: f64, high: f64| lines([low, low], &[[low, high], [high, high], [high, low], [low, low]]);
        let contours = even_odd(vec![square(0.0, 60.0), square(10.0, 50.0), square(20.0, 40.0)]);
        let ways: Vec<bool> = contours.iter().map(|c| clockwise_area(&polygon(c)) > 0.0).collect();
        assert_eq!(ways, [true, false, true]);
        // The outline, turned, goes through the same corners backwards.
        assert_eq!(contours[0].start, [0.0, 0.0]);
        assert_eq!(contours[0].edges, [[60.0, 0.0], [60.0, 60.0], [0.0, 60.0], [0.0, 0.0]].map(Edge::Line));
        assert_eq!(contours[1], square(10.0, 50.0));
    }

    #[test]
    fn a_reversed_curve_keeps_its_control() {
        let leaf = Contour {
            start: [0.0, 0.0],
            edges: vec![Edge::Curve { control: [0.0, 10.0], to: [10.0, 10.0] }, Edge::Line([0.0, 0.0])],
        };
        // Anticlockwise on the screen as given (down, then right), so it is turned.
        let turned = even_odd(vec![leaf]);
        assert_eq!(
            turned[0],
            Contour {
                start: [0.0, 0.0],
                edges: vec![Edge::Line([10.0, 10.0]), Edge::Curve { control: [0.0, 10.0], to: [0.0, 0.0] }],
            }
        );
    }

    #[test]
    fn a_file_gives_its_size_and_both_fills() {
        let error = parse(&file("M0 0 H4", "")).unwrap_err();
        assert!(error.contains("path `back`: path command `H`"), "{error}");
        let icon = parse(&file("M0 0 L64 0 L64 64 L0 64 Z", "M20 20 l0 10 l10 0 z")).unwrap();
        assert_eq!(icon.size, [64.0, 64.0]);
        assert_eq!(icon.back.rgba, [0xFF; 4]);
        assert_eq!(icon.front.rgba, [0x10, 0x20, 0x30, 0x80]);
        assert_eq!(icon.front.contours.len(), 1);
    }

    #[test]
    fn a_file_outside_the_contract_says_why() {
        let good = file("M0 0 L1 0 L1 1 Z", "M0 0 L1 0 L1 1 Z");
        let cases = [
            (good.replace("viewBox=\"0 0 64 64\"", ""), "no viewBox"),
            (good.replace("0 0 64 64", "8 0 64 64"), "0 0 width height"),
            (good.replace("id='front'", "id='label'"), "only `back` and `front`"),
            (good.replace("id='front'", "id='back'"), "two paths with id `back`"),
            (good.replace("<title>a</title>", "<rect width='4' height='4'/>"), "<rect>"),
            (good.replace("<title>a</title>", "<g transform='scale(2)'>"), "transform"),
            (good.replace("fill=\"#fff\"", "fill=\"url(#g)\""), "#rrggbb"),
            (good.replace("fill=\"#fff\"", ""), "no fill"),
            (good.replace("evenodd", "nonzero"), "evenodd"),
            (good.replace("fill-opacity:0.5", "stroke:#000"), "stroke"),
            (good.replace("<path id='front'", "<!-- <path id='front'").replace("/></svg>", "/> --></svg>"), "no path with id `front`"),
        ];
        for (text, why) in cases {
            let error = parse(&text).unwrap_err();
            assert!(error.contains(why), "{why}: {error}");
        }
    }
}
