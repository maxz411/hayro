use crate::harness::assets::FALLBACK_FONTS;
use crate::harness::runner::{Outcome, Test};
use crate::harness::snapshot::{Suite, check};
use crate::{interpreter_settings, load_pdf, render_pdf, try_load_pdf};
use hayro::RenderSettings;
use hayro::hayro_interpret::RenderContent;
use hayro_syntax::object::dict::keys::{DECODE_PARMS, FILTER, GROUP};
use hayro_syntax::object::{Dict, Stream};
use hayro_syntax::{Filter, Pdf};
use hayro_write::ExtractionQuery;
use pdf_writer::Ref;

#[derive(Clone, Copy)]
enum Kind {
    Page,
    XObject,
}

type WriteTest = (
    &'static str,
    &'static str,
    &'static str,
    &'static [usize],
    Kind,
);

const TESTS: &[WriteTest] = &[
    (
        "write_page_basic_1",
        "write_page_basic_1",
        "pdfs/custom/clip_path_evenodd.pdf",
        &[0],
        Kind::Page,
    ),
    (
        "write_page_basic_2",
        "write_page_basic_2",
        "pdfs/custom/integration_coat_of_arms.pdf",
        &[0],
        Kind::Page,
    ),
    (
        "write_page_basic_with_xobject",
        "write_page_basic_with_xobject",
        "pdfs/custom/xobject_1.pdf",
        &[0],
        Kind::Page,
    ),
    (
        "write_page_basic_with_text",
        "write_page_basic_with_text",
        "pdfs/custom/pdftc_900k_0156_page_2.pdf",
        &[0],
        Kind::Page,
    ),
    (
        "write_page_with_shading",
        "write_page_shading",
        "downloads/pdfbox/1915_17.pdf",
        &[0],
        Kind::Page,
    ),
    (
        "write_page_duplicated_page",
        "write_page_duplicated_page",
        "pdfs/custom/integration_diagram.pdf",
        &[0, 0],
        Kind::Page,
    ),
    (
        "write_page_mediabox_1",
        "write_page_mediabox_1",
        "pdfs/custom/page_media_box_bottom_left.pdf",
        &[0],
        Kind::Page,
    ),
    (
        "write_page_rotation",
        "write_page_rotation",
        "pdfs/custom/page_rotation_270.pdf",
        &[0],
        Kind::Page,
    ),
    (
        "write_page_multiple_pages_1",
        "write_page_multiple_pages_1",
        "downloads/pdfbox/1772.pdf",
        &[0, 2, 1, 6, 8, 0],
        Kind::Page,
    ),
    (
        "write_page_multiple_pages_2",
        "write_page_multiple_pages_2",
        "downloads/pdfbox/2191.pdf",
        &[0, 1, 7],
        Kind::Page,
    ),
    (
        "write_page_missing_ref",
        "write_page_missing_ref",
        "downloads/pdfbox/5992_1.pdf",
        &[0],
        Kind::Page,
    ),
    (
        "write_page_with_inherited_resources_1",
        "write_page_with_inherited_resource",
        "downloads/pdfbox/5910.pdf",
        &[0],
        Kind::Page,
    ),
    (
        "write_page_with_inherited_resources_2",
        "write_page_with_inherited_resources_2",
        "downloads/pdfjs/issue17065.pdf",
        &[0],
        Kind::Page,
    ),
    (
        "write_page_with_encryption_1",
        "write_page_with_encryption_1",
        "downloads/custom/issue10_1.pdf",
        &[0],
        Kind::Page,
    ),
    (
        "write_page_with_properties",
        "write_page_with_properties",
        "downloads/pdfbox/3754.pdf",
        &[0],
        Kind::Page,
    ),
    (
        "write_xobject_basic_1",
        "write_xobject_basic_1",
        "pdfs/custom/clip_path_evenodd.pdf",
        &[0],
        Kind::XObject,
    ),
    (
        "write_xobject_basic_2",
        "write_xobject_basic_2",
        "pdfs/custom/integration_coat_of_arms.pdf",
        &[0],
        Kind::XObject,
    ),
    (
        "write_xobject_mediabox_1",
        "write_xobject_mediabox_1",
        "pdfs/custom/page_media_box_bottom_left.pdf",
        &[0],
        Kind::XObject,
    ),
    (
        "write_xobject_mediabox_2",
        "write_xobject_mediabox_2",
        "pdfs/custom/page_media_box_top_left.pdf",
        &[0],
        Kind::XObject,
    ),
    (
        "write_xobject_mediabox_3",
        "write_xobject_mediabox_3",
        "pdfs/custom/page_media_box_zoomed_out.pdf",
        &[0],
        Kind::XObject,
    ),
    (
        "write_xobject_rotation_none",
        "write_xobject_rotation_none",
        "pdfs/custom/page_rotation_none.pdf",
        &[0],
        Kind::XObject,
    ),
    (
        "write_xobject_rotation_90",
        "write_xobject_rotation_90",
        "pdfs/custom/page_rotation_90.pdf",
        &[0],
        Kind::XObject,
    ),
    (
        "write_xobject_rotation_180",
        "write_xobject_rotation_180",
        "pdfs/custom/page_rotation_180.pdf",
        &[0],
        Kind::XObject,
    ),
    (
        "write_xobject_rotation_270",
        "write_xobject_rotation_270",
        "pdfs/custom/page_rotation_270.pdf",
        &[0],
        Kind::XObject,
    ),
    (
        "write_xobject_rotation_and_cropbox",
        "write_xobject_rotation_and_cropbox",
        "downloads/pdfbox/1697.pdf",
        &[0],
        Kind::XObject,
    ),
    (
        "write_xobject_contents_array",
        "write_xobject_contents_array",
        "downloads/pdfbox/1084.pdf",
        &[0],
        Kind::XObject,
    ),
];

pub(crate) fn tests() -> Vec<Test> {
    let snapshots = TESTS.iter().map(|&(name, snapshot, file, pages, kind)| {
        let mut files = vec![file.to_string()];
        files.extend(FALLBACK_FONTS.map(String::from));

        Test::new(format!("write::{name}"), files, move || {
            let hayro_pdf = match try_load_pdf(file, "") {
                Ok(pdf) => pdf,
                Err(err) => return Outcome::Failed(err),
            };
            let buf = match kind {
                Kind::Page => hayro_write::extract_pages_to_pdf(&hayro_pdf, pages),
                Kind::XObject => hayro_write::extract_pages_as_xobject_to_pdf(&hayro_pdf, pages),
            };

            if crate::harness::args::args().store {
                let dir = crate::WORKSPACE_PATH.join("store");
                let _ = std::fs::create_dir_all(&dir);
                std::fs::write(dir.join(format!("{snapshot}.pdf")), &buf).unwrap();
            }

            let pdf = Pdf::new(buf).unwrap();
            let rendered = render_pdf(
                &pdf,
                snapshot,
                interpreter_settings(),
                &RenderSettings::default(),
                None,
            );
            check(Suite::Write, snapshot, rendered, 0)
        })
    });

    let units: [(&str, fn()); 6] = [
        (
            "write::dont_cache_page_references",
            dont_cache_page_references,
        ),
        (
            "write::write_xobject_does_not_synthesize_group",
            write_xobject_does_not_synthesize_group,
        ),
        (
            "write::write_xobject_preserves_page_group",
            write_xobject_preserves_page_group,
        ),
        ("write::write_null_objects", write_null_objects),
        (
            "write::write_without_crypt_filters",
            write_without_crypt_filters,
        ),
        ("write::pages_to_print", pages_to_print),
    ];

    snapshots
        .chain(units.map(|(name, run)| Test::unit(name, run)))
        .collect()
}

fn dont_cache_page_references() {
    let hayro_pdf = load_pdf("pdfs/custom/clip_path_evenodd.pdf");
    let mut next_ref = Ref::new(1);
    let extracted = hayro_write::extract(
        &hayro_pdf,
        Box::new(|| next_ref.bump()),
        hayro_write::ChunkSettings::default(),
        &[ExtractionQuery::new_page(0), ExtractionQuery::new_page(0)],
    )
    .unwrap();

    assert_ne!(
        extracted.root_refs[0].unwrap(),
        extracted.root_refs[1].unwrap()
    );
}

fn write_xobject_does_not_synthesize_group() {
    let hayro_pdf = load_pdf("pdfs/custom/clip_path_evenodd.pdf");
    let extracted = hayro_write::extract_pages_as_xobject_to_pdf(&hayro_pdf, &[0]);
    let rewritten = Pdf::new(extracted).unwrap();
    let page = &rewritten.pages()[0];
    let x_object = page.resources().x_objects.get::<Stream<'_>>("O1").unwrap();

    assert!(x_object.dict().get::<Dict<'_>>(GROUP).is_none());
}

fn write_xobject_preserves_page_group() {
    let hayro_pdf = load_pdf("pdfs/custom/shading_operator_2.pdf");
    let extracted = hayro_write::extract_pages_as_xobject_to_pdf(&hayro_pdf, &[0]);
    let rewritten = Pdf::new(extracted).unwrap();
    let page = &rewritten.pages()[0];
    let x_object = page.resources().x_objects.get::<Stream<'_>>("O1").unwrap();
    let group = x_object.dict().get::<Dict<'_>>(GROUP).unwrap();

    assert_eq!(
        group
            .get::<hayro_syntax::object::Name<'_>>("Type")
            .unwrap()
            .as_ref(),
        b"Group"
    );
    assert_eq!(
        group
            .get::<hayro_syntax::object::Name<'_>>("S")
            .unwrap()
            .as_ref(),
        b"Transparency"
    );
    assert_eq!(group.get::<bool>(b"I"), Some(true));
    assert_eq!(
        group
            .get::<hayro_syntax::object::Name<'_>>("CS")
            .unwrap()
            .as_ref(),
        b"DeviceRGB"
    );
}

fn write_null_objects() {
    let hayro_pdf = load_pdf("pdfs/other/issue188.pdf");
    let extracted = hayro_write::extract_pages_to_pdf(&hayro_pdf, &[0]);

    let reread = Pdf::new(extracted).unwrap();
    let dict = reread.pages()[0]
        .raw()
        .get::<hayro_syntax::object::Dict>("Resources")
        .unwrap()
        .get::<hayro_syntax::object::Dict>("Font")
        .unwrap();
    let data = dict.data();

    assert_eq!(data, b"<<\n      /F1 5 0 R\n      /F2 null\n    >>");
}

fn write_without_crypt_filters() {
    let hayro_pdf = load_pdf("pdfs/custom/encrypted_crypt_filter_streams.pdf");
    let extracted = hayro_write::extract_pages_to_pdf(&hayro_pdf, &[0]);
    let rewritten = Pdf::new(extracted).unwrap();
    let page = &rewritten.pages()[0];

    let flate = page.resources().x_objects.get::<Stream<'_>>("A").unwrap();
    assert_eq!(flate.filters().as_slice(), [Filter::FlateDecode]);
    assert_eq!(
        flate.decoded().unwrap().as_ref(),
        b"0.9 0.5 0 rg 30 25 60 60 re f"
    );

    let rc4 = page.resources().x_objects.get::<Stream<'_>>("B").unwrap();
    assert!(!rc4.dict().contains_key(FILTER));
    assert!(!rc4.dict().contains_key(DECODE_PARMS));
    assert_eq!(
        rc4.decoded().unwrap().as_ref(),
        b"0.6 0 0.6 rg 150 25 60 60 re f"
    );
}

fn pages_to_print() {
    let form = |look: &str| {
        format!(
            "<< /Type /XObject /Subtype /Form /BBox [0 0 200 300] /Length {} >>\nstream\n{look}\nendstream",
            look.len()
        )
    };
    let square = |flags: u32| {
        format!("<< /Subtype /Square /F {flags} /Rect [0 0 200 300] /AP << /N 9 0 R >> >>")
    };
    let layered = |look: &str| form(look).replacen(" >>", " /OC 11 0 R >>", 1);
    let source = document(&[
        "<< /Type /Catalog /Pages 2 0 R /OCProperties << /OCGs [11 0 R] /D << /OFF [11 0 R] >> >> /OutputIntents [<< /S /GTS_PDFA1 >>] /ViewerPreferences << /PrintScaling /None /HideMenubar true >> >>".into(),
        "<< /Type /Pages /Count 3 /Kids [3 0 R 4 0 R] /MediaBox [0 0 200 300] /Resources << /XObject << /X 8 0 R >> >> >>".into(),
        format!("<< /Type /Page /Parent 2 0 R /Contents 7 0 R /Annots [{} {}] >>", square(4 | 8 | 16), square(6)),
        "<< /Type /Pages /Parent 2 0 R /Count 2 /Kids [5 0 R 6 0 R] /Rotate 90 /Resources << /XObject << /X 10 0 R /Y 12 0 R >> >> >>".into(),
        "<< /Type /Page /Parent 4 0 R /Contents 7 0 R /MediaBox [0 0 200 200] >>".into(),
        format!("<< /Type /Page /Parent 4 0 R /Contents 7 0 R /Rotate 0 /Annots [{}] >>", square(0)),
        "<< /Length 11 >>\nstream\n/X Do /Y Do\nendstream".into(),
        form("1 0 0 rg 20 200 100 40 re f"),
        form("0 1 0 rg 60 60 40 40 re f"),
        form("0 0 1 rg 150 20 30 30 re f"),
        "<< /Type /OCG /Name (Hidden) >>".into(),
        layered("0 g 0 0 200 300 re f"),
    ]);
    let source = Pdf::new(source).unwrap();
    let drawn = |pdf: &Pdf| {
        let settings = RenderSettings::default();
        render_pdf(pdf, "print", interpreter_settings(), &settings, None)
    };
    let mut expected = drawn(&source);
    expected[2] = {
        let mut settings = interpreter_settings();
        settings.render_content = RenderContent::PAGE;
        render_pdf(&source, "print", settings, &RenderSettings::default(), None).remove(2)
    };

    for chosen in [&[0][..], &[1], &[2, 0], &[0, 1, 2]] {
        let printed = hayro_write::pages_to_print(&source, chosen).unwrap();
        let has = |look: &[u8]| memchr::memmem::find(&printed, look).is_some();
        assert_eq!(has(b"1 0 0 rg"), chosen.contains(&0));
        assert_eq!(has(b"0 0 1 rg"), chosen != [0]);
        assert_eq!(has(b"/F 28"), chosen.contains(&0));
        assert!(has(b"/GTS_PDFA1") && has(b"/PrintScaling /None") && !has(b"/HideMenubar"));

        let printed = drawn(&Pdf::new(printed).unwrap());
        assert_eq!(printed.len(), chosen.len());
        for (page, &index) in printed.iter().zip(chosen) {
            assert!(*page == expected[index], "page {index} of {chosen:?}");
        }
    }
    assert!(hayro_write::pages_to_print(&source, &[3]).is_err());
}

fn document(objects: &[String]) -> Vec<u8> {
    let mut data = b"%PDF-1.7\n".to_vec();
    let mut xref = format!("xref\n0 {}\n0000000000 65535 f\r\n", objects.len() + 1);
    for (index, object) in objects.iter().enumerate() {
        xref.push_str(&format!("{:010} 00000 n\r\n", data.len()));
        data.extend_from_slice(format!("{} 0 obj\n{object}\nendobj\n", index + 1).as_bytes());
    }
    let start = data.len();
    data.extend_from_slice(xref.as_bytes());
    let size = objects.len() + 1;
    data.extend_from_slice(
        format!("trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{start}\n%%EOF\n").as_bytes(),
    );
    data
}
