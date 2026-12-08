//! Background text search beside the current file and in its includes.

use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File},
    io::{BufRead, BufReader},
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, TryRecvError},
        Arc,
    },
};

use anyhow::{Context, Result};
use regex::{Regex, RegexBuilder};
use serde::Deserialize;
use unicode_width::UnicodeWidthStr;

const MAX_HITS: usize = 1_000;

#[derive(Clone)]
pub(crate) struct Scope {
    pub(crate) source: PathBuf,
    pub(crate) project: Option<PathBuf>,
}

pub(crate) struct Hit {
    pub(crate) path: Arc<PathBuf>,
    pub(crate) line: usize,
    pub(crate) text: String,
    pub(crate) columns: Range<usize>,
}

pub(crate) enum Row {
    File(String),
    Hit(Hit),
    Notice(&'static str),
}

pub(crate) struct Scan {
    result: Receiver<Result<Vec<Row>>>,
    cancelled: Arc<AtomicBool>,
}

impl Scan {
    pub(crate) fn start(scope: Scope, query: String) -> Result<Self> {
        let (sender, result) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let stop = cancelled.clone();
        std::thread::Builder::new()
            .name("mdcat-find-files".into())
            .spawn(move || {
                let _ = sender.send(search(&scope, &query, &stop));
            })?;
        Ok(Self { result, cancelled })
    }

    pub(crate) fn poll(&self) -> Option<Result<Vec<Row>>> {
        match self.result.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Empty) => None,
            Err(error) => Some(Err(error.into())),
        }
    }
}

impl Drop for Scan {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

pub(crate) fn literal_pattern(query: &str) -> std::result::Result<Regex, regex::Error> {
    RegexBuilder::new(&regex::escape(query))
        .case_insensitive(true)
        .build()
}

fn search(scope: &Scope, query: &str, cancelled: &AtomicBool) -> Result<Vec<Row>> {
    let pattern = literal_pattern(query)?;
    let directory = scope
        .source
        .parent()
        .context("Current file has no parent directory")?;
    let directory = directory.canonicalize()?;
    let source = scope.source.canonicalize()?;
    let mut seen = HashSet::from([source]);
    let mut candidates = BTreeMap::new();
    for entry in fs::read_dir(&directory)?.flatten() {
        if cancelled.load(Ordering::Relaxed) {
            return Ok(Vec::new());
        }
        let path = entry.path();
        if path.is_file() {
            candidates.insert(path, entry.file_name().to_string_lossy().into_owned());
        }
    }
    let includes = include_files(scope, &directory, cancelled);

    let mut rows = Vec::new();
    let mut total = 0;
    for (path, label) in candidates.into_iter().chain(includes) {
        if cancelled.load(Ordering::Relaxed) {
            break;
        }
        let Ok(resolved) = path.canonicalize() else {
            continue;
        };
        if !seen.insert(resolved) || mdcat::is_image_path(&path) {
            continue;
        }
        let Some(mut hits) = scan_file(&pattern, path, MAX_HITS + 1 - total, cancelled) else {
            continue;
        };
        if hits.is_empty() {
            continue;
        }
        let truncated = hits.len() > MAX_HITS - total;
        hits.truncate(MAX_HITS - total);
        total += hits.len();
        if !hits.is_empty() {
            rows.push(Row::File(clean(&label)));
            rows.extend(hits.into_iter().map(Row::Hit));
        }
        if truncated {
            rows.push(Row::Notice("Only the first 1,000 nearby matches are shown"));
            break;
        }
    }
    Ok(rows)
}

fn include_files(
    scope: &Scope,
    directory: &Path,
    cancelled: &AtomicBool,
) -> Vec<(PathBuf, String)> {
    let Ok(file) = File::open(&scope.source) else {
        return Vec::new();
    };
    let pattern = Regex::new(r#"^[\t ]*#[\t ]*include[\t ]*(?:"([^"\r\n]+)"|<([^>\r\n]+)>)"#)
        .expect("include syntax");
    let mut roots = vec![directory.to_owned()];
    let configured = configured_include_roots(&scope.source, directory);
    roots.extend(configured);
    if let Some(root) = &scope.project {
        roots.extend([root.clone(), root.join("include")]);
    }
    for variable in ["CPATH", "CPLUS_INCLUDE_PATH"] {
        if let Some(paths) = std::env::var_os(variable) {
            roots.extend(std::env::split_paths(&paths));
        }
    }
    if let Some(sdk) = std::env::var_os("SDKROOT") {
        roots.push(PathBuf::from(sdk).join("usr/include"));
    }
    #[cfg(unix)]
    roots.extend([
        PathBuf::from("/usr/local/include"),
        PathBuf::from("/usr/include"),
    ]);
    let mut paths = Vec::new();
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        if cancelled.load(Ordering::Relaxed) {
            break;
        }
        let Some(found) = pattern.captures(&line) else {
            continue;
        };
        let Some(name) = found
            .get(1)
            .or_else(|| found.get(2))
            .map(|name| name.as_str())
        else {
            continue;
        };
        if let Some(path) = roots
            .iter()
            .map(|root| root.join(name))
            .find(|path| path.is_file())
        {
            paths.push((path, name.to_owned()));
        }
    }
    paths
}

fn configured_include_roots(source: &Path, directory: &Path) -> Vec<PathBuf> {
    #[derive(Deserialize)]
    struct Command {
        directory: PathBuf,
        file: PathBuf,
        arguments: Option<Vec<String>>,
        command: Option<String>,
    }

    let commands = directory
        .ancestors()
        .flat_map(|base| {
            [
                base.join("compile_commands.json"),
                base.join("build/compile_commands.json"),
            ]
        })
        .find_map(|path| serde_json::from_slice::<Vec<Command>>(&fs::read(path).ok()?).ok());
    let Some(commands) = commands else {
        return Vec::new();
    };
    let source = source.canonicalize().unwrap_or_else(|_| source.to_owned());
    let command = commands
        .iter()
        .find(|entry| entry.directory.join(&entry.file) == source)
        .or_else(|| {
            commands
                .iter()
                .find(|entry| entry.directory.join(&entry.file).parent() == Some(directory))
        });
    let Some(command) = command else {
        return Vec::new();
    };
    let arguments = command
        .arguments
        .clone()
        .or_else(|| shell_words::split(command.command.as_deref()?).ok())
        .unwrap_or_default();
    let mut args = arguments.iter();
    let mut roots = Vec::new();
    while let Some(arg) = args.next() {
        let Some(path) = ["-I", "-iquote", "-isystem", "-idirafter"]
            .iter()
            .find_map(|flag| arg.strip_prefix(flag))
        else {
            continue;
        };
        let path = if path.is_empty() {
            args.next().map(String::as_str)
        } else {
            Some(path)
        };
        if let Some(path) = path {
            roots.push(command.directory.join(path));
        }
    }
    roots
}

fn scan_file(
    pattern: &Regex,
    path: PathBuf,
    limit: usize,
    cancelled: &AtomicBool,
) -> Option<Vec<Hit>> {
    let mut reader = BufReader::new(File::open(&path).ok()?);
    // Detect ordinary binaries before collecting a potentially long first line.
    if reader.fill_buf().ok()?.contains(&0) {
        return None;
    }
    let path = Arc::new(path);
    let mut hits = Vec::new();
    let mut number = 0;
    let mut buffer = Vec::new();
    while !cancelled.load(Ordering::Relaxed) {
        buffer.clear();
        if reader.read_until(b'\n', &mut buffer).ok()? == 0 {
            break;
        }
        if buffer.contains(&0) {
            return None;
        }
        number += 1;
        let line = std::str::from_utf8(&buffer)
            .ok()?
            .trim_end_matches(['\n', '\r']);
        if let Some(hit) = pattern.find(line) {
            let start = line.floor_char_boundary(hit.start().saturating_sub(256));
            let end = line.ceil_char_boundary(hit.end().saturating_add(256).min(line.len()));
            let prefix = clean(&line[start..hit.start()]);
            let matched = clean(hit.as_str());
            let column = prefix.width() + usize::from(start > 0);
            hits.push(Hit {
                path: path.clone(),
                line: number,
                text: format!(
                    "{}{}{}{}{}",
                    if start > 0 { "…" } else { "" },
                    prefix,
                    matched,
                    clean(&line[hit.end()..end]),
                    if end < line.len() { "…" } else { "" }
                ),
                columns: column..column + matched.width(),
            });
            if hits.len() == limit {
                break;
            }
        }
    }
    Some(hits)
}

fn clean(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn searches_siblings_and_explicit_includes_without_recursing_into_other_directories() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let src = root.join("src");
        let headers = root.join("headers");
        let config_headers = root.join("configured headers");
        for directory in [&src, &headers, &config_headers] {
            fs::create_dir(directory).unwrap();
        }
        let origin = src.join("main.cpp");
        fs::write(
            &origin,
            "#include \"../headers/local.h\"\n# include <configured.h>\nneedle.\n",
        )
        .unwrap();
        fs::write(src.join("peer.cpp"), "prefix\nNEEDLE. and needle.\n").unwrap();
        fs::write(src.join("binary"), b"\0needle.\n").unwrap();
        fs::write(headers.join("local.h"), "needle.\n").unwrap();
        fs::write(headers.join("unreferenced.h"), "needle.\n").unwrap();
        fs::write(config_headers.join("configured.h"), "x\n\nneedle.\n").unwrap();
        let command = serde_json::json!([{"directory": root, "file": origin, "arguments": ["clang++", "-I", "configured headers", "src/main.cpp"]}]);
        fs::write(root.join("compile_commands.json"), command.to_string()).unwrap();

        let scope = Scope {
            source: origin,
            project: Some(root),
        };
        let results = search(&scope, "needle.", &AtomicBool::new(false)).unwrap();
        let hits: Vec<_> = results
            .iter()
            .filter_map(|row| match row {
                Row::Hit(hit) => Some((hit.path.file_name().unwrap().to_str().unwrap(), hit.line)),
                _ => None,
            })
            .collect();
        assert_eq!(hits, [("peer.cpp", 2), ("local.h", 1), ("configured.h", 3)]);
    }
}
