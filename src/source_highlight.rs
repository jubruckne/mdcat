//! Progressive highlighting for standalone source files in the viewer.
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, TryRecvError};

use anyhow::{Context, Result};
use pulldown_cmark_mdcat::ratatui::{default_syntax_set, LinkRegion, SourceHighlighter};
use ratatui::text::{Line, Text};
use syntect::highlighting::Theme;

const BATCH: usize = 256;
const MIN_GAP: usize = 128;
const MAX_GAP: usize = 160;

struct Checkpoint {
    // Number of complete lines consumed by this state.
    row: usize,
    state: Rc<SourceHighlighter>,
}

#[derive(Default)]
struct Checkpoints {
    points: Vec<Checkpoint>,
    // Intern complete states, including captures and highlighting styles.
    states: Vec<Rc<SourceHighlighter>>,
}

impl Checkpoints {
    fn save(&mut self, mut point: Checkpoint) {
        if let Some(shared) = self.states.iter().find(|state| **state == point.state) {
            point.state = Rc::clone(shared);
        } else {
            self.states.push(Rc::clone(&point.state));
        }
        self.points.push(point);
    }

    fn last_row(&self) -> usize {
        self.points.last().map_or(0, |p| p.row)
    }

    fn render(
        &mut self,
        job: Job,
        syntax: &syntect::parsing::SyntaxReference,
        theme: Option<&Theme>,
    ) {
        let Job {
            source,
            prefix,
            suffix,
            tx,
        } = job;
        let split = self.points.partition_point(|p| p.row <= prefix);
        let mut old = self.points.split_off(split);
        let mut row = self.last_row();
        // Only checkpoints in a byte-identical suffix can end a reparse.
        // Shift them into the new file's line coordinates.
        old.retain_mut(|p| {
            let Some(suffix) = &suffix else { return false };
            if !suffix.old.contains(&p.row) {
                return false;
            }
            p.row = suffix.new_start + (p.row - suffix.old.start);
            p.row > row
        });
        // After a line count change the nearest old point may be too close.
        // Prefer gaps that can still reach the next usable one in 128–160 line steps.
        let goal = old.iter().find(|p| reachable(p.row - row)).map(|p| p.row);
        let mut old = old.into_iter().peekable();
        let mut highlighter = self
            .points
            .last()
            .map_or_else(|| SourceHighlighter::new(syntax), |p| (*p.state).clone());
        let mut lines = source.split_inclusive('\n').skip(row).peekable();
        let mut candidate = None;
        while lines.peek().is_some() {
            let start = row;
            let mut done = false;
            let batch = highlighter.highlight_lines_while(
                lines.by_ref().take(BATCH),
                default_syntax_set(),
                theme,
                |state, line| {
                    row += 1;
                    let gap = row - self.last_row();
                    if old.peek().is_some_and(|p| p.row == row) {
                        let point = old.next().unwrap();
                        if gap >= MIN_GAP && *point.state == *state {
                            self.points.push(point);
                            self.points.extend(old.by_ref());
                            done = true;
                            return false;
                        }
                    }
                    if gap >= MIN_GAP {
                        let misses_goal =
                            goal.is_some_and(|end| end > row && !reachable(end - row));
                        let boundary = matches!(line.trim(), "" | "}" | "};");
                        let score = (misses_goal, state.scope_depth(), !boundary);
                        if candidate.as_ref().is_none_or(|(best, _)| score < *best) {
                            candidate = Some((
                                score,
                                Checkpoint {
                                    row,
                                    state: Rc::new(state.clone()),
                                },
                            ));
                        }
                        if gap == MAX_GAP {
                            self.save(candidate.take().unwrap().1);
                        }
                    }
                    true
                },
            );
            let failed = batch.is_err();
            if tx.send(batch.map(|lines| Batch { start, lines })).is_err() || failed || done {
                break;
            }
        }
        drop(old);
        self.states.retain(|s| Rc::strong_count(s) > 1);
    }
}

fn reachable(lines: usize) -> bool {
    lines.div_ceil(MAX_GAP) * MIN_GAP <= lines
}

struct Batch {
    start: usize,
    lines: Vec<Line<'static>>,
}

struct Suffix {
    old: std::ops::Range<usize>,
    new_start: usize,
}

struct Job {
    source: String,
    prefix: usize,
    suffix: Option<Suffix>,
    tx: mpsc::SyncSender<std::io::Result<Batch>>,
}

pub(crate) struct Reload {
    worker: mpsc::Sender<Job>,
    input: String,
    text: Text<'static>,
    highlighted: usize,
}

impl Reload {
    fn prepare(
        mut self,
        input: &str,
        len: usize,
    ) -> (mpsc::Sender<Job>, Vec<Line<'static>>, usize, Option<Suffix>) {
        let old = self.input.split_inclusive('\n');
        let new = input.split_inclusive('\n');
        let old_len = old.clone().count();
        let prefix = old
            .clone()
            .zip(new.clone())
            .take_while(|(a, b)| a == b)
            .count();
        let suffix = old
            .rev()
            .zip(new.clone().rev())
            .take(old_len.min(len) - prefix)
            .take_while(|(a, b)| a == b)
            .count();
        let old_start = old_len - suffix;
        let new_start = len - suffix;
        let lines = &mut self.text.lines;
        lines.truncate(old_len);
        lines.splice(
            prefix..old_start,
            new.skip(prefix).take(new_start - prefix).map(plain_line),
        );
        // A superseded worker can have parsed further than the displayed rows.
        // Never skip rows that were still plain when the file changed.
        let suffix = (self.highlighted >= old_len && suffix > 0).then_some(Suffix {
            old: old_start..old_len,
            new_start,
        });
        (
            self.worker,
            self.text.lines,
            prefix.min(self.highlighted),
            suffix,
        )
    }
}

fn plain_line(line: &str) -> Line<'static> {
    Line::raw(line.trim_end_matches('\n').replace('\r', ""))
}

/// Owned by a source document only while a child view is open.
pub(crate) struct SuspendedSource {
    pub text: Text<'static>,
    pub links: Vec<LinkRegion>,
    pub highlights: Highlights,
}

pub(crate) struct Highlights {
    reusable: bool,
    no_colour: bool,
    worker: Option<mpsc::Sender<Job>>,
    pending: Option<Receiver<std::io::Result<Batch>>>,
    len: usize,
    next_row: usize,
}

impl Highlights {
    pub fn new(no_colour: bool) -> Self {
        Self {
            reusable: false,
            no_colour,
            worker: None,
            pending: None,
            len: 0,
            next_row: 0,
        }
    }

    /// Keep the receiver paired with its rows. The bounded channel pauses the
    /// worker after two queued batches until the document becomes active again.
    pub fn suspend(
        &mut self,
        text: &mut Text<'static>,
        links: &mut Vec<LinkRegion>,
    ) -> Option<Box<SuspendedSource>> {
        self.reusable.then(|| {
            Box::new(SuspendedSource {
                text: std::mem::take(text),
                links: std::mem::take(links),
                highlights: std::mem::replace(self, Self::new(self.no_colour)),
            })
        })
    }

    pub fn pending(&self) -> bool {
        self.pending.is_some()
    }

    pub fn has_highlighted_rows(&self) -> bool {
        self.next_row != 0
    }

    /// Move the rendered source and its worker together when reloading the same
    /// language. The old result channel is dropped to cancel outstanding batches.
    pub fn take_reload(&mut self, input: &mut String, text: &mut Text<'static>) -> Option<Reload> {
        let worker = self.worker.take()?;
        self.pending = None;
        Some(Reload {
            worker,
            input: std::mem::take(input),
            text: std::mem::take(text),
            highlighted: self.next_row,
        })
    }

    pub fn start(
        &mut self,
        input: &str,
        language: &str,
        theme: Option<&Theme>,
        reload: Option<Reload>,
    ) -> Result<Option<Text<'static>>> {
        if language.is_empty() || language.eq_ignore_ascii_case("mermaid") || input.contains('\x1b')
        {
            return Ok(None);
        }
        let syntaxes = default_syntax_set();
        let Some(syntax) = syntaxes.find_syntax_by_token(language) else {
            return Ok(None);
        };
        self.reusable = !self.no_colour;
        let len = input.split_inclusive('\n').count();
        if len <= BATCH {
            return Ok(None);
        }
        let mut lines = if self.no_colour {
            input.split_inclusive('\n').map(plain_line).collect()
        } else {
            let (worker, mut lines, prefix, suffix) = if let Some(reload) = reload {
                reload.prepare(input, len)
            } else {
                // Oniguruma's parser state isn't Send. Keep checkpoints on the
                // same worker between renders, until the document is closed.
                let (worker, jobs) = mpsc::channel();
                let theme = theme.cloned();
                std::thread::Builder::new()
                    .name("source-highlighting".into())
                    .spawn(move || {
                        let mut cache = Checkpoints::default();
                        for job in jobs {
                            cache.render(job, syntax, theme.as_ref());
                        }
                    })?;
                (worker, Vec::new(), 0, None)
            };
            self.len = len;
            self.next_row = prefix;
            if prefix < len {
                let (tx, rx) = mpsc::sync_channel(2);
                worker
                    .send(Job {
                        source: input.to_owned(),
                        prefix,
                        suffix,
                        tx,
                    })
                    .context("Source highlighter stopped")?;
                let mut first = rx.recv().context("Source highlighter stopped")??;
                self.next_row = first.start + first.lines.len();
                if lines.is_empty() {
                    lines = first.lines;
                    lines.extend(
                        input
                            .split_inclusive('\n')
                            .skip(lines.len())
                            .map(plain_line),
                    );
                } else {
                    lines[first.start..self.next_row].swap_with_slice(&mut first.lines);
                }
                self.pending = Some(rx);
            }
            self.worker = Some(worker);
            lines
        };
        // Match the standalone code block's final border newline.
        if input.ends_with('\n') {
            lines.push(Line::raw(""));
        }
        lines.push(Line::default());
        Ok(Some(Text::from(lines)))
    }

    /// Only styling changes. All row and column coordinates stay valid.
    pub fn update(&mut self, text: &mut Text<'static>) -> Result<()> {
        while let Some(rx) = &self.pending {
            match rx.try_recv() {
                Ok(Ok(mut batch)) => {
                    let end = batch.start + batch.lines.len();
                    text.lines[batch.start..end].swap_with_slice(&mut batch.lines);
                    self.next_row = end;
                }
                Ok(Err(error)) => {
                    self.pending = None;
                    return Err(error.into());
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.pending = None;
                    self.next_row = self.len;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn finish(job: &mut Highlights, text: &mut Text<'static>) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while job.pending() {
            job.update(text).unwrap();
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn cpp_concept_constraint_preserves_class_highlighting() {
        let syntaxes = default_syntax_set();
        let syntax = syntaxes.find_syntax_by_extension("cpp").unwrap();
        let themes = two_face::theme::extra();
        let theme = themes.get(two_face::theme::EmbeddedThemeName::GruvboxDark);
        let render = |constraint: &str| {
            let source = format!(
                "template <class... Params>{constraint}\nclass tensor {{\n    // A leaf\n    static constexpr auto rank = 1;\n}};\n"
            );
            let lines = SourceHighlighter::new(syntax)
                .highlight_lines(source.split_inclusive('\n'), syntaxes, Some(theme))
                .unwrap();
            assert!(lines.iter().map(Line::to_string).eq(source.lines()));
            lines
        };
        let reference = render("\n    requires(tensor_parameters<Params...>)");
        for separator in [" ", "\n    "] {
            let lines = render(&format!("{separator}requires tensor_parameters<Params...>"));
            assert_eq!(lines[lines.len() - 4..], reference[2..]);
            assert!(lines[lines.len() - 5]
                .spans
                .iter()
                .any(|span| span.content.trim() == "requires" && span.style.fg.is_some()));
        }
    }

    #[test]
    fn checkpoints_choose_shallow_boundaries_and_share_equal_states() {
        let mut cache = Checkpoints::default();
        let block = format!("void f() {{\n{}}}\n\n", "    int x;\n".repeat(137));
        let input = block.repeat(10);
        let syntax = default_syntax_set().find_syntax_by_token("cpp").unwrap();
        let (tx, rx) = mpsc::sync_channel(10);
        cache.render(
            Job {
                source: input,
                prefix: 0,
                suffix: None,
                tx,
            },
            syntax,
            None,
        );
        assert_eq!(
            rx.into_iter()
                .map(|b| b.unwrap().lines.len())
                .sum::<usize>(),
            1400
        );
        assert_eq!(cache.points.len(), 9);
        for (i, p) in cache.points.iter().enumerate() {
            assert!(
                (139..=140).contains(&(p.row - i * 140)),
                "checkpoint at {}",
                p.row
            );
            assert!(Rc::ptr_eq(&p.state, &cache.points[0].state));
        }
        assert_eq!(cache.states.len(), 1);
    }

    #[test]
    fn local_edit_restarts_near_change_and_reuses_suffix() {
        let mut input = "int x = 1;\n".repeat(2048);
        let mut job = Highlights::new(false);
        let mut text = job.start(&input, "cpp", None, None).unwrap().unwrap();
        finish(&mut job, &mut text);
        let tail = text.lines[1800].spans.as_ptr();
        let mut next = input.clone();
        let offset = "int x = 1;\n".len() * 700;
        next.replace_range(offset..offset + 3, "long");
        let reload = job.take_reload(&mut input, &mut text);
        let mut job = Highlights::new(false);
        let mut text = job.start(&next, "cpp", None, reload).unwrap().unwrap();
        // Resume at 640 and converge at 768 rather than parsing from line 1.
        assert_eq!(job.next_row, 768);
        assert!(text.lines[700].to_string().starts_with("long"));
        assert_eq!(text.lines[1800].spans.as_ptr(), tail);
        finish(&mut job, &mut text);
        assert_eq!(text.lines[1800].spans.as_ptr(), tail);
        assert_eq!(job.next_row, 2048);
        let reload = job.take_reload(&mut next, &mut text);
        let mut job = Highlights::new(false);
        let shortened = job
            .start(&"int x = 1;\n".repeat(640), "cpp", None, reload)
            .unwrap()
            .unwrap();
        assert_eq!(shortened.lines.len(), 642);
        assert!(!job.pending());
    }

    #[test]
    fn incremental_highlighting_matches_fresh_render_after_edits_and_cancellation() {
        let themes = two_face::theme::extra();
        let theme = Some(themes.get(two_face::theme::EmbeddedThemeName::GruvboxDark));
        let mut input = "int x = 1;\n".repeat(1536);
        let mut job = Highlights::new(false);
        let mut text = job.start(&input, "cpp", theme, None).unwrap().unwrap();
        // The first save interrupts the progressive pass with only 256 rows shown.
        for (row, remove, insert) in [
            (900, 1, "int y = 2;\n"),
            (700, 1, "/* Ω\n"),
            (1050, 0, "*/\n"),
            (700, 1, ""),
            (1049, 1, ""),
            (384, 128, ""),
            (256, 1, "// one\r\n// two\r\n"),
            (0, 1, "/*\n*/\n"),
            (640, 769, ""),
            (640, 0, "return 10;"),
            (640, 1, "return 10;\n"),
            (640, 0, ""),
        ] {
            let mut rows = input.split_inclusive('\n').collect::<Vec<_>>();
            rows.splice(row..row + remove, [insert]);
            let next = rows.concat();
            let reload = job.take_reload(&mut input, &mut text);
            job = Highlights::new(false);
            input = next;
            text = job.start(&input, "cpp", theme, reload).unwrap().unwrap();
            finish(&mut job, &mut text);
            let mut fresh = Highlights::new(false);
            let mut expected = fresh.start(&input, "cpp", theme, None).unwrap().unwrap();
            finish(&mut fresh, &mut expected);
            assert_eq!(text.lines.len(), expected.lines.len());
            for (i, (a, b)) in text.lines.iter().zip(&expected.lines).enumerate() {
                assert_eq!(a, b, "edit at {row}, row {i}");
            }
        }
    }

    #[test]
    fn first_batch_is_synchronous_and_following_batches_have_256_rows() {
        let mut job = Highlights::new(false);
        let source = "int x = 1;\n".repeat(256);
        assert!(job.start(&source, "cpp", None, None).unwrap().is_none());
        let source = source.repeat(3) + "return x;";
        let text = job.start(&source, "cpp", None, None).unwrap().unwrap();
        assert_eq!(text.lines.len(), 770);
        assert!(text.lines[255].spans.len() > 1);
        assert_eq!(text.lines[256], Line::raw("int x = 1;"));
        assert_eq!(text.lines[768], Line::raw("return x;"));
        let rx = job.pending.unwrap();
        for count in [256, 256, 1] {
            let batch = rx.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
            assert_eq!(batch.lines.len(), count);
        }
        assert!(rx.recv().is_err());
    }

    #[test]
    fn returning_from_a_header_reuses_pending_and_finished_highlights() {
        let mut job = Highlights::new(false);
        let source = "int value = 42;\n".repeat(BATCH * 5);
        let mut text = job.start(&source, "cpp", None, None).unwrap().unwrap();
        let mut links = vec![LinkRegion {
            line: 12,
            start: 4,
            end: 9,
            target: "file:///test.h".to_owned(),
        }];
        let original = text.lines.as_ptr();
        let saved = job.suspend(&mut text, &mut links).unwrap();
        assert!(!job.pending());
        assert!(links.is_empty());
        assert!(job
            .start("int value;", "cpp", None, None)
            .unwrap()
            .is_none());

        let SuspendedSource {
            mut text,
            mut links,
            highlights: mut job,
        } = *saved;
        assert_eq!(job.next_row, BATCH);
        assert!(job.pending());
        assert_eq!(links[0].target, "file:///test.h");
        finish(&mut job, &mut text);
        let saved = job.suspend(&mut text, &mut links).unwrap();
        assert_eq!(saved.text.lines.as_ptr(), original);
        assert_eq!(saved.highlights.next_row, BATCH * 5);
        assert!(!saved.highlights.pending());
        assert_eq!(saved.text.lines[BATCH * 5 - 1], saved.text.lines[0]);
    }

    #[test]
    fn colour_disabled_keeps_plain_rows_without_a_worker() {
        let mut job = Highlights::new(true);
        let source = "\tint x;\r\n".repeat(257);
        let text = job.start(&source, "cpp", None, None).unwrap().unwrap();
        assert!(!job.pending());
        assert_eq!(text.lines.len(), 259);
        assert_eq!(text.lines[256], Line::raw("\tint x;"));
        assert!(job.start(&source, "mermaid", None, None).unwrap().is_none());
        assert!(job
            .start(&(source + "\x1b[0m"), "cpp", None, None)
            .unwrap()
            .is_none());
    }
}
