//! Directory browser with file previews and optional Git status and diffs.
use anyhow::{Context, Result};
use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Scrollbar, ScrollbarOrientation, ScrollbarState},
};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet, HashSet},
    ffi::OsString,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
};

use crate::git_directory::{self, git};
use crate::image_view::{ImageSource, ImageView};

const DIFF_PREVIEW_FILE_LIMIT: u64 = 768 * 1024;

#[derive(Clone, PartialEq, Eq)]
struct Change {
    index: u8,
    old: Option<PathBuf>,
    stamp: Option<(u64, Option<std::time::SystemTime>)>,
}
#[derive(Clone, PartialEq, Eq)]
struct Entry {
    path: PathBuf,
    directory: bool,
    depth: usize,
}
pub enum Action {
    None,
    Open(PathBuf),
    Preview,
    Close,
}
enum Preview {
    Unchanged,
    Image(Box<ImagePreview>),
    Movie,
    Diff(crate::diff_view::DiffView),
    Text(Text<'static>),
}
struct ImagePreview {
    source: ImageSource,
    view: RefCell<ImageView>,
}

impl ImagePreview {
    fn load(path: &Path) -> Result<Self> {
        let source = if mdcat::is_svg_path(path) {
            // Merely moving the cursor should never load external SVG resources.
            ImageSource::Svg(pulldown_cmark_mdcat::resources::SvgImage::from_web_data(
                &std::fs::read(path)?,
            )?)
        } else {
            ImageSource::Raster(
                image::ImageReader::open(path)?
                    .with_guessed_format()?
                    .decode()?,
            )
        };
        Ok(Self {
            source,
            view: RefCell::new(ImageView::new(path.to_owned())),
        })
    }
}

#[derive(Clone)]
struct GrepLink {
    path: PathBuf,
    line: Option<usize>,
    start: usize,
    end: usize,
}
type RefreshResult = Result<(Option<PathBuf>, bool, Box<DirectoryView>)>;
#[derive(Clone)]
pub struct GrepSnapshot {
    query: Option<String>,
    last: String,
    files: BTreeSet<PathBuf>,
    changed_only: bool,
    selected: Option<PathBuf>,
    preview_scroll: usize,
    grep_all: bool,
}
pub struct DirectoryView {
    directory: PathBuf,
    root: PathBuf,
    in_git: bool,
    head: Option<Vec<u8>>,
    preview_stamp: Option<(u64, Option<std::time::SystemTime>)>,
    changes: BTreeMap<PathBuf, Change>,
    head_blobs: BTreeMap<PathBuf, String>,
    entries: Vec<Entry>,
    cursor: usize,
    list_scroll: usize,
    changed_only: bool,
    grep_query: Option<String>,
    grep_all: bool,
    grep_files: BTreeSet<PathBuf>,
    last_grep: String,
    grep_links: Vec<Option<GrepLink>>,
    preview: Preview,
    patch: Arc<str>,
    omitted_files: usize,
    preview_scroll: usize,
    preview_max: Cell<usize>,
    preview_focus: bool,
    dragging_scrollbar: Option<bool>,
    last_directory_click: Option<(PathBuf, std::time::Instant)>,
    text_selection: crate::text_selection::Selection,
    selection_text: RefCell<Text<'static>>,
    selection_width: usize,
    wide: Cell<bool>,
    pub height: usize,
    last_poll: std::time::Instant,
    pending_refresh: Option<std::sync::mpsc::Receiver<RefreshResult>>,
    recent: BTreeMap<PathBuf, Cell<Marker>>,
    marker_focused: bool,
}

#[derive(Clone, Copy)]
struct Marker {
    detected: std::time::Instant,
    caption_age: std::time::Duration,
    caption_visible: bool,
    age: std::time::Duration,
    updated: std::time::Instant,
    visible: bool,
    selected: bool,
}
impl Marker {
    fn new(now: std::time::Instant) -> Self {
        Self {
            detected: now,
            caption_age: std::time::Duration::ZERO,
            caption_visible: false,
            age: std::time::Duration::ZERO,
            updated: now,
            visible: false,
            selected: false,
        }
    }
    fn update(&mut self, now: std::time::Instant) {
        let elapsed = now.saturating_duration_since(self.updated);
        self.caption_age += if self.caption_visible { elapsed } else { elapsed / 4 };
        self.age += if !self.visible {
            elapsed / 4
        } else if self.selected {
            elapsed * 2
        } else {
            elapsed
        };
        self.updated = now;
    }
}

fn marker_stage(age: std::time::Duration) -> u8 {
    (age.as_secs() / 20).min(3) as u8
}

fn marker_symbol(age: std::time::Duration) -> Option<&'static str> {
    match marker_stage(age) {
        0 => Some("⦁"),
        1 => Some("•"),
        2 => Some("·"),
        _ => None,
    }
}

fn path_bytes(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(bytes).as_ref())
    }
}
impl DirectoryView {
    pub fn load(directory: &Path) -> Result<Self> {
        let directory = directory.canonicalize()?;
        let out = Command::new("git")
            .arg("-C")
            .arg(&directory)
            .args(["rev-parse", "--show-toplevel"])
            .output()
            .ok()
            .filter(|out| out.status.success());
        let root = out
            .as_ref()
            .map(|out| path_bytes(out.stdout.strip_suffix(b"\n").unwrap_or(&out.stdout)));
        let mut view = Self {
            in_git: root.is_some(),
            root: root.unwrap_or_else(|| directory.clone()),
            directory,
            head: None,
            preview_stamp: None,
            changes: BTreeMap::new(),
            head_blobs: BTreeMap::new(),
            entries: Vec::new(),
            cursor: 0,
            list_scroll: 0,
            changed_only: false,
            grep_query: None,
            grep_all: false,
            grep_files: BTreeSet::new(),
            last_grep: String::new(),
            grep_links: Vec::new(),
            preview: Preview::Text(Text::default()),
            patch: "".into(),
            omitted_files: 0,
            preview_scroll: 0,
            preview_max: Cell::new(0),
            preview_focus: false,
            dragging_scrollbar: None,
            last_directory_click: None,
            text_selection: Default::default(),
            selection_text: RefCell::new(Text::default()),
            selection_width: 0,
            wide: Cell::new(false),
            height: 20,
            last_poll: std::time::Instant::now(),
            pending_refresh: None,
            recent: BTreeMap::new(),
            marker_focused: true,
        };
        view.read_changes()?;
        view.changed_only = !view.changes.is_empty();
        view.rebuild()?;
        view.ensure_selection_visible();
        view.load_preview()?;
        Ok(view)
    }
    pub fn inherit_filter(&mut self, parent: &Self) -> Result<()> {
        if let Some(query) = &parent.grep_query {
            return self.search_grep(query);
        }
        // Keep grep in the f cycle without searching again on each descent.
        self.last_grep.clone_from(&parent.last_grep);
        self.grep_files = parent
            .grep_files
            .iter()
            .filter(|path| path.starts_with(&self.directory))
            .cloned()
            .collect();
        if !self.in_git || self.changed_only == parent.changed_only {
            return Ok(());
        }
        self.set_file_filter(parent.changed_only)
    }

    pub fn show_all(&mut self) -> Result<()> {
        self.set_file_filter(false)
    }

    fn set_file_filter(&mut self, changed_only: bool) -> Result<()> {
        self.pending_refresh = None;
        self.changed_only = changed_only;
        self.grep_query = None;
        self.grep_all = false;
        self.rebuild()?;
        self.ensure_selection_visible();
        self.load_preview()
    }

    pub fn refresh(&mut self) -> Result<()> {
        self.pending_refresh = None;
        self.last_poll = std::time::Instant::now();
        let selected = self.selected_path().map(Path::to_owned);
        let scroll = self.preview_scroll;
        let previous_changes = self.changes.clone();
        let previous_entries = self.entries.clone();
        self.read_changes()?;
        if let Some(query) = self.grep_query.clone() {
            self.run_grep(&query)?;
        }
        self.rebuild()?;
        self.mark_updates(&previous_changes, &previous_entries);
        self.load_preview()?;
        if self.selected_path() == selected.as_deref() {
            self.preview_scroll = scroll;
        }
        Ok(())
    }
    fn selected_path(&self) -> Option<&Path> {
        if self.grep_all {
            return None;
        }
        self.entries
            .get(self.cursor)
            .map(|entry| entry.path.as_path())
    }
    pub fn poll_timeout(&self) -> std::time::Duration {
        let refresh = if self.pending_refresh.is_some() {
            std::time::Duration::from_millis(100)
        } else {
            std::time::Duration::from_secs(2).saturating_sub(self.last_poll.elapsed())
        };
        self.recent.values().fold(refresh, |timeout, cell| {
            let mut marker = cell.get();
            marker.update(std::time::Instant::now());
            let next = std::time::Duration::from_secs(u64::from(marker_stage(marker.age) + 1) * 20);
            let remaining = next.saturating_sub(marker.age);
            timeout.min(if !marker.visible {
                remaining * 4
            } else if marker.selected {
                remaining / 2
            } else {
                remaining
            })
        })
    }
    pub fn set_marker_focus(&mut self, focused: bool) {
        self.set_marker_focus_at(focused, std::time::Instant::now());
    }

    fn set_marker_focus_at(&mut self, focused: bool, now: std::time::Instant) {
        self.marker_focused = focused;
        for cell in self.recent.values() {
            let mut marker = cell.get();
            marker.update(now);
            marker.caption_visible = false;
            if !focused {
                marker.visible = false;
                marker.selected = false;
            }
            cell.set(marker);
        }
    }

    pub fn refresh_on_focus(&mut self) {
        self.pending_refresh = None;
        self.last_poll = std::time::Instant::now() - std::time::Duration::from_secs(2);
    }
    pub fn caption_marker(
        &self,
        foreground: &Path,
        opened: std::time::Instant,
        visible: bool,
        now: std::time::Instant,
    ) -> Option<&'static str> {
        // The caption and its covered directory rows can have different visibility.
        self.recent
            .iter()
            .filter_map(|(path, cell)| {
                let mut marker = cell.get();
                let shown = visible && path != foreground && marker.detected > opened;
                if shown != marker.caption_visible {
                    marker.update(now);
                    marker.caption_visible = shown;
                    cell.set(marker);
                }
                shown.then_some(marker.caption_age)
            })
            .min()
            .and_then(marker_symbol)
    }
    // Called after caption_marker has applied the current foreground and visibility.
    pub fn caption_files(&self) -> impl Iterator<Item = &Path> {
        self.recent.iter().filter_map(|(path, cell)| {
            let marker = cell.get();
            (marker.caption_visible && marker_symbol(marker.caption_age).is_some())
                .then(|| path.strip_prefix(&self.directory).unwrap_or(path))
        })
    }

    pub fn poll_refresh(&mut self) -> Result<bool> {
        let expired = self.expire_markers(std::time::Instant::now());
        if self.marker_focused && self.grep_query.is_some() {
            self.pending_refresh = None;
            self.last_poll = std::time::Instant::now();
            return Ok(expired);
        }
        if let Some(receiver) = &self.pending_refresh {
            match receiver.try_recv() {
                Ok(result) => {
                    self.pending_refresh = None;
                    let (selected, changed_only, next) = result?;
                    // Ignore a preview requested before the user changed selection or filter.
                    if changed_only != self.changed_only
                        || selected.as_deref() != self.selected_path()
                    {
                        return Ok(expired);
                    }
                    let text_changed = match (&self.preview, &next.preview) {
                        (_, Preview::Unchanged) => false,
                        (Preview::Text(a), Preview::Text(b)) => a != b,
                        (Preview::Diff(_), Preview::Diff(_)) => false,
                        _ => true,
                    };
                    let changed = self.entries != next.entries
                        || self.changes != next.changes
                        || self.patch != next.patch
                        || self.omitted_files != next.omitted_files
                        || text_changed;
                    if changed {
                        if self.selected_path() != next.selected_path() {
                            self.preview_scroll = 0;
                        }
                        let previous_changes = std::mem::replace(&mut self.changes, next.changes);
                        let previous_entries = std::mem::replace(&mut self.entries, next.entries);
                        self.mark_updates(&previous_changes, &previous_entries);
                        self.cursor = next.cursor;
                        if !matches!(next.preview, Preview::Unchanged) {
                            self.text_selection = Default::default();
                            self.preview = next.preview;
                        }
                        self.patch = next.patch;
                        self.omitted_files = next.omitted_files;
                    }
                    self.preview_stamp = next.preview_stamp;
                    self.head = next.head;
                    self.head_blobs = next.head_blobs;
                    return Ok(changed || expired);
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => return Ok(expired),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.pending_refresh = None;
                    anyhow::bail!("Directory refresh worker stopped");
                }
            }
        }
        if self.last_poll.elapsed() >= std::time::Duration::from_secs(2) {
            self.last_poll = std::time::Instant::now();
            let mut snapshot = Self {
                directory: self.directory.clone(),
                root: self.root.clone(),
                in_git: self.in_git,
                head: self.head.clone(),
                preview_stamp: self.preview_stamp,
                changes: self.changes.clone(),
                head_blobs: self.head_blobs.clone(),
                entries: self.entries.clone(),
                cursor: self.cursor,
                list_scroll: self.list_start(),
                changed_only: self.changed_only,
                grep_query: self.grep_query.clone(),
                grep_all: self.grep_all,
                grep_files: self.grep_files.clone(),
                last_grep: self.last_grep.clone(),
                grep_links: Vec::new(),
                preview: Preview::Text(Text::default()),
                patch: self.patch.clone(),
                omitted_files: self.omitted_files,
                preview_scroll: 0,
                preview_max: Cell::new(0),
                preview_focus: false,
                dragging_scrollbar: None,
                last_directory_click: None,
                text_selection: Default::default(),
                selection_text: RefCell::new(Text::default()),
                selection_width: 0,
                wide: Cell::new(false),
                height: self.height,
                last_poll: self.last_poll,
                pending_refresh: None,
                recent: BTreeMap::new(),
                marker_focused: self.marker_focused,
            };
            let (sender, receiver) = std::sync::mpsc::channel();
            self.pending_refresh = Some(receiver);
            std::thread::spawn(move || {
                let selected = snapshot.selected_path().map(Path::to_owned);
                let changed_only = snapshot.changed_only;
                let result = (|| -> Result<()> {
                    let old_changes = snapshot.changes.clone();
                    let old_head_blobs = std::mem::take(&mut snapshot.head_blobs);
                    let old_head = snapshot.head.clone();
                    let old_entries = snapshot.entries.clone();
                    snapshot.read_changes()?;
                    if snapshot.grep_query.is_none() {
                        snapshot.rebuild()?;
                    }
                    // A covered view reloads its preview when it returns to the foreground.
                    if !snapshot.marker_focused
                        || old_changes == snapshot.changes
                            && old_head_blobs == snapshot.head_blobs
                            && old_head == snapshot.head
                            && old_entries == snapshot.entries
                            && snapshot.preview_stamp == snapshot.selected_stamp()
                    {
                        snapshot.preview = Preview::Unchanged;
                    } else {
                        snapshot.load_preview()?;
                    }
                    Ok(())
                })()
                .map(|()| (selected, changed_only, Box::new(snapshot)));
                let _ = sender.send(result);
            });
        }
        Ok(expired)
    }
    fn mark_updates(
        &mut self,
        previous_changes: &BTreeMap<PathBuf, Change>,
        previous_entries: &[Entry],
    ) {
        let now = std::time::Instant::now();
        for (path, change) in &self.changes {
            if previous_changes.get(path) != Some(change) {
                self.recent
                    .insert(path.clone(), Cell::new(Marker::new(now)));
            }
        }
        if self.entries != previous_entries {
            let previous_paths = previous_entries
                .iter()
                .map(|entry| &entry.path)
                .collect::<HashSet<_>>();
            for entry in &self.entries {
                if !entry.directory && !previous_paths.contains(&entry.path) {
                    self.recent
                        .insert(entry.path.clone(), Cell::new(Marker::new(now)));
                }
            }
        }
    }
    fn expire_markers(&mut self, now: std::time::Instant) -> bool {
        let mut changed = false;
        self.recent.retain(|_, cell| {
            let mut marker = cell.get();
            let before = marker_stage(marker.age);
            let caption_before = marker_stage(marker.caption_age);
            marker.update(now);
            changed |= marker.caption_visible && caption_before != marker_stage(marker.caption_age);
            let after = marker_stage(marker.age);
            changed |= before != after;
            cell.set(marker);
            after < 3
        });
        changed
    }

    fn read_changes(&mut self) -> Result<()> {
        if !self.in_git {
            return Ok(());
        }
        let relative = self.directory.strip_prefix(&self.root)?;
        let path = if relative.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            relative.to_owned()
        };
        let bytes = git(
            &self.root,
            &[
                "status",
                "--porcelain=v2",
                "--branch",
                "--no-ahead-behind",
                "-z",
                "--untracked-files=all",
            ],
            &[path],
        )?;
        self.changes.clear();
        self.head_blobs.clear();
        let mut records = bytes.split(|b| *b == 0);
        while let Some(record) = records.next() {
            if let Some(oid) = record.strip_prefix(b"# branch.oid ") {
                self.head = (oid != b"(initial)").then(|| oid.to_vec());
                continue;
            }
            let (index, path, old, head_blob) = match record.first() {
                Some(b'1' | b'2' | b'u') => {
                    let fields = if record[0] == b'1' {
                        9
                    } else if record[0] == b'2' {
                        10
                    } else {
                        11
                    };
                    let parts = record.splitn(fields, |b| *b == b' ').collect::<Vec<_>>();
                    anyhow::ensure!(
                        parts.len() == fields && parts[1].len() == 2,
                        "Invalid Git status record"
                    );
                    let old = if record[0] == b'2' {
                        Some(self.root.join(path_bytes(
                            records.next().context("Incomplete rename status")?,
                        )))
                    } else {
                        None
                    };
                    let (head_mode, head_oid) = if record[0] == b'u' {
                        (parts[4], parts[8]) // Stage 2 is the HEAD side of the conflict.
                    } else {
                        (parts[3], parts[6])
                    };
                    let head_blob = matches!(head_mode, b"100644" | b"100755" | b"120000")
                        .then(|| String::from_utf8_lossy(head_oid).into_owned());
                    (
                        parts[1][0],
                        self.root.join(path_bytes(parts[fields - 1])),
                        old,
                        head_blob,
                    )
                }
                Some(b'?') => (b'?', self.root.join(path_bytes(&record[2..])), None, None),
                _ => continue,
            };
            if path.starts_with(&self.directory) {
                let stamp = std::fs::symlink_metadata(&path)
                    .ok()
                    .map(|m| (m.len(), m.modified().ok()));
                if let Some(head_blob) = head_blob {
                    self.head_blobs.insert(path.clone(), head_blob);
                }
                self.changes.insert(path, Change { index, old, stamp });
            }
        }
        Ok(())
    }
    fn relevant(&self, path: &Path) -> bool {
        self.changes
            .iter()
            .any(|(changed, _)| changed.starts_with(path))
    }
    fn rebuild(&mut self) -> Result<()> {
        let selected = self.entries.get(self.cursor).map(|e| e.path.clone());
        let mut nodes = BTreeSet::new();
        let paths: Vec<&PathBuf> = if self.grep_query.is_some() {
            self.grep_files.iter().collect()
        } else {
            self.changes.keys().collect()
        };
        for path in paths {
            let mut node = path.as_path();
            while node != self.directory {
                nodes.insert(node.to_owned());
                let Some(parent) = node.parent() else { break };
                node = parent;
            }
        }
        let mut entries = Vec::new();
        if self.changed_only || self.grep_query.is_some() {
            fn walk(
                dir: &Path,
                nodes: &BTreeSet<PathBuf>,
                changes: &BTreeMap<PathBuf, Change>,
                depth: usize,
                out: &mut Vec<Entry>,
            ) {
                let mut children = nodes
                    .iter()
                    .filter(|p| p.parent() == Some(dir))
                    .collect::<Vec<_>>();
                children.sort_by_key(|p| (changes.contains_key(*p), p.file_name()));
                for path in children {
                    let directory = !changes.contains_key(path);
                    out.push(Entry {
                        path: path.clone(),
                        directory,
                        depth,
                    });
                    if directory {
                        walk(path, nodes, changes, depth + 1, out);
                    }
                }
            }
            let files = if self.grep_query.is_some() {
                self.grep_files
                    .iter()
                    .map(|p| {
                        (
                            p.clone(),
                            Change {
                                index: 0,
                                old: None,
                                stamp: None,
                            },
                        )
                    })
                    .collect()
            } else {
                self.changes.clone()
            };
            walk(&self.directory, &nodes, &files, 0, &mut entries);
        } else {
            for entry in std::fs::read_dir(&self.directory)? {
                let entry = entry?;
                entries.push(Entry {
                    directory: entry.path().is_dir(),
                    path: entry.path(),
                    depth: 0,
                });
            }
            // Deleted entries remain selectable even though they are absent on disk.
            for node in &nodes {
                if node.parent() == Some(self.directory.as_path())
                    && !entries.iter().any(|e| &e.path == node)
                {
                    entries.push(Entry {
                        path: node.clone(),
                        directory: !self.changes.contains_key(node),
                        depth: 0,
                    });
                }
            }
            entries.sort_by(|a, b| {
                b.directory
                    .cmp(&a.directory)
                    .then_with(|| a.path.cmp(&b.path))
            });
        }
        self.entries = entries;
        self.cursor = selected
            .and_then(|p| self.entries.iter().position(|e| e.path == p))
            .unwrap_or_else(|| {
                self.entries
                    .iter()
                    .position(|e| !e.directory && self.relevant(&e.path))
                    .unwrap_or(0)
            });
        Ok(())
    }
    pub fn grep_snapshot(&self) -> GrepSnapshot {
        GrepSnapshot {
            query: self.grep_query.clone(),
            last: self.last_grep.clone(),
            files: self.grep_files.clone(),
            changed_only: self.changed_only,
            selected: self.selected_path().map(Path::to_owned),
            preview_scroll: self.preview_scroll,
            grep_all: self.grep_all,
        }
    }
    pub fn restore_grep(&mut self, snapshot: &GrepSnapshot) -> Result<()> {
        self.grep_query = snapshot.query.clone();
        self.last_grep = snapshot.last.clone();
        self.grep_files = snapshot.files.clone();
        self.changed_only = snapshot.changed_only;
        self.grep_all = snapshot.grep_all;
        self.rebuild()?;
        if let Some(index) = self
            .entries
            .iter()
            .position(|entry| Some(&entry.path) == snapshot.selected.as_ref())
        {
            self.cursor = index;
        }
        self.ensure_selection_visible();
        self.load_preview()?;
        self.preview_scroll = snapshot.preview_scroll;
        Ok(())
    }
    fn run_grep(&mut self, query: &str) -> Result<()> {
        let out = Command::new("rg")
            .current_dir(&self.directory)
            .args([
                "--files-with-matches",
                "--null",
                "--color=never",
                "-e",
                query,
                "--",
                ".",
            ])
            .output()
            .context("Could not run ripgrep (rg)")?;
        anyhow::ensure!(
            out.status.success() || out.status.code() == Some(1),
            "ripgrep: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        self.grep_files = out
            .stdout
            .split(|b| *b == 0)
            .filter(|b| !b.is_empty())
            .map(|p| {
                self.directory
                    .join(path_bytes(p.strip_prefix(b"./").unwrap_or(p)))
            })
            .collect();
        Ok(())
    }
    pub fn search_grep(&mut self, query: &str) -> Result<()> {
        self.run_grep(query)?;
        self.last_grep = query.to_owned();
        self.grep_query = Some(query.to_owned());
        self.grep_all = true;
        self.pending_refresh = None;
        self.rebuild()?;
        self.ensure_selection_visible();
        self.load_preview()
    }
    fn selected_stamp(&self) -> Option<(u64, Option<std::time::SystemTime>)> {
        let metadata = std::fs::metadata(self.selected_path()?).ok()?;
        Some((metadata.len(), metadata.modified().ok()))
    }

    fn oversized_files(&self, scope: &Path) -> Result<BTreeSet<&Path>> {
        let mut oversized = BTreeSet::new();
        let mut head_blobs = Vec::new();
        for (path, change) in &self.changes {
            if !path.starts_with(scope) {
                continue;
            }
            if change
                .stamp
                .is_some_and(|(len, _)| len >= DIFF_PREVIEW_FILE_LIMIT)
            {
                oversized.insert(path.as_path());
            } else if let Some(oid) = self.head_blobs.get(path) {
                head_blobs.push((path.as_path(), oid));
            }
        }
        if head_blobs.is_empty() {
            return Ok(oversized);
        }
        // Check before-images as well, including deletions and files that shrank.
        let mut child = git_directory::command(&self.root)
            .arg("cat-file")
            .arg("--batch-check=%(objectsize)")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("GIT_NO_LAZY_FETCH", "1")
            .spawn()?;
        let mut input = child.stdin.take().context("Missing cat-file input pipe")?;
        let output = std::thread::scope(|scope| -> Result<_> {
            let blobs = &head_blobs;
            let writer = scope.spawn(move || -> std::io::Result<()> {
                for (_, oid) in blobs {
                    writeln!(input, "{oid}")?;
                }
                Ok(())
            });
            let output = child.wait_with_output()?;
            writer
                .join()
                .ok()
                .context("Git object size writer stopped")??;
            Ok(output)
        })?;
        anyhow::ensure!(
            output.status.success(),
            "Git object sizes: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        for ((path, _), size) in head_blobs
            .into_iter()
            .zip(String::from_utf8_lossy(&output.stdout).lines())
        {
            if size
                .parse::<u64>()
                .is_ok_and(|len| len >= DIFF_PREVIEW_FILE_LIMIT)
            {
                oversized.insert(path);
            }
        }
        Ok(oversized)
    }

    fn tracked_patch(&self, paths: &[PathBuf], excluded: &[PathBuf]) -> Result<String> {
        let args = [
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--find-renames",
            "HEAD",
        ];
        let patch = if excluded.is_empty() {
            git(&self.root, &args, paths)?
        } else {
            let pathspecs = paths
                .iter()
                .map(|path| (":(literal)", path))
                .chain(excluded.iter().map(|path| (":(exclude,literal)", path)))
                .map(|(prefix, path)| {
                    let mut pathspec = OsString::from(prefix);
                    pathspec.push(path);
                    PathBuf::from(pathspec)
                })
                .collect::<Vec<_>>();
            git_directory::git_with_pathspecs(&self.root, &args, &pathspecs, false)?
        };
        Ok(String::from_utf8_lossy(&patch).into_owned())
    }

    fn directory_patch(&self, directory: &Path, omitted: &BTreeSet<&Path>) -> Result<String> {
        let mut paths = vec![directory.strip_prefix(&self.root)?.to_owned()];
        let mut additions = Vec::new();
        let mut excluded = Vec::new();
        let mut tracked = false;
        for (path, change) in self
            .changes
            .iter()
            .filter(|(path, _)| path.starts_with(directory))
        {
            if self.head.is_none() || change.index == b'?' {
                if !omitted.contains(path.as_path()) {
                    additions.push(path);
                }
            } else if omitted.contains(path.as_path()) {
                excluded.push(path.strip_prefix(&self.root)?.to_owned());
                if let Some(old) = &change.old {
                    excluded.push(old.strip_prefix(&self.root)?.to_owned());
                }
            } else {
                tracked = true;
                if let Some(old) = &change.old {
                    if !old.starts_with(directory) {
                        paths.push(old.strip_prefix(&self.root)?.to_owned());
                    }
                }
            }
        }
        let mut patch = if tracked {
            self.tracked_patch(&paths, &excluded)?
        } else {
            String::new()
        };
        for path in additions {
            patch.push_str(&addition(path, path.strip_prefix(&self.root)?)?);
        }
        Ok(patch)
    }

    fn file_patch(&self, path: &Path) -> Result<String> {
        let relative = path.strip_prefix(&self.root)?;
        let change = self.changes.get(path);
        if self.head.is_none() || change.is_some_and(|change| change.index == b'?') {
            return addition(path, relative);
        }
        let mut paths = vec![relative.to_owned()];
        if let Some(old) = change.and_then(|change| change.old.as_ref()) {
            paths.push(old.strip_prefix(&self.root)?.to_owned());
        }
        self.tracked_patch(&paths, &[])
    }

    fn load_preview(&mut self) -> Result<()> {
        self.text_selection = Default::default();
        self.preview_stamp = self.selected_stamp();
        self.preview_scroll = 0;
        self.patch = "".into();
        self.omitted_files = 0;
        self.grep_links.clear();
        if let Some(query) = &self.grep_query {
            let relative = if self.grep_all {
                Path::new(".")
            } else if let Some(entry) = self.entries.get(self.cursor) {
                entry.path.strip_prefix(&self.directory)?
            } else {
                self.preview = Preview::Text(Text::from("No matches."));
                return Ok(());
            };
            let out = Command::new("rg")
                .current_dir(&self.directory)
                .args(["--json", "-e", query, "--"])
                .arg(relative)
                .output()
                .context("Could not run ripgrep (rg)")?;
            anyhow::ensure!(
                out.status.success() || out.status.code() == Some(1),
                "ripgrep: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
            let (text, links) = format_grep_results(&out.stdout)?;
            self.grep_links = links;
            self.preview = Preview::Text(text);
            return Ok(());
        }
        let Some(entry) = self.entries.get(self.cursor) else {
            self.preview = Preview::Text(Text::from(if self.changed_only {
                "No changed files. Press f to switch filters."
            } else {
                "Empty directory."
            }));
            return Ok(());
        };
        let path = &entry.path;
        if !entry.directory && crate::movie::matches(path) && path.is_file() {
            self.preview = Preview::Movie;
            return Ok(());
        }
        if !entry.directory
            && (mdcat::is_image_path(path) || mdcat::is_svg_path(path))
            && path.is_file()
        {
            if let Ok(image) = ImagePreview::load(path) {
                self.preview = Preview::Image(Box::new(image));
                return Ok(());
            }
        }
        let omitted = self.oversized_files(path)?;
        let omitted_files = omitted.len();
        let patch = if !self.in_git {
            String::new()
        } else if entry.directory {
            self.directory_patch(path, &omitted)?
        } else if omitted_files == 0 {
            self.file_patch(path)?
        } else {
            String::new()
        };
        self.omitted_files = omitted_files;
        let notice = (omitted_files > 0).then(|| {
            let noun = if omitted_files == 1 { "file" } else { "files" };
            let limit_kib = DIFF_PREVIEW_FILE_LIMIT / 1024;
            format!("Omitted {omitted_files} {noun} ≥{limit_kib} KiB. Press d for full diff.")
        });
        if !patch.is_empty() {
            self.patch = patch.into();
            let mut diff = crate::diff_view::DiffView::parse(&self.patch);
            if entry.directory {
                diff.set_heading(format!(
                    "{}/",
                    clean(&path.strip_prefix(&self.directory)?.to_string_lossy())
                ));
            } else {
                diff.set_fold_markers_visible(false);
                diff.fold_all(false);
            }
            if let Some(notice) = notice {
                diff.prepend_note(notice);
            }
            diff.set_comparison_label("HEAD → working tree");
            self.preview = Preview::Diff(diff);
        } else if entry.directory {
            let heading = format!(
                "{}/",
                clean(&path.strip_prefix(&self.directory)?.to_string_lossy())
            );
            let mut text = format!("{heading}\n\n");
            if self.in_git {
                text.push_str(
                    notice
                        .as_deref()
                        .unwrap_or("No file changes in HEAD → working tree."),
                );
                text.push('\n');
            }
            text.push_str("Enter to browse this directory.");
            self.preview = Preview::Text(Text::from(text));
        } else if let Some(notice) = notice {
            let relative = path.strip_prefix(&self.root)?;
            let heading = clean(&relative.to_string_lossy());
            self.preview = Preview::Text(Text::from(format!("{heading}\n\n{notice}")));
        } else {
            let relative = path.strip_prefix(&self.root)?;
            let contents = if path.is_file() {
                match read_preview_text(path) {
                    Ok(text) if !text.contains('\0') => text
                        .lines()
                        .enumerate()
                        .map(|(i, line)| {
                            format!(
                                "{:>4} │ {}",
                                i + 1,
                                clean(&pulldown_cmark_mdcat::expand_tabs(line, 4))
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                    Err(error) if error.kind() != std::io::ErrorKind::InvalidData => {
                        format!("Preview unavailable. {error}")
                    }
                    _ => "Binary file. Enter to open.".into(),
                }
            } else if self.changes.contains_key(path) {
                "File is deleted.".into()
            } else {
                "Preview unavailable.".into()
            };
            let mut heading = clean(&relative.to_string_lossy());
            if self.in_git {
                heading.push_str(" · No changes in HEAD → working tree");
            }
            self.preview = Preview::Text(Text::from(format!("{heading}\n\n{contents}")));
        }
        Ok(())
    }

    fn changed_media(&self) -> bool {
        matches!(self.preview, Preview::Image(_) | Preview::Movie)
            && self
                .selected_path()
                .is_some_and(|path| self.changes.contains_key(path))
    }

    pub fn comparison_patch(&self) -> Result<String> {
        if self.omitted_files == 0 && !self.changed_media() {
            return Ok(self.patch.to_string());
        }
        let entry = self
            .entries
            .get(self.cursor)
            .context("No selected file or directory")?;
        if entry.directory {
            self.directory_patch(&entry.path, &BTreeSet::new())
        } else {
            self.file_patch(&entry.path)
        }
    }

    pub(crate) fn selected_directory_label(&self) -> Option<String> {
        let relative = self
            .selected_directory()?
            .strip_prefix(&self.directory)
            .ok()?;
        Some(format!("{}/", clean(&relative.to_string_lossy())))
    }

    fn selected_directory(&self) -> Option<&Path> {
        let entry = self.entries.get(self.cursor)?;
        (entry.directory && self.grep_query.is_none()).then_some(entry.path.as_path())
    }

    pub(crate) fn has_focused_directory_diff(&self) -> bool {
        self.preview_focus
            && self.selected_directory().is_some()
            && matches!(self.preview, Preview::Diff(_))
    }
    fn open(&self) -> Action {
        if self.grep_all {
            return Action::None;
        }
        self.entries.get(self.cursor).map_or(Action::None, |e| {
            if e.path.exists() {
                Action::Open(e.path.clone())
            } else {
                Action::Preview
            }
        })
    }
    fn move_by(&mut self, delta: isize) -> Result<()> {
        if self.grep_all && !self.entries.is_empty() {
            self.grep_all = false;
            self.cursor = if delta < 0 { self.entries.len() - 1 } else { 0 };
            self.ensure_selection_visible();
            return self.load_preview();
        }
        let next = self
            .cursor
            .saturating_add_signed(delta)
            .min(self.entries.len().saturating_sub(1));
        if next != self.cursor {
            self.cursor = next;
            self.load_preview()?;
        }
        self.ensure_selection_visible();
        Ok(())
    }
    fn ensure_selection_visible(&mut self) {
        let height = self.height.max(1);
        let start = self.list_start();
        self.list_scroll = if self.cursor < start {
            self.cursor
        } else if self.cursor >= start + height {
            self.cursor + 1 - height
        } else {
            start
        };
    }
    fn scroll_list(&mut self, delta: isize) {
        self.list_scroll = self
            .list_start()
            .saturating_add_signed(delta)
            .min(self.entries.len().saturating_sub(self.height.max(1)));
    }
    fn scroll_preview(&mut self, delta: isize) {
        self.preview_scroll = self
            .preview_scroll
            .min(self.preview_max.get())
            .saturating_add_signed(delta);
    }
    pub fn key(&mut self, code: KeyCode) -> Result<Action> {
        self.last_directory_click = None;
        if !self.wide.get() {
            self.preview_focus = false;
        }
        if self.has_focused_directory_diff() {
            if let Preview::Diff(diff) = &mut self.preview {
                let row = self.preview_scroll.min(self.preview_max.get()) + 1;
                let header = match code {
                    KeyCode::Enter | KeyCode::Char(' ') => diff.toggle(row, false),
                    KeyCode::Char('c' | 'e') => Some(diff.fold_all(code == KeyCode::Char('c'))),
                    KeyCode::Char('n' | 'p') => {
                        Some(diff.next_file(row, code == KeyCode::Char('n')))
                    }
                    _ => None,
                };
                if let Some(header) = header {
                    self.preview_scroll = header.saturating_sub(1);
                    self.text_selection = Default::default();
                    return Ok(Action::None);
                }
            }
        }
        match code {
            KeyCode::Enter => return Ok(self.open()),
            KeyCode::Char('d') if self.in_git => {
                return Ok(
                    if self.patch.is_empty() && self.omitted_files == 0 && !self.changed_media() {
                        self.open()
                    } else {
                        Action::Preview
                    },
                )
            }
            KeyCode::Char('q') | KeyCode::Esc | KeyCode::Backspace => return Ok(Action::Close),
            KeyCode::Char('f') => {
                if self.grep_query.is_some() {
                    self.grep_query = None;
                    self.grep_all = false;
                    self.changed_only = false;
                } else if self.in_git && !self.changed_only {
                    self.changed_only = true;
                } else if !self.last_grep.is_empty() {
                    self.grep_query = Some(self.last_grep.clone());
                    self.grep_all = true;
                } else {
                    self.changed_only = false;
                }
                self.rebuild()?;
                self.ensure_selection_visible();
                self.load_preview()?;
            }
            KeyCode::Char('a') if self.grep_query.is_some() => {
                self.grep_all = true;
                self.load_preview()?;
            }
            KeyCode::Char('r') => self.refresh()?,
            KeyCode::Tab if self.wide.get() => self.preview_focus = !self.preview_focus,
            KeyCode::Left => self.preview_focus = false,
            KeyCode::Right if self.wide.get() => self.preview_focus = true,
            KeyCode::Up | KeyCode::Char('k') if !self.preview_focus => self.move_by(-1)?,
            KeyCode::Down | KeyCode::Char('j') if !self.preview_focus => self.move_by(1)?,
            KeyCode::Up | KeyCode::Char('k') => self.scroll_preview(-1),
            KeyCode::Down | KeyCode::Char('j') => self.scroll_preview(1),
            KeyCode::PageUp => self.scroll_preview(-(self.height as isize)),
            KeyCode::PageDown | KeyCode::Char(' ') => self.scroll_preview(self.height as isize),
            KeyCode::Home if !self.preview_focus => {
                self.grep_all = false;
                self.cursor = 0;
                self.ensure_selection_visible();
                self.load_preview()?;
            }
            KeyCode::End if !self.preview_focus => {
                self.grep_all = false;
                self.cursor = self.entries.len().saturating_sub(1);
                self.ensure_selection_visible();
                self.load_preview()?;
            }
            KeyCode::Home => self.preview_scroll = 0,
            KeyCode::End => self.preview_scroll = self.preview_max.get(),
            _ => (),
        }
        Ok(Action::None)
    }
    fn list_width(width: usize) -> usize {
        if width >= 90 {
            (width / 3).min(40) - 2
        } else {
            width
        }
    }
    fn list_start(&self) -> usize {
        self.list_scroll
            .min(self.entries.len().saturating_sub(self.height.max(1)))
    }
    pub fn grep_link_at(
        &self,
        column: u16,
        row: u16,
        area: Rect,
    ) -> Option<(PathBuf, Option<usize>, Rect)> {
        self.grep_query.as_ref()?;
        let width = usize::from(area.width.saturating_sub(4));
        let left = Self::list_width(width);
        if left == width || row <= area.y || row >= area.bottom().saturating_sub(1) {
            return None;
        }
        let start_x = area.x as usize + 2 + left + 2;
        let relative_column = usize::from(column).checked_sub(start_x)?;
        let right_width = width.saturating_sub(left + 2);
        if relative_column >= right_width || column >= area.right().saturating_sub(2) {
            return None;
        }
        let preview_row =
            usize::from(row - area.y - 1) + self.preview_scroll.min(self.preview_max.get());
        let link = self.grep_links.get(preview_row)?.as_ref()?;
        let end = link.end.min(right_width);
        if relative_column < link.start || relative_column >= end {
            return None;
        }
        let rect = Rect::new(
            (start_x + link.start) as u16,
            row,
            (end - link.start) as u16,
            1,
        );
        Some((self.directory.join(&link.path), link.line, rect))
    }
    pub fn grep_target_at(
        &self,
        mouse: MouseEvent,
        area: Rect,
    ) -> Option<(PathBuf, Option<usize>)> {
        if !matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left)) {
            return None;
        }
        self.grep_link_at(mouse.column, mouse.row, area)
            .map(|(path, line, _)| (path, line))
    }
    fn selection_area(area: Rect) -> Option<Rect> {
        let width = usize::from(area.width.saturating_sub(4));
        let left = Self::list_width(width);
        if left >= width || area.height < 4 {
            return None;
        }
        Some(Rect::new(
            area.x + left as u16 + 2,
            area.y + 1,
            (width - left + 2) as u16,
            area.height - 1,
        ))
    }

    pub fn clear_text_selection(&mut self) -> bool {
        if !self.text_selection.active() {
            return false;
        }
        self.text_selection = Default::default();
        true
    }

    pub fn selection_poll_timeout(
        &self,
        idle: std::time::Duration,
        now: std::time::Instant,
    ) -> std::time::Duration {
        self.text_selection.poll_timeout(idle, now)
    }

    pub fn selection_auto_scroll(
        &mut self,
        pointer: Option<(u16, u16)>,
        area: Rect,
        now: std::time::Instant,
    ) -> bool {
        if self.selection_width != 0
            && self.selection_width != usize::from(area.width.saturating_sub(4))
        {
            self.text_selection = Default::default();
            self.selection_width = 0;
        }
        let Some(area) = Self::selection_area(area) else {
            return false;
        };
        let old = self.preview_scroll;
        let scroll = self.text_selection.auto_scroll(
            pointer,
            area,
            old + 1,
            self.preview_max.get() + 1,
            now,
        );
        self.preview_scroll = scroll.saturating_sub(1);
        old != self.preview_scroll
    }

    pub fn highlight_selection(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        if let Some(area) = Self::selection_area(area) {
            self.text_selection.highlight(
                frame,
                &*self.selection_text.borrow(),
                area,
                self.preview_scroll.min(self.preview_max.get()) + 1,
            );
        }
    }

    pub fn mouse(&mut self, mouse: MouseEvent, area: Rect) -> Result<Action> {
        let previous_click = match mouse.kind {
            MouseEventKind::Up(_) | MouseEventKind::Moved => None,
            _ => self.last_directory_click.take(),
        };
        let width = usize::from(area.width.saturating_sub(4));
        let left = Self::list_width(width);
        if self.text_selection.dragging {
            if let Some(selection_area) = Self::selection_area(area) {
                if matches!(
                    mouse.kind,
                    MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left)
                ) {
                    self.text_selection.extend(crate::text_selection::Point::at(
                        mouse.column,
                        mouse.row,
                        selection_area,
                        self.preview_scroll.min(self.preview_max.get()) + 1,
                    ));
                    if matches!(mouse.kind, MouseEventKind::Up(MouseButton::Left)) {
                        self.text_selection.dragging = false;
                        if self.text_selection.active() {
                            let contents =
                                self.text_selection.contents(&*self.selection_text.borrow());
                            if !contents.is_empty() {
                                crate::text_selection::copy(&contents)?;
                            }
                        }
                    }
                    return Ok(Action::None);
                }
            }
        }
        if matches!(mouse.kind, MouseEventKind::Up(MouseButton::Left)) {
            self.dragging_scrollbar = None;
            return Ok(Action::None);
        }
        let list_track = area.x + 2 + left.saturating_sub(1) as u16;
        let preview_track = area.right().saturating_sub(2);
        let track_click = matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left))
            && mouse.row > area.y
            && mouse.row < area.bottom().saturating_sub(1)
            && (mouse.column == list_track || (left < width && mouse.column == preview_track));
        if track_click {
            self.dragging_scrollbar = Some(left < width && mouse.column == preview_track);
        }
        if track_click || matches!(mouse.kind, MouseEventKind::Drag(MouseButton::Left)) {
            if let Some(preview) = self.dragging_scrollbar {
                self.preview_focus = preview;
                let height = usize::from(area.height.saturating_sub(2));
                let row =
                    usize::from(mouse.row.saturating_sub(area.y + 1)).min(height.saturating_sub(1));
                let max = if preview {
                    self.preview_max.get()
                } else {
                    self.entries.len().saturating_sub(height)
                };
                let position = row.saturating_mul(max) / height.saturating_sub(1).max(1);
                if preview {
                    self.preview_scroll = position;
                } else if max > 0 {
                    self.list_scroll = position;
                }
                return Ok(Action::None);
            }
        }
        if mouse.row <= area.y
            || mouse.row >= area.bottom().saturating_sub(1)
            || mouse.column < area.x + 2
            || mouse.column >= area.right().saturating_sub(2)
        {
            return Ok(Action::None);
        }
        self.preview_focus = usize::from(mouse.column - area.x - 2) >= Self::list_width(width);
        if self.preview_focus && matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left)) {
            if self.has_focused_directory_diff() && !mouse.modifiers.contains(KeyModifiers::CONTROL)
            {
                let offset = usize::from(mouse.row - area.y - 1);
                let row = if offset == 0 {
                    0
                } else {
                    self.preview_scroll.min(self.preview_max.get()) + offset
                };
                if let Preview::Diff(diff) = &mut self.preview {
                    if let Some(header) = diff.toggle(row, true) {
                        self.preview_scroll = header.saturating_sub(offset.max(1));
                        self.text_selection = Default::default();
                        return Ok(Action::None);
                    }
                }
            }
            if let (Preview::Diff(diff), Some(selection_area)) =
                (&self.preview, Self::selection_area(area))
            {
                if mouse.row > selection_area.y
                    && mouse.column >= selection_area.x + 2
                    && mouse.column < area.right().saturating_sub(2)
                {
                    self.text_selection.start(
                        crate::text_selection::Point::at(
                            mouse.column,
                            mouse.row,
                            selection_area,
                            self.preview_scroll.min(self.preview_max.get()) + 1,
                        ),
                        mouse.modifiers.contains(KeyModifiers::CONTROL),
                    );
                    self.text_selection.constrain_diff(diff.selection_bounds());
                    self.selection_width = width;
                    return Ok(Action::None);
                }
            }
        }
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) if !self.preview_focus => {
                let cursor = self.list_start() + usize::from(mouse.row - area.y - 1);
                if let Some(entry) = self.entries.get(cursor) {
                    if entry.directory && mouse.modifiers.is_empty() {
                        let now = std::time::Instant::now();
                        if previous_click.is_some_and(|(path, time)| {
                            path == entry.path
                                && now.duration_since(time) <= std::time::Duration::from_millis(400)
                        }) {
                            self.cursor = cursor;
                            self.grep_all = false;
                            return Ok(self.open());
                        }
                        self.last_directory_click = Some((entry.path.clone(), now));
                    }
                    self.grep_all =
                        self.grep_query.is_some() && !self.grep_all && self.cursor == cursor;
                    self.cursor = cursor;
                    self.load_preview()?;
                }
            }
            MouseEventKind::ScrollDown if !self.preview_focus => self.scroll_list(3),
            MouseEventKind::ScrollUp if !self.preview_focus => self.scroll_list(-3),
            MouseEventKind::ScrollDown => self.scroll_preview(3),
            MouseEventKind::ScrollUp => self.scroll_preview(-3),
            _ => (),
        }
        Ok(Action::None)
    }
    pub(crate) fn git_scope(&self) -> Option<(&Path, &Path)> {
        self.in_git.then_some((&self.root, &self.directory))
    }

    pub fn footer(&self) -> Line<'static> {
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let mut spans = Vec::new();
        if self.in_git {
            spans.push(Span::raw(" Ctrl+H: history ·"));
        }
        if self.in_git || !self.last_grep.is_empty() {
            spans.push(Span::raw(" f: "));
            let active = |selected| if selected { bold } else { Style::default() };
            let grep = self.grep_query.is_some();
            spans.push(Span::styled("all", active(!self.changed_only && !grep)));
            if self.in_git {
                spans.push(Span::raw("/"));
                spans.push(Span::styled("changed", active(self.changed_only && !grep)));
            }
            spans.push(Span::raw("/"));
            spans.push(Span::styled("grep", active(grep)));
            spans.push(Span::raw(" ·"));
        }
        spans.push(Span::raw(
            if self.selected_directory().is_some() && !self.patch.is_empty() {
                " Tab: focus diff · e/c: expand/collapse all · d: open diff "
            } else if matches!(self.preview, Preview::Movie) {
                if self.changed_media() {
                    " Silent preview · Enter: play · d: open diff "
                } else {
                    " Silent preview · Enter: play "
                }
            } else if self.omitted_files > 0 || self.changed_media() {
                " d: open diff "
            } else if self.grep_query.is_some() {
                " Ctrl+G: grep · a: all results · r: refresh "
            } else {
                " Ctrl+G: grep · r: refresh "
            },
        ));
        Line::from(spans)
    }
    #[cfg(test)]
    pub fn render(&self, width: usize, dark: bool) -> Text<'static> {
        self.render_with_theme(width, dark, None)
    }

    pub fn render_with_theme(
        &self,
        width: usize,
        dark: bool,
        theme: Option<&syntect::highlighting::Theme>,
    ) -> Text<'static> {
        let left = Self::list_width(width);
        let split = left < width;
        self.wide.set(split);
        let right = width.saturating_sub(left + 2);
        let preview = if split {
            match &self.preview {
                Preview::Image(_) | Preview::Movie => Text::default(),
                Preview::Diff(diff) => diff.render_with_theme(right, dark, theme),
                Preview::Text(text) => {
                    let mut text = text.clone();
                    if self.selected_directory().is_some() {
                        if let Some(first) = text.lines.first_mut() {
                            first.style = crate::diff_view::path_style(dark);
                        }
                    }
                    text
                }
                Preview::Unchanged => unreachable!("worker sentinel must not reach rendering"),
            }
        } else {
            Text::default()
        };
        self.preview_max
            .set(preview.lines.len().saturating_sub(self.height));
        let start = self.list_start();
        let offset = self.preview_scroll.min(self.preview_max.get());
        let mut rows = Vec::new();
        for row in 0..self.height {
            let (label, style) =
                self.entries
                    .get(start + row)
                    .map_or((String::new(), Style::default()), |e| {
                        let name = clean(&e.path.file_name().unwrap_or_default().to_string_lossy());
                        let style = if !self.grep_all && start + row == self.cursor {
                            crate::diff_view::after_style(dark)
                        } else if self.relevant(&e.path) {
                            Style::default().fg(if dark {
                                Color::Rgb(250, 189, 47)
                            } else {
                                Color::Rgb(150, 85, 0)
                            })
                        } else {
                            Style::default()
                        };
                        (
                            format!(
                                "{}{}{}",
                                "  ".repeat(e.depth),
                                name,
                                if e.directory { "/" } else { "" }
                            ),
                            style,
                        )
                    });
            let mut line = clip(Line::styled(label, style), left.saturating_sub(1));
            line.spans.push(Span::styled(
                " ".repeat(left.saturating_sub(line.width())),
                style,
            ));
            if split {
                line.spans
                    .push(Span::styled("│ ", Style::default().fg(Color::DarkGray)));
                let preview_row = if row == 0 && matches!(self.preview, Preview::Diff(_)) {
                    0
                } else {
                    offset + row
                };
                if let Some(part) = preview.lines.get(preview_row) {
                    line.spans.extend(clip(part.clone(), right).spans);
                }
            }
            rows.push(line);
        }
        *self.selection_text.borrow_mut() = preview;
        Text::from(rows)
    }
    fn preview_pane(area: Rect) -> Option<Rect> {
        // ImageView applies the same outer padding as the directory text.
        let width = usize::from(area.width.saturating_sub(4));
        let offset = Self::list_width(width) + 2;
        if offset >= width || area.height <= 2 {
            return None;
        }
        let offset = offset as u16;
        let pane = Rect::new(area.x + offset, area.y, area.width - offset, area.height);
        Some(pane)
    }

    pub fn movie_preview(&self, area: Rect) -> Option<(&Path, Rect)> {
        if !matches!(self.preview, Preview::Movie) {
            return None;
        }
        Some((self.selected_path()?, Self::preview_pane(area)?))
    }

    fn image_preview(&self, area: Rect) -> Option<(&ImagePreview, Rect)> {
        let Preview::Image(image) = &self.preview else {
            return None;
        };
        Some((image, Self::preview_pane(area)?))
    }

    pub fn image_source(&self, area: Rect) -> Option<&ImageSource> {
        self.image_preview(area).map(|(image, _)| &image.source)
    }

    pub fn draw_image(
        &self,
        frame: &mut ratatui::Frame<'_>,
        area: Rect,
        picker: &ratatui_image::picker::Picker,
    ) {
        if let Some((image, pane)) = self.image_preview(area) {
            let mut view = image.view.borrow_mut();
            view.layout(&image.source, picker, pane);
            view.draw(frame, &image.source, picker, pane, 0);
        }
    }

    pub fn draw_decorations(&self, frame: &mut ratatui::Frame<'_>, area: Rect, no_colour: bool) {
        let width = usize::from(area.width.saturating_sub(4));
        let height = usize::from(area.height.saturating_sub(2));
        let now = std::time::Instant::now();
        let start = self.list_start();
        for (path, cell) in &self.recent {
            let mut marker = cell.get();
            marker.update(now);
            marker.visible = self.marker_focused
                && width > 0
                && height > 0
                && self
                    .entries
                    .iter()
                    .skip(start)
                    .take(height)
                    .any(|entry| &entry.path == path);
            marker.selected = marker.visible && self.selected_path() == Some(path.as_path());
            cell.set(marker);
        }
        if width == 0 || height == 0 {
            return;
        }
        for (row, entry) in self.entries.iter().skip(start).take(height).enumerate() {
            if let Some(symbol) = self.recent.get(&entry.path)
                .and_then(|cell| marker_symbol(cell.get().age))
            {
                frame.buffer_mut()[(area.x + 1, area.y + 1 + row as u16)]
                    .set_symbol(symbol)
                    .set_style(if no_colour {
                        Style::default()
                    } else {
                        Style::default().fg(Color::Yellow)
                    });
            }
        }
        let left = Self::list_width(width);
        let tracks = [
            (
                area.x + 2 + left.saturating_sub(1) as u16,
                self.entries.len().saturating_sub(height),
                self.list_start(),
            ),
            (
                area.right().saturating_sub(2),
                self.preview_max.get(),
                self.preview_scroll,
            ),
        ];
        for (index, (x, max, position)) in tracks.into_iter().enumerate() {
            if max == 0 || (index == 1 && left == width) {
                continue;
            }
            let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .begin_symbol(None)
                .end_symbol(None)
                .track_symbol(Some("│"))
                .thumb_symbol("┃")
                .track_style(if no_colour {
                    Style::default()
                } else {
                    Style::default().fg(Color::DarkGray)
                })
                .thumb_style(if no_colour {
                    Style::default()
                } else {
                    Style::default().fg(Color::Gray)
                });
            let mut state = ScrollbarState::new(max + 1)
                .position(position.min(max))
                .viewport_content_length(height);
            frame.render_stateful_widget(
                scrollbar,
                Rect::new(x, area.y + 1, 1, height as u16),
                &mut state,
            );
        }
    }
}
fn grep_json_bytes(value: &serde_json::Value) -> Result<Vec<u8>> {
    if let Some(text) = value.get("text").and_then(|v| v.as_str()) {
        Ok(text.as_bytes().to_vec())
    } else {
        use base64::Engine;
        Ok(base64::engine::general_purpose::STANDARD.decode(
            value
                .get("bytes")
                .and_then(|v| v.as_str())
                .context("Invalid ripgrep JSON text")?,
        )?)
    }
}

fn format_grep_results(output: &[u8]) -> Result<(Text<'static>, Vec<Option<GrepLink>>)> {
    let events: Vec<serde_json::Value> = output
        .split(|b| *b == b'\n')
        .filter(|line| !line.is_empty())
        .map(serde_json::from_slice)
        .collect::<std::result::Result<_, _>>()?;
    let number_width = events
        .iter()
        .filter(|event| event["type"] == "match")
        .filter_map(|event| event["data"]["line_number"].as_u64())
        .map(|number| number.to_string().len())
        .max()
        .unwrap_or(1);
    let mut rows = Vec::new();
    let mut links = Vec::new();
    let mut previous_path: Option<Vec<u8>> = None;
    for event in events {
        if event["type"] != "match" {
            continue;
        }
        let data = &event["data"];
        let path = grep_json_bytes(&data["path"])?;
        if previous_path.as_ref() != Some(&path) {
            if !rows.is_empty() {
                rows.push(Line::default());
                links.push(None);
            }
            let label = clean(&String::from_utf8_lossy(&path));
            links.push(Some(GrepLink {
                path: path_bytes(&path),
                line: None,
                start: 0,
                end: unicode_width::UnicodeWidthStr::width(label.as_str()),
            }));
            rows.push(Line::styled(label, Style::default().fg(Color::Magenta)));
            previous_path = Some(path.clone());
        }
        let line_number = data["line_number"].as_u64().unwrap_or(0) as usize;
        let digits = line_number.to_string().len();
        links.push(Some(GrepLink {
            path: path_bytes(&path),
            line: Some(line_number),
            start: number_width.saturating_sub(digits),
            end: number_width,
        }));
        let bytes = grep_json_bytes(&data["lines"])?;
        let content = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
        let content = content.strip_suffix(b"\r").unwrap_or(content);
        let mut spans = vec![
            Span::styled(
                format!(
                    "{:>number_width$}",
                    data["line_number"].as_u64().unwrap_or(0)
                ),
                Style::default().fg(Color::Yellow),
            ),
            Span::raw(": "),
        ];
        let mut offset = 0;
        if let Some(matches) = data["submatches"].as_array() {
            for matched in matches {
                let start = matched["start"].as_u64().unwrap_or(0) as usize;
                let end = matched["end"].as_u64().unwrap_or(0) as usize;
                if start < offset || end < start || end > content.len() {
                    continue;
                }
                spans.push(Span::raw(clean(&String::from_utf8_lossy(
                    &content[offset..start],
                ))));
                spans.push(Span::styled(
                    clean(&String::from_utf8_lossy(&content[start..end])),
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                ));
                offset = end;
            }
        }
        spans.push(Span::raw(clean(&String::from_utf8_lossy(
            &content[offset..],
        ))));
        rows.push(Line::from(spans));
    }
    if rows.is_empty() {
        rows.push(Line::raw("No matches."));
        links.push(None);
    }
    Ok((Text::from(rows), links))
}

fn clean(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}
fn clip(line: Line<'static>, width: usize) -> Line<'static> {
    use unicode_segmentation::UnicodeSegmentation;
    use unicode_width::UnicodeWidthStr;
    let mut used = 0;
    let mut spans = Vec::new();
    for span in line.spans {
        let text: String = span
            .content
            .graphemes(true)
            .take_while(|g| {
                used += g.width();
                used <= width
            })
            .collect();
        spans.push(Span::styled(text, line.style.patch(span.style)));
        if used >= width {
            break;
        }
    }
    Line::from(spans)
}
// Browsing a folder can select very large logs or binary files automatically.
fn read_preview_text(path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(DIFF_PREVIEW_FILE_LIMIT + 1)
        .read_to_end(&mut bytes)?;
    let truncated = bytes.len() as u64 > DIFF_PREVIEW_FILE_LIMIT;
    if truncated {
        bytes.pop();
        if let Err(error) = std::str::from_utf8(&bytes) {
            if error.error_len().is_none() {
                bytes.truncate(error.valid_up_to());
            }
        }
    }
    let mut text = String::from_utf8(bytes)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    if truncated {
        text.push_str("\n… Preview truncated. Enter to open the full file.");
    }
    Ok(text)
}

fn addition(path: &Path, relative: &Path) -> Result<String> {
    let name = clean(&relative.to_string_lossy());
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(String::new()),
        Err(error) => return Err(error.into()),
    };
    let bytes = if metadata.is_file() {
        std::fs::read(path)?
    } else if metadata.is_symlink() {
        std::fs::read_link(path)?
            .as_os_str()
            .as_encoded_bytes()
            .to_vec()
    } else {
        return Ok(String::new());
    };
    if bytes.contains(&0) || std::str::from_utf8(&bytes).is_err() {
        return Ok(format!(
            "diff --git a/{name} b/{name}\nBinary files /dev/null and b/{name} differ\n"
        ));
    }
    let source = std::str::from_utf8(&bytes)?;
    let mut patch = format!(
        "diff --git a/{name} b/{name}\n--- /dev/null\n+++ b/{name}\n@@ -0,0 +1,{} @@\n",
        source.lines().count()
    );
    for line in source.lines() {
        patch.push('+');
        patch.push_str(line);
        patch.push('\n');
    }
    if !source.is_empty() && !source.ends_with('\n') {
        patch.push_str("\\ No newline at end of file\n");
    }
    Ok(patch)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn command(root: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(root)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgSign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    fn select(view: &mut DirectoryView, filename: &str) {
        view.grep_all = false;
        view.cursor = view
            .entries
            .iter()
            .position(|e| e.path.ends_with(filename))
            .unwrap();
        view.load_preview().unwrap();
    }

    #[test]
    fn images_fit_the_preview_pane_and_keep_open_and_diff_actions() {
        let (dir, _) = crate::git_links::tests::repository();
        let assets = dir.path().join("assets");
        std::fs::create_dir(&assets).unwrap();
        let png = assets.join("photo.PNG");
        image::RgbImage::from_pixel(8, 8, image::Rgb([255, 0, 0]))
            .save(&png)
            .unwrap();
        command(dir.path(), &["add", "assets"]);
        command(dir.path(), &["commit", "-qm", "image"]);
        let mut view = DirectoryView::load(&assets).unwrap();
        let area = Rect::new(1, 2, 124, 10);
        assert!(matches!(
            view.image_source(area),
            Some(ImageSource::Raster(_))
        ));
        assert!(view.image_source(Rect::new(0, 0, 80, 10)).is_none());
        let picker = ratatui_image::picker::Picker::halfblocks();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(128, 14)).unwrap();
        terminal
            .draw(|frame| view.draw_image(frame, area, &picker))
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(42, 3)].bg, Color::Reset);
        assert_eq!(buffer[(43, 3)].bg, Color::Rgb(255, 0, 0));
        assert_eq!(buffer[(43, 11)].bg, Color::Reset);
        assert!(matches!(view.key(KeyCode::Enter).unwrap(), Action::Open(_)));

        std::fs::write(
            assets.join("icon.svg"),
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><rect width="10" height="10"/></svg>"#,
        ).unwrap();
        view.refresh().unwrap();
        view.key(KeyCode::Char('f')).unwrap();
        assert!(matches!(view.image_source(area), Some(ImageSource::Svg(_))));
        assert!(matches!(
            view.key(KeyCode::Char('d')).unwrap(),
            Action::Preview
        ));
        assert!(view.comparison_patch().unwrap().contains("+<svg"));
        std::fs::write(assets.join("icon.svg"), "broken").unwrap();
        view.refresh().unwrap();
        assert!(matches!(view.preview, Preview::Diff(_)));
        std::fs::remove_file(png).unwrap();
        view.refresh().unwrap();
        select(&mut view, "photo.PNG");
        assert!(matches!(view.preview, Preview::Diff(_)));
    }

    #[test]
    fn child_directory_inherits_file_filter_and_scopes_grep() {
        let (dir, _) = crate::git_links::tests::repository();
        let nested = dir.path().join("nested");
        std::fs::create_dir(&nested).unwrap();
        std::fs::write(nested.join("clean.txt"), "clean").unwrap();
        command(dir.path(), &["add", "nested"]);
        command(dir.path(), &["commit", "-qm", "clean"]);
        let mut parent = DirectoryView::load(dir.path()).unwrap();
        parent.key(KeyCode::Char('f')).unwrap();
        let mut child = DirectoryView::load(&nested).unwrap();
        child.inherit_filter(&parent).unwrap();
        assert!(child.changed_only && child.entries.is_empty());

        std::fs::write(nested.join("new.txt"), "needle inside").unwrap();
        std::fs::write(dir.path().join("outside.txt"), "needle outside").unwrap();
        parent.refresh().unwrap();
        parent.key(KeyCode::Char('f')).unwrap();
        let mut child = DirectoryView::load(&nested).unwrap();
        assert!(child.changed_only);
        child.inherit_filter(&parent).unwrap();
        assert!(!child.changed_only);
        assert_eq!(child.entries.len(), 2);

        parent.search_grep("needle").unwrap();
        let mut child = DirectoryView::load(&nested).unwrap();
        child.inherit_filter(&parent).unwrap();
        assert_eq!(child.grep_query.as_deref(), Some("needle"));
        assert_eq!(child.entries.len(), 1);
        assert!(child
            .render(120, true)
            .to_string()
            .contains("needle inside"));

        parent.key(KeyCode::Char('f')).unwrap();
        let mut child = DirectoryView::load(&nested).unwrap();
        child.inherit_filter(&parent).unwrap();
        child.key(KeyCode::Char('f')).unwrap();
        child.key(KeyCode::Char('f')).unwrap();
        assert_eq!(child.grep_query.as_deref(), Some("needle"));
        assert_eq!(child.grep_files.len(), 1);
        assert!(child.entries[0].path.ends_with("new.txt"));
    }

    #[test]
    fn non_git_document_previews_files_and_cycles_only_all_and_grep() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("sub")).unwrap();
        std::fs::write(root.join("note.txt"), "hello preview").unwrap();
        image::RgbImage::new(4, 4)
            .save(root.join("pic.png"))
            .unwrap();
        let mut document =
            crate::navigation::Document::load(root.to_owned(), Default::default()).unwrap();
        assert!(document.open_history().is_err());
        let view = document.directory_view.as_mut().unwrap();
        assert!(view.git_scope().is_none());
        assert!(!view.footer().to_string().contains("history"));
        assert!(!view.footer().to_string().contains("changed"));
        assert!(!view.render(120, true).to_string().contains("HEAD"));
        select(view, "note.txt");
        let text = view.render(120, true).to_string();
        assert!(text.contains("hello preview"));
        assert!(!text.contains("HEAD"));
        assert!(matches!(
            view.key(KeyCode::Char('d')).unwrap(),
            Action::None
        ));
        view.key(KeyCode::Char('f')).unwrap();
        assert_eq!(view.entries.len(), 3);
        select(view, "pic.png");
        assert!(matches!(view.preview, Preview::Image(_)));
        assert!(matches!(view.key(KeyCode::Enter).unwrap(), Action::Open(_)));
        view.search_grep("hello").unwrap();
        assert_eq!(view.entries.len(), 1);
        view.key(KeyCode::Char('f')).unwrap();
        assert_eq!(view.entries.len(), 3);
        view.key(KeyCode::Char('f')).unwrap();
        assert_eq!(view.grep_query.as_deref(), Some("hello"));
        view.show_all().unwrap();
        select(view, "note.txt");
        std::fs::write(root.join("note.txt"), "updated").unwrap();
        view.refresh().unwrap();
        assert!(view.render(120, true).to_string().contains("updated"));
    }

    #[test]
    fn large_text_preview_stops_at_a_character_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log");
        let mut text = "a".repeat(DIFF_PREVIEW_FILE_LIMIT as usize - 1);
        text.push_str("€end");
        std::fs::write(&path, text).unwrap();
        let preview = read_preview_text(&path).unwrap();
        assert!(preview.contains("Preview truncated"));
        assert!(!preview.contains("end"));
    }

    #[test]
    fn double_click_enters_only_the_same_directory_row() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        command(&root, &["init", "-q"]);
        let first = root.join("first");
        let second = root.join("second");
        std::fs::create_dir(&first).unwrap();
        std::fs::create_dir(&second).unwrap();
        let mut view = DirectoryView::load(&root).unwrap();
        let area = Rect::new(0, 0, 100, 20);
        let row = |path| {
            1 + view
                .entries
                .iter()
                .position(|entry| entry.path == path)
                .unwrap() as u16
        };
        let first_row = row(first);
        let second_row = row(second.clone());
        let click = |row, kind| MouseEvent {
            kind,
            column: 8,
            row,
            modifiers: KeyModifiers::NONE,
        };
        let down = MouseEventKind::Down(MouseButton::Left);
        let up = MouseEventKind::Up(MouseButton::Left);

        assert!(matches!(
            view.mouse(click(first_row, down), area).unwrap(),
            Action::None
        ));
        view.mouse(click(first_row, up), area).unwrap();
        assert!(matches!(
            view.mouse(click(second_row, down), area).unwrap(),
            Action::None
        ));
        view.mouse(click(second_row, up), area).unwrap();
        assert!(
            matches!(view.mouse(click(second_row, down), area).unwrap(), Action::Open(path) if path == second)
        );
        assert!(matches!(view.key(KeyCode::Enter).unwrap(), Action::Open(path) if path == second));
    }
    fn background_refresh(view: &mut DirectoryView) -> bool {
        view.last_poll = std::time::Instant::now() - std::time::Duration::from_secs(2);
        assert!(!view.poll_refresh().unwrap());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let changed = view.poll_refresh().unwrap();
            if view.pending_refresh.is_none() {
                return changed;
            }
            assert!(std::time::Instant::now() < deadline, "refresh timed out");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    #[test]
    fn diff_preview_selection_uses_scrolled_pane_coordinates() {
        let (dir, _) = crate::git_links::tests::repository();
        let mut view = DirectoryView::load(dir.path()).unwrap();
        let patch = "diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -1,2 +1,2 @@\n-old one\n-old two\n+new one\n+new two\n";
        let mut diff = crate::diff_view::DiffView::parse(patch);
        diff.fold_all(false);
        view.preview = Preview::Diff(diff);
        view.height = 3;
        let area = Rect::new(0, 0, 124, 5);
        let width = usize::from(area.width - 4);
        view.render(width, true);
        let Preview::Diff(diff) = &view.preview else {
            unreachable!()
        };
        let bounds = diff.selection_bounds();
        let row = bounds.iter().position(|sides| sides[0].is_some()).unwrap();
        view.preview_scroll = row.saturating_sub(1);
        view.render(width, true);
        let start = bounds[row][0].unwrap().0;
        let end = bounds[row][1].unwrap().0;
        let x = area.x as usize + 2 + DirectoryView::list_width(width) + 2;
        let y = area.y + 2;
        let mouse = |kind, column| MouseEvent {
            kind,
            column: column as u16,
            row: y,
            modifiers: KeyModifiers::empty(),
        };
        view.mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), x + start),
            area,
        )
        .unwrap();
        view.mouse(
            mouse(MouseEventKind::Drag(MouseButton::Left), x + end),
            area,
        )
        .unwrap();
        assert_eq!(
            view.text_selection.contents(&*view.selection_text.borrow()),
            "old one"
        );
        assert!(view.clear_text_selection());
    }

    #[test]
    fn grep_click_targets_follow_preview_scroll() {
        let (dir, _) = crate::git_links::tests::repository();
        let path = dir.path().join("match space.txt");
        std::fs::write(&path, "hit\n".repeat(20)).unwrap();
        let mut view = DirectoryView::load(dir.path()).unwrap();
        view.height = 4;
        view.search_grep("hit").unwrap();
        view.render(120, true);
        let area = Rect::new(0, 0, 124, 6);
        let x = 2 + DirectoryView::list_width(120) as u16 + 2;
        let click = |column, row| MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: crossterm::event::KeyModifiers::NONE,
        };
        let expected = view.directory.join("match space.txt");
        let (hover_file, hover_line, rect) = view.grep_link_at(x, 1, area).unwrap();
        assert_eq!(hover_file, expected);
        assert_eq!(hover_line, None);
        assert_eq!(rect.x, x);
        assert!(rect.width > 1);
        let (file, line) = view.grep_target_at(click(x, 1), area).unwrap();
        assert_eq!(file, expected);
        assert_eq!(line, None);
        let (_, hover_line, rect) = view.grep_link_at(x + 1, 2, area).unwrap();
        assert_eq!(hover_line, Some(1));
        assert_eq!(rect, Rect::new(x + 1, 2, 1, 1));
        let (file, line) = view.grep_target_at(click(x + 1, 2), area).unwrap();
        assert_eq!(file, expected);
        assert_eq!(line, Some(1));
        assert!(view.grep_target_at(click(x + 5, 2), area).is_none());
        view.preview_scroll = 10;
        let (_, line) = view.grep_target_at(click(x, 1), area).unwrap();
        assert_eq!(line, Some(10));
        assert!(view.grep_target_at(click(3, 1), area).is_none());
    }
    #[test]
    fn grep_line_numbers_align_across_files() {
        let records = concat!(
            "{\"type\":\"match\",\"data\":{\"path\":{\"text\":\"a\"},\"lines\":{\"text\":\"hit\\n\"},\"line_number\":2,\"submatches\":[]}}\n",
            "{\"type\":\"match\",\"data\":{\"path\":{\"text\":\"b\"},\"lines\":{\"text\":\"hit\\n\"},\"line_number\":1144,\"submatches\":[]}}\n"
        );
        let text = format_grep_results(records.as_bytes())
            .unwrap()
            .0
            .to_string();
        assert!(text.contains("   2: hit"));
        assert!(text.contains("1144: hit"));
    }
    #[test]
    fn grep_shows_matching_tree_and_lines_and_cycles_filters() {
        let (dir, _) = crate::git_links::tests::repository();
        std::fs::create_dir(dir.path().join("nested")).unwrap();
        std::fs::write(dir.path().join("nested/match.txt"), "first\nneedle here\n").unwrap();
        std::fs::write(dir.path().join("nested/other.txt"), "needle again\n").unwrap();
        let mut view = DirectoryView::load(dir.path()).unwrap();
        std::fs::write(dir.path().join("root-match.txt"), "needle root\n").unwrap();
        let snapshot = view.grep_snapshot();
        view.search_grep("needle").unwrap();
        assert!(view.selected_path().is_none());
        let Preview::Text(all) = &view.preview else {
            panic!("expected grep preview")
        };
        assert!(all.to_string().contains("needle root") && all.to_string().contains("needle here"));
        assert!(matches!(view.key(KeyCode::Enter).unwrap(), Action::None));
        view.key(KeyCode::Down).unwrap();
        assert!(view.selected_path().is_some());
        view.key(KeyCode::Char('a')).unwrap();
        assert!(view.selected_path().is_none());
        select(&mut view, "nested");
        let Preview::Text(preview) = &view.preview else {
            panic!("expected grep preview")
        };
        assert!(preview
            .lines
            .iter()
            .flat_map(|line| &line.spans)
            .any(|span| span.content == "needle"
                && span.style.fg == Some(Color::Red)
                && span.style.add_modifier.contains(Modifier::BOLD)));
        let preview = preview.to_string();
        assert!(preview.contains("nested/match.txt\n2: needle here"));
        assert!(preview.contains("nested/other.txt\n1: needle again"));
        view.restore_grep(&snapshot).unwrap();
        assert!(view.grep_query.is_none());
        view.search_grep("needle").unwrap();
        assert!(view
            .entries
            .iter()
            .any(|e| e.directory && e.path.ends_with("nested")));
        select(&mut view, "nested/match.txt");
        assert!(view
            .render(120, true)
            .to_string()
            .contains("2: needle here"));
        view.key(KeyCode::Char('f')).unwrap();
        assert!(!view.changed_only && view.grep_query.is_none());
        view.key(KeyCode::Char('f')).unwrap();
        assert!(view.changed_only && view.grep_query.is_none());
        view.key(KeyCode::Char('f')).unwrap();
        assert_eq!(view.grep_query.as_deref(), Some("needle"));
        assert!(view.search_grep("[").is_err());
        assert_eq!(view.grep_query.as_deref(), Some("needle"));
        view.search_grep("no-such-match-xyz").unwrap();
        assert!(view.entries.is_empty());
    }
    #[test]
    fn marker_clock_tracks_visibility_and_focus() {
        let now = std::time::Instant::now();
        let mut marker = Marker::new(now);
        marker.update(now + std::time::Duration::from_secs(40));
        assert_eq!(marker.age.as_secs(), 10);
        marker.visible = true;
        marker.update(now + std::time::Duration::from_secs(50));
        assert_eq!(marker_stage(marker.age), 1);
        marker.selected = true;
        marker.update(now + std::time::Duration::from_secs(60));
        assert_eq!(marker_stage(marker.age), 2);
        marker.visible = false;
        marker.update(now + std::time::Duration::from_secs(100));
        assert_eq!(marker_stage(marker.age), 2);
        marker.update(now + std::time::Duration::from_secs(140));
        assert_eq!(marker_stage(marker.age), 3);
    }
    #[test]
    fn marker_rendering_updates_visibility_and_symbols() {
        let (dir, _) = crate::git_links::tests::repository();
        let mut view = DirectoryView::load(dir.path()).unwrap();
        select(&mut view, "example.txt");
        let path = view.directory.join("example.txt");
        view.recent.insert(
            path.clone(),
            Cell::new(Marker::new(std::time::Instant::now())),
        );
        let row = view.cursor - view.list_start();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(124, 22)).unwrap();
        for (age, symbol) in [(0, "⦁"), (20, "•"), (40, "·")] {
            let mut marker = view.recent[&path].get();
            marker.age = std::time::Duration::from_secs(age);
            marker.updated = std::time::Instant::now();
            view.recent[&path].set(marker);
            terminal
                .draw(|frame| view.draw_decorations(frame, Rect::new(0, 0, 124, 22), false))
                .unwrap();
            assert_eq!(
                terminal.backend().buffer()[(1, 1 + row as u16)].symbol(),
                symbol
            );
            assert!(view.recent[&path].get().visible);
            assert!(view.recent[&path].get().selected);
        }
        view.set_marker_focus(false);
        assert!(!view.recent[&path].get().visible);
        assert!(!view.recent[&path].get().selected);
        view.set_marker_focus(true);
        terminal
            .draw(|frame| view.draw_decorations(frame, Rect::new(0, 0, 124, 22), false))
            .unwrap();
        assert!(view.recent[&path].get().visible);
        terminal
            .draw(|frame| view.draw_decorations(frame, Rect::new(0, 0, 124, 2), false))
            .unwrap();
        assert!(!view.recent[&path].get().visible);
    }
    #[test]
    fn pane_scrollbars_render_and_support_clicks_and_dragging() {
        let (dir, _) = crate::git_links::tests::repository();
        let root = dir.path();
        std::fs::write(root.join("example.txt"), "long preview\n".repeat(100)).unwrap();
        for index in 0..20 {
            std::fs::write(root.join(format!("new-{index:02}.txt")), "new\n").unwrap();
        }
        let mut view = DirectoryView::load(root).unwrap();
        view.height = 8;
        select(&mut view, "example.txt");
        let area = Rect::new(0, 0, 124, 10);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(124, 10)).unwrap();
        let text = view.render(120, true);
        view.preview_scroll = 10;
        let scrolled = view.render(120, true);
        assert_eq!(
            text.lines[0], scrolled.lines[0],
            "diff header must stay pinned"
        );
        assert_ne!(text.lines[1], scrolled.lines[1], "diff body must scroll");
        view.preview_scroll = 0;
        terminal
            .draw(|frame| {
                frame.render_widget(
                    ratatui::widgets::Paragraph::new(text),
                    Rect::new(2, 1, 120, 8),
                );
                view.draw_decorations(frame, area, true);
            })
            .unwrap();
        for x in [39, 122] {
            let symbols = (1..9)
                .map(|y| terminal.backend().buffer()[(x, y)].symbol())
                .collect::<String>();
            assert!(symbols.contains('┃') && symbols.contains('│'), "{symbols}");
        }
        assert_eq!(
            terminal.backend().buffer()[(40, 1)].symbol(),
            "│",
            "divider must sit directly beside the list scrollbar"
        );
        let mouse = |kind, column, row| MouseEvent {
            kind,
            column,
            row,
            modifiers: crossterm::event::KeyModifiers::NONE,
        };
        let selected = view.cursor;
        let patch = view.patch.clone();
        view.mouse(mouse(MouseEventKind::ScrollDown, 4, 3), area)
            .unwrap();
        assert_eq!(view.list_start(), 3);
        assert_eq!(view.cursor, selected);
        assert_eq!(view.patch, patch);
        assert_eq!(view.preview_scroll, 0);
        view.mouse(mouse(MouseEventKind::ScrollUp, 4, 3), area)
            .unwrap();
        assert_eq!(view.list_start(), 0);
        view.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 122, 8), area)
            .unwrap();
        assert_eq!(view.preview_scroll, view.preview_max.get());
        view.mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 122, 0), area)
            .unwrap();
        assert_eq!(view.preview_scroll, 0);
        view.mouse(mouse(MouseEventKind::Up(MouseButton::Left), 122, 0), area)
            .unwrap();
        assert!(view.dragging_scrollbar.is_none());
        view.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 39, 8), area)
            .unwrap();
        assert_eq!(view.cursor, 0, "scrollbar must not change selection");
        assert_eq!(view.list_start(), view.entries.len() - view.height);
        view.key(KeyCode::Down).unwrap();
        assert_eq!(view.cursor, 1);
        assert!(view.cursor >= view.list_start() && view.cursor < view.list_start() + view.height);
    }
    #[test]
    fn background_poll_detects_head_changes_with_unchanged_status_and_file() {
        let (dir, _) = crate::git_links::tests::repository();
        let root = dir.path();
        std::fs::write(root.join("example.txt"), "working\n").unwrap();
        let mut view = DirectoryView::load(root).unwrap();
        assert!(view.patch.contains("-after"));
        let changes = view.changes.clone();
        let stamp = view.preview_stamp;
        command(root, &["reset", "--mixed", "HEAD~1"]);
        assert!(background_refresh(&mut view));
        assert!(view.changes == changes);
        assert_eq!(view.preview_stamp, stamp);
        assert!(view.patch.contains("-before"));
        assert!(!background_refresh(&mut view));
    }
    #[test]
    fn background_poll_preserves_selection_filter_and_scroll_and_detects_changes() {
        let (dir, _) = crate::git_links::tests::repository();
        let root = dir.path();
        let mut view = DirectoryView::load(root).unwrap();
        select(&mut view, "example.txt");
        view.preview_scroll = 3;
        assert!(!background_refresh(&mut view));
        assert_eq!(view.preview_scroll, 3);
        std::fs::write(root.join("example.txt"), "polling update\n").unwrap();
        std::fs::write(root.join("new.txt"), "new file\n").unwrap();
        assert!(background_refresh(&mut view));
        assert!(!view.changed_only);
        assert!(view.selected_path().unwrap().ends_with("example.txt"));
        assert_eq!(view.preview_scroll, 3);
        assert!(view.patch.contains("+polling update"));
        std::fs::write(root.join("example.txt"), "another edit\n").unwrap();
        assert!(background_refresh(&mut view));
        assert!(view.patch.contains("+another edit"));
        assert!(view.entries.iter().any(|e| e.path.ends_with("new.txt")));
        command(root, &["add", "."]);
        command(root, &["commit", "-qm", "Commit polled changes"]);
        assert!(background_refresh(&mut view));
        assert!(view.patch.is_empty());
        std::fs::remove_file(root.join("new.txt")).unwrap();
        assert!(background_refresh(&mut view));
        assert!(view.changes.contains_key(&view.directory.join("new.txt")));
        view.key(KeyCode::Char('f')).unwrap();
        select(&mut view, "new.txt");
        command(root, &["add", "."]);
        command(root, &["commit", "-qm", "Remove selected file"]);
        assert!(background_refresh(&mut view));
        assert!(view.changed_only);
        assert!(view.entries.is_empty());
        assert_eq!(view.preview_scroll, 0);
    }

    #[test]
    fn caption_only_marks_other_files_updated_since_open() {
        let (dir, _) = crate::git_links::tests::repository();
        let mut view = DirectoryView::load(dir.path()).unwrap();
        let foreground = view.directory.join("example.txt");
        let other = view.directory.join("other.txt");
        std::fs::write(&other, "before open").unwrap();
        assert!(background_refresh(&mut view));

        let opened = std::time::Instant::now();
        view.set_marker_focus(false);
        std::fs::write(&foreground, "foreground edit").unwrap();
        assert!(background_refresh(&mut view));
        assert!(view.recent.contains_key(&other));
        assert!(view.recent.contains_key(&foreground));
        assert_eq!(view.caption_marker(&foreground, opened, true, std::time::Instant::now()), None);

        std::fs::write(&other, "new edit after open").unwrap();
        assert!(background_refresh(&mut view));
        let detected = view.recent[&other].get().detected;
        assert_eq!(view.caption_marker(&foreground, detected, true, detected), None);
        assert!(view.caption_files().next().is_none());
        for (seconds, expected) in [(0, Some("⦁")), (20, Some("•")), (40, Some("·")), (60, None)] {
            let now = detected + std::time::Duration::from_secs(seconds);
            if seconds > 0 {
                assert!(view.expire_markers(now));
            }
            assert_eq!(view.caption_marker(&foreground, opened, true, now), expected);
            let files = view.caption_files().collect::<Vec<_>>();
            if expected.is_some() {
                assert_eq!(files, [Path::new("other.txt")]);
            } else {
                assert!(files.is_empty());
            }
        }
        assert!(view.recent.contains_key(&other));
    }

    #[test]
    fn caption_slows_while_hidden_and_resumes_when_visible() {
        use std::time::{Duration, Instant};
        let (dir, _) = crate::git_links::tests::repository();
        let mut view = DirectoryView::load(dir.path()).unwrap();
        view.set_marker_focus(false);
        let foreground = view.directory.join("example.txt");
        let opened = Instant::now();
        let at = |seconds: u64| opened + Duration::from_secs(seconds + 1);
        view.recent.insert(view.directory.join("other.txt"), Cell::new(Marker::new(at(0))));
        let draw = |view: &mut DirectoryView, seconds, visible| {
            view.expire_markers(at(seconds));
            view.caption_marker(&foreground, opened, visible, at(seconds))
        };
        assert_eq!(draw(&mut view, 0, true), Some("⦁"));
        assert_eq!(draw(&mut view, 10, false), None);
        assert_eq!(draw(&mut view, 46, true), Some("⦁")); // 10 + 36 / 4 = 19
        assert_eq!(draw(&mut view, 47, true), Some("•"));
        // Focus loss hides the caption without another draw until focus returns.
        view.set_marker_focus_at(false, at(67));
        assert_eq!(draw(&mut view, 146, true), Some("·"));
        assert_eq!(draw(&mut view, 147, true), None);
    }

    #[test]
    fn covered_directory_marks_updates_and_catches_up_on_return() {
        let (dir, _) = crate::git_links::tests::repository();
        let root = dir.path();
        let mut view = DirectoryView::load(root).unwrap();
        select(&mut view, "example.txt");
        let edited = view.directory.join("example.txt");
        let added = view.directory.join("new.txt");
        view.set_marker_focus(false);

        std::fs::write(&edited, "edited while covered\n").unwrap();
        assert!(background_refresh(&mut view));
        assert!(view.recent.contains_key(&edited));
        assert!(!view.recent[&edited].get().visible);
        assert!(
            view.patch.is_empty(),
            "the covered preview should stay idle"
        );

        std::fs::write(&added, "added just before returning\n").unwrap();
        view.set_marker_focus(true);
        view.refresh().unwrap();
        assert!(view.recent.contains_key(&edited));
        assert!(view.recent.contains_key(&added));
        assert!(view.patch.contains("+edited while covered"));
        assert_eq!(view.selected_path(), Some(edited.as_path()));
    }

    #[test]
    fn explicit_all_mode_includes_clean_files_and_survives_refresh() {
        let (dir, _) = crate::git_links::tests::repository();
        let root = dir.path();
        std::fs::write(root.join("clean.txt"), "clean\n").unwrap();
        command(root, &["add", "."]);
        command(root, &["commit", "-qm", "Add clean file"]);
        std::fs::write(root.join("example.txt"), "working\n").unwrap();
        let mut view = DirectoryView::load(root).unwrap();
        assert!(view.changed_only);
        assert!(!view
            .entries
            .iter()
            .any(|entry| entry.path.ends_with("clean.txt")));
        view.show_all().unwrap();
        select(&mut view, "clean.txt");
        assert!(!view.changed_only);
        assert!(matches!(view.open(), Action::Open(_)));
        view.refresh().unwrap();
        assert!(!view.changed_only);
        assert!(view
            .entries
            .iter()
            .any(|entry| entry.path.ends_with("clean.txt")));
        view.search_grep("working").unwrap();
        assert!(view.grep_query.is_some());
        view.show_all().unwrap();
        assert!(view.grep_query.is_none());
        assert!(!view.grep_all);
        select(&mut view, "clean.txt");
    }

    #[test]
    fn directory_status_colours_changed_files_and_their_parents_on_open_and_refresh() {
        let (dir, _) = crate::git_links::tests::repository();
        let root = dir.path().canonicalize().unwrap();
        let nested = root.join("nested");
        std::fs::create_dir(&nested).unwrap();
        std::fs::write(root.join(".gitignore"), "ignored.txt\n").unwrap();
        std::fs::write(nested.join("tracked.txt"), "before\n").unwrap();
        command(&root, &["add", "."]);
        command(&root, &["commit", "-qm", "Add nested file"]);
        std::fs::write(nested.join("tracked.txt"), "after\n").unwrap();
        std::fs::write(root.join("new file.txt"), "new\n").unwrap();
        std::fs::write(root.join("ignored.txt"), "ignored\n").unwrap();

        let mut document =
            crate::navigation::Document::load(root.clone(), Default::default()).unwrap();
        let view = document.directory_view.as_mut().unwrap();
        view.show_all().unwrap();
        // The cursor has its own style. Keep it off the entries under test.
        select(view, ".gitignore");
        let colour = |view: &DirectoryView, name: &str| {
            let row = view
                .entries
                .iter()
                .position(|e| e.path.ends_with(name))
                .unwrap();
            view.render(80, true).lines[row].spans[0].style.fg
        };
        let changed = Some(Color::Rgb(250, 189, 47));
        assert_eq!(colour(view, "nested"), changed);
        assert_eq!(colour(view, "new file.txt"), changed);
        assert_eq!(colour(view, "ignored.txt"), None);
        assert_eq!(colour(view, "example.txt"), None);
        let child = DirectoryView::load(&nested).unwrap();
        assert!(child.relevant(&nested.join("tracked.txt")));

        std::fs::write(nested.join("tracked.txt"), "before\n").unwrap();
        std::fs::write(root.join("example.txt"), "edited\n").unwrap();
        view.refresh().unwrap();
        assert_eq!(colour(view, "nested"), None);
        assert_eq!(colour(view, "example.txt"), changed);
    }

    #[test]
    fn directory_combines_staged_and_unstaged_changes_and_handles_other_file_states() {
        let (dir, _) = crate::git_links::tests::repository();
        let root = dir.path();
        std::fs::write(root.join("clean.txt"), "unchanged\n").unwrap();
        std::fs::write(root.join("deleted.txt"), "remove\n").unwrap();
        std::fs::create_dir(root.join("clean-folder")).unwrap();
        std::fs::write(root.join("clean-folder/file.txt"), "clean\n").unwrap();
        command(root, &["add", "."]);
        command(root, &["commit", "-qm", "Add files"]);
        std::fs::write(root.join("example.txt"), "staged\n").unwrap();
        command(root, &["add", "example.txt"]);
        std::fs::write(root.join("example.txt"), "working\n").unwrap();
        std::fs::remove_file(root.join("deleted.txt")).unwrap();
        std::fs::create_dir(root.join("nested")).unwrap();
        std::fs::write(root.join("nested/new file.txt"), "new\n").unwrap();
        let mut view = DirectoryView::load(root).unwrap();
        assert!(view.changed_only);
        assert!(
            !DirectoryView::load(&root.join("clean-folder"))
                .unwrap()
                .changed_only
        );
        select(&mut view, "example.txt");
        assert!(view.patch.contains("-after\n+working"));
        assert!(!view.entries.iter().any(|e| e.path.ends_with("clean.txt")));
        assert!(view
            .entries
            .iter()
            .any(|e| e.path.ends_with("nested") && e.directory));
        select(&mut view, "nested/new file.txt");
        assert!(view.patch.contains("+new"));
        select(&mut view, "deleted.txt");
        assert!(view.patch.contains("-remove"));
        assert!(matches!(view.key(KeyCode::Enter).unwrap(), Action::Preview));
        view.key(KeyCode::Char('f')).unwrap();
        select(&mut view, "clean.txt");
        assert!(view.patch.is_empty());
        assert!(matches!(view.key(KeyCode::Enter).unwrap(), Action::Open(_)));
        view.refresh().unwrap();
        assert!(
            !view.changed_only,
            "refresh must preserve the user's choice"
        );
        for width in [0, 1, 20, 89, 90, 120] {
            assert!(
                view.render(width, true)
                    .lines
                    .iter()
                    .all(|line| line.width() <= width),
                "width {width}"
            );
        }
        view.key(KeyCode::Char('f')).unwrap();
        select(&mut view, "example.txt");
        let text = view.render(120, true).to_string();
        assert!(text.contains("after") && text.contains("working"));
        assert!(view.patch.starts_with("diff --git "));
        if let Preview::Diff(diff) = &view.preview {
            let rendered = diff.render(120, true);
            let header = rendered.lines[0].to_string();
            assert!(header.starts_with("example.txt "));
            let label = "(HEAD → working tree)";
            let start = header.find(label).unwrap();
            let label_center = Line::raw(&header[..start]).width() + Line::raw(label).width() / 2;
            let divider = rendered
                .lines
                .iter()
                .find_map(|line| {
                    let text = line.to_string();
                    text.find(" │ ")
                        .map(|offset| Line::raw(&text[..offset]).width() + 1)
                })
                .unwrap();
            assert_eq!(label_center, divider);
        } else {
            panic!("expected diff preview");
        }
        let mut document =
            crate::navigation::Document::load(root.to_owned(), Default::default()).unwrap();
        select(document.directory_view.as_mut().unwrap(), "deleted.txt");
        assert!(document
            .open_directory_diff()
            .unwrap()
            .source
            .contains("-remove"));
    }
    #[test]
    fn directory_preview_shows_scoped_foldable_changes_and_blues_the_heading() {
        let (dir, _) = crate::git_links::tests::repository();
        let root = dir.path();
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("src/tracked.txt"), "previous value\n").unwrap();
        std::fs::write(root.join("src/deleted.txt"), "deleted value\n").unwrap();
        std::fs::write(root.join("move.txt"), "moved value\n").unwrap();
        command(root, &["add", "src", "move.txt"]);
        command(root, &["commit", "-qm", "Add directory files"]);
        std::fs::write(root.join("src/tracked.txt"), "updated value\n").unwrap();
        std::fs::remove_file(root.join("src/deleted.txt")).unwrap();
        std::fs::write(root.join("src/untracked.txt"), "untracked value\n").unwrap();
        std::fs::write(root.join("example.txt"), "outside value\n").unwrap();
        command(root, &["mv", "move.txt", "src/moved.txt"]);

        let mut document =
            crate::navigation::Document::load(root.to_owned(), Default::default()).unwrap();
        let view = document.directory_view.as_mut().unwrap();
        view.height = 24;
        select(view, "src");
        assert!(view.patch.contains("+updated value"));
        assert!(view.patch.contains("-deleted value"));
        assert!(view.patch.contains("+untracked value"));
        assert!(view
            .patch
            .contains("rename from move.txt\nrename to src/moved.txt"));
        assert!(!view.patch.contains("outside value"));
        if let Preview::Diff(diff) = &view.preview {
            let folded = diff.render(110, true);
            assert_eq!(folded.lines[0].to_string().trim_end(), "src/");
            assert_eq!(
                folded.lines[0].style.fg,
                crate::diff_view::path_style(true).fg
            );
            assert!(folded.to_string().contains("+ src/tracked.txt"));
        } else {
            panic!("expected a directory diff preview");
        }
        let _ = view.render(150, true);
        assert!(
            matches!(view.key(KeyCode::Enter).unwrap(), Action::Open(path) if path.ends_with("src"))
        );
        view.key(KeyCode::Tab).unwrap();
        view.key(KeyCode::Char('e')).unwrap();
        let expanded = view.render(150, true).to_string();
        assert!(expanded.contains("updated value") && expanded.contains("untracked value"));
        assert!(matches!(
            view.key(KeyCode::Char('d')).unwrap(),
            Action::Preview
        ));
        let comparison = document.open_directory_diff().unwrap();
        assert!(comparison.title.unwrap().ends_with("src/"));
        assert!(comparison.diff.is_some());
    }

    #[test]
    fn diff_preview_omits_large_files_and_keeps_smaller_changes() {
        let (dir, _) = crate::git_links::tests::repository();
        let root = dir.path();
        let src = root.join("src");
        std::fs::create_dir(&src).unwrap();
        let large = vec![b'x'; DIFF_PREVIEW_FILE_LIMIT as usize];
        std::fs::write(src.join("deleted [large].txt"), &large).unwrap();
        std::fs::write(src.join("small.txt"), "before\n").unwrap();
        command(root, &["add", "src"]);
        command(root, &["commit", "-qm", "Add files"]);
        std::fs::remove_file(src.join("deleted [large].txt")).unwrap();
        std::fs::write(src.join("small.txt"), "after\n").unwrap();
        std::fs::write(src.join("boundary.txt"), &large).unwrap();
        std::fs::write(src.join("under.txt"), &large[..large.len() - 1]).unwrap();

        let mut document =
            crate::navigation::Document::load(root.to_owned(), Default::default()).unwrap();
        let view = document.directory_view.as_mut().unwrap();
        assert!(view.selected_path().unwrap().ends_with("boundary.txt"));
        assert!(view.patch.is_empty());
        select(view, "src");
        assert!(view.patch.contains("+after"));
        assert!(view.patch.contains("src/under.txt"));
        assert!(!view.patch.contains("deleted [large].txt"));
        assert!(!view.patch.contains("boundary.txt"));
        assert!(view
            .render(150, true)
            .to_string()
            .contains("Omitted 2 files ≥768 KiB"));

        let full = document.open_directory_diff().unwrap();
        assert!(full.source.contains("deleted [large].txt"));
        assert!(full.source.contains("boundary.txt"));

        let view = document.directory_view.as_mut().unwrap();
        select(view, "boundary.txt");
        assert!(view.patch.is_empty());
        assert!(view
            .render(150, true)
            .to_string()
            .contains("Omitted 1 file ≥768 KiB"));
        assert!(matches!(
            view.key(KeyCode::Char('d')).unwrap(),
            Action::Preview
        ));
        assert!(
            matches!(view.key(KeyCode::Enter).unwrap(), Action::Open(path) if path.ends_with("boundary.txt"))
        );
    }

    #[test]
    fn staged_renames_include_both_paths_in_preview() {
        let (dir, _) = crate::git_links::tests::repository();
        assert!(!DirectoryView::load(dir.path()).unwrap().changed_only);
        command(dir.path(), &["mv", "example.txt", "renamed name.txt"]);
        let mut view = DirectoryView::load(dir.path()).unwrap();
        select(&mut view, "renamed name.txt");
        assert!(view.patch.contains("rename from example.txt"));
        assert!(view.patch.contains("rename to renamed name.txt"));
        let row = view
            .entries
            .iter()
            .position(|e| e.path.ends_with("renamed name.txt"))
            .unwrap();
        view.mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 4,
                row: row as u16 + 1,
                modifiers: crossterm::event::KeyModifiers::NONE,
            },
            Rect::new(0, 0, 124, 28),
        )
        .unwrap();
        assert!(view.entries[view.cursor].path.ends_with("renamed name.txt"));
    }
    #[test]
    fn initial_repository_shows_combined_addition_without_head() {
        let dir = tempfile::tempdir().unwrap();
        command(dir.path(), &["init", "-q", "--template="]);
        let path = dir.path().join("first.txt");
        std::fs::write(&path, "first\n").unwrap();
        command(dir.path(), &["add", "first.txt"]);
        std::fs::write(&path, "second\n").unwrap();
        let view = DirectoryView::load(dir.path()).unwrap();
        assert!(view.patch.contains("+second"));
    }
}
