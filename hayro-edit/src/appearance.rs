//! Appearance streams drawn from the model, and the rectangles they fill.

use crate::syntax::num;
use crate::{Annotation, Kind};
use core::fmt::Write;
use kurbo::{Point, Rect};

/// A normal appearance: content drawn in default user space over `bbox`.
pub(crate) struct Appearance {
    pub(crate) bbox: Rect,
    pub(crate) content: String,
    /// Whether the content uses the `/GS0` multiply graphics state.
    pub(crate) multiply: bool,
}

const NOTE_OUTLINE: [f32; 3] = [
    0x70 as f32 / 255.0,
    0x51 as f32 / 255.0,
    0x16 as f32 / 255.0,
];

/// The `/Rect` written for an annotation.
pub(crate) fn rect(a: &Annotation) -> Rect {
    let bounds = |points: &mut dyn Iterator<Item = Point>, pad: f64| {
        let mut points = points.peekable();
        let first = points.peek().copied().unwrap_or_default();
        points
            .fold(Rect::from_points(first, first), |r, p| r.union_pt(p))
            .inflate(pad, pad)
    };
    match a.kind {
        Kind::Text => a.rect.abs(),
        // Strokes never leave the quads by more than their weight.
        Kind::Highlight | Kind::Underline | Kind::StrikeOut => bounds(
            &mut a.quads.iter().flatten().copied(),
            if a.kind == Kind::Highlight { 0.0 } else { 1.0 },
        ),
        Kind::Ink => bounds(
            &mut a.ink.iter().flatten().copied(),
            f64::from(a.width.max(0.0)) / 2.0 + 1.0,
        ),
    }
}

pub(crate) fn draw(a: &Annotation) -> Appearance {
    let bbox = rect(a);
    let mut c = String::new();
    let mut multiply = false;
    match a.kind {
        Kind::Highlight => {
            multiply = true;
            c.push_str("/GS0 gs\n");
            color(&mut c, tint(a.color), "rg");
            for q in &a.quads {
                let [tl, tr, bl, br] = *q;
                move_to(&mut c, tl);
                line_to(&mut c, tr);
                line_to(&mut c, br);
                line_to(&mut c, bl);
                c.push_str("h\n");
            }
            c.push_str("f\n");
        }
        Kind::Underline | Kind::StrikeOut => {
            let t = if a.kind == Kind::Underline {
                0.84
            } else {
                0.58
            };
            color(&mut c, a.color, "RG");
            for q in &a.quads {
                let [tl, tr, bl, br] = *q;
                let height = tl.midpoint(tr).distance(bl.midpoint(br));
                let _ = writeln!(c, "{} w", num((0.07 * height).max(1.0)));
                move_to(&mut c, tl.lerp(bl, t));
                line_to(&mut c, tr.lerp(br, t));
                c.push_str("S\n");
            }
        }
        Kind::Ink => {
            color(&mut c, a.color, "RG");
            let _ = writeln!(c, "{} w 1 J 1 j", num(f64::from(a.width)));
            for stroke in &a.ink {
                smooth_stroke(&mut c, stroke);
            }
        }
        Kind::Text => note(&mut c, bbox, a.color),
    }
    Appearance {
        bbox,
        content: c,
        multiply,
    }
}

/// Curve through the midpoints of consecutive samples, with each sample as
/// the control point between them.
fn smooth_stroke(c: &mut String, points: &[Point]) {
    match points {
        [] => {}
        // A dot: a zero-length line drawn with round caps.
        [p] => {
            move_to(c, *p);
            line_to(c, *p);
        }
        [first, .., last] => {
            move_to(c, *first);
            let mut current = *first;
            for pair in points.windows(2).skip(1) {
                let (control, end) = (pair[0], pair[0].midpoint(pair[1]));
                // Quadratic to cubic.
                let c1 = current.lerp(control, 2.0 / 3.0);
                let c2 = end.lerp(control, 2.0 / 3.0);
                let _ = writeln!(
                    c,
                    "{} {} {} {} {} {} c",
                    num(c1.x),
                    num(c1.y),
                    num(c2.x),
                    num(c2.y),
                    num(end.x),
                    num(end.y)
                );
                current = end;
            }
            line_to(c, *last);
        }
    }
    c.push_str("S\n");
}

/// A sticky note filling `r`, its top-right corner folded over.
fn note(c: &mut String, r: Rect, fill: [f32; 3]) {
    let fold = 0.34 * r.width();
    let (x0, y0, x1, y1) = (r.x0, r.y0, r.x1, r.y1);
    color(c, tint(fill), "rg");
    move_to(c, Point::new(x0, y0));
    line_to(c, Point::new(x1, y0));
    line_to(c, Point::new(x1, y1 - fold));
    line_to(c, Point::new(x1 - fold, y1));
    line_to(c, Point::new(x0, y1));
    c.push_str("h f\n");
    color(c, fill, "rg");
    color(c, NOTE_OUTLINE, "RG");
    let _ = writeln!(c, "{} w 1 j", num(r.width() / 14.0));
    move_to(c, Point::new(x1 - fold, y1));
    line_to(c, Point::new(x1 - fold, y1 - fold));
    line_to(c, Point::new(x1, y1 - fold));
    c.push_str("h B\n");
}

/// The lightened tint used for fills: each channel 0.4 + 0.6 c.
fn tint(c: [f32; 3]) -> [f32; 3] {
    c.map(|v| 0.4 + 0.6 * v.clamp(0.0, 1.0))
}

fn color(c: &mut String, rgb: [f32; 3], op: &str) {
    let [r, g, b] = rgb.map(|v| num(f64::from(v.clamp(0.0, 1.0))));
    let _ = writeln!(c, "{r} {g} {b} {op}");
}

fn move_to(c: &mut String, p: Point) {
    let _ = writeln!(c, "{} {} m", num(p.x), num(p.y));
}

fn line_to(c: &mut String, p: Point) {
    let _ = writeln!(c, "{} {} l", num(p.x), num(p.y));
}
