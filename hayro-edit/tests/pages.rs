//! Leaving only some pages of a file.

use hayro::hayro_interpret::InterpreterSettings;
use hayro::{PixmapSettings, RenderCache, RenderSettings, render};
use hayro_edit::{Error, with_pages};
use hayro_syntax::Pdf;

/// Three pages in nested nodes, which take their size, their turn and the
/// drawing they show from the nodes above them.
fn nested() -> Vec<u8> {
    let bar = "<< /Type /XObject /Subtype /Form /BBox [0 0 200 300] /Length 29 >>\nstream\n1 0 0 rg 20 200 100 40 re f  \nendstream";
    let dot = "<< /Type /XObject /Subtype /Form /BBox [0 0 200 300] /Length 29 >>\nstream\n0 0 1 rg 150 20 30 30 re f   \nendstream";
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>",
        "<< /Type /Pages /Count 3 /Kids [3 0 R 4 0 R] /MediaBox [0 0 200 300] /Resources << /XObject << /X 8 0 R >> >> >>",
        "<< /Type /Page /Parent 2 0 R /Contents 7 0 R >>",
        "<< /Type /Pages /Parent 2 0 R /Count 2 /Kids [5 0 R 6 0 R] /Rotate 90 /Resources << /XObject << /X 9 0 R >> >> >>",
        "<< /Type /Page /Parent 4 0 R /Contents 7 0 R /MediaBox [0 0 200 200] >>",
        "<< /Type /Page /Parent 4 0 R /Contents 7 0 R /Rotate 0 >>",
        "<< /Length 5 >>\nstream\n/X Do\nendstream",
        bar,
        dot,
    ];
    let mut out = b"%PDF-1.7\n".to_vec();
    let mut xref = format!("xref\n0 {}\n0000000000 65535 f\r\n", objects.len() + 1);
    for (i, body) in objects.iter().enumerate() {
        xref.push_str(&format!("{:010} 00000 n\r\n", out.len()));
        out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
    }
    let tail = format!(
        "{xref}trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
        objects.len() + 1,
        out.len()
    );
    out.extend_from_slice(tail.as_bytes());
    out
}

fn drawn(pdf: &Pdf) -> Vec<(u16, u16, Vec<u8>)> {
    let pages = pdf.pages();
    let drawn = pages.iter().map(|page| {
        let pixmap = render(
            page,
            &RenderCache::new(),
            &InterpreterSettings::default(),
            &RenderSettings::default(),
            &PixmapSettings::default(),
        );
        let pixels = pixmap.data_as_u8_slice().to_vec();
        (pixmap.width(), pixmap.height(), pixels)
    });
    drawn.collect()
}

#[test]
fn chosen_pages_look_as_they_did() {
    let pdf = Pdf::new(nested()).unwrap();
    let before = drawn(&pdf);
    assert_ne!(before[0], before[2]);
    for chosen in [&[0][..], &[1], &[2, 0], &[0, 1, 2]] {
        let only = Pdf::new(with_pages(&pdf, chosen).unwrap()).unwrap();
        let want: Vec<_> = chosen.iter().map(|&page| before[page].clone()).collect();
        assert!(drawn(&only) == want, "{chosen:?}");
    }
    for chosen in [&[3][..], &[1, 1]] {
        let error = with_pages(&pdf, chosen).unwrap_err();
        assert_eq!(error, Error::PageOutOfRange(chosen[0]));
    }
}
