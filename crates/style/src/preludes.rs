//! The parts of the at-rule preludes the CSSOM exposes one by one
//! (`CSSNamespaceRule.prefix`, `CSSContainerRule.containerName`,
//! `CSSScopeRule.start`, ...).

use cssparser::{ParseError, Parser, ParserInput};

/// The parts of an `@namespace` prelude: prefix (if any) and name.
pub fn namespace_parts(prelude: &str) -> (Option<String>, String) {
    let mut input = ParserInput::new(prelude);
    let mut parser = Parser::new(&mut input);
    let prefix = parser.try_parse(|i| i.expect_ident().map(|s| s.to_string())).ok();
    let name = parser.expect_url_or_string().map(|s| s.to_string()).unwrap_or_default();
    (prefix, name)
}

/// The parts of an `@container` prelude: name (empty without one) and
/// query.
pub fn container_parts(prelude: &str) -> (String, String) {
    let mut input = ParserInput::new(prelude);
    let mut parser = Parser::new(&mut input);
    // `not` opens a query, it is never a name.
    let name = parser
        .try_parse(|i| {
            let ident = i.expect_ident()?.to_string();
            if ident.eq_ignore_ascii_case("not") { Err(i.new_custom_error::<(), ()>(())) } else { Ok(ident) }
        })
        .unwrap_or_default();
    parser.skip_whitespace();
    let start = parser.position();
    while parser.next().is_ok() {}
    (name, parser.slice_from(start).trim().to_owned())
}

/// What stands between the parentheses that come next, if they do.
fn inside(parser: &mut Parser<'_, '_>) -> Option<String> {
    parser
        .try_parse(|i| {
            i.expect_parenthesis_block()?;
            i.parse_nested_block(|i| {
                let start = i.position();
                while i.next().is_ok() {}
                Ok::<_, ParseError<'_, ()>>(i.slice_from(start).trim().to_owned())
            })
        })
        .ok()
}

/// The parts of an `@scope` prelude: `(start)` and `to (end)`.
pub fn scope_parts(prelude: &str) -> (Option<String>, Option<String>) {
    let mut input = ParserInput::new(prelude);
    let mut parser = Parser::new(&mut input);
    let start = inside(&mut parser);
    let end = if parser.try_parse(|i| i.expect_ident_matching("to")).is_ok() { inside(&mut parser) } else { None };
    (start, end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prelude_parts() {
        assert_eq!(namespace_parts("svg url(http://www.w3.org/2000/svg)"), (Some("svg".into()), "http://www.w3.org/2000/svg".into()));
        assert_eq!(namespace_parts("\"http://x/\""), (None, "http://x/".into()));
        assert_eq!(container_parts("card (min-width: 10px)"), ("card".into(), "(min-width: 10px)".into()));
        assert_eq!(container_parts("not (min-width: 10px)"), (String::new(), "not (min-width: 10px)".into()));
        assert_eq!(scope_parts("(.a) to (.b > c)"), (Some(".a".into()), Some(".b > c".into())));
        assert_eq!(scope_parts("to (.b)"), (None, Some(".b".into())));
        assert_eq!(scope_parts(""), (None, None));
    }
}
