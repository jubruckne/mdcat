//! Sizing, scrolling, and click-to-expand for image documents.

use pulldown_cmark_mdcat::{resources::SvgImage, terminal::PixelSize};
use ratatui::layout::Rect;
use ratatui_image::{picker::Picker, protocol::StatefulProtocol, FontSize, Resize, StatefulImage};

pub(crate) enum ImageSource {
    Raster(image::DynamicImage),
    Svg(SvgImage),
}

pub(crate) struct ImageView {
    pub path: std::path::PathBuf,
    expanded: bool,
    zoom: i32,
    scale: f32,
    dimensions: (u32, u32),
    left: u32,
    max_left: u32,
    scaled: Option<image::DynamicImage>,
    protocol: Option<StatefulProtocol>,
    viewport: Option<(u32, u32, Rect)>,
    hit_area: Rect,
}

impl ImageView {
    pub fn new(path: std::path::PathBuf) -> Self {
        Self {
            path,
            expanded: false,
            zoom: 0,
            scale: 1.0,
            dimensions: (0, 0),
            left: 0,
            max_left: 0,
            scaled: None,
            protocol: None,
            viewport: None,
            hit_area: Rect::default(),
        }
    }

    pub fn contains(&self, x: u16, y: u16) -> bool {
        self.hit_area.contains((x, y).into())
    }

    pub fn toggle_at(&mut self, x: u16, y: u16) -> bool {
        if !self.contains(x, y) {
            return false;
        }
        self.expanded = !self.expanded;
        self.zoom = 0;
        self.left = 0;
        true
    }

    pub fn zoom(&mut self, zoom_in: bool, scroll: &mut usize) {
        // Keep the viewport's top-left point when changing magnification.
        if zoom_in && self.zoom < 16 {
            self.zoom += 1;
            self.left = self.left.saturating_mul(2);
            *scroll = scroll.saturating_mul(2);
        } else if !zoom_in && self.zoom > 0 {
            self.zoom -= 1;
            self.left /= 2;
            *scroll /= 2;
        }
    }

    pub fn pan(&mut self, picker: &Picker, right: bool) -> bool {
        let step = u32::from(picker.font_size().width) * 4;
        let left = if right {
            self.left.saturating_add(step).min(self.max_left)
        } else {
            self.left.saturating_sub(step)
        };
        let moved = left != self.left;
        self.left = left;
        moved
    }

    /// Update the cached image size and return its full height in terminal rows.
    pub fn layout(&mut self, source: &ImageSource, picker: &Picker, area: Rect) -> usize {
        let content = content_area(area);
        let font = picker.font_size();
        let max_width = u32::from(content.width.max(1)) * u32::from(font.width);
        let max_height = u32::from(content.height.max(1)) * u32::from(font.height);
        let (width, height) = match source {
            ImageSource::Raster(image) => (f64::from(image.width()), f64::from(image.height())),
            ImageSource::Svg(svg) => {
                let (width, height) = svg.dimensions();
                (f64::from(width), f64::from(height))
            }
        };
        let fit_width = f64::from(max_width) / width;
        let fit_scale = if self.expanded {
            fit_width
        } else {
            fit_width.min(f64::from(max_height) / height)
        };
        let scale = fit_scale * 2.0_f64.powi(self.zoom);
        let dimensions = (
            (width * scale).round().max(1.0) as u32,
            (height * scale).round().max(1.0) as u32,
        );
        if self.dimensions != dimensions || self.scale != scale as f32 {
            self.dimensions = dimensions;
            self.scale = scale as f32;
            if let ImageSource::Raster(image) = source {
                self.scaled = Some(image.resize_exact(
                    dimensions.0,
                    dimensions.1,
                    image::imageops::FilterType::Lanczos3,
                ));
            }
            self.viewport = None;
        }
        self.max_left = dimensions.0.saturating_sub(max_width);
        self.left = self.left.min(self.max_left);
        dimensions.1.div_ceil(u32::from(font.height)) as usize
    }

    pub fn draw(
        &mut self,
        frame: &mut ratatui::Frame<'_>,
        source: &ImageSource,
        picker: &Picker,
        area: Rect,
        scroll: usize,
    ) {
        let content = content_area(area);
        self.hit_area = Rect::default();
        if content.is_empty() {
            return;
        }
        let FontSize { width, height } = picker.font_size();
        let top = (scroll as u64 * u64::from(height)).min(u64::from(self.dimensions.1)) as u32;
        let size = PixelSize {
            x: (u32::from(content.width) * u32::from(width)).min(self.dimensions.0 - self.left),
            y: (u32::from(content.height) * u32::from(height)).min(self.dimensions.1 - top),
        };
        if size.x == 0 || size.y == 0 {
            return;
        }
        self.hit_area = Rect::new(
            content.x,
            content.y,
            size.x.div_ceil(u32::from(width)) as u16,
            size.y.div_ceil(u32::from(height)) as u16,
        );
        let viewport = (self.left, top, self.hit_area);
        if self.viewport != Some(viewport) {
            let image = match source {
                ImageSource::Raster(_) => self
                    .scaled
                    .as_ref()
                    .map(|image| image.crop_imm(self.left, top, size.x, size.y)),
                ImageSource::Svg(svg) => svg.render_region(
                    self.scale,
                    PixelSize {
                        x: self.left,
                        y: top,
                    },
                    size,
                ),
            };
            self.protocol = image.map(|image| picker.new_resize_protocol(image));
            self.viewport = Some(viewport);
        }
        if let Some(protocol) = &mut self.protocol {
            frame.render_stateful_widget(
                StatefulImage::default().resize(Resize::Crop(None)),
                self.hit_area,
                protocol,
            );
        }
    }
}

fn content_area(area: Rect) -> Rect {
    Rect::new(
        area.x.saturating_add(2),
        area.y.saturating_add(1),
        area.width.saturating_sub(4),
        area.height.saturating_sub(2),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::GenericImageView;

    fn draw(
        view: &mut ImageView,
        source: &ImageSource,
        picker: &Picker,
        area: Rect,
        scroll: usize,
    ) -> ratatui::buffer::Buffer {
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(
            area.right(),
            area.bottom(),
        ))
        .unwrap();
        terminal
            .draw(|frame| view.draw(frame, source, picker, area, scroll))
            .unwrap();
        terminal.backend().buffer().clone()
    }

    #[test]
    fn click_toggles_window_fit_and_full_inner_width() {
        let picker = Picker::halfblocks();
        let bounds = Rect::new(0, 0, 100, 40);
        let image = ImageSource::Raster(image::DynamicImage::new_rgb8(800, 400));
        let mut view = ImageView::new("landscape.png".into());
        assert_eq!(view.layout(&image, &picker, bounds), 24);
        assert_eq!(view.scaled.as_ref().unwrap().dimensions(), (960, 480));
        draw(&mut view, &image, &picker, bounds, 0);
        assert_eq!(view.hit_area, Rect::new(2, 1, 96, 24));
        assert!(!view.toggle_at(1, 1)); // Margin.
        assert!(!view.toggle_at(98, 1)); // Right margin.
        assert!(view.toggle_at(2, 1));
        assert_eq!(view.layout(&image, &picker, bounds), 24);
        assert_eq!(view.scaled.as_ref().unwrap().dimensions(), (960, 480));
        draw(&mut view, &image, &picker, bounds, 0);
        assert_eq!(view.hit_area, Rect::new(2, 1, 96, 24));
        assert!(view.toggle_at(97, 24));
        view.layout(&image, &picker, bounds);
        assert_eq!(view.scaled.as_ref().unwrap().dimensions(), (960, 480));
        // Fitted mode follows the current inner window on resize.
        let smaller = Rect::new(0, 0, 60, 20);
        assert_eq!(view.layout(&image, &picker, smaller), 14);
        assert_eq!(view.scaled.as_ref().unwrap().dimensions(), (560, 280));
        let wide = ImageSource::Raster(image::DynamicImage::new_rgb8(1600, 400));
        assert_eq!(view.layout(&wide, &picker, bounds), 12);
        assert_eq!(view.scaled.as_ref().unwrap().dimensions(), (960, 240));
    }

    #[test]
    fn tall_expanded_image_scrolls_without_shrinking_to_viewport() {
        let picker = Picker::halfblocks();
        let area = Rect::new(0, 3, 100, 37); // Nested document title bars.
        let image = ImageSource::Raster(image::DynamicImage::ImageRgb8(image::RgbImage::from_fn(
            200,
            1000,
            |_, y| {
                if y < 500 {
                    image::Rgb([255, 0, 0])
                } else {
                    image::Rgb([0, 0, 255])
                }
            },
        )));
        let mut view = ImageView::new("portrait.png".into());
        assert_eq!(view.layout(&image, &picker, area), 35);
        assert_eq!(view.scaled.as_ref().unwrap().dimensions(), (140, 700));
        draw(&mut view, &image, &picker, area, 0);
        assert!(view.toggle_at(2, 4));
        let rows = view.layout(&image, &picker, area);
        assert_eq!(rows, 240);
        assert_eq!(view.scaled.as_ref().unwrap().dimensions(), (960, 4800));
        let top = draw(&mut view, &image, &picker, area, 0);
        let bottom = draw(
            &mut view,
            &image,
            &picker,
            area,
            rows - usize::from(area.height - 2),
        );
        assert_eq!(view.hit_area, Rect::new(2, 4, 96, 35));
        assert_ne!(top[(2, 4)].fg, bottom[(2, 4)].fg);
        assert_eq!(view.scaled.as_ref().unwrap().dimensions(), (960, 4800));
        assert!(view.toggle_at(2, 4));
        assert_eq!(view.layout(&image, &picker, area), 35);
    }

    #[test]
    fn small_images_scale_up_to_fit_and_follow_window_resize() {
        let picker = Picker::halfblocks();
        let bounds = Rect::new(0, 0, 100, 40);
        let image = ImageSource::Raster(image::DynamicImage::new_rgb8(8, 8));
        let mut view = ImageView::new("small.png".into());
        view.layout(&image, &picker, bounds);
        assert_eq!(view.scaled.as_ref().unwrap().dimensions(), (760, 760));
        draw(&mut view, &image, &picker, bounds, 0);
        assert!(view.toggle_at(2, 1));
        view.layout(&image, &picker, bounds);
        assert_eq!(view.scaled.as_ref().unwrap().dimensions(), (960, 960));
        let smaller = Rect::new(0, 0, 60, 20);
        view.layout(&image, &picker, smaller);
        assert_eq!(view.scaled.as_ref().unwrap().dimensions(), (560, 560));
        draw(&mut view, &image, &picker, smaller, 0);
        assert_eq!(view.hit_area, Rect::new(2, 1, 56, 18));
        let tiny = Rect::new(0, 0, 3, 1);
        view.layout(&image, &picker, tiny);
        draw(&mut view, &image, &picker, tiny, 0);
        assert!(!view.toggle_at(2, 1));
    }

    #[test]
    fn zoomed_svg_draws_the_visible_region_when_panned_and_scrolled() {
        let svg = SvgImage::from_data(
            br#"<svg xmlns="http://www.w3.org/2000/svg" width="10000" height="20000">
            <rect width="10000" height="20000" fill="red"/>
            <rect x="5000" y="10000" width="5000" height="10000" fill="blue"/>
            </svg>"#,
        )
        .unwrap();
        let image = ImageSource::Svg(svg);
        let picker = Picker::halfblocks();
        let area = Rect::new(0, 0, 24, 12);
        let mut view = ImageView::new("graph.dot".into());
        view.layout(&image, &picker, area);
        draw(&mut view, &image, &picker, area, 0);
        assert!(view.toggle_at(2, 1));
        let mut scroll = 0;
        view.zoom(true, &mut scroll);
        assert_eq!(view.layout(&image, &picker, area), 40);
        let top_left = draw(&mut view, &image, &picker, area, 0);
        while view.pan(&picker, true) {}
        let bottom_right = draw(&mut view, &image, &picker, area, 20);
        assert_ne!(top_left[(2, 1)].fg, bottom_right[(2, 1)].fg);
        assert_eq!(view.hit_area, Rect::new(2, 1, 20, 10));
        assert!(view.scaled.is_none());
    }
}
