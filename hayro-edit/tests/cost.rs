//! What a verified update costs on a 1,000-page file. Run with
//! `cargo test --release -p hayro-edit --test cost -- --ignored --nocapture`.

use hayro_edit::{Annotation, Edit, Kind, Layer};
use hayro_syntax::Pdf;
use kurbo::Point;
use std::time::Instant;

/// `pages` pages, each with a content stream and two highlights.
fn build(pages: usize) -> Vec<u8> {
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        String::new(),
    ];
    let mut kids = Vec::new();
    for _ in 0..pages {
        let n = objects.len() + 1;
        kids.push(format!("{n} 0 R"));
        let content =
            "BT /F1 12 Tf 72 720 Td (Some text on the page) Tj ET 0 0 0 rg 20 90 160 20 re f";
        objects.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents {} 0 R /Resources << /Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >> >> /Annots [{} 0 R {} 0 R] >>",
            n + 1,
            n + 2,
            n + 3
        ));
        objects.push(format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        ));
        for _ in 0..2 {
            objects.push(format!("<< /Type /Annot /Subtype /Highlight /Rect [70 700 200 730] /P {n} 0 R /C [1 1 0] /F 4 /QuadPoints [70 730 200 730 70 700 200 700] >>"));
        }
    }
    objects[1] = format!(
        "<< /Type /Pages /Kids [{}] /Count {pages} >>",
        kids.join(" ")
    );

    let mut out = b"%PDF-1.7\n".to_vec();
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
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_at}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    out
}

fn time<T>(label: &str, runs: u32, mut f: impl FnMut() -> T) -> T {
    let mut out = f();
    let start = Instant::now();
    for _ in 0..runs {
        out = f();
    }
    let each = start.elapsed() / runs;
    println!("{label}: {each:?}");
    out
}

#[test]
#[ignore]
fn thousand_pages() {
    let bytes = build(1000);
    println!("file: {} KB", bytes.len() / 1024);
    let pdf = time("open", 20, || Pdf::new(bytes.clone()).unwrap());
    assert_eq!(pdf.pages().len(), 1000);
    let stroke = Annotation {
        ink: vec![
            (0..64)
                .map(|i| Point::new(100.0 + f64::from(i), 400.0 + f64::from(i % 7)))
                .collect(),
        ],
        width: 2.0,
        ..Annotation::new(Kind::Ink, [0.0, 0.0, 1.0])
    };
    let one = Layer {
        edits: vec![Edit::Add {
            page: 500,
            annotation: stroke.clone(),
        }],
    };
    let len = bytes.len();
    let editable = time("check", 5, || hayro_edit::check(&pdf).unwrap());
    let written = |layer: &Layer| {
        let update = layer.write(&pdf, &editable, len, None).unwrap();
        let saved = Pdf::new([bytes.as_slice(), &update.bytes].concat()).unwrap();
        update.expected.verify(&pdf, &saved).unwrap();
    };
    time("write and verify, one stroke", 20, || written(&one));
    let ten = Layer {
        edits: (0..10)
            .map(|i| Edit::Add {
                page: 100 * i,
                annotation: stroke.clone(),
            })
            .collect(),
    };
    time("write and verify, ten pages", 20, || written(&ten));
    time("update (scans the file), one stroke", 20, || {
        one.update(&pdf, len, None).unwrap()
    });
}
