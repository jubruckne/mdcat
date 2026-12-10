use std::{collections::HashMap, fmt::Write, path::Path};

use url::Url;

use super::super::{absolute, is_build_directory, markdown};

#[derive(Default)]
struct FileEntry<'a> {
    name: &'a str,
    directory: u64,
}

struct Source {
    label: String,
    url: Option<Url>,
}

impl Source {
    fn new(
        index: u64,
        file: Option<&FileEntry<'_>>,
        dirs: &HashMap<u64, &str>,
        fallback: &Path,
    ) -> Self {
        let Some(file) = file.filter(|file| !file.name.is_empty()) else {
            return Self {
                label: format!("File #{index}"),
                url: None,
            };
        };
        let base = dirs.get(&0).map_or_else(
            || fallback.to_path_buf(),
            |dir| absolute(fallback, Path::new(dir)),
        );
        let directory = dirs.get(&file.directory).map_or_else(
            || base.clone(),
            |dir| {
                if file.directory == 0 {
                    base.clone()
                } else {
                    absolute(&base, Path::new(dir))
                }
            },
        );
        let path = absolute(&directory, Path::new(file.name));
        let label = base
            .parent()
            .and_then(|root| path.strip_prefix(root).ok())
            .unwrap_or(&path);
        Self {
            label: markdown(&label.to_string_lossy()),
            url: path
                .is_file()
                .then(|| Url::from_file_path(&path).ok())
                .flatten(),
        }
    }

    fn link(&self, line: u64) -> String {
        self.url.clone().map_or_else(
            || self.label.clone(),
            |mut url| {
                url.set_fragment(Some(&format!("L{line}")));
                format!("[{}](<{url}>)", self.label)
            },
        )
    }
}

pub(super) fn render(out: &mut String, report: &str, artifact: &Path) {
    let fallback = artifact
        .ancestors()
        .skip(1)
        .find(|path| is_build_directory(path))
        .or_else(|| artifact.parent())
        .unwrap_or(Path::new(""));
    let mut directories = HashMap::new();
    let mut files = HashMap::<u64, FileEntry<'_>>::new();
    let mut sources = HashMap::new();
    let mut active_file = None;
    let mut in_rows = false;
    let mut has_rows = false;

    for line in report.lines().map(str::trim) {
        if line.starts_with("debug_line[") {
            directories.clear();
            files.clear();
            sources.clear();
            active_file = None;
            in_rows = false;
        } else if let Some((index, path)) = indexed(line, "include_directories[") {
            if let Some(path) = path.trim().strip_prefix('=').and_then(quoted) {
                directories.insert(index, path);
            }
        } else if let Some((index, _)) = indexed(line, "file_names[") {
            active_file = Some(index);
        } else if line.starts_with("Address ") {
            active_file = None;
            in_rows = true;
        } else if let Some(index) = active_file {
            let file = files.entry(index).or_default();
            if let Some(name) = line.strip_prefix("name:").and_then(quoted) {
                file.name = name;
            } else if let Some(directory) = line
                .strip_prefix("dir_index:")
                .and_then(|index| index.trim().parse().ok())
            {
                file.directory = directory;
            }
        } else if in_rows {
            let Some((address, line, column, index)) = row(line) else {
                continue;
            };
            if !has_rows {
                out.push_str(
                    "| Address | Line | Column | Source |\n| ---: | ---: | ---: | --- |\n",
                );
                has_rows = true;
            }
            let source = sources
                .entry(index)
                .or_insert_with(|| Source::new(index, files.get(&index), &directories, fallback));
            writeln!(
                out,
                "| {address:#x} | {line} | {column} | {} |",
                source.link(line)
            )
            .unwrap();
        }
    }

    if has_rows {
        out.push('\n');
    } else {
        out.push_str("No source-line mappings decoded.\n\n");
    }
}

fn indexed<'a>(line: &'a str, prefix: &str) -> Option<(u64, &'a str)> {
    let (index, rest) = line.strip_prefix(prefix)?.split_once(']')?;
    Some((index.trim().parse().ok()?, rest))
}

fn quoted(value: &str) -> Option<&str> {
    value.trim().strip_prefix('"')?.strip_suffix('"')
}

fn row(line: &str) -> Option<(u64, u64, u64, u64)> {
    let mut fields = line.split_whitespace();
    let address = u64::from_str_radix(fields.next()?.strip_prefix("0x")?, 16).ok()?;
    let line = fields.next()?.parse().ok()?;
    let column = fields.next()?.parse().ok()?;
    let file = fields.next()?.parse().ok()?;
    (line != 0 && !fields.any(|field| field == "end_sequence"))
        .then_some((address, line, column, file))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_relative_directories_and_resets_file_indices_per_line_program() {
        let project = tempfile::tempdir().unwrap();
        let build = project.path().join("build");
        let src = project.path().join("src");
        std::fs::create_dir(&build).unwrap();
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("one.cpp"), "").unwrap();
        std::fs::write(src.join("two.cpp"), "").unwrap();
        let report = format!(
            r#"debug_line[0x0]
include_directories[ 0] = "{}"
include_directories[ 1] = "../src"
file_names[ 1]:
           name: "one.cpp"
      dir_index: 1
Address            Line Column File Flags
0x0000000000000000    4      7    1 is_stmt
0x0000000000000010    8      3    1 end_sequence
debug_line[0xa0]
include_directories[ 1] = "../src"
file_names[ 1]:
           name: "two.cpp"
      dir_index: 1
Address            Line Column File Flags
0x0000000000000100   42      0    1 is_stmt
"#,
            build.display(),
        );
        let mut out = String::new();
        render(&mut out, &report, &build.join("example.o"));
        assert!(out.contains("| 0x0 | 4 | 7 | [src\\/one\\.cpp]"));
        assert!(out.contains("/src/one.cpp#L4"));
        assert!(out.contains("| 0x100 | 42 | 0 | [src\\/two\\.cpp]"));
        assert!(out.contains("/src/two.cpp#L42"));
        assert!(!out.contains("#L8"));
    }
}
