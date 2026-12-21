//! Raw PDF syntax: copying values byte for byte, text strings, numbers and dates.

use hayro_syntax::object::{MaybeRef, Name, Object};
use hayro_syntax::reader::{Reader, ReaderExt};

/// A dictionary entry as written in the file.
pub(crate) struct RawEntry<'a> {
    /// The key, unescaped and without the slash.
    pub(crate) key: Vec<u8>,
    /// The key as written, with the slash.
    pub(crate) raw_key: &'a [u8],
    /// The value as written.
    pub(crate) value: &'a [u8],
}

/// The entries of a dictionary's raw bytes (`<< ... >>`), in file order, or
/// `None` when something in it isn't a key followed by a value, so the
/// entries wouldn't account for the whole dictionary, or a key repeats, as
/// readers disagree on which of the two counts.
pub(crate) fn dict_entries(data: &[u8]) -> Option<Vec<RawEntry<'_>>> {
    let mut r = Reader::new(data);
    let mut out = Vec::new();
    r.skip_white_spaces_and_comments();
    r.forward_tag(b"<<")?;
    loop {
        r.skip_white_spaces_and_comments();
        if r.forward_tag(b">>").is_some() {
            break;
        }
        let raw_key = r.skip::<Name<'_>>(false)?;
        r.skip_white_spaces_and_comments();
        let value = r.skip::<MaybeRef<Object<'_>>>(false)?;
        let key =
            Name::new(&raw_key[1..]).map_or_else(|| raw_key[1..].to_vec(), |n| n.as_ref().to_vec());
        if out.iter().any(|e: &RawEntry<'_>| e.key == key) {
            return None;
        }
        out.push(RawEntry {
            key,
            raw_key,
            value,
        });
    }
    r.skip_white_spaces_and_comments();
    r.at_end().then_some(out)
}

/// The items of an array's raw bytes, with its brackets (`[ ... ]`) or,
/// when not `bracketed`, without them as `Array::data` gives them; `None`
/// when they don't account for the whole array.
pub(crate) fn array_items(data: &[u8], bracketed: bool) -> Option<Vec<&[u8]>> {
    let mut r = Reader::new(data);
    let mut out = Vec::new();
    r.skip_white_spaces_and_comments();
    if bracketed {
        r.forward_tag(b"[")?;
    }
    loop {
        r.skip_white_spaces_and_comments();
        if bracketed && r.forward_tag(b"]").is_some() || !bracketed && r.at_end() {
            break;
        }
        if r.peek_byte() == Some(b']') {
            return None;
        }
        out.push(r.skip::<MaybeRef<Object<'_>>>(false)?);
    }
    r.skip_white_spaces_and_comments();
    r.at_end().then_some(out)
}

/// A number with at most four decimals and no exponent.
pub(crate) fn num(v: f64) -> String {
    if !v.is_finite() {
        return "0".into();
    }
    let s = format!("{v:.4}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s == "-0" { "0".into() } else { s.into() }
}

/// A text string's bytes: ASCII when it is printable ASCII, otherwise
/// UTF-16BE with a byte order mark.
pub(crate) fn text_bytes(s: &str) -> Vec<u8> {
    if s.bytes().all(printable) {
        s.as_bytes().to_vec()
    } else {
        [0xfe, 0xff]
            .into_iter()
            .chain(s.encode_utf16().flat_map(u16::to_be_bytes))
            .collect()
    }
}

/// A string object: a literal string when it is printable ASCII, otherwise
/// hexadecimal.
pub(crate) fn string(bytes: &[u8]) -> String {
    if bytes.iter().copied().all(printable) {
        let mut out = String::with_capacity(bytes.len() + 2);
        out.push('(');
        for &b in bytes {
            match b {
                b'(' | b')' | b'\\' => {
                    out.push('\\');
                    out.push(char::from(b));
                }
                b'\n' => out.push_str("\\n"),
                b'\t' => out.push_str("\\t"),
                b => out.push(char::from(b)),
            }
        }
        out.push(')');
        out
    } else {
        let mut out = String::from("<");
        for b in bytes {
            out.push_str(&format!("{b:02X}"));
        }
        out.push('>');
        out
    }
}

fn printable(b: u8) -> bool {
    (0x20..0x7f).contains(&b) || b == b'\n' || b == b'\t'
}

/// Decode a text string: UTF-16BE or UTF-8 with a byte order mark, otherwise
/// `PDFDocEncoding`.
pub(crate) fn decode_text(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xfe, 0xff]) {
        let units = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_be_bytes(c));
        char::decode_utf16(units)
            .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect()
    } else if let Some(rest) = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]) {
        String::from_utf8_lossy(rest).into_owned()
    } else {
        bytes.iter().map(|&b| pdf_doc_char(b)).collect()
    }
}

fn pdf_doc_char(b: u8) -> char {
    const LOW: [char; 8] = ['˘', 'ˇ', 'ˆ', '˙', '˝', '˛', '˚', '˜'];
    const HIGH: [char; 32] = [
        '•', '†', '‡', '…', '—', '–', 'ƒ', '⁄', '‹', '›', '−', '‰', '„', '“', '”', '‘', '’', '‚',
        '™', 'ﬁ', 'ﬂ', 'Ł', 'Œ', 'Š', 'Ÿ', 'Ž', 'ı', 'ł', 'œ', 'š', 'ž', '\u{fffd}',
    ];
    match b {
        0x18..=0x1f => LOW[usize::from(b - 0x18)],
        0x80..=0x9f => HIGH[usize::from(b - 0x80)],
        0xa0 => '€',
        _ => char::from(b),
    }
}

/// The bytes of a PDF date string in UTC for the given Unix time.
pub(crate) fn date(unix: i64) -> String {
    let days = unix.div_euclid(86_400);
    let secs = unix.rem_euclid(86_400);
    // Howard Hinnant's civil-from-days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "D:{year:04}{month:02}{day:02}{:02}{:02}{:02}Z",
        secs / 3600,
        secs / 60 % 60,
        secs % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(date(0), "D:19700101000000Z");
        assert_eq!(date(1_766_188_800), "D:20251220000000Z");
    }

    #[test]
    fn text_strings() {
        assert_eq!(string(&text_bytes("a (b)")), "(a \\(b\\))");
        assert_eq!(string(&text_bytes("é")), "<FEFF00E9>");
        assert_eq!(decode_text(&[0xfe, 0xff, 0x00, 0xe9]), "é");
        assert_eq!(decode_text(b"\x8dhi\x8e"), "“hi”");
    }

    #[test]
    fn entries() {
        let d = b"<< /A 1 0 R /B [1 (x]) 2] /C#20d << /D /E >> >>";
        let e = dict_entries(d).unwrap();
        assert_eq!(e.len(), 3);
        assert_eq!(e[0].value, b"1 0 R");
        assert_eq!(e[1].value, b"[1 (x]) 2]");
        assert_eq!(e[2].key, b"C d");
        assert_eq!(
            array_items(b"[1 0 R 2 0 R]", true).unwrap(),
            [&b"1 0 R"[..], b"2 0 R"]
        );
        // A stray token means the entries don't cover the dictionary.
        assert!(dict_entries(b"<< /A 1 7 /B 2 >>").is_none());
        assert!(dict_entries(b"<< /A 1").is_none());
        assert!(array_items(b"[1 0 R", true).is_none());
        assert_eq!(
            array_items(b"1 0 R 2", false).unwrap(),
            [&b"1 0 R"[..], b"2"]
        );
        assert!(array_items(b"1 0 R ]", false).is_none());
    }
}
