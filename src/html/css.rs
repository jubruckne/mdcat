//! Apply a small, static CSS cascade before converting HTML to Markdown.
use htmd::node::Node;
use simplecss::{AttributeOperator, DeclarationTokenizer, Element, PseudoClass, StyleSheet};
use std::collections::HashMap;
use std::fmt::Write;
use std::io::{self, Read};
use std::path::Path;
use svgtypes::Color;

struct Tag<'a>(Node<'a>);

impl Element for Tag<'_> {
    fn parent_element(&self) -> Option<Self> {
        self.0.parent().filter(|n| n.tag_name().is_some()).map(Tag)
    }

    fn prev_sibling_element(&self) -> Option<Self> {
        std::iter::successors(self.0.prev_sibling(), Node::prev_sibling)
            .find(|n| n.tag_name().is_some())
            .map(Tag)
    }

    fn has_local_name(&self, name: &str) -> bool {
        self.0
            .tag_name()
            .is_some_and(|tag| tag.eq_ignore_ascii_case(name))
    }

    fn attribute_matches(&self, name: &str, op: AttributeOperator<'_>) -> bool {
        self.0.attr(name).is_some_and(|value| {
            if name == "class" && value.contains(':') {
                op.matches(&value.replace(':', "-mdcat-colon-"))
            } else {
                op.matches(&value)
            }
        })
    }

    fn pseudo_class_matches(&self, class: PseudoClass<'_>) -> bool {
        match class {
            PseudoClass::FirstChild => self.prev_sibling_element().is_none(),
            PseudoClass::Link => self.has_local_name("a") && self.0.attr("href").is_some(),
            _ => false,
        }
    }
}

// Only read regular CSS files inside the document tree. Do not fetch URLs,
// follow imports, or let a stylesheet link read arbitrary files.
fn local_sheet(directory: &Path, href: &str, remaining: usize) -> Option<String> {
    let base = url::Url::from_directory_path(directory).ok()?;
    let url = base.join(href).ok()?;
    if url.host().is_some() || !url.as_str().starts_with(base.as_str()) {
        return None;
    }
    let path = url.to_file_path().ok()?.canonicalize().ok()?;
    if !path.starts_with(directory)
        || !path.extension()?.eq_ignore_ascii_case("css")
        || !path.is_file()
    {
        return None;
    }
    let mut css = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(remaining as u64 + 1)
        .read_to_string(&mut css)
        .ok()?;
    (css.len() <= remaining).then_some(css)
}

fn collect(
    root: &Node<'_>,
    path: Option<&Path>,
    mut assets: Option<&mut crate::resources::WebAssets>,
    base: Option<&url::Url>,
) -> String {
    let mut css = String::new();
    let mut remaining = 2 * 1024 * 1024;
    let mut links = 32;
    let directory = path
        .and_then(Path::parent)
        .and_then(|d| d.join(".").canonicalize().ok());
    root.find(|node| {
        if node.attr("disabled").is_some()
            || node
                .attr("media")
                .is_some_and(|m| !super::media::matches(&m))
        {
            return false;
        }
        match node.tag_name() {
            Some("style") => {
                for child in node.children().iter() {
                    if let Some(text) = child.text() {
                        css.push_str(&text);
                    }
                }
                css.push('\n');
            }
            Some("link")
                if links > 0
                    && node
                        .attr("rel")
                        .is_some_and(|r| r.eq_ignore_ascii_case("stylesheet")) =>
            {
                links -= 1;
                if let (Some(cache), Some(base), Some(href)) =
                    (assets.as_deref_mut(), base, node.attr("href"))
                {
                    if let Some(text) = base.join(&href).ok().and_then(|url| cache.stylesheet(url))
                    {
                        css.push_str(text);
                        css.push('\n');
                    }
                } else if let (Some(dir), Some(href)) = (&directory, node.attr("href")) {
                    if let Some(text) = local_sheet(dir, &href, remaining) {
                        remaining -= text.len();
                        css.push_str(&text);
                        css.push('\n');
                    }
                }
            }
            _ => {}
        }
        false
    });
    // SimpleCSS handles CSS 2 identifiers. Give custom properties a valid
    // identifier prefix, and match the HTML root for :root declarations.
    if assets.is_some() {
        css = super::media::screen_rules(&css);
    }
    normalize(&css)
}

fn normalize(css: &str) -> String {
    // Limit substitution to declaration names and var() references so that
    // selectors such as .button--primary still match their original classes.
    static PROPERTY: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?m)(^|[;{]|var\()([ \t\r\n]*)--").unwrap()
    });
    PROPERTY
        .replace_all(css, "${1}${2}mdcat-var-")
        .replace(":root", "html")
}

#[derive(Clone, Default)]
struct Style {
    fg: Option<Color>,
    bg: Option<Color>,
    bold: bool,
    italic: bool,
    underline: bool,
    strike: bool,
    dim: bool,
    transform: Option<bool>,
    vars: std::sync::Arc<HashMap<String, String>>,
}

impl Style {
    fn cascade(&self, node: &Node<'_>, sheet: &StyleSheet<'_>) -> Option<Self> {
        let tag = Tag(node.clone());
        let inline = node
            .attr("style")
            .map(|s| normalize(&s))
            .unwrap_or_default();
        let mut declarations: Vec<_> = sheet
            .rules
            .iter()
            .filter(|rule| rule.selector.matches(&tag))
            .flat_map(|rule| rule.declarations.iter().copied())
            .chain(DeclarationTokenizer::from(inline.as_str()))
            .collect();
        // Rules are already sorted by specificity, with inline styles last.
        declarations.sort_by_key(|d| d.important);
        let mut result = self.clone();
        let mut hidden = false;
        let mut invisible = false;
        let mut transparent = false;
        for d in &declarations {
            if d.name.starts_with("mdcat-var-") {
                std::sync::Arc::make_mut(&mut result.vars)
                    .insert(d.name.into(), d.value.trim().into());
            }
        }
        for d in declarations {
            let mut value = d.value.trim();
            for _ in 0..8 {
                let Some(var) = value.strip_prefix("var(").and_then(|v| v.strip_suffix(')')) else {
                    break;
                };
                let (name, fallback) = var.split_once(',').unwrap_or((var, ""));
                value = result
                    .vars
                    .get(name.trim())
                    .map_or(fallback.trim(), String::as_str);
            }
            if value == "inherit" {
                continue;
            }
            match d.name {
                "opacity" => {
                    if let Ok(alpha) = value.parse::<f32>() {
                        transparent = alpha <= 0.0;
                        result.dim = alpha < 0.8;
                    }
                }
                "box-shadow" if tag.has_local_name("a") && value.contains(" 1px 0") => {
                    result.underline = true
                }
                "display" => hidden = value == "none",
                "visibility" => invisible = matches!(value, "hidden" | "collapse"),
                "color" | "background-color" | "background" => {
                    if let Ok(color) = value.parse::<Color>() {
                        if color.alpha == 255 {
                            if d.name == "color" {
                                result.fg = Some(color);
                            } else {
                                result.bg = Some(color);
                            }
                        }
                    }
                }
                "font-weight" => {
                    result.bold = matches!(value, "bold" | "bolder")
                        || value.parse::<u16>().is_ok_and(|w| w >= 600)
                }
                "font-style" => result.italic = matches!(value, "italic" | "oblique"),
                "font" => {
                    result.bold = value
                        .split_whitespace()
                        .any(|w| matches!(w, "bold" | "600" | "700" | "800" | "900"));
                    result.italic = value
                        .split_whitespace()
                        .any(|w| matches!(w, "italic" | "oblique"));
                }
                "text-decoration" | "text-decoration-line" => {
                    result.underline = value.contains("underline");
                    result.strike = value.contains("line-through");
                }
                "text-transform" => {
                    result.transform = match value {
                        "uppercase" => Some(true),
                        "lowercase" => Some(false),
                        _ => None,
                    }
                }
                _ => {}
            }
        }
        (!hidden && !invisible && !transparent).then_some(result)
    }

    fn write_text(&self, text: &str, out: &mut String) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            out.push_str(text);
            return;
        }
        let flags = u8::from(self.bold)
            | u8::from(self.italic) << 1
            | u8::from(self.underline) << 2
            | u8::from(self.strike) << 3
            | u8::from(self.dim) << 4;
        let styled = flags != 0 || self.fg.is_some() || self.bg.is_some();
        out.push_str(&text[..text.len() - text.trim_start().len()]);
        if styled {
            let rgb = |c: Option<Color>| {
                c.map_or(0x1000000, |c| {
                    u32::from_be_bytes([0, c.red, c.green, c.blue])
                })
            };
            write!(
                out,
                r#"<mdcat-run data-s="{:07x}{:07x}{flags:02x}">"#,
                rgb(self.fg),
                rgb(self.bg)
            )
            .unwrap();
        }
        let value = match self.transform {
            Some(true) => trimmed.to_uppercase(),
            Some(false) => trimmed.to_lowercase(),
            None => trimmed.to_owned(),
        };
        out.push_str(
            &value
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;"),
        );
        if styled {
            out.push_str("</mdcat-run>");
        }
        out.push_str(&text[text.trim_end().len()..]);
    }
}

#[derive(Clone, Copy)]
struct Context<'a> {
    web: Option<&'a url::Url>,
    article: bool,
    layout: bool,
}

fn visit(
    node: &Node<'_>,
    parent: &Style,
    sheet: &StyleSheet<'_>,
    depth: usize,
    context: Context<'_>,
    out: &mut String,
) -> io::Result<()> {
    let Context {
        web,
        article,
        layout,
    } = context;
    if depth > 256 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "HTML nesting exceeds 256 levels",
        ));
    }
    if let Some(text) = node.text() {
        parent.write_text(&text, out);
        return Ok(());
    }
    let Some(tag) = node.tag_name() else {
        return Ok(());
    };
    if (article && super::article::noise(node))
        || matches!(tag, "head" | "script" | "style" | "template" | "link")
        || node.attr("hidden").is_some()
        || (tag == "dialog" && node.attr("open").is_none())
    {
        return Ok(());
    }
    let Some(mut style) = parent.cascade(node, sheet) else {
        return Ok(());
    };
    if article {
        // A white page background applied only to individual words creates
        // strips of paper on dark terminals. Use the terminal's neutral pair.
        let neutral = |c: &Color| c.red.abs_diff(c.green) < 12 && c.red.abs_diff(c.blue) < 12;
        style.fg = style.fg.filter(|c| !neutral(c));
        style.bg = style.bg.filter(|c| !neutral(c));
        if tag == "a" {
            style.underline = true;
        }
        if tag == "figcaption" {
            style.italic = true;
        }
        if node
            .attr("class")
            .is_some_and(|s| s.split_whitespace().any(|c| c == "attribution"))
        {
            style.dim = true;
        }
    }
    if matches!(tag, "pre" | "code" | "textarea" | "svg" | "math") {
        out.push_str(&node.html());
        return Ok(());
    }
    if matches!(tag, "button" | "canvas") {
        if let Some(label) = node.attr("aria-label") {
            let wrapper = if tag == "canvas" { "p" } else { "span" };
            write!(out, " <{wrapper}>").unwrap();
            style.write_text(&label, out);
            write!(out, "</{wrapper}> ").unwrap();
            return Ok(());
        }
    }
    // Nested HTML tables are commonly used to lay out entire sites. Preserve
    // their row order without forcing the page into a grid of wrapped cells.
    let layout = layout
        || (tag == "table"
            && (node.attr("role").as_deref() == Some("presentation")
                || node
                    .find(|n| n.tag_name() == Some("table") && n != node)
                    .is_some()));
    let (open, close) = match tag {
        "table" | "tbody" | "thead" | "tfoot" if layout => ("<div>".into(), "</div>".into()),
        "tr" if layout => ("<mdcat-row>".into(), "</mdcat-row>".into()),
        "center" if layout => (" ".into(), " ".into()),
        "td" | "th" if layout => (" ".into(), " ".into()),
        "img" if web.is_some() => {
            if !layout && node.parent().is_none_or(|p| p.tag_name() != Some("a")) {
                if let Some(url) = web.and_then(|base| image_url(node, base)) {
                    let escape = |s: &str| {
                        s.replace('&', "&amp;")
                            .replace('"', "&quot;")
                            .replace('<', "&lt;")
                    };
                    let alt = node.attr("alt");
                    let label = alt
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Figure");
                    write!(
                        out,
                        r#"<div><img src="{}" alt="{}"></div>"#,
                        escape(url.as_str()),
                        escape(label)
                    )
                    .unwrap();
                    return Ok(());
                }
            }
            if let Some(alt) = node.attr("alt") {
                style.write_text(&alt, out);
            }
            return Ok(());
        }
        "a" if web.is_some() => {
            let Some(target) = node
                .attr("href")
                .and_then(|href| web?.join(&href).ok())
                .filter(|url| matches!(url.scheme(), "http" | "https"))
            else {
                for child in node.children().iter() {
                    visit(
                        &child,
                        &style,
                        sheet,
                        depth + 1,
                        Context { layout, ..context },
                        out,
                    )?;
                }
                return Ok(());
            };
            if node
                .find(|n| {
                    n.text().is_some_and(|s| !s.trim().is_empty())
                        || n.attr("alt").is_some_and(|s| !s.is_empty())
                })
                .is_none()
            {
                return Ok(());
            }
            (
                format!(
                    r#"<a href="{}">"#,
                    target.as_str().replace('&', "&amp;").replace('"', "&quot;")
                ),
                if layout
                    && node
                        .next_sibling()
                        .is_some_and(|n| n.tag_name() == Some("a"))
                {
                    "</a> ".into()
                } else {
                    "</a>".into()
                },
            )
        }
        _ => (
            node.opening_tag().unwrap_or_default(),
            node.closing_tag().unwrap_or_default(),
        ),
    };
    out.push_str(&open);
    for child in node.children().iter() {
        visit(
            &child,
            &style,
            sheet,
            depth + 1,
            Context { layout, ..context },
            out,
        )?;
    }
    out.push_str(&close);
    Ok(())
}

fn image_url(node: &Node<'_>, base: &url::Url) -> Option<url::Url> {
    if ["width", "height"].iter().any(|name| {
        node.attr(name)
            .is_some_and(|s| s.parse::<u32>().is_ok_and(|n| n <= 24))
    }) {
        return None;
    }
    let picture = node.parent().filter(|n| n.tag_name() == Some("picture"));
    let source = picture.as_ref().and_then(|p| {
        p.find(|n| {
            n.tag_name() == Some("source")
                && n.attr("media").is_none_or(|m| super::media::matches(&m))
                && n.attr("srcset").is_some()
        })
    });
    let candidates = source.as_ref().unwrap_or(node).attr("srcset");
    let best = candidates.as_deref().and_then(|list| {
        list.split(',')
            .filter_map(|entry| {
                let mut fields = entry.split_whitespace();
                let uri = fields.next()?;
                let width = fields
                    .next()
                    .and_then(|s| s.strip_suffix('w'))
                    .and_then(|s| s.parse::<u32>().ok())
                    .unwrap_or(780);
                Some((width.abs_diff(780), uri))
            })
            .min_by_key(|(delta, _)| *delta)
            .map(|(_, uri)| uri)
    });
    let src = node.attr("data-src").or_else(|| node.attr("src"));
    let url = base.join(best.or(src.as_deref())?).ok()?;
    crate::resources::same_origin(base, &url).then_some(url)
}

pub(super) fn apply(
    root: &Node<'_>,
    path: Option<&Path>,
    assets: Option<&mut crate::resources::WebAssets>,
    article: Option<&Node<'_>>,
) -> io::Result<String> {
    let page = assets.as_ref().map(|a| a.page.clone());
    let web = page.as_ref();
    let base = web.and_then(|url| {
        let element =
            root.find(|node| node.tag_name() == Some("base") && node.attr("href").is_some())?;
        let href = element.attr("href")?;
        url.join(&href)
            .ok()
            .filter(|u| matches!(u.scheme(), "http" | "https"))
    });
    let web = base.as_ref().or(web);
    let css = collect(root, path, assets, web);
    let sheet = StyleSheet::parse(&css);
    let mut out = String::new();
    let context = Context {
        web,
        article: article.is_some(),
        layout: false,
    };
    if let Some(article) = article {
        visit(article, &Style::default(), &sheet, 0, context, &mut out)?;
    } else {
        for child in root.children().iter() {
            visit(&child, &Style::default(), &sheet, 0, context, &mut out)?;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stylesheet_paths_are_confined_to_the_document_directory() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let dir = root.join("docs");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(root.join("other.css"), "outside").unwrap();
        std::fs::write(dir.join("my style.css"), "inside").unwrap();
        assert_eq!(
            local_sheet(&dir, "my%20style.css?v=1", 6).as_deref(),
            Some("inside")
        );
        assert!(local_sheet(&dir, "my%20style.css", 5).is_none());
        for href in [
            "../other.css",
            "https://example.com/a.css",
            "file:///etc/other.css",
        ] {
            assert!(local_sheet(&dir, href, 100).is_none());
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("other.css"), dir.join("link.css")).unwrap();
            assert!(local_sheet(&dir, "link.css", 100).is_none());
        }
    }
}
