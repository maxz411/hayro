//! Writing a layer as an incremental update.
//!
//! Where the writer can't account for the whole of what it rewrites, such as
//! a dictionary with stray tokens or a page written inline in `/Kids`, it
//! refuses with [`Error::Damaged`] early. Those refusals only give a better
//! answer sooner: the guarantee is [`Expected::verify`], which compares the saved
//! with hayro and refuses any update that doesn't read back as the base with
//! the layer's edits.

use crate::appearance::{self, Appearance};
use crate::syntax::{array_items, date, decode_text, dict_entries, num, string, text_bytes};
use crate::tail::{self, Tail};
use crate::verify::{Expected, Item};
use crate::{Annotation, Edit, Error, Kind, Layer, Update, flags};
use core::cell::Cell;
use fields::Fill;
use hayro_syntax::object::{Array, Dict, MaybeRef, ObjRef, Object, ObjectIdentifier};
use hayro_syntax::page::Page;
use hayro_syntax::reader::{Reader, ReaderExt};
use hayro_syntax::{Encryption, Pdf};
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;

mod fields;
mod pages;

pub(crate) use pages::with_pages;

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

/// The page tree as the catalog has it.
struct PageTree {
    root: ObjectIdentifier,
    /// The page objects, in order.
    pages: Vec<ObjectIdentifier>,
    /// The node that lists each page and each other node.
    parents: BTreeMap<ObjectIdentifier, ObjectIdentifier>,
}

/// An intact walk of the page tree from the catalog, or `Damaged` where the
/// tree isn't intact: hayro then finds pages by itself, and an update could
/// write to a page the catalog can't reach.
fn page_tree(pdf: &Pdf, tail: &Tail) -> Result<PageTree, Error> {
    let reference = |raw: &[u8]| {
        Reader::new(raw)
            .read_without_context::<ObjRef>()
            .map(ObjectIdentifier::from)
            .ok_or(Error::Damaged)
    };
    let catalog = pdf
        .xref()
        .get::<Dict<'_>>(reference(&tail.root)?)
        .ok_or(Error::Damaged)?;
    let root = catalog.get_ref("Pages").ok_or(Error::Damaged)?.into();
    let mut pages = Vec::new();
    let mut parents = BTreeMap::new();
    let mut seen = BTreeSet::new();
    let mut stack = vec![root];
    while let Some(id) = stack.pop() {
        if !seen.insert(id) {
            return Err(Error::Damaged);
        }
        let node = pdf.xref().get::<Dict<'_>>(id).ok_or(Error::Damaged)?;
        match node
            .get::<hayro_syntax::object::Name<'_>>("Type")
            .as_deref()
        {
            Some(b"Pages") => {
                let kids = node.get::<Array<'_>>("Kids").ok_or(Error::Damaged)?;
                let kids = array_items(kids.data(), false).ok_or(Error::Damaged)?;
                for kid in kids.into_iter().rev() {
                    let kid = reference(kid)?;
                    parents.insert(kid, id);
                    stack.push(kid);
                }
            }
            Some(b"Page") => pages.push(id),
            _ => return Err(Error::Damaged),
        }
    }
    Ok(PageTree {
        root,
        pages,
        parents,
    })
}

/// Whether hayro reads the same pages an intact page tree holds.
fn intact(pdf: &Pdf, tree: &PageTree) -> Result<(), Error> {
    let read: Vec<_> = pdf.pages().iter().map(|p| p.raw().obj_id()).collect();
    let walked = &tree.pages;
    if read.len() != walked.len() || read.iter().zip(walked).any(|(r, w)| *r != Some(*w)) {
        return Err(Error::Damaged);
    }
    Ok(())
}

/// A page's own object. One written inline in `/Kids` reports its
/// container's identifier, which an update would replace: it is `Damaged`.
fn own_dict(pdf: &Pdf, page: &Page<'_>) -> Result<ObjectIdentifier, Error> {
    let raw = page.raw();
    let id = raw.obj_id().ok_or(Error::Damaged)?;
    let own = pdf.xref().get::<Dict<'_>>(id).ok_or(Error::Damaged)?;
    match own.data() == raw.data() {
        true => Ok(id),
        false => Err(Error::Damaged),
    }
}

/// A page's `/Annots` while the layer is applied.
struct PageAnnots<'a> {
    /// The page's own object.
    id: ObjectIdentifier,
    /// Each entry as written, with its object if it is a reference, and what
    /// it should read back as.
    items: Vec<(Vec<u8>, Option<ObjectIdentifier>, Item)>,
    /// The array the entries come from, to copy direct ones.
    array: Option<Array<'a>>,
}

struct Writer {
    /// How new strings and streams are encrypted, for an encrypted base.
    crypt: Option<Encryption>,
    /// Set when there was no random source for an AES initialization vector.
    no_random: Cell<bool>,
    modified: Option<i64>,
    next: u32,
    objects: BTreeMap<ObjectIdentifier, Vec<u8>>,
}

pub(crate) fn write(
    layer: &Layer,
    pdf: &Pdf,
    first_free: u32,
    offset: usize,
    modified: Option<i64>,
) -> Result<Update, Error> {
    let tail = tail::read(pdf)?;
    intact(pdf, &page_tree(pdf, &tail)?)?;
    let mut u = Writer::new(pdf, &tail, first_free, modified);
    let mut pages: BTreeMap<usize, PageAnnots<'_>> = BTreeMap::new();
    let mut expected = Expected::default();
    let changes_existing = layer
        .edits
        .iter()
        .any(|e| matches!(e, Edit::Replace { .. } | Edit::Remove { .. }));
    let shared = match changes_existing {
        true => crate::shared(pdf),
        false => BTreeSet::new(),
    };

    let mut fills = BTreeMap::new();
    for (i, edit) in layer.edits.iter().enumerate() {
        let index = match edit {
            Edit::Add { page, .. } | Edit::Replace { page, .. } | Edit::Remove { page, .. } => {
                *page
            }
            Edit::Fill {
                field,
                values,
                faces,
            } => {
                fills.insert(*field, Fill { values, faces });
                continue;
            }
        };
        let page = pdf.pages().get(index).ok_or(Error::PageOutOfRange(index))?;
        let annots = match pages.entry(index) {
            Entry::Occupied(e) => e.into_mut(),
            Entry::Vacant(e) => e.insert(PageAnnots::read(pdf, page)?),
        };
        let page_id = annots.id;
        let position = |object: ObjectIdentifier| {
            if shared.contains(&object) {
                return Err(Error::Shared {
                    page: index,
                    object,
                });
            }
            annots
                .items
                .iter()
                .position(|(_, id, _)| *id == Some(object))
                .ok_or(Error::NotOnPage {
                    page: index,
                    object,
                })
        };

        match edit {
            Edit::Add { annotation, .. } => {
                let id = u.alloc()?;
                annots
                    .items
                    .push((reference(id), Some(id), Item::Written(id)));
                expected.written.insert(id, annotation.clone());
                expected.edits.insert(id, i);
                let popup = match annotation.kind {
                    Kind::Text => Some(u.alloc()?),
                    _ => None,
                };
                u.annotation(id, annotation, page_id, popup, None)?;
                if let Some(popup) = popup {
                    u.popup(popup, id, page_id, annotation);
                    let item = Item::Popup {
                        id: popup,
                        parent: id,
                    };
                    annots.items.push((reference(popup), Some(popup), item));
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
                for item in annots.items.iter_mut().filter(|i| i.1 == Some(*object)) {
                    item.2 = Item::Written(*object);
                }
                expected.written.insert(*object, annotation.clone());
                expected.edits.insert(*object, i);
            }
            Edit::Remove { object, .. } => {
                position(*object)?;
                let popup = pdf
                    .xref()
                    .get::<Dict<'_>>(*object)
                    .and_then(|d| d.get_ref("Popup"))
                    .map(ObjectIdentifier::from);
                let removed = expected.removed.entry(index).or_default();
                removed.insert(*object);
                removed.extend(popup);
                // Every entry: a page can list an annotation twice.
                annots
                    .items
                    .retain(|(_, id, _)| *id != Some(*object) && (popup.is_none() || *id != popup));
            }
            Edit::Fill { .. } => {}
        }
    }
    if !fills.is_empty() {
        u.fields(pdf, &fills)?;
        let values = fills.iter().map(|(id, fill)| (*id, fill.values.to_vec()));
        expected.filled = values.collect();
    }

    for (index, annots) in &pages {
        let page = pdf
            .pages()
            .get(*index)
            .ok_or(Error::PageOutOfRange(*index))?;
        u.annots(page, annots)?;
        let items = annots.items.iter().map(|(_, _, item)| item.clone());
        expected.pages.insert(*index, items.collect());
    }
    // Resolving what the edit uses can make hayro repair the file; then the
    // offsets the update chains onto aren't the file's own.
    if pdf.xref().is_repaired() {
        return Err(Error::Damaged);
    }

    Ok(Update {
        bytes: u.finish(&tail, offset)?,
        expected,
    })
}

/// Whether an edit to any page saves: a dry run of a layer that adds a
/// mark to every page, through the same writer and postcondition as a save.
pub(crate) fn check(pdf: &Pdf, editable: &crate::Editable) -> Result<(), Error> {
    let mark = Annotation {
        ink: vec![vec![kurbo::Point::ZERO]],
        ..Annotation::new(Kind::Ink, [0.0; 3])
    };
    let layer = Layer {
        edits: (0..pdf.pages().len())
            .map(|page| Edit::Add {
                page,
                annotation: mark.clone(),
            })
            .collect(),
    };
    layer
        .update_with(pdf, editable, pdf.data().as_ref().len(), None)
        .map(|_| ())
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
        let id = own_dict(pdf, page)?;
        let array = raw.get::<Array<'a>>("Annots");
        let items = match &array {
            Some(a) => array_items(a.data(), false)
                .ok_or(Error::Damaged)?
                .into_iter()
                .enumerate()
                .map(|(i, raw)| {
                    let id = Reader::new(raw)
                        .read_without_context::<ObjRef>()
                        .map(ObjectIdentifier::from);
                    (raw.to_vec(), id, Item::Kept(i))
                })
                .collect(),
            None => Vec::new(),
        };
        Ok(Self { id, items, array })
    }
}

impl Writer {
    fn new(pdf: &Pdf, tail: &Tail, first_free: u32, modified: Option<i64>) -> Self {
        Self {
            crypt: pdf.encryption(),
            no_random: Cell::new(false),
            modified,
            // New objects go above every object the file defines or mentions,
            // whatever /Size says.
            next: first_free.max(tail.size),
            objects: BTreeMap::new(),
        }
    }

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
                let raws = array_items(raw, true).ok_or(Error::Damaged)?;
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
            // Rich text shows instead of /Contents, so it goes when the text
            // changes.
            let text = original
                .get::<hayro_syntax::object::String<'_>>("Contents")
                .map(|s| decode_text(s.as_bytes()))
                .unwrap_or_default();
            let rich = text == a.contents;
            self.entries(&mut d, id, original, |key| {
                !MODELLED.contains(&key) && (rich || key != b"RC")
            })?;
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
        let entries = format!(
            "/Type /XObject /Subtype /Form /BBox {} /Resources {resources}",
            rect(ap.bbox)
        );
        self.stream(id, entries.as_bytes(), ap.content.as_bytes());
    }

    /// A stream of `content` with the given entries in its dictionary.
    fn stream(&mut self, id: ObjectIdentifier, entries: &[u8], content: &[u8]) {
        let encrypted = self
            .crypt
            .as_ref()
            .map(|crypt| crypt.encrypt_stream(id, content, self.iv()));
        let content = encrypted.as_deref().unwrap_or(content);
        let mut d = b"<< ".to_vec();
        d.extend_from_slice(entries);
        let _ = write!(d, " /Length {} >>\nstream\n", content.len());
        d.extend_from_slice(content);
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
                let raws = array_items(a.data(), false).ok_or(Error::Damaged)?;
                raws.into_iter().zip(a.raw_iter()).collect()
            }
            None => Vec::new(),
        };
        let mut array = b"[".to_vec();
        for (i, (bytes, id, _)) in annots.items.iter().enumerate() {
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
