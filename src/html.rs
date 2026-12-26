//! Static HTML reader for direct output and browse mode.
use std::{borrow::Cow, io, path::Path};

mod article;
mod css;
mod media;

use htmd::element_handler::{Element, Handlers};
use pulldown_cmark_mdcat::expand_tabs;

use crate::RenderOptions;

/// Whether the file should open in the HTML reader.
pub fn is_html_path(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm"))
}

/// Convert static HTML content to the Markdown used by both terminal renderers.
pub fn html_input(path: &Path, source: &str, options: RenderOptions) -> io::Result<String> {
    convert(Some(path), None, source, options).map(|(body, _)| body)
}

/// Display mode for a page with a detected article.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ArticleView {
    /// Display only the article.
    Article,
    /// Keep the surrounding page controls and navigation.
    Full,
}

/// Convert downloaded HTML, optionally focusing on its main article.
pub fn web_input(
    assets: &mut crate::resources::WebAssets,
    source: &str,
    options: RenderOptions,
) -> io::Result<(String, Option<ArticleView>)> {
    let (mut body, view) = convert(None, Some(assets), source, options)?;
    // Character references in the HTML may decode to terminal control characters.
    body.retain(|c| !c.is_control() || matches!(c, '\n' | '\t'));
    Ok((body, view))
}

fn convert(
    path: Option<&Path>,
    web: Option<&mut crate::resources::WebAssets>,
    source: &str,
    options: RenderOptions,
) -> io::Result<(String, Option<ArticleView>)> {
    let converter = htmd::HtmlToMarkdown::builder()
        .options(htmd::options::Options {
            bare_pre_as_code_block: true,
            nesting_depth_limit: htmd::options::NestingDepthLimit::Error(256),
            ..Default::default()
        })
        .scripting_enabled(false)
        .skip_tags(vec!["head", "script", "style", "template"])
        .add_handler(
            vec!["mdcat-row"],
            |handlers: &dyn Handlers, element: &Element| {
                let text = handlers.walk_children_content(element.node, element.context);
                let text = text.trim();
                Some(
                    if text.is_empty() {
                        "\n".to_owned()
                    } else {
                        format!("{text}  \n")
                    }
                    .into(),
                )
            },
        )
        .add_handler(vec!["img"], |handlers: &dyn Handlers, element: &Element| {
            // Decorative images should not generate empty link references.
            if element.node.attr("alt").as_deref() == Some("")
                && !element
                    .node
                    .parent()
                    .is_some_and(|node| node.tag_name() == Some("a"))
            {
                return None;
            }
            handlers.fallback(element)
        })
        .add_handler(
            vec!["mdcat-run"],
            |handlers: &dyn Handlers, element: &Element| {
                let text = handlers.walk_children_content(element.node, element.context);
                let Some(style) = element
                    .node
                    .attr("data-s")
                    .filter(|s| s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit()))
                else {
                    return Some(text.into());
                };
                Some(format!(r#"<mdcat-s v="{style}">{text}</mdcat-s>"#).into())
            },
        )
        .add_handler(vec!["kbd"], |handlers: &dyn Handlers, element: &Element| {
            let keys = handlers.walk_children_content(element.node, element.context);
            Some(format!("⟦{keys}⟧").into())
        })
        .build();
    let tree = converter.html_to_tree(source)?;
    let root = tree.root();
    let article = web.as_ref().and_then(|_| article::select(&root));
    let view = article.as_ref().map(|_| {
        if options.full_page {
            ArticleView::Full
        } else {
            ArticleView::Article
        }
    });
    let html = css::apply(
        &root,
        path,
        web,
        article.as_ref().filter(|_| !options.full_page),
    )?;
    let mut body = converter.convert(html.as_str())?;
    if let Some(width) = options.tabs {
        if let Cow::Owned(expanded) = expand_tabs(&body, width) {
            body = expanded;
        }
    }
    Ok((body, view))
}

#[cfg(test)]
mod reader_tests {
    use super::*;
    use crate::resources::WebAssets;

    #[test]
    fn article_keeps_mobile_figures_and_captions() {
        let mut assets = WebAssets::new("https://example.org/news/".parse().unwrap());
        let para = "Some substantial prose. ".repeat(5);
        let source = format!(
            r#"<style>@media (max-width:34rem){{.s\:hidden{{display:none}}}}</style>
            <nav>Menu</nav><main><article><h1>Headline</h1>
            <p>{para}</p><div class="social-share">Share</div><figure>
            <img class="s:hidden" src="wide.svg">
            <picture><source media="(max-width: 600px)" srcset="small.svg 400w, mobile.svg 800w">
            <img src="fallback.svg"></picture><figcaption>Credit</figcaption></figure>
            <p>{para}</p><img src="https://elsewhere.invalid/track" alt="External">
            </article></main>"#
        );
        let (body, mode) = web_input(&mut assets, &source, RenderOptions::default()).unwrap();
        assert_eq!(mode, Some(ArticleView::Article));
        for expected in [
            "Headline",
            "Credit",
            "https://example.org/news/mobile.svg",
            "External",
        ] {
            assert!(body.contains(expected), "{expected} missing in {body}");
        }
        for hidden in [
            "Menu",
            "Share",
            "wide.svg",
            "fallback.svg",
            "elsewhere.invalid",
        ] {
            assert!(!body.contains(hidden), "{hidden} in {body}");
        }
        let (full, mode) = web_input(
            &mut assets,
            &source,
            RenderOptions {
                full_page: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(mode, Some(ArticleView::Full));
        assert!(full.contains("Menu") && full.contains("Share"));
    }

    #[test]
    fn list_of_links_keeps_navigation() {
        let mut assets = WebAssets::new("https://example.org/".parse().unwrap());
        let links = format!(
            "<p><a href='/story'>{}</a></p>",
            "Long story title ".repeat(8)
        )
        .repeat(10);
        let (body, mode) = web_input(
            &mut assets,
            &format!("<nav>Menu</nav><main><h1>News</h1>{links}</main>"),
            Default::default(),
        )
        .unwrap();
        assert_eq!(mode, None);
        assert!(body.contains("Menu"));
    }
}
