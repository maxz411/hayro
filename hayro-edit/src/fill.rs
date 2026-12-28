//! Drawing what a field holds: the appearance streams of its widgets.

use crate::fonts::{Face, Font, Fonts, Glyph, Tables};
use crate::form::{Align, Choice, Control, Style, Widget, color};
use crate::syntax::num;
use hayro_syntax::object::{Array, Dict, Name, Stream};
use std::collections::BTreeSet;
use std::fmt::Write;

/// An appearance to write as a form of the widget's size.
pub(crate) struct Drawing<'a> {
    /// The size of its box, upright.
    pub(crate) size: [f64; 2],
    /// What turns the box to the page.
    pub(crate) matrix: [f64; 6],
    pub(crate) content: String,
    /// The fonts, named by their index after an `F`.
    pub(crate) fonts: Vec<Font<'a>>,
}

/// The widget showing `values`, for a field of text or choices, or `None`
/// where it has no size to show anything in.
pub(crate) fn text<'a>(
    widget: &Widget<'a>,
    acro: &Dict<'a>,
    control: &Control,
    values: &[String],
    faces: &'a [Face],
    tables: &mut Tables,
) -> Option<Drawing<'a>> {
    let mut frame = Frame::new(widget)?;
    let style = widget.style(acro);
    let own = widget
        .dict()
        .get::<Dict<'_>>("AP")
        .and_then(|ap| ap.get::<Stream<'_>>("N"))
        .and_then(|form| form.dict().get::<Dict<'_>>("Resources"));
    let resources: Vec<_> = own.into_iter().chain(acro.get("DR")).collect();
    let mut fonts = Fonts::new(&style, &resources, faces, tables);

    frame.content.push_str("/Tx BMC q\n");
    frame.clip();
    match control {
        Control::Text {
            multiline: true,
            align,
            ..
        } => frame.paragraphs(&mut fonts, &style, &line(values, true), *align),
        Control::Text {
            comb: true,
            max: Some(cells),
            ..
        } => frame.comb(&mut fonts, &style, &line(values, false), *cells),
        Control::Text { align, .. } => {
            frame.line(&mut fonts, &style, &line(values, false), *align);
        }
        Control::Choice {
            options,
            list: true,
            align,
            ..
        } => {
            let first = widget
                .inherited("TI")
                .and_then(|top| usize::try_from(top.into_i32()?).ok());
            let first = first.unwrap_or(0);
            frame.list(&mut fonts, &style, options, values, first, *align);
        }
        Control::Choice { options, align, .. } => {
            let option = options.iter().find(|o| values.first() == Some(&o.value));
            let shown = option.map_or(values, |option| std::slice::from_ref(&option.label));
            frame.line(&mut fonts, &style, &line(shown, false), *align);
        }
        _ => {}
    }
    frame.content.push_str("Q EMC\n");
    Some(frame.finish(fonts.into_fonts()))
}

/// A button, on or off, for one that has no appearances.
pub(crate) fn button<'a>(widget: &Widget<'a>, control: &Control, on: bool) -> Option<Drawing<'a>> {
    let mut frame = Frame::new(widget)?;
    if on {
        let [w, h] = frame.size;
        let side = (w.min(h) - 2.0 * frame.border).max(1.0);
        let at = |x: f64, y: f64| {
            let [x, y] = [w / 2.0 + x * side, h / 2.0 + y * side];
            format!("{} {}", num(x), num(y))
        };
        let out = &mut frame.content;
        if matches!(control, Control::Radio { .. }) {
            let width = num(side * 0.5);
            let _ = writeln!(out, "q 0 G 1 J {width} w {0} m {0} l S Q", at(0.0, 0.0));
        } else {
            let width = num(side * 0.12);
            let (a, b, c) = (at(-0.3, 0.0), at(-0.08, -0.24), at(0.3, 0.26));
            let _ = writeln!(out, "q 0 G 1 J 1 j {width} w {a} m {b} l {c} l S Q");
        }
    }
    Some(frame.finish(Vec::new()))
}

/// The one line, or the lines, a field's values make up.
fn line(values: &[String], multiline: bool) -> String {
    let text = values.join(", ").replace("\r\n", "\n").replace('\r', "\n");
    text.chars()
        .map(|c| {
            if c == '\t' || c == '\n' && !multiline {
                ' '
            } else {
                c
            }
        })
        .filter(|c| *c == '\n' || !c.is_control())
        .collect()
}

/// How far a line rises above and falls below its baseline, for a font size
/// of 1.
const RISE: f64 = 0.72;
const FALL: f64 = 0.21;
/// From one line to the next.
const LEADING: f64 = 1.15;
const SMALLEST: f64 = 3.0;

/// A widget's box with its background and border drawn.
struct Frame {
    size: [f64; 2],
    matrix: [f64; 6],
    border: f64,
    /// The room left around text.
    pad: f64,
    content: String,
}

impl Frame {
    fn new(widget: &Widget<'_>) -> Option<Self> {
        let rect = widget.rect();
        let (width, height) = (rect.width(), rect.height());
        if !(width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0) {
            return None;
        }
        let looks = widget.dict().get::<Dict<'_>>("MK").unwrap_or_default();
        let turn = looks.get::<i32>("R").unwrap_or(0).rem_euclid(360);
        let (size, matrix) = match turn {
            90 => ([height, width], [0.0, 1.0, -1.0, 0.0, width, 0.0]),
            180 => ([width, height], [-1.0, 0.0, 0.0, -1.0, width, height]),
            270 => ([height, width], [0.0, -1.0, 1.0, 0.0, 0.0, height]),
            _ => ([width, height], [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]),
        };
        let paint = |key: &str, stroke: bool| {
            let components: Vec<f64> = looks.get::<Array<'_>>(key)?.iter::<f64>().collect();
            color(&components, stroke)
        };
        let border = widget.dict().get::<Dict<'_>>("BS").unwrap_or_default();
        let width = border.get::<f64>("W").unwrap_or(1.0);
        let edge = paint("BC", true).filter(|_| width > 0.0);
        let mut frame = Self {
            size,
            matrix,
            border: if edge.is_some() { width } else { 0.0 },
            pad: 0.0,
            content: String::new(),
        };
        let [w, _] = size;
        frame.pad = frame.border + (w / 10.0).min(2.0);
        let round = matches!(widget.control(), Some(Control::Radio { .. }));
        if let Some(fill) = paint("BG", false) {
            let _ = writeln!(frame.content, "q {fill}");
            frame.outline(round, 0.0);
            frame.content.push_str("f Q\n");
        }
        if let Some(edge) = edge {
            let _ = writeln!(frame.content, "q {edge} {} w", num(width));
            let style = border.get::<Name<'_>>("S");
            match style.as_deref() {
                Some(b"U") => {
                    let y = num(width / 2.0);
                    let _ = writeln!(frame.content, "0 {y} m {} {y} l S Q", num(w));
                }
                style => {
                    if style == Some(b"D") {
                        let dash = border.get::<Array<'_>>("D");
                        let dash: Vec<String> = dash
                            .iter()
                            .flat_map(|d| d.iter::<f64>())
                            .filter(|d| *d > 0.0)
                            .map(num)
                            .collect();
                        let dash = if dash.is_empty() {
                            "3".into()
                        } else {
                            dash.join(" ")
                        };
                        let _ = writeln!(frame.content, "[{dash}] 0 d");
                    }
                    frame.outline(round, width / 2.0);
                    frame.content.push_str("S Q\n");
                }
            }
        }
        Some(frame)
    }

    /// The path around the box, `inset` from its edge.
    fn outline(&mut self, round: bool, inset: f64) {
        let [w, h] = self.size;
        if !round {
            let (w, h) = ((w - 2.0 * inset).max(0.0), (h - 2.0 * inset).max(0.0));
            let _ = writeln!(
                self.content,
                "{0} {0} {1} {2} re",
                num(inset),
                num(w),
                num(h)
            );
            return;
        }
        let radius = (w.min(h) / 2.0 - inset).max(0.0);
        let circle = kurbo::Circle::new((w / 2.0, h / 2.0), radius);
        // A finer one takes ever more curves for a larger circle.
        let tolerance = (radius * 1e-3).max(0.01);
        for element in kurbo::Shape::path_elements(&circle, tolerance) {
            let _ = match element {
                kurbo::PathEl::MoveTo(p) => writeln!(self.content, "{} {} m", num(p.x), num(p.y)),
                kurbo::PathEl::CurveTo(a, b, p) => {
                    let points = [a.x, a.y, b.x, b.y, p.x, p.y].map(num);
                    writeln!(self.content, "{} c", points.join(" "))
                }
                _ => writeln!(self.content, "h"),
            };
        }
    }

    /// Keep what follows inside the border.
    fn clip(&mut self) {
        let [w, h] = self.size;
        let edge = self.border;
        let (w, h) = ((w - 2.0 * edge).max(0.0), (h - 2.0 * edge).max(0.0));
        let _ = writeln!(
            self.content,
            "{0} {0} {1} {2} re W n",
            num(edge),
            num(w),
            num(h)
        );
    }

    /// The width text has.
    fn room(&self) -> f64 {
        (self.size[0] - 2.0 * self.pad).max(1.0)
    }

    /// Where the baseline of a single line goes.
    fn baseline(&self, size: f64) -> f64 {
        (self.size[1] - size * (RISE - FALL)) / 2.0
    }

    /// The size of a single line that is `width` wide for a font size of 1.
    fn fit(&self, style: &Style, width: f64) -> f64 {
        if style.size > 0.0 {
            return style.size.into();
        }
        let size = (self.size[1] * 0.72).min(14.0);
        size.min(self.room() / width.max(1e-3)).max(SMALLEST)
    }

    fn line(&mut self, fonts: &mut Fonts<'_>, style: &Style, text: &str, align: Align) {
        let glyphs = fonts.set(text);
        let size = self.fit(style, width(&glyphs));
        self.show(&glyphs, style, size, self.baseline(size), align);
    }

    fn comb(&mut self, fonts: &mut Fonts<'_>, style: &Style, text: &str, cells: usize) {
        let cell = self.size[0] / cells as f64;
        let glyphs = fonts.set(text);
        let widest = glyphs.iter().map(|g| g.width).fold(0.0, f64::max);
        let mut size = self.fit(style, 0.0);
        if style.size <= 0.0 {
            size = size.min(cell / widest.max(1e-3)).max(SMALLEST);
        }
        let y = self.baseline(size);
        for (i, glyph) in glyphs.iter().take(cells).enumerate() {
            let x = cell * (i as f64 + 0.5) - glyph.width * size / 2.0;
            self.glyphs(&[*glyph], style, size, x, y);
        }
    }

    fn paragraphs(&mut self, fonts: &mut Fonts<'_>, style: &Style, text: &str, align: Align) {
        let paragraphs: Vec<_> = text.split('\n').map(|line| fonts.set(line)).collect();
        let lines = |size: f64| -> Vec<&[Glyph]> {
            let room = self.room() / size;
            paragraphs.iter().flat_map(|p| wrap(p, room)).collect()
        };
        let mut size = f64::from(style.size);
        if size <= 0.0 {
            size = 12.0;
            let height = self.size[1] - 2.0 * self.pad;
            while size > SMALLEST && lines(size).len() as f64 * size * LEADING > height {
                size -= 0.5;
            }
        }
        let mut y = self.size[1] - self.pad - size * RISE;
        for line in lines(size) {
            if y < -size {
                break;
            }
            self.show(line, style, size, y, align);
            y -= size * LEADING;
        }
    }

    fn list(
        &mut self,
        fonts: &mut Fonts<'_>,
        style: &Style,
        options: &[Choice],
        values: &[String],
        first: usize,
        align: Align,
    ) {
        let size = if style.size > 0.0 {
            style.size.into()
        } else {
            12.0
        };
        let row = size * LEADING;
        let rows = ((self.size[1] - 2.0 * self.border) / row).max(1.0);
        let values: BTreeSet<_> = values.iter().collect();
        let chosen = |option: &Choice| values.contains(&option.value);
        // The rows it was scrolled to, unless the choice is out of sight.
        let shown = first..first.saturating_add(rows as usize);
        let first = match options.iter().position(chosen) {
            Some(at) if !options.iter().skip(first).take(shown.len()).any(chosen) => at,
            _ => first.min(options.len().saturating_sub(1)),
        };
        let mut top = self.size[1] - self.border;
        for option in options.iter().skip(first).take(rows.ceil() as usize) {
            if chosen(option) {
                let (y, w) = (num(top - row), num(self.size[0]));
                let _ = writeln!(
                    self.content,
                    "q 0.6 0.76 0.85 rg 0 {y} {w} {} re f Q",
                    num(row)
                );
            }
            let glyphs = fonts.set(&line(std::slice::from_ref(&option.label), false));
            self.show(&glyphs, style, size, top - size * 0.9, align);
            top -= row;
        }
    }

    /// A line of text on the baseline `y`.
    fn show(&mut self, glyphs: &[Glyph], style: &Style, size: f64, y: f64, align: Align) {
        // Text too wide for its box shows its beginning.
        let left = (self.room() - width(glyphs) * size).max(0.0);
        let x = self.pad
            + match align {
                Align::Left => 0.0,
                Align::Center => left / 2.0,
                Align::Right => left,
            };
        self.glyphs(glyphs, style, size, x, y);
    }

    fn glyphs(&mut self, glyphs: &[Glyph], style: &Style, size: f64, x: f64, y: f64) {
        if glyphs.is_empty() {
            return;
        }
        let (x, y, size) = (num(x), num(y), num(size));
        let _ = write!(self.content, "BT {} 1 0 0 1 {x} {y} Tm", style.color);
        for run in glyphs.chunk_by(|a, b| a.font == b.font) {
            let _ = write!(self.content, " /F{} {size} Tf <", run[0].font);
            for glyph in run {
                let _ = match glyph.wide {
                    true => write!(self.content, "{:04X}", glyph.code),
                    false => write!(self.content, "{:02X}", glyph.code),
                };
            }
            self.content.push_str("> Tj");
        }
        self.content.push_str(" ET\n");
    }

    fn finish(self, fonts: Vec<Font<'_>>) -> Drawing<'_> {
        Drawing {
            size: self.size,
            matrix: self.matrix,
            content: self.content,
            fonts,
        }
    }
}

fn width(glyphs: &[Glyph]) -> f64 {
    glyphs.iter().map(|glyph| glyph.width).sum()
}

/// A paragraph in lines at most `room` wide, broken after spaces and between
/// ideographs, and inside a word that is wider than a line.
fn wrap(glyphs: &[Glyph], room: f64) -> Vec<&[Glyph]> {
    let mut lines = Vec::new();
    let (mut start, mut width) = (0, 0.0);
    let mut chance = 0;
    for (i, glyph) in glyphs.iter().enumerate() {
        if glyph.char >= '\u{2e80}' {
            chance = i;
        }
        // A space at the end of a line may stick out.
        if width + glyph.width > room && glyph.char != ' ' && i > start {
            let end = if chance > start { chance } else { i };
            lines.push(&glyphs[start..end]);
            start = end;
            width = glyphs[start..i].iter().map(|g| g.width).sum();
        }
        width += glyph.width;
        if glyph.char == ' ' {
            chance = i + 1;
        }
    }
    lines.push(&glyphs[start..]);
    lines
}
