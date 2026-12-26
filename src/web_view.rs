//! Page-local assets and scrollable figures in the terminal reader.
use crate::image_view::{ImageSource, ImageView};
use mdcat::{resources::WebAssets, ArticleView};
use pulldown_cmark::{Event, Parser, Tag};
use pulldown_cmark_mdcat::{
    ratatui::{LinkRegion, TableBounds, TableRows},
    resources::SvgImage,
};
use ratatui::{
    layout::Rect,
    text::{Line, Text},
    widgets::Paragraph,
};
use ratatui_image::picker::Picker;
use std::{cell::RefCell, thread::JoinHandle};
use url::Url;

pub struct WebView {
    pub assets: WebAssets,
    pub mode: Option<ArticleView>,
    figures: RefCell<Vec<Figure>>,
}

struct Figure {
    url: Url,
    start: usize,
    rows: usize,
    image: Load,
}

enum Load {
    Idle,
    Pending(JoinHandle<anyhow::Result<ImageSource>>),
    Ready(ImageSource, Box<ImageView>),
    Failed,
}

pub fn load_image(page: &Url, url: &Url) -> anyhow::Result<ImageSource> {
    let data = mdcat::resources::web_image(page, url)?;
    if data
        .mime_type
        .is_some_and(|m| m.essence_str() == "image/svg+xml")
    {
        return Ok(ImageSource::Svg(SvgImage::from_web_data(&data.data)?));
    }
    let mut reader =
        image::ImageReader::new(std::io::Cursor::new(data.data)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(96 * 1024 * 1024);
    reader.limits(limits);
    Ok(ImageSource::Raster(reader.decode()?))
}

impl WebView {
    pub fn new(assets: WebAssets, mode: Option<ArticleView>) -> Self {
        Self {
            assets,
            mode,
            figures: Default::default(),
        }
    }
    pub fn is_image(&self, target: &str) -> bool {
        self.figures
            .borrow()
            .iter()
            .any(|f| f.url.as_str() == target)
    }
    pub fn hit(&self, x: u16, y: u16, area: Rect, scroll: usize) -> Option<String> {
        let line = scroll + usize::from(y.checked_sub(area.y + 1)?);
        self.figures
            .borrow()
            .iter()
            .find(|f| {
                (f.start..f.start + f.rows).contains(&line)
                    && matches!(&f.image,Load::Ready(_,view) if view.contains(x,y))
            })
            .map(|f| f.url.to_string())
    }
    pub fn has_images(&self) -> bool {
        !self.figures.borrow().is_empty()
    }
    pub fn offset(&self, mut line: usize) -> usize {
        for f in self.figures.borrow().iter() {
            if line >= f.start {
                line += f.rows;
            }
        }
        line
    }
    // Reserve rows before downloading so a late response never shifts the text.
    pub fn layout(
        &self,
        input: &str,
        text: &mut Text<'_>,
        links: &mut Vec<LinkRegion>,
        bounds: &mut TableBounds,
        table_rows: &mut TableRows,
        width: u16,
    ) {
        let mut old = self.figures.take();
        let mut figures = self.figures.borrow_mut();
        let rows = usize::from((width / 4).clamp(5, 18));
        let mut next = 0;
        for url in Parser::new(input)
            .filter_map(|event| match event {
                Event::Start(Tag::Image { dest_url, .. }) => Url::parse(&dest_url).ok(),
                _ => None,
            })
            .filter(|u| mdcat::resources::same_origin(&self.assets.page, u))
            .take(16)
        {
            let Some(label) = links
                .iter()
                .find(|l| l.line >= next && l.target == url.as_str())
            else {
                continue;
            };
            let start = label.line + 1;
            if start > text.lines.len() {
                continue;
            }
            text.lines.splice(
                start..start,
                std::iter::repeat_with(Line::default).take(rows),
            );
            let shift = |line: &mut usize| {
                if *line >= start {
                    *line += rows
                }
            };
            for link in &mut *links {
                shift(&mut link.line);
            }
            for (line, _) in &mut *bounds {
                shift(line);
            }
            for (first, last) in &mut *table_rows {
                shift(first);
                shift(last);
            }
            next = start + rows;
            let image = old
                .iter()
                .position(|f| f.url == url)
                .map(|i| old.swap_remove(i).image)
                .unwrap_or(Load::Idle);
            figures.push(Figure {
                url,
                start,
                rows,
                image,
            });
        }
    }
    pub fn draw(&self, frame: &mut ratatui::Frame<'_>, picker: &Picker, area: Rect, scroll: usize) {
        let mut figures = self.figures.borrow_mut();
        let mut pending = 0;
        for f in &mut *figures {
            if let Load::Pending(handle) = &f.image {
                if !handle.is_finished() {
                    pending += 1;
                    continue;
                }
                let Load::Pending(handle) = std::mem::replace(&mut f.image, Load::Failed) else {
                    unreachable!()
                };
                if let Ok(Ok(source)) = handle.join() {
                    f.image = Load::Ready(source, Box::new(ImageView::new(Default::default())));
                }
            }
        }
        let bottom = scroll + usize::from(area.height.saturating_sub(2));
        for f in &mut *figures {
            if f.start + f.rows <= scroll || f.start >= bottom {
                continue;
            }
            if matches!(f.image, Load::Idle) && pending < 2 {
                let page = self.assets.page.clone();
                let url = f.url.clone();
                f.image =
                    Load::Pending(std::thread::spawn(move || match load_image(&page, &url)? {
                        ImageSource::Raster(img) if img.width().max(img.height()) > 1200 => {
                            Ok(ImageSource::Raster(img.thumbnail(1200, 1200)))
                        }
                        source => Ok(source),
                    }));
                pending += 1;
            }
            let top = f.start.max(scroll);
            let mut rect = Rect::new(
                area.x,
                area.y + (top - scroll) as u16,
                area.width,
                f.rows as u16 + 2,
            );
            if let Load::Ready(source, view) = &mut f.image {
                view.layout(source, picker, rect);
                rect.height = ((f.start + f.rows).min(bottom) - top) as u16 + 2;
                view.draw(frame, source, picker, rect, top - f.start);
            } else {
                let message = if matches!(f.image, Load::Failed) {
                    "Image unavailable"
                } else {
                    "Loading image…"
                };
                frame.render_widget(
                    Paragraph::new(message),
                    Rect::new(rect.x + 2, rect.y + 1, rect.width.saturating_sub(4), 1),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn figure_space_moves_links_tables_and_anchors_together() {
        let web = WebView::new(
            WebAssets::new("https://example.org/".parse().unwrap()),
            None,
        );
        let mut text = Text::from("Figure\nBody\nNext");
        let mut links = vec![
            LinkRegion {
                line: 0,
                start: 0,
                end: 6,
                target: "https://example.org/a.svg".into(),
            },
            LinkRegion {
                line: 2,
                start: 0,
                end: 4,
                target: "https://example.org/next".into(),
            },
        ];
        let mut bounds = vec![(1, vec![(0, 4)])];
        let mut rows = vec![(1, 2)];
        web.layout(
            "![Figure](https://example.org/a.svg)",
            &mut text,
            &mut links,
            &mut bounds,
            &mut rows,
            40,
        );
        assert_eq!(text.lines.len(), 13);
        assert_eq!(links[0].line, 0);
        assert_eq!(links[1].line, 12);
        assert_eq!(web.offset(2), 12);
        assert_eq!(bounds[0].0, 11);
        assert_eq!(rows[0], (11, 12));
    }
}
