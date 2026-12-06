// Copyright Mouhieddine Sabir <me@mouhieddine.dev>

// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at http://mozilla.org/MPL/2.0/.

use anstyle::Style;
use merman::ascii::AsciiRenderOptions;
use merman::svg::SvgPipeline;
use merman::theme::{Appearance, Color, ThemeCompiler, ThemeSelection};
use merman::{MermaidConfig, Renderer};
use serde_json::json;

use crate::resources::svg::render_svg_to_png_scaled;
use crate::terminal::TerminalSize;
use crate::theme::MermaidPalette;

use super::math::{png_dimensions, style_to_ratex_color};

pub(crate) struct MermaidImage {
    pub png: Vec<u8>,
    pub width_columns: u16,
    pub height_rows: u16,
}

/// Default raster upscale for diagram types not listed in [`raster_scale_for`].
///
/// The *only* size knob, deliberately: Mermaid diagram types are wildly inconsistent in how (or
/// whether) they read font-size config, so per-type config/CSS tuning turns into whack-a-mole. A
/// flat raster upscale leaves a diagram's own internal proportions alone and just makes the
/// whole image bigger, uniformly. Per-type overrides below exist only because a single scale
/// can't satisfy diagram types that need to move in opposite directions (e.g. class wants
/// bigger, mindmap wants smaller) — see the `project-mermaid-diagram-sizing` memory for the
/// visual-feedback history behind these specific numbers.
const MERMAID_RASTER_SCALE_DEFAULT: f32 = 1.3;

/// Mermaid's own implicit default `themeVariables.fontSize`.
///
/// Diagram types we don't otherwise touch (flowchart, sequence, ...) get this size unless
/// something above them in the config chain overrides it. Some diagram types read their font
/// sizes from a different, diagram-specific config namespace instead of `themeVariables.fontSize`
/// (see [`mermaid_site_config`]) and default to a smaller value there — this constant
/// is the target we bring them back up to, so every diagram type reads the same body text size.
const MERMAID_BASE_FONT_SIZE: f64 = 16.0;

/// Sniffs a Mermaid diagram's type from the first non-empty line of its source — the same
/// keyword Mermaid itself uses to detect diagram type.
fn diagram_type(input: &str) -> &str {
    let first_line = input
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    first_line
        .trim()
        .split(|c: char| c.is_whitespace())
        .next()
        .unwrap_or("")
}

/// Picks a raster scale for a diagram type (see [`diagram_type`]).
fn raster_scale_for(diagram_type: &str) -> f32 {
    match diagram_type {
        // Renders visibly smaller than other types even at the default scale.
        "classDiagram" => 1.6,
        "stateDiagram" | "stateDiagram-v2" => 1.55,
        "mindmap" => 1.5,
        "gitGraph" => 1.95,
        _ => MERMAID_RASTER_SCALE_DEFAULT,
    }
}

/// Convert a style's foreground color to a `#rrggbb` CSS color.
fn style_to_css_hex(style: &Style) -> String {
    let color = style_to_ratex_color(style);
    format!(
        "#{:02x}{:02x}{:02x}",
        (color.r * 255.0).round().clamp(0.0, 255.0) as u8,
        (color.g * 255.0).round().clamp(0.0, 255.0) as u8,
        (color.b * 255.0).round().clamp(0.0, 255.0) as u8,
    )
}

/// Override the smaller font defaults that Gantt and quadrant charts read from their own config.
fn mermaid_site_config(diagram_type: &str) -> MermaidConfig {
    let mut config = MermaidConfig::default();
    match diagram_type {
        "gantt" => config.set_value(
            "gantt",
            json!({
                "fontSize": MERMAID_BASE_FONT_SIZE,
                "sectionFontSize": MERMAID_BASE_FONT_SIZE,
            }),
        ),
        "quadrantChart" => config.set_value(
            "quadrantChart",
            json!({
                "titleFontSize": MERMAID_BASE_FONT_SIZE * 1.25,
                "xAxisLabelFontSize": MERMAID_BASE_FONT_SIZE,
                "yAxisLabelFontSize": MERMAID_BASE_FONT_SIZE,
                "quadrantLabelFontSize": MERMAID_BASE_FONT_SIZE,
                "pointLabelFontSize": MERMAID_BASE_FONT_SIZE * 0.85,
            }),
        ),
        _ => {}
    }
    config
}

struct ThemeColors {
    canvas: &'static str,
    surface: &'static str,
    container: &'static str,
    text: &'static str,
    border: &'static str,
    callout: &'static str,
    series: [&'static str; 8],
}

fn theme_colors(palette: MermaidPalette, is_dark: bool) -> ThemeColors {
    match palette {
        MermaidPalette::Generic if is_dark => ThemeColors {
            canvas: "#0f172a",
            surface: "#111827",
            container: "#1e293b",
            text: "#e5e7eb",
            border: "#475569",
            callout: "#422006",
            series: [
                "#60a5fa", "#34d399", "#f59e0b", "#c084fc", "#22d3ee", "#fb7185", "#facc15",
                "#a3e635",
            ],
        },
        MermaidPalette::Generic => ThemeColors {
            canvas: "#ffffff",
            surface: "#f8fafc",
            container: "#f1f5f9",
            text: "#0f172a",
            border: "#94a3b8",
            callout: "#fff7ed",
            series: [
                "#2563eb", "#059669", "#d97706", "#7c3aed", "#0891b2", "#be123c", "#a16207",
                "#65a30d",
            ],
        },
        MermaidPalette::OneDark => ThemeColors {
            canvas: "#282c34",
            surface: "#21252b",
            container: "#2c313a",
            text: "#abb2bf",
            border: "#3e4451",
            callout: "#3a2f1b",
            series: [
                "#61afef", "#98c379", "#e5c07b", "#c678dd", "#56b6c2", "#e06c75", "#d19a66",
                "#be5046",
            ],
        },
        MermaidPalette::GruvboxDark => ThemeColors {
            canvas: "#282828",
            surface: "#3c3836",
            container: "#3c3836",
            text: "#ebdbb2",
            border: "#665c54",
            callout: "#3c3836",
            series: [
                "#83a598", "#b8bb26", "#fabd2f", "#d3869b", "#8ec07c", "#fb4934", "#fe8019",
                "#689d6a",
            ],
        },
        MermaidPalette::GruvboxLight => ThemeColors {
            canvas: "#fbf1c7",
            surface: "#f2e5bc",
            container: "#ebdbb2",
            text: "#3c3836",
            border: "#d5c4a1",
            callout: "#f2e5bc",
            series: [
                "#458588", "#98971a", "#d79921", "#b16286", "#689d6a", "#cc241d", "#d65d0e",
                "#427b58",
            ],
        },
        MermaidPalette::AyuDark => ThemeColors {
            canvas: "#0b0e14",
            surface: "#11151c",
            container: "#1f2430",
            text: "#bfbdb6",
            border: "#343b48",
            callout: "#332a14",
            series: [
                "#59c2ff", "#aad94c", "#ffb454", "#d2a6ff", "#95e6cb", "#f07178", "#f29668",
                "#39bae6",
            ],
        },
        MermaidPalette::AyuLight => ThemeColors {
            canvas: "#fafafa",
            surface: "#f3f4f5",
            container: "#f3f4f5",
            text: "#5c6773",
            border: "#d9d7ce",
            callout: "#fff3bf",
            series: [
                "#55b4d4", "#86b300", "#ffaa33", "#a37acc", "#4cbf99", "#f07171", "#f2ae49",
                "#399ee6",
            ],
        },
    }
}

fn mermaid_theme(colors: &ThemeColors, accent: &str, is_dark: bool) -> Option<ThemeSelection> {
    let appearance = if is_dark {
        Appearance::Dark
    } else {
        Appearance::Light
    };
    let appearance_name = if is_dark { "dark" } else { "light" };
    // Mindmaps and timelines can use up to 12 colors before repeating the palette.
    let series = colors
        .series
        .iter()
        .copied()
        .cycle()
        .take(12)
        .collect::<Vec<_>>();
    let document = json!({
        "schema_version": 2,
        "default_appearance": appearance,
        "appearances": {
            (appearance_name): {
                "seed": {
                    "canvas": colors.canvas,
                    "surface": colors.surface,
                    "ink": colors.text,
                    "accent": accent,
                    "callout": colors.callout,
                },
                "roles": {
                    "surface.container": colors.container,
                    "stroke.border": colors.border,
                    "stroke.connector": accent,
                },
                "data": { "fill": series },
            },
        },
        "typography": { "base_size_px": 14 },
    });
    let theme = ThemeCompiler::new()
        .compile_json(document.to_string().as_bytes(), Some(appearance))
        .inspect_err(|error| tracing::debug!(%error, "Failed to compile Mermaid theme"))
        .ok()?;
    Some(ThemeSelection::compiled(theme))
}

/// Clamps negative `stroke-width` CSS values to a small positive minimum.
///
/// Merman's mindmap depth-based edge-thickness formula produces negative widths from depth 5
/// onward (e.g. `.edge-depth-5{stroke-width:-1;}`), which is invalid CSS; resvg silently drops
/// the stroke rather than clamping it, making those edges invisible instead of just thin.
fn fix_negative_stroke_widths(svg: &str) -> String {
    let mut out = String::with_capacity(svg.len());
    let mut rest = svg;
    while let Some(idx) = rest.find("stroke-width:-") {
        out.push_str(&rest[..idx]);
        out.push_str("stroke-width:1");
        let after = &rest[idx + "stroke-width:-".len()..];
        let end = after
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(after.len());
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

/// Replaces the value of every CSS declaration matching `prefix` (which must include the
/// property name and colon, e.g. `.lineWrapper line{stroke:`) with `new_value`, regardless of
/// what the existing value is. Scans forward from the end of `prefix` to the next `;` or `}`.
///
/// More robust than matching specific literal values: some diagram types compute a CSS value via
/// internal logic (a contrast formula, or — as with `.lineWrapper line{stroke:...}` — a merman
/// bug where the *last* of several same-selector rules silently wins the cascade) that can
/// produce different literal values across renders. Matching only a couple of literals observed
/// in testing (e.g. `#000000`/`#ffffff`) missed a third (`#333`) that showed up in practice; this
/// replaces whatever is actually there.
fn replace_css_value(svg: &str, prefix: &str, new_value: &str) -> String {
    let mut out = String::with_capacity(svg.len());
    let mut rest = svg;
    while let Some(idx) = rest.find(prefix) {
        out.push_str(&rest[..idx]);
        out.push_str(prefix);
        out.push_str(new_value);
        let after = &rest[idx + prefix.len()..];
        let end = after.find([';', '}']).unwrap_or(after.len());
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

/// Retints hardcoded black `stroke="..."` presentation attributes to the theme accent color.
///
/// Some diagram types (timeline's axis, journey's axis and actor/mouth outlines) hardcode a
/// literal black stroke attribute regardless of theme, invisible on a dark terminal; resvg's CSS
/// engine doesn't apply `!important` overrides reliably enough to fix this via injected CSS, so
/// patch the attributes directly instead.
fn fix_hardcoded_strokes(svg: &str, accent: &str) -> String {
    let svg = svg.replace("stroke=\"black\"", &format!("stroke=\"{accent}\""));
    svg.replace("stroke=\"#000\"", &format!("stroke=\"{accent}\""))
}

/// Fills in the theme accent color for diagram types (e.g. timeline, journey) whose arrowhead
/// marker (`<marker id="merman-arrowhead">`) has no CSS rule targeting it — unlike per-edge
/// markers (`id="<edge-id>-arrowhead"`, matched by a `[id$="-arrowhead"]` selector), a bare
/// `merman-arrowhead` id doesn't match that suffix selector, so its `<path>` renders with SVG's
/// default black fill, appearing as a barely-visible dark grey smudge on a dark terminal.
fn fix_unstyled_arrowhead_marker(svg: &str, accent: &str) -> String {
    const MARKER: &str = "<marker id=\"merman-arrowhead\"";
    let Some(marker_idx) = svg.find(MARKER) else {
        return svg.to_string();
    };
    let Some((marker, _)) = svg[marker_idx..].split_once("</marker>") else {
        return svg.to_string();
    };
    let Some((before_path, path)) = marker.split_once("<path ") else {
        return svg.to_string();
    };
    let Some((attributes, _)) = path.split_once('>') else {
        return svg.to_string();
    };
    if attributes.starts_with("fill=") || attributes.contains(" fill=") {
        return svg.to_string();
    }
    let insert_at = marker_idx + before_path.len() + "<path ".len();
    let mut out = String::with_capacity(svg.len() + accent.len() + 10);
    out.push_str(&svg[..insert_at]);
    out.push_str(&format!("fill=\"{accent}\" "));
    out.push_str(&svg[insert_at..]);
    out
}

/// Retints timeline's axis/connector lines to the theme accent color.
///
/// Timeline wraps its axis and connector `<line>`s in `<g class="lineWrapper">` and gives each a
/// `stroke="..."` presentation attribute matching the theme accent (see [`fix_hardcoded_strokes`])
/// — but also emits a `.lineWrapper line{stroke:...;}` CSS rule targeting the same elements, once
/// per internal Mermaid color-palette section, unscoped, so only the last one (whatever value
/// that happens to resolve to — a merman bug, not something we control) wins the CSS cascade over
/// the presentation attribute. Retinting every occurrence guarantees the winning one is ours too.
fn fix_line_wrapper_stroke(svg: &str, accent: &str) -> String {
    replace_css_value(svg, ".lineWrapper line{stroke:", accent)
}

/// Retints class diagrams' hardcoded small text back to the normal body size.
///
/// `class`'s method/attribute text (`g.classGroup text{...font-size:10px;}`) and class-name
/// labels (`.classLabel .label{...font-size:10px;}`) are pinned to a literal `10px`, edge
/// terminals to `11px`, and the title to `18px`, all by CSS rules more specific than the themed
/// root `font-size`, so they win by CSS specificity regardless of `themeVariables.fontSize` —
/// unlike `gantt`/`quadrantChart` (see [`apply_diagram_specific_config`]), there's no config key
/// for these, only the literal CSS. Unlike [`fix_line_wrapper_stroke`], the exact current value
/// here is fixed and known (verified against real rendered output), so a plain literal replace is
/// simpler and more precise than scanning for an arbitrary value after a prefix.
fn fix_class_diagram_font_sizes(svg: &str, diagram_type: &str) -> String {
    if diagram_type != "classDiagram" {
        return svg.to_string();
    }
    let body = format!("font-size:{MERMAID_BASE_FONT_SIZE}px;");
    let title = format!("font-size:{}px;", MERMAID_BASE_FONT_SIZE * 1.25);
    let svg = svg.replace("font-size:10px;", &body);
    let svg = svg.replace("font-size:11px;", &body);
    svg.replace("font-size:18px;", &title)
}

/// Retints journey's axis/connector lines to the theme accent color.
///
/// `journey_css` emits `#merman line{stroke:{textColor}}` — an unscoped rule matching every
/// `<line>` in the diagram, including the axis, not just text-adjacent elements. Since
/// [`apply_diagram_specific_config`] pins journey's `textColor` to a fixed dark value for label
/// readability against journey's light task boxes, that same dark value leaks onto the axis line
/// via this rule, making it hard to see against a dark canvas. Scoped to `journey` specifically —
/// unlike `.lineWrapper line` (timeline), a genuinely bare `line{stroke:...}` rule could mean
/// something diagram-specific elsewhere, so this isn't applied unconditionally.
fn fix_journey_line_stroke(svg: &str, accent: &str, diagram_type: &str) -> String {
    if diagram_type != "journey" {
        return svg.to_string();
    }
    replace_css_value(svg, "line{stroke:", accent)
}

/// Restores the theme's own text color on journey's title and actor legend, which
/// [`apply_diagram_specific_config`]'s `textColor` pin (needed for task-label readability on
/// journey's light task boxes) also darkens.
///
/// `journey_css` uses that same flat `textColor` as both the diagram's *inherited default* fill
/// (`#merman{...fill:{textColor}}`, which the unstyled task-label `<text class="task">` elements
/// rely on for their own correct dark-on-light-box color — so that root rule must NOT be touched)
/// and the `.legend{fill:{textColor}}` rule for actor names. The title `<text>` has no class or
/// fill of its own and also inherits the root default. Title and legend sit directly on the
/// canvas rather than on a task box, so — unlike the task labels — they need the theme's real
/// text color (contrasted against the canvas): patch them individually rather than the shared
/// root rule they'd otherwise inherit from.
fn fix_journey_title_and_legend_fill(
    svg: &str,
    canvas_text_color: &str,
    diagram_type: &str,
) -> String {
    if diagram_type != "journey" {
        return svg.to_string();
    }
    let svg = replace_css_value(svg, ".legend{fill:", canvas_text_color);
    fix_journey_title_fill(&svg, canvas_text_color)
}

/// Injects an inline `style="fill:..."` onto journey's title `<text>`, identified by its unique
/// `font-size="4ex"` attribute (no other element in a journey diagram uses that unit), so it no
/// longer relies on inheriting the diagram's shared root fill.
///
/// Must be an inline `style`, not a bare `fill="..."` presentation attribute: presentation
/// attributes have the *lowest* CSS priority, so the existing `#merman{fill:...}` rule (an ID
/// selector) would still win over a bare attribute. An inline `style` attribute beats any
/// stylesheet rule regardless of selector specificity.
fn fix_journey_title_fill(svg: &str, canvas_text_color: &str) -> String {
    const MARKER: &str = "font-size=\"4ex\"";
    let Some(marker_idx) = svg.find(MARKER) else {
        return svg.to_string();
    };
    let insert_at = marker_idx + MARKER.len();
    let mut out = String::with_capacity(svg.len() + canvas_text_color.len() + 20);
    out.push_str(&svg[..insert_at]);
    out.push_str(&format!(" style=\"fill:{canvas_text_color}\""));
    out.push_str(&svg[insert_at..]);
    out
}

/// Renders `input` to SVG and applies all the post-processing fixes above, returning the fixed
/// SVG text and the diagram type it was rendered as. Shared by [`render_mermaid_png`] and by
/// tests that assert specific bad patterns are absent from the final SVG (see the
/// `project-mermaid-diagram-sizing` memory for why literal-value regression tests matter here).
fn render_mermaid_svg_fixed<'a>(
    input: &'a str,
    mermaid_style: &Style,
    is_dark: bool,
    mermaid_palette: MermaidPalette,
) -> Option<(String, &'a str)> {
    let diagram_type = diagram_type(input);
    let colors = theme_colors(mermaid_palette, is_dark);
    let accent = style_to_css_hex(mermaid_style);
    let (svg, _) = Renderer::builder()
        .with_site_config(mermaid_site_config(diagram_type))
        .with_native_theme(mermaid_theme(&colors, &accent, is_dark)?)
        .with_background(Color::rgba(0, 0, 0, 0))
        .with_svg_pipeline(SvgPipeline::resvg_safe())
        .build()
        .ok()?
        .render_svg(input)
        .inspect_err(|error| tracing::debug!(%error, "Failed to render Mermaid SVG"))
        .ok()?
        .into_parts();
    let svg = fix_hardcoded_strokes(&svg, &accent);
    let svg = fix_negative_stroke_widths(&svg);
    let svg = fix_unstyled_arrowhead_marker(&svg, &accent);
    let svg = fix_line_wrapper_stroke(&svg, &accent);
    let svg = fix_journey_line_stroke(&svg, &accent, diagram_type);
    let svg = fix_journey_title_and_legend_fill(&svg, colors.text, diagram_type);
    let svg = fix_class_diagram_font_sizes(&svg, diagram_type);
    Some((svg, diagram_type))
}

/// Render a Mermaid diagram to a PNG image, via SVG.
///
/// Returns `None` if the diagram can't be parsed/laid out, or if PNG rasterization is
/// unavailable (the `svg` feature is disabled).
pub(crate) fn render_mermaid_png(
    input: &str,
    terminal_size: &TerminalSize,
    mermaid_style: &Style,
    is_dark: bool,
    mermaid_palette: MermaidPalette,
) -> Option<MermaidImage> {
    let (svg, diagram_type) =
        render_mermaid_svg_fixed(input, mermaid_style, is_dark, mermaid_palette)?;
    let png = render_svg_to_png_scaled(svg.as_bytes(), raster_scale_for(diagram_type))
        .inspect_err(
            |error| tracing::debug!(%error, diagram_type, "Failed to rasterize Mermaid SVG"),
        )
        .ok()?;
    let (px_w, px_h) = png_dimensions(&png);
    let (width_columns, height_rows) = match terminal_size.cell {
        Some(cell) => (
            ((px_w as f32 / cell.x as f32).ceil() as u16).max(1),
            ((px_h as f32 / cell.y as f32).ceil() as u16).max(1),
        ),
        None => (1, 1),
    };
    Some(MermaidImage {
        png,
        width_columns,
        height_rows,
    })
}

/// Render a Mermaid diagram as Unicode text, for terminals without image support.
///
/// Returns `None` if the diagram can't be parsed/laid out.
pub(crate) fn render_mermaid_text(input: &str) -> Option<String> {
    let rendered = Renderer::builder()
        .with_ascii_options(AsciiRenderOptions::unicode())
        .build()
        .ok()?
        .render_ascii(input)
        .ok()?;
    Some(rendered.text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn yellow() -> Style {
        Style::new().fg_color(Some(anstyle::AnsiColor::Yellow.into()))
    }

    #[test]
    #[cfg(feature = "svg")]
    fn render_png_simple_flowchart() {
        let terminal_size = crate::terminal::TerminalSize {
            columns: 80,
            rows: 24,
            pixels: Some(crate::terminal::PixelSize { x: 800, y: 480 }),
            cell: Some(crate::terminal::PixelSize { x: 10, y: 20 }),
        };
        let img = render_mermaid_png(
            "flowchart TD\nA[Start] --> B[Done]",
            &terminal_size,
            &yellow(),
            true,
            MermaidPalette::Generic,
        );
        assert!(img.is_some());
        let img = img.unwrap();
        assert!(img.png.len() > 100);
        assert_eq!(&img.png[1..4], b"PNG");
        assert!(img.width_columns > 0);
        assert!(img.height_rows > 0);
    }

    #[test]
    fn render_png_invalid_diagram_returns_none() {
        let terminal_size = crate::terminal::TerminalSize::default();
        assert!(render_mermaid_png(
            "not a mermaid diagram at all {{{",
            &terminal_size,
            &yellow(),
            true,
            MermaidPalette::Generic,
        )
        .is_none());
    }

    #[test]
    fn pie_chart_uses_the_selected_palette() {
        for (palette, is_dark) in [
            (MermaidPalette::Generic, false),
            (MermaidPalette::Generic, true),
            (MermaidPalette::OneDark, true),
            (MermaidPalette::GruvboxDark, true),
            (MermaidPalette::GruvboxLight, false),
            (MermaidPalette::AyuDark, true),
            (MermaidPalette::AyuLight, false),
        ] {
            let (svg, _) = render_mermaid_svg_fixed(
                "pie\n\"Apples\" : 6\n\"Pears\" : 3",
                &yellow(),
                is_dark,
                palette,
            )
            .expect("diagram should render with every palette");
            assert!(svg
                .to_ascii_lowercase()
                .contains(theme_colors(palette, is_dark).series[0]));
        }
    }

    #[test]
    #[cfg(feature = "svg")]
    fn bundled_mermaid_diagrams_rasterize() {
        let sample = include_str!("../../../sample/mermaid.md");
        for block in sample.split("```mermaid\n").skip(1) {
            let (input, _) = block.split_once("\n```").unwrap();
            let (svg, diagram_type) =
                render_mermaid_svg_fixed(input, &yellow(), true, MermaidPalette::Generic)
                    .unwrap_or_else(|| panic!("{} should render as SVG", diagram_type(input)));
            if let Err(error) =
                render_svg_to_png_scaled(svg.as_bytes(), raster_scale_for(diagram_type))
            {
                panic!("{diagram_type} should render as PNG: {error}");
            }
        }
    }

    #[test]
    fn style_to_css_hex_converts_rgb() {
        let style = Style::new().fg_color(Some(anstyle::RgbColor(0x1a, 0x2b, 0x3c).into()));
        assert_eq!(style_to_css_hex(&style), "#1a2b3c");
    }

    #[test]
    fn render_text_simple_flowchart() {
        let text = render_mermaid_text("flowchart TD\nA[Start] --> B[Done]");
        assert!(text.is_some());
        assert!(!text.unwrap().is_empty());
    }

    #[test]
    fn render_text_invalid_diagram_returns_none() {
        assert!(render_mermaid_text("not a mermaid diagram at all {{{").is_none());
    }

    #[test]
    fn fix_negative_stroke_widths_clamps_to_one() {
        let svg = ".edge-depth-5{stroke-width:-1;}.edge-depth-8{stroke-width:-10.5;}";
        assert_eq!(
            fix_negative_stroke_widths(svg),
            ".edge-depth-5{stroke-width:1;}.edge-depth-8{stroke-width:1;}"
        );
    }

    #[test]
    fn fix_negative_stroke_widths_leaves_positive_values_alone() {
        let svg = ".edge-depth-1{stroke-width:11;}";
        assert_eq!(fix_negative_stroke_widths(svg), svg);
    }

    #[test]
    fn fix_unstyled_arrowhead_marker_adds_fill() {
        let svg =
            "<marker id=\"merman-arrowhead\" refX=\"5\"><path d=\"M 0,0 V 4 L6,2 Z\"/></marker>";
        assert_eq!(
            fix_unstyled_arrowhead_marker(svg, "#cccc00"),
            "<marker id=\"merman-arrowhead\" refX=\"5\"><path fill=\"#cccc00\" d=\"M 0,0 V 4 L6,2 Z\"/></marker>"
        );
    }

    #[test]
    fn fix_unstyled_arrowhead_marker_leaves_other_svgs_alone() {
        let svg = "<marker id=\"other-arrowhead\"><path d=\"M 0,0\"/></marker>";
        assert_eq!(fix_unstyled_arrowhead_marker(svg, "#cccc00"), svg);
    }

    #[test]
    fn fix_line_wrapper_stroke_retints_black_and_white() {
        let svg = ".lineWrapper line{stroke:#000000;}.other{color:red;}.lineWrapper line{stroke:#ffffff;}";
        assert_eq!(
            fix_line_wrapper_stroke(svg, "#cccc00"),
            ".lineWrapper line{stroke:#cccc00;}.other{color:red;}.lineWrapper line{stroke:#cccc00;}"
        );
    }

    #[test]
    fn fix_journey_line_stroke_retints_unscoped_rule_for_journey_only() {
        let svg = "#merman .mouth{stroke:#666;}#merman line{stroke:#1f2937;}";
        assert_eq!(
            fix_journey_line_stroke(svg, "#cccc00", "journey"),
            "#merman .mouth{stroke:#666;}#merman line{stroke:#cccc00;}"
        );
        assert_eq!(fix_journey_line_stroke(svg, "#cccc00", "timeline"), svg);
    }

    #[test]
    fn fix_class_diagram_font_sizes_retints_all_four_literals() {
        let svg = "g.classGroup text{fill:#475569;font-size:10px;}.classLabel .label{font-size:10px;}.edgeTerminals{font-size:11px;}.classTitleText,.classDiagramTitleText{font-size:18px;}";
        let fixed = fix_class_diagram_font_sizes(svg, "classDiagram");
        assert!(!fixed.contains("font-size:10px"));
        assert!(!fixed.contains("font-size:11px"));
        assert!(!fixed.contains("font-size:18px"));
        assert!(fixed.contains("font-size:16px"));
    }

    #[test]
    fn fix_class_diagram_font_sizes_ignores_other_diagram_types() {
        let svg = "g.classGroup text{font-size:10px;}";
        assert_eq!(fix_class_diagram_font_sizes(svg, "flowchart"), svg);
    }

    // Regression tests: each of these fixes was discovered by rendering a real diagram and
    // spotting a bad pattern in the output (a literal color, a missing fill, a mispositioned CSS
    // rule) that a future merman version bump could silently reintroduce or add a new instance
    // of. These assert the bad pattern's absence from real rendered SVGs, not just from the
    // synthetic strings the unit tests above use.

    fn rendered_svg(input: &str) -> String {
        render_mermaid_svg_fixed(input, &yellow(), true, MermaidPalette::Generic)
            .expect("diagram should render")
            .0
    }

    #[test]
    fn class_diagram_never_has_hardcoded_small_font_sizes() {
        let svg = rendered_svg(
            "classDiagram\n    Animal <|-- Dog\n    Animal : +String name\n    Dog : +bark()",
        );
        assert!(!svg.contains("font-size:10px"));
        assert!(!svg.contains("font-size:11px"));
        assert!(!svg.contains("font-size:18px"));
    }

    #[test]
    fn timeline_axis_never_has_hardcoded_black_stroke() {
        let svg = rendered_svg("timeline\n    title t\n    2020 : a\n    2023 : b\n    2026 : c");
        assert!(!svg.contains("stroke=\"black\""));
        assert!(!svg.contains(".lineWrapper line{stroke:#000000"));
        assert!(!svg.contains(".lineWrapper line{stroke:#ffffff"));
    }

    #[test]
    fn journey_never_has_hardcoded_black_stroke() {
        let svg = rendered_svg("journey\n    title t\n    section S\n      Task: 5: Me");
        assert!(!svg.contains("stroke=\"black\""));
        assert!(!svg.contains("stroke=\"#000\""));
    }

    #[test]
    fn journey_axis_line_is_never_the_dark_label_text_color() {
        // journey_css's unscoped `line{stroke:...}` rule reads the same `textColor` variable
        // apply_diagram_specific_config pins to a fixed dark value for label readability; without
        // fix_journey_line_stroke, that dark value also becomes the axis line's stroke — via a
        // CSS type-selector rule, which silently overrides the line's own presentation attribute.
        let svg = rendered_svg("journey\n    title t\n    section S\n      Task: 5: Me");
        assert!(!svg.contains("line{stroke:#1f2937"));
    }

    #[test]
    fn mindmap_never_has_negative_stroke_width() {
        let svg = rendered_svg(
            "mindmap\n    root((r))\n        a\n            b\n                c\n                    d",
        );
        assert!(!svg.contains("stroke-width:-"));
    }

    #[test]
    fn journey_title_and_legend_never_use_the_dark_task_label_text_color() {
        // journey's task-label-on-box readability fix (apply_diagram_specific_config, finding D)
        // pins the diagram's shared `textColor` to a fixed dark value; the title and `.legend`
        // (actor name) text inherit/read that same variable but sit directly on the canvas, not a
        // task box, so without fix_journey_title_and_legend_fill they'd render dark-on-dark.
        let svg =
            rendered_svg("journey\n    title Buying coffee\n    section S\n      Task: 5: Me");
        assert!(!svg.contains(".legend{fill:#1f2937"));
        assert!(!svg.contains("font-size=\"4ex\" style=\"fill:#1f2937\""));
    }
}
