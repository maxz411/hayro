/*!
Non-destructive edits of the annotations and forms of PDF files read with
`hayro-syntax`.

`hayro` never changes the bytes it opened. This crate keeps it that way: a
[`Layer`] lists edits of annotations and form fields, and [`Layer::update`] turns it into a PDF
incremental update, bytes that go after the original file. Reading
`original ++ update` with `hayro` then shows the edits, so what renders is
exactly what a save writes.

Every annotation the layer writes carries an appearance stream drawn from the
[`Annotation`] model, so every reader shows the same thing.

```no_run
use hayro_edit::{Annotation, Edit, Kind, Layer};
use hayro_syntax::Pdf;
use kurbo::Point;

let pdf = Pdf::new(std::fs::read("in.pdf").unwrap()).unwrap();
let highlight = Annotation {
    quads: vec![[
        Point::new(72.0, 720.0),
        Point::new(200.0, 720.0),
        Point::new(72.0, 706.0),
        Point::new(200.0, 706.0),
    ]],
    ..Annotation::new(Kind::Highlight, [1.0, 0.83, 0.0])
};
let layer = Layer {
    edits: vec![Edit::Add { page: 0, annotation: highlight }],
};
std::fs::write("out.pdf", layer.apply(&pdf, None).unwrap()).unwrap();
```
*/

#![forbid(unsafe_code)]

mod appearance;
mod fill;
mod fonts;
mod form;
mod numbers;
mod read;
mod syntax;
mod tail;
mod verify;
mod write;

use hayro_syntax::Pdf;
use hayro_syntax::object::ObjectIdentifier;
use kurbo::{Point, Rect};

pub use fonts::Face;
pub use form::{Align, Changes, Choice, Control, Field, Form, OFF, form};
pub use read::{annotations, shared};
pub use verify::Expected;

/// The annotation types this crate reads and writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    /// `/Highlight`.
    Highlight,
    /// `/Underline`.
    Underline,
    /// `/StrikeOut`.
    StrikeOut,
    /// `/Ink`, freehand strokes.
    Ink,
    /// `/Text`, a sticky note.
    Text,
}

impl Kind {
    pub(crate) fn subtype(self) -> &'static str {
        match self {
            Self::Highlight => "Highlight",
            Self::Underline => "Underline",
            Self::StrikeOut => "StrikeOut",
            Self::Ink => "Ink",
            Self::Text => "Text",
        }
    }

    pub(crate) fn from_subtype(name: &[u8]) -> Option<Self> {
        Some(match name {
            b"Highlight" => Self::Highlight,
            b"Underline" => Self::Underline,
            b"StrikeOut" => Self::StrikeOut,
            b"Ink" => Self::Ink,
            b"Text" => Self::Text,
            _ => return None,
        })
    }

    /// Whether this is a text markup annotation, positioned by quads.
    pub fn is_markup(self) -> bool {
        matches!(self, Self::Highlight | Self::Underline | Self::StrikeOut)
    }
}

/// An annotation, in the page's default user space.
#[derive(Clone, Debug, PartialEq)]
pub struct Annotation {
    /// The annotation type.
    pub kind: Kind,
    /// RGB colour, `/C`.
    pub color: [f32; 3],
    /// `/QuadPoints` of a markup annotation: top-left, top-right, bottom-left
    /// and bottom-right corners in reading direction.
    pub quads: Vec<[Point; 4]>,
    /// `/InkList` of an ink annotation: one list of points per stroke.
    pub ink: Vec<Vec<Point>>,
    /// Border width, `/BS /W`; the stroke width of ink.
    pub width: f32,
    /// `/Contents`: the note's text, or a comment on any other kind.
    pub contents: String,
    /// `/Rect`. Written as given for [`Kind::Text`]; derived from the
    /// geometry for every other kind.
    pub rect: Rect,
    /// Annotation flags, `/F`.
    pub flags: u32,
    /// Unique name, `/NM`, written only when present.
    pub name: Option<String>,
}

impl Annotation {
    /// An empty annotation of the given kind and colour, with the flags this
    /// crate writes by default.
    pub fn new(kind: Kind, color: [f32; 3]) -> Self {
        Self {
            kind,
            color,
            quads: Vec::new(),
            ink: Vec::new(),
            width: 1.0,
            contents: String::new(),
            rect: Rect::ZERO,
            flags: if kind == Kind::Text {
                flags::PRINT | flags::NO_ZOOM | flags::NO_ROTATE
            } else {
                flags::PRINT
            },
            name: None,
        }
    }

    /// How far `point` (user space) is from what this annotation's appearance
    /// paints: zero inside a highlight's quads or a note's rectangle, and the
    /// distance to the stroke's edge for underline, strike-out and ink. Never
    /// negative; infinite when there is nothing drawn.
    pub fn distance(&self, point: Point) -> f64 {
        appearance::distance(self, point)
    }

    /// Whether `point` (user space) is inside the area this annotation
    /// marks: within a markup annotation's quads, such as the words an
    /// underline marks, or a note's rectangle. Ink marks no area.
    pub fn contains(&self, point: Point) -> bool {
        appearance::contains(self, point)
    }
}

/// Annotation flag bits (`/F`).
pub mod flags {
    /// Not shown if no handler for the type is available.
    pub const INVISIBLE: u32 = 1;
    /// Never shown or printed.
    pub const HIDDEN: u32 = 1 << 1;
    /// Printed.
    pub const PRINT: u32 = 1 << 2;
    /// Doesn't scale with the page zoom.
    pub const NO_ZOOM: u32 = 1 << 3;
    /// Doesn't rotate with the page.
    pub const NO_ROTATE: u32 = 1 << 4;
    /// Not shown on screen.
    pub const NO_VIEW: u32 = 1 << 5;
    /// Can't be changed by hand.
    pub const READ_ONLY: u32 = 1 << 6;
}

/// An annotation found on a page.
#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    /// The annotation's object.
    pub object: ObjectIdentifier,
    /// What it holds.
    pub annotation: Annotation,
    /// Whether the renderer draws its normal appearance: `/AP /N` resolves
    /// to a form with a `/BBox`, and it has a `/Rect`.
    pub has_appearance: bool,
}

/// One edit.
#[derive(Clone, Debug, PartialEq)]
pub enum Edit {
    /// Add an annotation to a page.
    Add {
        /// Page index.
        page: usize,
        /// The new annotation.
        annotation: Annotation,
    },
    /// Rewrite an existing annotation, keeping entries the model doesn't cover.
    Replace {
        /// Page index.
        page: usize,
        /// The annotation's object, from [`Found::object`].
        object: ObjectIdentifier,
        /// What it should hold.
        annotation: Annotation,
    },
    /// Remove an annotation and its pop-up from a page.
    Remove {
        /// Page index.
        page: usize,
        /// The annotation's object, from [`Found::object`].
        object: ObjectIdentifier,
    },
    /// Give a field of the file's form a value.
    Fill {
        /// The field, from [`Field::object`].
        field: ObjectIdentifier,
        /// Its new value, as [`Field::values`] holds it.
        values: Vec<String>,
        /// Fonts for the characters the field's own can't write, best first.
        faces: Vec<Face>,
    },
}

/// Whether `pdf` can take a layer: whether an edit to any page saves. This
/// is a dry run of a layer adding a mark to every page, through the same
/// writer and the same postcondition as [`Layer::update`], so it gives the
/// verdict a save would. A file `hayro` had to repair never can.
///
/// What it returns carries what every later [`Layer::write`] to this file
/// needs, so a write doesn't read the whole file again.
///
/// An encrypted file takes a layer like any other, encrypted the way its
/// `/Encrypt` prescribes. Whether its permissions allow annotating
/// ([`Encryption::permissions`](hayro_syntax::Encryption::permissions)) is
/// for the caller to honour.
pub fn check(pdf: &Pdf) -> Result<Editable, Error> {
    let editable = Editable::new(pdf)?;
    write::check(pdf, &editable)?;
    Ok(editable)
}

/// What writing to one file needs to know about all of it, from [`check`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Editable {
    /// The first object number no object in the file defines or mentions.
    first_free: u32,
    /// The file it describes, by where its bytes are and how many there are.
    base: (usize, usize),
}

impl Editable {
    fn new(pdf: &Pdf) -> Result<Self, Error> {
        if pdf.xref().is_overlay() {
            return Err(Error::OverlayBase);
        }
        Ok(Self {
            first_free: numbers::first_free(pdf)?,
            base: Self::identify(pdf),
        })
    }

    fn identify(pdf: &Pdf) -> (usize, usize) {
        let data = pdf.data().as_ref();
        (data.as_ptr() as usize, data.len())
    }

    /// The first free object number of `pdf`: this one's when it describes
    /// `pdf`'s bytes, else read again.
    fn first_free(&self, pdf: &Pdf) -> Result<u32, Error> {
        if self.base == Self::identify(pdf) {
            Ok(self.first_free)
        } else {
            numbers::first_free(pdf)
        }
    }
}

/// A list of edits over a PDF that is never modified.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Layer {
    /// The edits, applied in order.
    pub edits: Vec<Edit>,
}

/// An incremental update and what reading it after its base must give.
#[derive(Clone, Debug)]
pub struct Update {
    /// The bytes that go after the base.
    pub bytes: Vec<u8>,
    /// What `base ++ bytes` must read as, for [`Expected::verify`].
    pub expected: Expected,
}

impl Layer {
    /// The incremental update that applies this layer to `base`, not yet
    /// verified: open `base ++ update.bytes` and check it with
    /// [`Expected::verify`] before trusting it.
    ///
    /// The update is generated to start at absolute byte `offset` of the
    /// saved file, which must be at least the length of `base`; bytes between
    /// the two are left to the caller. `editable` is what [`check`] returned
    /// for `base`. `modified` (Unix seconds) becomes the `/M` date of every
    /// annotation written. An empty layer gives no bytes.
    pub fn write(
        &self,
        base: &Pdf,
        editable: &Editable,
        offset: usize,
        modified: Option<i64>,
    ) -> Result<Update, Error> {
        if base.xref().is_overlay() {
            return Err(Error::OverlayBase);
        }
        if self.edits.is_empty() {
            return Ok(Update {
                bytes: Vec::new(),
                expected: Expected::default(),
            });
        }
        if offset < base.data().as_ref().len() {
            return Err(Error::OffsetInsideBase);
        }
        write::write(self, base, editable.first_free(base)?, offset, modified)
    }

    /// [`Layer::write`], verified: the update is returned only after `hayro`
    /// reads `base ++ update` back as [`Expected::verify`] requires. This
    /// copies the base to read it; a caller that holds the base and its
    /// updates in one buffer should write and verify itself.
    pub fn update(
        &self,
        base: &Pdf,
        offset: usize,
        modified: Option<i64>,
    ) -> Result<Vec<u8>, Error> {
        if base.xref().is_overlay() {
            return Err(Error::OverlayBase);
        }
        if self.edits.is_empty() {
            return Ok(Vec::new());
        }
        self.update_with(base, &Editable::new(base)?, offset, modified)
    }

    pub(crate) fn update_with(
        &self,
        base: &Pdf,
        editable: &Editable,
        offset: usize,
        modified: Option<i64>,
    ) -> Result<Vec<u8>, Error> {
        let update = self.write(base, editable, offset, modified)?;
        if update.bytes.is_empty() {
            return Ok(update.bytes);
        }
        let saved =
            Pdf::with_update(base, update.bytes.clone(), offset).map_err(|_| Error::Damaged)?;
        update.expected.verify(base, &saved)?;
        Ok(update.bytes)
    }

    /// `base`'s bytes followed by this layer's update, verified as
    /// [`Layer::update`] is.
    pub fn apply(&self, base: &Pdf, modified: Option<i64>) -> Result<Vec<u8>, Error> {
        if base.xref().is_overlay() {
            return Err(Error::OverlayBase);
        }
        let base_bytes = base.data().as_ref();
        if self.edits.is_empty() {
            return Ok(base_bytes.to_vec());
        }
        let update = self.write(base, &Editable::new(base)?, base_bytes.len(), modified)?;
        let mut out = Vec::with_capacity(base_bytes.len() + update.bytes.len());
        out.extend_from_slice(base_bytes);
        out.extend_from_slice(&update.bytes);
        if update.bytes.is_empty() {
            return Ok(out);
        }
        let out = std::sync::Arc::new(out);
        update
            .expected
            .verify(base, &verify::open(base, out.clone())?)?;
        // The reread file is gone, so the buffer is ours again.
        Ok(std::sync::Arc::try_unwrap(out).unwrap_or_else(|out| out.to_vec()))
    }
}

/// `pdf`'s bytes followed by an update that leaves only `pages`, in that
/// order and each once, in its page tree: a few pages to hand to a printer,
/// drawn as they were. The bytes still hold the others.
pub fn with_pages(pdf: &Pdf, pages: &[usize]) -> Result<Vec<u8>, Error> {
    let editable = Editable::new(pdf)?;
    write::with_pages(pdf, editable.first_free, pages)
}

/// Why a layer couldn't be written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The trailer names an encryption `hayro` didn't open the file with.
    Encrypted,
    /// The file has no usable trailer, `hayro` only opened it by repair, or
    /// the update wouldn't read back as the base with the layer's edits.
    Damaged,
    /// The page index is out of range.
    PageOutOfRange(usize),
    /// The object isn't an annotation on that page.
    NotOnPage {
        /// Page index.
        page: usize,
        /// The object.
        object: ObjectIdentifier,
    },
    /// The object isn't a field that holds a value.
    NotAField(ObjectIdentifier),
    /// The update offset lies inside the base file.
    OffsetInsideBase,
    /// There was no random source for the initialization vectors AES needs.
    NoRandom,
    /// More than one page lists the annotation, so changing it would change
    /// it on each of them.
    Shared {
        /// Page index.
        page: usize,
        /// The object.
        object: ObjectIdentifier,
    },
    /// The base PDF is an incremental overlay from [`Pdf::with_update`], whose
    /// [`Pdf::data`] does not hold the full file bytes.
    OverlayBase,
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Encrypted => write!(f, "the PDF's encryption can't be written"),
            Self::Damaged => write!(f, "the PDF is damaged and has no usable trailer"),
            Self::PageOutOfRange(page) => write!(f, "page {page} is out of range"),
            Self::NotOnPage { page, object } => write!(
                f,
                "object {} {} is not an annotation on page {page}",
                object.obj_number, object.gen_number
            ),
            Self::NotAField(object) => write!(
                f,
                "object {} {} is not a field that can be filled",
                object.obj_number, object.gen_number
            ),
            Self::OffsetInsideBase => write!(f, "the update offset lies inside the base file"),
            Self::NoRandom => write!(f, "no random source for the encryption"),
            Self::Shared { page, object } => write!(
                f,
                "object {} {} on page {page} is listed by more than one page",
                object.obj_number, object.gen_number
            ),
            Self::OverlayBase => {
                write!(f, "cannot edit an incremental overlay PDF; use a full PDF")
            }
        }
    }
}

impl core::error::Error for Error {}
