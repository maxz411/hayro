//! The base file's last cross-reference section and its trailer.
//!
//! `hayro-syntax` keeps its trailer private, so this parses the tail itself.

use crate::Error;
use crate::syntax::dict_entries;
use hayro_syntax::Pdf;
use hayro_syntax::object::{Dict, ObjectIdentifier};
use hayro_syntax::reader::{Reader, ReaderExt};

/// What the update needs from the base file's last trailer.
pub(crate) struct Tail {
    /// Offset of the last cross-reference section.
    pub(crate) startxref: usize,
    /// Whether that section is a cross-reference stream.
    pub(crate) is_stream: bool,
    /// `/Size`.
    pub(crate) size: u32,
    /// `/Root`, `/Info`, `/ID` and `/Encrypt` as written.
    pub(crate) root: Vec<u8>,
    pub(crate) info: Option<Vec<u8>>,
    pub(crate) id: Option<Vec<u8>>,
    pub(crate) encrypt: Option<Vec<u8>>,
}

pub(crate) fn read(pdf: &Pdf) -> Result<Tail, Error> {
    // A file hayro rebuilt by scanning has cross-references an update can't
    // chain onto.
    if pdf.xref().is_repaired() {
        return Err(Error::Damaged);
    }
    let data = pdf.data().as_ref();
    let startxref = last_startxref(data).ok_or(Error::Damaged)?;
    let mut r = Reader::new(data);
    r.jump(startxref);
    r.skip_white_spaces_and_comments();

    let (is_stream, trailer) = if r.forward_tag(b"xref").is_some() {
        // Classic table: the trailer follows its subsections.
        let rest = r.tail().ok_or(Error::Damaged)?;
        let at = find(rest, b"trailer").ok_or(Error::Damaged)?;
        let mut r = Reader::new(&rest[at + b"trailer".len()..]);
        r.skip_white_spaces_and_comments();
        (false, r.read_without_context::<Dict<'_>>())
    } else {
        // Cross-reference stream: `n g obj << ... >> stream`.
        r.read_without_context::<ObjectIdentifier>()
            .ok_or(Error::Damaged)?;
        r.skip_white_spaces_and_comments();
        (true, r.read_without_context::<Dict<'_>>())
    };
    let trailer = trailer.ok_or(Error::Damaged)?;

    let mut tail = Tail {
        startxref,
        is_stream,
        size: 0,
        root: Vec::new(),
        info: None,
        id: None,
        encrypt: None,
    };
    let mut is_xref_type = false;
    for entry in dict_entries(trailer.data()).ok_or(Error::Damaged)? {
        match entry.key.as_slice() {
            b"Encrypt" => tail.encrypt = Some(entry.value.to_vec()),
            b"Size" => tail.size = trailer.get::<u32>("Size").ok_or(Error::Damaged)?,
            b"Root" => tail.root = entry.value.to_vec(),
            b"Info" => tail.info = Some(entry.value.to_vec()),
            b"ID" => tail.id = Some(entry.value.to_vec()),
            b"Type" => is_xref_type = entry.value == b"/XRef",
            _ => {}
        }
    }
    if tail.root.is_empty() || tail.size == 0 || (is_stream && !is_xref_type) {
        return Err(Error::Damaged);
    }
    // The update is encrypted with what hayro opened the file with.
    if tail.encrypt.is_some() != pdf.encryption().is_some() {
        return Err(Error::Encrypted);
    }
    Ok(tail)
}

fn last_startxref(data: &[u8]) -> Option<usize> {
    let at = data.windows(9).rposition(|w| w == b"startxref")?;
    let mut r = Reader::new(data);
    r.jump(at + 9);
    r.skip_white_spaces_and_comments();
    let offset = r.read_without_context::<i64>()?;
    usize::try_from(offset).ok().filter(|&o| o < data.len())
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}
