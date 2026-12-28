//! Forms: build a small one, read it, fill it and read it back.

use hayro::hayro_interpret::InterpreterSettings;
use hayro::{PixmapSettings, RenderCache, RenderSettings, render};
use hayro_edit::{
    Align, Changes, Choice, Control, Edit, Error, Face, Field, Form, Layer, OFF, form,
};
use hayro_syntax::Pdf;
use hayro_syntax::object::{Array, Dict, ObjectIdentifier};
use std::sync::Arc;

fn id(number: u32) -> ObjectIdentifier {
    ObjectIdentifier::new(number, 0)
}

/// A PDF of the given objects, numbered from 1, the first its catalog.
fn pdf(objects: &[&str]) -> Vec<u8> {
    let mut out = b"%PDF-1.7\n".to_vec();
    let mut offsets = Vec::new();
    for (i, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
    }
    let xref = out.len();
    let size = objects.len() + 1;
    out.extend_from_slice(format!("xref\n0 {size}\n0000000000 65535 f\r\n").as_bytes());
    for at in &offsets {
        out.extend_from_slice(format!("{at:010} 00000 n\r\n").as_bytes());
    }
    out.extend_from_slice(
        format!("trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n").as_bytes(),
    );
    out
}

/// A page of 300 × 400 with a field of every kind.
fn order() -> Vec<u8> {
    let circle = "<< /Type /XObject /Subtype /Form /BBox [0 0 20 20] /Length 15 >>\nstream\n0 0 20 20 re f\nendstream";
    let empty =
        "<< /Type /XObject /Subtype /Form /BBox [0 0 20 20] /Length 0 >>\nstream\n\nendstream";
    pdf(&[
        "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [4 0 R 5 0 R 6 0 R 7 0 R 10 0 R 13 0 R 14 0 R 15 0 R] /DA (/Helv 0 Tf 0 0 1 rg) /DR << /Font << /Helv 16 0 R >> >> >> >>",
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 400] /Resources << >> /Annots [4 0 R 5 0 R 6 0 R 8 0 R 9 0 R 11 0 R 12 0 R 13 0 R 14 0 R 15 0 R] >>",
        "<< /Subtype /Widget /FT /Tx /T (name) /TU (Your name) /Ff 2 /Rect [20 360 120 380] /F 4 /V (Ada) /RV (<p>Ada</p>) /MK << /BG [1 1 0] /BC [0] >> >>",
        "<< /Subtype /Widget /FT /Tx /T (notes) /Ff 4096 /Rect [20 300 120 350] /F 4 /Q 1 >>",
        "<< /Subtype /Widget /FT /Tx /T (code) /Ff 16777216 /MaxLen 4 /Rect [140 360 220 380] /F 4 >>",
        "<< /FT /Btn /Ff 49152 /T (size) /V /Off /Kids [8 0 R 9 0 R] >>",
        "<< /Subtype /Widget /Parent 7 0 R /Rect [20 260 40 280] /F 4 /AS /Off /AP << /N << /S#20m 17 0 R /Off 18 0 R >> >> >>",
        "<< /Subtype /Widget /Parent 7 0 R /Rect [60 260 80 280] /F 4 /AS /Off /AP << /N << /L 17 0 R /Off 18 0 R >> >> >>",
        "<< /T (address) /Kids [11 0 R 12 0 R] >>",
        "<< /Subtype /Widget /Parent 10 0 R /FT /Btn /T (gift) /Rect [100 260 120 280] /F 4 >>",
        "<< /Subtype /Widget /Parent 10 0 R /FT /Ch /Ff 393216 /T (country) /Opt [[(ca) (Canada)] [(fr) (France)]] /Rect [140 260 220 280] /F 4 >>",
        "<< /Subtype /Widget /FT /Ch /Ff 2097152 /T (extras) /Opt [(Bow) (Card) (Ribbon)] /V (Card) /I [1] /Rect [20 180 120 240] /F 4 >>",
        "<< /Subtype /Widget /FT /Sig /T (sign) /Rect [140 180 220 240] /F 4 >>",
        "<< /Subtype /Widget /FT /Btn /Ff 65536 /T (reset) /Rect [20 140 60 160] /F 4 >>",
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>",
        circle,
        empty,
    ])
}

fn fill(field: u32, values: &[&str]) -> Edit {
    Edit::Fill {
        field: id(field),
        values: values.iter().map(|&v| v.into()).collect(),
        faces: Vec::new(),
    }
}

fn saved(base: &Pdf, edits: Vec<Edit>) -> Pdf {
    Pdf::new(Layer { edits }.apply(base, None).unwrap()).unwrap()
}

fn field<'a>(form: &'a Form, name: &str) -> &'a Field {
    form.fields.iter().find(|f| f.name == name).unwrap()
}

/// The rows a choice field names, `/I`.
fn rows(pdf: &Pdf, field: u32) -> Vec<u32> {
    let field = pdf.xref().get::<Dict<'_>>(id(field)).unwrap();
    let rows = field.get::<Array<'_>>("I");
    rows.iter().flat_map(|rows| rows.iter::<u32>()).collect()
}

/// How many pixels of the given rectangle, in user space, are neither white
/// nor `ground`.
fn ink(pdf: &Pdf, [x0, y0, x1, y1]: [usize; 4], ground: [u8; 3]) -> usize {
    let page = &pdf.pages()[0];
    let pixmap = render(
        page,
        &RenderCache::new(),
        &InterpreterSettings::default(),
        &RenderSettings::default(),
        &PixmapSettings::default(),
    );
    let (width, height) = (usize::from(pixmap.width()), usize::from(pixmap.height()));
    let rgba = pixmap.data_as_u8_slice();
    (height - y1..height - y0)
        .flat_map(|y| (x0..x1).map(move |x| (y * width + x) * 4))
        .filter(|&at| {
            rgba[at + 3] != 0 && rgba[at..at + 3] != ground && rgba[at..at + 3] != [255; 3]
        })
        .count()
}

#[test]
fn reads_every_kind() {
    let form = form(&Pdf::new(order()).unwrap());
    let names: Vec<_> = form.fields.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "name",
            "notes",
            "code",
            "size",
            "size",
            "address.gift",
            "address.country",
            "extras",
            "sign",
            "reset"
        ]
    );
    assert_eq!((form.signed, form.changes), (false, Changes::Any));

    let name = field(&form, "name");
    assert_eq!(name.label.as_deref(), Some("Your name"));
    assert_eq!(name.values, ["Ada"]);
    assert!(name.required && !name.read_only && !name.has_appearance);
    let Control::Text { align, .. } = field(&form, "notes").control else {
        panic!("not text");
    };
    assert_eq!(align, Align::Center);
    let sizes: Vec<_> = form.fields.iter().filter(|f| f.name == "size").collect();
    let states: Vec<_> = sizes.iter().map(|f| &f.control).collect();
    let radio = |on: &str| Control::Radio {
        on: on.into(),
        clears: false,
    };
    assert_eq!(states, [&radio("S m"), &radio("L")]);
    assert!(sizes.iter().all(|f| f.object == id(7) && f.values == [OFF]));
    assert_eq!(
        field(&form, "address.gift").control,
        Control::Check { on: "Yes".into() }
    );
    let Control::Choice {
        options, editable, ..
    } = &field(&form, "address.country").control
    else {
        panic!("not a choice");
    };
    assert!(editable);
    let canada = Choice {
        value: "ca".into(),
        label: "Canada".into(),
    };
    assert_eq!(options[0], canada);
}

#[test]
fn fills_every_kind() {
    let base = Pdf::new(order()).unwrap();
    let after = saved(
        &base,
        vec![
            fill(4, &["Zoé (B)"]),
            fill(5, &["One line that has to wrap\nand another"]),
            fill(6, &["12"]),
            fill(7, &["S m"]),
            fill(11, &["Yes"]),
            fill(12, &["fr"]),
            fill(13, &["Bow", "Ribbon"]),
        ],
    );
    let form = form(&after);
    let values: Vec<Vec<&str>> = form
        .fields
        .iter()
        .map(|f| f.values.iter().map(String::as_str).collect())
        .collect();
    assert_eq!(
        values,
        [
            vec!["Zoé (B)"],
            vec!["One line that has to wrap\nand another"],
            vec!["12"],
            vec!["S m"],
            vec![OFF],
            vec!["Yes"],
            vec!["fr"],
            vec!["Bow", "Ribbon"],
            vec![],
            vec![],
        ]
    );
    let raw = |number| after.xref().get::<Dict<'_>>(id(number)).unwrap();
    assert!(!raw(4).contains_key("RV"));
    assert_eq!(rows(&after, 13), [0, 2]);

    let yellow = [255, 255, 0];
    assert!(ink(&after, [22, 362, 118, 378], yellow) > 60);
    for place in [
        [20, 300, 120, 350],
        [140, 360, 180, 380],
        [20, 260, 40, 280],
        [100, 260, 120, 280],
        [140, 260, 220, 280],
    ] {
        assert!(ink(&after, place, [255; 3]) > 40, "{place:?}");
        assert_eq!(ink(&base, place, [255; 3]), 0, "{place:?}");
    }
    assert_eq!(ink(&after, [182, 360, 220, 380], [255; 3]), 0);

    // A filled form can be filled again, and cleared.
    let again = saved(
        &after,
        vec![fill(4, &[""]), fill(7, &["L"]), fill(11, &[OFF])],
    );
    assert_eq!(ink(&again, [22, 362, 118, 378], yellow), 0);
    assert_eq!(ink(&again, [20, 260, 40, 280], [255; 3]), 0);
    assert!(ink(&again, [60, 260, 80, 280], [255; 3]) > 40);
    assert_eq!(
        field(&hayro_edit::form(&again), "address.gift").values,
        [OFF]
    );
}

#[test]
fn text_the_fonts_lack_takes_a_face() {
    let base = Pdf::new(order()).unwrap();
    let data = include_bytes!("../../tests/assets/LiberationSans-Regular.ttf");
    let filled = |faces: Vec<Face>| {
        let edit = Edit::Fill {
            field: id(4),
            values: vec!["Привет".into()],
            faces,
        };
        Layer { edits: vec![edit] }.apply(&base, None).unwrap()
    };
    let face = Face {
        data: Arc::new(data),
        index: 0,
    };
    let (without, with) = (filled(Vec::new()), filled(vec![face]));
    // Six letters of the font, not all of it.
    assert!(with.len() - without.len() < data.len() / 4);
    let after = Pdf::new(with).unwrap();
    assert_eq!(field(&form(&after), "name").values, ["Привет"]);
    assert!(ink(&after, [22, 362, 118, 378], [255, 255, 0]) > 60);
}

#[test]
fn only_fields_with_a_value_are_filled() {
    let base = Pdf::new(order()).unwrap();
    for number in [3, 14, 15, 99] {
        let edits = vec![fill(number, &["x"])];
        assert_eq!(
            Layer { edits }.apply(&base, None),
            Err(Error::NotAField(id(number)))
        );
    }
}

#[test]
fn what_is_written_the_same_is_told_apart() {
    let towns = "/FT /Ch /Opt [[(s) (Springfield)] [(s) (Shelbyville)] (Ogdenville)]";
    let radio = |unison: u32, left: u32| {
        format!(
            "<< /Subtype /Widget /FT /Btn /Ff {} /T (radio{unison}) /Kids [] /Rect [{left} 20 {} 40] /F 4 >>",
            32768 + (unison << 25),
            left + 20,
        )
    };
    let button = |parent: u32, left: u32| {
        format!(
            "<< /Subtype /Widget /Parent {parent} 0 R /Rect [{left} 20 {} 40] /F 4 /AP << /N << /On 14 0 R >> >> >>",
            left + 20
        )
    };
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [4 0 R 5 0 R 6 0 R 7 0 R] >> >>".into(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 400] /Resources << >> /Annots [4 0 R 5 0 R 8 0 R 9 0 R 10 0 R 11 0 R 12 0 R 13 0 R 16 0 R 17 0 R 18 0 R] >>".into(),
        format!("<< /Subtype /Widget {towns} /T (list) /V (s) /I [1] /Rect [20 300 120 345] /F 4 >>"),
        format!("<< /Subtype /Widget {towns} /T (menu) /Ff 131072 /Rect [20 200 120 220] /F 4 >>"),
        radio(0, 0),
        radio(1, 0),
        button(6, 20),
        button(6, 50),
        button(7, 80),
        button(7, 110),
        "<< /Subtype /Widget /FT /Tx /Ff 8192 /T (secret) /Rect [20 100 120 120] /F 4 >>".into(),
        "<< /Subtype /Widget /FT /Tx /T (note) /Rect [20 60 120 80] /F 4 >>".into(),
        "<< /Type /XObject /Subtype /Form /BBox [0 0 20 20] /Length 15 >>\nstream\n0 0 20 20 re f\nendstream".into(),
        "<< /FT /Btn /Ff 32768 /T (bare) >>".into(),
        "<< /Subtype /Widget /Parent 15 0 R /Rect [140 20 160 40] /F 4 /AP << /N << /1 14 0 R >> >> >>".into(),
        "<< /Subtype /Widget /Parent 15 0 R /Rect [170 20 190 40] /F 4 >>".into(),
        "<< /Subtype /Widget /Parent 15 0 R /Rect [200 20 220 40] /F 4 >>".into(),
    ];
    let objects: Vec<String> = objects.into();
    let base = Pdf::new(pdf(&objects.iter().map(String::as_str).collect::<Vec<_>>())).unwrap();
    let before = form(&base);
    let Control::Choice { options, .. } = &field(&before, "list").control else {
        panic!("not a choice");
    };
    assert_ne!(options[0].value, options[1].value);
    assert_eq!(field(&before, "list").values, [options[1].value.as_str()]);
    let on = |name: &str| -> Vec<String> {
        let fields = before.fields.iter().filter(|f| f.name == name);
        fields
            .map(|f| match &f.control {
                Control::Radio { on, .. } => on.clone(),
                _ => panic!("not a radio button"),
            })
            .collect()
    };
    let (apart, unison) = (on("radio0"), on("radio1"));
    assert!(apart[0] != apart[1] && unison[0] == unison[1]);
    let bare = on("bare");
    assert_eq!(bare, ["1", "0", "2"]);

    let second = options[1].value.as_str();
    let after = saved(
        &base,
        vec![
            fill(4, &[&options[0].value]),
            fill(5, &[second]),
            fill(6, &[&apart[1]]),
            fill(7, &[&unison[1]]),
            fill(13, &["a\u{ffff}b"]),
            fill(15, &[&bare[2]]),
        ],
    );
    assert_eq!((rows(&after, 4), rows(&after, 5)), (vec![0], vec![1]));
    assert_eq!(field(&form(&after), "menu").values, [second]);
    assert_eq!(field(&form(&after), "note").values, ["a\u{ffff}b"]);
    let dark = |left: usize| ink(&after, [left, 20, left + 20, 40], [255; 3]) > 0;
    assert_eq!([20, 50, 80, 110].map(dark), [false, true, true, true]);
    assert_eq!([140, 170, 200].map(dark), [false, false, true]);

    let edits = vec![fill(12, &["x"])];
    let refused = Layer { edits }.apply(&base, None);
    assert_eq!(refused, Err(Error::NotAField(id(12))));
}

#[test]
fn signatures_say_what_may_change() {
    let signed = |perms: &str, reference: &str, lock: &str| {
        let catalog =
            format!("<< /Type /Catalog /Pages 2 0 R {perms} /AcroForm << /Fields [4 0 R] >> >>");
        let signature = format!("<< /Type /Sig /Filter /Adobe.PPKLite {reference} >>");
        let field = format!("<< /FT /Sig /T (sign) /V 5 0 R {lock} >>");
        form(
            &Pdf::new(pdf(&[
                &catalog,
                "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 400] /Resources << >> >>",
                &field,
                &signature,
            ]))
            .unwrap(),
        )
    };
    let certified = |level: &str| {
        let level =
            format!("/Reference [<< /TransformMethod /DocMDP /TransformParams << {level} >> >>]");
        signed("/Perms << /DocMDP 5 0 R >>", &level, "").changes
    };
    let approved = signed("", "", "");
    assert_eq!((approved.signed, approved.changes), (true, Changes::Any));
    assert_eq!(certified("/P 1"), Changes::Nothing);
    assert_eq!(certified(""), Changes::Fields);
    assert_eq!(certified("/P 3"), Changes::Any);
    assert_eq!(signed("", "", "/Lock << >>").changes, Changes::Nothing);
}
