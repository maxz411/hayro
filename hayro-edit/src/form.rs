//! Reading a file's form and what its signatures allow.

use crate::syntax::{decode_text, num};
use crate::{flags, read};
use hayro_syntax::Pdf;
use hayro_syntax::content::UntypedIter;
use hayro_syntax::object::{Array, Dict, MaybeRef, Name, Object, ObjectIdentifier, Stream};
use kurbo::Rect;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// A file's form.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Form {
    /// The fields' widgets, page by page, in the pages' order.
    pub fields: Vec<Field>,
    /// Whether the file has been signed.
    pub signed: bool,
    /// What the file's signatures leave open to change.
    pub changes: Changes,
    /// Whether the file carries usage rights, which a change voids.
    pub extended: bool,
    /// Whether the form is also, or only, written in XFA.
    pub xfa: bool,
    /// Whether scripts compute some of the fields.
    pub calculates: bool,
}

/// What a file's signatures leave open to change.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Changes {
    /// Annotations and fields.
    #[default]
    Any,
    /// Only the values of its fields.
    Fields,
    /// Nothing.
    Nothing,
}

/// One place on a page that shows a field.
#[derive(Clone, Debug, PartialEq)]
pub struct Field {
    /// The widget annotation.
    pub widget: ObjectIdentifier,
    /// The field, which several widgets can share.
    pub object: ObjectIdentifier,
    /// Page index.
    pub page: usize,
    /// The widget's rectangle, in the page's default user space.
    pub rect: Rect,
    /// The field's full name.
    pub name: String,
    /// The name to show people, `/TU`.
    pub label: Option<String>,
    /// What kind of field it is.
    pub control: Control,
    /// The field's value: the state of a button, the text of a text field, or
    /// the values of what is chosen in a choice field, in its options' order.
    pub values: Vec<String>,
    /// The size of its text, 0 when it fits the widget.
    pub size: f32,
    /// Whether the widget is locked or the field is read-only.
    pub read_only: bool,
    /// Whether the field must be filled.
    pub required: bool,
    /// Whether the widget isn't shown on screen.
    pub hidden: bool,
    /// Whether the renderer draws the widget.
    pub has_appearance: bool,
}

/// What kind of field a widget belongs to.
#[derive(Clone, Debug, PartialEq)]
pub enum Control {
    /// Text to type.
    Text {
        /// Whether it takes several lines.
        multiline: bool,
        /// Whether it hides what is typed, which can't be filled: a file never
        /// holds a password.
        password: bool,
        /// Whether each character has a cell of its own, `max` of them.
        comb: bool,
        /// The most characters it takes.
        max: Option<usize>,
        /// Where its text goes.
        align: Align,
    },
    /// A check box.
    Check {
        /// The state that ticks it.
        on: String,
    },
    /// One of a group of radio buttons.
    Radio {
        /// The state that selects it.
        on: String,
        /// Whether choosing it again clears the group.
        clears: bool,
    },
    /// A button that holds no value.
    Push,
    /// A menu or a list.
    Choice {
        /// What there is to choose from.
        options: Arc<[Choice]>,
        /// Whether it is a list, open on the page, and not a menu.
        list: bool,
        /// Whether it also takes text that isn't an option.
        editable: bool,
        /// Whether several options can be chosen.
        multiple: bool,
        /// Where its text goes.
        align: Align,
    },
    /// A signature.
    Signature {
        /// Whether it is signed.
        signed: bool,
    },
}

/// Where a line of text goes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Align {
    /// At the left.
    #[default]
    Left,
    /// In the middle.
    Center,
    /// At the right.
    Right,
}

/// An option of a choice field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    /// What the field's value is when it is chosen, which no other option has.
    pub value: String,
    /// What it reads as.
    pub label: String,
}

/// The state of a button that is off.
pub const OFF: &str = "Off";

/// The file's form.
pub fn form(pdf: &Pdf) -> Form {
    let Some(catalog) = pdf.xref().get::<Dict<'_>>(pdf.xref().root_id()) else {
        return Form::default();
    };
    let acro = catalog.get::<Dict<'_>>("AcroForm");
    let perms = catalog.get::<Dict<'_>>("Perms");
    if acro.is_none() && perms.is_none() {
        return Form::default();
    }
    let acro = acro.unwrap_or_default();
    let perms = perms.unwrap_or_default();

    let certified = perms.get::<Dict<'_>>("DocMDP");
    let certification = certified.as_ref().map(|signature| {
        transforms(signature)
            .find(|(method, _)| method == b"DocMDP")
            .map_or(1, |(_, level)| level)
    });
    let mut signed = certified.is_some();
    let mut locked = false;
    for (field, signature) in signatures(pdf, &acro) {
        signed = true;
        locked |= field.contains_key("Lock")
            || transforms(&signature)
                .any(|(method, _)| method != b"DocMDP" || certification.is_none());
    }

    let widgets = widgets(pdf);
    let calculates = acro
        .get::<Array<'_>>("CO")
        .is_some_and(|order| order.raw_iter().next().is_some())
        || widgets.iter().any(|w| {
            w.inherited("AA")
                .and_then(Object::into_dict)
                .is_some_and(|aa| aa.contains_key("C"))
        });
    let fields: Vec<_> = widgets
        .iter()
        .filter_map(|widget| widget.field(&acro))
        .collect();
    signed |= fields
        .iter()
        .any(|f| f.control == Control::Signature { signed: true });
    Form {
        fields,
        signed,
        changes: match certification {
            _ if locked => Changes::Nothing,
            None | Some(3) => Changes::Any,
            Some(2) => Changes::Fields,
            Some(_) => Changes::Nothing,
        },
        extended: perms.contains_key("UR3") || perms.contains_key("UR"),
        xfa: acro.contains_key("XFA"),
        calculates,
    }
}

/// The transform methods a signature refers to, with the access permissions
/// each gives.
fn transforms(signature: &Dict<'_>) -> impl Iterator<Item = (Vec<u8>, i32)> {
    signature
        .get::<Array<'_>>("Reference")
        .into_iter()
        .flat_map(|list| list.iter::<Dict<'_>>().collect::<Vec<_>>())
        .map(|reference| {
            let method = reference.get::<Name<'_>>("TransformMethod");
            let level = reference
                .get::<Dict<'_>>("TransformParams")
                .and_then(|params| params.get::<i32>("P"))
                .unwrap_or(2);
            (
                method.map(|m| m.as_ref().to_vec()).unwrap_or_default(),
                level,
            )
        })
}

/// The signed signature fields, whether a page shows them or not, with their
/// signatures.
fn signatures<'a>(pdf: &'a Pdf, acro: &Dict<'a>) -> Vec<(Dict<'a>, Dict<'a>)> {
    let mut found = Vec::new();
    let mut seen = BTreeSet::new();
    let mut stack = vec![(acro.get::<Array<'_>>("Fields"), false)];
    while let Some((fields, inherits)) = stack.pop() {
        for id in fields.iter().flat_map(Array::raw_iter).filter_map(object) {
            if !seen.insert(id) {
                continue;
            }
            let Some(field) = pdf.xref().get::<Dict<'_>>(id) else {
                continue;
            };
            let signs = field
                .get::<Name<'_>>("FT")
                .map_or(inherits, |kind| kind.as_ref() == b"Sig");
            stack.push((field.get("Kids"), signs));
            if signs && let Some(signature) = field.get("V") {
                found.push((field, signature));
            }
        }
    }
    found
}

fn object(item: MaybeRef<Object<'_>>) -> Option<ObjectIdentifier> {
    item.as_obj_ref().map(Into::into)
}

/// The form's own dictionary, empty when there is none.
pub(crate) fn acro(pdf: &Pdf) -> Dict<'_> {
    pdf.xref()
        .get::<Dict<'_>>(pdf.xref().root_id())
        .and_then(|catalog| catalog.get("AcroForm"))
        .unwrap_or_default()
}

/// Every widget the pages of `pdf` list.
pub(crate) fn widgets(pdf: &Pdf) -> Vec<Widget<'_>> {
    let mut found = Vec::new();
    // A parent lists all its kids, so reading it for each is quadratic.
    let mut parents = BTreeMap::<ObjectIdentifier, Option<Dict<'_>>>::new();
    let mut lists = BTreeMap::<ObjectIdentifier, Arc<[Choice]>>::new();
    let mut states = BTreeMap::<(ObjectIdentifier, String), usize>::new();
    let mut twins = BTreeMap::new();
    for (page, entry) in pdf.pages().iter().enumerate() {
        let annots = entry.raw().get::<Array<'_>>("Annots");
        for id in annots.iter().flat_map(Array::raw_iter).filter_map(object) {
            let Some(dict) = pdf.xref().get::<Dict<'_>>(id) else {
                continue;
            };
            if dict.get::<Name<'_>>("Subtype").as_deref() != Some(b"Widget") {
                continue;
            }
            let mut chain = vec![(id, dict)];
            while chain.len() < DEPTH
                && let Some(parent) = chain.last().and_then(|(_, field)| field.get_ref("Parent"))
                && let parent = parent.into()
                && let Some(field) = parents
                    .entry(parent)
                    .or_insert_with(|| pdf.xref().get(parent))
            {
                chain.push((parent, field.clone()));
            }
            let list = chain.iter().find(|(_, field)| field.contains_key("Opt"));
            let options = list.map(|(id, field)| {
                let list = field.get_ref("Opt").map_or(*id, Into::into);
                lists.entry(list).or_insert_with(|| options(field)).clone()
            });
            let mut widget = Widget {
                id,
                page,
                chain,
                options: options.unwrap_or_default(),
                number: 0,
                twins: 0,
            };
            if let Some(state) = widget.state() {
                // A page can list a widget twice.
                widget.twins = *twins.entry(id).or_insert_with(|| {
                    let count = states.entry((widget.owner(), state)).or_default();
                    *count += 1;
                    *count - 1
                });
            }
            found.push(widget);
        }
    }
    let mut numbers = BTreeMap::new();
    let mut unused = BTreeMap::<ObjectIdentifier, usize>::new();
    for widget in found.iter_mut().filter(|widget| widget.state().is_none()) {
        let owner = widget.owner();
        widget.number = *numbers.entry(widget.id).or_insert_with(|| {
            let number = unused.entry(owner).or_default();
            while states.contains_key(&(owner, number.to_string())) {
                *number += 1;
            }
            *number += 1;
            *number - 1
        });
    }
    found
}

/// The entries of a field and its widgets that hold its value.
pub(crate) const VALUE: &[&[u8]] = &[b"V", b"I", b"RV", b"AP", b"AS"];

/// How far up a field's ancestors are read.
const DEPTH: usize = 64;

/// A widget annotation with the fields it belongs to.
pub(crate) struct Widget<'a> {
    pub(crate) id: ObjectIdentifier,
    page: usize,
    /// The widget, then its field and that field's ancestors.
    chain: Vec<(ObjectIdentifier, Dict<'a>)>,
    options: Arc<[Choice]>,
    /// What to call its state if it names none, which no other of the field's is called.
    number: usize,
    /// How many of the field's widgets before it have the same state when they are on.
    twins: usize,
}

impl<'a> Widget<'a> {
    pub(crate) fn dict(&self) -> &Dict<'a> {
        &self.chain[0].1
    }

    /// The nearest field with a name of its own, which holds the value.
    pub(crate) fn owner(&self) -> ObjectIdentifier {
        self.chain
            .iter()
            .find(|(_, field)| field.contains_key("T"))
            .map_or(self.id, |(id, _)| *id)
    }

    /// The entry of the widget or the nearest of its fields that has one.
    pub(crate) fn inherited(&self, key: &str) -> Option<Object<'a>> {
        self.chain.iter().find_map(|(_, field)| field.get(key))
    }

    fn flag_bits(&self) -> i32 {
        self.inherited("Ff").and_then(Object::into_i32).unwrap_or(0)
    }

    pub(crate) fn rect(&self) -> Rect {
        self.dict()
            .get::<hayro_syntax::object::Rect>("Rect")
            .map_or(Rect::ZERO, |r| Rect::new(r.x0, r.y0, r.x1, r.y1).abs())
    }

    /// How the field's text looks: its default appearance string.
    pub(crate) fn style(&self, acro: &Dict<'a>) -> Style {
        self.inherited("DA")
            .and_then(Object::into_string)
            .or_else(|| acro.get("DA"))
            .map(|s| Style::read(s.as_bytes()))
            .unwrap_or_default()
    }

    /// What kind of field this is.
    pub(crate) fn control(&self) -> Option<Control> {
        let bits = self.flag_bits();
        let has = |bit: u32| bits & (1 << (bit - 1)) != 0;
        let align = match self.inherited("Q").and_then(Object::into_i32) {
            Some(1) => Align::Center,
            Some(2) => Align::Right,
            _ => Align::Left,
        };
        Some(
            match self.inherited("FT").and_then(Object::into_name)?.as_ref() {
                b"Tx" => {
                    let max = self.inherited("MaxLen").and_then(Object::into_i32);
                    let max = max.and_then(|n| usize::try_from(n).ok());
                    Control::Text {
                        multiline: has(13),
                        password: has(14),
                        comb: has(25) && !has(13) && !has(14) && max.is_some_and(|n| n > 0),
                        max,
                        align,
                    }
                }
                b"Btn" if has(17) => Control::Push,
                b"Btn" if has(16) => Control::Radio {
                    on: match self.state() {
                        Some(state) if has(26) => state,
                        Some(state) => unique(state, self.twins),
                        None => self.number.to_string(),
                    },
                    clears: !has(15),
                },
                b"Btn" => Control::Check {
                    on: self.state().unwrap_or_else(|| "Yes".into()),
                },
                b"Ch" => Control::Choice {
                    options: self.options.clone(),
                    list: !has(18),
                    editable: has(18) && has(19),
                    multiple: !has(18) && has(22),
                    align,
                },
                b"Sig" => Control::Signature {
                    signed: self.inherited("V").and_then(Object::into_dict).is_some(),
                },
                _ => return None,
            },
        )
    }

    /// The state in which a button is on, by the appearances it has.
    fn state(&self) -> Option<String> {
        let appearances = self.dict().get::<Dict<'_>>("AP")?;
        ["N", "D"].iter().find_map(|key| {
            let states = appearances.get::<Dict<'_>>(key)?;
            let on = states.keys().find(|state| state.as_ref() != b"Off")?;
            Some(latin(on.as_ref()))
        })
    }

    /// Whether a button has the picture of being on, or another field that of
    /// its value.
    pub(crate) fn has_appearance(&self, control: &Control) -> bool {
        match control {
            Control::Check { on } | Control::Radio { on, .. } => self
                .dict()
                .get::<Dict<'_>>("AP")
                .and_then(|ap| ap.get::<Dict<'_>>("N"))
                .is_some_and(|states| {
                    name_bytes(written(on)).is_some_and(|on| states.get::<Stream<'_>>(on).is_some())
                }),
            _ => read::painted(self.dict()),
        }
    }

    fn values(&self, control: &Control) -> Vec<String> {
        match control {
            Control::Check { on } | Control::Radio { on, .. } => {
                let state = self.dict().get::<Name<'_>>("AS");
                let state = state.map_or_else(|| OFF.into(), |s| latin(s.as_ref()));
                vec![match state == written(on) {
                    true => on.clone(),
                    false => state,
                }]
            }
            Control::Push | Control::Signature { .. } => Vec::new(),
            _ => {
                let mut values = match self.inherited("V") {
                    Some(Object::Array(values)) => {
                        values.iter::<Object<'_>>().map(|v| text(&v)).collect()
                    }
                    Some(Object::Null(_)) | None => Vec::new(),
                    Some(value) => vec![text(&value)],
                };
                let rows = self.inherited("I").and_then(Object::into_array);
                let rows: Vec<_> = rows.iter().flat_map(|rows| rows.iter::<usize>()).collect();
                let mut chosen = BTreeMap::<&str, Vec<&String>>::new();
                for option in rows.iter().rev().filter_map(|&row| self.options.get(row)) {
                    let same = chosen.entry(written(&option.value)).or_default();
                    same.push(&option.value);
                }
                for value in &mut values {
                    if let Some(option) = chosen.get_mut(value.as_str()).and_then(Vec::pop) {
                        value.clone_from(option);
                    }
                }
                values
            }
        }
    }

    fn field(&self, acro: &Dict<'a>) -> Option<Field> {
        let control = self.control()?;
        let bits = self.flag_bits();
        let shown = self.dict().get::<u32>("F").unwrap_or(0);
        let mut names: Vec<_> = self
            .chain
            .iter()
            .filter_map(|(_, field)| field.get::<Object<'_>>("T"))
            .map(|name| text(&name))
            .collect();
        names.reverse();
        Some(Field {
            widget: self.id,
            object: self.owner(),
            page: self.page,
            rect: self.rect(),
            name: names.join("."),
            label: self.inherited("TU").map(|label| text(&label)),
            values: self.values(&control),
            size: self.style(acro).size,
            read_only: bits & 1 != 0
                || shown & flags::READ_ONLY != 0
                || control == Control::Signature { signed: true },
            required: bits & 2 != 0,
            hidden: shown & (flags::INVISIBLE | flags::HIDDEN | flags::NO_VIEW) != 0,
            has_appearance: self.has_appearance(&control),
            control,
        })
    }
}

/// The options `field` lists.
fn options(field: &Dict<'_>) -> Arc<[Choice]> {
    let mut seen = BTreeMap::<String, usize>::new();
    let options = field.get::<Array<'_>>("Opt");
    let options = options.iter().flat_map(|list| list.iter::<Object<'_>>());
    options
        .map(|option| {
            let (value, label) = match &option {
                Object::Array(pair) => {
                    let mut pair = pair.iter::<Object<'_>>().map(|o| text(&o));
                    let value = pair.next().unwrap_or_default();
                    let label = pair.next().unwrap_or_else(|| value.clone());
                    (value, label)
                }
                option => (text(option), text(option)),
            };
            let same = seen.entry(value.clone()).or_default();
            *same += 1;
            let value = unique(value, *same - 1);
            Choice { value, label }
        })
        .collect()
}

/// Between a value and its number among those that are written the same. No
/// state or option has it.
const APART: char = '\u{ffff}';

/// A value of its own for what has `twins` before it that are written the
/// same.
fn unique(value: String, twins: usize) -> String {
    match twins {
        0 => value,
        _ => format!("{value}{APART}{twins}"),
    }
}

/// How a value is written in the file.
pub(crate) fn written(value: &str) -> &str {
    value.split_once(APART).map_or(value, |(value, _)| value)
}

/// What a default appearance string sets.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Style {
    /// The name of the font among the form's resources.
    pub(crate) font: String,
    /// 0 when the text fits its widget.
    pub(crate) size: f32,
    /// The operator that sets the text's colour, with its operands.
    pub(crate) color: String,
}

impl Default for Style {
    fn default() -> Self {
        Self {
            font: String::new(),
            size: 0.0,
            color: "0 g".into(),
        }
    }
}

impl Style {
    fn read(appearance: &[u8]) -> Self {
        let mut style = Self::default();
        let mut operators = UntypedIter::new(appearance);
        while let Some(op) = operators.next() {
            let operands: Vec<_> = op.operands().collect();
            let numbers: Vec<f64> = operands
                .iter()
                .filter_map(|operand| match operand {
                    Object::Number(number) => Some(number.as_f64()),
                    _ => None,
                })
                .collect();
            match (op.operator.as_ref(), operands.as_slice()) {
                (b"Tf", [Object::Name(font), Object::Number(size)]) => {
                    style.font = latin(font.as_ref());
                    style.size = size.as_f32().abs();
                }
                (b"g" | b"rg" | b"k", all) if numbers.len() == all.len() => {
                    style.color = color(&numbers, false).unwrap_or(style.color);
                }
                _ => {}
            }
        }
        style
    }
}

/// The operator that paints in a colour of one, three or four components.
pub(crate) fn color(components: &[f64], stroke: bool) -> Option<String> {
    let operator = match (components.len(), stroke) {
        (1, false) => "g",
        (1, true) => "G",
        (3, false) => "rg",
        (3, true) => "RG",
        (4, false) => "k",
        (4, true) => "K",
        _ => return None,
    };
    let mut out = String::new();
    for component in components {
        out.push_str(&num(component.clamp(0.0, 1.0)));
        out.push(' ');
    }
    Some(out + operator)
}

fn text(object: &Object<'_>) -> String {
    match object {
        Object::String(s) => decode_text(s.as_bytes()),
        Object::Name(n) => latin(n.as_ref()),
        Object::Stream(s) => s.decoded().map(|b| decode_text(&b)).unwrap_or_default(),
        Object::Number(n) => num(n.as_f64()),
        _ => String::new(),
    }
}

/// A name, which needn't be UTF-8, as text that [`name_bytes`] reads back.
fn latin(name: &[u8]) -> String {
    name.iter().map(|&b| char::from(b)).collect()
}

/// The bytes of a name read as text.
pub(crate) fn name_bytes(name: &str) -> Option<Vec<u8>> {
    name.chars().map(|c| u8::try_from(c).ok()).collect()
}
