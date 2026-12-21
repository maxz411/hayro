use crate::glyph_cache::{OutlineGlyphKey, glyph_tint};
use crate::{Renderer, convert_fill_rule};
use hayro_interpret::font::{Glyph, GlyphRun, OutlineGlyph};
use hayro_interpret::hayro_cmap::WritingMode;
use hayro_interpret::{DrawMode, DrawProps, FillRule, Paint, StrokeProps};
use kurbo::{Affine, BezPath, Rect, Shape};
use std::rc::Rc;
use vello_cpu::color::AlphaColor;

const MIN_HINTING_PPEM: f64 = 4.0;
const MAX_HINTING_PPEM: f64 = 128.0;

#[inline]
fn outline_key(glyph: &OutlineGlyph) -> OutlineGlyphKey {
    let (font_key, gid) = glyph.cache_key();
    (font_key, gid.map_or(u32::MAX, |g| g.to_u32()))
}

impl Renderer<'_> {
    fn fill_glyph<'a>(
        &mut self,
        glyph: &Glyph<'a>,
        props: DrawProps<'a>,
        transform: Affine,
        hint: bool,
    ) {
        match glyph {
            Glyph::Outline(glyph) => {
                let id = outline_key(glyph);
                let (outline, transform, _) =
                    self.fill_outline(glyph, id, props.transform * transform, hint);
                let props = DrawProps { transform, ..props };

                self.fill_path(outline.as_ref(), props, FillRule::NonZero);
            }
            Glyph::Type3(glyph) => {
                self.in_type3_glyph = true;
                glyph.interpret(self, props.transform, transform, &props.paint);
                self.in_type3_glyph = false;
            }
        }
    }

    fn stroke_glyph<'a>(
        &mut self,
        glyph: &Glyph<'a>,
        props: DrawProps<'a>,
        transform: Affine,
        stroke_props: &StrokeProps,
    ) {
        match glyph {
            Glyph::Outline(glyph) => {
                let outline = self.cached_outline(glyph, outline_key(glyph));
                self.stroke_path(
                    &(transform * outline.as_ref().clone()),
                    props,
                    stroke_props,
                    true,
                );
            }
            Glyph::Type3(glyph) => {
                glyph.interpret(self, props.transform, transform, &props.paint);
            }
        }
    }

    // TODO: Also hint stroked and clipping text, which can be off from hinted fills.
    // TODO: Don't hint text that is filled with a pattern.
    fn hint(&self, glyph_run: &GlyphRun<'_, '_>) -> bool {
        self.global.hinting
            && glyph_run.writing_mode() == WritingMode::Horizontal
            && !glyph_run.is_stroked_or_clipped()
    }

    fn fill_outline(
        &self,
        glyph: &OutlineGlyph,
        id: OutlineGlyphKey,
        transform: Affine,
        hint: bool,
    ) -> (Rc<BezPath>, Affine, bool) {
        let [a, b, c, d, e, f] = transform.as_coeffs();
        let ppem = d.abs() * 1000.0;

        if hint && b == 0.0 && (MIN_HINTING_PPEM..=MAX_HINTING_PPEM).contains(&ppem) {
            let ppem = ppem as f32;

            if let Some(hinted) = self.cached_hinted_outline(glyph, id, ppem) {
                return (hinted, Affine::new([a, b, c, d, e, f.round()]), true);
            }
        }

        (self.cached_outline(glyph, id), transform, false)
    }

    fn cached_hinted_outline(
        &self,
        glyph: &OutlineGlyph,
        id: OutlineGlyphKey,
        ppem: f32,
    ) -> Option<Rc<BezPath>> {
        self.cached_path(id, ppem, || {
            glyph.hinted_outline(ppem, &self.global.hinting_cache)
        })
    }

    fn cached_outline(&self, glyph: &OutlineGlyph, id: OutlineGlyphKey) -> Rc<BezPath> {
        self.cached_path(id, 0.0, || Some(glyph.outline()))
            .unwrap_or_default()
    }

    fn cached_path(
        &self,
        id: OutlineGlyphKey,
        ppem: f32,
        path: impl FnOnce() -> Option<BezPath>,
    ) -> Option<Rc<BezPath>> {
        let key = (id, ppem.to_bits());

        if let Some(path) = self.global.outline_cache.borrow().get(&key) {
            return path.clone();
        }

        let path = path().map(Rc::new);
        self.global
            .outline_cache
            .borrow_mut()
            .insert(key, path.clone());
        path
    }

    fn transformed_fill_outlines(
        &self,
        glyph_run: &GlyphRun<'_, '_>,
        transform: Affine,
        hint: bool,
    ) -> Vec<BezPath> {
        let inverse = transform.inverse();

        glyph_run
            .glyphs()
            .iter()
            .filter_map(|glyph| {
                let Glyph::Outline(outline) = &**glyph else {
                    return None;
                };

                let (path, glyph_transform, _) = self.fill_outline(
                    outline,
                    outline_key(outline),
                    transform * glyph.transform(),
                    hint,
                );
                Some(inverse * glyph_transform * path.as_ref().clone())
            })
            .collect()
    }

    fn transformed_outlines(&self, glyph_run: &GlyphRun<'_, '_>) -> Vec<BezPath> {
        glyph_run
            .glyphs()
            .iter()
            .filter_map(|glyph| {
                let Glyph::Outline(outline) = &**glyph else {
                    return None;
                };

                let outline = self.cached_outline(outline, outline_key(outline));
                Some(glyph.transform() * outline.as_ref().clone())
            })
            .collect()
    }

    fn outline_bbox(outlines: &[BezPath]) -> Rect {
        outlines
            .iter()
            .filter(|outline| !outline.elements().is_empty())
            .map(Shape::bounding_box)
            .reduce(|bbox, glyph_bbox| bbox.union(glyph_bbox))
            .unwrap_or(Rect::ZERO)
    }

    fn begin_fill_run(&mut self, props: &DrawProps<'_>, bbox: Rect) -> Option<BezPath> {
        self.ctx.set_fill_rule(convert_fill_rule(FillRule::NonZero));
        self.apply_draw_props(props);

        let clip_path = self.set_paint(&props.paint, || bbox, false);
        if let Some(clip_path) = clip_path.as_ref() {
            self.push_clip_path_inner(clip_path, FillRule::NonZero);
        }

        clip_path
    }

    fn begin_stroke_run(
        &mut self,
        props: &DrawProps<'_>,
        stroke_props: &StrokeProps,
        bbox: Rect,
    ) -> Option<BezPath> {
        self.apply_draw_props(props);
        self.set_stroke_properties(stroke_props, true);

        let clip_path = self.set_paint(&props.paint, || bbox, true);
        if let Some(clip_path) = clip_path.as_ref() {
            self.push_clip_path_inner(clip_path, FillRule::NonZero);
        }

        clip_path
    }

    fn finish_run(&mut self, clip_path: Option<BezPath>) {
        if clip_path.is_some() {
            self.ctx.pop_clip();
        }
    }

    fn fill_outline_run(
        &mut self,
        glyph_run: &GlyphRun<'_, '_>,
        props: &DrawProps<'_>,
        allow_snap: bool,
    ) {
        let exact = !allow_snap || glyph_run.is_stroked_or_clipped();
        let hint = !exact && self.hint(glyph_run);
        match &props.paint {
            Paint::Color(color) => {
                let color = color.to_rgba().to_rgba8();
                let color = AlphaColor::from_rgba8(color[0], color[1], color[2], color[3]);
                let use_cache = !exact
                    && self.global.glyph_caching
                    && self.global.aliasing_threshold.is_none()
                    && glyph_run.writing_mode() == WritingMode::Horizontal;
                let clip_path = self.begin_fill_run(props, Rect::ZERO);
                if use_cache {
                    let tint = glyph_tint(color);
                    let mut tint_active = false;
                    self.ctx.set_paint_transform(Affine::IDENTITY);

                    for glyph in glyph_run.glyphs() {
                        let Glyph::Outline(outline) = &**glyph else {
                            continue;
                        };

                        let id = outline_key(outline);
                        let full_transform = props.transform * glyph.transform();
                        let [_, b, _, d, _, _] = full_transform.as_coeffs();
                        let ppem = d.abs() * 1000.0;
                        let want_hint = hint
                            && b == 0.0
                            && (MIN_HINTING_PPEM..=MAX_HINTING_PPEM).contains(&ppem);

                        let (key, x, y, hit) =
                            self.lookup_cached_glyph(id, want_hint, full_transform);
                        let cached = match hit {
                            Some(cached) => cached,
                            None => {
                                let (path, resolved_transform, _) =
                                    self.fill_outline(outline, id, full_transform, hint);
                                match self.insert_cached_glyph(key, &path, resolved_transform) {
                                    Some(cached) => cached,
                                    None => {
                                        if tint_active {
                                            self.ctx.set_tint(None);
                                            tint_active = false;
                                        }
                                        self.ctx.set_paint(color);
                                        self.ctx.set_transform(resolved_transform);
                                        self.ctx.fill_path(path.as_ref());
                                        continue;
                                    }
                                }
                            }
                        };

                        if let Some(cached) = cached {
                            if !tint_active && let Some(t) = tint {
                                self.ctx.set_tint(Some(t));
                                tint_active = true;
                            }
                            self.draw_cached_glyph(&cached, x, y);
                        }
                    }

                    if tint_active {
                        self.ctx.set_tint(None);
                    }
                } else {
                    for glyph in glyph_run.glyphs() {
                        let Glyph::Outline(outline) = &**glyph else {
                            continue;
                        };

                        let id = outline_key(outline);
                        let (path, transform, _) = self.fill_outline(
                            outline,
                            id,
                            props.transform * glyph.transform(),
                            hint,
                        );
                        self.ctx.set_paint(color);
                        self.ctx.set_transform(transform);
                        self.ctx.fill_path(path.as_ref());
                    }
                }
                self.finish_run(clip_path);
            }
            Paint::Pattern(_) => {
                let outlines = self.transformed_fill_outlines(glyph_run, props.transform, hint);
                let clip_path = self.begin_fill_run(props, Self::outline_bbox(&outlines));
                for outline in &outlines {
                    self.ctx.fill_path(outline);
                }
                self.finish_run(clip_path);
            }
        }
    }

    fn stroke_outline_run(
        &mut self,
        glyph_run: &GlyphRun<'_, '_>,
        props: &DrawProps<'_>,
        stroke_props: &StrokeProps,
    ) {
        match &props.paint {
            Paint::Color(_) => {
                let clip_path = self.begin_stroke_run(props, stroke_props, Rect::ZERO);
                for glyph in glyph_run.glyphs() {
                    let Glyph::Outline(outline) = &**glyph else {
                        continue;
                    };

                    let outline = self.cached_outline(outline, outline_key(outline));
                    let outline = glyph.transform() * outline.as_ref().clone();
                    self.ctx.stroke_path(&outline);
                }
                self.finish_run(clip_path);
            }
            Paint::Pattern(_) => {
                let outlines = self.transformed_outlines(glyph_run);
                let clip_path =
                    self.begin_stroke_run(props, stroke_props, Self::outline_bbox(&outlines));
                for outline in &outlines {
                    self.ctx.stroke_path(outline);
                }
                self.finish_run(clip_path);
            }
        }
    }

    fn draw_glyphs_individually<'a>(
        &mut self,
        glyph_run: &GlyphRun<'_, 'a>,
        props: DrawProps<'a>,
        draw_mode: &DrawMode,
    ) {
        let hint = self.hint(glyph_run);
        for glyph in glyph_run.glyphs() {
            let transform = glyph.transform();
            match draw_mode {
                DrawMode::Fill(_) => {
                    Self::fill_glyph(self, glyph, props.clone(), transform, hint);
                }
                DrawMode::Stroke(stroke) => {
                    Self::stroke_glyph(self, glyph, props.clone(), transform, stroke);
                }
                DrawMode::FillAndStroke(_, stroke) => {
                    Self::fill_glyph(self, glyph, props.clone(), transform, false);
                    Self::stroke_glyph(self, glyph, props.clone(), transform, stroke);
                }
                DrawMode::Invisible => {}
            }
        }
    }

    pub(super) fn draw_glyph_run<'a>(
        &mut self,
        glyph_run: &GlyphRun<'_, 'a>,
        props: DrawProps<'a>,
        draw_mode: &DrawMode,
    ) {
        let outlines_only = glyph_run
            .glyphs()
            .iter()
            .all(|glyph| matches!(&**glyph, Glyph::Outline(_)));

        if !outlines_only {
            self.draw_glyphs_individually(glyph_run, props, draw_mode);

            return;
        }

        match draw_mode {
            DrawMode::Fill(_) => self.fill_outline_run(glyph_run, &props, true),
            DrawMode::Stroke(stroke) => self.stroke_outline_run(glyph_run, &props, stroke),
            DrawMode::FillAndStroke(_, stroke) => {
                self.fill_outline_run(glyph_run, &props, false);
                self.stroke_outline_run(glyph_run, &props, stroke);
            }
            DrawMode::Invisible => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{PixmapSettings, RenderCache, RenderSettings, render};
    use hayro_interpret::InterpreterSettings;
    use hayro_interpret::hayro_syntax::Pdf;
    use std::sync::Arc;
    use vello_cpu::color::palette::css::WHITE;

    fn single_page_pdf(content: &str) -> Pdf {
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 200 100] /Resources << /Font << /F 4 0 R >> >> >>".into(),
            "<< /Type /Page /Parent 2 0 R /Contents 5 0 R >>".into(),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
            format!(
                "<< /Length {} >>\nstream\n{content}\nendstream",
                content.len()
            ),
        ];
        let mut raw = "%PDF-1.7\n".to_string();
        let mut xref = format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
        for (i, object) in objects.iter().enumerate() {
            xref.push_str(&format!("{:010} 00000 n \n", raw.len()));
            raw.push_str(&format!("{} 0 obj\n{object}\nendobj\n", i + 1));
        }
        raw.push_str(&format!(
            "{xref}trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
            objects.len() + 1,
            raw.len()
        ));
        Pdf::new(Arc::new(raw.into_bytes())).unwrap()
    }

    #[test]
    fn stroked_and_clipped_text_bypasses_glyph_cache_and_hinting() {
        let pdf = single_page_pdf(
            "0 g 1 0 0 RG 1.2 w BT /F 24 Tf 2 Tr 10 30.37 Td (Stroke!) Tj ET\n\
             q 0 0 1 rg BT /F 24 Tf 4 Tr 10 65.41 Td (Clip!) Tj ET 0 50 200 50 re f Q\n",
        );
        let page = &pdf.pages()[0];
        let pixmap_settings = PixmapSettings {
            x_scale: 1.5,
            y_scale: 1.5,
            bg_color: WHITE,
        };
        let reference = render(
            page,
            &RenderCache::new(),
            &InterpreterSettings::default(),
            &RenderSettings {
                hinting: false,
                glyph_caching: false,
                ..Default::default()
            },
            &pixmap_settings,
        );
        for hinting in [false, true] {
            let cache = RenderCache::new();
            let actual = render(
                page,
                &cache,
                &InterpreterSettings::default(),
                &RenderSettings {
                    hinting,
                    glyph_caching: true,
                    ..Default::default()
                },
                &pixmap_settings,
            );
            assert!(
                cache.glyph_cache.borrow().is_empty(),
                "stroked/clipped glyphs must not enter the snapped bitmap cache"
            );
            assert_eq!(actual.data_as_u8_slice(), reference.data_as_u8_slice());
        }
    }

    #[test]
    fn plain_filled_text_still_uses_glyph_cache() {
        let pdf = single_page_pdf("0 g BT /F 18 Tf 10 40.37 Td (Plain) Tj ET\n");
        let cache = RenderCache::new();
        let _ = render(
            &pdf.pages()[0],
            &cache,
            &InterpreterSettings::default(),
            &RenderSettings {
                hinting: false,
                glyph_caching: true,
                ..Default::default()
            },
            &PixmapSettings::default(),
        );
        assert!(!cache.glyph_cache.borrow().is_empty());
    }
}
