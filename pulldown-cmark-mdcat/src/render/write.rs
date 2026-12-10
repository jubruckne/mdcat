// Copyright 2020 Sebastian Wiesner <sebastian@swsnr.de>

// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at http://mozilla.org/MPL/2.0/.

use std::cmp::{max, min};
use std::io::{Result, Write};
use std::iter::zip;

use anstyle::{AnsiColor, Color, Style};
use pulldown_cmark::{Alignment, CodeBlockKind, HeadingLevel};
use syntect::highlighting::HighlightState;
use syntect::parsing::{ParseState, ScopeStack};
use textwrap::core::{display_width, Word};
use url::Url;

use super::quote_line_prefix;
use textwrap::WordSeparator;

use crate::references::*;
use crate::render::data::{
    CurrentLine, CurrentTable, LinkReferenceDefinition, TableCell, TableFragment,
};
use crate::render::highlighting::highlighter;
use crate::render::state::*;
use crate::terminal::capabilities::{StyleCapability, TerminalCapabilities};
use crate::terminal::osc::{clear_link, set_link_url};
use crate::terminal::TerminalSize;
use crate::theme::CombineStyle;
use crate::Theme;
use crate::{Environment, Settings};

pub(super) const DISASSEMBLY_FENCE: &str = "mdcat-disassembly";

pub fn write_indent<W: Write>(writer: &mut W, level: u16) -> Result<()> {
    write!(writer, "{}", " ".repeat(level as usize))
}

pub fn write_styled<W: Write, S: AsRef<str>>(
    writer: &mut W,
    capabilities: &TerminalCapabilities,
    style: &Style,
    text: S,
) -> Result<()> {
    match capabilities.style {
        None => write!(writer, "{}", text.as_ref()),
        Some(StyleCapability::Ansi) => write!(
            writer,
            "{}{}{}",
            style.render(),
            text.as_ref(),
            style.render_reset()
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn write_remaining_lines<W: Write>(
    writer: &mut W,
    capabilities: &TerminalCapabilities,
    style: &Style,
    indent: u16,
    mut buffer: String,
    next_lines: &[&[Word]],
    last_line: &[Word],
    line_prefix: &str,
) -> Result<CurrentLine> {
    // Finish the previous line
    writeln!(writer)?;
    write!(writer, "{}", line_prefix)?;
    write_indent(writer, indent)?;
    // Now write all lines up to the last
    for line in next_lines {
        match line.split_last() {
            None => {
                // The line was empty, so there's nothing to do anymore.
            }
            Some((last, heads)) => {
                for word in heads {
                    buffer.push_str(word.word);
                    buffer.push_str(word.whitespace);
                }
                buffer.push_str(last.word);
                write_styled(writer, capabilities, style, &buffer)?;
                writeln!(writer)?;
                write!(writer, "{}", line_prefix)?;
                write_indent(writer, indent)?;
                buffer.clear();
            }
        };
    }

    // Now write the last line and keep track of its width
    match last_line.split_last() {
        None => {
            // The line was empty, so there's nothing to do anymore.
            Ok(CurrentLine::empty())
        }
        Some((last, heads)) => {
            for word in heads {
                buffer.push_str(word.word);
                buffer.push_str(word.whitespace);
            }
            buffer.push_str(last.word);
            write_styled(writer, capabilities, style, &buffer)?;
            Ok(CurrentLine {
                length: textwrap::core::display_width(&buffer) as u16,
                trailing_space: Some(last.whitespace.to_owned()),
            })
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn write_styled_and_wrapped<W: Write, S: AsRef<str>>(
    writer: &mut W,
    capabilities: &TerminalCapabilities,
    style: &Style,
    max_width: u16,
    indent: u16,
    current_line: CurrentLine,
    text: S,
    line_prefix: &str,
    prefix_cols: u16,
) -> Result<CurrentLine> {
    let max_width = max_width.saturating_sub(prefix_cols);
    let words = WordSeparator::UnicodeBreakProperties
        .find_words(text.as_ref())
        .collect::<Vec<_>>();
    match words.first() {
        // There were no words in the text so we just do nothing.
        None => Ok(current_line),
        Some(first_word) => {
            let current_width = current_line.length
                + indent
                + current_line
                    .trailing_space
                    .as_ref()
                    .map_or(0, |s| display_width(s.as_ref()) as u16);

            // If the current line is not empty and we can't even add the first first word of the text to it
            // then lets finish the line and start over.  If the current line is empty the word simply doesn't
            // fit into the terminal size so we must print it anyway.
            if 0 < current_line.length
                && max_width < current_width + display_width(first_word) as u16
            {
                writeln!(writer)?;
                write!(writer, "{}", line_prefix)?;
                write_indent(writer, indent)?;
                return write_styled_and_wrapped(
                    writer,
                    capabilities,
                    style,
                    max_width + prefix_cols,
                    indent,
                    CurrentLine::empty(),
                    text,
                    line_prefix,
                    prefix_cols,
                );
            }

            let widths = [
                // For the first line we need to subtract the length of the current line, and
                // the trailing space we need to add if we add more words to this line
                (max_width - current_width.min(max_width)) as f64,
                // For remaining lines we only need to account for the indent
                max_width.saturating_sub(indent) as f64,
            ];
            let lines = textwrap::wrap_algorithms::wrap_first_fit(&words, &widths);
            match lines.split_first() {
                None => {
                    // there was nothing to wrap so we continue as before
                    Ok(current_line)
                }
                Some((first_line, tails)) => {
                    let mut buffer = String::with_capacity(max_width as usize);

                    // Finish the current line
                    let new_current_line = match first_line.split_last() {
                        None => {
                            // The first line was empty, so there's nothing to do anymore.
                            current_line
                        }
                        Some((last, heads)) => {
                            if let Some(s) = current_line.trailing_space {
                                buffer.push_str(&s);
                            }
                            for word in heads {
                                buffer.push_str(word.word);
                                buffer.push_str(word.whitespace);
                            }
                            buffer.push_str(last.word);
                            let length =
                                current_line.length + textwrap::core::display_width(&buffer) as u16;
                            write_styled(writer, capabilities, style, &buffer)?;
                            buffer.clear();
                            CurrentLine {
                                length,
                                trailing_space: Some(last.whitespace.to_owned()),
                            }
                        }
                    };

                    // Now write the rest of the lines
                    match tails.split_last() {
                        None => {
                            // There are no more lines and we're done here.
                            //
                            // We arrive here when the text fragment we wrapped above was
                            // shorter than the max length of the current line, i.e. we're
                            // still continuing with the current line.
                            Ok(new_current_line)
                        }
                        Some((last_line, next_lines)) => write_remaining_lines(
                            writer,
                            capabilities,
                            style,
                            indent,
                            buffer,
                            next_lines,
                            last_line,
                            line_prefix,
                        ),
                    }
                }
            }
        }
    }
}

pub fn write_rule<W: Write>(
    writer: &mut W,
    capabilities: &TerminalCapabilities,
    theme: &Theme,
    length: u16,
) -> std::io::Result<()> {
    let rule = "\u{2550}".repeat(length as usize);
    write_styled(
        writer,
        capabilities,
        &Style::new().fg_color(Some(theme.rule_color)),
        rule,
    )
}

pub fn write_code_block_border<W: Write>(
    writer: &mut W,
    _theme: &Theme,
    _capabilities: &TerminalCapabilities,
    _terminal_size: &TerminalSize,
) -> std::io::Result<()> {
    writeln!(writer)
}

pub fn write_link_refs<W: Write>(
    writer: &mut W,
    environment: &Environment,
    capabilities: &TerminalCapabilities,
    links: Vec<LinkReferenceDefinition>,
) -> Result<()> {
    if !links.is_empty() {
        writeln!(writer)?;
        for link in links {
            write_styled(
                writer,
                capabilities,
                &link.style,
                format!("[{}]: ", link.index),
            )?;

            // If we can resolve the link try to write it as inline link to make the URL
            // clickable.  This mostly helps images inside inline links which we had to write as
            // reference links because we can't nest inline links.
            if let Some(url) = environment.resolve_reference(&link.target) {
                match &capabilities.style {
                    Some(StyleCapability::Ansi) => {
                        set_link_url(writer, url, &environment.hostname)?;
                        write_styled(writer, capabilities, &link.style, link.target)?;
                        clear_link(writer)?;
                    }
                    None => write_styled(writer, capabilities, &link.style, link.target)?,
                };
            } else {
                write_styled(writer, capabilities, &link.style, link.target)?;
            }

            if !link.title.is_empty() {
                write_styled(
                    writer,
                    capabilities,
                    &link.style,
                    format!(" {}", link.title),
                )?;
            }
            writeln!(writer)?;
        }
    };
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn write_start_code_block<W: Write>(
    writer: &mut W,
    settings: &Settings,
    indent: u16,
    style: Style,
    quote_depth: u16,
    border_style: Option<Style>,
    // Whether the current line still needs ending. A caller that has just
    // written a margin line of its own has ended it already, and a second
    // newline here would leave a blank line with no quote prefix on it.
    end_current_line: bool,
    block_kind: CodeBlockKind<'_>,
) -> Result<StackedState> {
    if end_current_line {
        writeln!(writer)?;
    }
    let (prefix, _) = quote_line_prefix(
        &settings.terminal_capabilities,
        &settings.theme,
        quote_depth,
        border_style,
    );
    write!(writer, "{}", prefix)?;
    // And start the indent for the contents of the block
    write_indent(writer, indent)?;

    let kind = match &block_kind {
        CodeBlockKind::Fenced(name) if name.as_ref() == "mdcat-wrap" => LiteralBlockKind::Wrapped,
        CodeBlockKind::Fenced(name) if name.as_ref() == DISASSEMBLY_FENCE => {
            LiteralBlockKind::Disassembly
        }
        _ => LiteralBlockKind::Verbatim,
    };
    let literal_style = if kind == LiteralBlockKind::Disassembly {
        style
    } else {
        settings.theme.code_style.on_top_of(&style)
    };
    match (&settings.terminal_capabilities.style, block_kind) {
        (_, CodeBlockKind::Fenced(name)) if name.eq_ignore_ascii_case("mermaid") => {
            Ok(MermaidBlockAttrs {
                indent,
                source: String::new(),
                quote_depth,
                border_style,
            }
            .into())
        }
        (Some(StyleCapability::Ansi), CodeBlockKind::Fenced(name))
            if !name.is_empty() && kind == LiteralBlockKind::Verbatim =>
        {
            match settings.syntax_set.find_syntax_by_token(&name) {
                None => Ok(LiteralBlockAttrs {
                    indent,
                    kind,
                    style: literal_style,
                    quote_depth,
                    border_style,
                }
                .into()),
                Some(syntax) => {
                    let parse_state = ParseState::new(syntax);
                    let highlight_state = HighlightState::new(highlighter(), ScopeStack::new());
                    Ok(HighlightBlockAttrs {
                        indent,
                        highlight_state,
                        parse_state,
                        quote_depth,
                        border_style,
                    }
                    .into())
                }
            }
        }
        (_, _) => Ok(LiteralBlockAttrs {
            indent,
            kind,
            style: literal_style,
            quote_depth,
            border_style,
        }
        .into()),
    }
}

pub fn write_start_heading<W: Write>(
    writer: &mut W,
    capabilities: &TerminalCapabilities,
    theme: &Theme,
    context_style: Style,
    level: HeadingLevel,
) -> Result<StackedState> {
    let level_style = match level {
        HeadingLevel::H1 => {
            writeln!(writer)?;
            if theme.h1_rule {
                theme.h1_text_style.bg_color(None)
            } else {
                write_styled(writer, capabilities, &theme.h1_prefix_style, " ")?;
                theme.h1_text_style
            }
        }
        HeadingLevel::H2 => {
            let s = theme.h2_style.on_top_of(&context_style);
            write_styled(writer, capabilities, &s, &theme.h2_marker)?;
            s
        }
        HeadingLevel::H3 => {
            let s = theme.h3_style.on_top_of(&context_style);
            write_styled(writer, capabilities, &s, &theme.h3_marker)?;
            s
        }
        HeadingLevel::H4 => {
            let s = theme.h4_style.on_top_of(&context_style);
            write_styled(writer, capabilities, &s, &theme.h4_marker)?;
            s
        }
        HeadingLevel::H5 => {
            let s = theme.h5_style.on_top_of(&context_style);
            write_styled(writer, capabilities, &s, &theme.h5_marker)?;
            s
        }
        HeadingLevel::H6 => {
            let s = theme.h6_style.on_top_of(&context_style);
            write_styled(writer, capabilities, &s, &theme.h6_marker)?;
            s
        }
    };

    // Headlines never wrap, so indent doesn't matter
    Ok(StackedState::Inline(
        InlineState::InlineBlock,
        InlineAttrs {
            style: level_style,
            indent: 0,
            quote_depth: 0,
            border_style: None,
        },
    ))
}

/// Compute, per column, its natural (unwrapped) width and the width of its
/// single longest word (the narrowest a column can get without forcibly
/// breaking a word apart).
fn column_metrics(table: &CurrentTable) -> Option<(Vec<usize>, Vec<usize>)> {
    let first_row = table.head.as_ref().or(table.rows.first())?;
    let mut natural_widths = vec![0; first_row.cells.len()];
    let mut min_word_widths = vec![0; first_row.cells.len()];
    let rows = table.head.iter().chain(table.rows.as_slice());
    for row in rows {
        let natural = row.cells.iter().map(|cell| cell.text_width());
        natural_widths = zip(&natural_widths, natural)
            .map(|(&a, b)| max(a, b))
            .collect();
        let longest_word = row.cells.iter().map(cell_longest_word_width);
        min_word_widths = zip(&min_word_widths, longest_word)
            .map(|(&a, b)| max(a, b))
            .collect();
    }
    Some((natural_widths, min_word_widths))
}

fn line_longest_word_width(line: &[TableFragment<'_>]) -> usize {
    let mut full_text = String::new();
    for (_, text, _) in line {
        full_text.push_str(text.as_ref());
    }
    WordSeparator::UnicodeBreakProperties
        .find_words(&full_text)
        .map(|w| display_width(w.word))
        .max()
        .unwrap_or(0)
}

fn cell_longest_word_width(cell: &TableCell<'_>) -> usize {
    cell.lines
        .iter()
        .map(|line| line_longest_word_width(line))
        .max()
        .unwrap_or(0)
}

/// Distribute `available_width` among columns whose natural (unwrapped)
/// widths are `natural_widths`.
///
/// If the natural widths already fit, they're returned unchanged so that
/// tables which fit on screen keep rendering exactly as before. Otherwise
/// width is distributed proportionally to each column's natural width,
/// shrinking columns as needed so the table fits the terminal and long cell
/// content wraps instead of overflowing. Columns are shrunk no further than
/// their `min_widths` (typically the column's longest word) where possible,
/// so wrapping doesn't needlessly break words apart in a narrow column while
/// a wide neighbour still has wrappable slack.
fn distribute_column_widths(
    natural_widths: &[usize],
    min_widths: &[usize],
    available_width: usize,
) -> Vec<usize> {
    let n = natural_widths.len();
    if n == 0 {
        return Vec::new();
    }
    let natural_total: usize = natural_widths.iter().sum();
    if natural_total <= available_width {
        return natural_widths.to_vec();
    }

    let floors: Vec<usize> = zip(natural_widths, min_widths)
        .map(|(&w, &min_w)| min_w.clamp(0, w).max(if w > 0 { 1 } else { 0 }))
        .collect();

    let mut widths: Vec<usize> = zip(natural_widths, &floors)
        .map(|(&w, &floor)| {
            let share = (available_width as f64 * w as f64 / natural_total as f64).floor() as usize;
            share.clamp(floor, w)
        })
        .collect();

    // Flooring each share may leave the total short of `available_width`;
    // hand out the remainder, one column at a time, to columns that still
    // want more (i.e. haven't reached their natural width yet).
    let mut total: usize = widths.iter().sum();
    let mut idx = 0;
    while total < available_width && widths.iter().zip(natural_widths).any(|(w, n)| w < n) {
        if widths[idx] < natural_widths[idx] {
            widths[idx] += 1;
            total += 1;
        }
        idx = (idx + 1) % n;
    }

    // If even the per-column floors don't fit (very narrow terminal, many
    // columns), shrink the widest columns down towards 1 as a last resort,
    // preferring columns that are still above their own floor.
    while total > available_width {
        let candidate = widths
            .iter()
            .enumerate()
            .filter(|&(i, &w)| w > floors[i])
            .max_by_key(|&(_, &w)| w)
            .or_else(|| widths.iter().enumerate().max_by_key(|&(_, &w)| w));
        let Some((idx, &w)) = candidate else {
            break;
        };
        if w <= 1 {
            break;
        }
        widths[idx] -= 1;
        total -= 1;
    }

    widths
}

fn write_table_prefix<W: Write>(writer: &mut W, indent: u16, line_prefix: &str) -> Result<()> {
    write_indent(writer, indent)?;
    write!(writer, "{line_prefix}")
}

fn write_table_rule<W: Write>(
    writer: &mut W,
    capabilities: &TerminalCapabilities,
    indent: u16,
    line_prefix: &str,
    length: u16,
) -> Result<()> {
    write_table_prefix(writer, indent, line_prefix)?;
    let rule = "\u{2500}".repeat(length.into());
    write_styled(writer, capabilities, &Style::new(), rule)?;
    writeln!(writer)
}

/// One output run with a shared style and hyperlink destination.
#[derive(Debug, Clone)]
struct TableRun {
    style: Style,
    text: String,
    link: Option<Url>,
}

fn push_run(runs: &mut Vec<TableRun>, style: Style, link: &Option<Url>, text: &str) {
    if text.is_empty() {
        return;
    }
    match runs.last_mut() {
        Some(run) if run.style == style && run.link == *link => run.text.push_str(text),
        _ => runs.push(TableRun {
            style,
            text: text.to_owned(),
            link: link.clone(),
        }),
    }
}

/// Wrap using visible text widths, then restore exact style and link boundaries.
/// A word may contain several adjacent links, so its first byte is not enough.
fn wrap_cell_line(line: &[TableFragment<'_>], width: usize) -> Vec<Vec<TableRun>> {
    let mut full_text = String::new();
    let mut spans = Vec::new();
    for (style, text, link) in line {
        let start = full_text.len();
        full_text.push_str(text.as_ref());
        spans.push((start..full_text.len(), *style, link));
    }
    let words: Vec<Word<'_>> = WordSeparator::UnicodeBreakProperties
        .find_words(&full_text)
        .flat_map(|word| word.break_apart(width.max(1)).collect::<Vec<_>>())
        .collect();
    if words.is_empty() {
        return vec![Vec::new()];
    }
    let append = |runs: &mut Vec<TableRun>, text: &str| {
        if text.is_empty() {
            return;
        }
        let start = text.as_ptr() as usize - full_text.as_ptr() as usize;
        let end = start + text.len();
        for (range, style, link) in &spans {
            let left = start.max(range.start);
            let right = end.min(range.end);
            if left < right {
                push_run(runs, *style, link, &full_text[left..right]);
            }
        }
    };
    textwrap::wrap_algorithms::wrap_first_fit(&words, &[width as f64])
        .into_iter()
        .map(|words| {
            let mut runs = Vec::new();
            if let Some((last, heads)) = words.split_last() {
                for word in heads {
                    append(&mut runs, word.word);
                    append(&mut runs, word.whitespace);
                }
                append(&mut runs, last.word);
            }
            runs
        })
        .collect()
}

/// Word-wrap every explicit line of `cell` to `width` columns.
fn wrap_cell(cell: TableCell<'_>, width: usize) -> Vec<Vec<TableRun>> {
    cell.lines
        .iter()
        .flat_map(|line| wrap_cell_line(line, width))
        .collect()
}

fn line_text_width(line: &[TableRun]) -> usize {
    line.iter().map(|run| display_width(&run.text)).sum()
}

struct TableOutput<'a> {
    capabilities: &'a TerminalCapabilities,
    hostname: &'a str,
}

fn write_table_runs<W: Write>(
    writer: &mut W,
    output: &TableOutput<'_>,
    line: &[TableRun],
) -> Result<()> {
    let mut active = None;
    for run in line {
        let link = run
            .link
            .as_ref()
            .filter(|_| output.capabilities.style.is_some());
        if link != active {
            if active.is_some() {
                clear_link(writer)?;
            }
            if let Some(url) = link {
                set_link_url(writer, url.clone(), output.hostname)?;
            }
            active = link;
        }
        write_styled(writer, output.capabilities, &run.style, &run.text)?;
    }
    if active.is_some() {
        clear_link(writer)?;
    }
    Ok(())
}

fn write_table_cell_line<W: Write>(
    writer: &mut W,
    output: &TableOutput<'_>,
    line: &[TableRun],
    width: usize,
    alignment: Alignment,
) -> Result<()> {
    let text_width = line_text_width(line);
    let padding = width.saturating_sub(text_width);
    match alignment {
        Alignment::Right => {
            write!(writer, " {:>padding$}", "")?;
            write_table_runs(writer, output, line)?;
            write!(writer, " ")?;
        }
        Alignment::Center => {
            let left = padding / 2;
            let right = padding - left;
            write!(writer, " {:>left$}", "")?;
            write_table_runs(writer, output, line)?;
            write!(writer, "{:>right$} ", "")?;
        }
        _ => {
            write!(writer, " ")?;
            write_table_runs(writer, output, line)?;
            write!(writer, "{:>padding$} ", "")?;
        }
    }
    Ok(())
}

/// Write one output row (which may span several terminal lines, if any
/// cell wrapped) for a table row's cells, already wrapped to their column
/// widths.
fn write_table_row<W: Write>(
    writer: &mut W,
    output: &TableOutput<'_>,
    indent: u16,
    line_prefix: &str,
    wrapped_cells: &[Vec<Vec<TableRun>>],
    widths: &[usize],
    alignments: &[Alignment],
) -> Result<()> {
    let height = wrapped_cells
        .iter()
        .map(|c| c.len())
        .max()
        .unwrap_or(1)
        .max(1);
    let empty_line: Vec<TableRun> = Vec::new();
    for line_idx in 0..height {
        write_table_prefix(writer, indent, line_prefix)?;
        if output.capabilities.style.is_some() {
            write!(writer, "\x1b]777;mdcat-table-row;{line_idx}\x1b\\")?;
            let widths = widths
                .iter()
                .map(usize::to_string)
                .collect::<Vec<_>>()
                .join(",");
            write!(writer, "\x1b]777;mdcat-table;{widths}\x1b\\")?;
        }
        for ((cell, &width), &alignment) in zip(zip(wrapped_cells, widths), alignments) {
            let line = cell.get(line_idx).unwrap_or(&empty_line);
            write_table_cell_line(writer, output, line, width, alignment)?;
        }
        writeln!(writer)?;
    }
    Ok(())
}

pub fn write_table<W: Write>(
    writer: &mut W,
    settings: &Settings,
    hostname: &str,
    indent: u16,
    line_prefix: &str,
    prefix_cols: u16,
    table: CurrentTable,
) -> Result<()> {
    let capabilities = &settings.terminal_capabilities;
    let terminal_size = &settings.terminal_size;
    let output = TableOutput {
        capabilities,
        hostname,
    };
    if let Some((natural_widths, min_word_widths)) = column_metrics(&table) {
        let n = natural_widths.len();
        let overhead = 2 * n;
        let available_width = (terminal_size.columns as usize)
            .saturating_sub(indent as usize)
            .saturating_sub(prefix_cols as usize)
            .saturating_sub(overhead);
        let widths = distribute_column_widths(&natural_widths, &min_word_widths, available_width);
        let total_width: usize = widths.iter().sum();
        let rule_length = min(
            (total_width + overhead).try_into().unwrap_or(u16::MAX),
            terminal_size
                .columns
                .saturating_sub(indent)
                .saturating_sub(prefix_cols),
        );
        write_table_rule(writer, capabilities, indent, line_prefix, rule_length)?;

        if let Some(head) = table.head {
            let wrapped_cells: Vec<_> = zip(head.cells, &widths)
                .map(|(cell, &width)| wrap_cell(cell, width))
                .collect();
            write_table_row(
                writer,
                &output,
                indent,
                line_prefix,
                &wrapped_cells,
                &widths,
                &table.alignments,
            )?;
            write_table_rule(writer, capabilities, indent, line_prefix, rule_length)?;
        }

        let mut previous_multiline = false;
        for (row_index, row) in table.rows.into_iter().enumerate() {
            let wrapped_cells: Vec<_> = zip(row.cells, &widths)
                .map(|(cell, &width)| wrap_cell(cell, width))
                .collect();
            let multiline = wrapped_cells.iter().any(|cell| cell.len() > 1);
            if row_index > 0 && (previous_multiline || multiline) {
                write_table_prefix(writer, indent, line_prefix)?;
                let style = Style::new()
                    .fg_color(Some(Color::Ansi(AnsiColor::BrightBlack)))
                    .dimmed();
                write_styled(
                    writer,
                    capabilities,
                    &style,
                    format!(
                        " {} ",
                        "─".repeat(usize::from(rule_length.saturating_sub(2)))
                    ),
                )?;
                writeln!(writer)?;
            }
            previous_multiline = multiline;
            write_table_row(
                writer,
                &output,
                indent,
                line_prefix,
                &wrapped_cells,
                &widths,
                &table.alignments,
            )?;
        }
        write_table_rule(writer, capabilities, indent, line_prefix, rule_length)?;
        if capabilities.style.is_some() {
            write!(writer, "\x1b]777;mdcat-table;\x1b\\")?;
        }
    }
    Ok(())
}
