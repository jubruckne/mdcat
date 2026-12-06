//! Standalone tab-separated tables for the terminal and interactive viewer.

use std::path::Path;

use pulldown_cmark::{Alignment, Event, Tag, TagEnd};

/// Whether the path has a `.tsv` extension.
pub fn is_tsv_path(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("tsv"))
}

/// Build table events from TSV, treating its first row as the header.
pub fn table_events(source: &str) -> Vec<Event<'_>> {
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    let lines = source.lines();
    let Some(columns) = lines.clone().map(|line| line.split('\t').count()).max() else {
        return Vec::new();
    };

    let mut events = vec![Event::Start(Tag::Table(vec![Alignment::Left; columns]))];
    for (index, line) in lines.enumerate() {
        let row = if index == 0 {
            Tag::TableHead
        } else {
            Tag::TableRow
        };
        let end = row.to_end();
        events.push(Event::Start(row));
        for cell in line.split('\t').chain(std::iter::repeat("")).take(columns) {
            events.push(Event::Start(Tag::TableCell));
            if !cell.is_empty() {
                // Cell data goes straight to the renderer, so make control characters visible.
                let text = if cell.chars().any(char::is_control) {
                    cell.chars()
                        .map(|c| if c.is_control() { '�' } else { c })
                        .collect::<String>()
                        .into()
                } else {
                    cell.into()
                };
                events.push(Event::Text(text));
            }
            events.push(Event::End(TagEnd::TableCell));
        }
        events.push(Event::End(end));
    }
    events.push(Event::End(TagEnd::Table));
    events
}
