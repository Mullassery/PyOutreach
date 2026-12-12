//! Turns a design into HTML that mail apps understand: tables, inline
//! styles, and extra markup for Outlook. The result is still Liquid, filled
//! in per customer by `templates` at the moment of sending.
//!
//! The same design, library and [`VERSION`] always give the same HTML.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::design::{is_color, kind, props, walk_blocks, Block, Design, Is, Rules, Section, Show};
use super::html::{escape, liquid, to_text, tokens, Token};

/// Raised whenever the HTML for an unchanged design would change.
pub const VERSION: i32 = 1;
const PHONE: u32 = 600;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Brand {
    pub name: String,
    pub logo: String,
    pub site: String,
    /// `Name <address>`
    pub from: Option<String>,
    /// Many countries require it in marketing email.
    pub address: String,
    pub primary: String,
    pub secondary: String,
    pub text: String,
    pub muted: String,
    /// Around the email, and behind its content.
    pub background: String,
    pub surface: String,
    pub font: String,
    pub heading_font: String,
    pub button_text: String,
    pub button_radius: u32,
    pub width: u32,
    /// For mail apps in dark mode. Unset leaves it to the app.
    pub dark: Option<Dark>,
    /// Components every new email of this brand starts with.
    pub header: Option<String>,
    pub footer: Option<String>,
    /// Other brands may copy its emails and use its components.
    pub shared: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Dark {
    pub background: String,
    pub surface: String,
    pub text: String,
}

impl Default for Brand {
    fn default() -> Self {
        let s = String::from;
        Brand {
            name: String::new(),
            logo: String::new(),
            site: String::new(),
            from: None,
            address: String::new(),
            primary: s("#1f5eff"),
            secondary: s("#0f172a"),
            text: s("#1f2937"),
            muted: s("#6b7280"),
            background: s("#f3f4f6"),
            surface: s("#ffffff"),
            font: s("Arial, Helvetica, sans-serif"),
            heading_font: String::new(),
            button_text: s("#ffffff"),
            button_radius: 6,
            width: 600,
            dark: None,
            header: None,
            footer: None,
            shared: false,
        }
    }
}

impl Brand {
    pub fn check(&self) -> Result<(), String> {
        if self.name.trim().is_empty() {
            return Err("a brand needs a name".into());
        }
        let dark = self.dark.iter().flat_map(|d| [&d.background, &d.surface, &d.text]);
        let colors = [
            &self.primary,
            &self.secondary,
            &self.text,
            &self.muted,
            &self.background,
            &self.surface,
            &self.button_text,
        ];
        if let Some(c) = colors.into_iter().chain(dark).find(|c| !is_color(c)) {
            return Err(format!("'{c}' is not a colour such as #1a73e8"));
        }
        let font = |f: &str| f.len() < 200 && f.chars().all(|c| c.is_ascii_alphanumeric() || " ,'-".contains(c));
        if self.font.trim().is_empty() || !font(&self.font) || !font(&self.heading_font) {
            return Err("a font is a list such as Arial, 'Helvetica Neue', sans-serif".into());
        }
        if !(320..=800).contains(&self.width) || self.button_radius > 60 {
            return Err("width must be 320 to 800 and button_radius at most 60".into());
        }
        if let Some(f) = &self.from {
            f.parse::<lettre::message::Mailbox>()
                .map_err(|_| format!("'{f}' is not an address such as Shop <hello@shop.example>"))?;
        }
        Ok(())
    }
}

/// A reusable section. `[[headline]]` in its text is a field that each email
/// can fill in.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Component {
    pub name: String,
    pub brand: Option<String>,
    pub fields: Vec<Field>,
    pub section: Section,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Field {
    pub name: String,
    pub label: String,
    pub default: String,
}

impl Component {
    pub fn check(&mut self) -> Result<(), String> {
        if self.name.trim().is_empty() {
            return Err("a component needs a name".into());
        }
        if self.section.component.is_some() {
            return Err("a component cannot contain another".into());
        }
        let good = |n: &str| !n.is_empty() && n.len() <= 40 && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if let Some(f) = self.fields.iter().find(|f| !good(&f.name)) {
            return Err(format!("'{}' is not a field name: use letters, digits and _", f.name));
        }
        super::design::number(std::slice::from_mut(&mut self.section), &mut Default::default());
        self.section.check()
    }

    /// The section with the fields filled in. Its ids start with the
    /// section's that uses it, so they stay unique in the email.
    fn fill(&self, at: &Section) -> Section {
        let value = |text: &str, html: bool| {
            self.fields.iter().fold(text.to_string(), |t, f| {
                let v = at.fields.get(&f.name).filter(|v| !v.is_empty()).unwrap_or(&f.default);
                let v = if html { escape(v) } else { v.clone() };
                t.replace(&format!("[[{}]]", f.name), &v)
            })
        };
        fn put(v: &mut Value, is: Option<Is>, value: &dyn Fn(&str, bool) -> String) {
            match (v, is) {
                (Value::String(s), is) => *s = value(s, matches!(is, Some(Is::Rich | Is::Code))),
                (Value::Array(a), Some(Is::Items(props))) => {
                    a.iter_mut().filter_map(Value::as_object_mut).for_each(|o| {
                        o.iter_mut()
                            .for_each(|(k, v)| put(v, props.iter().find(|p| p.0 == k).map(|p| p.2), value))
                    })
                }
                _ => {}
            }
        }
        let mut s = self.section.clone();
        s.background_image = value(&s.background_image, false);
        walk_blocks(std::slice::from_mut(&mut s), &mut |b| {
            let k = kind(b.kind());
            for (name, v) in b.0.iter_mut().filter(|(n, _)| *n != "type") {
                if name == "id" {
                    *v = json!(format!("{}_{}", at.id, v.as_str().unwrap_or_default()));
                } else {
                    let is = k.and_then(|k| props(k).find(|p| p.0 == name)).map(|p| p.2);
                    put(v, is, &value);
                }
            }
        });
        s.id = at.id.clone();
        s.visible_if = at.visible_if.clone().or(s.visible_if);
        if at.show_on != Show::All {
            s.show_on = at.show_on;
        }
        s
    }
}

/// Everything a design refers to.
#[derive(Debug, Clone, Default)]
pub struct Library {
    pub brand: Brand,
    /// By key and the version asked for.
    pub components: HashMap<(String, Option<i32>), Component>,
}

/// Products to look up before filling in the template, as `products.<id>`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Products {
    pub id: String,
    pub source: String,
    pub list: String,
    pub category_from: String,
    pub category: String,
    pub limit: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Compiled {
    pub subject: String,
    pub preheader: String,
    pub from: Option<String>,
    pub html: String,
    pub text: String,
    pub products: Vec<Products>,
}

struct Compiler<'a> {
    brand: &'a Brand,
    /// For the editor: marked blocks, and personalisation shown as written.
    canvas: bool,
    flags: u32,
    products: Vec<Products>,
}

pub fn compile(d: &Design, lib: &Library, canvas: bool) -> Result<Compiled, String> {
    let mut c = Compiler {
        brand: &lib.brand,
        canvas,
        flags: 0,
        products: vec![],
    };
    let css = d.css.replace("</", "<\\/");
    let pre = preheader(&d.preheader);
    let html = match &d.html {
        Some(html) => {
            let lower = html.to_ascii_lowercase();
            let mut html = html.clone();
            // Later first, so the earlier position stays right.
            let body = lower
                .find("<body")
                .and_then(|i| lower[i..].find('>').map(|n| i + n + 1));
            html.insert_str(body.unwrap_or(0), &pre);
            if !css.is_empty() {
                html.insert_str(lower.find("</head>").unwrap_or(0), &format!("<style>{css}</style>"));
            }
            html
        }
        None => {
            let mut body = String::new();
            for s in &d.sections {
                let filled = match &s.component {
                    None => None,
                    Some(key) => Some(
                        lib.components
                            .get(&(key.clone(), s.version))
                            .ok_or_else(|| format!("{}: there is no component '{key}'", s.id))?
                            .fill(s),
                    ),
                };
                body.push_str(&c.section(filled.as_ref().unwrap_or(s)));
            }
            c.page(d, &pre, &body, &css)
        }
    };
    let html = if css.is_empty() && d.html.is_none() {
        html
    } else {
        inline(&html)?
    };
    let text = match &d.text {
        Some(t) => t.clone(),
        None => to_text(&html),
    };
    Ok(Compiled {
        subject: d.subject.clone(),
        preheader: d.preheader.clone(),
        from: d.from.clone().or_else(|| lib.brand.from.clone()),
        html: html.replace(" data-no-text=\"\"", "").replace(" data-no-text", ""),
        text,
        products: c.products,
    })
}

/// Shown by mail apps after the subject, and followed by invisible filler so
/// that they do not add the first words of the email.
fn preheader(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    format!(
        "<div data-no-text style=\"display:none;max-height:0;overflow:hidden;mso-hide:all;font-size:1px;line-height:1px;opacity:0\">{}{}</div>",
        escape(text),
        "&nbsp;&zwnj;".repeat(60)
    )
}

/// Copies the rules of `<style>` onto the elements, for mail apps that drop
/// it. The block stays too, for phones and dark mode.
fn inline(html: &str) -> Result<String, String> {
    let mut kept: Vec<String> = vec![];
    let mut out = String::with_capacity(html.len());
    for (a, b, t) in tokens(html) {
        if matches!(t, Token::Other(_)) {
            out.push_str(&html[a..b]);
            continue;
        }
        let text = matches!(t, Token::Text(_));
        let mut at = a;
        while at < b {
            let Some(n) = liquid(&html[at..b]) else {
                let c = html[at..].chars().next().expect("not at the end");
                out.push(c);
                at += c.len_utf8();
                continue;
            };
            // A comment may stand anywhere, even between table rows.
            let id = kept.len();
            if text && html[at..].starts_with("{%") {
                out.push_str(&format!("<!--polq{id}x-->"));
            } else {
                out.push_str(&format!("polq{id}x"));
            }
            kept.push(html[at..at + n].to_string());
            at += n;
        }
    }
    let options = css_inline::InlineOptions {
        load_remote_stylesheets: false,
        keep_style_tags: true,
        ..Default::default()
    };
    let mut done = css_inline::CSSInliner::new(options)
        .inline(&out)
        .map_err(|e| format!("the CSS could not be applied: {e}"))?;
    for (id, tag) in kept.iter().enumerate().rev() {
        for mark in [
            format!("<!--polq{id}x-->"),
            format!("polq{id}x=\"\""),
            format!("polq{id}x"),
        ] {
            done = done.replace(&mark, tag);
        }
    }
    Ok(done)
}

/// Adds inline styles to an author's formatted text.
fn style_tags(html: &str, styles: &[(&str, String)]) -> String {
    let mut out = String::with_capacity(html.len() * 2);
    for (a, b, t) in tokens(html) {
        let style = match &t {
            Token::Open { name, .. } => styles.iter().find(|s| s.0 == name),
            _ => None,
        };
        let raw = &html[a..b];
        match style {
            Some((name, style)) => {
                let rest = &raw[1 + name.len()..];
                let own = t.attr("style").unwrap_or_default();
                if own.is_empty() {
                    out.push_str(&format!("<{} style=\"{style}\"{rest}", &raw[1..1 + name.len()]));
                } else {
                    // The author's own style comes later and wins.
                    out.push_str(&raw.replacen(own, &format!("{style};{own}"), 1));
                }
            }
            None => out.push_str(raw),
        }
    }
    out
}

fn percent(s: &str) -> String {
    let (mut out, mut at) = (String::new(), 0);
    while at < s.len() {
        if let Some(n) = liquid(&s[at..]) {
            let tag = &s[at..at + n];
            match tag.strip_prefix("{{").and_then(|t| t.strip_suffix("}}")) {
                Some(t) => out.push_str(&format!("{{{{{t}| url_encode }}}}")),
                None => out.push_str(tag),
            }
            at += n;
            continue;
        }
        let c = s[at..].chars().next().expect("not at the end");
        let mut buffer = [0; 4];
        for b in c.encode_utf8(&mut buffer).bytes() {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                out.push(b as char);
            } else {
                out.push_str(&format!("%{b:02X}"));
            }
        }
        at += c.len_utf8();
    }
    out
}

/// `{{ event.total }}`, `19.90` or `event.total` as a Liquid expression.
fn expression(s: &str) -> Option<String> {
    let s = s.trim();
    if let Some(inner) = s.strip_prefix("{{").and_then(|t| t.strip_suffix("}}")) {
        return (!inner.contains("{{")).then(|| inner.trim().to_string());
    }
    s.parse::<f64>().ok().filter(|n| n.is_finite()).map(|_| s.to_string())
}

impl Compiler<'_> {
    /// Text an author typed, in HTML. The editor shows its Liquid.
    fn line(&self, s: &str) -> String {
        if !self.canvas {
            return escape(s);
        }
        ["&", "<", ">", "\""]
            .iter()
            .zip(["&amp;", "&lt;", "&gt;", "&quot;"])
            .fold(s.to_string(), |s, (c, e)| s.replace(c, e))
    }
    fn mark(&self, id: &str) -> String {
        if self.canvas {
            format!(" data-po=\"{id}\"")
        } else {
            String::new()
        }
    }
    fn when(&mut self, rules: Option<&Rules>, content: String) -> String {
        match rules.filter(|_| !self.canvas) {
            None => content,
            Some(r) => {
                self.flags += 1;
                let flag = format!("po_if{}", self.flags);
                format!("{}{{% if {flag} == \"yes\" %}}{content}{{% endif %}}", r.liquid(&flag))
            }
        }
    }

    fn page(&self, d: &Design, pre: &str, body: &str, css: &str) -> String {
        let b = self.brand;
        let lang = if d.language.is_empty() { "en" } else { &d.language };
        let dark = b.dark.as_ref().map_or(String::new(), |k| {
            format!(
                "@media (prefers-color-scheme:dark){{.po-page{{background:{0}!important}}.po-card{{background:{1}!important}}.po-text{{color:{2}!important}}}}",
                k.background, k.surface, k.text
            )
        });
        format!(
            "<!doctype html>\n<html lang=\"{lang}\" xmlns=\"http://www.w3.org/1999/xhtml\" xmlns:v=\"urn:schemas-microsoft-com:vml\" xmlns:o=\"urn:schemas-microsoft-com:office:office\">\n\
             <head>\n<meta charset=\"utf-8\">\n<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
             <meta name=\"x-apple-disable-message-reformatting\">\n<meta name=\"color-scheme\" content=\"{scheme}\">\n<meta name=\"supported-color-schemes\" content=\"{scheme}\">\n\
             <title>{title}</title>\n<!--[if mso]><xml><o:OfficeDocumentSettings><o:PixelsPerInch>96</o:PixelsPerInch></o:OfficeDocumentSettings></xml><![endif]-->\n\
             <style>body{{margin:0;padding:0}}table{{border-collapse:collapse}}img{{border:0;max-width:100%}}.po-m{{display:none}}\
             @media only screen and (max-width:{phone}px){{.po-col{{max-width:100%!important}}.po-d{{display:none!important}}\
             tr.po-m{{display:table-row!important}}table.po-m{{display:table!important}}}}{dark}</style>\n{css}\
             </head>\n<body class=\"po-page\" style=\"margin:0;padding:0;background:{bg};-webkit-text-size-adjust:100%\">{pre}\n\
             <table role=\"presentation\" class=\"po-page\" width=\"100%\" cellpadding=\"0\" cellspacing=\"0\" border=\"0\" bgcolor=\"{bg}\" style=\"background:{bg}\"><tr><td align=\"center\" style=\"padding:24px 0\">\n{body}</td></tr></table>\n</body>\n</html>\n",
            scheme = if b.dark.is_some() { "light dark" } else { "light" },
            title = self.line(&d.subject),
            phone = PHONE,
            css = if css.is_empty() { String::new() } else { format!("<style>{css}</style>\n") },
            bg = b.background,
        )
    }

    fn section(&mut self, s: &Section) -> String {
        let width = self.brand.width;
        let (py, px) = (s.padding_y.unwrap_or(16), s.padding_x.unwrap_or(24));
        let inner = width.saturating_sub(2 * px).max(100);
        let set: u32 = s.columns.iter().filter_map(|c| c.width).sum();
        let free = s.columns.iter().filter(|c| c.width.is_none()).count().max(1) as u32;
        let widths: Vec<u32> = s
            .columns
            .iter()
            .map(|c| inner * c.width.unwrap_or(100u32.saturating_sub(set) / free) / 100)
            .collect();
        let mut columns = String::new();
        let many = s.columns.len() > 1;
        for (i, (c, w)) in s.columns.iter().zip(&widths).enumerate() {
            let rows: String = c.blocks.iter().map(|b| self.block(b, *w)).collect();
            let rows = if rows.is_empty() && self.canvas {
                format!("<tr><td data-po-empty=\"{i}\" height=\"48\">&nbsp;</td></tr>")
            } else {
                rows
            };
            let table = format!("<table role=\"presentation\" width=\"100%\" cellpadding=\"0\" cellspacing=\"0\" border=\"0\">{rows}</table>");
            if s.keep_columns && many {
                columns.push_str(&format!(
                    "<td width=\"{w}\" valign=\"top\" style=\"vertical-align:top\">{table}</td>"
                ));
            } else if many {
                columns.push_str(&format!(
                    "<!--[if mso]><td width=\"{w}\" valign=\"top\"><![endif]--><div class=\"po-col\" style=\"display:inline-block;width:100%;max-width:{w}px;vertical-align:top\">{table}</div><!--[if mso]></td><![endif]-->"
                ));
            } else {
                columns.push_str(&table);
            }
        }
        let open = format!(
            "<table role=\"presentation\" width=\"{inner}\" cellpadding=\"0\" cellspacing=\"0\" border=\"0\"><tr>"
        );
        let columns = match (many, s.keep_columns) {
            (false, _) => columns,
            (_, true) => format!("<table role=\"presentation\" width=\"100%\" cellpadding=\"0\" cellspacing=\"0\" border=\"0\"><tr>{columns}</tr></table>"),
            _ => format!("<!--[if mso]>{open}<![endif]-->{columns}<!--[if mso]></tr></table><![endif]-->"),
        };
        let own = !s.background.is_empty();
        let bg = if own { &s.background } else { &self.brand.surface };
        let image = self.line(&s.background_image);
        // Outlook shows the plain colour behind a background image.
        let picture = if image.is_empty() {
            String::new()
        } else {
            format!(
                ";background-image:url('{}');background-size:cover;background-position:center",
                image.replace('\'', "%27")
            )
        };
        let (class, hidden) = match s.show_on {
            Show::All => ("", ""),
            Show::Desktop => (" po-d", ""),
            Show::Mobile => (" po-m", "display:none;"),
        };
        let card = if own || !image.is_empty() { "" } else { " po-card" };
        let html = format!(
            "<!--[if mso]><table role=\"presentation\" align=\"center\" width=\"{width}\" cellpadding=\"0\" cellspacing=\"0\" border=\"0\"><tr><td><![endif]-->\
             <table{mark} role=\"presentation\" class=\"po-section{card}{class}\" align=\"center\" width=\"100%\" cellpadding=\"0\" cellspacing=\"0\" border=\"0\" bgcolor=\"{bg}\" \
             style=\"{hidden}max-width:{width}px;margin:0 auto;background-color:{bg}{picture}\"><tr><td align=\"left\" style=\"padding:{py}px {px}px;font-size:0\">{columns}</td></tr></table>\
             <!--[if mso]></td></tr></table><![endif]-->\n",
            mark = self.mark(&s.id),
        );
        self.when(s.visible_if.as_ref(), only(s.show_on, html))
    }

    fn block(&mut self, b: &Block, width: u32) -> String {
        let show = match b.str("show_on") {
            "desktop" => Show::Desktop,
            "mobile" => Show::Mobile,
            _ => Show::All,
        };
        let (py, px) = (b.num("padding_y").unwrap_or(8), b.num("padding_x").unwrap_or(0));
        let room = width.saturating_sub(2 * px).max(40);
        // These bring rows of their own.
        let rows = match b.kind() {
            "choose" => Some(self.choose(b, room)),
            "repeat" => Some(self.repeat(b, room)),
            _ => None,
        };
        let html = match rows {
            Some(rows) => rows,
            None => {
                let align = match b.str("align") {
                    "" => "left",
                    a => a,
                };
                let bg = b.str("background");
                let (attr, css) = if bg.is_empty() {
                    (String::new(), String::new())
                } else {
                    (format!(" bgcolor=\"{bg}\""), format!("background:{bg};"))
                };
                let (class, hidden) = match show {
                    Show::All => ("", ""),
                    Show::Desktop => (" class=\"po-d\"", ""),
                    Show::Mobile => (" class=\"po-m\"", " style=\"display:none\""),
                };
                format!(
                    "<tr{}{class}{hidden}><td align=\"{align}\"{attr} style=\"{css}padding:{py}px {px}px;text-align:{align};font-family:{};font-size:16px;line-height:1.5\">{}</td></tr>",
                    self.mark(b.id()),
                    self.brand.font,
                    self.content(b, room),
                )
            }
        };
        self.when(b.rules().as_ref(), only(show, html))
    }

    fn choose(&mut self, b: &Block, width: u32) -> String {
        let mut rows = String::new();
        let otherwise: String = b.list("otherwise").iter().map(|b| self.block(b, width)).collect();
        if self.canvas {
            for (i, case) in b.list("cases").iter().enumerate() {
                rows.push_str(&format!(
                    "<tr{} data-po-case=\"{i}\"><td data-po-note style=\"font:11px Arial\">Case {}</td></tr>",
                    self.mark(b.id()),
                    i + 1
                ));
                rows.extend(case.list("blocks").iter().map(|b| self.block(b, width)));
            }
            rows.push_str(&format!(
                "<tr{}><td data-po-note style=\"font:11px Arial\">Everyone else</td></tr>",
                self.mark(b.id())
            ));
            return rows + &otherwise;
        }
        // From the last case backwards, so the first that fits wins.
        b.list("cases").iter().rev().fold(otherwise, |rest, case| {
            let inner: String = case.list("blocks").iter().map(|b| self.block(b, width)).collect();
            self.flags += 1;
            let flag = format!("po_if{}", self.flags);
            let rules = case.rules().map(|r| r.liquid(&flag)).unwrap_or_default();
            format!("{rules}{{% if {flag} == \"yes\" %}}{inner}{{% else %}}{rest}{{% endif %}}")
        })
    }

    fn repeat(&mut self, b: &Block, width: u32) -> String {
        let inner: String = b.list("blocks").iter().map(|b| self.block(b, width)).collect();
        if self.canvas {
            return format!(
                "<tr{}><td data-po-note style=\"font:11px Arial\">For each of {}</td></tr>{inner}",
                self.mark(b.id()),
                self.line(b.str("list"))
            );
        }
        let (list, limit) = (b.str("list"), b.num("limit").unwrap_or(20));
        if list.is_empty() {
            return String::new();
        }
        format!("{{% if {list} %}}{{% for item in {list} limit:{limit} %}}{inner}{{% endfor %}}{{% endif %}}")
    }

    fn href(&self, url: &str, style: &str, content: &str) -> String {
        if url.is_empty() {
            content.into()
        } else {
            format!(
                "<a href=\"{}\" target=\"_blank\" style=\"{style}\">{content}</a>",
                self.line(url)
            )
        }
    }

    fn image(&self, src: &str, alt: &str, width: u32, more: &str) -> String {
        if src.is_empty() {
            return if self.canvas {
                format!("<div data-po-note style=\"width:{width}px;max-width:100%;padding:32px 0;background:#e5e7eb;text-align:center;font:13px Arial\">Choose an image</div>")
            } else {
                String::new()
            };
        }
        format!(
            "<img src=\"{}\" alt=\"{}\" width=\"{width}\" style=\"display:inline-block;width:100%;max-width:{width}px;border:0;vertical-align:middle;{more}\">",
            self.line(src),
            self.line(alt)
        )
    }

    fn button(&self, text: &str, href: &str, b: &Block, align: &str) -> String {
        let or = |v: &str, d: &str| if v.is_empty() { d.to_string() } else { v.to_string() };
        let (bg, fg) = (
            or(b.str("button_color"), &self.brand.primary),
            or(b.str("text_color"), &self.brand.button_text),
        );
        let bg = if b.kind() == "button" {
            or(b.str("color"), &bg)
        } else {
            bg
        };
        let radius = b
            .num("radius")
            .filter(|_| b.kind() == "button")
            .unwrap_or(self.brand.button_radius);
        let size = b.num("size").unwrap_or(16);
        let (width, show) = if b.flag("full_width") {
            (" width=\"100%\"", "block")
        } else {
            ("", "inline-block")
        };
        format!(
            "<table role=\"presentation\"{width} align=\"{align}\" cellpadding=\"0\" cellspacing=\"0\" border=\"0\" style=\"display:inline-table\"><tr><td align=\"center\" bgcolor=\"{bg}\" style=\"border-radius:{radius}px;background:{bg};mso-padding-alt:12px 24px\">{}</td></tr></table>",
            format_args!(
                "<a href=\"{}\" target=\"_blank\" style=\"display:{show};padding:12px 24px;font-family:{};font-size:{size}px;line-height:1.25;font-weight:bold;color:{fg};text-decoration:none;border-radius:{radius}px\">{}</a>",
                self.line(href), self.brand.font, self.line(text)
            )
        )
    }

    fn money(&self, amount: &str, currency: &str) -> String {
        if amount.is_empty() {
            return String::new();
        }
        if self.canvas {
            return self.line(&format!("{amount} {currency}"));
        }
        let code = currency.trim();
        let currency = match expression(code) {
            Some(e) => e,
            None if code.chars().all(|c| c.is_ascii_alphabetic()) => format!("\"{code}\""),
            None => return escape(&format!("{amount} {currency}")),
        };
        match expression(amount) {
            Some(a) => format!("{{{{ {a} | money: {currency} }}}}"),
            None => escape(amount),
        }
    }
    fn price(&self, b: &Block, size: u32, color: &str) -> String {
        let now = self.money(b.str("amount"), b.str("currency"));
        let was = self.money(b.str("was"), b.str("currency"));
        let was = if was.is_empty() {
            was
        } else {
            format!(
                " <span style=\"font-size:{}px;color:{};text-decoration:line-through\">{was}</span>",
                size * 4 / 5,
                self.brand.muted
            )
        };
        format!("<span class=\"po-text\" style=\"font-size:{size}px;font-weight:bold;color:{color}\">{now}</span>{was}")
    }

    fn links(&self, items: &[(String, String, String)], color: &str, size: u32) -> String {
        let links: Vec<String> = items
            .iter()
            .map(|(label, url, image)| {
                let style = format!("font-size:{size}px;color:{color};text-decoration:underline");
                let shown = if image.is_empty() {
                    self.line(label)
                } else {
                    format!(
                        "<img src=\"{}\" alt=\"{}\" width=\"32\" height=\"32\" style=\"border:0\">",
                        self.line(image),
                        self.line(label)
                    )
                };
                self.href(url, &style, &shown)
            })
            .collect();
        links.join(" <span style=\"font-size:12px\">&nbsp;&nbsp;</span> ")
    }

    fn content(&mut self, b: &Block, width: u32) -> String {
        let brand = self.brand;
        let or = |v: &str, d: &str| if v.is_empty() { d.to_string() } else { v.to_string() };
        let color = or(b.str("color"), &brand.text);
        let own_color = if b.str("color").is_empty() {
            " class=\"po-text\""
        } else {
            ""
        };
        let muted = or(b.str("color"), &brand.muted);
        let align = or(b.str("align"), "left");
        let size = |d: u32| b.num("size").unwrap_or(d);
        let rich = |html: &str, size: u32| {
            style_tags(
                html,
                &[
                    ("a", format!("color:{};text-decoration:underline", brand.primary)),
                    ("p", format!("margin:0 0 {}px", size / 2)),
                    ("ul", "margin:0 0 8px;padding-left:24px".into()),
                    ("ol", "margin:0 0 8px;padding-left:24px".into()),
                ],
            )
        };
        match b.kind() {
            "heading" => {
                let level = b.num("level").unwrap_or(1);
                let px = size([30, 24, 20, 17][(level as usize - 1).min(3)]);
                let font = or(&brand.heading_font, &brand.font);
                format!(
                    "<h{level}{own_color} style=\"margin:0;font-family:{font};font-size:{px}px;line-height:1.25;color:{color}\">{}</h{level}>",
                    rich(b.str("text"), px)
                )
            }
            "text" => format!(
                "<div{own_color} style=\"font-size:{0}px;line-height:1.5;color:{color}\">{1}</div>",
                size(16),
                rich(b.str("text"), size(16))
            ),
            "quote" => {
                let who = b.str("author");
                let who = if who.is_empty() { String::new() } else {
                    format!("<div style=\"margin-top:8px;font-size:14px;color:{}\">{}</div>", brand.muted, self.line(who))
                };
                format!(
                    "<blockquote{own_color} style=\"margin:0;padding:4px 0 4px 16px;border-left:4px solid {};font-size:{}px;color:{color}\">{}{who}</blockquote>",
                    brand.primary, size(18), rich(b.str("text"), size(18))
                )
            }
            "image" => {
                let radius = b.num("radius").map_or(String::new(), |r| format!("border-radius:{r}px;"));
                let height = b.num("height").map_or("height:auto;".into(), |h| format!("height:{h}px;object-fit:cover;"));
                let w = b.num("width").unwrap_or(width).min(width);
                self.href(b.str("href"), "text-decoration:none", &self.image(b.str("src"), b.str("alt"), w, &(radius + &height)))
            }
            "video" => {
                let caption = b.str("caption");
                let image = self.image(b.str("src"), b.str("alt"), width, "height:auto;");
                let caption = if caption.is_empty() { String::new() } else {
                    format!("<span style=\"display:block;padding-top:8px;font-size:15px;font-weight:bold;color:{}\">&#9654; {}</span>", brand.primary, self.line(caption))
                };
                self.href(b.str("href"), "text-decoration:none", &(image + &caption))
            }
            "button" => self.button(b.str("text"), b.str("href"), b, &align),
            "code" => {
                let note = b.str("note");
                let note = if note.is_empty() { String::new() } else {
                    format!("<div style=\"margin-top:8px;font-size:13px;color:{}\">{}</div>", brand.muted, self.line(note))
                };
                format!(
                    "<span style=\"display:inline-block;padding:12px 24px;border:2px dashed {0};font-family:Courier New,monospace;font-size:22px;font-weight:bold;letter-spacing:2px;color:{1}\">{2}</span>{note}",
                    brand.primary, color, self.line(b.str("code"))
                )
            }
            "price" => self.price(b, size(24), &color),
            "product" => {
                let mut out = String::new();
                if !b.str("image").is_empty() || self.canvas {
                    let image = self.image(b.str("image"), b.str("title"), width, "height:auto;border-radius:4px;");
                    out.push_str(&self.href(b.str("href"), "text-decoration:none", &image));
                }
                out.push_str(&format!(
                    "<div class=\"po-text\" style=\"padding-top:12px;font-size:18px;font-weight:bold;color:{}\">{}</div>",
                    brand.text, self.line(b.str("title"))
                ));
                if !b.str("text").is_empty() {
                    out.push_str(&format!("<div style=\"font-size:14px;color:{}\">{}</div>", brand.muted, rich(b.str("text"), 14)));
                }
                if !b.str("amount").is_empty() {
                    out.push_str(&format!("<div style=\"padding:8px 0\">{}</div>", self.price(b, 18, &brand.text)));
                }
                if !b.str("button").is_empty() {
                    out.push_str(&self.button(b.str("button"), b.str("href"), b, &align));
                }
                out
            }
            "products" => self.grid(b, width),
            "logo" => {
                let w = b.num("width").unwrap_or(160).min(width);
                let image = self.image(&or(b.str("src"), &brand.logo), &brand.name, w, "height:auto;");
                self.href(&or(b.str("href"), &brand.site), "text-decoration:none", &image)
            }
            "navigation" | "social" => {
                let items: Vec<_> = b.items().iter().map(|i| (i.str("label").into(), i.str("url").into(), i.str("image").into())).collect();
                self.links(&items, &color, size(14))
            }
            "share" => {
                let (url, text) = (percent(b.str("url")), percent(b.str("text")));
                let items: Vec<_> = b
                    .str("networks")
                    .split(',')
                    .filter_map(|n| {
                        let (label, to) = match n.trim().to_ascii_lowercase().as_str() {
                            "facebook" => ("Facebook", format!("https://www.facebook.com/sharer/sharer.php?u={url}")),
                            "x" | "twitter" => ("X", format!("https://twitter.com/intent/tweet?url={url}&text={text}")),
                            "linkedin" => ("LinkedIn", format!("https://www.linkedin.com/sharing/share-offsite/?url={url}")),
                            "whatsapp" => ("WhatsApp", format!("https://wa.me/?text={text}%20{url}")),
                            "email" => ("Email", format!("mailto:?subject={text}&body={url}")),
                            _ => return None,
                        };
                        Some((label.to_string(), to, String::new()))
                    })
                    .collect();
                self.links(&items, &color, size(14))
            }
            "address" => {
                let address = self.line(&or(b.str("text"), &brand.address));
                format!("<span style=\"font-size:{}px;color:{muted}\">{address}</span>", size(12))
            }
            "unsubscribe" => {
                let one = |text: &str, to: &str| (!text.is_empty()).then(|| (text.to_string(), to.to_string(), String::new()));
                let items: Vec<_> = [
                    one(b.str("text"), "{{ unsubscribe_url }}"),
                    one(b.str("preferences"), "{{ preferences_url }}"),
                ]
                .into_iter()
                .flatten()
                .collect();
                self.links(&items, &muted, size(12))
            }
            "divider" => format!(
                "<table role=\"presentation\" width=\"100%\" cellpadding=\"0\" cellspacing=\"0\" border=\"0\"><tr><td style=\"border-top:{}px solid {};font-size:0;line-height:0\">&nbsp;</td></tr></table>",
                b.num("thickness").unwrap_or(1), or(b.str("color"), "#e5e7eb")
            ),
            "spacer" => {
                let h = b.num("height").unwrap_or(24);
                format!("<div style=\"height:{h}px;line-height:{h}px;font-size:1px\">&nbsp;</div>")
            }
            "html" => b.str("html").to_string(),
            _ => String::new(),
        }
    }

    fn grid(&mut self, b: &Block, width: u32) -> String {
        let per_row = b.num("per_row").unwrap_or(2).clamp(1, 4);
        let limit = b.num("limit").unwrap_or(4);
        let w = width / per_row;
        let mut card = Block(Default::default());
        for (k, v) in [("type", "product"), ("align", "left"), ("button", b.str("button"))] {
            card.0.insert(k.into(), json!(v));
        }
        let cell = |inner: String| {
            format!(
                "<!--[if mso]><td width=\"{w}\" valign=\"top\"><![endif]--><div class=\"po-col\" style=\"display:inline-block;width:100%;max-width:{w}px;vertical-align:top\">\
                 <div style=\"padding:8px;font-size:16px\">{inner}</div></div><!--[if mso]></td><![endif]-->"
            )
        };
        let cells = if self.canvas {
            card.0.insert("title".into(), json!("Product"));
            card.0.insert("amount".into(), json!("0.00"));
            let one = cell(self.content(&card, w - 16));
            one.repeat(limit.min(per_row * 2) as usize)
        } else {
            let id = b.id().to_string();
            // A product may lack a picture, a price or a link.
            let image = self.image(
                "{{ product.image }}",
                "{{ product.title }}",
                w - 16,
                "height:auto;border-radius:4px;",
            );
            let linked = self.href("{{ product.url }}", "text-decoration:none", &image);
            let title = format!(
                "<div class=\"po-text\" style=\"padding-top:12px;font-size:18px;font-weight:bold;color:{}\">{{{{ product.title }}}}</div>",
                self.brand.text
            );
            let button = match b.str("button") {
                "" => String::new(),
                text => self.button(text, "{{ product.url }}", &card, "left"),
            };
            let price = format!(
                "{{% if product.price %}}<div class=\"po-text\" style=\"padding:8px 0;font-size:18px;font-weight:bold;color:{}\">{{{{ product.price | money: product.currency }}}}\
                 {{% if product.was %}} <span style=\"font-size:14px;color:{};text-decoration:line-through\">{{{{ product.was | money: product.currency }}}}</span>{{% endif %}}</div>{{% endif %}}",
                self.brand.text, self.brand.muted
            );
            let body = format!(
                "{{% if product.image %}}{{% if product.url %}}{linked}{{% else %}}{image}{{% endif %}}{{% endif %}}{title}{price}{{% if product.url %}}{button}{{% endif %}}"
            );
            self.products.push(Products {
                id: id.clone(),
                source: b.str("source").into(),
                list: b.str("list").into(),
                category_from: b.str("category_from").into(),
                category: b.str("category").into(),
                limit,
            });
            let row = format!(
                "{{% assign po_n = forloop.index | modulo: {per_row} %}}{{% if po_n == 0 %}}<!--[if mso]></tr><tr><![endif]-->{{% endif %}}"
            );
            format!(
                "{{% if products.{id} %}}{{% for product in products.{id} %}}{}{row}{{% endfor %}}{{% endif %}}",
                cell(body)
            )
        };
        format!(
            "<!--[if mso]><table role=\"presentation\" width=\"{width}\" cellpadding=\"0\" cellspacing=\"0\" border=\"0\"><tr><![endif]-->{cells}<!--[if mso]></tr></table><![endif]-->"
        )
    }
}

/// Outlook ignores `display:none`, so it never gets what only phones show.
fn only(show: Show, html: String) -> String {
    if show == Show::Mobile && !html.is_empty() {
        // Conditional comments do not nest; phones have no use for the inner ones.
        let mut plain = String::new();
        for (a, b, t) in tokens(&html) {
            if !matches!(t, Token::Other(s) if s.starts_with("<!--[if mso]") || s == "<![endif]-->") {
                plain.push_str(&html[a..b]);
            }
        }
        format!(
            "<!--[if !mso]><!-->{}<!--<![endif]-->",
            plain.replacen("class=\"", "data-no-text class=\"", 1)
        )
    } else {
        html
    }
}

/// `{language: {id.property: text}}` keys a translator can fill in.
pub fn translatable(d: &Design) -> BTreeMap<String, String> {
    let mut out = BTreeMap::from([("subject".to_string(), d.subject.clone())]);
    if !d.preheader.is_empty() {
        out.insert("preheader".into(), d.preheader.clone());
    }
    walk_blocks(&mut d.sections.clone(), &mut |b| {
        let Some(k) = kind(b.kind()) else { return };
        for (name, _, is) in k.3 {
            let text = b.str(name);
            if matches!(is, Is::Line | Is::Rich | Is::Code | Is::Url)
                && !text.is_empty()
                && !["currency", "networks"].contains(name)
            {
                out.insert(format!("{}.{name}", b.id()), text.into());
            }
        }
    });
    out
}
