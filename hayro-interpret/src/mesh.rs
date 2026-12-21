use crate::canvas::{Canvas, bounds};
use crate::color::ColorComponents;
use crate::encode::EncodedShadingPattern;
use crate::function::MAX_COMPONENTS;
use crate::gradient::{ColorLut, function_lut};
use crate::shading::{Patch, ShadingFunction, ShadingType, Triangle};
use kurbo::{Affine, Point, Rect};

const MESH_SEGMENT: f64 = 8.0;
const MAX_DEPTH: u32 = 10;
const MAX_PIECES: f64 = (1 << 20) as f64;

pub(crate) fn draw_mesh(
    canvas: &mut Canvas,
    shading_type: &ShadingType,
    transform: Affine,
    pattern: &EncodedShadingPattern,
) {
    match shading_type {
        ShadingType::TriangleMesh {
            triangles,
            function,
        } => {
            let triangles = triangles
                .iter()
                .map(|triangle| CanvasTriangle::new(triangle, transform))
                .collect::<Vec<_>>();

            if let Some(function) = function {
                let corner_colors = triangles.iter().flat_map(|t| t.colors);
                let colors = Parameter::new(function, corner_colors, pattern);
                draw_triangles(canvas, &triangles, 0, &colors);
            } else {
                let colors = Direct { pattern };
                let depth = if colors.is_linear() {
                    0
                } else {
                    let pieces = triangles.iter().map(|t| (t.extent(), t.bounds()));
                    mesh_depth(canvas.bounds(), pieces)
                };

                draw_triangles(canvas, &triangles, depth, &colors);
            }
        }
        ShadingType::PatchMesh { patches, function } => {
            let patches = patches
                .iter()
                .map(|patch| CanvasPatch::new(patch, transform))
                .collect::<Vec<_>>();
            let pieces = patches.iter().map(|p| (p.extent(), p.bounds()));
            let depth = mesh_depth(canvas.bounds(), pieces);

            if let Some(function) = function {
                let corner_colors = patches.iter().flat_map(|p| p.colors.as_flattened());
                let colors = Parameter::new(function, corner_colors, pattern);
                draw_patches_param(canvas, &patches, depth, &colors);
            } else {
                draw_patches_direct(canvas, &patches, depth, pattern);
            }
        }
        _ => {}
    }
}

fn mesh_depth(canvas: Rect, pieces: impl Iterator<Item = (f64, Rect)>) -> u32 {
    let mut max_extent: f64 = 0.0;
    let mut visible_area = 0.0;

    for (extent, bounds) in pieces {
        if !bounds.overlaps(canvas) {
            continue;
        }

        let area = bounds.area();
        max_extent = max_extent.max(extent);
        visible_area += if area > 0.0 {
            bounds.intersect(canvas).area() / area
        } else {
            1.0
        };
    }

    let mut depth = (max_extent / MESH_SEGMENT)
        .log2()
        .ceil()
        .clamp(0.0, MAX_DEPTH as f64) as u32;

    while depth > 0 && visible_area * 4.0_f64.powi(depth as i32) > MAX_PIECES {
        depth -= 1;
    }

    depth
}

trait MeshColors<const N: usize> {
    fn values(&self, components: &[f32]) -> [f32; N];
    fn shade(&self, values: &[f32; N]) -> [f32; 4];
}

struct Parameter {
    lut: ColorLut,
    t0: f32,
    scale: f32,
}

impl Parameter {
    fn new<'a>(
        function: &ShadingFunction,
        colors: impl Iterator<Item = &'a ColorComponents>,
        pattern: &EncodedShadingPattern,
    ) -> Self {
        let (t0, t1) = colors
            .filter_map(|c| c.first().copied())
            .fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), t| {
                (lo.min(t), hi.max(t))
            });
        let (t0, t1) = if t0 <= t1 { (t0, t1) } else { (0.0, 0.0) };

        Self {
            lut: function_lut(function, [t0, t1], pattern),
            t0,
            scale: if t1 > t0 { 1.0 / (t1 - t0) } else { 0.0 },
        }
    }
}

impl MeshColors<1> for Parameter {
    fn values(&self, components: &[f32]) -> [f32; 1] {
        [(components.first().copied().unwrap_or(0.0) - self.t0) * self.scale]
    }

    fn shade(&self, values: &[f32; 1]) -> [f32; 4] {
        self.lut.get(values[0])
    }
}

struct Direct<'a> {
    pattern: &'a EncodedShadingPattern,
}

impl Direct<'_> {
    fn is_linear(&self) -> bool {
        self.pattern.color_space.is_device_gray_or_rgb() && self.pattern.transfer_function.is_none()
    }
}

impl MeshColors<4> for Direct<'_> {
    fn values(&self, components: &[f32]) -> [f32; 4] {
        self.pattern.convert(components)
    }

    fn shade(&self, values: &[f32; 4]) -> [f32; 4] {
        *values
    }
}

fn mix<'a, const K: usize>(
    colors: [&ColorComponents; K],
    weights: [f32; K],
    out: &'a mut [f32; MAX_COMPONENTS],
) -> &'a [f32] {
    let len = colors
        .iter()
        .map(|c| c.len())
        .min()
        .unwrap_or(0)
        .min(MAX_COMPONENTS);

    for (i, out) in out[..len].iter_mut().enumerate() {
        *out = colors
            .iter()
            .zip(weights)
            .map(|(color, weight)| color[i] * weight)
            .sum();
    }

    &out[..len]
}

struct CanvasTriangle<'a> {
    points: [Point; 3],
    colors: [&'a ColorComponents; 3],
}

impl<'a> CanvasTriangle<'a> {
    fn new(triangle: &'a Triangle, transform: Affine) -> Self {
        Self {
            points: triangle.vertices.each_ref().map(|v| transform * v.point),
            colors: triangle.vertices.each_ref().map(|v| &v.colors),
        }
    }

    fn extent(&self) -> f64 {
        let [a, b, c] = self.points;
        (a - b).hypot().max((b - c).hypot()).max((c - a).hypot())
    }

    fn bounds(&self) -> Rect {
        bounds(&self.points)
    }
}

fn draw_triangles<const N: usize>(
    canvas: &mut Canvas,
    triangles: &[CanvasTriangle<'_>],
    depth: u32,
    colors: &impl MeshColors<N>,
) {
    const CORNERS: [[f32; 3]; 3] = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];

    for triangle in triangles {
        draw_triangle_piece(canvas, triangle, triangle.points, CORNERS, depth, colors);
    }
}

fn draw_triangle_piece<const N: usize>(
    canvas: &mut Canvas,
    triangle: &CanvasTriangle<'_>,
    points: [Point; 3],
    weights: [[f32; 3]; 3],
    depth: u32,
    colors: &impl MeshColors<N>,
) {
    if !canvas.is_visible(&points) {
        return;
    }

    if depth == 0 {
        let mut buffer = [0.0; MAX_COMPONENTS];
        let values = weights.map(|w| colors.values(mix(triangle.colors, w, &mut buffer)));
        canvas.fill_triangle(points, values, &|v| colors.shade(v));

        return;
    }

    let [p0, p1, p2] = points;
    let [w0, w1, w2] = weights;
    let (m01, m12, m20) = (p0.midpoint(p1), p1.midpoint(p2), p2.midpoint(p0));
    let mid = |a: [f32; 3], b: [f32; 3]| [0, 1, 2].map(|i| 0.5 * (a[i] + b[i]));
    let (n01, n12, n20) = (mid(w0, w1), mid(w1, w2), mid(w2, w0));

    for (points, weights) in [
        ([p0, m01, m20], [w0, n01, n20]),
        ([m01, p1, m12], [n01, w1, n12]),
        ([m20, m12, p2], [n20, n12, w2]),
        ([m01, m12, m20], [n01, n12, n20]),
    ] {
        draw_triangle_piece(canvas, triangle, points, weights, depth - 1, colors);
    }
}

struct CanvasPatch<'a> {
    points: [[Point; 4]; 4],
    colors: &'a [[ColorComponents; 2]; 2],
}

impl<'a> CanvasPatch<'a> {
    fn new(patch: &'a Patch, transform: Affine) -> Self {
        Self {
            points: patch
                .control_points
                .map(|column| column.map(|p| transform * p)),
            colors: &patch.colors,
        }
    }

    fn extent(&self) -> f64 {
        let length = |points: [Point; 4]| points.windows(2).map(|w| (w[1] - w[0]).hypot()).sum();
        let columns = self.points.map(length);
        let rows = [0, 1, 2, 3].map(|j| length(self.points.map(|column| column[j])));

        columns.into_iter().chain(rows).fold(0.0, f64::max)
    }

    fn bounds(&self) -> Rect {
        bounds(self.points.as_flattened())
    }

    fn components<'b>(&self, u: f32, v: f32, out: &'b mut [f32; MAX_COMPONENTS]) -> &'b [f32] {
        let [[c00, c01], [c10, c11]] = self.colors;
        let weights = [(1.0 - u) * (1.0 - v), (1.0 - u) * v, u * (1.0 - v), u * v];

        mix([c00, c01, c10, c11], weights, out)
    }
}

const MAX_GRID_QUADS: usize = 4096;

#[inline]
fn cubic_bernstein(t: f64) -> [f64; 4] {
    let mt = 1.0 - t;
    let mt2 = mt * mt;
    let t2 = t * t;
    [mt2 * mt, 3.0 * mt2 * t, 3.0 * mt * t2, t2 * t]
}

fn eval_patch_grid_points(
    points: &[[Point; 4]; 4],
    nu: usize,
    nv: usize,
    grid_pts: &mut Vec<Point>,
) {
    let cols_u = nu + 1;
    let rows_v = nv + 1;
    grid_pts.clear();
    grid_pts.resize(cols_u * rows_v, Point::ZERO);

    let inv_u = 1.0 / nu as f64;
    let inv_v = 1.0 / nv as f64;

    let mut bu = Vec::with_capacity(cols_u);
    for i in 0..cols_u {
        bu.push(cubic_bernstein(i as f64 * inv_u));
    }

    for j in 0..rows_v {
        let bv = cubic_bernstein(j as f64 * inv_v);
        let mut c = [Point::ZERO; 4];
        for i in 0..4 {
            let p = &points[i];
            c[i] = Point::new(
                bv[0] * p[0].x + bv[1] * p[1].x + bv[2] * p[2].x + bv[3] * p[3].x,
                bv[0] * p[0].y + bv[1] * p[1].y + bv[2] * p[2].y + bv[3] * p[3].y,
            );
        }
        let row_offset = j * cols_u;
        for (i, b) in bu.iter().enumerate() {
            grid_pts[row_offset + i] = Point::new(
                b[0] * c[0].x + b[1] * c[1].x + b[2] * c[2].x + b[3] * c[3].x,
                b[0] * c[0].y + b[1] * c[1].y + b[2] * c[2].y + b[3] * c[3].y,
            );
        }
    }
}

fn draw_patches_param(
    canvas: &mut Canvas,
    patches: &[CanvasPatch<'_>],
    depth: u32,
    colors: &Parameter,
) {
    let mut grid_pts = Vec::new();
    let mut grid_vals = Vec::new();
    for patch in patches {
        draw_patch_param_piece(
            canvas,
            patch,
            patch.points,
            [[0.0, 1.0]; 2],
            [depth, depth],
            colors,
            &mut grid_pts,
            &mut grid_vals,
        );
    }
}

fn draw_patch_param_piece(
    canvas: &mut Canvas,
    patch: &CanvasPatch<'_>,
    points: [[Point; 4]; 4],
    [u_range, v_range]: [[f32; 2]; 2],
    [u_depth, v_depth]: [u32; 2],
    colors: &Parameter,
    grid_pts: &mut Vec<Point>,
    grid_vals: &mut Vec<[f32; 1]>,
) {
    if !canvas.is_visible(points.as_flattened()) {
        return;
    }

    let nu = 1_usize << u_depth;
    let nv = 1_usize << v_depth;
    if nu * nv > MAX_GRID_QUADS {
        let halves = |[a, b]: [f32; 2]| [[a, 0.5 * (a + b)], [0.5 * (a + b), b]];
        if v_depth > 0 {
            let (low, high) = split_rows(points);
            for (pts, vr) in [low, high].into_iter().zip(halves(v_range)) {
                draw_patch_param_piece(
                    canvas,
                    patch,
                    pts,
                    [u_range, vr],
                    [u_depth, v_depth - 1],
                    colors,
                    grid_pts,
                    grid_vals,
                );
            }
        } else {
            let (low, high) = split_columns(points);
            for (pts, ur) in [low, high].into_iter().zip(halves(u_range)) {
                draw_patch_param_piece(
                    canvas,
                    patch,
                    pts,
                    [ur, v_range],
                    [u_depth - 1, v_depth],
                    colors,
                    grid_pts,
                    grid_vals,
                );
            }
        }
        return;
    }

    eval_patch_grid_points(&points, nu, nv, grid_pts);
    let cols_u = nu + 1;
    let rows_v = nv + 1;
    let inv_u = 1.0 / nu as f32;
    let inv_v = 1.0 / nv as f32;
    let [[c00, c01], [c10, c11]] = patch.colors;
    let (v00, v01, v10, v11) = (
        c00.first().copied().unwrap_or(0.0),
        c01.first().copied().unwrap_or(0.0),
        c10.first().copied().unwrap_or(0.0),
        c11.first().copied().unwrap_or(0.0),
    );
    grid_vals.clear();
    grid_vals.reserve(cols_u * rows_v);
    for j in 0..rows_v {
        let v = v_range[0] + (v_range[1] - v_range[0]) * (j as f32 * inv_v);
        let mv = 1.0 - v;
        let left = v00 * mv + v01 * v;
        let right = v10 * mv + v11 * v;
        for i in 0..cols_u {
            let u = u_range[0] + (u_range[1] - u_range[0]) * (i as f32 * inv_u);
            let val = left * (1.0 - u) + right * u;
            grid_vals.push([(val - colors.t0) * colors.scale]);
        }
    }

    let shade = |v: &[f32; 1]| colors.shade(v);
    for j in 0..nv {
        let r0 = j * cols_u;
        let r1 = r0 + cols_u;
        for i in 0..nu {
            let i00 = r0 + i;
            let i10 = i00 + 1;
            let i01 = r1 + i;
            let i11 = i01 + 1;
            canvas.fill_triangle(
                [grid_pts[i00], grid_pts[i10], grid_pts[i01]],
                [grid_vals[i00], grid_vals[i10], grid_vals[i01]],
                &shade,
            );
            canvas.fill_triangle(
                [grid_pts[i10], grid_pts[i11], grid_pts[i01]],
                [grid_vals[i10], grid_vals[i11], grid_vals[i01]],
                &shade,
            );
        }
    }
}

fn draw_patches_direct(
    canvas: &mut Canvas,
    patches: &[CanvasPatch<'_>],
    depth: u32,
    pattern: &EncodedShadingPattern,
) {
    let mut grid_pts = Vec::new();
    let mut encoded = Vec::new();
    let mut grid_colors = Vec::new();
    for patch in patches {
        draw_patch_direct_piece(
            canvas,
            patch,
            patch.points,
            [[0.0, 1.0]; 2],
            [depth, depth],
            pattern,
            &mut grid_pts,
            &mut encoded,
            &mut grid_colors,
        );
    }
}

fn draw_patch_direct_piece(
    canvas: &mut Canvas,
    patch: &CanvasPatch<'_>,
    points: [[Point; 4]; 4],
    [u_range, v_range]: [[f32; 2]; 2],
    [u_depth, v_depth]: [u32; 2],
    pattern: &EncodedShadingPattern,
    grid_pts: &mut Vec<Point>,
    encoded: &mut Vec<u8>,
    grid_colors: &mut Vec<[f32; 4]>,
) {
    if !canvas.is_visible(points.as_flattened()) {
        return;
    }

    let nu = 1_usize << u_depth;
    let nv = 1_usize << v_depth;
    if nu * nv > MAX_GRID_QUADS {
        let halves = |[a, b]: [f32; 2]| [[a, 0.5 * (a + b)], [0.5 * (a + b), b]];
        if v_depth > 0 {
            let (low, high) = split_rows(points);
            for (pts, vr) in [low, high].into_iter().zip(halves(v_range)) {
                draw_patch_direct_piece(
                    canvas,
                    patch,
                    pts,
                    [u_range, vr],
                    [u_depth, v_depth - 1],
                    pattern,
                    grid_pts,
                    encoded,
                    grid_colors,
                );
            }
        } else {
            let (low, high) = split_columns(points);
            for (pts, ur) in [low, high].into_iter().zip(halves(u_range)) {
                draw_patch_direct_piece(
                    canvas,
                    patch,
                    pts,
                    [ur, v_range],
                    [u_depth - 1, v_depth],
                    pattern,
                    grid_pts,
                    encoded,
                    grid_colors,
                );
            }
        }
        return;
    }

    eval_patch_grid_points(&points, nu, nv, grid_pts);
    let cols_u = nu + 1;
    let rows_v = nv + 1;
    let count = cols_u * rows_v;
    let inv_u = 1.0 / nu as f32;
    let inv_v = 1.0 / nv as f32;

    let num_comp = pattern.color_space.num_components() as usize;
    let mut buffer = [0.0; MAX_COMPONENTS];
    encoded.clear();
    encoded.reserve(count * num_comp);
    for j in 0..rows_v {
        let v = v_range[0] + (v_range[1] - v_range[0]) * (j as f32 * inv_v);
        for i in 0..cols_u {
            let u = u_range[0] + (u_range[1] - u_range[0]) * (i as f32 * inv_u);
            let comp = patch.components(u, v, &mut buffer);
            encoded.extend_from_slice(&pattern.color_space.encode_values(comp));
        }
    }

    pattern.convert_batch(encoded, count, grid_colors);

    let shade = |v: &[f32; 4]| *v;
    for j in 0..nv {
        let r0 = j * cols_u;
        let r1 = r0 + cols_u;
        for i in 0..nu {
            let i00 = r0 + i;
            let i10 = i00 + 1;
            let i01 = r1 + i;
            let i11 = i01 + 1;
            canvas.fill_triangle(
                [grid_pts[i00], grid_pts[i10], grid_pts[i01]],
                [grid_colors[i00], grid_colors[i10], grid_colors[i01]],
                &shade,
            );
            canvas.fill_triangle(
                [grid_pts[i10], grid_pts[i11], grid_pts[i01]],
                [grid_colors[i10], grid_colors[i11], grid_colors[i01]],
                &shade,
            );
        }
    }
}

fn split_rows(points: [[Point; 4]; 4]) -> ([[Point; 4]; 4], [[Point; 4]; 4]) {
    let split = points.map(split_cubic);

    (split.map(|(low, _)| low), split.map(|(_, high)| high))
}

fn split_columns(points: [[Point; 4]; 4]) -> ([[Point; 4]; 4], [[Point; 4]; 4]) {
    let mut low = points;
    let mut high = points;

    for j in 0..4 {
        let (l, h) = split_cubic(points.map(|column| column[j]));

        for i in 0..4 {
            low[i][j] = l[i];
            high[i][j] = h[i];
        }
    }

    (low, high)
}

fn split_cubic([p0, p1, p2, p3]: [Point; 4]) -> ([Point; 4], [Point; 4]) {
    let (p01, p12, p23) = (p0.midpoint(p1), p1.midpoint(p2), p2.midpoint(p3));
    let (p012, p123) = (p01.midpoint(p12), p12.midpoint(p23));
    let p0123 = p012.midpoint(p123);

    ([p0, p01, p012, p0123], [p0123, p123, p23, p3])
}
