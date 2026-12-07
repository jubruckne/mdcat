//! Working-tree line changes for an open source file.

use std::{
    ffi::{OsStr, OsString},
    fs::{self, Metadata},
    ops::Range,
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, TryRecvError},
    time::{Duration, Instant, SystemTime},
};

use crate::{diff_view::changed_hunk, git_directory::git};

/// Zero-based source line or byte ranges paired with their rendered rows.
pub(crate) type SourceRows = Vec<(Range<usize>, Range<usize>)>;

pub(crate) fn project(
    ranges: &[Range<usize>],
    rows: impl IntoIterator<Item = (Range<usize>, Range<usize>)>,
) -> Vec<Range<usize>> {
    let mut projected: Vec<Range<usize>> = Vec::new();
    if ranges.is_empty() {
        return projected;
    }
    for (source, rendered) in rows {
        let next = ranges.partition_point(|range| range.end <= source.start);
        if !ranges
            .get(next)
            .is_some_and(|range| range.start < source.end)
        {
            continue;
        }
        if let Some(last) = projected
            .last_mut()
            .filter(|last| rendered.start <= last.end)
        {
            last.end = last.end.max(rendered.end);
        } else {
            projected.push(rendered);
        }
    }
    projected
}

#[derive(Default)]
pub(crate) struct MarkdownSources {
    pub(crate) table_lines: Vec<Option<usize>>,
    code_lines: Vec<Vec<Option<usize>>>,
}

impl MarkdownSources {
    pub(crate) fn parse<'a>(
        input: &'a str,
        source: &str,
        options: pulldown_cmark::Options,
    ) -> (Vec<pulldown_cmark::Event<'a>>, Self) {
        use pulldown_cmark::{CodeBlockKind, Event, Parser, Tag, TagEnd};

        let (body, _) = pulldown_cmark_mdcat::split_frontmatter(source);
        let first_source_row = source[..source.len() - body.len()]
            .bytes()
            .filter(|&b| b == b'\n')
            .count();
        let input_starts = line_starts(input);
        let first_input_row = if first_source_row == 0 {
            0
        } else {
            let body_rows = body.bytes().filter(|&byte| byte == b'\n').count() + 1;
            input_starts.len().saturating_sub(body_rows)
        };
        // Generated frontmatter tables precede the original body and have no source rows.
        let source_line = |input_row: usize| {
            input_row
                .checked_sub(first_input_row)
                .map(|row| row + first_source_row)
        };
        let input_row = |offset| {
            input_starts
                .partition_point(|&start| start <= offset)
                .saturating_sub(1)
        };
        let mut sources = Self::default();
        let mut in_code = false;
        let mut on_new_line = true;
        let events = Parser::new_ext(input, options).into_offset_iter().map(|(event, offset)| {
            match &event {
                Event::Start(Tag::TableHead | Tag::TableRow) => {
                    sources.table_lines.push(source_line(input_row(offset.start)));
                }
                Event::Start(Tag::CodeBlock(kind)) => {
                    in_code = !matches!(kind, CodeBlockKind::Fenced(name) if name.eq_ignore_ascii_case("mermaid"));
                    if in_code {
                        sources.code_lines.push(Vec::new());
                        on_new_line = true;
                    }
                }
                Event::Text(text) if in_code && !text.is_empty() => {
                    let start = input_row(offset.start);
                    if let Some(lines) = sources.code_lines.last_mut() {
                        lines.extend((0..text.lines().count()).filter(|&index| index > 0 || on_new_line).map(|index| source_line(start + index)));
                    }
                    on_new_line = text.ends_with('\n');
                }
                Event::End(TagEnd::CodeBlock) => in_code = false,
                _ => {}
            }
            event
        }).collect();
        (events, sources)
    }

    pub(crate) fn rendered(
        &self,
        table_rows: &[(usize, usize)],
        code_rows: &[usize],
        output: &mut SourceRows,
    ) {
        if self.table_lines.len() == table_rows.len() {
            output.extend(self.table_lines.iter().zip(table_rows).filter_map(
                |(&line, &(first, last))| {
                    let line = line?;
                    Some((line..line + 1, first..last + 1))
                },
            ));
        }
        if self.code_lines.len() == code_rows.len() {
            for (lines, start) in self.code_lines.iter().zip(code_rows) {
                output.extend(lines.iter().enumerate().filter_map(|(offset, line)| {
                    let line = (*line)?;
                    Some((line..line + 1, start + offset..start + offset + 1))
                }));
            }
        }
        output.sort_unstable_by_key(|(_, rows)| rows.start);
    }
}

pub(crate) fn line_starts(source: &str) -> Vec<usize> {
    std::iter::once(0)
        .chain(
            source
                .bytes()
                .enumerate()
                .filter_map(|(index, byte)| (byte == b'\n').then_some(index + 1)),
        )
        .collect()
}

#[derive(Clone, PartialEq, Eq)]
struct Snapshot {
    root: PathBuf,
    relative: PathBuf,
    len: u64,
    modified: SystemTime,
    json: bool,
}

pub(crate) struct FileChanges {
    snapshot: Snapshot,
    changes: Option<Changes>,
}

impl FileChanges {
    pub(crate) fn new(path: &Path, root: &Path, metadata: &Metadata, json: bool) -> Option<Self> {
        Some(Self {
            snapshot: Snapshot {
                root: root.to_owned(),
                relative: path.strip_prefix(root).ok()?.to_owned(),
                len: metadata.len(),
                modified: metadata.modified().ok()?,
                json,
            },
            changes: None,
        })
    }

    pub(crate) fn changes(&self) -> Option<&Changes> {
        self.changes.as_ref()
    }

    pub(crate) fn changed_on_disk(&self, path: &Path) -> bool {
        fs::symlink_metadata(path)
            .is_ok_and(|metadata| metadata.is_file() && !self.snapshot.matches_metadata(&metadata))
    }
}

#[derive(Default)]
pub(crate) struct Changes {
    pub(crate) lines: Vec<Range<usize>>,
    pub(crate) bytes: Vec<Range<usize>>,
    pub(crate) added: usize,
    pub(crate) removed: usize,
    formatted_lines: Option<Vec<Range<usize>>>,
}

impl Changes {
    pub(crate) fn display_lines(&self, formatted: bool) -> Option<&[Range<usize>]> {
        if formatted && !self.lines.is_empty() {
            self.formatted_lines.as_deref()
        } else {
            Some(&self.lines)
        }
    }
}

#[derive(Default)]
pub(crate) struct Worker {
    pending: Option<Receiver<(Snapshot, Changes)>>,
}

impl Worker {
    /// Only run one Git job at a time. If the user navigates away while it is
    /// running, the next poll schedules the current file instead of queuing it.
    pub(crate) fn poll(&mut self, file: &mut FileChanges, formatted: Option<&str>) {
        let ready = |changes: &Changes| changes.display_lines(formatted.is_some()).is_some();
        if file.changes.as_ref().is_some_and(ready) {
            return;
        }
        if let Some(pending) = &self.pending {
            let result = pending.try_recv();
            if matches!(result, Err(TryRecvError::Empty)) {
                return;
            }
            self.pending = None;
            if let Ok((snapshot, changes)) = result {
                if snapshot == file.snapshot {
                    let done = ready(&changes);
                    file.changes = Some(changes);
                    if done {
                        return;
                    }
                }
            }
        }

        let snapshot = file.snapshot.clone();
        let formatted = formatted.map(str::to_owned);
        let (sender, receiver) = mpsc::channel();
        let worker = std::thread::Builder::new().name("mdcat-file-changes".into());
        if worker
            .spawn(move || {
                let changes = snapshot
                    .read_changes(formatted.as_deref())
                    .unwrap_or_default();
                let _ = sender.send((snapshot, changes));
            })
            .is_ok()
        {
            self.pending = Some(receiver);
        } else {
            file.changes = Some(Changes::default());
        }
    }
}

impl Snapshot {
    fn matches(&self, path: &Path) -> bool {
        fs::symlink_metadata(path)
            .is_ok_and(|metadata| metadata.is_file() && self.matches_metadata(&metadata))
    }

    fn matches_metadata(&self, metadata: &Metadata) -> bool {
        metadata.len() == self.len && metadata.modified().is_ok_and(|time| time == self.modified)
    }

    fn formatted_rows(
        &self,
        changes: &Changes,
        input: &str,
        head: &str,
    ) -> Option<Vec<Range<usize>>> {
        let path = self.root.join(&self.relative);
        let source = fs::read_to_string(&path).ok()?;
        Some(
            if let Some(rows) = project_formatted_lines(&changes.lines, &source, input) {
                rows
            } else if changes.removed == 0 && changes.added == source.lines().count() {
                formatted_diff_rows("", input)
            } else {
                // Sorting includes and rewriting tokens can break source order. Run the
                // same formatter on the Git baseline so formatter edits cancel out.
                let mut reference = OsString::from(head);
                reference.push(":./");
                reference.push(&self.relative);
                let original = git(
                    &self.root,
                    &[OsStr::new("cat-file"), OsStr::new("blob"), &reference],
                    &[],
                )
                .ok()?;
                let original = std::str::from_utf8(&original).ok()?;
                let baseline = crate::code_format::format(original).ok()?;
                formatted_diff_rows(&baseline, input)
            },
        )
    }

    fn read_changes(&self, formatted: Option<&str>) -> Option<Changes> {
        let path = self.root.join(&self.relative);
        if !self.matches(&path) {
            return None;
        }
        let paths = std::slice::from_ref(&self.relative);
        let status = git(
            &self.root,
            &[
                "status",
                "--porcelain=v2",
                "-z",
                "--branch",
                "--no-ahead-behind",
                "--untracked-files=all",
                "--no-renames",
            ],
            paths,
        )
        .ok()?;
        let records = || status.split(|&byte| byte == 0);
        let untracked = records().any(|entry| entry.starts_with(b"? "));
        let tracked_changes =
            records().any(|entry| entry.starts_with(b"1 ") || entry.starts_with(b"u "));
        let head = records()
            .find_map(|entry| entry.strip_prefix(b"# branch.oid "))
            .and_then(|oid| std::str::from_utf8(oid).ok())
            .unwrap_or("HEAD");
        let mut changes = if untracked || (head == "(initial)" && tracked_changes) {
            let source = fs::read_to_string(&path).ok()?;
            let added = source.lines().count();
            Changes {
                added,
                lines: (added > 0).then_some(0..added).into_iter().collect(),
                bytes: (self.json && !source.is_empty())
                    .then_some(0..source.len())
                    .into_iter()
                    .collect(),
                ..Changes::default()
            }
        } else if tracked_changes {
            let patch = git(
                &self.root,
                &[
                    "diff",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-color",
                    "--no-renames",
                    "--unified=0",
                    "--inter-hunk-context=0",
                    "--word-diff=none",
                    "--output-indicator-new=+",
                    "--output-indicator-old=-",
                    head,
                ],
                paths,
            )
            .ok()?;
            let source = if self.json {
                Some(fs::read_to_string(&path).ok()?)
            } else {
                None
            };
            patch_changes(&patch, source.as_deref())
        } else {
            Changes::default()
        };
        if let Some(input) = formatted.filter(|_| !changes.lines.is_empty()) {
            changes.formatted_lines = Some(
                self.formatted_rows(&changes, input, head)
                    .unwrap_or_default(),
            );
        }
        self.matches(&path).then_some(changes)
    }
}

fn patch_changes(patch: &[u8], source: Option<&str>) -> Changes {
    let mut changes = Changes::default();
    let starts = source.map(line_starts);
    let deadline = Instant::now() + Duration::from_millis(100);
    let mut lines = patch.split(|&byte| byte == b'\n').peekable();
    while let Some(header) = lines.next() {
        let Some((removed, new)) = changed_hunk(header) else {
            continue;
        };
        changes.removed += removed;
        changes.added += new.len();
        if new.is_empty() {
            continue;
        }
        changes.lines.push(new.clone());
        let Some((source, starts)) = source.zip(starts.as_ref()) else {
            continue;
        };
        let mut old = Vec::new();
        let mut line_number = new.start;
        while let Some(line) = lines.next_if(|line| !line.starts_with(b"@@ -")) {
            if let Some(line) = line.strip_prefix(b"-") {
                old.push(line);
            } else if let Some(line) = line.strip_prefix(b"+") {
                let Some(&start) = starts.get(line_number) else {
                    break;
                };
                let end = starts
                    .get(line_number + 1)
                    .map_or(source.len(), |offset| offset - 1);
                let current = &source[start..end];
                // Git may normalize CRLF on disk while retaining the same source lines.
                if current.strip_suffix('\r').unwrap_or(current).as_bytes()
                    == line.strip_suffix(b"\r").unwrap_or(line)
                {
                    let old_line = old
                        .get(line_number - new.start)
                        .and_then(|line| std::str::from_utf8(line).ok());
                    if let Some(old_line) = old_line {
                        let before = json_tokens(old_line);
                        let after = json_tokens(current);
                        let diff = similar::TextDiff::configure()
                            .deadline(deadline)
                            .diff_slices(&before, &after);
                        for op in diff.ops() {
                            if op.tag() == similar::DiffTag::Equal {
                                continue;
                            }
                            for token in &after[op.new_range()] {
                                let offset =
                                    start + (token.as_ptr().addr() - current.as_ptr().addr());
                                changes.bytes.push(offset..offset + token.len());
                            }
                        }
                    } else if start < end {
                        changes.bytes.push(start..end);
                    }
                }
                line_number += 1;
            }
        }
    }
    changes
}

fn json_tokens(mut source: &str) -> Vec<&str> {
    let is_separator = |ch: char| matches!(ch, '{' | '}' | '[' | ']' | ',' | ':' | '"');
    let mut tokens = Vec::new();
    source = source.trim_start();
    while let Some(first) = source.chars().next() {
        let length = if first == '"' {
            let mut escaped = false;
            source
                .char_indices()
                .skip(1)
                .find_map(|(index, ch)| {
                    let end = (!escaped && ch == '"').then_some(index + 1);
                    escaped = !escaped && ch == '\\';
                    end
                })
                .unwrap_or(source.len())
        } else if is_separator(first) {
            first.len_utf8()
        } else {
            source
                .find(|ch: char| ch.is_whitespace() || is_separator(ch))
                .unwrap_or(source.len())
        };
        let (token, rest) = source.split_at(length);
        tokens.push(token);
        source = rest.trim_start();
    }
    tokens
}

fn project_formatted_lines(
    ranges: &[Range<usize>],
    source: &str,
    input: &str,
) -> Option<Vec<Range<usize>>> {
    fn content(line: &str) -> impl Iterator<Item = char> + '_ {
        line.chars().filter(|ch| !ch.is_whitespace())
    }
    if content(source).ne(content(input)) {
        return None;
    }
    let ends: Vec<_> = input
        .lines()
        .scan(0, |total, line| {
            *total += content(line).count();
            Some(*total)
        })
        .collect();
    let mut source_lines = source.lines();
    let mut previous_end = 0;
    let mut offset = 0;
    let mut projected: Vec<Range<usize>> = Vec::new();
    for range in ranges {
        offset += source_lines
            .by_ref()
            .take(range.start - previous_end)
            .map(|line| content(line).count())
            .sum::<usize>();
        let start = offset;
        offset += source_lines
            .by_ref()
            .take(range.len())
            .map(|line| content(line).count())
            .sum::<usize>();
        previous_end = range.end;
        if start == offset {
            continue;
        }
        let start_row = ends.partition_point(|&end| end <= start);
        let end_row = 1 + ends.partition_point(|&end| end < offset);
        if let Some(last) = projected.last_mut().filter(|last| start_row <= last.end) {
            last.end = end_row;
        } else {
            projected.push(start_row..end_row);
        }
    }
    Some(projected)
}

fn formatted_diff_rows(baseline: &str, input: &str) -> Vec<Range<usize>> {
    similar::TextDiff::configure()
        .algorithm(similar::Algorithm::Patience)
        .deadline(Instant::now() + Duration::from_millis(100))
        .diff_lines(baseline, input)
        .ops()
        .iter()
        .filter_map(|op| {
            let rows = op.new_range();
            (op.tag() != similar::DiffTag::Equal && !rows.is_empty()).then_some(rows)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn working_tree_highlights_staged_and_unstaged_additions_but_skips_deletions() {
        let (dir, _) = crate::git_links::tests::repository();
        let root = dir.path();
        let file = PathBuf::from("example.txt");
        let path = root.join(&file);
        fs::write(&path, "head\nbefore\nsame\nremove\nend\n").unwrap();
        git(root, &["add"], std::slice::from_ref(&file)).unwrap();
        git(
            root,
            &[
                "-c",
                "user.name=Viewer Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgSign=false",
                "commit",
                "-qm",
                "Add test lines",
            ],
            &[],
        )
        .unwrap();
        let changes = |path: &Path| {
            FileChanges::new(path, root, &fs::metadata(path).unwrap(), false)
                .unwrap()
                .snapshot
                .read_changes(None)
                .unwrap()
                .lines
        };
        assert!(changes(&path).is_empty());

        fs::write(&path, "head\nstaged\nsame\nremove\nend\n").unwrap();
        git(root, &["add"], std::slice::from_ref(&file)).unwrap();
        fs::write(&path, "head\nstaged\nsame\nend\nfresh\n").unwrap();
        assert_eq!(changes(&path), [1..2, 4..5]);

        let added = root.join("new [file].txt");
        fs::write(&added, "one\ntwo").unwrap();
        assert_eq!(changes(&added), Vec::from([0..2]));
        let ignored = root.join("ignored.txt");
        fs::write(&ignored, "ignore me\n").unwrap();
        fs::write(root.join(".gitignore"), "ignored.txt\n").unwrap();
        assert!(changes(&ignored).is_empty());
    }

    #[test]
    fn formatted_rows_follow_changed_source_even_when_it_spans_multiple_display_rows() {
        let source = "int before;\nvoid f(){g();}\nint after;\n";
        let formatted = "int before;\nvoid f() {\n    g();\n}\nint after;\n";
        let changes = Vec::from([1..2]);
        assert_eq!(
            project_formatted_lines(&changes, source, formatted),
            Some(Vec::from([1..4]))
        );
    }

    #[test]
    fn formatted_diff_marks_new_includes_and_changed_code_after_reordering() {
        let source =
            "#include <z>\n#include <a>\n#include <m>\nint unchanged;\nint f(){return 2;}\n";
        let baseline = "#include <a>\n#include <z>\nint unchanged;\nint f() {\n    return 1;\n}\n";
        let input = "#include <a>\n#include <m>\n#include <z>\nint unchanged;\nint f() {\n    return 2;\n}\n";
        let changes = [2..3, 4..5];
        assert!(project_formatted_lines(&changes, source, input).is_none());
        assert_eq!(formatted_diff_rows(baseline, input), [1..2, 5..6]);
    }

    #[test]
    fn compact_json_highlights_only_changed_fields_and_counts_replacements() {
        let before = r#"{"keep":123,"short":"longer","other":false,"end":[11,22]}"#;
        let after = r#"{"keep":123,"short":"long","other":true,"end":[11,22]}"#;
        let patch = format!("@@ -1 +1 @@\n-{before}\n+{after}\n");
        let changes = patch_changes(patch.as_bytes(), Some(after));
        assert_eq!((changes.added, changes.removed), (1, 1));
        let json = crate::json_view::JsonView::parse(after).unwrap();
        let mut sources = Vec::new();
        json.source_rows(&mut sources);
        let rendered = json.render(after, true);
        let highlighted: Vec<_> = project(&changes.bytes, sources)
            .into_iter()
            .flatten()
            .map(|row| rendered.lines[row].to_string())
            .collect();
        assert_eq!(
            highlighted,
            ["  \"short\": \"long\",", "  \"other\": true,"]
        );
    }
}
