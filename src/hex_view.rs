//! Read-only byte inspection with aligned numeric columns for the visible rows.
use anyhow::{Context, Result};
use crossterm::event::KeyCode;
use mdcat::binary::printable;
use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::Path,
};

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Hex,
    Unsigned,
    Signed,
    Float,
}

struct Format {
    kind: Kind,
    size: usize,
    big: bool,
}
impl Format {
    fn label(&self) -> String {
        let prefix = match self.kind {
            Kind::Hex => return String::new(),
            Kind::Unsigned => "uint",
            Kind::Signed => "int",
            Kind::Float => "float",
        };
        let order = if self.size == 1 {
            ""
        } else if self.big {
            " BE"
        } else {
            " LE"
        };
        format!("{prefix}{}{order}", self.size * 8)
    }

    // Fixed widths keep groups aligned while scrolling through different values.
    fn value_width(&self) -> usize {
        let index = self.size.trailing_zeros() as usize;
        match self.kind {
            Kind::Hex => 0,
            Kind::Unsigned => [3, 5, 10, 20][index],
            Kind::Signed => [4, 6, 11, 20][index],
            Kind::Float => [0, 16, 16, 24][index],
        }
    }

    fn decode(&self, bytes: &[u8]) -> Option<String> {
        let bytes = bytes.get(..self.size)?;
        let mut bits = 0u64;
        for (i, &byte) in bytes.iter().enumerate() {
            let shift = if self.big { self.size - 1 - i } else { i };
            bits |= u64::from(byte) << (shift * 8);
        }
        Some(match self.kind {
            Kind::Hex => return None,
            Kind::Unsigned => bits.to_string(),
            Kind::Signed => {
                let shift = 64 - self.size * 8;
                (((bits << shift) as i64) >> shift).to_string()
            }
            Kind::Float => {
                let value = match self.size {
                    2 => half::f16::from_bits(bits as u16).to_f64(),
                    4 => f64::from(f32::from_bits(bits as u32)),
                    8 => f64::from_bits(bits),
                    _ => return None,
                };
                let fixed = format!("{value:.4}");
                if fixed.len() > self.value_width() {
                    format!("{value:.4e}")
                } else {
                    fixed
                }
            }
        })
    }
}

pub struct HexView {
    file: File,
    base: usize,
    len: usize,
    digits: usize,
    cols: usize,
    rows: usize,
    top: usize,
    cursor: usize,
    format: Format,
    jump: Option<String>,
    cached: Vec<u8>,
    start: usize,
}

impl HexView {
    pub fn open(path: &Path) -> Result<Self> {
        let file = File::open(path)?;
        let len = usize::try_from(file.metadata()?.len())?;
        Self::range(file, 0, len)
    }

    pub fn range(file: File, base: usize, len: usize) -> Result<Self> {
        let end = base.checked_add(len).context("Byte range overflow")?;
        anyhow::ensure!(end as u64 <= file.metadata()?.len(), "Truncated byte range");
        Ok(Self {
            file,
            base,
            len,
            digits: format!("{:08X}", len.saturating_sub(1)).len(),
            cols: 16,
            rows: 1,
            top: 0,
            cursor: 0,
            format: Format {
                kind: Kind::Hex,
                size: 1,
                big: false,
            },
            jump: None,
            cached: Vec::new(),
            start: 0,
        })
    }

    pub fn position(&self) -> String {
        format!("0x{:X} / {} B", self.cursor, self.len)
    }
    pub fn footer(&self) -> &'static str {
        if self.jump.is_some() {
            " Enter: jump · Esc: cancel "
        } else {
            " x/u/i/f: type · 1/2/4/8: bytes · e: endian · g: offset · q: back "
        }
    }
    pub fn editing(&self) -> bool {
        self.jump.is_some()
    }

    fn reveal(&mut self) {
        self.cursor = self.cursor.min(self.len.saturating_sub(1));
        let row = self.cursor / self.cols;
        let last = self.max_scroll();
        self.top = self
            .top
            .min(row)
            .max((row + 1).saturating_sub(self.rows))
            .min(last);
    }

    pub fn resize(&mut self, width: usize, height: usize) -> bool {
        let label = self.format.label();
        let cols = [32, 16, 8, 4, 2, 1]
            .into_iter()
            .find(|&n| {
                let mut end = self.hex_x(n - 1) + 4 + n.max(5);
                if self.format.kind != Kind::Hex {
                    let values = (n / self.format.size) * (self.format.value_width() + 1);
                    end += 2 + label.len().max(values.saturating_sub(1));
                }
                n >= self.format.size && end <= width
            })
            .unwrap_or(self.format.size);
        let rows = height.saturating_sub(1).max(1);
        if (cols, rows) == (self.cols, self.rows) {
            return false;
        }
        self.top = self.top * self.cols / cols;
        self.cols = cols;
        self.rows = rows;
        self.reveal();
        true
    }

    pub fn wheel(&mut self, steps: impl Iterator<Item = isize>) {
        let mut top = self.top;
        for step in steps {
            top = top.saturating_add_signed(step * 3).min(self.max_scroll());
        }
        self.scroll_to(top);
    }

    pub fn max_scroll(&self) -> usize {
        self.len.div_ceil(self.cols).saturating_sub(self.rows)
    }

    pub fn scrollbar(&self) -> (usize, usize, usize) {
        (self.top, self.max_scroll(), self.rows)
    }

    pub fn scroll_to(&mut self, top: usize) {
        self.top = top.min(self.max_scroll());
        let col = self.cursor % self.cols;
        self.cursor =
            (self.cursor / self.cols).clamp(self.top, self.top + self.rows - 1) * self.cols + col;
        self.reveal();
    }

    fn hex_x(&self, col: usize) -> usize {
        self.digits + 2 + 2 * col + col / self.format.size + col / 8
    }
    fn ascii_x(&self) -> usize {
        self.hex_x(self.cols - 1) + 4
    }

    fn values_x(&self) -> usize {
        self.ascii_x() + self.cols.max(5) + 2
    }

    pub fn click(&mut self, x: usize, y: usize) {
        let Some(row) = y.checked_sub(1) else { return };
        if row >= self.rows {
            return;
        }
        if self.format.kind != Kind::Hex && x >= self.values_x() {
            let group = (x - self.values_x()) / (self.format.value_width() + 1);
            let col = group * self.format.size;
            let at = (self.top + row) * self.cols + col;
            if col < self.cols && at < self.len {
                self.cursor = at;
                self.jump = None;
            }
            return;
        }
        for col in 0..self.cols {
            let byte = (self.top + row) * self.cols + col;
            if byte < self.len
                && ((self.hex_x(col)..self.hex_x(col) + 2).contains(&x)
                    || x == self.ascii_x() + col)
            {
                self.cursor = byte;
                self.jump = None;
                return;
            }
        }
    }

    pub fn key(&mut self, key: KeyCode) {
        if let Some(input) = &mut self.jump {
            match key {
                KeyCode::Esc => self.jump = None,
                KeyCode::Backspace => {
                    input.pop();
                }
                KeyCode::Char(c) if c.is_ascii_hexdigit() && input.len() < 16 => input.push(c),
                KeyCode::Enter => {
                    if let Ok(offset) = usize::from_str_radix(input, 16) {
                        if offset < self.len {
                            self.cursor = offset;
                            self.jump = None;
                            self.reveal();
                        }
                    }
                }
                _ => (),
            }
            return;
        }
        let page = self.cols * self.rows;
        match key {
            KeyCode::Left | KeyCode::Char('h') => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right | KeyCode::Char('l') => self.cursor = self.cursor.saturating_add(1),
            KeyCode::Up | KeyCode::Char('k') => self.cursor = self.cursor.saturating_sub(self.cols),
            KeyCode::Down | KeyCode::Char('j') => {
                self.cursor = self.cursor.saturating_add(self.cols)
            }
            KeyCode::PageUp | KeyCode::Char('b') => self.cursor = self.cursor.saturating_sub(page),
            KeyCode::PageDown | KeyCode::Char(' ') => {
                self.cursor = self.cursor.saturating_add(page)
            }
            KeyCode::Home => self.cursor = 0,
            KeyCode::End | KeyCode::Char('G') => self.cursor = self.len.saturating_sub(1),
            KeyCode::Char('g') => self.jump = Some(String::new()),
            KeyCode::Char('e') => self.format.big = !self.format.big,
            KeyCode::Char('x') => self.format.kind = Kind::Hex,
            KeyCode::Char('u') => self.format.kind = Kind::Unsigned,
            KeyCode::Char('i') => self.format.kind = Kind::Signed,
            KeyCode::Char('f') => {
                self.format.kind = Kind::Float;
                if self.format.size == 1 {
                    self.format.size = 4;
                }
            }
            KeyCode::Char(c @ ('1' | '2' | '4' | '8')) => {
                self.format.size = (c as u8 - b'0') as usize;
                if self.format.size == 1 && self.format.kind == Kind::Float {
                    self.format.kind = Kind::Unsigned;
                }
            }
            _ => return,
        }
        self.reveal();
    }

    pub fn render(&mut self, dark: bool, no_colour: bool) -> Result<Text<'static>> {
        let start = self.top * self.cols;
        let end = (start + self.rows * self.cols).min(self.len);
        if self.start != start || self.cached.len() != end - start {
            self.file.seek(SeekFrom::Start((self.base + start) as u64))?;
            self.cached.resize(end - start, 0);
            self.file.read_exact(&mut self.cached)?;
            self.start = start;
        }
        let plain = Style::default();
        let accent = if no_colour {
            plain
        } else {
            plain.fg(if dark { Color::Cyan } else { Color::Blue })
        };
        let bold = accent.add_modifier(Modifier::BOLD);
        let selected = bold.add_modifier(Modifier::REVERSED);
        let next = accent.add_modifier(Modifier::UNDERLINED);
        let group = self.format.size;
        let active = self.cursor / group;
        let mut lines = Vec::with_capacity(self.rows + 1);
        let mut header = String::from("Offset");
        for col in (0..self.cols).step_by(self.format.size) {
            header.push_str(&" ".repeat(self.hex_x(col) - header.len()));
            header.push_str(&format!("{col:02X}"));
        }
        header.push_str(&" ".repeat(self.ascii_x() - header.len()));
        header.push_str("ASCII");
        if self.format.kind != Kind::Hex {
            header.push_str(&" ".repeat(self.values_x() - header.len()));
            header.push_str(&self.format.label());
        }
        if let Some(input) = &self.jump {
            let warning = if usize::from_str_radix(input, 16).is_ok_and(|n| n >= self.len) {
                "  out of range"
            } else {
                ""
            };
            header = format!("Jump to 0x{input}▏{warning}");
        }
        lines.push(Line::styled(header, bold));
        for row in 0..self.rows {
            let offset = start + row * self.cols;
            if offset >= self.len {
                break;
            }
            let mut hex = vec![Span::styled(
                format!("{offset:0width$X}  ", width = self.digits),
                accent,
            )];
            let mut ascii = vec![Span::raw("  ")];
            for col in 0..self.cols {
                if col > 0 && col.is_multiple_of(self.format.size) {
                    hex.push(Span::raw(if col.is_multiple_of(8) { "  " } else { " " }));
                }
                let at = offset + col;
                if at >= self.len {
                    hex.push(Span::raw("  "));
                    continue;
                }
                let byte = self.cached[at - start];
                let style = if at == self.cursor {
                    selected
                } else if at / group == active {
                    next
                } else {
                    plain
                };
                hex.push(Span::styled(format!("{byte:02X}"), style));
                ascii.push(Span::styled(printable(byte).to_string(), style));
            }
            hex.extend(ascii);
            if self.format.kind != Kind::Hex {
                let count = self.cols.min(self.len - offset);
                let width = self.format.value_width();
                hex.push(Span::raw(" ".repeat(self.cols.max(5) - count + 2)));
                for col in (0..count).step_by(group) {
                    if col > 0 {
                        hex.push(Span::raw(" "));
                    }
                    let at = offset + col;
                    let value = self
                        .format
                        .decode(&self.cached[at - start..])
                        .unwrap_or_else(|| "—".into());
                    let style = if at / group == active {
                        selected
                    } else {
                        plain
                    };
                    hex.push(Span::styled(format!("{value:>width$}"), style));
                }
            }
            lines.push(Line::from(hex));
        }
        Ok(Text::from(lines))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn integer_float_and_endian_interpretations() {
        let mut f = Format {
            kind: Kind::Unsigned,
            size: 2,
            big: false,
        };
        assert_eq!(f.decode(&[0x01, 0xff]).unwrap(), "65281");
        f.kind = Kind::Signed;
        assert_eq!(f.decode(&[0x01, 0xff]).unwrap(), "-255");
        f.big = true;
        assert_eq!(f.decode(&[0x01, 0xff]).unwrap(), "511");
        f.kind = Kind::Float;
        assert_eq!(f.decode(&[0x3c, 0]).unwrap(), "1.0000");
        f.size = 4;
        assert_eq!(f.decode(&(-1.25f32).to_be_bytes()).unwrap(), "-1.2500");
        f.size = 8;
        assert_eq!(f.decode(&2.5f64.to_be_bytes()).unwrap(), "2.5000");
        assert_eq!(f.decode(&1.23456f64.to_be_bytes()).unwrap(), "1.2346");
        assert_eq!(f.decode(&f64::MAX.to_be_bytes()).unwrap(), "1.7977e308");
        assert_eq!(f.decode(&f64::NAN.to_be_bytes()).unwrap(), "NaN");
        assert!(f.decode(&[0; 7]).is_none());
        f.kind = Kind::Signed;
        assert_eq!(f.decode(&[255; 8]).unwrap(), "-1");
        f.kind = Kind::Unsigned;
        assert_eq!(f.decode(&[255; 8]).unwrap(), u64::MAX.to_string());
    }

    #[test]
    fn grouped_columns_share_header_and_mouse_coordinates() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        std::fs::write(file.path(), b"ABCDEFGHIJKLMNOPQ")?;
        let mut view = HexView::open(file.path())?;
        for (key, prefix) in [
            ('1', "41 42 43 44 45 46 47 48"),
            ('2', "4142 4344 4546 4748"),
            ('4', "41424344 45464748"),
            ('8', "4142434445464748"),
        ] {
            view.key(KeyCode::Char(key));
            view.resize(76, 8);
            let text = view.render(true, false)?;
            let header = text.lines[0].to_string();
            let row = text.lines[1].to_string();
            assert!(row.starts_with(&format!("00000000  {prefix}  ")));
            assert_eq!(&header[view.ascii_x()..], "ASCII");
            assert_eq!(&row[view.ascii_x()..], "ABCDEFGHIJKLMNOP");
            assert_eq!(&text.lines[2].to_string()[view.ascii_x()..], "Q");
            for col in 0..16 {
                let x = view.hex_x(col);
                if col % view.format.size == 0 {
                    assert_eq!(&header[x..x + 2], format!("{col:02X}"));
                }
                view.click(x + 1, 1);
                assert_eq!(view.cursor, col);
                view.click(view.ascii_x() + 15 - col, 1);
                assert_eq!(view.cursor, 15 - col);
            }
        }
        Ok(())
    }

    #[test]
    fn scroll_tracks_the_whole_file_and_clamps_at_a_partial_row() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        file.as_file().set_len(1601)?;
        let mut view = HexView::open(file.path())?;
        view.resize(76, 11);
        assert_eq!(view.scrollbar(), (0, 91, 10));
        view.scroll_to(45);
        assert_eq!(view.cursor, 45 * 16);
        view.scroll_to(usize::MAX);
        assert_eq!(view.scrollbar(), (91, 91, 10));
        assert!(view
            .render(true, false)?
            .lines
            .last()
            .unwrap()
            .to_string()
            .starts_with("00000640"));
        view.scroll_to(0);
        assert_eq!(view.scrollbar(), (0, 91, 10));
        assert!(view.cursor < 160);
        Ok(())
    }

    #[test]
    fn numeric_columns_follow_width_order_and_partial_groups() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        std::fs::write(file.path(), [1, 0, 255, 255, 3, 0, 4, 0, 5])?;
        let mut view = HexView::open(file.path())?;
        view.key(KeyCode::Char('2'));
        view.key(KeyCode::Char('i'));
        view.resize(76, 4);
        assert_eq!(view.cols, 8);
        let text = view.render(true, false)?;
        let x = view.values_x();
        assert_eq!(&text.lines[0].to_string()[x..], "int16 LE");
        assert_eq!(
            &text.lines[1].to_string()[x..],
            "     1     -1      3      4"
        );
        assert_eq!(text.lines[2].to_string()[x..].trim(), "—");
        view.click(x + 10, 1);
        assert_eq!(view.cursor, 2);
        view.key(KeyCode::Char('e'));
        view.key(KeyCode::Char('u'));
        view.resize(76, 4);
        let text = view.render(true, false)?;
        assert!(text.lines[0].to_string().ends_with("uint16 BE"));
        assert!(text.lines[1]
            .to_string()
            .ends_with("  256 65535   768  1024"));
        view.key(KeyCode::Char('x'));
        view.resize(76, 4);
        assert_eq!(view.cols, 16);
        assert!(view.render(true, false)?.lines[0]
            .to_string()
            .ends_with("ASCII"));
        Ok(())
    }

    #[test]
    fn float_column_and_jump() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        std::fs::write(
            file.path(),
            [1.0f32.to_le_bytes(), (-2.5f32).to_le_bytes()].concat(),
        )?;
        let mut view = HexView::open(file.path())?;
        view.key(KeyCode::Char('f'));
        view.resize(76, 5);
        let text = view.render(false, true)?;
        assert!(text.lines[0].to_string().ends_with("float32 LE"));
        assert_eq!(
            text.lines[1].to_string()[view.values_x()..]
                .split_whitespace()
                .collect::<Vec<_>>(),
            ["1.0000", "-2.5000"]
        );
        view.key(KeyCode::Char('g'));
        assert!(view.render(false, true)?.lines[0]
            .to_string()
            .starts_with("Jump"));
        view.key(KeyCode::Char('7'));
        view.key(KeyCode::Enter);
        assert_eq!(view.cursor, 7);
        assert_eq!(view.cached.len(), 8);
        Ok(())
    }
}
