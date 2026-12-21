use crate::Renderer;
use crate::scale::FastDownscalePlan;
use fearless_simd::{Level, Select, Simd, SimdBase, SimdInto, mask8x32, u8x32, u16x16};
use hayro_interpret::util::x_y_advances;
use hayro_interpret::{CacheKey, FillRule, ImageData, ImageDrawProps, LumaData, Paint, RgbData};
use kurbo::{Affine, Rect};
use pic_scale::{
    ImageSize, ImageStore, ImageStoreMut, PicScaleError, Resampling, ResamplingFunction, Scaler,
};
use rustc_hash::FxHashMap;
use std::cell::RefCell;
use std::sync::Arc;
use vello_cpu::peniko::{Compose, Fill, ImageQuality, ImageSampler, Mix};
use vello_cpu::{Image, ImageSource, Mask, PixelMetadata, Pixmap, peniko};

// Hermite has no negative weights, so resampled premultiplied color never exceeds alpha.
pub(super) const RESAMPLING_FUNCTION: ResamplingFunction = ResamplingFunction::Hermite;

const MAX_IMAGE_CACHE_ENTRY_BYTES: usize = 4 * 1024 * 1024;
const MAX_IMAGE_CACHE_TOTAL_BYTES: usize = 32 * 1024 * 1024;
const MAX_PLAN_CACHE_ENTRIES: usize = 256;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct ImageCacheKey {
    stream_key: u128,
    width: u32,
    height: u32,
    // Present iff `needs_resize_hint`; carries the exact decode hint so draws on
    // opposite sides of reduced-decode cutoffs (e.g. JPEG 3x/6x) cannot alias.
    decode_hint: Option<(u32, u32)>,
    in_type3_glyph: bool,
    force_interpolate: bool,
    stencil_rgb: Option<[u8; 3]>,
}

#[derive(Clone)]
struct CachedImage {
    pixmap: Arc<Pixmap>,
    additional_transform: Affine,
    quality: ImageQuality,
}

#[derive(Default)]
pub(crate) struct ImageCache {
    entries: FxHashMap<ImageCacheKey, CachedImage>,
    total_bytes: usize,
}

impl ImageCache {
    fn get(&self, key: &ImageCacheKey) -> Option<CachedImage> {
        self.entries.get(key).cloned()
    }

    fn insert(&mut self, key: ImageCacheKey, value: CachedImage) {
        let bytes =
            usize::from(value.pixmap.width()) * usize::from(value.pixmap.height()) * 4;
        if bytes > MAX_IMAGE_CACHE_ENTRY_BYTES {
            return;
        }
        if self.total_bytes + bytes > MAX_IMAGE_CACHE_TOTAL_BYTES {
            self.entries.clear();
            self.total_bytes = 0;
        }
        if self.entries.insert(key, value).is_none() {
            self.total_bytes += bytes;
        }
    }
}

type PlanKey = (u32, u32, u32, u32);

#[derive(Default)]
pub(crate) struct PlanCache {
    fast: FxHashMap<PlanKey, Option<Arc<FastDownscalePlan>>>,
    planar: FxHashMap<PlanKey, Arc<Resampling<u8, 1>>>,
    rgb: FxHashMap<PlanKey, Arc<Resampling<u8, 3>>>,
    rgba: FxHashMap<PlanKey, Arc<Resampling<u8, 4>>>,
}

#[derive(Clone, Copy)]
enum ImagePixelFormat {
    Luma,
    Rgb,
    PremultipliedRgba,
}

struct SolidColorImage {
    color: [u8; 3],
    width: u32,
    height: u32,
    interpolate: bool,
}

enum RenderImageData {
    Rgb(RgbData),
    Luma(LumaData),
    Solid(SolidColorImage),
}

impl From<ImageData> for RenderImageData {
    fn from(value: ImageData) -> Self {
        match value {
            ImageData::Rgb(rgb) => Self::Rgb(rgb),
            ImageData::Luma(luma) => Self::Luma(luma),
        }
    }
}

impl From<RgbData> for RenderImageData {
    fn from(value: RgbData) -> Self {
        Self::Rgb(value)
    }
}

impl RenderImageData {
    fn width(&self) -> u32 {
        match self {
            Self::Rgb(d) => d.width,
            Self::Luma(d) => d.width,
            Self::Solid(d) => d.width,
        }
    }

    fn height(&self) -> u32 {
        match self {
            Self::Rgb(d) => d.height,
            Self::Luma(d) => d.height,
            Self::Solid(d) => d.height,
        }
    }

    fn interpolate(&self) -> bool {
        match self {
            Self::Rgb(d) => d.interpolate,
            Self::Luma(d) => d.interpolate,
            Self::Solid(d) => d.interpolate,
        }
    }
}

impl Renderer<'_> {
    fn draw_image_with_alpha_mask(&mut self, image_data: RenderImageData, alpha_data: LumaData) {
        let img_width = image_data.width();
        let img_height = image_data.height();
        let image_transform = *self.ctx.transform();
        let mask_transform = image_transform
            * Affine::scale_non_uniform(
                img_width as f64 / alpha_data.width as f64,
                img_height as f64 / alpha_data.height as f64,
            );
        let mask_image = SolidColorImage {
            color: [0; 3],
            width: alpha_data.width,
            height: alpha_data.height,
            interpolate: alpha_data.interpolate,
        };

        let (page_w, page_h) = (self.ctx.width(), self.ctx.height());
        let page_area = u64::from(page_w) * u64::from(page_h);
        if page_area >= 1_000_000
            && !self.has_soft_mask
            && self.ctx.blend_mode() == peniko::BlendMode::default()
        {
            let device_bbox = image_transform
                .transform_rect_bbox(Rect::new(0.0, 0.0, img_width as f64, img_height as f64))
                .inflate(2.0, 2.0)
                .intersect(Rect::new(0.0, 0.0, f64::from(page_w), f64::from(page_h)));
            let x0 = device_bbox.x0.floor().clamp(0.0, f64::from(page_w)) as u16;
            let y0 = device_bbox.y0.floor().clamp(0.0, f64::from(page_h)) as u16;
            let x1 = device_bbox.x1.ceil().clamp(0.0, f64::from(page_w)) as u16;
            let y1 = device_bbox.y1.ceil().clamp(0.0, f64::from(page_h)) as u16;
            let bw = x1.saturating_sub(x0);
            let bh = y1.saturating_sub(y0);
            if bw == 0 || bh == 0 {
                return;
            }

            if u64::from(bw) * u64::from(bh) * 2 < page_area {
                let shift = Affine::translate((-f64::from(x0), -f64::from(y0)));
                let mut sub_ctx = self.child_context(bw, bh);
                sub_ctx.set_aliasing_threshold(Some(1));
                let mut sub_renderer = Renderer::new(&mut sub_ctx, self.global);
                sub_renderer.in_type3_glyph = self.in_type3_glyph;
                sub_renderer.ctx.push_layer(None, None, None, None, None);
                sub_renderer.ctx.set_transform(shift * image_transform);
                sub_renderer.draw_image(image_data, None);
                sub_renderer.ctx.push_layer(
                    None,
                    Some(peniko::BlendMode::new(Mix::Normal, Compose::DestIn)),
                    None,
                    None,
                    None,
                );
                sub_renderer.ctx.set_transform(shift * mask_transform);
                sub_renderer.draw_image(RenderImageData::Solid(mask_image), Some(alpha_data));
                sub_renderer.ctx.pop_layer();
                sub_renderer.ctx.pop_layer();
                sub_renderer.ctx.flush();

                let mut out_pix = Pixmap::new(bw, bh);
                let mut resources = vello_cpu::Resources::default();
                sub_renderer.ctx.render(&mut out_pix, &mut resources);

                self.ctx.set_paint_transform(Affine::IDENTITY);
                self.draw_pixmap(
                    Arc::new(out_pix),
                    ImageQuality::Low,
                    Affine::translate((f64::from(x0), f64::from(y0))),
                );
                self.ctx.set_transform(image_transform);
                return;
            }
        }

        self.ctx.push_layer(None, None, None, None, None);
        self.ctx.set_transform(image_transform);
        self.draw_image(image_data, None);

        self.ctx.push_layer(
            None,
            Some(peniko::BlendMode::new(Mix::Normal, Compose::DestIn)),
            None,
            None,
            None,
        );
        self.ctx.set_transform(mask_transform);
        // No recursion: the solid image's size and interpolation always match `alpha_data`.
        self.draw_image(RenderImageData::Solid(mask_image), Some(alpha_data));
        self.ctx.pop_layer();
        self.ctx.pop_layer();
        self.ctx.set_transform(image_transform);
    }

    fn draw_image(
        &mut self,
        image_data: impl Into<RenderImageData>,
        alpha_data: Option<LumaData>,
    ) -> Option<CachedImage> {
        let mut image_data = image_data.into();
        let mut alpha_data = alpha_data;
        let mut cur_transform = *self.ctx.transform();
        let mut additional_transform = Affine::IDENTITY;

        let (x_scale, y_scale) = {
            let (x, y) = x_y_advances(&cur_transform);
            (x.length() as f32, y.length() as f32)
        };
        let mut img_width = image_data.width();
        let mut img_height = image_data.height();
        let interpolate = image_data.interpolate() || self.global.force_image_interpolation;

        if let Some(a) = &alpha_data
            && (a.width != img_width
                || a.height != img_height
                || (a.interpolate || self.global.force_image_interpolation) != interpolate)
        {
            self.draw_image_with_alpha_mask(image_data, alpha_data.unwrap());
            return None;
        }

        let mut quality = if interpolate {
            ImageQuality::Medium
        } else {
            ImageQuality::Low
        };

        let has_alpha = alpha_data.is_some();
        let mut may_have_transparency = has_alpha;
        let needs_resize = x_scale < 1.0 || y_scale < 1.0;

        // Crop large axis-aligned images to visible bounds without altering resampling phase.
        let mut was_cropped = false;
        let mut resize_subrect: Option<(usize, usize, usize, usize)> = None;
        let (new_width, new_height) = if needs_resize {
            let w = (img_width as f32 * x_scale)
                .ceil()
                .max(1.0)
                .min((u16::MAX / 2) as f32) as u32;
            let h = (img_height as f32 * y_scale)
                .ceil()
                .max(1.0)
                .min((u16::MAX / 2) as f32) as u32;
            if self.in_type3_glyph {
                quality = ImageQuality::High;
            }
            (w, h)
        } else {
            (img_width, img_height)
        };

        if !self.in_type3_glyph && u64::from(img_width) * u64::from(img_height) >= 65_536 {
            let [a, b, c, d, _, _] = cur_transform.as_coeffs();
            let axis_aligned = (b == 0.0 && c == 0.0 && a != 0.0 && d != 0.0)
                || (a == 0.0 && d == 0.0 && b != 0.0 && c != 0.0);
            if axis_aligned {
                let mut vis =
                    Rect::new(0.0, 0.0, f64::from(self.ctx.width()), f64::from(self.ctx.height()));
                for r in self.clip_stack.iter().flatten() {
                    vis = vis.intersect(r.abs());
                }
                if vis.width() <= 0.0 || vis.height() <= 0.0 {
                    return None;
                }
                if !needs_resize {
                    let src_rect = cur_transform
                        .inverse()
                        .transform_rect_bbox(vis.inflate(2.0, 2.0))
                        .inflate(2.0, 2.0);
                    let sx0 = src_rect.x0.floor().clamp(0.0, f64::from(img_width)) as u32;
                    let sy0 = src_rect.y0.floor().clamp(0.0, f64::from(img_height)) as u32;
                    let sx1 = src_rect.x1.ceil().clamp(0.0, f64::from(img_width)) as u32;
                    let sy1 = src_rect.y1.ceil().clamp(0.0, f64::from(img_height)) as u32;
                    if sx0 >= sx1 || sy0 >= sy1 {
                        return None;
                    }
                    let cw = sx1 - sx0;
                    let ch = sy1 - sy0;
                    if u64::from(cw) * u64::from(ch) * 4
                        < u64::from(img_width) * u64::from(img_height) * 3
                    {
                        let ok = crop_render_image(&mut image_data, sx0, sy0, cw, ch)
                            && match &mut alpha_data {
                                Some(alpha) => crop_luma_data(alpha, sx0, sy0, cw, ch),
                                None => true,
                            };
                        if ok {
                            cur_transform *= Affine::translate((f64::from(sx0), f64::from(sy0)));
                            img_width = cw;
                            img_height = ch;
                            was_cropped = true;
                        }
                    }
                } else if interpolate {
                    let out_to_dev = cur_transform
                        * Affine::scale_non_uniform(
                            f64::from(img_width) / f64::from(new_width),
                            f64::from(img_height) / f64::from(new_height),
                        );
                    let dst_rect = out_to_dev
                        .inverse()
                        .transform_rect_bbox(vis.inflate(2.0, 2.0))
                        .inflate(2.0, 2.0);
                    let dx0 = dst_rect.x0.floor().clamp(0.0, f64::from(new_width)) as usize;
                    let dy0 = dst_rect.y0.floor().clamp(0.0, f64::from(new_height)) as usize;
                    let dx1 = dst_rect.x1.ceil().clamp(0.0, f64::from(new_width)) as usize;
                    let dy1 = dst_rect.y1.ceil().clamp(0.0, f64::from(new_height)) as usize;
                    if dx0 >= dx1 || dy0 >= dy1 {
                        return None;
                    }
                    let ow = dx1 - dx0;
                    let oh = dy1 - dy0;
                    if (ow as u64) * (oh as u64) * 4
                        < u64::from(new_width) * u64::from(new_height) * 3
                    {
                        resize_subrect = Some((dx0, dy0, ow, oh));
                    }
                }
            }
        }

        let mut needs_premultiplication = has_alpha;
        let mut rgba_data = if matches!(&image_data, RenderImageData::Solid(_)) && has_alpha {
            let RenderImageData::Solid(solid) = image_data else {
                unreachable!()
            };
            let alpha = alpha_data.unwrap();

            let alpha_data = if !needs_resize {
                alpha.data
            } else {
                let (resized_alpha, used_sub) = resize_image_data(
                    self.global.level,
                    &self.global.scaler,
                    &self.global.plan_cache,
                    alpha.data,
                    img_width,
                    img_height,
                    new_width,
                    new_height,
                    resize_subrect,
                    ImagePixelFormat::Luma,
                );
                additional_transform = Affine::scale_non_uniform(
                    img_width as f64 / new_width as f64,
                    img_height as f64 / new_height as f64,
                );
                if let Some((dx0, dy0, ow, oh)) = used_sub {
                    additional_transform *= Affine::translate((dx0 as f64, dy0 as f64));
                    img_width = ow as u32;
                    img_height = oh as u32;
                    was_cropped = true;
                } else {
                    img_width = new_width;
                    img_height = new_height;
                }
                resized_alpha
            };

            // Fuse premultiplication directly into RGBA packing (avoids a full-buffer pass).
            needs_premultiplication = false;
            let [r, g, b] = solid.color;
            let mut out = vec![0; alpha_data.len() * 4];
            if r == 0 && g == 0 && b == 0 {
                for (dst, &a) in out.as_chunks_mut::<4>().0.iter_mut().zip(&alpha_data) {
                    *dst = [0, 0, 0, a];
                }
            } else if r == 255 && g == 255 && b == 255 {
                for (dst, &a) in out.as_chunks_mut::<4>().0.iter_mut().zip(&alpha_data) {
                    *dst = [a, a, a, a];
                }
            } else {
                let (r16, g16, b16) = (u16::from(r), u16::from(g), u16::from(b));
                for (dst, &a) in out.as_chunks_mut::<4>().0.iter_mut().zip(&alpha_data) {
                    let a16 = u16::from(a);
                    *dst = [
                        div_255(r16 * a16) as u8,
                        div_255(g16 * a16) as u8,
                        div_255(b16 * a16) as u8,
                        a,
                    ];
                }
            }
            out
        } else if matches!(&image_data, RenderImageData::Luma(_)) && !has_alpha {
            let RenderImageData::Luma(luma) = image_data else {
                unreachable!()
            };

            let luma_data = if !needs_resize {
                luma.data
            } else {
                let (resized, used_sub) = resize_image_data(
                    self.global.level,
                    &self.global.scaler,
                    &self.global.plan_cache,
                    luma.data,
                    img_width,
                    img_height,
                    new_width,
                    new_height,
                    resize_subrect,
                    ImagePixelFormat::Luma,
                );
                additional_transform = Affine::scale_non_uniform(
                    img_width as f64 / new_width as f64,
                    img_height as f64 / new_height as f64,
                );
                if let Some((dx0, dy0, ow, oh)) = used_sub {
                    additional_transform *= Affine::translate((dx0 as f64, dy0 as f64));
                    img_width = ow as u32;
                    img_height = oh as u32;
                    was_cropped = true;
                } else {
                    img_width = new_width;
                    img_height = new_height;
                }
                resized
            };

            let mut out = vec![0; luma_data.len() * 4];
            for (out, g) in out.as_chunks_mut::<4>().0.iter_mut().zip(&luma_data) {
                *out = [*g, *g, *g, 255];
            }
            out
        } else if matches!(&image_data, RenderImageData::Luma(_)) && has_alpha {
            let RenderImageData::Luma(luma) = image_data else {
                unreachable!()
            };
            let alpha = alpha_data.unwrap();

            if !needs_resize {
                let mut out = vec![0; luma.data.len() * 4];
                for ((dst, &g), &a) in out
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(&luma.data)
                    .zip(&alpha.data)
                {
                    *dst = [g, g, g, a];
                }
                out
            } else {
                let (resized, used_sub) = downscale_with_alpha::<1>(
                    self.global.level,
                    &self.global.scaler,
                    &self.global.plan_cache,
                    luma.data,
                    alpha.data,
                    img_width,
                    img_height,
                    new_width,
                    new_height,
                    resize_subrect,
                );
                additional_transform = Affine::scale_non_uniform(
                    img_width as f64 / new_width as f64,
                    img_height as f64 / new_height as f64,
                );
                if let Some((dx0, dy0, ow, oh)) = used_sub {
                    additional_transform *= Affine::translate((dx0 as f64, dy0 as f64));
                    img_width = ow as u32;
                    img_height = oh as u32;
                    was_cropped = true;
                } else {
                    img_width = new_width;
                    img_height = new_height;
                }
                needs_premultiplication = false;
                resized
            }
        } else if matches!(&image_data, RenderImageData::Rgb(_)) && needs_resize {
            let RenderImageData::Rgb(rgb) = image_data else {
                unreachable!()
            };

            let (resized, used_sub) = if let Some(alpha) = alpha_data {
                needs_premultiplication = false;
                downscale_with_alpha::<3>(
                    self.global.level,
                    &self.global.scaler,
                    &self.global.plan_cache,
                    rgb.data,
                    alpha.data,
                    img_width,
                    img_height,
                    new_width,
                    new_height,
                    resize_subrect,
                )
            } else {
                let (resized, used_sub) = resize_image_data(
                    self.global.level,
                    &self.global.scaler,
                    &self.global.plan_cache,
                    rgb.data,
                    img_width,
                    img_height,
                    new_width,
                    new_height,
                    resize_subrect,
                    ImagePixelFormat::Rgb,
                );
                (pack_rgb_opaque(&resized), used_sub)
            };
            additional_transform = Affine::scale_non_uniform(
                img_width as f64 / new_width as f64,
                img_height as f64 / new_height as f64,
            );
            if let Some((dx0, dy0, ow, oh)) = used_sub {
                additional_transform *= Affine::translate((dx0 as f64, dy0 as f64));
                img_width = ow as u32;
                img_height = oh as u32;
                was_cropped = true;
            } else {
                img_width = new_width;
                img_height = new_height;
            }
            resized
        } else {
            let (rgb_data, alpha_data) = match image_data {
                RenderImageData::Rgb(rgb) => (rgb.data, alpha_data.map(|a| a.data)),
                RenderImageData::Luma(luma) => {
                    let mut rgb = vec![0; luma.data.len() * 3];
                    for (rgb, g) in rgb.as_chunks_mut::<3>().0.iter_mut().zip(&luma.data) {
                        *rgb = [*g, *g, *g];
                    }
                    (rgb, alpha_data.map(|a| a.data))
                }
                RenderImageData::Solid(solid) => {
                    let rgb = solid
                        .color
                        .repeat(solid.width as usize * solid.height as usize);
                    (rgb, alpha_data.map(|a| a.data))
                }
            };

            let mut rgba_data = match alpha_data {
                None => pack_rgb_opaque(&rgb_data),
                Some(alpha) => pack_rgb_alpha(&rgb_data, &alpha),
            };

            if !needs_resize {
                rgba_data
            } else {
                premultiply_rgba(self.global.level, &mut rgba_data);

                needs_premultiplication = false;
                let (resized, used_sub) = resize_image_data(
                    self.global.level,
                    &self.global.scaler,
                    &self.global.plan_cache,
                    rgba_data,
                    img_width,
                    img_height,
                    new_width,
                    new_height,
                    resize_subrect,
                    ImagePixelFormat::PremultipliedRgba,
                );
                additional_transform = Affine::scale_non_uniform(
                    img_width as f64 / new_width as f64,
                    img_height as f64 / new_height as f64,
                );
                if let Some((dx0, dy0, ow, oh)) = used_sub {
                    additional_transform *= Affine::translate((dx0 as f64, dy0 as f64));
                    img_width = ow as u32;
                    img_height = oh as u32;
                    was_cropped = true;
                } else {
                    img_width = new_width;
                    img_height = new_height;
                }
                resized
            }
        };

        if needs_premultiplication {
            premultiply_rgba(self.global.level, &mut rgba_data);
        }

        // Pad Type3 glyph images with transparent pixels so edge sampling doesn't make them look bold.
        if self.in_type3_glyph {
            let row_bytes = img_width as usize * 4;
            let padded_row_bytes = row_bytes + 16;
            let mut padded_image = vec![0; padded_row_bytes * (img_height as usize + 4)];
            for (row_idx, row) in rgba_data.chunks_exact(row_bytes).enumerate() {
                let dst_start = (row_idx + 2) * padded_row_bytes + 8;
                padded_image[dst_start..dst_start + row_bytes].copy_from_slice(row);
            }
            img_width += 4;
            img_height += 4;
            additional_transform *= Affine::translate((-2.0, -2.0));
            may_have_transparency = true;

            rgba_data = padded_image;
        }

        let pixmap = Arc::new(Pixmap::from_parts(
            rgba_data,
            img_width as u16,
            img_height as u16,
            PixelMetadata {
                may_have_transparency,
                ..Default::default()
            },
        ));

        self.draw_pixmap(
            pixmap.clone(),
            quality,
            cur_transform * additional_transform,
        );

        if was_cropped {
            return None;
        }

        Some(CachedImage {
            pixmap,
            additional_transform,
            quality,
        })
    }

    fn draw_pixmap(&mut self, pixmap: Arc<Pixmap>, quality: ImageQuality, transform: Affine) {
        let (width, height) = (pixmap.width(), pixmap.height());
        let image = Image {
            image: ImageSource::Pixmap(pixmap),
            sampler: ImageSampler {
                x_extend: peniko::Extend::Pad,
                y_extend: peniko::Extend::Pad,
                quality,
                alpha: 1.0,
            },
        };

        self.last_solid_paint = None;
        self.ctx.set_transform(transform);
        self.ctx.set_paint(image);
        self.ctx
            .fill_rect(&Rect::new(0.0, 0.0, width as f64, height as f64));
    }

    pub(super) fn draw_pdf_image<'a>(
        &mut self,
        image: hayro_interpret::Image<'a, '_>,
        props: ImageDrawProps<'a>,
    ) {
        let local = Rect::new(0.0, 0.0, image.width() as f64, image.height() as f64);
        if self.misses_target(props.transform.transform_rect_bbox(local)) {
            return;
        }

        self.apply_image_props(&props);
        let mut transform = props.transform;
        self.ctx.set_paint_transform(Affine::IDENTITY);
        self.ctx.set_aliasing_threshold(Some(1));

        let orig_w = image.width();
        let orig_h = image.height();
        let (x, y) = x_y_advances(&transform);
        let x_scale = x.length() as f32;
        let y_scale = y.length() as f32;
        let target_width = (x.length() * orig_w as f64).ceil() as u32;
        let target_height = (y.length() * orig_h as f64).ceil() as u32;
        let needs_resize_hint = x_scale < 1.0 || y_scale < 1.0;
        let decode_hint = needs_resize_hint.then_some((target_width, target_height));
        let key_w = if needs_resize_hint {
            (orig_w as f32 * x_scale)
                .ceil()
                .max(1.0)
                .min((u16::MAX / 2) as f32) as u32
        } else {
            orig_w
        };
        let key_h = if needs_resize_hint {
            (orig_h as f32 * y_scale)
                .ceil()
                .max(1.0)
                .min((u16::MAX / 2) as f32) as u32
        } else {
            orig_h
        };

        match image {
            hayro_interpret::Image::Stencil(s) => {
                if let Paint::Color(c) = s.paint() {
                    let color = c.to_rgba().to_rgba8();
                    let cache_key = ImageCacheKey {
                        stream_key: s.cache_key(),
                        width: key_w,
                        height: key_h,
                        decode_hint,
                        in_type3_glyph: self.in_type3_glyph,
                        force_interpolate: self.global.force_image_interpolation,
                        stencil_rgb: Some([color[0], color[1], color[2]]),
                    };
                    if let Some(cached) = self.global.image_cache.borrow().get(&cache_key) {
                        let alpha = color[3];
                        let blend_mode = self.ctx.blend_mode();
                        let push_layer =
                            alpha != 255 || blend_mode != peniko::BlendMode::default();
                        self.ctx.set_transform(transform);
                        if push_layer {
                            self.ctx.push_layer(
                                None,
                                Some(blend_mode),
                                Some(alpha as f32 / 255.0),
                                None,
                                None,
                            );
                        }
                        let old_rule = *self.ctx.fill_rule();
                        self.ctx.set_fill_rule(Fill::NonZero);
                        self.draw_pixmap(
                            cached.pixmap,
                            cached.quality,
                            transform * cached.additional_transform,
                        );
                        if push_layer {
                            self.ctx.pop_layer();
                        }
                        self.ctx.set_fill_rule(old_rule);
                        self.ctx
                            .set_aliasing_threshold(self.global.aliasing_threshold);
                        return;
                    }
                }

                s.with_stencil(
                    |stencil, paint| {
                        let can_cache = stencil.scale_factors == (1.0, 1.0)
                            && stencil.width == orig_w
                            && stencil.height == orig_h;
                        transform *= Affine::scale_non_uniform(
                            stencil.scale_factors.0 as f64,
                            stencil.scale_factors.1 as f64,
                        );

                        match paint {
                            Paint::Color(c) => {
                                let color = c.to_rgba().to_rgba8();
                                let alpha = color[3];

                                let blend_mode = self.ctx.blend_mode();
                                let push_layer =
                                    alpha != 255 || blend_mode != peniko::BlendMode::default();
                                self.ctx.set_transform(transform);
                                if push_layer {
                                    self.ctx.push_layer(
                                        None,
                                        Some(blend_mode),
                                        Some(alpha as f32 / 255.0),
                                        None,
                                        None,
                                    );
                                }
                                let old_rule = *self.ctx.fill_rule();
                                self.ctx.set_fill_rule(Fill::NonZero);

                                let drawn = self.draw_image(
                                    RenderImageData::Solid(SolidColorImage {
                                        color: [color[0], color[1], color[2]],
                                        width: stencil.width,
                                        height: stencil.height,
                                        interpolate: stencil.interpolate,
                                    }),
                                    Some(stencil),
                                );
                                if can_cache && let Some(cached) = drawn {
                                    let cache_key = ImageCacheKey {
                                        stream_key: s.cache_key(),
                                        width: key_w,
                                        height: key_h,
                                        decode_hint,
                                        in_type3_glyph: self.in_type3_glyph,
                                        force_interpolate: self.global.force_image_interpolation,
                                        stencil_rgb: Some([color[0], color[1], color[2]]),
                                    };
                                    self.global
                                        .image_cache
                                        .borrow_mut()
                                        .insert(cache_key, cached);
                                }

                                if push_layer {
                                    self.ctx.pop_layer();
                                }

                                self.ctx.set_fill_rule(old_rule);
                            }
                            Paint::Pattern(_) => {
                                let (width, height) = (self.ctx.width(), self.ctx.height());
                                let stencil_rect = Rect::new(
                                    0.0,
                                    0.0,
                                    stencil.width as f64,
                                    stencil.height as f64,
                                );
                                let page_rect =
                                    Rect::new(0.0, 0.0, f64::from(width), f64::from(height));
                                let clipped = transform
                                    .transform_rect_bbox(stencil_rect)
                                    .inflate(1.0, 1.0)
                                    .intersect(page_rect);
                                let x0 = clipped.x0.floor().clamp(0.0, f64::from(width)) as u16;
                                let y0 = clipped.y0.floor().clamp(0.0, f64::from(height)) as u16;
                                let x1 = clipped.x1.ceil().clamp(0.0, f64::from(width)) as u16;
                                let y1 = clipped.y1.ceil().clamp(0.0, f64::from(height)) as u16;
                                let bw = x1.saturating_sub(x0);
                                let bh = y1.saturating_sub(y0);
                                if bw == 0 || bh == 0 {
                                    return;
                                }

                                let shift = Affine::translate((-f64::from(x0), -f64::from(y0)));
                                let sub_transform = shift * transform;

                                let mask_pix = {
                                    let mask_solid = SolidColorImage {
                                        color: [255, 255, 255],
                                        width: stencil.width,
                                        height: stencil.height,
                                        interpolate: stencil.interpolate,
                                    };
                                    let mut ctx = self.child_context(bw, bh);
                                    let mut sub_renderer = Renderer::new(&mut ctx, self.global);
                                    let mut sub_pix = Pixmap::new(bw, bh);
                                    sub_renderer.ctx.set_transform(sub_transform);
                                    sub_renderer.draw_image(
                                        RenderImageData::Solid(mask_solid),
                                        Some(stencil),
                                    );
                                    sub_renderer.ctx.flush();
                                    let mut resources = vello_cpu::Resources::default();
                                    sub_renderer.ctx.render(&mut sub_pix, &mut resources);
                                    sub_pix
                                };

                                let mut pat_ctx = self.child_context(bw, bh);
                                pat_ctx.set_aliasing_threshold(Some(1));
                                let mut pat_renderer = Renderer::new(&mut pat_ctx, self.global);
                                pat_renderer.ctx.push_layer(
                                    None,
                                    None,
                                    None,
                                    Some(Mask::new_luminance(&mask_pix)),
                                    None,
                                );
                                pat_renderer.ctx.set_transform(sub_transform);

                                // Translate pattern/tiling coordinates into the cropped sub-canvas.
                                let shifted_paint = match paint {
                                    Paint::Pattern(p) => {
                                        let mut p = (**p).clone();
                                        match &mut p {
                                            hayro_interpret::pattern::Pattern::Shading(s) => {
                                                s.matrix = shift * s.matrix;
                                                if let Some(cp) = s.shading.clip_path.clone() {
                                                    Arc::make_mut(&mut s.shading).clip_path =
                                                        Some(shift * cp);
                                                }
                                            }
                                            hayro_interpret::pattern::Pattern::Tiling(t) => {
                                                t.matrix = shift * t.matrix;
                                            }
                                        }
                                        Paint::Pattern(Box::new(p))
                                    }
                                    other => other.clone(),
                                };
                                let clip_path =
                                    pat_renderer.set_paint(&shifted_paint, || stencil_rect, false);
                                if let Some(clip_path) = clip_path.as_ref() {
                                    pat_renderer.push_clip_path_inner(clip_path, FillRule::NonZero);
                                }
                                pat_renderer.ctx.fill_rect(&stencil_rect);
                                if clip_path.is_some() {
                                    pat_renderer.ctx.pop_clip();
                                }
                                pat_renderer.ctx.pop_layer();
                                pat_renderer.ctx.flush();

                                let mut out_pix = Pixmap::new(bw, bh);
                                let mut resources = vello_cpu::Resources::default();
                                pat_renderer.ctx.render(&mut out_pix, &mut resources);

                                self.ctx.set_paint_transform(Affine::IDENTITY);
                                self.draw_pixmap(
                                    Arc::new(out_pix),
                                    ImageQuality::Low,
                                    Affine::translate((f64::from(x0), f64::from(y0))),
                                );
                            }
                        };
                    },
                    Some((target_width, target_height)),
                );
            }
            hayro_interpret::Image::Raster(r) => {
                let cacheable = !r.has_transfer_function();
                let cache_key = cacheable.then(|| ImageCacheKey {
                    stream_key: r.cache_key(),
                    width: key_w,
                    height: key_h,
                    decode_hint,
                    in_type3_glyph: self.in_type3_glyph,
                    force_interpolate: self.global.force_image_interpolation,
                    stencil_rgb: None,
                });
                if let Some(key) = cache_key
                    && let Some(cached) = self.global.image_cache.borrow().get(&key)
                {
                    self.draw_pixmap(
                        cached.pixmap,
                        cached.quality,
                        transform * cached.additional_transform,
                    );
                    self.ctx
                        .set_aliasing_threshold(self.global.aliasing_threshold);
                    return;
                }

                let pre_crop = if !needs_resize_hint
                    && !self.in_type3_glyph
                    && !r.has_mask()
                    && u64::from(orig_w) * u64::from(orig_h) >= 65_536
                {
                    let [a, b, c, d, _, _] = transform.as_coeffs();
                    let axis_aligned = (b == 0.0 && c == 0.0 && a != 0.0 && d != 0.0)
                        || (a == 0.0 && d == 0.0 && b != 0.0 && c != 0.0);
                    if axis_aligned {
                        let mut vis = Rect::new(
                            0.0,
                            0.0,
                            f64::from(self.ctx.width()),
                            f64::from(self.ctx.height()),
                        );
                        for r in self.clip_stack.iter().flatten() {
                            vis = vis.intersect(r.abs());
                        }
                        if vis.width() <= 0.0 || vis.height() <= 0.0 {
                            self.ctx
                                .set_aliasing_threshold(self.global.aliasing_threshold);
                            return;
                        }
                        let src_rect = transform
                            .inverse()
                            .transform_rect_bbox(vis.inflate(2.0, 2.0))
                            .inflate(2.0, 2.0);
                        let sx0 = src_rect.x0.floor().clamp(0.0, f64::from(orig_w)) as u32;
                        let sy0 = src_rect.y0.floor().clamp(0.0, f64::from(orig_h)) as u32;
                        let sx1 = src_rect.x1.ceil().clamp(0.0, f64::from(orig_w)) as u32;
                        let sy1 = src_rect.y1.ceil().clamp(0.0, f64::from(orig_h)) as u32;
                        if sx0 >= sx1 || sy0 >= sy1 {
                            self.ctx
                                .set_aliasing_threshold(self.global.aliasing_threshold);
                            return;
                        }
                        let cw = sx1 - sx0;
                        let ch = sy1 - sy0;
                        if u64::from(cw) * u64::from(ch) * 4
                            < u64::from(orig_w) * u64::from(orig_h) * 3
                        {
                            Some((sx0, sy0, cw, ch))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };

                r.with_rgba_cropped(
                    |image, alpha, crop_origin| {
                        let (sx, sy) = image.scale_factors();
                        let can_cache = crop_origin.is_none()
                            && cache_key.is_some()
                            && (sx, sy) == (1.0, 1.0)
                            && image.width() == orig_w
                            && image.height() == orig_h;
                        transform *= Affine::scale_non_uniform(sx as f64, sy as f64);
                        if let Some((ox, oy)) = crop_origin {
                            transform *= Affine::translate((f64::from(ox), f64::from(oy)));
                        }
                        self.ctx.set_transform(transform);
                        let drawn = self.draw_image(image, alpha);
                        if can_cache
                            && let (Some(key), Some(cached)) = (cache_key, drawn)
                        {
                            self.global.image_cache.borrow_mut().insert(key, cached);
                        }
                    },
                    Some((target_width, target_height)),
                    pre_crop,
                );
            }
        }

        self.ctx
            .set_aliasing_threshold(self.global.aliasing_threshold);
    }
}

trait Splat4thExt {
    fn splat_4th(self) -> Self;
}

impl<S: Simd> Splat4thExt for u8x32<S> {
    #[inline(always)]
    fn splat_4th(self) -> Self {
        [
            self[3], self[3], self[3], self[3], self[7], self[7], self[7], self[7], self[11],
            self[11], self[11], self[11], self[15], self[15], self[15], self[15], self[19],
            self[19], self[19], self[19], self[23], self[23], self[23], self[23], self[27],
            self[27], self[27], self[27], self[31], self[31], self[31], self[31],
        ]
        .simd_into(self.simd)
    }
}

fn pack_rgb_opaque(rgb: &[u8]) -> Vec<u8> {
    let chunks = rgb.as_chunks::<3>().0;
    let mut out = vec![0; chunks.len() * 4];
    #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
    if chunks.len() >= 131_072 {
        use rayon::prelude::*;
        const CHUNK_PX: usize = 65_536;
        out.par_chunks_mut(CHUNK_PX * 4)
            .zip(rgb.par_chunks(CHUNK_PX * 3))
            .for_each(|(dst_c, src_c)| {
                for (dst, src) in dst_c.as_chunks_mut::<4>().0.iter_mut().zip(src_c.as_chunks::<3>().0) {
                    *dst = [src[0], src[1], src[2], 255];
                }
            });
        return out;
    }
    for (dst, src) in out.as_chunks_mut::<4>().0.iter_mut().zip(chunks) {
        *dst = [src[0], src[1], src[2], 255];
    }
    out
}

fn pack_rgb_alpha(rgb: &[u8], alpha: &[u8]) -> Vec<u8> {
    let chunks = rgb.as_chunks::<3>().0;
    let len = chunks.len().min(alpha.len());
    let mut out = vec![0; len * 4];
    #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
    if len >= 131_072 {
        use rayon::prelude::*;
        const CHUNK_PX: usize = 65_536;
        out.par_chunks_mut(CHUNK_PX * 4)
            .zip(rgb[..len * 3].par_chunks(CHUNK_PX * 3))
            .zip(alpha[..len].par_chunks(CHUNK_PX))
            .for_each(|((dst_c, src_c), alp_c)| {
                for ((dst, src), &a) in dst_c
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(src_c.as_chunks::<3>().0)
                    .zip(alp_c)
                {
                    *dst = [src[0], src[1], src[2], a];
                }
            });
        return out;
    }
    for ((dst, src), &a) in out
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(chunks)
        .zip(alpha)
    {
        *dst = [src[0], src[1], src[2], a];
    }
    out
}

fn crop_bytes(data: &[u8], width: u32, height: u32, channels: usize, x0: u32, y0: u32, cw: u32, ch: u32) -> Option<Vec<u8>> {
    let src_stride = (width as usize).checked_mul(channels)?;
    let expected = src_stride.checked_mul(height as usize)?;
    if data.len() < expected {
        return None;
    }
    let dst_stride = cw as usize * channels;
    let x_off = x0 as usize * channels;
    let mut out = Vec::with_capacity(dst_stride * ch as usize);
    for row in y0 as usize..(y0 + ch) as usize {
        let start = row * src_stride + x_off;
        out.extend_from_slice(&data[start..start + dst_stride]);
    }
    Some(out)
}

fn crop_luma_data(luma: &mut LumaData, x0: u32, y0: u32, cw: u32, ch: u32) -> bool {
    let Some(cropped) = crop_bytes(&luma.data, luma.width, luma.height, 1, x0, y0, cw, ch) else {
        return false;
    };
    luma.data = cropped;
    luma.width = cw;
    luma.height = ch;
    true
}

fn crop_render_image(img: &mut RenderImageData, x0: u32, y0: u32, cw: u32, ch: u32) -> bool {
    match img {
        RenderImageData::Rgb(rgb) => {
            let Some(cropped) = crop_bytes(&rgb.data, rgb.width, rgb.height, 3, x0, y0, cw, ch)
            else {
                return false;
            };
            rgb.data = cropped;
            rgb.width = cw;
            rgb.height = ch;
            true
        }
        RenderImageData::Luma(luma) => crop_luma_data(luma, x0, y0, cw, ch),
        RenderImageData::Solid(solid) => {
            solid.width = cw;
            solid.height = ch;
            true
        }
    }
}

fn get_fast_plan(
    plan_cache: &RefCell<PlanCache>,
    src_width: u32,
    src_height: u32,
    new_width: u32,
    new_height: u32,
) -> Option<Arc<FastDownscalePlan>> {
    let key = (src_width, src_height, new_width, new_height);
    let mut cache = plan_cache.borrow_mut();
    if let Some(plan) = cache.fast.get(&key) {
        return plan.clone();
    }
    let plan = FastDownscalePlan::new(src_width, src_height, new_width, new_height).map(Arc::new);
    if cache.fast.len() >= MAX_PLAN_CACHE_ENTRIES {
        cache.fast.clear();
    }
    cache.fast.insert(key, plan.clone());
    plan
}

type Subrect = (usize, usize, usize, usize);
type ResizedResult = (Vec<u8>, Option<Subrect>);

fn resize_image_data(
    level: Level,
    scaler: &Scaler,
    plan_cache: &RefCell<PlanCache>,
    data: Vec<u8>,
    src_width: u32,
    src_height: u32,
    new_width: u32,
    new_height: u32,
    subrect: Option<Subrect>,
    pixel_format: ImagePixelFormat,
) -> ResizedResult {
    if let Some(plan) = get_fast_plan(plan_cache, src_width, src_height, new_width, new_height) {
        let out = if let Some((dx0, dy0, ow, oh)) = subrect {
            match pixel_format {
                ImagePixelFormat::Luma => plan.resample_subrect::<1>(level, &data, dx0, dy0, ow, oh),
                ImagePixelFormat::Rgb => plan.resample_subrect::<3>(level, &data, dx0, dy0, ow, oh),
                ImagePixelFormat::PremultipliedRgba => {
                    plan.resample_subrect::<4>(level, &data, dx0, dy0, ow, oh)
                }
            }
        } else {
            match pixel_format {
                ImagePixelFormat::Luma => plan.resample::<1>(level, &data),
                ImagePixelFormat::Rgb => plan.resample::<3>(level, &data),
                ImagePixelFormat::PremultipliedRgba => plan.resample::<4>(level, &data),
            }
        };
        return (out, subrect);
    }

    let key = (src_width, src_height, new_width, new_height);
    let source_size = ImageSize::new(src_width as usize, src_height as usize);
    let target_size = ImageSize::new(new_width as usize, new_height as usize);
    let out = match pixel_format {
        ImagePixelFormat::Luma => {
            let plan = get_or_insert_plan(&mut plan_cache.borrow_mut().planar, key, || {
                scaler.plan_planar_resampling(source_size, target_size)
            });
            run_resampling::<1>(&*plan, &data, src_width, src_height, new_width, new_height)
        }
        ImagePixelFormat::Rgb => {
            let plan = get_or_insert_plan(&mut plan_cache.borrow_mut().rgb, key, || {
                scaler.plan_rgb_resampling(source_size, target_size)
            });
            run_resampling::<3>(&*plan, &data, src_width, src_height, new_width, new_height)
        }
        ImagePixelFormat::PremultipliedRgba => {
            let plan = get_or_insert_plan(&mut plan_cache.borrow_mut().rgba, key, || {
                scaler.plan_rgba_resampling(source_size, target_size, false)
            });
            run_resampling::<4>(&*plan, &data, src_width, src_height, new_width, new_height)
        }
    };
    (out, None)
}

fn get_or_insert_plan<const N: usize>(
    map: &mut FxHashMap<PlanKey, Arc<Resampling<u8, N>>>,
    key: PlanKey,
    create: impl FnOnce() -> Result<Arc<Resampling<u8, N>>, PicScaleError>,
) -> Arc<Resampling<u8, N>> {
    if let Some(plan) = map.get(&key) {
        return plan.clone();
    }
    let plan = create().unwrap();
    if map.len() >= MAX_PLAN_CACHE_ENTRIES {
        map.clear();
    }
    map.insert(key, plan.clone());
    plan
}

fn run_resampling<const N: usize>(
    plan: &Resampling<u8, N>,
    data: &[u8],
    src_width: u32,
    src_height: u32,
    new_width: u32,
    new_height: u32,
) -> Vec<u8> {
    let src =
        ImageStore::<u8, N>::from_slice(data, src_width as usize, src_height as usize).unwrap();
    let mut out = vec![0; new_width as usize * new_height as usize * N];
    let mut dst =
        ImageStoreMut::<u8, N>::from_slice(&mut out, new_width as usize, new_height as usize)
            .unwrap();
    plan.resample(&src, &mut dst).unwrap();
    out
}

fn downscale_with_alpha<const N: usize>(
    level: Level,
    scaler: &Scaler,
    plan_cache: &RefCell<PlanCache>,
    mut color: Vec<u8>,
    alpha: Vec<u8>,
    src_width: u32,
    src_height: u32,
    new_width: u32,
    new_height: u32,
    subrect: Option<Subrect>,
) -> ResizedResult {
    if let Some(plan) = get_fast_plan(plan_cache, src_width, src_height, new_width, new_height) {
        if let Some((dx0, dy0, ow, oh)) = subrect {
            let (sy0, sy1) = plan.source_row_range(dy0, dy0 + oh);
            let p0 = sy0 * src_width as usize;
            let p1 = sy1 * src_width as usize;
            premultiply_with_alpha::<N>(level, &mut color[p0 * N..p1 * N], &alpha[p0..p1]);
            #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
            let (resized_color, resized_alpha) = if ow * oh >= 65_536 {
                rayon::join(
                    || plan.resample_subrect::<N>(level, &color, dx0, dy0, ow, oh),
                    || plan.resample_subrect::<1>(level, &alpha, dx0, dy0, ow, oh),
                )
            } else {
                (
                    plan.resample_subrect::<N>(level, &color, dx0, dy0, ow, oh),
                    plan.resample_subrect::<1>(level, &alpha, dx0, dy0, ow, oh),
                )
            };
            #[cfg(not(all(feature = "parallel", not(target_arch = "wasm32"))))]
            let (resized_color, resized_alpha) = (
                plan.resample_subrect::<N>(level, &color, dx0, dy0, ow, oh),
                plan.resample_subrect::<1>(level, &alpha, dx0, dy0, ow, oh),
            );
            return (pack_premult_rgba::<N>(&resized_color, &resized_alpha), subrect);
        }
        premultiply_with_alpha::<N>(level, &mut color, &alpha);
        #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
        let (resized_color, resized_alpha) =
            if (new_width as usize) * (new_height as usize) >= 65_536 {
                rayon::join(
                    || plan.resample::<N>(level, &color),
                    || plan.resample::<1>(level, &alpha),
                )
            } else {
                (
                    plan.resample::<N>(level, &color),
                    plan.resample::<1>(level, &alpha),
                )
            };
        #[cfg(not(all(feature = "parallel", not(target_arch = "wasm32"))))]
        let (resized_color, resized_alpha) = (
            plan.resample::<N>(level, &color),
            plan.resample::<1>(level, &alpha),
        );
        return (pack_premult_rgba::<N>(&resized_color, &resized_alpha), None);
    }

    premultiply_with_alpha::<N>(level, &mut color, &alpha);

    let color_format = if N == 1 {
        ImagePixelFormat::Luma
    } else {
        ImagePixelFormat::Rgb
    };
    let (color, _) = resize_image_data(
        level,
        scaler,
        plan_cache,
        color,
        src_width,
        src_height,
        new_width,
        new_height,
        None,
        color_format,
    );
    let (alpha, _) = resize_image_data(
        level,
        scaler,
        plan_cache,
        alpha,
        src_width,
        src_height,
        new_width,
        new_height,
        None,
        ImagePixelFormat::Luma,
    );

    (pack_premult_rgba::<N>(&color, &alpha), None)
}

fn pack_premult_rgba<const N: usize>(color: &[u8], alpha: &[u8]) -> Vec<u8> {
    let mut out = vec![0; alpha.len() * 4];
    #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
    if alpha.len() >= 131_072 {
        use rayon::prelude::*;
        const CHUNK_PX: usize = 32_768;
        out.par_chunks_mut(CHUNK_PX * 4)
            .zip(color.par_chunks(CHUNK_PX * N))
            .zip(alpha.par_chunks(CHUNK_PX))
            .for_each(|((out_c, col_c), alp_c)| {
                for ((dst, pixel), &a) in out_c
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(col_c.as_chunks::<N>().0)
                    .zip(alp_c)
                {
                    *dst = match pixel.as_slice() {
                        [g] => [*g, *g, *g, a],
                        [r, g, b] => [*r, *g, *b, a],
                        _ => unreachable!(),
                    };
                }
            });
        return out;
    }
    for ((dst, pixel), &a) in out
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(color.as_chunks::<N>().0)
        .zip(alpha)
    {
        *dst = match pixel.as_slice() {
            [g] => [*g, *g, *g, a],
            [r, g, b] => [*r, *g, *b, a],
            _ => unreachable!(),
        };
    }
    out
}

fn premultiply_with_alpha<const N: usize>(level: Level, color: &mut [u8], alpha: &[u8]) {
    #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
    if alpha.len() >= 131_072 {
        use rayon::prelude::*;
        const CHUNK_PX: usize = 65_536;
        color
            .par_chunks_mut(CHUNK_PX * N)
            .zip(alpha.par_chunks(CHUNK_PX))
            .for_each(|(c, a)| premultiply_with_alpha_chunk::<N>(level, c, a));
        return;
    }
    premultiply_with_alpha_chunk::<N>(level, color, alpha);
}

fn premultiply_with_alpha_chunk<const N: usize>(level: Level, color: &mut [u8], alpha: &[u8]) {
    let simd_pixels = alpha.len() / 32 * 32;
    let (simd_color, tail_color) = color.split_at_mut(simd_pixels * N);
    let (simd_alpha, tail_alpha) = alpha.split_at(simd_pixels);

    #[inline(always)]
    fn premultiply_luma_simd<S: Simd>(simd: S, luma: &mut [u8], alpha: &[u8]) {
        for (luma, alpha) in luma
            .as_chunks_mut::<32>()
            .0
            .iter_mut()
            .zip(alpha.as_chunks::<32>().0)
        {
            let premultiplied = normalized_mul(
                simd,
                u8x32::from_slice(simd, luma),
                u8x32::from_slice(simd, alpha),
            );
            premultiplied.store_slice(luma);
        }
    }

    #[inline(always)]
    fn premultiply_rgb_simd<S: Simd>(simd: S, rgb: &mut [u8], alpha: &[u8]) {
        const ALPHA_INDICES: [[u8; 16]; 3] = [
            [0, 0, 0, 1, 1, 1, 2, 2, 2, 3, 3, 3, 4, 4, 4, 5],
            [5, 5, 6, 6, 6, 7, 7, 7, 8, 8, 8, 9, 9, 9, 10, 10],
            [
                10, 11, 11, 11, 12, 12, 12, 13, 13, 13, 14, 14, 14, 15, 15, 15,
            ],
        ];

        let [i0, i1, i2] = ALPHA_INDICES;
        let (i0, i1, i2) = (i0.simd_into(simd), i1.simd_into(simd), i2.simd_into(simd));

        for (rgb, alpha) in rgb
            .as_chunks_mut::<96>()
            .0
            .iter_mut()
            .zip(alpha.as_chunks::<32>().0)
        {
            let (low, high) = simd.split_u8x32(u8x32::from_slice(simd, alpha));
            let alphas = [
                simd.combine_u8x16(
                    simd.swizzle_dyn_u8x16(low, i0),
                    simd.swizzle_dyn_u8x16(low, i1),
                ),
                simd.combine_u8x16(
                    simd.swizzle_dyn_u8x16(low, i2),
                    simd.swizzle_dyn_u8x16(high, i0),
                ),
                simd.combine_u8x16(
                    simd.swizzle_dyn_u8x16(high, i1),
                    simd.swizzle_dyn_u8x16(high, i2),
                ),
            ];

            for (rgb, alpha) in rgb.as_chunks_mut::<32>().0.iter_mut().zip(alphas) {
                normalized_mul(simd, u8x32::from_slice(simd, rgb), alpha).store_slice(rgb);
            }
        }
    }

    if N == 1 {
        fearless_simd::dispatch!(level, simd => premultiply_luma_simd(simd, simd_color, simd_alpha));
    } else {
        fearless_simd::dispatch!(level, simd => premultiply_rgb_simd(simd, simd_color, simd_alpha));
    }

    for (pixel, a) in tail_color.as_chunks_mut::<N>().0.iter_mut().zip(tail_alpha) {
        for c in pixel {
            *c = div_255(u16::from(*c) * u16::from(*a)) as u8;
        }
    }
}

fn premultiply_rgba(level: Level, data: &mut [u8]) {
    #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
    if data.len() >= 131_072 * 4 {
        use rayon::prelude::*;
        const CHUNK_BYTES: usize = 65_536 * 4;
        data.par_chunks_mut(CHUNK_BYTES)
            .for_each(|chunk| premultiply_rgba_chunk(level, chunk));
        return;
    }
    premultiply_rgba_chunk(level, data);
}

fn premultiply_rgba_chunk(level: Level, data: &mut [u8]) {
    let simd_len = data.len() / 32 * 32;
    let (simd_data, tail) = data.split_at_mut(simd_len);

    #[inline(always)]
    fn premultiply_rgba_simd<S: Simd>(simd: S, data: &mut [u8]) {
        let alpha_lanes: mask8x32<S> = [
            0, 0, 0, -1, 0, 0, 0, -1, 0, 0, 0, -1, 0, 0, 0, -1, 0, 0, 0, -1, 0, 0, 0, -1, 0, 0, 0,
            -1, 0, 0, 0, -1,
        ]
        .simd_into(simd);
        for chunk in data.as_chunks_mut::<32>().0 {
            let rgba = u8x32::from_slice(simd, chunk);
            let premultiplied = normalized_mul(simd, rgba, rgba.splat_4th());
            alpha_lanes.select(rgba, premultiplied).store_slice(chunk);
        }
    }

    fearless_simd::dispatch!(level, simd => premultiply_rgba_simd(simd, simd_data));

    for pixel in tail.as_chunks_mut::<4>().0 {
        let alpha = u16::from(pixel[3]);
        pixel[0] = div_255(u16::from(pixel[0]) * alpha) as u8;
        pixel[1] = div_255(u16::from(pixel[1]) * alpha) as u8;
        pixel[2] = div_255(u16::from(pixel[2]) * alpha) as u8;
    }
}

#[inline(always)]
fn normalized_mul<S: Simd>(simd: S, a: u8x32<S>, b: u8x32<S>) -> u8x32<S> {
    let (a_low, a_high) = simd.widen_u8x32(a);
    let (b_low, b_high) = simd.widen_u8x32(b);
    simd.narrow_u16x16((a_low * b_low).div_255(), (a_high * b_high).div_255())
}

trait Div255Ext {
    fn div_255(self) -> Self;
}

impl<S: Simd> Div255Ext for u16x16<S> {
    #[inline(always)]
    fn div_255(self) -> Self {
        (self + Self::splat(self.simd, 255)) >> 8
    }
}

#[inline(always)]
const fn div_255(value: u16) -> u16 {
    (value + 255) >> 8
}
