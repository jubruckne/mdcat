//! Read-only summaries of Meson/Ninja builds and their binary artifacts.

mod artifact;
mod ninja;
mod section;
mod timing;

pub use section::{Disassembly, SectionPage};

use std::{
    collections::HashMap,
    fmt::Write,
    fs::{self, File},
    io::{BufRead, BufReader},
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result};
use serde::Deserialize;
use url::Url;

use crate::grouped_integer;

/// Alternate pages opened from a build summary or artifact.
#[derive(Clone, Copy)]
pub enum Page {
    /// The ordinary directory browser.
    Files,
    /// A binary's symbol table.
    Symbols,
    /// Recorded command duration and compiler timings.
    Timing,
    /// Compiler-discovered inputs for an object file.
    Inputs,
    /// Details for one archive member.
    Member(usize),
    /// The symbol table for one archive member.
    MemberSymbols(usize),
    /// Details, relocations, or symbols for one Mach-O section.
    Section(SectionPage),
}

impl Page {
    /// Recognize the fragments used by the build viewer's local links.
    pub fn from_fragment(fragment: &str) -> Option<Self> {
        match fragment.strip_prefix("mdcat-build-")? {
            "files" => Some(Self::Files),
            "symbols" => Some(Self::Symbols),
            "timing" => Some(Self::Timing),
            "inputs" => Some(Self::Inputs),
            section if section.starts_with("section-") => {
                SectionPage::from_fragment(section.strip_prefix("section-")?).map(Self::Section)
            }
            member => {
                let index = member.strip_prefix("member-")?;
                if let Some(index) = index.strip_suffix("-symbols") {
                    Some(Self::MemberSymbols(index.parse().ok()?))
                } else {
                    Some(Self::Member(index.parse().ok()?))
                }
            }
        }
    }

    fn fragment(self) -> String {
        match self {
            Self::Files => "mdcat-build-files".into(),
            Self::Symbols => "mdcat-build-symbols".into(),
            Self::Timing => "mdcat-build-timing".into(),
            Self::Inputs => "mdcat-build-inputs".into(),
            Self::Member(index) => format!("mdcat-build-member-{index}"),
            Self::MemberSymbols(index) => format!("mdcat-build-member-{index}-symbols"),
            Self::Section(section) => format!("mdcat-build-section-{}", section.fragment()),
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct MesonInfo {
    meson_version: MesonVersion,
    directories: MesonDirectories,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct MesonVersion {
    full: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct MesonDirectories {
    build: PathBuf,
    source: PathBuf,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ProjectInfo {
    descriptive_name: String,
    version: String,
}

#[derive(Deserialize)]
struct BuildOption {
    name: String,
    value: serde_json::Value,
}

#[derive(Deserialize)]
struct Target {
    name: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    filename: Vec<PathBuf>,
    defined_in: Option<PathBuf>,
    #[serde(default)]
    target_sources: Vec<TargetSources>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct TargetSources {
    sources: Vec<PathBuf>,
    generated_sources: Vec<PathBuf>,
    unity_sources: Vec<PathBuf>,
    linker: Vec<String>,
    parameters: Vec<String>,
}

#[derive(Deserialize)]
struct CompileCommand {
    directory: PathBuf,
    file: PathBuf,
    output: Option<PathBuf>,
    command: Option<String>,
    arguments: Option<Vec<String>>,
}

struct Compilation {
    source: PathBuf,
    output: Option<PathBuf>,
    directory: PathBuf,
    command: String,
    flags: Vec<String>,
    timing_reports: Vec<PathBuf>,
}

#[derive(Deserialize)]
struct TestResult {
    name: String,
    result: String,
    duration: Option<f64>,
}

struct BuildDirectory {
    root: PathBuf,
    info: MesonInfo,
    targets: Vec<Target>,
    compilations: Vec<Compilation>,
    timings: HashMap<PathBuf, u64>,
    dependencies: ninja::Dependencies,
}

fn read_json<T: serde::de::DeserializeOwned>(root: &Path, file: &str) -> Option<T> {
    serde_json::from_slice(&fs::read(root.join(file)).ok()?).ok()
}

fn is_build_directory(path: &Path) -> bool {
    path.join("meson-info/meson-info.json").is_file() && path.join("build.ninja").is_file()
}

fn absolute(root: &Path, path: &Path) -> PathBuf {
    let path = root.join(path);
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                result.pop();
            }
            Component::CurDir => {}
            _ => result.push(component),
        }
    }
    result
}

fn markdown(value: &str) -> String {
    let mut escaped = String::new();
    for ch in value.chars() {
        if ch.is_ascii_punctuation() {
            escaped.push('\\');
        }
        escaped.push(if ch.is_control() { ' ' } else { ch });
    }
    escaped
}

fn link(label: &str, path: &Path, page: Option<Page>) -> String {
    let url = if path.is_dir() {
        Url::from_directory_path(path)
    } else {
        Url::from_file_path(path)
    };
    let label = markdown(label);
    url.map_or_else(
        |()| label.clone(),
        |mut url| {
            url.set_fragment(page.map(Page::fragment).as_deref());
            format!("[{label}](<{url}>)")
        },
    )
}

fn file_link(label: &str, path: &Path) -> String {
    if path.is_file() {
        link(label, path, None)
    } else {
        markdown(label)
    }
}

fn display_path<'a>(root: &Path, path: &'a Path) -> std::path::Display<'a> {
    path.strip_prefix(root).unwrap_or(path).display()
}

fn optional_number(value: Option<u64>) -> String {
    value.map_or_else(|| "—".into(), grouped_integer)
}

fn kilobytes(bytes: u64) -> u64 {
    bytes / 1_000 + u64::from(bytes % 1_000 >= 500)
}

fn file_size(path: &Path) -> Option<u64> {
    let metadata = fs::metadata(path).ok()?;
    metadata.is_file().then_some(metadata.len())
}

fn code_block(output: &mut String, contents: &str, language: &str) {
    let longest_backticks = contents
        .split(|ch| ch != '`')
        .map(str::len)
        .max()
        .unwrap_or(0);
    let fence = "`".repeat((longest_backticks + 1).max(3));
    writeln!(output, "{fence}{language}").unwrap();
    for line in contents.lines() {
        writeln!(output, "{}", line.replace(char::is_control, " ")).unwrap();
    }
    writeln!(output, "{fence}\n").unwrap();
}

impl BuildDirectory {
    fn load(root: PathBuf) -> Self {
        let info: MesonInfo = read_json(&root, "meson-info/meson-info.json").unwrap_or_default();
        let rebase = |base: &Path, path: &Path| {
            let path = absolute(base, path);
            if info.directories.build.is_absolute() {
                if let Ok(relative) = path.strip_prefix(&info.directories.build) {
                    return root.join(relative);
                }
            }
            path
        };
        let mut targets: Vec<Target> =
            read_json(&root, "meson-info/intro-targets.json").unwrap_or_default();
        for target in &mut targets {
            for path in &mut target.filename {
                *path = rebase(&root, path);
            }
        }
        let compilations = read_json::<Vec<CompileCommand>>(&root, "compile_commands.json")
            .unwrap_or_default()
            .into_iter()
            .map(|entry| {
                let args = entry.arguments.unwrap_or_else(|| {
                    entry
                        .command
                        .as_deref()
                        .and_then(|command| shell_words::split(command).ok())
                        .unwrap_or_default()
                });
                let output = entry.output.or_else(|| {
                    args.windows(2)
                        .find(|pair| pair[0] == "-o")
                        .map(|pair| PathBuf::from(&pair[1]))
                });
                // Resolve relative sources before rebasing an output from a moved build tree.
                let directory = absolute(&root, &entry.directory);
                let timing_reports = output.as_deref().map_or_else(Vec::new, |path| {
                    timing::compiler_reports(path, &entry.file, &args)
                        .iter()
                        .map(|report| rebase(&directory, report))
                        .collect()
                });
                Compilation {
                    source: rebase(&directory, &entry.file),
                    output: output.as_deref().map(|path| rebase(&directory, path)),
                    directory: rebase(&root, &directory),
                    command: entry.command.unwrap_or_else(|| shell_words::join(&args)),
                    flags: args
                        .into_iter()
                        .filter(|flag| flag.starts_with("-O") || flag.starts_with("-g"))
                        .collect(),
                    timing_reports,
                }
            })
            .collect();
        let timings = ninja::timings(&root);
        let dependencies = ninja::dependencies(&root).unwrap_or_default();
        Self {
            root,
            info,
            targets,
            compilations,
            timings,
            dependencies,
        }
    }

    fn render(&self, path: &Path, include_heading: bool) -> String {
        let project: ProjectInfo =
            read_json(&self.root, "meson-info/intro-projectinfo.json").unwrap_or_default();
        let mut out = String::new();
        if include_heading {
            let project_name = if project.descriptive_name.is_empty() {
                "Meson"
            } else {
                &project.descriptive_name
            };
            writeln!(out, "# {} build\n", markdown(project_name)).unwrap();
        }
        let buildtype =
            read_json::<Vec<BuildOption>>(&self.root, "meson-info/intro-buildoptions.json")
                .and_then(|options| {
                    options
                        .into_iter()
                        .find(|option| option.name == "buildtype")
                })
                .and_then(|option| option.value.as_str().map(str::to_owned));
        let configuration = [
            (!project.version.is_empty())
                .then(|| format!("Project {}", markdown(&project.version))),
            (!self.info.meson_version.full.is_empty())
                .then(|| format!("Meson {}", markdown(&self.info.meson_version.full))),
            buildtype.as_deref().map(markdown),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
        if !configuration.is_empty() {
            writeln!(out, "{configuration}\n").unwrap();
        }
        let mut links = vec![link("Files", path, Some(Page::Files))];
        for (label, file) in [
            ("Ninja manifest", "build.ninja"),
            ("Compile commands", "compile_commands.json"),
            ("Meson configuration", "meson-info/intro-buildoptions.json"),
        ] {
            let file = self.root.join(file);
            if file.is_file() {
                links.push(file_link(label, &file));
            }
        }
        writeln!(out, "{}\n", links.join(" · ")).unwrap();
        if !self.targets.is_empty() {
            out.push_str("## Targets\n\n| Artifact | Type | Size (kB) | Build ms |\n| --- | --- | ---: | ---: |\n");
            for target in &self.targets {
                if target.filename.is_empty() {
                    writeln!(
                        out,
                        "| {} | {} | — | — |",
                        markdown(&target.name),
                        markdown(&target.kind)
                    )
                    .unwrap();
                }
                for file in &target.filename {
                    writeln!(
                        out,
                        "| {} | {} | {} | {} |",
                        file_link(&display_path(&self.root, file).to_string(), file),
                        markdown(&target.kind),
                        optional_number(file_size(file).map(kilobytes)),
                        self.timing_link(file, std::iter::empty(), ""),
                    )
                    .unwrap();
                }
            }
            out.push('\n');
        }
        self.render_compilations(&mut out, self.compilations.iter());
        let test_log = self.root.join("meson-logs/testlog.json");
        if let Ok(file) = File::open(&test_log) {
            let text_log = self.root.join("meson-logs/testlog.txt");
            let log = if text_log.is_file() {
                &text_log
            } else {
                &test_log
            };
            let results = BufReader::new(file)
                .lines()
                .map_while(Result::ok)
                .filter_map(|line| serde_json::from_str::<TestResult>(&line).ok());
            writeln!(out, "## Last test run\n\n{}\n", file_link("Test log", log)).unwrap();
            out.push_str("| Test | Result | Seconds |\n| --- | --- | ---: |\n");
            for result in results {
                let duration = result
                    .duration
                    .map_or_else(|| "—".into(), |value| format!("{value:.3}"));
                writeln!(
                    out,
                    "| {} | {} | {duration} |",
                    markdown(&result.name),
                    markdown(&result.result)
                )
                .unwrap();
            }
        }
        out
    }

    fn render_compilations<'a>(
        &self,
        out: &mut String,
        compilations: impl Iterator<Item = &'a Compilation>,
    ) {
        let mut compilations = compilations.peekable();
        if compilations.peek().is_none() {
            return;
        }
        out.push_str("## Compiled sources\n\n| Source | Object | Object (kB) | Code (kB) | Debug (kB) | Inputs | Build ms | Opt/debug |\n| --- | --- | ---: | ---: | ---: | ---: | ---: | --- |\n");
        for compilation in compilations {
            let source = &compilation.source;
            let source = file_link(
                &display_path(&self.info.directories.source, source).to_string(),
                source,
            );
            let flags = markdown(&compilation.flags.join(" "));
            let Some(path) = compilation.output.as_deref() else {
                writeln!(out, "| {source} | — | — | — | — | — | — | {flags} |").unwrap();
                continue;
            };
            let label = path.file_name().unwrap_or_default().to_string_lossy();
            let object = file_link(&label, path);
            let bytes = file_size(path);
            let sections = bytes.and_then(|_| artifact::section_sizes(path));
            let code = sections.as_ref().map(|sizes| kilobytes(sizes.code));
            let debug = sections.as_ref().map(|sizes| kilobytes(sizes.debug));
            let inputs = self.dependencies.get(path).map_or_else(
                || "—".into(),
                |inputs| {
                    link(
                        &grouped_integer(inputs.len() as u64),
                        path,
                        Some(Page::Inputs),
                    )
                },
            );
            let time = self.timing_link(
                path,
                compilation.timing_reports.iter().map(PathBuf::as_path),
                "",
            );
            writeln!(
                out,
                "| {source} | {object} | {} | {} | {} | {inputs} | {time} | {flags} |",
                optional_number(bytes.map(kilobytes)),
                optional_number(code),
                optional_number(debug)
            )
            .unwrap();
        }
        out.push('\n');
    }

    fn timing_link<'a>(
        &self,
        path: &Path,
        mut reports: impl Iterator<Item = &'a Path>,
        suffix: &str,
    ) -> String {
        if let Some(duration) = self.timings.get(path) {
            let label = format!("{}{suffix}", grouped_integer(*duration));
            link(&label, path, Some(Page::Timing))
        } else if timing::sidecar(path).is_file() || reports.any(Path::is_file) {
            link("Report", path, Some(Page::Timing))
        } else {
            "—".into()
        }
    }

    fn reports_for<'a>(&'a self, path: &'a Path) -> impl Iterator<Item = &'a Path> {
        self.compilations
            .iter()
            .filter(move |compilation| compilation.output.as_deref() == Some(path))
            .flat_map(|compilation| compilation.timing_reports.iter().map(PathBuf::as_path))
    }

    fn render_timing(&self, out: &mut String, path: &Path) {
        if let Some(duration) = self.timings.get(path) {
            writeln!(
                out,
                "Ninja command wall time: {} ms\n",
                grouped_integer(*duration)
            )
            .unwrap();
        }
        let sidecar = timing::sidecar(path);
        let reports = std::iter::once(sidecar.as_path()).chain(self.reports_for(path));
        if !timing::render(out, reports) {
            out.push_str("No saved GCC compiler timing report available.\n\n");
        }
    }

    fn render_context(&self, out: &mut String, path: &Path) {
        writeln!(out, "{}\n", link("Build overview", &self.root, None)).unwrap();
        let time = self.timing_link(path, self.reports_for(path), " ms");
        if time != "—" {
            let label = if self.timings.contains_key(path) {
                "Recorded build time"
            } else {
                "Compiler timing"
            };
            writeln!(out, "{label}: {time}\n").unwrap();
        }
        let mut compilations = self
            .compilations
            .iter()
            .filter(|compilation| compilation.output.as_deref() == Some(path))
            .peekable();
        if compilations.peek().is_some() {
            out.push_str("## Compilation\n\n");
            for compilation in compilations {
                let source = &compilation.source;
                writeln!(
                    out,
                    "Source: {}  \nDirectory: {}\n",
                    file_link(&source.display().to_string(), source),
                    link(
                        &compilation.directory.display().to_string(),
                        &compilation.directory,
                        None
                    ),
                )
                .unwrap();
                code_block(out, &compilation.command, "mdcat-wrap");
            }
        }
        if let Some(target) = self
            .targets
            .iter()
            .find(|target| target.filename.iter().any(|file| file == path))
        {
            writeln!(
                out,
                "## Meson target\n\n{} · {}\n",
                markdown(&target.name),
                markdown(&target.kind)
            )
            .unwrap();
            if let Some(definition) = &target.defined_in {
                let definition = self.root.join(definition);
                writeln!(
                    out,
                    "Defined in {}\n",
                    file_link(&definition.display().to_string(), &definition)
                )
                .unwrap();
            }
            for group in &target.target_sources {
                if !group.linker.is_empty() {
                    out.push_str("Linker and flags\n\n");
                    code_block(
                        out,
                        &shell_words::join(group.linker.iter().chain(&group.parameters)),
                        "mdcat-wrap",
                    );
                    for parameter in &group.parameters {
                        if !parameter.starts_with('-') {
                            let input = self.root.join(parameter);
                            if input.is_file() {
                                writeln!(out, "- {}", file_link(parameter, &input)).unwrap();
                            }
                        }
                    }
                    out.push('\n');
                }
            }
            let mut object_dir = path.as_os_str().to_os_string();
            object_dir.push(".p");
            let object_dir = PathBuf::from(object_dir);
            let objects = self
                .compilations
                .iter()
                .filter(|compilation| {
                    compilation
                        .output
                        .as_ref()
                        .is_some_and(|output| output.starts_with(&object_dir))
                })
                .collect::<Vec<_>>();
            if objects.is_empty() {
                self.render_compilations(
                    out,
                    self.compilations.iter().filter(|compilation| {
                        target.target_sources.iter().any(|group| {
                            group
                                .sources
                                .iter()
                                .chain(&group.generated_sources)
                                .chain(&group.unity_sources)
                                .any(|source| self.root.join(source) == compilation.source)
                        })
                    }),
                );
            } else {
                self.render_compilations(out, objects.into_iter());
            }
        }
    }

    fn render_dependencies(&self, out: &mut String, path: &Path) {
        if let Some(dependencies) = self.dependencies.get(path) {
            writeln!(
                out,
                "## Recorded dependencies ({})\n",
                grouped_integer(dependencies.len() as u64)
            )
            .unwrap();
            for input in dependencies {
                writeln!(
                    out,
                    "- {}",
                    file_link(
                        &display_path(&self.info.directories.source, input).to_string(),
                        input
                    )
                )
                .unwrap();
            }
        }
    }
}

/// Render a configured Meson/Ninja directory, optionally with a document heading.
pub fn render_overview(path: &Path, include_heading: bool) -> Option<String> {
    if !is_build_directory(path) {
        return None;
    }
    let root = path.canonicalize().ok()?;
    Some(BuildDirectory::load(root).render(path, include_heading))
}

/// A rendered page for a binary build artifact.
pub struct ArtifactPage {
    /// The page heading as plain text.
    pub title: String,
    /// The page body.
    pub markdown: String,
    /// Fold state and instructions when the page contains disassembly.
    pub disassembly: Option<Disassembly>,
}

impl ArtifactPage {
    /// Include the heading when printing the page as a standalone document.
    pub fn into_document(self) -> String {
        format!("# {}\n\n{}", markdown(&self.title), self.markdown)
    }
}

fn build_for_output(path: &Path) -> Result<Option<(BuildDirectory, PathBuf)>> {
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_owned());
    let Some(root) = path
        .ancestors()
        .skip(1)
        .chain(canonical.ancestors().skip(1))
        .find(|parent| is_build_directory(parent))
    else {
        return Ok(None);
    };
    let root = root
        .canonicalize()
        .with_context(|| format!("Could not resolve {}", root.display()))?;
    Ok(Some((BuildDirectory::load(root), canonical)))
}

/// Render a Mach-O executable, object, dylib, or Unix archive by file signature.
pub fn render_artifact(path: &Path, page: Option<Page>) -> Result<Option<ArtifactPage>> {
    if let Some(page @ (Page::Timing | Page::Inputs)) = page {
        let Some((build, output)) = build_for_output(path)? else {
            return Ok(None);
        };
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let title = match page {
            Page::Timing => format!("{name} timing"),
            _ => format!("{name} inputs"),
        };
        let mut out = format!("{}\n\n", link("Build overview", &build.root, None));
        if matches!(page, Page::Timing) {
            build.render_timing(&mut out, &output);
        } else if build.dependencies.get(&output).is_some() {
            build.render_dependencies(&mut out, &output);
        } else {
            out.push_str("No recorded inputs available.\n\n");
        }
        return Ok(Some(ArtifactPage {
            title,
            markdown: out,
            disassembly: None,
        }));
    }
    let Some(artifact) = artifact::render(path, page)? else {
        return Ok(None);
    };
    let mut out = artifact.summary;
    let build = if page.is_none() {
        build_for_output(path)?
    } else {
        None
    };
    if let Some((build, output)) = &build {
        build.render_context(&mut out, output);
    }
    out.push_str(&artifact.markdown);
    if let Some((build, output)) = &build {
        build.render_dependencies(&mut out, output);
    }
    let mut disassembly = artifact.disassembly;
    if let Some(view) = &mut disassembly {
        view.append_to(&mut out);
    }
    Ok(Some(ArtifactPage {
        title: artifact.title,
        markdown: out,
        disassembly,
    }))
}
