//! MIME types (MIME Sniffing §4.4, §4.5) and Fetch's "extract a MIME
//! type" from a `Content-Type` header: what a `Blob` read from a body, or
//! an `XMLHttpRequest`'s `blob` response, has as its `type`.

/// A parsed MIME type: type and subtype in lower case, the parameters in
/// the order met, names in lower case, each name once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MimeType {
    pub(crate) kind: String,
    pub(crate) subtype: String,
    pub(crate) params: Vec<(String, String)>,
}

fn is_http_whitespace(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\t' | ' ')
}

/// An HTTP token code point.
fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '!' | '#' | '$' | '%' | '&' | '\'' | '*' | '+' | '-' | '.' | '^' | '_' | '`' | '|' | '~')
}

/// An HTTP quoted-string token code point.
fn is_quoted_string_char(c: char) -> bool {
    c == '\t' || (' '..='~').contains(&c) || ('\u{80}'..='\u{FF}').contains(&c)
}

fn is_token(s: &str) -> bool {
    !s.is_empty() && s.chars().all(is_token_char)
}

impl MimeType {
    pub(crate) fn essence(&self) -> String {
        format!("{}/{}", self.kind, self.subtype)
    }

    pub(crate) fn param(&self, name: &str) -> Option<&str> {
        self.params.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }

    /// "Serialize a MIME type": a parameter value that is not a token (or
    /// is empty) is quoted, `"` and `\` escaped.
    pub(crate) fn serialize(&self) -> String {
        let mut out = self.essence();
        for (name, value) in &self.params {
            out.push(';');
            out.push_str(name);
            out.push('=');
            if is_token(value) {
                out.push_str(value);
            } else {
                out.push('"');
                for c in value.chars() {
                    if matches!(c, '"' | '\\') {
                        out.push('\\');
                    }
                    out.push(c);
                }
                out.push('"');
            }
        }
        out
    }
}

/// "Parse a MIME type"; `None` is the standard's failure.
pub(crate) fn parse(input: &str) -> Option<MimeType> {
    let input = input.trim_matches(is_http_whitespace);
    let (kind, rest) = input.split_once('/')?;
    if !is_token(kind) {
        return None;
    }
    let (subtype, rest) = match rest.split_once(';') {
        Some((subtype, rest)) => (subtype, rest),
        None => (rest, ""),
    };
    let subtype = subtype.trim_end_matches(is_http_whitespace);
    if !is_token(subtype) {
        return None;
    }
    let mut mime = MimeType {
        kind: kind.to_ascii_lowercase(),
        subtype: subtype.to_ascii_lowercase(),
        params: Vec::new(),
    };
    // `chars` starts just past the first `;`; every round of the loop
    // starts just past one.
    let chars: Vec<char> = rest.chars().collect();
    let mut pos = 0;
    while pos < chars.len() {
        while pos < chars.len() && is_http_whitespace(chars[pos]) {
            pos += 1;
        }
        let mut name = String::new();
        while pos < chars.len() && !matches!(chars[pos], ';' | '=') {
            name.push(chars[pos].to_ascii_lowercase());
            pos += 1;
        }
        if pos < chars.len() {
            if chars[pos] == ';' {
                pos += 1;
                continue;
            }
            pos += 1;
        }
        if pos >= chars.len() {
            break;
        }
        let mut value = String::new();
        if chars[pos] == '"' {
            // An HTTP quoted string, its value extracted; what follows it
            // up to the next `;` is dropped.
            pos += 1;
            loop {
                while pos < chars.len() && !matches!(chars[pos], '"' | '\\') {
                    value.push(chars[pos]);
                    pos += 1;
                }
                if pos >= chars.len() {
                    break;
                }
                let stop = chars[pos];
                pos += 1;
                if stop == '"' {
                    break;
                }
                if pos >= chars.len() {
                    value.push('\\');
                    break;
                }
                value.push(chars[pos]);
                pos += 1;
            }
            while pos < chars.len() && chars[pos] != ';' {
                pos += 1;
            }
        } else {
            while pos < chars.len() && chars[pos] != ';' {
                value.push(chars[pos]);
                pos += 1;
            }
            let kept = value.trim_end_matches(is_http_whitespace).len();
            value.truncate(kept);
            if value.is_empty() {
                pos += 1;
                continue;
            }
        }
        if is_token(&name) && value.chars().all(is_quoted_string_char) && mime.param(&name).is_none() {
            mime.params.push((name, value));
        }
        pos += 1;
    }
    Some(mime)
}

/// Fetch's "get, decode, and split" of a header's (combined) value: the
/// values between the commas that are outside quoted strings, HTTP tabs
/// and spaces trimmed.
fn split_values(value: &str) -> Vec<String> {
    let chars: Vec<char> = value.chars().collect();
    let trim = |s: &str| s.trim_matches(|c| matches!(c, '\t' | ' ')).to_owned();
    let mut out = Vec::new();
    let mut current = String::new();
    let mut pos = 0;
    while pos < chars.len() {
        match chars[pos] {
            '"' => {
                current.push('"');
                pos += 1;
                while pos < chars.len() {
                    let c = chars[pos];
                    current.push(c);
                    pos += 1;
                    if c == '\\' {
                        if pos < chars.len() {
                            current.push(chars[pos]);
                            pos += 1;
                        }
                    } else if c == '"' {
                        break;
                    }
                }
            }
            ',' => {
                out.push(trim(&current));
                current.clear();
                pos += 1;
            }
            c => {
                current.push(c);
                pos += 1;
            }
        }
    }
    out.push(trim(&current));
    out
}

/// Fetch's "extract a MIME type" from the `Content-Type` of a header list
/// (its values combined with `, `): the last value that parses and is not
/// `*/*`, with the charset of an earlier value of the same essence when it
/// has none of its own.
pub(crate) fn extract(content_type: Option<&str>) -> Option<MimeType> {
    let mut charset: Option<String> = None;
    let mut essence: Option<String> = None;
    let mut mime: Option<MimeType> = None;
    for value in split_values(content_type?) {
        let Some(mut next) = parse(&value) else { continue };
        let next_essence = next.essence();
        if next_essence == "*/*" {
            continue;
        }
        if essence.as_deref() != Some(next_essence.as_str()) {
            charset = next.param("charset").map(str::to_owned);
            essence = Some(next_essence);
        } else if next.param("charset").is_none()
            && let Some(charset) = &charset
        {
            next.params.push(("charset".to_owned(), charset.clone()));
        }
        mime = Some(next);
    }
    mime
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round(s: &str) -> Option<String> {
        parse(s).map(|m| m.serialize())
    }

    #[test]
    fn mime_types_parse_serialize_and_come_out_of_headers() {
        assert_eq!(round("Text/HTML").as_deref(), Some("text/html"));
        assert_eq!(round(" \ttext/html ; Charset=UTF-8 ").as_deref(), Some("text/html;charset=UTF-8"));
        assert_eq!(round("text/html;charset=\"a b\";x=\"q\\\"r\"").as_deref(), Some("text/html;charset=\"a b\";x=\"q\\\"r\""));
        assert_eq!(round("text/html;charset=\"utf-8\"").as_deref(), Some("text/html;charset=utf-8"));
        assert_eq!(round("text/html;charset=a;charset=b").as_deref(), Some("text/html;charset=a"), "the first of a name wins");
        assert_eq!(round("text/html;;a;=b; c = d ;e=").as_deref(), Some("text/html"), "no name, no value, a name with a space");
        assert_eq!(round("text/html;a=\"\"").as_deref(), Some("text/html;a=\"\""), "an empty quoted value is kept, quoted");
        assert_eq!(round("text/html;a=\"b\\").as_deref(), Some("text/html;a=\"b\\\\\""), "a trailing backslash is kept");
        assert_eq!(round("text/html;a=\"b\"junk;c=d").as_deref(), Some("text/html;a=b;c=d"));
        assert_eq!(round("x/y;a=b\u{100}"), Some("x/y".to_owned()), "a value outside the quoted-string code points is dropped");
        for bad in ["", "text", "/html", "text/", "te xt/html", "text/ht ml", "text/html/x;a=b", "text/;a=b"] {
            assert_eq!(round(bad), None, "{bad:?}");
        }
        let got = |s: &str| extract(Some(s)).map(|m| m.serialize());
        assert_eq!(got("text/plain;charset=gbk, text/html").as_deref(), Some("text/html"));
        assert_eq!(got("text/html;charset=gbk, text/html").as_deref(), Some("text/html;charset=gbk"), "the same essence keeps the charset");
        assert_eq!(got("text/html;charset=gbk, text/html;charset=utf-8, text/html").as_deref(), Some("text/html;charset=gbk"));
        assert_eq!(got("text/html, */*, bogus").as_deref(), Some("text/html"));
        assert_eq!(got("text/html;x=\"a,b\", ").as_deref(), Some("text/html;x=\"a,b\""), "a comma inside quotes does not split");
        assert_eq!(got("*/*"), None);
        assert_eq!(extract(None), None);
    }
}
