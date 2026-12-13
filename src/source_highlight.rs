//! Progressive highlighting for standalone source files in the viewer.
use std::sync::mpsc::{self, Receiver, TryRecvError};

use anyhow::{Context, Result};
use pulldown_cmark_mdcat::ratatui::{default_syntax_set, SourceHighlighter};
use ratatui::text::{Line, Text};
use syntect::highlighting::Theme;

const BATCH: usize = 256;
type Batch = std::io::Result<Vec<Line<'static>>>;

pub(crate) struct Highlights {
    no_colour: bool,
    pending: Option<Receiver<Batch>>,
    next_row: usize,
}

impl Highlights {
    pub fn new(no_colour: bool) -> Self {
        Self {
            no_colour,
            pending: None,
            next_row: 0,
        }
    }

    pub fn pending(&self) -> bool {
        self.pending.is_some()
    }

    pub fn has_highlighted_rows(&self) -> bool {
        self.next_row != 0
    }

    /// Leave short files, special fences and embedded terminal escapes to the
    /// normal renderer. Escape sequences can carry links across line boundaries.
    pub fn start(
        &mut self,
        input: &str,
        language: &str,
        theme: Option<&Theme>,
    ) -> Result<Option<Text<'static>>> {
        if language.is_empty()
            || language.eq_ignore_ascii_case("mermaid")
            || input.lines().nth(BATCH).is_none()
            || input.contains('\x1b')
        {
            return Ok(None);
        }
        let syntaxes = default_syntax_set();
        let Some(syntax) = syntaxes.find_syntax_by_token(language) else {
            return Ok(None);
        };

        let mut lines = if self.no_colour {
            Vec::new()
        } else {
            self.first_batch(input, syntax, theme)?
        };
        // Keep the remaining rows available for search, links and selection.
        // Match the standalone code block's final border newline.
        lines.extend(
            input
                .split('\n')
                .skip(lines.len())
                .map(|line| Line::raw(line.replace('\r', ""))),
        );
        lines.push(Line::default());
        Ok(Some(Text::from(lines)))
    }

    fn first_batch(
        &mut self,
        input: &str,
        syntax: &'static syntect::parsing::SyntaxReference,
        theme: Option<&Theme>,
    ) -> Result<Vec<Line<'static>>> {
        // Oniguruma's parser state isn't Send. Keep it on one worker and wait
        // for its first batch. Dropping the receiver cancels a superseded render.
        let (tx, rx) = mpsc::sync_channel(2);
        let source = input.to_owned();
        let theme = theme.cloned();
        std::thread::Builder::new()
            .name("source-highlighting".into())
            .spawn(move || {
                let mut highlighter = SourceHighlighter::new(syntax);
                let mut lines = source.split_inclusive('\n').peekable();
                while lines.peek().is_some() {
                    let batch = highlighter.highlight_lines(
                        lines.by_ref().take(BATCH),
                        default_syntax_set(),
                        theme.as_ref(),
                    );
                    let failed = batch.is_err();
                    if tx.send(batch).is_err() || failed {
                        break;
                    }
                }
            })?;
        let first = rx.recv().context("Source highlighter stopped")??;
        self.next_row = first.len();
        self.pending = Some(rx);
        Ok(first)
    }

    /// Only styling changes. All row and column coordinates stay valid.
    pub fn update(&mut self, text: &mut Text<'static>) -> Result<()> {
        while let Some(rx) = &self.pending {
            match rx.try_recv() {
                Ok(Ok(mut batch)) => {
                    let end = self.next_row + batch.len();
                    text.lines[self.next_row..end].swap_with_slice(&mut batch);
                    self.next_row = end;
                }
                Ok(Err(error)) => {
                    self.pending = None;
                    return Err(error.into());
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => self.pending = None,
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn first_batch_is_synchronous_and_following_batches_have_256_rows() {
        let mut job = Highlights::new(false);
        let source = "int x = 1;\n".repeat(256);
        assert!(job.start(&source, "cpp", None).unwrap().is_none());
        let source = source.repeat(3) + "return x;";
        let text = job.start(&source, "cpp", None).unwrap().unwrap();
        assert_eq!(text.lines.len(), 770);
        assert!(text.lines[255].spans.len() > 1);
        assert_eq!(text.lines[256], Line::raw("int x = 1;"));
        assert_eq!(text.lines[768], Line::raw("return x;"));
        let rx = job.pending.unwrap();
        for count in [256, 256, 1] {
            let batch = rx.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
            assert_eq!(batch.len(), count);
        }
        assert!(rx.recv().is_err());
    }

    #[test]
    fn colour_disabled_keeps_plain_rows_without_a_worker() {
        let mut job = Highlights::new(true);
        let source = "\tint x;\r\n".repeat(257);
        let text = job.start(&source, "cpp", None).unwrap().unwrap();
        assert!(!job.pending());
        assert_eq!(text.lines.len(), 259);
        assert_eq!(text.lines[256], Line::raw("\tint x;"));
        assert!(job.start(&source, "mermaid", None).unwrap().is_none());
        assert!(job
            .start(&(source + "\x1b[0m"), "cpp", None)
            .unwrap()
            .is_none());
    }
}
