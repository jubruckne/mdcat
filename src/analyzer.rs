//! Interactive Markdown viewer.

use anyhow::{Context, Result};
use crossterm::event::{
    self, Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::{
    cursor::Show,
    event::{
        DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
        EnableFocusChange, EnableMouseCapture,
    },
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use pulldown_cmark::{
    CodeBlockKind, Event as MarkdownEvent, HeadingLevel, LinkType, Parser, Tag, TagEnd,
};
use pulldown_cmark_mdcat::ratatui::{RenderOptions as TuiRenderOptions, Renderer};
use pulldown_cmark_mdcat::resources::ResourceUrlHandler;
use pulldown_cmark_mdcat::{markdown_options, substitute_emoji, Settings};
use ratatui::{
    style::{Color, Style},
    text::{Line, Text},
    widgets::{
        Block, BorderType, Clear, List, ListItem, ListState, Padding, Paragraph, Scrollbar,
        ScrollbarOrientation, ScrollbarState,
    },
};
use ratatui_image::picker::{cap_parser::QueryStdioOptions, Picker};

fn enter_terminal() -> std::io::Result<ratatui::DefaultTerminal> {
    enable_raw_mode()?;
    let result = (|| {
        execute!(
            std::io::stdout().lock(),
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableFocusChange,
            EnableBracketedPaste
        )?;
        ratatui::Terminal::new(ratatui::backend::CrosstermBackend::new(std::io::stdout()))
    })();
    if result.is_err() {
        let _ = restore_terminal();
    }
    result
}

fn restore_terminal() -> std::io::Result<()> {
    // With mouse reporting off, some terminals translate wheel input to arrow
    // keys on the alternate screen. Leave that screen before disabling capture.
    let output = execute!(
        std::io::stdout().lock(),
        LeaveAlternateScreen,
        DisableMouseCapture,
        DisableFocusChange,
        DisableBracketedPaste,
        Show
    );
    // Drain terminal output and discard queued input while the tty is still raw.
    #[cfg(unix)]
    let input = {
        let drained = nix::sys::termios::tcdrain(std::io::stdout()).map_err(std::io::Error::from);
        let flushed = discard_terminal_input();
        drained.and(flushed)
    };
    let mode = disable_raw_mode();
    output?;
    #[cfg(unix)]
    input?;
    mode
}

#[cfg(unix)]
fn discard_terminal_input() -> std::io::Result<()> {
    use nix::poll::{poll, PollFd, PollFlags};
    use nix::sys::termios::{tcflush, FlushArg};
    use std::{
        os::fd::AsFd,
        time::{Duration, Instant},
    };

    // tcdrain does not wait for the terminal emulator to process mode changes.
    // Let in-flight reports arrive before the shell starts reading, with a cap
    // so continuous input cannot delay exit indefinitely.
    let tty = std::io::stdin();
    let mut input = [PollFd::new(tty.as_fd(), PollFlags::POLLIN)];
    let deadline = Instant::now() + Duration::from_millis(150);
    loop {
        tcflush(&tty, FlushArg::TCIFLUSH)?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(());
        }
        let timeout = remaining.as_millis().min(50) as u16;
        match poll(&mut input, timeout) {
            Ok(_)
                if input[0]
                    .revents()
                    .is_some_and(|events| events.contains(PollFlags::POLLIN)) => {}
            Err(nix::errno::Errno::EINTR) => {}
            Ok(_) => return Ok(()),
            Err(error) => return Err(error.into()),
        }
    }
}

fn install_terminal_panic_hook() {
    static INSTALL: std::sync::Once = std::sync::Once::new();
    INSTALL.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = restore_terminal();
            previous(info);
        }));
    });
}

fn is_interrupt_key(event: &Event) -> bool {
    matches!(
        event,
        Event::Key(key) if key.kind != KeyEventKind::Release
            && key.code == KeyCode::Char('c')
            && key.modifiers.contains(KeyModifiers::CONTROL)
    )
}

fn wheel_step(kind: MouseEventKind) -> Option<isize> {
    match kind {
        MouseEventKind::ScrollDown => Some(1),
        MouseEventKind::ScrollUp => Some(-1),
        _ => None,
    }
}

fn batch_scroll(
    first: MouseEvent,
    accepts: impl Fn(MouseEvent) -> bool,
    mut next_ready: impl FnMut() -> std::io::Result<Option<Event>>,
) -> std::io::Result<(Vec<MouseEvent>, Option<Event>)> {
    let mut batch = vec![first];
    // Bound a batch so continuous input cannot starve the display.
    for _ in 1..256 {
        match next_ready()? {
            Some(Event::Mouse(mouse)) if accepts(mouse) => batch.push(mouse),
            next => return Ok((batch, next)),
        }
    }
    Ok((batch, None))
}

fn read_scroll_batch(
    first: MouseEvent,
    accepts: impl Fn(MouseEvent) -> bool,
) -> std::io::Result<(Vec<MouseEvent>, Option<Event>)> {
    use std::time::{Duration, Instant};

    let deadline = Instant::now() + Duration::from_millis(8);
    batch_scroll(first, accepts, || {
        // Crossterm needs a positive timeout to drain buffered Unix input.
        if Instant::now() < deadline && event::poll(Duration::from_millis(1))? {
            event::read().map(Some)
        } else {
            Ok(None)
        }
    })
}

fn scroll_document(
    scroll: &mut usize,
    max_scroll: usize,
    height: usize,
    mut json: Option<&mut crate::json_view::JsonView>,
    steps: impl IntoIterator<Item = isize>,
) {
    for step in steps {
        *scroll = scroll.saturating_add_signed(step * 3).min(max_scroll);
        if let Some(json) = json.as_deref_mut() {
            let last = scroll.saturating_add(height.saturating_sub(1));
            json.select_row(json.cursor.clamp(*scroll, last));
        }
    }
}

// Save each document's opening time so going back restores its caption cutoff.
type HistoryEntry = (crate::navigation::Document, usize, Option<String>, std::time::Instant);

fn refresh_directories_on_focus(
    document: &mut crate::navigation::Document,
    history: &mut [HistoryEntry],
) {
    if let Some(view) = document.directory_view.as_mut() {
        view.set_marker_focus(true);
        view.refresh_on_focus();
    }
    for (parent, ..) in history {
        if let Some(view) = parent.directory_view.as_mut() {
            view.refresh_on_focus();
        }
    }
}

fn poll_parent_directories(history: &mut [HistoryEntry]) -> bool {
    let mut changed = false;
    for (parent, ..) in history {
        if let Some(view) = parent.directory_view.as_mut() {
            match view.poll_refresh() {
                Ok(updated) => changed |= updated,
                Err(error) => {
                    tracing::warn!(path = %parent.path.display(), %error, "Parent directory refresh failed")
                }
            }
        }
    }
    changed
}

fn parent_directory_timeout(history: &[HistoryEntry]) -> std::time::Duration {
    history
        .iter()
        .filter_map(|(parent, ..)| parent.directory_view.as_ref())
        .map(crate::directory_view::DirectoryView::poll_timeout)
        .min()
        .unwrap_or(std::time::Duration::MAX)
}

fn apply_grep(
    view: Option<&mut crate::directory_view::DirectoryView>,
    snapshot: Option<&crate::directory_view::GrepSnapshot>,
    query: Option<&str>,
) -> Result<()> {
    let view = view.context("Grep directory is no longer open")?;
    match query.filter(|query| !query.is_empty()) {
        Some(query) => view.search_grep(query),
        None => view.restore_grep(snapshot.context("Grep snapshot is unavailable")?),
    }
}

fn counterpart(path: &std::path::Path) -> Option<std::path::PathBuf> {
    let extensions: &[&str] = match path.extension()?.to_str()? {
        "h" => &["c", "cpp"],
        "hpp" => &["cpp", "c"],
        "c" => &["h", "hpp"],
        "cpp" => &["hpp", "h"],
        _ => return None,
    };
    extensions
        .iter()
        .map(|ext| path.with_extension(ext))
        .find(|candidate| candidate.is_file())
}

fn git_shortcuts(document: &crate::navigation::Document) -> Option<&'static str> {
    if let Some(history) = &document.file_history {
        Some(if history.directory {
            "Ctrl+H: back"
        } else {
            "Ctrl+H: back · Ctrl+B: blame"
        })
    } else if document.blame.is_some() {
        Some("Ctrl+B: back · Ctrl+H: history")
    } else if document.image.is_none()
        && document
            .file_changes
            .as_ref()
            .and_then(crate::file_changes::FileChanges::changes)
            .is_some_and(|changes| changes.in_head)
    {
        Some("Ctrl+H: history · Ctrl+B: blame")
    } else {
        None
    }
}

pub fn run(
    filename: &str,
    piped_source: Option<String>,
    settings: &Settings<'_>,
    resources: &dyn ResourceUrlHandler,
    options: mdcat::RenderOptions,
    columns: Option<u16>,
    no_colour: bool,
    model: Option<mdcat::args::QueryModel>,
) -> Result<()> {
    let no_colour = no_colour || crossterm::style::Colored::ansi_color_disabled();
    let working_directory = std::env::current_dir()?;
    let (mut document, initial_line) = if let Some(source) = piped_source {
        (
            crate::navigation::Document::from_stdin(&working_directory, source, options)?,
            None,
        )
    } else {
        crate::navigation::Document::load_argument(filename, options)?
    };
    let mut query = crate::query::Query::new(model);
    let mut response = ResponseWindow {
        no_colour,
        animate_resize: true,
        animate_text: true,
        ..Default::default()
    };
    let mut response_renderer = Renderer::new(
        TuiRenderOptions::default()
            .syntax_set(settings.syntax_set)
            .theme(settings.theme.clone())
            .syntax_theme(settings.syntax_theme.clone())
            .environment(document.environment.clone())
            .resource_handler(resources),
    );
    #[cfg(unix)]
    let mut signals = signal_hook::iterator::Signals::new([
        signal_hook::consts::SIGINT,
        signal_hook::consts::SIGTERM,
    ])?;
    #[cfg(unix)]
    let mut interrupt_signal = None;
    #[cfg(unix)]
    let mut interrupted = || {
        interrupt_signal = interrupt_signal.or_else(|| signals.pending().next());
        interrupt_signal.is_some()
    };
    #[cfg(not(unix))]
    let interrupted = || false;

    install_terminal_panic_hook();
    let mut terminal = enter_terminal()?;
    let result = (|| -> Result<()> {
        let mut text = Text::default();
        let mut file_changes_worker = crate::file_changes::Worker::new()?;
        let mut check_file = true;
        let mut highlighted_changes = None;
        let mut change_nav = ChangeNavigation::default();
        let mut rendered_source_rows = Vec::new();
        let mut displayed_row_order = Vec::new();
        let mut table_bounds = Vec::new();
        let mut table_rows = Vec::new();
        let mut markdown_table_bounds = Vec::new();
        let mut text_table_bounds = Vec::new();
        let mut table_sorts = std::collections::HashMap::new();
        let mut text_table_sorts = std::collections::HashMap::new();
        let mut table_sort_document = None;
        let mut rendered_width = None;
        let mut highlights = crate::source_highlight::Highlights::new(no_colour);
        let mut source_reload = None;
        let mut scroll = 0usize;
        let mut dragging_scrollbar = false;
        let mut pinned_table_click = None;
        let mut last_text_click = None;
        let mut selection = crate::text_selection::Selection::default();
        let mut links = Vec::<pulldown_cmark_mdcat::ratatui::LinkRegion>::new();
        let mut selected: Option<String> = None;
        let mut mouse_position = None;
        let mut code_hover = crate::code_hover::Hover::default();
        let mut pending_symbol_click = None;
        let mut hover_source: std::sync::Arc<str> = "".into();
        let mut hover_source_path = None;
        let mut hover_first_row = None;
        let mut scope_first_row = None;
        let mut code_scopes = Vec::new();
        let mut hover_revision = 0u64;
        let mut link_picker: Option<LinkPicker> = None;
        let mut titles = Vec::new();
        let mut history: Vec<HistoryEntry> = Vec::new();
        let mut opened_at = std::time::Instant::now();
        let mut status = String::new();
        let mut zero_match_notice: Option<(std::time::Instant, String)> = None;
        let mut pending_anchor =
            initial_line
                .map(|line| (format!("L{line}"), true))
                .or_else(|| {
                    document
                        .environment
                        .base_url
                        .fragment()
                        .map(|anchor| (anchor.to_owned(), false))
                });
        let mut highlighted_source_line: Option<usize> = None;
        let mut highlighted_row: Option<usize> = None;
        let mut search = Search::default();
        let mut grep_input: Option<Search> = None;
        let mut grep_snapshot = None;
        let mut grep_deadline: Option<std::time::Instant> = None;
        let mut movie: Option<crate::movie::Player> = None;
        let mut raster_picker = None;
        let mut web_picker = None;
        let mut svg_picker = None;
        let mut image_state: Option<crate::image_view::ImageView> = None;
        let mut pending_event = None;
        let mut left_button_in_find = None;

        let animation_started = std::time::Instant::now();
        let mut focused = true;
        'viewer: while !interrupted() {
            while !focused {
                if interrupted() {
                    break 'viewer;
                }
                if !event::poll(std::time::Duration::from_millis(100))? {
                    continue;
                }
                let event = event::read()?;
                if is_interrupt_key(&event) {
                    break 'viewer;
                }
                if matches!(event, Event::FocusGained) {
                    focused = true;
                    if let Some(player) = &mut movie {
                        player.resume();
                    }
                    check_file = true;
                    refresh_directories_on_focus(&mut document, &mut history);
                }
            }
            query.poll();
            if grep_input.is_some() && document.directory_view.is_none() {
                grep_input = None;
                grep_snapshot = None;
                grep_deadline = None;
            }
            if let Some(view) = document.directory_view.as_mut() {
                match view.poll_refresh() {
                    Ok(true) => rendered_width = None,
                    Ok(false) => (),
                    Err(error) => status = format!(" {error:#} "),
                }
            }
            poll_parent_directories(&mut history);
            check_file |= document.poll_file_changes(&mut file_changes_worker);
            let now = std::time::Instant::now();
            if check_file && !selection.dragging && !dragging_scrollbar {
                check_file = false;
                match document.reload_changed_file(options) {
                    Ok(Some(reloaded)) => {
                        if rendered_width.is_some() && document.language == reloaded.language {
                            source_reload = highlights.take_reload(&mut document.input, &mut text);
                        }
                        document = reloaded;
                        rendered_width = None;
                        selected = None;
                        link_picker = None;
                    }
                    Ok(None) => (),
                    Err(error) => status = format!(" Failed to reload: {error:#} "),
                }
            }
            if let Some((started, message)) = &zero_match_notice {
                if status != *message {
                    zero_match_notice = None;
                } else if started.elapsed() >= std::time::Duration::from_millis(1500) {
                    status.clear();
                    zero_match_notice = None;
                }
            }
            if link_picker.as_ref().is_some_and(LinkPicker::expired) {
                link_picker = None;
            }
            let size = terminal.size()?;
            let bounds = ratatui::layout::Rect::new(0, 0, size.width, size.height);
            let (first_parent, area) = document_stack_layout(bounds, history.len());
            let width = area
                .width
                .saturating_sub(if document.diff.is_some() { 5 } else { 4 })
                .max(1);
            let table_width = width;
            let height = usize::from(area.height.saturating_sub(2));
            let image_source = document.image.as_ref().or_else(|| {
                document.directory_view.as_ref()?.image_source(area)
            });
            let movie_target = if document.movie {
                Some((document.path.as_path(), area, false))
            } else {
                document.directory_view.as_ref()
                    .and_then(|view| view.movie_preview(area))
                    .map(|(path, pane)| (path, pane, true))
            };
            let image_picker = (image_source.is_some() || movie_target.is_some()).then(|| {
                // Diagram frames compress well. Keep the regular picker for photographs,
                // where deflating each viewport can cost more than sending it directly.
                let kitty_compression = matches!(image_source, Some(crate::image_view::ImageSource::Svg(_)));
                let picker = if kitty_compression {
                    &mut svg_picker
                } else {
                    &mut raster_picker
                };
                &*picker.get_or_insert_with(|| {
                    pulldown_cmark_mdcat::ratatui::detect_image_picker_with_options(
                        QueryStdioOptions {
                            kitty_compression,
                            ..Default::default()
                        },
                    )
                    .unwrap_or_else(|_| Picker::halfblocks())
                })
            });
            crate::movie::Player::update(&mut movie, movie_target, image_picker);
            let image_height = if let (Some(image), Some(picker)) = (&document.image, image_picker) {
                if image_state
                    .as_ref()
                    .is_none_or(|view| view.path != document.path)
                {
                    image_state = Some(crate::image_view::ImageView::new(document.path.clone()));
                }
                Some(image_state.as_mut().unwrap().layout(image, picker, area))
            } else {
                image_state = None;
                None
            };
            if let Some(view) = document.directory_view.as_mut() {
                if view.height != height {
                    view.height = height;
                    rendered_width = None;
                }
            }
            if let Some(view) = document.file_history.as_mut() {
                if view.height != height {
                    view.height = height;
                    rendered_width = None;
                }
            }
            if let Some(json) = document.json.as_mut() {
                json.prepare_for_height(height);
            }
            if let Some(hex) = document.hex.as_mut() {
                if hex.resize(usize::from(width), height) {
                    rendered_width = None;
                }
                scroll = 0;
            }
            if let Some(tensor) = document.tensor.as_mut() {
                let normalization_changed = tensor.update_normalization();
                if tensor.resize(usize::from(area.width.saturating_sub(4)), height)
                    || normalization_changed
                {
                    rendered_width = None;
                }
                scroll = 0;
                let pointer = mouse_position
                    .filter(|&(x, y)| {
                        !query.open
                            && !response.visible
                            && link_picker.is_none()
                            && !selection.dragging
                            && !tensor.is_editing()
                            && x >= area.x + 2
                            && x < area.right().saturating_sub(2)
                            && y > area.y
                            && y < area.bottom().saturating_sub(1)
                    })
                    .map(|(x, y)| (usize::from(x - area.x - 2), usize::from(y - area.y - 1)));
                tensor.update_hover(pointer);
            }
            let spinner = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
            let tick = (animation_started.elapsed().as_millis() / 100) % spinner.len() as u128;
            if rendered_width.is_none() {
                let documents = history
                    .iter()
                    .map(|(parent, ..)| parent)
                    .chain(std::iter::once(&document));
                let paths = documents
                    .clone()
                    .filter(|doc| doc.title.is_none())
                    .map(|doc| doc.path.as_path())
                    .collect::<Vec<_>>();
                let mut path_titles = document_titles(&paths).into_iter();
                titles = documents
                    .map(|doc| {
                        doc.title.clone().unwrap_or_else(|| {
                            let title = path_titles.next().expect("title for unnamed document");
                            if doc.is_directory {
                                directory_title(&doc.path, &working_directory)
                            } else {
                                title
                            }
                        })
                    })
                    .collect();
                response_renderer = Renderer::new(
                    response_renderer
                        .options()
                        .clone()
                        .environment(document.environment.clone()),
                );
            }
            response.refresh(area, &query, spinner[tick as usize], &response_renderer);
            response.advance_resize();
            let width = if document.diff.is_some()
                || document.blame.is_some()
                || document.file_history.is_some()
                || document.directory_view.is_some()
                || document.tensor.is_some()
            {
                width
            } else {
                match columns {
                    Some(0) => u16::MAX,
                    Some(limit) => width.min(limit),
                    None if document.has_disassembly() => width,
                    None => width.min(80),
                }
            };
            let parquet_width = usize::from(width.min(table_width));
            if let Some(view) = document.parquet.as_mut() {
                view.update(&mut scroll, parquet_width, height, !search.query.is_empty())?;
            }
            // Standalone source rows never wrap. A resize can keep the current
            // spans and worker, but a document change always clears rendered_width.
            if rendered_width.is_none()
                || (rendered_width != Some((width, table_width))
                    && !highlights.has_highlighted_rows())
            {
                highlights = crate::source_highlight::Highlights::new(no_colour);
                let reload = source_reload.take();
                document.fit_disassembly(size.width, width.min(table_width));
                highlighted_changes = None;
                change_nav = ChangeNavigation::default();
                let identity = (&document.path, &document.input);
                if table_sort_document
                    .as_ref()
                    .is_none_or(|(path, input)| (path, input) != identity)
                {
                    table_sorts.clear();
                    text_table_sorts.clear();
                    table_sort_document = Some((document.path.clone(), document.input.clone()));
                }
                selection = crate::text_selection::Selection::default();
                let settings = Settings {
                    terminal_size: pulldown_cmark_mdcat::TerminalSize {
                        columns: width,
                        ..settings.terminal_size
                    },
                    terminal_capabilities: pulldown_cmark_mdcat::TerminalProgram::Ansi
                        .capabilities(),
                    syntax_set: settings.syntax_set,
                    theme: settings.theme.clone(),
                    syntax_theme: settings.syntax_theme.clone(),
                };
                if let Some(saved) = document.suspended_source.take() {
                    table_bounds.clear();
                    table_rows.clear();
                    rendered_source_rows.clear();
                    text = saved.text;
                    links = saved.links;
                    highlights = saved.highlights;
                } else if let Some(hex) = document.hex.as_mut() {
                    table_bounds.clear();
                    table_rows.clear();
                    links.clear();
                    text = hex.render(settings.theme.is_dark, no_colour)?;
                } else {
                    (text, links) = render_document_with_selection_metadata(
                        &document,
                        &document.input,
                        &settings,
                        resources,
                        options,
                        table_width,
                        &mut table_bounds,
                        &mut table_rows,
                        &table_sorts,
                        document
                            .shows_working_tree_status()
                            .then_some(&mut rendered_source_rows),
                        // Background batches address rows in source order.
                        text_table_sorts
                            .is_empty()
                            .then_some((&mut highlights, reload)),
                    )?;
                }
                if let Some(web) = &document.web {
                    web.layout(
                        &document.input,
                        &mut text,
                        &mut links,
                        &mut table_bounds,
                        &mut table_rows,
                        width,
                    );
                    if web.has_images() {
                        web_picker.get_or_insert_with(|| {
                            pulldown_cmark_mdcat::ratatui::detect_image_picker()
                                .unwrap_or_else(|_| Picker::halfblocks())
                        });
                    }
                }
                markdown_table_bounds = table_bounds
                    .iter()
                    .filter(|(_, ranges)| !ranges.is_empty())
                    .cloned()
                    .collect();
                if document.hex.is_none() {
                    crate::table_chart::add_text_tables(&text, &mut table_bounds);
                }
                text_table_bounds = table_bounds
                    .iter()
                    .filter(|(row, _)| {
                        markdown_table_bounds
                            .binary_search_by_key(row, |(markdown_row, _)| *markdown_row)
                            .is_err()
                    })
                    .cloned()
                    .collect();
                displayed_row_order.clear();
                if document.shows_working_tree_status() && !text_table_sorts.is_empty() {
                    displayed_row_order.extend(0..text.lines.len());
                }
                crate::table_chart::sort_text_tables(
                    &mut text,
                    &mut links,
                    &text_table_bounds,
                    &text_table_sorts,
                    (!displayed_row_order.is_empty()).then_some(displayed_row_order.as_mut_slice()),
                );
                if (document.is_directory || document.is_build_view)
                    && selected
                        .as_ref()
                        .is_none_or(|target| !links.iter().any(|link| &link.target == target))
                {
                    selected = links.first().map(|link| link.target.clone());
                }
                if search.pending_until.is_none() {
                    let selection = search
                        .selected_line()
                        .or_else(|| (search.open && pending_anchor.is_none()).then_some(scroll));
                    search.rebuild(document.lines(&text));
                    if let Some(line) = selection {
                        search.first_at_or_after(line);
                    }
                }
                if no_colour && document.hex.is_none() {
                    for line in &mut text.lines {
                        line.style = Style::default();
                        for span in &mut line.spans {
                            let selected_cell = document.tensor.is_some()
                                && span
                                    .style
                                    .add_modifier
                                    .contains(ratatui::style::Modifier::REVERSED);
                            span.style = if selected_cell {
                                Style::default().add_modifier(ratatui::style::Modifier::REVERSED)
                            } else {
                                Style::default()
                            };
                        }
                    }
                }
                if let Some((anchor, highlight_source)) = pending_anchor.take() {
                    if let Some(line) = anchor_line_with_table_width(
                        &document,
                        &anchor,
                        &settings,
                        resources,
                        options,
                        table_width,
                    )? {
                        if let Some(source_line) = crate::navigation::source_line(&anchor) {
                            highlighted_source_line = highlight_source.then_some(source_line);
                            scroll = source_line_scroll(line, height);
                            if search.current.is_none() {
                                search.first_at_or_after(line);
                                search.start_scroll = scroll;
                            }
                            let actual = source_line.min(document.source.lines().count().max(1));
                            status = if actual == source_line {
                                format!(" Source line {actual} ")
                            } else {
                                format!(" Source line {actual} (requested {source_line}) ")
                            };
                        } else {
                            highlighted_source_line = None;
                            scroll = line;
                        }
                    } else {
                        highlighted_source_line = None;
                        status = format!("Heading not found: #{anchor}");
                    }
                }
                highlighted_row = if let Some(line) = highlighted_source_line {
                    anchor_line_with_table_width(
                        &document,
                        &format!("L{line}"),
                        &settings,
                        resources,
                        options,
                        table_width,
                    )?
                } else {
                    None
                };
                code_hover.update(None);
                hover_first_row = None;
                if document.can_format()
                    && document
                        .path
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| {
                            matches!(
                                e.to_ascii_lowercase().as_str(),
                                "c" | "h" | "cpp" | "hpp" | "cc" | "hh" | "cxx" | "hxx"
                            )
                        })
                {
                    let source: std::sync::Arc<str> = pulldown_cmark_mdcat::expand_tabs(
                        &document.input,
                        options.tabs.unwrap_or(4),
                    )
                    .into_owned()
                    .into();
                    if hover_source_path.as_ref() != Some(&document.path) || hover_source != source
                    {
                        hover_revision += 1;
                        hover_source = source;
                        hover_source_path = Some(document.path.clone());
                    }
                    code_hover.prepare(&document.path, hover_source.clone(), hover_revision);
                    hover_first_row = anchor_line_with_table_width(
                        &document,
                        "L1",
                        &settings,
                        resources,
                        options,
                        table_width,
                    )?;
                }
                scope_first_row = None;
                code_scopes.clear();
                if document.can_format() {
                    code_scopes = crate::scope_hint::scopes(&document.input);
                    scope_first_row = anchor_line_with_table_width(
                        &document,
                        "L1",
                        &settings,
                        resources,
                        options,
                        table_width,
                    )?;
                }
                rendered_width = Some((width, table_width));
            } else if let Err(error) = highlights.update(&mut text) {
                status = format!(" Highlighting failed: {error:#} ");
            }
            if grep_deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
                grep_deadline = None;
                if let (Some(input), Some(view)) =
                    (grep_input.as_ref(), document.directory_view.as_mut())
                {
                    let result = apply_grep(Some(view), grep_snapshot.as_ref(), Some(&input.input));
                    match result {
                        Ok(()) => {
                            status.clear();
                            rendered_width = None;
                        }
                        Err(error) => status = format!(" {error:#} "),
                    }
                    continue;
                }
            }
            let indexed_scroll = scroll;
            let content_height = image_height.unwrap_or_else(|| document.lines(&text).len());
            let base_max_scroll = content_height.saturating_sub(height.max(1));
            let extra_scroll = crate::table_chart::pinned_header(
                &text,
                &table_bounds,
                base_max_scroll,
                usize::from(area.height.saturating_sub(3)),
            )
            .map_or(0, |(_, lines)| lines);
            let max_scroll = base_max_scroll
                .saturating_add(extra_scroll)
                .min(content_height.saturating_sub(1));
            if change_nav.animation.is_some() {
                change_nav.advance(&mut scroll, std::time::Instant::now());
                if let (Some(json), Some((row, _))) = (document.json.as_mut(), change_nav.selected)
                {
                    json.select_row(row.clamp(scroll, scroll + height.saturating_sub(1)));
                }
            }
            if search
                .pending_until
                .is_some_and(|deadline| std::time::Instant::now() >= deadline)
            {
                if let Some(line) = search.finish_pending(document.lines(&text)).filter(|_| search.focused) {
                    scroll = source_line_scroll(line, height).min(max_scroll);
                    if let Some(json) = document.json.as_mut() {
                        json.select_row(line);
                    }
                }
            }
            search.update_nearby();
            scroll = scroll.min(max_scroll);
            let table_pin = crate::table_chart::pinned_header(
                &text,
                &table_bounds,
                scroll,
                usize::from(area.height.saturating_sub(3)),
            );
            let pin_active = document
                .diff
                .as_ref()
                .and_then(|diff| diff.pinned_header(scroll))
                .is_some()
                && area.height > 3;
            let pin_lines = table_pin.map_or(usize::from(pin_active), |(_, lines)| lines);
            let selection_area = if pin_lines > 0 {
                ratatui::layout::Rect::new(
                    area.x,
                    area.y + pin_lines as u16,
                    area.width,
                    area.height - pin_lines as u16,
                )
            } else {
                area
            };
            if !query.open && !response.visible && link_picker.is_none() {
                let offset = table_pin.map_or(pin_lines, |(first, lines)| {
                    (first + lines).saturating_sub(scroll)
                });
                scroll = selection
                    .auto_scroll(
                        mouse_position,
                        selection_area,
                        scroll + offset,
                        max_scroll + offset,
                        std::time::Instant::now(),
                    )
                    .saturating_sub(offset);
            }
            if scroll != indexed_scroll {
                if let Some(view) = document.parquet.as_mut() {
                    view.update(&mut scroll, parquet_width, height, false)?;
                }
            }
            let pinned_header = document
                .diff
                .as_ref()
                .and_then(|diff| diff.pinned_header(scroll))
                .filter(|_| area.height > 3);
            let table_pin = crate::table_chart::pinned_header(
                &text,
                &table_bounds,
                scroll,
                usize::from(area.height.saturating_sub(3)),
            );
            let pin_lines =
                table_pin.map_or(usize::from(pinned_header.is_some()), |(_, lines)| lines);
            let pinned_mouse_row = |row: u16| {
                table_pin.and_then(|(first, lines)| {
                    let offset = row.checked_sub(area.y + 1)? as usize;
                    (offset < lines).then_some(first + offset)
                })
            };
            let selection_area = if pin_lines > 0 {
                ratatui::layout::Rect::new(
                    area.x,
                    area.y + pin_lines as u16,
                    area.width,
                    area.height - pin_lines as u16,
                )
            } else {
                area
            };
            let selection_scroll = table_pin.map_or(scroll + pin_lines, |(first, lines)| {
                scroll.max(first + lines)
            });
            let table_body_area = if table_pin.is_some() {
                selection_area
            } else {
                area
            };
            let table_body_scroll = if table_pin.is_some() {
                selection_scroll
            } else {
                scroll
            };
            let show_working_tree_status = document.shows_working_tree_status();
            if show_working_tree_status && highlighted_changes.is_none() {
                let formatted = document.is_formatted();
                if let Some(mut rows) = document
                    .file_changes
                    .as_ref()
                    .and_then(crate::file_changes::FileChanges::changes)
                    .and_then(|changes| {
                        changes.markers(
                            formatted,
                            document.json.as_ref().map(|_| document.source.as_str()),
                        )
                    })
                {
                    if document.json.is_some() || document.language.is_none() {
                        rows = rows.project(rendered_source_rows.iter().cloned());
                    }
                    if !displayed_row_order.is_empty() {
                        rows = rows.project(
                            displayed_row_order
                                .iter()
                                .enumerate()
                                .map(|(index, &source)| (source..source + 1, index..index + 1)),
                        );
                    }
                    change_nav = ChangeNavigation::new(
                        &rows,
                        &document,
                        &rendered_source_rows,
                        &displayed_row_order,
                        content_height,
                    );
                    highlighted_changes = Some(rows);
                }
            }
            if !query.open && !response.visible && link_picker.is_none() {
                if let Some(view) = document.directory_view.as_mut() {
                    if view.selection_auto_scroll(mouse_position, area, std::time::Instant::now()) {
                        rendered_width = None;
                    }
                }
            }
            if change_nav.animation.is_none()
                && change_nav.selected.is_some_and(|(_, at)| at != scroll)
            {
                change_nav.selected = None;
            }
            let hover_allowed = change_nav.animation.is_none()
                && !query.open
                && !response.visible
                && !selection.dragging
                && !dragging_scrollbar
                && link_picker.is_none()
                && (!search.open
                    || search.popup.drag.is_none()
                        && mouse_position
                            .is_none_or(|(x, y)| !search.popup.area.contains((x, y).into())));
            let hovered = mouse_position
                .filter(|_| hover_allowed)
                .filter(|&(_, row)| pinned_mouse_row(row).is_none())
                .and_then(|(column, row)| {
                    link_at(&links, table_body_area, table_body_scroll, column, row)
                })
                .filter(|link| document.can_open(&link.target))
                .map(|link| link.target.as_str());
            let hovered_grep =
                mouse_position
                    .filter(|_| hover_allowed)
                    .and_then(|(column, row)| {
                        document
                            .directory_view
                            .as_ref()?
                            .grep_link_at(column, row, area)
                    });
            if !(hover_allowed && mouse_position.is_some_and(|(x, y)| code_hover.contains(x, y))) {
                let target = if hover_allowed && hovered.is_none() {
                    mouse_position.and_then(|(x, y)| {
                        crate::code_hover::target_at(
                            &document.path,
                            hover_source.clone(),
                            hover_revision,
                            hover_first_row?,
                            &text,
                            (scroll, area),
                            (x, y),
                        )
                    })
                } else {
                    None
                };
                code_hover.update(target);
            }
            if let Some(picker) = link_picker.as_mut().filter(|picker| picker.needs_symbols()) {
                if let (Some(symbols), Some(first_row)) = (
                    code_hover.symbols(&document.path, hover_revision),
                    hover_first_row,
                ) {
                    picker.load_symbols(&symbols, &document, first_row);
                }
            }
            let hovered_scope = if hover_allowed {
                mouse_position.and_then(|(x, y)| {
                    if x <= area.x
                        || x >= area.right().saturating_sub(1)
                        || y <= area.y
                        || y >= area.bottom().saturating_sub(1)
                    {
                        return None;
                    }
                    let first = scope_first_row?;
                    let row = (scroll + usize::from(y - area.y - 1)).checked_sub(first)?;
                    let scope = crate::scope_hint::at(&code_scopes, row)?;
                    Some(crate::scope_hint::Scope {
                        first: first + scope.first,
                        last: first + scope.last,
                    })
                })
            } else {
                None
            };
            let frozen_definition =
                hovered_scope
                    .filter(|scope| scope.first < scroll)
                    .and_then(|scope| {
                        Some(crate::scope_hint::definition(
                            &document.input,
                            scope.first.checked_sub(scope_first_row?)?,
                        ))
                    });
            let position_indicator = document
                .tensor
                .as_ref()
                .map(|view| view.coordinates())
                .or_else(|| document.hex.as_ref().map(|view| view.position()))
                .or_else(|| movie.as_ref().filter(|_| document.movie).map(|p| p.position()))
                .unwrap_or_else(|| {
                    let more = if document.parquet.as_ref().is_some_and(|v| v.has_more()) { "+" } else { "" };
                    format!("{} / {}{more}", (scroll + 1).min(content_height), content_height)
                });
            // The hex document renders only the current screen, but its scrollbar
            // covers all byte rows and excludes the fixed column header.
            let (bar_position, bar_max, bar_height) = document.hex.as_ref()
                .map_or((scroll, max_scroll, height), |hex| hex.scrollbar());
            let mut change_arrows = false;
            terminal.draw(|frame| {
                let mut caption_hover = None;
                // Each fixed child covers its parent's body, leaving its title bar visible.
                for (depth, (parent, position, ..)) in history.iter().enumerate() {
                    let title = &titles[depth];
                    let symbol = parent.directory_view.as_ref().and_then(|view| {
                        let visible = depth >= first_parent
                            && Line::raw(title.as_str()).width() + 6 < usize::from(bounds.width);
                        view.caption_marker(&document.path, opened_at, visible, now)
                    });
                    let Some(index) = depth.checked_sub(first_parent) else { continue };
                    let parent_area = ratatui::layout::Rect::new(
                        bounds.x,
                        bounds.y + index as u16,
                        bounds.width,
                        bounds.height - index as u16,
                    );
                    let mut block = document_block(title, *position + 1, 0, no_colour, false);
                    if let Some(symbol) = symbol {
                        let style = if no_colour { Style::default() } else { Style::default().fg(Color::Yellow) };
                        block = block.title_top(Line::styled(format!(" {symbol} "), style).right_aligned());
                        if hover_allowed && mouse_position == Some(caption_dot_position(parent_area)) {
                            caption_hover = parent.directory_view.as_ref().map(|view| (parent_area, view));
                        }
                    }
                    frame.render_widget(block, parent_area);
                }
                frame.render_widget(Clear, area);
                // Slice with usize so documents beyond 65,535 lines remain navigable.
                let visible = if let Some(view) = document.parquet.as_ref() {
                    let lines = (scroll..(scroll + height).min(view.height())).map(|i| {
                        let line = Line::raw(view.line(i).unwrap_or_default());
                        if view.heading(i) && !no_colour {
                            line.style(Style::default().fg(Color::Cyan).add_modifier(ratatui::style::Modifier::BOLD))
                        } else {
                            line
                        }
                    });
                    Text::from(lines.collect::<Vec<_>>())
                } else {
                    Text::from(
                        std::iter::repeat_n(Line::default(), table_pin.map_or(0, |(_, lines)| lines)).chain(text.lines
                            .iter()
                            .skip(table_body_scroll)
                            .take(height.saturating_sub(table_pin.map_or(0, |(_, lines)| lines)))
                            .enumerate()
                            .map(|(index, line)| {
                                if index == 0 && crate::table_chart::is_closing_rule_at_top(&text, &table_bounds, table_body_scroll) {
                                    Line::default()
                                } else {
                                    line.clone()
                                }
                            }))
                            .collect::<Vec<_>>(),
                    )
                };
                let title = &titles[history.len()];
                let mut block = document_block_with_position(title, &position_indicator, no_colour, true);
                if show_working_tree_status {
                    let available = usize::from(area.width)
                        .saturating_sub(Line::raw(title.as_str()).width() + 5);
                    let navigation = !change_nav.targets.is_empty();
                    if let Some(summary) = document.file_changes.as_ref()
                        .and_then(crate::file_changes::FileChanges::changes)
                        .and_then(|changes| file_change_title(
                            changes, !no_colour, settings.theme.is_dark, available, navigation,
                        ))
                    {
                        change_arrows = navigation;
                        block = block.title_top(summary);
                    }
                }
                frame.render_widget(Paragraph::new(visible).block(block), area);

                if hover_allowed {
                    if let Some(mouse) = mouse_position.filter(|&(_, row)| pinned_mouse_row(row).is_none()) {
                        crate::table_chart::highlight_hover(frame, table_body_area, table_body_scroll, &table_bounds, &table_rows, mouse, no_colour, settings.theme.is_dark);
                    }
                }

                if let Some((row, _)) = change_nav.selected {
                    draw_source_line_highlight(
                        frame, table_body_area, table_body_scroll, Some(row), no_colour, settings.theme.is_dark,
                    );
                } else {
                    draw_source_line_highlight(frame, area, scroll, highlighted_row, no_colour, settings.theme.is_dark);
                }

                draw_scope_hint(frame, area, scroll, hovered_scope, no_colour);
                if let Some(rows) = &highlighted_changes {
                    draw_file_changes(frame, table_body_area, table_body_scroll, rows, !no_colour, settings.theme.is_dark);
                }

                if let Some(player) = &movie {
                    player.draw(frame);
                } else if let (Some(view), Some(picker), Some(source)) =
                    (image_state.as_mut(), image_picker, document.image.as_ref())
                {
                    view.draw(frame, source, picker, area, scroll);
                } else if let (Some(view), Some(picker)) = (&document.directory_view, image_picker) {
                    view.draw_image(frame, area, picker);
                }

                if let (Some(web), Some(picker)) = (&document.web, &web_picker) {
                    web.draw(frame, picker, table_body_area, table_body_scroll);
                }
                let picker_target = link_picker.as_ref().and_then(LinkPicker::selected_target);
                let picker_link = picker_target.as_deref().and_then(|target| {
                    links
                        .iter()
                        .find(|link| same_local_link(&document, &link.target, target))
                });
                draw_link_highlights(
                    frame,
                    &links,
                    table_body_area,
                    table_body_scroll,
                    if document.is_directory || document.is_build_view {
                        selected.as_deref()
                    } else {
                        None
                    },
                    picker_link.map(|link| link.target.as_str()).or(hovered),
                    if no_colour {
                        None
                    } else {
                        settings
                            .theme
                            .link_style
                            .get_fg_color()
                            .map(|color| match color {
                                anstyle::Color::Rgb(anstyle::RgbColor(r, g, b)) => {
                                    Color::Rgb(r, g, b)
                                }
                                anstyle::Color::Ansi256(anstyle::Ansi256Color(index)) => {
                                    Color::Indexed(index)
                                }
                                anstyle::Color::Ansi(color) => Color::Indexed(color as u8),
                            })
                    },
                );
                if let Some((_, _, rect)) = &hovered_grep {
                    frame.buffer_mut().set_style(*rect, Style::default().add_modifier(ratatui::style::Modifier::UNDERLINED));
                }
                if let Some(blame) = &document.blame {
                    let style = if no_colour {
                        Style::default().add_modifier(ratatui::style::Modifier::BOLD)
                    } else {
                        Style::default().bg(if settings.theme.is_dark {
                            Color::Rgb(48, 58, 76)
                        } else {
                            Color::Rgb(224, 234, 250)
                        })
                    };
                    blame.highlight_commit(frame, &text, area, scroll, hovered, style);
                }
                if let Some(json) = document.json.as_ref() {
                    if json.cursor >= scroll && json.cursor < scroll + height {
                        let column = json.focus_column();
                        let available = usize::from(area.width.saturating_sub(4));
                        if column < available {
                            frame.buffer_mut().set_style(
                                ratatui::layout::Rect::new(
                                    area.x + 2 + column as u16,
                                    area.y + 1 + (json.cursor - scroll) as u16,
                                    1,
                                    1,
                                ),
                                Style::default().add_modifier(ratatui::style::Modifier::REVERSED),
                            );
                        }
                    }
                }
                search.highlight(
                    frame,
                    table_body_area,
                    table_body_scroll,
                    no_colour,
                );
                selection.highlight(frame, document.lines(&text), selection_area, selection_scroll);
                if let Some(row) = pinned_header {
                    if let Some(header) = text.lines.get(row) {
                        frame.render_widget(Paragraph::new(header.clone()), ratatui::layout::Rect::new(area.x + 2, area.y + 1, area.width.saturating_sub(4), 1));
                        search.highlight(frame, ratatui::layout::Rect::new(area.x, area.y, area.width, 3), row, no_colour);
                    }
                }
                if let Some((first, lines)) = table_pin {
                    let rect = ratatui::layout::Rect::new(area.x + 2, area.y + 1, area.width.saturating_sub(4), lines as u16);
                    let header = ratatui::layout::Rect::new(area.x, area.y, area.width, lines as u16 + 2);
                    frame.render_widget(Clear, rect);
                    frame.render_widget(Paragraph::new(Text::from(text.lines[first..first + lines].to_vec())), rect);
                    if let Some(rows) = &highlighted_changes {
                        draw_file_changes(frame, header, first, rows, !no_colour, settings.theme.is_dark);
                    }
                    search.highlight(frame, header, first, no_colour);
                    if hover_allowed {
                        if let Some(mouse) = mouse_position {
                            crate::table_chart::highlight_pinned(frame, area, table_body_scroll, &table_bounds, (first, lines), mouse, no_colour, settings.theme.is_dark);
                        }
                    }
                }
                let hovered_path = hovered.and_then(|target| hover_path(&document, target, &working_directory))
                    .or_else(|| hovered_grep.as_ref().map(|(path, line, _)| {
                        let path = path.strip_prefix(&working_directory).unwrap_or(path);
                        match line { Some(line) => format!(" {}:{line} ", path.display()), None => format!(" {} ", path.display()) }
                    }));
                let hint_width = area.width.saturating_sub(
                    4 + format!(" {position_indicator} ──").len() as u16,
                );
                let indexing_status = code_hover.indexing_status();
                let hint_width = draw_indexing_progress(frame, area, hint_width, indexing_status.as_deref());
                let search_footer = grep_input.as_ref().map(|input| input.prompt(" Grep: ", usize::from(hint_width)));
                let directory_footer = document.directory_view.as_ref().map(|view| view.footer());
                let movie_footer = movie.as_ref().filter(|_| document.movie).map(|p| p.footer());
                let tensor_footer = document.tensor.as_ref().map(|view| view.footer());
                let hint = if let Some((hint, _)) = search_footer.as_ref() {
                    hint.as_str()
                } else if document.has_inline_model_metadata() && !status.is_empty() {
                    status.as_str()
                } else if let Some(path) = hovered_path.as_deref() {
                    path
                } else if status.is_empty() {
                    if let Some(footer) = movie_footer.as_deref().or(tensor_footer.as_deref()) {
                        footer
                    } else if directory_footer.is_some() {
                        ""
                    } else if document.file_history.is_some() {
                        " ↑↓: select · Space/right click: base · Enter: diff · Tab: focus · PgUp/Dn: scroll · Ctrl+F: find "
                    } else if document.blame.is_some() {
                        " Click commit: diff · Ctrl+F: search "
                    } else if let Some(mode) = document.diff.as_ref().and_then(|diff| diff.view_mode()) {
                        if mode == "full" { " Full files · v: changed sections · c/e: fold/expand " } else { " Changed sections · v: full files · c/e: fold/expand " }
                    } else if let Some(hex) = &document.hex {
                        hex.footer()
                    } else if document.parquet.is_some() {
                        " ↑↓: scroll · Home/End: first/last · Ctrl+F: find "
                    } else if document.json.is_some() {
                        " Enter: fold · c/e: fold/expand all · Ctrl+F: find "
                    } else if document.is_formatted() {
                        " Formatted view · Ctrl+O: original · Tab: links · Ctrl+F: find "
                    } else if document.can_format() {
                        " Original source · Ctrl+O: format · Ctrl+F: find "
                    } else if let Some(web) = &document.web {
                        match web.mode {
                            Some(mdcat::ArticleView::Article) => " Article · v: full page · Tab: links · Ctrl+F: find ",
                            Some(mdcat::ArticleView::Full) => " Full page · v: article · Tab: links · Ctrl+F: find ",
                            None => " Tab: links · Ctrl+F: find ",
                        }
                    } else if document.path.is_file() && document.image.is_none() {
                        " Ctrl+F: search "
                    } else {
                        ""
                    }
                } else {
                    &status
                };
                if area.width > 4 {
                    let hint_style = if let Some((started, _)) = zero_match_notice
                        .as_ref()
                        .filter(|_| search_footer.is_none() && hovered_path.is_none())
                    {
                        let background = settings
                            .syntax_theme
                            .as_ref()
                            .and_then(|theme| theme.settings.background)
                            .map(|color| (color.r, color.g, color.b))
                            .unwrap_or(if settings.theme.is_dark {
                                (28, 28, 28)
                            } else {
                                (255, 255, 255)
                            });
                        zero_match_notice_style(
                            started.elapsed(),
                            background,
                            no_colour,
                        )
                    } else {
                        Style::default()
                    };
                    let show_hints = search_footer.is_none() && hovered_path.is_none();
                    let hint_line = if let Some(shortcuts) = (show_hints && !search.focused).then(|| git_shortcuts(&document)).flatten() {
                        use ratatui::text::Span;
                        Line::from(vec![Span::raw(" "), Span::raw(shortcuts), Span::raw(" · "), Span::styled(hint.trim_start(), hint_style)])
                    } else if show_hints && status.is_empty() {
                        directory_footer.unwrap_or_else(|| Line::from(hint)).style(hint_style)
                    } else {
                        Line::from(hint).style(hint_style)
                    };
                    frame.render_widget(
                        hint_line,
                        ratatui::layout::Rect::new(
                            area.x + 2,
                            area.bottom().saturating_sub(1),
                            hint_width,
                            1,
                        ),
                    );
                    if let Some((_, cursor)) = search_footer {
                        if cursor < usize::from(hint_width) {
                            frame.set_cursor_position((
                                area.x + 2 + cursor as u16,
                                area.bottom().saturating_sub(1),
                            ));
                        }
                    }
                }
                if let Some(view) = &document.directory_view {
                    view.draw_decorations(frame, area, no_colour);
                    view.highlight_selection(frame, area);
                } else if bar_max > 0 && area.width >= 5 && area.height > 2 {
                    let track = ratatui::layout::Rect::new(
                        area.right() - 2,
                        area.y + 1,
                        1,
                        area.height - 2,
                    );
                    let mut state = ScrollbarState::new(bar_max + 1)
                        .position(bar_position)
                        .viewport_content_length(bar_height);
                    let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
                        .begin_symbol(None)
                        .end_symbol(None)
                        .track_symbol(Some("│"))
                        .thumb_symbol("┃")
                        .track_style(if no_colour {
                            Style::default()
                        } else {
                            Style::default().fg(Color::Rgb(80, 80, 80))
                        })
                        .thumb_style(if no_colour {
                            Style::default()
                        } else {
                            Style::default().fg(Color::Rgb(180, 180, 180))
                        });
                    frame.render_stateful_widget(scrollbar, track, &mut state);
                    draw_scrollbar_markers(
                        frame, track, content_height, highlighted_changes.as_ref(),
                        search.displayed_matches(), !no_colour, settings.theme.is_dark,
                    );
                }
                if let Some(definition) = frozen_definition.as_deref() {
                    draw_frozen_scope(frame, area, definition, no_colour);
                }
                code_hover.draw(frame, area, settings, no_colour);
                if hover_allowed {
                    if let Some(tensor)=document.tensor.as_ref() {
                        tensor.draw_hover(frame,area,settings.theme.is_dark,no_colour);
                    }
                }
                if hover_allowed && hovered.is_none() && !code_hover.visible() && !document.has_inline_model_metadata() && document.tensor.is_none() {
                    if let Some(mouse) = mouse_position {
                        let is_pinned = pinned_mouse_row(mouse.1).is_some();
                        let chart_scroll = if is_pinned { table_pin.unwrap().0 } else { table_body_scroll };
                        let chart_area = if is_pinned { area } else { table_body_area };
                        if !crate::table_chart::draw_column_aligned(frame, chart_area, chart_scroll, table_body_area, table_body_scroll, &text, &table_bounds, &table_rows, mouse, no_colour) {
                            crate::table_chart::highlight_all_chart_rows(frame, table_body_area, table_body_scroll, &text, &table_bounds, &table_rows, chart_area, chart_scroll, mouse, no_colour);
                            crate::table_chart::draw(frame, chart_area, chart_scroll, &text, &table_bounds, &table_rows, mouse, no_colour);
                            crate::table_chart::highlight_row_chart_headers(frame, area, table_body_area, table_body_scroll, table_pin, &text, &table_bounds, &table_rows, chart_area, chart_scroll, mouse, no_colour);
                        }
                    }
                }
                if let Some((parent, view)) = caption_hover {
                    draw_caption_files(frame, parent, view.caption_files(), no_colour);
                }
                if search.open {
                    search.draw_popup(frame, bounds, document.lines(&text), no_colour, settings.theme.is_dark);
                }
                if response.visible {
                    response.draw(frame);
                }
                if query.open {
                    draw_prompt(frame, area, &query, no_colour);
                }
                if let Some(picker) = &mut link_picker {
                    let background = settings
                        .syntax_theme
                        .as_ref()
                        .and_then(|theme| theme.settings.background)
                        .map(|color| (color.r, color.g, color.b))
                        .unwrap_or(if settings.theme.is_dark {
                            (28, 28, 28)
                        } else {
                            (255, 255, 255)
                        });
                    picker.draw(frame, bounds, no_colour, background);
                }
            })?;
            let refresh_ms = if movie.as_ref().is_some_and(|p| p.playing()) {
                25
            } else if highlights.pending()
                || link_picker
                    .as_ref()
                    .is_some_and(|picker| picker.targets.is_empty())
                || zero_match_notice.is_some()
                || response.visible
                    && (response.animating_caption()
                        || response.resize_started.is_some()
                        || response.animating_answer())
            {
                15
            } else {
                100
            };
            let mut poll_timeout = std::time::Duration::from_millis(refresh_ms);
            if refresh_ms == 100 && !query.open && !response.visible && link_picker.is_none() {
                if let Some(view) = document.directory_view.as_ref() {
                    let timeout = view.poll_timeout().min(parent_directory_timeout(&history));
                    poll_timeout = view.selection_poll_timeout(timeout, std::time::Instant::now());
                }
            }
            if !query.open && !response.visible && link_picker.is_none() {
                poll_timeout = selection.poll_timeout(poll_timeout, std::time::Instant::now());
            }
            if let Some(deadline) = grep_deadline
                .into_iter()
                .chain(search.pending_until)
                .chain(
                    change_nav
                        .animation
                        .as_ref()
                        .map(|animation| animation.next_frame),
                )
                .min()
            {
                poll_timeout =
                    poll_timeout.min(deadline.saturating_duration_since(std::time::Instant::now()));
            }
            let event_ready = loop {
                let ready = pending_event.is_some() || event::poll(poll_timeout)?;
                if interrupted() {
                    break 'viewer;
                }
                if ready {
                    break true;
                }
                // An unchanged directory poll needs no new frame. Stay asleep here
                // until input, a changed snapshot, or an active UI timer needs one.
                if refresh_ms != 100
                    || change_nav.animation.is_some()
                    || query.open
                    || response.visible
                    || link_picker.is_some()
                    || search.open
                    || document
                        .tensor
                        .as_ref()
                        .is_some_and(|view| view.needs_tick())
                    || grep_input.is_some()
                    || selection.poll_timeout(std::time::Duration::MAX, std::time::Instant::now())
                        != std::time::Duration::MAX
                    || document.directory_view.as_ref().is_some_and(|view| {
                        view.selection_poll_timeout(
                            std::time::Duration::MAX,
                            std::time::Instant::now(),
                        ) != std::time::Duration::MAX
                    })
                {
                    break false;
                }
                let Some(view) = document.directory_view.as_mut() else {
                    break false;
                };
                match view.poll_refresh() {
                    Ok(changed) => {
                        let parent_changed = poll_parent_directories(&mut history);
                        if changed {
                            rendered_width = None;
                        }
                        if changed || parent_changed {
                            break false;
                        }
                        poll_timeout = view.poll_timeout().min(parent_directory_timeout(&history));
                    }
                    Err(error) => {
                        status = format!(" {error:#} ");
                        break false;
                    }
                }
            };
            if !event_ready {
                continue;
            }
            let mut open_target = None;
            let mut pasted_path = false;
            let mut open_directory_all = false;
            let mut go_back = false;
            let mut find_action = None;
            let mut find_target = None;
            let mut change_jump = None;
            let mut find_query = None;
            let mut clicked_nearby_result = false;
            let event = match pending_event.take() {
                Some(event) => event,
                None => event::read()?,
            };
            if is_interrupt_key(&event) {
                break;
            }
            // Only a release immediately after the press can activate a symbol.
            let pressed_symbol = pending_symbol_click.take();
            let find_interactive = search.open
                && link_picker.is_none()
                && !query.open
                && !response.visible
                && grep_input.is_none();
            let mouse_to_find = if let Event::Mouse(mouse) = &event {
                mouse_position = Some((mouse.column, mouse.row));
                let over_find = find_interactive && search.popup.contains_mouse(*mouse);
                match mouse.kind {
                    MouseEventKind::Down(MouseButton::Left) => {
                        left_button_in_find = Some(over_find);
                        if over_find {
                            search.focus(scroll);
                        } else {
                            search.focused = false;
                        }
                        over_find
                    }
                    MouseEventKind::Drag(MouseButton::Left) => {
                        left_button_in_find.unwrap_or(over_find)
                    }
                    MouseEventKind::Up(MouseButton::Left) => {
                        left_button_in_find.take().unwrap_or(over_find)
                    }
                    _ => over_find,
                }
            } else {
                false
            };
            let is_mouse = matches!(event, Event::Mouse(_));
            let interrupts_jump = match &event {
                Event::Key(key) => key.kind != KeyEventKind::Release,
                Event::Mouse(mouse) => {
                    !matches!(mouse.kind, MouseEventKind::Moved | MouseEventKind::Up(_))
                }
                _ => true,
            };
            let previous_click = if interrupts_jump {
                last_text_click.take()
            } else {
                None
            };
            match event {
                Event::Paste(value) if grep_input.is_some() => {
                    if grep_input.as_mut().unwrap().paste(&value) {
                        grep_deadline =
                            Some(std::time::Instant::now() + std::time::Duration::from_millis(150));
                    }
                }
                Event::Paste(value) if search.focused => {
                    if search.paste(&value) {
                        search.input_changed(std::time::Instant::now());
                    }
                }
                Event::Paste(path) => {
                    let path = path.trim_end_matches(['\r', '\n']);
                    if !path.is_empty() {
                        open_target = Some(path.to_owned());
                        pasted_path = true;
                    }
                }
                Event::Mouse(mouse) if mouse_to_find => {
                    let position = (mouse.column, mouse.row).into();
                    match mouse.kind {
                        MouseEventKind::Down(MouseButton::Left)
                            if search
                                .popup
                                .close_button()
                                .is_some_and(|button| button.contains(position)) =>
                        {
                            find_action = Some(FindAction::Cancel);
                        }
                        MouseEventKind::Down(MouseButton::Left)
                            if mouse.row == search.popup.area.y =>
                        {
                            search.popup.drag = Some(mouse.column - search.popup.area.x);
                        }
                        MouseEventKind::Down(MouseButton::Left) => {
                            if let Some(index) = search
                                .popup
                                .item_at(mouse)
                                .filter(|&index| search.is_selectable(index))
                            {
                                let nearby_was_expanded = search.nearby.expanded;
                                find_target = search.select_result(index);
                                clicked_nearby_result =
                                    nearby_was_expanded && search.nearby_hit().is_some();
                            }
                        }
                        MouseEventKind::Drag(MouseButton::Left) => {
                            if let Some(offset) = search.popup.drag {
                                search.popup.position =
                                    Some((mouse.column.saturating_sub(offset), mouse.row));
                            }
                        }
                        MouseEventKind::Up(MouseButton::Left) => search.popup.drag = None,
                        MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                            let (batch, next) = read_scroll_batch(mouse, |mouse| {
                                (wheel_step(mouse.kind).is_some()
                                    || mouse.kind == MouseEventKind::Moved)
                                    && search.popup.contains_mouse(mouse)
                            })?;
                            pending_event = next;
                            for step in batch.iter().filter_map(|mouse| wheel_step(mouse.kind)) {
                                find_target = search.move_result(step);
                            }
                        }
                        _ => (),
                    }
                }
                Event::Mouse(mouse)
                    if (wheel_step(mouse.kind).is_some()
                        || image_state.is_some() && mouse.kind == MouseEventKind::Moved)
                        && (document.tensor.is_some()
                            || link_picker.is_none()
                                && !query.open
                                && !response.visible
                                && !code_hover.contains(mouse.column, mouse.row)) =>
                {
                    use crate::history_view::HistoryView;

                    let tensor = document.tensor.is_some();
                    let in_history = document.file_history.is_some();
                    let history_pane = HistoryView::mouse_in_preview(mouse, area);
                    let (batch, next) = read_scroll_batch(mouse, |mouse| {
                        (wheel_step(mouse.kind).is_some() || mouse.kind == MouseEventKind::Moved)
                            && (!find_interactive || !search.popup.contains_mouse(mouse))
                            && (tensor || !code_hover.contains(mouse.column, mouse.row))
                            && (!in_history
                                || mouse.kind == MouseEventKind::Moved
                                || HistoryView::mouse_in_preview(mouse, area) == history_pane)
                    })?;
                    pending_event = next;
                    let last = batch.last().unwrap();
                    mouse_position = Some((last.column, last.row));
                    let steps = batch.iter().filter_map(|mouse| wheel_step(mouse.kind));
                    if let Some(view) = document.hex.as_mut() {
                        view.wheel(steps);
                        rendered_width = None;
                    } else if let Some(view) = document.tensor.as_mut() {
                        view.wheel(steps);
                        rendered_width = None;
                    } else if let Some(view) = document.directory_view.as_mut() {
                        for mouse in batch
                            .into_iter()
                            .filter(|mouse| wheel_step(mouse.kind).is_some())
                        {
                            if let Err(error) = view.mouse(mouse, area) {
                                status = format!(" {error:#} ");
                            }
                        }
                        rendered_width = None;
                    } else if let Some(view) = document.file_history.as_mut() {
                        if let Some(preview) = history_pane {
                            if let Err(error) = view.wheel(preview, steps) {
                                status = format!(" {error:#} ");
                            }
                            rendered_width = None;
                        }
                    } else {
                        scroll_document(
                            &mut scroll,
                            max_scroll,
                            height,
                            document.json.as_mut(),
                            steps,
                        );
                    }
                }
                Event::Key(key) if key.kind != KeyEventKind::Release && document.hex.is_some() => {
                    let hex = document.hex.as_mut().unwrap();
                    if !hex.editing() && matches!(key.code, KeyCode::Char('q') | KeyCode::Esc | KeyCode::Backspace) {
                        if history.is_empty() && document.original_view.is_none() {
                            break;
                        }
                        go_back = true;
                    } else {
                        hex.key(key.code);
                        rendered_width = None;
                    }
                }
                Event::Mouse(mouse) if document.hex.is_some() => {
                    let hex = document.hex.as_mut().unwrap();
                    match mouse.kind {
                        MouseEventKind::Down(MouseButton::Left)
                            if bar_max > 0 && area.width >= 5 && area.height > 2
                                && mouse.column == area.right() - 2
                                && mouse.row > area.y && mouse.row < area.bottom() - 1 =>
                        {
                            dragging_scrollbar = true;
                            hex.scroll_to(scrollbar_position(mouse.row, area, bar_max));
                            rendered_width = None;
                        }
                        MouseEventKind::Drag(MouseButton::Left) if dragging_scrollbar => {
                            hex.scroll_to(scrollbar_position(mouse.row, area, bar_max));
                            rendered_width = None;
                        }
                        MouseEventKind::Up(MouseButton::Left) => dragging_scrollbar = false,
                        MouseEventKind::Down(MouseButton::Left)
                            if mouse.column >= area.x + 2 && mouse.row > area.y =>
                        {
                            hex.click(
                                usize::from(mouse.column - area.x - 2),
                                usize::from(mouse.row - area.y - 1),
                            );
                            rendered_width = None;
                        }
                        _ => {}
                    }
                }
                Event::Key(key)
                    if key.kind != KeyEventKind::Release && document.tensor.is_some() =>
                {
                    let tensor = document.tensor.as_mut().unwrap();
                    if !tensor.is_editing()
                        && matches!(
                            key.code,
                            KeyCode::Char('q') | KeyCode::Esc | KeyCode::Backspace
                        )
                    {
                        go_back = true;
                    } else if tensor.key(key) {
                        rendered_width = None;
                    }
                }
                Event::Mouse(mouse) if document.tensor.is_some() => {
                    let tensor = document.tensor.as_mut().unwrap();
                    if mouse.kind == MouseEventKind::Down(MouseButton::Left)
                        && mouse.column >= area.x + 2
                        && mouse.row > area.y
                    {
                        tensor.click(
                            usize::from(mouse.column - area.x - 2),
                            usize::from(mouse.row - area.y - 1),
                        );
                    }
                    rendered_width = None;
                }
                Event::Key(key)
                    if key.kind != KeyEventKind::Release
                        && key.code == KeyCode::Esc
                        && !search.focused
                        && code_hover.visible() =>
                {
                    code_hover.dismiss()
                }
                Event::Mouse(mouse)
                    if matches!(
                        mouse.kind,
                        MouseEventKind::ScrollDown | MouseEventKind::ScrollUp
                    ) && code_hover.scroll(
                        mouse.column,
                        mouse.row,
                        matches!(mouse.kind, MouseEventKind::ScrollDown),
                    ) => {}
                Event::Mouse(mouse) if code_hover.contains(mouse.column, mouse.row) => {}
                Event::FocusLost => {
                    if let Some(player) = &mut movie {
                        player.suspend();
                    }
                    code_hover.dismiss();
                    left_button_in_find = None;
                    search.popup.drag = None;
                    if let Some(view) = document.directory_view.as_mut() {
                        view.set_marker_focus(false);
                    }
                    for (parent, ..) in &mut history {
                        if let Some(view) = parent.directory_view.as_mut() {
                            view.set_marker_focus(false);
                        }
                    }
                    focused = false;
                }
                Event::FocusGained => {
                    check_file = true;
                    refresh_directories_on_focus(&mut document, &mut history);
                }
                Event::Key(key) if key.kind != KeyEventKind::Release && link_picker.is_some() => {
                    let picker = link_picker.as_mut().unwrap();
                    let mut navigate = matches!(
                        key.code,
                        KeyCode::Left
                            | KeyCode::Right
                            | KeyCode::Up
                            | KeyCode::Down
                            | KeyCode::Tab
                            | KeyCode::BackTab
                            | KeyCode::PageUp
                            | KeyCode::PageDown
                            | KeyCode::Home
                            | KeyCode::End
                    );
                    let mut close = false;
                    match key.code {
                        KeyCode::Esc if !picker.filter.is_empty() => picker.clear_filter(),
                        KeyCode::Esc => close = true,
                        KeyCode::Backspace => {
                            picker.edit_filter(None);
                            navigate = true;
                        }
                        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            picker.clear_filter()
                        }
                        KeyCode::Char(character)
                            if !key.modifiers.intersects(
                                KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
                            ) =>
                        {
                            picker.edit_filter(Some(character));
                            navigate = true;
                        }
                        KeyCode::Left | KeyCode::Right => picker.switch_page(),
                        KeyCode::Down => picker.move_by(1),
                        KeyCode::Tab if key.modifiers.contains(KeyModifiers::SHIFT) => {
                            picker.move_by(-1)
                        }
                        KeyCode::Tab => picker.move_by(1),
                        KeyCode::Up | KeyCode::BackTab => picker.move_by(-1),
                        KeyCode::PageDown => picker.move_by(
                            isize::try_from(picker.area.height.saturating_sub(2).max(1)).unwrap(),
                        ),
                        KeyCode::PageUp => picker.move_by(
                            -isize::try_from(picker.area.height.saturating_sub(2).max(1)).unwrap(),
                        ),
                        KeyCode::Home => picker.select_edge(false),
                        KeyCode::End => picker.select_edge(true),
                        KeyCode::Enter if picker.selected_target().is_some() => {
                            open_target = picker.selected_target();
                            selected.clone_from(&open_target);
                            close = true;
                        }
                        _ => {}
                    }
                    if navigate {
                        if let Some(line) = picker.document_line(&links, &document, scroll) {
                            scroll = line.saturating_sub(1).min(max_scroll);
                        }
                    }
                    if close {
                        link_picker = None;
                    }
                }
                Event::Mouse(mouse) if link_picker.is_some() => {
                    let picker = link_picker.as_mut().unwrap();
                    match mouse.kind {
                        MouseEventKind::ScrollDown => picker.scroll_by(1),
                        MouseEventKind::ScrollUp => picker.scroll_by(-1),
                        MouseEventKind::Moved => {
                            if let Some(index) = picker.item_at(mouse.column, mouse.row) {
                                picker.state.select(Some(index));
                            }
                        }
                        MouseEventKind::Down(MouseButton::Left) => {
                            if let Some(index) = picker.item_at(mouse.column, mouse.row) {
                                picker.state.select(Some(index));
                                open_target = picker.selected_target();
                                selected.clone_from(&open_target);
                                link_picker = None;
                            } else if !picker.area.contains((mouse.column, mouse.row).into()) {
                                link_picker = None;
                            }
                        }
                        _ => {}
                    }
                }
                Event::Key(key) if key.kind != KeyEventKind::Release && query.open => {
                    match key.code {
                        KeyCode::Esc | KeyCode::Tab => query.open = false,
                        KeyCode::Enter if !query.busy() && !query.input.trim().is_empty() => {
                            query.submit(&document.source);
                            query.open = false;
                            response.visible = true;
                            response.initialized = false;
                            response.moved = false;
                            response.wide_started = None;
                            response.lines.clear();
                            response.scroll = 0;
                        }
                        KeyCode::Backspace => {
                            query.input.pop();
                        }
                        KeyCode::Char(c)
                            if !key
                                .modifiers
                                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                                && query.input.chars().count()
                                    < crate::query::MAX_QUESTION_CHARS =>
                        {
                            query.input.push(c);
                        }
                        _ => {}
                    }
                }
                Event::Key(key) if key.kind != KeyEventKind::Release && response.visible => {
                    match key.code {
                        KeyCode::Esc | KeyCode::Tab | KeyCode::Char('q') => {
                            response.visible = false;
                            response.drag = None;
                        }
                        KeyCode::Char('?') => query.open_prompt(&document.source),
                        KeyCode::Char('l')
                            if key.modifiers.contains(KeyModifiers::CONTROL) && !query.busy() =>
                        {
                            query = crate::query::Query::new(model);
                            response.visible = false;
                        }
                        KeyCode::Left | KeyCode::Char('h') => response.move_by(-2, 0, area),
                        KeyCode::Right | KeyCode::Char('l') => response.move_by(2, 0, area),
                        KeyCode::Up | KeyCode::Char('k') => response.move_by(0, -1, area),
                        KeyCode::Down | KeyCode::Char('j') => response.move_by(0, 1, area),
                        KeyCode::PageUp => response.scroll = response.scroll.saturating_sub(10),
                        KeyCode::PageDown => response.scroll = response.scroll.saturating_add(10),
                        KeyCode::Home => response.scroll = 0,
                        KeyCode::End => response.scroll = usize::MAX,
                        _ => {}
                    }
                }
                Event::Key(key) if key.kind != KeyEventKind::Release && grep_input.is_some() => {
                    let input = grep_input.as_mut().unwrap();
                    match key.code {
                        KeyCode::Esc => {
                            grep_input = None;
                            grep_deadline = None;
                            match apply_grep(
                                document.directory_view.as_mut(),
                                grep_snapshot.as_ref(),
                                None,
                            ) {
                                Ok(()) => status.clear(),
                                Err(error) => status = format!(" {error:#} "),
                            }
                            grep_snapshot = None;
                            rendered_width = None;
                        }
                        KeyCode::Enter => {
                            let query = input.input.clone();
                            grep_input = None;
                            grep_deadline = None;
                            match apply_grep(
                                document.directory_view.as_mut(),
                                grep_snapshot.as_ref(),
                                Some(&query),
                            ) {
                                Ok(()) => {
                                    status.clear();
                                    rendered_width = None;
                                }
                                Err(error) => status = format!(" {error:#} "),
                            }
                            grep_snapshot = None;
                        }
                        _ if input.edit_input(key) => {
                            grep_deadline = Some(
                                std::time::Instant::now() + std::time::Duration::from_millis(150),
                            );
                        }
                        _ => (),
                    }
                }
                Event::Key(key)
                    if key.kind != KeyEventKind::Release
                        && document.directory_view.is_some()
                        && key.code == KeyCode::Char('g')
                        && key.modifiers.contains(KeyModifiers::CONTROL) =>
                {
                    grep_snapshot = Some(document.directory_view.as_ref().unwrap().grep_snapshot());
                    grep_input = Some(Search::default());
                    search.focused = false;
                }
                Event::Key(key)
                    if key.kind != KeyEventKind::Release
                        && search.open
                        && (search.focused || key.code == KeyCode::Esc) =>
                {
                    match key.code {
                        KeyCode::Esc => find_action = Some(FindAction::Cancel),
                        KeyCode::Enter => find_action = Some(FindAction::Accept),
                        KeyCode::Tab | KeyCode::BackTab => search.focused = false,
                        KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down
                            if key.modifiers.contains(KeyModifiers::ALT) =>
                        {
                            let (dx, dy) = match key.code {
                                KeyCode::Left => (-2, 0),
                                KeyCode::Right => (2, 0),
                                KeyCode::Up => (0, -1),
                                _ => (0, 1),
                            };
                            search.popup.position = Some((
                                search.popup.area.x.saturating_add_signed(dx),
                                search.popup.area.y.saturating_add_signed(dy),
                            ));
                        }
                        KeyCode::Up => find_target = search.move_result(-1),
                        KeyCode::Down => find_target = search.move_result(1),
                        KeyCode::PageUp | KeyCode::PageDown => {
                            let borders_and_header =
                                2 + u16::from(search.popup.pinned_file.is_some());
                            let page = isize::from(
                                search
                                    .popup
                                    .area
                                    .height
                                    .saturating_sub(borders_and_header)
                                    .max(1) as i16,
                            );
                            find_target = search.move_result(if key.code == KeyCode::PageUp {
                                -page
                            } else {
                                page
                            });
                        }
                        _ if search.edit_input(key) => {
                            search.input_changed(std::time::Instant::now());
                        }
                        _ => (),
                    }
                }
                Event::Key(key)
                    if key.kind != KeyEventKind::Release
                        && key.code == KeyCode::Esc
                        && document
                            .directory_view
                            .as_mut()
                            .is_some_and(|view| view.clear_text_selection()) =>
                {
                    status.clear();
                }
                Event::Key(key)
                    if key.kind != KeyEventKind::Release
                        && key.code == KeyCode::Esc
                        && selection.active() =>
                {
                    selection = crate::text_selection::Selection::default();
                    status.clear();
                }
                Event::Key(key)
                    if key.kind != KeyEventKind::Release
                        && key.code == KeyCode::Char('d')
                        && key.modifiers.contains(KeyModifiers::CONTROL) =>
                {
                    match url::Url::from_directory_path(&working_directory) {
                        Ok(target) => {
                            open_target = Some(target.to_string());
                            open_directory_all = true;
                        }
                        Err(()) => status = " Could not open the working directory ".into(),
                    }
                }
                Event::Key(key)
                    if key.kind != KeyEventKind::Release
                        && document.directory_view.is_some()
                        && !key
                            .modifiers
                            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                        && (matches!(
                            key.code,
                            KeyCode::Up
                                | KeyCode::Down
                                | KeyCode::Left
                                | KeyCode::Right
                                | KeyCode::Tab
                                | KeyCode::Enter
                                | KeyCode::Esc
                                | KeyCode::Backspace
                                | KeyCode::Home
                                | KeyCode::End
                                | KeyCode::PageUp
                                | KeyCode::PageDown
                                | KeyCode::Char('j' | 'k' | 'f' | 'r' | 'd' | 'q' | 'a' | ' ')
                        ) || matches!(key.code, KeyCode::Char('c' | 'e' | 'n' | 'p'))
                            && document
                                .directory_view
                                .as_ref()
                                .is_some_and(|view| view.has_focused_directory_diff())) =>
                {
                    match document.directory_view.as_mut().unwrap().key(key.code) {
                        Ok(crate::directory_view::Action::Open(path)) => {
                            open_target = Some(
                                url::Url::from_file_path(path)
                                    .map_err(|_| anyhow::anyhow!("Invalid file path"))?
                                    .to_string(),
                            )
                        }
                        Ok(crate::directory_view::Action::Preview) => {
                            open_target = Some("mdcat-directory-diff:".into())
                        }
                        Ok(crate::directory_view::Action::Close) => {
                            if history.is_empty() {
                                break;
                            }
                            go_back = true;
                        }
                        Ok(crate::directory_view::Action::None) => (),
                        Err(error) => status = format!(" {error:#} "),
                    }
                    rendered_width = None;
                }
                Event::Key(key)
                    if key.kind != KeyEventKind::Release
                        && document.file_history.is_some()
                        && !(matches!(key.code, KeyCode::Char('b' | 'c'))
                            && key.modifiers.contains(KeyModifiers::CONTROL)) =>
                {
                    match document.file_history.as_mut().unwrap().key(key) {
                        Ok(crate::history_view::Action::Open) => {
                            open_target = Some("mdcat-history-diff:".into())
                        }
                        Ok(crate::history_view::Action::Close) => go_back = true,
                        Ok(crate::history_view::Action::None) => (),
                        Err(error) => status = format!(" {error:#} "),
                    }
                    rendered_width = None;
                }
                Event::Key(key)
                    if key.kind != KeyEventKind::Release
                        && key.code == KeyCode::Char('t')
                        && key.modifiers.contains(KeyModifiers::CONTROL) =>
                {
                    if let Some(path) = counterpart(&document.path) {
                        if history
                            .last()
                            .is_some_and(|(previous, ..)| previous.path == path)
                        {
                            go_back = true;
                        } else {
                            open_target = Some(
                                url::Url::from_file_path(path)
                                    .map_err(|_| anyhow::anyhow!("Invalid file path"))?
                                    .to_string(),
                            );
                        }
                    } else {
                        status = " No matching source or header in this directory ".into();
                    }
                }
                Event::Key(key)
                    if key.kind != KeyEventKind::Release
                        && key.code == KeyCode::Char('h')
                        && key.modifiers.contains(KeyModifiers::CONTROL) =>
                {
                    open_target = Some("mdcat-history:".into());
                }
                Event::Key(key)
                    if key.kind != KeyEventKind::Release
                        && key.code == KeyCode::Char('f')
                        && key.modifiers.contains(KeyModifiers::CONTROL) =>
                {
                    search.open_for(&document, scroll);
                    dragging_scrollbar = false;
                    selection.dragging = false;
                }
                Event::Key(key)
                    if key.kind != KeyEventKind::Release
                        && key.code == KeyCode::Char('b')
                        && key.modifiers.contains(KeyModifiers::CONTROL) =>
                {
                    if document.blame.is_some() {
                        go_back = true;
                    } else {
                        open_target = Some("mdcat-blame:".into());
                    }
                }
                Event::Key(key)
                    if key.kind != KeyEventKind::Release
                        && key.code == KeyCode::Char('o')
                        && key.modifiers.contains(KeyModifiers::CONTROL) =>
                {
                    let original = document.input.clone();
                    let render_settings = Settings {
                        terminal_size: pulldown_cmark_mdcat::TerminalSize {
                            columns: width,
                            ..settings.terminal_size
                        },
                        terminal_capabilities: pulldown_cmark_mdcat::TerminalProgram::Ansi
                            .capabilities(),
                        syntax_set: settings.syntax_set,
                        theme: settings.theme.clone(),
                        syntax_theme: settings.syntax_theme.clone(),
                    };
                    let source_start = if document.can_format() || document.is_formatted() {
                        anchor_line_with_table_width(
                            &document,
                            "L1",
                            &render_settings,
                            resources,
                            options,
                            table_width,
                        )?
                        .unwrap_or(0)
                    } else {
                        0
                    };
                    match document.toggle_formatting() {
                        Ok(_) => {
                            highlighted_source_line = None;
                            highlighted_row = None;
                            status.clear();
                            if scroll > source_start {
                                let anchor = source_start
                                    + formatted_line_position(
                                        &original,
                                        &document.input,
                                        scroll - source_start,
                                    );
                                scroll = source_line_scroll(anchor, height);
                            }
                            rendered_width = None;
                            selected = None;
                            search = Search::default();
                        }
                        Err(error) => status = format!(" {error:#} "),
                    }
                }
                Event::Key(key)
                    if key.kind != KeyEventKind::Release
                        && key.code == KeyCode::Char('n')
                        && key.modifiers.contains(KeyModifiers::CONTROL) =>
                {
                    if document.is_directory
                        || document.is_build_view
                        || document.parquet.is_some()
                        || document.movie
                        || document.image.is_some()
                        || mdcat::gguf_view::ttt::matches(&document.path)
                        || !document.path.is_file()
                    {
                        status = " No editable file in this window ".into();
                    } else {
                        let was_json_cursor = document.json.as_ref().map(|json| json.cursor);
                        let result = edit_in_nano(&mut terminal, &document.path);
                        match crate::navigation::Document::load(document.path.clone(), options) {
                            Ok(mut reloaded) => {
                                if let (Some(json), Some(cursor)) =
                                    (reloaded.json.as_mut(), was_json_cursor)
                                {
                                    json.select_row(cursor);
                                }
                                if rendered_width.is_some() && document.language == reloaded.language {
                                    source_reload = highlights.take_reload(&mut document.input, &mut text);
                                }
                                document = reloaded;
                                rendered_width = None;
                                selected = None;
                                query = crate::query::Query::new(model);
                                response.visible = false;
                            }
                            Err(error) => status = format!(" Failed to reload: {error:#} "),
                        }
                        match result {
                            Ok(exit) if exit.success() => {}
                            Ok(exit) => status = format!(" nano exited with {exit} "),
                            Err(error) => status = format!(" Could not open nano: {error:#} "),
                        }
                    }
                }
                Event::Key(key)
                    if key.kind != KeyEventKind::Release
                        && key.modifiers == KeyModifiers::ALT
                        && matches!(key.code, KeyCode::Up | KeyCode::Down)
                        && show_working_tree_status =>
                {
                    change_jump = Some(key.code == KeyCode::Down);
                }
                Event::Key(key)
                    if key.kind != KeyEventKind::Release
                        && !key
                            .modifiers
                            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                        && !search.query.is_empty()
                        && matches!(key.code, KeyCode::Esc | KeyCode::Left | KeyCode::Right) =>
                {
                    if key.code == KeyCode::Esc {
                        search = Search::default();
                        status.clear();
                    } else if let Some(line) = search.next(key.code == KeyCode::Right) {
                        scroll = source_line_scroll(line, height).min(max_scroll);
                        if let Some(json) = document.json.as_mut() {
                            json.select_row(line);
                        }
                    }
                }
                Event::Key(key)
                    if key.kind != KeyEventKind::Release
                        && !key
                            .modifiers
                            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                        && matches!(key.code, KeyCode::Char('n' | 'N'))
                        && !search.matches.is_empty() =>
                {
                    if let Some(line) = search.next(key.code == KeyCode::Char('n')) {
                        scroll = source_line_scroll(line, height).min(max_scroll);
                        if let Some(json) = document.json.as_mut() {
                            json.select_row(line);
                        }
                    }
                }
                Event::Key(key)
                    if key.kind != KeyEventKind::Release
                        && !key
                            .modifiers
                            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                        && (document.is_directory || document.is_build_view)
                        && matches!(
                            key.code,
                            KeyCode::Up
                                | KeyCode::Down
                                | KeyCode::PageUp
                                | KeyCode::PageDown
                                | KeyCode::Char('j' | 'k')
                                | KeyCode::Enter
                        ) =>
                {
                    if key.code == KeyCode::Enter {
                        open_target = selected.clone();
                    } else if matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) {
                        let forward = key.code == KeyCode::PageDown;
                        if let Some(link) =
                            directory_page_selection(&links, selected.as_deref(), forward, height)
                        {
                            selected = Some(link.target.clone());
                            scroll = if forward {
                                scroll.saturating_add(height.max(1))
                            } else {
                                scroll.saturating_sub(height.max(1))
                            };
                            scroll = cursor_scroll(link.line, scroll.min(max_scroll), height)
                                .min(max_scroll);
                        }
                    } else if let Some(link) = directory_move_selection(
                        &links,
                        selected.as_deref(),
                        matches!(key.code, KeyCode::Down | KeyCode::Char('j')),
                    ) {
                        selected = Some(link.target.clone());
                        scroll = cursor_scroll(link.line, scroll, height).min(max_scroll);
                    }
                }
                Event::Key(key)
                    if key.kind != KeyEventKind::Release
                        && !key
                            .modifiers
                            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                        && document.diff.is_some()
                        && matches!(
                            key.code,
                            KeyCode::Enter | KeyCode::Char(' ' | 'c' | 'e' | 'n' | 'p' | 'v')
                        ) =>
                {
                    let diff = document.diff.as_mut().unwrap();
                    match key.code {
                        KeyCode::Enter | KeyCode::Char(' ') => {
                            if let Some(header) = diff.toggle(scroll, false) {
                                scroll = header;
                                rendered_width = None;
                            }
                        }
                        KeyCode::Char('c' | 'e') => {
                            scroll = diff.fold_all(key.code == KeyCode::Char('c'));
                            rendered_width = None;
                        }
                        KeyCode::Char('v') => {
                            if let Some(source) = diff.toggle_view_mode() {
                                document.source = source.to_owned();
                                document.input = document.source.clone();
                                scroll = 0;
                                selection = crate::text_selection::Selection::default();
                                rendered_width = None;
                            }
                        }
                        KeyCode::Char('n' | 'p') => {
                            scroll = diff.next_file(scroll, key.code == KeyCode::Char('n'))
                        }
                        _ => {}
                    }
                    status.clear();
                }
                Event::Key(key)
                    if key.kind != KeyEventKind::Release
                        && !key
                            .modifiers
                            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                        && document.json.is_some()
                        && (!document.has_inline_model_metadata()
                            || (scroll < document.json.as_ref().unwrap().row_count()
                                && !matches!(
                                    key.code,
                                    KeyCode::End
                                        | KeyCode::Char('G')
                                        | KeyCode::PageDown
                                        | KeyCode::PageUp
                                )
                                && !(matches!(key.code, KeyCode::Down | KeyCode::Char('j'))
                                    && document.json.as_ref().unwrap().cursor + 1
                                        >= document.json.as_ref().unwrap().row_count())))
                        && matches!(
                            key.code,
                            KeyCode::Up
                                | KeyCode::Down
                                | KeyCode::Left
                                | KeyCode::Right
                                | KeyCode::PageUp
                                | KeyCode::PageDown
                                | KeyCode::Home
                                | KeyCode::End
                                | KeyCode::Enter
                                | KeyCode::Char(' ')
                                | KeyCode::Char('j')
                                | KeyCode::Char('k')
                                | KeyCode::Char('c')
                                | KeyCode::Char('e')
                                | KeyCode::Char('g')
                                | KeyCode::Char('G')
                                | KeyCode::Char('b')
                        ) =>
                {
                    let json = document.json.as_mut().unwrap();
                    let mut changed = false;
                    match key.code {
                        KeyCode::Up | KeyCode::Char('k') => json.move_by(-1),
                        KeyCode::Down | KeyCode::Char('j') => json.move_by(1),
                        KeyCode::PageUp | KeyCode::Char('b') => {
                            json.move_by(-(height.max(1) as isize))
                        }
                        KeyCode::PageDown => json.move_by(height.max(1) as isize),
                        KeyCode::Home | KeyCode::Char('g') => json.cursor = 0,
                        KeyCode::End | KeyCode::Char('G') => json.end(),
                        KeyCode::Enter | KeyCode::Char(' ') => changed = json.toggle(json.cursor),
                        KeyCode::Left => {
                            (go_back, changed) = json_left(json, !history.is_empty());
                        }
                        KeyCode::Right => changed = json.expand(),
                        KeyCode::Char('c') => {
                            json.fold_all(true);
                            changed = true;
                        }
                        KeyCode::Char('e') => {
                            json.fold_all(false);
                            changed = true;
                        }
                        _ => {}
                    }
                    scroll = cursor_scroll(json.cursor, scroll, height);
                    if changed {
                        rendered_width = None;
                    }
                    status.clear();
                }
                Event::Key(key) if key.kind != KeyEventKind::Release => match key.code {
                    KeyCode::Char('q') | KeyCode::Esc => {
                        if history.is_empty() && document.original_view.is_none() {
                            break;
                        }
                        go_back = true;
                    }
                    KeyCode::Char(' ' | 'm' | 'r') | KeyCode::Left | KeyCode::Right | KeyCode::Home
                        if document.movie =>
                    {
                        if let Some(player) = &mut movie {
                            player.key(key.code);
                        }
                    }
                    KeyCode::Char('+' | '=' | '-')
                        if matches!(
                            document.image,
                            Some(crate::image_view::ImageSource::Svg(_))
                        ) && !key
                            .modifiers
                            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                    {
                        if let Some(view) = image_state.as_mut() {
                            view.zoom(key.code != KeyCode::Char('-'), &mut scroll);
                        }
                    }
                    KeyCode::Left | KeyCode::Right
                        if image_state.as_mut().zip(image_picker).is_some_and(
                            |(view, picker)| view.pan(picker, key.code == KeyCode::Right),
                        ) => {}
                    KeyCode::Backspace | KeyCode::Left => go_back = true,
                    KeyCode::Tab | KeyCode::BackTab => {
                        let targets = available_links(&document, options);
                        link_picker = Some(LinkPicker::for_document(
                            targets,
                            &document,
                            selected.as_deref(),
                            hover_first_row.unwrap_or(0),
                        ));
                        dragging_scrollbar = false;
                    }
                    KeyCode::Char('?') => {
                        query.open_prompt(&document.source);
                    }
                    KeyCode::Down | KeyCode::Char('j') => scroll = scroll.saturating_add(1),
                    KeyCode::Up | KeyCode::Char('k') => scroll = scroll.saturating_sub(1),
                    KeyCode::PageDown | KeyCode::Char(' ') => {
                        scroll = scroll.saturating_add(height.max(1))
                    }
                    KeyCode::PageUp | KeyCode::Char('b') => {
                        scroll = scroll.saturating_sub(height.max(1))
                    }
                    KeyCode::Char('v')
                        if document.web.as_ref().is_some_and(|web| web.mode.is_some()) =>
                    {
                        let web = document.web.as_mut().unwrap();
                        let full_page = web.mode == Some(mdcat::ArticleView::Article);
                        (document.input, web.mode) = mdcat::web_input(
                            &mut web.assets,
                            &document.source,
                            mdcat::RenderOptions {
                                full_page,
                                ..options
                            },
                        )?;
                        scroll = 0;
                        rendered_width = None;
                        selected = None;
                        search = Search::default();
                        selection = crate::text_selection::Selection::default();
                        table_sorts.clear();
                        status.clear();
                    }
                    KeyCode::Home | KeyCode::Char('g') => scroll = 0,
                    KeyCode::End | KeyCode::Char('G') => {
                        if let Some(view) = document.parquet.as_mut() {
                            scroll = view.end()?;
                        } else {
                            scroll = max_scroll;
                        }
                    }
                    _ => {}
                },
                Event::Mouse(_) if query.open => {}
                Event::Mouse(mouse) if response.visible => match mouse.kind {
                    MouseEventKind::Down(MouseButton::Left)
                        if mouse.row == response.area.y
                            && response.area.contains((mouse.column, mouse.row).into()) =>
                    {
                        response.drag = Some((mouse.column - response.area.x, 0));
                    }
                    MouseEventKind::Drag(MouseButton::Left) => {
                        if let Some((x, y)) = response.drag {
                            response.moved = true;
                            response.area.x = mouse.column.saturating_sub(x);
                            response.area.y = mouse.row.saturating_sub(y);
                            response.fit(area);
                        }
                    }
                    MouseEventKind::Up(MouseButton::Left) => response.drag = None,
                    MouseEventKind::ScrollDown => {
                        response.scroll = response.scroll.saturating_add(3)
                    }
                    MouseEventKind::ScrollUp => response.scroll = response.scroll.saturating_sub(3),
                    _ => {}
                },
                Event::Mouse(mouse) if document.directory_view.is_some() => {
                    if let Some((path, line)) = document
                        .directory_view
                        .as_ref()
                        .unwrap()
                        .grep_target_at(mouse, area)
                    {
                        let finalized = if let Some(input) = grep_input.as_ref() {
                            let result = apply_grep(
                                document.directory_view.as_mut(),
                                grep_snapshot.as_ref(),
                                Some(&input.input),
                            );
                            match result {
                                Ok(()) => {
                                    grep_input = None;
                                    grep_deadline = None;
                                    grep_snapshot = None;
                                    status.clear();
                                    rendered_width = None;
                                    true
                                }
                                Err(error) => {
                                    grep_deadline = None;
                                    status = format!(" {error:#} ");
                                    false
                                }
                            }
                        } else {
                            true
                        };
                        if finalized {
                            if let Ok(mut url) = url::Url::from_file_path(path) {
                                if let Some(line) = line {
                                    url.set_fragment(Some(&format!("L{line}")));
                                }
                                open_target = Some(url.to_string());
                            } else {
                                status = " Invalid file path ".into();
                            }
                        }
                    } else if !matches!(mouse.kind, MouseEventKind::Moved) {
                        match document.directory_view.as_mut().unwrap().mouse(mouse, area) {
                            Ok(crate::directory_view::Action::Open(path)) => {
                                open_target = Some(
                                    url::Url::from_file_path(path)
                                        .map_err(|_| anyhow::anyhow!("Invalid file path"))?
                                        .to_string(),
                                );
                            }
                            Ok(crate::directory_view::Action::Preview) => {
                                open_target = Some("mdcat-directory-diff:".into());
                            }
                            Ok(_) => (),
                            Err(error) => status = format!(" {error:#} "),
                        }
                        rendered_width = None;
                    }
                }
                Event::Mouse(mouse) if document.file_history.is_some() => {
                    if !matches!(
                        mouse.kind,
                        MouseEventKind::Moved | MouseEventKind::Up(_) | MouseEventKind::Drag(_)
                    ) {
                        if let Err(error) =
                            document.file_history.as_mut().unwrap().mouse(mouse, area)
                        {
                            status = format!(" {error:#} ");
                        }
                        rendered_width = None;
                    }
                }
                Event::Mouse(mouse) => match mouse.kind {
                    MouseEventKind::Down(MouseButton::Left)
                        if change_arrows && mouse.row == area.y =>
                    {
                        change_jump = change_arrow_at(area, mouse.column);
                    }
                    MouseEventKind::Down(MouseButton::Left)
                        if pinned_mouse_row(mouse.row).is_some()
                            && mouse.column >= area.x + 2
                            && mouse.column < area.right().saturating_sub(2) =>
                    {
                        pinned_table_click = Some((
                            mouse.column,
                            mouse.row,
                            pinned_mouse_row(mouse.row).unwrap(),
                        ));
                        selection = crate::text_selection::Selection::default();
                    }
                    MouseEventKind::Up(MouseButton::Left) if pinned_table_click.is_some() => {
                        let (x, y, row) = pinned_table_click.take().unwrap();
                        if (x, y) == (mouse.column, mouse.row) {
                            let col = usize::from(x - area.x - 2);
                            let target =
                                crate::table_chart::header_at(&markdown_table_bounds, row, col)
                                    .map(|(table, column)| (false, table, column))
                                    .or_else(|| {
                                        crate::table_chart::header_at(&text_table_bounds, row, col)
                                            .map(|(table, column)| (true, table, column))
                                    });
                            if let Some((is_text, table, column)) = target {
                                let sorts = if is_text {
                                    &mut text_table_sorts
                                } else {
                                    &mut table_sorts
                                };
                                let descending = sorts.get(&table).is_some_and(
                                    |sort: &crate::table_chart::Sort| {
                                        sort.column == column && !sort.descending
                                    },
                                );
                                sorts
                                    .insert(table, crate::table_chart::Sort { column, descending });
                                rendered_width = None;
                                status = if descending {
                                    " Sorted descending ".into()
                                } else {
                                    " Sorted ascending ".into()
                                };
                            }
                        }
                    }
                    MouseEventKind::Down(MouseButton::Left)
                        if image_state
                            .as_mut()
                            .is_some_and(|view| view.toggle_at(mouse.column, mouse.row)) =>
                    {
                        scroll = 0;
                        selection = crate::text_selection::Selection::default();
                    }
                    MouseEventKind::Down(MouseButton::Left)
                        if max_scroll > 0
                            && area.width >= 5
                            && area.height > 2
                            && mouse.column == area.right() - 2
                            && mouse.row > area.y
                            && mouse.row < area.bottom() - 1 =>
                    {
                        selection = crate::text_selection::Selection::default();
                        dragging_scrollbar = true;
                        scroll = scrollbar_position(mouse.row, area, max_scroll);
                    }
                    MouseEventKind::Down(MouseButton::Left)
                        if pinned_header.is_some()
                            && mouse.row == area.y + 1
                            && mouse.column >= area.x + 2
                            && mouse.column < area.right().saturating_sub(2) =>
                    {
                        if let Some(diff) = document.diff.as_mut() {
                            if let Some(header) = diff.toggle(pinned_header.unwrap(), true) {
                                scroll = header;
                                rendered_width = None;
                            }
                        }
                    }
                    MouseEventKind::Down(MouseButton::Left)
                        if mouse.column >= area.x + 2
                            && mouse.column < area.right().saturating_sub(2)
                            && mouse.row > area.y
                            && mouse.row < area.bottom().saturating_sub(1) =>
                    {
                        let point = crate::text_selection::Point::at(
                            mouse.column,
                            mouse.row,
                            selection_area,
                            selection_scroll,
                        );
                        if mouse.modifiers.is_empty() {
                            if let Some(word) = double_clicked_word(
                                previous_click,
                                point,
                                std::time::Instant::now(),
                                document.lines(&text),
                            ) {
                                search.open_for(&document, scroll);
                                search.find_word(word, point);
                                selection = Default::default();
                                code_hover.dismiss();
                                status.clear();
                                continue;
                            }
                            pending_symbol_click = code_hover
                                .destination_at(mouse.column, mouse.row)
                                .map(|target| ((mouse.column, mouse.row), target.to_owned()));
                        }
                        selection.start(point, mouse.modifiers.contains(KeyModifiers::CONTROL));
                        selection.constrain_table(&table_bounds);
                        if let Some(diff) = &document.diff {
                            selection.constrain_diff(diff.selection_bounds());
                        }
                        status.clear();
                    }
                    MouseEventKind::Drag(MouseButton::Left) if selection.dragging => {
                        selection.extend(crate::text_selection::Point::at(
                            mouse.column,
                            mouse.row,
                            selection_area,
                            selection_scroll,
                        ));
                    }
                    MouseEventKind::Up(MouseButton::Left) if selection.dragging => {
                        selection.extend(crate::text_selection::Point::at(
                            mouse.column,
                            mouse.row,
                            selection_area,
                            selection_scroll,
                        ));
                        selection.dragging = false;
                        if selection.active() {
                            let contents = selection.contents(document.lines(&text));
                            if !contents.is_empty() {
                                status = match crate::text_selection::copy(&contents) {
                                    Ok(()) => " Selection copied · Esc: clear ".into(),
                                    Err(error) => format!(" Could not copy selection: {error:#} "),
                                };
                            }
                        } else if let Some((_, target)) = pressed_symbol.filter(|(position, _)| {
                            *position == (mouse.column, mouse.row) && mouse.modifiers.is_empty()
                        }) {
                            open_target = Some(target);
                            code_hover.dismiss();
                            selection = crate::text_selection::Selection::default();
                        } else if mouse.column >= area.x + 2
                            && mouse.column < area.right().saturating_sub(2)
                            && mouse.row > area.y
                            && mouse.row < area.bottom().saturating_sub(1)
                        {
                            let row = table_body_scroll
                                + usize::from(mouse.row.saturating_sub(table_body_area.y + 1));
                            let target = crate::table_chart::header_at(
                                &markdown_table_bounds,
                                row,
                                usize::from(mouse.column - area.x - 2),
                            )
                            .map(|(table, column)| (false, table, column))
                            .or_else(|| {
                                crate::table_chart::header_at(
                                    &text_table_bounds,
                                    row,
                                    usize::from(mouse.column - area.x - 2),
                                )
                                .map(|(table, column)| (true, table, column))
                            });
                            if let Some((is_text, table, column)) = target {
                                let sorts = if is_text {
                                    &mut text_table_sorts
                                } else {
                                    &mut table_sorts
                                };
                                let descending = sorts.get(&table).is_some_and(
                                    |sort: &crate::table_chart::Sort| {
                                        sort.column == column && !sort.descending
                                    },
                                );
                                sorts
                                    .insert(table, crate::table_chart::Sort { column, descending });
                                selection = crate::text_selection::Selection::default();
                                rendered_width = None;
                                status = if descending {
                                    " Sorted descending ".into()
                                } else {
                                    " Sorted ascending ".into()
                                };
                                continue;
                            }
                            let folded = document
                                .diff
                                .as_mut()
                                .and_then(|diff| diff.toggle(row, true));
                            if folded.is_some() {
                                rendered_width = None;
                            } else {
                                open_target = link_at(
                                    &links,
                                    table_body_area,
                                    table_body_scroll,
                                    mouse.column,
                                    mouse.row,
                                )
                                .map(|link| link.target.clone())
                                .or_else(|| document.web.as_ref()?.hit(mouse.column, mouse.row, table_body_area, table_body_scroll));
                            }
                            if open_target.is_none() && folded.is_none() && mouse.modifiers.is_empty() {
                                let point = crate::text_selection::Point::at(
                                    mouse.column, mouse.row, selection_area, selection_scroll,
                                );
                                last_text_click = Some((point, std::time::Instant::now()));
                            }
                            if open_target.is_none() {
                                if let Some(json) = document.json.as_mut() {
                                    let row = scroll + usize::from(mouse.row - area.y - 1);
                                    // Clamp to real rows rather than a click below the document.
                                    let old = json.cursor;
                                    json.cursor = row;
                                    if row < json.row_count() {
                                        if json.toggle(row) {
                                            rendered_width = None;
                                        }
                                    } else {
                                        json.cursor = old;
                                    }
                                }
                            }
                        }
                    }
                    MouseEventKind::Drag(MouseButton::Left) if dragging_scrollbar => {
                        scroll = scrollbar_position(mouse.row, area, max_scroll);
                    }
                    MouseEventKind::Down(MouseButton::Left) => {
                        selection = crate::text_selection::Selection::default();
                    }
                    MouseEventKind::Up(MouseButton::Left) => dragging_scrollbar = false,
                    _ => {}
                },
                _ => {}
            }
            if clicked_nearby_result || matches!(find_action, Some(FindAction::Accept)) {
                if search.pending_until.is_some() {
                    find_target = search.finish_pending(document.lines(&text));
                }
                if let Some(hit) = search.nearby_hit() {
                    find_action = None;
                    if let Ok(mut url) = url::Url::from_file_path(hit.path.as_path()) {
                        url.set_fragment(Some(&format!("L{}", hit.line)));
                        open_target = Some(url.to_string());
                        find_query = Some(search.query.clone());
                    } else {
                        status = " Could not open the search result path ".into();
                    }
                } else if search.can_expand()
                    && (search.results.is_empty() || search.nearby.selected.is_some())
                {
                    match search.nearby.state {
                        NearbyState::Idle => {
                            search.nearby.start(&search.query);
                            search.nearby.expand();
                            find_action = None;
                        }
                        NearbyState::Running(_) => find_action = None,
                        _ => (),
                    }
                }
            }
            if let Some(action) = find_action {
                search.open = false;
                search.focused = false;
                search.popup.drag = None;
                search.nearby.reset();
                match action {
                    FindAction::Cancel => {
                        search.pending_until = None;
                        search.query.clone_from(&search.original_query);
                        search.rebuild(document.lines(&text));
                        search.current = search
                            .original_current
                            .filter(|index| *index < search.matches.len());
                    }
                    FindAction::Accept => {
                        find_target = search.selected_line();
                        status = if search.query.is_empty() {
                            String::new()
                        } else {
                            format!(" {} matches for '{}' ", search.matches.len(), search.query)
                        };
                        if search.matches.is_empty() && !search.query.is_empty() {
                            zero_match_notice = Some((std::time::Instant::now(), status.clone()));
                            search.query.clear();
                            search.current = None;
                        }
                    }
                }
            }
            if let Some(forward) = change_jump {
                if let Some(row) = change_nav.jump(forward, scroll, height, max_scroll) {
                    selection = crate::text_selection::Selection::default();
                    highlighted_source_line = None;
                    highlighted_row = None;
                    status.clear();
                    if let Some(json) = document.json.as_mut() {
                        json.select_row(row);
                    }
                }
            } else if interrupts_jump && change_nav.animation.take().is_some() {
                change_nav.selected = None;
            }
            if let Some(line) = find_target {
                scroll = source_line_scroll(line, height).min(max_scroll);
                if let Some(json) = document.json.as_mut() {
                    json.select_row(line);
                }
            }
            if is_mouse && rendered_width.is_some() {
                if let Some(json) = document.json.as_mut() {
                    if json.cursor < scroll {
                        json.cursor = scroll;
                    }
                    if json.cursor >= scroll + height.max(1) {
                        json.cursor = scroll + height.max(1) - 1;
                    }
                    json.select_row(json.cursor);
                }
            }
            if go_back {
                let previous = document
                    .original_view
                    .take()
                    .map(|(doc, position, selection)| (*doc, position, selection))
                    .or_else(|| {
                        history.pop().map(|(doc, position, selection, opened)| {
                            opened_at = opened;
                            (doc, position, selection)
                        })
                    });
                if let Some((previous, position, selection)) = previous {
                    grep_input = None;
                    grep_snapshot = None;
                    grep_deadline = None;
                    document = previous;
                    if let Some(view) = document.directory_view.as_mut() {
                        view.set_marker_focus(true);
                        if let Err(error) = view.refresh() {
                            status = format!(" {error:#} ");
                        }
                    }
                    scroll = position;
                    selected = selection;
                    rendered_width = None;
                    pending_anchor = None;
                    highlighted_source_line = None;
                    highlighted_row = None;
                    status.clear();
                    dragging_scrollbar = false;
                    query = crate::query::Query::new(model);
                    response.visible = false;
                    search = Search::default();
                }
            }
            if let Some(target) = open_target {
                if document.is_web()
                    && !pasted_path
                    && !open_directory_all
                    && !document.can_open(&target)
                {
                    status = " Only HTTP and HTTPS links are available on web pages ".into();
                    continue;
                }
                if let Some(tensor) = document.tensor.as_mut() {
                    tensor.clear_hover();
                }
                if !pasted_path && matches!(target.as_str(), "mdcat-blame:" | "mdcat-history:") {
                    let source = document
                        .original_view
                        .as_ref()
                        .map_or(&document, |(doc, _, _)| doc.as_ref());
                    let next = if target == "mdcat-blame:" {
                        source.open_blame()
                    } else {
                        source.open_history()
                    };
                    match next {
                        Ok(next) => {
                            grep_input = None;
                            grep_snapshot = None;
                            grep_deadline = None;
                            highlighted_source_line = None;
                            highlighted_row = None;
                            document.suspended_source = highlights.suspend(&mut text, &mut links);
                            let mut previous = std::mem::replace(&mut document, next);
                            document.original_view =
                                Some(previous.original_view.take().unwrap_or_else(|| {
                                    (Box::new(previous), scroll, selected.take())
                                }));
                            scroll = 0;
                            rendered_width = None;
                            selected = None;
                            dragging_scrollbar = false;
                            search = Search::default();
                            status.clear();
                        }
                        Err(error) => status = format!(" {error:#} "),
                    }
                    continue;
                }
                if !pasted_path && document.toggle_disassembly(&target) {
                    if let Some(link) = links.iter().find(|link| link.target == target) {
                        scroll = cursor_scroll(link.line, scroll, height);
                    }
                    rendered_width = None;
                    selected = Some(target);
                    status.clear();
                    continue;
                }
                let build_page = (!pasted_path)
                    .then(|| document.build_page(&target))
                    .flatten();
                if !pasted_path
                    && build_page.is_none()
                    && is_current_document_link(&document, &target)
                {
                    if open_directory_all {
                        if let Some(view) = document.directory_view.as_mut() {
                            match view.show_all() {
                                Ok(()) => status.clear(),
                                Err(error) => status = format!(" {error:#} "),
                            }
                        }
                        scroll = 0;
                        rendered_width = None;
                        selection = crate::text_selection::Selection::default();
                        continue;
                    }
                    let url = document.environment.base_url.join(&target)?;
                    pending_anchor = url
                        .fragment()
                        .filter(|fragment| !fragment.is_empty())
                        .map(|fragment| (fragment.to_owned(), find_query.is_none()));
                    if !document.is_web()
                        && pending_anchor
                            .as_ref()
                            .and_then(|(anchor, _)| crate::navigation::source_line(anchor))
                            .is_some()
                    {
                        document.show_source(options);
                    }
                    if pending_anchor.is_none() {
                        highlighted_source_line = None;
                        highlighted_row = None;
                        scroll = 0;
                    }
                    rendered_width = None;
                    dragging_scrollbar = false;
                    status.clear();
                    continue;
                }
                let result = (|| -> Result<_> {
                    if open_directory_all && document.is_web() {
                        return Ok((
                            crate::navigation::Document::load(working_directory.clone(), options)?,
                            None,
                        ));
                    }
                    if let Some(url) = mdcat::resources::web_url(&target) {
                        if document
                            .web
                            .as_ref()
                            .is_some_and(|web| web.is_image(&target))
                        {
                            return Ok((document.open_figure(url)?, None));
                        }
                        let next = crate::navigation::Document::load_web(url, options)?;
                        let anchor = next.environment.base_url.fragment().map(str::to_owned);
                        return Ok((next, anchor));
                    }
                    if pasted_path {
                        let (next, line) =
                            crate::navigation::Document::load_pasted_argument(&target, options)?;
                        return Ok((next, line.map(|line| format!("L{line}"))));
                    }
                    if let Some(page) = build_page {
                        return Ok((document.open_build_page(&target, page)?, None));
                    }
                    let anchor = url::Url::parse(&target)?
                        .fragment()
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    let source_link = anchor
                        .as_deref()
                        .and_then(crate::navigation::source_line)
                        .is_some();
                    let mut next = if let Some(index) = target.strip_prefix("mdcat-tensor:") {
                        document.open_tensor(index.parse()?, options)?
                    } else if let Some(index) = target.strip_prefix("mdcat-embedded:") {
                        document.open_embedded(index.parse()?, options)?
                    } else if target == "mdcat-directory-diff:" {
                        document.open_directory_diff()?
                    } else if target == "mdcat-history-diff:" {
                        document.open_history_diff()?
                    } else if crate::table_diff::paths(&target).is_some() {
                        document.open_file_diff(&target)?
                    } else if crate::git_links::commit_id(&target).is_some() {
                        document.open_commit(&target)?
                    } else {
                        let path = document.destination(&target)?;
                        let load = if source_link {
                            crate::navigation::Document::load_file
                        } else {
                            crate::navigation::Document::load
                        };
                        load(path, options)
                            .with_context(|| format!("Could not open link {target}"))?
                    };
                    if let Some(view) = next.directory_view.as_mut() {
                        if open_directory_all {
                            view.show_all()?;
                        } else if let Some(parent) = &document.directory_view {
                            view.inherit_filter(parent)?;
                        }
                    }
                    if source_link {
                        next.show_source(options);
                    }
                    Ok((next, anchor))
                })();
                match result {
                    Ok((next, anchor)) => {
                        grep_input = None;
                        grep_snapshot = None;
                        grep_deadline = None;
                        if let Some(view) = document.directory_view.as_mut() {
                            view.set_marker_focus(false);
                        }
                        document.suspended_source = highlights.suspend(&mut text, &mut links);
                        let previous = std::mem::replace(&mut document, next);
                        let previous_selection = selected.take();
                        history.push((previous, scroll, previous_selection, opened_at));
                        opened_at = std::time::Instant::now();
                        scroll = 0;
                        pending_anchor = anchor.map(|anchor| (anchor, find_query.is_none()));
                        highlighted_source_line = None;
                        highlighted_row = None;
                        rendered_width = None;
                        dragging_scrollbar = false;
                        status.clear();
                        query = crate::query::Query::new(model);
                        response.visible = false;
                        link_picker = None;
                        let popup_position = search.popup.position;
                        search = Search {
                            query: find_query.unwrap_or_default(),
                            ..Search::default()
                        };
                        if clicked_nearby_result {
                            search.popup.position = popup_position;
                            search.open_for(&document, scroll);
                            search.nearby.expanded = true;
                        }
                    }
                    Err(error) => status = format!(" {error:#} "),
                }
            }
        }
        Ok(())
    })();
    drop(terminal);
    let restore = restore_terminal();
    result?;
    restore?;
    #[cfg(unix)]
    if let Some(signal) = interrupt_signal.or_else(|| signals.pending().next()) {
        signal_hook::low_level::emulate_default_handler(signal)?;
    }
    Ok(())
}

fn edit_in_nano(
    terminal: &mut ratatui::DefaultTerminal,
    path: &std::path::Path,
) -> Result<std::process::ExitStatus> {
    restore_terminal()?;
    let shell = std::env::var_os("SHELL").map(std::path::PathBuf::from);
    let shell_name = shell
        .as_ref()
        .and_then(|path| path.file_name())
        .and_then(|name| name.to_str());
    let result = match (shell.as_deref(), shell_name) {
        (Some(shell), Some("zsh" | "bash")) => std::process::Command::new(shell)
            .arg("-ic")
            .arg("nano -- \"$1\"")
            .arg("mdcat-nano")
            .arg(path)
            .status(),
        (Some(shell), Some("fish")) => std::process::Command::new(shell)
            .arg("-ic")
            .arg("nano -- $argv[1]")
            .arg(path)
            .status(),
        _ => std::process::Command::new("nano")
            .arg("--")
            .arg(path)
            .status(),
    };
    *terminal = enter_terminal()?;
    Ok(result?)
}

fn draw_indexing_progress(
    frame: &mut ratatui::Frame<'_>,
    area: ratatui::layout::Rect,
    available: u16,
    status: Option<&str>,
) -> u16 {
    let Some(status) = status else {
        return available;
    };
    let width = Line::from(status).width() as u16;
    if available < width + 8 || area.height == 0 {
        return available;
    }
    frame.render_widget(
        Line::from(status),
        ratatui::layout::Rect::new(area.x + 2 + available - width, area.bottom() - 1, width, 1),
    );
    available - width - 2
}

fn zero_match_notice_style(
    elapsed: std::time::Duration,
    background: (u8, u8, u8),
    no_colour: bool,
) -> Style {
    let fade = elapsed
        .saturating_sub(std::time::Duration::from_millis(500))
        .as_secs_f32()
        .clamp(0.0, 1.0);
    if fade == 0.0 {
        return Style::default();
    }
    if no_colour {
        return if fade >= 0.5 {
            Style::default().add_modifier(ratatui::style::Modifier::DIM)
        } else {
            Style::default()
        };
    }
    let foreground =
        if u16::from(background.0) + u16::from(background.1) + u16::from(background.2) > 384 {
            (40, 40, 40)
        } else {
            (220, 220, 220)
        };
    let blend =
        |fg: u8, bg: u8| (f32::from(fg) + (f32::from(bg) - f32::from(fg)) * fade).round() as u8;
    Style::default().fg(Color::Rgb(
        blend(foreground.0, background.0),
        blend(foreground.1, background.1),
        blend(foreground.2, background.2),
    ))
}

fn double_clicked_word(
    previous: Option<(crate::text_selection::Point, std::time::Instant)>,
    point: crate::text_selection::Point,
    now: std::time::Instant,
    lines: &dyn crate::text_selection::Lines,
) -> Option<String> {
    let (last, time) = previous?;
    if last != point || now.duration_since(time) > std::time::Duration::from_millis(400) {
        return None;
    }
    point.word(lines)
}

#[derive(Default)]
struct Search {
    open: bool,
    focused: bool,
    input: String,
    cursor: usize,
    query: String,
    matches: Vec<(usize, usize, usize)>,
    results: Vec<usize>,
    current: Option<usize>,
    original_query: String,
    start_scroll: usize,
    original_current: Option<usize>,
    pending_until: Option<std::time::Instant>,
    clicked_word: Option<crate::text_selection::Point>,
    popup: FindPopup,
    nearby: NearbyFind,
}

#[derive(Default)]
struct FindPopup {
    area: ratatui::layout::Rect,
    position: Option<(u16, u16)>,
    drag: Option<u16>,
    offset: usize,
    pinned_file: Option<usize>,
}

enum FindAction {
    Accept,
    Cancel,
}

#[derive(Default)]
struct NearbyFind {
    scope: Option<crate::find_files::Scope>,
    state: NearbyState,
    expanded: bool,
    selected: Option<usize>,
}

#[derive(Default)]
enum NearbyState {
    #[default]
    Idle,
    Running(crate::find_files::Scan),
    Ready(Vec<crate::find_files::Row>),
    Failed(String),
}

impl NearbyFind {
    fn reset(&mut self) {
        self.state = NearbyState::Idle;
        self.expanded = false;
        self.selected = None;
    }

    fn start(&mut self, query: &str) {
        if let Some(scope) = &self.scope {
            self.state = match crate::find_files::Scan::start(scope.clone(), query.to_owned()) {
                Ok(scan) => NearbyState::Running(scan),
                Err(error) => NearbyState::Failed(error.to_string()),
            };
        }
    }

    fn expand(&mut self) {
        self.expanded = true;
        self.selected = match &self.state {
            NearbyState::Idle | NearbyState::Running(_) => Some(0),
            NearbyState::Ready(rows) => rows
                .iter()
                .position(|row| matches!(row, crate::find_files::Row::Hit(_))),
            NearbyState::Failed(_) => None,
        };
    }

    fn poll(&mut self) {
        let NearbyState::Running(scan) = &self.state else {
            return;
        };
        let Some(result) = scan.poll() else { return };
        self.state = match result {
            Ok(rows) => NearbyState::Ready(rows),
            Err(error) => NearbyState::Failed(error.to_string()),
        };
        if self.selected.is_some() {
            self.expand();
        }
    }

    fn row(&self, index: usize) -> Option<&crate::find_files::Row> {
        if let NearbyState::Ready(rows) = &self.state {
            rows.get(index)
        } else {
            None
        }
    }

    fn file_header_above(&self, index: usize) -> Option<usize> {
        use crate::find_files::Row;

        let NearbyState::Ready(rows) = &self.state else {
            return None;
        };
        if !self.expanded || !matches!(rows.get(index)?, Row::Hit(_)) {
            return None;
        }
        rows[..index]
            .iter()
            .rposition(|row| matches!(row, Row::File(_)))
    }
}

impl FindPopup {
    fn fit(&mut self, bounds: ratatui::layout::Rect, count: usize) {
        let width = (bounds.width / 3)
            .saturating_sub(4)
            .clamp(20, 80)
            .saturating_add(2)
            .min(bounds.width);
        let max_height = (bounds.height / 2).clamp(3, 14).min(bounds.height);
        let height = (count.max(1) + 2).min(usize::from(max_height)) as u16;
        let right_margin = (bounds.width / 10)
            .min(bounds.width - width)
            .saturating_sub(2);
        let (x, y) = self.position.unwrap_or((
            bounds.right() - width - right_margin,
            bounds.y + (bounds.height / 3).saturating_sub(8),
        ));
        self.area = ratatui::layout::Rect::new(
            x.clamp(bounds.x, bounds.right() - width),
            y.clamp(bounds.y, bounds.bottom() - height),
            width,
            height,
        );
    }

    fn contains_mouse(&self, mouse: MouseEvent) -> bool {
        self.area.contains((mouse.column, mouse.row).into())
    }

    fn item_at(&self, mouse: MouseEvent) -> Option<usize> {
        let inner = self.area.inner(ratatui::layout::Margin::new(1, 1));
        if !inner.contains((mouse.column, mouse.row).into()) {
            return None;
        }
        usize::from(mouse.row - inner.y)
            .checked_sub(usize::from(self.pinned_file.is_some()))
            .map(|row| self.offset + row)
    }

    fn close_button(&self) -> Option<ratatui::layout::Rect> {
        (self.area.width >= 15 && self.area.height > 0).then(|| {
            // The right-aligned title leaves one border glyph after [x].
            ratatui::layout::Rect::new(self.area.right() - 5, self.area.y, 3, 1)
        })
    }
}

impl Search {
    fn open_for(&mut self, document: &crate::navigation::Document, scroll: usize) {
        self.focus(scroll);
        if self.open {
            return;
        }
        self.open = true;
        self.input.clone_from(&self.query);
        self.cursor = self.input.len();
        self.original_query.clone_from(&self.query);
        self.original_current = self.current;
        self.nearby.scope = (document.image.is_none()
            && document.tensor.is_none()
            && !document.has_inline_model_metadata()
            && document.path.is_file())
        .then(|| crate::find_files::Scope {
            source: document.path.clone(),
            project: document.commits.root.clone(),
        });
        self.nearby.reset();
        if self.current.is_none() {
            self.first_at_or_after(scroll);
        }
    }

    fn focus(&mut self, scroll: usize) {
        if !self.focused {
            self.start_scroll = scroll;
            self.focused = true;
        }
    }

    fn paste(&mut self, value: &str) -> bool {
        // The prompt is a single line. Keep spaces within the paste and ignore
        // trailing line endings copied from a terminal or editor.
        let value: String = value
            .trim_end_matches(['\r', '\n'])
            .replace("\r\n", "\n")
            .chars()
            .filter_map(|ch| match ch {
                '\r' | '\n' | '\t' => Some(' '),
                ch if !ch.is_control() => Some(ch),
                _ => None,
            })
            .collect();
        if value.is_empty() {
            return false;
        }
        self.input.insert_str(self.cursor, &value);
        self.cursor += value.len();
        true
    }

    fn input_changed(&mut self, now: std::time::Instant) {
        self.query.clone_from(&self.input);
        self.popup.offset = 0;
        self.nearby.reset();
        self.matches.clear();
        self.results.clear();
        self.current = None;
        let delay = match self.query.chars().count() {
            0 => None,
            1 => Some(2500),
            2 => Some(1000),
            3 => Some(250),
            _ => Some(100),
        };
        self.pending_until = delay.map(|ms| now + std::time::Duration::from_millis(ms));
    }

    fn find_word(&mut self, word: String, point: crate::text_selection::Point) {
        self.input = word;
        self.cursor = self.input.len();
        let now = std::time::Instant::now();
        self.input_changed(now);
        // Run after lazy documents have indexed the remaining rows, without typing delay.
        self.pending_until = Some(now);
        self.clicked_word = Some(point);
    }

    fn finish_pending(&mut self, text: &dyn crate::text_selection::Lines) -> Option<usize> {
        self.pending_until = None;
        self.rebuild(text);
        if let Some(point) = self.clicked_word.take() {
            self.current = self.matches.iter().position(|&(row, start, end)| {
                row == point.row && (start..end).contains(&point.column)
            });
            // The clicked match is already visible. Keep the viewport in place.
            return None;
        }
        self.first_at_or_after(self.start_scroll)
    }

    fn prompt(&self, prefix: &str, width: usize) -> (String, usize) {
        let mut start = 0;
        while start < self.cursor
            && prefix.len() + Line::raw(&self.input[start..self.cursor]).width() >= width
        {
            start += self.input[start..].chars().next().unwrap().len_utf8();
        }
        let cursor = (prefix.len() + Line::raw(&self.input[start..self.cursor]).width())
            .min(width.saturating_sub(1));
        (format!("{prefix}{} ", &self.input[start..]), cursor)
    }

    fn move_cursor(&mut self, forward: bool) {
        if forward {
            if let Some(c) = self.input[self.cursor..].chars().next() {
                self.cursor += c.len_utf8();
            }
        } else if let Some(c) = self.input[..self.cursor].chars().next_back() {
            self.cursor -= c.len_utf8();
        }
    }

    fn edit_input(&mut self, key: event::KeyEvent) -> bool {
        match key.code {
            KeyCode::Left => self.move_cursor(false),
            KeyCode::Right => self.move_cursor(true),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.input.len(),
            KeyCode::Backspace if self.cursor > 0 => {
                let end = self.cursor;
                self.move_cursor(false);
                self.input.drain(self.cursor..end);
                return true;
            }
            KeyCode::Delete if self.cursor < self.input.len() => {
                let start = self.cursor;
                self.move_cursor(true);
                self.input.drain(start..self.cursor);
                self.cursor = start;
                return true;
            }
            KeyCode::Char('u')
                if key.modifiers.contains(KeyModifiers::CONTROL) && !self.input.is_empty() =>
            {
                self.input.clear();
                self.cursor = 0;
                return true;
            }
            KeyCode::Char(c)
                if !key.modifiers.intersects(
                    KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
                ) && !c.is_control() =>
            {
                self.input.insert(self.cursor, c);
                self.cursor += c.len_utf8();
                return true;
            }
            _ => (),
        }
        false
    }

    fn rebuild(&mut self, text: &dyn crate::text_selection::Lines) {
        self.matches.clear();
        self.results.clear();
        self.current = None;
        if self.query.is_empty() {
            return;
        }
        let Ok(pattern) = crate::find_files::literal_pattern(&self.query) else {
            return;
        };
        for line in 0..text.len() {
            let Some(text) = text.get(line) else { continue };
            let first = self.matches.len();
            let content = text
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>();
            for found in pattern.find_iter(&content) {
                let start = Line::raw(&content[..found.start()]).width();
                let end = start + Line::raw(found.as_str()).width();
                if end > start {
                    self.matches.push((line, start, end));
                }
            }
            if self.matches.len() != first {
                self.results.push(first);
            }
        }
    }

    fn first_at_or_after(&mut self, line: usize) -> Option<usize> {
        if self.matches.is_empty() {
            return None;
        }
        let index = self.matches.partition_point(|entry| entry.0 < line) % self.matches.len();
        self.current = Some(index);
        Some(self.matches[index].0)
    }

    fn selected_line(&self) -> Option<usize> {
        self.matches.get(self.current?).map(|entry| entry.0)
    }

    fn selected_result(&self) -> Option<usize> {
        if let Some(nearby) = self.nearby.selected {
            return Some(self.results.len() + nearby);
        }
        self.results
            .partition_point(|&first| first <= self.current.unwrap_or(0))
            .checked_sub(1)
    }

    fn select_result(&mut self, index: usize) -> Option<usize> {
        if let Some(&first) = self.results.get(index) {
            self.nearby.selected = None;
            self.current = Some(first);
            return self.selected_line();
        }
        if self.is_selectable(index) {
            if matches!(self.nearby.state, NearbyState::Idle) {
                self.nearby.start(&self.query);
            }
            if self.nearby.expanded {
                self.nearby.selected = Some(index - self.results.len());
            } else {
                self.nearby.expand();
            }
        }
        None
    }

    fn move_result(&mut self, rows: isize) -> Option<usize> {
        let last = self.popup_rows().checked_sub(1)?;
        let Some(selected) = self.selected_result() else {
            let first = (0..=last).find(|&index| self.is_selectable(index))?;
            return self.select_result(first);
        };
        let target = selected.saturating_add_signed(rows).min(last);
        let next = if rows < 0 {
            (0..=target)
                .rev()
                .find(|&index| self.is_selectable(index))
                .or_else(|| (target..selected).find(|&index| self.is_selectable(index)))
        } else {
            (target..=last)
                .find(|&index| self.is_selectable(index))
                .or_else(|| {
                    (selected.saturating_add(1)..target)
                        .rev()
                        .find(|&index| self.is_selectable(index))
                })
        }?;
        self.select_result(next)
    }

    fn can_expand(&self) -> bool {
        self.nearby.scope.is_some() && !self.query.is_empty() && self.pending_until.is_none()
    }

    fn popup_rows(&self) -> usize {
        self.results.len()
            + if self.can_expand() {
                match &self.nearby.state {
                    NearbyState::Ready(rows) if self.nearby.expanded => rows.len().max(1),
                    _ => 1,
                }
            } else {
                0
            }
    }

    fn is_selectable(&self, index: usize) -> bool {
        if index < self.results.len() {
            return true;
        }
        let index = index - self.results.len();
        self.can_expand()
            && match &self.nearby.state {
                NearbyState::Idle | NearbyState::Running(_) => index == 0,
                NearbyState::Ready(rows) if !self.nearby.expanded => index == 0 && !rows.is_empty(),
                _ => matches!(self.nearby.row(index), Some(crate::find_files::Row::Hit(_))),
            }
    }

    fn update_nearby(&mut self) {
        if !self.open || !self.can_expand() {
            return;
        }
        if matches!(self.nearby.state, NearbyState::Idle) {
            self.nearby.start(&self.query);
        }
        self.nearby.poll();
        if self.results.is_empty()
            && !self.nearby.expanded
            && !matches!(self.nearby.state, NearbyState::Idle)
        {
            self.nearby.expand();
        }
    }

    fn nearby_hit(&self) -> Option<&crate::find_files::Hit> {
        match self.nearby.row(self.nearby.selected?)? {
            crate::find_files::Row::Hit(hit) => Some(hit),
            _ => None,
        }
    }

    fn draw_popup(
        &mut self,
        frame: &mut ratatui::Frame<'_>,
        bounds: ratatui::layout::Rect,
        text: &dyn crate::text_selection::Lines,
        no_colour: bool,
        dark: bool,
    ) {
        let count = self.popup_rows();
        self.popup.fit(bounds, count);
        let area = self.popup.area;
        let close_button = self.popup.close_button();
        let input_width =
            close_button.map_or(area.width.saturating_sub(2), |button| button.x - area.x - 2);
        let (prompt, cursor) = self.prompt(" Find: ", usize::from(input_width));
        let mut block = popup_block(no_colour)
            .padding(Padding::new(0, 1, 0, 0))
            .title(prompt);
        if !self.focused {
            let inactive_border = if no_colour {
                Style::default().add_modifier(ratatui::style::Modifier::DIM)
            } else {
                Style::default().fg(Color::Rgb(120, 120, 120))
            };
            block = block.border_style(inactive_border);
        }
        if close_button.is_some() {
            block = block.title_top(Line::raw("[x]─").right_aligned());
        }
        let inner = block.inner(area);
        let visible = usize::from(inner.height);
        let selected = self.selected_result();
        let mut offset = selected
            .map_or(self.popup.offset, |selected| {
                cursor_scroll(selected, self.popup.offset, visible)
            })
            .min(count.saturating_sub(visible));
        let file_header = |offset: usize| {
            if visible < 2 {
                return None;
            }
            let local_rows = self.results.len();
            self.nearby
                .file_header_above(offset.checked_sub(local_rows)?)
                .map(|index| local_rows + index)
        };
        let mut pinned_file = file_header(offset);
        if pinned_file.is_some() && selected.is_some_and(|index| index == offset + visible - 1) {
            offset += 1;
            pinned_file = file_header(offset);
        }
        self.popup.offset = offset;
        self.popup.pinned_file = pinned_file;
        let lines = if count == 0 {
            let message = if self.pending_until.is_some() {
                "Searching…"
            } else if !self.query.is_empty() {
                "No matches"
            } else {
                ""
            };
            vec![Line::raw(message)]
        } else {
            if let Some(selected) = selected.filter(|&index| index < self.results.len()) {
                block = block.title_bottom(
                    Line::raw(format!(" {}/{} ", selected + 1, self.results.len())).right_aligned(),
                );
            }
            let hint_style = if no_colour {
                Style::default().add_modifier(ratatui::style::Modifier::DIM)
            } else {
                let gray = if dark { 191 } else { 80 };
                Style::default().fg(Color::Rgb(gray, gray, gray))
            };
            let body_height = visible - usize::from(pinned_file.is_some());
            pinned_file
                .into_iter()
                .chain((offset..count).take(body_height))
                .filter_map(|index| {
                    self.popup_line(
                        index,
                        selected == Some(index),
                        text,
                        usize::from(inner.width),
                        no_colour,
                        hint_style,
                    )
                })
                .collect()
        };
        frame.render_widget(Clear, area);
        frame.render_widget(Paragraph::new(lines).block(block), area);
        if self.focused && area.width > 2 && area.height > 0 {
            frame.set_cursor_position((area.x + 1 + cursor as u16, area.y));
        }
    }

    fn popup_line(
        &self,
        index: usize,
        selected: bool,
        text: &dyn crate::text_selection::Lines,
        width: usize,
        no_colour: bool,
        hint_style: Style,
    ) -> Option<Line<'static>> {
        use crate::find_files::Row;
        use ratatui::{style::Modifier, text::Span};

        let marker = if selected { '›' } else { ' ' };
        let result = |number: usize, digits: usize, line: &Line<'_>, hit| {
            let prefix = format!("{marker} {number:>digits$}: ");
            let available = width.saturating_sub(digits + 4);
            let mut spans = vec![Span::raw(prefix)];
            spans.extend(find_snippet(line, hit, available, no_colour));
            Line::from(spans)
        };
        if let Some(&first) = self.results.get(index) {
            let (row, start, end) = self.matches[first];
            return Some(result(
                row + 1,
                text.len().to_string().len(),
                text.get(row)?.as_ref(),
                start..end,
            ));
        }
        let index = index - self.results.len();
        Some(match &self.nearby.state {
            NearbyState::Idle | NearbyState::Running(_) => {
                Line::styled(format!("{marker} … find nearby …"), hint_style)
            }
            NearbyState::Failed(error) => Line::raw(format!("Nearby search failed: {error}")),
            NearbyState::Ready(rows) if rows.is_empty() => {
                Line::styled("no nearby matches", hint_style)
            }
            NearbyState::Ready(rows) if !self.nearby.expanded => {
                let count = rows.iter().filter(|row| matches!(row, Row::Hit(_))).count();
                // A trailing notice marks matches omitted by the search limit.
                let more = if matches!(rows.last(), Some(Row::Notice(_))) {
                    "+"
                } else {
                    ""
                };
                Line::styled(format!("{marker} … nearby ({count}{more}) …"), hint_style)
            }
            NearbyState::Ready(rows) => match rows.get(index)? {
                Row::File(label) => {
                    let label = format!(" {label} ");
                    let rule = "─".repeat(width.saturating_sub(Line::raw(label.as_str()).width()));
                    let style = if no_colour {
                        Style::default().add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(Color::Blue)
                    };
                    Line::from(vec![Span::styled(label, style), Span::raw(rule)])
                }
                Row::Hit(hit) => result(
                    hit.line,
                    hit.line.to_string().len(),
                    &Line::raw(&hit.text),
                    hit.columns.clone(),
                ),
                Row::Notice(message) => Line::raw(*message),
            },
        })
    }

    fn next(&mut self, forward: bool) -> Option<usize> {
        let count = self.matches.len();
        if count == 0 {
            return None;
        }
        let index = match self.current {
            Some(index) if forward => (index + 1) % count,
            Some(index) => (index + count - 1) % count,
            None if forward => 0,
            None => count - 1,
        };
        self.current = Some(index);
        Some(self.matches[index].0)
    }

    fn displayed_matches(&self) -> &[(usize, usize, usize)] {
        if self.open {
            &self.matches
        } else {
            &[]
        }
    }

    fn highlight(
        &self,
        frame: &mut ratatui::Frame<'_>,
        area: ratatui::layout::Rect,
        scroll: usize,
        no_colour: bool,
    ) {
        let matches = self.displayed_matches();
        if matches.is_empty() {
            return;
        }
        let height = usize::from(area.height.saturating_sub(2));
        let width = usize::from(area.width.saturating_sub(4));
        let style = if no_colour {
            Style::default().add_modifier(ratatui::style::Modifier::REVERSED)
        } else {
            Style::default().fg(Color::Black).bg(Color::Yellow)
        };
        let first = matches.partition_point(|&(line, _, _)| line < scroll);
        for &(line, start, end) in matches[first..]
            .iter()
            .take_while(|&&(line, _, _)| line < scroll + height)
        {
            if start >= width {
                continue;
            }
            let end = end.min(width);
            frame.buffer_mut().set_style(
                ratatui::layout::Rect::new(
                    area.x + 2 + start as u16,
                    area.y + 1 + (line - scroll) as u16,
                    (end - start) as u16,
                    1,
                ),
                style,
            );
        }
        if area.width > 2 && self.nearby.selected.is_none() {
            if let Some(row) = self
                .selected_line()
                .and_then(|row| row.checked_sub(scroll))
                .filter(|&row| row < height)
            {
                let marker = if no_colour {
                    Style::default()
                } else {
                    Style::default().fg(Color::Yellow)
                };
                frame.buffer_mut()[(area.x + 1, area.y + 1 + row as u16)]
                    .set_symbol("›")
                    .set_style(marker);
            }
        }
    }
}

fn find_snippet(
    line: &Line<'_>,
    hit: std::ops::Range<usize>,
    width: usize,
    no_colour: bool,
) -> Vec<ratatui::text::Span<'static>> {
    use ratatui::{style::Modifier, text::Span};
    use unicode_segmentation::UnicodeSegmentation;
    use unicode_width::UnicodeWidthStr;

    let mut matched = Style::default().add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
    if !no_colour {
        matched = matched.fg(Color::Yellow);
    }
    let content = line.to_string();
    let start = if hit.end > width {
        hit.start.saturating_sub(width / 3)
    } else {
        0
    };
    let mut spans = Vec::new();
    let mut used = usize::from(start > 0 && width > 1);
    if used > 0 {
        spans.push(Span::raw("…"));
    }
    let tail = width > used + hit.len() && line.width() > start + width.saturating_sub(used);
    let limit = width - usize::from(tail);
    let mut column = 0;
    for grapheme in content.graphemes(true) {
        let before = column;
        let cells = grapheme.width();
        column += cells;
        if column <= start {
            continue;
        }
        if used + cells > limit {
            break;
        }
        let style = if before < hit.end && column > hit.start {
            matched
        } else {
            Style::default()
        };
        if let Some(span) = spans.last_mut().filter(|span| span.style == style) {
            span.content.to_mut().push_str(grapheme);
        } else {
            spans.push(Span::styled(grapheme.to_owned(), style));
        }
        used += cells;
    }
    if tail {
        spans.push(Span::raw("…"));
    }
    spans
}

fn cursor_scroll(cursor: usize, scroll: usize, height: usize) -> usize {
    if cursor < scroll {
        cursor
    } else if cursor >= scroll + height.max(1) {
        cursor + 1 - height.max(1)
    } else {
        scroll
    }
}

fn directory_move_selection<'a>(
    links: &'a [pulldown_cmark_mdcat::ratatui::LinkRegion],
    selected: Option<&str>,
    forward: bool,
) -> Option<&'a pulldown_cmark_mdcat::ratatui::LinkRegion> {
    let mut entries = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for link in links {
        if seen.insert(link.target.as_str()) {
            entries.push(link);
        }
    }
    if entries.is_empty() {
        return None;
    }
    let index = selected.and_then(|target| entries.iter().position(|link| link.target == target));
    let index = match (index, forward) {
        (Some(index), true) => (index + 1).min(entries.len() - 1),
        (Some(index), false) => index.saturating_sub(1),
        (None, _) => 0,
    };
    Some(entries[index])
}

fn directory_page_selection<'a>(
    links: &'a [pulldown_cmark_mdcat::ratatui::LinkRegion],
    selected: Option<&str>,
    forward: bool,
    height: usize,
) -> Option<&'a pulldown_cmark_mdcat::ratatui::LinkRegion> {
    let mut entries = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for link in links {
        if seen.insert(link.target.as_str()) {
            entries.push(link);
        }
    }
    let current = selected
        .and_then(|target| entries.iter().find(|link| link.target == target))
        .copied()
        .or_else(|| entries.first().copied())?;
    let destination = if forward {
        current.line.saturating_add(height.max(1))
    } else {
        current.line.saturating_sub(height.max(1))
    };
    if forward {
        entries
            .iter()
            .find(|link| link.line >= destination)
            .copied()
            .or_else(|| entries.last().copied())
    } else {
        entries
            .iter()
            .rev()
            .find(|link| link.line <= destination)
            .copied()
            .or_else(|| entries.first().copied())
    }
}

fn json_left(json: &mut crate::json_view::JsonView, has_parent: bool) -> (bool, bool) {
    if has_parent && json.cursor == 0 {
        (true, false)
    } else {
        (false, json.collapse())
    }
}

const EMPTY_LINK_NOTICE_DELAY: std::time::Duration = std::time::Duration::from_millis(250);
const EMPTY_LINK_NOTICE_FADE: std::time::Duration = std::time::Duration::from_millis(500);

/// Create display-only class headings for qualified methods whose owner is elsewhere.
fn group_qualified_methods(
    items: &mut Vec<crate::code_hover::DocumentSymbol>,
) -> std::collections::HashSet<(usize, String)> {
    use crate::scope_hint::SymbolKind;
    let mut synthetic = std::collections::HashSet::new();
    let mut groups: Vec<_> = items
        .iter()
        .filter(|item| item.kind == SymbolKind::Type)
        .map(|item| (item.line, item.name.clone()))
        .collect();
    let namespaces: Vec<_> = items
        .iter()
        .filter(|item| item.kind == SymbolKind::Namespace)
        .map(|item| item.name.clone())
        .collect();
    let mut headings = Vec::new();
    for item in items.iter_mut() {
        if item.kind != SymbolKind::Function {
            continue;
        }
        let Some((owner, member)) = crate::code_hover::qualified_method(&item.name) else {
            continue;
        };
        if namespaces.iter().any(|namespace| namespace == owner) {
            continue;
        }
        let owner = owner.to_owned();
        let member = member.to_owned();
        let group = item
            .container
            .clone()
            .or_else(|| groups.iter().find(|(_, name)| *name == owner).cloned())
            .unwrap_or_else(|| {
                let group = (item.line, owner.clone());
                groups.push(group.clone());
                synthetic.insert(group.clone());
                headings.push(crate::code_hover::DocumentSymbol {
                    name: owner.clone(),
                    line: item.line,
                    kind: SymbolKind::Type,
                    container: None,
                });
                group
            });
        item.container = Some(group);
        item.name = member;
    }
    items.extend(headings);
    synthetic
}

struct LinkPicker {
    targets: Vec<String>,
    rows: Vec<crate::link_tree::PickerRow>,
    file_rows: Vec<usize>,
    state: ListState,
    area: ratatui::layout::Rect,
    opened: std::time::Instant,
    preview_line: Option<usize>,
    other_page: Option<Box<LinkPicker>>,
    symbols_page: bool,
    symbols_loaded: bool,
    symbol_rows: Vec<usize>,
    all_rows: Vec<crate::link_tree::PickerRow>,
    all_symbol_rows: Vec<usize>,
    filter: String,
    filter_regex: Option<regex::Regex>,
}

impl LinkPicker {
    fn new(
        targets: Vec<String>,
        document: &crate::navigation::Document,
        selected: Option<&str>,
    ) -> Self {
        let labels: Vec<String> = targets
            .iter()
            .map(|target| {
                document
                    .link_label(target)
                    .expect("picker targets can be opened")
            })
            .collect();
        let rows = if document.is_web() {
            // Keep page order and make the visible link text searchable, even
            // when multiple labels (for instance age and comments) share a URL.
            let mut names = std::collections::HashMap::<String, Vec<String>>::new();
            let mut active = None;
            let mut name = String::new();
            for event in Parser::new_ext(&document.input, markdown_options(false)) {
                match event {
                    MarkdownEvent::Start(Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. }) => {
                        active = document.environment.base_url.join(&dest_url).ok();
                        name.clear();
                    }
                    MarkdownEvent::Text(text) | MarkdownEvent::Code(text) if active.is_some() => {
                        name.push_str(&text);
                    }
                    MarkdownEvent::End(TagEnd::Link | TagEnd::Image) => {
                        if let Some(url) = active.take() {
                            let entries = names.entry(url.to_string()).or_default();
                            if !name.is_empty() && !entries.contains(&name) {
                                entries.push(std::mem::take(&mut name));
                            }
                        }
                    }
                    _ => {}
                }
            }
            labels
                .into_iter()
                .enumerate()
                .map(|(index, url)| {
                    let label = match names.get(&url) {
                        Some(names) if !names.is_empty() => {
                            format!("{} · {url}", names.join(" / "))
                        }
                        _ => url,
                    };
                    crate::link_tree::PickerRow {
                        label,
                        target: Some(index),
                    }
                })
                .collect()
        } else {
            crate::link_tree::grouped_rows(&labels)
        };
        let file_rows = rows
            .iter()
            .enumerate()
            .filter_map(|(index, row)| row.target.map(|_| index))
            .collect::<Vec<_>>();
        let selected_target =
            selected.and_then(|target| targets.iter().position(|item| item == target));
        let index = selected_target
            .and_then(|target| rows.iter().position(|row| row.target == Some(target)))
            .or_else(|| file_rows.first().copied());
        Self {
            targets,
            all_rows: rows.clone(),
            rows,
            file_rows,
            state: ListState::default().with_selected(index),
            area: Default::default(),
            opened: std::time::Instant::now(),
            preview_line: None,
            other_page: None,
            symbols_page: false,
            symbols_loaded: false,
            symbol_rows: Vec::new(),
            all_symbol_rows: Vec::new(),
            filter: String::new(),
            filter_regex: None,
        }
    }

    fn for_document(
        targets: Vec<String>,
        document: &crate::navigation::Document,
        selected: Option<&str>,
        first_row: usize,
    ) -> Self {
        let links = Self::new(targets, document, selected);
        let supported = document.can_format()
            && document
                .path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| {
                    matches!(
                        e.to_ascii_lowercase().as_str(),
                        "c" | "cpp" | "h" | "hpp" | "cc" | "cxx" | "hh" | "hxx"
                    )
                });
        if !supported {
            return links;
        }
        let mut symbols = Self::new(Vec::new(), document, None);
        symbols.symbols_page = true;
        symbols.other_page = Some(Box::new(links));
        let local: Vec<_> = crate::scope_hint::local_symbols(&document.input)
            .into_iter()
            .map(|symbol| crate::code_hover::DocumentSymbol {
                name: symbol.name,
                line: symbol.line,
                kind: symbol.kind,
                container: symbol.container,
            })
            .collect();
        symbols.load_symbols(&local, document, first_row);
        symbols.symbols_loaded = false;
        symbols
    }

    fn edit_filter(&mut self, character: Option<char>) {
        if let Some(character) = character {
            self.filter.push(character);
        } else {
            self.filter.pop();
        }
        self.filter_regex = (!self.filter.is_empty()).then(|| {
            regex::RegexBuilder::new(&regex::escape(&self.filter))
                .case_insensitive(true)
                .build()
                .expect("literal filter regex")
        });
        self.apply_filter();
        *self.state.offset_mut() = 0;
    }

    fn clear_filter(&mut self) {
        self.filter.clear();
        self.filter_regex = None;
        self.apply_filter();
        *self.state.offset_mut() = 0;
    }

    fn apply_filter(&mut self) {
        let previous = self.selected_target();
        let mut keep = vec![self.filter_regex.is_none(); self.all_rows.len()];
        let mut selectable = keep.clone();
        if let Some(pattern) = &self.filter_regex {
            let mut ancestors: Vec<(usize, usize)> = Vec::new();
            for (index, row) in self.all_rows.iter().enumerate() {
                if self.symbols_page {
                    keep[index] = pattern.is_match(&row.label);
                    selectable[index] = keep[index] && row.target.is_some();
                    continue;
                }
                let depth = if self.symbols_page {
                    usize::from(row.label.starts_with("  "))
                } else {
                    row.label
                        .chars()
                        .take_while(|ch| matches!(ch, ' ' | '│' | '├' | '╰'))
                        .count()
                        / 2
                };
                while ancestors
                    .last()
                    .is_some_and(|(_, parent_depth)| *parent_depth >= depth)
                {
                    ancestors.pop();
                }
                let matched = pattern.is_match(&row.label)
                    || (!self.symbols_page
                        && ancestors
                            .iter()
                            .any(|(parent, _)| pattern.is_match(&self.all_rows[*parent].label)));
                if matched && row.target.is_some() {
                    selectable[index] = true;
                    keep[index] = true;
                    for (parent, _) in &ancestors {
                        keep[*parent] = true;
                    }
                }
                let group = row.target.is_none()
                    || (self.symbols_page
                        && (row.label.starts_with("◇ ") || row.label.starts_with("≡ ")));
                if group {
                    ancestors.push((index, depth));
                }
            }
        }
        self.rows.clear();
        self.symbol_rows.clear();
        for (index, row) in self.all_rows.iter().enumerate() {
            if keep[index] {
                let mut row = row.clone();
                if !selectable[index] {
                    row.target = None;
                }
                self.rows.push(row);
                if let Some(line) = self.all_symbol_rows.get(index) {
                    self.symbol_rows.push(*line);
                }
            }
        }
        self.file_rows = self
            .rows
            .iter()
            .enumerate()
            .filter_map(|(index, row)| row.target.map(|_| index))
            .collect();
        let selected = previous
            .and_then(|target| self.targets.iter().position(|item| *item == target))
            .and_then(|target| self.rows.iter().position(|row| row.target == Some(target)))
            .or_else(|| self.file_rows.first().copied());
        self.state.select(selected);
    }

    fn highlighted_label(&self, label: &str, no_colour: bool) -> Line<'static> {
        use ratatui::{style::Modifier, text::Span};
        let Some(pattern) = &self.filter_regex else {
            return Line::raw(label.to_owned());
        };
        let mut spans = Vec::new();
        let mut end = 0;
        let style = Style::default().add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
        let style = if no_colour {
            style
        } else {
            style.fg(Color::Yellow)
        };
        for matched in pattern.find_iter(label) {
            spans.push(Span::raw(label[end..matched.start()].to_owned()));
            spans.push(Span::styled(label[matched.range()].to_owned(), style));
            end = matched.end();
        }
        spans.push(Span::raw(label[end..].to_owned()));
        Line::from(spans)
    }

    fn switch_page(&mut self) {
        if let Some(mut other) = self.other_page.take() {
            std::mem::swap(self, &mut other);
            self.other_page = Some(other);
        }
    }

    fn needs_symbols(&self) -> bool {
        if self.symbols_page {
            !self.symbols_loaded
        } else {
            self.other_page
                .as_deref()
                .is_some_and(|page| page.symbols_page && !page.symbols_loaded)
        }
    }

    fn load_symbols(
        &mut self,
        items: &[crate::code_hover::DocumentSymbol],
        document: &crate::navigation::Document,
        first_row: usize,
    ) {
        let page = if self.symbols_page {
            self
        } else {
            let Some(page) = self.other_page.as_deref_mut() else {
                return;
            };
            page
        };
        if !page.symbols_page || page.symbols_loaded {
            return;
        }
        page.symbols_loaded = true;
        // Keep the immediate outline if clangd has no results (for example after a timeout).
        if items.is_empty() {
            return;
        }
        let mut items = items.to_vec();
        let local = crate::scope_hint::local_symbols(&document.input);
        let lines: Vec<_> = document.input.lines().collect();
        let using_ranges: Vec<_> = local
            .iter()
            .filter(|symbol| symbol.kind == crate::scope_hint::SymbolKind::Using)
            .map(|symbol| {
                let end = lines
                    .iter()
                    .skip(symbol.line)
                    .position(|line| line.contains(';'))
                    .unwrap_or(0)
                    + symbol.line;
                let statement = lines[symbol.line..=end].join(" ");
                let mut words = statement.split_whitespace();
                let namespace = words.next() == Some("using") && words.next() == Some("namespace");
                (symbol.line, end, symbol.name.clone(), namespace)
            })
            .collect();
        for symbol in local {
            if symbol.kind != crate::scope_hint::SymbolKind::Macro {
                continue;
            }
            if let Some(item) = items
                .iter_mut()
                .find(|item| item.name == symbol.name && item.line == symbol.line)
            {
                item.kind = symbol.kind;
            } else {
                items.push(crate::code_hover::DocumentSymbol {
                    name: symbol.name,
                    line: symbol.line,
                    kind: symbol.kind,
                    container: symbol.container,
                });
            }
        }
        let synthetic_groups = group_qualified_methods(&mut items);
        items.retain(|symbol| {
            !matches!(
                symbol.kind,
                crate::scope_hint::SymbolKind::Namespace | crate::scope_hint::SymbolKind::Using
            ) && !using_ranges.iter().any(|(first, last, name, namespace)| {
                symbol.line >= *first
                    && symbol.line <= *last
                    && (*namespace
                        || symbol.name == *name
                        || symbol.name.trim_start().starts_with("using ")
                        || name.rsplit("::").next() == Some(symbol.name.as_str()))
            })
        });
        items.sort_by_key(|symbol| symbol.line);
        let previous_target = page.selected_target();
        let previous_row = page
            .state
            .selected()
            .and_then(|index| page.symbol_rows.get(index))
            .copied();
        let selected_offset = page
            .state
            .selected()
            .unwrap_or(0)
            .saturating_sub(page.state.offset());
        page.targets.clear();
        page.rows.clear();
        page.file_rows.clear();
        page.symbol_rows.clear();
        let source_rows = document
            .is_formatted()
            .then(|| formatted_line_positions(&document.input, &document.source));
        let is_group = |symbol: &crate::code_hover::DocumentSymbol| {
            matches!(
                symbol.kind,
                crate::scope_hint::SymbolKind::Type | crate::scope_hint::SymbolKind::Enum
            )
        };
        let mut ordered = Vec::new();
        for symbol in &items {
            let has_owner = symbol.container.as_ref().is_some_and(|(line, name)| {
                items
                    .iter()
                    .any(|item| is_group(item) && item.line == *line && item.name == *name)
            });
            if has_owner {
                continue;
            }
            ordered.push((symbol, false));
            if is_group(symbol) {
                ordered.extend(
                    items
                        .iter()
                        .filter(|item| {
                            item.container.as_ref().is_some_and(|(line, name)| {
                                *line == symbol.line && *name == symbol.name
                            })
                        })
                        .map(|item| (item, true)),
                );
            }
        }
        for (symbol, member) in ordered {
            let synthetic = synthetic_groups.contains(&(symbol.line, symbol.name.clone()));
            let source_row = source_rows
                .as_ref()
                .and_then(|rows| rows.get(symbol.line))
                .copied()
                .unwrap_or(symbol.line);
            let Ok(mut url) = document.file_url() else {
                continue;
            };
            url.set_fragment(Some(&format!("L{}", source_row + 1)));
            let target = if synthetic {
                None
            } else {
                let target = page.targets.len();
                page.targets.push(url.to_string());
                Some(target)
            };
            let row = page.rows.len();
            page.rows.push(crate::link_tree::PickerRow {
                label: format!(
                    "{}{} {}{}",
                    if member { "  " } else { "" },
                    symbol.kind.glyph(),
                    symbol.name,
                    if symbol.kind == crate::scope_hint::SymbolKind::Function
                        && !symbol.name.ends_with(')')
                    {
                        "()"
                    } else {
                        ""
                    }
                ),
                target,
            });
            if target.is_some() {
                page.file_rows.push(row);
            }
            page.symbol_rows.push(first_row + symbol.line + 1);
        }
        let selected = previous_target
            .and_then(|target| page.targets.iter().position(|item| *item == target))
            .and_then(|target| page.rows.iter().position(|row| row.target == Some(target)))
            .or_else(|| {
                previous_row.and_then(|row| {
                    page.symbol_rows
                        .iter()
                        .enumerate()
                        .filter(|(index, _)| page.rows[*index].target.is_some())
                        .min_by_key(|(_, item)| item.abs_diff(row))
                        .map(|(index, _)| index)
                })
            })
            .or_else(|| page.file_rows.first().copied());
        page.state.select(selected);
        *page.state.offset_mut() = selected.unwrap_or(0).saturating_sub(selected_offset);
        page.all_rows = page.rows.clone();
        page.all_symbol_rows = page.symbol_rows.clone();
        page.apply_filter();
    }

    fn title(&self) -> Line<'static> {
        let mut title = self.page_title();
        if !self.filter.is_empty() {
            title
                .spans
                .push(ratatui::text::Span::raw(format!(" · {} ", self.filter)));
        }
        title
    }

    fn page_title(&self) -> Line<'static> {
        use ratatui::text::Span;
        let Some(other) = self.other_page.as_deref() else {
            return Line::raw(format!(" Links ({}) ", self.targets.len()));
        };
        let (symbols, links) = if self.symbols_page {
            (self, other)
        } else {
            (other, self)
        };
        let style = |active| {
            if active {
                Style::default().add_modifier(ratatui::style::Modifier::BOLD)
            } else {
                Style::default()
            }
        };
        let symbol_label = if symbols.symbols_loaded {
            format!("[{} Symbols]", symbols.targets.len())
        } else {
            format!("[{} Symbols …]", symbols.targets.len())
        };
        Line::from(vec![
            Span::raw(" "),
            Span::styled(symbol_label, style(self.symbols_page)),
            Span::raw(" ── "),
            Span::styled(
                format!("[{} Links]", links.targets.len()),
                style(!self.symbols_page),
            ),
            Span::raw(" "),
        ])
    }

    fn document_line(
        &mut self,
        links: &[pulldown_cmark_mdcat::ratatui::LinkRegion],
        document: &crate::navigation::Document,
        scroll: usize,
    ) -> Option<usize> {
        if self.symbols_page {
            return self.symbol_rows.get(self.state.selected()?).copied();
        }
        // The renderer includes the local hostname; picker URLs may omit it.
        // Keep fragments in the identity so distinct source-line links stay distinct.
        let identity = |target: &str| {
            if crate::git_links::commit_id(target).is_some()
                || mdcat::resources::web_url(target).is_some()
            {
                return Some((std::path::PathBuf::from(target), None));
            }
            let path = document.destination(target).ok()?;
            let url = document.environment.base_url.join(target).ok()?;
            Some((path, url.fragment().map(str::to_owned)))
        };
        let rendered = links
            .iter()
            .filter_map(|link| identity(&link.target).map(|key| (key, link.line)))
            .collect::<Vec<_>>();
        let occurrences = self
            .targets
            .iter()
            .map(|target| {
                let key = identity(target);
                rendered
                    .iter()
                    .filter_map(|(other, line)| (key.as_ref() == Some(other)).then_some(*line))
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        let selected_row = self.state.selected()?;
        let target = self.rows.get(selected_row)?.target?;
        let selected = occurrences.get(target)?;
        // Use the closest available neighbor on each side in the displayed list.
        // Repeated destinations prefer the occurrence near those surrounding links,
        // with the last preview (or current viewport) breaking ambiguous ties.
        let neighbors = [
            self.rows[..selected_row].iter().rev().find_map(|row| {
                row.target.and_then(|index| {
                    (!occurrences[index].is_empty()).then_some(&occurrences[index])
                })
            }),
            self.rows[selected_row + 1..].iter().find_map(|row| {
                row.target.and_then(|index| {
                    (!occurrences[index].is_empty()).then_some(&occurrences[index])
                })
            }),
        ];
        let anchor = self.preview_line.unwrap_or(scroll);
        let line = selected.iter().copied().min_by_key(|line| {
            let context = neighbors
                .iter()
                .flatten()
                .map(|positions| {
                    positions
                        .iter()
                        .map(|other| line.abs_diff(*other))
                        .min()
                        .unwrap_or(0)
                })
                .sum::<usize>();
            (context, line.abs_diff(anchor), *line)
        })?;
        self.preview_line = Some(line);
        Some(line)
    }

    fn expired(&self) -> bool {
        self.other_page.is_none()
            && self.targets.is_empty()
            && self
                .opened
                .elapsed()
                .saturating_sub(EMPTY_LINK_NOTICE_DELAY)
                >= EMPTY_LINK_NOTICE_FADE
    }

    fn move_by(&mut self, amount: isize) {
        if !self.file_rows.is_empty() {
            let current = self
                .state
                .selected()
                .and_then(|selected| self.file_rows.iter().position(|row| *row == selected))
                .unwrap_or(0);
            let next =
                (current as isize + amount).rem_euclid(self.file_rows.len() as isize) as usize;
            self.state.select(Some(self.file_rows[next]));
        }
    }

    fn scroll_by(&mut self, amount: isize) {
        if self.file_rows.is_empty() {
            return;
        }
        let current = self
            .state
            .selected()
            .and_then(|selected| self.file_rows.iter().position(|row| *row == selected))
            .unwrap_or(0);
        let next = current
            .saturating_add_signed(amount)
            .min(self.file_rows.len() - 1);
        self.state.select(Some(self.file_rows[next]));
    }

    fn select_edge(&mut self, last: bool) {
        self.state.select(
            if last {
                self.file_rows.last()
            } else {
                self.file_rows.first()
            }
            .copied(),
        );
    }

    fn selected_target(&self) -> Option<String> {
        self.state
            .selected()
            .and_then(|index| self.rows.get(index))
            .and_then(|row| row.target)
            .and_then(|index| self.targets.get(index))
            .cloned()
    }

    fn item_at(&self, column: u16, row: u16) -> Option<usize> {
        if column <= self.area.x
            || column >= self.area.right().saturating_sub(2)
            || row <= self.area.y
            || row >= self.area.bottom().saturating_sub(1)
        {
            return None;
        }
        let index = self.state.offset() + usize::from(row - self.area.y - 1);
        self.rows
            .get(index)
            .filter(|row| row.target.is_some())
            .map(|_| index)
    }

    fn draw(
        &mut self,
        frame: &mut ratatui::Frame<'_>,
        bounds: ratatui::layout::Rect,
        no_colour: bool,
        background: (u8, u8, u8),
    ) {
        let max_width = (u32::from(bounds.width) * 60 / 100).max(1) as u16;
        let max_height = (u32::from(bounds.height) * 60 / 100).max(1) as u16;
        if self.targets.is_empty() && self.other_page.is_none() {
            const MESSAGE: &str = "No local file links in this document.";
            self.area = centered(
                bounds,
                (MESSAGE.len() as u16 + 4).min(max_width),
                3.min(max_height),
            );
            frame.render_widget(Clear, self.area);
            let remaining = (1.0
                - self
                    .opened
                    .elapsed()
                    .saturating_sub(EMPTY_LINK_NOTICE_DELAY)
                    .as_secs_f32()
                    / EMPTY_LINK_NOTICE_FADE.as_secs_f32())
            .clamp(0.0, 1.0);
            let blend = |foreground: (u8, u8, u8)| {
                let channel = |fg: u8, bg: u8| {
                    (f32::from(bg) + (f32::from(fg) - f32::from(bg)) * remaining).round() as u8
                };
                Color::Rgb(
                    channel(foreground.0, background.0),
                    channel(foreground.1, background.1),
                    channel(foreground.2, background.2),
                )
            };
            let mut block = popup_block(no_colour).padding(Padding::horizontal(1));
            let mut style = Style::default();
            if no_colour {
                if remaining < 0.5 {
                    style = style.add_modifier(ratatui::style::Modifier::DIM);
                    block = block.border_style(style);
                }
            } else {
                let foreground =
                    if u16::from(background.0) + u16::from(background.1) + u16::from(background.2)
                        > 384
                    {
                        (40, 40, 40)
                    } else {
                        (220, 220, 220)
                    };
                style = style.fg(blend(foreground));
                block = block.border_style(Style::default().fg(blend((180, 167, 235))));
            }
            frame.render_widget(Paragraph::new(MESSAGE).style(style).block(block), self.area);
            return;
        }
        let width = self
            .all_rows
            .iter()
            .map(|row| Line::raw(&row.label).width())
            .max()
            .unwrap_or(38)
            .saturating_add(5)
            .max(52)
            .min(usize::from(max_width));
        let height = self
            .rows
            .len()
            .max(1)
            .saturating_add(2)
            .min(usize::from(max_height));
        self.area = centered(bounds, width as u16, height as u16);
        frame.render_widget(Clear, self.area);
        let block = popup_block(no_colour)
            .padding(Padding::new(0, 1, 0, 0))
            .title(self.title());
        if self.rows.is_empty() {
            let message = if !self.filter.is_empty() {
                "No matches."
            } else if self.symbols_page {
                if self.symbols_loaded {
                    "No symbols in this file."
                } else {
                    "Loading symbols…"
                }
            } else {
                "No local file links in this document."
            };
            frame.render_widget(Paragraph::new(message).block(block), self.area);
            return;
        }
        let items = self.rows.iter().map(|row| {
            let item = ListItem::new(self.highlighted_label(&row.label, no_colour));
            if row.target.is_none() {
                item.style(Style::default().add_modifier(ratatui::style::Modifier::BOLD))
            } else {
                item
            }
        });
        frame.render_stateful_widget(
            List::new(items)
                .block(block)
                .highlight_symbol("› ")
                .highlight_style(Style::default().add_modifier(ratatui::style::Modifier::REVERSED)),
            self.area,
            &mut self.state,
        );
        let visible = usize::from(self.area.height.saturating_sub(2));
        if self.rows.len() > visible && self.area.width >= 4 && visible > 0 {
            let track = ratatui::layout::Rect::new(
                self.area.right() - 2,
                self.area.y + 1,
                1,
                visible as u16,
            );
            let mut state = ScrollbarState::new(self.rows.len().saturating_sub(visible) + 1)
                .position(self.state.offset())
                .viewport_content_length(visible);
            let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .begin_symbol(None)
                .end_symbol(None)
                .track_symbol(Some("│"))
                .thumb_symbol("┃")
                .track_style(if no_colour {
                    Style::default()
                } else {
                    Style::default().fg(Color::Rgb(80, 80, 80))
                })
                .thumb_style(if no_colour {
                    Style::default()
                } else {
                    Style::default().fg(Color::Rgb(180, 180, 180))
                });
            frame.render_stateful_widget(scrollbar, track, &mut state);
        }
    }
}

/// Use filenames until a collision requires paths relative to the shared parent directory.
fn document_titles(paths: &[&std::path::Path]) -> Vec<String> {
    paths
        .iter()
        .enumerate()
        .map(|(index, path)| {
            let peers = paths
                .iter()
                .filter(|other| other.file_name() == path.file_name())
                .collect::<Vec<_>>();
            if peers.len() == 1 {
                return path
                    .file_name()
                    .unwrap_or(path.as_os_str())
                    .to_string_lossy()
                    .into_owned();
            }
            let mut common = path.parent().unwrap_or(path);
            for other in &peers {
                while !other.starts_with(common) {
                    let Some(parent) = common.parent() else {
                        break;
                    };
                    common = parent;
                }
            }
            let relative = path.strip_prefix(common).unwrap_or(path);
            let mut title = format!("./{}", relative.display());
            // Reopening the very same path (for example at another heading) has no unique path.
            if paths.iter().filter(|other| **other == *path).count() > 1 {
                let occurrence = paths[..=index]
                    .iter()
                    .filter(|other| **other == *path)
                    .count();
                title.push_str(&format!(" [{occurrence}]"));
            }
            title
        })
        .collect()
}

fn is_current_document_link(document: &crate::navigation::Document, target: &str) -> bool {
    if target.starts_with('#') {
        return true;
    }
    if document.is_web() {
        let mut base = document.environment.base_url.clone();
        base.set_fragment(None);
        return mdcat::resources::web_url(target).is_some_and(|mut url| {
            url.set_fragment(None);
            url == base
        });
    }
    let Ok(path) = document.destination(target) else {
        return false;
    };
    path == document.path
        || path
            .canonicalize()
            .ok()
            .zip(document.path.canonicalize().ok())
            .is_some_and(|(left, right)| left == right)
}

fn hover_path(
    document: &crate::navigation::Document,
    target: &str,
    cwd: &std::path::Path,
) -> Option<String> {
    if let Some(id) = crate::git_links::commit_id(target) {
        return Some(format!(" Git commit {id} "));
    }
    if mdcat::resources::web_url(target).is_some() {
        return Some(format!(" {target} "));
    }
    let path = document.destination(target).ok()?;
    let mut label = relative_path_label(&path, cwd);
    if let Some(fragment) = document.environment.base_url.join(target).ok()?.fragment() {
        if let Some(line) = crate::navigation::source_line(fragment) {
            label.push_str(&format!(":{line}"));
        } else {
            label.push('#');
            label.push_str(&percent_encoding::percent_decode_str(fragment).decode_utf8_lossy());
        }
    }
    Some(format!(" {label} "))
}

fn relative_path_label(path: &std::path::Path, cwd: &std::path::Path) -> String {
    // Resolve macOS directory aliases (for example /tmp -> /private/tmp)
    // together, so a sibling file does not get an artificial ../../tmp prefix.
    let (path, cwd) = match (path.canonicalize(), cwd.canonicalize()) {
        (Ok(path), Ok(cwd)) => (path, cwd),
        _ => (path.to_owned(), cwd.to_owned()),
    };
    let base = cwd.components().collect::<Vec<_>>();
    let components = path.components().collect::<Vec<_>>();
    let shared = base
        .iter()
        .zip(&components)
        .take_while(|(left, right)| left == right)
        .count();
    let mut relative = std::path::PathBuf::new();
    for _ in shared..base.len() {
        relative.push("..");
    }
    for component in &components[shared..] {
        relative.push(component.as_os_str());
    }
    if shared == base.len() {
        format!("./{}", relative.display())
    } else {
        relative.display().to_string()
    }
}

fn directory_title(path: &std::path::Path, cwd: &std::path::Path) -> String {
    let path = relative_path_label(path, cwd);
    if path.ends_with('/') {
        path
    } else {
        format!("{path}/")
    }
}

fn same_local_link(document: &crate::navigation::Document, left: &str, right: &str) -> bool {
    if crate::table_diff::paths(left).is_some()
        || crate::table_diff::paths(right).is_some()
        || crate::git_links::commit_id(left).is_some()
        || crate::git_links::commit_id(right).is_some()
    {
        return left == right;
    }
    let identity = |target: &str| {
        Some((
            document.destination(target).ok()?,
            document
                .environment
                .base_url
                .join(target)
                .ok()?
                .fragment()
                .map(str::to_owned),
        ))
    };
    identity(left).is_some_and(|left| Some(left) == identity(right))
}

/// Hide heading fragments in path labels, preserving explicit source-line numbers.
fn section_path_label(label: &str, document: &crate::navigation::Document) -> Option<String> {
    let (path, fragment) = label.rsplit_once('#')?;
    if fragment.is_empty() || crate::navigation::source_line(fragment).is_some() {
        return None;
    }
    let destination = document.destination(label).ok()?;
    let extension = destination.extension()?.to_str()?.to_ascii_lowercase();
    ["md", "markdown", "mdown", "mkd", "mkdn"]
        .contains(&extension.as_str())
        .then(|| path.to_owned())
}

fn link_at(
    links: &[pulldown_cmark_mdcat::ratatui::LinkRegion],
    area: ratatui::layout::Rect,
    scroll: usize,
    column: u16,
    row: u16,
) -> Option<&pulldown_cmark_mdcat::ratatui::LinkRegion> {
    if column < area.x + 2
        || column >= area.right().saturating_sub(2)
        || row <= area.y
        || row >= area.bottom().saturating_sub(1)
    {
        return None;
    }
    let line = scroll + usize::from(row - area.y - 1);
    let column = usize::from(column - area.x - 2);
    links
        .iter()
        .find(|link| link.line == line && column >= link.start && column < link.end)
}

// Locate the same approximate token position after whitespace and line breaks change.
fn formatted_line_position(before: &str, after: &str, line: usize) -> usize {
    let offset = before
        .lines()
        .take(line)
        .flat_map(str::chars)
        .filter(|c| !c.is_whitespace())
        .count();
    let mut seen = 0usize;
    let mut row = 0usize;
    for c in after.chars() {
        if c == '\n' {
            row += 1;
        }
        if !c.is_whitespace() {
            if seen == offset {
                return row;
            }
            seen += 1;
        }
    }
    row.min(after.lines().count().saturating_sub(1))
}

/// Map all line starts in one pass rather than rescanning both files per symbol.
fn formatted_line_positions(before: &str, after: &str) -> Vec<usize> {
    let mut total = 0;
    let ends: Vec<_> = after
        .lines()
        .map(|line| {
            total += line.chars().filter(|ch| !ch.is_whitespace()).count();
            total
        })
        .collect();
    let mut offset = 0;
    let mut row = 0;
    before
        .lines()
        .map(|line| {
            while row < ends.len() && ends[row] <= offset {
                row += 1;
            }
            let mapped = row.min(ends.len().saturating_sub(1));
            offset += line.chars().filter(|ch| !ch.is_whitespace()).count();
            mapped
        })
        .collect()
}

fn source_line_scroll(row: usize, height: usize) -> usize {
    row.saturating_sub(4.min(height.saturating_sub(1)))
}

fn draw_scope_hint(
    frame: &mut ratatui::Frame<'_>,
    area: ratatui::layout::Rect,
    scroll: usize,
    scope: Option<crate::scope_hint::Scope>,
    no_colour: bool,
) {
    let Some(scope) = scope else {
        return;
    };
    if area.width < 3 || area.height < 3 {
        return;
    }
    let end = (scroll + usize::from(area.height - 2)).min(scope.last + 1);
    let style = if no_colour {
        Style::default()
    } else {
        Style::default().fg(Color::Rgb(128, 128, 128))
    };
    for row in scope.first.max(scroll)..end {
        let symbol = if row == scope.first {
            "╭"
        } else if row == scope.last {
            "╰"
        } else {
            "│"
        };
        frame.buffer_mut()[(area.x + 1, area.y + 1 + (row - scroll) as u16)]
            .set_symbol(symbol)
            .set_style(style);
    }
}

fn draw_frozen_scope(
    frame: &mut ratatui::Frame<'_>,
    area: ratatui::layout::Rect,
    definition: &str,
    no_colour: bool,
) {
    if area.width < 6 || area.height < 5 {
        return;
    }
    // Overlay the top body rows, preserving the frame and scrollbar coordinates.
    let header = ratatui::layout::Rect::new(area.x + 1, area.y + 1, area.width - 4, 2);
    frame.render_widget(Clear, header);
    let style = if no_colour {
        Style::default()
    } else {
        Style::default().fg(Color::Rgb(160, 160, 160))
    };
    frame.render_widget(
        Paragraph::new(Text::from(vec![
            Line::styled(format!("╭ {definition}"), style),
            Line::styled("┊", style),
        ])),
        header,
    );
}

fn draw_source_line_highlight(
    frame: &mut ratatui::Frame<'_>,
    area: ratatui::layout::Rect,
    scroll: usize,
    row: Option<usize>,
    no_colour: bool,
    dark: bool,
) {
    let height = usize::from(area.height.saturating_sub(2));
    let Some(row) = row.filter(|row| *row >= scroll && *row < scroll + height) else {
        return;
    };
    let style = if no_colour {
        Style::default().add_modifier(ratatui::style::Modifier::REVERSED)
    } else {
        Style::default().bg(if dark {
            Color::Rgb(48, 58, 76)
        } else {
            Color::Rgb(224, 234, 250)
        })
    };
    frame.buffer_mut().set_style(
        ratatui::layout::Rect::new(
            area.x + 2,
            area.y + 1 + (row - scroll) as u16,
            area.width.saturating_sub(4),
            1,
        ),
        style,
    );
}

fn draw_file_changes(
    frame: &mut ratatui::Frame<'_>,
    area: ratatui::layout::Rect,
    scroll: usize,
    markers: &crate::file_changes::MarkerRanges,
    colour: bool,
    dark: bool,
) {
    if area.width < 3 || area.height < 3 {
        return;
    }
    let styles = if colour {
        change_marker_styles(dark)
    } else {
        [Style::default(); 2]
    };
    let end = scroll + usize::from(area.height.saturating_sub(2));
    let buffer = frame.buffer_mut();
    for (rows, style) in markers.0.iter().zip(styles) {
        let first = rows.partition_point(|range| range.end <= scroll);
        for range in rows[first..].iter().take_while(|range| range.start < end) {
            let start = range.start.max(scroll);
            let stop = range.end.min(end);
            for row in start..stop {
                buffer[(area.x + 1, area.y + 1 + (row - scroll) as u16)]
                    .set_symbol("▌")
                    .set_style(style);
            }
        }
    }
}

fn draw_scrollbar_markers(
    frame: &mut ratatui::Frame<'_>,
    track: ratatui::layout::Rect,
    content_height: usize,
    markers: Option<&crate::file_changes::MarkerRanges>,
    matches: &[(usize, usize, usize)],
    colour: bool,
    dark: bool,
) {
    let changes = markers.filter(|markers| colour && markers.0.iter().any(|rows| !rows.is_empty()));
    if matches.is_empty() && changes.is_none() {
        return;
    }
    let styles = change_marker_styles(dark);
    let search_style = if colour {
        Style::default().fg(Color::Yellow)
    } else {
        Style::default().add_modifier(ratatui::style::Modifier::REVERSED)
    };
    let height = usize::from(track.height);
    let buffer = frame.buffer_mut();
    for (offset, y) in (track.y..track.bottom()).enumerate() {
        // Each cell represents a range of rendered rows across the whole file.
        let start = offset * content_height / height;
        let end = (offset + 1) * content_height / height;
        let first = matches.partition_point(|&(row, _, _)| row < start);
        let style = if matches.get(first).is_some_and(|&(row, _, _)| row < end) {
            Some(search_style)
        } else {
            changes.and_then(|markers| {
                markers
                    .0
                    .iter()
                    .zip(styles)
                    .rev()
                    .find_map(|(rows, style)| {
                        let first = rows.partition_point(|range| range.end <= start);
                        rows.get(first)
                            .is_some_and(|range| range.start < end)
                            .then_some(style)
                    })
            })
        };
        if let Some(style) = style {
            let cell = &mut buffer[(track.x, y)];
            if cell.symbol() == "│" {
                cell.set_symbol("▌");
            }
            cell.set_style(style);
        }
    }
}

fn change_marker_styles(dark: bool) -> [Style; 2] {
    let (older, recent) = if dark {
        (Color::Rgb(112, 126, 95), Color::Rgb(191, 240, 100))
    } else {
        (Color::Rgb(66, 75, 63), Color::Rgb(35, 100, 30))
    };
    [Style::default().fg(older), Style::default().fg(recent)]
}

struct ChangeScroll {
    next_frame: std::time::Instant,
    positions: std::vec::IntoIter<usize>,
}

impl ChangeScroll {
    const FRAME: std::time::Duration = std::time::Duration::from_nanos(16_666_667);

    fn new(from: usize, to: usize) -> Option<Self> {
        let distance = from.abs_diff(to);
        // Move 1, 1, 2 lines at either end. Cross the gap on the first
        // deceleration frame, without adding a frame for the middle.
        let mut positions = match distance {
            0 => return None,
            1..=6 => (1..=distance).collect(),
            _ => vec![1, 2, 4, distance - 2, distance - 1, distance],
        };
        for offset in &mut positions {
            *offset = if from < to {
                from + *offset
            } else {
                from - *offset
            };
        }
        Some(Self {
            next_frame: std::time::Instant::now() + Self::FRAME,
            positions: positions.into_iter(),
        })
    }
}

#[derive(Default)]
struct ChangeNavigation {
    targets: Vec<usize>,
    animation: Option<ChangeScroll>,
    // Remember the actual target even when several jumps clamp to the same viewport.
    selected: Option<(usize, usize)>,
}

impl ChangeNavigation {
    fn new(
        markers: &crate::file_changes::MarkerRanges,
        document: &crate::navigation::Document,
        source_rows: &crate::file_changes::SourceRows,
        displayed_order: &[usize],
        content_height: usize,
    ) -> Self {
        let mut ranges: Vec<_> = markers.0.iter().flatten().collect();
        ranges.sort_unstable_by_key(|range| range.start);
        let mut targets = Vec::new();
        let mut end = 0;
        for range in ranges {
            // Different ages can shade adjacent lines of a single change.
            if targets.is_empty() || range.start > end {
                targets.push(range.start);
            }
            end = end.max(range.end);
        }
        let changes = document
            .file_changes
            .as_ref()
            .and_then(|file| file.changes());
        if let Some(changes) = changes.filter(|changes| !changes.deletions.is_empty()) {
            // Deletions have no marker. Land on the following surviving line, or EOF.
            let formatted = document
                .is_formatted()
                .then(|| formatted_line_positions(&document.source, &document.input));
            let bytes = document
                .json
                .as_ref()
                .map(|_| crate::file_changes::line_starts(&document.source));
            let mut mapped: Vec<_> = source_rows.iter().collect();
            mapped.sort_unstable_by_key(|(source, _)| source.start);
            let mut display_row = vec![0; displayed_order.len()];
            for (row, &original) in displayed_order.iter().enumerate() {
                display_row[original] = row;
            }
            for &line in &changes.deletions {
                let row = if let Some(lines) = &formatted {
                    lines.get(line).copied().unwrap_or(content_height)
                } else if document.language.is_none() {
                    let offset = bytes.as_ref().map_or(line, |starts| {
                        starts.get(line).copied().unwrap_or(document.source.len())
                    });
                    let index = mapped.partition_point(|(source, _)| source.end <= offset);
                    mapped
                        .get(index)
                        .map_or(content_height, |(_, rows)| rows.start)
                } else {
                    line
                };
                let row = display_row.get(row).copied().unwrap_or(row);
                targets.push(row.min(content_height.saturating_sub(1)));
            }
            targets.sort_unstable();
            targets.dedup();
        }
        targets.retain(|&row| row < content_height);
        Self {
            targets,
            ..Self::default()
        }
    }

    fn jump(&mut self, forward: bool, scroll: usize, height: usize, max: usize) -> Option<usize> {
        let from = self.selected.map_or(scroll, |(row, _)| row);
        let row = if forward {
            let next = self.targets.partition_point(|&row| row <= from);
            self.targets.get(next)
        } else {
            let prev = self.targets.partition_point(|&row| row < from);
            self.targets[..prev].last()
        }?;
        let destination = source_line_scroll(*row, height).min(max);
        self.animation = ChangeScroll::new(scroll, destination);
        self.selected = Some((*row, destination));
        Some(*row)
    }

    fn advance(&mut self, scroll: &mut usize, now: std::time::Instant) {
        let Some(animation) = &mut self.animation else {
            return;
        };
        // Deadlines stay on the original timeline even if a draw misses a frame.
        while now >= animation.next_frame {
            *scroll = animation.positions.next().unwrap();
            if animation.positions.len() == 0 {
                self.animation = None;
                return;
            }
            animation.next_frame += ChangeScroll::FRAME;
        }
    }
}

const CHANGE_ARROWS: &str = "  ─";

fn change_arrow_at(area: ratatui::layout::Rect, column: u16) -> Option<bool> {
    // The title ends one cell before the right border.
    let first = area
        .right()
        .checked_sub(1 + Line::raw(CHANGE_ARROWS).width() as u16)?;
    match column.checked_sub(first)? {
        0 => Some(false),
        2 => Some(true),
        _ => None,
    }
}

fn file_change_title(
    changes: &crate::file_changes::Changes,
    colour: bool,
    dark: bool,
    available: usize,
    navigation: bool,
) -> Option<Line<'static>> {
    use ratatui::text::Span;

    let total = changes.added + changes.removed;
    if total == 0 {
        return None;
    }
    let suffix = if navigation {
        format!("] {CHANGE_ARROWS}")
    } else {
        "]─".into()
    };
    let prefix = format!("[{total} ");
    let cells = available
        .saturating_sub(prefix.len() + Line::raw(&suffix).width())
        .min(20)
        .min(total);
    if cells < total.min(2) {
        return (navigation && available >= Line::raw(CHANGE_ARROWS).width())
            .then(|| Line::raw(CHANGE_ARROWS).right_aligned());
    }
    let (added, removed) = crate::diff_view::change_bar(changes.added, changes.removed, cells);
    let foreground = |style: Style| {
        if colour {
            Style {
                fg: style.fg,
                ..Style::default()
            }
        } else {
            Style::default()
        }
    };
    Some(
        Line::from(vec![
            Span::raw(prefix),
            Span::styled(
                "+".repeat(added),
                foreground(crate::diff_view::after_style(dark)),
            ),
            Span::styled(
                "-".repeat(removed),
                foreground(crate::diff_view::before_style(dark)),
            ),
            Span::raw(suffix),
        ])
        .right_aligned(),
    )
}

fn draw_link_highlights(
    frame: &mut ratatui::Frame<'_>,
    links: &[pulldown_cmark_mdcat::ratatui::LinkRegion],
    area: ratatui::layout::Rect,
    scroll: usize,
    selected: Option<&str>,
    hovered: Option<&str>,
    commit_colour: Option<Color>,
) {
    use ratatui::style::Modifier;
    let height = usize::from(area.height.saturating_sub(2));
    for link in links {
        let mut modifiers = Modifier::empty();
        if selected == Some(&link.target) {
            modifiers |= Modifier::REVERSED;
        }
        if hovered == Some(&link.target) {
            modifiers |= Modifier::UNDERLINED;
        }
        let color = commit_colour.filter(|_| crate::git_links::commit_id(&link.target).is_some());
        if (!modifiers.is_empty() || color.is_some())
            && link.line >= scroll
            && link.line < scroll + height
        {
            let start = link.start.min(usize::from(area.width.saturating_sub(4)));
            let end = link.end.min(usize::from(area.width.saturating_sub(4)));
            if end > start {
                frame.buffer_mut().set_style(
                    ratatui::layout::Rect::new(
                        area.x + 2 + start as u16,
                        area.y + 1 + (link.line - scroll) as u16,
                        (end - start) as u16,
                        1,
                    ),
                    Style {
                        fg: color,
                        ..Style::default().add_modifier(modifiers)
                    },
                );
            }
        }
    }
}

/// Keep one title row per ancestor, reserving a usable frame for the active document.
/// When the terminal is too short, show only the nearest ancestors.
fn document_stack_layout(
    bounds: ratatui::layout::Rect,
    ancestors: usize,
) -> (usize, ratatui::layout::Rect) {
    let visible = ancestors.min(usize::from(bounds.height.saturating_sub(3)));
    let offset = visible as u16;
    (
        ancestors - visible,
        ratatui::layout::Rect::new(
            bounds.x,
            bounds.y + offset,
            bounds.width,
            bounds.height - offset,
        ),
    )
}

#[cfg(test)]
fn render_document(
    document: &crate::navigation::Document,
    input: &str,
    settings: &Settings<'_>,
    resources: &dyn ResourceUrlHandler,
    options: mdcat::RenderOptions,
) -> Result<(
    Text<'static>,
    Vec<pulldown_cmark_mdcat::ratatui::LinkRegion>,
)> {
    render_document_with_table_width(
        document,
        input,
        settings,
        resources,
        options,
        settings.terminal_size.columns,
    )
}

fn render_document_with_table_width(
    document: &crate::navigation::Document,
    input: &str,
    settings: &Settings<'_>,
    resources: &dyn ResourceUrlHandler,
    options: mdcat::RenderOptions,
    table_width: u16,
) -> Result<(
    Text<'static>,
    Vec<pulldown_cmark_mdcat::ratatui::LinkRegion>,
)> {
    render_document_with_selection_metadata(
        document,
        input,
        settings,
        resources,
        options,
        table_width,
        &mut Vec::new(),
        &mut Vec::new(),
        &std::collections::HashMap::new(),
        None,
        None,
    )
}

fn render_document_with_selection_metadata(
    document: &crate::navigation::Document,
    input: &str,
    settings: &Settings<'_>,
    resources: &dyn ResourceUrlHandler,
    options: mdcat::RenderOptions,
    table_width: u16,
    table_bounds: &mut pulldown_cmark_mdcat::ratatui::TableBounds,
    table_rows: &mut pulldown_cmark_mdcat::ratatui::TableRows,
    table_sorts: &std::collections::HashMap<usize, crate::table_chart::Sort>,
    mut source_rows: Option<&mut crate::file_changes::SourceRows>,
    highlights: Option<(
        &mut crate::source_highlight::Highlights,
        Option<crate::source_highlight::Reload>,
    )>,
) -> Result<(
    Text<'static>,
    Vec<pulldown_cmark_mdcat::ratatui::LinkRegion>,
)> {
    let resources = if document.is_web() {
        &pulldown_cmark_mdcat::resources::NoopResourceHandler
    } else {
        resources
    };
    table_bounds.clear();
    table_rows.clear();
    if let Some(rows) = &mut source_rows {
        rows.clear();
    }
    if let Some(tensor) = &document.tensor {
        return Ok((tensor.render(settings.theme.is_dark), Vec::new()));
    }
    if document.movie || document.image.is_some() || document.parquet.is_some() {
        return Ok((Text::default(), Vec::new()));
    }
    if let Some(directory) = document.directory_view.as_ref() {
        return Ok((
            directory.render_with_theme(
                usize::from(table_width),
                settings.theme.is_dark,
                settings.syntax_theme.as_ref(),
            ),
            Vec::new(),
        ));
    }
    if let Some(history) = document.file_history.as_ref() {
        return Ok((
            history.render_with_theme(
                usize::from(table_width),
                settings.theme.is_dark,
                settings.syntax_theme.as_ref(),
            ),
            Vec::new(),
        ));
    }
    if let Some(blame) = document.blame.as_ref() {
        let (text, links) = blame.render(
            settings,
            document.language.as_deref().unwrap_or(""),
            usize::from(table_width),
            options.tabs.unwrap_or(4),
        )?;
        return Ok(discover_file_links(document, text, links));
    }
    if let Some(diff) = document.diff.as_ref() {
        return Ok(discover_file_links(
            document,
            diff.render_with_theme(
                usize::from(settings.terminal_size.columns),
                settings.theme.is_dark,
                settings.syntax_theme.as_ref(),
            ),
            Vec::new(),
        ));
    }
    if let Some(json) = document
        .json
        .as_ref()
        .filter(|_| !document.has_inline_model_metadata())
    {
        if let Some(output) = source_rows {
            json.source_rows(output);
        }
        return Ok(discover_file_links(
            document,
            json.render(&document.source, settings.theme.is_dark),
            Vec::new(),
        ));
    }
    if document.is_tsv_table() {
        let mut sources = crate::file_changes::MarkdownSources::default();
        if source_rows.is_some() {
            sources.table_lines = (0..input.lines().count()).map(Some).collect();
        }
        let events = crate::table_chart::sort_markdown_with_sources(
            mdcat::tsv::table_events(input),
            table_sorts,
            source_rows.is_some().then_some(&mut sources.table_lines),
        );
        let (text, links, tables, rows) =
            pulldown_cmark_mdcat::ratatui::push_linked_text_with_table_rows(
                settings,
                &document.environment,
                resources,
                events.into_iter(),
                table_width,
            )?;
        if let Some(output) = source_rows {
            sources.rendered(&rows, &[], &[], false, output);
        }
        *table_bounds = tables;
        *table_rows = rows;
        return Ok((text, links));
    }
    if let Some(language) = &document.language {
        if let Some((highlights, reload)) = highlights {
            if let Some(text) =
                highlights.start(input, language, settings.syntax_theme.as_ref(), reload)?
            {
                return Ok(discover_file_links(document, text, Vec::new()));
            }
        }
        let events = vec![
            MarkdownEvent::Start(Tag::CodeBlock(CodeBlockKind::Fenced(
                language.clone().into(),
            ))),
            MarkdownEvent::Text(input.into()),
            MarkdownEvent::End(TagEnd::CodeBlock),
        ];
        let (mut text, mut links) = pulldown_cmark_mdcat::ratatui::push_linked_text(
            settings,
            &document.environment,
            resources,
            events.into_iter(),
        )?;
        if !language.eq_ignore_ascii_case("mermaid")
            && text.lines.first().is_some_and(|line| line.spans.is_empty())
        {
            // The standalone code block writes its own leading newline before the file.
            text.lines.remove(0);
            links.retain_mut(|link| match link.line.checked_sub(1) {
                Some(line) => {
                    link.line = line;
                    true
                }
                None => false,
            });
        }
        return Ok(discover_file_links(document, text, links));
    }
    let parse_options = markdown_options(options.smart_punctuation);
    let toc = if options.toc {
        mdcat::toc::build_toc_events(
            &document.input,
            parse_options,
            Some(document.file_url()?.as_str()),
        )
    } else {
        Vec::new()
    };
    let mut link_depth = 0usize;
    let mut link_target = None;
    let (events, mut sources) = if source_rows.is_some() && !document.has_inline_model_metadata() {
        crate::file_changes::MarkdownSources::parse(input, &document.source, parse_options)
    } else {
        (
            Parser::new_ext(input, parse_options).collect(),
            Default::default(),
        )
    };
    let parsed = crate::table_chart::sort_markdown_with_sources(
        events,
        table_sorts,
        source_rows.is_some().then_some(&mut sources.table_lines),
    );
    let parsed = crate::table_diff::augment(parsed, document);
    // The frame already shows the filename. Keep the original input for heading anchors.
    let filename = document.path.file_name().and_then(|name| name.to_str());
    let duplicate_title = document.title.is_none()
        && matches!(
            parsed.as_slice(),
            [
                MarkdownEvent::Start(Tag::Heading { level: HeadingLevel::H1, .. }),
                MarkdownEvent::Text(title),
                MarkdownEvent::End(TagEnd::Heading(HeadingLevel::H1)),
                ..
            ] if Some(title.as_ref()) == filename
        );
    let events = toc
        .into_iter()
        .chain(parsed.into_iter().skip(if duplicate_title { 3 } else { 0 }))
        .flat_map(|event| {
            match &event {
                MarkdownEvent::Start(Tag::Link { dest_url, .. }) => {
                    link_depth += 1;
                    link_target = Some(dest_url.to_string());
                }
                MarkdownEvent::End(TagEnd::Link) => {
                    link_depth = link_depth.saturating_sub(1);
                    link_target = None;
                }
                MarkdownEvent::Text(label) | MarkdownEvent::Code(label) if link_depth > 0 => {
                    if let Some(short) = section_path_label(label, document).filter(|_| {
                        link_target
                            .as_deref()
                            .is_some_and(|target| same_local_link(document, label, target))
                    }) {
                        return vec![match event {
                            MarkdownEvent::Code(_) => MarkdownEvent::Code(short.into()),
                            _ => MarkdownEvent::Text(short.into()),
                        }];
                    }
                }
                MarkdownEvent::Code(reference) if link_depth == 0 => {
                    if let Some(target) = document
                        .code_link(reference)
                        .or_else(|| document.commit_link(reference))
                    {
                        return vec![
                            MarkdownEvent::Start(Tag::Link {
                                link_type: LinkType::Inline,
                                dest_url: target.to_string().into(),
                                title: "".into(),
                                id: "".into(),
                            }),
                            MarkdownEvent::Code(
                                section_path_label(reference, document)
                                    .map(Into::into)
                                    .unwrap_or_else(|| reference.clone()),
                            ),
                            MarkdownEvent::End(TagEnd::Link),
                        ];
                    }
                }
                _ => {}
            }
            vec![event]
        })
        .map(|event| resolve_fragment(event, document));
    let mut code_rows = Vec::new();
    let mut prose_rows = Vec::new();
    let code_markers = source_rows.is_some().then_some(&mut code_rows);
    let prose_markers = source_rows.is_some().then_some(&mut prose_rows);
    let (mut text, mut links, mut tables, mut rows) = if options.emoji {
        pulldown_cmark_mdcat::ratatui::push_linked_text_with_block_ranges(
            settings,
            &document.environment,
            resources,
            substitute_emoji(events),
            table_width,
            code_markers,
            prose_markers,
        )?
    } else {
        pulldown_cmark_mdcat::ratatui::push_linked_text_with_block_ranges(
            settings,
            &document.environment,
            resources,
            events,
            table_width,
            code_markers,
            prose_markers,
        )?
    };
    if let Some(output) = source_rows {
        sources.rendered(&rows, &code_rows, &prose_rows, duplicate_title, output);
    }
    if document.has_inline_model_metadata() {
        expand_tensor_row_links(&mut links, &rows, usize::from(table_width));
        for &(first, last) in &rows {
            let content = text.lines[first..=last]
                .iter()
                .map(Line::to_string)
                .collect::<Vec<_>>()
                .join(" ");
            let color = content
                .split_whitespace()
                .find_map(|word| gguf_tensor_color(word, settings.theme.is_dark));
            if let Some(color) = color {
                for line in &mut text.lines[first..=last] {
                    for span in &mut line.spans {
                        span.style = span.style.fg(color);
                    }
                }
            }
        }
        let mut prefix = document
            .json
            .as_ref()
            .unwrap()
            .render(&document.source, settings.theme.is_dark);
        prefix.lines.push(Line::default());
        let offset = prefix.lines.len();
        for link in &mut links {
            link.line += offset;
        }
        for (line, _) in &mut tables {
            *line += offset;
        }
        for (start, end) in &mut rows {
            *start += offset;
            *end += offset;
        }
        prefix.lines.append(&mut text.lines);
        text = prefix;
    }
    *table_bounds = tables;
    *table_rows = rows;
    Ok(discover_file_links(document, text, links))
}

fn model_link(target: &str) -> bool {
    target.starts_with("mdcat-tensor:") || target.starts_with("mdcat-embedded:")
}

fn expand_tensor_row_links(
    links: &mut Vec<pulldown_cmark_mdcat::ratatui::LinkRegion>,
    rows: &pulldown_cmark_mdcat::ratatui::TableRows,
    width: usize,
) {
    for &(first, last) in rows {
        let Some(link) = links
            .iter()
            .find(|link| {
                (first..=last).contains(&link.line) && model_link(&link.target)
            })
            .cloned()
        else {
            continue;
        };
        links.retain(|link| {
            !(first..=last).contains(&link.line) || !model_link(&link.target)
        });
        for line in first..=last {
            let mut region = link.clone();
            region.line = line;
            region.start = 0;
            region.end = width;
            links.push(region);
        }
    }
}

fn gguf_tensor_color(name: &str, dark: bool) -> Option<Color> {
    let group = match name {
        "output.weight" => 0,
        "output_norm.weight" => 1,
        "token_embd.weight" => 2,
        _ => name
            .strip_prefix("blk.")?
            .split_once('.')?
            .0
            .parse::<usize>()
            .ok()?
            .checked_add(3)?,
    };
    // Chart palette, with additional shades for models with more layers.
    let palette = [
        (70, 195, 210),
        (225, 195, 80),
        (200, 110, 200),
        (100, 190, 110),
        (100, 145, 225),
        (220, 100, 100),
        (230, 145, 65),
        (105, 170, 130),
        (180, 145, 220),
    ];
    let (r, g, b) = palette[group % palette.len()];
    let shade = group / palette.len();
    let amount = if shade == 0 {
        0.0
    } else {
        0.5 * (1.0 - 1.0 / (shade as f64 + 1.0))
    };
    let target = if dark { 255.0 } else { 0.0 };
    let tint = |channel: i32| (channel as f64 * (1.0 - amount) + target * amount).round() as u8;
    Some(Color::Rgb(tint(r), tint(g), tint(b)))
}

fn discover_file_links(
    document: &crate::navigation::Document,
    text: Text<'static>,
    mut links: Vec<pulldown_cmark_mdcat::ratatui::LinkRegion>,
) -> (
    Text<'static>,
    Vec<pulldown_cmark_mdcat::ratatui::LinkRegion>,
) {
    if document.is_web() {
        links.retain(|link| document.can_open(&link.target));
        return (text, links);
    }
    links.sort_by_key(|link| link.line);
    let mut remaining = links.as_slice();
    let mut discovered = Vec::new();
    for (line_number, line) in text.lines.iter().enumerate() {
        let line_end = remaining.partition_point(|link| link.line == line_number);
        let (explicit, rest) = remaining.split_at(line_end);
        remaining = rest;
        let discovered_start = discovered.len();
        let content = line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>();
        for (range, mut url) in document
            .file_references(&content)
            .into_iter()
            .chain(document.commits.references(&content))
        {
            // A generated artifact heading can spell the file's own name.
            // Keep the first explicit action reachable with Enter.
            if document.is_build_view
                && url.fragment().is_none()
                && url.to_file_path().is_ok_and(|path| path == document.path)
            {
                continue;
            }
            // Match the terminal renderer's local file URL form.
            if url.scheme() == "file" {
                url.set_host(Some(&document.environment.hostname))
                    .expect("local hostname is valid");
            }
            let start = Line::raw(&content[..range.start]).width();
            let end = Line::raw(&content[..range.end]).width();
            // Explicit Markdown links retain their destination, even when their label is a path.
            if !explicit
                .iter()
                .chain(&discovered[discovered_start..])
                .any(|link| link.start < end && link.end > start)
            {
                discovered.push(pulldown_cmark_mdcat::ratatui::LinkRegion {
                    line: line_number,
                    start,
                    end,
                    target: url.to_string(),
                });
            }
        }
    }
    links.extend(discovered);
    links.sort_by_key(|link| (link.line, link.start));
    (text, links)
}

#[cfg(test)]
fn anchor_line(
    document: &crate::navigation::Document,
    anchor: &str,
    settings: &Settings<'_>,
    resources: &dyn ResourceUrlHandler,
    options: mdcat::RenderOptions,
) -> Result<Option<usize>> {
    anchor_line_with_table_width(
        document,
        anchor,
        settings,
        resources,
        options,
        settings.terminal_size.columns,
    )
}

fn anchor_line_with_table_width(
    document: &crate::navigation::Document,
    anchor: &str,
    settings: &Settings<'_>,
    resources: &dyn ResourceUrlHandler,
    options: mdcat::RenderOptions,
    table_width: u16,
) -> Result<Option<usize>> {
    if document.is_tsv_table() {
        return Ok(None);
    }
    if document.blame.is_some() {
        return Ok(crate::navigation::source_line(anchor)
            .map(|line| line.min(document.source.lines().count().max(1)) - 1));
    }
    if document.language.is_some() {
        if let Some(line) = crate::navigation::source_line(anchor) {
            // Source rows start at the first displayed row and preserve newlines.
            let line = line.min(document.source.lines().count().max(1));
            let row = if document.is_formatted() {
                formatted_line_position(&document.source, &document.input, line - 1)
            } else {
                line - 1
            };
            return Ok(Some(row));
        }
    }
    let anchor = percent_encoding::percent_decode_str(anchor).decode_utf8_lossy();
    let Some(offset) = mdcat::toc::heading_offset(
        &document.input,
        markdown_options(options.smart_punctuation),
        &anchor,
    ) else {
        return Ok(None);
    };
    let (prefix, _) = render_document_with_table_width(
        document,
        &document.input[..offset],
        settings,
        resources,
        options,
        table_width,
    )?;
    let line = prefix
        .lines
        .iter()
        .rposition(|line| line.width() > 0)
        .map_or(0, |line| line + 2);
    Ok(Some(
        document.web.as_ref().map_or(line, |web| web.offset(line)),
    ))
}

fn resolve_fragment<'a>(
    event: pulldown_cmark::Event<'a>,
    document: &crate::navigation::Document,
) -> pulldown_cmark::Event<'a> {
    match event {
        pulldown_cmark::Event::Start(pulldown_cmark::Tag::Link {
            link_type,
            dest_url,
            title,
            id,
        }) if !model_link(&dest_url)
            && (dest_url.starts_with('#')
                || crate::navigation::split_line_reference(&dest_url).is_some()) =>
        {
            let target = if let Some(url) = document.line_link(&dest_url) {
                url.to_string()
            } else {
                document
                    .file_url()
                    .and_then(|url| Ok(url.join(&dest_url)?))
                    .map(|url| url.to_string())
                    .unwrap_or_else(|_| dest_url.to_string())
            };
            pulldown_cmark::Event::Start(pulldown_cmark::Tag::Link {
                link_type,
                dest_url: target.into(),
                title,
                id,
            })
        }
        other => other,
    }
}

fn available_links(
    document: &crate::navigation::Document,
    options: mdcat::RenderOptions,
) -> Vec<String> {
    let mut links = available_file_links(document, options);
    if let Some(blame) = &document.blame {
        for target in blame.targets() {
            if !links.contains(&target) {
                links.push(target);
            }
        }
    }
    for (_, url) in document.commits.references(&document.source) {
        let target = url.to_string();
        if !links.contains(&target) {
            links.push(target);
        }
    }
    links
}

fn available_file_links(
    document: &crate::navigation::Document,
    options: mdcat::RenderOptions,
) -> Vec<String> {
    if document.is_tsv_table() {
        return Vec::new();
    }
    if let Some(json) = document
        .json
        .as_ref()
        .filter(|_| !document.has_inline_model_metadata())
    {
        let mut targets = Vec::new();
        for string in json.strings(&document.source) {
            let urls = if let Some(url) = document.code_link(&string) {
                vec![url]
            } else {
                document
                    .file_references(&string)
                    .into_iter()
                    .map(|(_, url)| url)
                    .collect()
            };
            for url in urls {
                let target = url.to_string();
                if !targets.contains(&target) {
                    targets.push(target);
                }
            }
        }
        return targets;
    }
    if document.language.is_some() {
        let mut targets = Vec::new();
        for (_, url) in document.file_references(&document.input) {
            let target = url.to_string();
            if !targets.contains(&target) {
                targets.push(target);
            }
        }
        return targets;
    }
    let parse_options = markdown_options(options.smart_punctuation);
    let file_url = document.file_url().ok();
    let toc = if options.toc {
        mdcat::toc::build_toc_events(
            &document.input,
            parse_options,
            file_url.as_ref().map(url::Url::as_str),
        )
    } else {
        Vec::new()
    };
    let mut targets = Vec::new();
    let mut depth = 0usize;
    let parsed = crate::table_diff::augment(
        Parser::new_ext(&document.input, parse_options).collect(),
        document,
    );
    for event in toc
        .into_iter()
        .chain(parsed)
        .map(|event| resolve_fragment(event, document))
    {
        let url = match event {
            MarkdownEvent::Start(Tag::Image { dest_url, .. }) if document.web.is_some() => {
                url::Url::parse(&dest_url).ok()
            }
            MarkdownEvent::Start(Tag::Link { dest_url, .. }) => {
                depth += 1;
                url::Url::parse(&dest_url)
                    .or_else(|_| document.environment.base_url.join(&dest_url))
                    .ok()
            }
            MarkdownEvent::End(TagEnd::Link) => {
                depth = depth.saturating_sub(1);
                None
            }
            MarkdownEvent::Code(reference) if depth == 0 => {
                if let Some(url) = document.code_link(&reference) {
                    Some(url)
                } else {
                    for (_, url) in document.file_references(&reference) {
                        let target = url.to_string();
                        if !targets.contains(&target) {
                            targets.push(target);
                        }
                    }
                    None
                }
            }
            MarkdownEvent::Text(text) if depth == 0 => {
                for (_, url) in document.file_references(&text) {
                    let target = url.to_string();
                    if !targets.contains(&target) {
                        targets.push(target);
                    }
                }
                None
            }
            _ => None,
        };
        if let Some(url) = url {
            let target = url.to_string();
            if document.can_open(&target) && !targets.contains(&target) {
                targets.push(target);
            }
        }
    }
    targets
}

#[cfg(test)]
fn link_targets(
    links: &[pulldown_cmark_mdcat::ratatui::LinkRegion],
    document: &crate::navigation::Document,
) -> Vec<String> {
    let mut targets = Vec::new();
    for link in links {
        if document.can_open(&link.target) && !targets.contains(&link.target) {
            targets.push(link.target.clone());
        }
    }
    targets
}

fn centered(area: ratatui::layout::Rect, width: u16, height: u16) -> ratatui::layout::Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);
    ratatui::layout::Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    )
}

fn draw_prompt(
    frame: &mut ratatui::Frame<'_>,
    area: ratatui::layout::Rect,
    query: &crate::query::Query,
    no_colour: bool,
) {
    let area = centered(area, 76, 3);
    frame.render_widget(Clear, area);
    let input_width = Text::raw(&query.input).width();
    let offset = input_width.saturating_sub(usize::from(area.width.saturating_sub(3)));
    let title = if query.busy() {
        " Query · waiting for current response · Esc close "
    } else {
        " Ask about document "
    };
    frame.render_widget(
        Paragraph::new(query.input.as_str())
            .scroll((0, offset.min(u16::MAX as usize) as u16))
            .block(popup_block(no_colour).title(title)),
        area,
    );
    if area.width > 2 && area.height > 2 {
        frame.set_cursor_position((area.x + 1 + (input_width - offset) as u16, area.y + 1));
    }
}

fn scrollbar_position(row: u16, area: ratatui::layout::Rect, max_scroll: usize) -> usize {
    let height = usize::from(area.height.saturating_sub(2));
    let offset = usize::from(row.saturating_sub(area.y + 1)).min(height.saturating_sub(1));
    offset.saturating_mul(max_scroll) / height.saturating_sub(1).max(1)
}

fn document_block(
    title: &str,
    current: usize,
    total: usize,
    no_colour: bool,
    active: bool,
) -> Block<'static> {
    document_block_with_position(title, &format!("{current} / {total}"), no_colour, active)
}

fn document_block_with_position(
    title: &str,
    position: &str,
    no_colour: bool,
    active: bool,
) -> Block<'static> {
    let style = if no_colour {
        if active {
            Style::default()
        } else {
            Style::default().add_modifier(ratatui::style::Modifier::DIM)
        }
    } else {
        let brightness = if active { 180 } else { 90 };
        Style::default().fg(Color::Rgb(brightness, brightness, brightness))
    };
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(style)
        .title_style(style)
        .padding(Padding::new(1, 1, 0, 0))
        .title(format!(" {title} "))
        .title_bottom(Line::raw(format!(" {position} ──")).right_aligned())
}

fn caption_dot_position(parent: ratatui::layout::Rect) -> (u16, u16) {
    // The right-aligned title ends with a space and the border corner.
    (parent.right().saturating_sub(3), parent.y)
}

fn draw_caption_files<'a>(
    frame: &mut ratatui::Frame<'_>,
    parent: ratatui::layout::Rect,
    files: impl Iterator<Item = &'a std::path::Path>,
    no_colour: bool,
) {
    use unicode_segmentation::UnicodeSegmentation;
    use unicode_width::UnicodeWidthStr;

    let rows = usize::from(parent.height.saturating_sub(3));
    let columns = usize::from(parent.width.saturating_sub(4));
    if rows == 0 || columns == 0 {
        return;
    }
    let mut lines = Vec::new();
    let mut count = 0;
    for path in files {
        count += 1;
        if lines.len() == rows {
            continue;
        }
        let mut name = path.to_string_lossy().replace(char::is_control, "�");
        if name.width() > columns {
            // Keep the filename visible when a nested path is too long.
            let mut start = name.len();
            let mut width = 1;
            for (index, grapheme) in name.grapheme_indices(true).rev() {
                width += grapheme.width();
                if width > columns {
                    break;
                }
                start = index;
            }
            name = format!("…{}", &name[start..]);
        }
        lines.push(Line::raw(name));
    }
    if lines.is_empty() {
        return;
    }
    if count > rows && rows > 1 {
        lines[rows - 1] = Line::raw(format!("… {} more", count - rows + 1));
    }
    let title = if parent.width >= 24 {
        format!(" Changed files ({count}) ")
    } else {
        format!(" {count} files ")
    };
    let text = Text::from(lines);
    let width = (text.width() + 4).max(title.width() + 2).min(parent.width.into()) as u16;
    let rect = ratatui::layout::Rect::new(
        parent.right() - width, parent.y + 1, width, text.height() as u16 + 2,
    );
    let block = popup_block(no_colour).title(title).padding(Padding::horizontal(1));
    frame.render_widget(Clear, rect);
    frame.render_widget(Paragraph::new(text).block(block), rect);
}

fn popup_block<'a>(no_colour: bool) -> Block<'a> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(if no_colour {
            Style::default()
        } else {
            Style::default().fg(Color::Rgb(180, 167, 235))
        })
}

#[derive(Default)]
struct ResponseWindow {
    visible: bool,
    no_colour: bool,
    lines: Vec<Line<'static>>,
    cached_markdown: String,
    cached_width: u16,
    rendered: Text<'static>,
    full_chars: usize,
    animate_text: bool,
    revealed_chars: usize,
    reveal_updated: Option<std::time::Instant>,
    title: String,
    title_started: Option<std::time::Instant>,
    wide_started: Option<std::time::Instant>,
    bounds: ratatui::layout::Rect,
    area: ratatui::layout::Rect,
    initialized: bool,
    moved: bool,
    desired_width: usize,
    animate_resize: bool,
    target_area: ratatui::layout::Rect,
    resize_from: ratatui::layout::Rect,
    resize_started: Option<std::time::Instant>,
    scroll: usize,
    drag: Option<(u16, u16)>,
}

impl ResponseWindow {
    fn fit(&mut self, bounds: ratatui::layout::Rect) {
        self.bounds = bounds;
        let max_width = bounds
            .width
            .saturating_sub(4)
            .clamp(5, 84)
            .min(bounds.width);
        let width = self.desired_width.max(5).min(usize::from(max_width)) as u16;
        let max_height = bounds.height.saturating_sub(4).max(3).min(bounds.height);
        let height = self
            .lines
            .len()
            .max(1)
            .saturating_add(2)
            .min(usize::from(max_height)) as u16;
        let target = if !self.moved {
            centered(bounds, width, height)
        } else {
            ratatui::layout::Rect::new(
                self.area
                    .x
                    .clamp(bounds.x, bounds.right().saturating_sub(width)),
                self.area
                    .y
                    .clamp(bounds.y, bounds.bottom().saturating_sub(height)),
                width,
                height,
            )
        };
        if !self.initialized || !self.animate_resize {
            self.area = target;
            self.target_area = target;
            self.resize_started = None;
            self.initialized = true;
        } else if self.target_area != target {
            self.resize_from = self.area.intersection(bounds);
            self.area = self.resize_from;
            self.target_area = target;
            self.resize_started = Some(std::time::Instant::now());
        }
    }

    fn advance_resize(&mut self) {
        if let Some(start) = self.resize_started {
            let elapsed = start.elapsed();
            self.area = resize_frame(self.resize_from, self.target_area, elapsed);
            if elapsed.as_millis() >= 180 {
                self.resize_started = None;
            }
        }
        if self.animate_resize {
            let width = phased_width(
                self.title_started
                    .map(|start| start.elapsed())
                    .filter(|_| !self.title.is_empty()),
                self.wide_started.map(|start| start.elapsed()),
            );
            self.area.width = width.min(
                self.bounds
                    .width
                    .saturating_sub(4)
                    .clamp(5, 84)
                    .min(self.bounds.width),
            );
            if !self.moved {
                self.area.x = self.bounds.x + self.bounds.width.saturating_sub(self.area.width) / 2;
                self.area.y =
                    self.bounds.y + self.bounds.height.saturating_sub(self.area.height) / 2;
            } else {
                self.area.x = self.area.x.clamp(
                    self.bounds.x,
                    self.bounds.right().saturating_sub(self.area.width),
                );
                self.area.y = self.area.y.clamp(
                    self.bounds.y,
                    self.bounds.bottom().saturating_sub(self.area.height),
                );
            }
        }
    }

    fn move_by(&mut self, x: i16, y: i16, bounds: ratatui::layout::Rect) {
        self.moved = true;
        self.area.x = self.area.x.saturating_add_signed(x);
        self.area.y = self.area.y.saturating_add_signed(y);
        self.fit(bounds);
    }

    fn refresh(
        &mut self,
        bounds: ratatui::layout::Rect,
        query: &crate::query::Query,
        spinner: char,
        renderer: &Renderer<'_>,
    ) {
        if self.title != query.title {
            self.title.clone_from(&query.title);
            self.title_started = Some(std::time::Instant::now());
            self.wide_started = None;
        }
        let max_width = bounds
            .width
            .saturating_sub(4)
            .clamp(5, 84)
            .min(bounds.width);
        let columns = max_width.saturating_sub(2).max(1);
        if query.response.is_empty() {
            self.cached_markdown.clear();
            self.rendered = Text::default();
            self.full_chars = 0;
            self.revealed_chars = 0;
            self.reveal_updated = None;
            self.lines = if query.busy() {
                vec![Line::raw(format!(" {spinner} "))]
            } else {
                Vec::new()
            };
        } else {
            if self.cached_markdown != query.response || self.cached_width != columns {
                self.rendered = Renderer::new(renderer.options().clone().width(columns))
                    .text_from_str(&query.response)
                    .unwrap_or_else(|error| {
                        tracing::warn!(%error, "Unable to render response Markdown");
                        Text::raw(query.response.clone())
                    });
                // The terminal renderer adds outer blank lines; window borders supply that space.
                while self
                    .rendered
                    .lines
                    .first()
                    .is_some_and(|line| line.to_string().trim().is_empty())
                {
                    self.rendered.lines.remove(0);
                }
                while self
                    .rendered
                    .lines
                    .last()
                    .is_some_and(|line| line.to_string().trim().is_empty())
                {
                    self.rendered.lines.pop();
                }
                if self.no_colour {
                    for line in &mut self.rendered.lines {
                        line.style = Style::default();
                        for span in &mut line.spans {
                            span.style = Style::default();
                        }
                    }
                }
                self.full_chars = self
                    .rendered
                    .lines
                    .iter()
                    .map(|line| {
                        line.spans
                            .iter()
                            .map(|span| span.content.chars().count())
                            .sum::<usize>()
                            + 1
                    })
                    .sum();
                self.cached_markdown.clone_from(&query.response);
                self.cached_width = columns;
            }
            if self.animate_text {
                let now = std::time::Instant::now();
                let updated = self.reveal_updated.get_or_insert(now);
                let steps = (now.duration_since(*updated).as_millis() / 15) as usize;
                self.revealed_chars = self
                    .revealed_chars
                    .saturating_add(steps)
                    .min(self.full_chars);
                if self.revealed_chars == self.full_chars {
                    *updated = now;
                } else if steps > 0 {
                    *updated += std::time::Duration::from_millis(steps as u64 * 15);
                }
            } else {
                self.revealed_chars = self.full_chars;
            }
            self.lines = reveal_lines(&self.rendered, self.revealed_chars);
        }
        let long_line = self.rendered.lines.iter().any(|line| line.width() > 62);
        let standard_complete = !self.animate_resize
            || self
                .title_started
                .is_some_and(|start| start.elapsed().as_millis() >= 100);
        if long_line && standard_complete && self.wide_started.is_none() {
            self.wide_started = Some(std::time::Instant::now());
        }
        self.desired_width = if self.wide_started.is_some() {
            84
        } else if !self.title.is_empty() || self.full_chars > 0 {
            64
        } else {
            5
        };
        self.fit(bounds);
    }

    fn animating_answer(&self) -> bool {
        self.animate_text && self.revealed_chars < self.full_chars
    }

    fn caption(&self, elapsed: std::time::Duration) -> String {
        self.title
            .chars()
            .take((elapsed.as_millis() / 40) as usize)
            .collect()
    }

    fn animating_caption(&self) -> bool {
        self.title_started.is_some_and(|start| {
            start.elapsed().as_millis() < self.title.chars().count() as u128 * 40
        })
    }

    fn draw(&mut self, frame: &mut ratatui::Frame<'_>) {
        frame.render_widget(Clear, self.area);
        let height = usize::from(self.area.height.saturating_sub(2));
        self.scroll = self.scroll.min(self.lines.len().saturating_sub(height));
        let text = Text::from(
            self.lines
                .iter()
                .skip(self.scroll)
                .take(height)
                .cloned()
                .collect::<Vec<_>>(),
        );
        frame.render_widget(
            Paragraph::new(text).block(if self.title.is_empty() {
                popup_block(self.no_colour)
            } else {
                popup_block(self.no_colour).title(format!(
                    " {} ",
                    self.caption(
                        self.title_started
                            .map(|start| start.elapsed())
                            .unwrap_or_default()
                    )
                ))
            }),
            self.area,
        );
        if self.lines.len() > height && height > 0 && self.area.width > 2 {
            let track = ratatui::layout::Rect::new(
                self.area.right() - 1,
                self.area.y + 1,
                1,
                self.area.height - 2,
            );
            let mut state = ScrollbarState::new(self.lines.len().saturating_sub(height) + 1)
                .position(self.scroll)
                .viewport_content_length(height);
            let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .begin_symbol(None)
                .end_symbol(None)
                .track_symbol(Some("│"))
                .thumb_symbol("┃")
                .track_style(if self.no_colour {
                    Style::default()
                } else {
                    Style::default().fg(Color::Rgb(80, 80, 80))
                })
                .thumb_style(if self.no_colour {
                    Style::default()
                } else {
                    Style::default().fg(Color::Rgb(180, 180, 180))
                });
            frame.render_stateful_widget(scrollbar, track, &mut state);
        }
    }
}

fn reveal_lines(text: &Text<'static>, mut remaining: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for line in &text.lines {
        if remaining == 0 {
            break;
        }
        let mut visible = line.clone();
        visible.spans.clear();
        for span in &line.spans {
            if remaining == 0 {
                break;
            }
            let content = span.content.chars().take(remaining).collect::<String>();
            remaining = remaining.saturating_sub(content.chars().count());
            let mut visible_span = span.clone();
            visible_span.content = content.into();
            visible.spans.push(visible_span);
        }
        lines.push(visible);
        remaining = remaining.saturating_sub(1); // newline
    }
    lines
}

fn phased_width(
    title_elapsed: Option<std::time::Duration>,
    wide_elapsed: Option<std::time::Duration>,
) -> u16 {
    if let Some(elapsed) = wide_elapsed {
        64 + (20 * elapsed.as_millis().min(80) / 80) as u16
    } else if let Some(elapsed) = title_elapsed {
        5 + (59 * elapsed.as_millis().min(100) / 100) as u16
    } else {
        5
    }
}

fn resize_frame(
    from: ratatui::layout::Rect,
    to: ratatui::layout::Rect,
    elapsed: std::time::Duration,
) -> ratatui::layout::Rect {
    let progress = elapsed.as_millis().min(180) as i64;
    let lerp = |start: u16, end: u16| {
        (i64::from(start) + (i64::from(end) - i64::from(start)) * progress / 180) as u16
    };
    ratatui::layout::Rect::new(
        lerp(from.x, to.x),
        lerp(from.y, to.y),
        lerp(from.width, to.width),
        lerp(from.height, to.height),
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn wheel_batch_preserves_reversals_and_stops_at_clicks() {
        use super::{
            batch_scroll, scroll_document, wheel_step, Event, KeyModifiers, MouseButton,
            MouseEvent, MouseEventKind,
        };

        let mouse = |kind, column| MouseEvent {
            kind,
            column,
            row: 1,
            modifiers: KeyModifiers::NONE,
        };
        let click = Event::Mouse(mouse(MouseEventKind::Down(MouseButton::Left), 6));
        let mut queued = [
            Event::Mouse(mouse(MouseEventKind::Moved, 4)),
            Event::Mouse(mouse(MouseEventKind::ScrollUp, 5)),
            click.clone(),
            Event::Mouse(mouse(MouseEventKind::ScrollUp, 6)),
        ]
        .into_iter();
        let (batch, pending) = batch_scroll(
            mouse(MouseEventKind::ScrollDown, 3),
            |mouse| wheel_step(mouse.kind).is_some() || mouse.kind == MouseEventKind::Moved,
            || Ok(queued.next()),
        )
        .unwrap();
        let mut scroll = 9;
        scroll_document(
            &mut scroll,
            10,
            5,
            None,
            batch.iter().filter_map(|mouse| wheel_step(mouse.kind)),
        );
        assert_eq!(scroll, 7);
        assert_eq!(batch[1].kind, MouseEventKind::Moved);
        assert_eq!(
            batch.last().map(|mouse| (mouse.column, mouse.row)),
            Some((5, 1))
        );
        assert_eq!(pending, Some(click));
        assert_eq!(queued.count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn panic_restores_extra_terminal_modes() {
        const CHILD: &str = "MDCAT_TEST_TERMINAL_PANIC_CHILD";
        if std::env::var_os(CHILD).is_some() {
            super::install_terminal_panic_hook();
            let _terminal = std::env::var_os("MDCAT_TEST_TERMINAL_PANIC_TTY")
                .map(|_| super::enter_terminal().unwrap());
            panic!("terminal cleanup test");
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "analyzer::tests::panic_restores_extra_terminal_modes",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(!output.status.success());
        for sequence in ["\x1b[?1000l", "\x1b[?1004l", "\x1b[?2004l"] {
            assert!(output
                .stdout
                .windows(sequence.len())
                .any(|s| s == sequence.as_bytes()));
        }
        assert!(String::from_utf8_lossy(&output.stderr).contains("terminal cleanup test"));
    }

    #[test]
    fn indexing_progress_shares_the_footer_and_hides_when_finished_or_narrow() {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 8)).unwrap();
        for status in [Some(" indexing 32% "), None] {
            terminal
                .draw(|frame| {
                    let area = frame.area();
                    frame.render_widget(
                        super::document_block("sample.cpp", 291, 500, true, true),
                        area,
                    );
                    let width = super::draw_indexing_progress(frame, area, 60, status);
                    frame.render_widget(
                        ratatui::text::Line::from(" Source line 291 "),
                        ratatui::layout::Rect::new(2, 7, width, 1),
                    );
                })
                .unwrap();
            let footer: String = (0..80)
                .map(|x| terminal.backend().buffer()[(x, 7)].symbol())
                .collect();
            assert!(footer.contains("Source line 291"));
            assert_eq!(footer.contains("indexing 32%"), status.is_some());
        }
        terminal
            .draw(|frame| {
                assert_eq!(
                    super::draw_indexing_progress(
                        frame,
                        ratatui::layout::Rect::new(0, 0, 18, 8),
                        14,
                        Some(" indexing 32% ")
                    ),
                    14
                );
            })
            .unwrap();
    }

    #[test]
    fn batch_line_mapping_matches_individual_mapping() {
        let before = "\nvoid first(){work();}\n\nvoid second(){}\n";
        let after = "void first() {\n  work();\n}\n\nvoid second() {\n}\n\n";
        let batch = super::formatted_line_positions(before, after);
        for (line, row) in batch.into_iter().enumerate() {
            assert_eq!(row, super::formatted_line_position(before, after, line));
        }
    }

    #[test]
    fn formatting_preserves_approximate_code_position_in_both_directions() {
        let original = "void f() {\n  int x=1; int y=2;\n  use(x,y);\n}\n";
        let formatted = "void f() {\n    int x = 1;\n    int y = 2;\n    use(x, y);\n}\n";
        assert_eq!(super::formatted_line_position(original, formatted, 2), 3);
        assert_eq!(super::formatted_line_position(formatted, original, 3), 2);
        let anchor = super::formatted_line_position(original, formatted, 2);
        assert_eq!(super::source_line_scroll(anchor + 20, 40), 19);
        assert_eq!(super::formatted_line_position(original, formatted, 1), 1);
        assert_eq!(super::formatted_line_position("\n\n", "\n", 10), 0);
    }
    #[test]
    fn frozen_scope_header_preserves_frame_and_scrollbar() {
        use ratatui::{backend::TestBackend, layout::Rect, Terminal};
        let mut terminal = Terminal::new(TestBackend::new(40, 8)).unwrap();
        terminal
            .draw(|frame| {
                frame.buffer_mut()[(0, 1)].set_symbol("│");
                frame.buffer_mut()[(38, 1)].set_symbol("┃");
                super::draw_frozen_scope(frame, Rect::new(0, 0, 40, 8), "Example::render()", true);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(0, 1)].symbol(), "│");
        assert_eq!(buffer[(1, 1)].symbol(), "╭");
        assert_eq!(buffer[(1, 2)].symbol(), "┊");
        assert_eq!(buffer[(3, 1)].symbol(), "E");
        assert_eq!(buffer[(38, 1)].symbol(), "┃");
    }

    #[test]
    fn scope_hint_draws_corners_and_clips_to_the_viewport() {
        use ratatui::{backend::TestBackend, layout::Rect, Terminal};
        let mut terminal = Terminal::new(TestBackend::new(20, 8)).unwrap();
        let scope = Some(crate::scope_hint::Scope { first: 1, last: 4 });
        terminal
            .draw(|frame| {
                super::draw_scope_hint(frame, Rect::new(0, 0, 20, 8), 0, scope, true);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(1, 2)].symbol(), "╭");
        assert_eq!(buffer[(1, 3)].symbol(), "│");
        assert_eq!(buffer[(1, 5)].symbol(), "╰");
        terminal
            .draw(|frame| {
                super::draw_scope_hint(frame, Rect::new(0, 0, 20, 4), 2, scope, true);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(1, 0)].symbol(), " ");
        assert_eq!(buffer[(1, 1)].symbol(), "│");
        assert_eq!(buffer[(1, 2)].symbol(), "│");
        assert_eq!(buffer[(1, 3)].symbol(), " ");
    }

    #[test]
    fn caption_hover_matches_dot_cells_and_shows_relative_paths() {
        use ratatui::{backend::TestBackend, layout::Rect, Terminal};
        use std::path::Path;
        let mut terminal = Terminal::new(TestBackend::new(50, 10)).unwrap();
        let parent = Rect::new(2, 1, 44, 9);
        for symbol in ["⦁", "•", "·"] {
            terminal.draw(|frame| {
                let block = document_block("./", 1, 0, true, false)
                    .title_top(Line::raw(format!(" {symbol} ")).right_aligned());
                frame.render_widget(block, parent);
                draw_caption_files(frame, parent, [Path::new("src/a.rs"), Path::new("b.md")].into_iter(), true);
            }).unwrap();
            let buffer = terminal.backend().buffer();
            assert_eq!(buffer[caption_dot_position(parent)].symbol(), symbol);
            let row = |y| (0..50).map(|x| buffer[(x, y)].symbol()).collect::<String>();
            assert!(row(2).contains("Changed files (2)"));
            assert!(row(3).contains("src/a.rs"));
            assert!(row(4).contains("b.md"));
        }
    }

    #[test]
    fn caption_tooltip_preserves_path_ends_and_counts_overflow() {
        use ratatui::{backend::TestBackend, Terminal};
        use std::path::Path;
        let mut terminal = Terminal::new(TestBackend::new(20, 5)).unwrap();
        let paths = ["nested/directory/資料.md", "b", "c"];
        terminal.draw(|frame| {
            draw_caption_files(frame, frame.area(), paths.iter().map(Path::new), false);
        }).unwrap();
        let buffer = terminal.backend().buffer();
        let row = |y| (0..20).map(|x| buffer[(x, y)].symbol()).collect::<String>();
        assert!(row(2).contains("…"));
        assert!(row(2).contains(".md"));
        assert!(row(3).contains("… 2 more"));
    }

    #[test]
    fn change_arrows_match_title_cells_and_fit_narrow_windows() {
        use ratatui::{backend::TestBackend, layout::Rect, Terminal};
        let mut changes = crate::file_changes::Changes::default();
        assert!(file_change_title(&changes, false, false, 80, true).is_none());
        changes.added = 850;
        let mut terminal = Terminal::new(TestBackend::new(100, 8)).unwrap();
        for width in [35, 18, 5] {
            let area = Rect::new(3, 2, 70, 5);
            let summary = file_change_title(&changes, true, true, width, true).unwrap();
            assert!(summary.width() <= width);
            if width == 35 {
                assert_eq!(summary.to_string(), "[850 ++++++++++++++++++++]   ─");
            }
            terminal
                .draw(|frame| {
                    frame.render_widget(
                        document_block("doc", 1, 50, false, true).title_top(summary),
                        area,
                    );
                })
                .unwrap();
            for x in area.x..area.right() {
                let symbol = terminal.backend().buffer()[(x, area.y)].symbol();
                let direction = match symbol {
                    "" => Some(false),
                    "" => Some(true),
                    _ => None,
                };
                assert_eq!(change_arrow_at(area, x), direction);
            }
        }
        assert!(file_change_title(&changes, false, false, 4, true).is_none());
    }

    #[test]
    fn change_scroll_follows_the_frame_schedule_in_both_directions() {
        for (start, end) in [(0usize, 8), (0, 1500), (1500, 0)] {
            let steps = [1, 1, 2, start.abs_diff(end) - 6, 1, 1];
            let mut nav = ChangeNavigation {
                animation: ChangeScroll::new(start, end),
                ..Default::default()
            };
            let mut now = nav.animation.as_ref().unwrap().next_frame;
            let mut scroll = start;
            nav.advance(&mut scroll, now - ChangeScroll::FRAME);
            assert_eq!(scroll, start);
            for step in steps {
                let previous = scroll;
                nav.advance(&mut scroll, now);
                assert_eq!(scroll.abs_diff(previous), step);
                nav.advance(&mut scroll, now + ChangeScroll::FRAME / 2);
                assert_eq!(scroll.abs_diff(previous), step);
                now += ChangeScroll::FRAME;
            }
            assert_eq!(scroll, end);
            assert!(nav.animation.is_none());
        }
    }

    #[test]
    fn change_scroll_lands_exactly_and_can_retarget_mid_jump() {
        assert!(ChangeScroll::new(1, 1).is_none());
        for distance in (1..=512).chain([10_000, 1_000_000]) {
            let mut previous = 0;
            for row in ChangeScroll::new(0, distance).unwrap().positions {
                assert!(previous < row && row <= distance);
                previous = row;
            }
            assert_eq!(previous, distance);
        }
        let mut nav = ChangeNavigation {
            targets: vec![4, 230, 456],
            ..Default::default()
        };
        let mut scroll = 0;
        assert_eq!(nav.jump(true, scroll, 12, 500), Some(4));
        assert!(nav.animation.is_none());
        assert_eq!(nav.jump(true, scroll, 12, 500), Some(230));
        let start = nav.animation.as_ref().unwrap().next_frame;
        nav.advance(&mut scroll, start + ChangeScroll::FRAME);
        assert_eq!(scroll, 2);
        assert_eq!(nav.jump(true, scroll, 12, 500), Some(456));
        let next = nav.animation.as_ref().unwrap().next_frame;
        nav.advance(&mut scroll, next);
        assert_eq!(scroll, 3);
        // A repeated jump beyond the last change leaves the current animation alone.
        assert_eq!(nav.jump(true, scroll, 12, 500), None);
        nav.advance(&mut scroll, next + std::time::Duration::from_secs(2));
        assert_eq!(scroll, 452);
        assert!(nav.animation.is_none());
    }

    #[test]
    fn change_jumps_group_shades_and_stop_at_both_ends_even_when_scroll_is_clamped() {
        let dir = tempfile::tempdir().unwrap();
        let document = crate::navigation::Document::from_source(
            dir.path().join("test.txt"),
            String::new(),
            Default::default(),
        )
        .unwrap();
        let markers =
            crate::file_changes::MarkerRanges([vec![2..4, 19..20], vec![1..2, 17..18]]);
        let mut nav = ChangeNavigation::new(&markers, &document, &Vec::new(), &[], 20);
        assert_eq!(nav.targets, [1, 17, 19]);
        let mut scroll = 0;
        for (next, target, row, top) in [
            (true, Some(1), 1, 0),
            (false, None, 1, 0),
            (true, Some(17), 17, 10),
            (true, Some(19), 19, 10),
            (true, None, 19, 10),
            (false, Some(17), 17, 10),
            (false, Some(1), 1, 0),
            (false, None, 1, 0),
        ] {
            assert_eq!(nav.jump(next, scroll, 10, 10), target);
            assert_eq!(nav.selected, Some((row, top)));
            nav.advance(
                &mut scroll,
                std::time::Instant::now() + std::time::Duration::from_secs(1),
            );
            assert_eq!(scroll, top);
        }
    }

    #[test]
    fn file_changes_mark_only_the_visible_left_margin() {
        use ratatui::{backend::TestBackend, layout::Rect, Terminal};

        let mut terminal = Terminal::new(TestBackend::new(20, 8)).unwrap();
        let area = Rect::new(2, 1, 16, 5);
        let syntax = Style::default().fg(Color::Blue).bg(Color::Yellow);
        let markers = crate::file_changes::MarkerRanges([vec![0..2], vec![3..5, 6..9]]);
        for (colour, dark) in [(true, true), (true, false), (false, true)] {
            terminal
                .draw(|frame| {
                    frame.render_widget(
                        Paragraph::new(Text::from(vec![Line::styled("code", syntax); 3]))
                            .block(document_block("file", 1, 3, false, true)),
                        area,
                    );
                    draw_file_changes(frame, area, 1, &markers, colour, dark);
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            for (y, shade) in [(2, 0), (4, 1)] {
                assert_eq!(buffer[(2, y)].symbol(), "│");
                assert_eq!(buffer[(3, y)].symbol(), "▌");
                assert_eq!(
                    buffer[(3, y)].fg,
                    if colour {
                        change_marker_styles(dark)[shade].fg.unwrap()
                    } else {
                        Color::Reset
                    }
                );
                assert_eq!(buffer[(3, y)].bg, Color::Reset);
                assert_eq!(buffer[(4, y)].symbol(), "c");
                assert_eq!(buffer[(4, y)].fg, Color::Blue);
                assert_eq!(buffer[(4, y)].bg, Color::Yellow);
            }
            assert_eq!(buffer[(3, 3)].symbol(), " ");
            assert_ne!(buffer[(3, 5)].symbol(), "▌");
        }
    }

    #[test]
    fn scrollbar_find_hits_override_age_shades_and_keep_the_thumb() {
        use ratatui::{backend::TestBackend, layout::Rect, Terminal};

        let mut terminal = Terminal::new(TestBackend::new(20, 8)).unwrap();
        let track = Rect::new(18, 1, 1, 6);
        terminal
            .draw(|frame| {
                for y in track.y..track.bottom() {
                    let symbol = if y == 3 { "┃" } else { "│" };
                    frame.buffer_mut()[(track.x, y)]
                        .set_symbol(symbol)
                        .set_style(Style::default().fg(Color::Gray));
                }
                draw_scrollbar_markers(
                    frame,
                    track,
                    120_001,
                    Some(&crate::file_changes::MarkerRanges([
                        vec![0..1, 41_000..41_001],
                        vec![40_000..60_001, 120_000..120_001],
                    ])),
                    &[(20_001, 3, 5), (41_000, 2, 4)],
                    true,
                    true,
                );
            })
            .unwrap();

        let buffer = terminal.backend().buffer();
        let styles = change_marker_styles(true);
        for (y, shade) in [(1, 0), (4, 1), (6, 1)] {
            assert_eq!(buffer[(track.x, y)].symbol(), "▌");
            assert_eq!(buffer[(track.x, y)].fg, styles[shade].fg.unwrap());
        }
        assert_eq!(buffer[(track.x, 2)].symbol(), "▌");
        assert_eq!(buffer[(track.x, 2)].fg, Color::Yellow);
        assert_eq!(buffer[(track.x, 3)].symbol(), "┃");
        assert_eq!(buffer[(track.x, 3)].fg, Color::Yellow);
        assert_eq!(buffer[(track.x, 5)].symbol(), "│");
        assert_eq!(buffer[(track.x, 5)].fg, Color::Gray);
    }

    #[test]
    fn source_line_jump_positions_and_highlights_the_target() {
        use ratatui::{
            backend::TestBackend,
            layout::Rect,
            style::{Color, Modifier},
            Terminal,
        };
        assert_eq!(super::source_line_scroll(100, 40), 96);
        assert_eq!(super::source_line_scroll(2, 40), 0);
        assert_eq!(super::source_line_scroll(100, 3), 98);
        let mut terminal = Terminal::new(TestBackend::new(20, 8)).unwrap();
        terminal
            .draw(|frame| {
                super::draw_source_line_highlight(
                    frame,
                    Rect::new(0, 0, 20, 8),
                    90,
                    Some(92),
                    false,
                    true,
                )
            })
            .unwrap();
        assert_eq!(
            terminal.backend().buffer()[(2, 3)].bg,
            Color::Rgb(48, 58, 76)
        );
        assert_eq!(terminal.backend().buffer()[(2, 2)].bg, Color::Reset);
        terminal
            .draw(|frame| {
                super::draw_source_line_highlight(
                    frame,
                    Rect::new(0, 0, 20, 8),
                    90,
                    Some(92),
                    true,
                    true,
                )
            })
            .unwrap();
        assert!(terminal.backend().buffer()[(2, 3)]
            .modifier
            .contains(Modifier::REVERSED));
    }
    #[test]
    fn grep_finalization_handles_closed_directory_or_missing_snapshot() {
        assert!(super::apply_grep(None, None, None).is_err());
        assert!(super::apply_grep(None, None, Some("pattern")).is_err());
        let (dir, _) = crate::git_links::tests::repository();
        let mut view = crate::directory_view::DirectoryView::load(dir.path()).unwrap();
        assert!(super::apply_grep(Some(&mut view), None, None).is_err());
    }
    use super::*;

    #[test]
    fn json_left_closes_nested_document_only_at_first_line() {
        let source = r#"{"child":{"value":1}}"#;
        let mut json = crate::json_view::JsonView::parse(source).unwrap();
        let original = json.render(source, true);
        assert_eq!(json_left(&mut json, true), (true, false));
        assert_eq!(json.render(source, true), original);

        json.cursor = 1;
        assert_eq!(json_left(&mut json, true), (false, true));
        assert_eq!(json.cursor, 1);
        assert_ne!(json.render(source, true), original);

        let mut root = crate::json_view::JsonView::parse(source).unwrap();
        assert_eq!(json_left(&mut root, false), (false, true));
        assert_ne!(root.render(source, true), original);
    }

    #[test]
    fn double_click_finds_the_clicked_occurrence_without_scrolling() {
        use crate::text_selection::Point;
        use std::time::{Duration, Instant};
        let text = Text::from("a a");
        let point = Point { row: 0, column: 2 };
        let now = Instant::now();
        let previous = Some((point, now));
        let click = |column, ms| {
            double_clicked_word(previous, Point { row: 0, column }, now + Duration::from_millis(ms), &text)
        };
        assert_eq!(click(0, 100), None);
        assert_eq!(click(2, 401), None);
        let mut search = Search::default();
        search.find_word(click(2, 100).unwrap(), point);
        assert_eq!(search.query, "a");
        assert_eq!(search.cursor, 1);
        assert!(search.pending_until.unwrap() <= Instant::now());
        assert_eq!(search.finish_pending(&text), None);
        assert_eq!(search.current, Some(1));
    }

    #[test]
    fn search_matches_across_styles_and_highlights_unicode_columns() {
        use ratatui::{backend::TestBackend, layout::Rect, Terminal};
        let text = Text::from(vec![
            Line::from(vec![
                ratatui::text::Span::raw("界 "),
                ratatui::text::Span::styled(
                    "AL",
                    Style::default().add_modifier(ratatui::style::Modifier::BOLD),
                ),
                ratatui::text::Span::raw("pha alpha"),
            ]),
            Line::raw("another ALPHA"),
        ]);
        let mut search = Search {
            open: true,
            query: "alpha".into(),
            ..Default::default()
        };
        search.rebuild(&text);
        assert_eq!(search.matches, vec![(0, 3, 8), (0, 9, 14), (1, 8, 13)]);
        assert_eq!(search.results, [0, 2]);
        assert_eq!(search.select_result(0), Some(0));
        assert_eq!(search.move_result(1), Some(1));
        assert_eq!(search.first_at_or_after(1), Some(1));
        assert_eq!(search.next(true), Some(0));
        assert_eq!(search.next(false), Some(1));
        let mut terminal = Terminal::new(TestBackend::new(30, 5)).unwrap();
        terminal
            .draw(|frame| {
                frame.render_widget(Paragraph::new(text.clone()), Rect::new(2, 1, 26, 3));
                search.highlight(frame, Rect::new(0, 0, 30, 5), 0, false);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(1, 2)].symbol(), "›");
        assert_eq!(buffer[(1, 2)].fg, Color::Yellow);
        assert_ne!(buffer[(1, 1)].symbol(), "›");
        assert_eq!(buffer[(5, 1)].bg, Color::Yellow);
        assert_eq!(buffer[(11, 1)].bg, Color::Yellow);
        assert_eq!(buffer[(10, 2)].bg, Color::Yellow);
        assert_ne!(buffer[(4, 1)].bg, Color::Yellow);

        search.open = false;
        assert!(search.displayed_matches().is_empty());
        terminal
            .draw(|frame| {
                frame.render_widget(Paragraph::new(text), Rect::new(2, 1, 26, 3));
                search.highlight(frame, Rect::new(0, 0, 30, 5), 0, false);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert_ne!(buffer[(1, 2)].symbol(), "›");
        assert_ne!(buffer[(10, 2)].bg, Color::Yellow);
    }

    #[test]
    fn find_snippet_keeps_a_match_beyond_the_start_of_a_long_line_visible() {
        let line = Line::raw("界界界界界界界界界界 q8_0 rest");
        let preview = Line::from(find_snippet(&line, 21..25, 12, false));
        assert!(preview.to_string().starts_with('…'));
        assert!(preview.width() <= 12);
        assert!(preview
            .spans
            .iter()
            .any(|span| span.content == "q8_0" && span.style.fg == Some(Color::Yellow)));
    }

    #[test]
    fn nearby_result_selection_skips_file_headers_and_keeps_the_local_result() {
        use crate::find_files::{Hit, Row, Scope};
        let mut search = Search {
            query: "needle".into(),
            ..Search::default()
        };
        search.nearby.scope = Some(Scope {
            source: "current.txt".into(),
            project: None,
        });
        let text = Text::raw("one\nneedle");
        search.rebuild(&text);
        search.first_at_or_after(0);
        let hit = |name: &str| {
            Row::Hit(Hit {
                path: std::sync::Arc::new(name.into()),
                line: 42,
                text: "needle".into(),
                columns: 0..6,
            })
        };
        search.nearby.state = NearbyState::Ready(vec![
            Row::File("a.txt".into()),
            hit("a.txt"),
            Row::File("b.txt".into()),
            hit("b.txt"),
        ]);
        assert_eq!(search.popup_rows(), 2);
        assert_eq!(search.selected_result(), Some(0));
        assert_eq!(
            search
                .popup_line(1, false, &text, 40, false, Style::default())
                .unwrap()
                .to_string()
                .trim(),
            "… nearby (2) …"
        );
        assert_eq!(search.move_result(1), None);
        assert_eq!(search.popup_rows(), 5);
        assert_eq!(search.selected_result(), Some(2));
        assert_eq!(search.selected_line(), Some(1));
        assert_eq!(search.nearby_hit().unwrap().line, 42);
        assert_eq!(search.move_result(1), None);
        assert_eq!(search.selected_result(), Some(4));
        assert_eq!(search.move_result(-1), None);
        assert_eq!(search.move_result(-1), Some(1));
        assert!(search.nearby_hit().is_none());
    }

    #[test]
    fn find_popup_pins_the_visible_filename_and_maps_clicks_to_hits() {
        use crate::find_files::{Hit, Row, Scope};

        let text = Text::raw("needle");
        let mut search = Search {
            query: "needle".into(),
            ..Search::default()
        };
        search.nearby.scope = Some(Scope {
            source: "current.txt".into(),
            project: None,
        });
        search.nearby.expanded = true;
        search.nearby.state = NearbyState::Ready(
            ["first.txt", "second.txt"]
                .into_iter()
                .flat_map(|name| {
                    std::iter::once(Row::File(name.into())).chain((1..=8).map(move |line| {
                        Row::Hit(Hit {
                            path: std::sync::Arc::new(name.into()),
                            line,
                            text: "needle".into(),
                            columns: 0..6,
                        })
                    }))
                })
                .collect(),
        );
        search.rebuild(&text);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 12)).unwrap();
        for (index, header, label) in [(7, 1, "first.txt"), (16, 10, "second.txt")] {
            search.select_result(index);
            terminal
                .draw(|frame| search.draw_popup(frame, frame.area(), &text, false, true))
                .unwrap();
            assert_eq!(search.popup.pinned_file, Some(header));
            assert_eq!(search.popup.offset, index - 2);
            let area = search.popup.area;
            assert_eq!(area.width, 31);
            let buffer = terminal.backend().buffer();
            let heading: String = (area.x + 1..area.right() - 1)
                .map(|column| buffer[(column, area.y + 1)].symbol())
                .collect();
            assert!(heading.starts_with(&format!(" {label} ─")));
            assert_eq!(buffer[(area.x + 1, area.bottom() - 2)].symbol(), "›");
            let click = |row| MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: area.x + 1,
                row,
                modifiers: KeyModifiers::NONE,
            };
            assert_eq!(search.popup.item_at(click(area.y + 1)), None);
            assert_eq!(search.popup.item_at(click(area.y + 2)), Some(index - 2));
            assert_eq!(search.popup.item_at(click(area.bottom() - 2)), Some(index));
        }
    }

    #[test]
    fn search_cursor_moves_on_unicode_character_boundaries() {
        let mut search = Search {
            input: "a界b".into(),
            cursor: 5,
            ..Default::default()
        };
        search.move_cursor(false);
        assert_eq!(search.cursor, 4);
        search.move_cursor(false);
        assert_eq!(search.cursor, 1);
        search.move_cursor(true);
        assert_eq!(search.cursor, 4);
    }

    #[test]
    fn zero_match_notice_waits_then_fades_for_one_second() {
        use std::time::Duration;
        let style = |ms| zero_match_notice_style(Duration::from_millis(ms), (20, 20, 20), false);
        assert_eq!(style(0), Style::default());
        assert_eq!(style(500), Style::default());
        assert_eq!(style(1000).fg, Some(Color::Rgb(120, 120, 120)));
        assert_eq!(style(1500).fg, Some(Color::Rgb(20, 20, 20)));
        assert!(
            !zero_match_notice_style(Duration::from_millis(999), (20, 20, 20), true)
                .add_modifier
                .contains(ratatui::style::Modifier::DIM)
        );
        assert!(
            zero_match_notice_style(Duration::from_millis(1000), (20, 20, 20), true)
                .add_modifier
                .contains(ratatui::style::Modifier::DIM)
        );
    }

    #[test]
    fn find_debounce_uses_the_current_query_length() {
        use std::time::{Duration, Instant};

        let text = Text::raw("ab abc 界界界界");
        let mut search = Search::default();
        let now = Instant::now();
        for (index, (input, delay)) in
            [("a", 2500), ("界界", 1000), ("abc", 250), ("界界界界", 100)]
                .into_iter()
                .enumerate()
        {
            search.input = input.into();
            let edit_at = now + Duration::from_millis(index as u64 * 10);
            search.input_changed(edit_at);
            assert_eq!(
                search.pending_until,
                Some(edit_at + Duration::from_millis(delay))
            );
            assert!(search.matches.is_empty());
        }
        assert_eq!(search.finish_pending(&text), Some(0));
        assert_eq!(search.matches.len(), 1);
        search.input.clear();
        search.input_changed(now);
        assert!(search.pending_until.is_none());
        assert!(search.matches.is_empty());
        assert!(search.prompt(" Find: ", 20).0.starts_with(" Find: "));
        search.input = "his".into();
        search.cursor = search.input.len();
        let (footer, cursor) = search.prompt(" Find: ", 20);
        assert_eq!(footer.chars().nth(cursor), Some(' '));
    }

    #[test]
    fn search_paste_inserts_unicode_at_the_cursor_and_updates_matches() {
        let mut search = Search {
            input: "first最後".into(),
            cursor: "first".len(),
            ..Default::default()
        };
        assert!(search.paste("東\r\n京\t駅\r\n"));
        assert_eq!(search.input, "first東 京 駅最後");
        assert_eq!(&search.input[search.cursor..], "最後");
        assert!(!search.paste("\r\n"));
        let text = Text::from(vec![
            Line::raw("unrelated"),
            Line::raw(search.input.clone()),
        ]);
        search.input_changed(std::time::Instant::now());
        assert_eq!(search.finish_pending(&text), Some(1));
    }

    #[test]
    fn image_document_decodes_and_renders_in_viewer() {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("sample/rust-logo-128x128.png");
        let document = crate::navigation::Document::load(path, Default::default()).unwrap();
        let Some(crate::image_view::ImageSource::Raster(image)) = document.image else {
            panic!("expected raster image");
        };
        assert_eq!((image.width(), image.height()), (128, 128));
        let picker = ratatui_image::picker::Picker::halfblocks();
        let mut protocol = picker.new_resize_protocol(image);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(30, 15)).unwrap();
        terminal
            .draw(|frame| {
                frame.render_stateful_widget(
                    ratatui_image::StatefulImage::default(),
                    frame.area(),
                    &mut protocol,
                );
            })
            .unwrap();
        assert!(terminal
            .backend()
            .buffer()
            .content
            .iter()
            .any(|cell| cell.symbol() != " "));
    }

    #[test]
    fn directory_links_open_as_nested_browsable_documents() {
        let dir = tempfile::tempdir().unwrap();
        let report = dir.path().join("report.md");
        let folder = dir.path().join("formal results");
        std::fs::create_dir(&folder).unwrap();
        std::fs::create_dir(folder.join("nested")).unwrap();
        std::fs::write(folder.join("a [report].md"), "# Report").unwrap();
        std::fs::write(&report, "[formal results](formal%20results/)").unwrap();
        let parent = crate::navigation::Document::load(report, Default::default()).unwrap();
        let target = available_links(&parent, Default::default()).pop().unwrap();
        let listing = crate::navigation::Document::load(
            parent.destination(&target).unwrap(),
            Default::default(),
        )
        .unwrap();
        let targets = available_links(&listing, Default::default());
        assert_eq!(targets.len(), 2);
        assert_eq!(
            listing.destination(&targets[0]).unwrap(),
            folder.join("nested")
        );
        assert_eq!(
            listing.destination(&targets[1]).unwrap(),
            folder.join("a [report].md")
        );
        let nested = crate::navigation::Document::load(
            listing.destination(&targets[0]).unwrap(),
            Default::default(),
        )
        .unwrap();
        assert!(nested.input.contains("Empty directory"));
        let child = crate::navigation::Document::load(
            listing.destination(&targets[1]).unwrap(),
            Default::default(),
        )
        .unwrap();
        assert!(child.source.contains("# Report"));
    }

    #[test]
    fn directory_selection_skips_duplicate_link_fragments_and_stays_in_bounds() {
        let link = |line, target: &str| pulldown_cmark_mdcat::ratatui::LinkRegion {
            line,
            start: 0,
            end: 4,
            target: target.to_owned(),
        };
        let links = vec![link(0, "a"), link(1, "a"), link(2, "b")];
        assert_eq!(
            directory_move_selection(&links, None, true).unwrap().target,
            "a"
        );
        assert_eq!(
            directory_move_selection(&links, Some("a"), true)
                .unwrap()
                .target,
            "b"
        );
        assert_eq!(
            directory_move_selection(&links, Some("b"), true)
                .unwrap()
                .target,
            "b"
        );
        assert_eq!(
            directory_move_selection(&links, Some("b"), false)
                .unwrap()
                .target,
            "a"
        );
        assert!(directory_move_selection(&[], None, true).is_none());
        let pages = vec![
            link(0, "a"),
            link(1, "a"),
            link(3, "b"),
            link(6, "c"),
            link(9, "d"),
        ];
        assert_eq!(
            directory_page_selection(&pages, Some("a"), true, 5)
                .unwrap()
                .target,
            "c"
        );
        assert_eq!(
            directory_page_selection(&pages, Some("c"), false, 5)
                .unwrap()
                .target,
            "a"
        );
        assert_eq!(
            directory_page_selection(&pages, Some("c"), true, 50)
                .unwrap()
                .target,
            "d"
        );
    }

    #[test]
    fn tensor_caption_and_coordinates_use_window_borders() {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(90, 6)).unwrap();
        terminal
            .draw(|frame| {
                frame.render_widget(
                    Paragraph::new("cells").block(document_block_with_position(
                        "blk.0.attn_q.weight · Q8_0 · 4096 × 2880",
                        "[1, 2]",
                        true,
                        true,
                    )),
                    ratatui::layout::Rect::new(0, 0, 90, 6),
                );
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let row = |y| (0..90).map(|x| buffer[(x, y)].symbol()).collect::<String>();
        assert!(row(0).contains("blk.0.attn_q.weight · Q8_0 · 4096 × 2880"));
        assert!(row(5).contains("[1, 2]"));
        assert!(!row(5).contains(" / "));
        assert!(!row(5).contains('='));
    }

    #[test]
    fn gguf_tensor_colors_are_consistent_and_distinct_by_layer() {
        let mut colors = std::collections::HashSet::new();
        for dark in [false, true] {
            colors.clear();
            for name in ["output.weight", "output_norm.weight", "token_embd.weight"] {
                assert!(colors.insert(gguf_tensor_color(name, dark).unwrap()));
            }
            for layer in 0..24 {
                let color = gguf_tensor_color(&format!("blk.{layer}.attn_q.weight"), dark).unwrap();
                assert!(colors.insert(color));
                assert_eq!(
                    Some(color),
                    gguf_tensor_color(&format!("blk.{layer}.ffn_norm.weight"), dark)
                );
            }
        }
    }

    #[test]
    fn tsv_viewer_renders_sortable_rows_and_preserves_source_access() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("audit.tsv");
        let source = "Crate\tVersion\nclap\t4.6.10\nanyhow\t1.0.105\n";
        std::fs::write(&path, source).unwrap();
        let options = mdcat::RenderOptions {
            tabs: Some(4),
            ..Default::default()
        };
        let mut document = crate::navigation::Document::load(path, options).unwrap();
        assert_eq!(document.input, source);
        let syntax = two_face::syntax::extra_newlines();
        let settings = Settings {
            terminal_capabilities: pulldown_cmark_mdcat::TerminalProgram::Ansi.capabilities(),
            terminal_size: Default::default(),
            syntax_set: &syntax,
            theme: Default::default(),
            syntax_theme: None,
        };
        let mut bounds = Vec::new();
        let mut rows = Vec::new();
        let mut sources = Vec::new();
        let sorts = std::collections::HashMap::from([(
            0,
            crate::table_chart::Sort {
                column: 0,
                descending: false,
            },
        )]);
        let (text, _) = render_document_with_selection_metadata(
            &document,
            &document.input,
            &settings,
            &pulldown_cmark_mdcat::resources::NoopResourceHandler,
            options,
            80,
            &mut bounds,
            &mut rows,
            &sorts,
            Some(&mut sources),
            None,
        )
        .unwrap();
        assert_eq!(rows.len(), 3);
        assert!(text.lines[rows[0].0].to_string().contains("Crate"));
        assert!(text.lines[rows[1].0].to_string().contains("anyhow"));
        assert!(text.lines[rows[2].0].to_string().contains("clap"));
        assert_eq!(
            crate::file_changes::project(&[1..2], sources),
            Vec::from([rows[2].0..rows[2].1 + 2]),
        );
        assert!(crate::table_chart::pinned_header(&text, &bounds, rows[2].0, 5).is_some());

        document.show_source(options);
        assert!(!document.is_tsv_table());
        assert_eq!(
            document.input,
            "Crate   Version\nclap    4.6.10\nanyhow  1.0.105\n"
        );
    }

    #[test]
    fn markdown_changes_map_to_prose_after_hidden_title_and_toc() {
        let dir = tempfile::tempdir().unwrap();
        let options = mdcat::RenderOptions {
            toc: true,
            ..Default::default()
        };
        let document = crate::navigation::Document::from_source(
            dir.path().join("notes.md"),
            "# notes.md\n\nA paragraph\ncontinued here.\n\n## Second\n\n- Item one\n- Item two\n"
                .into(),
            options,
        )
        .unwrap();
        let syntax = two_face::syntax::extra_newlines();
        let settings = Settings {
            terminal_capabilities: pulldown_cmark_mdcat::TerminalProgram::Ansi.capabilities(),
            terminal_size: Default::default(),
            syntax_set: &syntax,
            theme: Default::default(),
            syntax_theme: None,
        };
        let mut rows = Vec::new();
        let (text, _) = render_document_with_selection_metadata(
            &document,
            &document.input,
            &settings,
            &pulldown_cmark_mdcat::resources::NoopResourceHandler,
            options,
            80,
            &mut Vec::new(),
            &mut Vec::new(),
            &Default::default(),
            Some(&mut rows),
            None,
        )
        .unwrap();
        for (line, label) in [(3, "A paragraph"), (5, "Second"), (8, "Item two")] {
            let target = crate::file_changes::project(&[line..line + 1], rows.clone());
            assert_eq!(target.len(), 1);
            assert!(text.lines[target[0].start].to_string().contains(label));
        }
    }

    #[test]
    fn markdown_changes_cover_wrapped_prose_without_spilling_into_neighbors() {
        let dir = tempfile::tempdir().unwrap();
        let options = mdcat::RenderOptions::default();
        let document = crate::navigation::Document::from_source(
            dir.path().join("wrap.md"),
            concat!(
                "First paragraph with **bold words** and enough text to wrap across several screen rows.\n\n",
                "Next paragraph.\n\n",
                "- A long list item with words that wrap onto several rows.\n",
                "  - Nested item\n",
            ).into(),
            options,
        ).unwrap();
        let syntax = two_face::syntax::extra_newlines();
        for columns in [22, 120] {
            let settings = Settings {
                terminal_capabilities: pulldown_cmark_mdcat::TerminalProgram::Ansi.capabilities(),
                terminal_size: pulldown_cmark_mdcat::TerminalSize {
                    columns,
                    ..Default::default()
                },
                syntax_set: &syntax,
                theme: Default::default(),
                syntax_theme: None,
            };
            let mut rows = Vec::new();
            let (text, _) = render_document_with_selection_metadata(
                &document,
                &document.input,
                &settings,
                &pulldown_cmark_mdcat::resources::NoopResourceHandler,
                options,
                columns,
                &mut Vec::new(),
                &mut Vec::new(),
                &Default::default(),
                Some(&mut rows),
                None,
            )
            .unwrap();
            let find = |word: &str| {
                text.lines
                    .iter()
                    .position(|line| line.to_string().contains(word))
                    .unwrap()
            };
            for (source, first, last) in [(0, "First", "screen"), (4, "long", "several rows.")] {
                let expected = find(first)..find(last) + 1;
                assert_eq!(expected.len() > 1, columns == 22);
                assert_eq!(
                    crate::file_changes::project(&[source..source + 1], rows.clone()),
                    vec![expected]
                );
            }
        }
    }

    #[test]
    fn markdown_change_rows_follow_sorted_wrapped_tables_and_fenced_json() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("changes.md");
        let source = "---\ntitle: Report\n---\n\n| Key | Details |\n| --- | --- |\n| zebra | many words that need more than one line |\n| apple | unchanged |\n\n> ```json\n> {\n>   \"keep\": 1,\n>   \"changed\": 42\n> }\n> ```\n\n| Header only |\n| --- |\n";
        std::fs::write(&path, source).unwrap();
        let options = mdcat::RenderOptions {
            frontmatter: true,
            ..Default::default()
        };
        let document = crate::navigation::Document::load(path, options).unwrap();
        let syntax = two_face::syntax::extra_newlines();
        let settings = Settings {
            terminal_capabilities: pulldown_cmark_mdcat::TerminalProgram::Ansi.capabilities(),
            terminal_size: Default::default(),
            syntax_set: &syntax,
            theme: Default::default(),
            syntax_theme: None,
        };
        let sorts = std::collections::HashMap::from([(
            1,
            crate::table_chart::Sort {
                column: 0,
                descending: false,
            },
        )]);
        let mut table_rows = Vec::new();
        let mut sources = Vec::new();
        let (text, _) = render_document_with_selection_metadata(
            &document,
            &document.input,
            &settings,
            &pulldown_cmark_mdcat::resources::NoopResourceHandler,
            options,
            25,
            &mut Vec::new(),
            &mut table_rows,
            &sorts,
            Some(&mut sources),
            None,
        )
        .unwrap();
        let top = table_rows[2].0 - 1;
        let divider = table_rows[2].1 + 1;
        let bottom = table_rows[4].1 + 1;
        for row in [top, divider, table_rows[4].0 - 1, bottom] {
            let rule = text.lines[row].to_string();
            assert!(rule.contains('─') && rule.trim().chars().all(|c| c == '─'));
        }
        let project = |range| crate::file_changes::project(&[range], sources.clone());
        assert_eq!(project(4..8), vec![top..bottom + 1]);
        assert_eq!(project(4..5), vec![top..divider + 1]);
        assert_eq!(project(5..6), vec![divider..divider + 1]);
        assert_eq!(project(7..8), vec![table_rows[3].0..table_rows[4].0]);
        assert_eq!(project(6..7), vec![table_rows[4].0..bottom + 1]);
        let (first, last) = table_rows[5];
        assert_eq!(project(16..17), vec![first - 1..last + 3]);
        assert!(text.lines[last + 2].to_string().contains('─'));
        let ranges = crate::file_changes::project(&[6..7, 12..13], sources);
        assert_eq!(ranges.len(), 2);
        assert!(ranges[0].len() > 1);
        assert!(text.lines[ranges[0].start].to_string().contains("zebra"));
        assert!(text.lines[table_rows[3].0].to_string().contains("apple"));
        assert_eq!(ranges[1].len(), 1);
        assert!(text.lines[ranges[1].start]
            .to_string()
            .contains("\"changed\": 42"));
    }

    #[test]
    fn ttt_embedded_file_and_tensor_rows_have_separate_targets() {
        let doc = crate::navigation::Document::load(
            "tests/fixtures/m4-scalar.TTT".into(),
            Default::default(),
        ).unwrap();
        let syntax = two_face::syntax::extra_newlines();
        let settings = Settings {
            terminal_capabilities: pulldown_cmark_mdcat::TerminalProgram::Ansi.capabilities(),
            terminal_size: pulldown_cmark_mdcat::TerminalSize {
                columns: 80,
                ..Default::default()
            },
            syntax_set: &syntax,
            theme: Default::default(),
            syntax_theme: None,
        };
        let (text, links) = render_document_with_selection_metadata(
            &doc, &doc.input, &settings,
            &pulldown_cmark_mdcat::resources::NoopResourceHandler,
            Default::default(), 80, &mut Vec::new(), &mut Vec::new(),
            &std::collections::HashMap::new(), None, None,
        ).unwrap();
        for (name, target) in [
            ("config.json", "mdcat-embedded:0"),
            ("x|y[z]", "mdcat-tensor:0"),
        ] {
            let row = text.lines.iter().position(|line| line.to_string().contains(name)).unwrap();
            assert!(links.iter().any(|link| link.line == row && link.target == target && link.start == 0));
        }
    }

    #[test]
    fn gguf_inline_json_moves_table_rows_when_expanded() {
        let dir = tempfile::tempdir().unwrap();
        let source = "| Tensor | Shape |\n| --- | ---: |\n| [weights](mdcat-tensor:9) | 4 × 32 |\n\n## Metadata\n\n```json\n{\"name\": \"Example\", \"tokens\": [1, 2]}\n```\n";
        let mut document = crate::navigation::Document::from_source(
            dir.path().join("model.gguf"),
            source.into(),
            Default::default(),
        )
        .unwrap();
        let syntax = two_face::syntax::extra_newlines();
        let settings = Settings {
            terminal_capabilities: pulldown_cmark_mdcat::TerminalProgram::Ansi.capabilities(),
            terminal_size: pulldown_cmark_mdcat::TerminalSize {
                columns: 80,
                ..Default::default()
            },
            syntax_set: &syntax,
            theme: Default::default(),
            syntax_theme: None,
        };
        let mut heights = Vec::new();
        for expand in [false, true] {
            if expand {
                document.json.as_mut().unwrap().toggle(0);
            }
            let mut tables = Vec::new();
            let mut rows = Vec::new();
            let (text, links) = render_document_with_selection_metadata(
                &document,
                &document.input,
                &settings,
                &pulldown_cmark_mdcat::resources::NoopResourceHandler,
                Default::default(),
                80,
                &mut tables,
                &mut rows,
                &std::collections::HashMap::new(),
                None,
                None,
            )
            .unwrap();
            assert!(!text
                .lines
                .iter()
                .any(|line| line.to_string().contains("Version:")));
            let line = text
                .lines
                .iter()
                .position(|line| line.to_string().contains("weights"))
                .unwrap();
            assert!(tables.iter().any(|(row, _)| *row == line));
            assert!(rows
                .iter()
                .any(|(start, end)| *start <= line && line <= *end));
            for scroll in [0, line.saturating_sub(2)] {
                let hit = link_at(
                    &links,
                    ratatui::layout::Rect::new(0, 0, 84, 30),
                    scroll,
                    57,
                    (line - scroll + 1) as u16,
                )
                .unwrap();
                assert_eq!(hit.target, "mdcat-tensor:9");
            }
            heights.push(line);
        }
        assert!(heights[1] > heights[0]);
    }

    #[test]
    fn sorted_tables_keep_wrapped_rows_and_links_together() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.md");
        std::fs::write(&path, "| Name | Value |\n|---|---:|\n| [Long alpha name that must wrap](a.md) | 10 |\n| [Long beta name that must wrap](b.md) | -2 |\n").unwrap();
        let document = crate::navigation::Document::load(path, Default::default()).unwrap();
        let syntax = two_face::syntax::extra_newlines();
        let settings = Settings {
            terminal_capabilities: pulldown_cmark_mdcat::TerminalProgram::Ansi.capabilities(),
            terminal_size: pulldown_cmark_mdcat::TerminalSize {
                columns: 24,
                ..Default::default()
            },
            syntax_set: &syntax,
            theme: Default::default(),
            syntax_theme: None,
        };
        let mut sorts = std::collections::HashMap::new();
        sorts.insert(
            0,
            crate::table_chart::Sort {
                column: 1,
                descending: false,
            },
        );
        let mut table_bounds = Vec::new();
        let mut table_rows = Vec::new();
        let (text, links) = render_document_with_selection_metadata(
            &document,
            &document.input,
            &settings,
            &pulldown_cmark_mdcat::resources::NoopResourceHandler,
            Default::default(),
            24,
            &mut table_bounds,
            &mut table_rows,
            &sorts,
            None,
            None,
        )
        .unwrap();
        let beta = links
            .iter()
            .find(|link| link.target.ends_with("b.md"))
            .unwrap();
        let alpha = links
            .iter()
            .find(|link| link.target.ends_with("a.md"))
            .unwrap();
        assert!(beta.line < alpha.line);
        assert!(text.lines[beta.line].to_string().contains("beta"));
        assert!(text.lines[alpha.line].to_string().contains("alpha"));
        let &(first, last) = table_rows
            .iter()
            .find(|&&(first, last)| first <= beta.line && beta.line <= last)
            .unwrap();
        assert!(last > first, "row should wrap");
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 20)).unwrap();
        let x = (table_bounds
            .iter()
            .find(|(row, _)| *row == first)
            .unwrap()
            .1[0]
            .0
            + 2) as u16;
        terminal
            .draw(|frame| {
                crate::table_chart::highlight_hover(
                    frame,
                    ratatui::layout::Rect::new(0, 0, 40, 20),
                    0,
                    &table_bounds,
                    &table_rows,
                    (x, (last + 1) as u16),
                    false,
                    true,
                )
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        for row in first..=last {
            assert_eq!(
                buffer[(x, (row + 1) as u16)].bg,
                ratatui::style::Color::Rgb(54, 54, 54)
            );
        }
        assert_ne!(
            buffer[(x, (alpha.line + 1) as u16)].bg,
            ratatui::style::Color::Rgb(54, 54, 54)
        );
    }

    #[test]
    fn numeric_table_hover_draws_chart_from_rendered_markdown() {
        use ratatui::{backend::TestBackend, Terminal};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.md");
        std::fs::write(&path, "| Input | Delta | SD |\n|---|---:|---:|\n| Spiral 512k | −1.763 ms (−27.32%) | 0.351 ms |\n| Spiral 1m | −2.922 ms (−22.89%) | 0.712 ms |\n| Control | +0.013 ms (+6.21%) | 0.011 ms |\n").unwrap();
        let document = crate::navigation::Document::load(path, Default::default()).unwrap();
        let syntax = two_face::syntax::extra_newlines();
        let settings = Settings {
            terminal_capabilities: pulldown_cmark_mdcat::TerminalProgram::Ansi.capabilities(),
            terminal_size: pulldown_cmark_mdcat::TerminalSize {
                columns: 100,
                ..Default::default()
            },
            syntax_set: &syntax,
            theme: Default::default(),
            syntax_theme: None,
        };
        let mut bounds = Vec::new();
        let (text, _) = render_document_with_selection_metadata(
            &document,
            &document.input,
            &settings,
            &pulldown_cmark_mdcat::resources::NoopResourceHandler,
            Default::default(),
            100,
            &mut bounds,
            &mut Vec::new(),
            &std::collections::HashMap::new(),
            None,
            None,
        )
        .unwrap();
        let (row, ranges) = &bounds[1];
        let mut terminal = Terminal::new(TestBackend::new(120, 20)).unwrap();
        terminal
            .draw(|frame| {
                crate::table_chart::draw(
                    frame,
                    ratatui::layout::Rect::new(0, 0, 120, 20),
                    0,
                    &text,
                    &bounds,
                    &Vec::new(),
                    ((ranges[1].0 + 2) as u16, (*row + 1) as u16),
                    false,
                )
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let rendered: String = (0..20)
            .flat_map(|y| (0..120).map(move |x| buffer[(x, y)].symbol()))
            .collect();
        assert!(rendered.contains("Spiral 512k"), "{rendered}");
        assert!(rendered.contains("−1.763"), "{rendered}");
        assert!(rendered.contains("+0.013"), "{rendered}");
        assert!(rendered.contains('█'), "{rendered}");
    }

    #[test]
    fn tables_use_window_width_while_text_keeps_its_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.md");
        std::fs::write(dir.path().join("target.md"), "target").unwrap();
        std::fs::write(&path, "A paragraph with many short words that should wrap at the configured text width.\n\n| Description | Destination |\n|---|---|\n| A long description that uses extra horizontal space for a table | [target](target.md) |\n\n## Later\n").unwrap();
        let document = crate::navigation::Document::load(path, Default::default()).unwrap();
        let syntax = two_face::syntax::extra_newlines();
        let settings = Settings {
            terminal_capabilities: pulldown_cmark_mdcat::TerminalProgram::Ansi.capabilities(),
            terminal_size: pulldown_cmark_mdcat::TerminalSize {
                columns: 40,
                ..Default::default()
            },
            syntax_set: &syntax,
            theme: Default::default(),
            syntax_theme: None,
        };
        let resources = pulldown_cmark_mdcat::resources::NoopResourceHandler;
        let (wide, links) = render_document_with_table_width(
            &document,
            &document.input,
            &settings,
            &resources,
            Default::default(),
            100,
        )
        .unwrap();
        let (narrow, _) = render_document_with_table_width(
            &document,
            &document.input,
            &settings,
            &resources,
            Default::default(),
            40,
        )
        .unwrap();
        assert!(wide.lines.iter().any(|line| line.width() > 40));
        assert!(narrow.lines.iter().all(|line| line.width() <= 40));
        assert!(wide
            .lines
            .iter()
            .filter(|line| line.to_string().contains("paragraph"))
            .all(|line| line.width() <= 40));
        assert!(links
            .iter()
            .any(|link| link.target.ends_with("target.md") && link.start > 40));
        let heading = anchor_line_with_table_width(
            &document,
            "later",
            &settings,
            &resources,
            Default::default(),
            100,
        )
        .unwrap()
        .unwrap();
        assert!(wide.lines[heading].to_string().contains("Later"));
    }

    #[test]
    fn table_click_destinations_match_all_nineteen_picker_entries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("README.md");
        let mut source =
            "| Dispatch | Baseline | Candidate | Diffs |\n|---|---|---|---|\n".to_owned();
        for dispatch in ["adaptive-qef", "sparse-bricks", "spiral-524288"] {
            source.push_str(&format!("| {dispatch} | [emitted]({dispatch}/baseline/emitted.glsl), [optimized]({dispatch}/baseline/optimized.glsl) | [emitted]({dispatch}/candidate/emitted.glsl), [optimized]({dispatch}/candidate/optimized.glsl) | [emitted]({dispatch}/emitted.diff), [optimized]({dispatch}/optimized.diff) |\n"));
        }
        source.push_str("\n[receipt.json](receipt.json)\n");
        std::fs::write(&path, source).unwrap();
        let document = crate::navigation::Document::load(path, Default::default()).unwrap();
        let syntax = two_face::syntax::extra_newlines();
        let settings = Settings {
            terminal_capabilities: pulldown_cmark_mdcat::TerminalProgram::Ansi.capabilities(),
            terminal_size: pulldown_cmark_mdcat::TerminalSize {
                columns: 148,
                ..Default::default()
            },
            syntax_set: &syntax,
            theme: Default::default(),
            syntax_theme: None,
        };
        let (_, links) = render_document(
            &document,
            &document.input,
            &settings,
            &pulldown_cmark_mdcat::resources::NoopResourceHandler,
            Default::default(),
        )
        .unwrap();
        assert_eq!(links.len(), 19);
        let clicked = links
            .iter()
            .map(|link| document.destination(&link.target).unwrap())
            .collect::<Vec<_>>();
        let picked = available_links(&document, Default::default())
            .iter()
            .map(|target| document.destination(target).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(clicked, picked);
    }

    #[test]
    fn embedded_json_loads_in_logs_and_keeps_context_and_hidden_links() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("example.py"), "print(42)\n").unwrap();
        for extension in ["txt", "log"] {
            let path = dir.path().join(format!("output.{extension}"));
            std::fs::write(
                &path,
                "see example.py\nstdout:\n{\"items\":[{\"nested\":{\"file\":\"example.py\"}}]}\nfinished\n",
            )
            .unwrap();
            let mut document = crate::navigation::Document::load(path, Default::default()).unwrap();
            document.json.as_mut().unwrap().fold_all(true);
            assert_eq!(available_file_links(&document, Default::default()).len(), 1);
            let syntax = two_face::syntax::extra_newlines();
            let settings = Settings {
                terminal_capabilities: pulldown_cmark_mdcat::TerminalProgram::Ansi.capabilities(),
                terminal_size: Default::default(),
                syntax_set: &syntax,
                theme: Default::default(),
                syntax_theme: None,
            };
            let (text, links) = render_document(
                &document,
                &document.input,
                &settings,
                &pulldown_cmark_mdcat::resources::NoopResourceHandler,
                Default::default(),
            )
            .unwrap();
            assert_eq!(links.len(), 1); // The surrounding text still links to the source.
            assert_eq!(text.lines.first().unwrap().to_string(), "see example.py");
            assert_eq!(text.lines.last().unwrap().to_string(), "finished");
            assert!(text.to_string().contains("\"items\": [1]"));
            document.show_source(Default::default());
            assert!(document.json.is_none());
            assert!(document.input.contains("{\"items\":["));
        }
    }

    #[test]
    fn structured_json_keeps_links_in_folded_sections_and_line_links_use_source() {
        let dir = tempfile::tempdir().unwrap();
        let code = dir.path().join("example.py");
        std::fs::write(&code, "print(42)\n").unwrap();
        let path = dir.path().join("data.json");
        let source = "{\n  \"nested\": {\n    \"file\": \"example.py\"\n  }\n}\n";
        std::fs::write(&path, source).unwrap();
        let mut document = crate::navigation::Document::load(path, Default::default()).unwrap();
        let syntax = two_face::syntax::extra_newlines();
        let settings = Settings {
            terminal_capabilities: pulldown_cmark_mdcat::TerminalProgram::Ansi.capabilities(),
            terminal_size: Default::default(),
            syntax_set: &syntax,
            theme: Default::default(),
            syntax_theme: None,
        };
        let resources = pulldown_cmark_mdcat::resources::NoopResourceHandler;
        let (_, links) = render_document(
            &document,
            &document.input,
            &settings,
            &resources,
            Default::default(),
        )
        .unwrap();
        assert_eq!(links.len(), 1);
        document.json.as_mut().unwrap().fold_all(true);
        let (_, links) = render_document(
            &document,
            &document.input,
            &settings,
            &resources,
            Default::default(),
        )
        .unwrap();
        // The folded object previews its first string, making this link visible.
        assert_eq!(links.len(), 1);
        assert_eq!(available_links(&document, Default::default()).len(), 1);
        // String extraction also works when the entire JSON document is one token.
        let minified = r#"{"nested":{"file":"example.py"}}"#;
        let view = crate::json_view::JsonView::parse(minified).unwrap();
        assert!(view.strings(minified).contains(&"example.py".to_owned()));
        document.show_source(Default::default());
        assert!(document.json.is_none());
        let row = anchor_line(&document, "L3", &settings, &resources, Default::default())
            .unwrap()
            .unwrap();
        let (text, _) = render_document(
            &document,
            &document.input,
            &settings,
            &resources,
            Default::default(),
        )
        .unwrap();
        let content = text.lines[row]
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>();
        assert!(content.contains("\"file\": \"example.py\""));
    }

    #[test]
    fn grouped_picker_skips_headers_and_keeps_mouse_and_keyboard_targets_correct() {
        use ratatui::{backend::TestBackend, layout::Rect, style::Modifier, Terminal};
        let dir = tempfile::tempdir().unwrap();
        let report = dir.path().join("report.md");
        std::fs::write(&report, "report").unwrap();
        let document = crate::navigation::Document::load(report, Default::default()).unwrap();
        let targets = [
            "group/one.glsl:172",
            "other.txt",
            "group/two.glsl",
            "group/three.glsl",
        ]
        .iter()
        .map(|path| {
            document
                .line_link(path)
                .unwrap_or_else(|| document.environment.base_url.join(path).unwrap())
                .to_string()
        })
        .collect::<Vec<_>>();
        let mut picker = LinkPicker::new(targets.clone(), &document, None);
        assert_eq!(picker.rows[0].label, "./group/");
        assert!(picker.rows[0].target.is_none());
        assert_eq!(picker.selected_target(), Some(targets[0].clone()));
        picker.move_by(1);
        assert_eq!(picker.selected_target(), Some(targets[2].clone()));
        picker.move_by(-1);
        assert_eq!(picker.selected_target(), Some(targets[0].clone()));
        picker.select_edge(true);
        assert_eq!(picker.selected_target(), Some(targets[1].clone()));
        picker.select_edge(false);
        let mut terminal = Terminal::new(TestBackend::new(80, 18)).unwrap();
        terminal
            .draw(|frame| picker.draw(frame, Rect::new(0, 0, 80, 18), true, (28, 28, 28)))
            .unwrap();
        assert!(picker
            .item_at(picker.area.x + 3, picker.area.y + 1)
            .is_none());
        let row = picker
            .item_at(picker.area.x + 3, picker.area.y + 3)
            .unwrap();
        picker.state.select(Some(row));
        assert_eq!(picker.selected_target(), Some(targets[2].clone()));
        assert!(
            terminal.backend().buffer()[(picker.area.x + 3, picker.area.y + 1)]
                .modifier
                .contains(Modifier::BOLD)
        );
    }

    #[test]
    fn source_line_links_jump_to_the_exact_rendered_source_row() {
        let dir = tempfile::tempdir().unwrap();
        let report = dir.path().join("report.md");
        std::fs::write(&report, "`emitted.glsl:172` [Jump](emitted.glsl:172)\n").unwrap();
        let path = dir.path().join("emitted.glsl");
        let source = (1..=200)
            .map(|line| format!("// SOURCE_{line}\n"))
            .collect::<String>();
        std::fs::write(&path, source).unwrap();
        let syntax = two_face::syntax::extra_newlines();
        let settings = Settings {
            terminal_capabilities: pulldown_cmark_mdcat::TerminalProgram::Ansi.capabilities(),
            terminal_size: Default::default(),
            syntax_set: &syntax,
            theme: Default::default(),
            syntax_theme: None,
        };
        let resources = pulldown_cmark_mdcat::resources::NoopResourceHandler;
        let document = crate::navigation::Document::load(report, Default::default()).unwrap();
        let (_, links) = render_document(
            &document,
            &document.input,
            &settings,
            &resources,
            Default::default(),
        )
        .unwrap();
        assert_eq!(links.len(), 2);
        assert!(links
            .iter()
            .all(|link| link.target.ends_with("emitted.glsl#L172")));
        let targets = available_links(&document, Default::default());
        assert_eq!(targets.len(), 1);
        assert!(targets[0].ends_with("emitted.glsl#L172"));
        let code = crate::navigation::Document::load(path, Default::default()).unwrap();
        let (text, _) = render_document(
            &code,
            &code.input,
            &settings,
            &resources,
            Default::default(),
        )
        .unwrap();
        for requested in [1, 172, 200, 999] {
            let row = anchor_line(
                &code,
                &format!("L{requested}"),
                &settings,
                &resources,
                Default::default(),
            )
            .unwrap()
            .unwrap();
            let content = text.lines[row]
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>();
            assert_eq!(content.trim(), format!("// SOURCE_{}", requested.min(200)));
            let target = crate::code_hover::target_at(
                &code.path,
                code.input.clone().into(),
                1,
                row - (requested.min(200) - 1),
                &text,
                (row, ratatui::layout::Rect::new(0, 0, 80, 12)),
                (6, 1),
            );
            assert!(target.is_some());
            assert_eq!(target.unwrap().line, requested.min(200) - 1);
        }
    }

    #[test]
    fn source_view_keeps_only_the_files_own_leading_blank_lines() {
        let dir = tempfile::tempdir().unwrap();
        let syntax = two_face::syntax::extra_newlines();
        let settings = Settings {
            terminal_capabilities: pulldown_cmark_mdcat::TerminalProgram::Ansi.capabilities(),
            terminal_size: Default::default(),
            syntax_set: &syntax,
            theme: Default::default(),
            syntax_theme: None,
        };
        let options = mdcat::RenderOptions::default();
        let resources = pulldown_cmark_mdcat::resources::NoopResourceHandler;
        for extension in ["toml", "txt", "md"] {
            let path = dir.path().join(format!("test.{extension}"));
            for prefix in ["", "\n", "\n\n"] {
                std::fs::write(&path, format!("{prefix}[package]\nname = \"test\"\n")).unwrap();
                let mut document =
                    crate::navigation::Document::load(path.clone(), options).unwrap();
                document.show_source(options);
                let (text, _) =
                    render_document(&document, &document.input, &settings, &resources, options)
                        .unwrap();
                let start = prefix.len();
                assert!(text.lines[..start].iter().all(|line| line.width() == 0));
                assert_eq!(text.lines[start].to_string(), "[package]");
            }
        }
    }

    #[test]
    fn markdown_line_links_preserve_frontmatter_and_show_literal_source() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.md");
        let source = "---\nkey: value\n---\n# Heading\n";
        std::fs::write(&path, source).unwrap();
        let mut document = crate::navigation::Document::load(path, Default::default()).unwrap();
        document.show_source(Default::default());
        assert_eq!(document.input, source);
        assert_eq!(document.language.as_deref(), Some("md"));
    }

    #[test]
    fn shader_files_are_discovered_and_render_with_syntax_colors() {
        let dir = tempfile::tempdir().unwrap();
        let report = dir.path().join("report.md");
        std::fs::write(&report, "`shader.glsl` `shader.metal`").unwrap();
        let syntax = two_face::syntax::extra_newlines();
        let themes = two_face::theme::extra();
        let settings = Settings {
            terminal_capabilities: pulldown_cmark_mdcat::TerminalProgram::Ansi.capabilities(),
            terminal_size: Default::default(),
            syntax_set: &syntax,
            theme: Default::default(),
            syntax_theme: Some(
                themes
                    .get(two_face::theme::EmbeddedThemeName::Dracula)
                    .clone(),
            ),
        };
        for (extension, source) in [
            ("glsl", "#version 450\nvoid main() { vec4 value = vec4(1.0); }\n"),
            ("metal", "#include <metal_stdlib>\nusing namespace metal;\nkernel void compute(device float *out [[buffer(0)]]) { out[0] = 1.0; }\n"),
        ] {
            let path = dir.path().join(format!("shader.{extension}"));
            std::fs::write(&path, source).unwrap();
            let document = crate::navigation::Document::load(path, Default::default()).unwrap();
            assert!(syntax.find_syntax_by_token(document.language.as_deref().unwrap()).is_some(), "{extension}");
            let (text, _) = render_document(&document, &document.input, &settings, &pulldown_cmark_mdcat::resources::NoopResourceHandler, Default::default()).unwrap();
            let colors = text.lines.iter().flat_map(|line| &line.spans).filter_map(|span| span.style.fg).collect::<std::collections::HashSet<_>>();
            assert!(colors.len() > 1, "{extension}");
        }
        let document = crate::navigation::Document::load(report, Default::default()).unwrap();
        assert_eq!(available_links(&document, Default::default()).len(), 2);
    }

    #[test]
    fn command_paths_in_fenced_inline_and_plain_text_are_clickable_and_listed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        std::fs::create_dir_all(dir.path().join("scratch/ada")).unwrap();
        std::fs::write(dir.path().join("scratch/ada/measure.py"), "print(42)").unwrap();
        let path = dir.path().join("report.md");
        std::fs::write(&path, "```sh\npython3 -B scratch/ada/measure.py\n```\n\n`python3 -B scratch/ada/measure.py`\n\npython3 -B scratch/ada/measure.py\n").unwrap();
        let document = crate::navigation::Document::load(path, Default::default()).unwrap();
        let syntax = two_face::syntax::extra_newlines();
        let settings = Settings {
            terminal_capabilities: pulldown_cmark_mdcat::TerminalProgram::Ansi.capabilities(),
            terminal_size: Default::default(),
            syntax_set: &syntax,
            theme: Default::default(),
            syntax_theme: None,
        };
        let (text, links) = render_document(
            &document,
            &document.input,
            &settings,
            &pulldown_cmark_mdcat::resources::NoopResourceHandler,
            Default::default(),
        )
        .unwrap();
        assert_eq!(links.len(), 3);
        for link in &links {
            let line = text.lines[link.line]
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>();
            assert_eq!(&line[link.start..link.end], "scratch/ada/measure.py");
        }
        let targets = available_links(&document, Default::default());
        assert_eq!(targets.len(), 1);
        assert!(targets[0].ends_with("/scratch/ada/measure.py"));
    }

    #[test]
    fn gruvbox_browse_distinguishes_inline_code_from_linked_code() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.md");
        std::fs::write(dir.path().join("file.py"), "print(42)\n").unwrap();
        std::fs::write(&path, "`plain_code` [`linked_code`](file.py) `file.py`\n\n| Code | Link |\n| --- | --- |\n| `table_code` | [`table_link`](file.py) |\n").unwrap();
        let document = crate::navigation::Document::load(path, Default::default()).unwrap();
        let syntax = two_face::syntax::extra_newlines();
        let settings = Settings {
            terminal_capabilities: pulldown_cmark_mdcat::TerminalProgram::Ansi.capabilities(),
            terminal_size: Default::default(),
            syntax_set: &syntax,
            theme: pulldown_cmark_mdcat::Theme::gruvbox_browse(),
            syntax_theme: None,
        };
        let (text, _) = render_document(
            &document,
            &document.input,
            &settings,
            &pulldown_cmark_mdcat::resources::NoopResourceHandler,
            Default::default(),
        )
        .unwrap();
        for (label, expected) in [
            ("plain_code", Color::Rgb(250, 189, 47)),
            ("table_code", Color::Rgb(250, 189, 47)),
            ("linked_code", Color::Rgb(145, 172, 238)),
            ("table_link", Color::Rgb(145, 172, 238)),
            ("file.py", Color::Rgb(145, 172, 238)),
        ] {
            let span = text
                .lines
                .iter()
                .flat_map(|line| &line.spans)
                .find(|span| span.content.contains(label))
                .unwrap();
            assert_eq!(span.style.fg, Some(expected), "{label}");
        }
    }

    #[test]
    fn blame_view_preserves_original_document_and_opens_commits_from_metadata() {
        let (dir, id) = crate::git_links::tests::repository();
        let path = dir.path().join("example.txt");
        std::fs::write(&path, "after\nnew working line\n").unwrap();
        let document = crate::navigation::Document::load(path, Default::default()).unwrap();
        let blame = document.open_blame().unwrap();
        assert!(document.blame.is_none());
        assert!(blame.blame.is_some());
        assert_eq!(blame.path, document.path);
        assert_eq!(blame.source, document.source);
        assert_eq!(blame.title.as_deref(), Some("Blame: example.txt"));
        assert_eq!(
            git_shortcuts(&blame),
            Some("Ctrl+B: back · Ctrl+H: history")
        );
        let history = document.open_history().unwrap();
        assert_eq!(
            git_shortcuts(&history),
            Some("Ctrl+H: back · Ctrl+B: blame")
        );
        assert!(git_shortcuts(&history.open_history_diff().unwrap()).is_none());
        assert!(!blame.can_format());
        let syntax = two_face::syntax::extra_newlines();
        let settings = Settings {
            terminal_capabilities: pulldown_cmark_mdcat::TerminalProgram::Ansi.capabilities(),
            terminal_size: Default::default(),
            syntax_set: &syntax,
            theme: Default::default(),
            syntax_theme: None,
        };
        let resources = pulldown_cmark_mdcat::resources::NoopResourceHandler;
        let (text, links) = render_document_with_table_width(
            &blame,
            &blame.input,
            &settings,
            &resources,
            Default::default(),
            100,
        )
        .unwrap();
        assert_eq!(text.lines.len(), 2);
        assert!(text.lines[0].to_string().ends_with("1 │ after"));
        assert!(text.lines[1].to_string().contains("Working tree"));
        let target = format!("mdcat-commit:{id}");
        let link = links.iter().find(|link| link.target == target).unwrap();
        assert_eq!(link.line, 0);
        assert_eq!(link.start, 0);
        assert_eq!(link.end, 8);
        assert_eq!(
            available_links(&blame, Default::default()),
            vec![target.clone()]
        );
        let commit = blame.open_commit(&target).unwrap();
        assert!(commit.diff.is_some());
        assert!(commit.blame.is_none());
        assert_eq!(
            anchor_line_with_table_width(
                &blame,
                "L2",
                &settings,
                &resources,
                Default::default(),
                100
            )
            .unwrap(),
            Some(1)
        );
        assert!(
            crate::navigation::Document::load(dir.path().to_owned(), Default::default())
                .unwrap()
                .open_blame()
                .is_err()
        );
    }

    #[test]
    fn before_after_table_diff_is_rendered_and_in_link_picker() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("before.txt"), "old\n").unwrap();
        std::fs::write(dir.path().join("after.txt"), "new\n").unwrap();
        let path = dir.path().join("report.md");
        std::fs::write(&path, "| Stage | Before | After |\n|---|---|---|\n| example | [before](before.txt) | [after](after.txt) |\n").unwrap();
        let document = crate::navigation::Document::load(path, Default::default()).unwrap();
        let syntax = two_face::syntax::extra_newlines();
        let settings = Settings {
            terminal_capabilities: pulldown_cmark_mdcat::TerminalProgram::Ansi.capabilities(),
            terminal_size: Default::default(),
            syntax_set: &syntax,
            theme: pulldown_cmark_mdcat::Theme::gruvbox_browse(),
            syntax_theme: None,
        };
        let (text, links) = render_document(
            &document,
            &document.input,
            &settings,
            &pulldown_cmark_mdcat::resources::NoopResourceHandler,
            Default::default(),
        )
        .unwrap();
        assert!(text
            .lines
            .iter()
            .any(|line| line.to_string().contains("(diff)")));
        let target = links
            .iter()
            .find(|link| crate::table_diff::paths(&link.target).is_some())
            .unwrap();
        assert!(available_links(&document, Default::default()).contains(&target.target));
        assert!(document
            .link_label(&target.target)
            .unwrap()
            .starts_with("Diff:"));
        assert!(document
            .open_file_diff(&target.target)
            .unwrap()
            .source
            .contains("+new"));
    }

    #[test]
    fn commit_links_render_in_markdown_and_open_as_nested_highlighted_diffs() {
        let (dir, id) = crate::git_links::tests::repository();
        let path = dir.path().join("report.md");
        std::fs::write(
            &path,
            format!(
                "Commit `{}`\n\nPlain {id}\n\n```text\n{id}\n```\n",
                &id[..7]
            ),
        )
        .unwrap();
        let document = crate::navigation::Document::load(path, Default::default()).unwrap();
        let syntax = two_face::syntax::extra_newlines();
        let settings = Settings {
            terminal_capabilities: pulldown_cmark_mdcat::TerminalProgram::Ansi.capabilities(),
            terminal_size: Default::default(),
            syntax_set: &syntax,
            theme: pulldown_cmark_mdcat::Theme::gruvbox_browse(),
            syntax_theme: None,
        };
        let resources = pulldown_cmark_mdcat::resources::NoopResourceHandler;
        let (_, links) = render_document(
            &document,
            &document.input,
            &settings,
            &resources,
            Default::default(),
        )
        .unwrap();
        assert_eq!(links.len(), 3);
        assert!(links
            .iter()
            .all(|link| crate::git_links::commit_id(&link.target) == Some(id.as_str())));
        let targets = available_links(&document, Default::default());
        assert_eq!(targets.len(), 1);
        assert!(document.can_open(&targets[0]));
        assert!(same_local_link(&document, &links[0].target, &targets[0]));
        let mut picker = LinkPicker::new(targets.clone(), &document, None);
        assert!(picker.document_line(&links, &document, 0).is_some());
        let mut commit = document.open_commit(&targets[0]).unwrap();
        commit.diff.as_mut().unwrap().fold_all(false);
        assert_eq!(commit.language.as_deref(), Some("diff"));
        assert_eq!(
            commit.path.file_name().unwrap().to_string_lossy(),
            format!("commit {}", &id[..12])
        );
        assert!(commit
            .title
            .as_deref()
            .unwrap()
            .starts_with(&format!("commit {} by Viewer Test - ", &id[..12])));
        assert!(!commit.title.as_deref().unwrap().contains("@"));
        assert_eq!(commit.commits.root.as_deref(), Some(dir.path()));
        assert!(commit.source.contains("Change example"));
        let (text, _) = render_document(
            &commit,
            &commit.input,
            &settings,
            &resources,
            Default::default(),
        )
        .unwrap();
        assert_eq!(text.lines.first().unwrap().width(), 0);
        assert!(!text.lines.iter().any(|line| {
            let text = line.to_string();
            text.contains(&format!("commit {id}"))
                || text.starts_with("Author:")
                || text.starts_with("Date:")
        }));
        let colors = text
            .lines
            .iter()
            .flat_map(|line| &line.spans)
            .filter_map(|span| span.style.fg)
            .collect::<std::collections::HashSet<_>>();
        assert!(colors.len() > 1);
    }

    #[test]
    fn same_document_links_stay_local_and_hover_paths_are_relative_to_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.md");
        std::fs::write(&path, "# Review\n").unwrap();
        let document = crate::navigation::Document::load(path, Default::default()).unwrap();
        for target in ["#review", "report.md#review", "./report.md#review"] {
            assert!(is_current_document_link(&document, target));
        }
        assert!(!is_current_document_link(&document, "other.md#review"));
        assert!(!is_current_document_link(
            &document,
            "https://example.com/report.md#review"
        ));
        assert_eq!(
            hover_path(&document, "report.md#review", dir.path()).unwrap(),
            " ./report.md#review "
        );
        assert_eq!(
            hover_path(&document, "report.md#L12", &dir.path().join("nested")).unwrap(),
            " ../report.md:12 "
        );
    }

    #[test]
    fn section_path_labels_hide_fragments_without_changing_destinations() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.md");
        std::fs::write(
            dir.path().join("plan.md"),
            "# Review\n\nTarget paragraph.\n",
        )
        .unwrap();
        std::fs::write(&path, "[plan.md#review](plan.md#review)\n\n`plan.md#review`\n\n[Read the review](plan.md#review)\n").unwrap();
        let document = crate::navigation::Document::load(path, Default::default()).unwrap();
        let syntax = two_face::syntax::extra_newlines();
        let settings = Settings {
            terminal_capabilities: pulldown_cmark_mdcat::TerminalProgram::Ansi.capabilities(),
            terminal_size: Default::default(),
            syntax_set: &syntax,
            theme: Default::default(),
            syntax_theme: None,
        };
        let resources = pulldown_cmark_mdcat::resources::NoopResourceHandler;
        let (text, links) = render_document(
            &document,
            &document.input,
            &settings,
            &resources,
            Default::default(),
        )
        .unwrap();
        let content = text
            .lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!content.contains("#review"));
        assert!(content.contains("plan.md"));
        assert!(content.contains("Read the review"));
        assert_eq!(links.len(), 3);
        assert!(links
            .iter()
            .all(|link| link.target.ends_with("plan.md#review")));
        let targets = available_links(&document, Default::default());
        assert_eq!(targets.len(), 1);
        assert_eq!(document.link_label(&targets[0]).unwrap(), "./plan.md");
        let linked = crate::navigation::Document::load(
            document.destination(&targets[0]).unwrap(),
            Default::default(),
        )
        .unwrap();
        assert!(
            anchor_line(&linked, "review", &settings, &resources, Default::default())
                .unwrap()
                .is_some()
        );
        assert_eq!(section_path_label("plan.md#L12", &document), None);
    }

    #[test]
    fn web_picker_filters_by_text_and_excludes_local_actions() {
        let dir = tempfile::tempdir().unwrap();
        let mut document = crate::navigation::Document::from_source(
            dir.path().join("page.md"),
            "[Age](item?id=7) [Comments](item?id=7) [More](?p=2) [Local](file:///tmp/x)".into(),
            Default::default(),
        )
        .unwrap();
        document.environment.base_url = url::Url::parse("https://example.org/news").unwrap();
        let targets = available_links(&document, Default::default());
        assert_eq!(
            targets,
            [
                "https://example.org/item?id=7",
                "https://example.org/news?p=2"
            ]
        );
        assert!(is_current_document_link(
            &document,
            "https://example.org/news#heading"
        ));
        assert!(!is_current_document_link(&document, &targets[1]));
        assert!(!document.can_open("mdcat-history:"));
        assert!(document.destination("file:///tmp/x").is_err());
        let mut picker = LinkPicker::new(targets, &document, None);
        for ch in "comments".chars() {
            picker.edit_filter(Some(ch));
        }
        assert_eq!(
            picker.selected_target().as_deref(),
            Some("https://example.org/item?id=7")
        );
    }

    #[test]
    fn picker_includes_table_links_and_deduplicates_repeated_destinations() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.md");
        std::fs::write(
            &path,
            "[First](code.cpp)\n\n| File |\n| --- |\n| [Header](code.h) |\n| [Again](code.cpp) |\n",
        )
        .unwrap();
        let document = crate::navigation::Document::load(path, Default::default()).unwrap();
        let targets = available_links(&document, Default::default());
        assert_eq!(targets.len(), 2);
        assert!(targets[0].ends_with("code.cpp"));
        assert!(targets[1].ends_with("code.h"));
    }

    #[test]
    fn progressive_source_matches_full_render_across_multiline_comments_and_links() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("tail.h"), "").unwrap();
        let options = mdcat::RenderOptions::default();
        let resources = pulldown_cmark_mdcat::resources::NoopResourceHandler;
        let theme = two_face::theme::extra()
            .get(two_face::theme::EmbeddedThemeName::GruvboxDark)
            .clone();
        for (ending, syntax_theme) in [("", None), ("\r\n", Some(theme))] {
            let input = "\n".repeat(254)
                + "int value = 2;\r\n/* comment\r\n"
                + &"return 12;\r\n".repeat(256)
                + "Ω needle */\r\n#include \"tail.h\""
                + ending;
            // Metal uses the C++ syntax without automatically running clang-format.
            let document = crate::navigation::Document::from_source(
                dir.path().join("source.metal"),
                input,
                options,
            )
            .unwrap();
            let settings = Settings {
                terminal_capabilities: pulldown_cmark_mdcat::TerminalProgram::Ansi.capabilities(),
                terminal_size: Default::default(),
                syntax_set: pulldown_cmark_mdcat::ratatui::default_syntax_set(),
                theme: Default::default(),
                syntax_theme,
            };
            let mut job = crate::source_highlight::Highlights::new(false);
            let (mut text, links) = render_document_with_selection_metadata(
                &document,
                &document.input,
                &settings,
                &resources,
                options,
                80,
                &mut Vec::new(),
                &mut Vec::new(),
                &std::collections::HashMap::new(),
                None,
                Some((&mut job, None)),
            )
            .unwrap();
            assert!(job.pending());
            assert_eq!(text.lines[256], Line::raw("return 12;"));
            assert_eq!(links.len(), 1);
            assert_eq!(links[0].line, 513);
            let mut search = Search {
                query: "needle".into(),
                ..Default::default()
            };
            search.rebuild(&text);
            assert_eq!(search.matches, [(512, 2, 8)]);

            let (expected, _) =
                render_document(&document, &document.input, &settings, &resources, options)
                    .unwrap();
            assert_eq!(text.lines.len(), expected.lines.len());
            assert_eq!(text.lines[..256], expected.lines[..256]);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while job.pending() {
                job.update(&mut text).unwrap();
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            for (row, (actual, expected)) in text.lines.iter().zip(&expected.lines).enumerate() {
                assert_eq!(actual, expected, "source row {row}");
            }
            search.rebuild(&text);
            assert_eq!(search.matches, [(512, 2, 8)]);
        }
    }

    #[test]
    fn linked_source_files_render_as_highlighted_code_not_markdown() {
        let dir = tempfile::tempdir().unwrap();
        let source_path = dir.path().join("example.py");
        std::fs::write(&source_path, "# literal comment\nprint(42)\n").unwrap();
        let report = dir.path().join("report.md");
        std::fs::write(&report, "`example.py` [JSON](data.json)").unwrap();
        let document = crate::navigation::Document::load(report, Default::default()).unwrap();
        let syntax = two_face::syntax::extra_newlines();
        let themes = two_face::theme::extra();
        let settings = Settings {
            terminal_capabilities: pulldown_cmark_mdcat::TerminalProgram::Ansi.capabilities(),
            terminal_size: Default::default(),
            syntax_set: &syntax,
            theme: Default::default(),
            syntax_theme: Some(
                themes
                    .get(two_face::theme::EmbeddedThemeName::Dracula)
                    .clone(),
            ),
        };
        let resources = pulldown_cmark_mdcat::resources::NoopResourceHandler;
        let (_, links) = render_document(
            &document,
            &document.input,
            &settings,
            &resources,
            Default::default(),
        )
        .unwrap();
        let targets = link_targets(&links, &document);
        assert_eq!(targets.len(), 2);
        assert!(targets[0].ends_with("example.py"));
        assert!(targets[1].ends_with("data.json"));
        let code = crate::navigation::Document::load(source_path, Default::default()).unwrap();
        let (text, links) = render_document(
            &code,
            &code.input,
            &settings,
            &resources,
            Default::default(),
        )
        .unwrap();
        assert!(links.is_empty());
        let content = text
            .lines
            .iter()
            .flat_map(|line| &line.spans)
            .map(|span| span.content.as_ref())
            .collect::<String>();
        assert!(content.contains("# literal comment"));
        assert!(content.contains("print(42)"));
        let colors = text
            .lines
            .iter()
            .flat_map(|line| &line.spans)
            .filter_map(|span| span.style.fg)
            .collect::<std::collections::HashSet<_>>();
        assert!(colors.len() > 1);
    }

    #[test]
    fn link_filter_highlights_matches_and_keeps_mouse_targets_aligned() {
        use ratatui::{backend::TestBackend, layout::Rect, style::Modifier, Terminal};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.md");
        std::fs::write(&path, "report").unwrap();
        let document = crate::navigation::Document::load(path, Default::default()).unwrap();
        let targets: Vec<_> = ["src/Render.cpp", "src/render.hpp", "src/unrelated.h"]
            .iter()
            .map(|name| {
                document
                    .environment
                    .base_url
                    .join(name)
                    .unwrap()
                    .to_string()
            })
            .collect();
        let mut picker = LinkPicker::new(targets.clone(), &document, None);
        for ch in "render".chars() {
            picker.edit_filter(Some(ch));
        }
        assert_eq!(picker.file_rows.len(), 2);
        assert_eq!(picker.targets.len(), 3);
        assert!(
            picker.rows[0].target.is_none(),
            "directory context remains visible"
        );
        assert_eq!(picker.selected_target(), Some(targets[0].clone()));
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
        terminal
            .draw(|frame| picker.draw(frame, Rect::new(0, 0, 80, 20), false, (28, 28, 28)))
            .unwrap();
        let index = picker.state.selected().unwrap();
        let y = picker.area.y + 1 + (index - picker.state.offset()) as u16;
        assert_eq!(picker.item_at(picker.area.x + 3, y), Some(index));
        let highlighted: String = (picker.area.x..picker.area.right())
            .filter_map(|x| {
                let cell = &terminal.backend().buffer()[(x, y)];
                cell.modifier
                    .contains(Modifier::UNDERLINED)
                    .then(|| cell.symbol().to_owned())
            })
            .collect();
        assert_eq!(highlighted, "Render");
        picker.scroll_by(100);
        assert_eq!(picker.selected_target(), Some(targets[1].clone()));
        picker.scroll_by(1);
        assert_eq!(picker.selected_target(), Some(targets[1].clone()));
        picker.edit_filter(Some('☃'));
        assert!(picker.rows.is_empty());
        assert!(picker.selected_target().is_none());
        picker.edit_filter(None);
        assert_eq!(picker.file_rows.len(), 2);
        picker.clear_filter();
        assert_eq!(picker.file_rows.len(), 3);
        for ch in "SRC".chars() {
            picker.edit_filter(Some(ch));
        }
        assert_eq!(
            picker.file_rows.len(),
            3,
            "matching directory keeps its files"
        );
    }

    #[test]
    fn symbol_filter_survives_enrichment_and_pages_have_independent_filters() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("methods.cpp");
        std::fs::write(&path, "void shader_app::draw_vertices() {}\nvoid shader_app::draw_indexed() {}\nvoid unrelated() {}\n").unwrap();
        let document = crate::navigation::Document::load(path, Default::default()).unwrap();
        let target = document
            .environment
            .base_url
            .join("header.hpp")
            .unwrap()
            .to_string();
        let mut picker = LinkPicker::for_document(vec![target.clone()], &document, None, 1);
        for ch in "indexed".chars() {
            picker.edit_filter(Some(ch));
        }
        assert_eq!(
            picker
                .rows
                .iter()
                .map(|row| row.label.as_str())
                .collect::<Vec<_>>(),
            ["  ƒ draw_indexed()"]
        );
        let selected = picker.selected_target();
        let items: Vec<_> = crate::scope_hint::local_symbols(&document.input)
            .into_iter()
            .map(|symbol| crate::code_hover::DocumentSymbol {
                name: symbol.name,
                line: symbol.line,
                kind: symbol.kind,
                container: symbol.container,
            })
            .collect();
        picker.load_symbols(&items, &document, 1);
        assert_eq!(picker.filter, "indexed");
        assert_eq!(picker.selected_target(), selected);
        assert_eq!(picker.file_rows.len(), 1);
        picker.switch_page();
        assert!(picker.filter.is_empty());
        for ch in "header".chars() {
            picker.edit_filter(Some(ch));
        }
        assert_eq!(picker.selected_target(), Some(target));
        picker.switch_page();
        assert_eq!(picker.filter, "indexed");
        assert_eq!(picker.selected_target(), selected);
        picker.clear_filter();
        for ch in "shader_app".chars() {
            picker.edit_filter(Some(ch));
        }
        assert!(picker.file_rows.is_empty());
        assert_eq!(picker.rows.len(), 1);
        assert_eq!(picker.rows[0].label, "◇ shader_app");
        assert!(!picker
            .rows
            .iter()
            .any(|row| row.label.contains("unrelated")));
    }

    #[test]
    fn matching_class_names_do_not_include_unmatched_members() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("watchdog.hpp");
        std::fs::write(&path, "class direct_sdf_first_frame_watchdog {\npublic:\n direct_sdf_first_frame_watchdog();\n ~direct_sdf_first_frame_watchdog();\n void reset();\n int mutex_;\n int condition_;\n bool completed_;\n int worker_;\n};\n").unwrap();
        let document = crate::navigation::Document::load(path, Default::default()).unwrap();
        let mut picker = LinkPicker::for_document(Vec::new(), &document, None, 1);
        for ch in "sdf_first".chars() {
            picker.edit_filter(Some(ch));
        }
        let expected = [
            "◇ direct_sdf_first_frame_watchdog",
            "  ƒ direct_sdf_first_frame_watchdog()",
            "  ƒ ~direct_sdf_first_frame_watchdog()",
        ];
        let labels = |picker: &LinkPicker| {
            picker
                .rows
                .iter()
                .map(|row| row.label.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(labels(&picker), expected);
        let semantic: Vec<_> = crate::scope_hint::local_symbols(&document.input)
            .into_iter()
            .map(|symbol| crate::code_hover::DocumentSymbol {
                name: symbol.name,
                line: symbol.line,
                kind: symbol.kind,
                container: symbol.container,
            })
            .collect();
        picker.load_symbols(&semantic, &document, 1);
        assert_eq!(labels(&picker), expected);
        picker.clear_filter();
        assert!(picker.rows.iter().any(|row| row.label == "  ○ mutex_"));
    }

    #[test]
    fn filtering_a_class_member_selects_the_match_instead_of_its_context_header() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("widget.hpp");
        std::fs::write(
            &path,
            "struct Widget {\n void draw();\n void reset();\n};\n",
        )
        .unwrap();
        let document = crate::navigation::Document::load(path, Default::default()).unwrap();
        let mut picker = LinkPicker::for_document(Vec::new(), &document, None, 1);
        for ch in "draw".chars() {
            picker.edit_filter(Some(ch));
        }
        assert_eq!(picker.rows.len(), 1);
        assert_eq!(picker.rows[0].label, "  ƒ draw()");
        assert!(picker.rows[0].target.is_some());
        assert_eq!(picker.state.selected(), Some(0));
        assert_eq!(picker.file_rows, [0]);
        assert!(picker.selected_target().unwrap().ends_with("#L2"));
        picker.clear_filter();
        assert!(picker.rows[0].target.is_some());
        assert_eq!(picker.file_rows.len(), 3);
    }

    #[test]
    fn filter_highlighting_preserves_unicode_boundaries_without_colour() {
        use ratatui::style::Modifier;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.md");
        std::fs::write(&path, "report").unwrap();
        let document = crate::navigation::Document::load(path, Default::default()).unwrap();
        let mut picker = LinkPicker::new(Vec::new(), &document, None);
        picker.edit_filter(Some('é'));
        let line = picker.highlighted_label("café Éclair", true);
        assert_eq!(line.to_string(), "café Éclair");
        let matched: String = line
            .spans
            .iter()
            .filter(|span| span.style.add_modifier.contains(Modifier::UNDERLINED))
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(matched, "éÉ");
    }

    #[test]
    fn namespaces_and_usings_are_hidden_without_hiding_their_contents() {
        use crate::scope_hint::SymbolKind;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("aliases.hpp");
        std::fs::write(&path, "namespace demo {\nstruct Widget { int value; };\nusing Alias = Widget;\nusing demo::Widget;\nusing namespace demo;\ntemplate<class T> using Pointer = T*;\nvoid render();\n}\n").unwrap();
        let document = crate::navigation::Document::load(path, Default::default()).unwrap();
        let mut picker = LinkPicker::for_document(Vec::new(), &document, None, 1);
        let expected = ["◇ Widget", "  ○ value", "ƒ render()"];
        let labels = |picker: &LinkPicker| {
            picker
                .rows
                .iter()
                .map(|row| row.label.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(labels(&picker), expected);
        let items: Vec<_> = crate::scope_hint::local_symbols(&document.input)
            .into_iter()
            .map(|symbol| crate::code_hover::DocumentSymbol {
                name: if symbol.kind == SymbolKind::Using
                    && document
                        .input
                        .lines()
                        .nth(symbol.line)
                        .unwrap()
                        .trim_start()
                        .starts_with("using namespace")
                {
                    "using namespace demo".into()
                } else if symbol.kind == SymbolKind::Using {
                    symbol.name.rsplit("::").next().unwrap().to_owned()
                } else {
                    symbol.name
                },
                line: symbol.line,
                kind: if symbol.kind == SymbolKind::Using {
                    SymbolKind::Type
                } else {
                    symbol.kind
                },
                container: symbol.container,
            })
            .collect();
        picker.load_symbols(&items, &document, 1);
        assert_eq!(labels(&picker), expected);
        assert_eq!(picker.targets.len(), 3);
    }

    #[test]
    fn external_class_methods_share_a_heading_without_changing_symbol_targets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("methods.cpp");
        std::fs::write(&path, "void shader_app::draw_vertices() {}\nvoid unrelated() {}\nvoid shader_app::draw_indexed() {}\n").unwrap();
        let document = crate::navigation::Document::load(path, Default::default()).unwrap();
        let mut picker = LinkPicker::for_document(Vec::new(), &document, None, 1);
        let expected = [
            "◇ shader_app",
            "  ƒ draw_vertices()",
            "  ƒ draw_indexed()",
            "ƒ unrelated()",
        ];
        let labels = |picker: &LinkPicker| {
            picker
                .rows
                .iter()
                .map(|row| row.label.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(labels(&picker), expected);
        assert_eq!(picker.targets.len(), 3);
        assert!(picker.rows[0].target.is_none());
        assert_eq!(picker.state.selected(), Some(1));
        picker.scroll_by(1);
        assert_eq!(picker.state.selected(), Some(2));
        let selected = picker.selected_target();
        assert!(selected.as_ref().unwrap().ends_with("#L3"));
        let semantic: Vec<_> = crate::scope_hint::local_symbols(&document.input)
            .into_iter()
            .map(|symbol| crate::code_hover::DocumentSymbol {
                name: symbol.name,
                line: symbol.line,
                kind: symbol.kind,
                container: symbol.container,
            })
            .collect();
        picker.load_symbols(&semantic, &document, 1);
        assert_eq!(labels(&picker), expected);
        assert_eq!(picker.selected_target(), selected);
        assert_eq!(picker.state.selected(), Some(2));
        picker.select_edge(false);
        picker.scroll_by(-1);
        assert_eq!(picker.state.selected(), Some(1));
    }

    #[test]
    fn qualified_methods_reuse_local_class_headings_and_skip_known_namespaces() {
        use crate::{code_hover::DocumentSymbol, scope_hint::SymbolKind};
        let mut items = vec![
            DocumentSymbol {
                name: "Widget".into(),
                line: 0,
                kind: SymbolKind::Type,
                container: None,
            },
            DocumentSymbol {
                name: "Widget::draw".into(),
                line: 4,
                kind: SymbolKind::Function,
                container: None,
            },
            DocumentSymbol {
                name: "net".into(),
                line: 5,
                kind: SymbolKind::Namespace,
                container: None,
            },
            DocumentSymbol {
                name: "net::flush".into(),
                line: 6,
                kind: SymbolKind::Function,
                container: None,
            },
        ];
        assert!(super::group_qualified_methods(&mut items).is_empty());
        assert_eq!(items[1].name, "draw");
        assert_eq!(items[1].container, Some((0, "Widget".into())));
        assert_eq!(items[3].name, "net::flush");
        assert_eq!(items[3].container, None);
    }

    #[test]
    fn type_members_form_one_level_groups_before_and_after_enrichment() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("groups.hpp");
        std::fs::write(&path, "namespace demo {\nstruct Outer {\n int value;\n struct Inner {\n  int detail;\n };\n void method();\n enum class Mode { A, B };\n};\nint outside;\n}\n").unwrap();
        let document = crate::navigation::Document::load(path, Default::default()).unwrap();
        let mut picker = LinkPicker::for_document(Vec::new(), &document, None, 1);
        let expected = [
            "◇ Outer",
            "  ○ value",
            "  ƒ method()",
            "◇ Inner",
            "  ○ detail",
            "≡ Mode",
            "  ◆ A",
            "  ◆ B",
            "○ outside",
        ];
        let labels = |picker: &LinkPicker| {
            picker
                .rows
                .iter()
                .map(|row| row.label.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(labels(&picker), expected);
        let items: Vec<_> = crate::scope_hint::local_symbols(&document.input)
            .into_iter()
            .map(|symbol| crate::code_hover::DocumentSymbol {
                name: symbol.name,
                line: symbol.line,
                kind: symbol.kind,
                container: symbol.container,
            })
            .collect();
        picker.load_symbols(&items, &document, 1);
        assert_eq!(labels(&picker), expected);
        picker.select_edge(true);
        assert!(picker.selected_target().unwrap().contains("#L10"));
    }

    #[test]
    fn symbol_rows_group_enum_values_and_keep_macros_after_enrichment() {
        use crate::scope_hint::SymbolKind;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("example.hpp");
        std::fs::write(&path, "#define LIMIT 4\nnamespace demo {\nstruct Widget {};\nenum class Mode { A, B };\nconstexpr int count = LIMIT;\nint value;\nvoid render();\n}\n").unwrap();
        let document = crate::navigation::Document::load(path, Default::default()).unwrap();
        let local: Vec<_> = crate::scope_hint::local_symbols(&document.input)
            .into_iter()
            .map(|symbol| crate::code_hover::DocumentSymbol {
                name: symbol.name,
                line: symbol.line,
                kind: symbol.kind,
                container: symbol.container,
            })
            .collect();
        let mut picker = LinkPicker::for_document(Vec::new(), &document, None, 1);
        let labels: Vec<_> = picker.rows.iter().map(|row| row.label.as_str()).collect();
        for label in [
            "◆ LIMIT",
            "◇ Widget",
            "≡ Mode",
            "◆ count",
            "○ value",
            "ƒ render()",
        ] {
            assert!(labels.contains(&label), "missing {label}: {labels:?}");
        }
        assert!(labels.contains(&"  ◆ A"));
        assert!(labels.contains(&"  ◆ B"));
        assert!(labels.iter().all(|label| !label.starts_with("    ")));
        let semantic: Vec<_> = local
            .into_iter()
            .filter(|symbol| symbol.kind != SymbolKind::Macro)
            .collect();
        picker.load_symbols(&semantic, &document, 1);
        assert_eq!(
            picker
                .rows
                .iter()
                .filter(|row| row.label == "◆ LIMIT")
                .count(),
            1
        );
        assert!(picker.rows.iter().any(|row| row.label == "  ◆ A"));
        assert!(picker.rows.iter().all(|row| !row.label.starts_with("    ")));
    }

    #[test]
    fn code_picker_opens_symbols_and_preserves_each_page_selection() {
        use crate::code_hover::DocumentSymbol;
        use ratatui::style::Modifier;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("example.cpp");
        std::fs::write(&path, "void first() {}\nvoid second() {}\n").unwrap();
        let document = crate::navigation::Document::load(path, Default::default()).unwrap();
        let target = document
            .environment
            .base_url
            .join("other.h")
            .unwrap()
            .to_string();
        let mut picker = LinkPicker::for_document(vec![target.clone()], &document, None, 1);
        assert!(picker.symbols_page);
        assert!(!picker.expired());
        assert!(
            !picker.targets.is_empty(),
            "local symbols are available before clangd responds"
        );
        assert!(!picker.symbols_loaded);
        picker.move_by(1);
        let initial_selection = picker.selected_target();
        let second_line = document
            .input
            .lines()
            .position(|line| line.starts_with("void second"))
            .unwrap();
        picker.load_symbols(
            &[
                DocumentSymbol {
                    name: "first".into(),
                    line: 0,
                    kind: crate::scope_hint::SymbolKind::Function,
                    container: None,
                },
                DocumentSymbol {
                    name: "second".into(),
                    line: second_line,
                    kind: crate::scope_hint::SymbolKind::Function,
                    container: None,
                },
            ],
            &document,
            1,
        );
        assert_eq!(picker.selected_target(), initial_selection);
        assert!(picker.title().spans[1]
            .style
            .add_modifier
            .contains(Modifier::BOLD));
        assert!(!picker.title().spans[3]
            .style
            .add_modifier
            .contains(Modifier::BOLD));
        assert_eq!(
            picker.document_line(&[], &document, 0),
            Some(second_line + 2)
        );
        let selected_symbol = picker.selected_target();
        picker.switch_page();
        assert!(!picker.symbols_page);
        assert_eq!(picker.selected_target(), Some(target));
        assert!(picker.title().spans[3]
            .style
            .add_modifier
            .contains(Modifier::BOLD));
        picker.scroll_by(1);
        picker.switch_page();
        assert_eq!(picker.selected_target(), selected_symbol);
        picker.scroll_by(1);
        assert_eq!(picker.state.selected(), Some(1));
    }

    #[test]
    fn link_picker_lists_destinations_and_scrolls_selection_into_view() {
        use ratatui::{backend::TestBackend, layout::Rect, Terminal};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.md");
        std::fs::write(&path, "report").unwrap();
        let document = crate::navigation::Document::load(path, Default::default()).unwrap();
        let targets = (0..20)
            .map(|index| {
                document
                    .environment
                    .base_url
                    .join(&format!("child-{index}.md#heading"))
                    .unwrap()
                    .to_string()
            })
            .collect::<Vec<_>>();
        let mut picker = LinkPicker::new(targets.clone(), &document, None);
        assert_eq!(picker.rows[0].label, "./child-0.md");
        assert_eq!(picker.selected_target(), Some(targets[0].clone()));
        picker.scroll_by(-1);
        assert_eq!(picker.selected_target(), Some(targets[0].clone()));
        picker.scroll_by(100);
        assert_eq!(picker.selected_target(), Some(targets[19].clone()));
        picker.scroll_by(1);
        assert_eq!(picker.selected_target(), Some(targets[19].clone()));
        picker.scroll_by(-100);
        assert_eq!(picker.selected_target(), Some(targets[0].clone()));
        picker.move_by(-1);
        assert_eq!(picker.selected_target(), Some(targets[19].clone()));
        let mut terminal = Terminal::new(TestBackend::new(70, 12)).unwrap();
        terminal
            .draw(|frame| picker.draw(frame, Rect::new(0, 0, 70, 12), true, (28, 28, 28)))
            .unwrap();
        assert!(picker.area.width <= 42);
        assert!(picker.area.height <= 7);
        assert!(picker.state.offset() > 0);
        assert_eq!(
            terminal.backend().buffer()[(picker.area.right() - 2, picker.area.bottom() - 2)]
                .symbol(),
            "┃"
        );
        let index = picker
            .item_at(picker.area.x + 2, picker.area.y + 1)
            .unwrap();
        assert_eq!(index, picker.state.offset());
        assert!(picker.item_at(picker.area.x, picker.area.y).is_none());
        let text = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(text.contains("Links (20)"));
        assert!(!text.contains("Enter open"));
        picker.opened = std::time::Instant::now() - std::time::Duration::from_secs(1);
        assert!(!picker.expired());
        assert!(text.contains("child-19.md"));
        assert!(!text.contains("#heading"));
        picker.move_by(1);
        assert_eq!(picker.selected_target(), Some(targets[0].clone()));
    }

    #[test]
    fn picker_preview_uses_neighboring_links_to_locate_repeated_destinations() {
        use pulldown_cmark_mdcat::ratatui::LinkRegion;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.md");
        std::fs::write(&path, "report").unwrap();
        let document = crate::navigation::Document::load(path, Default::default()).unwrap();
        let targets = ["a.md", "b.md#L12", "c.md", "hidden.md"].map(|name| {
            document
                .environment
                .base_url
                .join(name)
                .unwrap()
                .to_string()
        });
        let links = [(0, 10), (1, 2), (1, 12), (1, 80), (2, 14)].map(|(index, line)| {
            let mut url = url::Url::parse(&targets[index]).unwrap();
            url.set_host(Some(&document.environment.hostname)).unwrap();
            LinkRegion {
                line,
                start: 0,
                end: 4,
                target: url.to_string(),
            }
        });
        let mut picker = LinkPicker::new(targets.to_vec(), &document, None);
        picker.move_by(1);
        // Even when the viewport is nearer the early duplicate, surrounding links
        // identify the occurrence in the main group of references.
        assert_eq!(picker.document_line(&links, &document, 0), Some(12));
        picker.move_by(1);
        assert_eq!(picker.document_line(&links, &document, 0), Some(14));
        picker.move_by(-1);
        assert_eq!(picker.document_line(&links, &document, 0), Some(12));
        picker.select_edge(true);
        // A link hidden inside a folded JSON object has no rendered location.
        assert_eq!(picker.document_line(&links, &document, 0), None);
        picker.select_edge(false);
        assert_eq!(picker.document_line(&links, &document, 0), Some(10));
    }

    #[test]
    fn empty_link_picker_remains_safe_in_small_terminals() {
        use ratatui::{backend::TestBackend, layout::Rect, Terminal};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.md");
        std::fs::write(&path, "report").unwrap();
        let document = crate::navigation::Document::load(path, Default::default()).unwrap();
        let mut picker = LinkPicker::new(Vec::new(), &document, None);
        picker.move_by(1);
        picker.move_by(-1);
        assert!(picker.selected_target().is_none());
        for (width, height) in [(70, 12), (8, 3), (1, 1)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal
                .draw(|frame| {
                    picker.draw(frame, Rect::new(0, 0, width, height), true, (28, 28, 28))
                })
                .unwrap();
            assert!(picker.area.width <= width && picker.area.height <= height);
            assert!(picker.item_at(0, 0).is_none());
        }
    }

    #[test]
    fn empty_link_notice_is_compact_and_fades_before_expiring() {
        use ratatui::{backend::TestBackend, layout::Rect, Terminal};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.md");
        std::fs::write(&path, "report").unwrap();
        let document = crate::navigation::Document::load(path, Default::default()).unwrap();
        let mut picker = LinkPicker::new(Vec::new(), &document, None);
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
        let bounds = Rect::new(0, 0, 80, 20);
        terminal
            .draw(|frame| picker.draw(frame, bounds, false, (28, 28, 28)))
            .unwrap();
        assert_eq!(picker.area.width, 41);
        assert_eq!(picker.area.height, 3);
        let text = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(text.contains("│ No local file links in this document. │"));
        assert!(!text.contains("Links (0)"));
        assert!(!picker.expired());
        let initial_border = terminal.backend().buffer()[(picker.area.x, picker.area.y)].fg;
        picker.opened = std::time::Instant::now() - std::time::Duration::from_millis(100);
        terminal
            .draw(|frame| picker.draw(frame, bounds, false, (28, 28, 28)))
            .unwrap();
        assert_eq!(
            terminal.backend().buffer()[(picker.area.x, picker.area.y)].fg,
            initial_border
        );
        picker.opened = std::time::Instant::now() - std::time::Duration::from_millis(500);
        terminal
            .draw(|frame| picker.draw(frame, bounds, false, (28, 28, 28)))
            .unwrap();
        let faded_border = terminal.backend().buffer()[(picker.area.x, picker.area.y)].fg;
        assert!(
            matches!((initial_border, faded_border), (Color::Rgb(r1, g1, b1), Color::Rgb(r2, g2, b2)) if r2 < r1 && g2 < g1 && b2 < b1)
        );
        assert!(!picker.expired());
        picker.opened = std::time::Instant::now() - std::time::Duration::from_millis(650);
        assert!(!picker.expired());
        picker.opened = std::time::Instant::now() - std::time::Duration::from_millis(750);
        assert!(picker.expired());
    }

    #[test]
    fn duplicate_titles_use_shared_directory_context_and_shorten_when_closed() {
        use std::path::Path;
        let titles =
            |paths: &[&str]| document_titles(&paths.iter().map(Path::new).collect::<Vec<_>>());
        assert_eq!(
            titles(&[
                "/repo/report.md",
                "/repo/different/report.md",
                "/repo/notes.md"
            ]),
            ["./report.md", "./different/report.md", "notes.md"]
        );
        assert_eq!(
            titles(&[
                "/repo/scratch/ada/run/report.md",
                "/repo/scratch/grace/run/report.md"
            ]),
            ["./ada/run/report.md", "./grace/run/report.md"]
        );
        assert_eq!(titles(&["/repo/report.md"]), ["report.md"]);
        assert_eq!(
            titles(&["/repo/report.md", "/repo/report.md"]),
            ["./report.md [1]", "./report.md [2]"]
        );
    }

    #[test]
    fn directory_caption_uses_path_relative_to_working_directory() {
        let cwd = tempfile::tempdir().unwrap();
        let path = cwd.path().join("scratch/edsger/phase-b-to-d-formal-r2");
        std::fs::create_dir_all(&path).unwrap();
        assert_eq!(
            directory_title(&path, cwd.path()),
            "./scratch/edsger/phase-b-to-d-formal-r2/"
        );
        assert_eq!(directory_title(cwd.path(), cwd.path()), "./");
        assert_eq!(directory_title(cwd.path(), &path), "../../../");
    }

    #[test]
    fn inactive_parent_border_and_title_are_darker_than_the_active_window() {
        use ratatui::{backend::TestBackend, layout::Rect, Terminal};
        let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
        terminal
            .draw(|frame| {
                frame.render_widget(
                    document_block("./report.md", 1, 1, false, false),
                    Rect::new(0, 0, 60, 12),
                );
                let area = Rect::new(0, 1, 60, 11);
                frame.render_widget(Clear, area);
                frame.render_widget(
                    document_block("./different/report.md", 1, 1, false, true),
                    area,
                );
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        for x in [0, 3, 50] {
            assert_eq!(buffer[(x, 0)].fg, Color::Rgb(90, 90, 90));
            assert_eq!(buffer[(x, 1)].fg, Color::Rgb(180, 180, 180));
        }
    }

    #[test]
    fn hover_uses_nested_scrolled_coordinates_and_clears_without_losing_selection() {
        use ratatui::{backend::TestBackend, layout::Rect, style::Modifier, Terminal};
        let area = Rect::new(0, 2, 40, 8);
        let links = vec![pulldown_cmark_mdcat::ratatui::LinkRegion {
            line: 8,
            start: 2,
            end: 6,
            target: "file:///tmp/report.md".into(),
        }];
        assert!(link_at(&links, area, 8, 4, 3).is_some());
        for (x, y) in [(4, 2), (4, 9), (0, 3), (8, 3)] {
            assert!(link_at(&links, area, 8, x, y).is_none());
        }
        let mut terminal = Terminal::new(TestBackend::new(40, 12)).unwrap();
        for hovered in [Some(links[0].target.as_str()), None] {
            terminal
                .draw(|frame| {
                    frame.render_widget(
                        Paragraph::new("  link").block(document_block(
                            "report.md",
                            1,
                            1,
                            true,
                            true,
                        )),
                        area,
                    );
                    draw_link_highlights(
                        frame,
                        &links,
                        area,
                        8,
                        Some(&links[0].target),
                        hovered,
                        None,
                    );
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            assert_eq!(
                buffer[(4, 3)].modifier.contains(Modifier::UNDERLINED),
                hovered.is_some()
            );
            assert!(buffer[(4, 3)].modifier.contains(Modifier::REVERSED));
            assert!(!buffer[(3, 3)].modifier.contains(Modifier::UNDERLINED));
        }
    }

    #[test]
    fn nested_document_frames_leave_title_rows_and_fit_small_terminals() {
        use ratatui::layout::Rect;
        let bounds = Rect::new(0, 0, 80, 24);
        assert_eq!(document_stack_layout(bounds, 0), (0, bounds));
        assert_eq!(
            document_stack_layout(bounds, 2),
            (0, Rect::new(0, 2, 80, 22))
        );
        assert_eq!(
            document_stack_layout(Rect::new(3, 4, 80, 5), 10),
            (8, Rect::new(3, 6, 80, 3))
        );
        for height in 0..4 {
            let bounds = Rect::new(0, 0, 80, height);
            let (_, area) = document_stack_layout(bounds, 100_000);
            assert!(area.y >= bounds.y && area.bottom() <= bounds.bottom());
            assert!(area.height >= height.min(3));
        }
    }

    #[test]
    fn stacked_document_headers_remain_visible_above_active_content() {
        use ratatui::{backend::TestBackend, layout::Rect, Terminal};
        let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
        let bounds = Rect::new(0, 0, 60, 12);
        terminal
            .draw(|frame| {
                for (index, name) in ["report.md", "linked.md", "one_more_level.md"]
                    .into_iter()
                    .enumerate()
                {
                    let (_, area) = document_stack_layout(bounds, index);
                    frame.render_widget(Clear, area);
                    frame.render_widget(
                        Paragraph::new("ACTIVE_BODY").block(document_block(name, 1, 1, true, true)),
                        area,
                    );
                }
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let row = |y| (0..60).map(|x| buffer[(x, y)].symbol()).collect::<String>();
        assert!(row(0).contains("report.md"));
        assert!(row(1).contains("linked.md"));
        assert!(row(2).contains("one_more_level.md"));
        assert!(row(3).contains("ACTIVE_BODY"));
    }

    #[test]
    fn inline_code_paths_become_selectable_without_overriding_explicit_links() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        std::fs::create_dir_all(dir.path().join("scratch/ada")).unwrap();
        std::fs::create_dir_all(dir.path().join("scratch/grace")).unwrap();
        let path = dir.path().join("scratch/ada/report.md");
        std::fs::write(&path, "Report: `scratch/grace/report.md`.\n\n[Explicit `scratch/grace/report.md`](elsewhere.md)\n\n```\nscratch/grace/report.md\n```\n").unwrap();
        std::fs::write(dir.path().join("scratch/grace/report.md"), "# Grace").unwrap();
        let document = crate::navigation::Document::load(path, Default::default()).unwrap();
        let syntax = two_face::syntax::extra_newlines();
        let settings = Settings {
            terminal_capabilities: pulldown_cmark_mdcat::TerminalProgram::Ansi.capabilities(),
            terminal_size: Default::default(),
            syntax_set: &syntax,
            theme: Default::default(),
            syntax_theme: None,
        };
        let (_, links) = render_document(
            &document,
            &document.input,
            &settings,
            &pulldown_cmark_mdcat::resources::NoopResourceHandler,
            Default::default(),
        )
        .unwrap();
        let targets = link_targets(&links, &document);
        assert_eq!(targets.len(), 2);
        assert!(targets[0].ends_with("/scratch/grace/report.md"));
        assert!(targets[1].ends_with("/scratch/ada/elsewhere.md"));
        assert_eq!(
            links
                .iter()
                .filter(|link| link.target.ends_with("/scratch/grace/report.md"))
                .count(),
            2
        );
    }

    #[test]
    fn viewer_skips_only_a_leading_filename_heading() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("AGENTS.md");
        let syntax = two_face::syntax::extra_newlines();
        let settings = Settings {
            terminal_capabilities: pulldown_cmark_mdcat::TerminalProgram::Ansi.capabilities(),
            terminal_size: Default::default(),
            syntax_set: &syntax,
            theme: Default::default(),
            syntax_theme: None,
        };
        let render = |source: &str| {
            let options = mdcat::RenderOptions::default();
            let document =
                crate::navigation::Document::from_source(path.clone(), source.into(), options)
                    .unwrap();
            let (text, _) = render_document(
                &document,
                &document.input,
                &settings,
                &pulldown_cmark_mdcat::resources::NoopResourceHandler,
                options,
            )
            .unwrap();
            text.to_string()
        };
        assert_eq!(render("# AGENTS.md\n\nBody"), render("Body"));
        for source in [
            "# AGENTS.md guide",
            "## AGENTS.md",
            "Body\n\n# AGENTS.md",
            "# [AGENTS.md](other.md)",
        ] {
            assert!(render(source).contains("AGENTS.md"), "{source}");
        }
    }

    #[test]
    fn heading_navigation_matches_rendered_rows_with_links_and_toc() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.md");
        std::fs::write(&path, "# Start\n\nA [long linked paragraph with many words](other.md).\n\n## Héllo\n\nBody.\n\n## Héllo\n\nLast.\n").unwrap();
        let syntax = two_face::syntax::extra_newlines();
        let settings = Settings {
            terminal_capabilities: pulldown_cmark_mdcat::TerminalProgram::Ansi.capabilities(),
            terminal_size: pulldown_cmark_mdcat::TerminalSize {
                columns: 25,
                ..Default::default()
            },
            syntax_set: &syntax,
            theme: Default::default(),
            syntax_theme: None,
        };
        for toc in [false, true] {
            let options = mdcat::RenderOptions {
                toc,
                ..Default::default()
            };
            let document = crate::navigation::Document::load(path.clone(), options).unwrap();
            let resources = pulldown_cmark_mdcat::resources::NoopResourceHandler;
            let (text, _) =
                render_document(&document, &document.input, &settings, &resources, options)
                    .unwrap();
            for (anchor, occurrence) in [("h%C3%A9llo", 0), ("héllo-1", 1)] {
                let row = anchor_line(&document, anchor, &settings, &resources, options)
                    .unwrap()
                    .unwrap();
                let actual = text
                    .lines
                    .iter()
                    .enumerate()
                    .filter(|(_, line)| {
                        let content = line
                            .spans
                            .iter()
                            .map(|span| span.content.as_ref())
                            .collect::<String>();
                        content.contains("Héllo")
                            && !content.contains("1.")
                            && !content.contains("2.")
                    })
                    .nth(occurrence)
                    .unwrap()
                    .0;
                assert_eq!(
                    row, actual,
                    "anchor={anchor}, toc={toc}, lines={:?}",
                    text.lines
                );
            }
            assert!(
                anchor_line(&document, "missing", &settings, &resources, options)
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[test]
    fn width_expands_in_two_timed_phases() {
        use std::time::Duration;
        assert_eq!(phased_width(None, None), 5);
        assert_eq!(phased_width(Some(Duration::ZERO), None), 5);
        assert_eq!(phased_width(Some(Duration::from_millis(50)), None), 34);
        assert_eq!(phased_width(Some(Duration::from_millis(100)), None), 64);
        assert_eq!(phased_width(Some(Duration::from_secs(1)), None), 64);
        assert_eq!(
            phased_width(Some(Duration::from_secs(1)), Some(Duration::ZERO)),
            64
        );
        assert_eq!(
            phased_width(
                Some(Duration::from_secs(1)),
                Some(Duration::from_millis(40))
            ),
            74
        );
        assert_eq!(
            phased_width(
                Some(Duration::from_secs(1)),
                Some(Duration::from_millis(80))
            ),
            84
        );
    }
    #[test]
    fn response_markdown_keeps_styling_lists_and_code_blocks() {
        let mut window = ResponseWindow::default();
        let mut query = crate::query::Query::default();
        query.response = "**Important** and `code`.\n\n- Item\n\n```rust\nfn main() {}\n```".into();
        window.refresh(
            ratatui::layout::Rect::new(0, 0, 120, 30),
            &query,
            '⠋',
            &Renderer::default(),
        );
        let plain = window
            .lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(plain.contains("Important"));
        assert!(plain.contains("Item"));
        assert!(plain.contains("fn main()"));
        assert!(!plain.contains("**") && !plain.contains("```") && !plain.contains("`code`"));
        assert!(window
            .lines
            .iter()
            .flat_map(|line| &line.spans)
            .any(|span| span.content.contains("Important")
                && span
                    .style
                    .add_modifier
                    .contains(ratatui::style::Modifier::BOLD)));
        assert!(window
            .lines
            .iter()
            .flat_map(|line| &line.spans)
            .any(|span| span.style.fg.is_some()));
    }

    #[test]
    fn response_typewriter_reveals_styled_unicode_without_markdown_markers() {
        let mut window = ResponseWindow {
            animate_text: true,
            ..Default::default()
        };
        let mut query = crate::query::Query::default();
        query.response = "**短い text**".into();
        let bounds = ratatui::layout::Rect::new(0, 0, 120, 30);
        window.refresh(bounds, &query, '⠋', &Renderer::default());
        assert!(window.animating_answer());
        window.lines = reveal_lines(&window.rendered, 2);
        assert_eq!(window.lines[0].to_string(), "短い");
        assert!(window.lines[0].spans[0]
            .style
            .add_modifier
            .contains(ratatui::style::Modifier::BOLD));
        window.reveal_updated = Some(std::time::Instant::now() - std::time::Duration::from_secs(1));
        window.refresh(bounds, &query, '⠋', &Renderer::default());
        assert!(!window.animating_answer());
        assert_eq!(window.lines[0].to_string(), "短い text");
    }

    #[test]
    fn resize_animation_has_intermediate_frames_and_finishes_exactly() {
        let small = ratatui::layout::Rect::new(57, 13, 5, 3);
        let large = ratatui::layout::Rect::new(18, 5, 84, 20);
        assert_eq!(resize_frame(small, large, std::time::Duration::ZERO), small);
        let middle = resize_frame(small, large, std::time::Duration::from_millis(90));
        assert!(middle.width > small.width && middle.width < large.width);
        assert!(middle.height > small.height && middle.height < large.height);
        assert_eq!(
            resize_frame(small, large, std::time::Duration::from_millis(180)),
            large
        );
        assert_eq!(
            resize_frame(large, small, std::time::Duration::from_secs(1)),
            small
        );
    }

    #[test]
    fn caption_reveals_one_unicode_character_every_40_ms() {
        let window = ResponseWindow {
            title: "短い summary".into(),
            ..Default::default()
        };
        assert_eq!(window.caption(std::time::Duration::ZERO), "");
        assert_eq!(window.caption(std::time::Duration::from_millis(40)), "短");
        assert_eq!(window.caption(std::time::Duration::from_millis(80)), "短い");
        assert_eq!(
            window.caption(std::time::Duration::from_secs(10)),
            window.title
        );
    }

    #[test]
    fn response_starts_small_and_expands_to_title_and_answer_width() {
        let mut window = ResponseWindow::default();
        let bounds = ratatui::layout::Rect::new(0, 0, 120, 30);
        let mut query = crate::query::Query::default();
        window.refresh(bounds, &query, '⠋', &Renderer::default());
        assert_eq!((window.area.width, window.area.height), (5, 3));
        query.title = "Secret Ingredient".into();
        window.refresh(bounds, &query, '⠋', &Renderer::default());
        assert_eq!(window.area.width, 64);
        query.response = "A detailed answer with several paragraphs. ".repeat(30);
        window.refresh(bounds, &query, '⠋', &Renderer::default());
        assert!(window.area.width > Text::raw(&query.title).width() as u16 + 4);
        assert!(window.area.width <= 84);
        assert!(window.area.height > 3);
        assert!(window.area.right() <= bounds.right());
        assert!(window.area.bottom() <= bounds.bottom());
    }

    #[test]
    fn response_height_fits_wrapped_content_and_caps_at_screen() {
        let mut window = ResponseWindow::default();
        let bounds = ratatui::layout::Rect::new(0, 0, 120, 30);
        let mut query = crate::query::Query::default();
        query.question = "Question?".into();
        query.response = "Short answer.".into();
        window.refresh(bounds, &query, '⠋', &Renderer::default());
        assert_eq!(window.area.height, 3); // answer and two borders
        assert!(!window
            .lines
            .iter()
            .any(|line| line.to_string().contains("Question?")));
        query.response = "A long answer that wraps. ".repeat(200);
        window.refresh(bounds, &query, '⠋', &Renderer::default());
        assert_eq!(window.area.height, 26);
        assert!(window.lines.len() > usize::from(window.area.height - 2));
        query.response = "Short again.".into();
        window.refresh(bounds, &query, '⠋', &Renderer::default());
        assert_eq!(window.area.height, 3);
        let narrow = ratatui::layout::Rect::new(0, 0, 20, 20);
        window.refresh(narrow, &query, '⠋', &Renderer::default());
        assert_eq!(usize::from(window.area.height), window.lines.len() + 2);
    }

    #[test]
    fn response_stays_within_bounds_when_moved_and_resized() {
        let mut window = ResponseWindow::default();
        let bounds = ratatui::layout::Rect::new(0, 0, 120, 30);
        window.fit(bounds);
        let centered = window.area;
        window.move_by(2, 1, bounds);
        assert_eq!(window.area.x, centered.x + 2);
        assert_eq!(window.area.y, centered.y + 1);
        window.move_by(i16::MAX, i16::MAX, bounds);
        assert!(bounds.contains((window.area.right() - 1, window.area.bottom() - 1).into()));
        for (width, height) in [(30, 8), (1, 1), (0, 0), (120, 30)] {
            let bounds = ratatui::layout::Rect::new(0, 0, width, height);
            window.fit(bounds);
            assert!(window.area.right() <= bounds.right());
            assert!(window.area.bottom() <= bounds.bottom());
        }
    }

    #[test]
    fn moving_response_restores_document_underneath() {
        let backend = ratatui::backend::TestBackend::new(120, 30);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        let mut window = ResponseWindow::default();
        let bounds = ratatui::layout::Rect::new(0, 0, 120, 30);
        window.fit(bounds);
        let mut query = crate::query::Query::default();
        query.response = "A document answer.".into();
        query.title = "Cardamom recipe summary".into();
        window.refresh(bounds, &query, '⠋', &Renderer::default());
        let original = window.area;
        window.title_started = Some(std::time::Instant::now() - std::time::Duration::from_secs(5));
        let draw = |frame: &mut ratatui::Frame<'_>, window: &mut ResponseWindow| {
            frame.render_widget(
                Paragraph::new(".".repeat(120 * 30)).wrap(ratatui::widgets::Wrap { trim: false }),
                bounds,
            );
            window.draw(frame);
        };
        terminal.draw(|frame| draw(frame, &mut window)).unwrap();
        assert_eq!(
            terminal.backend().buffer()[(original.x, original.y)].symbol(),
            "╭"
        );
        let buffer = terminal.backend().buffer();
        let caption = (original.x..original.right())
            .map(|x| buffer[(x, original.y)].symbol())
            .collect::<String>();
        assert!(caption.contains("Cardamom recipe summary"));
        assert!(!caption.contains("arrows move"));
        assert_eq!(
            buffer[(original.x, original.y)].fg,
            Color::Rgb(180, 167, 235)
        );
        assert_eq!(buffer[(original.x, original.bottom() - 1)].symbol(), "╰");
        for x in original.x + 1..original.right() - 1 {
            assert_eq!(buffer[(x, original.bottom() - 1)].symbol(), "─");
        }
        window.move_by(2, 1, bounds);
        terminal.draw(|frame| draw(frame, &mut window)).unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(original.x, original.y)].symbol(), ".");
        assert_eq!(buffer[(window.area.x, window.area.y)].symbol(), "╭");
    }
}

#[cfg(unix)]
pub fn reconnect_terminal_input() -> Result<()> {
    let path = nix::unistd::ttyname(std::io::stdout())
        .context("Browse mode requires a terminal on stdout")?;
    let tty = std::fs::File::open(path).context("Browse mode requires a controlling terminal")?;
    nix::unistd::dup2_stdin(&tty)?;
    Ok(())
}

#[cfg(not(unix))]
pub fn reconnect_terminal_input() -> Result<()> {
    anyhow::bail!("Piped input in browse mode is not supported on this platform")
}
