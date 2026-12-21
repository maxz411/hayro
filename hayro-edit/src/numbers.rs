//! The first object number an update can give a new object.

use crate::Error;
use hayro_syntax::Pdf;
use hayro_syntax::object::{MaybeRef, ObjRef, Object, ObjectIdentifier};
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
    let mut highest: Option<u32> = None;
    let mut referenced = HashSet::new();
    let mut unresolved = Vec::new();
    let mut pending = Vec::new();
    for (id, _) in xref.locations() {
        highest = highest.max(Some(id.obj_number));
        match xref.get_unrepaired::<Object<'_>>(id) {
            Some(object) => pending.push(object),
            None => unresolved.push(id),
        }
        walk(&mut pending, &mut |r| {
            highest = highest.max(Some(r.obj_number));
            referenced.insert(ObjectIdentifier::from(r));
        });
    }
    if let Some(trailer) = xref.trailer() {
        pending.push(Object::Dict(trailer));
        walk(&mut pending, &mut |r| {
            highest = highest.max(Some(r.obj_number));
            referenced.insert(ObjectIdentifier::from(r));
        });
    }
    if unresolved.iter().any(|id| referenced.contains(id)) {
        return Err(Error::Damaged);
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
        for key in dict.keys() {
            if let Some(item) = dict.get_raw::<Object<'_>>(key.as_ref()) {
                visit(item, pending);
            }
        }
    }
}
