//! Jinja tag scanning and a small expression parser for dbt model files.
//!
//! Only the syntax dbt models actually lean on is understood: `{{ … }}`
//! expressions, `{% … %}` statements, `{# … #}` comments, whitespace
//! control dashes, and expressions built from names, attribute access,
//! calls, literals, lists, dicts, `~` concatenation and simple boolean
//! tests. Anything else parses to an error the caller turns into "can't
//! render this here".

use std::ops::Range;

/// What kind of Jinja tag a [`Tag`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TagKind {
    /// `{{ … }}`
    Expression,
    /// `{% … %}`
    Statement,
    /// `{# … #}`
    Comment,
}

/// One Jinja tag in a template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tag {
    pub kind: TagKind,
    /// Byte range of the whole tag, delimiters included.
    pub span: Range<usize>,
    /// Byte range between the delimiters (and any whitespace-control dash).
    pub inner: Range<usize>,
    /// `{{-` / `{%-`: strip whitespace before the tag.
    pub trim_before: bool,
    /// `-}}` / `-%}`: strip whitespace after the tag.
    pub trim_after: bool,
    /// The closing delimiter was never found; the tag runs to end of text.
    pub unterminated: bool,
}

/// True when `src` contains any Jinja tag opener. The cheap gate that
/// keeps plain SQL off every dbt code path.
pub fn has_jinja(src: &str) -> bool {
    src.contains("{{") || src.contains("{%") || src.contains("{#")
}

/// Every Jinja tag in `src`, in order. String literals inside expressions
/// and statements are skipped, so a `'}}'` inside a call does not end it.
pub fn scan_tags(src: &str) -> Vec<Tag> {
    let bytes = src.as_bytes();
    let mut tags = Vec::new();
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] != b'{' {
            i += 1;
            continue;
        }
        let kind = match bytes[i + 1] {
            b'{' => TagKind::Expression,
            b'%' => TagKind::Statement,
            b'#' => TagKind::Comment,
            _ => {
                i += 1;
                continue;
            }
        };
        let start = i;
        let mut inner_start = i + 2;
        let trim_before = bytes.get(inner_start) == Some(&b'-');
        if trim_before {
            inner_start += 1;
        }
        let close: &[u8] = match kind {
            TagKind::Expression => b"}}",
            TagKind::Statement => b"%}",
            TagKind::Comment => b"#}",
        };
        let mut j = inner_start;
        let mut quote: Option<u8> = None;
        let mut found = None;
        while j < bytes.len() {
            let b = bytes[j];
            if let Some(q) = quote {
                if b == b'\\' {
                    j += 2;
                    continue;
                }
                if b == q {
                    quote = None;
                }
                j += 1;
                continue;
            }
            if kind != TagKind::Comment && (b == b'\'' || b == b'"') {
                quote = Some(b);
                j += 1;
                continue;
            }
            if bytes[j..].starts_with(close) {
                found = Some(j);
                break;
            }
            j += 1;
        }
        match found {
            Some(close_at) => {
                let trim_after = close_at > inner_start && bytes[close_at - 1] == b'-';
                let inner_end = if trim_after { close_at - 1 } else { close_at };
                let end = close_at + 2;
                tags.push(Tag {
                    kind,
                    span: start..end,
                    inner: inner_start..inner_end.max(inner_start),
                    trim_before,
                    trim_after,
                    unterminated: false,
                });
                i = end;
            }
            None => {
                tags.push(Tag {
                    kind,
                    span: start..bytes.len(),
                    inner: inner_start.min(bytes.len())..bytes.len(),
                    trim_before,
                    trim_after: false,
                    unterminated: true,
                });
                break;
            }
        }
    }
    tags
}

/// A parsed Jinja expression.
#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Str(String),
    Num(String),
    Bool(bool),
    None,
    Name(String),
    Attr(Box<Expr>, String),
    Call {
        func: Box<Expr>,
        args: Vec<Expr>,
        kwargs: Vec<(String, Expr)>,
    },
    List(Vec<Expr>),
    Dict(Vec<(Expr, Expr)>),
    /// `a ~ b ~ c`
    Concat(Vec<Expr>),
    Not(Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    Compare {
        left: Box<Expr>,
        equal: bool,
        right: Box<Expr>,
    },
}

impl Expr {
    /// The function name of a plain call (`ref(…)` → `ref`).
    pub fn call_name(&self) -> Option<&str> {
        match self {
            Expr::Call { func, .. } => match func.as_ref() {
                Expr::Name(name) => Some(name),
                _ => None,
            },
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Ident(String),
    Str(String),
    Num(String),
    Punct(&'static str),
}

fn lex(src: &str) -> Result<Vec<Tok>, String> {
    let chars: Vec<char> = src.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if c == '\'' || c == '"' {
            let mut s = String::new();
            let mut j = i + 1;
            let mut closed = false;
            while j < chars.len() {
                let d = chars[j];
                if d == '\\' && j + 1 < chars.len() {
                    s.push(chars[j + 1]);
                    j += 2;
                    continue;
                }
                if d == c {
                    closed = true;
                    break;
                }
                s.push(d);
                j += 1;
            }
            if !closed {
                return Err("unterminated string".into());
            }
            out.push(Tok::Str(s));
            i = j + 1;
            continue;
        }
        if c.is_ascii_digit() {
            let mut j = i;
            while j < chars.len() && (chars[j].is_ascii_digit() || chars[j] == '.') {
                j += 1;
            }
            out.push(Tok::Num(chars[i..j].iter().collect()));
            i = j;
            continue;
        }
        if c.is_alphabetic() || c == '_' {
            let mut j = i;
            while j < chars.len() && (chars[j].is_alphanumeric() || chars[j] == '_') {
                j += 1;
            }
            out.push(Tok::Ident(chars[i..j].iter().collect()));
            i = j;
            continue;
        }
        let two: String = chars[i..(i + 2).min(chars.len())].iter().collect();
        let punct: &'static str = match two.as_str() {
            "==" => "==",
            "!=" => "!=",
            _ => match c {
                '(' => "(",
                ')' => ")",
                '[' => "[",
                ']' => "]",
                '{' => "{",
                '}' => "}",
                ',' => ",",
                '.' => ".",
                '=' => "=",
                ':' => ":",
                '~' => "~",
                other => return Err(format!("unsupported character `{other}`")),
            },
        };
        i += punct.len();
        out.push(Tok::Punct(punct));
    }
    Ok(out)
}

/// How deep an expression may nest, and how many parts it may chain with
/// `or`, `and`, `.` and calls. Each becomes a level of the tree, which is
/// read and dropped by recursion: too many would overflow the stack.
const MAX_DEPTH: usize = 100;
const MAX_LINKS: usize = 1_000;

struct Parser {
    toks: Vec<Tok>,
    pos: usize,
    depth: usize,
    links: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }

    fn peek_punct(&self, p: &str) -> bool {
        matches!(self.peek(), Some(Tok::Punct(q)) if *q == p)
    }

    fn peek_ident(&self, word: &str) -> bool {
        matches!(self.peek(), Some(Tok::Ident(w)) if w == word)
    }

    fn expect(&mut self, p: &str) -> Result<(), String> {
        if self.peek_punct(p) {
            self.pos += 1;
            Ok(())
        } else {
            Err(format!("expected `{p}`"))
        }
    }

    fn link(&mut self) -> Result<(), String> {
        self.links += 1;
        if self.links > MAX_LINKS {
            return Err("expression too long".into());
        }
        Ok(())
    }

    fn parse_or(&mut self) -> Result<Expr, String> {
        let mut left = self.parse_and()?;
        while self.peek_ident("or") {
            self.link()?;
            self.pos += 1;
            let right = self.parse_and()?;
            left = Expr::Or(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_and(&mut self) -> Result<Expr, String> {
        let mut left = self.parse_not()?;
        while self.peek_ident("and") {
            self.link()?;
            self.pos += 1;
            let right = self.parse_not()?;
            left = Expr::And(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_not(&mut self) -> Result<Expr, String> {
        // Every nested expression comes through here.
        if self.depth == MAX_DEPTH {
            return Err("expression nested too deeply".into());
        }
        self.depth += 1;
        let expr = if self.peek_ident("not") {
            self.pos += 1;
            Expr::Not(Box::new(self.parse_not()?))
        } else {
            self.parse_compare()?
        };
        self.depth -= 1;
        Ok(expr)
    }

    fn parse_compare(&mut self) -> Result<Expr, String> {
        let left = self.parse_concat()?;
        let equal = if self.peek_punct("==") {
            true
        } else if self.peek_punct("!=") {
            false
        } else {
            return Ok(left);
        };
        self.pos += 1;
        let right = self.parse_concat()?;
        Ok(Expr::Compare {
            left: Box::new(left),
            equal,
            right: Box::new(right),
        })
    }

    fn parse_concat(&mut self) -> Result<Expr, String> {
        let first = self.parse_postfix()?;
        if !self.peek_punct("~") {
            return Ok(first);
        }
        let mut parts = vec![first];
        while self.peek_punct("~") {
            self.pos += 1;
            parts.push(self.parse_postfix()?);
        }
        Ok(Expr::Concat(parts))
    }

    fn parse_postfix(&mut self) -> Result<Expr, String> {
        let mut expr = self.parse_primary()?;
        loop {
            if self.peek_punct(".") {
                self.link()?;
                self.pos += 1;
                match self.peek().cloned() {
                    Some(Tok::Ident(name)) => {
                        self.pos += 1;
                        expr = Expr::Attr(Box::new(expr), name);
                    }
                    _ => return Err("expected attribute name".into()),
                }
            } else if self.peek_punct("(") {
                self.link()?;
                self.pos += 1;
                let mut args = Vec::new();
                let mut kwargs = Vec::new();
                while !self.peek_punct(")") {
                    if let (Some(Tok::Ident(name)), Some(Tok::Punct("="))) = (
                        self.toks.get(self.pos).cloned(),
                        self.toks.get(self.pos + 1),
                    ) {
                        self.pos += 2;
                        kwargs.push((name, self.parse_or()?));
                    } else {
                        args.push(self.parse_or()?);
                    }
                    if self.peek_punct(",") {
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
                self.expect(")")?;
                expr = Expr::Call {
                    func: Box::new(expr),
                    args,
                    kwargs,
                };
            } else {
                return Ok(expr);
            }
        }
    }

    fn parse_primary(&mut self) -> Result<Expr, String> {
        let tok = self.peek().cloned().ok_or("unexpected end of expression")?;
        self.pos += 1;
        match tok {
            Tok::Str(s) => Ok(Expr::Str(s)),
            Tok::Num(n) => Ok(Expr::Num(n)),
            Tok::Ident(word) => Ok(match word.as_str() {
                "true" | "True" => Expr::Bool(true),
                "false" | "False" => Expr::Bool(false),
                "none" | "None" => Expr::None,
                _ => Expr::Name(word),
            }),
            Tok::Punct("(") => {
                let inner = self.parse_or()?;
                self.expect(")")?;
                Ok(inner)
            }
            Tok::Punct("[") => {
                let mut items = Vec::new();
                while !self.peek_punct("]") {
                    items.push(self.parse_or()?);
                    if self.peek_punct(",") {
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
                self.expect("]")?;
                Ok(Expr::List(items))
            }
            Tok::Punct("{") => {
                let mut entries = Vec::new();
                while !self.peek_punct("}") {
                    let key = self.parse_or()?;
                    self.expect(":")?;
                    let value = self.parse_or()?;
                    entries.push((key, value));
                    if self.peek_punct(",") {
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
                self.expect("}")?;
                Ok(Expr::Dict(entries))
            }
            Tok::Punct(p) => Err(format!("unexpected `{p}`")),
        }
    }
}

/// Parse one Jinja expression (the inside of `{{ … }}`, or the condition
/// of an `{% if … %}`). Filters, arithmetic and anything else outside the
/// supported grammar is an error.
pub fn parse_expr(src: &str) -> Result<Expr, String> {
    let toks = lex(src)?;
    if toks.is_empty() {
        return Err("empty expression".into());
    }
    let mut parser = Parser {
        toks,
        pos: 0,
        depth: 0,
        links: 0,
    };
    let expr = parser.parse_or()?;
    if parser.pos != parser.toks.len() {
        return Err("unsupported expression".into());
    }
    Ok(expr)
}

/// The keyword that starts a statement tag (`if`, `endif`, `set`, `for`, …)
/// and the rest of its text.
pub fn statement_parts(inner: &str) -> (&str, &str) {
    let trimmed = inner.trim();
    let end = trimmed
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(trimmed.len());
    (&trimmed[..end], trimmed[end..].trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_all_three_tag_kinds_with_whitespace_control() {
        let src = "select 1 {{- ref('a') }} {%- if x -%}y{% endif %}{# note #}";
        let tags = scan_tags(src);
        assert_eq!(tags.len(), 4);
        assert_eq!(tags[0].kind, TagKind::Expression);
        assert!(tags[0].trim_before);
        assert!(!tags[0].trim_after);
        assert_eq!(&src[tags[0].inner.clone()], " ref('a') ");
        assert_eq!(tags[1].kind, TagKind::Statement);
        assert!(tags[1].trim_before && tags[1].trim_after);
        assert_eq!(&src[tags[1].inner.clone()], " if x ");
        assert_eq!(tags[3].kind, TagKind::Comment);
    }

    #[test]
    fn closing_braces_inside_a_string_do_not_end_the_tag() {
        let src = "{{ var('x', '}}') }} tail";
        let tags = scan_tags(src);
        assert_eq!(tags.len(), 1);
        assert_eq!(&src[tags[0].span.clone()], "{{ var('x', '}}') }}");
    }

    #[test]
    fn unterminated_tag_runs_to_end() {
        let tags = scan_tags("select {{ ref('a'");
        assert_eq!(tags.len(), 1);
        assert!(tags[0].unterminated);
        assert_eq!(tags[0].span.end, "select {{ ref('a'".len());
    }

    #[test]
    fn plain_sql_has_no_jinja() {
        assert!(!has_jinja("select '{' from t"));
        assert!(has_jinja("select {{ this }}"));
    }

    #[test]
    fn parses_calls_with_positional_and_keyword_args() {
        let expr = parse_expr("config(materialized='table', alias=\"x\", tags=['a', 'b'])")
            .expect("parses");
        let Expr::Call { args, kwargs, .. } = &expr else {
            panic!("not a call: {expr:?}");
        };
        assert!(args.is_empty());
        assert_eq!(kwargs.len(), 3);
        assert_eq!(kwargs[1], ("alias".into(), Expr::Str("x".into())));
        assert_eq!(expr.call_name(), Some("config"));
    }

    #[test]
    fn parses_attribute_access_concat_and_comparisons() {
        assert_eq!(
            parse_expr("target.schema").unwrap(),
            Expr::Attr(Box::new(Expr::Name("target".into())), "schema".into())
        );
        assert!(matches!(
            parse_expr("'a' ~ var('b')").unwrap(),
            Expr::Concat(parts) if parts.len() == 2
        ));
        assert!(matches!(
            parse_expr("not is_incremental() and target.name == 'dev'").unwrap(),
            Expr::And(..)
        ));
    }

    #[test]
    fn filters_and_arithmetic_are_rejected() {
        assert!(parse_expr("x | upper").is_err());
        assert!(parse_expr("1 + 2").is_err());
        assert!(parse_expr("").is_err());
    }

    #[test]
    fn deep_nesting_is_an_error_not_a_stack_overflow() {
        let many = 100_000;
        for src in [
            "(".repeat(many),
            "[".repeat(many),
            "not ".repeat(many),
            format!("a{}", " or a".repeat(many)),
            format!("a{}", ".a".repeat(many)),
            format!("a{}", "()".repeat(many)),
        ] {
            assert!(parse_expr(&src).is_err(), "{}", &src[..8]);
        }
        let fine = format!("{}a{}", "(".repeat(50), ")".repeat(50));
        assert_eq!(parse_expr(&fine), Ok(Expr::Name("a".into())));
    }

    #[test]
    fn statement_keyword_is_split_off() {
        assert_eq!(
            statement_parts(" if is_incremental() "),
            ("if", "is_incremental()")
        );
        assert_eq!(statement_parts("endif"), ("endif", ""));
        assert_eq!(statement_parts(" set x = 1"), ("set", "x = 1"));
    }
}
