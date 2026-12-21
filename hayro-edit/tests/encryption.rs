//! Layers over encrypted files: the update is encrypted the way the file's
//! `/Encrypt` prescribes, and reopening with the password reads it back.
//!
//! The fixtures in `encrypted/` come from `encrypted/make.py` (pikepdf): one
//! page with a black bar and a red highlight by "Ada", encrypted with the
//! user password "user" and the owner password "owner".

use hayro::hayro_interpret::InterpreterSettings;
use hayro::{RenderCache, RenderSettings, render};
use hayro_edit::{Annotation, Edit, Kind, Layer, annotations};
use hayro_syntax::Pdf;
use hayro_syntax::object::{Dict, ObjectIdentifier};
use kurbo::{Point, Rect};

const VARIANTS: &[&str] = &[
    "rc4_40",
    "rc4_128",
    "rc4_128_v4",
    "aes_128",
    "aes_128_objstm",
    "aes_256_r5",
    "aes_256",
];

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(format!(
        "{}/tests/encrypted/{name}.pdf",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}

fn open(data: Vec<u8>, password: &str) -> Pdf {
    Pdf::new_with_password(data, password).unwrap()
}

fn layer(existing: ObjectIdentifier) -> Layer {
    let highlight = Annotation {
        quads: vec![[
            Point::new(30.0, 115.0),
            Point::new(90.0, 115.0),
            Point::new(30.0, 85.0),
            Point::new(90.0, 85.0),
        ]],
        name: Some("h1".into()),
        ..Annotation::new(Kind::Highlight, [1.0, 0.75, 0.0])
    };
    let note = Annotation {
        rect: Rect::new(150.0, 160.0, 170.0, 180.0),
        contents: "Café (note)".into(),
        name: Some("t1".into()),
        ..Annotation::new(Kind::Text, [1.0, 0.8125, 0.0])
    };
    let recolored = Annotation {
        quads: vec![[
            Point::new(20.0, 140.0),
            Point::new(100.0, 140.0),
            Point::new(20.0, 120.0),
            Point::new(100.0, 120.0),
        ]],
        contents: "Seen by Ada".into(),
        ..Annotation::new(Kind::Highlight, [0.0, 0.0, 1.0])
    };
    Layer {
        edits: vec![
            Edit::Add {
                page: 0,
                annotation: highlight,
            },
            Edit::Add {
                page: 0,
                annotation: note,
            },
            Edit::Replace {
                page: 0,
                object: existing,
                annotation: recolored,
            },
        ],
    }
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
fn every_algorithm_round_trips() {
    for name in VARIANTS {
        let base = fixture(name);
        let pdf = open(base.clone(), "user");
        assert!(pdf.encryption().is_some(), "{name}");
        let found = annotations(&pdf.pages()[0]);
        assert_eq!(found.len(), 1, "{name}");
        assert_eq!(found[0].annotation.contents, "Seen by Ada", "{name}");
        let existing = found[0].object;

        let saved = layer(existing).apply(&pdf, Some(0)).unwrap();
        let update = &saved[base.len()..];
        // Nothing the update adds is readable without the key.
        for plain in [&b"Caf"[..], b"(t1)", b"(h1)", b"Seen by", b" re f"] {
            assert!(!update.windows(plain.len()).any(|w| w == plain), "{name}");
        }
        assert!(update.windows(8).any(|w| w == b"/Encrypt"), "{name}");

        for password in ["user", "owner"] {
            let reopened = open(saved.clone(), password);
            let found = annotations(&reopened.pages()[0]);
            assert_eq!(found.len(), 3, "{name}");
            let by_name = |n: &str| {
                found
                    .iter()
                    .find(|f| f.annotation.name.as_deref() == Some(n))
            };
            assert_eq!(
                by_name("t1").unwrap().annotation.contents,
                "Café (note)",
                "{name}"
            );
            assert!(by_name("h1").unwrap().has_appearance, "{name}");
            let replaced = found.iter().find(|f| f.object == existing).unwrap();
            assert_eq!(replaced.annotation.color, [0.0, 0.0, 1.0], "{name}");
            assert_eq!(replaced.annotation.contents, "Seen by Ada", "{name}");
            // An entry the model doesn't cover keeps its text.
            let dict = reopened.xref().get::<Dict<'_>>(existing).unwrap();
            let author = dict.get::<hayro_syntax::object::String<'_>>("T").unwrap();
            assert_eq!(author.as_bytes(), b"Ada", "{name}");
        }

        // The new highlight's appearance renders: a lightened tint off the bar.
        let reopened = open(saved.clone(), "user");
        let [r, g, b, _] = pixel(&reopened, 60, 112);
        assert!(
            r > 245 && (210..=224).contains(&g) && (95..=110).contains(&b),
            "{name}: {r} {g} {b}"
        );

        // A second update goes over the first.
        let found = annotations(&reopened.pages()[0]);
        let note = found
            .iter()
            .find(|f| f.annotation.kind == Kind::Text)
            .unwrap();
        let removal = Layer {
            edits: vec![Edit::Remove {
                page: 0,
                object: note.object,
            }],
        };
        let again = open(removal.apply(&reopened, None).unwrap(), "user");
        assert_eq!(annotations(&again.pages()[0]).len(), 2, "{name}");
    }
}

#[test]
fn reopening_reuses_the_key() {
    let pdf = open(fixture("aes_256"), "user");
    let encryption = pdf.encryption().unwrap();
    let saved = layer(annotations(&pdf.pages()[0])[0].object)
        .apply(&pdf, None)
        .unwrap();
    let reopened = Pdf::new_with_encryption(saved, &encryption).unwrap();
    assert_eq!(annotations(&reopened.pages()[0]).len(), 3);
    // A file encrypted another way derives its key from the same password.
    let other = Pdf::new_with_encryption(fixture("aes_128"), &encryption).unwrap();
    assert_eq!(annotations(&other.pages()[0]).len(), 1);
}

#[test]
fn permissions_and_the_owner_password() {
    let pdf = open(fixture("aes_256"), "user");
    let encryption = pdf.encryption().unwrap();
    assert!(!encryption.owner());
    assert_ne!(encryption.permissions() & 1 << 5, 0);
    assert!(
        open(fixture("aes_256"), "owner")
            .encryption()
            .unwrap()
            .owner()
    );
    assert!(
        open(fixture("rc4_40"), "owner")
            .encryption()
            .unwrap()
            .owner()
    );
    assert!(
        !open(fixture("rc4_40"), "user")
            .encryption()
            .unwrap()
            .owner()
    );

    // Opened without a password, a file that forbids annotating says so.
    let pdf = open(fixture("no_annotating"), "");
    let encryption = pdf.encryption().unwrap();
    assert!(!encryption.owner());
    assert_eq!(encryption.permissions() & 1 << 5, 0);
    assert!(
        open(fixture("no_annotating"), "owner")
            .encryption()
            .unwrap()
            .owner()
    );
}

/// Files from hayro's corpus whose strings and streams use different crypt
/// filters, one of them Identity.
#[test]
fn string_and_stream_filters_are_chosen_apart() {
    for name in [
        "encrypted_cf_identity_ignored",
        "encrypted_no_stmf",
        "encrypted_no_strf",
    ] {
        let path = format!(
            "{}/../tests/pdfs/custom/{name}.pdf",
            env!("CARGO_MANIFEST_DIR")
        );
        let pdf = Pdf::new(std::fs::read(path).unwrap()).unwrap();
        let note = Annotation {
            rect: Rect::new(10.0, 10.0, 30.0, 30.0),
            contents: "Café".into(),
            ..Annotation::new(Kind::Text, [1.0, 0.8125, 0.0])
        };
        let layer = Layer {
            edits: vec![Edit::Add {
                page: 0,
                annotation: note,
            }],
        };
        let saved = Pdf::new(layer.apply(&pdf, None).unwrap()).unwrap();
        let found = annotations(&saved.pages()[0]);
        let note = found.iter().find(|f| f.annotation.kind == Kind::Text);
        assert_eq!(note.unwrap().annotation.contents, "Café", "{name}");
        assert!(note.unwrap().has_appearance, "{name}");
    }
}
