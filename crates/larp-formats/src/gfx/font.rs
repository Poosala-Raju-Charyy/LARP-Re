//! `DefineFont3` fonts: the outlines and advances of chosen characters.
//!
//! A `DefineFont3` glyph is a shape on a 1024 em in twips (20 to the unit),
//! y down with the baseline at 0, of quadratic curves and lines. Only the
//! glyphs asked for are read, so a font of thousands of glyphs costs little.

use std::collections::HashMap;

use super::{Contour, Edge, Point, u16_at, u32_at};

/// The tag code of `DefineFont3`.
pub(super) const DEFINE_FONT_3: u16 = 75;
/// A `DefineFont3` em in its own units: 1024 twips times 20.
pub const EM: i32 = 1024 * 20;

/// `DefineFont3` flags.
const HAS_LAYOUT: u8 = 0x80;
const WIDE_OFFSETS: u8 = 0x08;
const WIDE_CODES: u8 = 0x04;

/// One glyph: its outlines (in em units of [`EM`], y down, baseline 0) and
/// how far the pen moves after it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Glyph {
    pub contours: Vec<Contour>,
    pub advance: i32,
}

/// The glyphs of the characters asked for that the font has, and its
/// ascent and descent (em units, 0 without a layout).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Font {
    pub ascent: i32,
    pub descent: i32,
    pub glyphs: HashMap<char, Glyph>,
}

/// The font's name in a `DefineFont3` body.
pub(super) fn name(body: &[u8]) -> Option<&[u8]> {
    let len = usize::from(*body.get(4)?);
    let name = body.get(5..5 + len)?;
    Some(name.split(|&b| b == 0).next().unwrap_or(name))
}

/// The glyphs of `chars` in the `DefineFont3` body `body`; `None` when the
/// body is cut short or a wanted glyph's shape cannot be read.
pub(super) fn read(body: &[u8], chars: &str) -> Option<Font> {
    let flags = *body.get(2)?;
    let mut at = 5 + usize::from(*body.get(4)?);
    let count = usize::from(u16_at(body, at)?);
    at += 2;
    let table = at;
    let wide = flags & WIDE_OFFSETS != 0;
    let offset = |i: usize| -> Option<usize> {
        Some(if wide {
            u32_at(body, table + i * 4)? as usize
        } else {
            usize::from(u16_at(body, table + i * 2)?)
        })
    };
    let codes_at = table + offset(count)?;
    if flags & WIDE_CODES == 0 {
        return None;
    }
    let code = |i: usize| u16_at(body, codes_at + i * 2);
    let layout_at = codes_at + count * 2;
    let (ascent, descent) = if flags & HAS_LAYOUT != 0 {
        (
            i32::from(u16_at(body, layout_at)? as i16),
            i32::from(u16_at(body, layout_at + 2)? as i16),
        )
    } else {
        (0, 0)
    };
    let advance = |i: usize| -> i32 {
        if flags & HAS_LAYOUT == 0 {
            return 0;
        }
        u16_at(body, layout_at + 6 + i * 2).map_or(0, |v| i32::from(v as i16))
    };
    let mut glyphs = HashMap::new();
    for c in chars.chars() {
        if glyphs.contains_key(&c) {
            continue;
        }
        let Ok(wanted) = u16::try_from(u32::from(c)) else {
            continue;
        };
        let Some(i) = (0..count).find(|&i| code(i) == Some(wanted)) else {
            continue;
        };
        let start = table + offset(i)?;
        let contours = shape(body.get(start..)?)?;
        glyphs.insert(
            c,
            Glyph {
                contours,
                advance: advance(i),
            },
        );
    }
    Some(Font {
        ascent,
        descent,
        glyphs,
    })
}

/// Reads bits from the top of each byte down.
struct Reader<'a> {
    bytes: &'a [u8],
    bit: usize,
}

impl Reader<'_> {
    fn unsigned(&mut self, count: u32) -> Option<u32> {
        let mut value = 0u32;
        for _ in 0..count {
            let byte = *self.bytes.get(self.bit / 8)?;
            value = (value << 1) | u32::from((byte >> (7 - self.bit % 8)) & 1);
            self.bit += 1;
        }
        Some(value)
    }

    fn signed(&mut self, count: u32) -> Option<i32> {
        if count == 0 {
            return Some(0);
        }
        let value = self.unsigned(count)?;
        Some(if value & (1 << (count - 1)) != 0 {
            value as i32 - (1i32 << count)
        } else {
            value as i32
        })
    }
}

/// The contours of a glyph's `SHAPE`: style changes start contours, edges
/// extend them.
fn shape(bytes: &[u8]) -> Option<Vec<Contour>> {
    let mut r = Reader { bytes, bit: 0 };
    let fill_bits = r.unsigned(4)?;
    let line_bits = r.unsigned(4)?;
    let mut contours: Vec<Contour> = Vec::new();
    let mut at = Point { x: 0, y: 0 };
    loop {
        if r.unsigned(1)? == 0 {
            let flags = r.unsigned(5)?;
            if flags == 0 {
                break;
            }
            if flags & 1 != 0 {
                let bits = r.unsigned(5)?;
                at = Point {
                    x: r.signed(bits)?,
                    y: r.signed(bits)?,
                };
                contours.push(Contour {
                    start: at,
                    edges: Vec::new(),
                });
            }
            if flags & 2 != 0 {
                r.unsigned(fill_bits)?;
            }
            if flags & 4 != 0 {
                r.unsigned(fill_bits)?;
            }
            if flags & 8 != 0 {
                r.unsigned(line_bits)?;
            }
            if flags & 16 != 0 {
                // New styles: no glyph has them.
                return None;
            }
            continue;
        }
        if contours.is_empty() {
            contours.push(Contour {
                start: at,
                edges: Vec::new(),
            });
        }
        let straight = r.unsigned(1)? == 1;
        let bits = r.unsigned(4)? + 2;
        let edge = if straight {
            if r.unsigned(1)? == 1 {
                at = Point {
                    x: at.x + r.signed(bits)?,
                    y: at.y + r.signed(bits)?,
                };
            } else if r.unsigned(1)? == 1 {
                at.y += r.signed(bits)?;
            } else {
                at.x += r.signed(bits)?;
            }
            Edge::Line(at)
        } else {
            let control = Point {
                x: at.x + r.signed(bits)?,
                y: at.y + r.signed(bits)?,
            };
            at = Point {
                x: control.x + r.signed(bits)?,
                y: control.y + r.signed(bits)?,
            };
            Edge::Curve { control, to: at }
        };
        contours.last_mut()?.edges.push(edge);
    }
    contours.retain(|c| !c.edges.is_empty());
    Some(contours)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// Bits written from the top of each byte down.
    #[derive(Default)]
    struct Writer {
        bytes: Vec<u8>,
        bit: usize,
    }

    impl Writer {
        fn put(&mut self, value: i32, count: u32) {
            for i in (0..count).rev() {
                if self.bit.is_multiple_of(8) {
                    self.bytes.push(0);
                }
                if (value >> i) & 1 != 0 {
                    *self.bytes.last_mut().unwrap() |= 0x80 >> (self.bit % 8);
                }
                self.bit += 1;
            }
        }
    }

    /// A glyph: a move to (0, -100), a line right 50, a curve back.
    fn glyph() -> Vec<u8> {
        let mut w = Writer::default();
        w.put(1, 4); // fill bits
        w.put(0, 4); // line bits
        w.put(0, 1); // style change
        w.put(0b00011, 5); // fill 0 + move
        w.put(8, 5); // move bits
        w.put(0, 8);
        w.put(-100, 8);
        w.put(1, 1); // fill style 0 = 1
        w.put(1, 1); // edge
        w.put(1, 1); // straight
        w.put(6, 4); // 8 bits
        w.put(0, 1); // not general
        w.put(0, 1); // horizontal
        w.put(50, 8);
        w.put(1, 1); // edge
        w.put(0, 1); // curve
        w.put(6, 4); // 8 bits
        w.put(-25, 8);
        w.put(50, 8);
        w.put(-25, 8);
        w.put(50, 8);
        w.put(0, 6); // end
        w.bytes
    }

    /// A `DefineFont3` body named `test_font` with one glyph for `c`.
    pub(in crate::gfx) fn font(c: u16) -> Vec<u8> {
        let name = b"test_font\0";
        let mut b = vec![1, 0, HAS_LAYOUT | WIDE_CODES, 0, name.len() as u8];
        b.extend_from_slice(name);
        b.extend_from_slice(&1u16.to_le_bytes());
        let g = glyph();
        b.extend_from_slice(&4u16.to_le_bytes()); // glyph 0 after the two offsets
        b.extend_from_slice(&(4 + g.len() as u16).to_le_bytes()); // code table
        b.extend_from_slice(&g);
        b.extend_from_slice(&c.to_le_bytes());
        b.extend_from_slice(&900u16.to_le_bytes());
        b.extend_from_slice(&200u16.to_le_bytes());
        b.extend_from_slice(&0i16.to_le_bytes());
        b.extend_from_slice(&600i16.to_le_bytes());
        b
    }

    #[test]
    fn ascent_and_descent_are_signed() {
        let mut body = font(u16::from(b'A'));
        // Ascent, descent, leading and the one advance end the body.
        let at = body.len() - 8;
        body[at..at + 4].copy_from_slice(&[0xff, 0xff, 0xfe, 0xff]);
        let f = read(&body, "A").unwrap();
        assert_eq!((f.ascent, f.descent), (-1, -2));
    }

    #[test]
    fn a_wanted_glyph_is_read_with_its_outline_and_advance() {
        let body = font(u16::from(b'A'));
        assert_eq!(name(&body), Some(&b"test_font"[..]));
        let f = read(&body, "AB").unwrap();
        assert_eq!((f.ascent, f.descent), (900, 200));
        assert_eq!(f.glyphs.len(), 1);
        let a = &f.glyphs[&'A'];
        assert_eq!(a.advance, 600);
        assert_eq!(a.contours.len(), 1);
        let c = &a.contours[0];
        assert_eq!(c.start, Point { x: 0, y: -100 });
        assert_eq!(c.edges[0], Edge::Line(Point { x: 50, y: -100 }));
        assert_eq!(
            c.edges[1],
            Edge::Curve {
                control: Point { x: 25, y: -50 },
                to: Point { x: 0, y: 0 }
            }
        );
    }

    #[test]
    fn a_cut_body_is_refused() {
        let b = font(u16::from(b'A'));
        assert!(read(&b[..12], "A").is_none());
    }
}
