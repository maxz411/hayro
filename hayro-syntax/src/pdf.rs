use crate::PdfData;
use crate::crypto::Secret;
use crate::object::Object;
use crate::page::Pages;
use crate::page::cached::CachedPages;
use crate::reader::Reader;
use crate::sync::Arc;
use crate::xref::{XRef, XRefError, fallback, root_xref};
use alloc::vec::Vec;

pub use crate::crypto::{DecryptionError, Encryption};
use crate::metadata::Metadata;

/// A PDF file.
pub struct Pdf {
    xref: Arc<XRef>,
    header_version: PdfVersion,
    pages: CachedPages,
    data: PdfData,
}

/// An error that occurred while loading a PDF file.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum LoadPdfError {
    /// An error occurred while processing an encrypted document.
    Decryption(DecryptionError),
    /// The PDF was invalid or could not be parsed due to some other unknown reason.
    Invalid,
}

impl core::fmt::Display for LoadPdfError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Decryption(_) => write!(f, "failed to decrypt PDF"),
            Self::Invalid => write!(f, "invalid PDF"),
        }
    }
}

impl core::error::Error for LoadPdfError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Decryption(e) => Some(e),
            Self::Invalid => None,
        }
    }
}

#[allow(clippy::len_without_is_empty)]
impl Pdf {
    /// Try to read the given PDF file.
    pub fn new(data: impl Into<PdfData>) -> Result<Self, LoadPdfError> {
        Self::new_with_password(data, "")
    }

    /// Try to read the given PDF file with a password.
    pub fn new_with_password(
        data: impl Into<PdfData>,
        password: &str,
    ) -> Result<Self, LoadPdfError> {
        Self::open(data.into(), &Secret::password(password.as_bytes()))
    }

    /// Read a PDF file with the password another file was opened with, such
    /// as the same file with an incremental update. When it is encrypted the
    /// same way, the key is reused rather than derived from the password again.
    pub fn new_with_encryption(
        data: impl Into<PdfData>,
        encryption: &Encryption,
    ) -> Result<Self, LoadPdfError> {
        Self::open(data.into(), &Secret::known(encryption))
    }

    /// Open an incremental revision layered on top of an already-opened `base`
    /// PDF without copying `base`'s bytes or re-parsing untouched pages.
    ///
    /// `update` holds the bytes of the appended revision, written as if placed
    /// at byte `offset` (`offset >= base.data().as_ref().len()`). When the
    /// revision touches only page `/Annots` entries and annotation objects,
    /// `base`'s xref table, page tree, and decoded object streams are reused.
    /// Otherwise this falls back to a full open of `base ++ padding ++ update`.
    pub fn with_update(
        base: &Self,
        update: impl Into<PdfData>,
        offset: usize,
    ) -> Result<Self, LoadPdfError> {
        let base_full_len = base.xref.full_bytes_len();
        if offset < base_full_len {
            return Err(LoadPdfError::Invalid);
        }

        let update = update.into();
        if let Some(xref) = XRef::with_update(&base.xref, update.clone(), offset) {
            let xref = Arc::new(xref);
            if let Some(pages) = CachedPages::new_incremental(&base.pages, xref.clone()) {
                return Ok(Self {
                    xref,
                    header_version: base.header_version,
                    pages,
                    data: base.data.clone(),
                });
            }
        }

        let update_bytes = update.as_ref();
        let mut combined = match base.xref.combined_bytes() {
            Some(mut bytes) => {
                bytes.reserve(
                    offset
                        .saturating_sub(bytes.len())
                        .saturating_add(update_bytes.len()),
                );
                bytes
            }
            None => {
                let base_bytes = base.data.as_ref();
                let mut bytes = Vec::with_capacity(offset.saturating_add(update_bytes.len()));
                bytes.extend_from_slice(base_bytes);
                bytes
            }
        };
        combined.resize(offset, b' ');
        combined.extend_from_slice(update_bytes);
        match base.encryption() {
            Some(enc) => Self::new_with_encryption(combined, &enc),
            None => Self::new(combined),
        }
    }

    fn open(data: PdfData, password: &Secret) -> Result<Self, LoadPdfError> {
        let version = find_version(data.as_ref()).unwrap_or(PdfVersion::Pdf10);
        let xref = match root_xref(data.clone(), password) {
            Ok(x) => x,
            Err(e) => match e {
                XRefError::Unknown => {
                    fallback(data.clone(), password).ok_or(LoadPdfError::Invalid)?
                }
                XRefError::Encryption(e) => return Err(LoadPdfError::Decryption(e)),
            },
        };
        let xref = Arc::new(xref);

        let pages = CachedPages::new(xref.clone()).ok_or(LoadPdfError::Invalid)?;

        Ok(Self {
            xref,
            header_version: version,
            pages,
            data,
        })
    }

    /// Return the number of objects present in the PDF file.
    pub fn len(&self) -> usize {
        self.xref.len()
    }

    /// Return an iterator over all objects defined in the PDF file.
    pub fn objects(&self) -> impl IntoIterator<Item = Object<'_>> {
        self.xref.objects()
    }

    /// Return the version of the PDF file.
    pub fn version(&self) -> PdfVersion {
        self.xref
            .trailer_data()
            .version
            .unwrap_or(self.header_version)
    }

    /// Return the underlying data of the PDF file.
    pub fn data(&self) -> &PdfData {
        &self.data
    }

    /// Return the pages of the PDF file.
    pub fn pages(&self) -> &Pages<'_> {
        self.pages.get()
    }

    /// How the file is encrypted, when it is.
    pub fn encryption(&self) -> Option<Encryption> {
        self.xref.encryption()
    }

    /// Return the xref of the PDF file.
    pub fn xref(&self) -> &XRef {
        &self.xref
    }

    /// Return the metadata in the document information dictionary of the document.
    pub fn metadata(&self) -> &Metadata {
        self.xref.metadata()
    }
}

fn find_version(data: &[u8]) -> Option<PdfVersion> {
    let data = &data[..data.len().min(2000)];
    let mut r = Reader::new(data);

    while r.forward_tag(b"%PDF-").is_none() {
        r.read_byte()?;
    }

    PdfVersion::from_bytes(r.tail()?)
}

/// The version of a PDF document.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum PdfVersion {
    /// PDF 1.0.
    Pdf10,
    /// PDF 1.1.
    Pdf11,
    /// PDF 1.2.
    Pdf12,
    /// PDF 1.3.
    Pdf13,
    /// PDF 1.4.
    Pdf14,
    /// PDF 1.5.
    Pdf15,
    /// PDF 1.6.
    Pdf16,
    /// PDF 1.7.
    Pdf17,
    /// PDF 2.0.
    Pdf20,
}

impl PdfVersion {
    pub(crate) fn from_bytes(bytes: &[u8]) -> Option<Self> {
        match bytes.get(..3)? {
            b"1.0" => Some(Self::Pdf10),
            b"1.1" => Some(Self::Pdf11),
            b"1.2" => Some(Self::Pdf12),
            b"1.3" => Some(Self::Pdf13),
            b"1.4" => Some(Self::Pdf14),
            b"1.5" => Some(Self::Pdf15),
            b"1.6" => Some(Self::Pdf16),
            b"1.7" => Some(Self::Pdf17),
            b"2.0" => Some(Self::Pdf20),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::object::{ObjectIdentifier, Stream};
    use crate::pdf::{Pdf, PdfVersion};

    #[test]
    fn issue_49() {
        let _ = Pdf::new(Vec::new());
    }

    #[test]
    fn pdf_version_header() {
        let data = std::fs::read("../tests/pdfs/other/version_header.pdf").unwrap();
        let pdf = Pdf::new(data).unwrap();

        assert_eq!(pdf.version(), PdfVersion::Pdf17);
    }

    #[test]
    fn pdf_version_catalog() {
        let data = std::fs::read("../tests/pdfs/other/version_catalog.pdf").unwrap();
        let pdf = Pdf::new(data).unwrap();

        assert_eq!(pdf.version(), PdfVersion::Pdf17);
    }

    #[test]
    fn xref_stream_in_encrypted_pdf() {
        let data = std::fs::read("../tests/pdfs/custom/catalog-in-objstm-aes.pdf").unwrap();
        let pdf = Pdf::new(data).unwrap();
        let stream = pdf
            .xref()
            .get::<Stream<'_>>(ObjectIdentifier::new(13, 0))
            .unwrap();

        assert_eq!(stream.decoded().unwrap().len(), 98);
    }

    fn build_simple_pdf() -> (Vec<u8>, usize) {
        let objects: [&[u8]; 5] = [
            b"<< /Type /Catalog /Pages 2 0 R >>",
            b"<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 /MediaBox [0 0 200 200] >>",
            b"<< /Type /Page /Parent 2 0 R /Contents 5 0 R >>",
            b"<< /Type /Page /Parent 2 0 R /Contents 5 0 R >>",
            b"<< /Length 12 >>\nstream\n0 0 10 10 re\nendstream",
        ];
        let mut out = b"%PDF-1.7\n".to_vec();
        let mut offsets = Vec::new();
        for (i, obj) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
            out.extend_from_slice(obj);
            out.extend_from_slice(b"\nendobj\n");
        }
        let xref_pos = out.len();
        out.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
        );
        for off in offsets {
            out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
        (out, xref_pos)
    }

    #[test]
    fn with_update_reuses_base_and_survives_dropping_base() {
        let (base_bytes, prev_xref) = build_simple_pdf();
        let offset = base_bytes.len() + 32;
        let mut upd = String::new();
        let page_off = offset + upd.len();
        upd.push_str(
            "3 0 obj\n<< /Type /Page /Parent 2 0 R /Contents 5 0 R /Annots [6 0 R] >>\nendobj\n",
        );
        let annot_off = offset + upd.len();
        upd.push_str("6 0 obj\n<< /Type /Annot /Subtype /Text /Rect [0 0 10 10] >>\nendobj\n");
        let xref_off = offset + upd.len();
        upd.push_str(&format!(
            "xref\n3 1\n{page_off:010} 00000 n \n6 1\n{annot_off:010} 00000 n \ntrailer\n<< /Size 7 /Root 1 0 R /Prev {prev_xref} >>\nstartxref\n{xref_off}\n%%EOF\n"
        ));

        let updated = {
            let base = Pdf::new(base_bytes.clone()).unwrap();
            let updated = Pdf::with_update(&base, upd.into_bytes(), offset).unwrap();
            assert!(
                updated
                    .xref()
                    .overlay_rewritten_base_objects(base.xref(), base_bytes.len())
                    .is_some()
            );
            updated
        };

        // `base` is dropped; `updated` must remain completely valid (checked under Miri).
        assert_eq!(updated.pages().len(), 2);
        assert!(updated.pages()[0].raw().contains_key(b"Annots"));
        assert!(!updated.pages()[1].raw().contains_key(b"Annots"));
        assert_eq!(updated.pages()[0].page_stream(), Some(&b"0 0 10 10 re"[..]));
        assert_eq!(updated.pages()[1].page_stream(), Some(&b"0 0 10 10 re"[..]));
        assert!(
            updated
                .xref()
                .get::<crate::object::Dict<'_>>(ObjectIdentifier::new(6, 0))
                .is_some()
        );
    }

    #[test]
    fn with_update_falls_back_when_non_annots_key_changes() {
        let (base_bytes, prev_xref) = build_simple_pdf();
        let base = Pdf::new(base_bytes.clone()).unwrap();

        let offset = base_bytes.len();
        let mut upd = String::new();
        let page_off = offset + upd.len();
        upd.push_str(
            "3 0 obj\n<< /Type /Page /Parent 2 0 R /Contents 5 0 R /MediaBox [0 0 300 400] >>\nendobj\n",
        );
        let xref_off = offset + upd.len();
        upd.push_str(&format!(
            "xref\n3 1\n{page_off:010} 00000 n \ntrailer\n<< /Size 6 /Root 1 0 R /Prev {prev_xref} >>\nstartxref\n{xref_off}\n%%EOF\n"
        ));

        let updated = Pdf::with_update(&base, upd.into_bytes(), offset).unwrap();
        assert!(
            updated
                .xref()
                .overlay_rewritten_base_objects(base.xref(), base_bytes.len())
                .is_none()
        );
        assert_eq!(updated.pages()[0].media_box().x1, 300.0);
        assert_eq!(updated.pages()[0].media_box().y1, 400.0);
    }

    #[test]
    fn with_update_falls_back_when_non_annotation_base_object_rewritten() {
        let (base_bytes, prev_xref) = build_simple_pdf();
        let base = Pdf::new(base_bytes.clone()).unwrap();

        let offset = base_bytes.len();
        let mut upd = String::new();
        let contents_off = offset + upd.len();
        upd.push_str("5 0 obj\n<< /Length 14 >>\nstream\n0 0 20 20 re f\nendstream\nendobj\n");
        let xref_off = offset + upd.len();
        upd.push_str(&format!(
            "xref\n5 1\n{contents_off:010} 00000 n \ntrailer\n<< /Size 6 /Root 1 0 R /Prev {prev_xref} >>\nstartxref\n{xref_off}\n%%EOF\n"
        ));

        let updated = Pdf::with_update(&base, upd.into_bytes(), offset).unwrap();
        assert!(
            updated
                .xref()
                .overlay_rewritten_base_objects(base.xref(), base_bytes.len())
                .is_none()
        );
        assert_eq!(
            updated.pages()[0].page_stream(),
            Some(&b"0 0 20 20 re f"[..])
        );
    }

    #[test]
    fn with_update_falls_back_when_free_entry_deletes_base_object() {
        let (base_bytes, prev_xref) = build_simple_pdf();
        let base = Pdf::new(base_bytes.clone()).unwrap();

        let offset = base_bytes.len();
        let mut upd = String::new();
        let xref_off = offset + upd.len();
        upd.push_str(&format!(
            "xref\n5 1\n0000000000 00001 f \ntrailer\n<< /Size 6 /Root 1 0 R /Prev {prev_xref} >>\nstartxref\n{xref_off}\n%%EOF\n"
        ));

        let updated = Pdf::with_update(&base, upd.into_bytes(), offset).unwrap();
        assert!(
            updated
                .xref()
                .overlay_rewritten_base_objects(base.xref(), base_bytes.len())
                .is_none()
        );
        // Deleting 5 0 obj via free entry removes its stream, matching full open.
        assert!(
            updated
                .xref()
                .get_unrepaired::<Stream<'_>>(ObjectIdentifier::new(5, 0))
                .is_none()
        );
    }

    #[test]
    fn with_update_falls_back_when_unrelated_base_object_smuggled_into_annots() {
        let (base_bytes, prev_xref) = build_simple_pdf();
        let base = Pdf::new(base_bytes.clone()).unwrap();

        let offset = base_bytes.len();
        let mut upd = String::new();
        let page_off = offset + upd.len();
        upd.push_str(
            "3 0 obj\n<< /Type /Page /Parent 2 0 R /Contents 5 0 R /Annots [5 0 R] >>\nendobj\n",
        );
        let obj5_off = offset + upd.len();
        upd.push_str("5 0 obj\n<< /Type /Annot /Subtype /Text /Rect [0 0 10 10] >>\nendobj\n");
        let xref_off = offset + upd.len();
        upd.push_str(&format!(
            "xref\n3 1\n{page_off:010} 00000 n \n5 1\n{obj5_off:010} 00000 n \ntrailer\n<< /Size 6 /Root 1 0 R /Prev {prev_xref} >>\nstartxref\n{xref_off}\n%%EOF\n"
        ));

        let updated = Pdf::with_update(&base, upd.into_bytes(), offset).unwrap();
        assert!(
            updated
                .xref()
                .overlay_rewritten_base_objects(base.xref(), base_bytes.len())
                .is_none()
        );
        assert!(updated.pages()[0].page_stream().is_none());
    }

    #[test]
    fn with_update_on_overlay_preserves_first_update() {
        let (base_bytes, prev_xref) = build_simple_pdf();
        let base = Pdf::new(base_bytes.clone()).unwrap();

        let offset1 = base_bytes.len();
        let mut upd1 = String::new();
        let p0_off = offset1 + upd1.len();
        upd1.push_str(
            "3 0 obj\n<< /Type /Page /Parent 2 0 R /Contents 5 0 R /Annots [6 0 R] >>\nendobj\n",
        );
        let a1_off = offset1 + upd1.len();
        upd1.push_str("6 0 obj\n<< /Type /Annot /Subtype /Text /Rect [0 0 10 10] >>\nendobj\n");
        let xref1_off = offset1 + upd1.len();
        upd1.push_str(&format!(
            "xref\n3 1\n{p0_off:010} 00000 n \n6 1\n{a1_off:010} 00000 n \ntrailer\n<< /Size 7 /Root 1 0 R /Prev {prev_xref} >>\nstartxref\n{xref1_off}\n%%EOF\n"
        ));
        let ov1 = Pdf::with_update(&base, upd1.clone().into_bytes(), offset1).unwrap();
        assert!(
            ov1.xref()
                .overlay_rewritten_base_objects(base.xref(), base_bytes.len())
                .is_some()
        );

        let offset2 = offset1 + upd1.len();
        let mut upd2 = String::new();
        let p1_off = offset2 + upd2.len();
        upd2.push_str(
            "4 0 obj\n<< /Type /Page /Parent 2 0 R /Contents 5 0 R /Annots [7 0 R] >>\nendobj\n",
        );
        let a2_off = offset2 + upd2.len();
        upd2.push_str("7 0 obj\n<< /Type /Annot /Subtype /Text /Rect [5 5 15 15] >>\nendobj\n");
        let xref2_off = offset2 + upd2.len();
        upd2.push_str(&format!(
            "xref\n4 1\n{p1_off:010} 00000 n \n7 1\n{a2_off:010} 00000 n \ntrailer\n<< /Size 8 /Root 1 0 R /Prev {xref1_off} >>\nstartxref\n{xref2_off}\n%%EOF\n"
        ));

        // Offset inside the overlay's full byte span must be rejected.
        assert!(Pdf::with_update(&ov1, upd2.clone().into_bytes(), offset1).is_err());

        // Appending a second update onto an overlay must keep the first update.
        let ov2 = Pdf::with_update(&ov1, upd2.into_bytes(), offset2).unwrap();
        assert!(ov2.pages()[0].raw().contains_key(b"Annots"));
        assert!(ov2.pages()[1].raw().contains_key(b"Annots"));
        assert!(
            ov2.xref()
                .get::<crate::object::Dict<'_>>(ObjectIdentifier::new(6, 0))
                .is_some()
        );
        assert!(
            ov2.xref()
                .get::<crate::object::Dict<'_>>(ObjectIdentifier::new(7, 0))
                .is_some()
        );
    }

    fn build_pdf_with_stale_unread_object() -> (Vec<u8>, usize, ObjectIdentifier) {
        let objects: [&[u8]; 6] = [
            b"<< /Type /Catalog /Pages 2 0 R >>",
            b"<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 /MediaBox [0 0 200 200] >>",
            b"<< /Type /Page /Parent 2 0 R /Contents 5 0 R >>",
            b"<< /Type /Page /Parent 2 0 R /Contents 5 0 R >>",
            b"<< /Length 12 >>\nstream\n0 0 10 10 re\nendstream",
            b"<< /Foo 42 >>",
        ];
        let mut out = b"%PDF-1.7\n".to_vec();
        let mut offsets = Vec::new();
        for (i, obj) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
            out.extend_from_slice(obj);
            out.extend_from_slice(b"\nendobj\n");
        }
        // Corrupt object 6's xref offset so reading it triggers lazy repair.
        let stale_off = offsets[5] + 4;
        let xref_pos = out.len();
        out.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
        );
        for (i, off) in offsets.into_iter().enumerate() {
            let written = if i == 5 { stale_off } else { off };
            out.extend_from_slice(format!("{written:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
        (out, xref_pos, ObjectIdentifier::new(6, 0))
    }

    #[test]
    fn with_update_overlay_repair_recovers_stale_base_object_like_full_open() {
        let (base_bytes, prev_xref, stale_id) = build_pdf_with_stale_unread_object();
        let base = Pdf::new(base_bytes.clone()).unwrap();
        assert!(!base.xref().is_repaired());

        let offset = base_bytes.len() + 16;
        let mut upd = String::new();
        let p0_off = offset + upd.len();
        upd.push_str(
            "3 0 obj\n<< /Type /Page /Parent 2 0 R /Contents 5 0 R /Annots [7 0 R] >>\nendobj\n",
        );
        let a_off = offset + upd.len();
        upd.push_str("7 0 obj\n<< /Type /Annot /Subtype /Text /Rect [0 0 10 10] >>\nendobj\n");
        let xref_off = offset + upd.len();
        upd.push_str(&format!(
            "xref\n3 1\n{p0_off:010} 00000 n \n7 1\n{a_off:010} 00000 n \ntrailer\n<< /Size 8 /Root 1 0 R /Prev {prev_xref} >>\nstartxref\n{xref_off}\n%%EOF\n"
        ));

        let overlay = Pdf::with_update(&base, upd.clone().into_bytes(), offset).unwrap();
        assert!(
            overlay
                .xref()
                .overlay_rewritten_base_objects(base.xref(), base_bytes.len())
                .is_some()
        );

        let mut combined = base_bytes.clone();
        combined.resize(offset, b' ');
        combined.extend_from_slice(upd.as_bytes());
        let full = Pdf::new(combined).unwrap();

        let from_full = full.xref().get::<crate::object::Dict<'_>>(stale_id);
        let from_overlay = overlay.xref().get::<crate::object::Dict<'_>>(stale_id);
        assert_eq!(
            from_overlay.as_ref().and_then(|d| d.get::<i32>(b"Foo")),
            Some(42)
        );
        assert_eq!(
            from_full.as_ref().and_then(|d| d.get::<i32>(b"Foo")),
            Some(42)
        );
        assert!(overlay.xref().is_repaired());
        assert!(full.xref().is_repaired());
        // Base must remain unrepaired when the overlay repairs.
        assert!(!base.xref().is_repaired());
        // Objects from the update remain readable after overlay repair.
        assert!(
            overlay
                .xref()
                .get::<crate::object::Dict<'_>>(ObjectIdentifier::new(7, 0))
                .is_some()
        );
    }

    #[test]
    fn base_repair_does_not_mutate_overlay() {
        let (base_bytes, prev_xref, stale_id) = build_pdf_with_stale_unread_object();
        let base = Pdf::new(base_bytes.clone()).unwrap();

        let offset = base_bytes.len();
        let mut upd = String::new();
        let p0_off = offset + upd.len();
        upd.push_str(
            "3 0 obj\n<< /Type /Page /Parent 2 0 R /Contents 5 0 R /Annots [7 0 R] >>\nendobj\n",
        );
        let a_off = offset + upd.len();
        upd.push_str("7 0 obj\n<< /Type /Annot /Subtype /Text /Rect [0 0 10 10] >>\nendobj\n");
        let xref_off = offset + upd.len();
        upd.push_str(&format!(
            "xref\n3 1\n{p0_off:010} 00000 n \n7 1\n{a_off:010} 00000 n \ntrailer\n<< /Size 8 /Root 1 0 R /Prev {prev_xref} >>\nstartxref\n{xref_off}\n%%EOF\n"
        ));

        let overlay = Pdf::with_update(&base, upd.into_bytes(), offset).unwrap();
        let locs_before = overlay.xref().locations();
        assert!(!overlay.xref().is_repaired());

        // Trigger lazy repair on the base PDF.
        assert_eq!(
            base.xref()
                .get::<crate::object::Dict<'_>>(stale_id)
                .and_then(|d| d.get::<i32>(b"Foo")),
            Some(42)
        );
        assert!(base.xref().is_repaired());

        // The live overlay must not observe base's repair.
        assert!(!overlay.xref().is_repaired());
        assert_eq!(overlay.xref().locations(), locs_before);
    }

    fn build_chained_xref_pdf(sections: usize) -> (Vec<u8>, usize) {
        let (mut bytes, mut prev_xref) = build_simple_pdf();
        for _ in 1..sections {
            let xref_off = bytes.len();
            bytes.extend_from_slice(
                format!(
                    "xref\n0 0\ntrailer\n<< /Size 6 /Root 1 0 R /Prev {prev_xref} >>\nstartxref\n{xref_off}\n%%EOF\n"
                )
                .as_bytes(),
            );
            prev_xref = xref_off;
        }
        (bytes, prev_xref)
    }

    #[test]
    fn with_update_counts_xref_depth_against_limit() {
        for (sections, expect_base_repaired, expect_updated_repaired) in
            [(255, false, false), (256, false, true), (257, true, true)]
        {
            let (base_bytes, prev_xref) = build_chained_xref_pdf(sections);
            let base = Pdf::new(base_bytes.clone()).unwrap();
            assert_eq!(
                base.xref().is_repaired(),
                expect_base_repaired,
                "base sections={sections}"
            );

            let offset = base_bytes.len();
            let mut upd = String::new();
            let p0_off = offset + upd.len();
            upd.push_str(
                "3 0 obj\n<< /Type /Page /Parent 2 0 R /Contents 5 0 R /Annots [6 0 R] >>\nendobj\n",
            );
            let a_off = offset + upd.len();
            upd.push_str("6 0 obj\n<< /Type /Annot /Subtype /Text /Rect [0 0 10 10] >>\nendobj\n");
            let xref_off = offset + upd.len();
            upd.push_str(&format!(
                "xref\n3 1\n{p0_off:010} 00000 n \n6 1\n{a_off:010} 00000 n \ntrailer\n<< /Size 7 /Root 1 0 R /Prev {prev_xref} >>\nstartxref\n{xref_off}\n%%EOF\n"
            ));

            let updated = Pdf::with_update(&base, upd.clone().into_bytes(), offset).unwrap();
            let mut combined = base_bytes;
            combined.extend_from_slice(upd.as_bytes());
            let full = Pdf::new(combined).unwrap();

            assert_eq!(
                updated.xref().is_repaired(),
                expect_updated_repaired,
                "updated sections={sections}"
            );
            assert_eq!(
                updated.xref().is_repaired(),
                full.xref().is_repaired(),
                "updated vs full sections={sections}"
            );
        }
    }
}
