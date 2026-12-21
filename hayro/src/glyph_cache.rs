use crate::Renderer;
use ab_glyph_rasterizer::{Rasterizer, point};
use kurbo::{Affine, BezPath, PathEl, Point, Rect, Shape};
use rustc_hash::FxHashMap;
use std::sync::Arc;
use vello_cpu::color::palette::css::BLACK;
use vello_cpu::color::{AlphaColor, Srgb};
use vello_cpu::peniko::{self, ImageAlphaType, ImageQuality, ImageSampler};
use vello_cpu::{Image, ImageSource, PixelMetadata, Pixmap, Tint, TintMode};

const SUBPIXEL_STEPS: f64 = 4.0;
const MAX_CACHED_SIZE: f64 = 128.0;

pub(crate) type OutlineGlyphKey = (u128, u32);
pub(crate) type GlyphCache = FxHashMap<GlyphKey, Option<Arc<CachedGlyph>>>;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct GlyphKey {
    glyph: OutlineGlyphKey,
    hinted: bool,
    linear: [u64; 4],
    subpixel: u8,
}

pub(crate) struct CachedGlyph {
    pixmap: Arc<Pixmap>,
    x: i32,
    y: i32,
}

impl Renderer<'_> {
    pub(crate) fn lookup_cached_glyph(
        &self,
        glyph: OutlineGlyphKey,
        want_hint: bool,
        transform: Affine,
    ) -> (GlyphKey, i32, i32, Option<Option<Arc<CachedGlyph>>>) {
        let [a, b, c, d, e, f] = transform.as_coeffs();
        let steps = (e * SUBPIXEL_STEPS).round() as i64;
        let x = steps.div_euclid(SUBPIXEL_STEPS as i64) as i32;
        let subpixel = steps.rem_euclid(SUBPIXEL_STEPS as i64) as u8;
        let y = f.round() as i32;
        let key = GlyphKey {
            glyph,
            hinted: want_hint,
            linear: [a.to_bits(), b.to_bits(), c.to_bits(), d.to_bits()],
            subpixel,
        };
        let cached = self.global.glyph_cache.borrow().get(&key).cloned();
        (key, x, y, cached)
    }

    pub(crate) fn insert_cached_glyph(
        &mut self,
        key: GlyphKey,
        outline: &BezPath,
        transform: Affine,
    ) -> Option<Option<Arc<CachedGlyph>>> {
        let [a, b, c, d, _, _] = transform.as_coeffs();
        let offset = f64::from(key.subpixel) / SUBPIXEL_STEPS;
        let rasterized = rasterize(
            outline,
            Affine::new([a, b, c, d, offset, 0.0]),
            &mut self.path_scratch,
        )?;
        let rasterized = rasterized.map(Arc::new);
        self.global
            .glyph_cache
            .borrow_mut()
            .insert(key, rasterized.clone());
        Some(rasterized)
    }

    pub(crate) fn draw_cached_glyph(
        &mut self,
        cached: &CachedGlyph,
        x: i32,
        y: i32,
    ) {
        let (width, height) = (cached.pixmap.width(), cached.pixmap.height());
        self.ctx.set_transform(Affine::translate((
            f64::from(x) + f64::from(cached.x),
            f64::from(y) + f64::from(cached.y),
        )));
        self.last_solid_paint = None;
        self.ctx.set_paint(Image {
            image: ImageSource::Pixmap(cached.pixmap.clone()),
            sampler: ImageSampler {
                x_extend: peniko::Extend::Pad,
                y_extend: peniko::Extend::Pad,
                quality: ImageQuality::Low,
                alpha: 1.0,
            },
        });
        self.ctx
            .fill_rect(&Rect::new(0.0, 0.0, f64::from(width), f64::from(height)));
    }
}

pub(crate) fn glyph_tint(color: AlphaColor<Srgb>) -> Option<Tint> {
    (color != BLACK).then_some(Tint {
        color,
        mode: TintMode::AlphaMask,
    })
}

fn rasterize(
    outline: &BezPath,
    transform: Affine,
    scratch: &mut BezPath,
) -> Option<Option<CachedGlyph>> {
    scratch.truncate(0);
    for &el in outline.elements() {
        let transformed = match el {
            PathEl::MoveTo(p) => PathEl::MoveTo(transform * p),
            PathEl::LineTo(p) => PathEl::LineTo(transform * p),
            PathEl::QuadTo(p1, p2) => PathEl::QuadTo(transform * p1, transform * p2),
            PathEl::CurveTo(p1, p2, p3) => {
                PathEl::CurveTo(transform * p1, transform * p2, transform * p3)
            }
            PathEl::ClosePath => PathEl::ClosePath,
        };
        scratch.push(transformed);
    }
    let bbox = scratch.bounding_box();

    if bbox.width() > MAX_CACHED_SIZE || bbox.height() > MAX_CACHED_SIZE {
        return None;
    }

    if bbox.is_zero_area() {
        return Some(None);
    }

    let x0 = bbox.x0.floor();
    let y0 = bbox.y0.floor();
    let width = (bbox.x1.ceil() - x0) as u16;
    let height = (bbox.y1.ceil() - y0) as u16;

    let mut rasterizer = Rasterizer::new(usize::from(width), usize::from(height));
    let to_point = |p: Point| point((p.x - x0) as f32, (p.y - y0) as f32);
    let mut start = Point::ZERO;
    let mut last = Point::ZERO;

    for el in scratch.elements() {
        match *el {
            PathEl::MoveTo(p) => {
                if last != start {
                    rasterizer.draw_line(to_point(last), to_point(start));
                }
                start = p;
                last = p;
            }
            PathEl::LineTo(p) => {
                rasterizer.draw_line(to_point(last), to_point(p));
                last = p;
            }
            PathEl::QuadTo(p1, p2) => {
                rasterizer.draw_quad(to_point(last), to_point(p1), to_point(p2));
                last = p2;
            }
            PathEl::CurveTo(p1, p2, p3) => {
                rasterizer.draw_cubic(to_point(last), to_point(p1), to_point(p2), to_point(p3));
                last = p3;
            }
            PathEl::ClosePath => {
                if last != start {
                    rasterizer.draw_line(to_point(last), to_point(start));
                }
                last = start;
            }
        }
    }

    if last != start {
        rasterizer.draw_line(to_point(last), to_point(start));
    }

    // TODO: Store a single coverage channel once vello supports one-channel images.
    let mut data = vec![0; usize::from(width) * usize::from(height) * 4];
    rasterizer.for_each_pixel(|idx, coverage| {
        data[idx * 4 + 3] = (coverage.min(1.0) * 255.0).round() as u8;
    });

    let pixmap = Pixmap::from_parts(
        data,
        width,
        height,
        PixelMetadata {
            may_have_transparency: true,
            alpha_type: ImageAlphaType::AlphaPremultiplied,
        },
    );

    Some(Some(CachedGlyph {
        pixmap: Arc::new(pixmap),
        x: x0 as i32,
        y: y0 as i32,
    }))
}
