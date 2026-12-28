//! The postcondition of every save: hayro reads `base ++ update` as the base
//! with exactly the edits the layer asked for, or the update is refused.
//!
//! It is a comparison of two PDFs the caller has already opened, so a caller
//! that keeps the base and its updates in one buffer never copies the base.
//!
//! Both sides are hayro's own reading, so a file the writer misunderstands
//! can't be saved wrongly: whatever the writer did, the reread file has to
//! agree with the base everywhere the layer didn't ask for a change.

use crate::form::{VALUE, form};
use crate::read::parse;
use crate::{Annotation, Control, Error, OFF, appearance, read};
use hayro_syntax::Pdf;
use hayro_syntax::object::{Array, Dict, MaybeRef, Name, Object, ObjectIdentifier};
use hayro_syntax::xref::ObjectLocation;
use std::collections::{BTreeMap, BTreeSet, HashSet};

/// One entry of an edited page's `/Annots` after the layer.
#[derive(Clone, Debug)]
pub(crate) enum Item {
    /// The base page's entry at this index, unchanged.
    Kept(usize),
    /// An annotation the update wrote, holding `Expected::written[id]`.
    Written(ObjectIdentifier),
    /// A note's new pop-up.
    Popup {
        id: ObjectIdentifier,
        parent: ObjectIdentifier,
    },
}

/// What reading `base ++ update` must give, recorded when a layer is
/// written: check it with [`Expected::verify`].
#[derive(Clone, Debug, Default)]
pub struct Expected {
    /// Each edited page's annotation list.
    pub(crate) pages: BTreeMap<usize, Vec<Item>>,
    /// Each edited page's removed annotations and pop-ups.
    pub(crate) removed: BTreeMap<usize, BTreeSet<ObjectIdentifier>>,
    /// The model each written annotation holds.
    pub(crate) written: BTreeMap<ObjectIdentifier, Annotation>,
    /// The edit that wrote each annotation.
    pub(crate) edits: BTreeMap<ObjectIdentifier, usize>,
    /// The value of each filled field.
    pub(crate) filled: BTreeMap<ObjectIdentifier, Vec<String>>,
}

impl Expected {
    /// The index, in the layer's edits, of the add or replacement that wrote
    /// `object`; `None` for an object the update doesn't write.
    pub fn edit(&self, object: ObjectIdentifier) -> Option<usize> {
        self.edits.get(&object).copied()
    }

    /// Whether `saved`, the base followed by the update this was recorded
    /// with, reads as `base` with exactly the layer's edits: the same trailer
    /// and pages, every page unchanged but for `/Annots`, each edited page's
    /// annotations as asked with appearances the renderer draws, and no other
    /// object of the base resolving into the update. Both are as `hayro`
    /// reads them. Otherwise [`Error::Damaged`].
    ///
    /// `saved` must hold `base`'s bytes first. When it shares their memory,
    /// as it does over one buffer that holds the base and appends updates,
    /// nothing is copied or compared byte for byte.
    pub fn verify(&self, base: &Pdf, saved: &Pdf) -> Result<(), Error> {
        if base.xref().is_overlay() {
            return Err(Error::OverlayBase);
        }
        let (old, new) = (base.data().as_ref(), saved.data().as_ref());
        let prefix = new.get(..old.len()).ok_or(Error::Damaged)?;
        if prefix.as_ptr() != old.as_ptr() && prefix != old {
            return Err(Error::Damaged);
        }
        let ok = check(base, saved, old.len(), self);
        // A lookup the comparison made can send hayro to repair the file.
        if !ok || saved.xref().is_repaired() {
            return Err(Error::Damaged);
        }
        Ok(())
    }
}

/// Open `bytes`, the base followed by an update, the way the base was opened.
pub(crate) fn open(base: &Pdf, bytes: impl Into<hayro_syntax::PdfData>) -> Result<Pdf, Error> {
    match base.encryption() {
        Some(e) => Pdf::new_with_encryption(bytes, &e),
        None => Pdf::new(bytes),
    }
    .map_err(|_| Error::Damaged)
}

fn check(base: &Pdf, saved: &Pdf, base_len: usize, expected: &Expected) -> bool {
    let (Some(old), Some(new)) = (base.xref().trailer(), saved.xref().trailer()) else {
        return false;
    };
    if !["Root", "Info", "Encrypt", "ID"]
        .iter()
        .all(|key| same_entry(&old, &new, key))
    {
        return false;
    }

    // The base objects the update rewrote: anything else of the base's must
    // still resolve where it did.
    let rewritten = rewritten(base, saved, base_len);
    let Some(mut allowed) = filled(base, saved, &expected.filled) else {
        return false;
    };
    let fields = allowed.clone();

    let (old_pages, new_pages) = (base.pages(), saved.pages());
    if old_pages.len() != new_pages.len() {
        return false;
    }
    for (index, (old, new)) in old_pages.iter().zip(new_pages.iter()).enumerate() {
        let id = old.raw().obj_id();
        if id.is_none() || new.raw().obj_id() != id {
            return false;
        }
        let Some(items) = expected.pages.get(&index) else {
            // An untouched page is the same object with the same bytes.
            if old.raw().data() != new.raw().data() {
                return false;
            }
            continue;
        };
        allowed.extend(id);
        let same_page = same_dict_except(old.raw(), new.raw(), &[b"Annots"])
            && corners(old.media_box()) == corners(new.media_box())
            && corners(old.crop_box()) == corners(new.crop_box())
            && old.initial_transform(false) == new.initial_transform(false);
        let removed = expected.removed.get(&index);
        if !same_page || !same_annots(old.raw(), new.raw(), items, removed, saved, expected) {
            return false;
        }
        // A kept entry points at an object the update left alone.
        let old_items = annots(old.raw());
        for item in items {
            match item {
                Item::Kept(i) => {
                    if let Some(MaybeRef::Ref(r)) = old_items.get(*i)
                        && rewritten.contains(&ObjectIdentifier::from(*r))
                        && !fields.contains(&ObjectIdentifier::from(*r))
                    {
                        return false;
                    }
                }
                Item::Written(id) => {
                    allowed.insert(*id);
                }
                Item::Popup { .. } => {}
            }
        }
    }
    rewritten.iter().all(|id| allowed.contains(id))
}

/// The objects of the filled fields, if the form reads back with the values
/// they were given and otherwise as it was.
fn filled(
    base: &Pdf,
    saved: &Pdf,
    values: &BTreeMap<ObjectIdentifier, Vec<String>>,
) -> Option<BTreeSet<ObjectIdentifier>> {
    let mut objects = BTreeSet::new();
    if values.is_empty() {
        return Some(objects);
    }
    let (old, new) = (form(base), form(saved));
    if old.fields.len() != new.fields.len() {
        return None;
    }
    for (old, new) in old.fields.iter().zip(&new.fields) {
        let mut want = old.clone();
        if let Some(values) = values.get(&old.object) {
            objects.extend([old.object, old.widget]);
            want.values = match &old.control {
                Control::Check { on } | Control::Radio { on, .. } if !values.contains(on) => {
                    vec![OFF.into()]
                }
                Control::Check { on } | Control::Radio { on, .. } => vec![on.clone()],
                _ => values.clone(),
            };
            want.has_appearance = !old.rect.is_zero_area();
        }
        if *new != want {
            return None;
        }
    }
    let same = objects.iter().all(|id| {
        let [old, new] = [base, saved].map(|pdf| pdf.xref().get::<Dict<'_>>(*id));
        old.zip(new)
            .is_some_and(|(old, new)| same_dict_except(&old, &new, VALUE))
    });
    same.then_some(objects)
}

/// The objects the base defines that now resolve into the update, by hayro's
/// cross-reference data on both sides. An object number the base uses counts
/// whatever generation the update gives it.
fn rewritten(base: &Pdf, saved: &Pdf, base_len: usize) -> BTreeSet<ObjectIdentifier> {
    if let Some(set) = saved
        .xref()
        .overlay_rewritten_base_objects(base.xref(), base_len)
    {
        return set;
    }
    let old: HashSet<u32> = base
        .xref()
        .locations()
        .into_iter()
        .map(|(id, _)| id.obj_number)
        .collect();
    let new = saved.xref().locations();
    // Object streams the update wrote take what is in them along.
    let streams: HashSet<u32> = new
        .iter()
        .filter_map(|(id, l)| match l {
            ObjectLocation::Offset(at) if *at >= base_len => Some(id.obj_number),
            _ => None,
        })
        .collect();
    new.into_iter()
        .filter(|(id, location)| {
            let in_update = match *location {
                ObjectLocation::Offset(at) => at >= base_len,
                ObjectLocation::InStream { stream, .. } => streams.contains(&stream),
            };
            in_update && old.contains(&id.obj_number)
        })
        .map(|(id, _)| id)
        .collect()
}

/// Whether the page's annotation list reads back as expected.
fn same_annots(
    old: &Dict<'_>,
    new: &Dict<'_>,
    items: &[Item],
    removed: Option<&BTreeSet<ObjectIdentifier>>,
    saved: &Pdf,
    expected: &Expected,
) -> bool {
    let old_items = annots(old);
    let new_items = annots(new);
    if new_items.len() != items.len() {
        return false;
    }
    let refers = |entry: &MaybeRef<Object<'_>>, id: ObjectIdentifier| matches!(entry, MaybeRef::Ref(r) if ObjectIdentifier::from(*r) == id);
    for (entry, item) in new_items.iter().zip(items) {
        if let (MaybeRef::Ref(r), Some(removed)) = (entry, removed)
            && removed.contains(&ObjectIdentifier::from(*r))
        {
            return false;
        }
        let ok = match item {
            Item::Kept(i) => old_items.get(*i).is_some_and(|o| same(o, entry)),
            Item::Written(id) => {
                refers(entry, *id)
                    && saved
                        .xref()
                        .get::<Dict<'_>>(*id)
                        .and_then(|d| parse(&d))
                        .is_some_and(|(read, painted)| {
                            painted && expected.written.get(id).is_some_and(|w| agrees(&read, w))
                        })
            }
            Item::Popup { id, parent } => {
                refers(entry, *id)
                    && saved.xref().get::<Dict<'_>>(*id).is_some_and(|d| {
                        d.get::<Name<'_>>("Subtype")
                            .is_some_and(|s| s.as_ref() == b"Popup")
                            && d.get_ref("Parent").map(ObjectIdentifier::from) == Some(*parent)
                    })
            }
        };
        if !ok {
            return false;
        }
    }
    true
}

fn corners(r: hayro_syntax::object::Rect) -> [f64; 4] {
    [r.x0, r.y0, r.x1, r.y1]
}

fn annots<'a>(page: &Dict<'a>) -> Vec<MaybeRef<Object<'a>>> {
    page.get::<Array<'a>>("Annots")
        .map(|a| a.raw_iter().collect())
        .unwrap_or_default()
}

/// Whether what reads back is the model that was written, to the precision
/// the writer writes numbers with.
fn agrees(read: &Annotation, want: &Annotation) -> bool {
    const EPS: f64 = 1e-3;
    let close = |a: f64, b: f64| (a - b).abs() <= EPS;
    let point = |a: &kurbo::Point, b: &kurbo::Point| close(a.x, b.x) && close(a.y, b.y);
    let want_rect = appearance::rect(want);
    let r = read.rect;
    let geometry =
        match want.kind {
            k if k.is_markup() => {
                read.quads.len() == want.quads.len()
                    && read.quads.iter().zip(&want.quads).all(|(a, b)| {
                        let b = read::normalize_quad(*b);
                        a.iter().zip(&b).all(|(p, q)| point(p, q))
                    })
            }
            crate::Kind::Ink => {
                read.ink.len() == want.ink.len()
                    && read.ink.iter().zip(&want.ink).all(|(a, b)| {
                        a.len() == b.len() && a.iter().zip(b).all(|(p, q)| point(p, q))
                    })
                    && close(f64::from(read.width), f64::from(want.width))
            }
            _ => true,
        };
    read.kind == want.kind
        && geometry
        && close(r.x0, want_rect.x0)
        && close(r.y0, want_rect.y0)
        && close(r.x1, want_rect.x1)
        && close(r.y1, want_rect.y1)
        && read
            .color
            .iter()
            .zip(want.color)
            .all(|(a, b)| close(f64::from(*a), f64::from(b.clamp(0.0, 1.0))))
        && read.contents == want.contents
        && read.flags == want.flags
        && read.name == want.name
}

fn same_entry(a: &Dict<'_>, b: &Dict<'_>, key: &str) -> bool {
    match (a.get_raw::<Object<'_>>(key), b.get_raw::<Object<'_>>(key)) {
        (Some(x), Some(y)) => same(&x, &y),
        (None, None) => true,
        _ => false,
    }
}

/// Whether two dictionaries hold the same entries, but for `except`.
fn same_dict_except(a: &Dict<'_>, b: &Dict<'_>, except: &[&[u8]]) -> bool {
    fn entries<'a>(d: &Dict<'a>, except: &[&[u8]]) -> Vec<(Name<'a>, MaybeRef<Object<'a>>)> {
        d.entries()
            .filter(|(k, _)| !except.contains(&k.as_ref()))
            .collect()
    }
    let (a, b) = (entries(a, except), entries(b, except));
    a.len() == b.len()
        && a.iter()
            .zip(&b)
            .all(|((ka, va), (kb, vb))| ka == kb && same(va, vb))
}

/// Whether two values read the same: references to the same object, or
/// direct values with the same contents.
fn same(a: &MaybeRef<Object<'_>>, b: &MaybeRef<Object<'_>>) -> bool {
    match (a, b) {
        (MaybeRef::Ref(x), MaybeRef::Ref(y)) => x == y,
        (MaybeRef::NotRef(x), MaybeRef::NotRef(y)) => match (x, y) {
            (Object::Dict(x), Object::Dict(y)) => same_dict_except(x, y, &[]),
            (Object::Array(x), Object::Array(y)) => {
                let (x, y): (Vec<_>, Vec<_>) = (x.raw_iter().collect(), y.raw_iter().collect());
                x.len() == y.len() && x.iter().zip(&y).all(|(a, b)| same(a, b))
            }
            (Object::Stream(_), _) | (_, Object::Stream(_)) => false,
            (x, y) => x == y,
        },
        _ => false,
    }
}
