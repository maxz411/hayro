//! Writing a layer as an incremental update.
//!
//! Where the writer can't account for the whole of what it rewrites, such as
//! a dictionary with stray tokens or a page written inline in `/Kids`, it
//! refuses with [`Error::Damaged`] rather than write a wrong file.

use crate::appearance::{self, Appearance};
use crate::syntax::{array_items, date, dict_entries, num, string, text_bytes};
use crate::tail::{self, Tail};
use crate::{Annotation, Edit, Error, Kind, Layer, flags};
use core::cell::Cell;
use hayro_syntax::object::{Array, Dict, MaybeRef, ObjRef, Object, ObjectIdentifier};
use hayro_syntax::page::Page;
use hayro_syntax::reader::{Reader, ReaderExt};
use hayro_syntax::{Encryption, Pdf};
use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::io::Write;

/// Keys of an annotation dictionary the model and the writer cover. A replaced
/// annotation keeps every other entry.
const MODELLED: &[&[u8]] = &[
    b"Type",
    b"Subtype",
    b"Rect",
    b"P",
    b"C",
    b"F",
    b"NM",
    b"M",
    b"AP",
    b"AS",
    b"QuadPoints",
    b"InkList",
    b"BS",
    b"Contents",
];

/// A page's `/Annots` while the layer is applied.
struct PageAnnots<'a> {
    /// The page's own object.
    id: ObjectIdentifier,
    /// Each entry as written, with its object if it is a reference.
    items: Vec<(Vec<u8>, Option<ObjectIdentifier>)>,
    /// The array the entries come from, to copy direct ones.
    array: Option<Array<'a>>,
}

struct Update {
    /// How new strings and streams are encrypted, for an encrypted base.
    crypt: Option<Encryption>,
    /// Set when there was no random source for an AES initialization vector.
    no_random: Cell<bool>,
    modified: Option<i64>,
    next: u32,
    objects: BTreeMap<ObjectIdentifier, Vec<u8>>,
}

pub(crate) fn update(
    layer: &Layer,
    pdf: &Pdf,
    offset: usize,
    modified: Option<i64>,
) -> Result<Vec<u8>, Error> {
    let tail = tail::read(pdf)?;
    // New objects go above every object the file indexes, whatever /Size says.
    let indexed = match pdf.xref().highest_object_number() {
        Some(n) => n.checked_add(1).ok_or(Error::Damaged)?,
        None => 0,
    };
    let mut u = Update {
        crypt: pdf.encryption(),
        no_random: Cell::new(false),
        modified,
        next: indexed.max(tail.size),
        objects: BTreeMap::new(),
    };
    let mut pages: BTreeMap<usize, PageAnnots<'_>> = BTreeMap::new();

    for (i, edit) in layer.edits.iter().enumerate() {
        let index = match edit {
            Edit::Add { page, .. } | Edit::Replace { page, .. } | Edit::Remove { page, .. } => {
                *page
            }
        };
        let page = pdf.pages().get(index).ok_or(Error::PageOutOfRange(index))?;
        let annots = match pages.entry(index) {
            Entry::Occupied(e) => e.into_mut(),
            Entry::Vacant(e) => e.insert(PageAnnots::read(pdf, page)?),
        };
        let page_id = annots.id;
        let position = |object: ObjectIdentifier| {
            annots
                .items
                .iter()
                .position(|(_, id)| *id == Some(object))
                .ok_or(Error::NotOnPage {
                    page: index,
                    object,
                })
        };

        match edit {
            Edit::Add { annotation, .. } => {
                let id = u.alloc()?;
                annots.items.push((reference(id), Some(id)));
                let popup = match annotation.kind {
                    Kind::Text => Some(u.alloc()?),
                    _ => None,
                };
                u.annotation(id, annotation, page_id, popup, None)?;
                if let Some(popup) = popup {
                    u.popup(popup, id, page_id, annotation);
                    annots.items.push((reference(popup), Some(popup)));
                }
            }
            Edit::Replace {
                object, annotation, ..
            } => {
                position(*object)?;
                // A later edit of the same object decides what it holds.
                if superseded(&layer.edits[i + 1..], *object) {
                    continue;
                }
                let original = pdf
                    .xref()
                    .get::<Dict<'_>>(*object)
                    .ok_or(Error::NotOnPage {
                        page: index,
                        object: *object,
                    })?;
                u.annotation(*object, annotation, page_id, None, Some(&original))?;
            }
            Edit::Remove { object, .. } => {
                let at = position(*object)?;
                annots.items.remove(at);
                let popup = pdf
                    .xref()
                    .get::<Dict<'_>>(*object)
                    .and_then(|d| d.get_ref("Popup"))
                    .map(ObjectIdentifier::from);
                if popup.is_some() {
                    annots.items.retain(|(_, id)| *id != popup);
                }
            }
        }
    }

    for (index, annots) in &pages {
        let page = pdf
            .pages()
            .get(*index)
            .ok_or(Error::PageOutOfRange(*index))?;
        u.annots(page, annots)?;
    }

    u.finish(&tail, offset)
}

/// Whether every page can take edits: the trailer and cross-references are
/// the file's own, and each page is an object of its own whose dictionary and
/// `/Annots` the writer can copy whole.
pub(crate) fn check(pdf: &Pdf) -> Result<(), Error> {
    tail::read(pdf)?;
    let u = Update {
        crypt: None,
        no_random: Cell::new(false),
        modified: None,
        next: 0,
        objects: BTreeMap::new(),
    };
    for page in pdf.pages().iter() {
        let annots = PageAnnots::read(pdf, page)?;
        u.entries(&mut Vec::new(), annots.id, page.raw(), |_| true)?;
    }
    Ok(())
}

/// Whether one of `later` replaces or removes `object` again.
fn superseded(later: &[Edit], object: ObjectIdentifier) -> bool {
    later.iter().any(|e| {
        matches!(e, Edit::Replace { object: o, .. } | Edit::Remove { object: o, .. } if *o == object)
    })
}

impl<'a> PageAnnots<'a> {
    fn read(pdf: &Pdf, page: &Page<'a>) -> Result<Self, Error> {
        let raw = page.raw();
        // The page must be an object of its own: one written inline in /Kids
        // reports its container's identifier, which the update would replace.
        let id = raw.obj_id().ok_or(Error::Damaged)?;
        let own = pdf.xref().get::<Dict<'_>>(id).ok_or(Error::Damaged)?;
        if own.data() != raw.data() {
            return Err(Error::Damaged);
        }
        let array = raw.get::<Array<'a>>("Annots");
        let items = match &array {
            Some(a) => array_items(a.data())
                .ok_or(Error::Damaged)?
                .into_iter()
                .map(|raw| {
                    let id = Reader::new(raw)
                        .read_without_context::<ObjRef>()
                        .map(ObjectIdentifier::from);
                    (raw.to_vec(), id)
                })
                .collect(),
            None => Vec::new(),
        };
        Ok(Self { id, items, array })
    }
}

impl Update {
    fn alloc(&mut self) -> Result<ObjectIdentifier, Error> {
        let id = ObjectIdentifier::new(self.next, 0);
        self.next = self.next.checked_add(1).ok_or(Error::Damaged)?;
        Ok(id)
    }

    /// A fresh initialization vector for AES, noting when there is none.
    fn iv(&self) -> [u8; 16] {
        let mut iv = [0; 16];
        if getrandom::fill(&mut iv).is_err() {
            self.no_random.set(true);
        }
        iv
    }

    /// A string of object `id`, encrypted when the base is.
    fn string(&self, id: ObjectIdentifier, bytes: &[u8]) -> Vec<u8> {
        match &self.crypt {
            Some(crypt) => hex(&crypt.encrypt_string(id, bytes, self.iv())),
            None => string(bytes).into_bytes(),
        }
    }

    /// A value copied from the base into object `id`. Its strings are written
    /// again: in an encrypted base they were encrypted for the object they
    /// came from, or not at all inside an object stream. Everything else is
    /// copied byte for byte.
    fn copy(
        &self,
        id: ObjectIdentifier,
        raw: &[u8],
        value: Option<&MaybeRef<Object<'_>>>,
    ) -> Result<Vec<u8>, Error> {
        Ok(match value {
            Some(MaybeRef::NotRef(Object::String(s))) => self.string(id, s.as_bytes()),
            Some(MaybeRef::NotRef(Object::Dict(d))) => {
                let mut out = b"<<".to_vec();
                self.entries(&mut out, id, d, |_| true)?;
                out.extend_from_slice(b">>");
                out
            }
            Some(MaybeRef::NotRef(Object::Array(a))) => {
                let raws = array_items(raw).ok_or(Error::Damaged)?;
                let values: Vec<_> = a.raw_iter().collect();
                if raws.len() != values.len() {
                    return Err(Error::Damaged);
                }
                let mut out = b"[".to_vec();
                for (i, (raw, value)) in raws.into_iter().zip(&values).enumerate() {
                    if i > 0 {
                        out.push(b' ');
                    }
                    out.extend(self.copy(id, raw, Some(value))?);
                }
                out.push(b']');
                out
            }
            _ => raw.to_vec(),
        })
    }

    /// Copy the entries of `dict` that `keep` accepts into object `id`, one
    /// per line.
    fn entries(
        &self,
        out: &mut Vec<u8>,
        id: ObjectIdentifier,
        dict: &Dict<'_>,
        keep: impl Fn(&[u8]) -> bool,
    ) -> Result<(), Error> {
        for e in dict_entries(dict.data()).ok_or(Error::Damaged)? {
            if keep(&e.key) {
                out.extend_from_slice(e.raw_key);
                out.push(b' ');
                out.extend(self.copy(id, e.value, dict.get_raw::<Object<'_>>(&e.key).as_ref())?);
                out.push(b'\n');
            }
        }
        Ok(())
    }

    /// Write an annotation dictionary over the entries of `original` the
    /// model doesn't cover.
    fn annotation(
        &mut self,
        id: ObjectIdentifier,
        a: &Annotation,
        page: ObjectIdentifier,
        popup: Option<ObjectIdentifier>,
        original: Option<&Dict<'_>>,
    ) -> Result<(), Error> {
        let ap = self.alloc()?;
        self.appearance(ap, &appearance::draw(a));

        let mut d = b"<<\n".to_vec();
        if let Some(original) = original {
            self.entries(&mut d, id, original, |key| !MODELLED.contains(&key))?;
        }
        let r = appearance::rect(a);
        let [cr, cg, cb] = a.color.map(|v| num(f64::from(v.clamp(0.0, 1.0))));
        let _ = write!(
            d,
            "/Type /Annot /Subtype /{} /Rect {} /P {}\n/C [{cr} {cg} {cb}] /F {}\n",
            a.kind.subtype(),
            rect(r),
            reference_str(page),
            a.flags,
        );
        if let Some(name) = &a.name {
            d.extend_from_slice(b"/NM ");
            d.extend(self.string(id, &text_bytes(name)));
            d.push(b'\n');
        }
        if let Some(m) = self.modified {
            d.extend_from_slice(b"/M ");
            d.extend(self.string(id, date(m).as_bytes()));
            d.push(b'\n');
        }
        let _ = writeln!(d, "/AP << /N {} >>", reference_str(ap));
        if a.kind.is_markup() {
            d.extend_from_slice(b"/QuadPoints [");
            for (i, p) in a.quads.iter().flatten().enumerate() {
                if i > 0 {
                    d.push(b' ');
                }
                let _ = write!(d, "{} {}", num(p.x), num(p.y));
            }
            d.extend_from_slice(b"]\n");
        }
        if a.kind == Kind::Ink {
            d.extend_from_slice(b"/InkList [");
            for stroke in &a.ink {
                let points: Vec<_> = stroke
                    .iter()
                    .map(|p| format!("{} {}", num(p.x), num(p.y)))
                    .collect();
                let _ = write!(d, "[{}]", points.join(" "));
            }
            let _ = writeln!(d, "] /BS << /W {} >>", num(f64::from(a.width)));
        }
        if a.kind == Kind::Text || !a.contents.is_empty() {
            d.extend_from_slice(b"/Contents ");
            d.extend(self.string(id, &text_bytes(&a.contents)));
            d.push(b'\n');
        }
        if a.kind == Kind::Text && popup.is_some() {
            d.extend_from_slice(b"/Name /Note /Open false\n");
        }
        if let Some(popup) = popup {
            let _ = writeln!(d, "/Popup {}", reference_str(popup));
        }
        d.extend_from_slice(b">>");
        self.objects.insert(id, d);
        Ok(())
    }

    /// The pop-up that shows a note's text, to its right.
    fn popup(
        &mut self,
        id: ObjectIdentifier,
        parent: ObjectIdentifier,
        page: ObjectIdentifier,
        note: &Annotation,
    ) {
        let r = note.rect.abs();
        let popup = kurbo::Rect::new(r.x1, r.y1 - 120.0, r.x1 + 200.0, r.y1);
        let d = format!(
            "<< /Type /Annot /Subtype /Popup /Rect {} /P {} /Parent {} /F {} /Open false >>",
            rect(popup),
            reference_str(page),
            reference_str(parent),
            flags::PRINT | flags::NO_ZOOM | flags::NO_ROTATE,
        );
        self.objects.insert(id, d.into_bytes());
    }

    fn appearance(&mut self, id: ObjectIdentifier, ap: &Appearance) {
        let resources = if ap.multiply {
            "<< /ExtGState << /GS0 << /Type /ExtGState /BM /Multiply >> >> >>"
        } else {
            "<< >>"
        };
        let content = match &self.crypt {
            Some(crypt) => crypt.encrypt_stream(id, ap.content.as_bytes(), self.iv()),
            None => ap.content.clone().into_bytes(),
        };
        let mut d = format!(
            "<< /Type /XObject /Subtype /Form /BBox {} /Resources {resources} /Length {} >>\nstream\n",
            rect(ap.bbox),
            content.len(),
        )
        .into_bytes();
        d.extend_from_slice(&content);
        d.extend_from_slice(b"\nendstream");
        self.objects.insert(id, d);
    }

    /// Give the page an `/Annots` array of its own and rewrite the page to
    /// point at it. The array it had may be shared with other pages, so it is
    /// never written over.
    fn annots(&mut self, page: &Page<'_>, annots: &PageAnnots<'_>) -> Result<(), Error> {
        let array_id = self.alloc()?;
        // A direct entry is found in the base by its bytes.
        let direct: Vec<_> = match &annots.array {
            Some(a) => {
                let raws = array_items(a.data()).ok_or(Error::Damaged)?;
                raws.into_iter().zip(a.raw_iter()).collect()
            }
            None => Vec::new(),
        };
        let mut array = b"[".to_vec();
        for (i, (bytes, id)) in annots.items.iter().enumerate() {
            if i > 0 {
                array.push(b' ');
            }
            match id {
                Some(_) => array.extend_from_slice(bytes),
                None => {
                    let value = direct.iter().find(|(r, _)| *r == bytes.as_slice());
                    array.extend(self.copy(array_id, bytes, value.map(|(_, v)| v))?);
                }
            }
        }
        array.push(b']');
        self.objects.insert(array_id, array);

        let mut d = b"<<\n".to_vec();
        self.entries(&mut d, annots.id, page.raw(), |key| key != b"Annots")?;
        let _ = write!(d, "/Annots {}\n>>", reference_str(array_id));
        self.objects.insert(annots.id, d);
        Ok(())
    }

    /// Serialize the objects and a cross-reference section matching the base.
    fn finish(mut self, tail: &Tail, offset: usize) -> Result<Vec<u8>, Error> {
        let xref_stream = match tail.is_stream {
            true => Some(self.alloc()?),
            false => None,
        };
        if self.no_random.get() {
            return Err(Error::NoRandom);
        }
        let mut out = b"\n".to_vec();
        let mut offsets: Vec<(ObjectIdentifier, usize)> = Vec::new();
        for (id, body) in &self.objects {
            offsets.push((*id, offset + out.len()));
            let _ = writeln!(out, "{} {} obj", id.obj_number, id.gen_number);
            out.extend_from_slice(body);
            out.extend_from_slice(b"\nendobj\n");
        }
        let xref_at = offset + out.len();
        if let Some(id) = xref_stream {
            offsets.push((id, xref_at));
        }
        // Every object written is below `next`.
        let size = self.next.max(tail.size);

        // The trailer's values are copied as raw bytes: a literal /ID can hold
        // any byte, and encryption keys are derived from it.
        let mut trailer = format!("/Size {size} /Root ").into_bytes();
        trailer.extend_from_slice(&tail.root);
        if let Some(info) = &tail.info {
            trailer.extend_from_slice(b" /Info ");
            trailer.extend_from_slice(info);
        }
        if let Some(id) = &tail.id {
            trailer.extend_from_slice(b" /ID ");
            trailer.extend_from_slice(id);
        }
        if let Some(encrypt) = &tail.encrypt {
            trailer.extend_from_slice(b" /Encrypt ");
            trailer.extend_from_slice(encrypt);
        }
        let _ = write!(trailer, " /Prev {}", tail.startxref);

        let sections = subsections(&offsets);
        if let Some(id) = xref_stream {
            let width = (usize::BITS - xref_at.leading_zeros()).div_ceil(8).max(1) as usize;
            let mut data = Vec::new();
            for (id, at) in &offsets {
                data.push(1);
                data.extend_from_slice(&at.to_be_bytes()[size_of::<usize>() - width..]);
                data.extend_from_slice(&(id.gen_number as u16).to_be_bytes());
            }
            let index: Vec<_> = sections
                .iter()
                .map(|(first, n)| format!("{first} {n}"))
                .collect();
            let _ = write!(out, "{} 0 obj\n<< /Type /XRef ", id.obj_number);
            out.extend_from_slice(&trailer);
            let _ = write!(
                out,
                " /Index [{}] /W [1 {width} 2] /Length {} >>\nstream\n",
                index.join(" "),
                data.len()
            );
            out.extend_from_slice(&data);
            out.extend_from_slice(b"\nendstream\nendobj\n");
        } else {
            out.extend_from_slice(b"xref\n");
            let mut entries = offsets.iter();
            for (first, n) in &sections {
                let _ = writeln!(out, "{first} {n}");
                for (id, at) in entries.by_ref().take(*n) {
                    let _ = write!(out, "{at:010} {:05} n\r\n", id.gen_number);
                }
            }
            out.extend_from_slice(b"trailer\n<< ");
            out.extend_from_slice(&trailer);
            out.extend_from_slice(b" >>\n");
        }
        let _ = write!(out, "startxref\n{xref_at}\n%%EOF\n");
        Ok(out)
    }
}

/// Runs of consecutive object numbers in sorted `offsets`, as (first, count).
fn subsections(offsets: &[(ObjectIdentifier, usize)]) -> Vec<(u32, usize)> {
    let mut out: Vec<(u32, usize)> = Vec::new();
    for (id, _) in offsets {
        match out.last_mut() {
            Some((first, n)) if *first + *n as u32 == id.obj_number => *n += 1,
            _ => out.push((id.obj_number, 1)),
        }
    }
    out
}

fn hex(bytes: &[u8]) -> Vec<u8> {
    let mut out = b"<".to_vec();
    for b in bytes {
        let _ = write!(out, "{b:02X}");
    }
    out.push(b'>');
    out
}

fn reference(id: ObjectIdentifier) -> Vec<u8> {
    reference_str(id).into_bytes()
}

fn reference_str(id: ObjectIdentifier) -> String {
    format!("{} {} R", id.obj_number, id.gen_number)
}

fn rect(r: kurbo::Rect) -> String {
    format!("[{} {} {} {}]", num(r.x0), num(r.y0), num(r.x1), num(r.y1))
}
