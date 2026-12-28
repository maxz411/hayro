//! Reading a page's existing annotations into the model.

use crate::syntax::decode_text;
use crate::{Annotation, Found, Kind, flags};
use hayro_syntax::Pdf;
use hayro_syntax::object::{Array, Dict, MaybeRef, Name, Object, ObjectIdentifier, Stream};
use hayro_syntax::page::Page;
use kurbo::{Point, Rect, Shape, Vec2};
use std::collections::{BTreeMap, BTreeSet};

/// The page's highlight, underline, strike-out, ink and text annotations.
///
/// Replies (`/IRT`) and annotations flagged invisible, hidden or no-view are
/// left out, as are annotations that aren't indirect objects.
pub fn annotations(page: &Page<'_>) -> Vec<Found> {
    let Some(annots) = page.raw().get::<Array<'_>>("Annots") else {
        return Vec::new();
    };
    annots
        .raw_iter()
        .filter_map(|item| {
            let MaybeRef::Ref(r) = item else {
                return None;
            };
            let dict = page.xref().get::<Dict<'_>>(r.into())?;
            read(&dict).map(|(annotation, has_appearance)| Found {
                object: ObjectIdentifier::from(r),
                annotation,
                has_appearance,
            })
        })
        .collect()
}

/// The annotations more than one page lists. Editing one would change it
/// on each page, so the writer refuses to.
pub fn shared(pdf: &Pdf) -> BTreeSet<ObjectIdentifier> {
    let mut pages = BTreeMap::<ObjectIdentifier, usize>::new();
    for page in pdf.pages().iter() {
        let listed: BTreeSet<ObjectIdentifier> = page
            .raw()
            .get::<Array<'_>>("Annots")
            .map(|a| {
                a.raw_iter()
                    .filter_map(|item| match item {
                        MaybeRef::Ref(r) => Some(r.into()),
                        MaybeRef::NotRef(_) => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        for id in listed {
            *pages.entry(id).or_default() += 1;
        }
    }
    pages
        .into_iter()
        .filter_map(|(id, n)| (n > 1).then_some(id))
        .collect()
}

/// Whether the renderer draws the annotation's normal appearance, by its
/// rule: `/AP /N` is a stream, or a dictionary of states with the one `/AS`
/// names or `/Off`, which decodes and has a `/BBox`, and there is a `/Rect`.
/// The renderer scales the form's `/BBox`, as `f32` through its `/Matrix`,
/// onto the `/Rect`, as `f32`: that must be a finite, non-zero scale, or
/// nothing shows.
pub(crate) fn painted(dict: &Dict<'_>) -> bool {
    let stream = match dict
        .get::<Dict<'_>>("AP")
        .and_then(|ap| ap.get::<Object<'_>>("N"))
    {
        Some(Object::Stream(stream)) => stream,
        Some(Object::Dict(states)) => match dict
            .get::<Name<'_>>("AS")
            .and_then(|state| states.get::<Stream<'_>>(state.as_ref()))
            .or_else(|| states.get::<Stream<'_>>("Off"))
        {
            Some(stream) => stream,
            None => return false,
        },
        _ => return false,
    };
    let (Some(bbox), Some(rect)) = (
        stream.dict().get::<[f32; 4]>("BBox"),
        dict.get::<hayro_syntax::object::Rect>("Rect"),
    ) else {
        return false;
    };
    let matrix = stream
        .dict()
        .get::<[f64; 6]>("Matrix")
        .unwrap_or([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
    let [x0, y0, x1, y1] = bbox.map(f64::from);
    let drawn =
        (kurbo::Affine::new(matrix) * Rect::new(x0, y0, x1, y1).to_path(0.1)).bounding_box();
    let sx = rect.width() / drawn.width();
    let sy = rect.height() / drawn.height();
    let placed = [sx, sy, rect.x0 - sx * drawn.x0, rect.y0 - sy * drawn.y0];
    stream.decoded().is_ok() && sx != 0.0 && sy != 0.0 && placed.iter().all(|v| v.is_finite())
}

/// The annotation, unless it is a reply or flagged invisible, hidden or
/// no-view, and whether its appearance is drawn.
pub(crate) fn read(dict: &Dict<'_>) -> Option<(Annotation, bool)> {
    let flag_bits = dict.get::<u32>("F").unwrap_or(0);
    if dict.contains_key("IRT")
        || flag_bits & (flags::INVISIBLE | flags::HIDDEN | flags::NO_VIEW) != 0
    {
        return None;
    }
    parse(dict)
}

/// Any annotation of a modelled kind, and whether its appearance is drawn.
pub(crate) fn parse(dict: &Dict<'_>) -> Option<(Annotation, bool)> {
    let kind = Kind::from_subtype(dict.get::<Name<'_>>("Subtype")?.as_ref())?;
    let flag_bits = dict.get::<u32>("F").unwrap_or(0);

    let numbers = |key: &str| -> Vec<f64> {
        dict.get::<Array<'_>>(key)
            .map(|a| a.iter::<f64>().collect())
            .unwrap_or_default()
    };
    let points = |values: &[f64]| -> Vec<Point> {
        values
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&[x, y]| Point::new(x, y))
            .collect()
    };

    let rect = match numbers("Rect").as_slice() {
        [x0, y0, x1, y1] => Rect::new(*x0, *y0, *x1, *y1).abs(),
        _ => Rect::ZERO,
    };
    let mut quads: Vec<[Point; 4]> = numbers("QuadPoints")
        .as_chunks::<8>()
        .0
        .iter()
        .map(|&[x0, y0, x1, y1, x2, y2, x3, y3]| {
            normalize_quad([
                Point::new(x0, y0),
                Point::new(x1, y1),
                Point::new(x2, y2),
                Point::new(x3, y3),
            ])
        })
        .collect();
    // QuadPoints are required, but readers fall back to the rectangle.
    if kind.is_markup() && quads.is_empty() && !rect.is_zero_area() {
        quads.push([
            Point::new(rect.x0, rect.y1),
            Point::new(rect.x1, rect.y1),
            Point::new(rect.x0, rect.y0),
            Point::new(rect.x1, rect.y0),
        ]);
    }
    let ink = dict
        .get::<Array<'_>>("InkList")
        .map(|list| {
            list.iter::<Array<'_>>()
                .map(|stroke| points(&stroke.iter::<f64>().collect::<Vec<_>>()))
                .collect()
        })
        .unwrap_or_default();
    let width = dict
        .get::<Dict<'_>>("BS")
        .and_then(|bs| bs.get::<f32>("W"))
        .or_else(|| dict.get::<Array<'_>>("Border")?.iter::<f32>().nth(2))
        .unwrap_or(1.0);
    let text = |key: &str| {
        dict.get::<hayro_syntax::object::String<'_>>(key)
            .map(|s| decode_text(s.as_bytes()))
    };
    let has_appearance = painted(dict);

    let annotation = Annotation {
        kind,
        color: color(&numbers("C")),
        quads,
        ink,
        width,
        contents: text("Contents").unwrap_or_default(),
        rect,
        flags: flag_bits,
        name: text("NM"),
    };
    Some((annotation, has_appearance))
}

/// `/C` in gray, RGB or CMYK, as RGB. A missing or empty colour reads as black.
fn color(c: &[f64]) -> [f32; 3] {
    let c: Vec<f32> = c.iter().map(|&v| (v as f32).clamp(0.0, 1.0)).collect();
    match c.as_slice() {
        [g] => [*g; 3],
        [r, g, b] => [*r, *g, *b],
        [c, m, y, k] => [
            (1.0 - c) * (1.0 - k),
            (1.0 - m) * (1.0 - k),
            (1.0 - y) * (1.0 - k),
        ],
        _ => [0.0; 3],
    }
}

/// Reorder a quad to top-left, top-right, bottom-left, bottom-right.
///
/// Acrobat writes quads in that "Z" order; ISO 32000 describes them
/// counterclockwise from the bottom left. A Z-ordered quad read as a polygon
/// crosses itself, which tells the two apart. Producers that start from the
/// bottom are caught by checking that the top edge lies to the left of the
/// reading direction.
pub(crate) fn normalize_quad(p: [Point; 4]) -> [Point; 4] {
    let [tl, tr, bl, br] = if segments_cross(p[1], p[2], p[3], p[0]) {
        p
    } else {
        // Counterclockwise: bottom-left, bottom-right, top-right, top-left.
        [p[3], p[2], p[0], p[1]]
    };
    let up = {
        let d = tr - tl;
        Vec2::new(-d.y, d.x)
    };
    if (tl - bl).dot(up) < 0.0 {
        [bl, br, tl, tr]
    } else {
        [tl, tr, bl, br]
    }
}

fn segments_cross(a: Point, b: Point, c: Point, d: Point) -> bool {
    let side = |p: Point, q: Point, r: Point| (q - p).cross(r - p);
    let (d1, d2) = (side(c, d, a), side(c, d, b));
    let (d3, d4) = (side(a, b, c), side(a, b, d));
    d1 * d2 < 0.0 && d3 * d4 < 0.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quad_orders() {
        let (tl, tr, bl, br) = (
            Point::new(0.0, 10.0),
            Point::new(20.0, 10.0),
            Point::new(0.0, 0.0),
            Point::new(20.0, 0.0),
        );
        let want = [tl, tr, bl, br];
        assert_eq!(normalize_quad([tl, tr, bl, br]), want);
        assert_eq!(normalize_quad([bl, br, tr, tl]), want);
        assert_eq!(normalize_quad([bl, br, tl, tr]), want);
    }

    #[test]
    fn colors() {
        assert_eq!(color(&[0.5]), [0.5; 3]);
        assert_eq!(color(&[0.0, 0.0, 1.0, 0.0]), [1.0, 1.0, 0.0]);
    }
}
