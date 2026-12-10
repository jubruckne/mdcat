use std::{collections::HashMap, fmt::Write};

use anyhow::Result;
use object::{
    macho,
    read::{
        macho::{MachHeader, MachOFile, MachOSection},
        ReadRef,
    },
    Object, ObjectSection, ObjectSymbol, SectionIndex, SymbolIndex,
};

use super::{markdown, name};

pub(super) fn render<'data, Mach: MachHeader, R: ReadRef<'data>>(
    out: &mut String,
    file: &MachOFile<'data, Mach, R>,
    section: &MachOSection<'data, '_, Mach, R>,
) -> Result<()> {
    out.push_str("## Relocations\n\n");
    let records = section.macho_relocations()?;
    if records.is_empty() {
        out.push_str("No relocations recorded.\n\n");
        return Ok(());
    }

    let endian = file.endian();
    let cpu = file.macho_header().cputype(endian);
    out.push_str("| Offset | Type | Bits | PC-relative | Target / addend |\n| ---: | --- | ---: | --- | --- |\n");
    for record in records {
        let (offset, kind, length, relative, target) = if record.r_scattered(endian, cpu) {
            let reloc = record.scattered_info(endian);
            (
                reloc.r_address,
                reloc.r_type,
                reloc.r_length,
                reloc.r_pcrel,
                format!("{:#x}", reloc.r_value),
            )
        } else {
            let reloc = record.info(endian);
            (
                reloc.r_address,
                reloc.r_type,
                reloc.r_length,
                reloc.r_pcrel,
                resolve_target(file, cpu, reloc),
            )
        };
        let width = 8_u32 << length;
        let relative = if relative { "Yes" } else { "—" };
        writeln!(
            out,
            "| {offset:#x} | {} | {width} | {relative} | {} |",
            type_name(cpu, kind),
            markdown(&target),
        )
        .unwrap();
    }
    out.push('\n');
    Ok(())
}

pub(super) fn annotate_aarch64<'data, Mach: MachHeader, R: ReadRef<'data>>(
    body: &str,
    file: &MachOFile<'data, Mach, R>,
    section: &MachOSection<'data, '_, Mach, R>,
) -> Result<String> {
    let endian = file.endian();
    let cpu = file.macho_header().cputype(endian);
    let mut references: HashMap<u64, Vec<_>> = HashMap::new();
    for record in section.macho_relocations()? {
        if record.r_scattered(endian, cpu) {
            continue;
        }
        let reloc = record.info(endian);
        if let Some(address) = section.address().checked_add(u64::from(reloc.r_address)) {
            let target = resolve_target(file, cpu, reloc);
            references.entry(address).or_default().push((reloc, target));
        }
    }
    let symbols: HashMap<_, _> = file
        .symbols()
        .filter(|symbol| symbol.section_index() == Some(section.index()))
        .filter_map(|symbol| {
            let name = symbol.name().ok()?;
            (!name.is_empty() && !name.starts_with("ltmp")).then_some((symbol.address(), name))
        })
        .collect();

    let mut annotated = String::with_capacity(body.len());
    for line in body.lines() {
        let Some(address) = instruction_address(line) else {
            writeln!(annotated, "{line}").unwrap();
            continue;
        };
        let targets = references.get(&address).map(Vec::as_slice);
        // A zero-addend branch uses its own address as the unlinked operand.
        // Keep the numeric operand for other fixups and show their targets alongside it.
        if let Some((prefix, operand, suffix)) = branch_operand(line) {
            match targets {
                Some([(reloc, target)])
                    if reloc.r_type == macho::ARM64_RELOC_BRANCH26
                        && reloc.r_extern
                        && address == operand =>
                {
                    writeln!(annotated, "{prefix}\t{target}{suffix}").unwrap();
                    continue;
                }
                None => {
                    if let Some(symbol) = symbols.get(&operand).filter(|_| operand != address) {
                        writeln!(annotated, "{prefix}\t{operand:#x} <{symbol}>{suffix}").unwrap();
                        continue;
                    }
                }
                _ => {}
            }
        }
        annotated.push_str(line);
        if let Some(targets) = targets {
            for (reloc, target) in targets {
                write!(annotated, " ; {} {target}", type_name(cpu, reloc.r_type)).unwrap();
            }
        }
        annotated.push('\n');
    }
    Ok(annotated)
}

fn instruction_address(line: &str) -> Option<u64> {
    let (address, instruction) = line.trim_start().split_once(':')?;
    if instruction.starts_with('\t') {
        u64::from_str_radix(address, 16).ok()
    } else {
        None
    }
}

fn branch_operand(line: &str) -> Option<(&str, u64, &str)> {
    let (address_field, instruction) = line.split_once('\t')?;
    let (mnemonic, operand) = instruction.split_once('\t')?;
    if !matches!(mnemonic, "b" | "bl") {
        return None;
    }
    let end = operand.find(char::is_whitespace).unwrap_or(operand.len());
    let target = u64::from_str_radix(operand[..end].strip_prefix("0x")?, 16).ok()?;
    Some((
        &line[..address_field.len() + 1 + mnemonic.len()],
        target,
        &operand[end..],
    ))
}

fn resolve_target<'data>(
    file: &impl Object<'data>,
    cpu: u32,
    reloc: macho::RelocationInfo,
) -> String {
    let index = reloc.r_symbolnum as usize;
    if matches!(cpu, macho::CPU_TYPE_ARM64 | macho::CPU_TYPE_ARM64_32)
        && reloc.r_type == macho::ARM64_RELOC_ADDEND
    {
        let addend = ((reloc.r_symbolnum << 8) as i32) >> 8;
        format!("{addend:+}")
    } else if reloc.r_extern {
        file.symbol_by_index(SymbolIndex(index))
            .and_then(|symbol| symbol.name().map(str::to_owned))
            .unwrap_or_else(|_| format!("Symbol #{index}"))
    } else if index == 0 {
        "Absolute".into()
    } else {
        file.section_by_index(SectionIndex(index))
            .map(|section| name(&section))
            .unwrap_or_else(|_| format!("Section #{index}"))
    }
}

fn type_name(cpu: u32, kind: u8) -> String {
    let names: &[&str] = match cpu {
        macho::CPU_TYPE_ARM64 | macho::CPU_TYPE_ARM64_32 => &[
            "UNSIGNED",
            "SUBTRACTOR",
            "BRANCH26",
            "PAGE21",
            "PAGEOFF12",
            "GOT_LOAD_PAGE21",
            "GOT_LOAD_PAGEOFF12",
            "POINTER_TO_GOT",
            "TLVP_LOAD_PAGE21",
            "TLVP_LOAD_PAGEOFF12",
            "ADDEND",
            "AUTHENTICATED_POINTER",
        ],
        macho::CPU_TYPE_X86_64 => &[
            "UNSIGNED",
            "SIGNED",
            "BRANCH",
            "GOT_LOAD",
            "GOT",
            "SUBTRACTOR",
            "SIGNED_1",
            "SIGNED_2",
            "SIGNED_4",
            "TLV",
        ],
        _ => &[],
    };
    names
        .get(usize::from(kind))
        .map_or_else(|| format!("{kind}"), |name| markdown(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn branch_operands_keep_source_coordinates() {
        let line = "      14:\tbl\t0x14\t## main.cpp:4:12";
        assert_eq!(instruction_address(line), Some(0x14));
        assert_eq!(
            branch_operand(line),
            Some(("      14:\tbl", 0x14, "\t## main.cpp:4:12"))
        );
        assert!(branch_operand("      14:\tldr\tx0, 0x18").is_none());
    }
}
