//! Minimal BDF (Glyph Bitmap Distribution Format) reader for hand-drawn bitmap fonts.
use std::collections::HashMap;

pub struct Glyph {
    pub dwidth: i32,
    pub w: i32,
    pub h: i32,
    pub xoff: i32,
    pub yoff: i32,
    /// One row per entry, MSB = leftmost pixel.
    pub rows: Vec<u64>,
}

impl Glyph {
    pub fn on(&self, x: i32, y: i32) -> bool {
        self.rows[y as usize] >> (63 - x) & 1 == 1
    }
}

pub struct Bdf {
    pub ascent: i32,
    pub descent: i32,
    glyphs: HashMap<char, Glyph>,
}

impl Bdf {
    pub fn parse(src: &str) -> Result<Self, String> {
        let mut ascent = 0;
        let mut descent = 0;
        let mut glyphs = HashMap::new();
        let mut lines = src.lines();
        let num = |s: Option<&str>| s.and_then(|v| v.parse::<i32>().ok()).ok_or_else(|| "BDF 数字格式错误".to_string());
        while let Some(line) = lines.next() {
            let mut it = line.split_whitespace();
            match it.next() {
                Some("FONT_ASCENT") => ascent = num(it.next())?,
                Some("FONT_DESCENT") => descent = num(it.next())?,
                Some("STARTCHAR") => {
                    let (mut enc, mut dw, mut bbx) = (-1, 0, (0, 0, 0, 0));
                    let mut rows = Vec::new();
                    while let Some(l) = lines.next() {
                        let mut f = l.split_whitespace();
                        match f.next() {
                            Some("ENCODING") => enc = num(f.next())?,
                            Some("DWIDTH") => dw = num(f.next())?,
                            Some("BBX") => bbx = (num(f.next())?, num(f.next())?, num(f.next())?, num(f.next())?),
                            Some("BITMAP") => {
                                for _ in 0..bbx.1 {
                                    let hex = lines.next().ok_or("BDF 位图不完整")?.trim();
                                    let v = u64::from_str_radix(hex, 16).map_err(|e| e.to_string())?;
                                    rows.push(v << (64 - 4 * hex.len() as u32));
                                }
                            }
                            Some("ENDCHAR") => break,
                            _ => {}
                        }
                    }
                    if let Some(c) = u32::try_from(enc).ok().and_then(char::from_u32) {
                        glyphs.insert(c, Glyph { dwidth: dw, w: bbx.0, h: bbx.1, xoff: bbx.2, yoff: bbx.3, rows });
                    }
                }
                _ => {}
            }
        }
        if glyphs.is_empty() {
            return Err("BDF 里没有字形".into());
        }
        Ok(Self { ascent, descent, glyphs })
    }

    pub fn glyph(&self, c: char) -> Option<&Glyph> {
        self.glyphs.get(&c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_terminus() {
        let f = Bdf::parse(include_str!("../assets/fonts/ter-u20b.bdf")).unwrap();
        assert_eq!(f.ascent + f.descent, 20);
        let a = f.glyph('A').unwrap();
        assert_eq!(a.dwidth, 10);
        assert!((0..a.h).any(|y| (0..a.w).any(|x| a.on(x, y))));
        assert!(f.glyph('会').is_none());
    }
}
