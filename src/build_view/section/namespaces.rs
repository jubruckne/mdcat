use std::{collections::HashSet, path::Path};

use super::tool_output;

#[derive(Default)]
pub(super) struct Namespaces {
    namespaces: HashSet<String>,
    types: HashSet<String>,
}

impl Namespaces {
    pub(super) fn read(path: &Path, range: Option<(u64, u64)>) -> Self {
        tool_output(
            path,
            range,
            "llvm-dwarfdump",
            &[
                "--debug-info",
                "--show-children",
                "--filter-child-tag=DW_TAG_namespace",
                "--filter-child-tag=DW_TAG_class_type",
                "--filter-child-tag=DW_TAG_structure_type",
                "--filter-child-tag=DW_TAG_union_type",
                "--filter-child-tag=DW_TAG_enumeration_type",
                "--filter-child-tag=DW_TAG_typedef",
            ],
        )
        .map_or_else(|_| Self::default(), |report| Self::parse(&report))
    }

    pub(super) fn shorten<'a>(&self, qualified: &'a str, extra: usize) -> &'a str {
        let unqualified = self.strip_prefix(qualified);
        let mut start = qualified.len() - unqualified.len();
        if let Some((owner, _)) = unqualified.split_once("::") {
            if !self.types.contains(&qualified[..start + owner.len()]) {
                // Without type information, keep the innermost qualifier.
                if let Some((end, _)) = unqualified.rmatch_indices("::").nth(1) {
                    start += end + 2;
                }
            }
        }

        let qualifiers = qualified[..start].trim_end_matches("::");
        let start = std::iter::once(start)
            .chain(qualifiers.rmatch_indices("::").map(|(end, _)| end + 2))
            .nth(extra)
            .unwrap_or(0);
        &qualified[start..]
    }

    fn strip_prefix<'a>(&self, qualified: &'a str) -> &'a str {
        let mut start = 0;
        for (end, _) in qualified.match_indices("::") {
            if !self.namespaces.contains(&qualified[..end]) {
                break;
            }
            start = end + 2;
        }
        &qualified[start..]
    }

    pub(super) fn parse(report: &str) -> Self {
        let mut namespaces = HashSet::new();
        let mut types = HashSet::new();
        let mut scopes = Vec::<(usize, String)>::new();
        let mut unit = None;
        let mut lines = report.lines().peekable();
        while let Some(line) = lines.next() {
            let Some((depth, tag)) = entry(line) else {
                continue;
            };
            scopes.truncate(scopes.partition_point(|(level, _)| *level < depth));
            let attributes = std::iter::from_fn(|| {
                if entry(lines.peek()?).is_none() {
                    lines.next()
                } else {
                    None
                }
            });
            if matches!(tag, "DW_TAG_compile_unit" | "DW_TAG_partial_unit") {
                scopes.clear();
                unit = attributes
                    .filter_map(|line| attribute(line, "DW_AT_language"))
                    .any(|value| {
                        value.starts_with("DW_LANG_C_plus_plus")
                            || value == "DW_LANG_ObjC_plus_plus"
                    })
                    .then_some(depth);
                continue;
            }
            let Some(unit) = unit else {
                continue;
            };
            let (parent, prefix) = scopes
                .last()
                .map_or((unit, ""), |(depth, name)| (*depth, name.as_str()));
            if depth != parent + 1 {
                continue;
            }

            let name = attributes
                .filter_map(|line| attribute(line, "DW_AT_name"))
                .find_map(|value| value.strip_prefix('"')?.strip_suffix('"'));
            if tag == "DW_TAG_namespace" {
                let path = match name {
                    None | Some("" | "(anonymous namespace)") => prefix.to_owned(),
                    Some(name) => qualified_name(prefix, name),
                };
                if path != prefix {
                    namespaces.insert(path.clone());
                }
                scopes.push((depth, path));
            } else if let Some(name) = name.filter(|_| {
                matches!(
                    tag,
                    "DW_TAG_class_type"
                        | "DW_TAG_structure_type"
                        | "DW_TAG_union_type"
                        | "DW_TAG_enumeration_type"
                        | "DW_TAG_typedef"
                )
            }) {
                // Different translation units can use the same path for different scopes.
                types.insert(qualified_name(prefix, name.split('<').next().unwrap()));
            }
        }
        namespaces.retain(|name| !types.contains(name));
        Self { namespaces, types }
    }
}

fn entry(line: &str) -> Option<(usize, &str)> {
    let (offset, stamped) = line.strip_prefix("0x")?.split_once(':')?;
    if offset.is_empty() || !offset.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let tag = stamped.trim_start();
    // llvm-dwarfdump indents each DIE two spaces further than its parent.
    let depth = (stamped.len() - tag.len()) / 2;
    Some((depth, tag.split_whitespace().next()?))
}

fn attribute<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    line.trim_start()
        .strip_prefix(name)?
        .trim_start()
        .strip_prefix('(')?
        .strip_suffix(')')
}

fn qualified_name(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_owned()
    } else {
        format!("{prefix}::{name}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_confirmed_namespaces_with_their_full_parent_paths() {
        let namespaces = Namespaces::parse(
            "0x0: DW_TAG_compile_unit\n DW_AT_language (DW_LANG_C_plus_plus_14)\n\
             0x1:   DW_TAG_namespace\n DW_AT_name (\"project\")\n\
             0x2:     DW_TAG_namespace\n DW_AT_name (\"detail\")\n\
             0x3:       DW_TAG_structure_type\n DW_AT_name (\"Small\")\n\
             0x4:         DW_TAG_structure_type\n DW_AT_name (\"Block\")\n\
             0x5:     DW_TAG_namespace\n\
             0x6:       DW_TAG_namespace\n DW_AT_name (\"internal\")\n\
             0x7:     DW_TAG_namespace\n DW_AT_name (\"conflict\")\n\
             0x8: DW_TAG_compile_unit\n DW_AT_language (DW_LANG_C_plus_plus_14)\n\
             0x9:   DW_TAG_namespace\n DW_AT_name (\"project\")\n\
             0xa:     DW_TAG_class_type\n DW_AT_name (\"conflict\")\n\
             0xb: DW_TAG_compile_unit\n DW_AT_language (DW_LANG_Rust)\n\
             0xc:   DW_TAG_namespace\n DW_AT_name (\"rust_module\")\n",
        );
        for (qualified, label) in [
            ("project::detail::Small::copy", "Small::copy"),
            ("project::detail::Small::Block", "Small::Block"),
            ("project::detail::Mode::fast", "Mode::fast"),
            ("project::internal::work", "work"),
            ("project::conflict::call", "conflict::call"),
            ("other::detail::Type", "other::detail::Type"),
            ("rust_module::Thing::run", "rust_module::Thing::run"),
        ] {
            assert_eq!(namespaces.strip_prefix(qualified), label);
        }
    }
}
