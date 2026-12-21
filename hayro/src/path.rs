use crate::{Renderer, convert_fill_rule};
use hayro_interpret::{DrawMode, DrawProps, FillRule, Paint, StrokeProps};
use kurbo::{Affine, BezPath, Cap, PathEl, Rect, Shape};
use std::f64::consts::SQRT_2;

const MIN_DASH_PERIOD: f32 = 0.1;

impl Renderer<'_> {
    fn effective_stroke_params(
        &self,
        transform: &Affine,
        stroke_props: &StrokeProps,
        is_text: bool,
    ) -> (f32, f32, Cap, kurbo::Join, bool) {
        let threshold = if is_text { 0.25 } else { 1.0 };

        // Text gets a lower minimum width, since 1.0 makes it look bold at low resolutions.
        let min_factor = max_factor(transform);
        let mut line_width = stroke_props.line_width.max(0.01 / min_factor);
        let transformed_width = line_width * min_factor;

        if transformed_width < threshold && !self.inside_pattern {
            line_width /= transformed_width;
            line_width *= threshold;
        }

        // At most one pixel wide, round caps/joins look like square/bevel and are cheaper.
        let is_thin = transformed_width <= 1.0;
        let cap = match stroke_props.line_cap {
            Cap::Round if is_thin => Cap::Square,
            cap => cap,
        };
        let join = match stroke_props.line_join {
            kurbo::Join::Round if is_thin => kurbo::Join::Bevel,
            join => join,
        };

        let has_dashes = !stroke_props.dash_array.is_empty() && {
            let dash_period: f32 = stroke_props.dash_array.iter().map(|n| n.abs()).sum();
            dash_period * min_factor >= MIN_DASH_PERIOD
        };

        (line_width, min_factor, cap, join, has_dashes)
    }

    pub(super) fn set_stroke_properties(&mut self, stroke_props: &StrokeProps, is_text: bool) {
        let (line_width, _, cap, join, has_dashes) =
            self.effective_stroke_params(self.ctx.transform(), stroke_props, is_text);

        let dash_pattern = if has_dashes {
            stroke_props.dash_array.iter().map(|n| *n as f64).collect()
        } else {
            kurbo::Dashes::new()
        };

        let stroke = kurbo::Stroke {
            width: line_width as f64,
            join,
            miter_limit: stroke_props.miter_limit as f64,
            start_cap: cap,
            end_cap: cap,
            dash_pattern,
            dash_offset: stroke_props.dash_offset as f64,
        };

        self.ctx.set_stroke(stroke);
    }

    pub(super) fn stroke_path(
        &mut self,
        path: &BezPath,
        props: DrawProps<'_>,
        stroke_props: &StrokeProps,
        is_text: bool,
    ) {
        let (line_width, min_factor, cap, join, has_dashes) =
            self.effective_stroke_params(&props.transform, stroke_props, is_text);
        let width = line_width as f64;
        let miter = (stroke_props.miter_limit as f64).max(SQRT_2);

        if !has_dashes
            && matches!(cap, Cap::Butt | Cap::Square)
            && let [PathEl::MoveTo(p0), PathEl::LineTo(p1)] = path.elements()
        {
            let d = *p1 - *p0;
            let half = 0.5 * width;
            if d.x == 0.0 || d.y == 0.0 {
                let len = if d.x == 0.0 { d.y.abs() } else { d.x.abs() };
                if cap == Cap::Butt && (len == 0.0 || len * min_factor as f64 <= 1e-3) {
                    return;
                }
                if len > 0.0 && len.is_finite() {
                    let ext = if cap == Cap::Square { half } else { 0.0 };
                    let rect = if d.x == 0.0 {
                        Rect::new(
                            p0.x - half,
                            p0.y.min(p1.y) - ext,
                            p0.x + half,
                            p0.y.max(p1.y) + ext,
                        )
                    } else {
                        Rect::new(
                            p0.x.min(p1.x) - ext,
                            p0.y - half,
                            p0.x.max(p1.x) + ext,
                            p0.y + half,
                        )
                    };
                    if self.misses_target(props.transform.transform_rect_bbox(rect)) {
                        return;
                    }
                    self.apply_draw_props(&props);
                    if matches!(props.paint, Paint::Pattern(_)) {
                        self.set_stroke_properties(stroke_props, is_text);
                    }
                    let clip_path = self.set_paint(&props.paint, || path.bounding_box(), true);
                    if let Some(clip_path) = clip_path.as_ref() {
                        self.push_clip_path_inner(clip_path, FillRule::NonZero);
                    }
                    self.ctx.set_fill_rule(convert_fill_rule(FillRule::NonZero));
                    self.ctx.fill_rect(&rect);
                    if clip_path.is_some() {
                        self.ctx.pop_clip();
                    }
                    return;
                }
            } else {
                let len = d.hypot();
                if len > 0.0 && len.is_finite() {
                    let extent = half * miter;
                    let bbox = Rect::from_points(*p0, *p1).inflate(extent, extent);
                    if self.misses_target(props.transform.transform_rect_bbox(bbox)) {
                        return;
                    }
                    self.apply_draw_props(&props);
                    if matches!(props.paint, Paint::Pattern(_)) {
                        self.set_stroke_properties(stroke_props, is_text);
                    }
                    let clip_path = self.set_paint(&props.paint, || path.bounding_box(), true);
                    if let Some(clip_path) = clip_path.as_ref() {
                        self.push_clip_path_inner(clip_path, FillRule::NonZero);
                    }
                    let dir = d / len;
                    let n = kurbo::Vec2::new(-dir.y, dir.x) * half;
                    let (a, b) = match cap {
                        Cap::Butt => (*p0, *p1),
                        Cap::Square => (*p0 - dir * half, *p1 + dir * half),
                        Cap::Round => unreachable!(),
                    };
                    self.path_scratch.truncate(0);
                    self.path_scratch.move_to(a + n);
                    self.path_scratch.line_to(b + n);
                    self.path_scratch.line_to(b - n);
                    self.path_scratch.line_to(a - n);
                    self.path_scratch.close_path();
                    self.ctx.set_fill_rule(convert_fill_rule(FillRule::NonZero));
                    self.ctx.fill_path(&self.path_scratch);
                    if clip_path.is_some() {
                        self.ctx.pop_clip();
                    }
                    return;
                }
            }
        }

        let extent = width / 2.0 * miter;
        let bbox = path.control_box().inflate(extent, extent);
        if self.misses_target(props.transform.transform_rect_bbox(bbox)) {
            return;
        }

        self.apply_draw_props(&props);
        let dash_pattern = if has_dashes {
            stroke_props.dash_array.iter().map(|n| *n as f64).collect()
        } else {
            kurbo::Dashes::new()
        };
        self.ctx.set_stroke(kurbo::Stroke {
            width,
            join,
            miter_limit: stroke_props.miter_limit as f64,
            start_cap: cap,
            end_cap: cap,
            dash_pattern,
            dash_offset: stroke_props.dash_offset as f64,
        });

        let clip_path = self.set_paint(&props.paint, || path.bounding_box(), true);
        if let Some(clip_path) = clip_path.as_ref() {
            self.push_clip_path_inner(clip_path, FillRule::NonZero);
        }
        self.ctx.stroke_path(path);
        if clip_path.is_some() {
            self.ctx.pop_clip();
        }
    }

    pub(super) fn fill_path(&mut self, path: &BezPath, props: DrawProps<'_>, fill_rule: FillRule) {
        self.ctx.set_fill_rule(convert_fill_rule(fill_rule));
        self.apply_draw_props(&props);

        let clip_path = self.set_paint(&props.paint, || path.bounding_box(), false);
        if let Some(clip_path) = clip_path.as_ref() {
            self.push_clip_path_inner(clip_path, fill_rule);
        }

        self.ctx.fill_path(path);

        if clip_path.is_some() {
            self.ctx.pop_clip();
        }
    }

    pub(super) fn draw_path<'a>(
        &mut self,
        path: &BezPath,
        props: DrawProps<'a>,
        draw_mode: &DrawMode,
    ) {
        match draw_mode {
            DrawMode::Fill(f) => {
                Self::fill_path(self, path, props, *f);
            }
            DrawMode::Stroke(s) => {
                Self::stroke_path(self, path, props, s, false);
            }
            DrawMode::FillAndStroke(f, s) => {
                Self::fill_path(self, path, props.clone(), *f);
                Self::stroke_path(self, path, props, s, false);
            }
            DrawMode::Invisible => {}
        }
    }

    pub(super) fn draw_rect<'a>(
        &mut self,
        rect: &Rect,
        props: DrawProps<'a>,
        draw_mode: &DrawMode,
    ) {
        match draw_mode {
            DrawMode::Fill(fill_rule) => {
                self.ctx.set_fill_rule(convert_fill_rule(*fill_rule));
                self.apply_draw_props(&props);

                let clip_path = self.set_paint(&props.paint, || *rect, false);
                if let Some(clip_path) = clip_path.as_ref() {
                    self.push_clip_path_inner(clip_path, *fill_rule);
                }

                self.ctx.fill_rect(rect);

                if clip_path.is_some() {
                    self.ctx.pop_clip();
                }
            }
            DrawMode::Stroke(s) => {
                let path = rect.to_path(0.1);
                Self::stroke_path(self, &path, props, s, false);
            }
            DrawMode::FillAndStroke(fill_rule, stroke_props) => {
                self.draw_rect(rect, props.clone(), &DrawMode::Fill(*fill_rule));
                let path = rect.to_path(0.1);
                Self::stroke_path(self, &path, props, stroke_props, false);
            }
            DrawMode::Invisible => {}
        }
    }
}

#[inline]
pub(crate) fn max_factor(transform: &Affine) -> f32 {
    let [a, b, c, d, _, _] = transform.as_coeffs();
    (a * a + b * b).max(c * c + d * d).sqrt() as f32
}
