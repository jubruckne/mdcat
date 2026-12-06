//! Rendering for standalone Graphviz DOT files.

use std::path::Path;

use pulldown_cmark_mdcat::resources::render_svg_to_png_within;
use pulldown_cmark_mdcat::terminal::PixelSize;

/// Whether the path has a Graphviz DOT filename extension.
pub fn is_dot_path(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("dot") || ext.eq_ignore_ascii_case("gv"))
}

/// Lay out the first graph in the DOT source as SVG.
pub fn render_svg(source: &str) -> anyhow::Result<String> {
    Ok(oxidot::render_svg(source)?)
}

/// Lay out the first graph in the DOT source and rasterize it within the given pixel bounds.
pub fn render_png(source: &str, bounds: PixelSize) -> anyhow::Result<Vec<u8>> {
    let svg = render_svg(source)?;
    Ok(render_svg_to_png_within(svg.as_bytes(), bounds)?)
}
