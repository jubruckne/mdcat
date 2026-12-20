//! Working-tree line changes for text files visited during a viewer session.

use std::{
    collections::{HashMap, VecDeque},
    ffi::{OsStr, OsString},
    fs::{self, Metadata},
    hash::{BuildHasher, BuildHasherDefault, DefaultHasher},
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        mpsc::{self, Receiver},
        Arc,
    },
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

/// Marker ranges for older changes followed by recent changes.
#[derive(Clone, Default)]
pub(crate) struct MarkerRanges(pub(crate) [Vec<Range<usize>>; 2]);

impl MarkerRanges {
    fn newest(ranges: &[Range<usize>]) -> Self {
        Self([Vec::new(), ranges.to_vec()])
    }

    pub(crate) fn project(
        &self,
        rows: impl Iterator<Item = (Range<usize>, Range<usize>)> + Clone,
    ) -> Self {
        Self(std::array::from_fn(|shade| {
            project(&self.0[shade], rows.clone())
        }))
    }
}

#[derive(Clone, Default)]
struct ChangeAges {
    source: Option<Arc<LineAges>>,
    formatted: Option<Arc<LineAges>>,
}

#[derive(Default)]
struct LineAges {
    signatures: Vec<u64>,
    // None marks lines already present in the first Git diff.
    changed: Vec<(usize, Option<Instant>)>,
    initial: bool,
    buckets: MarkerRanges,
}

impl LineAges {
    fn observe(
        source: &str,
        ranges: &[Range<usize>],
        seen: Instant,
        previous: Option<&Self>,
    ) -> Self {
        let hasher = BuildHasherDefault::<DefaultHasher>::default();
        let signatures: Vec<_> = source.lines().map(|line| hasher.hash_one(line)).collect();
        let mut changed: Vec<_> = ranges
            .iter()
            .cloned()
            .flatten()
            .filter(|&row| row < signatures.len())
            .map(|row| (row, previous.map(|_| seen)))
            .collect();
        if let Some(previous) = previous {
            let mut retain = |old: Range<usize>, new: Range<usize>| {
                let first = changed.partition_point(|&(row, _)| row < new.start);
                for (row, seen) in changed[first..]
                    .iter_mut()
                    .take_while(|(row, _)| *row < new.end)
                {
                    let old_row = old.start + (*row - new.start);
                    if let Ok(index) = previous
                        .changed
                        .binary_search_by_key(&old_row, |&(row, _)| row)
                    {
                        *seen = previous.changed[index].1;
                    }
                }
            };
            if previous.signatures == signatures {
                retain(0..signatures.len(), 0..signatures.len());
            } else {
                let ops = similar::capture_diff_slices_deadline(
                    similar::Algorithm::Patience,
                    &previous.signatures,
                    &signatures,
                    Some(Instant::now() + Duration::from_millis(100)),
                );
                for op in ops.iter().filter(|op| op.tag() == similar::DiffTag::Equal) {
                    retain(op.old_range(), op.new_range());
                }
            }
        }
        // An unchanged refresh keeps the initial diff bright. Even a deletion
        // ends that state, though it leaves no new line to timestamp.
        let initial = previous.is_none_or(|old| {
            old.initial && old.signatures == signatures && old.changed == changed
        });
        let buckets = Self::buckets(&changed, initial);
        Self {
            signatures,
            changed,
            initial,
            buckets,
        }
    }

    fn buckets(changed: &[(usize, Option<Instant>)], initial: bool) -> MarkerRanges {
        const RECENT_WINDOW: Duration = Duration::from_secs(5 * 60);
        let newest = changed.iter().filter_map(|&(_, seen)| seen).max();
        let mut buckets = MarkerRanges::default();
        for &(row, seen) in changed {
            let recent = newest
                .zip(seen)
                .is_some_and(|(latest, edit)| latest.duration_since(edit) <= RECENT_WINDOW);
            let shade = usize::from(initial || recent);
            let ranges = &mut buckets.0[shade];
            if let Some(last) = ranges.last_mut().filter(|last| last.end == row) {
                last.end += 1;
            } else {
                ranges.push(row..row + 1);
            }
        }
        buckets
    }
}

#[derive(Default)]
pub(crate) struct MarkdownSources {
    pub(crate) table_lines: Vec<Option<usize>>,
    // Logical row offsets of Markdown headers. TSV has no source delimiter line.
    markdown_headers: Vec<usize>,
    code_lines: Vec<Vec<Option<usize>>>,
    prose_lines: Vec<Range<usize>>,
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
                Event::Start(Tag::Paragraph | Tag::Heading { .. } | Tag::Item | Tag::HtmlBlock) => {
                    let first = input_row(offset.start);
                    // Nested list items and loose paragraphs get their own markers.
                    let last = if matches!(event, Event::Start(Tag::Item)) {
                        first
                    } else {
                        input_row(offset.end.saturating_sub(1))
                    };
                    if let Some(start) = source_line(first) {
                        sources.prose_lines.push(start..start + (last - first) + 1);
                    }
                }
                Event::Start(Tag::TableHead | Tag::TableRow) => {
                    if matches!(event, Event::Start(Tag::TableHead)) {
                        sources.markdown_headers.push(sources.table_lines.len());
                    }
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
        prose_rows: &[Range<usize>],
        skipped_title: bool,
        output: &mut SourceRows,
    ) {
        // Match from the end so a generated table of contents has no source positions.
        let prose = self.prose_lines.iter().skip(usize::from(skipped_title));
        output.extend(
            prose
                .rev()
                .zip(prose_rows.iter().rev())
                .map(|(lines, rows)| (lines.clone(), rows.clone())),
        );
        if self.table_lines.len() == table_rows.len() {
            // Extend only the change mapping. Hit testing and sorting still use
            // the content rows, excluding the rules drawn by the renderer.
            let mut headers = self.markdown_headers.iter().copied().peekable();
            for (index, &(first, last)) in table_rows.iter().enumerate() {
                let markdown_header = headers.next_if_eq(&index).is_some();
                let header = markdown_header || index == 0;
                let Some(line) = self.table_lines[index] else { continue };
                let start = if header { first.saturating_sub(1) } else { first };
                // A separator between wrapped rows belongs to the preceding row.
                // The final row owns the bottom rule, even in a header-only table.
                let end = if index + 1 == table_rows.len() || headers.peek() == Some(&(index + 1)) {
                    last + 2 + usize::from(header)
                } else {
                    table_rows[index + 1].0
                };
                output.push((line..line + 1, start..end));
                if markdown_header {
                    // An alignment-only edit changes the rule beneath the header.
                    output.push((line + 1..line + 2, last + 1..last + 2));
                }
            }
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
    git: bool,
}

pub(crate) struct FileChanges {
    snapshot: Snapshot,
    observed: Instant,
    changes: Option<Changes>,
}

impl FileChanges {
    pub(crate) fn new(
        path: &Path,
        project: Option<&Path>,
        metadata: &Metadata,
        json: bool,
    ) -> Option<Self> {
        let root = project.or_else(|| path.parent())?;
        Some(Self {
            snapshot: Snapshot {
                root: root.to_owned(),
                relative: path.strip_prefix(root).ok()?.to_owned(),
                len: metadata.len(),
                modified: metadata.modified().ok()?,
                json,
                git: project.is_some(),
            },
            observed: Instant::now(),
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
    lines: Vec<Range<usize>>,
    pub(crate) deletions: Vec<usize>,
    bytes: Vec<Range<usize>>,
    pub(crate) added: usize,
    pub(crate) removed: usize,
    pub(crate) in_head: bool,
    formatted_lines: Option<Vec<Range<usize>>>,
    ages: ChangeAges,
}

impl Changes {
    fn display_lines(&self, formatted: bool) -> Option<&[Range<usize>]> {
        if formatted && !self.lines.is_empty() {
            self.formatted_lines.as_deref()
        } else {
            Some(&self.lines)
        }
    }

    pub(crate) fn markers(
        &self,
        formatted: bool,
        json_source: Option<&str>,
    ) -> Option<MarkerRanges> {
        let lines = self.display_lines(formatted)?;
        let ages = if formatted {
            &self.ages.formatted
        } else {
            &self.ages.source
        };
        let Some(ages) = ages else {
            return Some(MarkerRanges::newest(if json_source.is_some() {
                &self.bytes
            } else {
                lines
            }));
        };
        let mut buckets = ages.buckets.clone();
        if let Some(source) = json_source {
            // JSON rows use byte ranges for individual fields. Restrict each age
            // bucket to the changed fields that intersect its source lines.
            let starts = line_starts(source);
            for bucket in &mut buckets.0 {
                *bucket = bucket
                    .iter()
                    .flat_map(|lines| {
                        let start = starts[lines.start];
                        let end = starts.get(lines.end).copied().unwrap_or(source.len());
                        let first = self.bytes.partition_point(|range| range.end <= start);
                        self.bytes[first..]
                            .iter()
                            .take_while(move |range| range.start < end)
                            .map(move |range| range.start.max(start)..range.end.min(end))
                    })
                    .collect();
            }
        }
        Some(buckets)
    }
}

const POLL_INTERVAL: Duration = Duration::from_secs(1);
const PRIORITY_WINDOW: Duration = Duration::from_secs(5 * 60);

struct Visit {
    snapshot: Snapshot,
    formatted: Option<String>,
    updates: mpsc::Sender<Update>,
}

enum Update {
    Ready(Changes),
    Reload,
}

pub(crate) struct Worker {
    visits: mpsc::Sender<Option<Visit>>,
    current: Option<(Instant, bool)>,
    updates: Option<Receiver<Update>>,
}

impl Worker {
    pub(crate) fn new() -> std::io::Result<Self> {
        let (visits, receiver) = mpsc::channel();
        std::thread::Builder::new()
            .name("mdcat-file-changes".into())
            .spawn(move || Tracker::default().run(receiver))?;
        Ok(Self {
            visits,
            current: None,
            updates: None,
        })
    }

    pub(crate) fn leave(&mut self) {
        if self.current.take().is_some() {
            self.updates = None;
            let _ = self.visits.send(None);
        }
    }

    /// Each visit has its own reply channel so a late result cannot replace
    /// the markers of a newer document, even on a quick return to the same path.
    pub(crate) fn poll(&mut self, file: &mut FileChanges, formatted: Option<&str>) -> bool {
        let key = (file.observed, formatted.is_some());
        if self.current != Some(key) {
            let (updates, receiver) = mpsc::channel();
            let visit = Visit {
                snapshot: file.snapshot.clone(),
                formatted: formatted.map(str::to_owned),
                updates,
            };
            file.changes = None;
            self.current = Some(key);
            self.updates = Some(receiver);
            let _ = self.visits.send(Some(visit));
        }
        let mut reload = false;
        if let Some(updates) = &self.updates {
            for update in updates.try_iter() {
                match update {
                    Update::Ready(changes) => file.changes = Some(changes),
                    Update::Reload => reload = true,
                }
            }
        }
        reload
    }
}

struct TrackedFile {
    snapshot: Snapshot,
    ages: ChangeAges,
    formatted: bool,
}

impl TrackedFile {
    fn observe(&mut self, snapshot: Snapshot, formatted: Option<&str>) -> Option<Changes> {
        self.formatted |= formatted.is_some();
        let changes =
            snapshot.read_changes(formatted, Some((Instant::now(), self.ages.clone())))?;
        self.snapshot = snapshot;
        self.ages = if changes.lines.is_empty() {
            // A clean visit is a baseline too. The next edit has a known age.
            let clean = Arc::new(LineAges::default());
            ChangeAges {
                source: Some(clean.clone()),
                formatted: Some(clean),
            }
        } else {
            changes.ages.clone()
        };
        Some(changes)
    }
}

#[derive(Default)]
struct Tracker {
    files: HashMap<PathBuf, TrackedFile>,
    background: VecDeque<PathBuf>,
    active: Option<(PathBuf, mpsc::Sender<Update>)>,
    // Reuse the tick's diff when the viewer reloads that exact version.
    refreshed: Option<(Snapshot, Changes)>,
}

impl Tracker {
    fn run(mut self, visits: Receiver<Option<Visit>>) {
        let mut next = Instant::now() + POLL_INTERVAL;
        loop {
            let wait = next.saturating_duration_since(Instant::now());
            match visits.recv_timeout(wait) {
                Ok(visit) => self.visit(visit),
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
                Err(mpsc::RecvTimeoutError::Timeout) => (),
            }
            if Instant::now() >= next {
                next = Instant::now() + POLL_INTERVAL;
                self.tick();
            }
        }
    }

    fn visit(&mut self, visit: Option<Visit>) {
        let refreshed = self.refreshed.take();
        if let Some((path, _)) = self.active.take() {
            self.background.push_back(path);
        }
        let Some(Visit {
            snapshot,
            formatted,
            updates,
        }) = visit
        else {
            return;
        };
        let path = snapshot.root.join(&snapshot.relative);
        self.background.retain(|other| other != &path);
        let file = self
            .files
            .entry(path.clone())
            .or_insert_with(|| TrackedFile {
                snapshot: snapshot.clone(),
                ages: ChangeAges::default(),
                formatted: false,
            });
        // A document restored from navigation history may predate a background edit.
        if !snapshot.matches(&path) {
            let _ = updates.send(Update::Reload);
        } else if snapshot.git {
            let changes = refreshed
                .filter(|(version, changes)| {
                    *version == snapshot && changes.display_lines(formatted.is_some()).is_some()
                })
                .map(|(_, changes)| changes)
                .or_else(|| file.observe(snapshot, formatted.as_deref()))
                .unwrap_or_default();
            let _ = updates.send(Update::Ready(changes));
        } else {
            file.snapshot = snapshot;
        }
        self.active = Some((path, updates));
    }

    fn tick(&mut self) {
        if let Some((path, updates)) = &self.active {
            let file = self.files.get_mut(path).unwrap();
            if let Some(changes) = Self::check(path, file, Some(updates)) {
                self.refreshed = Some((file.snapshot.clone(), changes));
            }
        }
        for path in self.next_background(SystemTime::now()).into_iter().flatten() {
            Self::check(&path, self.files.get_mut(&path).unwrap(), None);
            self.background.push_back(path);
        }
    }

    fn next_background(&mut self, now: SystemTime) -> [Option<PathBuf>; 2] {
        // Always advance the full rotation. Prefer the least recently checked
        // active file for the second slot, using only cached modification times.
        let first = self.background.pop_front();
        let priority = self.background.iter().position(|path| {
            now.duration_since(self.files[path].snapshot.modified)
                .is_ok_and(|age| age < PRIORITY_WINDOW)
        });
        let second = self.background.remove(priority.unwrap_or(0));
        [first, second]
    }

    fn check(
        path: &Path,
        file: &mut TrackedFile,
        updates: Option<&mpsc::Sender<Update>>,
    ) -> Option<Changes> {
        let metadata = fs::symlink_metadata(path).ok()?;
        if !metadata.is_file() || file.snapshot.matches_metadata(&metadata) {
            return None;
        }
        let modified = metadata.modified().ok()?;
        let snapshot = Snapshot {
            len: metadata.len(),
            modified,
            ..file.snapshot.clone()
        };
        if let Some(updates) = updates {
            let _ = updates.send(Update::Reload);
        }
        if snapshot.git {
            // Keep tracking while the UI is asleep, including the formatted
            // line mapping for files previously viewed with clang-format.
            let formatted = file
                .formatted
                .then(|| crate::code_format::format(&mdcat::binary::read_text(path).ok()?).ok())
                .flatten();
            file.observe(snapshot, formatted.as_deref())
        } else {
            file.snapshot = snapshot;
            None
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

    fn head_file(&self, head: &str) -> OsString {
        let mut reference = OsString::from(head);
        reference.push(":./");
        reference.push(&self.relative);
        reference
    }

    fn formatted_rows(
        &self,
        changes: &Changes,
        source: &str,
        input: &str,
        head: &str,
    ) -> Option<Vec<Range<usize>>> {
        Some(
            if let Some(rows) = project_formatted_lines(&changes.lines, source, input) {
                rows
            } else if changes.removed == 0 && changes.added == source.lines().count() {
                formatted_diff_rows("", input)
            } else {
                // Sorting includes and rewriting tokens can break source order. Run the
                // same formatter on the Git baseline so formatter edits cancel out.
                let reference = self.head_file(head);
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

    fn read_changes(
        &self,
        formatted: Option<&str>,
        age_seed: Option<(Instant, ChangeAges)>,
    ) -> Option<Changes> {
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
        let mut source = None;
        let mut changes = if untracked || (head == "(initial)" && tracked_changes) {
            let text = source.insert(fs::read_to_string(&path).ok()?);
            let added = text.lines().count();
            Changes {
                added,
                lines: (added > 0).then_some(0..added).into_iter().collect(),
                bytes: (self.json && !text.is_empty())
                    .then_some(0..text.len())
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
            if self.json {
                source = Some(fs::read_to_string(&path).ok()?);
            }
            patch_changes(&patch, source.as_deref())
        } else {
            Changes::default()
        };
        if !untracked && head != "(initial)" {
            let reference = self.head_file(head);
            changes.in_head = git(
                &self.root,
                &[OsStr::new("cat-file"), OsStr::new("-t"), &reference],
                &[],
            )
            .is_ok_and(|kind| kind.trim_ascii() == b"blob");
        }
        if !changes.lines.is_empty() && (formatted.is_some() || age_seed.is_some()) {
            let source = match source.as_deref() {
                Some(source) => source,
                None => source.insert(fs::read_to_string(&path).ok()?),
            };
            if let Some(input) = formatted {
                changes.formatted_lines = Some(
                    self.formatted_rows(&changes, source, input, head)
                        .unwrap_or_default(),
                );
            }
            if let Some((observed, previous)) = age_seed {
                changes.ages.source = Some(Arc::new(LineAges::observe(
                    source,
                    &changes.lines,
                    observed,
                    previous.source.as_deref(),
                )));
                changes.ages.formatted = match formatted.zip(changes.formatted_lines.as_deref()) {
                    Some((input, lines)) => Some(Arc::new(LineAges::observe(
                        input,
                        lines,
                        observed,
                        previous.formatted.as_deref(),
                    ))),
                    None => previous.formatted,
                };
            }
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
            changes.deletions.push(new.start);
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

    fn visit_file(tracker: &mut Tracker, path: &Path, root: Option<&Path>) -> Receiver<Update> {
        let (updates, receiver) = mpsc::channel();
        let json = path.extension().is_some_and(|ext| ext == "json");
        let file = FileChanges::new(path, root, &fs::metadata(path).unwrap(), json).unwrap();
        tracker.visit(Some(Visit {
            snapshot: file.snapshot,
            formatted: None,
            updates,
        }));
        receiver
    }

    #[test]
    fn ticks_check_the_foreground_and_two_distinct_background_files_in_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let mut tracker = Tracker::default();
        let paths = ["a.json", "b.md", "c.rs", "d.txt", "e.cpp"].map(|name| dir.path().join(name));
        for path in &paths {
            fs::write(path, "1").unwrap();
            visit_file(&mut tracker, path, None);
        }
        let visible = visit_file(&mut tracker, &paths[4], None);
        let lengths = |tracker: &Tracker| {
            paths
                .each_ref()
                .map(|path| tracker.files[path].snapshot.len)
        };
        for path in &paths {
            fs::write(path, "22").unwrap();
        }
        tracker.tick();
        assert_eq!(lengths(&tracker), [2, 2, 1, 1, 2]);
        assert!(matches!(visible.try_recv(), Ok(Update::Reload)));
        for path in &paths {
            fs::write(path, "333").unwrap();
        }
        tracker.tick();
        assert_eq!(lengths(&tracker), [2, 2, 3, 3, 3]);
        assert!(matches!(visible.try_recv(), Ok(Update::Reload)));

        // Directory view leaves the foreground slot unused.
        tracker.visit(None);
        for path in &paths {
            fs::write(path, "4444").unwrap();
        }
        tracker.tick();
        assert_eq!(lengths(&tracker), [4, 4, 3, 3, 3]);
        tracker.tick();
        assert_eq!(lengths(&tracker), [4, 4, 4, 4, 3]);
        tracker.tick();
        assert_eq!(lengths(&tracker), [4, 4, 4, 4, 4]);
        visit_file(&mut tracker, &paths[1], None);
        assert_eq!(tracker.background.len(), 4);
        assert!(!tracker.background.contains(&paths[1]));
    }

    #[test]
    fn recent_files_get_extra_turns_without_starving_older_files() {
        let dir = tempfile::tempdir().unwrap();
        let mut tracker = Tracker::default();
        let paths = ["a", "b", "c", "d", "e"].map(|name| dir.path().join(name));
        let now = SystemTime::now();
        for (index, path) in paths.iter().enumerate() {
            fs::write(path, "text").unwrap();
            visit_file(&mut tracker, path, None);
            tracker.files.get_mut(path).unwrap().snapshot.modified =
                if index < 3 { now - PRIORITY_WINDOW } else { now };
        }
        tracker.visit(None);
        let mut turn = |time| {
            let pair = tracker.next_background(time).map(Option::unwrap);
            tracker.background.extend(pair.iter().cloned());
            pair.map(|path| paths.iter().position(|p| *p == path).unwrap())
        };
        assert_eq!(turn(now), [0, 3]);
        assert_eq!(turn(now), [1, 4]);
        assert_eq!(turn(now), [2, 3]);
        // After the priority window, both slots follow the normal queue.
        assert_eq!(turn(now + PRIORITY_WINDOW), [0, 1]);
        assert_eq!(turn(now + PRIORITY_WINDOW), [4, 2]);
    }

    #[test]
    fn worker_detects_edits_while_the_viewer_is_idle() {
        let (dir, _) = crate::git_links::tests::repository();
        let root = dir.path();
        let path = root.join("example.txt");
        fs::write(&path, "preexisting\n").unwrap();
        let load =
            || FileChanges::new(&path, Some(root), &fs::metadata(&path).unwrap(), false).unwrap();
        let mut worker = Worker::new().unwrap();
        let mut file = load();
        worker.poll(&mut file, None);
        let receive = |worker: &Worker| {
            worker
                .updates
                .as_ref()
                .unwrap()
                .recv_timeout(Duration::from_secs(8))
                .unwrap()
        };
        if file.changes.is_none() {
            assert!(matches!(receive(&worker), Update::Ready(_)));
        }
        fs::write(&path, "preexisting\nwhile idle\n").unwrap();
        // No UI polls or navigation commands until the timer fires.
        assert!(matches!(receive(&worker), Update::Reload));
        let mut next = load();
        worker.poll(&mut next, None);
        let changes = next.changes.unwrap_or_else(|| {
            let Update::Ready(changes) = receive(&worker) else {
                panic!("expected changes")
            };
            changes
        });
        assert_eq!(
            changes.markers(false, None).unwrap().0,
            [vec![0..1], vec![1..2]]
        );
    }

    #[test]
    fn background_edits_keep_their_observation_times_when_reopened() {
        let (dir, _) = crate::git_links::tests::repository();
        let root = dir.path();
        let mut tracker = Tracker::default();
        let json = root.join("visited.json");
        let md = root.join("visited.md");
        let code = root.join("visited.rs");
        for path in [&json, &md, &code] {
            fs::write(path, "1\n").unwrap();
            visit_file(&mut tracker, path, Some(root));
        }
        for path in [&json, &md, &code] {
            fs::write(path, "1\n22\n").unwrap();
        }
        tracker.tick();
        let ages =
            |tracker: &Tracker, path: &Path| tracker.files[path].ages.source.clone().unwrap();
        let observed = ages(&tracker, &json).changed[1].1.unwrap();
        for path in [&json, &md, &code] {
            assert_eq!(ages(&tracker, path).buckets.0, [vec![0..1], vec![1..2]]);
        }
        tracker.visit(None);
        fs::write(&json, "1\n22\n333\n").unwrap();
        tracker.tick();
        let before = ages(&tracker, &json);
        assert_eq!(before.changed[1].1, Some(observed));
        assert!(before.changed[2].1.unwrap() > observed);
        let reopened = visit_file(&mut tracker, &json, Some(root));
        let Update::Ready(changes) = reopened.recv().unwrap() else {
            panic!("expected changes")
        };
        assert_eq!(
            changes.ages.source.as_ref().unwrap().changed,
            before.changed
        );
        assert_eq!(
            changes.markers(false, Some("1\n22\n333\n")).unwrap().0,
            [vec![0..2], vec![2..9]]
        );
    }

    #[test]
    fn recent_changes_include_exactly_five_minutes_before_the_latest_edit() {
        let start = Instant::now();
        let latest = start + Duration::from_secs(301);
        let buckets = LineAges::buckets(
            &[
                (0, Some(latest)),
                (1, Some(start)),
                (2, Some(start + Duration::from_secs(1))),
                (3, Some(start + Duration::from_secs(2))),
            ],
            false,
        );
        assert_eq!(buckets.0, [vec![1..2], vec![0..1, 2..4]]);
    }

    #[test]
    fn initial_diff_stays_bright_until_an_edit_even_if_it_only_deletes_lines() {
        let now = Instant::now();
        let first = LineAges::observe("a\nb\n", &[0..2], now, None);
        let refresh = LineAges::observe("a\nb\n", &[0..2], now, Some(&first));
        assert_eq!(refresh.buckets.0, [vec![], vec![0..2]]);
        let deleted = LineAges::observe("a\n", &[0..1], now, Some(&refresh));
        assert_eq!(deleted.buckets.0, [vec![0..1], vec![]]);
    }

    #[test]
    fn edits_after_a_clean_snapshot_share_the_recent_window() {
        let now = Instant::now();
        let clean = LineAges::default();
        let first = LineAges::observe("a\n", &[0..1], now, Some(&clean));
        let next = LineAges::observe(
            "a\nb\n",
            &[0..2],
            now + Duration::from_secs(1),
            Some(&first),
        );
        assert_eq!(next.buckets.0, [vec![], vec![0..2]]);
    }

    #[test]
    fn line_ages_survive_insertions_and_restart_when_a_line_is_edited() {
        let start = Instant::now();
        let first = LineAges::observe("same\nearly edit\nsame again\n", &[1..2], start, None);
        assert_eq!(first.buckets.0, [vec![], vec![1..2]]);

        let second_seen = start + Duration::from_secs(150);
        let second = LineAges::observe(
            "same\nearly edit\nmiddle edit\nsame again\n",
            &[1..3],
            second_seen,
            Some(&first),
        );
        assert_eq!(second.buckets.0, [vec![1..2], vec![2..3]]);
        let third_seen = start + Duration::from_secs(301);
        let third = LineAges::observe(
            "new edit\nsame\nearly edit\nmiddle edit\nsame again\n",
            &[0..1, 2..4],
            third_seen,
            Some(&second),
        );
        assert_eq!(third.buckets.0, [vec![2..3], vec![0..1, 3..4]]);

        let revised = LineAges::observe(
            "new edit\nsame\nrevised edit\nmiddle edit\nsame again\n",
            &[0..1, 2..4],
            third_seen + Duration::from_secs(150),
            Some(&third),
        );
        assert_eq!(revised.buckets.0, [vec![3..4], vec![0..1, 2..3]]);
    }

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
            FileChanges::new(path, Some(root), &fs::metadata(path).unwrap(), false)
                .unwrap()
                .snapshot
                .read_changes(None, None)
                .unwrap()
        };
        let clean = changes(&path);
        assert!(clean.in_head);
        assert!(clean.lines.is_empty());

        fs::write(&path, "head\nstaged\nsame\nremove\nend\n").unwrap();
        git(root, &["add"], std::slice::from_ref(&file)).unwrap();
        fs::write(&path, "head\nstaged\nsame\nend\nfresh\n").unwrap();
        let tracked = changes(&path);
        assert!(tracked.in_head);
        assert_eq!(tracked.lines, [1..2, 4..5]);
        assert_eq!(tracked.deletions, [3]);

        let added = root.join("new [file].txt");
        fs::write(&added, "one\ntwo").unwrap();
        let untracked = changes(&added);
        assert!(!untracked.in_head);
        assert_eq!(untracked.lines, Vec::from([0..2]));
        git(root, &["add"], &[added.clone()]).unwrap();
        assert!(!changes(&added).in_head);
        let ignored = root.join("ignored.txt");
        fs::write(&ignored, "ignore me\n").unwrap();
        fs::write(root.join(".gitignore"), "ignored.txt\n").unwrap();
        let ignored = changes(&ignored);
        assert!(!ignored.in_head);
        assert!(ignored.lines.is_empty());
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
