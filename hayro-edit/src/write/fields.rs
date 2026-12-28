//! Writing the values of form fields.

use super::{Writer, reference_str};
use crate::Error;
use crate::fill::{self, Drawing};
use crate::fonts::{Embedded, Face, Font, Tables, embed, standard_dict};
use crate::form::{self, Control, OFF, Widget, name_bytes, written};
use crate::syntax::{dict_entries, num, text_bytes};
use hayro_syntax::Pdf;
use hayro_syntax::object::{Dict, Object, ObjectIdentifier};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;

/// The value to give a field, and the fonts to draw it with.
pub(super) struct Fill<'a> {
    pub(super) values: &'a [String],
    pub(super) faces: &'a [Face],
}

impl Writer {
    /// Give each field its value: on the field itself and in the appearance
    /// of every widget that shows it.
    pub(super) fn fields(
        &mut self,
        pdf: &Pdf,
        fills: &BTreeMap<ObjectIdentifier, Fill<'_>>,
    ) -> Result<(), Error> {
        let acro = form::acro(pdf);
        let all = form::widgets(pdf);
        let mut shown = BTreeMap::<_, BTreeMap<_, _>>::new();
        for widget in &all {
            if fills.contains_key(&widget.owner()) {
                let widgets = shown.entry(widget.owner()).or_default();
                widgets.insert(widget.id, widget);
            }
        }
        let mut tables = Tables::new();
        for (&field, fill) in fills {
            let widgets = shown.get(&field).ok_or(Error::NotAField(field))?;
            let mut entries = BTreeMap::<ObjectIdentifier, Vec<u8>>::new();
            let mut value = Vec::new();
            for (&id, &widget) in widgets {
                let control = widget.control().ok_or(Error::NotAField(field))?;
                if value.is_empty() {
                    value = self.value(field, fill.values, &control)?;
                }
                entries.insert(id, self.shows(&acro, widget, &control, fill, &mut tables)?);
            }
            entries.entry(field).or_default().extend(value);
            for (id, entries) in entries {
                let original = pdf.xref().get::<Dict<'_>>(id);
                let original = original.ok_or(Error::NotAField(field))?;
                let new = dict_entries(&[b"<<", entries.as_slice(), b">>"].concat())
                    .ok_or(Error::Damaged)?
                    .into_iter()
                    .map(|entry| entry.key)
                    .collect::<Vec<_>>();
                let mut d = b"<<\n".to_vec();
                self.entries(&mut d, id, &original, |key| {
                    let stale = id == field && [&b"V"[..], b"I", b"RV"].contains(&key);
                    !stale && !new.iter().any(|w| w == key)
                })?;
                d.extend(entries);
                d.extend_from_slice(b">>");
                self.objects.insert(id, d);
            }
        }
        Ok(())
    }

    /// The entries that make `widget` show the value.
    fn shows(
        &mut self,
        acro: &Dict<'_>,
        widget: &Widget<'_>,
        control: &Control,
        fill: &Fill<'_>,
        tables: &mut Tables,
    ) -> Result<Vec<u8>, Error> {
        let (Control::Check { on } | Control::Radio { on, .. }) = control else {
            let drawing = fill::text(widget, acro, control, fill.values, fill.faces, tables);
            let Some(drawing) = drawing else {
                return Ok(Vec::new());
            };
            let form = self.drawing(&drawing)?;
            return Ok(format!("/AP << /N {} >>\n", reference_str(form)).into_bytes());
        };
        let state = name(written(on))?;
        let mut entries = b"/AS ".to_vec();
        match fill.values.contains(on) {
            true => entries.extend_from_slice(&state),
            false => entries.extend(name(OFF)?),
        }
        entries.push(b'\n');
        if !widget.has_appearance(control)
            && let Some(on) = fill::button(widget, control, true)
            && let Some(off) = fill::button(widget, control, false)
        {
            let (on, off) = (self.drawing(&on)?, self.drawing(&off)?);
            entries.extend_from_slice(b"/AP << /N << ");
            entries.extend_from_slice(&state);
            let _ = writeln!(
                entries,
                " {} /{OFF} {} >> >>",
                reference_str(on),
                reference_str(off)
            );
        }
        Ok(entries)
    }

    /// The entries that hold the value on the field `id`.
    fn value(
        &self,
        id: ObjectIdentifier,
        values: &[String],
        control: &Control,
    ) -> Result<Vec<u8>, Error> {
        let string = |value: &String| {
            let value = match control {
                Control::Choice { .. } => written(value),
                _ => value,
            };
            self.string(id, &text_bytes(value))
        };
        let value = match (control, values) {
            (
                Control::Push | Control::Signature { .. } | Control::Text { password: true, .. },
                _,
            ) => {
                return Err(Error::NotAField(id));
            }
            (Control::Check { .. } | Control::Radio { .. }, _) => {
                name(values.first().map_or(OFF, |value| written(value)))?
            }
            (_, []) => return Ok(Vec::new()),
            (_, [value]) => string(value),
            (_, values) => [
                b"[",
                &*values.iter().flat_map(string).collect::<Vec<_>>(),
                b"]",
            ]
            .concat(),
        };
        let mut entries = [b"/V ", value.as_slice(), b"\n"].concat();
        if let Control::Choice { options, .. } = control {
            let chosen: BTreeSet<_> = values.iter().map(|value| written(value)).collect();
            let of_values = options.iter().enumerate();
            let of_values = of_values.filter(|(_, option)| chosen.contains(written(&option.value)));
            let of_values: Vec<_> = of_values.collect();
            // The rows tell more only where a value alone doesn't.
            if values.len() > 1 || of_values.len() > values.len() {
                let values: BTreeSet<_> = values.iter().collect();
                let rows = of_values
                    .iter()
                    .filter(|(_, option)| values.contains(&option.value));
                let rows: Vec<_> = rows.map(|(row, _)| row.to_string()).collect();
                let _ = writeln!(entries, "/I [{}]", rows.join(" "));
            }
        }
        Ok(entries)
    }

    /// The form that shows `drawing`.
    fn drawing(&mut self, drawing: &Drawing<'_>) -> Result<ObjectIdentifier, Error> {
        let id = self.alloc()?;
        let [w, h] = drawing.size.map(num);
        let matrix = drawing.matrix.map(num).join(" ");
        let mut entries = format!(
            "/Type /XObject /Subtype /Form /BBox [0 0 {w} {h}] /Matrix [{matrix}] /Resources << /Font << "
        )
        .into_bytes();
        for (i, font) in drawing.fonts.iter().enumerate() {
            if !drawing.content.contains(&format!("/F{i} ")) {
                continue;
            }
            let font = self.font(id, font)?;
            let _ = write!(entries, "/F{i} ");
            entries.extend(font);
            entries.push(b' ');
        }
        entries.extend_from_slice(b">> >>");
        self.stream(id, &entries, drawing.content.as_bytes());
        Ok(id)
    }

    /// The font, as a value of the object `id`.
    fn font(&mut self, id: ObjectIdentifier, font: &Font<'_>) -> Result<Vec<u8>, Error> {
        match font {
            Font::Named {
                name, resources, ..
            } => {
                let fonts = resources.get::<Dict<'_>>("Font").ok_or(Error::Damaged)?;
                let name = name_bytes(name).ok_or(Error::Damaged)?;
                let raw = dict_entries(fonts.data())
                    .and_then(|all| all.into_iter().find(|entry| entry.key == name))
                    .ok_or(Error::Damaged)?;
                self.copy(id, raw.value, fonts.get_raw::<Object<'_>>(&name).as_ref())
            }
            Font::Standard { name, .. } => Ok(standard_dict(name)),
            Font::Face {
                font,
                face,
                glyphs,
                used,
            } => {
                let embedded = embed(font, face, glyphs, used).ok_or(Error::Damaged)?;
                self.embedded(&embedded)
            }
        }
    }

    fn embedded(&mut self, font: &Embedded) -> Result<Vec<u8>, Error> {
        let [program, unicode, descriptor] = [self.alloc()?, self.alloc()?, self.alloc()?];
        let (entries, file, kind) = match font.cff {
            true => (&b"/Subtype /CIDFontType0C"[..], "FontFile3", "CIDFontType0"),
            false => (&b""[..], "FontFile2", "CIDFontType2"),
        };
        self.stream(program, entries, &font.program);
        self.stream(unicode, b"", font.unicode.as_bytes());
        let name = &font.name;
        self.objects.insert(
            descriptor,
            format!(
                "<< /Type /FontDescriptor /FontName /{name} /Flags 4 /FontBBox [{}] /ItalicAngle 0 /Ascent {} /Descent {} /CapHeight {} /StemV 80 /{file} {} >>",
                font.bounds.map(num).join(" "),
                num(font.ascent),
                num(font.descent),
                num(font.ascent),
                reference_str(program),
            )
            .into_bytes(),
        );
        let descendant = self.alloc()?;
        let mut d = format!(
            "<< /Type /Font /Subtype /{kind} /BaseFont /{name} /FontDescriptor {} /CIDToGIDMap /Identity /DW 0 /W [{}] /CIDSystemInfo << /Supplement 0 /Registry ",
            reference_str(descriptor),
            font.widths,
        )
        .into_bytes();
        d.extend(self.string(descendant, b"Adobe"));
        d.extend_from_slice(b" /Ordering ");
        d.extend(self.string(descendant, b"Identity"));
        d.extend_from_slice(b" >> >>");
        self.objects.insert(descendant, d);
        Ok(format!(
            "<< /Type /Font /Subtype /Type0 /BaseFont /{name} /Encoding /Identity-H /DescendantFonts [{}] /ToUnicode {} >>",
            reference_str(descendant),
            reference_str(unicode),
        )
        .into_bytes())
    }
}

/// The name object whose bytes `name` gives.
fn name(name: &str) -> Result<Vec<u8>, Error> {
    let mut out = b"/".to_vec();
    for byte in name_bytes(name).ok_or(Error::Damaged)? {
        match byte.is_ascii_alphanumeric() || b"-_.+".contains(&byte) {
            true => out.push(byte),
            false => {
                let _ = write!(out, "#{byte:02X}");
            }
        }
    }
    Ok(out)
}
