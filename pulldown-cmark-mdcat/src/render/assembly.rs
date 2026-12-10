use std::{
    io::{Result, Write},
    ops::Range,
    sync::LazyLock,
};

use anstyle::Style;
use regex::Regex;
use syntect::parsing::Scope;

use super::{
    highlighting::{highlighter, highlighter_for, rgb_style, solarized_to_ansi},
    write::{write_indent, write_styled},
};
use crate::{theme::CombineStyle, Settings};

static TOKENS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?x)
          ^[\x20\t]*(?P<address>(?:0x)?[[:xdigit:]]+:)
                 (?:[\x20\t]+(?P<mnemonic>[[:alpha:]_.][[:alnum:]_.]*))?
        | (?P<comment>;.*|//.*|\#\#.*|[\#@][\x20\t].*)
        | (?P<string>"(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*')
        | (?P<register>%[[:alnum:]_]+|(?-u:\b)(?i-u:
            [xwvrbhsdqzp][0-9]+(?:\.[0-9]*[bhsdq])?|sp|wsp|lr|fp|pc|xzr|wzr|ffr
          )(?-u:\b))
        | (?P<number>(?:[\#$][-+]?|[-+]?(?-u:\b))
            (?:0[xX][[:xdigit:]]+|[0-9]+(?:\.[0-9]+)?(?:[eE][-+]?[0-9]+)?)(?-u:\b))
        "#,
    )
    .expect("valid assembly token patterns")
});

const TOKEN_SCOPES: [(&str, &str); 6] = [
    ("address", "meta.address.assembly"),
    ("mnemonic", "keyword.control.assembly"),
    ("register", "variable.other.register.assembly"),
    ("number", "constant.numeric.assembly"),
    ("string", "string.quoted.assembly"),
    ("comment", "comment.line.assembly"),
];

static SCOPES: LazyLock<[Scope; TOKEN_SCOPES.len()]> =
    LazyLock::new(|| TOKEN_SCOPES.map(|(_, scope)| Scope::new(scope).expect("valid syntax scope")));

fn palette(settings: &Settings<'_>, base: Style) -> [Style; TOKEN_SCOPES.len()] {
    let configured = settings.syntax_theme.as_ref().map(highlighter_for);
    let colors = configured.as_ref().unwrap_or_else(|| highlighter());
    std::array::from_fn(|index| {
        let syntax = colors.style_for_stack(&[SCOPES[index]]);
        let style = if configured.is_some() {
            rgb_style(syntax)
        } else {
            solarized_to_ansi(syntax)
        };
        let style = match TOKEN_SCOPES[index].0 {
            "address" | "comment" => style.dimmed(),
            "mnemonic" => style.bold(),
            _ => style,
        };
        style.on_top_of(&base)
    })
}

fn spans<'a>(
    line: &'a str,
    styles: &'a [Style; TOKEN_SCOPES.len()],
) -> impl Iterator<Item = (Range<usize>, Style)> + 'a {
    TOKENS.captures_iter(line).flat_map(move |capture| {
        TOKEN_SCOPES
            .iter()
            .zip(styles)
            .filter_map(move |((name, _), style)| {
                capture.name(name).map(|token| (token.range(), *style))
            })
    })
}

pub(super) fn write_wrapped<W: Write>(
    writer: &mut W,
    settings: &Settings<'_>,
    text: &str,
    options: &textwrap::Options<'_>,
    indent: u16,
    prefix: &str,
    base: Style,
) -> Result<()> {
    let capabilities = &settings.terminal_capabilities;
    let styles = palette(settings, base);
    for line in text.lines() {
        let mut spans = spans(line, &styles).peekable();
        let mut offset = 0;
        // Wrap the text before adding styles so colors cannot change word boundaries.
        for row in textwrap::wrap(line, options) {
            // These wrapping options only split the source and drop spaces at breaks.
            let start = offset
                + line[offset..]
                    .find(row.as_ref())
                    .expect("wrapped source slice");
            let end = start + row.len();
            let mut cursor = start;
            write_indent(writer, indent)?;
            while let Some((span, style)) = spans.peek() {
                if span.end <= cursor {
                    spans.next();
                    continue;
                }
                if span.start >= end {
                    break;
                }
                if cursor < span.start {
                    write_styled(writer, capabilities, &base, &line[cursor..span.start])?;
                }
                let limit = span.end.min(end);
                write_styled(
                    writer,
                    capabilities,
                    style,
                    &line[cursor.max(span.start)..limit],
                )?;
                cursor = limit;
                if cursor == end {
                    break;
                }
                spans.next();
            }
            write_styled(writer, capabilities, &base, &line[cursor..end])?;
            writeln!(writer)?;
            write!(writer, "{prefix}")?;
            write_indent(writer, indent)?;
            offset = end;
        }
    }
    Ok(())
}
