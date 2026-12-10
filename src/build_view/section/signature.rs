use std::{borrow::Cow, sync::LazyLock};

use regex::Regex;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::namespaces::Namespaces;

static HALF_TYPES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(?:_Float16|__bf16)\b").unwrap());

static QUALIFIED_TYPES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#""(?:[^"\\\n]|\\.)*"|'(?:[^'\\\n]|\\.)*'|\b(?:[_\p{XID_Start}]\p{XID_Continue}*::)+~?[_\p{XID_Start}]\p{XID_Continue}*"#,
    )
    .unwrap()
});

const LIBRARY_NAMESPACES: &[&str] = &["std::", "__gnu_cxx::", "__gnu_debug::"];

fn in_library_namespace(name: &str) -> bool {
    LIBRARY_NAMESPACES
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

pub(super) fn is_library(signature: &str) -> bool {
    LIBRARY_NAMESPACES
        .iter()
        .any(|namespace| signature.contains(namespace))
        && callable(signature).is_some_and(in_library_namespace)
}

fn callable(signature: &str) -> Option<&str> {
    // The last top-level word before the parameter list starts the qualified name.
    let mut name = signature;
    let mut rest = signature;
    while let Some(end) = rest.find(['<', '(', ' ', '\t']) {
        let word = &rest[..end];
        rest = &rest[end..];
        let operator = word == "operator" || word.ends_with("::operator");
        match rest.as_bytes()[0] {
            b'<' if !operator => {
                let (close, _) = template_end(&rest[1..])?;
                rest = &rest[close + 2..];
            }
            b'(' if word == "decltype" => {
                rest = function_parameters(name)?.2;
            }
            b'(' if rest.starts_with("(anonymous namespace)::") => {
                rest = &rest["(anonymous namespace)::".len()..];
            }
            b' ' | b'\t' if !operator => {
                rest = rest.trim_start();
                name = rest;
            }
            _ => break,
        }
    }
    Some(name)
}

fn append_shortened_scopes(
    output: &mut String,
    types: &str,
    namespaces: &Namespaces,
    extra: usize,
) -> bool {
    let mut offset = 0;
    for candidate in QUALIFIED_TYPES.find_iter(types) {
        let scoped = candidate.as_str();
        if in_library_namespace(scoped)
            || scoped.starts_with(['"', '\''])
            // A member after a template argument list belongs to that type.
            || types[..candidate.start()].ends_with(">::")
        {
            continue;
        }
        let shortened = namespaces.shorten(scoped, extra);
        if shortened.len() < scoped.len() {
            output.push_str(&types[offset..candidate.start()]);
            output.push_str(shortened);
            offset = candidate.end();
        }
    }
    output.push_str(&types[offset..]);
    offset != 0
}

fn shorten_scopes(
    signature: &str,
    namespaces: &Namespaces,
    extra: usize,
) -> Option<(String, bool)> {
    let name = callable(signature)?;
    let mut prefix = &signature[..signature.len() - name.len()];
    let mut shortened = String::with_capacity(signature.len());
    let mut more = false;
    // Keep the return type's own qualifiers and shorten its template arguments.
    while let Some(open) = prefix.find('<') {
        let Some((close, _)) = template_end(&prefix[open + 1..]) else {
            break;
        };
        let close = open + 1 + close;
        shortened.push_str(&prefix[..=open]);
        more |=
            append_shortened_scopes(&mut shortened, &prefix[open + 1..close], namespaces, extra);
        prefix = &prefix[close..];
    }
    shortened.push_str(prefix);
    more |= append_shortened_scopes(&mut shortened, name, namespaces, extra);
    Some((shortened, more))
}

fn formatter_signature(signature: &str) -> Option<String> {
    let (context, formatter) = signature
        .strip_prefix("std::basic_format_context<")?
        .split_once(">::iterator std::__format::__formatter_int<")?;
    let (iterator, character) = context.rsplit_once(", ")?;
    let context_alias = match character {
        "char" => "format_context",
        "wchar_t" => "wformat_context",
        _ => return None,
    };
    if iterator
        .strip_prefix("std::__format::_Sink_iter<")?
        .strip_suffix('>')?
        != character
    {
        return None;
    }

    let (formatter_character, arguments) = formatter.split_once(">::format<")?;
    let (integer, rest) = arguments.split_once(", ")?;
    let (output, parameters) = rest.split_once(">(")?;
    let parameter_context = parameters
        .strip_prefix(integer)?
        .strip_prefix(", std::basic_format_context<")?
        .strip_suffix(">&) const")?;
    if formatter_character != character || output != iterator || parameter_context != context {
        return None;
    }

    Some(format!(
        "std::format::__formatter_int<{character}>::format({integer}, std::{context_alias}&) const"
    ))
}

pub(super) fn compact(signature: &str) -> Option<String> {
    let (label, _) = format_signature(signature, None);
    (label != signature).then_some(label)
}

pub(super) fn compact_scoped(
    signature: &str,
    namespaces: &Namespaces,
    extra: usize,
) -> (String, bool) {
    format_signature(signature, Some((namespaces, extra)))
}

fn format_signature(signature: &str, scopes: Option<(&Namespaces, usize)>) -> (String, bool) {
    let mut label = formatter_signature(signature).unwrap_or_else(|| signature.to_owned());
    for (expanded, alias) in [
        ("std::__cxx11::basic_string<char, std::char_traits<char>, std::allocator<char>>", "std::string"),
        ("std::__1::basic_string<char, std::__1::char_traits<char>, std::__1::allocator<char>>", "std::string"),
        ("std::basic_string<char, std::char_traits<char>, std::allocator<char>>", "std::string"),
        ("std::basic_string_view<char, std::char_traits<char>>", "std::string_view"),
        ("std::__1::basic_string_view<char, std::__1::char_traits<char>>", "std::string_view"),
        ("std::basic_string_view<std::type_identity<char>::type, std::char_traits<std::type_identity<char>::type>>", "std::string_view"),
        ("std::basic_format_context<std::__format::_Sink_iter<char>, char>", "std::format_context"),
        ("std::basic_format_context<std::__format::_Sink_iter<wchar_t>, wchar_t>", "std::wformat_context"),
        ("std::basic_format_args<std::format_context>", "std::format_args"),
        ("std::basic_format_args<std::wformat_context>", "std::wformat_args"),
        ("std::basic_format_parse_context<char>", "std::format_parse_context"),
        ("std::basic_format_parse_context<wchar_t>", "std::wformat_parse_context"),
        ("std::__format::_Sink_iter<char>", "std::format_context::iterator"),
        ("std::__format::_Sink_iter<wchar_t>", "std::wformat_context::iterator"),
        ("std::__format::", "std::format::"),
        ("(anonymous namespace)::", ""),
    ] {
        if label.contains(expanded) {
            label = label.replace(expanded, alias);
        }
    }
    if let Some(helper) = to_chars_signature(&label)
        .or_else(|| format_iterator_signature(&label))
        .or_else(|| format_handler_signature(&label))
    {
        label = helper;
    }
    if let Some(formatter) = format_display_signature(&label) {
        label = formatter;
    }
    let mut more = false;
    if let Some((namespaces, extra)) = scopes.filter(|_| label.contains("::")) {
        if let Some((shortened, shortened_scopes)) = shorten_scopes(&label, namespaces, extra) {
            label = shortened;
            more = shortened_scopes;
        }
    }
    if let Some(callback) = lambda_callback(&label) {
        label = callback;
    }
    if label.contains("_Float16") || label.contains("__bf16") {
        label = HALF_TYPES
            .replace_all(&label, |name: &regex::Captures<'_>| {
                if &name[0] == "_Float16" {
                    "float16_t"
                } else {
                    "bfloat16_t"
                }
            })
            .into_owned();
    }
    shorten_template_lists(&mut label);
    (label, more)
}

fn to_chars_signature(signature: &str) -> Option<String> {
    let helper = signature.strip_prefix("std::to_chars_result std::__detail::__to_chars_")?;
    let (radix, rest) = helper.split_once('<')?;
    if radix.is_empty() || !radix.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let (integer, parameters) = function_template(rest)?;
    parameters
        .strip_prefix("(char*, char*, ")?
        .strip_prefix(integer)?
        .strip_prefix(')')?;
    Some(format!("std::to_chars_{radix}{parameters}"))
}

fn format_iterator_signature(signature: &str) -> Option<String> {
    let (context, function) = signature.split_once("::iterator std::format::")?;
    let character = match context {
        "std::format_context" => "char, ",
        "std::wformat_context" => "wchar_t, ",
        _ => return None,
    };

    for (open, _) in function.match_indices('<') {
        let Some((arguments, parameters)) = function_template(&function[open + 1..]) else {
            continue;
        };
        let name = &function[..open];
        if name == "__do_vformat_to" && context == "std::format_context" {
            if let Some(flag) = arguments.strip_prefix(character) {
                let flag = flag.trim_end_matches(['u', 'U', 'l', 'L']);
                if !flag.is_empty() && flag.bytes().all(|byte| byte.is_ascii_digit()) {
                    return Some(format!("std::format::{name}<{flag}>{parameters}"));
                }
            }
        }
        let first_parameter = parameters[1..].split([',', ')']).next()?;
        let iterator = arguments
            .strip_prefix(character)
            .or_else(|| arguments.strip_prefix(first_parameter)?.strip_prefix(", "))
            .unwrap_or(arguments);
        if iterator.strip_suffix("::iterator") == Some(context) {
            return Some(format!("std::format::{name}{parameters}"));
        }
    }
    None
}

fn format_handler_signature(signature: &str) -> Option<String> {
    let (context, rest) = signature
        .strip_prefix("void std::format::_Arg_value<")?
        .split_once(">::handle::_S_format<")?;
    if !matches!(context, "std::format_context" | "std::wformat_context") {
        return None;
    }

    let (value, parameters) = function_template(rest)?;
    Some(format!(
        "std::format::_Arg_value::handle::_S_format<{value}>{parameters}"
    ))
}

fn function_template(rest: &str) -> Option<(&str, &str)> {
    let (close, _) = template_end(rest)?;
    let parameters = &rest[close + 1..];
    parameters
        .starts_with('(')
        .then_some((&rest[..close], parameters))
}

fn format_display_signature(signature: &str) -> Option<String> {
    if let Some(parameters) = signature.strip_prefix("char* std::__add_grouping<char>") {
        return Some(format!("std::add_grouping{parameters}"));
    }
    let visit = signature
        .strip_prefix("decltype(auto) std::basic_format_arg<std::format_context>::_M_visit");
    if !signature.starts_with("std::format::") && visit.is_none() {
        return None;
    }

    let (name, parameters, suffix) = function_parameters(visit.unwrap_or(signature))?;
    let mut name = if visit.is_some() {
        format!("std::basic_format_arg::visit{name}")
    } else {
        name.replace("std::format::__", "std::format::")
            .replace("std::format::_Arg_value", "std::format::Arg_value")
            .replace(
                "std::format::_Formatting_scanner<std::format_context::iterator, char>",
                "std::format::Formatting_scanner",
            )
            .replace("::_M_", "::")
            .replace("::handle::_S_format", "::handle::format")
    };
    let narrow_formatter = name
        .strip_prefix("std::format::formatter_")
        .and_then(|formatter| formatter.split_once("<char>::"));
    if let Some((kind, tail)) =
        narrow_formatter.filter(|(kind, _)| matches!(*kind, "int" | "str" | "fp" | "ptr"))
    {
        name = format!("std::format::formatter_{kind}::{tail}");
    }
    let parameters = parameters
        .into_iter()
        .filter(|&parameter| {
            !matches!(
                parameter,
                "std::format_context&" | "std::format_parse_context&"
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
        .replace("std::format::_Pres_type", "std::format::Pres_type")
        .replace("std::format::_Term_char", "std::format::Term_char")
        .replace("std::format::_Arg_t", "std::format::Arg_t");
    Some(format!("{name}({parameters}){suffix}"))
}

pub(super) fn sort_name(signature: &str) -> &str {
    let name = callable(signature).unwrap_or(signature);
    &name[..parameter_list_start(name).unwrap_or(name.len())]
}

fn parameter_list_start(signature: &str) -> Option<usize> {
    let mut tail = signature;
    loop {
        let delimiter = tail.find(['<', '('])?;
        if tail[..delimiter].ends_with("operator") {
            let operator = &tail[delimiter..];
            if let Some(rest) = operator.strip_prefix("()") {
                tail = rest;
                continue;
            }
            if operator.starts_with('<') {
                tail = operator.trim_start_matches(['<', '=', '>']);
                continue;
            }
        }
        if tail.as_bytes()[delimiter] == b'(' {
            return Some(signature.len() - tail.len() + delimiter);
        }
        let (close, _) = template_end(&tail[delimiter + 1..])?;
        tail = &tail[delimiter + 2 + close..];
    }
}

fn function_parameters(signature: &str) -> Option<(&str, Vec<&str>, &str)> {
    let start = parameter_list_start(signature)?;
    let name = &signature[..start];
    let tail = &signature[start + 1..];
    let mut parameters = Vec::new();
    let mut groups = 0;
    let mut templates = 0;
    let mut start = 0;
    for (offset, ch) in tail.char_indices() {
        match ch {
            ')' if groups == 0 && templates == 0 => {
                if offset > start {
                    parameters.push(tail[start..offset].trim());
                }
                return Some((name, parameters, &tail[offset + 1..]));
            }
            '(' | '[' | '{' => groups += 1,
            ')' | ']' | '}' if groups > 0 => groups -= 1,
            '<' if groups == 0 => templates += 1,
            '>' if groups == 0 && templates > 0 => templates -= 1,
            ',' if groups == 0 && templates == 0 => {
                parameters.push(tail[start..offset].trim());
                start = offset + 1;
            }
            _ => {}
        }
    }
    None
}

pub(super) fn abbreviate_parameters(signature: &str, width: usize) -> Cow<'_, str> {
    if signature.len() <= width || signature.width() <= width {
        return Cow::Borrowed(signature);
    }

    let Some((callable, (name, parameters, suffix))) =
        callable(signature).and_then(|name| function_parameters(name).map(|parts| (name, parts)))
    else {
        return Cow::Owned(clip_signature(signature, width));
    };
    if parameters.is_empty() {
        return Cow::Owned(clip_signature(signature, width));
    }
    let prefix = &signature[..signature.len() - callable.len() + name.len() + 1];
    let ending = format!("[...]){suffix}");
    let prefix_width = prefix.width();
    let ending_width = ending.width();
    let Some(mut space) = width.checked_sub(prefix_width + ending_width) else {
        return Cow::Owned(clip_signature(signature, width));
    };
    let mut shortened = prefix.to_owned();
    let leading = parameters.len() - 1;
    for parameter in parameters.into_iter().take(leading) {
        let cost = parameter.width() + 2;
        if cost > space {
            break;
        }
        shortened.push_str(parameter);
        shortened.push_str(", ");
        space -= cost;
    }
    shortened.push_str(&ending);
    Cow::Owned(shortened)
}

fn clip_signature(signature: &str, width: usize) -> String {
    let Some(mut remaining) = width.checked_sub(1) else {
        return String::new();
    };
    let mut clipped = String::new();
    for grapheme in signature.graphemes(true) {
        let width = grapheme.width();
        if width > remaining {
            break;
        }
        clipped.push_str(grapheme);
        remaining -= width;
    }
    clipped.push('…');
    clipped
}

fn lambda_callback(name: &str) -> Option<String> {
    let (parent, lambda) = name.split_once("::'lambda'(")?;
    let (lambda_parameters, callback) = lambda.split_once(")::_FUN(")?;
    let callback_parameters = callback
        .strip_prefix(lambda_parameters)?
        .strip_prefix(')')?;
    let parent = parent.strip_suffix(')')?;
    let mut depth = 1;
    for (offset, ch) in parent.char_indices().rev() {
        match ch {
            ')' => depth += 1,
            '(' => {
                depth -= 1;
                if depth == 0 {
                    return Some(format!(
                        "{}::lambda({lambda_parameters}){callback_parameters}",
                        &parent[..offset],
                    ));
                }
            }
            _ => {}
        }
    }
    None
}

fn shorten_template_lists(label: &mut String) {
    const MAX_ARGUMENT_BYTES: usize = 96;
    if label.len() <= MAX_ARGUMENT_BYTES {
        return;
    }
    let mut replacements = Vec::new();
    let mut replaced_through = 0;
    for (open, _) in label.match_indices('<') {
        let prefix = &label[..open];
        if open < replaced_through || prefix.ends_with("operator") {
            continue;
        }
        let Some((close, first_comma)) = template_end(&label[open + 1..]) else {
            continue;
        };
        if close <= MAX_ARGUMENT_BYTES {
            continue;
        }
        let arguments = &label[open + 1..open + 1 + close];
        // Keep the type that precedes a large constant policy.
        let start = first_comma
            .filter(|&comma| comma <= 48 && arguments[comma..].contains('{'))
            .map_or(open + 1, |comma| open + 2 + comma);
        let replacement = if start == open + 1 { "…" } else { " …" };
        replaced_through = open + 1 + close;
        replacements.push((start..replaced_through, replacement));
    }
    for (range, replacement) in replacements.into_iter().rev() {
        label.replace_range(range, replacement);
    }
}

fn template_end(arguments: &str) -> Option<(usize, Option<usize>)> {
    let mut templates = 0;
    let mut groups = 0;
    let mut first_comma = None;
    for (offset, ch) in arguments.char_indices() {
        match ch {
            '(' | '[' | '{' => groups += 1,
            ')' | ']' | '}' if groups > 0 => groups -= 1,
            ')' | ']' | '}' => return None,
            '<' if groups == 0 => templates += 1,
            '>' if groups == 0 => {
                if templates == 0 {
                    return Some((offset, first_comma));
                }
                templates -= 1;
            }
            ',' if groups == 0 && templates == 0 && first_comma.is_none() => {
                first_comma = Some(offset);
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abbreviates_at_top_level_parameter_boundaries() {
        let signature = "void detail::decode_blocks<…>(std::span<q5_1::block const>, std::span<float>, q5_1::copy(std::span<q5_1::block const>, std::span<float>)::'lambda'(q5_1::block const&, std::span<float, 32>))";
        let shortened =
            "void detail::decode_blocks<…>(std::span<q5_1::block const>, std::span<float>, [...])";
        assert_eq!(
            abbreviate_parameters(signature, shortened.width()),
            shortened
        );
        assert_eq!(
            abbreviate_parameters(signature, signature.width()),
            signature
        );

        for (signature, shortened) in [
            (
                "decltype(auto) Owner::operator()(std::pair<int, char>, char const*, VeryLongType) const",
                "decltype(auto) Owner::operator()(std::pair<int, char>, [...]) const",
            ),
            (
                "bool Owner::operator<(VeryLongType, EvenLongerType) const",
                "bool Owner::operator<([...]) const",
            ),
            (
                "read(型, other_very_long_parameter)",
                "read(型, [...])",
            ),
        ] {
            assert_eq!(
                abbreviate_parameters(signature, shortened.width()),
                shortened
            );
        }
        assert_eq!(abbreviate_parameters("long_関数_name(Type)", 7), "long_…");
    }

    #[test]
    fn library_filter_uses_the_function_owner() {
        for signature in [
            "std::format_error::~format_error()",
            "std::to_chars_result std::__detail::__to_chars_16<unsigned int>(char*, char*, unsigned int)",
            "std::to_chars(char*, char*, int)",
            "decltype(auto) std::basic_format_arg<std::__format::_Context>::_M_visit<int>(int&&)",
            "non-virtual thunk to std::__1::basic_ostringstream<char>::~basic_ostringstream()",
            "__gnu_cxx::__normal_iterator<char*, std::string>::operator<(int) const",
            "std::__1::function<void ()>::operator()() const",
            "std::__1::basic_ios<char>::operator bool() const",
            "std::vformat[abi:cxx11](std::string_view, std::format_args)",
        ] {
            assert!(is_library(signature), "{signature}");
        }

        for signature in [
            "m4::decode(std::span<float const>)",
            "std::span<int> project::decode<int>(int)",
            "std::__1::string project::(anonymous namespace)::name()",
            "std::to_chars_result to_chars_wrapper(int)",
            "decltype(std::declval<int>()) project::f()",
            "project::value::operator std::string() const",
            "project::value::operator<(std::string_view) const",
            "void consume<std::span<int>>(std::span<int>)",
            "app::std::print()",
        ] {
            assert!(!is_library(signature), "{signature}");
        }
    }

    #[test]
    fn removes_confirmed_namespaces_and_keeps_type_qualifiers() {
        let namespaces = Namespaces::parse(
            "0x0: DW_TAG_compile_unit\n DW_AT_language (DW_LANG_C_plus_plus_14)\n\
             0x1:   DW_TAG_namespace\n DW_AT_name (\"m4\")\n\
             0x2:     DW_TAG_namespace\n DW_AT_name (\"detail\")\n\
             0x21:     DW_TAG_structure_type\n DW_AT_name (\"datatype\")\n\
             0x3:   DW_TAG_namespace\n DW_AT_name (\"app\")\n\
             0x4:   DW_TAG_namespace\n DW_AT_name (\"project\")\n\
             0x5:   DW_TAG_namespace\n DW_AT_name (\"std\")\n",
        );
        for (signature, label) in [
            (
                "void m4::detail::(anonymous namespace)::store_block<app::f16>(m4::datatype::q2_k::block*, std::span<app::f16 const, 64>)",
                "void store_block<f16>(datatype::q2_k::block*, std::span<f16 const, 64>)",
            ),
            (
                "project::Result<project::T> app::Array<int>::get<app::T>(std::__1::vector<app::T>::iterator::value_type, __gnu_cxx::slist<app::T>, app::Mode::Fast)",
                "project::Result<T> Array<int>::get<T>(std::__1::vector<T>::iterator::value_type, __gnu_cxx::slist<T>, Mode::Fast)",
            ),
            (
                "app::Text::operator std::string() const",
                "Text::operator std::string() const",
            ),
            (
                "std::ostream& app::operator<<(std::ostream&, app::Text const&)",
                "std::ostream& operator<<(std::ostream&, Text const&)",
            ),
            (
                "app::Box<int>::operator()(app::T const&) const",
                "Box<int>::operator()(T const&) const",
            ),
            (
                "void app::scan<app::Text{\"app::unchanged\"}>(app::T)",
                "void scan<Text{\"app::unchanged\"}>(T)",
            ),
            (
                "app::copy(std::span<app::A>)::'lambda'(app::A*, long long)::_FUN(app::A*, long long)",
                "copy::lambda(A*, long long)",
            ),
        ] {
            assert_eq!(
                compact_scoped(signature, &namespaces, 0).0,
                label,
                "{signature}"
            );
        }
    }

    #[test]
    fn unclassified_scopes_keep_the_innermost_qualifier_in_names_and_types() {
        let namespaces = Namespaces::default();
        for (datatype, output_type, display_type) in [
            ("q3_k", "_Float16", "float16_t"),
            ("q3_k", "__bf16", "bfloat16_t"),
            ("q6_k", "_Float16", "float16_t"),
            ("q6_k", "__bf16", "bfloat16_t"),
        ] {
            let signature = format!(
                "m4::datatype::{datatype}::copy(std::span<m4::datatype::{datatype}::block const>, std::span<{output_type}>)"
            );
            let label = format!(
                "{datatype}::copy(std::span<{datatype}::block const>, std::span<{display_type}>)"
            );
            assert_eq!(compact_scoped(&signature, &namespaces, 0), (label, true));
        }
        assert_eq!(
            compact_scoped("project::detail::Record::~Record()", &namespaces, 0),
            ("Record::~Record()".to_owned(), true)
        );
    }

    #[test]
    fn to_chars_labels_keep_the_radix_and_integer_overload() {
        for (radix, integer) in [
            (16, "unsigned int"),
            (10, "unsigned int"),
            (8, "unsigned int"),
            (16, "unsigned long"),
        ] {
            let full = format!("std::to_chars_result std::__detail::__to_chars_{radix}<{integer}>(char*, char*, {integer})");
            let display = format!("std::to_chars_{radix}(char*, char*, {integer})");
            assert_eq!(compact(&full).as_deref(), Some(display.as_str()));
        }
    }

    #[test]
    fn format_labels_omit_narrow_defaults_and_keep_distinguishing_arguments() {
        for (function, display) in [
            (
                "std::format_context::iterator std::format::__write_escaped<char, std::format_context::iterator>(std::format_context::iterator, std::string_view, std::format::_Term_char)",
                "std::format::write_escaped(std::format_context::iterator, std::string_view, std::format::Term_char)",
            ),
            (
                "std::format_context::iterator std::format::__formatter_fp<char>::format<double, std::format_context::iterator>(double, std::format_context&) const",
                "std::format::formatter_fp::format(double) const",
            ),
            (
                "std::format_context::iterator std::format::__formatter_str<char>::_M_format_escaped<std::format_context::iterator>(std::string_view, std::format_context&) const",
                "std::format::formatter_str::format_escaped(std::string_view) const",
            ),
            (
                "std::format::__formatter_ptr<char>::parse(std::format_parse_context&, std::format::_Pres_type)",
                "std::format::formatter_ptr::parse(std::format::Pres_type)",
            ),
            (
                "std::format::__formatter_fp<char>::_M_localize[abi:cxx11](std::string_view, char, std::locale const&) const (.isra.0)",
                "std::format::formatter_fp::localize[abi:cxx11](std::string_view, char, std::locale const&) const (.isra.0)",
            ),
            (
                "void std::format::_Arg_value<std::format_context>::handle::_S_format<m4::datatype const>(std::format_parse_context&, std::format_context&, void const*)",
                "std::format::Arg_value::handle::format<m4::datatype const>(void const*)",
            ),
            (
                "std::format_context::iterator std::format::__do_vformat_to<char, 1u>(std::format_context::iterator, std::string_view, std::format_context&)",
                "std::format::do_vformat_to<1>(std::format_context::iterator, std::string_view)",
            ),
            (
                "decltype(auto) std::basic_format_arg<std::format_context>::_M_visit<…>(auto&&, std::format::_Arg_t)",
                "std::basic_format_arg::visit<…>(auto&&, std::format::Arg_t)",
            ),
            (
                "std::format::_Formatting_scanner<std::format_context::iterator, char>::_M_format_arg(unsigned long)",
                "std::format::Formatting_scanner::format_arg(unsigned long)",
            ),
            (
                "char* std::__add_grouping<char>(char*, char, char const*, unsigned long, char const*, char const*)",
                "std::add_grouping(char*, char, char const*, unsigned long, char const*, char const*)",
            ),
            (
                "std::format::__formatter_str<wchar_t>::format(std::wstring_view, std::wformat_context&) const",
                "std::format::formatter_str<wchar_t>::format(std::wstring_view, std::wformat_context&) const",
            ),
            (
                "std::format::__formatter_str<char>::_M_visit(std::pair<char, std::format_context&>, std::format_context&)",
                "std::format::formatter_str::visit(std::pair<char, std::format_context&>)",
            ),
        ] {
            assert_eq!(compact(function).as_deref(), Some(display), "{function}");
        }
    }

    #[test]
    fn using_aliases_and_removing_anonymous_namespaces_applies_at_any_scope() {
        assert_eq!(
            compact("std::__format::_Seq_sink<std::__cxx11::basic_string<char, std::char_traits<char>, std::allocator<char>>>::_M_overflow()").as_deref(),
            Some("std::format::_Seq_sink<std::string>::overflow()")
        );
        assert_eq!(
            compact("example::(anonymous namespace)::f(std::basic_format_args<std::basic_format_context<std::__format::_Sink_iter<char>, char>>)").as_deref(),
            Some("example::f(std::format_args)")
        );
        assert_eq!(
            compact("(anonymous namespace)::f(std::basic_format_parse_context<char>&)").as_deref(),
            Some("f(std::format_parse_context&)")
        );
    }

    #[test]
    fn compresses_lambda_adapters_and_large_template_lists() {
        assert_eq!(
            compact("m4::datatype::iq1_s::copy(std::span<float const>, std::span<m4::datatype::iq1_s::block>)::'lambda'(float const*, void*, long long)::_FUN(float const*, void*, long long)").as_deref(),
            Some("m4::datatype::iq1_s::copy::lambda(float const*, void*, long long)")
        );
        let types = "example::datatype".repeat(12);
        assert_eq!(
            compact(&format!("auto example::list<{types}>::visit(Fn&&)")).as_deref(),
            Some("auto example::list<…>::visit(Fn&&)")
        );
        assert_eq!(
            compact(&format!(
                "example::fit<q3_k, policy{{4, {types}}}>(float32x4x4_t)"
            ))
            .as_deref(),
            Some("example::fit<q3_k, …>(float32x4x4_t)")
        );
    }
}
