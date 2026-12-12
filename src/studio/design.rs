//! What an email is: sections of columns of blocks, as JSON. The visual
//! editor, the code editor and the API all edit this one document.
//!
//! [`BLOCKS`] is the only list of blocks and their properties. It checks
//! designs, reads the code editor's tags and builds the editor's forms.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::graph::Purpose;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Design {
    pub subject: String,
    /// The line mail apps show after the subject.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub preheader: String,
    /// `Name <address>`; by default the brand's, then the email provider's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub brand: Option<String>,
    /// Marketing email must offer a way to unsubscribe.
    pub purpose: Purpose,
    pub sections: Vec<Section>,
    /// A complete HTML document of your own, instead of sections.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub html: Option<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub css: String,
    /// The plain-text version. By default it is made from the HTML.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// The language this is written in.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub language: String,
    /// `{"de": {"subject": "...", "b4.text": "..."}}`: what differs.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub translations: BTreeMap<String, BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub experiment: Option<Experiment>,
    /// Example data for previews: `profile`, `event` and `vars`.
    #[serde(skip_serializing_if = "Value::is_null")]
    pub sample: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Experiment {
    /// The share of variant A, which is the design itself.
    pub weight: u32,
    /// B, C and so on. Each customer always gets the same one.
    pub variants: Vec<Variant>,
    #[serde(default)]
    pub metric: Metric,
    #[serde(default = "confidence")]
    pub confidence: f64,
    /// No winner before every variant reached this many people.
    #[serde(default = "people")]
    pub min_people: u32,
    /// `fixed` keeps the weights; `adaptive` sends more people the variant
    /// doing best as results come in. See `variants`.
    #[serde(default, skip_serializing_if = "is_fixed")]
    pub mode: Mode,
    /// In adaptive mode, the share of people still spread evenly over all
    /// variants, so a variant that started badly can recover.
    #[serde(default = "explore", skip_serializing_if = "is_explore")]
    pub explore_percent: u32,
}
fn explore() -> u32 {
    20
}
fn is_explore(n: &u32) -> bool {
    *n == 20
}
fn is_fixed(m: &Mode) -> bool {
    *m == Mode::Fixed
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Fixed,
    Adaptive,
}
fn confidence() -> f64 {
    0.95
}
fn people() -> u32 {
    500
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Metric {
    #[default]
    Clicked,
    Opened,
    Converted,
}

/// What is not set is as in the design.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Variant {
    pub name: String,
    pub weight: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preheader: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sections: Option<Vec<Section>>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Section {
    pub id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// A component from the library, in place of columns.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub component: Option<String>,
    /// By default the newest when the email is published.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<i32>,
    /// Values for the component's fields.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub fields: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub columns: Vec<Column>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub background: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub background_image: String,
    /// Pixels above and below, and at the sides.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub padding_y: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub padding_x: Option<u32>,
    /// Keep columns side by side on a phone.
    #[serde(skip_serializing_if = "is_false")]
    pub keep_columns: bool,
    /// Only someone who may approve emails can change it.
    #[serde(skip_serializing_if = "is_false")]
    pub locked: bool,
    #[serde(skip_serializing_if = "Show::is_all")]
    pub show_on: Show,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visible_if: Option<Rules>,
}
fn is_false(b: &bool) -> bool {
    !b
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Column {
    /// Percent. By default the columns share what is left.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    pub blocks: Vec<Block>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Show {
    #[default]
    All,
    Desktop,
    Mobile,
}
impl Show {
    fn is_all(&self) -> bool {
        *self == Show::All
    }
}

/// `type`, `id` and the properties [`BLOCKS`] lists for that type.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Block(pub Map<String, Value>);

impl Block {
    pub fn str(&self, name: &str) -> &str {
        self.0.get(name).and_then(Value::as_str).unwrap_or_default()
    }
    pub fn num(&self, name: &str) -> Option<u32> {
        self.0.get(name).and_then(Value::as_u64).map(|n| n as u32)
    }
    pub fn flag(&self, name: &str) -> bool {
        self.0.get(name).and_then(Value::as_bool).unwrap_or(false)
    }
    pub fn kind(&self) -> &str {
        self.str("type")
    }
    pub fn id(&self) -> &str {
        self.str("id")
    }
    pub fn rules(&self) -> Option<Rules> {
        serde_json::from_value(self.0.get("visible_if")?.clone()).ok()
    }
    pub fn items(&self) -> Vec<Block> {
        self.list("items")
    }
    pub fn list(&self, name: &str) -> Vec<Block> {
        self.0
            .get(name)
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default()
    }
}

// ---- Conditions ----

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rules {
    #[serde(default, rename = "match")]
    pub all_or_any: Match,
    pub rules: Vec<Rule>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Match {
    #[default]
    All,
    Any,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    /// As in Liquid: `customer.membership_tier`. Not used for audiences.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub field: String,
    pub op: Op,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub value: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    Equals,
    NotEquals,
    Contains,
    NotContains,
    Greater,
    Less,
    Exists,
    Missing,
    /// `value` is the audience's id.
    InAudience,
    NotInAudience,
}

/// A field as Liquid names it, such as `customer.tier` or `profile["a/b"].c`.
pub fn is_field(s: &str) -> bool {
    let name = |c: char| c.is_ascii_alphanumeric() || "_-".contains(c);
    let mut rest = s;
    loop {
        let n = rest.find(|c| !name(c)).unwrap_or(rest.len());
        if n == 0 || rest.starts_with(|c: char| c.is_ascii_digit() || c == '-') {
            return false;
        }
        rest = &rest[n..];
        while let Some(r) = rest.strip_prefix('[') {
            let Some((inside, after)) = r.split_once(']') else {
                return false;
            };
            let number = !inside.is_empty() && inside.bytes().all(|b| b.is_ascii_digit());
            let quoted = inside.len() > 2
                && ["\"", "'"].iter().any(|q| {
                    inside.starts_with(q)
                        && inside.ends_with(q)
                        && inside[1..inside.len() - 1].find(['"', '\'']).is_none()
                })
                && inside[1..inside.len() - 1]
                    .chars()
                    .all(|c| name(c) || "/@. :".contains(c));
            if !number && !quoted {
                return false;
            }
            rest = after;
        }
        match rest.strip_prefix('.') {
            Some(r) => rest = r,
            None => return rest.is_empty(),
        }
    }
}

/// A value written in Liquid. Text with both kinds of quote cannot be.
pub fn literal(v: &Value) -> Option<String> {
    match v {
        Value::Number(_) | Value::Bool(_) => Some(v.to_string()),
        Value::String(s) if s.contains("%}") || s.contains("}}") => None,
        Value::String(s) if !s.contains('"') => Some(format!("\"{s}\"")),
        Value::String(s) if !s.contains('\'') => Some(format!("'{s}'")),
        _ => None,
    }
}

impl Rules {
    pub fn check(&self) -> Result<(), String> {
        if self.rules.is_empty() || self.rules.len() > 20 {
            return Err("a condition needs 1 to 20 rules".into());
        }
        for r in &self.rules {
            let audience = matches!(r.op, Op::InAudience | Op::NotInAudience);
            if audience != r.field.is_empty() || (!audience && !is_field(&r.field)) {
                return Err(format!("'{}' is not a field such as customer.membership_tier", r.field));
            }
            if !matches!(r.op, Op::Exists | Op::Missing) && literal(&r.value).is_none() {
                return Err("a rule needs a value: a number, true, false or text with one kind of quote".into());
            }
            if matches!(r.op, Op::Greater | Op::Less) && !r.value.is_number() {
                return Err("'greater' and 'less' compare with a number".into());
            }
        }
        Ok(())
    }

    /// Liquid that sets `flag` to "yes" or "no".
    pub fn liquid(&self, flag: &str) -> String {
        let any = self.all_or_any == Match::Any;
        let mut out = format!("{{% assign {flag} = \"{}\" %}}", if any { "no" } else { "yes" });
        for r in &self.rules {
            let (field, value) = (&r.field, literal(&r.value).unwrap_or_default());
            let (guard, test, negate) = match r.op {
                Op::Equals => (field.as_str(), format!("{field} == {value}"), false),
                Op::NotEquals => (field.as_str(), format!("{field} == {value}"), true),
                Op::Contains => (field.as_str(), format!("{field} contains {value}"), false),
                Op::NotContains => (field.as_str(), format!("{field} contains {value}"), true),
                Op::Greater => (field.as_str(), format!("{field} > {value}"), false),
                Op::Less => (field.as_str(), format!("{field} < {value}"), false),
                Op::Exists => (field.as_str(), field.clone(), false),
                Op::Missing => (field.as_str(), field.clone(), true),
                Op::InAudience => ("audiences", format!("audiences contains {value}"), false),
                Op::NotInAudience => ("audiences", format!("audiences contains {value}"), true),
            };
            let (hit, miss) = if negate { ("no", "yes") } else { ("yes", "no") };
            let (turn, to) = if any { ("yes", "yes") } else { ("no", "no") };
            out.push_str(&format!(
                "{{% assign po_r = \"{miss}\" %}}{{% if {guard} %}}{{% if {test} %}}{{% assign po_r = \"{hit}\" %}}{{% endif %}}{{% endif %}}\
                 {{% if po_r == \"{turn}\" %}}{{% assign {flag} = \"{to}\" %}}{{% endif %}}"
            ));
        }
        out
    }
}

// ---- The blocks ----

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Is {
    /// One line of text, with Liquid.
    Line,
    /// Formatted text, with Liquid.
    Rich,
    /// Your own HTML.
    Code,
    Url,
    Image,
    Color,
    Number(u32, u32),
    Choice(&'static [&'static str]),
    Flag,
    /// A field such as `customer.interest`.
    Field,
    Items(&'static [Prop]),
    Blocks,
    Cases,
    Condition,
}

pub type Prop = (&'static str, &'static str, Is);
/// Type, label, group in the palette, properties, what a new one contains.
pub type Kind = (&'static str, &'static str, &'static str, &'static [Prop], &'static str);

pub const COMMON: &[Prop] = &[
    ("align", "Alignment", Is::Choice(&["left", "center", "right"])),
    ("padding_y", "Space above and below", Is::Number(0, 200)),
    ("padding_x", "Space at the sides", Is::Number(0, 200)),
    ("background", "Background", Is::Color),
    ("show_on", "Show on", Is::Choice(&["all", "desktop", "mobile"])),
    ("visible_if", "Show only if", Is::Condition),
];
const COLOR: Prop = ("color", "Text colour", Is::Color);
const SIZE: Prop = ("size", "Text size", Is::Number(8, 96));
const LINK: &[Prop] = &[("label", "Label", Is::Line), ("url", "Link", Is::Url)];
const SOCIAL: &[Prop] = &[
    ("label", "Label", Is::Line),
    ("url", "Link", Is::Url),
    ("image", "Picture instead of text", Is::Image),
];

pub const BLOCKS: &[Kind] = &[
    (
        "heading",
        "Heading",
        "Text",
        &[
            ("text", "Text", Is::Rich),
            ("level", "Level", Is::Number(1, 4)),
            SIZE,
            COLOR,
        ],
        r#"{"text": "A clear headline", "level": 1}"#,
    ),
    (
        "text",
        "Paragraph",
        "Text",
        &[("text", "Text", Is::Rich), SIZE, COLOR],
        r#"{"text": "<p>Write something worth reading.</p>"}"#,
    ),
    (
        "quote",
        "Quotation",
        "Text",
        &[
            ("text", "Text", Is::Rich),
            ("author", "Who said it", Is::Line),
            SIZE,
            COLOR,
        ],
        r#"{"text": "It just works.", "author": "A customer"}"#,
    ),
    (
        "image",
        "Image",
        "Media",
        &[
            ("src", "Image", Is::Image),
            ("alt", "Description (alt text)", Is::Line),
            ("href", "Link", Is::Url),
            ("width", "Width", Is::Number(1, 1200)),
            ("height", "Height", Is::Number(1, 4000)),
            ("radius", "Round corners", Is::Number(0, 600)),
        ],
        "{}",
    ),
    (
        "video",
        "Video thumbnail",
        "Media",
        &[
            ("src", "Thumbnail", Is::Image),
            ("alt", "Description (alt text)", Is::Line),
            ("href", "Link to the video", Is::Url),
            ("caption", "Caption", Is::Line),
        ],
        r#"{"caption": "Watch the video"}"#,
    ),
    (
        "button",
        "Button",
        "Action",
        &[
            ("text", "Text", Is::Line),
            ("href", "Link", Is::Url),
            ("color", "Button colour", Is::Color),
            ("text_color", "Text colour", Is::Color),
            ("radius", "Round corners", Is::Number(0, 60)),
            ("full_width", "Full width", Is::Flag),
            SIZE,
        ],
        r#"{"text": "Find out more", "align": "center"}"#,
    ),
    (
        "code",
        "Promotional code",
        "Action",
        &[("code", "Code", Is::Line), ("note", "Note", Is::Line), COLOR],
        r#"{"code": "WELCOME10", "align": "center"}"#,
    ),
    (
        "product",
        "Product card",
        "Shop",
        &[
            ("image", "Image", Is::Image),
            ("title", "Name", Is::Line),
            ("text", "Description", Is::Rich),
            ("amount", "Price", Is::Line),
            ("was", "Price before", Is::Line),
            ("currency", "Currency", Is::Line),
            ("href", "Link", Is::Url),
            ("button", "Button text", Is::Line),
        ],
        r#"{"title": "Product name", "amount": "19.90", "currency": "EUR", "button": "View"}"#,
    ),
    (
        "products",
        "Product grid",
        "Shop",
        &[
            ("source", "Products from", Is::Choice(&["catalogue", "event"])),
            ("list", "List in the event, such as event.items", Is::Field),
            ("category_from", "Category from a customer field", Is::Field),
            ("category", "Otherwise this category", Is::Line),
            ("limit", "At most", Is::Number(1, 12)),
            ("per_row", "Per row", Is::Number(1, 4)),
            ("button", "Button text", Is::Line),
        ],
        r#"{"source": "catalogue", "limit": 4, "per_row": 2, "button": "View"}"#,
    ),
    (
        "price",
        "Price",
        "Shop",
        &[
            ("amount", "Price", Is::Line),
            ("was", "Price before", Is::Line),
            ("currency", "Currency", Is::Line),
            SIZE,
            COLOR,
        ],
        r#"{"amount": "19.90", "currency": "EUR"}"#,
    ),
    (
        "logo",
        "Logo",
        "Header and footer",
        &[
            ("src", "Image instead of the brand's", Is::Image),
            ("href", "Link", Is::Url),
            ("width", "Width", Is::Number(16, 600)),
        ],
        r#"{"align": "center"}"#,
    ),
    (
        "navigation",
        "Navigation links",
        "Header and footer",
        &[("items", "Links", Is::Items(LINK)), COLOR, SIZE],
        r#"{"align": "center", "items": [{"label": "Shop", "url": "https://example.com"}]}"#,
    ),
    (
        "social",
        "Social links",
        "Header and footer",
        &[("items", "Links", Is::Items(SOCIAL)), COLOR, SIZE],
        r#"{"align": "center", "items": [{"label": "Instagram", "url": "https://instagram.com/"}]}"#,
    ),
    (
        "share",
        "Share buttons",
        "Header and footer",
        &[
            ("url", "Page to share", Is::Url),
            ("text", "Suggested text", Is::Line),
            ("networks", "Networks, separated by commas", Is::Line),
            COLOR,
            SIZE,
        ],
        r#"{"align": "center", "networks": "facebook, x, linkedin, whatsapp"}"#,
    ),
    (
        "address",
        "Postal address",
        "Header and footer",
        &[("text", "Address instead of the brand's", Is::Line), COLOR, SIZE],
        r#"{"align": "center"}"#,
    ),
    (
        "unsubscribe",
        "Unsubscribe and preferences",
        "Header and footer",
        &[
            ("text", "Unsubscribe text", Is::Line),
            ("preferences", "Preferences text", Is::Line),
            COLOR,
            SIZE,
        ],
        r#"{"align": "center", "text": "Unsubscribe", "preferences": "Choose what you get"}"#,
    ),
    (
        "divider",
        "Line",
        "Layout",
        &[
            ("color", "Colour", Is::Color),
            ("thickness", "Thickness", Is::Number(1, 20)),
        ],
        "{}",
    ),
    (
        "spacer",
        "Space",
        "Layout",
        &[("height", "Height", Is::Number(1, 400))],
        r#"{"height": 24}"#,
    ),
    (
        "choose",
        "Different content per customer",
        "Personal",
        &[
            ("cases", "Cases", Is::Cases),
            ("otherwise", "Everyone else", Is::Blocks),
        ],
        r#"{"cases": [{"visible_if": {"match": "all", "rules": [{"field": "customer.membership_tier", "op": "equals", "value": "Gold"}]},
            "blocks": [{"type": "text", "text": "<p>Welcome back, Gold member.</p>"}]}], "otherwise": [{"type": "text", "text": "<p>Welcome back.</p>"}]}"#,
    ),
    (
        "repeat",
        "Repeat for each item",
        "Personal",
        &[
            ("list", "List, such as event.items", Is::Field),
            ("limit", "At most", Is::Number(1, 50)),
            ("blocks", "Content, using item", Is::Blocks),
        ],
        r#"{"list": "event.items", "limit": 10, "blocks": [{"type": "text", "text": "<p>{{ item.name }}</p>"}]}"#,
    ),
    (
        "html",
        "Your own HTML",
        "Custom",
        &[("html", "HTML", Is::Code)],
        r#"{"html": "<p>Your HTML</p>"}"#,
    ),
];

pub fn kind(name: &str) -> Option<&'static Kind> {
    BLOCKS.iter().find(|k| k.0 == name)
}
pub fn props(k: &'static Kind) -> impl Iterator<Item = &'static Prop> {
    k.3.iter().chain(COMMON)
}

/// For the editor.
pub fn schema() -> Value {
    fn prop((name, label, is): &Prop) -> Value {
        let mut v = json!({"name": name, "label": label});
        let kind = match is {
            Is::Line => "line",
            Is::Rich => "rich",
            Is::Code => "code",
            Is::Url => "url",
            Is::Image => "image",
            Is::Color => "color",
            Is::Flag => "flag",
            Is::Field => "field",
            Is::Blocks => "blocks",
            Is::Cases => "cases",
            Is::Condition => "condition",
            Is::Number(min, max) => {
                (v["min"], v["max"]) = (json!(min), json!(max));
                "number"
            }
            Is::Choice(c) => {
                v["choices"] = json!(c);
                "choice"
            }
            Is::Items(p) => {
                v["props"] = p.iter().map(prop).collect();
                "items"
            }
        };
        v["is"] = json!(kind);
        v
    }
    let blocks: Vec<Value> = BLOCKS
        .iter()
        .map(|(name, label, group, props, new)| {
            json!({"type": name, "label": label, "group": group, "props": props.iter().map(prop).collect::<Vec<_>>(),
                "new": serde_json::from_str::<Value>(new).expect("a constant")})
        })
        .collect();
    json!({"blocks": blocks, "common": COMMON.iter().map(prop).collect::<Vec<_>>()})
}

// ---- Checking the shape ----

pub fn is_color(s: &str) -> bool {
    let hex = s
        .strip_prefix('#')
        .is_some_and(|h| [3, 6].contains(&h.len()) && h.bytes().all(|b| b.is_ascii_hexdigit()));
    hex || (!s.is_empty() && s.len() < 30 && s.bytes().all(|b| b.is_ascii_lowercase()))
}

fn check_prop(name: &str, is: Is, v: &Value, depth: usize) -> Result<(), String> {
    let wrong = |what: &str| Err(format!("'{name}' must be {what}"));
    match is {
        Is::Line | Is::Rich | Is::Code | Is::Url | Is::Image => match v {
            Value::String(_) => Ok(()),
            _ => wrong("text"),
        },
        Is::Color => match v.as_str() {
            Some(s) if s.is_empty() || is_color(s) => Ok(()),
            _ => wrong("a colour such as #1a73e8"),
        },
        Is::Flag if !v.is_boolean() => wrong("true or false"),
        Is::Number(min, max) if !v.as_u64().is_some_and(|n| (min as u64..=max as u64).contains(&n)) => {
            wrong(&format!("a whole number from {min} to {max}"))
        }
        Is::Choice(c) if !v.as_str().is_some_and(|s| c.contains(&s)) => wrong(&format!("one of {}", c.join(", "))),
        Is::Field if !v.as_str().is_some_and(|s| s.is_empty() || is_field(s)) => wrong("a field such as event.items"),
        Is::Condition => serde_json::from_value::<Rules>(v.clone())
            .map_err(|e| format!("'{name}': {e}"))?
            .check(),
        Is::Items(props) => {
            let items: Vec<Block> = serde_json::from_value(v.clone()).map_err(|e| format!("'{name}': {e}"))?;
            items
                .iter()
                .flat_map(|i| &i.0)
                .try_for_each(|(k, v)| match props.iter().find(|p| p.0 == k) {
                    Some(p) => check_prop(k, p.2, v, depth),
                    None => Err(format!("'{name}' has no '{k}'")),
                })
        }
        Is::Blocks => {
            let blocks: Vec<Block> = serde_json::from_value(v.clone()).map_err(|e| format!("'{name}': {e}"))?;
            blocks.iter().try_for_each(|b| b.check(depth + 1))
        }
        Is::Cases => {
            let cases: Vec<Block> = serde_json::from_value(v.clone()).map_err(|e| format!("'{name}': {e}"))?;
            if cases.is_empty() || cases.len() > 10 {
                return Err("'cases' needs 1 to 10 cases".into());
            }
            for c in &cases {
                if let Some(k) = c.0.keys().find(|k| !["visible_if", "blocks"].contains(&k.as_str())) {
                    return Err(format!("a case has no '{k}'"));
                }
                check_prop(
                    "visible_if",
                    Is::Condition,
                    c.0.get("visible_if").unwrap_or(&Value::Null),
                    depth,
                )?;
                check_prop("blocks", Is::Blocks, c.0.get("blocks").unwrap_or(&json!([])), depth)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

impl Block {
    fn check(&self, depth: usize) -> Result<(), String> {
        if depth > 4 {
            return Err("blocks are nested too deeply".into());
        }
        let k = kind(self.kind()).ok_or_else(|| format!("there is no block type '{}'", self.kind()))?;
        for (name, v) in self.0.iter().filter(|(n, _)| !["type", "id"].contains(&n.as_str())) {
            let p = props(k)
                .find(|p| p.0 == name)
                .ok_or_else(|| format!("a {} has no '{name}'", k.0))?;
            check_prop(name, p.2, v, depth).map_err(|e| format!("{}: {e}", self.id()))?;
        }
        Ok(())
    }

    /// Itself and every block inside it.
    pub fn walk(&mut self, f: &mut dyn FnMut(&mut Block)) {
        f(self);
        let go = |v: &mut Value, f: &mut dyn FnMut(&mut Block)| {
            if let Value::Array(a) = v {
                for item in a {
                    if let Value::Object(o) = item {
                        let mut b = Block(std::mem::take(o));
                        b.walk(f);
                        *o = b.0;
                    }
                }
            }
        };
        match self.kind() {
            "repeat" => self.0.get_mut("blocks").into_iter().for_each(|v| go(v, f)),
            "choose" => {
                self.0.get_mut("otherwise").into_iter().for_each(|v| go(v, f));
                if let Some(Value::Array(cases)) = self.0.get_mut("cases") {
                    cases
                        .iter_mut()
                        .filter_map(|c| c.get_mut("blocks"))
                        .for_each(|v| go(v, f));
                }
            }
            _ => {}
        }
    }
}

pub fn walk_blocks(sections: &mut [Section], f: &mut dyn FnMut(&mut Block)) {
    for c in sections.iter_mut().flat_map(|s| &mut s.columns) {
        c.blocks.iter_mut().for_each(|b| b.walk(f));
    }
}

impl Section {
    pub fn check(&self) -> Result<(), String> {
        if self.component.is_none() && !(1..=4).contains(&self.columns.len()) {
            return Err(format!("{}: a section has 1 to 4 columns", self.id));
        }
        if self.columns.iter().filter_map(|c| c.width).sum::<u32>() > 100 {
            return Err(format!("{}: the columns are wider than 100 percent", self.id));
        }
        if !self.background.is_empty() && !is_color(&self.background) {
            return Err(format!("{}: the background is not a colour such as #f4f4f5", self.id));
        }
        if self.padding_x.max(self.padding_y).is_some_and(|p| p > 200) {
            return Err(format!("{}: at most 200 pixels of space", self.id));
        }
        if let Some(r) = &self.visible_if {
            r.check()?;
        }
        self.columns.iter().flat_map(|c| &c.blocks).try_for_each(|b| b.check(0))
    }
}

/// Gives every section and block an id of its own. Ids stay as they are
/// when they can, because translations refer to them.
pub fn number(sections: &mut [Section], used: &mut BTreeSet<String>) {
    let good = |id: &str| !id.is_empty() && id.len() <= 40 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    let mut next = 0;
    let mut fix = |id: &str, prefix: &str| {
        if good(id) && used.insert(id.into()) {
            return id.to_string();
        }
        loop {
            next += 1;
            let id = format!("{prefix}{next}");
            if used.insert(id.clone()) {
                return id;
            }
        }
    };
    for s in sections.iter_mut() {
        s.id = fix(&s.id, "s");
    }
    walk_blocks(sections, &mut |b| {
        let id = fix(b.id(), "b");
        b.0.insert("id".into(), json!(id));
    });
}

impl Design {
    pub fn parse(raw: Value) -> Result<Design, String> {
        if raw.to_string().len() > 1024 * 1024 {
            return Err("the email is larger than 1 MB".into());
        }
        let mut d: Design = serde_json::from_value(raw).map_err(|e| e.to_string())?;
        // A variant's copy keeps its ids, so translations fit both.
        number(&mut d.sections, &mut BTreeSet::new());
        for s in d
            .experiment
            .iter_mut()
            .flat_map(|e| &mut e.variants)
            .filter_map(|v| v.sections.as_mut())
        {
            number(s, &mut BTreeSet::new());
        }
        d.check()?;
        Ok(d)
    }

    fn check(&self) -> Result<(), String> {
        if self.sections.len() > 100 {
            return Err("an email has at most 100 sections".into());
        }
        self.sections.iter().try_for_each(Section::check)?;
        if let Some(from) = &self.from {
            from.parse::<lettre::message::Mailbox>()
                .map_err(|_| format!("'{from}' is not an address such as Shop <hello@shop.example>"))?;
        }
        let code = |l: &str| (2..=20).contains(&l.len()) && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
        if let Some(l) = self
            .translations
            .keys()
            .chain([&self.language])
            .find(|l| !l.is_empty() && !code(l))
        {
            return Err(format!("'{l}' is not a language such as de or pt-BR"));
        }
        if let Some(e) = &self.experiment {
            if self.html.is_some() && e.variants.iter().any(|v| v.sections.is_some()) {
                return Err(
                    "an email written as one HTML document can only test the subject, preheader and sender".into(),
                );
            }
            if e.variants.is_empty()
                || e.variants.len() > 5
                || e.weight == 0
                || e.variants.iter().any(|v| v.weight == 0)
            {
                return Err("an experiment needs 1 to 5 variants beside A, and every weight above 0".into());
            }
            if e.mode == Mode::Adaptive && e.metric == Metric::Converted {
                return Err("an adaptive experiment steers by opens or clicks: conversions come in too late to steer by. Use clicked, or a fixed experiment".into());
            }
            if e.explore_percent > 100 {
                return Err("explore_percent is 0 to 100".into());
            }
            let names: BTreeSet<&str> = e.variants.iter().map(|v| v.name.trim()).chain(["A"]).collect();
            if names.len() != e.variants.len() + 1 || names.contains("") {
                return Err("every variant needs a name of its own, other than A".into());
            }
            if !(0.8..1.0).contains(&e.confidence) || e.min_people < 100 {
                return Err("confidence must be from 0.8 to below 1, and min_people at least 100".into());
            }
            for v in &e.variants {
                v.sections.iter().flatten().try_for_each(Section::check)?;
                if v.from
                    .as_ref()
                    .is_some_and(|f| f.parse::<lettre::message::Mailbox>().is_err())
                {
                    return Err(format!("variant {}: the sender is not valid", v.name));
                }
            }
        }
        Ok(())
    }

    /// This email with one variant's changes made.
    pub fn variant(&self, name: &str) -> Option<Design> {
        let mut d = self.clone();
        let e = d.experiment.take();
        if name == "A" {
            return Some(d);
        }
        let v = e?.variants.into_iter().find(|v| v.name == name)?;
        d.subject = v.subject.unwrap_or(d.subject);
        d.preheader = v.preheader.unwrap_or(d.preheader);
        d.from = v.from.or(d.from);
        d.sections = v.sections.unwrap_or(d.sections);
        Some(d)
    }

    /// This email with one language's texts put in.
    pub fn translated(&self, language: &str) -> Design {
        let mut d = self.clone();
        let Some(texts) = self.translations.get(language) else {
            return d;
        };
        d.language = language.into();
        if let Some(s) = texts.get("subject") {
            d.subject = s.clone();
        }
        if let Some(s) = texts.get("preheader") {
            d.preheader = s.clone();
        }
        walk_blocks(&mut d.sections, &mut |b| {
            let id = b.id().to_string();
            for (key, text) in texts {
                if let Some(prop) = key.strip_prefix(&id).and_then(|k| k.strip_prefix('.')) {
                    if b.0.get(prop).is_some_and(Value::is_string) {
                        b.0.insert(prop.into(), json!(text));
                    }
                }
            }
        });
        d
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_blocks_are_valid_and_mistakes_are_named() {
        let block = |b: Value| Design::parse(json!({"sections": [{"columns": [{"blocks": [b]}]}]}));
        for k in BLOCKS {
            let mut b: Value = serde_json::from_str(k.4).unwrap();
            b["type"] = json!(k.0);
            block(b).unwrap_or_else(|e| panic!("{}: {e}", k.0));
        }
        for (b, why) in [
            (json!({"type": "carousel"}), "no block type"),
            (json!({"type": "button", "link": "x"}), "has no 'link'"),
            (json!({"type": "image", "width": "20"}), "whole number"),
            (json!({"type": "text", "color": "red;x:y"}), "colour"),
            (
                json!({"type": "text", "visible_if": {"rules": [{"field": "a %} b", "op": "exists"}]}}),
                "not a field",
            ),
            (
                json!({"type": "text", "visible_if": {"rules": [{"field": "a", "op": "greater", "value": "5"}]}}),
                "number",
            ),
            (
                json!({"type": "text", "visible_if": {"rules": [{"field": "a", "op": "equals", "value": "%}"}]}}),
                "value",
            ),
            (json!({"type": "repeat", "blocks": [{"type": "x"}]}), "no block type"),
        ] {
            let e = block(b.clone()).unwrap_err();
            assert!(e.contains(why), "{b}: {e}");
        }
        for ok in [
            "customer.tier",
            "profile[\"core/person@1.0\"].name",
            "event.items[0].x",
            "a",
        ] {
            assert!(is_field(ok), "{ok}");
        }
        for no in [
            "",
            "a.",
            ".a",
            "a b",
            "a[",
            "a[]",
            "a['x\"]",
            "1a",
            "a%}",
            "a|b",
            "a[\"x%}\"]",
        ] {
            assert!(!is_field(no), "{no}");
        }
    }

    #[test]
    fn ids_are_unique_and_kept() {
        let text = |id: &str| json!({"type": "text", "id": id, "text": "x"});
        let d = Design::parse(
            json!({"sections": [{"id": "top", "columns": [{"blocks": [text("b1"), text("b1"), text("no good")]}]},
            {"columns": [{"blocks": [{"type": "repeat", "list": "event.x", "blocks": [text("b1")]}]}]}],
            "translations": {"de": {"b1.text": "ja", "subject": "S"}}}),
        )
        .unwrap();
        let mut ids = vec![];
        walk_blocks(&mut d.sections.clone(), &mut |b| ids.push(b.id().to_string()));
        assert_eq!(
            (ids.len(), ids.iter().collect::<BTreeSet<_>>().len()),
            (5, 5),
            "{ids:?}"
        );
        assert_eq!((d.sections[0].id.as_str(), ids[0].as_str()), ("top", "b1"));
        let de = d.translated("de");
        assert_eq!(
            (de.subject.as_str(), de.sections[0].columns[0].blocks[0].str("text")),
            ("S", "ja")
        );
        // Saved again, nothing moves.
        assert_eq!(Design::parse(json!(d)).unwrap(), d);
    }
}
