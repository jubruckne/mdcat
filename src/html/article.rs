//! Conservative article detection for downloaded pages. Listing pages and
//! local documents should keep their navigation and full contents.
use htmd::node::Node;

fn landmark(node: &Node<'_>, name: &str) -> bool {
    node.tag_name() == Some(name) || node.attr("role").as_deref() == Some(name)
}

/// Skip page controls, but keep article headers, bylines, footnotes and
/// captions (including figures in an aside).
pub(super) fn noise(node: &Node<'_>) -> bool {
    if matches!(
        node.tag_name(),
        Some("nav" | "footer" | "form" | "button" | "dialog")
    ) || matches!(
        node.attr("role").as_deref(),
        Some("navigation" | "complementary" | "dialog" | "toolbar")
    ) || node.attr("aria-hidden").as_deref() == Some("true")
        || node.attr("hidden").is_some()
    {
        return true;
    }
    if node.tag_name() == Some("aside") && node.find(|n| n.tag_name() == Some("figure")).is_none() {
        return true;
    }
    ["id", "class"].iter().any(|attr| {
        node.attr(attr).is_some_and(|s| {
            s.split_ascii_whitespace().any(|word| {
                matches!(
                    word,
                    "sr-only" | "screen-reader-text" | "visually-hidden" | "hide-on-print"
                ) || word.split(['-', '_']).any(|part| {
                    matches!(
                        part,
                        "newsletter"
                            | "sidebar"
                            | "related"
                            | "social"
                            | "share"
                            | "sharing"
                            | "comments"
                            | "actions"
                            | "advertisement"
                            | "toolbar"
                            | "footer"
                            | "kicker"
                    )
                })
            })
        })
    })
}

// Count substantive paragraphs, excluding link-only teasers and controls.
// Track common containers along the heading's ancestry, so a story split
// across multiple sibling sections stays together.
pub(super) fn select<'a>(root: &Node<'a>) -> Option<Node<'a>> {
    let main = root
        .find(|n| landmark(n, "main"))
        .unwrap_or_else(|| root.clone());
    let heading = main.find(|n| n.tag_name() == Some("h1") && !noise(n))?;
    let ancestors: Vec<_> = std::iter::successors(heading.parent(), Node::parent)
        .take(256)
        .filter(|n| {
            matches!(
                n.tag_name(),
                Some("div" | "main" | "article" | "section" | "body")
            )
        })
        .collect();
    let declared_article = root
        .find(|n| {
            n.tag_name() == Some("meta")
                && n.attr("property").as_deref() == Some("og:type")
                && n.attr("content").as_deref() == Some("article")
        })
        .is_some();
    if !declared_article
        && !ancestors
            .iter()
            .any(|n| landmark(n, "main") || landmark(n, "article"))
    {
        return None;
    }
    // A heading above a collection of story cards is a section title.
    if !declared_article && !ancestors.iter().any(|n| landmark(n, "article")) {
        let mut stories = 0;
        if main
            .find(|n| {
                if landmark(n, "article") {
                    stories += 1;
                }
                stories > 1
            })
            .is_some()
        {
            return None;
        }
    }
    let mut paragraphs = vec![0usize; ancestors.len()];
    let mut total = 0;
    main.find(|node| {
        if node.tag_name() != Some("p") || noise(node) {
            return false;
        }
        let mut length = 0;
        node.find(|child| {
            if let Some(text) = child.text() {
                if child.parent().is_none_or(|p| p.tag_name() != Some("a")) {
                    length += text.trim().chars().count();
                }
            }
            length >= 80
        });
        if length < 80 {
            return false;
        }
        let mut common = None;
        for parent in std::iter::successors(node.parent(), Node::parent).take(256) {
            if noise(&parent) {
                return false;
            }
            if let Some(i) = ancestors.iter().position(|a| a == &parent) {
                common = Some(i);
                break;
            }
        }
        total += 1;
        if let Some(i) = common {
            for count in &mut paragraphs[i..] {
                *count += 1;
            }
        }
        false
    });
    let minimum = if declared_article || ancestors.iter().any(|n| landmark(n, "article")) {
        2
    } else {
        5
    };
    ancestors
        .into_iter()
        .zip(paragraphs)
        .find(|(node, count)| {
            *count >= minimum
                && *count * 5 >= total * 4
                && (declared_article || node.tag_name() != Some("body"))
        })
        .map(|(node, _)| node)
}
