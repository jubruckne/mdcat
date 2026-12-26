// Copyright 2018-2020 Sebastian Wiesner <sebastian@swsnr.de>

// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at http://mozilla.org/MPL/2.0/.

use std::{cell::RefCell, time::Duration};

use curl::easy::{Easy2, Handler, WriteError};
use mime::Mime;
use pulldown_cmark_mdcat::{
    resources::{filter_schemes, MimeData},
    ResourceUrlHandler,
};
use tracing::{event, instrument, Level};
use url::Url;

/// Handle curl data by writing into a buffer.
#[derive(Debug, Clone, Default)]
pub struct CollectBuffer {
    read_limit: u64,
    buffer: Vec<u8>,
}

impl Handler for CollectBuffer {
    fn write(&mut self, data: &[u8]) -> Result<usize, WriteError> {
        if self.read_limit < (self.buffer.len() + data.len()).try_into().unwrap() {
            // Do not handle data and tell curl that we didn't handle it;
            // this will make curl fail with a write error
            Ok(0)
        } else {
            self.buffer.extend_from_slice(data);
            Ok(data.len())
        }
    }
}

/// A [`curl`]-based resource handler for `pulldown-cmark-mdcat`.
pub struct CurlResourceHandler {
    easy: RefCell<Easy2<CollectBuffer>>,
}

impl CurlResourceHandler {
    /// Create a new resource handler.
    ///
    /// `read_limit` is the maximum amount of data to be read from a resource.
    /// `useragent` is the value of the user agent header.
    pub fn create(read_limit: u64, useragent: &str) -> std::io::Result<Self> {
        let mut easy = Easy2::new(CollectBuffer {
            buffer: Vec::new(),
            read_limit,
        });
        // Use somewhat aggressive timeouts to avoid blocking rendering for long; we have graceful
        // fallbacks since we have to support terminals without image capabilities anyways.

        easy.timeout(Duration::from_secs(1))?;
        easy.connect_timeout(Duration::from_secs(1))?;
        easy.follow_location(true)?;
        easy.fail_on_error(true)?;
        easy.tcp_nodelay(true)?;
        easy.useragent(useragent)?;
        Ok(Self::new(easy))
    }

    /// Create a new resource handler.
    pub fn new(easy: Easy2<CollectBuffer>) -> Self {
        Self {
            easy: RefCell::new(easy),
        }
    }
}

impl ResourceUrlHandler for CurlResourceHandler {
    #[instrument(level = "debug", skip(self), fields(url = %url))]
    fn read_resource(
        &self,
        url: &Url,
    ) -> std::io::Result<pulldown_cmark_mdcat::resources::MimeData> {
        // See https://curl.se/docs/url-syntax.html for all schemas curl supports
        // We omit the more exotic ones :)
        filter_schemes(&["http", "https", "ftp", "ftps", "smb"], url).and_then(|url| {
            let mut easy = self.easy.borrow_mut();
            easy.url(url.as_str())?;
            easy.perform()?;

            let mime_type = easy.content_type()?.and_then(|content_type| {
                event!(
                    Level::DEBUG,
                    "Raw Content-Type of remote resource {}: {:?}",
                    &url,
                    content_type
                );
                content_type.parse::<Mime>().ok()
            });
            let data = easy.get_ref().buffer.clone();
            easy.get_mut().buffer.clear();
            Ok(MimeData { mime_type, data })
        })
    }
}

/// Parse an HTTP(S) document argument, including URLs without a filename.
pub fn web_url(value: &str) -> Option<Url> {
    let (scheme, _) = value.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http") {
        return None;
    }
    Url::parse(value).ok()
}

/// A downloaded HTML page and its final URL after redirects.
pub struct WebPage {
    /// Base for relative links.
    pub url: Url,
    /// Original HTML.
    pub source: String,
    /// Terminal reader content.
    pub input: String,
    /// Active article mode, if the page contains a story.
    pub article_view: Option<crate::ArticleView>,
    /// Same-origin resources used by the static reader.
    pub assets: WebAssets,
}

/// Fetch a page on explicit navigation.
pub fn load_page(mut url: Url, options: crate::RenderOptions) -> anyhow::Result<WebPage> {
    use anyhow::{ensure, Context};
    ensure!(
        !options.local_only,
        "Web browsing is disabled by --local or local_only"
    );
    const LIMIT: u64 = 8 * 1024 * 1024;
    let mut easy = Easy2::new(CollectBuffer {
        buffer: Vec::new(),
        read_limit: LIMIT,
    });
    easy.useragent(concat!("mdcat/", env!("CARGO_PKG_VERSION"), " (Mobile)"))?;
    let mut hints = curl::easy::List::new();
    hints.append("Sec-CH-UA-Mobile: ?1")?;
    easy.http_headers(hints)?;
    easy.accept_encoding("")?;
    easy.connect_timeout(Duration::from_secs(5))?;
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    // Inspect each redirect before letting curl request the new scheme.
    for _ in 0..=8 {
        ensure!(
            matches!(url.scheme(), "http" | "https"),
            "Expected an HTTP(S) URL"
        );
        ensure!(
            url.username().is_empty() && url.password().is_none(),
            "URLs with credentials are unsupported"
        );
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        ensure!(remaining.as_millis() > 0, "Web request timed out");
        easy.timeout(remaining)?;
        easy.url(url.as_str())?;
        easy.get_mut().buffer.clear();
        easy.perform()
            .with_context(|| format!("Could not fetch {url} (8 MiB page limit)"))?;
        let status = easy.response_code()?;
        if (300..400).contains(&status) {
            url = Url::parse(
                easy.redirect_url()?
                    .context("Redirect without a destination")?,
            )?;
            continue;
        }
        ensure!((200..300).contains(&status), "HTTP {status} for {url}");
        let content_type = easy
            .content_type()?
            .unwrap_or("text/html")
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        ensure!(
            content_type.eq_ignore_ascii_case("text/html")
                || content_type.eq_ignore_ascii_case("application/xhtml+xml"),
            "Expected HTML, received {content_type} from {url}"
        );
        let source = String::from_utf8_lossy(&easy.get_ref().buffer).into_owned();
        let mut assets = WebAssets::new(url.clone());
        let (input, article_view) = crate::html::web_input(&mut assets, &source, options)?;
        return Ok(WebPage {
            url,
            source,
            input,
            article_view,
            assets,
        });
    }
    anyhow::bail!("Too many redirects while opening {url}")
}

/// Bounded, same-origin page resources. Never forward cookies, credentials
/// or redirects when loading an automatically discovered subresource.
pub struct WebAssets {
    /// Final page URL after navigation.
    pub page: Url,
    styles: std::collections::HashMap<Url, String>,
    deadline: std::time::Instant,
    images: std::cell::Cell<usize>,
}

impl WebAssets {
    /// Start an empty cache for a single page.
    pub fn new(page: Url) -> Self {
        Self {
            page,
            styles: Default::default(),
            deadline: std::time::Instant::now() + Duration::from_secs(3),
            images: std::cell::Cell::new(0),
        }
    }

    pub(crate) fn stylesheet(&mut self, url: Url) -> Option<&str> {
        if self.styles.contains_key(&url) {
            return self.styles.get(&url).map(String::as_str);
        }
        let remaining = self
            .deadline
            .saturating_duration_since(std::time::Instant::now());
        if self.styles.len() >= 6 || remaining.as_millis() == 0 || !same_origin(&self.page, &url) {
            return None;
        }
        let text = fetch_asset(&url, 512 * 1024, remaining)
            .ok()
            .filter(|data| {
                data.mime_type
                    .as_ref()
                    .is_some_and(|m| m.essence_str() == "text/css")
            })
            .and_then(|data| String::from_utf8(data.data).ok())
            .unwrap_or_default();
        Some(self.styles.entry(url).or_insert(text))
    }
}

/// Whether an embedded resource may be fetched automatically.
pub fn same_origin(page: &Url, url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
        && page.origin() == url.origin()
        && url.username().is_empty()
        && url.password().is_none()
}

fn fetch_asset(url: &Url, limit: u64, timeout: Duration) -> std::io::Result<MimeData> {
    let mut easy = Easy2::new(CollectBuffer {
        buffer: Vec::new(),
        read_limit: limit,
    });
    easy.url(url.as_str())?;
    easy.timeout(timeout)?;
    easy.accept_encoding("")?;
    easy.useragent(concat!("mdcat/", env!("CARGO_PKG_VERSION"), " (Mobile)"))?;
    easy.perform()?;
    if easy.response_code()? != 200 {
        return Err(std::io::Error::other("Asset unavailable"));
    }
    let mime_type = easy.content_type()?.and_then(|s| s.parse().ok());
    Ok(MimeData {
        mime_type,
        data: std::mem::take(&mut easy.get_mut().buffer),
    })
}

/// Fetch a bounded image for the current page. SVGs must be parsed using
/// SvgImage::from_web_data so they cannot reference local files.
pub fn web_image(page: &Url, url: &Url) -> std::io::Result<MimeData> {
    if !same_origin(page, url) {
        return Err(std::io::Error::other("Image origin differs from page"));
    }
    let data = fetch_asset(url, 6 * 1024 * 1024, Duration::from_secs(5))?;
    if !data
        .mime_type
        .as_ref()
        .is_some_and(|mime| mime.type_() == mime::IMAGE)
    {
        return Err(std::io::Error::other("Expected an image"));
    }
    Ok(data)
}

impl ResourceUrlHandler for WebAssets {
    fn read_resource(&self, url: &Url) -> std::io::Result<MimeData> {
        if self.images.get() >= 16 {
            return Err(std::io::Error::other("Page image limit"));
        }
        self.images.set(self.images.get() + 1);
        let resource = web_image(&self.page, url)?;
        if resource
            .mime_type
            .as_ref()
            .is_some_and(|mime| mime.essence_str() == "image/svg+xml")
        {
            use pulldown_cmark_mdcat::{resources::SvgImage, terminal::PixelSize};
            let svg = SvgImage::from_web_data(&resource.data)?;
            let (w, h) = svg.dimensions();
            let scale = (1440.0 / w).min(1080.0 / h);
            let image = svg
                .render_region(
                    scale,
                    PixelSize { x: 0, y: 0 },
                    PixelSize {
                        x: (w * scale).ceil() as u32,
                        y: (h * scale).ceil() as u32,
                    },
                )
                .ok_or_else(|| std::io::Error::other("Invalid SVG dimensions"))?;
            let mut out = std::io::Cursor::new(Vec::new());
            image
                .write_to(&mut out, image::ImageFormat::Png)
                .map_err(std::io::Error::other)?;
            return Ok(MimeData {
                mime_type: Some(mime::IMAGE_PNG),
                data: out.into_inner(),
            });
        }
        Ok(resource)
    }
}
