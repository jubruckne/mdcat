// Copyright 2020 Sebastian Wiesner <sebastian@swsnr.de>

// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at http://mozilla.org/MPL/2.0/.

//! Command line application to render markdown to TTYs.
//!
//! Note that as of version 2.0.0 mdcat itself no longer contains the core rendering functions.
//! Use [`pulldown_cmark_mdcat`] instead.

#![deny(warnings, missing_docs, clippy::all)]
#![deny(unsafe_code)]

pub mod binary;
pub mod gguf_view;
pub mod graphviz;
mod html;
pub use html::{html_input, is_html_path, web_input, ArticleView};
pub mod parquet_view;
pub mod tsv;

use std::borrow::Cow;
use std::io::stdin;
use std::io::{self, prelude::*, BufWriter};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use pulldown_cmark::Parser;
use pulldown_cmark_mdcat::resources::{
    DispatchingResourceHandler, FileResourceHandler, MimeData, ResourceUrlHandler,
};
use pulldown_cmark_mdcat::terminal::PixelSize;
use pulldown_cmark_mdcat::{
    expand_tabs, markdown_options, substitute_emoji, Environment, Settings,
};
use resources::CurlResourceHandler;
use tracing::{event, instrument, Level};

use args::ResourceAccess;
use output::Output;

/// Argument parsing for mdcat.
#[allow(missing_docs)]
pub mod args;
/// Summaries of local builds and their artifacts.
pub mod build_view;
/// User configuration file.
pub mod config;
mod frame;
mod history;

/// Output handling for mdcat.
pub mod output;
/// Resource handling for mdca.
pub mod resources;
/// Table of contents generation.
pub mod toc;

/// Default read size limit for resources.
pub static DEFAULT_RESOURCE_READ_LIMIT: u64 = 104_857_600;

fn grouped_integer(value: u64) -> String {
    let digits = value.to_string();
    let mut result = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            result.push(',');
        }
        result.push(digit);
    }
    result
}

/// Whether the file is a standalone SVG document.
pub fn is_svg_path(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("svg"))
}

/// Whether a path has a supported raster-image filename extension.
pub fn is_image_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            [
                "png", "jpg", "jpeg", "gif", "webp", "bmp", "tif", "tiff", "ico",
            ]
            .iter()
            .any(|candidate| ext.eq_ignore_ascii_case(candidate))
        })
}

enum DirectImageHandler<'a> {
    Raster {
        inner: &'a dyn ResourceUrlHandler,
        bounds: PixelSize,
    },
    Png(Vec<u8>),
}

impl ResourceUrlHandler for DirectImageHandler<'_> {
    fn read_resource(&self, url: &url::Url) -> io::Result<MimeData> {
        let data = match self {
            Self::Raster { inner, bounds } => {
                let data = inner.read_resource(url)?;
                let image = image::load_from_memory(&data.data).map_err(io::Error::other)?;
                let resized = fit_direct_image(image, bounds.x, bounds.y);
                let mut bytes = std::io::Cursor::new(Vec::new());
                resized
                    .write_to(&mut bytes, image::ImageFormat::Png)
                    .map_err(io::Error::other)?;
                bytes.into_inner()
            }
            Self::Png(data) => data.clone(),
        };
        Ok(MimeData {
            mime_type: Some(mime::IMAGE_PNG),
            data,
        })
    }
}

fn fit_direct_image(
    image: image::DynamicImage,
    max_width: u32,
    max_height: u32,
) -> image::DynamicImage {
    if image.width() <= max_width && image.height() <= max_height {
        image
    } else {
        image.resize(max_width, max_height, image::imageops::FilterType::Lanczos3)
    }
}

fn direct_image_size(
    terminal: pulldown_cmark_mdcat::TerminalSize,
) -> pulldown_cmark_mdcat::TerminalSize {
    let cell = terminal
        .cell
        .filter(|cell| cell.x > 0 && cell.y > 0)
        .or_else(|| {
            terminal.pixels.and_then(|pixels| {
                let x = pixels.x / u32::from(terminal.columns.max(1));
                let y = pixels.y / u32::from(terminal.rows.max(1));
                (x > 0 && y > 0).then_some(PixelSize { x, y })
            })
        })
        .unwrap_or(PixelSize { x: 10, y: 20 });
    let columns = (terminal.columns / 2).max(1);
    let rows = (terminal.rows / 2).max(1);
    pulldown_cmark_mdcat::TerminalSize {
        columns,
        rows,
        pixels: Some(PixelSize {
            x: cell.x * u32::from(columns),
            y: cell.y * u32::from(rows),
        }),
        cell: Some(cell),
    }
}

/// Read input for `filename`.
///
/// If `filename` is `-` read from standard input, otherwise try to open and
/// read the given file.
pub fn read_input<T: AsRef<str>>(filename: T) -> Result<(PathBuf, String)> {
    let cd = std::env::current_dir()?;
    let mut buffer = String::new();

    if filename.as_ref() == "-" {
        stdin().read_to_string(&mut buffer)?;
        Ok((cd, buffer))
    } else {
        let path = cd.join(filename.as_ref());
        if let Some(overview) = build_view::render_overview(&path, true) {
            return Ok((path, overview));
        }
        if gguf_view::matches(&path) {
            buffer = gguf_view::render(&path)?;
        } else {
            let artifact = if path.is_file() {
                build_view::render_artifact(&path, None)?
            } else {
                None
            };
            if let Some(artifact) = artifact {
                buffer = artifact.into_document();
            } else {
                buffer = binary::read_text(&path)?;
            }
        }
        let base_dir = path.parent().map(|p| p.to_path_buf()).unwrap_or(cd);
        Ok((base_dir, buffer))
    }
}

/// Render-time options for [`process_file`], bundling the flags that control how the document
/// is transformed before and during rendering.
#[derive(Debug, Clone, Copy, Default)]
pub struct RenderOptions {
    /// Disable web navigation as well as remote resources.
    pub local_only: bool,
    /// Keep the full web page even when an article is detected.
    pub full_page: bool,
    /// Frame the document, placing its first top-level H1 in the top border.
    ///
    /// Callers must shrink `settings.terminal_size` by 4 columns beforehand so wrapping still
    /// respects the requested output width.
    pub margin: bool,
    /// Render typographic punctuation (curly quotes, en/em dashes, ellipsis) instead of the
    /// literal input characters.
    pub smart_punctuation: bool,
    /// Render GitHub-style `:emoji:` shortcodes as Unicode emoji.
    pub emoji: bool,
    /// Render YAML/TOML frontmatter as a table instead of stripping it.
    ///
    /// Has no effect if the frontmatter isn't a flat key-value mapping, or fails to parse; it's
    /// stripped as usual in that case (see
    /// [`pulldown_cmark_mdcat::frontmatter_table_markdown`]).
    pub frontmatter: bool,
    /// Prepend a table of contents generated from the document's headings.
    ///
    /// On standard input (`filename` is `-`) its entries are plain text, since there is no file
    /// to link to; otherwise they link to `filename#slug`.
    pub toc: bool,
    /// If `Some`, expand literal tabs in the input to spaces using that tab stop width before
    /// parsing (see [`pulldown_cmark_mdcat::expand_tabs`]).
    pub tabs: Option<u16>,
}

/// Process a single file.
///
/// Read from `filename` and render the contents to `output` according to `render_options`.
#[instrument(skip(output, settings, resource_handler), level = "debug")]
pub fn process_file(
    filename: &str,
    settings: &Settings,
    resource_handler: &dyn ResourceUrlHandler,
    output: &mut Output,
    render_options: RenderOptions,
) -> Result<()> {
    let ignore_broken_pipe = |error: io::Error| {
        if error.kind() == io::ErrorKind::BrokenPipe {
            event!(Level::TRACE, "Ignoring broken pipe");
            Ok(())
        } else {
            event!(Level::ERROR, ?error, "Failed to process file: {:#}", error);
            Err(error)
        }
    };

    let web = resources::web_url(filename);
    // URL paths and query strings can themselves end in a local file extension.
    let path = Path::new(if web.is_some() { "-" } else { filename });
    let dump = |output: &mut Output| -> Result<()> {
        binary::dump(path, BufWriter::new(output.writer())).or_else(ignore_broken_pipe)?;
        Ok(())
    };
    if parquet_view::matches(path) && path.is_file() {
        let result = parquet_view::write_rows(path, BufWriter::new(output.writer()));
        return match result {
            Err(error)
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe) =>
            {
                Ok(())
            }
            Err(error) if error.is::<binary::BinaryData>() => dump(output),
            result => result,
        };
    }
    let svg = is_svg_path(path);
    let vector_source = if svg || graphviz::is_dot_path(path) {
        let source = match binary::read_text(path) {
            Ok(source) => source,
            Err(error) if error.is::<binary::BinaryData>() => return dump(output),
            Err(error) => return Err(error),
        };
        if settings.terminal_capabilities.image.is_none() {
            let mut sink = BufWriter::new(output.writer());
            sink.write_all(source.as_bytes())
                .or_else(ignore_broken_pipe)?;
            sink.flush().or_else(ignore_broken_pipe)?;
            return Ok(());
        }
        Some(source)
    } else {
        None
    };
    if is_image_path(path) && path.is_file() {
        let mut header = [0; 32];
        let n = std::fs::File::open(path)?.read(&mut header)?;
        if image::guess_format(&header[..n]).is_err()
            && binary::read_text(path).is_err_and(|e| e.is::<binary::BinaryData>()) {
            return dump(output);
        }
    }
    if vector_source.is_some() || is_image_path(path) {
        let path = path.canonicalize()?;
        let environment =
            Environment::for_local_directory(&path.parent().context("Missing image parent")?)?;
        let url =
            url::Url::from_file_path(&path).map_err(|_| anyhow::anyhow!("Invalid image path"))?;
        let label = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("image")
            .to_owned();
        let events = vec![
            pulldown_cmark::Event::Start(pulldown_cmark::Tag::Paragraph),
            pulldown_cmark::Event::Start(pulldown_cmark::Tag::Image {
                link_type: pulldown_cmark::LinkType::Inline,
                dest_url: url.to_string().into(),
                title: "".into(),
                id: "".into(),
            }),
            pulldown_cmark::Event::Text(label.into()),
            pulldown_cmark::Event::End(pulldown_cmark::TagEnd::Image),
            pulldown_cmark::Event::End(pulldown_cmark::TagEnd::Paragraph),
        ];
        let mut sink = BufWriter::new(output.writer());
        let terminal =
            pulldown_cmark_mdcat::TerminalSize::detect().unwrap_or(settings.terminal_size);
        let image_size = direct_image_size(terminal);
        let pixels = image_size
            .pixels
            .expect("direct image bounds have pixel dimensions");
        let image_handler = match vector_source {
            Some(source) if svg => {
                DirectImageHandler::Png(pulldown_cmark_mdcat::resources::render_svg_to_png_within(
                    source.as_bytes(),
                    pixels,
                )?)
            }
            Some(source) => DirectImageHandler::Png(graphviz::render_png(&source, pixels)?),
            None => DirectImageHandler::Raster {
                inner: resource_handler,
                bounds: pixels,
            },
        };
        let image_settings = Settings {
            terminal_capabilities:
                pulldown_cmark_mdcat::terminal::capabilities::TerminalCapabilities {
                    style: settings.terminal_capabilities.style,
                    image: settings.terminal_capabilities.image,
                },
            terminal_size: image_size,
            syntax_set: settings.syntax_set,
            theme: settings.theme.clone(),
            syntax_theme: settings.syntax_theme.clone(),
        };
        pulldown_cmark_mdcat::push_tty(
            &image_settings,
            &environment,
            &image_handler,
            &mut sink,
            events.into_iter(),
        )?;
        sink.flush()?;
        return Ok(());
    }
    let input;
    let web_assets;
    let markdown;
    let env;
    let parser: Box<dyn Iterator<Item = pulldown_cmark::Event>> = if let Some(url) = web {
        let page = resources::load_page(url, render_options)?;
        web_assets = Some(page.assets);
        env = Environment::for_localhost(page.url)?;
        markdown = Cow::Owned(page.input);
        markdown_events(env.base_url.as_str(), &markdown, render_options)
    } else {
        web_assets = None;
        let base_dir;
        (base_dir, input) = match read_input(filename) {
            Ok(input) => input,
            Err(error) if filename != "-" && binary::fallback(path, &error) => return dump(output),
            Err(error) => return Err(error),
        };
        env = Environment::for_local_directory(&base_dir)?;
        if tsv::is_tsv_path(path) {
            Box::new(tsv::table_events(&input).into_iter())
        } else {
            markdown = if is_html_path(path) {
                Cow::Owned(html_input(path, &input, render_options)?)
            } else {
                markdown_input(&input, render_options)
            };
            markdown_events(filename, &markdown, render_options)
        }
    };
    let resource_handler = web_assets
        .as_ref()
        .map_or(resource_handler, |assets| assets as &dyn ResourceUrlHandler);
    let mut sink = BufWriter::new(output.writer());
    writeln!(sink).or_else(ignore_broken_pipe)?;
    if render_options.margin {
        let (title, body) = frame::take_title(parser);
        // Cursor-moving image/mark protocols cannot be padded into a text frame.
        let framed_settings = Settings {
            terminal_capabilities:
                pulldown_cmark_mdcat::terminal::capabilities::TerminalCapabilities {
                    style: settings.terminal_capabilities.style,
                    image: None,
                },
            terminal_size: settings.terminal_size,
            syntax_set: settings.syntax_set,
            theme: settings.theme.clone(),
            syntax_theme: settings.syntax_theme.clone(),
        };
        let mut rendered = Vec::new();
        pulldown_cmark_mdcat::push_tty(
            &framed_settings,
            &env,
            resource_handler,
            &mut rendered,
            body.into_iter(),
        )
        .and_then(|_| frame::write_frame(&mut sink, &title, &rendered, &framed_settings))
        .or_else(ignore_broken_pipe)?;
    } else {
        pulldown_cmark_mdcat::push_tty(settings, &env, resource_handler, &mut sink, parser)
            .or_else(ignore_broken_pipe)?;
    }
    if !render_options.margin {
        writeln!(sink).or_else(ignore_broken_pipe)?;
    }
    sink.flush().or_else(ignore_broken_pipe)?;
    Ok(())
}

fn markdown_input(input: &str, options: RenderOptions) -> Cow<'_, str> {
    let (body, frontmatter) = pulldown_cmark_mdcat::split_frontmatter(input);
    let body = if options.frontmatter {
        frontmatter
            .and_then(|(format, raw)| pulldown_cmark_mdcat::frontmatter_table_markdown(format, raw))
            .map_or(Cow::Borrowed(body), |table| {
                format!("{table}\n{body}").into()
            })
    } else {
        Cow::Borrowed(body)
    };
    if let Some(width) = options.tabs {
        if let Cow::Owned(expanded) = expand_tabs(&body, width) {
            return Cow::Owned(expanded);
        }
    }
    body
}

fn markdown_events<'a>(
    filename: &str,
    input: &'a str,
    render_options: RenderOptions,
) -> Box<dyn Iterator<Item = pulldown_cmark::Event<'a>> + 'a> {
    let options = markdown_options(render_options.smart_punctuation);
    let toc_events = if render_options.toc {
        let file_ref = if resources::web_url(filename).is_some() {
            Some(filename)
        } else {
            (filename != "-")
                .then(|| Path::new(filename).file_name()?.to_str())
                .flatten()
        };
        toc::build_toc_events(input, options, file_ref)
    } else {
        Vec::new()
    };
    let parser = toc_events
        .into_iter()
        .chain(Parser::new_ext(input, options));
    if render_options.emoji {
        Box::new(substitute_emoji(parser))
    } else {
        Box::new(parser)
    }
}

/// Create the resource handler for mdcat.
pub fn create_resource_handler(access: ResourceAccess) -> Result<DispatchingResourceHandler> {
    let mut resource_handlers: Vec<Box<dyn ResourceUrlHandler>> = vec![Box::new(
        FileResourceHandler::new(DEFAULT_RESOURCE_READ_LIMIT),
    )];
    if let ResourceAccess::Remote = access {
        let user_agent = concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"));
        event!(
            target: "mdcat::main",
            Level::DEBUG,
            "Remote resource access permitted, creating HTTP client with user agent {}",
            user_agent
        );
        let client = CurlResourceHandler::create(DEFAULT_RESOURCE_READ_LIMIT, user_agent)
            .with_context(|| "Failed to build HTTP client".to_string())?;
        resource_handlers.push(Box::new(client));
    }
    Ok(DispatchingResourceHandler::new(resource_handlers))
}

#[cfg(test)]
mod image_tests {
    use super::*;
    use pulldown_cmark_mdcat::terminal::PixelSize;

    #[test]
    fn direct_images_fit_half_terminal_width_and_height() {
        let bounds = direct_image_size(pulldown_cmark_mdcat::TerminalSize {
            columns: 100,
            rows: 40,
            pixels: Some(PixelSize { x: 1000, y: 800 }),
            cell: Some(PixelSize { x: 10, y: 20 }),
        });
        let pixels = bounds.pixels.unwrap();
        assert_eq!(
            (bounds.columns, bounds.rows, pixels.x, pixels.y),
            (50, 20, 500, 400)
        );
        for (width, height, expected) in [
            (1200, 300, (500, 125)),
            (300, 1200, (100, 400)),
            (50, 30, (50, 30)),
        ] {
            let resized = fit_direct_image(
                image::DynamicImage::new_rgba8(width, height),
                pixels.x,
                pixels.y,
            );
            assert_eq!((resized.width(), resized.height()), expected);
        }
    }
}
