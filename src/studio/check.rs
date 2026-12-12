//! Everything worth fixing before an email goes out. Errors stop it from
//! being published; warnings are for the author to judge.

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;
use std::time::Duration;

use serde::Serialize;

use super::compile::{Brand, Compiled};
use super::design::{walk_blocks, Design};
use super::html::{liquid, tokens, Token, VOID};
use crate::graph::Purpose;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Finding {
    pub severity: Severity,
    pub code: &'static str,
    /// The block or section.
    pub block: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Error,
    Warning,
}
use Severity::{Error, Warning};

const NAMES: [&str; 15] = [
    "customer",
    "customer_id",
    "profile",
    "event",
    "vars",
    "journey",
    "campaign",
    "audiences",
    "products",
    "product",
    "item",
    "digest",
    "unsubscribe_url",
    "preferences_url",
    "forloop",
];

type Add<'a> = dyn FnMut(Severity, &'static str, Option<&str>, String) + 'a;

/// `d` is one variant in one language, and `c` what it became.
pub fn check(d: &Design, c: &Compiled, brand: &Brand, has_sender: bool) -> Vec<Finding> {
    let mut found = BTreeSet::new();
    let mut add = |severity, code, block: Option<&str>, message| {
        found.insert(Finding {
            severity,
            code,
            block: block.map(String::from),
            message,
        });
    };
    match c.check() {
        // Said better below.
        Err(_) if c.subject.trim().is_empty() => {}
        Err(e) => add(Error, "liquid", None, e.to_string()),
        Ok(()) => {}
    }
    variables(c, &mut add);
    subject(d, &mut add);
    if c.from.is_none() && !has_sender {
        add(
            Warning,
            "sender",
            None,
            "no sender is set: give the email, the brand or the email provider one".into(),
        );
    }
    if d.purpose == Purpose::Marketing {
        if !c.html.contains("unsubscribe_url") && !c.html.contains("preferences_url") {
            let m = "marketing email needs a way out: add the unsubscribe block, or a link to {{ unsubscribe_url }}";
            add(Error, "unsubscribe", None, m.into());
        }
        let mut address = d.html.is_some() || !d.sections.iter().all(|s| s.component.is_none());
        walk_blocks(&mut d.sections.clone(), &mut |b| {
            address |= b.kind() == "address" && !(b.str("text").is_empty() && brand.address.is_empty())
        });
        if !address {
            add(
                Warning,
                "address",
                None,
                "no postal address: several countries require one in marketing email".into(),
            );
        }
    }
    blocks(d, brand, &mut add);
    markup(&c.html, &mut add);
    if c.html.len() > 102_000 {
        let kb = c.html.len() / 1000;
        add(
            Warning,
            "size",
            None,
            format!("the HTML is {kb} KB; Gmail cuts off email above about 102 KB"),
        );
    }
    found.into_iter().collect()
}

fn subject(d: &Design, add: &mut Add) {
    let s = d.subject.trim();
    if s.is_empty() {
        return add(Error, "subject", None, "the subject is empty".into());
    }
    // Personalised parts have unknown length.
    let plain: String = s.split("{{").map(|p| p.split_once("}}").map_or(p, |p| p.1)).collect();
    if plain.chars().count() > 70 {
        add(
            Warning,
            "subject",
            None,
            "the subject is long; phones show about 40 characters".into(),
        );
    }
    let letters: Vec<char> = plain.chars().filter(|c| c.is_alphabetic()).collect();
    let shouting = letters.len() > 8 && letters.iter().all(|c| c.is_uppercase());
    if shouting || plain.contains("!!") || plain.contains("$$") {
        add(
            Warning,
            "spam",
            None,
            "capitals and repeated !! or $$ in the subject look like spam to filters".into(),
        );
    }
    if d.preheader.trim().is_empty() && d.html.is_none() {
        add(
            Warning,
            "preheader",
            None,
            "no preheader: mail apps will show the first words of the email instead".into(),
        );
    }
}

fn blocks(d: &Design, brand: &Brand, add: &mut Add) {
    let mut list = vec![];
    walk_blocks(&mut d.sections.clone(), &mut |b| list.push(b.clone()));
    if list.is_empty() && d.html.is_none() && d.sections.iter().all(|s| s.component.is_none()) {
        add(Error, "empty", None, "the email has no content".into());
    }
    for b in &list {
        let id = Some(b.id());
        let missing = |p: &str| b.str(p).trim().is_empty();
        match b.kind() {
            "image" | "video" => {
                if missing("src") {
                    add(Error, "image", id, "no image is chosen".into());
                } else if missing("alt") {
                    add(
                        Warning,
                        "alt",
                        id,
                        "describe the image: many people read email with images off or with a screen reader".into(),
                    );
                }
                if b.kind() == "video" && missing("href") {
                    add(Error, "link", id, "the video has no link".into());
                }
            }
            "button" => {
                if missing("text") {
                    add(Error, "button", id, "the button has no text".into());
                }
                if missing("href") {
                    add(Error, "link", id, "the button has no link".into());
                }
            }
            "product" if !missing("button") && missing("href") => {
                add(Error, "link", id, "the product's button has no link".into());
            }
            "logo" if missing("src") && brand.logo.is_empty() => {
                add(Error, "image", id, "the brand has no logo yet".into());
            }
            "share" if missing("url") => add(Error, "link", id, "there is no page to share".into()),
            "repeat" if missing("list") => add(Error, "list", id, "say which list to repeat".into()),
            "products" if b.str("source") == "event" && missing("list") => {
                add(
                    Error,
                    "list",
                    id,
                    "say which list in the event holds the products".into(),
                );
            }
            "heading" | "text" | "quote" if missing("text") => add(Warning, "empty", id, "this text is empty".into()),
            "navigation" | "social" => {
                for i in b.items() {
                    if i.str("label").trim().is_empty() || i.str("url").trim().is_empty() {
                        add(Error, "link", id, "a link needs a label and an address".into());
                    }
                }
            }
            _ => {}
        }
    }
}

/// Names that do not exist, and values that may be missing. A missing value
/// stops the message for that person, so it deserves a warning.
fn variables(c: &Compiled, add: &mut Add) {
    let mut known: BTreeSet<String> = NAMES.iter().map(|n| n.to_string()).collect();
    for (part, text) in [("subject", &c.subject), ("preheader", &c.preheader), ("body", &c.html)] {
        // What each flag of a visibility rule looked at.
        let mut flags: BTreeMap<String, String> = BTreeMap::new();
        let mut current: Option<String> = None;
        let mut open: Vec<String> = vec![];
        let mut at = 0;
        while let Some(i) = text[at..].find('{').map(|i| at + i) {
            let Some(n) = liquid(&text[i..]) else {
                at = i + 1;
                continue;
            };
            let inner = text[i + 2..i + n - 2].trim_matches('-').trim();
            at = i + n;
            if text[i..].starts_with("{%") {
                let (word, rest) = inner.split_once(char::is_whitespace).unwrap_or((inner, ""));
                let name = rest.split_whitespace().next().unwrap_or_default();
                match word {
                    "assign" | "capture" | "for" | "tablerow" | "increment" | "decrement" => {
                        known.insert(name.into());
                        if word == "for" || word == "tablerow" {
                            if let Some(list) = rest.split_once(" in ").and_then(|r| r.1.split_whitespace().next()) {
                                root(list, &known, add);
                            }
                        }
                        if name.starts_with("po_if") && current.as_deref() != Some(name) && !flags.contains_key(name) {
                            current = Some(name.into());
                            flags.insert(name.into(), String::new());
                        }
                    }
                    "if" | "unless" | "case" => {
                        if let Some(f) = current.as_ref().filter(|f| !rest.starts_with(f.as_str())) {
                            flags.entry(f.clone()).or_default().push_str(&format!(" {rest}"));
                        }
                        root(name, &known, add);
                        open.push(flags.get(name).map_or(rest.to_string(), String::clone));
                        if current.as_deref() == Some(name) {
                            current = None;
                        }
                    }
                    "endif" | "endunless" | "endcase" => {
                        open.pop();
                    }
                    _ => {}
                }
                continue;
            }
            let path = inner
                .split(|c: char| c == '|' || c.is_whitespace())
                .next()
                .unwrap_or_default();
            let Some(name) = root(path, &known, add) else { continue };
            let may_be_missing =
                ["customer", "profile", "event", "vars", "item"].contains(&name) && path != "customer.id";
            let guarded = inner.contains("default:") || open.iter().any(|o| o.contains(path));
            if may_be_missing && !guarded {
                let m = format!("{{{{ {path} }}}} has no default: people without it will not get this email ({part})");
                add(Warning, "default", None, m);
            }
        }
    }
}

fn root<'a>(path: &'a str, known: &BTreeSet<String>, add: &mut Add) -> Option<&'a str> {
    let name = path.split(['.', '[']).next().unwrap_or_default();
    if name.is_empty() || !name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
        return None;
    }
    if known.contains(name) || ["true", "false", "nil", "null", "empty", "blank"].contains(&name) {
        return Some(name);
    }
    let m = format!("there is nothing called '{name}'; use customer, event, vars or journey");
    add(Error, "variable", None, m);
    None
}

/// CSS many mail apps ignore.
const UNSUPPORTED: [(&str, &str); 12] = [
    ("display:flex", "flexbox"),
    ("display:grid", "grid"),
    ("display:inline-flex", "flexbox"),
    ("position:absolute", "position"),
    ("position:fixed", "position"),
    ("position:sticky", "position"),
    ("@import", "@import"),
    ("@font-face", "web fonts"),
    ("var(--", "CSS variables"),
    ("calc(", "calc()"),
    ("animation:", "animation"),
    ("transform:", "transform"),
];
const SHORTENERS: [&str; 6] = ["bit.ly", "tinyurl.com", "goo.gl", "t.co", "ow.ly", "is.gd"];

fn markup(html: &str, add: &mut Add) {
    let mut open: Vec<(String, usize)> = vec![];
    let line = |at: usize| html[..at].matches('\n').count() + 1;
    let (mut images, mut words) = (0, 0);
    for (at, _, t) in tokens(html) {
        match &t {
            Token::Open { name, attrs, closed } => {
                if [
                    "script", "iframe", "object", "embed", "form", "input", "video", "audio", "svg", "canvas",
                ]
                .contains(&name.as_str())
                {
                    let m = format!(
                        "<{name}> does not work in email, and can get it blocked (line {})",
                        line(at)
                    );
                    add(Error, "html", None, m);
                }
                if let Some(a) = attrs
                    .iter()
                    .find(|a| a.0.starts_with("on") && a.0.len() > 2 && !a.0.contains('-'))
                {
                    add(
                        Error,
                        "html",
                        None,
                        format!("'{}' is a script, which email does not run (line {})", a.0, line(at)),
                    );
                }
                if name == "a" {
                    link(t.attr("href").unwrap_or_default(), line(at), add);
                }
                if name == "img" {
                    images += 1;
                    let src = t.attr("src").unwrap_or_default();
                    if src.trim().is_empty() {
                        add(
                            Error,
                            "image",
                            None,
                            format!("an image has no address (line {})", line(at)),
                        );
                    } else if src.starts_with("http://") {
                        add(
                            Warning,
                            "image",
                            None,
                            "an image uses http://; many mail apps only load https://".into(),
                        );
                    } else if src.starts_with("data:") {
                        add(
                            Warning,
                            "image",
                            None,
                            "an image is inside the HTML; Gmail and Outlook do not show those".into(),
                        );
                    } else if !src.starts_with("https://") && !src.starts_with("{{") && !src.starts_with("cid:") {
                        add(Error, "image", None, format!("'{src}' is not a full web address"));
                    }
                    if t.attr("alt").is_none() {
                        add(
                            Warning,
                            "alt",
                            None,
                            format!("an image has no alt text (line {})", line(at)),
                        );
                    }
                }
                if !closed && !VOID.contains(&name.as_str()) && !name.contains(':') {
                    open.push((name.clone(), at));
                }
            }
            Token::Close(name) if !VOID.contains(&name.as_str()) && !name.contains(':') => {
                match open.iter().rposition(|o| o.0 == *name) {
                    Some(i) => {
                        for (left, from) in open.drain(i..).skip(1) {
                            // These may be left open in HTML.
                            if !["p", "li", "td", "tr", "th", "tbody", "thead", "option"].contains(&left.as_str()) {
                                add(
                                    Warning,
                                    "html",
                                    None,
                                    format!("<{left}> is never closed (line {})", line(from)),
                                );
                            }
                        }
                    }
                    None => add(
                        Warning,
                        "html",
                        None,
                        format!("</{name}> closes nothing (line {})", line(at)),
                    ),
                }
            }
            Token::Text(s) if !matches!(open.last(), Some((n, _)) if n == "style" || n == "title") => {
                words += s.split_whitespace().count()
            }
            _ => {}
        }
    }
    for (name, at) in open {
        add(
            Warning,
            "html",
            None,
            format!("<{name}> is never closed (line {})", line(at)),
        );
    }
    if images > 0 && words < 20 {
        add(
            Warning,
            "spam",
            None,
            "this is almost only images; add text, for filters and for people with images off".into(),
        );
    }
    let tight = html.to_ascii_lowercase().replace(' ', "");
    for (css, name) in UNSUPPORTED {
        if tight.contains(css) {
            add(
                Warning,
                "css",
                None,
                format!("{name} is ignored by Outlook and several other mail apps"),
            );
        }
    }
}

fn link(href: &str, line: usize, add: &mut Add) {
    let h = href.trim();
    if h.is_empty() || h == "#" {
        return add(Error, "link", None, format!("a link goes nowhere (line {line})"));
    }
    if h.starts_with("{{")
        || h.starts_with("{%")
        || h.starts_with("mailto:")
        || h.starts_with("tel:")
        || h.starts_with("sms:")
    {
        return;
    }
    if h.to_ascii_lowercase().starts_with("javascript:") {
        return add(Error, "link", None, format!("a link runs a script (line {line})"));
    }
    if !h.contains("://") {
        return add(Error, "link", None, format!("'{h}' is not a full web address"));
    }
    if h.starts_with("http://") {
        add(Warning, "link", None, format!("{h} is not https://"));
    }
    let host = h
        .split("://")
        .nth(1)
        .unwrap_or_default()
        .split(['/', '?', ':'])
        .next()
        .unwrap_or_default();
    if host == "example.com" || host.ends_with(".example.com") {
        add(Warning, "link", None, format!("{h} looks like a placeholder"));
    }
    if SHORTENERS.contains(&host) {
        add(
            Warning,
            "spam",
            None,
            format!("{host} links are often treated as spam; use the real address"),
        );
    }
}

/// Opens every fixed link and image and reports the ones that fail.
pub async fn reachable(html: &str) -> Vec<Finding> {
    let mut urls = BTreeSet::new();
    for (_, _, t) in tokens(html) {
        for name in ["href", "src"] {
            if let Some(u) = t
                .attr(name)
                .filter(|u| u.starts_with("http") && !u.contains("{{") && !u.contains("{%"))
            {
                urls.insert((name == "src", u.to_string()));
            }
        }
    }
    let all = urls.into_iter().take(50).map(|(image, url)| async move {
        let problem = fetch(&url).await.err()?;
        Some(Finding {
            severity: Warning,
            code: if image { "image" } else { "link" },
            block: None,
            message: format!("{url}: {problem}"),
        })
    });
    futures::future::join_all(all).await.into_iter().flatten().collect()
}

/// Only public addresses: an email may name any address, and this server may
/// be able to reach things its users should not.
pub(crate) fn public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => {
            let [a, b, ..] = v.octets();
            !(v.is_private()
                || v.is_loopback()
                || v.is_link_local()
                || v.is_unspecified()
                || v.is_multicast()
                || v.is_broadcast())
                && !(a == 100 && (64..128).contains(&b))
                && a != 0
                && a < 240
                && !(a == 198 && (b == 18 || b == 19))
                && !(a == 192 && b == 0)
        }
        IpAddr::V6(v) => {
            let s = v.segments();
            match v.to_ipv4_mapped() {
                Some(v4) => public(v4.into()),
                // Only global unicast, without the 6to4, NAT64 and Teredo
                // ranges that can carry a private IPv4 address.
                None => s[0] & 0xe000 == 0x2000 && s[0] != 0x2002 && !(s[0] == 0x2001 && s[1] == 0),
            }
        }
    }
}

/// A client that can only connect to `url`'s public address, found now, so
/// the name cannot lead elsewhere a moment later.
pub(crate) async fn public_client(url: &reqwest::Url, timeout: Duration) -> Result<reqwest::Client, String> {
    let host = url.host_str().ok_or("not a web address")?;
    let port = url.port_or_known_default().ok_or("not a web address")?;
    let bare = host.trim_matches(['[', ']']);
    let found: Vec<_> = tokio::net::lookup_host((bare, port))
        .await
        .map_err(|_| "the server name does not exist")?
        .collect();
    if found.is_empty() || !found.iter().all(|a| public(a.ip())) {
        return Err("it is not a public address".into());
    }
    reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .resolve_to_addrs(host, &found)
        .no_proxy()
        .build()
        .map_err(|e| e.to_string())
}

async fn fetch(url: &str) -> Result<(), String> {
    let mut url = reqwest::Url::parse(url).map_err(|_| "not a web address".to_string())?;
    for _ in 0..5 {
        let client = public_client(&url, Duration::from_secs(8)).await?;
        let get = |m| client.request(m, url.clone()).header("user-agent", "link-check").send();
        let mut r = get(reqwest::Method::HEAD).await;
        if !r.as_ref().is_ok_and(|r| r.status().as_u16() < 400) {
            r = get(reqwest::Method::GET).await;
        }
        let r = r.map_err(|e| {
            if e.is_timeout() {
                "no answer"
            } else {
                "could not connect"
            }
        })?;
        match r.status().as_u16() {
            300..=399 => {
                let to = r
                    .headers()
                    .get("location")
                    .and_then(|l| l.to_str().ok())
                    .ok_or("redirects nowhere")?;
                url = url.join(to).map_err(|_| "redirects nowhere")?;
            }
            // Sites often refuse programs; that says nothing about people.
            404 | 410 | 500..=599 => return Err(format!("answers {}", r.status().as_u16())),
            _ => return Ok(()),
        }
    }
    Err("redirects too many times".into())
}

#[cfg(test)]
mod tests {
    use super::super::compile::{compile, Library};
    use super::*;
    use serde_json::json;

    fn codes(design: serde_json::Value) -> Vec<(Severity, &'static str)> {
        let d = Design::parse(design).unwrap();
        let c = compile(&d, &Library::default(), false).unwrap();
        check(&d, &c, &Brand::default(), true)
            .into_iter()
            .map(|f| (f.severity, f.code))
            .collect()
    }

    #[test]
    fn finds_what_is_wrong_and_nothing_else() {
        let footer = json!([{"type": "address", "text": "1 High St"}, {"type": "unsubscribe", "text": "Stop"}]);
        let with = |b: serde_json::Value| json!({"subject": "Hello", "preheader": "More", "sections": [{"columns": [{"blocks": [b]}]}, {"columns": [{"blocks": footer}]}]});
        let words = "<p>Twenty words of text so that this does not look like an email made only out of pictures, which filters dislike a lot.</p>";
        assert_eq!(codes(with(json!({"type": "text", "text": words}))), []);
        for (block, want) in [
            (json!({"type": "text", "text": "{{ customr.x }}"}), (Error, "variable")),
            (
                json!({"type": "text", "text": "{{ customer.x }}"}),
                (Warning, "default"),
            ),
            (
                json!({"type": "text", "text": "{{ customer.x | nofilter }}"}),
                (Error, "liquid"),
            ),
            (json!({"type": "text", "text": "{% if a"}), (Error, "liquid")),
            (json!({"type": "image"}), (Error, "image")),
            (json!({"type": "image", "src": "https://x.y/z.png"}), (Warning, "alt")),
            (json!({"type": "button", "text": "Go"}), (Error, "link")),
            (json!({"type": "button", "href": "https://x.y"}), (Error, "button")),
            (json!({"type": "text", "text": "<a href='#'>x</a>"}), (Error, "link")),
            (json!({"type": "text", "text": "<a href='/x'>x</a>"}), (Error, "link")),
            (json!({"type": "html", "html": "<script>x</script>"}), (Error, "html")),
            (
                json!({"type": "html", "html": "<div onclick='x'>x</div>"}),
                (Error, "html"),
            ),
            (
                json!({"type": "html", "html": "<div style='display: flex'><b>x</div>"}),
                (Warning, "css"),
            ),
            (json!({"type": "html", "html": "<div><b>x</div>"}), (Warning, "html")),
        ] {
            let found = codes(with(block.clone()));
            assert!(found.contains(&want), "{block}: {found:?}");
        }
        // Guarded values are fine, whichever way they are guarded.
        for ok in [
            json!({"type": "text", "text": "{% if customer.x %}{{ customer.x }}{% endif %}"}),
            json!({"type": "text", "text": "{{ customer.x | default: 'a' }}"}),
            json!({"type": "text", "text": "{{ customer.x }}", "visible_if": {"rules": [{"field": "customer.x", "op": "exists"}]}}),
            json!({"type": "products"}),
        ] {
            assert_eq!(codes(with(ok.clone())), [], "{ok}");
        }
        let bare = json!({"subject": "BUY NOW BUY NOW", "sections": [{"columns": [{"blocks": [{"type": "text", "text": words}]}]}]});
        let found = codes(bare.clone());
        for want in [
            (Error, "unsubscribe"),
            (Warning, "address"),
            (Warning, "preheader"),
            (Warning, "spam"),
        ] {
            assert!(found.contains(&want), "{found:?}");
        }
        let mut service = bare;
        service["purpose"] = json!("transactional");
        assert!(!codes(service).iter().any(|f| f.0 == Error));
    }

    #[test]
    fn only_public_addresses_are_opened() {
        for no in [
            "127.0.0.1",
            "10.1.1.1",
            "169.254.169.254",
            "192.168.0.1",
            "100.64.0.1",
            "0.0.0.0",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:10.0.0.1",
            "64:ff9b::a00:1",
            "2002:a00:1::",
            "198.18.0.1",
        ] {
            assert!(!public(no.parse().unwrap()), "{no}");
        }
        for yes in ["1.1.1.1", "2606:4700::1111"] {
            assert!(public(yes.parse().unwrap()), "{yes}");
        }
    }
}
