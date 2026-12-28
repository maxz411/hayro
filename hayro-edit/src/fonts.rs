//! The fonts a field's text is drawn with.

use crate::form::{Style, name_bytes};
use hayro_font::hayro_cmap::BfString;
use hayro_font::{
    CMapResolverFn, CharCode, FontCache, FontGlyph, FontQuery, GlyphId, UNITS_PER_EM,
};
use hayro_syntax::object::{Dict, FromBytes, Name};
use skrifa::instance::{LocationRef, Size};
use skrifa::raw::{FontRef, TableProvider};
use skrifa::{MetadataProvider, Tag};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;
use subsetter::GlyphRemapper;

/// A font file to draw text with that the fonts of a PDF can't write.
#[derive(Clone)]
pub struct Face {
    /// The file's bytes: an OpenType font or a collection of them.
    pub data: Arc<dyn AsRef<[u8]> + Send + Sync>,
    /// The font's index in a collection.
    pub index: u32,
}

impl PartialEq for Face {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.data, &other.data) && self.index == other.index
    }
}

impl core::fmt::Debug for Face {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Face {{ index: {} }}", self.index)
    }
}

/// A character set in one of [`Fonts`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct Glyph {
    pub(crate) char: char,
    /// Which of the fonts.
    pub(crate) font: usize,
    pub(crate) code: u16,
    /// Whether the code takes two bytes.
    pub(crate) wide: bool,
    /// Its advance for a font size of 1.
    pub(crate) width: f64,
}

/// The fonts that can write a field's text, best first.
pub(crate) struct Fonts<'a> {
    fonts: Vec<Font<'a>>,
}

pub(crate) enum Font<'a> {
    /// A font of the PDF, by its name in the resources given.
    Named {
        name: String,
        resources: Dict<'a>,
        codes: Rc<Codes>,
    },
    /// One of the standard fonts, by its `PostScript` name.
    Standard {
        name: &'static str,
        codes: Rc<Codes>,
    },
    /// A face to embed.
    Face {
        font: FontRef<'a>,
        face: &'a Face,
        glyphs: GlyphRemapper,
        used: BTreeMap<u16, Glyph>,
    },
}

/// What a font of single-byte codes writes: each character's code and advance.
type Codes = BTreeMap<char, (u8, f64)>;

/// What each font met so far writes, by its dictionary.
pub(crate) type Tables = BTreeMap<Vec<u8>, Option<Rc<Codes>>>;

impl<'a> Fonts<'a> {
    /// The fonts for text in `style`: the one it names in the first of
    /// `resources` to have it, a standard font like it, then `faces`.
    pub(crate) fn new(
        style: &Style,
        resources: &[Dict<'a>],
        faces: &'a [Face],
        tables: &mut Tables,
    ) -> Self {
        let mut fonts = Vec::new();
        let mut base = style.font.clone();
        let named = name_bytes(&style.font).and_then(|name| {
            resources.iter().find_map(|resources| {
                let font = resources.get::<Dict<'_>>("Font")?.get::<Dict<'_>>(&name)?;
                Some((resources.clone(), font))
            })
        });
        if let Some((resources, font)) = named {
            if let Some(name) = font.get::<Name<'_>>("BaseFont") {
                base = name.as_str().into();
            }
            let single = ["Type1", "MMType1", "TrueType"].map(str::as_bytes);
            let kind = font.get::<Name<'_>>("Subtype");
            if kind.is_some_and(|kind| single.contains(&kind.as_ref()))
                && let Some(codes) = codes(&font, tables)
            {
                fonts.push(Font::Named {
                    name: style.font.clone(),
                    resources,
                    codes,
                });
            }
        }
        let name = standard(&base);
        if let Some(codes) =
            Dict::from_bytes(&standard_dict(name)).and_then(|font| codes(&font, tables))
        {
            fonts.push(Font::Standard { name, codes });
        }
        for face in faces {
            let font = FontRef::from_index((*face.data).as_ref(), face.index);
            // A font's licence can forbid embedding it, and one of pictures
            // alone can't be.
            if let Ok(font) = font
                && font.os2().is_ok_and(|os2| os2.fs_type() & 0xf != 2)
                && (font.glyf().is_ok() || font.cff().is_ok())
            {
                fonts.push(Font::Face {
                    font,
                    face,
                    glyphs: GlyphRemapper::new(),
                    used: BTreeMap::new(),
                });
            }
        }
        Self { fonts }
    }

    /// `text` in the first font that has all of it, or else each character in
    /// the first font that has it, and a question mark where none does.
    pub(crate) fn set(&mut self, text: &str) -> Vec<Glyph> {
        let whole =
            (0..self.fonts.len()).find(|&i| text.chars().all(|c| self.fonts[i].glyph(c).is_some()));
        text.chars()
            .filter_map(|c| {
                let any = || (0..self.fonts.len()).find(|&i| self.fonts[i].glyph(c).is_some());
                let (font, c) = match whole.or_else(any) {
                    Some(font) => (font, c),
                    None => (
                        (0..self.fonts.len()).find(|&i| self.fonts[i].glyph('?').is_some())?,
                        '?',
                    ),
                };
                self.fonts[font].take(c, font)
            })
            .collect()
    }

    pub(crate) fn into_fonts(self) -> Vec<Font<'a>> {
        self.fonts
    }
}

impl Font<'_> {
    /// The code of `c`, its glyph in a face, and its advance.
    fn glyph(&self, c: char) -> Option<(u16, f64)> {
        match self {
            Self::Named { codes, .. } | Self::Standard { codes, .. } => {
                codes.get(&c).map(|&(code, width)| (code.into(), width))
            }
            Self::Face { font, .. } => {
                let glyph = font.charmap().map(c).filter(|g| g.to_u32() != 0)?;
                let em = f64::from(font.head().ok()?.units_per_em().max(1));
                let metrics = font.glyph_metrics(Size::unscaled(), LocationRef::default());
                let advance = metrics.advance_width(glyph)?;
                Some((u16::try_from(glyph.to_u32()).ok()?, f64::from(advance) / em))
            }
        }
    }

    /// `c` as this font, `index` of its list, writes it.
    fn take(&mut self, c: char, index: usize) -> Option<Glyph> {
        let (code, width) = self.glyph(c)?;
        let mut glyph = Glyph {
            char: c,
            font: index,
            code,
            wide: false,
            width,
        };
        if let Self::Face { glyphs, used, .. } = self {
            glyph.code = glyphs.remap(code);
            glyph.wide = true;
            used.insert(glyph.code, glyph);
        }
        Some(glyph)
    }
}

/// A face cut down to the glyphs used, for a composite font whose codes are
/// its glyphs.
pub(crate) struct Embedded {
    pub(crate) name: String,
    pub(crate) program: Vec<u8>,
    /// Whether the outlines are CFF, and `program` that table alone.
    pub(crate) cff: bool,
    pub(crate) ascent: f64,
    pub(crate) descent: f64,
    pub(crate) bounds: [f64; 4],
    /// `/W`, the advances.
    pub(crate) widths: String,
    /// The `/ToUnicode` map.
    pub(crate) unicode: String,
}

/// The font file to embed for a face of [`Fonts`].
pub(crate) fn embed(
    font: &FontRef<'_>,
    face: &Face,
    glyphs: &GlyphRemapper,
    used: &BTreeMap<u16, Glyph>,
) -> Option<Embedded> {
    let subset = subsetter::subset((*face.data).as_ref(), face.index, glyphs).ok()?;
    let table = FontRef::new(&subset)
        .ok()?
        .table_data(Tag::new(b"CFF "))
        .map(|table| table.as_bytes().to_vec());
    let cff = table.is_some();
    let metrics = font.metrics(Size::unscaled(), LocationRef::default());
    let scale = |v: f32| f64::from(v) * 1000.0 / f64::from(metrics.units_per_em.max(1));
    let bounds = metrics.bounds.unwrap_or_default();
    let name = font
        .localized_strings(skrifa::string::StringId::POSTSCRIPT_NAME)
        .english_or_first()
        .map(|name| name.chars().filter(char::is_ascii_alphanumeric).collect())
        .filter(|name: &String| !name.is_empty())
        .unwrap_or_else(|| "Font".to_owned());

    let mut widths = String::new();
    let mut unicode = String::from(
        "/CIDInit /ProcSet findresource begin 12 dict begin begincmap\n\
         /CMapName /Text def /CMapType 2 def\n\
         1 begincodespacerange <0000> <FFFF> endcodespacerange\n",
    );
    for glyph in used.values() {
        widths.push_str(&format!(
            "{} [{}] ",
            glyph.code,
            (glyph.width * 1000.0).round()
        ));
        let mut units = [0; 2];
        let units: String = glyph
            .char
            .encode_utf16(&mut units)
            .iter()
            .map(|unit| format!("{unit:04X}"))
            .collect();
        unicode.push_str(&format!(
            "1 beginbfchar <{:04X}> <{units}> endbfchar\n",
            glyph.code
        ));
    }
    unicode.push_str("endcmap end end");
    Some(Embedded {
        name: format!("FILLED+{name}"),
        program: table.unwrap_or(subset),
        cff,
        ascent: scale(metrics.ascent),
        descent: scale(metrics.descent),
        bounds: [bounds.x_min, bounds.y_min, bounds.x_max, bounds.y_max].map(scale),
        widths,
        unicode,
    })
}

/// The font dictionary of a standard font.
pub(crate) fn standard_dict(name: &str) -> Vec<u8> {
    format!("<< /Type /Font /Subtype /Type1 /BaseFont /{name} /Encoding /WinAnsiEncoding >>")
        .into_bytes()
}

/// The standard font most like the font called `name`.
fn standard(name: &str) -> &'static str {
    let name = name.to_ascii_lowercase();
    let has = |parts: &[&str]| parts.iter().any(|part| name.contains(part));
    let bold = has(&["bold", "black", "heavy"]);
    let slanted = has(&["italic", "oblique"]);
    let family = if has(&["cour", "mono", "consol"]) {
        [
            "Courier",
            "Courier-Bold",
            "Courier-Oblique",
            "Courier-BoldOblique",
        ]
    } else if has(&[
        "times", "tiro", "roman", "garamond", "georgia", "minion", "palatino",
    ]) {
        [
            "Times-Roman",
            "Times-Bold",
            "Times-Italic",
            "Times-BoldItalic",
        ]
    } else {
        [
            "Helvetica",
            "Helvetica-Bold",
            "Helvetica-Oblique",
            "Helvetica-BoldOblique",
        ]
    };
    family[usize::from(bold) + 2 * usize::from(slanted)]
}

fn codes(font: &Dict<'_>, tables: &mut Tables) -> Option<Rc<Codes>> {
    tables
        .entry(font.data().to_vec())
        .or_insert_with(|| read_codes(font).map(Rc::new))
        .clone()
}

/// What a font of single-byte codes writes, as the renderer reads it.
fn read_codes(font: &Dict<'_>) -> Option<Codes> {
    let programs: hayro_font::FontResolverFn = Arc::new(|query| {
        Some(match query {
            FontQuery::Standard(font) => font.get_font_data(),
            FontQuery::Fallback(font) => font.pick_standard_font().get_font_data(),
        })
    });
    let cmaps: CMapResolverFn = Arc::new(|_| None);
    let font = FontCache::new().font(font, &programs, &cmaps)?;
    let mut codes = Codes::new();
    for value in 0..=u8::MAX {
        let code = CharCode {
            value: value.into(),
            len: 1,
        };
        let FontGlyph::Outline(glyph) = font.glyph(font.map_code(code), code) else {
            return None;
        };
        let Some(BfString::Char(c)) = glyph.as_unicode() else {
            continue;
        };
        let blank = glyph.glyph_id() == GlyphId::NOTDEF
            || !c.is_whitespace() && glyph.outline().elements().is_empty();
        if !blank && !c.is_control() {
            let advance = font.code_advance(code).x / f64::from(UNITS_PER_EM);
            codes.entry(c).or_insert((value, advance));
        }
    }
    Some(codes)
}
