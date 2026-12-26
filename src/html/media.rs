//! Select screen rules and picture sources for a narrow reading column.
use cssparser::{Parser, Token};

const VIEWPORT: f32 = 390.0;

pub(super) fn matches(query: &str) -> bool {
    query.split(',').any(|query| {
        query.split(" and ").all(|part| {
            let part = part.trim();
            if matches!(part, "" | "screen" | "only screen" | "all") {
                return true;
            }
            let Some((name, value)) = part
                .strip_prefix('(')
                .and_then(|s| s.strip_suffix(')'))
                .and_then(|s| s.split_once(':'))
            else {
                return false;
            };
            let value = value.trim();
            let length = |unit: &str| value.strip_suffix(unit)?.trim().parse::<f32>().ok();
            let Some(width) =
                length("px").or_else(|| length("rem").or_else(|| length("em")).map(|n| n * 16.0))
            else {
                return false;
            };
            match name.trim() {
                "min-width" => VIEWPORT >= width,
                "max-width" => VIEWPORT <= width,
                _ => false,
            }
        })
    })
}

// Use CSS token boundaries so braces in quoted values and URLs don't end a
// rule. Keep only declarations the terminal can use before matching selectors.
pub(super) fn screen_rules(css: &str) -> String {
    fn rules(input: &mut Parser<'_>, out: &mut String, depth: usize) {
        while !input.is_exhausted() {
            input.skip_whitespace();
            let start = input.position();
            loop {
                match input.next_including_whitespace_and_comments() {
                    Ok(Token::Semicolon) => break,
                    Ok(Token::CurlyBracketBlock) => {
                        let mut head = input.slice_from(start).trim_end_matches('{').trim();
                        while let Some((_, rest)) =
                            head.strip_prefix("/*").and_then(|s| s.split_once("*/"))
                        {
                            head = rest.trim_start();
                        }
                        let _: Result<(), cssparser::ParseError<()>> =
                            input.parse_nested_block(|block| {
                                if let Some(media) = head.strip_prefix("@media") {
                                    if depth < 8 && matches(media) {
                                        rules(block, out, depth + 1);
                                    }
                                } else if !head.starts_with('@') {
                                    let start = block.position();
                                    while block.next_including_whitespace_and_comments().is_ok() {}
                                    let body = block.slice_from(start);
                                    if [
                                        "color",
                                        "background",
                                        "font",
                                        "display",
                                        "visibility",
                                        "opacity",
                                        "text-transform",
                                        "text-decoration",
                                        "box-shadow",
                                        "--",
                                    ]
                                    .iter()
                                    .any(|key| body.contains(key))
                                    {
                                        out.push_str(head);
                                        out.push('{');
                                        out.push_str(body);
                                        out.push_str("}\n");
                                    }
                                }
                                Ok(())
                            });
                        break;
                    }
                    Ok(_) => {}
                    Err(_) => return,
                }
            }
        }
    }
    let mut out = String::new();
    rules(&mut Parser::new(css), &mut out, 0);
    out.replace(r"\:", "-mdcat-colon-")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mobile_width_and_nested_blocks() {
        let css = screen_rules(
            r#"@media (min-width:40em){.wide{display:none}}
            /* mobile */ @media screen and (max-width: 34rem){.s\:hidden{display:none}}
            @media print {p{color:red}} a{color:green}"#,
        );
        assert!(css.contains(".s-mdcat-colon-hidden{display:none}"), "{css}");
        assert!(css.contains("green"));
        assert!(!css.contains("wide") && !css.contains("red"));
    }
}
