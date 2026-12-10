use std::{
    borrow::Cow,
    collections::HashMap,
    fmt::Write,
    ops::Range,
    sync::{LazyLock, OnceLock},
};

use object::AddressSize;
use regex::Regex;

use crate::build_view::{code_block, markdown};

use super::{namespaces::Namespaces, signature};

const FUNCTION_LINK: &str = "mdcat-disassembly:function-";
const LIBRARY_LINK: &str = "mdcat-disassembly:hide-library";

static SPAN_TYPES: LazyLock<Regex> = LazyLock::new(|| {
    // Match string literals first so literal-pool comments stay intact.
    Regex::new(r#""(?:[^"\\\n]|\\.)*"|\bstd::(?:__(?:[0-9]+|ndk[0-9]+)::)?span<"#).unwrap()
});

fn shorten_span_extents(
    text: &str,
    address_size: Option<AddressSize>,
    strip_fixed_suffixes: bool,
) -> Cow<'_, str> {
    let dynamic_extent = match address_size {
        Some(AddressSize::U32) => Some("4294967295"),
        Some(AddressSize::U64) => Some("18446744073709551615"),
        _ => None,
    };
    if !text.contains("span<")
        || (!strip_fixed_suffixes && !dynamic_extent.is_some_and(|extent| text.contains(extent)))
    {
        return Cow::Borrowed(text);
    }

    let mut removals = Vec::new();
    for template in SPAN_TYPES.find_iter(text) {
        if !template.as_str().starts_with("std::")
            || text[..template.start()]
                .strip_suffix("::")
                .is_some_and(|namespace| {
                    namespace
                        .ends_with(|ch: char| ch.is_alphanumeric() || matches!(ch, '_' | '>' | ')'))
                })
        {
            continue;
        }
        let start = template.end();
        if let Some(range) = span_extent_edit(&text[start..], dynamic_extent, strip_fixed_suffixes)
        {
            removals.push(start + range.start..start + range.end);
        }
    }
    if removals.is_empty() {
        return Cow::Borrowed(text);
    }
    removals.sort_unstable_by_key(|range| range.start);
    let mut simplified = String::with_capacity(text.len());
    let mut offset = 0;
    for range in removals {
        simplified.push_str(&text[offset..range.start]);
        offset = range.end;
    }
    simplified.push_str(&text[offset..]);
    Cow::Owned(simplified)
}

fn span_extent_edit(
    arguments: &str,
    dynamic_extent: Option<&str>,
    strip_fixed_suffixes: bool,
) -> Option<Range<usize>> {
    let mut templates = 0;
    let mut groups = 0;
    for (offset, ch) in arguments.char_indices() {
        match ch {
            '\n' => break,
            '(' | '[' | '{' => groups += 1,
            ')' | ']' | '}' if groups > 0 => groups -= 1,
            '<' if groups == 0 => templates += 1,
            '>' if groups == 0 => {
                if templates == 0 {
                    break;
                }
                templates -= 1;
            }
            ',' if groups == 0 && templates == 0 => {
                let argument = &arguments[offset + 1..];
                let close = argument.find(['>', '\n'])?;
                if argument.as_bytes()[close] != b'>' {
                    return None;
                }
                let argument = &argument[..close];
                let trimmed = argument.trim();
                let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
                let (extent, suffix) = trimmed.split_at(digits);
                let unsigned = ["", "u", "ul", "ull", "lu", "llu"];
                if extent.is_empty()
                    || !unsigned
                        .iter()
                        .any(|ending| suffix.eq_ignore_ascii_case(ending))
                {
                    return None;
                }
                if Some(extent) == dynamic_extent {
                    return Some(offset..offset + 1 + close);
                }
                let suffix_start =
                    offset + 1 + (argument.len() - argument.trim_start().len()) + digits;
                return (strip_fixed_suffixes && !suffix.is_empty())
                    .then_some(suffix_start..suffix_start + suffix.len());
            }
            _ => {}
        }
    }
    None
}

struct Function {
    signature: String,
    display_signature: OnceLock<Option<String>>,
    instructions: Range<usize>,
    library: bool,
    expanded: bool,
}

impl Function {
    fn display_signature(&self, address_size: Option<AddressSize>) -> &str {
        self.display_signature
            .get_or_init(|| {
                let shortened = shorten_span_extents(&self.signature, address_size, true);
                signature::compact(&shortened).or(match shortened {
                    Cow::Owned(shortened) => Some(shortened),
                    Cow::Borrowed(_) => None,
                })
            })
            .as_deref()
            .unwrap_or(&self.signature)
    }
}

/// The instructions, function folds, and library filter for a disassembled section.
pub struct Disassembly {
    body: String,
    functions: Vec<Function>,
    address_size: Option<AddressSize>,
    namespaces: Namespaces,
    scoped_labels: OnceLock<Vec<Option<String>>>,
    alphabetic_order: OnceLock<Vec<usize>>,
    scoped_alphabetic_order: OnceLock<Vec<usize>>,
    markdown_start: usize,
    label_width: Option<usize>,
    hide_library: bool,
}

impl Disassembly {
    pub(super) fn new(
        body: String,
        native: bool,
        address_size: Option<AddressSize>,
        namespaces: Namespaces,
    ) -> Self {
        let mut functions = Vec::new();
        let mut signature = "Instructions";
        let mut start = 0;
        let mut offset = 0;
        for line in body.split_inclusive('\n') {
            if let Some(name) = function_name(line, native) {
                add_function(&mut functions, signature, &body, start..offset);
                signature = name;
                start = offset + line.len();
            }
            offset += line.len();
        }
        add_function(&mut functions, signature, &body, start..body.len());
        Self {
            body,
            functions,
            address_size,
            namespaces,
            scoped_labels: OnceLock::new(),
            alphabetic_order: OnceLock::new(),
            scoped_alphabetic_order: OnceLock::new(),
            markdown_start: 0,
            label_width: None,
            hide_library: true,
        }
    }

    pub(in crate::build_view) fn append_to(&mut self, out: &mut String) {
        self.markdown_start = out.len();
        self.render(out);
    }

    /// Fit collapsed signatures to the width of the current terminal.
    pub fn fit_width(&mut self, columns: u16, content_width: u16, out: &mut String) -> bool {
        let width = (usize::from(columns) * 4 / 5).min(usize::from(content_width));
        if self.label_width == Some(width) {
            return false;
        }
        self.label_width = Some(width);
        out.truncate(self.markdown_start);
        self.render(out);
        true
    }

    /// Return the label for the filter or the demangled signature for a visible function.
    pub fn label(&self, target: &str) -> Option<&str> {
        if target == LIBRARY_LINK {
            return Some(self.library_label());
        }
        let function = self.functions.get(function_index(target)?)?;
        (!self.hide_library || !function.library).then_some(&function.signature)
    }

    /// Toggle the library filter or a function fold and update the Markdown.
    pub fn toggle(&mut self, target: &str, out: &mut String) -> bool {
        if target == LIBRARY_LINK {
            self.hide_library = !self.hide_library;
        } else {
            let Some(function) = function_index(target)
                .and_then(|index| self.functions.get_mut(index))
                .filter(|function| !self.hide_library || !function.library)
            else {
                return false;
            };
            function.expanded = !function.expanded;
        }
        out.truncate(self.markdown_start);
        self.render(out);
        true
    }

    fn library_label(&self) -> &'static str {
        if self.hide_library {
            "[x] hide library"
        } else {
            "[ ] hide library"
        }
    }

    fn collapsed_signature<'a>(&self, signature: &'a str, suffix_width: usize) -> Cow<'a, str> {
        match self.label_width {
            Some(width) => {
                signature::abbreviate_parameters(signature, width.saturating_sub(2 + suffix_width))
            }
            None => Cow::Borrowed(signature),
        }
    }

    fn scoped_labels(&self) -> &[Option<String>] {
        struct Label {
            text: String,
            more: bool,
            extra: usize,
        }

        self.scoped_labels.get_or_init(|| {
            let label_at = |function: &Function, extra| {
                let signature = shorten_span_extents(&function.signature, self.address_size, true);
                let (text, more) = signature::compact_scoped(&signature, &self.namespaces, extra);
                Label { text, more, extra }
            };
            let mut labels: Vec<_> = self
                .functions
                .iter()
                .map(|function| (!function.library).then(|| label_at(function, 0)))
                .collect();
            loop {
                let mut owners: HashMap<&str, Option<&str>> = HashMap::new();
                for (label, function) in labels.iter().zip(&self.functions) {
                    if let Some(label) = label {
                        let signature = function.signature.as_str();
                        owners
                            .entry(&label.text)
                            .and_modify(|first| {
                                if first.is_some_and(|first| first != signature) {
                                    *first = None;
                                }
                            })
                            .or_insert(Some(signature));
                    }
                }
                // Recheck the whole list after each round. A restored qualifier can
                // match a label that was already unique at its current length.
                let ambiguous: Vec<_> = labels
                    .iter()
                    .enumerate()
                    .filter_map(|(index, label)| {
                        let label = label.as_ref()?;
                        (label.more && owners[label.text.as_str()].is_none())
                            .then_some((index, label.extra + 1))
                    })
                    .collect();
                if ambiguous.is_empty() {
                    break;
                }
                for (index, extra) in ambiguous {
                    labels[index] = Some(label_at(&self.functions[index], extra));
                }
            }
            labels
                .into_iter()
                .map(|label| label.map(|label| label.text))
                .collect()
        })
    }

    fn display_label<'a>(&'a self, index: usize, scoped: Option<&'a [Option<String>]>) -> &'a str {
        scoped
            .and_then(|labels| labels[index].as_deref())
            .unwrap_or_else(|| self.functions[index].display_signature(self.address_size))
    }

    fn alphabetical_order(&self, scoped: Option<&[Option<String>]>) -> &[usize] {
        let order = if scoped.is_some() {
            &self.scoped_alphabetic_order
        } else {
            &self.alphabetic_order
        };
        order.get_or_init(|| {
            let mut indices: Vec<_> = self
                .functions
                .iter()
                .enumerate()
                .filter_map(|(index, function)| {
                    (scoped.is_none() || !function.library).then_some(index)
                })
                .collect();
            // Keep the original instruction order for overloads of the same name.
            indices.sort_by_cached_key(|&index| {
                signature::sort_name(self.display_label(index, scoped)).to_lowercase()
            });
            indices
        })
    }

    fn render(&self, out: &mut String) {
        let label = markdown(self.library_label());
        writeln!(out, "[{label}](<{LIBRARY_LINK}>)\n").unwrap();

        let scoped = self.hide_library.then(|| self.scoped_labels());
        let visible: Vec<_> = self
            .alphabetical_order(scoped)
            .iter()
            .map(|&index| {
                let function = &self.functions[index];
                let label = self.display_label(index, scoped);
                (index, function, label, self.collapsed_signature(label, 0))
            })
            .collect();
        let mut counts = HashMap::new();
        for (_, _, _, label) in &visible {
            *counts.entry(label.as_ref()).or_insert(0) += 1;
        }
        if counts.is_empty() && !self.functions.is_empty() {
            out.push_str("No functions outside the standard library in this section.\n\n");
            return;
        }
        for (index, function, signature, collapsed) in &visible {
            let marker = if function.expanded { '-' } else { '+' };
            let instructions = &self.body[function.instructions.clone()];
            let disambiguation = if counts[collapsed.as_ref()] > 1 {
                let address = instructions.lines().find_map(|line| {
                    let (address, _) = line.trim_start().split_once(':')?;
                    u64::from_str_radix(address, 16).ok()
                });
                if let Some(address) = address {
                    format!(" [{address:#x}]")
                } else {
                    format!(" [#{}]", index + 1)
                }
            } else {
                String::new()
            };
            let display = if function.expanded {
                Cow::Borrowed(*signature)
            } else if disambiguation.is_empty() {
                Cow::Borrowed(collapsed.as_ref())
            } else {
                self.collapsed_signature(signature, disambiguation.len())
            };
            let label = markdown(&format!("{marker} {display}{disambiguation}"));
            writeln!(out, "[{label}](<{FUNCTION_LINK}{index}>)  ").unwrap();
            if function.expanded {
                out.push('\n');
                let instructions =
                    shorten_span_extents(instructions.trim_matches('\n'), self.address_size, false);
                code_block(out, &instructions, "mdcat-disassembly");
            }
        }
        out.push('\n');
    }
}

fn function_index(target: &str) -> Option<usize> {
    target.strip_prefix(FUNCTION_LINK)?.parse().ok()
}

fn add_function(
    functions: &mut Vec<Function>,
    signature: &str,
    body: &str,
    instructions: Range<usize>,
) {
    if !body[instructions.clone()].trim().is_empty() {
        functions.push(Function {
            signature: signature.to_owned(),
            display_signature: OnceLock::new(),
            instructions,
            library: signature::is_library(signature),
            expanded: false,
        });
    }
}

fn function_name(line: &str, native: bool) -> Option<&str> {
    let line = line.trim_end();
    if native {
        let name = line.strip_suffix(':')?;
        return (!name.is_empty() && !name.starts_with(char::is_whitespace)).then_some(name);
    }

    let (address, name) = line.split_once(" <")?;
    if address.is_empty() || !address.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    name.strip_suffix(">:")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sorts_displayed_names_without_moving_overloads_when_folded_or_resized() {
        let body = "\
            zeta():\n 0: ret\n\
            std::size_t m4::alpha::copy(int):\n 4: ret\n\
            void Beta():\n 8: ret\n\
            int m4::alpha::copy(double):\n c: ret\n\
            void std::mid():\n 10: ret\n";
        let mut view = Disassembly::new(body.to_owned(), true, None, Namespaces::default());
        let mut out = String::new();
        let ordered = |out: &str, indices: &[usize]| {
            let positions: Vec<_> = indices
                .iter()
                .map(|index| out.find(&format!("<{FUNCTION_LINK}{index}>")).unwrap())
                .collect();
            assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
        };
        view.append_to(&mut out);
        ordered(&out, &[1, 3, 2, 0]);
        assert!(!out.contains(&format!("<{FUNCTION_LINK}4>")));
        assert!(view.toggle("mdcat-disassembly:function-3", &mut out));
        assert!(out.contains("c: ret"));
        assert!(view.fit_width(45, 41, &mut out));
        ordered(&out, &[1, 3, 2, 0]);
        assert!(view.toggle(LIBRARY_LINK, &mut out));
        ordered(&out, &[2, 1, 3, 4, 0]);
        assert_eq!(
            view.label("mdcat-disassembly:function-3"),
            Some("int m4::alpha::copy(double)")
        );
    }

    #[test]
    fn collapsed_labels_fit_the_terminal_and_expansion_shows_all_parameters() {
        let first = "dispatch(int, FirstParameterWithAVeryLongTypeName, double)";
        let second = "dispatch(int, SecondParameterWithAVeryLongTypeName, double)";
        let mut view = Disassembly::new(
            format!("{first}:\n 0: ret\n{second}:\n 4: ret\n"),
            true,
            None,
            Namespaces::default(),
        );
        let mut out = "## Disassembly\n\n".to_owned();
        let target = "mdcat-disassembly:function-0";
        view.append_to(&mut out);
        assert!(view.fit_width(50, 46, &mut out));
        let label = |text: &str| format!("[{}](<", markdown(text));
        assert!(out.contains(&label("+ dispatch(int, [...]) [0x0]")));
        assert!(out.contains(&label("+ dispatch(int, [...]) [0x4]")));
        assert!(out.starts_with("## Disassembly\n\n"));
        assert!(!view.fit_width(50, 46, &mut out));
        assert!(view.toggle(target, &mut out));
        assert!(out.contains(&label(&format!("- {first} [0x0]"))));
        assert!(out.contains("0: ret"));
        assert!(view.fit_width(110, 106, &mut out));
        assert!(out.contains(&label(&format!("- {first}"))));
        assert!(out.contains(&label(&format!("+ {second}"))));
        assert_eq!(view.label(target), Some(first));
        assert!(view.fit_width(50, 46, &mut out));
        assert!(view.toggle(target, &mut out));
        assert!(out.contains(&label("+ dispatch(int, [...]) [0x0]")));
    }

    fn namespaces() -> Namespaces {
        Namespaces::parse(
            "0x0: DW_TAG_compile_unit\n DW_AT_language (DW_LANG_C_plus_plus)\n\
             0x1:   DW_TAG_namespace\n DW_AT_name (\"project\")\n\
             0x2:   DW_TAG_namespace\n DW_AT_name (\"foo\")\n\
             0x3:   DW_TAG_namespace\n DW_AT_name (\"bar\")\n",
        )
    }

    #[test]
    fn library_filter_skips_formatting_hidden_functions_and_keeps_folds() {
        let body = format!(
            "std::to_chars_result std::to_chars<int>(int):\n 0: ret\n\
             first(std::span<int>):\n{}std::string project::last():\n 4: ret\n",
            " 0: nop\n".repeat(25_000)
        );
        let mut view = Disassembly::new(body, true, None, namespaces());
        let mut markdown = "## Disassembly\n\n".to_owned();
        let library = "mdcat-disassembly:function-0";
        let last = "mdcat-disassembly:function-2";
        view.append_to(&mut markdown);
        assert_eq!(view.label(LIBRARY_LINK), Some("[x] hide library"));
        assert!(markdown.contains(r"\[x\] hide library"));
        assert!(markdown.contains("first"));
        assert!(markdown.contains(r"last\(\)"));
        assert!(!markdown.contains(r"project\:\:last"));
        assert!(!markdown.contains("to\\_chars"));
        assert!(view.functions[0].display_signature.get().is_none());
        assert!(view.label(library).is_none());
        assert!(!view.toggle(library, &mut markdown));

        assert!(view.toggle(last, &mut markdown));
        assert!(view.toggle(LIBRARY_LINK, &mut markdown));
        assert_eq!(view.label(LIBRARY_LINK), Some("[ ] hide library"));
        assert!(markdown.contains(r"\[ \] hide library"));
        assert!(markdown.contains(r"project\:\:last"));
        assert!(markdown.contains("to\\_chars"));
        assert!(markdown.contains("4: ret"));
        assert!(view.toggle(library, &mut markdown));
        assert!(markdown.contains("0: ret"));
        assert!(view.toggle(LIBRARY_LINK, &mut markdown));
        assert!(!markdown.contains("0: ret"));
        assert!(view.toggle(LIBRARY_LINK, &mut markdown));
        assert!(markdown.contains("0: ret"));
        assert!(markdown.contains("4: ret"));
        assert!(markdown.starts_with("## Disassembly\n\n"));
    }

    #[test]
    fn shortens_gcc_formatter_rows_and_keeps_the_demangled_name_for_lookup() {
        let name = "std::basic_format_context<std::__format::_Sink_iter<char>, char>::iterator std::__format::__formatter_int<char>::format<unsigned __int128, std::__format::_Sink_iter<char>>(unsigned __int128, std::basic_format_context<std::__format::_Sink_iter<char>, char>&) const";
        let mut view = Disassembly::new(
            format!("{name}:\n 0: ret\n"),
            true,
            None,
            Namespaces::default(),
        );
        let mut out = String::new();
        let target = "mdcat-disassembly:function-0";
        view.append_to(&mut out);
        assert!(view.toggle(LIBRARY_LINK, &mut out));
        assert!(out.contains(r"\+ std\:\:format\:\:formatter\_int"));
        assert!(out.contains(r"format\(unsigned \_\_int128\) const"));
        assert!(view.toggle(target, &mut out));
        assert!(out.contains(r"\- std\:\:format\:\:formatter\_int"));
        assert!(out.contains("0: ret"));
        assert_eq!(view.label(target), Some(name));
    }

    #[test]
    fn colliding_confirmed_namespaces_are_restored_and_keep_full_names() {
        let mut view = Disassembly::new(
            "foo::(anonymous namespace)::f():\n 0: ret\nbar::f():\n 4: ret\n".to_owned(),
            true,
            None,
            namespaces(),
        );
        let mut out = String::new();
        view.append_to(&mut out);
        assert!(out.contains(r"foo\:\:f\(\)"));
        assert!(out.contains(r"bar\:\:f\(\)"));
        assert!(!out.contains(r"\[0x"));
        assert_eq!(
            view.label("mdcat-disassembly:function-0"),
            Some("foo::(anonymous namespace)::f()")
        );
    }

    #[test]
    fn restores_only_the_depth_needed_and_keeps_addresses_for_identical_names() {
        let body = "\
            alpha::shared::Type::copy():\n 0: ret\n\
            beta::shared::Type::copy():\n 4: ret\n\
            alpha::other::Type::copy():\n 8: ret\n\
            alpha::shared::Type::repeat():\n c: ret\n\
            alpha::shared::Type::repeat():\n 10: ret\n";
        let mut view = Disassembly::new(body.to_owned(), true, None, Namespaces::default());
        let labels: Vec<_> = view.scoped_labels().iter().map(Option::as_deref).collect();
        assert_eq!(
            labels,
            [
                Some("alpha::shared::Type::copy()"),
                Some("beta::shared::Type::copy()"),
                Some("other::Type::copy()"),
                Some("Type::repeat()"),
                Some("Type::repeat()"),
            ]
        );
        let mut out = String::new();
        view.append_to(&mut out);
        assert!(out.contains(r"Type\:\:repeat\(\) \[0xc\]"));
        assert!(out.contains(r"Type\:\:repeat\(\) \[0x10\]"));
    }

    #[test]
    fn shortens_only_dynamic_spans_for_the_artifact_word_size() {
        let name = "f(std::span<float const, 18446744073709551615ul>, std::__1::span<std::pair<int, std::span<char, 18446744073709551615UL>>, 18446744073709551615ull>, std::span<char, 4ul>, std::span<char, 4294967295ul>, other::std::span<char, 18446744073709551615ul>)";
        assert_eq!(
            shorten_span_extents(name, Some(AddressSize::U64), false),
            "f(std::span<float const>, std::__1::span<std::pair<int, std::span<char>>>, std::span<char, 4ul>, std::span<char, 4294967295ul>, other::std::span<char, 18446744073709551615ul>)"
        );
        assert_eq!(
            shorten_span_extents(
                "std::span<int, 4294967295u>; \"std::span<int, 4294967295u>\"",
                Some(AddressSize::U32),
                false,
            ),
            "std::span<int>; \"std::span<int, 4294967295u>\""
        );
    }

    #[test]
    fn compact_labels_show_half_types_and_numeric_span_extents() {
        let name = "f(_Float16, std::span<__bf16, 64ul>, std::span<std::span<float, 4UL>, 8ull>, std::array<float, 64ul>, some__bf16)";
        let view = Disassembly::new(
            format!("{name}:\n 0: ret\n"),
            true,
            Some(AddressSize::U64),
            Namespaces::default(),
        );
        assert_eq!(
            view.functions[0].display_signature(view.address_size),
            "f(float16_t, std::span<bfloat16_t, 64>, std::span<std::span<float, 4>, 8>, std::array<float, 64ul>, some__bf16)"
        );
        assert_eq!(view.label("mdcat-disassembly:function-0"), Some(name));
    }

    #[test]
    fn folds_are_independent_and_keep_the_existing_heading() {
        let mut view = Disassembly::new(
            "0000000000000000 <void example::store<float>(float const*)>:\n; example.cpp:12\n 0: str s0, [x0]\n\n0000000000000004 <tail()>:\n 4: ret\n".to_owned(),
            false,
            None,
            Namespaces::default(),
        );
        let mut out = "## Disassembly\n\n".to_owned();
        view.append_to(&mut out);
        let first = "mdcat-disassembly:function-0";
        let second = "mdcat-disassembly:function-1";
        assert!(out.contains(r"[\+ void example\:\:store"));
        assert!(!out.contains("str s0"));
        assert!(!out.contains("4: ret"));

        assert!(view.toggle(first, &mut out));
        assert!(out.starts_with("## Disassembly\n\n"));
        assert!(out.contains("example.cpp:12"));
        assert!(out.contains("str s0"));
        assert!(!out.contains("4: ret"));

        assert!(view.toggle(second, &mut out));
        assert!(view.toggle(first, &mut out));
        assert!(!out.contains("str s0"));
        assert!(out.contains("4: ret"));
    }

    #[test]
    fn keeps_unlabelled_instructions() {
        let mut disassembly = Disassembly::new(
            "  0: add\n  4: ret\n".to_owned(),
            true,
            None,
            Namespaces::default(),
        );
        let mut out = String::new();
        disassembly.append_to(&mut out);
        let target = "mdcat-disassembly:function-0";
        assert_eq!(disassembly.label(target), Some("Instructions"));
        assert!(disassembly.toggle(target, &mut out));
        assert!(out.contains("0: add"));
        assert_eq!(out.matches("4: ret").count(), 1);
    }
}
