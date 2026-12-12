//! Virtual records for interactive browsing and streaming JSON Lines for pipes.
use std::{
    fs::File,
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::Path,
};

use anyhow::{Context, Result};
use parquet::file::reader::{FileReader, SerializedFileReader};

/// Recognize Parquet filenames.
pub fn matches(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("parquet"))
}

fn open(path: &Path) -> Result<SerializedFileReader<File>> {
    SerializedFileReader::new(File::open(path)?)
        .with_context(|| format!("Cannot read Parquet file {}", path.display()))
}

/// Stream decoded records as JSON Lines.
pub fn write_rows(path: &Path, mut out: impl Write) -> Result<()> {
    // Only fall back before emitting any JSON Lines.
    let reader = match open(path) {
        Err(error) if crate::binary::fallback(path, &error) => return Err(crate::binary::BinaryData.into()),
        result => result?,
    };
    for row in reader.get_row_iter(None)? {
        writeln!(out, "{}", row?.to_json_value())?;
    }
    out.flush()?;
    Ok(())
}

use parquet::record::{reader::RowIter, Field};
use std::fmt::Write as _;
use std::ops::Range;

/// Decodes records on demand and indexes wrapped slices of their literal text.
struct Decoder {
    indexed: usize,
    rows: RowIter<'static>,
    remaining: usize,
    number: usize,
    source: tempfile::SpooledTempFile,
    bytes: usize,
    headings: Vec<usize>,
    lines: Vec<Range<usize>>,
    width: usize,
}

impl Decoder {
    /// Read the schema without scanning the row groups.
    fn new(reader: SerializedFileReader<File>) -> Result<Self> {
        let meta = reader.metadata().file_metadata();
        let total = usize::try_from(meta.num_rows())?;
        let fields = meta.schema().get_fields();
        let mut schema = format!(
            "Parquet · {total} row{} · {} column{}\n",
            if total == 1 { "" } else { "s" },
            fields.len(),
            if fields.len() == 1 { "" } else { "s" }
        );
        for field in fields {
            let info = field.get_basic_info();
            let kind = if let Some(logical) = info.logical_type_ref() {
                format!("{logical:?}")
            } else if info.converted_type() != parquet::basic::ConvertedType::NONE {
                format!("{:?}", info.converted_type())
            } else if field.is_primitive() {
                format!("{:?}", field.get_physical_type())
            } else {
                "Group".into()
            };
            writeln!(schema, "{}  {kind}", field.name())?;
        }
        sanitize(&mut schema, 0);
        let mut source = tempfile::spooled_tempfile(8 * 1024 * 1024);
        source.write_all(schema.as_bytes())?;
        Ok(Self {
            rows: RowIter::from_file_into(Box::new(reader)),
            indexed: 0,
            remaining: total,
            number: 0,
            source,
            bytes: schema.len(),
            headings: vec![0],
            lines: Vec::new(),
            width: 0,
        })
    }

    fn window(&mut self, req: &Request) -> Result<Window> {
        let mut center = req.scroll;
        self.resize(req.width, &mut center)?;
        let span = req.size * (SIDE * 2 + 1);
        let mut first = center.saturating_sub(SIDE * req.size);
        self.ensure(if req.all {
            usize::MAX
        } else {
            first.saturating_add(span)
        })?;
        let height = self.lines.len();
        center = center.min(height.saturating_sub(req.size));
        first = first.min(height.saturating_sub(span));
        let ranges = &self.lines[first..height.min(first + span)];
        let base = ranges.first().map_or(0, |r| r.start);
        let end = ranges.last().map_or(0, |r| r.end);
        let mut bytes = vec![0; end - base];
        self.source.seek(SeekFrom::Start(base as u64))?;
        self.source.read_exact(&mut bytes)?;
        let text = std::str::from_utf8(&bytes)?;
        let rows = ranges
            .iter()
            .map(|range| {
                (
                    text[range.start - base..range.end - base].to_owned(),
                    self.headings.binary_search(&range.start).is_ok(),
                )
            })
            .collect();
        Ok(Window {
            first,
            center,
            width: req.width,
            size: req.size,
            height,
            more: self.has_more(),
            rows,
        })
    }

    /// Keep the same source position visible when the terminal changes width.
    fn resize(&mut self, width: usize, scroll: &mut usize) -> Result<()> {
        let width = width.max(1);
        if self.width == width {
            return Ok(());
        }
        let anchor = self.lines.get(*scroll).map(|r| r.start);
        self.width = width;
        self.lines.clear();
        self.indexed = 0;
        if let Some(anchor) = anchor {
            self.index(usize::MAX, anchor)?;
            *scroll = self
                .lines
                .partition_point(|r| r.start <= anchor)
                .saturating_sub(1);
        }
        Ok(())
    }

    fn index(&mut self, target: usize, through: usize) -> Result<()> {
        if self.lines.len() >= target || self.indexed >= self.bytes {
            return Ok(());
        }
        self.source.seek(SeekFrom::Start(self.indexed as u64))?;
        let mut reader = BufReader::new(&mut self.source);
        let mut raw = String::new();
        while self.lines.len() < target && self.indexed <= through {
            raw.clear();
            let n = reader.read_line(&mut raw)?;
            if n == 0 {
                break;
            }
            index_line(
                &mut self.lines,
                self.width,
                self.indexed,
                raw.trim_end_matches('\n'),
            );
            self.indexed += n;
        }
        Ok(())
    }

    /// Index through the requested screen line, or to EOF for a full search.
    fn ensure(&mut self, target: usize) -> Result<()> {
        self.index(target, usize::MAX)?;
        if self.remaining > 0 && self.lines.len() < target {
            self.source.seek(SeekFrom::End(0))?;
        }
        let mut record = String::new();
        while self.remaining > 0 && self.lines.len() < target {
            let row = self.rows.next().context("Missing Parquet row")??;
            self.number += 1;
            self.remaining -= 1;
            let start = self.bytes;
            record.clear();
            self.headings.push(start + 1);
            writeln!(record, "\nRow {}", self.number)?;
            for (name, value) in row.get_column_iter() {
                match value {
                    Field::Str(s) if s.contains('\n') => writeln!(record, "{name}:\n{s}")?,
                    Field::Str(s) => writeln!(record, "{name}: {s}")?,
                    _ => writeln!(record, "{name}: {}", value.to_json_value())?,
                }
            }
            sanitize(&mut record, 0);
            self.source.write_all(record.as_bytes())?;
            self.bytes += record.len();
            for raw in record.split_terminator('\n') {
                index_line(&mut self.lines, self.width, self.indexed, raw);
                self.indexed += raw.len() + 1;
                if self.lines.len() >= target {
                    break;
                }
            }
        }
        Ok(())
    }

    fn has_more(&self) -> bool {
        self.remaining != 0 || self.indexed < self.bytes
    }
}

fn index_line(lines: &mut Vec<Range<usize>>, width: usize, offset: usize, raw: &str) {
    if raw.len() <= width && raw.is_ascii() {
        lines.push(offset..offset + raw.len());
        return;
    }
    let mut used = 0;
    let mut wrap =
        textwrap::Options::new(width).word_splitter(textwrap::WordSplitter::NoHyphenation);
    if raw.is_ascii() {
        wrap = wrap.word_separator(textwrap::WordSeparator::AsciiSpace);
    }
    for part in textwrap::wrap(raw, wrap) {
        // With hyphenation disabled, each wrapped line is a slice of the input.
        let pos = used
            + raw[used..]
                .find(part.as_ref())
                .expect("literal wrapped text");
        used = pos + part.len();
        lines.push(offset + pos..offset + used);
    }
}

use std::cell::RefCell;
use std::sync::mpsc::{self, Receiver, Sender};

const SIDE: usize = 7;

#[derive(Default)]
struct Window {
    first: usize,
    center: usize,
    size: usize,
    width: usize,
    height: usize,
    more: bool,
    rows: Vec<(String, bool)>,
}

impl Window {
    fn contains(&self, scroll: usize) -> bool {
        scroll >= self.first
            && scroll.saturating_add(self.size).min(self.height) <= self.first + self.rows.len()
    }

    fn needs_refresh(&self, scroll: usize) -> bool {
        let moving_down = scroll > self.center;
        let edge = if moving_down {
            !self.more && self.first + self.rows.len() == self.height
        } else {
            self.first == 0
        };
        !edge && scroll.abs_diff(self.center) * 2 >= SIDE * self.size
    }

    fn get(&self, index: usize) -> Option<&(String, bool)> {
        self.rows.get(index.checked_sub(self.first)?)
    }
}

struct Request {
    scroll: usize,
    width: usize,
    size: usize,
    all: bool,
    reply: Sender<Result<Window>>,
}

/// A moving window of fifteen screenfuls backed by one persistent Parquet reader.
pub struct View {
    requests: Sender<Request>,
    pending: Option<Receiver<Result<Window>>>,
    window: Window,
    // Find and drag selection can visit distant lines without displacing the viewport.
    lookup: RefCell<Window>,
}

impl View {
    /// Start a reader which exits when this document is dropped.
    pub fn open(path: &Path) -> Result<Self> {
        let reader = open(path)?;
        let (requests, rx) = mpsc::channel::<Request>();
        std::thread::Builder::new()
            .name("parquet-reader".into())
            .spawn(move || {
                let mut decoder = Decoder::new(reader);
                for req in rx {
                    let result = match &mut decoder {
                        Ok(d) => d.window(&req),
                        Err(error) => Err(anyhow::anyhow!("{error:#}")),
                    };
                    let _ = req.reply.send(result);
                }
            })?;
        Ok(Self {
            requests,
            pending: None,
            window: Window::default(),
            lookup: RefCell::default(),
        })
    }

    fn request(
        &self,
        scroll: usize,
        width: usize,
        size: usize,
        all: bool,
    ) -> Result<Receiver<Result<Window>>> {
        let (reply, rx) = mpsc::channel();
        self.requests
            .send(Request {
                scroll,
                width,
                size,
                all,
                reply,
            })
            .context("Parquet reader stopped")?;
        Ok(rx)
    }

    /// Keep scrolling nonblocking inside the buffer. Wait only for misses and reflow.
    pub fn update(
        &mut self,
        scroll: &mut usize,
        width: usize,
        size: usize,
        all: bool,
    ) -> Result<()> {
        let size = size.max(1);
        let width = width.max(1);
        if let Some(rx) = &self.pending {
            match rx.try_recv() {
                Ok(result) => {
                    self.window = result?;
                    self.pending = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => anyhow::bail!("Parquet reader stopped"),
                Err(mpsc::TryRecvError::Empty) => (),
            }
        }
        let resized = width != self.window.width || size != self.window.size;
        if resized
            || all && self.window.more
            || !self.window.contains(*scroll)
            || *scroll >= self.window.height && self.window.more
        {
            self.pending = None;
            self.window = self.request(*scroll, width, size, all)?.recv()??;
            *scroll = self.window.center;
            if resized {
                *self.lookup.get_mut() = Window::default();
            }
        } else if self.pending.is_none() && self.window.needs_refresh(*scroll) {
            self.pending = Some(self.request(*scroll, width, size, false)?);
        }
        Ok(())
    }

    /// Read to the last record for End.
    pub fn end(&mut self) -> Result<usize> {
        self.pending = None;
        self.window = self
            .request(usize::MAX, self.window.width, self.window.size, true)?
            .recv()??;
        Ok(self.window.center)
    }

    /// Number of indexed screen lines.
    pub fn height(&self) -> usize {
        self.window.height
    }

    /// Whether additional lines are available beyond the indexed prefix.
    pub fn has_more(&self) -> bool {
        self.window.more
    }

    /// Borrow the contents of a buffered line.
    pub fn line(&self, index: usize) -> Option<&str> {
        self.window.get(index).map(|row| row.0.as_str())
    }

    /// Read an arbitrary indexed line for selection or Find.
    pub fn lookup(&self, index: usize) -> Option<std::borrow::Cow<'_, str>> {
        if let Some(line) = self.line(index) {
            return Some(line.into());
        }
        if index >= self.height() {
            return None;
        }
        let mut lookup = self.lookup.borrow_mut();
        if lookup.get(index).is_none() {
            *lookup = self
                .request(index, self.window.width, self.window.size, false)
                .ok()?
                .recv()
                .ok()?
                .ok()?;
        }
        lookup
            .get(index)
            .map(|row| std::borrow::Cow::Owned(row.0.clone()))
    }

    /// Identify file and row headings without interpreting cell data.
    pub fn heading(&self, index: usize) -> bool {
        self.window.get(index).is_some_and(|row| row.1)
    }
}

fn sanitize(source: &mut String, start: usize) {
    if source[start..].chars().any(|c| c.is_control() && c != '\n') {
        let raw = source.split_off(start);
        for c in raw.chars() {
            match c {
                '\t' => source.push_str("    "),
                '\n' => source.push(c),
                c if c.is_control() => source.push('�'),
                _ => source.push(c),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use parquet::{
        data_type::Int32Type, file::writer::SerializedFileWriter,
        schema::parser::parse_message_type,
    };

    #[test]
    fn scroll_across_row_groups() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let schema = parse_message_type("message test { REQUIRED INT32 id; }")?;
        let mut writer =
            SerializedFileWriter::new(file.as_file(), schema.into(), Default::default())?;
        for range in [1..14, 14..28] {
            let mut group = writer.next_row_group()?;
            let mut col = group.next_column()?.unwrap();
            col.typed::<Int32Type>()
                .write_batch(&range.collect::<Vec<_>>(), None, None)?;
            col.close()?;
            group.close()?;
        }
        writer.close()?;
        let mut view = View::open(file.path())?;
        view.update(&mut 0, 80, 2, false)?;
        assert!(view.has_more());
        view.end()?;
        assert_eq!(view.line(view.height() - 1), Some("id: 27"));
        assert_eq!(view.lookup(4).unwrap(), "id: 1");
        assert!(!view.has_more());
        let mut out = Vec::new();
        write_rows(file.path(), &mut out)?;
        assert_eq!(String::from_utf8(out)?.lines().last(), Some(r#"{"id":27}"#));
        Ok(())
    }

    #[test]
    fn large_text_reflows_without_losing_position() -> Result<()> {
        use parquet::data_type::{ByteArray, ByteArrayType};
        let file = tempfile::NamedTempFile::new()?;
        let schema = parse_message_type("message test { REQUIRED BINARY content (UTF8); }")?;
        let mut writer =
            SerializedFileWriter::new(file.as_file(), schema.into(), Default::default())?;
        let mut group = writer.next_row_group()?;
        let mut col = group.next_column()?.unwrap();
        let value = format!("start\n{}end", "界".repeat(15000));
        col.typed::<ByteArrayType>()
            .write_batch(&[ByteArray::from(value.as_str())], None, None)?;
        col.close()?;
        group.close()?;
        writer.close()?;
        let mut ui = View::open(file.path())?;
        ui.update(&mut 0, 80, 10, false)?;
        assert_eq!(ui.window.rows.len(), 150);
        ui.update(&mut 34, 80, 10, false)?;
        assert!(ui.pending.is_none());
        ui.update(&mut 35, 80, 10, false)?;
        assert!(ui.pending.is_some());
        ui.update(&mut 190, 80, 10, false)?;
        assert_eq!(ui.window.first, 120);
        ui.update(&mut 155, 80, 10, false)?;
        assert!(ui.pending.is_some());
        ui.end()?;
        assert!(ui.line(ui.height() - 1).unwrap().ends_with("end"));
        let mut view = Decoder::new(open(file.path())?)?;
        let mut scroll = 0;
        view.resize(80, &mut scroll)?;
        view.ensure(10)?;
        assert!(view.lines.len() > 300);
        scroll = 200;
        let anchor = view.lines[scroll].start;
        view.resize(45, &mut scroll)?;
        assert!(view.lines[scroll].contains(&anchor));
        assert_eq!(view.lines.last().unwrap().end, view.bytes - 1);
        Ok(())
    }

    #[test]
    fn literal_code_and_controls() {
        let mut text = String::from("\x1b\n```\n# heading");
        sanitize(&mut text, 0);
        assert_eq!(text, "�\n```\n# heading");
    }
}
