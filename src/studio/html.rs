//! A small HTML reader that leaves Liquid alone. Used to check, convert and
//! read email HTML, never to change what an author wrote.

#[derive(Debug, Clone, PartialEq)]
pub enum Token<'a> {
    Open {
        /// Lower case.
        name: String,
        /// Names in lower case, values as written but with entities decoded.
        attrs: Vec<(String, String)>,
        closed: bool,
    },
    Close(String),
    Text(&'a str),
    /// Comments, doctypes and Outlook's conditional comments.
    Other(&'a str),
}

impl Token<'_> {
    pub fn attr(&self, name: &str) -> Option<&str> {
        match self {
            Token::Open { attrs, .. } => attrs.iter().find(|a| a.0 == name).map(|a| a.1.as_str()),
            _ => None,
        }
    }
}

/// The length of the Liquid tag `s` starts with.
pub fn liquid(s: &str) -> Option<usize> {
    let end = if s.starts_with("{{") {
        "}}"
    } else if s.starts_with("{%") {
        "%}"
    } else {
        return None;
    };
    s.find(end).map(|i| i + 2)
}

/// Every token with where it starts and ends.
pub fn tokens(html: &str) -> Vec<(usize, usize, Token<'_>)> {
    let mut out = vec![];
    let (mut at, mut text) = (0, 0);
    while at < html.len() {
        let rest = &html[at..];
        if let Some(n) = liquid(rest) {
            at += n;
            continue;
        }
        let token = if rest.starts_with("<!--") {
            let n = rest.find("-->").map_or(rest.len(), |i| i + 3);
            Some((n, Token::Other(&rest[..n])))
        } else if rest.starts_with("<!") || rest.starts_with("<?") {
            let n = rest.find('>').map_or(rest.len(), |i| i + 1);
            Some((n, Token::Other(&rest[..n])))
        } else if rest.starts_with('<') {
            tag(rest)
        } else {
            None
        };
        let Some((n, token)) = token else {
            at += rest.chars().next().map_or(1, char::len_utf8);
            continue;
        };
        if text < at {
            out.push((text, at, Token::Text(&html[text..at])));
        }
        let raw = match &token {
            Token::Open { name, closed, .. }
                if !closed && ["style", "script", "title", "textarea"].contains(&&**name) =>
            {
                Some(format!("</{name}"))
            }
            _ => None,
        };
        out.push((at, at + n, token));
        at += n;
        text = at;
        if let Some(end) = raw {
            let stop = html[at..]
                .to_ascii_lowercase()
                .find(&end)
                .map_or(html.len(), |i| at + i);
            if stop > at {
                out.push((at, stop, Token::Text(&html[at..stop])));
            }
            (at, text) = (stop, stop);
        }
    }
    if text < html.len() {
        out.push((text, html.len(), Token::Text(&html[text..])));
    }
    out
}

fn tag(s: &str) -> Option<(usize, Token<'static>)> {
    let closing = s.starts_with("</");
    let begin = if closing { 2 } else { 1 };
    if !s[begin..].starts_with(|c: char| c.is_ascii_alphabetic()) {
        return None;
    }
    let is_name = |c: char| c.is_ascii_alphanumeric() || "-_:".contains(c);
    let mut at = begin + s[begin..].find(|c| !is_name(c)).unwrap_or(s.len() - begin);
    let name = s[begin..at].to_ascii_lowercase();
    let (mut attrs, mut closed) = (vec![], false);
    loop {
        let rest = &s[at..];
        let c = rest.chars().next()?;
        if c == '>' {
            at += 1;
            break;
        }
        if let Some(n) = liquid(rest) {
            at += n;
            continue;
        }
        closed = c == '/';
        if c.is_whitespace() || c == '/' {
            at += c.len_utf8();
            continue;
        }
        let end = rest
            .find(|c: char| c.is_whitespace() || "=>/".contains(c))
            .filter(|n| *n > 0)
            .unwrap_or(c.len_utf8());
        let key = rest[..end].to_ascii_lowercase();
        at += end;
        let after = s[at..].trim_start();
        let Some(value) = after.strip_prefix('=').map(str::trim_start) else {
            attrs.push((key, String::new()));
            continue;
        };
        at = s.len() - value.len();
        let quote = value.chars().next().filter(|c| "\"'".contains(*c));
        let body = &value[usize::from(quote.is_some())..];
        let mut n = 0;
        loop {
            let c = body[n..].chars().next()?;
            if let Some(skip) = liquid(&body[n..]) {
                n += skip;
                continue;
            }
            if quote.map_or(c.is_whitespace() || c == '>', |q| q == c) {
                break;
            }
            n += c.len_utf8();
        }
        attrs.push((key, decode(&body[..n])));
        at += n + if quote.is_some() { 2 } else { 0 };
    }
    let token = if closing {
        Token::Close(name)
    } else {
        Token::Open { name, attrs, closed }
    };
    Some((at, token))
}

const ENTITIES: [(&str, &str); 9] = [
    ("&lt;", "<"),
    ("&gt;", ">"),
    ("&quot;", "\""),
    ("&#39;", "'"),
    ("&nbsp;", " "),
    ("&zwnj;", ""),
    ("&copy;", "©"),
    ("&mdash;", "—"),
    // Last, so "&amp;lt;" stays "&lt;".
    ("&amp;", "&"),
];

pub fn decode(s: &str) -> String {
    if !s.contains('&') {
        return s.into();
    }
    ENTITIES.iter().fold(s.to_string(), |s, (e, c)| s.replace(e, c))
}

/// Escapes an author's plain text for HTML, leaving their Liquid working.
pub fn escape(s: &str) -> String {
    let (mut out, mut at) = (String::with_capacity(s.len()), 0);
    while at < s.len() {
        if let Some(n) = liquid(&s[at..]) {
            out.push_str(&s[at..at + n]);
            at += n;
            continue;
        }
        let c = s[at..].chars().next().expect("not at the end");
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            c => out.push(c),
        }
        at += c.len_utf8();
    }
    out
}

/// Never closed in HTML.
pub const VOID: [&str; 10] = ["area", "base", "br", "col", "hr", "img", "input", "link", "meta", "wbr"];

/// A readable plain-text version. Liquid stays, so it personalises too.
pub fn to_text(html: &str) -> String {
    let mut out = String::new();
    let (mut skip, mut hidden, mut links) = (0, None::<(String, i32)>, vec![]);
    // Never fewer line breaks than already asked for.
    let newline = |out: &mut String, n: usize| {
        let kept = out.trim_end_matches([' ', '\n']).len();
        if kept > 0 {
            let had = out[kept..].matches('\n').count();
            out.truncate(kept);
            out.push_str(&"\n".repeat(n.max(had)));
        }
    };
    for (_, _, t) in tokens(html) {
        if let (Some((name, depth)), Token::Open { name: n, closed, .. }) = (&mut hidden, &t) {
            *depth += i32::from(n == name && !closed);
        }
        if let (Some((name, depth)), Token::Close(n)) = (&mut hidden, &t) {
            *depth -= i32::from(n == name);
            if *depth == 0 {
                hidden = None;
            }
            continue;
        }
        if hidden.is_some() {
            continue;
        }
        match &t {
            Token::Open { name, attrs, .. } => {
                let no_text = attrs.iter().any(|a| a.0 == "data-no-text");
                match name.as_str() {
                    "style" | "script" | "title" | "head" => skip += 1,
                    n if no_text && !VOID.contains(&n) => hidden = Some((n.into(), 1)),
                    "br" => newline(&mut out, 1),
                    "hr" => {
                        newline(&mut out, 2);
                        out.push_str("---");
                        newline(&mut out, 2);
                    }
                    "img" if !no_text => {
                        if let Some(alt) = t.attr("alt").filter(|a| !a.is_empty()) {
                            out.push_str(alt);
                        }
                    }
                    "li" => {
                        newline(&mut out, 1);
                        out.push_str("- ");
                    }
                    "a" => links.push((t.attr("href").unwrap_or_default().to_string(), out.len())),
                    "p" | "h1" | "h2" | "h3" | "h4" | "ul" | "ol" | "tr" | "table" | "blockquote" => {
                        newline(&mut out, 2)
                    }
                    "div" => newline(&mut out, 1),
                    _ => {}
                }
            }
            Token::Close(name) => match name.as_str() {
                "style" | "script" | "title" | "head" => skip -= 1,
                "a" => {
                    if let Some((to, from)) = links.pop() {
                        let shown = out.get(from..).unwrap_or_default().trim();
                        let same = shown == to || to == format!("mailto:{shown}") || to == format!("tel:{shown}");
                        if !to.is_empty() && !same {
                            out.push_str(&format!(": {to} "));
                        }
                    }
                }
                "p" | "h1" | "h2" | "h3" | "h4" | "ul" | "ol" | "tr" | "table" | "blockquote" => newline(&mut out, 2),
                "div" | "li" => newline(&mut out, 1),
                "td" => out.push(' '),
                _ => {}
            },
            Token::Text(s) if skip <= 0 => {
                // Spaces inside Liquid are part of it.
                let (mut at, s) = (0, decode(s));
                while at < s.len() {
                    if let Some(n) = liquid(&s[at..]) {
                        out.push_str(&s[at..at + n]);
                        at += n;
                        continue;
                    }
                    let c = s[at..].chars().next().expect("not at the end");
                    if !c.is_whitespace() {
                        out.push(c);
                    } else if !out.is_empty() && !out.ends_with([' ', '\n']) {
                        out.push(' ');
                    }
                    at += c.len_utf8();
                }
            }
            _ => {}
        }
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_tags_around_liquid() {
        let html = "<p class=x>Hi {{ a | default: \"<b>\" }}</p><A HREF=\"https://x/{{ b | url: \"q>\" }}?a=1&amp;b\" {% if c > 1 %}hidden{% endif %}>go</a><br/>1 < 2";
        let t: Vec<Token> = tokens(html).into_iter().map(|t| t.2).collect();
        assert_eq!(t[1], Token::Text("Hi {{ a | default: \"<b>\" }}"));
        assert_eq!(t[3].attr("href"), Some("https://x/{{ b | url: \"q>\" }}?a=1&b"));
        assert!(matches!(&t[6], Token::Open { name, closed: true, .. } if name == "br"));
        assert_eq!(t[7], Token::Text("1 < 2"));
        // Nothing is lost, and broken input ends.
        let spans = tokens(html);
        assert!(spans.windows(2).all(|w| w[0].1 == w[1].0) && spans.last().unwrap().1 == html.len());
        for bad in ["<a href=\"x", "<", "<p", "{{ x", "<!-- x", "<style>a{", "é<é>"] {
            assert_eq!(tokens(bad).last().map(|t| t.1), Some(bad.len()), "{bad}");
        }
        assert_eq!(
            escape("a & b {{ x | append: '&' }} <"),
            "a &amp; b {{ x | append: '&' }} &lt;"
        );
    }

    #[test]
    fn makes_plain_text() {
        let html = "<html><head><style>p{}</style><title>T</title></head><body><div data-no-text><div>pre</div>x</div>\
            <h1>Hi {{ customer.a  }}</h1><p>See  <a href='https://x.example'>the <b>shop</b></a>.</p>\
            <ul><li>One</li><li>Two &amp; three</li></ul><a href='mailto:a@b.c'>a@b.c</a></body></html>";
        assert_eq!(
            to_text(html),
            "Hi {{ customer.a  }}\n\nSee the shop: https://x.example .\n\n- One\n- Two & three\n\na@b.c"
        );
    }
}
