use crate::{Renderer, convert_fill_rule};
use hayro_interpret::{ClipPath, FillRule};
use kurbo::{Affine, BezPath, PathEl, Point, Rect};

impl Renderer<'_> {
    pub(super) fn push_clip_path_inner(&mut self, clip_path: &BezPath, fill: FillRule) {
        let old_transform = *self.ctx.transform();

        self.ctx.set_fill_rule(convert_fill_rule(fill));
        self.ctx.set_transform(Affine::IDENTITY);
        self.ctx.push_clip_path(clip_path);

        self.ctx.set_transform(old_transform);
    }

    pub(super) fn push_clip_path(&mut self, clip_path: &ClipPath) {
        self.push_clip_path_inner(&clip_path.path, clip_path.fill);
        self.clip_stack
            .push(path_as_axis_aligned_rect(&clip_path.path));
    }

    pub(super) fn push_clip_rect(&mut self, rect: &Rect) {
        self.ctx.set_fill_rule(convert_fill_rule(FillRule::NonZero));
        self.ctx.set_transform(Affine::IDENTITY);
        self.ctx.push_clip_rect(rect);
        self.clip_stack.push(Some(*rect));
    }

    pub(super) fn pop_clip(&mut self) {
        self.ctx.pop_clip();
        self.clip_stack.pop();
    }
}

fn path_as_axis_aligned_rect(path: &BezPath) -> Option<Rect> {
    const EPS: f64 = 1e-4;
    let pts: [Point; 5] = match path.elements() {
        [
            PathEl::MoveTo(a),
            PathEl::LineTo(b),
            PathEl::LineTo(c),
            PathEl::LineTo(d),
            PathEl::ClosePath,
        ] => [*a, *b, *c, *d, *a],
        [
            PathEl::MoveTo(a),
            PathEl::LineTo(b),
            PathEl::LineTo(c),
            PathEl::LineTo(d),
            PathEl::LineTo(e),
        ]
        | [
            PathEl::MoveTo(a),
            PathEl::LineTo(b),
            PathEl::LineTo(c),
            PathEl::LineTo(d),
            PathEl::LineTo(e),
            PathEl::ClosePath,
        ] if (a.x - e.x).abs() <= EPS && (a.y - e.y).abs() <= EPS => [*a, *b, *c, *d, *e],
        _ => return None,
    };

    let mut prev_axis = None;
    for edge in pts.windows(2) {
        let same_x = (edge[0].x - edge[1].x).abs() <= EPS;
        let same_y = (edge[0].y - edge[1].y).abs() <= EPS;
        if same_x == same_y || prev_axis == Some(same_x) {
            return None;
        }
        prev_axis = Some(same_x);
    }

    let x0 = pts[0].x.min(pts[1].x).min(pts[2].x).min(pts[3].x);
    let x1 = pts[0].x.max(pts[1].x).max(pts[2].x).max(pts[3].x);
    let y0 = pts[0].y.min(pts[1].y).min(pts[2].y).min(pts[3].y);
    let y1 = pts[0].y.max(pts[1].y).max(pts[2].y).max(pts[3].y);
    Some(Rect::new(x0, y0, x1, y1))
}
