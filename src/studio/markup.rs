//! The code editor's view of a design: one tag per block, your own HTML
//! anywhere between them. Reading back what was written gives the same
//! design, so changing editors loses nothing.
//!
//! ```html
//! <po-email subject="Hello" preheader="News">
//!   <po-section background="#ffffff">
//!     <po-column>
//!       <po-heading level="1">Hi {{ customer.first_name | default: "there" }}</po-heading>
//!       <p>Any HTML.</p>
//!     </po-column>
//!   </po-section>
//! </po-email>
//! ```

use serde_json::{json, Map, Value};

use super::design::{kind, props, Block, Column, Design, Is, Prop, Section};
use super::html::{tokens, Token};

/// Written between the tags instead of as an attribute.
fn inside(props: &'static [Prop]) -> Option<&'static str> {
    props.iter().find(|p| matches!(p.2, Is::Rich | Is::Code)).map(|p| p.0)
}

fn attribute(name: &str, v: &Value) -> String {
    let text = match v {
        Value::String(s) => s.clone(),
        v => v.to_string(),
    };
    let text = text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    if text.contains('"') {
        format!(" {name}='{}'", text.replace('\'', "&#39;"))
    } else {
        format!(" {name}=\"{text}\"")
    }
}

/// Text that itself contains our tags has to be an attribute.
fn fits(s: &str) -> bool {
    let t = s.trim();
    t == s
        && !s.is_empty()
        && !s.to_ascii_lowercase().contains("<po-")
        && !s.to_ascii_lowercase().contains("</po-")
        && tokens(s)
            .last()
            .is_none_or(|t| s[t.0..].find('<').is_none_or(|_| !matches!(t.2, Token::Text(_))))
}

fn write_block(b: &Block, pad: &str, out: &mut String) {
    let Some(k) = kind(b.kind()) else { return };
    let mut attrs = String::new();
    let content = inside(k.3).filter(|p| fits(b.str(p)));
    let mut children = vec![];
    for (name, v) in b.0.iter().filter(|(n, _)| *n != "type" && Some(n.as_str()) != content) {
        match props(k).find(|p| p.0 == name).map(|p| p.2) {
            Some(Is::Items(_) | Is::Blocks | Is::Cases) => children.push((name.as_str(), v)),
            _ => attrs.push_str(&attribute(name, v)),
        }
    }
    out.push_str(&format!("{pad}<po-{}{attrs}>", k.0));
    if let Some(p) = content {
        out.push_str(b.str(p));
    }
    if !children.is_empty() {
        out.push('\n');
        let deeper = format!("{pad}  ");
        for (name, v) in children {
            let list: Vec<Block> = serde_json::from_value(v.clone()).unwrap_or_default();
            let blocks =
                |list: &[Block], pad: &str, out: &mut String| list.iter().for_each(|b| write_block(b, pad, out));
            match name {
                "items" => {
                    for i in &list {
                        let a: String = i.0.iter().map(|(k, v)| attribute(k, v)).collect();
                        out.push_str(&format!("{deeper}<po-item{a}/>\n"));
                    }
                }
                "cases" => {
                    for c in &list {
                        let when =
                            c.0.get("visible_if")
                                .map(|v| attribute("visible_if", v))
                                .unwrap_or_default();
                        out.push_str(&format!("{deeper}<po-when{when}>\n"));
                        blocks(&c.list("blocks"), &format!("{deeper}  "), out);
                        out.push_str(&format!("{deeper}</po-when>\n"));
                    }
                }
                "otherwise" => {
                    out.push_str(&format!("{deeper}<po-otherwise>\n"));
                    blocks(&list, &format!("{deeper}  "), out);
                    out.push_str(&format!("{deeper}</po-otherwise>\n"));
                }
                _ => blocks(&list, &deeper, out),
            }
        }
        out.push_str(pad);
    }
    out.push_str(&format!("</po-{}>\n", k.0));
}

pub fn write(d: &Design) -> String {
    if let Some(html) = &d.html {
        return html.clone();
    }
    let mut out = format!(
        "<po-email{}{}>\n",
        attribute("subject", &json!(d.subject)),
        attribute("preheader", &json!(d.preheader))
    );
    if !d.css.is_empty() {
        out.push_str(&format!("  <style>{}</style>\n", d.css));
    }
    for s in &d.sections {
        let Value::Object(mut o) = json!(s) else { continue };
        o.remove("columns");
        let attrs: String = o.iter().map(|(k, v)| attribute(k, v)).collect();
        out.push_str(&format!("  <po-section{attrs}>\n"));
        for c in &s.columns {
            let w = c.width.map(|w| attribute("width", &json!(w))).unwrap_or_default();
            out.push_str(&format!("    <po-column{w}>\n"));
            c.blocks.iter().for_each(|b| write_block(b, "      ", &mut out));
            out.push_str("    </po-column>\n");
        }
        out.push_str("  </po-section>\n");
    }
    out + "</po-email>\n"
}

struct Node<'a> {
    name: String,
    attrs: Vec<(String, String)>,
    /// Child tags of ours, and the HTML between them.
    children: Vec<Child<'a>>,
    /// Everything between its tags.
    raw: &'a str,
    line: usize,
}
enum Child<'a> {
    Tag(Node<'a>),
    Html(&'a str),
}

/// Reads `source` into `base`, which supplies what the code does not show:
/// languages, the experiment, sample data.
pub fn read(source: &str, base: &Design) -> Result<Value, String> {
    let lower = source.to_ascii_lowercase();
    let mut d = base.clone();
    if !lower.contains("<po-") {
        (d.html, d.sections, d.css) = (None, vec![], String::new());
        if lower.contains("<html") || lower.contains("<!doctype") {
            d.html = Some(source.into());
        } else if !source.trim().is_empty() {
            let mut b = Map::new();
            b.insert("type".into(), json!("html"));
            b.insert("html".into(), json!(source));
            d.sections = vec![Section {
                columns: vec![Column {
                    width: None,
                    blocks: vec![Block(b)],
                }],
                ..Default::default()
            }];
        }
        return Ok(json!(d));
    }
    let root = parse(source)?;
    let email = match &root.children[..] {
        [Child::Tag(n)] if n.name == "email" => n,
        _ => return Err("the whole email goes inside one <po-email> tag".into()),
    };
    let mut out = json!(d);
    out["html"] = Value::Null;
    out["css"] = json!("");
    for (k, v) in &email.attrs {
        if !["subject", "preheader"].contains(&k.as_str()) {
            return Err(format!("line {}: <po-email> has no '{k}'", email.line));
        }
        out[k] = json!(v);
    }
    let mut sections = vec![];
    for c in &email.children {
        match c {
            Child::Tag(n) if n.name == "section" => sections.push(section(n)?),
            Child::Tag(n) => {
                return Err(format!(
                    "line {}: <po-{}> belongs inside a section and column",
                    n.line, n.name
                ))
            }
            Child::Html(h) => {
                let h = h.trim();
                let css = h.strip_prefix("<style>").and_then(|h| h.strip_suffix("</style>"));
                match css {
                    Some(css) => out["css"] = json!(css),
                    None if h.is_empty() || (h.starts_with("<!--") && h.ends_with("-->")) => {}
                    None => return Err("put your HTML inside a <po-column>, and CSS in one <style> tag".into()),
                }
            }
        }
    }
    out["sections"] = json!(sections);
    Ok(out)
}

fn section(n: &Node) -> Result<Value, String> {
    let mut s = Map::new();
    for (k, v) in &n.attrs {
        let v = match k.as_str() {
            "keep_columns" | "locked" | "padding_x" | "padding_y" | "version" | "visible_if" | "fields" => {
                typed(n, k, v)?
            }
            _ => json!(v),
        };
        s.insert(k.clone(), v);
    }
    let mut columns = vec![];
    for c in &n.children {
        match c {
            Child::Tag(c) if c.name == "column" => {
                let mut column = json!({"blocks": blocks(&c.children)?});
                for (k, v) in &c.attrs {
                    column[k] = typed(c, k, v)?;
                }
                columns.push(column);
            }
            Child::Tag(c) => return Err(format!("line {}: <po-{}> belongs inside a <po-column>", c.line, c.name)),
            Child::Html(h) if h.trim().is_empty() => {}
            Child::Html(_) => return Err(format!("line {}: put your HTML inside a <po-column>", n.line)),
        }
    }
    if !columns.is_empty() {
        s.insert("columns".into(), json!(columns));
    }
    Ok(Value::Object(s))
}

fn typed(n: &Node, name: &str, v: &str) -> Result<Value, String> {
    serde_json::from_str(v).map_err(|_| format!("line {}: {name}=\"{v}\" is not valid on <po-{}>", n.line, n.name))
}

fn blocks(children: &[Child]) -> Result<Vec<Value>, String> {
    let mut out = vec![];
    for c in children {
        match c {
            Child::Html(h) if h.trim().is_empty() => {}
            Child::Html(h) => out.push(json!({"type": "html", "html": h.trim()})),
            Child::Tag(n) => out.push(block(n)?),
        }
    }
    Ok(out)
}

fn block(n: &Node) -> Result<Value, String> {
    let k = kind(&n.name).ok_or_else(|| format!("line {}: there is no <po-{}>", n.line, n.name))?;
    let mut b = Map::new();
    b.insert("type".into(), json!(n.name));
    for (name, v) in &n.attrs {
        let is = props(k).find(|p| p.0 == name).map(|p| p.2);
        let v = match is {
            Some(Is::Number(..) | Is::Flag | Is::Condition) => typed(n, name, v)?,
            _ => json!(v),
        };
        b.insert(name.clone(), v);
    }
    if let Some(p) = inside(k.3) {
        let text = n.raw.trim();
        if !text.is_empty() {
            b.insert(p.into(), json!(text));
        }
        return Ok(Value::Object(b));
    }
    let tags = |name: &'static str| {
        n.children.iter().filter_map(move |c| match c {
            Child::Tag(t) if t.name == name => Some(t),
            _ => None,
        })
    };
    for (name, _, is) in k.3 {
        match is {
            Is::Items(_) => {
                let items: Vec<Value> = tags("item")
                    .map(|i| {
                        i.attrs
                            .iter()
                            .map(|(k, v)| (k.clone(), json!(v)))
                            .collect::<Map<_, _>>()
                            .into()
                    })
                    .collect();
                b.insert((*name).into(), json!(items));
            }
            Is::Cases => {
                let mut cases = vec![];
                for c in tags("when") {
                    let mut case = json!({"blocks": blocks(&c.children)?});
                    for (k, v) in &c.attrs {
                        case[k] = typed(c, k, v)?;
                    }
                    cases.push(case);
                }
                b.insert((*name).into(), json!(cases));
            }
            Is::Blocks if *name == "otherwise" => {
                let mut all = vec![];
                for o in tags("otherwise") {
                    all.extend(blocks(&o.children)?);
                }
                b.insert((*name).into(), json!(all));
            }
            Is::Blocks => {
                b.insert((*name).into(), json!(blocks(&n.children)?));
            }
            _ => {}
        }
    }
    Ok(Value::Object(b))
}

fn parse(source: &str) -> Result<Node<'_>, String> {
    let node = |name: &str, attrs, line| Node {
        name: name.into(),
        attrs,
        children: vec![],
        raw: "",
        line,
    };
    // Each open tag, where its content starts and its last unread HTML.
    let mut stack = vec![(node("", vec![], 1), 0, 0)];
    for (a, b, t) in tokens(source) {
        let line = source[..a].matches('\n').count() + 1;
        match t {
            Token::Open { name, attrs, closed } if name.starts_with("po-") => {
                let top = stack.last_mut().expect("the root stays");
                if top.2 < a {
                    top.0.children.push(Child::Html(&source[top.2..a]));
                }
                top.2 = b;
                let n = node(&name[3..], attrs, line);
                if closed {
                    top.0.children.push(Child::Tag(n));
                } else {
                    stack.push((n, b, b));
                }
            }
            Token::Close(name) if name.starts_with("po-") => {
                let (mut n, from, read) = stack.pop().expect("the root stays");
                if n.name != name[3..] || stack.is_empty() {
                    let what = if stack.is_empty() {
                        "nothing".into()
                    } else {
                        format!("<po-{}> from line {}", n.name, n.line)
                    };
                    return Err(format!("line {line}: </{name}> found, but {what} is open"));
                }
                if read < a {
                    n.children.push(Child::Html(&source[read..a]));
                }
                n.raw = &source[from..a];
                let top = stack.last_mut().expect("checked above");
                top.2 = b;
                top.0.children.push(Child::Tag(n));
            }
            _ => {}
        }
    }
    let (mut root, _, read) = stack.pop().expect("the root stays");
    if !stack.is_empty() {
        return Err(format!("line {}: <po-{}> is never closed", root.line, root.name));
    }
    if source[read..].trim().is_empty() {
        root.children
            .retain(|c| !matches!(c, Child::Html(h) if h.trim().is_empty()));
    } else {
        root.children.push(Child::Html(&source[read..]));
    }
    Ok(root)
}

#[cfg(test)]
mod tests {
    use super::super::design::BLOCKS;
    use super::*;

    #[test]
    fn reading_what_was_written_changes_nothing() {
        let mut all: Vec<Value> = BLOCKS
            .iter()
            .map(|k| {
                let mut b: Value = serde_json::from_str(k.4).unwrap();
                b["type"] = json!(k.0);
                b
            })
            .collect();
        all.push(json!({"type": "text", "text": "a < b <b>x</b> {{ customer.x | default: \"it's > 1\" }} &amp; é", "padding_y": 0,
            "visible_if": {"match": "any", "rules": [{"field": "customer.a", "op": "equals", "value": "it's \"not"}]}}));
        all.last_mut().unwrap()["visible_if"]["rules"][0]["value"] = json!("it's & <x>");
        all.push(json!({"type": "button", "text": "\"Go\" & 'run' <now>", "href": "https://x/?a=1&b={{ event.id | url_encode }}", "full_width": true}));
        for odd in ["", "  spaced ", "</po-text>", "<b", "<p>a</p>\n  <p>b</p>"] {
            all.push(json!({"type": "html", "html": odd}));
        }
        let d = Design::parse(json!({"subject": "Hi \"you\" & <me>", "preheader": "p", "css": "p > a { color: red }",
            "sections": [{"columns": [{"width": 40, "blocks": all}, {"blocks": []}], "locked": true, "name": "Top", "padding_x": 0},
                {"component": "footer", "version": 2, "fields": {"a": "x \"y\""}}],
            "language": "en", "translations": {"de": {"subject": "Hallo"}}, "sample": {"event": {"a": 1}}}))
        .unwrap();
        let text = write(&d);
        let back = Design::parse(read(&text, &d).unwrap_or_else(|e| panic!("{e}\n{text}"))).unwrap();
        assert_eq!(json!(back), json!(d), "{text}");
        let doc = Design {
            html: Some("<!doctype html><html><p>x</html>".into()),
            ..Default::default()
        };
        assert_eq!(Design::parse(read(&write(&doc), &doc).unwrap()).unwrap(), doc);
    }

    #[test]
    fn plain_html_becomes_a_block_and_mistakes_name_their_line() {
        let base = Design::default();
        let d = Design::parse(read("<p>Hi</p>", &base).unwrap()).unwrap();
        assert_eq!(d.sections[0].columns[0].blocks[0].str("html"), "<p>Hi</p>");
        let mixed = "<po-email subject='s'><po-section><po-column><p>a</p><po-spacer height=\"9\"/><b>c</b></po-column></po-section></po-email>";
        let d = Design::parse(read(mixed, &base).unwrap()).unwrap();
        assert_eq!(
            d.sections[0].columns[0]
                .blocks
                .iter()
                .map(Block::kind)
                .collect::<Vec<_>>(),
            ["html", "spacer", "html"]
        );
        for (bad, why) in [
            ("<po-email>\n<po-section>", "line 2: <po-section> is never closed"),
            ("<po-email>\n</po-section></po-email>", "line 2"),
            ("<po-email><po-text>x</po-text></po-email>", "belongs inside"),
            (
                "<po-email><po-section><po-column><po-carousel/></po-column></po-section></po-email>",
                "there is no <po-carousel>",
            ),
            (
                "<po-email><po-section><po-column><po-spacer height=\"tall\"/></po-column></po-section></po-email>",
                "height",
            ),
            ("<p>x</p><po-email></po-email>", "inside one <po-email>"),
        ] {
            let e = read(bad, &base).map(|_| ()).unwrap_err();
            assert!(e.contains(why), "{bad}: {e}");
        }
    }
}
