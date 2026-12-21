//! The panel is drawn in a single glyphon pass. Rectangles use mask glyphs,
//! so the backgrounds and graph share the text atlas and draw call.
use super::{
    Capture,
    inspector::{Inspector, Pointer, Rect, Work},
    panel,
};
use crate::context::Context;
use glyphon::{
    Attrs, Buffer, Cache, Color, ContentType, CustomGlyph, Family, FontSystem, Metrics,
    RasterizedCustomGlyph, Resolution, Shaping, SwashCache, TextArea, TextAtlas, TextRenderer,
    Viewport, Wrap,
    cosmic_text::{Align, Ellipsize, EllipsizeHeightLimit},
};
use instant::{Duration, Instant};

pub(super) struct Hud {
    fonts: FontSystem,
    cache: SwashCache,
    lines: Vec<Buffer>,
    viewport: Viewport,
    atlas: TextAtlas,
    renderer: TextRenderer,
    last: Option<(Instant, Resolution)>,
    inspector: Inspector,
}

impl Hud {
    pub fn new(ctx: &Context) -> Self {
        let mut fonts =
            FontSystem::new_with_locale_and_db("en-US".into(), glyphon::fontdb::Database::new());
        fonts
            .db_mut()
            .load_font_data(include_bytes!("../../assets/fonts/Roboto-Regular.ttf").to_vec());
        let cache = Cache::new(&ctx.device);
        let viewport = Viewport::new(&ctx.device, &cache);
        let mut atlas = TextAtlas::new(
            &ctx.device,
            &ctx.queue,
            &cache,
            ctx.config.format.add_srgb_suffix(),
        );
        let renderer = TextRenderer::new(&mut atlas, &ctx.device, Default::default(), None);
        Self {
            fonts,
            cache: SwashCache::new(),
            lines: Vec::new(),
            viewport,
            atlas,
            renderer,
            last: None,
            inspector: Inspector::default(),
        }
    }

    pub fn update(&mut self, ctx: &Context, capture: &Capture) {
        let size = Resolution {
            width: ctx.config.width,
            height: ctx.config.height,
        };
        let mut pointer = capture.pointer.lock().unwrap();
        if let Some((then, previous)) = self.last
            && size == previous
            && pointer.action.is_none()
            && !pointer.dirty
            && then.elapsed() < Duration::from_millis(200)
        {
            return;
        }
        self.last = Some((Instant::now(), size));
        pointer.fit(
            size.width as f32,
            size.height as f32,
            ctx.window.scale_factor() as f32,
        );
        let scale = pointer.scale;
        let [left, top] = pointer.origin;
        let drawing = self.layout(capture, &mut pointer);
        drop(pointer);

        let attrs = Attrs::new().family(Family::Name("Roboto"));
        let mut areas = Vec::with_capacity(drawing.text.len());
        while self.lines.len() < drawing.text.len() {
            self.lines
                .push(Buffer::new(&mut self.fonts, Metrics::new(14., 18.)));
        }
        for (i, (line, buffer)) in drawing.text.iter().zip(&mut self.lines).enumerate() {
            let Rect(x, y, w, h) = line.rect;
            let wrap = h > line.size * 2.;
            buffer.set_metrics_and_size(Metrics::new(line.size, line.size + 4.), Some(w), Some(h));
            buffer.set_wrap(if wrap { Wrap::WordOrGlyph } else { Wrap::None });
            buffer.set_ellipsize(Ellipsize::End(EllipsizeHeightLimit::Height(h)));
            buffer.set_text(
                &line.text,
                &attrs,
                Shaping::Advanced,
                line.right.then_some(Align::Right),
            );
            buffer.shape_until_scroll(&mut self.fonts, false);
            areas.push(TextArea {
                buffer,
                left: left + x * scale,
                top: top + y * scale,
                scale,
                bounds: Default::default(),
                default_color: line.color,
                custom_glyphs: if i == 0 { &drawing.shapes } else { &[] },
            });
        }
        self.viewport.update(&ctx.queue, size);
        self.atlas.trim();
        if let Err(e) = self.renderer.prepare_with_custom(
            &ctx.device,
            &ctx.queue,
            &mut self.fonts,
            &mut self.atlas,
            &self.viewport,
            areas,
            &mut self.cache,
            |r| {
                let w = usize::from(r.width);
                let h = usize::from(r.height);
                let radius = (r.id as f32 * r.scale).round().min(w.min(h) as f32 / 2.) as usize;
                let mut data = vec![255; w * h];
                for y in 0..radius {
                    for x in 0..radius {
                        let distance =
                            (radius as f32 - x as f32 - 0.5).hypot(radius as f32 - y as f32 - 0.5);
                        let alpha = ((radius as f32 + 0.5 - distance).clamp(0., 1.) * 255.) as u8;
                        for row in [y, h - 1 - y] {
                            data[row * w + x] = alpha;
                            data[row * w + w - 1 - x] = alpha;
                        }
                    }
                }
                Some(RasterizedCustomGlyph {
                    content_type: ContentType::Mask,
                    data,
                })
            },
        ) {
            log::warn!("Performance overlay preparation failed: {e}");
        }
    }

    fn layout(&mut self, capture: &Capture, pointer: &mut Pointer) -> Drawing {
        let history = capture.history.lock().unwrap();
        let jobs = Work::from(&*capture.jobs.lock().unwrap());
        self.inspector
            .update(&history.frames, &jobs, pointer.action.take());
        pointer.dirty = false;
        pointer.hits.clear();
        let mut drawing = Drawing::default();
        // Glyph positions are relative to the first text area.
        drawing.line(Rect(0., 0., 1., 18.), "", 12., Color::rgb(0, 0, 0));
        panel::paint(
            &mut drawing,
            pointer,
            &mut self.inspector,
            capture,
            &history.frames,
            &jobs,
        );
        drawing
    }

    pub fn draw(&self, pass: &mut wgpu::RenderPass<'_>) {
        if let Err(e) = self.renderer.render(&self.atlas, &self.viewport, pass) {
            log::warn!("Performance overlay draw failed: {e}");
        }
    }
}

struct Line {
    rect: Rect,
    text: String,
    size: f32,
    color: Color,
    right: bool,
}

#[derive(Default)]
pub(super) struct Drawing {
    text: Vec<Line>,
    shapes: Vec<CustomGlyph>,
}

impl Drawing {
    pub fn rect(&mut self, Rect(left, top, width, height): Rect, radius: u16, color: Color) {
        self.shapes.push(CustomGlyph {
            id: radius,
            left,
            top,
            width,
            height,
            color: Some(color),
            snap_to_physical_pixel: true,
            ..Default::default()
        });
    }

    pub fn line(&mut self, rect: Rect, text: impl Into<String>, size: f32, color: Color) {
        self.text.push(Line {
            rect,
            text: text.into(),
            size,
            color,
            right: false,
        });
    }

    pub fn right(&mut self, rect: Rect, text: impl Into<String>, size: f32, color: Color) {
        self.text.push(Line {
            rect,
            text: text.into(),
            size,
            color,
            right: true,
        });
    }
}
