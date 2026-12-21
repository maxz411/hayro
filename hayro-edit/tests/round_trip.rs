//! Round trips: build small PDFs, apply layers, read them back.

use hayro::hayro_interpret::InterpreterSettings;
use hayro::{RenderCache, RenderSettings, render};
use hayro_edit::{Annotation, Edit, Error, Found, Kind, Layer, annotations};
use hayro_syntax::Pdf;
use hayro_syntax::object::{Array, Dict, Name, ObjectIdentifier};
use kurbo::{Point, Rect};

#[derive(Clone, Copy, Debug)]
enum Annots {
    Absent,
    Direct,
    Indirect,
}

const EXISTING: ObjectIdentifier = ObjectIdentifier {
    obj_number: 6,
    gen_number: 0,
};

/// A 200 × 200 page with a black bar from (20, 90) to (180, 110) and, unless
/// `annots` is `Absent`, a red highlight by "Ada" with a pop-up.
fn base(xref_stream: bool, annots: Annots) -> Vec<u8> {
    let content = b"0 0 0 rg 20 90 160 20 re f";
    let annots_entry = match annots {
        Annots::Absent => "",
        Annots::Direct => " /Annots [6 0 R 7 0 R]",
        Annots::Indirect => " /Annots 8 0 R",
    };
    let objects: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R /Resources << >>{annots_entry} >>"
        )
        .into_bytes(),
        [
            format!("<< /Length {} >>\nstream\n", content.len()).as_bytes(),
            content,
            b"\nendstream",
        ]
        .concat(),
        b"<< /Producer (test) >>".to_vec(),
        b"<< /Type /Annot /Subtype /Highlight /Rect [20 120 100 140] /P 3 0 R /C [1 0 0] /T (Ada) /F 4 /QuadPoints [20 140 100 140 20 120 100 120] /Popup 7 0 R >>".to_vec(),
        b"<< /Type /Annot /Subtype /Popup /Rect [100 100 200 140] /Parent 6 0 R >>".to_vec(),
        b"[6 0 R 7 0 R]".to_vec(),
    ];

    let mut out = b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n".to_vec();
    let mut offsets = Vec::new();
    for (i, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
        out.extend_from_slice(body);
        out.extend_from_slice(b"\nendobj\n");
    }
    let xref_at = out.len();
    let trailer = "/Root 1 0 R /Info 5 0 R /ID [<00112233445566778899AABBCCDDEEFF> <00112233445566778899AABBCCDDEEFF>]";
    if xref_stream {
        let n = objects.len() + 1;
        let mut data = vec![0_u8, 0, 0, 0, 0, 0xff, 0xff];
        for at in offsets.iter().chain([&xref_at]) {
            data.push(1);
            data.extend_from_slice(&(*at as u32).to_be_bytes());
            data.extend_from_slice(&[0, 0]);
        }
        out.extend_from_slice(
            format!(
                "{n} 0 obj\n<< /Type /XRef /Size {} {trailer} /W [1 4 2] /Length {} >>\nstream\n",
                n + 1,
                data.len()
            )
            .as_bytes(),
        );
        out.extend_from_slice(&data);
        out.extend_from_slice(b"\nendstream\nendobj\n");
    } else {
        out.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f\r\n", objects.len() + 1).as_bytes(),
        );
        for at in &offsets {
            out.extend_from_slice(format!("{at:010} 00000 n\r\n").as_bytes());
        }
        out.extend_from_slice(
            format!("trailer\n<< /Size {} {trailer} >>\n", objects.len() + 1).as_bytes(),
        );
    }
    out.extend_from_slice(format!("startxref\n{xref_at}\n%%EOF\n").as_bytes());
    out
}

fn pt(x: f64, y: f64) -> Point {
    Point::new(x, y)
}

fn samples() -> Vec<Annotation> {
    let highlight = Annotation {
        quads: vec![[
            pt(30.0, 115.0),
            pt(90.0, 115.0),
            pt(30.0, 85.0),
            pt(90.0, 85.0),
        ]],
        name: Some("h1".into()),
        ..Annotation::new(Kind::Highlight, [1.0, 0.75, 0.0])
    };
    let underline = Annotation {
        quads: vec![[
            pt(110.0, 60.0),
            pt(170.0, 60.0),
            pt(110.0, 40.0),
            pt(170.0, 40.0),
        ]],
        contents: "a comment".into(),
        name: Some("u1".into()),
        ..Annotation::new(Kind::Underline, [0.0, 0.0, 1.0])
    };
    let ink = Annotation {
        ink: vec![
            vec![pt(20.0, 20.0), pt(40.0, 30.0), pt(60.0, 20.0)],
            vec![pt(80.0, 20.0)],
        ],
        width: 3.0,
        name: Some("i1".into()),
        ..Annotation::new(Kind::Ink, [0.0, 0.5, 0.0])
    };
    let text = Annotation {
        rect: Rect::new(150.0, 160.0, 170.0, 180.0),
        contents: "Café (note)".into(),
        name: Some("t1".into()),
        ..Annotation::new(Kind::Text, [1.0, 0.8125, 0.0])
    };
    vec![highlight, underline, ink, text]
}

fn add_all(page: usize) -> Layer {
    Layer {
        edits: samples()
            .into_iter()
            .map(|annotation| Edit::Add { page, annotation })
            .collect(),
    }
}

/// The page's raw `/Annots` entries, resolved to object identifiers.
fn annots_ids(pdf: &Pdf) -> Vec<ObjectIdentifier> {
    let page = &pdf.pages()[0];
    page.raw()
        .get::<Array<'_>>("Annots")
        .map(|a| {
            a.raw_iter()
                .filter_map(|o| o.as_obj_ref().map(Into::into))
                .collect()
        })
        .unwrap_or_default()
}

fn found(pdf: &Pdf) -> Vec<Found> {
    annotations(&pdf.pages()[0])
}

#[test]
fn add_round_trips_in_every_layout() {
    for xref_stream in [false, true] {
        for layout in [Annots::Absent, Annots::Direct, Annots::Indirect] {
            let what = format!("xref stream {xref_stream}, {layout:?}");
            let pdf = Pdf::new(base(xref_stream, layout)).unwrap();
            let before = found(&pdf).len();
            let saved = add_all(0).apply(&pdf, Some(1_766_188_800)).unwrap();
            check_xref_offsets(&saved);

            let reopened = Pdf::new(saved).unwrap();
            let all = found(&reopened);
            assert_eq!(all.len(), before + 4, "{what}");
            for (got, want) in all[before..].iter().zip(samples()) {
                let mut want = want;
                if want.kind != Kind::Text {
                    want.rect = got.annotation.rect;
                }
                assert_eq!(got.annotation, want, "{what}");
                assert!(got.has_appearance, "{what}");
            }
            // The note's pop-up sits in /Annots too.
            assert_eq!(
                annots_ids(&reopened).len(),
                if before == 0 { 5 } else { 7 },
                "{what}"
            );
            // The base is untouched; its xref stays reachable through /Prev.
            let text = reopened
                .xref()
                .get::<Dict<'_>>(all.last().unwrap().object)
                .unwrap();
            let popup = text.get::<Dict<'_>>("Popup").unwrap();
            assert_eq!(popup.get::<Name<'_>>("Subtype").unwrap().as_str(), "Popup");
            assert_eq!(
                text.get::<hayro_syntax::object::String<'_>>("M")
                    .unwrap()
                    .as_bytes(),
                b"D:20251220000000Z"
            );
        }
    }
}

#[test]
fn derived_rects_cover_the_geometry() {
    let pdf = Pdf::new(base(false, Annots::Absent)).unwrap();
    let reopened = Pdf::new(add_all(0).apply(&pdf, None).unwrap()).unwrap();
    let all = found(&reopened);
    assert_eq!(all[0].annotation.rect, Rect::new(30.0, 85.0, 90.0, 115.0));
    assert!(all[2].annotation.rect.contains(pt(20.0, 20.0)));
    assert!(all[2].annotation.rect.contains(pt(80.0, 20.0)));
}

#[test]
fn replace_keeps_foreign_entries() {
    for layout in [Annots::Direct, Annots::Indirect] {
        let pdf = Pdf::new(base(true, layout)).unwrap();
        let existing = &found(&pdf)[0];
        assert_eq!(existing.object, EXISTING);
        assert_eq!(existing.annotation.color, [1.0, 0.0, 0.0]);
        assert!(!existing.has_appearance);

        let mut changed = existing.annotation.clone();
        changed.kind = Kind::StrikeOut;
        changed.color = [0.0, 0.5, 0.0];
        let layer = Layer {
            edits: vec![Edit::Replace {
                page: 0,
                object: EXISTING,
                annotation: changed.clone(),
            }],
        };
        let reopened = Pdf::new(layer.apply(&pdf, Some(0)).unwrap()).unwrap();
        let all = found(&reopened);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].object, EXISTING);
        // The rect follows the strokes; a missing /NM stays missing.
        changed.rect = all[0].annotation.rect;
        assert_eq!(changed.name, None);
        assert_eq!(all[0].annotation, changed);
        assert!(all[0].has_appearance);

        let dict = reopened.xref().get::<Dict<'_>>(EXISTING).unwrap();
        let author = dict.get::<hayro_syntax::object::String<'_>>("T").unwrap();
        assert_eq!(author.as_bytes(), b"Ada");
        assert_eq!(
            dict.get_ref("Popup").map(ObjectIdentifier::from),
            Some(ObjectIdentifier::new(7, 0))
        );
        assert_eq!(annots_ids(&reopened).len(), 2);
    }
}

#[test]
fn remove_drops_the_popup() {
    for layout in [Annots::Direct, Annots::Indirect] {
        let pdf = Pdf::new(base(false, layout)).unwrap();
        let layer = Layer {
            edits: vec![Edit::Remove {
                page: 0,
                object: EXISTING,
            }],
        };
        let reopened = Pdf::new(layer.apply(&pdf, None).unwrap()).unwrap();
        assert!(found(&reopened).is_empty());
        assert!(annots_ids(&reopened).is_empty());
    }
}

#[test]
fn update_after_junk_still_opens() {
    let base_bytes = base(false, Annots::Indirect);
    let pdf = Pdf::new(base_bytes.clone()).unwrap();
    let junk = b"% unrelated bytes the caller keeps\n";
    let offset = base_bytes.len() + junk.len();
    let update = add_all(0).update(&pdf, offset, None).unwrap();
    let saved = [&base_bytes[..], junk, &update].concat();
    check_xref_offsets(&saved);
    assert_eq!(found(&Pdf::new(saved).unwrap()).len(), 5);
}

#[test]
fn errors() {
    let pdf = Pdf::new(base(false, Annots::Direct)).unwrap();
    assert!(hayro_edit::check(&pdf).is_ok());
    assert_eq!(Layer::default().update(&pdf, 0, None), Ok(Vec::new()));
    let out_of_range = Layer {
        edits: vec![Edit::Remove {
            page: 3,
            object: EXISTING,
        }],
    };
    assert_eq!(
        out_of_range.apply(&pdf, None),
        Err(Error::PageOutOfRange(3))
    );
    let not_on_page = Layer {
        edits: vec![Edit::Remove {
            page: 0,
            object: ObjectIdentifier::new(4, 0),
        }],
    };
    assert!(matches!(
        not_on_page.apply(&pdf, None),
        Err(Error::NotOnPage { .. })
    ));
    assert_eq!(
        add_all(0).update(&pdf, 10, None),
        Err(Error::OffsetInsideBase)
    );

    // Without its trailer, hayro opens the file only by repair.
    let mut damaged = base(false, Annots::Direct);
    let at = damaged.windows(7).position(|w| w == b"trailer").unwrap();
    damaged.truncate(at);
    let pdf = Pdf::new(damaged).unwrap();
    assert_eq!(hayro_edit::check(&pdf), Err(Error::Damaged));
    assert_eq!(add_all(0).apply(&pdf, None), Err(Error::Damaged));
}

/// RGBA of the pixel whose bottom-left corner is (x, y) in default user space.
fn pixel(pdf: &Pdf, x: u16, y: u16) -> [u8; 4] {
    let pixmap = render(
        &pdf.pages()[0],
        &RenderCache::new(),
        &InterpreterSettings::default(),
        &RenderSettings::default(),
        &hayro::PixmapSettings {
            bg_color: hayro::vello_cpu::color::palette::css::WHITE,
            ..Default::default()
        },
    );
    let p = pixmap.data()[usize::from(199 - y) * 200 + usize::from(x)];
    [p.r, p.g, p.b, p.a]
}

#[test]
fn highlight_multiplies_and_underline_draws() {
    let pdf = Pdf::new(base(false, Annots::Absent)).unwrap();
    let saved = Pdf::new(add_all(0).apply(&pdf, None).unwrap()).unwrap();
    // On the black bar the highlight multiplies to black.
    let [r, g, b, _] = pixel(&saved, 60, 100);
    assert!(r < 40 && g < 40 && b < 40, "{r} {g} {b}");
    // Off the bar it shows the lightened tint: 0.4 + 0.6 · (1, 0.75, 0).
    let [r, g, b, _] = pixel(&saved, 60, 112);
    assert!(
        r > 245 && (210..=224).contains(&g) && (95..=110).contains(&b),
        "{r} {g} {b}"
    );
    // The underline runs 0.84 of the way down its quad: y = 60 - 0.84 · 20.
    let [r, g, b, _] = pixel(&saved, 140, 43);
    assert!(r < 50 && g < 50 && b > 220, "{r} {g} {b}");
    let [r, g, b, _] = pixel(&saved, 140, 50);
    assert!(r > 240 && g > 240 && b > 240, "{r} {g} {b}");
}

/// Every object a classic xref table in the file's last section points at
/// starts with its `n g obj` header.
fn check_xref_offsets(file: &[u8]) {
    let start = file.windows(9).rposition(|w| w == b"startxref").unwrap();
    let digits: String = file[start + 9..]
        .iter()
        .map(|&b| b as char)
        .skip_while(|c| c.is_whitespace())
        .take_while(char::is_ascii_digit)
        .collect();
    let xref_at: usize = digits.parse().unwrap();
    if !file[xref_at..].starts_with(b"xref") {
        // A cross-reference stream: check that its object is where it says.
        assert!(file[xref_at..].iter().take(12).any(|&b| b == b'o'));
        return;
    }
    let table = std::str::from_utf8(&file[xref_at..]).unwrap();
    let mut lines = table.lines().skip(1);
    while let Some(line) = lines.next() {
        if line.starts_with("trailer") {
            break;
        }
        let mut parts = line.split_whitespace();
        let first: u32 = parts.next().unwrap().parse().unwrap();
        let count: u32 = parts.next().unwrap().parse().unwrap();
        for n in first..first + count {
            let entry = lines.next().unwrap();
            let at: usize = entry[..10].parse().unwrap();
            let header = format!("{n} {} obj", entry[11..16].parse::<u32>().unwrap());
            assert!(
                file[at..].starts_with(header.as_bytes()),
                "{header} at {at}"
            );
        }
    }
}

#[test]
fn markup_without_quads_reads_one_from_its_rect() {
    let quads = b" /QuadPoints [20 140 100 140 20 120 100 120]";
    let mut bytes = base(false, Annots::Direct);
    let at = bytes.windows(quads.len()).position(|w| w == quads).unwrap();
    // Blank it in place so the cross-reference offsets still hold.
    bytes[at..at + quads.len()].fill(b' ');
    let found = found(&Pdf::new(bytes).unwrap());
    assert_eq!(
        found[0].annotation.quads,
        [[pt(20., 140.), pt(100., 140.), pt(20., 120.), pt(100., 120.)]]
    );
}

#[test]
fn written_updates_verify_against_the_pdfs_the_caller_opened() {
    let pdf = Pdf::new(base(true, Annots::Indirect)).unwrap();
    let len = pdf.data().as_ref().len();
    let editable = hayro_edit::check(&pdf).unwrap();
    let update = add_all(0).write(&pdf, &editable, len, None).unwrap();
    let saved = Pdf::new([pdf.data().as_ref(), &update.bytes].concat()).unwrap();
    assert_eq!(update.expected.verify(&pdf, &saved), Ok(()));
    // The base without the update doesn't read as the edits.
    assert_eq!(update.expected.verify(&pdf, &pdf), Err(Error::Damaged));
    // Nor does a file that doesn't start with the base.
    let other = Pdf::new(base(true, Annots::Direct)).unwrap();
    let wrong = Pdf::new([other.data().as_ref(), &update.bytes].concat()).unwrap();
    assert_eq!(update.expected.verify(&pdf, &wrong), Err(Error::Damaged));
}

#[test]
fn incremental_open_matches_full_open_in_every_layout_and_edit_kind() {
    for xref_stream in [false, true] {
        for layout in [Annots::Absent, Annots::Direct, Annots::Indirect] {
            let pdf = Pdf::new(base(xref_stream, layout)).unwrap();
            let editable = hayro_edit::check(&pdf).unwrap();
            let offset = pdf.data().as_ref().len() + 64;
            let update = add_all(0).write(&pdf, &editable, offset, None).unwrap();

            let incremental = Pdf::with_update(&pdf, update.bytes.clone(), offset).unwrap();
            // Took the fast overlay path without copying base data.
            assert_eq!(
                incremental.data().as_ref().as_ptr(),
                pdf.data().as_ref().as_ptr()
            );
            assert!(
                incremental
                    .xref()
                    .overlay_rewritten_base_objects(pdf.xref(), pdf.data().as_ref().len())
                    .is_some()
            );

            let mut combined = pdf.data().as_ref().to_vec();
            combined.resize(offset, b' ');
            combined.extend_from_slice(&update.bytes);
            let full = Pdf::new(combined).unwrap();

            assert_eq!(
                update.expected.verify(&pdf, &incremental),
                update.expected.verify(&pdf, &full)
            );
            assert_eq!(update.expected.verify(&pdf, &incremental), Ok(()));
            assert_eq!(found(&incremental), found(&full));

            // Also verify Replace and Remove edits when the base has an existing annotation.
            if !matches!(layout, Annots::Absent) {
                let existing = found(&pdf)[0].object;
                let mut replacement = Annotation::new(Kind::Highlight, [0.2, 0.8, 0.3]);
                replacement.quads =
                    vec![[pt(10., 100.), pt(80., 100.), pt(10., 80.), pt(80., 80.)]];
                for layer in [
                    Layer {
                        edits: vec![Edit::Replace {
                            page: 0,
                            object: existing,
                            annotation: replacement,
                        }],
                    },
                    Layer {
                        edits: vec![Edit::Remove {
                            page: 0,
                            object: existing,
                        }],
                    },
                ] {
                    let upd = layer.write(&pdf, &editable, offset, None).unwrap();
                    let inc = Pdf::with_update(&pdf, upd.bytes.clone(), offset).unwrap();
                    let mut comb = pdf.data().as_ref().to_vec();
                    comb.resize(offset, b' ');
                    comb.extend_from_slice(&upd.bytes);
                    let full = Pdf::new(comb).unwrap();
                    assert_eq!(
                        upd.expected.verify(&pdf, &inc),
                        upd.expected.verify(&pdf, &full)
                    );
                    assert_eq!(upd.expected.verify(&pdf, &inc), Ok(()));
                    assert_eq!(found(&inc), found(&full));
                }
            }
        }
    }
}

#[test]
fn incremental_open_matches_full_open_on_encrypted_pdf() {
    let data = std::fs::read("../tests/pdfs/custom/catalog-in-objstm-aes.pdf").unwrap();
    let pdf = Pdf::new(data).unwrap();
    let editable = hayro_edit::check(&pdf).unwrap();
    let offset = pdf.data().as_ref().len() + 16;
    let update = add_all(0).write(&pdf, &editable, offset, None).unwrap();

    let inc = Pdf::with_update(&pdf, update.bytes.clone(), offset).unwrap();
    assert!(
        inc.xref()
            .overlay_rewritten_base_objects(pdf.xref(), pdf.data().as_ref().len())
            .is_some()
    );

    let mut comb = pdf.data().as_ref().to_vec();
    comb.resize(offset, b' ');
    comb.extend_from_slice(&update.bytes);
    let full = match pdf.encryption() {
        Some(enc) => Pdf::new_with_encryption(comb, &enc).unwrap(),
        None => Pdf::new(comb).unwrap(),
    };

    assert_eq!(
        update.expected.verify(&pdf, &inc),
        update.expected.verify(&pdf, &full)
    );
    assert_eq!(update.expected.verify(&pdf, &inc), Ok(()));
    assert_eq!(found(&inc), found(&full));
}

#[test]
fn overlay_is_refused_as_edit_base() {
    let data = base(false, Annots::Absent);
    let base = Pdf::new(data).unwrap();
    let editable = hayro_edit::check(&base).unwrap();
    let offset = base.data().as_ref().len();
    let upd = add_all(0).write(&base, &editable, offset, None).unwrap();
    let overlay = Pdf::with_update(&base, upd.bytes, offset).unwrap();
    assert!(
        overlay
            .xref()
            .overlay_rewritten_base_objects(base.xref(), base.data().as_ref().len())
            .is_some()
    );

    assert_eq!(hayro_edit::check(&overlay), Err(Error::OverlayBase));
    assert_eq!(
        add_all(0).write(&overlay, &editable, offset, None).err(),
        Some(Error::OverlayBase)
    );
    assert_eq!(
        add_all(0).update(&overlay, offset, None),
        Err(Error::OverlayBase)
    );
    assert_eq!(add_all(0).apply(&overlay, None), Err(Error::OverlayBase));
    assert_eq!(
        Layer::default().apply(&overlay, None),
        Err(Error::OverlayBase)
    );
    assert_eq!(
        upd.expected.verify(&overlay, &overlay),
        Err(Error::OverlayBase)
    );
}

#[test]
fn base_repair_does_not_fail_verify_on_overlay() {
    // Build a PDF with an unreferenced object whose xref offset is stale.
    let objects: [&[u8]; 6] = [
        b"<< /Type /Catalog /Pages 2 0 R >>",
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 200 200] >>",
        b"<< /Type /Page /Parent 2 0 R /Contents 4 0 R >>",
        b"<< /Length 12 >>\nstream\n0 0 10 10 re\nendstream",
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
        b"<< /Extra 99 >>",
    ];
    let mut bytes = b"%PDF-1.7\n".to_vec();
    let mut offsets = Vec::new();
    for (i, obj) in objects.iter().enumerate() {
        offsets.push(bytes.len());
        bytes.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
        bytes.extend_from_slice(obj);
        bytes.extend_from_slice(b"\nendobj\n");
    }
    let stale_off = offsets[5] + 4;
    let xref_pos = bytes.len();
    bytes.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
    );
    for (i, off) in offsets.into_iter().enumerate() {
        let written = if i == 5 { stale_off } else { off };
        bytes.extend_from_slice(format!("{written:010} 00000 n \n").as_bytes());
    }
    bytes.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );

    let base = Pdf::new(bytes.clone()).unwrap();
    let editable = hayro_edit::check(&base).unwrap();
    let offset = bytes.len();
    let upd = add_all(0).write(&base, &editable, offset, None).unwrap();
    let overlay = Pdf::with_update(&base, upd.bytes.clone(), offset).unwrap();

    let mut comb = bytes;
    comb.extend_from_slice(&upd.bytes);
    let full = Pdf::new(comb).unwrap();

    // Trigger lazy repair on `base` by reading the stale object.
    assert!(
        base.xref()
            .get::<Dict<'_>>(ObjectIdentifier::new(6, 0))
            .is_some()
    );
    assert!(base.xref().is_repaired());

    // `full` passes verify against `base`; `overlay` must agree.
    assert_eq!(upd.expected.verify(&base, &full), Ok(()));
    assert_eq!(upd.expected.verify(&base, &overlay), Ok(()));
}
