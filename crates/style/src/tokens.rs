//! Serializing a run of CSS tokens back to text in one normal form, for
//! the parts of the CSSOM that give back what the author wrote: a media
//! or container query, an at-rule's prelude, a descriptor's value.

use cssparser::{Parser, ParserInput, ToCss, Token};

/// How a run of tokens is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Form {
    /// A query (`screen and (min-width:100PX)` is `screen and (min-width:
    /// 100px)`): keywords, feature names and units in lower case, one
    /// space between the parts, `: ` after a feature's name, a space each
    /// side of a comparison and of a ratio's `/`.
    Query,
    /// A value: the tokens in their canonical form, a space where the
    /// author had one, `, ` after a comma.
    Value,
}

/// `src` in its normal form.
pub fn normalize(src: &str, form: Form) -> String {
    let mut input = ParserInput::new(src);
    let mut parser = Parser::new(&mut input);
    let mut out = String::new();
    write_tokens(&mut parser, form, &mut out);
    out
}

fn write_tokens(input: &mut Parser<'_, '_>, form: Form, out: &mut String) {
    let lower = form == Form::Query;
    // Whether white space came before the token, and whether anything was
    // written in this block yet.
    let mut space = false;
    let mut first = true;
    // After `:`, `,` and the like nothing more is put before the next
    // token.
    let mut glued = true;
    loop {
        let token = match input.next_including_whitespace() {
            Ok(t) => t.clone(),
            Err(_) => break,
        };
        if matches!(token, Token::WhiteSpace(_)) {
            space = true;
            continue;
        }
        let between = |out: &mut String, glued: bool, space: bool, first: bool| {
            if !glued && !first && (lower || space) {
                out.push(' ');
            }
        };
        match &token {
            Token::Comma => {
                out.push_str(", ");
                glued = true;
            }
            Token::Colon if lower => {
                out.push_str(": ");
                glued = true;
            }
            Token::Delim('=') if lower && !space && out.ends_with(['<', '>']) => {
                out.push('=');
                glued = false;
            }
            Token::Delim('/') => {
                if !first {
                    out.push(' ');
                }
                out.push_str("/ ");
                glued = true;
            }
            Token::Function(name) => {
                between(out, glued, space, first);
                if lower {
                    out.push_str(&name.to_ascii_lowercase());
                } else {
                    let _ = cssparser::serialize_identifier(name, out);
                }
                out.push('(');
                let _ = input.parse_nested_block(|i| {
                    write_tokens(i, form, out);
                    Ok::<_, cssparser::ParseError<'_, ()>>(())
                });
                out.push(')');
                glued = false;
            }
            Token::ParenthesisBlock | Token::SquareBracketBlock | Token::CurlyBracketBlock => {
                between(out, glued, space, first);
                let (open, close) = match token {
                    Token::ParenthesisBlock => ('(', ')'),
                    Token::SquareBracketBlock => ('[', ']'),
                    _ => ('{', '}'),
                };
                out.push(open);
                let _ = input.parse_nested_block(|i| {
                    write_tokens(i, form, out);
                    Ok::<_, cssparser::ParseError<'_, ()>>(())
                });
                out.push(close);
                glued = false;
            }
            Token::Ident(name) => {
                between(out, glued, space, first);
                if lower {
                    let _ = cssparser::serialize_identifier(&name.to_ascii_lowercase(), out);
                } else {
                    let _ = cssparser::serialize_identifier(name, out);
                }
                glued = false;
            }
            Token::Dimension { value, int_value, unit, .. } => {
                between(out, glued, space, first);
                let number = Token::Number { has_sign: false, value: *value, int_value: *int_value };
                out.push_str(&number.to_css_string());
                out.push_str(&unit.to_ascii_lowercase());
                glued = false;
            }
            Token::Number { value, int_value, .. } => {
                between(out, glued, space, first);
                let number = Token::Number { has_sign: false, value: *value, int_value: *int_value };
                out.push_str(&number.to_css_string());
                glued = false;
            }
            Token::Percentage { unit_value, int_value, .. } => {
                between(out, glued, space, first);
                let number = Token::Percentage { has_sign: false, unit_value: *unit_value, int_value: *int_value };
                out.push_str(&number.to_css_string());
                glued = false;
            }
            Token::UnquotedUrl(url) => {
                between(out, glued, space, first);
                out.push_str("url(");
                let _ = cssparser::serialize_string(url, out);
                out.push(')');
                glued = false;
            }
            other => {
                between(out, glued, space, first);
                out.push_str(&other.to_css_string());
                glued = false;
            }
        }
        space = false;
        first = false;
    }
    // A trailing `, ` or `: ` loses its space.
    while out.ends_with(' ') {
        out.pop();
    }
}

/// A CSS string literal for `text` (`url("…")`'s inside, an `@import`'s
/// target).
pub fn string(text: &str) -> String {
    let mut out = String::new();
    let _ = cssparser::serialize_string(text, &mut out);
    out
}

/// `text` as a CSS identifier, escaped where needed.
pub fn identifier(text: &str) -> String {
    let mut out = String::new();
    let _ = cssparser::serialize_identifier(text, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queries_and_values_take_their_normal_form() {
        assert_eq!(normalize("SCREEN  AND (MIN-WIDTH:100PX)", Form::Query), "screen and (min-width: 100px)");
        assert_eq!(normalize("(400px<=width<800px)", Form::Query), "(400px <= width < 800px)");
        assert_eq!(normalize("(aspect-ratio:16/9)", Form::Query), "(aspect-ratio: 16 / 9)");
        assert_eq!(normalize("not  ( color )", Form::Query), "not (color)");
        assert_eq!(normalize("url(a.woff)  format('woff'),local( x )", Form::Value), "url(\"a.woff\") format(\"woff\"), local(x)");
        assert_eq!(normalize("1.50  Auto", Form::Value), "1.5 Auto");
    }
}
