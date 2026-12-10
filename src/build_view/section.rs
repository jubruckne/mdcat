mod disassembly;
mod lines;
mod namespaces;
mod relocations;
mod signature;

pub use disassembly::Disassembly;

use std::{
    borrow::Cow,
    collections::{BTreeSet, HashMap},
    fmt::Write,
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write as _},
    path::Path,
    process::{Command, Stdio},
    sync::LazyLock,
};

use anyhow::{bail, Context, Result};
use object::{
    macho,
    read::{
        archive::ArchiveFile,
        macho::{
            FatArch, MachHeader, MachOFatFile32, MachOFatFile64, MachOFile, MachOFile32,
            MachOFile64, MachOSection, Section,
        },
        ReadCache, ReadRef,
    },
    Architecture, FileKind, Object, ObjectKind, ObjectSection, SectionFlags, SectionIndex,
    SectionKind,
};
use regex::Regex;

use super::{
    artifact::{render_symbols, Artifact},
    link, markdown, Page,
};
use crate::grouped_integer;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Container {
    File,
    Slice(usize),
    Member(usize),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum View {
    Contents,
    Relocations,
    Symbols,
}

/// Identifies a Mach-O section and the detail page to open.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SectionPage {
    container: Container,
    index: SectionIndex,
    view: View,
}

impl SectionPage {
    pub(super) fn from_fragment(fragment: &str) -> Option<Self> {
        let (container, rest) = fragment.split_once('-')?;
        let (index, rest) = rest.split_once('-')?;
        let (section, view) = rest.split_once('-')?;
        let index = index.parse().ok()?;
        Some(Self {
            container: match container {
                "file" if index == 0 => Container::File,
                "slice" => Container::Slice(index),
                "member" => Container::Member(index),
                _ => return None,
            },
            index: SectionIndex(section.parse().ok()?),
            view: match view {
                "contents" => View::Contents,
                "relocs" => View::Relocations,
                "symbols" => View::Symbols,
                _ => return None,
            },
        })
    }

    pub(super) fn fragment(self) -> String {
        let (container, index) = match self.container {
            Container::File => ("file", 0),
            Container::Slice(index) => ("slice", index),
            Container::Member(index) => ("member", index),
        };
        let prefix = format!("{container}-{index}-{}", self.index.0);
        match self.view {
            View::Contents => format!("{prefix}-contents"),
            View::Relocations => format!("{prefix}-relocs"),
            View::Symbols => format!("{prefix}-symbols"),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Location<'a> {
    path: &'a Path,
    container: Container,
}

impl<'a> Location<'a> {
    pub(super) fn new(path: &'a Path, container: Container) -> Self {
        Self { path, container }
    }

    pub(super) fn section_link(&self, label: &str, index: SectionIndex, view: View) -> String {
        let page = SectionPage {
            container: self.container,
            index,
            view,
        };
        link(label, self.path, Some(Page::Section(page)))
    }
}

pub(super) fn name<'data>(section: &impl ObjectSection<'data>) -> String {
    let name = section.name().unwrap_or("?");
    match section.segment_name().ok().flatten() {
        Some(segment) if !segment.is_empty() => format!("{segment},{name}"),
        _ => name.to_owned(),
    }
}

#[derive(Clone, Copy)]
pub(super) enum Kind {
    Code,
    CStrings,
    LineTable,
    Other(&'static str),
}

impl Kind {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Code => "Code",
            Self::CStrings => "C strings",
            Self::LineTable => "DWARF line table",
            Self::Other(label) => label,
        }
    }
}

fn flags<'data>(section: &impl ObjectSection<'data>) -> u32 {
    match section.flags() {
        SectionFlags::MachO { flags } => flags,
        _ => 0,
    }
}

pub(super) fn relocation_count<'data, Mach: MachHeader, R: ReadRef<'data>>(
    file: &MachOFile<'data, Mach, R>,
    section: &MachOSection<'data, '_, Mach, R>,
) -> u32 {
    section.macho_section().nreloc(file.endian())
}

pub(super) fn kind<'data>(section: &impl ObjectSection<'data>) -> Kind {
    let flags = flags(section);
    match (section.segment_name().ok().flatten(), section.name().ok()) {
        (Some("__DWARF"), Some("__debug_line")) => return Kind::LineTable,
        (_, Some("__gcc_except_tab")) => return Kind::Other("Exception data"),
        (_, Some("__eh_frame" | "__unwind_info" | "__compact_unwind")) => {
            return Kind::Other("Unwind data");
        }
        _ => {}
    }
    if flags & macho::SECTION_TYPE == macho::S_CSTRING_LITERALS {
        return Kind::CStrings;
    }
    if flags & macho::S_ATTR_DEBUG != 0 {
        return Kind::Other("Debug");
    }
    if flags & (macho::S_ATTR_PURE_INSTRUCTIONS | macho::S_ATTR_SOME_INSTRUCTIONS) != 0 {
        return Kind::Code;
    }
    match section.kind() {
        SectionKind::Text => Kind::Code,
        SectionKind::Debug | SectionKind::DebugString => Kind::Other("Debug"),
        SectionKind::ReadOnlyData | SectionKind::ReadOnlyString => Kind::Other("Read-only data"),
        SectionKind::Data => Kind::Other("Data"),
        SectionKind::UninitializedData | SectionKind::Common => Kind::Other("Zero-fill"),
        SectionKind::Tls | SectionKind::TlsVariables => Kind::Other("Thread-local data"),
        SectionKind::UninitializedTls => Kind::Other("Thread-local zero-fill"),
        SectionKind::Linker => Kind::Other("Linker data"),
        SectionKind::Metadata => Kind::Other("Metadata"),
        _ => Kind::Other("Other"),
    }
}

pub(super) fn render(
    cache: &ReadCache<File>,
    path: &Path,
    filename: &str,
    page: SectionPage,
) -> Result<Artifact> {
    let location = Location::new(path, page.container);
    let (title, offset, size) = match page.container {
        Container::File => return render_macho(cache, location, filename, page, None),
        Container::Member(index) => {
            let member = ArchiveFile::parse(cache)?
                .members()
                .nth(index)
                .context("Archive member missing")??;
            let (offset, size) = member.file_range();
            (
                format!("{} in {filename}", String::from_utf8_lossy(member.name())),
                offset,
                size,
            )
        }
        Container::Slice(index) => {
            let (arch, (offset, size)) = match FileKind::parse(cache)? {
                FileKind::MachOFat32 => slice(MachOFatFile32::parse(cache)?.arches(), index)?,
                FileKind::MachOFat64 => slice(MachOFatFile64::parse(cache)?.arches(), index)?,
                _ => bail!("Expected a universal Mach-O file"),
            };
            (format!("{filename} · {arch}"), offset, size)
        }
    };
    render_macho(
        cache.range(offset, size),
        location,
        &title,
        page,
        Some((offset, size)),
    )
}

fn slice<Fat: FatArch>(arches: &[Fat], index: usize) -> Result<(String, (u64, u64))> {
    let arch = arches.get(index).context("Mach-O slice missing")?;
    Ok((
        super::artifact::architecture(arch.architecture()),
        arch.file_range(),
    ))
}

fn render_macho<'data, R: ReadRef<'data>>(
    data: R,
    location: Location<'_>,
    title: &str,
    page: SectionPage,
    range: Option<(u64, u64)>,
) -> Result<Artifact> {
    match FileKind::parse(data)? {
        FileKind::MachO32 => {
            let file = MachOFile32::<object::Endianness, _>::parse(data)?;
            render_section(&file, location, title, page, range)
        }
        FileKind::MachO64 => {
            let file = MachOFile64::<object::Endianness, _>::parse(data)?;
            render_section(&file, location, title, page, range)
        }
        _ => bail!("Expected a Mach-O object"),
    }
}

fn render_section<'data, Mach: MachHeader, R: ReadRef<'data>>(
    file: &MachOFile<'data, Mach, R>,
    location: Location<'_>,
    title: &str,
    page: SectionPage,
    range: Option<(u64, u64)>,
) -> Result<Artifact> {
    let section = file.section_by_index(page.index)?;
    let section_name = name(&section);
    let kind = kind(&section);
    let address = section.address();
    let mut out = Artifact {
        title: format!(
            "{title} {section_name}{}",
            match page.view {
                View::Contents => "",
                View::Relocations => " relocations",
                View::Symbols => " symbols",
            },
        ),
        summary: String::new(),
        markdown: String::new(),
        disassembly: None,
    };
    let section_link = |label: &str, view| location.section_link(label, page.index, view);
    match page.view {
        View::Contents => {}
        view @ (View::Relocations | View::Symbols) => {
            writeln!(
                out.summary,
                "{}\n",
                section_link("Section details", View::Contents)
            )
            .unwrap();
            if view == View::Relocations {
                relocations::render(&mut out.markdown, file, &section)?;
            } else {
                render_symbols(&mut out.markdown, file, Some(page.index));
            }
            return Ok(out);
        }
    }
    let file_size = |size| {
        format!(
            "{} kB ({} bytes)",
            grouped_integer(super::kilobytes(size)),
            grouped_integer(size),
        )
    };
    let file_offset = section
        .file_range()
        .map_or_else(|| "—".to_owned(), |(offset, _)| format!("{offset:#x}"));
    let file_offset_label = if range.is_some() {
        "File offset (Mach-O image)"
    } else {
        "File offset"
    };
    writeln!(
        out.summary,
        "{}\n\n| Property | Value |\n| --- | --- |\n| File size | {} |\n| Memory size | {} |\n| {file_offset_label} | {file_offset} |\n| Address | {address:#x} |\n| Alignment (bytes) | {} |\n| Mach-O flags | {:#010x} |\n",
        kind.label(),
        section.file_range().map_or_else(|| "—".to_owned(), |(_, size)| file_size(size)),
        file_size(section.size()),
        grouped_integer(section.align()),
        flags(&section),
    ).unwrap();
    let relocs = relocation_count(file, &section);
    let mut actions = Vec::new();
    if relocs != 0 {
        let label = format!("Relocations ({})", grouped_integer(relocs.into()));
        actions.push(section_link(&label, View::Relocations));
    }
    if matches!(kind, Kind::Code) {
        actions.push(section_link("Symbols in this section", View::Symbols));
    }
    if !actions.is_empty() {
        writeln!(out.summary, "{}\n", actions.join(" · ")).unwrap();
    }

    let body = &mut out.markdown;
    match kind {
        Kind::Code => {
            body.push_str("## Disassembly\n\n");
            let fast_operands = matches!(
                file.architecture(),
                Architecture::Aarch64 | Architecture::Aarch64_Ilp32
            );
            let report = (|| {
                if file.kind() == ObjectKind::Relocatable {
                    let option = format!("--section={section_name}");
                    let mut arguments = vec!["--macho", &option, "--no-show-raw-insn", "-g"];
                    // Resolve ARM64 fixups directly to avoid LLVM scanning symbols for each operand.
                    if fast_operands {
                        arguments.push("--no-symbolic-operands");
                    }
                    let report = tool_output(location.path, range, "llvm-objdump", &arguments);
                    if let Some(report) = report
                        .ok()
                        .filter(|report| macho_disassembly(report, &section_name).is_some())
                    {
                        return Ok(report);
                    }
                }
                let option = format!("--section={}", section.name().unwrap_or_default());
                tool_output(
                    location.path,
                    range,
                    "llvm-objdump",
                    &[
                        &option,
                        "--disassemble",
                        "--no-show-raw-insn",
                        "--demangle",
                        "--line-numbers",
                    ],
                )
            })();
            match report {
                Ok(report) => {
                    let native = macho_disassembly(&report, &section_name);
                    let instructions = if let Some(instructions) = native {
                        let annotated = if fast_operands {
                            relocations::annotate_aarch64(instructions, file, &section)
                                .map_or(Cow::Borrowed(instructions), Cow::Owned)
                        } else {
                            Cow::Borrowed(instructions)
                        };
                        Some(demangle_macho(&annotated).unwrap_or_else(|_| annotated.into_owned()))
                    } else {
                        generic_disassembly(&report, &section_name).map(str::to_owned)
                    };
                    out.disassembly = render_disassembly(
                        body,
                        instructions,
                        native.is_some(),
                        file.architecture().address_size(),
                        if file.section_by_name(".debug_info").is_some() {
                            namespaces::Namespaces::read(location.path, range)
                        } else {
                            namespaces::Namespaces::default()
                        },
                    );
                }
                Err(error) => writeln!(body, "{}\n", markdown(&error.to_string())).unwrap(),
            }
        }
        Kind::CStrings => render_strings(body, section.data()?),
        Kind::LineTable => {
            body.push_str("## Source-line mappings\n\n");
            show_report(
                body,
                tool_output(location.path, range, "llvm-dwarfdump", &["--debug-line"]),
                |body, report| lines::render(body, report, location.path),
            );
        }
        Kind::Other(_) => {}
    }
    Ok(out)
}

fn render_strings(out: &mut String, data: &[u8]) {
    out.push_str("## Strings\n\n");
    if data.iter().all(|&byte| byte == 0) {
        out.push_str("No strings recorded.\n\n");
        return;
    }
    out.push_str("| Offset | String |\n| ---: | --- |\n");
    let mut offset = 0;
    for entry in data.split_inclusive(|&byte| byte == 0) {
        let content = entry.strip_suffix(&[0]).unwrap_or(entry);
        if !content.is_empty() {
            let value = format!("{:?}", String::from_utf8_lossy(content));
            writeln!(out, "| {offset:#x} | {} |", markdown(&value)).unwrap();
        }
        offset += entry.len();
    }
    out.push('\n');
}

fn macho_disassembly<'a>(report: &'a str, name: &str) -> Option<&'a str> {
    let (_, body) = report.split_once(&format!("\nContents of ({name}) section\n"))?;
    Some(body.trim_matches('\n'))
}

fn generic_disassembly<'a>(report: &'a str, name: &str) -> Option<&'a str> {
    // When multiple segments share a section name, LLVM emits a block for each.
    report
        .split("\nDisassembly of section ")
        .skip(1)
        .find_map(|block| {
            let (section, body) = block.split_once('\n')?;
            (section.strip_suffix(':')? == name).then(|| body.trim_matches('\n'))
        })
}

fn render_disassembly(
    out: &mut String,
    body: Option<String>,
    native: bool,
    address_size: Option<object::AddressSize>,
    namespaces: namespaces::Namespaces,
) -> Option<Disassembly> {
    let Some(body) = body else {
        out.push_str("LLVM returned no disassembly for this section.\n\n");
        return None;
    };
    if body.is_empty() {
        out.push_str("No instructions decoded.\n\n");
        return None;
    }

    Some(Disassembly::new(body, native, address_size, namespaces))
}

static MACHO_NAMES: LazyLock<Regex> = LazyLock::new(|| {
    // Consume quoted literals before matching Mach-O's external C++ and Rust spellings.
    Regex::new(r#""(?:[^"\\\n]|\\.)*"|(?-u:\b__(?:Z|R)[A-Za-z0-9_.$]+)"#).unwrap()
});

fn demangle_macho(instructions: &str) -> Result<String> {
    let names: BTreeSet<_> = MACHO_NAMES
        .find_iter(instructions)
        .map(|symbol| symbol.as_str())
        .filter(|symbol| symbol.starts_with("__"))
        .collect();
    if names.is_empty() {
        return Ok(instructions.to_owned());
    }

    let mut input = tempfile::tempfile()?;
    for symbol in &names {
        writeln!(input, "{symbol}")?;
    }
    let configure = |command: &mut Command| {
        let mut stdin = input.try_clone()?;
        stdin.rewind()?;
        command.arg("--strip-underscore").stdin(Stdio::from(stdin));
        Ok(())
    };
    let result =
        llvm_output("llvm-cxxfilt", configure).or_else(|_| llvm_output("c++filt", configure))?;
    if result.lines().count() != names.len() {
        bail!("Unexpected symbol demangler output");
    }
    let names = names
        .into_iter()
        .zip(result.lines())
        .collect::<HashMap<_, _>>();
    Ok(MACHO_NAMES
        .replace_all(instructions, |symbol: &regex::Captures<'_>| {
            let token = symbol.get(0).unwrap().as_str();
            names.get(token).copied().unwrap_or(token).to_owned()
        })
        .into_owned())
}

fn show_report(out: &mut String, report: Result<String>, render: impl FnOnce(&mut String, &str)) {
    match report {
        Ok(report) => render(out, &report),
        Err(error) => writeln!(out, "{}\n", markdown(&error.to_string())).unwrap(),
    }
}

fn tool_output(
    path: &Path,
    range: Option<(u64, u64)>,
    tool: &str,
    args: &[&str],
) -> Result<String> {
    let extracted;
    let absolute;
    let input = if let Some((offset, size)) = range {
        let mut file = File::open(path)?;
        file.seek(SeekFrom::Start(offset))?;
        extracted = tempfile::NamedTempFile::new()?;
        let copied = io::copy(&mut file.take(size), &mut extracted.as_file())?;
        if copied != size {
            bail!("Mach-O image ended early");
        }
        extracted.path()
    } else {
        absolute = path.canonicalize()?;
        &absolute
    };
    llvm_output(tool, |command| {
        command.args(args).arg(input);
        Ok(())
    })
}

fn llvm_output(tool: &str, configure: impl Fn(&mut Command) -> io::Result<()>) -> Result<String> {
    let output = |mut command: Command| {
        configure(&mut command)?;
        command.output()
    };
    let result = output(Command::new(tool));
    let output = match result {
        Err(err) if err.kind() == io::ErrorKind::NotFound && cfg!(target_os = "macos") => {
            let mut command = Command::new("xcrun");
            command.arg(tool);
            output(command)
        }
        output => output,
    }
    .with_context(|| format!("Could not run {tool}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        match stderr.lines().find(|line| !line.trim().is_empty()) {
            Some(line) => bail!("{tool} failed ({})", line.trim()),
            None => bail!("{tool} exited with {}", output.status),
        }
    }
    Ok(String::from_utf8(output.stdout)
        .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn section_links_keep_the_container_index_and_view() {
        for container in [Container::File, Container::Slice(1), Container::Member(7)] {
            for view in [View::Contents, View::Relocations, View::Symbols] {
                let section = SectionPage {
                    container,
                    index: SectionIndex(13),
                    view,
                };
                let fragment = Page::Section(section).fragment();
                let Some(Page::Section(parsed)) = Page::from_fragment(&fragment) else {
                    panic!("section link did not parse");
                };
                assert_eq!(parsed, section);
            }
        }
    }
}
