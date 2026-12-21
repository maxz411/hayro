//! The first object number an update can give a new object.

use crate::Error;
use hayro_syntax::Pdf;
use hayro_syntax::object::{MaybeRef, ObjRef, Object, ObjectIdentifier};
use hayro_syntax::xref::{ObjectLocation, XRef};
use std::collections::HashSet;

/// One past every object number `pdf` defines or mentions. A new object
/// numbered at or above it can never become the target of a reference the
/// file already makes, even one that dangles today.
///
/// This reads every object the cross-reference data lists, including those
/// in object streams, and the trailer, and walks their dictionaries and
/// arrays for references. Stream bodies hold no references and are skipped.
///
/// A listed entry that doesn't lead to its object (offset 0, an offset that
/// misses, a wrong object-stream index) is looked up without having hayro
/// rebuild its index, and is fine as long as nothing refers to it. If
/// something does, reading that reference has hayro rebuild the index and
/// find an object whose references this never saw: [`Error::Damaged`].
pub(crate) fn first_free(pdf: &Pdf) -> Result<u32, Error> {
    let xref = pdf.xref();
    let locations = xref.locations();
    let (mut highest, unresolved) = scan_highest_and_unresolved(xref, &locations);

    if let Some(trailer) = xref.trailer() {
        let mut pending = vec![Object::Dict(trailer)];
        walk(&mut pending, &mut |r| {
            highest = highest.max(Some(r.obj_number));
        });
    }

    // Only build a lookup set and check references when the xref actually has
    // unresolved entries (rare); avoids hashing every reference in valid PDFs.
    if !unresolved.is_empty() {
        let unresolved_set: HashSet<ObjectIdentifier> = unresolved.into_iter().collect();
        if references_any(xref, &locations, &unresolved_set) {
            return Err(Error::Damaged);
        }
    }

    // A broken stream /Length or object stream can still have hayro rebuild.
    if xref.is_repaired() {
        return Err(Error::Damaged);
    }
    match highest {
        Some(n) => n.checked_add(1).ok_or(Error::Damaged),
        None => Ok(0),
    }
}

#[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
fn scan_slice<'a>(
    xref: &'a XRef,
    ids: &[ObjectIdentifier],
    pending: &mut Vec<Object<'a>>,
) -> (Option<u32>, Vec<ObjectIdentifier>) {
    let mut highest: Option<u32> = None;
    let mut unresolved = Vec::new();
    for &id in ids {
        highest = highest.max(Some(id.obj_number));
        match xref.get_unrepaired::<Object<'_>>(id) {
            Some(object) => {
                pending.push(object);
                walk(pending, &mut |r| {
                    highest = highest.max(Some(r.obj_number));
                });
            }
            None => unresolved.push(id),
        }
    }
    (highest, unresolved)
}

fn scan_highest_and_unresolved(
    xref: &XRef,
    locations: &[(ObjectIdentifier, ObjectLocation)],
) -> (Option<u32>, Vec<ObjectIdentifier>) {
    #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
    if locations.len() >= 1024 {
        use rayon::prelude::*;

        let mut normal = Vec::new();
        let mut in_stream: Vec<(u32, ObjectIdentifier)> = Vec::new();
        for &(id, loc) in locations {
            match loc {
                ObjectLocation::Offset(_) => normal.push(id),
                ObjectLocation::InStream { stream, .. } => in_stream.push((stream, id)),
            }
        }
        in_stream.sort_unstable_by_key(|&(stream, _)| stream);

        // Group object-stream members by stream so each object stream is
        // decoded once on a single worker without contention.
        let mut groups: Vec<Vec<ObjectIdentifier>> = Vec::new();
        let mut i = 0;
        while i < in_stream.len() {
            let stream = in_stream[i].0;
            let start = i;
            while i < in_stream.len() && in_stream[i].0 == stream {
                i += 1;
            }
            groups.push(in_stream[start..i].iter().map(|&(_, id)| id).collect());
        }

        let (h_norm, mut u_norm) = normal
            .par_chunks(512)
            .map(|chunk| {
                let mut pending = Vec::new();
                scan_slice(xref, chunk, &mut pending)
            })
            .reduce(
                || (None, Vec::new()),
                |(h1, mut u1), (h2, u2)| {
                    u1.extend(u2);
                    (h1.max(h2), u1)
                },
            );

        let (h_stm, u_stm) = groups
            .par_iter()
            .map(|group| {
                let mut pending = Vec::new();
                scan_slice(xref, group, &mut pending)
            })
            .reduce(
                || (None, Vec::new()),
                |(h1, mut u1), (h2, u2)| {
                    u1.extend(u2);
                    (h1.max(h2), u1)
                },
            );

        u_norm.extend(u_stm);
        return (h_norm.max(h_stm), u_norm);
    }

    let mut highest: Option<u32> = None;
    let mut unresolved = Vec::new();
    let mut pending = Vec::new();
    for &(id, _) in locations {
        highest = highest.max(Some(id.obj_number));
        match xref.get_unrepaired::<Object<'_>>(id) {
            Some(object) => {
                pending.push(object);
                walk(&mut pending, &mut |r| {
                    highest = highest.max(Some(r.obj_number));
                });
            }
            None => unresolved.push(id),
        }
    }
    (highest, unresolved)
}

fn references_any(
    xref: &XRef,
    locations: &[(ObjectIdentifier, ObjectLocation)],
    targets: &HashSet<ObjectIdentifier>,
) -> bool {
    let mut pending = Vec::new();
    let mut hit = false;
    for &(id, _) in locations {
        if let Some(object) = xref.get_unrepaired::<Object<'_>>(id) {
            pending.push(object);
            walk(&mut pending, &mut |r| {
                if targets.contains(&ObjectIdentifier::from(r)) {
                    hit = true;
                }
            });
            if hit {
                return true;
            }
        }
    }
    if let Some(trailer) = xref.trailer() {
        pending.push(Object::Dict(trailer));
        walk(&mut pending, &mut |r| {
            if targets.contains(&ObjectIdentifier::from(r)) {
                hit = true;
            }
        });
    }
    hit
}

fn walk<'a>(pending: &mut Vec<Object<'a>>, note: &mut impl FnMut(ObjRef)) {
    let mut visit = |item: MaybeRef<Object<'a>>, pending: &mut Vec<Object<'a>>| match item {
        MaybeRef::Ref(r) => note(r),
        MaybeRef::NotRef(object @ (Object::Dict(_) | Object::Array(_) | Object::Stream(_))) => {
            pending.push(object);
        }
        MaybeRef::NotRef(_) => {}
    };
    while let Some(object) = pending.pop() {
        let dict = match object {
            Object::Dict(dict) => dict,
            Object::Stream(stream) => stream.dict().clone(),
            Object::Array(array) => {
                for item in array.raw_iter() {
                    visit(item, pending);
                }
                continue;
            }
            _ => continue,
        };
        for item in dict.raw_values() {
            visit(item, pending);
        }
    }
}
