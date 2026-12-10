use std::{fmt::Write, fs::File, path::Path};

use anyhow::{bail, Context, Result};
use object::{
    macho,
    read::{
        archive::ArchiveFile,
        macho::{
            FatArch, MachHeader, MachOFatFile32, MachOFatFile64, MachOFile, MachOFile32,
            MachOFile64,
        },
        ReadCache, ReadRef,
    },
    Architecture, FileKind, Object, ObjectKind, ObjectSection, ObjectSymbol, SectionFlags,
    SectionIndex, SectionKind,
};

use super::{
    kilobytes, link, markdown, optional_number,
    section::{self, Container, Location, View},
    Page,
};
use crate::grouped_integer;

pub(super) struct Artifact {
    pub title: String,
    pub summary: String,
    pub markdown: String,
    pub disassembly: Option<super::Disassembly>,
}

#[derive(Default)]
pub(super) struct SectionSizes {
    pub code: u64,
    pub debug: u64,
}

pub(super) fn section_sizes(path: &Path) -> Option<SectionSizes> {
    let data = ReadCache::new(File::open(path).ok()?);
    match FileKind::parse(&data).ok()? {
        FileKind::MachOFat32 => slice_sizes(&data, MachOFatFile32::parse(&data).ok()?.arches()),
        FileKind::MachOFat64 => slice_sizes(&data, MachOFatFile64::parse(&data).ok()?.arches()),
        _ => measure_sections(&data),
    }
}

fn slice_sizes<Fat: FatArch>(data: &ReadCache<File>, arches: &[Fat]) -> Option<SectionSizes> {
    let mut total = SectionSizes::default();
    for arch in arches {
        let (offset, size) = arch.file_range();
        let sizes = measure_sections(data.range(offset, size))?;
        total.code = total.code.checked_add(sizes.code)?;
        total.debug = total.debug.checked_add(sizes.debug)?;
    }
    Some(total)
}

fn measure_sections<'data>(data: impl ReadRef<'data>) -> Option<SectionSizes> {
    let file = object::File::parse(data).ok()?;
    let mut sizes = SectionSizes::default();
    for section in file.sections() {
        let size = section.file_range().map_or(0, |(_, size)| size);
        let flags = match section.flags() {
            SectionFlags::MachO { flags } => flags,
            _ => 0,
        };
        if section.kind() == SectionKind::Debug || flags & macho::S_ATTR_DEBUG != 0 {
            sizes.debug = sizes.debug.checked_add(size)?;
        } else if section.kind() == SectionKind::Text
            || flags & (macho::S_ATTR_PURE_INSTRUCTIONS | macho::S_ATTR_SOME_INSTRUCTIONS) != 0
        {
            sizes.code = sizes.code.checked_add(size)?;
        }
    }
    Some(sizes)
}

pub(super) fn render(path: &Path, page: Option<Page>) -> Result<Option<Artifact>> {
    let file = File::open(path)?;
    let len = file.metadata()?.len();
    let cache = ReadCache::new(file);
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    if let Some(Page::Section(section)) = page {
        return section::render(&cache, path, &name, section).map(Some);
    }
    if matches!(
        (&cache).read_bytes_at(0, 8),
        Ok(b"!<arch>\n" | b"!<thin>\n")
    ) {
        return Ok(Some(render_archive(&cache, path, &name, len, page)?));
    }
    let kind = match FileKind::parse(&cache) {
        Ok(
            kind @ (FileKind::MachO32
            | FileKind::MachO64
            | FileKind::MachOFat32
            | FileKind::MachOFat64),
        ) => kind,
        _ => return Ok(None),
    };
    let symbols = matches!(page, Some(Page::Symbols));
    let mut out = Artifact {
        title: if symbols {
            format!("{name} symbols")
        } else {
            name.into_owned()
        },
        summary: String::new(),
        markdown: String::new(),
        disassembly: None,
    };
    match kind {
        FileKind::MachOFat32 => {
            out.summary = format!(
                "Universal Mach-O · {} kB\n\n",
                grouped_integer(kilobytes(len))
            );
            render_slices(
                &mut out.markdown,
                &cache,
                path,
                MachOFatFile32::parse(&cache)?.arches(),
                symbols,
            )?;
        }
        FileKind::MachOFat64 => {
            out.summary = format!(
                "Universal Mach-O · {} kB\n\n",
                grouped_integer(kilobytes(len))
            );
            render_slices(
                &mut out.markdown,
                &cache,
                path,
                MachOFatFile64::parse(&cache)?.arches(),
                symbols,
            )?;
        }
        _ => {
            render_macho(
                &mut out.summary,
                &mut out.markdown,
                &cache,
                kind,
                len,
                symbols,
                Location::new(path, Container::File),
            )?;
        }
    }
    if !symbols {
        writeln!(
            out.summary,
            "{}\n",
            link("Symbols", path, Some(Page::Symbols))
        )
        .unwrap();
    }
    Ok(Some(out))
}

fn render_slices<Fat: FatArch>(
    out: &mut String,
    cache: &ReadCache<File>,
    path: &Path,
    arches: &[Fat],
    symbols: bool,
) -> Result<()> {
    for (index, arch) in arches.iter().enumerate() {
        let (offset, size) = arch.file_range();
        let data = cache.range(offset, size);
        writeln!(out, "## {}\n", architecture(arch.architecture())).unwrap();
        let mut summary = String::new();
        let mut details = String::new();
        render_macho(
            &mut summary,
            &mut details,
            data,
            FileKind::parse(data)?,
            size,
            symbols,
            Location::new(path, Container::Slice(index)),
        )?;
        out.push_str(&summary);
        out.push_str(&details);
    }
    Ok(())
}

fn render_archive(
    cache: &ReadCache<File>,
    path: &Path,
    name: &str,
    len: u64,
    page: Option<Page>,
) -> Result<Artifact> {
    let archive = ArchiveFile::parse(cache)?;
    if let Some(Page::Member(index) | Page::MemberSymbols(index)) = page {
        let member = archive
            .members()
            .nth(index)
            .context("Archive member missing")??;
        let member_name = String::from_utf8_lossy(member.name());
        let symbols = matches!(page, Some(Page::MemberSymbols(_)));
        let mut out = Artifact {
            title: format!(
                "{member_name} in {name}{}",
                if symbols { " · symbols" } else { "" }
            ),
            summary: String::new(),
            markdown: String::new(),
            disassembly: None,
        };
        let (offset, size) = member.file_range();
        let data = cache.range(offset, size);
        if let Ok(kind @ (FileKind::MachO32 | FileKind::MachO64)) = FileKind::parse(data) {
            render_macho(
                &mut out.summary,
                &mut out.markdown,
                data,
                kind,
                size,
                symbols,
                Location::new(path, Container::Member(index)),
            )?;
            if !symbols {
                writeln!(
                    out.summary,
                    "{}\n",
                    link("Symbols", path, Some(Page::MemberSymbols(index)))
                )
                .unwrap();
            }
        } else {
            writeln!(
                out.summary,
                "Archive member · {} kB\n",
                grouped_integer(kilobytes(member.size()))
            )
            .unwrap();
        }
        return Ok(out);
    }
    let mut out = Artifact {
        title: name.into(),
        summary: format!(
            "{} · {} kB\n\n",
            if archive.is_thin() {
                "Thin archive"
            } else {
                "Static archive"
            },
            grouped_integer(kilobytes(len))
        ),
        markdown: "## Members\n\n| Member | Size (kB) |\n| --- | ---: |\n".into(),
        disassembly: None,
    };
    for (index, member) in archive.members().enumerate() {
        let member = member?;
        let name = String::from_utf8_lossy(member.name());
        let label = if member.is_thin() {
            let member_path = path.with_file_name(Path::new(&*name));
            super::file_link(&name, &member_path)
        } else {
            link(&name, path, Some(Page::Member(index)))
        };
        writeln!(
            out.markdown,
            "| {label} | {} |",
            grouped_integer(kilobytes(member.size()))
        )
        .unwrap();
    }
    out.markdown.push('\n');
    Ok(out)
}

fn render_macho<'data, R: ReadRef<'data>>(
    summary: &mut String,
    out: &mut String,
    data: R,
    kind: FileKind,
    size: u64,
    symbols: bool,
    location: Location<'_>,
) -> Result<()> {
    match kind {
        FileKind::MachO32 => {
            let file = MachOFile32::<object::Endianness, _>::parse(data)?;
            render_macho_file(summary, out, file, size, symbols, location)
        }
        FileKind::MachO64 => {
            let file = MachOFile64::<object::Endianness, _>::parse(data)?;
            render_macho_file(summary, out, file, size, symbols, location)
        }
        _ => bail!("Unsupported Mach-O slice"),
    }
}

pub(super) fn architecture(arch: Architecture) -> String {
    match arch {
        Architecture::Aarch64 => "ARM64".into(),
        Architecture::X86_64 => "x86-64".into(),
        arch => format!("{arch:?}"),
    }
}

fn version(version: u32) -> String {
    format!(
        "{}.{}.{}",
        version >> 16,
        (version >> 8) & 255,
        version & 255
    )
}

fn render_macho_file<'data, Mach: MachHeader, R: ReadRef<'data>>(
    summary: &mut String,
    out: &mut String,
    file: MachOFile<'data, Mach, R>,
    size: u64,
    symbols: bool,
    location: Location<'_>,
) -> Result<()> {
    let kind = match file.kind() {
        ObjectKind::Executable => "executable",
        ObjectKind::Dynamic => "dylib",
        ObjectKind::Relocatable => "object",
        ObjectKind::Core => "core file",
        _ => "binary",
    };
    writeln!(
        summary,
        "Mach-O {kind} · {} · {} kB\n",
        architecture(file.architecture()),
        grouped_integer(kilobytes(size))
    )
    .unwrap();
    if symbols {
        render_symbols(out, &file, None);
        return Ok(());
    }

    let endian = file.endian();
    if let Some(build) = file.build_version()? {
        let minimum = build.minos.get(endian);
        let sdk = build.sdk.get(endian);
        match (minimum, sdk) {
            (0, 0) => (),
            (0, sdk) => writeln!(summary, "SDK {}\n", version(sdk)).unwrap(),
            (minimum, 0) => writeln!(summary, "Minimum OS {}\n", version(minimum)).unwrap(),
            (minimum, sdk) => {
                writeln!(
                    summary,
                    "Minimum OS {} · SDK {}\n",
                    version(minimum),
                    version(sdk)
                )
                .unwrap();
            }
        }
    }

    let mut libraries = Vec::new();
    let mut rpaths = Vec::new();
    for command in file.macho_load_commands()? {
        let command = command?;
        if let Some(dylib) = command.dylib()? {
            let name = command.string(endian, dylib.dylib.name)?;
            libraries.push(markdown(&String::from_utf8_lossy(name)));
        }
        if command.cmd() == macho::LC_RPATH {
            let rpath: &macho::RpathCommand<_> = command.data()?;
            rpaths.push(markdown(&String::from_utf8_lossy(
                command.string(endian, rpath.path)?,
            )));
        }
    }
    for (heading, values) in [
        ("Linked libraries", libraries),
        ("Runtime search paths", rpaths),
    ] {
        if !values.is_empty() {
            writeln!(out, "## {heading}\n").unwrap();
            for value in values {
                writeln!(out, "- {value}").unwrap();
            }
            out.push('\n');
        }
    }

    if file.sections().next().is_some() {
        out.push_str(
            "## Sections\n\n| Section | Kind | File (kB) | Memory (kB) | Alignment | Relocs |\n| --- | --- | ---: | ---: | ---: | ---: |\n",
        );
        for section in file.sections() {
            let index = section.index();
            let name = location.section_link(&section::name(&section), index, View::Contents);
            let relocation_count = match section::relocation_count(&file, &section) {
                0 => "0".into(),
                count => {
                    location.section_link(&grouped_integer(count.into()), index, View::Relocations)
                }
            };
            writeln!(
                out,
                "| {name} | {} | {} | {} | {} | {relocation_count} |",
                section::kind(&section).label(),
                optional_number(section.file_range().map(|(_, size)| kilobytes(size))),
                grouped_integer(kilobytes(section.size())),
                grouped_integer(section.align()),
            )
            .unwrap();
        }
        out.push('\n');
    }
    Ok(())
}

pub(super) fn render_symbols<'data>(
    out: &mut String,
    file: &impl Object<'data>,
    section: Option<SectionIndex>,
) {
    out.push_str("## Symbol table\n\n");
    let mut symbols = file
        .symbols()
        .filter(|symbol| section.is_none_or(|index| symbol.section_index() == Some(index)))
        .filter_map(|symbol| Some((symbol.name().ok()?, symbol)))
        .peekable();
    if symbols.peek().is_none() {
        out.push_str("No symbols recorded.\n\n");
        return;
    }
    out.push_str("| Address | Symbol |\n| ---: | --- |\n");
    for (name, symbol) in symbols {
        let address = if symbol.is_undefined() {
            "undefined".into()
        } else {
            format!("{:#x}", symbol.address())
        };
        writeln!(out, "| {address} | {} |", markdown(name)).unwrap();
    }
    out.push('\n');
}
