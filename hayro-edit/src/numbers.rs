//! The first object number an update can give a new object.

use crate::Error;
use hayro_syntax::Pdf;
use hayro_syntax::object::{MaybeRef, Object};

/// One past every object number `pdf` defines or mentions. A new object
/// numbered at or above it can never become the target of a reference the
/// file already makes, even one that dangles today.
///
/// This reads every object the cross-reference data lists, including those
/// in object streams, and the trailer, and walks their dictionaries and
/// arrays for references. Stream bodies hold no references and are skipped.
pub(crate) fn first_free(pdf: &Pdf) -> Result<u32, Error> {
    let xref = pdf.xref();
    let mut highest: Option<u32> = None;
    let mut pending = Vec::new();
    let mut note = |n: u32| highest = highest.max(Some(n));
    for (id, _) in xref.locations() {
        note(id.obj_number);
        // An entry that doesn't lead to its object, such as one at offset 0,
        // resolves nothing for `hayro`, so it mentions nothing either.
        // Looking it up must not make hayro rebuild the index.
        if let Some(object) = xref.get_unrepaired::<Object<'_>>(id) {
            pending.push(object);
        }
        walk(&mut pending, &mut note);
    }
    if let Some(trailer) = xref.trailer() {
        pending.push(Object::Dict(trailer));
        walk(&mut pending, &mut note);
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

fn walk<'a>(pending: &mut Vec<Object<'a>>, note: &mut impl FnMut(u32)) {
    let mut visit = |item: MaybeRef<Object<'a>>, pending: &mut Vec<Object<'a>>| match item {
        MaybeRef::Ref(r) => note(r.obj_number),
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
        for key in dict.keys() {
            if let Some(item) = dict.get_raw::<Object<'_>>(key.as_ref()) {
                visit(item, pending);
            }
        }
    }
}
