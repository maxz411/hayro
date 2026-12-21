//! Files the writer can't account for whole are refused, and quirks it can
//! account for never make it write a wrong file.

use hayro_edit::{Annotation, Edit, Error, Kind, Layer, annotations};
use hayro_syntax::Pdf;
use hayro_syntax::object::{Dict, ObjectIdentifier, Stream};
use kurbo::{Point, Rect};

const CONTENT: &str = "0 0 0 rg 20 90 160 20 re f";

/// A PDF of `objects`, numbered from 1, with a classic cross-reference table
/// and `/Size` given or one past the last object.
fn build(objects: &[String], size: Option<u64>) -> Vec<u8> {
    let mut out = b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n".to_vec();
    let mut offsets = Vec::new();
    for (i, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
    }
    let xref_at = out.len();
    out.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f\r\n", objects.len() + 1).as_bytes(),
    );
    for at in offsets {
        out.extend_from_slice(format!("{at:010} 00000 n\r\n").as_bytes());
    }
    let size = size.unwrap_or(objects.len() as u64 + 1);
    out.extend_from_slice(
        format!("trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{xref_at}\n%%EOF\n")
            .as_bytes(),
    );
    out
}

fn replace(bytes: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let at = bytes.windows(from.len()).position(|w| w == from).unwrap();
    [&bytes[..at], to, &bytes[at + from.len()..]].concat()
}

fn stream(content: &str) -> String {
    format!(
        "<< /Length {} >>\nstream\n{content}\nendstream",
        content.len()
    )
}

fn note(contents: &str) -> Annotation {
    Annotation {
        rect: Rect::new(10.0, 10.0, 30.0, 30.0),
        contents: contents.into(),
        ..Annotation::new(Kind::Text, [1.0, 0.8125, 0.0])
    }
}

fn add(page: usize, annotation: Annotation) -> Edit {
    Edit::Add { page, annotation }
}

fn layer(edits: Vec<Edit>) -> Layer {
    Layer { edits }
}

#[test]
fn new_objects_go_above_every_indexed_object() {
    // /Size says 4, but the file indexes objects 4 and 5: the page's content.
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 5 0 R >>".into(),
        "<< /Producer (test) >>".into(),
        stream(CONTENT),
    ];
    let pdf = Pdf::new(build(&objects, Some(4))).unwrap();
    let saved = Pdf::new(layer(vec![add(0, note("x"))]).apply(&pdf, None).unwrap()).unwrap();
    let page = &saved.pages()[0];
    assert!(page.raw().get::<Stream<'_>>("Contents").is_some());
    let producer = saved
        .xref()
        .get::<Dict<'_>>(ObjectIdentifier::new(4, 0))
        .unwrap();
    assert!(producer.contains_key("Producer"));
    assert_eq!(annotations(page).len(), 1);

    // A /Size at the end of the number range can't take new objects.
    let pdf = Pdf::new(build(&objects, Some(u64::from(u32::MAX)))).unwrap();
    assert_eq!(
        layer(vec![add(0, note("x"))]).apply(&pdf, None),
        Err(Error::Damaged)
    );
}

#[test]
fn pages_sharing_an_annots_array_are_edited_apart() {
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Annots 5 0 R >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Annots 5 0 R >>".into(),
        "[6 0 R]".into(),
        "<< /Type /Annot /Subtype /Highlight /Rect [20 120 100 140] /F 4 /QuadPoints [20 140 100 140 20 120 100 120] >>".into(),
    ];
    let pdf = Pdf::new(build(&objects, None)).unwrap();
    let count = |pdf: &Pdf, page: usize| annotations(&pdf.pages()[page]).len();

    let one = Pdf::new(layer(vec![add(0, note("one"))]).apply(&pdf, None).unwrap()).unwrap();
    assert_eq!((count(&one, 0), count(&one, 1)), (2, 1));

    let both = layer(vec![add(0, note("one")), add(1, note("two"))]);
    let both = Pdf::new(both.apply(&pdf, None).unwrap()).unwrap();
    assert_eq!((count(&both, 0), count(&both, 1)), (2, 2));
    let text = |page: usize| {
        annotations(&both.pages()[page])
            .into_iter()
            .find(|f| f.annotation.kind == Kind::Text)
            .unwrap()
            .annotation
            .contents
    };
    assert_eq!((text(0), text(1)), ("one".into(), "two".into()));
}

fn page_objects(page: &str) -> Vec<String> {
    vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        page.into(),
        stream(CONTENT),
    ]
}

#[test]
fn a_page_dictionary_with_a_stray_token_is_refused() {
    let page = "<< /Type /Page /Parent 2 0 R 7 /MediaBox [0 0 200 200] /Contents 4 0 R >>";
    let pdf = Pdf::new(build(&page_objects(page), None)).unwrap();
    assert_eq!(hayro_edit::check(&pdf), Err(Error::Damaged));
    assert_eq!(
        layer(vec![add(0, note("x"))]).apply(&pdf, None),
        Err(Error::Damaged)
    );
}

#[test]
fn a_page_written_inline_in_kids_is_refused() {
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] >>] /Count 1 >>".into(),
    ];
    let pdf = Pdf::new(build(&objects, None)).unwrap();
    assert_eq!(pdf.pages().len(), 1);
    assert_eq!(hayro_edit::check(&pdf), Err(Error::Damaged));
    assert_eq!(
        layer(vec![add(0, note("x"))]).apply(&pdf, None),
        Err(Error::Damaged)
    );
}

#[test]
fn a_file_hayro_had_to_repair_is_refused() {
    // The last trailer reads fine, but its /Prev points nowhere.
    let mut bytes = build(
        &page_objects("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R >>"),
        None,
    );
    let at = bytes.len();
    bytes.extend_from_slice(b"5 0 obj\n<< /Producer (test) >>\nendobj\n");
    let xref_at = bytes.len();
    bytes.extend_from_slice(
        format!(
            "xref\n5 1\n{at:010} 00000 n\r\ntrailer\n<< /Size 6 /Root 1 0 R /Prev 3 >>\nstartxref\n{xref_at}\n%%EOF\n"
        )
        .as_bytes(),
    );
    let pdf = Pdf::new(bytes).unwrap();
    assert!(pdf.xref().is_repaired());
    assert_eq!(hayro_edit::check(&pdf), Err(Error::Damaged));
    assert_eq!(
        layer(vec![add(0, note("x"))]).apply(&pdf, None),
        Err(Error::Damaged)
    );
}

#[test]
fn a_replacement_removed_later_writes_nothing() {
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Annots [4 0 R] >>".into(),
        "<< /Type /Annot /Subtype /Text /Rect [10 10 30 30] /Contents (old) >>".into(),
    ];
    let pdf = Pdf::new(build(&objects, None)).unwrap();
    let object = ObjectIdentifier::new(4, 0);
    let edits = layer(vec![
        Edit::Replace {
            page: 0,
            object,
            annotation: note("a secret draft"),
        },
        Edit::Remove { page: 0, object },
    ]);
    let update = edits.update(&pdf, pdf.data().as_ref().len(), None).unwrap();
    assert!(!update.windows(6).any(|w| w == b"secret"));
    assert!(!update.starts_with(b"\n4 0 obj") && !update.windows(8).any(|w| w == b"\n4 0 obj"));
    let saved = Pdf::new(edits.apply(&pdf, None).unwrap()).unwrap();
    assert!(annotations(&saved.pages()[0]).is_empty());
}

#[test]
fn a_literal_binary_id_is_copied_byte_for_byte() {
    let path = format!(
        "{}/tests/encrypted/rc4_128_literal_id.pdf",
        env!("CARGO_MANIFEST_DIR")
    );
    let pdf = Pdf::new_with_password(std::fs::read(path).unwrap(), "user").unwrap();
    let saved = layer(vec![add(0, note("Café"))]).apply(&pdf, None).unwrap();
    let saved = Pdf::new_with_password(saved, "user").unwrap();
    let found = annotations(&saved.pages()[0]);
    assert!(found.iter().any(|f| f.annotation.contents == "Café"));
    assert!(found.iter().any(|f| f.annotation.contents == "Seen by Ada"));
}

#[test]
fn encryption_debug_output_keeps_secrets_out() {
    let path = format!("{}/tests/encrypted/aes_256.pdf", env!("CARGO_MANIFEST_DIR"));
    let pdf = Pdf::new_with_password(std::fs::read(path).unwrap(), "user").unwrap();
    let debug = format!("{:?}", pdf.encryption().unwrap());
    assert!(debug.contains("permissions"), "{debug}");
    // "user" as bytes, and the key and password fields.
    for secret in ["117, 115, 101, 114", "key", "password"] {
        assert!(!debug.contains(secret), "{debug}");
    }
}

#[test]
fn quads_round_trip_through_a_checked_file() {
    // A well-formed file still passes the stricter check.
    let page = "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R /Resources << /ProcSet [/PDF] >> >>";
    let pdf = Pdf::new(build(&page_objects(page), None)).unwrap();
    assert!(hayro_edit::check(&pdf).is_ok());
    let highlight = Annotation {
        quads: vec![[
            Point::new(20.0, 140.0),
            Point::new(100.0, 140.0),
            Point::new(20.0, 120.0),
            Point::new(100.0, 120.0),
        ]],
        ..Annotation::new(Kind::Highlight, [1.0, 1.0, 0.0])
    };
    let saved = Pdf::new(layer(vec![add(0, highlight)]).apply(&pdf, None).unwrap()).unwrap();
    assert!(hayro_edit::check(&saved).is_ok());
    let resources = saved.pages()[0].raw().get::<Dict<'_>>("Resources").unwrap();
    assert!(resources.contains_key("ProcSet"));
}

#[test]
fn an_annotation_two_pages_list_is_never_changed() {
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Annots [5 0 R] >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Annots [5 0 R] >>".into(),
        "<< /Type /Annot /Subtype /Text /Rect [10 10 30 30] /Contents (both) >>".into(),
    ];
    let pdf = Pdf::new(build(&objects, None)).unwrap();
    let object = ObjectIdentifier::new(5, 0);
    assert!(hayro_edit::shared(&pdf).contains(&object));
    let shared = Err(Error::Shared { page: 0, object });
    let replace = Edit::Replace {
        page: 0,
        object,
        annotation: note("one page"),
    };
    assert_eq!(layer(vec![replace]).apply(&pdf, None), shared);
    assert_eq!(
        layer(vec![Edit::Remove { page: 0, object }]).apply(&pdf, None),
        shared
    );
}

#[test]
fn a_trailer_with_a_repeated_key_is_refused() {
    // Readers disagree on which /Root counts.
    let mut objects =
        page_objects("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R >>");
    objects.push("<< /Type /Catalog /Pages 2 0 R >>".into());
    let bytes = replace(
        &build(&objects, None),
        b"/Root 1 0 R",
        b"/Root 1 0 R /Root 5 0 R",
    );
    let pdf = Pdf::new(bytes).unwrap();
    assert!(!pdf.xref().is_repaired());
    assert_eq!(hayro_edit::check(&pdf), Err(Error::Damaged));
    assert_eq!(
        layer(vec![add(0, note("x"))]).apply(&pdf, None),
        Err(Error::Damaged)
    );
}

#[test]
fn pages_hayro_found_without_the_page_tree_are_refused() {
    // /Pages has no /Kids: hayro finds the page by scanning for it.
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Count 1 >>".into(),
        "<< /Type /Page /MediaBox [0 0 200 200] /Contents 4 0 R >>".into(),
        stream(CONTENT),
    ];
    let pdf = Pdf::new(build(&objects, None)).unwrap();
    assert_eq!(pdf.pages().len(), 1);
    assert!(!pdf.xref().is_repaired());
    assert_eq!(hayro_edit::check(&pdf), Err(Error::Damaged));
    assert_eq!(
        layer(vec![add(0, note("x"))]).apply(&pdf, None),
        Err(Error::Damaged)
    );
}

#[test]
fn a_repair_the_edit_itself_triggers_is_refused() {
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Annots 4 0 R >>".into(),
        "[5 0 R]".into(),
        "<< /Type /Annot /Subtype /Text /Rect [10 10 30 30] /Contents (old) >>".into(),
    ];
    let bytes = build(&objects, None);
    // Point the cross-reference entry of the /Annots array a byte off.
    let xref = bytes.windows(6).position(|w| w == b"\nxref\n").unwrap() + 1;
    let line = xref
        + bytes[xref..]
            .split(|&b| b == b'\n')
            .take(6)
            .map(|l| l.len() + 1)
            .sum::<usize>();
    let at: usize = std::str::from_utf8(&bytes[line..line + 10])
        .unwrap()
        .parse()
        .unwrap();
    let mut bytes = bytes;
    bytes[line..line + 10].copy_from_slice(format!("{:010}", at + 1).as_bytes());
    let check = Pdf::new(bytes.clone()).unwrap();
    assert!(!check.xref().is_repaired());
    assert_eq!(hayro_edit::check(&check), Err(Error::Damaged));
    let pdf = Pdf::new(bytes).unwrap();
    assert!(!pdf.xref().is_repaired());
    assert_eq!(
        layer(vec![add(0, note("x"))]).apply(&pdf, None),
        Err(Error::Damaged)
    );
}

#[test]
fn new_text_drops_the_old_rich_text() {
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Annots [4 0 R] >>".into(),
        "<< /Type /Annot /Subtype /Text /Rect [10 10 30 30] /Contents (old) /RC (<p>old</p>) >>"
            .into(),
    ];
    let pdf = Pdf::new(build(&objects, None)).unwrap();
    let object = ObjectIdentifier::new(4, 0);
    let saved = |annotation: Annotation| {
        let edits = layer(vec![Edit::Replace {
            page: 0,
            object,
            annotation,
        }]);
        let saved = Pdf::new(edits.apply(&pdf, None).unwrap()).unwrap();
        saved
            .xref()
            .get::<Dict<'_>>(object)
            .unwrap()
            .contains_key("RC")
    };
    assert!(!saved(note("new")));
    // Moving it keeps its text, rich text included.
    let moved = Annotation {
        rect: Rect::new(40.0, 40.0, 60.0, 60.0),
        ..note("old")
    };
    assert!(saved(moved));
}

#[test]
fn only_an_appearance_the_renderer_draws_counts() {
    let page = |annot: &str| {
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Annots [4 0 R] >>".into(),
            annot.into(),
            "<< /Type /XObject /Subtype /Form /BBox [0 0 80 20] /Length 0 >>\nstream\n\nendstream"
                .into(),
        ];
        let pdf = Pdf::new(build(&objects, None)).unwrap();
        annotations(&pdf.pages()[0])[0].has_appearance
    };
    let highlight = "/Type /Annot /Subtype /Highlight /Rect [20 120 100 140] /QuadPoints [20 140 100 140 20 120 100 120]";
    assert!(page(&format!("<< {highlight} /AP << /N 5 0 R >> >>")));
    assert!(page(&format!(
        "<< {highlight} /AS /On /AP << /N << /On 5 0 R >> >> >>"
    )));
    // States without the one /AS names, or /Off, draw nothing.
    assert!(!page(&format!(
        "<< {highlight} /AS /On /AP << /N << /Down 5 0 R >> >> >>"
    )));
    assert!(!page(&format!("<< {highlight} >>")));
}

/// The saved file when the layer saved, `None` when it was refused as
/// damaged. Anything a layer saves must then pass `correct`.
fn saved_or_refused(pdf: &Pdf, edits: Vec<Edit>) -> Option<Pdf> {
    match layer(edits).apply(pdf, None) {
        Ok(bytes) => Some(Pdf::new(bytes).unwrap()),
        Err(Error::Damaged) => None,
        Err(e) => panic!("unexpected {e:?}"),
    }
}

fn annots_page(annots: &str, annot: &str) -> Vec<String> {
    vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R /Annots {annots} >>"
        ),
        stream(CONTENT),
        annot.into(),
    ]
}

const OLD_NOTE: &str = "<< /Type /Annot /Subtype /Text /Rect [10 10 30 30] /Contents (old) >>";

#[test]
fn annots_listing_the_page_itself_never_overwrites_the_page() {
    let pdf = Pdf::new(build(&annots_page("[3 0 R 5 0 R]", OLD_NOTE), None)).unwrap();
    let page = ObjectIdentifier::new(3, 0);
    let correct = |saved: &Pdf| {
        let dict = saved.xref().get::<Dict<'_>>(page).unwrap();
        assert_eq!(
            dict.get::<hayro_syntax::object::Name<'_>>("Type")
                .unwrap()
                .as_str(),
            "Page"
        );
        assert!(dict.get::<Stream<'_>>("Contents").is_some());
    };
    let replace = Edit::Replace {
        page: 0,
        object: page,
        annotation: note("over the page"),
    };
    if let Some(saved) = saved_or_refused(&pdf, vec![replace]) {
        correct(&saved);
    }
    // Adding rewrites the page, which /Annots lists as an untouched entry.
    if let Some(saved) = saved_or_refused(&pdf, vec![add(0, note("x"))]) {
        correct(&saved);
    }
}

#[test]
fn a_nested_annots_entry_stays_nested() {
    let pdf = Pdf::new(build(&annots_page("[[5 0 R]]", OLD_NOTE), None)).unwrap();
    assert!(annotations(&pdf.pages()[0]).is_empty());
    let saved = saved_or_refused(&pdf, vec![add(0, note("new"))]).expect("this saves");
    let found = annotations(&saved.pages()[0]);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].annotation.contents, "new");
    let annots = saved.pages()[0]
        .raw()
        .get::<hayro_syntax::object::Array<'_>>("Annots")
        .unwrap();
    let first = annots.raw_iter().next().unwrap();
    assert!(matches!(
        first,
        hayro_syntax::object::MaybeRef::NotRef(hayro_syntax::object::Object::Array(_))
    ));
}

#[test]
fn an_annotation_listed_twice_is_removed_everywhere() {
    let pdf = Pdf::new(build(&annots_page("[5 0 R 5 0 R]", OLD_NOTE), None)).unwrap();
    let object = ObjectIdentifier::new(5, 0);
    assert_eq!(annotations(&pdf.pages()[0]).len(), 2);
    if let Some(saved) = saved_or_refused(&pdf, vec![Edit::Remove { page: 0, object }]) {
        assert!(annotations(&saved.pages()[0]).is_empty());
    }
    let replace = Edit::Replace {
        page: 0,
        object,
        annotation: note("new"),
    };
    if let Some(saved) = saved_or_refused(&pdf, vec![replace]) {
        let found = annotations(&saved.pages()[0]);
        assert!(!found.is_empty());
        assert!(found.iter().all(|f| f.annotation.contents == "new"));
    }
}

/// A PDF with a cross-reference stream whose generation field is four bytes
/// wide, with the given (body, generation) objects numbered from 1.
fn build_stream(objects: &[(String, u32)]) -> Vec<u8> {
    let mut out = b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n".to_vec();
    let mut entries = vec![(0_u8, 0_u32, 0xffff_u32)];
    for (i, (body, generation)) in objects.iter().enumerate() {
        entries.push((1, out.len() as u32, *generation));
        out.extend_from_slice(format!("{} {generation} obj\n{body}\nendobj\n", i + 1).as_bytes());
    }
    let n = objects.len() + 1;
    let xref_at = out.len();
    entries.push((1, xref_at as u32, 0));
    let mut data = Vec::new();
    for (kind, at, generation) in entries {
        data.push(kind);
        data.extend_from_slice(&at.to_be_bytes());
        data.extend_from_slice(&generation.to_be_bytes());
    }
    out.extend_from_slice(
        format!(
            "{n} 0 obj\n<< /Type /XRef /Size {} /Root 1 0 R /W [1 4 4] /Length {} >>\nstream\n",
            n + 1,
            data.len()
        )
        .as_bytes(),
    );
    out.extend_from_slice(&data);
    out.extend_from_slice(format!("\nendstream\nendobj\nstartxref\n{xref_at}\n%%EOF\n").as_bytes());
    out
}

#[test]
fn a_generation_past_the_update_field_is_never_lost() {
    let objects = [
        ("<< /Type /Catalog /Pages 2 0 R >>".to_string(), 0),
        ("<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(), 0),
        (
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Annots [5 70000 R] >>".into(),
            0,
        ),
        (stream(CONTENT), 0),
        (OLD_NOTE.into(), 70000),
    ];
    let pdf = Pdf::new(build_stream(&objects)).unwrap();
    let object = ObjectIdentifier::new(5, 70000);
    assert_eq!(annotations(&pdf.pages()[0])[0].object, object);
    let replace = Edit::Replace {
        page: 0,
        object,
        annotation: note("new"),
    };
    if let Some(saved) = saved_or_refused(&pdf, vec![replace]) {
        let found = annotations(&saved.pages()[0]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].annotation.contents, "new");
    }
}

#[test]
fn a_dangling_reference_never_gets_a_target() {
    // Page two's content is object 6, which the file never defines: new
    // objects must not become it.
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 5 0 R >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 6 0 R >>".into(),
        stream(CONTENT),
    ];
    let pdf = Pdf::new(build(&objects, None)).unwrap();
    let editable = hayro_edit::check(&pdf).unwrap();
    let edits = layer(vec![add(0, note("x"))]);
    let update = edits
        .write(&pdf, &editable, pdf.data().as_ref().len(), None)
        .unwrap();
    let saved = Pdf::new([pdf.data().as_ref(), &update.bytes].concat()).unwrap();
    assert_eq!(update.expected.verify(&pdf, &saved), Ok(()));
    assert_eq!(annotations(&saved.pages()[0]).len(), 1);
    assert!(saved.pages()[1].raw().get::<Dict<'_>>("Contents").is_none());
    assert!(
        saved
            .xref()
            .get::<Dict<'_>>(ObjectIdentifier::new(6, 0))
            .is_none()
    );
}

#[test]
fn an_appearance_the_renderer_collapses_is_refused() {
    // At x = 2^29 an f32 steps by 64, so a 20-point note's /BBox and /Rect
    // read as zero wide where the renderer parses them.
    let x = 536_870_912.0;
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [{x} 0 {} 200] >>",
            x + 200.0
        ),
    ];
    let pdf = Pdf::new(build(&objects, None)).unwrap();
    let mark = Annotation {
        rect: Rect::new(x + 10.0, 10.0, x + 30.0, 30.0),
        ..note("x")
    };
    assert_eq!(
        layer(vec![add(0, mark)]).apply(&pdf, None),
        Err(Error::Damaged)
    );
}

#[test]
fn a_reference_to_an_entry_that_leads_nowhere_is_refused() {
    // The table lists objects 1–10, but note 5's entry misses it, and its
    // appearance is object 11, which only the body has. Reading the note
    // has hayro rebuild the table and find both, so a new object 11 would
    // become its appearance.
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Annots [5 0 R] >>".into(),
        "<< >>".into(),
        "<< /Type /Annot /Subtype /Text /Rect [10 10 30 30] /AP << /N 11 0 R >> >>".into(),
    ];
    objects.extend((6..=10).map(|_| "<< >>".to_string()));
    objects.push(format!(
        "<< /Type /XObject /Subtype /Form /BBox [0 0 20 20] /Length {} >>\nstream\n{CONTENT}\nendstream",
        CONTENT.len()
    ));
    let mut bytes = build(&objects, Some(11));
    // List only 1–10, with 5 at an offset that misses it.
    let table = bytes.windows(6).position(|w| w == b"\nxref\n").unwrap() + 1;
    let mut lines: Vec<String> = String::from_utf8_lossy(&bytes[table..])
        .lines()
        .map(str::to_string)
        .collect();
    lines[1] = "0 11".into();
    lines[2 + 5] = "0000000003 00000 n".into();
    lines.remove(2 + 11);
    bytes.truncate(table);
    bytes.extend_from_slice(lines.join("\r\n").as_bytes());
    bytes.extend_from_slice(b"\r\n");
    let pdf = Pdf::new(bytes).unwrap();
    assert_eq!(pdf.xref().locations().len(), 10);
    assert!(!pdf.xref().is_repaired());
    assert_eq!(hayro_edit::check(&pdf).err(), Some(Error::Damaged));
    assert_eq!(
        layer(vec![add(0, note("x"))]).apply(&pdf, None),
        Err(Error::Damaged)
    );
}
