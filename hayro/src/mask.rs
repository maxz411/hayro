use crate::{GlobalState, Renderer, convert_blend_mode, derive_settings};
use hayro_interpret::{BlendMode, CacheKey, MaskType, SoftMask};
use kurbo::{Affine, Rect, Shape};
use vello_cpu::color::palette::css::BLACK;
use vello_cpu::color::{AlphaColor, Srgb};
use vello_cpu::{Mask, Pixmap, RenderSettings};

impl Renderer<'_> {
    pub(super) fn apply_soft_mask(&mut self, mask: Option<&SoftMask<'_>>) {
        let Some(m) = mask else {
            if self.has_soft_mask {
                self.ctx.reset_mask();
                self.has_soft_mask = false;
            }
            return;
        };

        let settings = *self.ctx.render_settings();
        let global = self.global;
        let width = self.ctx.width();
        let height = self.ctx.height();
        let mask = self
            .soft_mask_cache
            .entry(m.cache_key())
            .or_insert_with(|| draw_soft_mask(m, settings, width, height, global))
            .clone();

        self.ctx.set_mask(mask);
        self.has_soft_mask = true;
    }

    pub(super) fn push_transparency_group(
        &mut self,
        opacity: f32,
        mask: Option<SoftMask<'_>>,
        blend_mode: BlendMode,
    ) {
        let settings = *self.ctx.render_settings();
        let global = self.global;
        self.ctx.push_layer(
            None,
            Some(convert_blend_mode(blend_mode)),
            Some(opacity),
            // TODO: Deduplicate
            mask.map(|m| {
                let width = self.ctx.width();
                let height = self.ctx.height();

                self.soft_mask_cache
                    .entry(m.cache_key())
                    .or_insert_with(|| draw_soft_mask(&m, settings, width, height, global))
                    .clone()
            }),
            None,
        );
    }

    pub(super) fn push_image_transparency_group(
        &mut self,
        opacity: f32,
        mask: Option<SoftMask<'_>>,
        blend_mode: BlendMode,
        bbox: Rect,
    ) {
        let (page_w, page_h) = (f64::from(self.ctx.width()), f64::from(self.ctx.height()));
        let page_rect = Rect::new(0.0, 0.0, page_w, page_h);
        let clipped = bbox.inflate(2.0, 2.0).expand().intersect(page_rect);
        let narrow = !clipped.is_zero_area() && clipped.width() * 2.0 < page_w;

        if self.incoming_unclipped && narrow && !self.has_soft_mask {
            let padded = clipped.inflate(1.0, 1.0);
            let clips_contain = self.clip_stack.iter().all(|clip| {
                clip.is_some_and(|r| {
                    r.x0 <= padded.x0 && r.y0 <= padded.y0 && r.x1 >= padded.x1 && r.y1 >= padded.y1
                })
            });

            if clips_contain {
                let settings = *self.ctx.render_settings();
                let global = self.global;
                let clip_path = clipped.to_path(0.1);
                let old_transform = *self.ctx.transform();
                let old_rule = *self.ctx.fill_rule();
                self.ctx.set_transform(Affine::IDENTITY);
                self.ctx.set_fill_rule(vello_cpu::peniko::Fill::NonZero);
                self.ctx.push_layer(
                    Some(&clip_path),
                    Some(convert_blend_mode(blend_mode)),
                    Some(opacity),
                    mask.map(|m| {
                        let width = self.ctx.width();
                        let height = self.ctx.height();

                        self.soft_mask_cache
                            .entry(m.cache_key())
                            .or_insert_with(|| draw_soft_mask(&m, settings, width, height, global))
                            .clone()
                    }),
                    None,
                );
                self.ctx.set_transform(old_transform);
                self.ctx.set_fill_rule(old_rule);
                return;
            }
        }

        self.push_transparency_group(opacity, mask, blend_mode);
    }

    pub(super) fn pop_transparency_group(&mut self) {
        self.ctx.pop_layer();
    }
}

fn draw_soft_mask(
    mask: &SoftMask<'_>,
    settings: RenderSettings,
    width: u16,
    height: u16,
    global: &GlobalState,
) -> Mask {
    let page_rect = Rect::new(0.0, 0.0, f64::from(width), f64::from(height));
    let clipped = mask.group_bbox().inflate(1.0, 1.0).intersect(page_rect);
    let x0 = clipped.x0.floor().clamp(0.0, f64::from(width)) as u16;
    let y0 = clipped.y0.floor().clamp(0.0, f64::from(height)) as u16;
    let x1 = clipped.x1.ceil().clamp(0.0, f64::from(width)) as u16;
    let y1 = clipped.y1.ceil().clamp(0.0, f64::from(height)) as u16;
    let bw = x1.saturating_sub(x0);
    let bh = y1.saturating_sub(y0);

    let bg_color = mask.background_color().to_rgba();
    let apply_bg = bg_color.to_rgba8() != BLACK.to_rgba8().to_u8_array();

    let mut bg_mask_byte = if apply_bg {
        let p = AlphaColor::<Srgb>::new(bg_color.components())
            .premultiply()
            .to_rgba8();
        match mask.mask_type() {
            MaskType::Alpha => p.a,
            MaskType::Luminosity => pixel_luma(p.r, p.g, p.b),
        }
    } else {
        0
    };
    if let Some(tf) = mask.transfer_function() {
        let mut single = [bg_mask_byte];
        tf.apply_to(&mut single);
        bg_mask_byte = single[0];
    }

    if bw == 0 || bh == 0 {
        return Mask::from_parts(
            vec![bg_mask_byte; usize::from(width) * usize::from(height)],
            width,
            height,
        );
    }

    let mut ctx = vello_cpu::RenderContext::new_with(bw, bh, derive_settings(&settings));
    ctx.set_aliasing_threshold(global.aliasing_threshold);
    let mut renderer = Renderer::new(&mut ctx, global);

    if apply_bg {
        renderer
            .ctx
            .set_paint(AlphaColor::<Srgb>::new(bg_color.components()));
        renderer
            .ctx
            .fill_rect(&Rect::new(0.0, 0.0, f64::from(bw), f64::from(bh)));
        renderer.ctx.push_layer(None, None, None, None, None);
    }

    mask.interpret_with_offset(
        &mut renderer,
        kurbo::Vec2::new(-f64::from(x0), -f64::from(y0)),
    );

    if apply_bg {
        renderer.ctx.pop_layer();
    }

    let mut pix = Pixmap::new(bw, bh);
    renderer.ctx.flush();
    let mut resources = vello_cpu::Resources::default();
    renderer.ctx.render(&mut pix, &mut resources);

    let full_page = x0 == 0 && y0 == 0 && bw == width && bh == height;
    let is_alpha = matches!(mask.mask_type(), MaskType::Alpha);

    if full_page {
        let mut map = Vec::with_capacity(usize::from(width) * usize::from(height));
        fill_mask_bytes(&pix, is_alpha, &mut map);
        if let Some(tf) = mask.transfer_function() {
            tf.apply_to(&mut map);
        }
        return Mask::from_parts(map, width, height);
    }

    let mut sub = Vec::with_capacity(usize::from(bw) * usize::from(bh));
    fill_mask_bytes(&pix, is_alpha, &mut sub);
    if let Some(tf) = mask.transfer_function() {
        tf.apply_to(&mut sub);
    }

    let mut map = vec![bg_mask_byte; usize::from(width) * usize::from(height)];
    let stride = usize::from(width);
    let bw_usize = usize::from(bw);
    let x0_usize = usize::from(x0);
    for (row_idx, src_row) in sub.chunks_exact(bw_usize).enumerate() {
        let dst_start = (usize::from(y0) + row_idx) * stride + x0_usize;
        map[dst_start..dst_start + bw_usize].copy_from_slice(src_row);
    }

    Mask::from_parts(map, width, height)
}

#[inline(always)]
fn pixel_luma(r: u8, g: u8, b: u8) -> u8 {
    let r = f32::from(r) / 255.0;
    let g = f32::from(g) / 255.0;
    let b = f32::from(b) / 255.0;
    let luma = r * 0.2126 + g * 0.7152 + b * 0.0722;
    (luma * 255.0 + 0.5) as u8
}

fn fill_mask_bytes(pix: &Pixmap, alpha_mask: bool, out: &mut Vec<u8>) {
    if alpha_mask {
        out.extend(pix.data().iter().map(|p| p.a));
    } else {
        out.extend(pix.data().iter().map(|p| {
            if p.a == 0 {
                0
            } else {
                pixel_luma(p.r, p.g, p.b)
            }
        }));
    }
}
