//! Writing a layer as an incremental update.

use crate::appearance::{self, Appearance};
use crate::syntax::{array_items, date, dict_entries, num, string, text_bytes};
use crate::tail::{self, Tail};
use crate::{Annotation, Edit, Error, Kind, Layer, flags};
use core::fmt::Write;
use hayro_syntax::object::{Array, Dict, MaybeRef, ObjRef, Object, ObjectIdentifier};
use hayro_syntax::page::Page;
use hayro_syntax::reader::{Reader, ReaderExt};
use hayro_syntax::{Encryption, Pdf};
use std::collections::BTreeMap;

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
    /// Each entry as written, with its object if it is a reference.
    items: Vec<(Vec<u8>, Option<ObjectIdentifier>)>,
    /// The array the entries come from, to copy direct ones.
    array: Option<Array<'a>>,
}

struct Update {
    /// How new strings and streams are encrypted, for an encrypted base.
    crypt: Option<Encryption>,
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
    let mut u = Update {
        crypt: pdf.encryption(),
        modified,
        next: tail.size,
        objects: BTreeMap::new(),
    };
    let mut pages: BTreeMap<usize, PageAnnots<'_>> = BTreeMap::new();

    for edit in &layer.edits {
        let index = match edit {
            Edit::Add { page, .. } | Edit::Replace { page, .. } | Edit::Remove { page, .. } => {
                *page
            }
        };
        let page = pdf.pages().get(index).ok_or(Error::PageOutOfRange(index))?;
        let page_id = page.raw().obj_id().ok_or(Error::Damaged)?;
        let annots = pages.entry(index).or_insert_with(|| PageAnnots::read(page));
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
                let id = u.alloc();
                annots.items.push((reference(id), Some(id)));
                let popup = (annotation.kind == Kind::Text).then(|| u.alloc());
                u.annotation(id, annotation, page_id, popup, None);
                if let Some(popup) = popup {
                    u.popup(popup, id, page_id, annotation);
                    annots.items.push((reference(popup), Some(popup)));
                }
            }
            Edit::Replace {
                object, annotation, ..
            } => {
                position(*object)?;
                let original = pdf
                    .xref()
                    .get::<Dict<'_>>(*object)
                    .ok_or(Error::NotOnPage {
                        page: index,
                        object: *object,
                    })?;
                u.annotation(*object, annotation, page_id, None, Some(&original));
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

    Ok(u.finish(&tail, offset))
}

impl<'a> PageAnnots<'a> {
    fn read(page: &Page<'a>) -> Self {
        let array = page.raw().get::<Array<'a>>("Annots");
        let items = array
            .as_ref()
            .map(|a| {
                array_items(a.data())
                    .into_iter()
                    .map(|raw| {
                        let id = Reader::new(raw)
                            .read_without_context::<ObjRef>()
                            .map(ObjectIdentifier::from);
                        (raw.to_vec(), id)
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self { items, array }
    }
}

impl Update {
    fn alloc(&mut self) -> ObjectIdentifier {
        let id = ObjectIdentifier::new(self.next, 0);
        self.next += 1;
        id
    }

    /// A string of object `id`, encrypted when the base is.
    fn string(&self, id: ObjectIdentifier, bytes: &[u8]) -> String {
        match &self.crypt {
            Some(crypt) => hex(&crypt.encrypt_string(id, bytes, iv())),
            None => string(bytes),
        }
    }

    /// A value copied from the base into object `id`. Its strings are written
    /// again: in an encrypted base they were encrypted for the object they
    /// came from, or not at all inside an object stream.
    fn copy(
        &self,
        id: ObjectIdentifier,
        raw: &[u8],
        value: Option<&MaybeRef<Object<'_>>>,
    ) -> String {
        match value {
            Some(MaybeRef::NotRef(Object::String(s))) => self.string(id, s.as_bytes()),
            Some(MaybeRef::NotRef(Object::Dict(d))) => {
                let mut out = String::from("<<");
                self.entries(&mut out, id, d, |_| true);
                out.push_str(">>");
                out
            }
            Some(MaybeRef::NotRef(Object::Array(a))) => {
                let items: Vec<_> = array_items(raw)
                    .into_iter()
                    .zip(a.raw_iter())
                    .map(|(raw, value)| self.copy(id, raw, Some(&value)))
                    .collect();
                format!("[{}]", items.join(" "))
            }
            _ => String::from_utf8_lossy(raw).into_owned(),
        }
    }

    /// Copy the entries of `dict` that `keep` accepts into object `id`, one
    /// per line.
    fn entries(
        &self,
        out: &mut String,
        id: ObjectIdentifier,
        dict: &Dict<'_>,
        keep: impl Fn(&[u8]) -> bool,
    ) {
        for e in dict_entries(dict.data()) {
            if keep(&e.key) {
                out.push_str(&String::from_utf8_lossy(e.raw_key));
                out.push(' ');
                out.push_str(&self.copy(id, e.value, dict.get_raw::<Object<'_>>(&e.key).as_ref()));
                out.push('\n');
            }
        }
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
    ) {
        let ap = self.alloc();
        self.appearance(ap, &appearance::draw(a));

        let mut d = String::from("<<\n");
        if let Some(original) = original {
            self.entries(&mut d, id, original, |key| !MODELLED.contains(&key));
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
            let _ = writeln!(d, "/NM {}", self.string(id, &text_bytes(name)));
        }
        if let Some(m) = self.modified {
            let _ = writeln!(d, "/M {}", self.string(id, date(m).as_bytes()));
        }
        let _ = writeln!(d, "/AP << /N {} >>", reference_str(ap));
        if a.kind.is_markup() {
            d.push_str("/QuadPoints [");
            for (i, p) in a.quads.iter().flatten().enumerate() {
                if i > 0 {
                    d.push(' ');
                }
                let _ = write!(d, "{} {}", num(p.x), num(p.y));
            }
            d.push_str("]\n");
        }
        if a.kind == Kind::Ink {
            d.push_str("/InkList [");
            for stroke in &a.ink {
                d.push('[');
                let points: Vec<_> = stroke
                    .iter()
                    .map(|p| format!("{} {}", num(p.x), num(p.y)))
                    .collect();
                d.push_str(&points.join(" "));
                d.push(']');
            }
            let _ = writeln!(d, "] /BS << /W {} >>", num(f64::from(a.width)));
        }
        if a.kind == Kind::Text || !a.contents.is_empty() {
            let _ = writeln!(d, "/Contents {}", self.string(id, &text_bytes(&a.contents)));
        }
        if a.kind == Kind::Text && popup.is_some() {
            d.push_str("/Name /Note /Open false\n");
        }
        if let Some(popup) = popup {
            let _ = writeln!(d, "/Popup {}", reference_str(popup));
        }
        d.push_str(">>");
        self.objects.insert(id, d.into_bytes());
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
            Some(crypt) => crypt.encrypt_stream(id, ap.content.as_bytes(), iv()),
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

    /// Write the page's new `/Annots`: over its indirect array, or as a new
    /// array the rewritten page points to.
    fn annots(&mut self, page: &Page<'_>, annots: &PageAnnots<'_>) -> Result<(), Error> {
        let raw = page.raw();
        let indirect = raw
            .get_ref("Annots")
            .filter(|_| annots.array.is_some())
            .map(ObjectIdentifier::from);
        let array_id = indirect.unwrap_or_else(|| self.alloc());

        // A direct entry is found in the base by its bytes.
        let direct: Vec<_> = annots.array.as_ref().map_or_else(Vec::new, |a| {
            array_items(a.data())
                .into_iter()
                .zip(a.raw_iter())
                .collect()
        });
        let items: Vec<_> = annots
            .items
            .iter()
            .map(|(bytes, id)| match id {
                Some(_) => String::from_utf8_lossy(bytes).into_owned(),
                None => {
                    let value = direct.iter().find(|(r, _)| *r == bytes.as_slice());
                    self.copy(array_id, bytes, value.map(|(_, v)| v))
                }
            })
            .collect();
        self.objects
            .insert(array_id, format!("[{}]", items.join(" ")).into_bytes());
        if indirect.is_some() {
            return Ok(());
        }

        let page_id = raw.obj_id().ok_or(Error::Damaged)?;
        let mut d = String::from("<<\n");
        self.entries(&mut d, page_id, raw, |key| key != b"Annots");
        let _ = write!(d, "/Annots {}\n>>", reference_str(array_id));
        self.objects.insert(page_id, d.into_bytes());
        Ok(())
    }

    /// Serialize the objects and a cross-reference section matching the base.
    fn finish(mut self, tail: &Tail, offset: usize) -> Vec<u8> {
        let xref_stream = tail.is_stream.then(|| self.alloc());
        let mut out = b"\n".to_vec();
        let mut offsets: Vec<(ObjectIdentifier, usize)> = Vec::new();
        for (id, body) in &self.objects {
            offsets.push((*id, offset + out.len()));
            out.extend_from_slice(format!("{} {} obj\n", id.obj_number, id.gen_number).as_bytes());
            out.extend_from_slice(body);
            out.extend_from_slice(b"\nendobj\n");
        }
        let xref_at = offset + out.len();
        if let Some(id) = xref_stream {
            offsets.push((id, xref_at));
        }
        let size = offsets
            .iter()
            .map(|(id, _)| id.obj_number + 1)
            .max()
            .unwrap_or(0)
            .max(tail.size);

        let mut trailer = format!("/Size {size} /Root {}", String::from_utf8_lossy(&tail.root));
        if let Some(info) = &tail.info {
            let _ = write!(trailer, " /Info {}", String::from_utf8_lossy(info));
        }
        if let Some(id) = &tail.id {
            let _ = write!(trailer, " /ID {}", String::from_utf8_lossy(id));
        }
        if let Some(encrypt) = &tail.encrypt {
            let _ = write!(trailer, " /Encrypt {}", String::from_utf8_lossy(encrypt));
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
            out.extend_from_slice(
                format!(
                    "{} 0 obj\n<< /Type /XRef {trailer} /Index [{}] /W [1 {width} 2] /Length {} >>\nstream\n",
                    id.obj_number,
                    index.join(" "),
                    data.len()
                )
                .as_bytes(),
            );
            out.extend_from_slice(&data);
            out.extend_from_slice(b"\nendstream\nendobj\n");
        } else {
            let mut x = String::from("xref\n");
            let mut entries = offsets.iter();
            for (first, n) in &sections {
                let _ = writeln!(x, "{first} {n}");
                for (id, at) in entries.by_ref().take(*n) {
                    let _ = write!(x, "{at:010} {:05} n\r\n", id.gen_number);
                }
            }
            let _ = write!(x, "trailer\n<< {trailer} >>\n");
            out.extend_from_slice(x.as_bytes());
        }
        out.extend_from_slice(format!("startxref\n{xref_at}\n%%EOF\n").as_bytes());
        out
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

/// A fresh initialization vector for AES.
fn iv() -> [u8; 16] {
    let mut iv = [0; 16];
    // Without a random source the vector stays zero, which still decrypts.
    let _ = getrandom::fill(&mut iv);
    iv
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::from("<");
    for b in bytes {
        let _ = write!(out, "{b:02X}");
    }
    out.push('>');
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
