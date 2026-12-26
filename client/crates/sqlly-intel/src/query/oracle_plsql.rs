//! Oracle PL/SQL outline parser, spec/body parity checker, and anonymous-block
//! test harness generator (Toad "Execute PL/SQL" equivalent).
//!
//! Names keep the spelling of the source, including double quotes, so they
//! can go straight back into SQL. Compare them with [`plsql_name_key`].

use std::collections::HashSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlsqlUnitKind {
    PackageSpec,
    PackageBody,
    Procedure,
    Function,
    Trigger,
    TypeSpec,
    TypeBody,
    AnonymousBlock,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlsqlMemberKind {
    Procedure,
    Function,
    Cursor,
    Type,
    Exception,
    Constant,
    Variable,
}

impl PlsqlMemberKind {
    pub fn is_subprogram(self) -> bool {
        matches!(self, Self::Procedure | Self::Function)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlsqlParamMode {
    In,
    Out,
    InOut,
}

impl PlsqlParamMode {
    pub fn as_sql(self) -> &'static str {
        match self {
            Self::In => "IN",
            Self::Out => "OUT",
            Self::InOut => "IN OUT",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlsqlParam {
    pub name: String,
    pub mode: PlsqlParamMode,
    pub data_type: String,
    pub default_expr: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlsqlMember {
    pub kind: PlsqlMemberKind,
    pub name: String,
    pub params: Vec<PlsqlParam>,
    pub return_type: Option<String>,
    /// What a `TYPE`/`SUBTYPE` stands for, or a constant's or variable's
    /// data type: the text after `IS` or the name, up to the semicolon.
    pub definition: Option<String>,
    /// A subprogram with an implementation (not a declaration), or a cursor
    /// with its query.
    pub has_body: bool,
    /// A `PIPELINED` function, which only SQL can call.
    pub pipelined: bool,
    pub start: usize,
    pub end: usize,
    pub line: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlsqlUnit {
    pub kind: PlsqlUnitKind,
    pub owner: Option<String>,
    pub name: String,
    pub params: Vec<PlsqlParam>,
    pub return_type: Option<String>,
    pub pipelined: bool,
    /// The source is obfuscated with Oracle's `wrap`: only the name is known.
    pub wrapped: bool,
    pub start: usize,
    pub end: usize,
    pub line: usize,
    pub members: Vec<PlsqlMember>,
}

/// The dictionary spelling of a name as written in source: quoted names keep
/// their case, everything else folds to upper case.
pub fn plsql_name_key(name: &str) -> String {
    match name.strip_prefix('"') {
        Some(rest) => rest.strip_suffix('"').unwrap_or(rest).to_string(),
        None => name.to_uppercase(),
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Tok {
    /// Upper-cased text; quoted identifiers and strings keep theirs, so they
    /// can never be taken for a keyword.
    pub(crate) upper: String,
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) line: usize,
    first_on_line: bool,
}

/// The offset just past an Oracle `q'[...]'` literal whose `q` is at `at`.
fn q_quote_end(bytes: &[u8], sql: &str, at: usize) -> Option<usize> {
    if !matches!(bytes.get(at), Some(b'q' | b'Q')) || bytes.get(at + 1) != Some(&b'\'') {
        return None;
    }
    let open = sql.get(at + 2..)?.chars().next()?;
    if open.is_whitespace() {
        return None;
    }
    let close = match open {
        '[' => ']',
        '(' => ')',
        '{' => '}',
        '<' => '>',
        other => other,
    };
    let body = at + 2 + open.len_utf8();
    let terminator = format!("{close}'");
    Some(
        sql[body..]
            .find(&terminator)
            .map_or(sql.len(), |pos| body + pos + terminator.len()),
    )
}

fn plain_string_end(bytes: &[u8], at: usize) -> usize {
    let mut i = at + 1;
    while i < bytes.len() {
        if bytes[i] == b'\'' {
            if bytes.get(i + 1) == Some(&b'\'') {
                i += 2;
                continue;
            }
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

pub(crate) fn tokenize_plsql(sql: &str) -> Vec<Tok> {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut line = 1usize;
    let mut first_on_line = true;
    let mut out: Vec<Tok> = Vec::new();

    while i < len {
        let b = bytes[i];
        if b == b'\n' {
            line += 1;
            first_on_line = true;
            i += 1;
            continue;
        }
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let end = sql[i + 2..].find("*/").map_or(len, |pos| i + 2 + pos + 2);
            line += sql[i..end].matches('\n').count();
            i = end;
            continue;
        }

        let start = i;
        let national = matches!(b, b'n' | b'N') as usize;
        let mut keep_case = true;
        let end = if b == b'\'' {
            plain_string_end(bytes, i)
        } else if let Some(end) =
            q_quote_end(bytes, sql, i).or_else(|| q_quote_end(bytes, sql, i + national))
        {
            end
        } else if national == 1 && bytes.get(i + 1) == Some(&b'\'') {
            plain_string_end(bytes, i + 1)
        } else if b == b'"' {
            sql[i + 1..].find('"').map_or(len, |pos| i + 1 + pos + 1)
        } else {
            keep_case = false;
            let word = sql[i..]
                .find(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '$' | '#' | '%')))
                .map_or(len, |pos| i + pos);
            if word > i {
                word
            } else if b == b':' && bytes.get(i + 1) == Some(&b'=') {
                i + 2
            } else {
                i + sql[i..].chars().next().map_or(1, char::len_utf8)
            }
        };
        let text = &sql[start..end];
        out.push(Tok {
            upper: if keep_case {
                text.to_string()
            } else {
                text.to_uppercase()
            },
            start,
            end,
            line,
            first_on_line,
        });
        first_on_line = false;
        line += text.matches('\n').count();
        i = end;
    }
    out
}

struct Signature {
    params: Vec<PlsqlParam>,
    return_type: Option<String>,
    pipelined: bool,
    has_body: bool,
    /// Index of the token that ended the signature: `IS`, `AS`, or `;`.
    next: usize,
}

struct Parser<'a> {
    sql: &'a str,
    toks: Vec<Tok>,
}

impl Parser<'_> {
    fn is(&self, idx: usize, word: &str) -> bool {
        self.toks.get(idx).is_some_and(|t| t.upper == word)
    }

    fn word(&self, idx: usize) -> &str {
        self.toks.get(idx).map_or("", |t| t.upper.as_str())
    }

    fn raw(&self, idx: usize) -> &str {
        self.toks.get(idx).map_or("", |t| &self.sql[t.start..t.end])
    }

    fn end_of(&self, idx: usize) -> usize {
        self.toks
            .get(idx.min(self.toks.len().saturating_sub(1)))
            .map_or(self.sql.len(), |t| t.end)
    }

    /// The source between two tokens without its comments: one space wherever
    /// the source had any gap.
    fn text(&self, from: usize, to: usize) -> String {
        let mut out = String::new();
        let mut previous_end = None;
        for tok in self.toks.get(from..to.min(self.toks.len())).unwrap_or(&[]) {
            if previous_end.is_some_and(|end| end != tok.start) {
                out.push(' ');
            }
            out.push_str(&self.sql[tok.start..tok.end]);
            previous_end = Some(tok.end);
        }
        out
    }

    /// A type as written, with the gaps Oracle allows around `.` and `%`
    /// closed so equal types compare equal.
    fn type_text(&self, from: usize, to: usize) -> String {
        self.text(from, to)
            .replace(" .", ".")
            .replace(". ", ".")
            .replace(" %", "%")
            .replace("% ", "%")
    }

    fn is_slash_line(&self, idx: usize) -> bool {
        self.is(idx, "/")
            && self.toks[idx].first_on_line
            && self.toks.get(idx + 1).is_none_or(|t| t.first_on_line)
    }

    /// Index of the next token at the current parenthesis depth that `stop`
    /// accepts, or the end of input.
    fn find_top_level(&self, mut idx: usize, stop: impl Fn(&str) -> bool) -> usize {
        let mut depth = 0usize;
        while let Some(tok) = self.toks.get(idx) {
            if depth == 0 && stop(&tok.upper) {
                return idx;
            }
            match tok.upper.as_str() {
                "(" => depth += 1,
                ")" => depth = depth.saturating_sub(1),
                _ => {}
            }
            idx += 1;
        }
        idx
    }

    fn after_semicolon(&self, idx: usize) -> usize {
        (self.find_top_level(idx, |w| w == ";") + 1).min(self.toks.len())
    }

    fn qualified_name(&self, idx: usize) -> (Option<String>, String, usize) {
        let first = self.raw(idx).to_string();
        if self.is(idx + 1, ".") && idx + 2 < self.toks.len() {
            return (Some(first), self.raw(idx + 2).to_string(), idx + 3);
        }
        (None, first, (idx + 1).min(self.toks.len()))
    }

    fn params(&self, open: usize) -> (Vec<PlsqlParam>, usize) {
        if !self.is(open, "(") {
            return (Vec::new(), open);
        }
        let mut params = Vec::new();
        let mut from = open + 1;
        loop {
            let to = self.find_top_level(from, |w| w == "," || w == ")");
            if to > from {
                params.push(self.param(from, to));
            }
            if self.is(to, ",") {
                from = to + 1;
            } else {
                return (params, (to + 1).min(self.toks.len()));
            }
        }
    }

    fn param(&self, from: usize, to: usize) -> PlsqlParam {
        let mut pos = from + 1;
        let mut mode = PlsqlParamMode::In;
        if self.is(pos, "IN") {
            pos += 1;
            if self.is(pos, "OUT") {
                mode = PlsqlParamMode::InOut;
                pos += 1;
            }
        } else if self.is(pos, "OUT") {
            mode = PlsqlParamMode::Out;
            pos += 1;
        }
        if self.is(pos, "NOCOPY") {
            pos += 1;
        }
        let split = self
            .find_top_level(pos, |w| w == ":=" || w == "DEFAULT")
            .min(to);
        PlsqlParam {
            name: self.raw(from).to_string(),
            mode,
            data_type: self.type_text(pos.min(split), split),
            default_expr: (split + 1 < to).then(|| self.text(split + 1, to)),
        }
    }

    /// Everything from the parameter list to the `IS`/`AS` or `;` after it.
    fn signature(&self, idx: usize, function: bool) -> Signature {
        let (params, mut idx) = self.params(idx);
        let mut return_type = None;
        if function && self.is(idx, "RETURN") {
            idx += 1;
            if self.is(idx, "SELF") && self.is(idx + 1, "AS") && self.is(idx + 2, "RESULT") {
                return_type = Some("SELF AS RESULT".to_string());
                idx += 3;
            } else {
                let end = self.find_top_level(idx, |w| {
                    matches!(
                        w,
                        "IS" | "AS"
                            | ";"
                            | ","
                            | ")"
                            | "DETERMINISTIC"
                            | "PIPELINED"
                            | "RESULT_CACHE"
                            | "PARALLEL_ENABLE"
                            | "AGGREGATE"
                            | "SQL_MACRO"
                            | "AUTHID"
                            | "ACCESSIBLE"
                            | "SHARING"
                    )
                });
                return_type = (end > idx).then(|| self.type_text(idx, end));
                idx = end;
            }
        }
        let next = self.find_top_level(idx, |w| matches!(w, "IS" | "AS" | ";" | "," | ")"));
        let pipelined = (idx..next).any(|at| self.is(at, "PIPELINED"));
        Signature {
            params,
            return_type,
            pipelined,
            has_body: self.is(next, "IS") || self.is(next, "AS"),
            next,
        }
    }

    /// Index after a subprogram's body, given the token after its `IS`/`AS`.
    fn after_subprogram_body(&self, mut idx: usize) -> usize {
        // A call specification has no block: `IS LANGUAGE JAVA NAME '...';`,
        // `IS EXTERNAL ...;`, `AS MLE MODULE ...;`.
        if matches!(self.word(idx), "LANGUAGE" | "EXTERNAL")
            || (self.is(idx, "MLE") && matches!(self.word(idx + 1), "MODULE" | "LANGUAGE"))
        {
            return self.after_semicolon(idx);
        }
        while idx < self.toks.len() && !self.is_slash_line(idx) {
            match self.word(idx) {
                "PROCEDURE" | "FUNCTION" => idx = self.after_subprogram(idx),
                "BEGIN" => return self.after_block(idx),
                _ => idx += 1,
            }
        }
        idx
    }

    /// Index after a nested subprogram whose keyword is at `idx`.
    fn after_subprogram(&self, idx: usize) -> usize {
        let (_, _, after_name) = self.qualified_name(idx + 1);
        let signature = self.signature(after_name, self.is(idx, "FUNCTION"));
        let next = (signature.next + 1).min(self.toks.len());
        if signature.has_body {
            self.after_subprogram_body(next)
        } else {
            next
        }
    }

    /// Index after the `END [label];` that closes the `BEGIN` at `idx`.
    fn after_block(&self, mut idx: usize) -> usize {
        let mut depth = 0usize;
        while idx < self.toks.len() && !self.is_slash_line(idx) {
            // `rec.end_date` style members are never block keywords.
            if idx > 0 && self.is(idx - 1, ".") {
                idx += 1;
                continue;
            }
            match self.word(idx) {
                "BEGIN" | "IF" | "LOOP" | "CASE" => depth += 1,
                "PROCEDURE" | "FUNCTION" => {
                    idx = self.after_subprogram(idx);
                    continue;
                }
                "END" => {
                    depth -= 1;
                    if depth == 0 {
                        return self.after_semicolon(idx);
                    }
                    if matches!(self.word(idx + 1), "IF" | "LOOP" | "CASE") {
                        idx += 1;
                    }
                }
                _ => {}
            }
            idx += 1;
        }
        idx
    }

    fn unit(&self, create: usize) -> Option<(PlsqlUnit, usize)> {
        let mut idx = create;
        if self.is(idx, "CREATE") {
            idx += 1;
            if self.is(idx, "OR") && self.is(idx + 1, "REPLACE") {
                idx += 2;
            }
        }
        if matches!(self.word(idx), "EDITIONABLE" | "NONEDITIONABLE") {
            idx += 1;
        }
        let body = self.is(idx + 1, "BODY");
        let kind = match self.word(idx) {
            "PACKAGE" if body => PlsqlUnitKind::PackageBody,
            "PACKAGE" => PlsqlUnitKind::PackageSpec,
            "PROCEDURE" => PlsqlUnitKind::Procedure,
            "FUNCTION" => PlsqlUnitKind::Function,
            "TRIGGER" => PlsqlUnitKind::Trigger,
            "TYPE" if body => PlsqlUnitKind::TypeBody,
            "TYPE" => PlsqlUnitKind::TypeSpec,
            _ => return None,
        };
        idx += 1 + usize::from(matches!(
            kind,
            PlsqlUnitKind::PackageBody | PlsqlUnitKind::TypeBody
        ));
        if self.is(idx, "IF") && self.is(idx + 1, "NOT") && self.is(idx + 2, "EXISTS") {
            idx += 3;
        }
        if idx >= self.toks.len() {
            return None;
        }
        let (owner, name, after_name) = self.qualified_name(idx);
        let mut unit = PlsqlUnit {
            kind,
            owner,
            name,
            params: Vec::new(),
            return_type: None,
            pipelined: false,
            wrapped: self.is(after_name, "WRAPPED"),
            start: self.toks[create].start,
            end: 0,
            line: self.toks[create].line,
            members: Vec::new(),
        };
        let next = if unit.wrapped {
            self.after_slash(after_name)
        } else {
            match kind {
                PlsqlUnitKind::Procedure | PlsqlUnitKind::Function => {
                    let signature = self.signature(after_name, kind == PlsqlUnitKind::Function);
                    let next = (signature.next + 1).min(self.toks.len());
                    unit.params = signature.params;
                    unit.return_type = signature.return_type;
                    unit.pipelined = signature.pipelined;
                    if signature.has_body {
                        self.after_subprogram_body(next)
                    } else {
                        next
                    }
                }
                PlsqlUnitKind::PackageSpec | PlsqlUnitKind::PackageBody => {
                    let is = self.find_top_level(after_name, |w| matches!(w, "IS" | "AS" | ";"));
                    self.package_members(is + 1, &mut unit.members)
                }
                PlsqlUnitKind::TypeBody => {
                    let is = self.find_top_level(after_name, |w| matches!(w, "IS" | "AS" | ";"));
                    self.package_members(is + 1, &mut unit.members)
                }
                PlsqlUnitKind::TypeSpec => {
                    let end = self.after_semicolon(after_name);
                    let mut at = after_name;
                    while at < end {
                        at = if matches!(self.word(at), "PROCEDURE" | "FUNCTION") {
                            self.subprogram_member(at, &mut unit.members)
                        } else {
                            at + 1
                        };
                    }
                    end
                }
                PlsqlUnitKind::Trigger | PlsqlUnitKind::AnonymousBlock => {
                    self.after_slash(after_name)
                }
            }
        };
        unit.end = self.end_of(next.saturating_sub(1).max(create));
        Some((unit, next.max(create + 1)))
    }

    /// Index of the `/` line (or `CREATE` line) that follows `idx`.
    fn after_slash(&self, mut idx: usize) -> usize {
        while idx < self.toks.len()
            && !self.is_slash_line(idx)
            && !(self.is(idx, "CREATE") && self.toks[idx].first_on_line)
        {
            idx += 1;
        }
        idx
    }

    fn member(&self, kind: PlsqlMemberKind, from: usize, name: usize, to: usize) -> PlsqlMember {
        PlsqlMember {
            kind,
            name: self.raw(name).to_string(),
            params: Vec::new(),
            return_type: None,
            definition: None,
            has_body: false,
            pipelined: false,
            start: self.toks[from].start,
            end: self.end_of(to.saturating_sub(1)),
            line: self.toks[from].line,
        }
    }

    /// Reads the subprogram at `idx` and returns the index after it. The
    /// separator after a bare declaration is left for the caller's loop.
    fn subprogram_member(&self, idx: usize, members: &mut Vec<PlsqlMember>) -> usize {
        let function = self.is(idx, "FUNCTION");
        if idx + 1 >= self.toks.len() {
            return idx + 1;
        }
        let (_, _, after_name) = self.qualified_name(idx + 1);
        let signature = self.signature(after_name, function);
        let next = if signature.has_body {
            self.after_subprogram_body(signature.next + 1)
        } else {
            (signature.next + 1).min(self.toks.len())
        };
        let kind = if function {
            PlsqlMemberKind::Function
        } else {
            PlsqlMemberKind::Procedure
        };
        members.push(PlsqlMember {
            params: signature.params,
            return_type: signature.return_type,
            has_body: signature.has_body,
            pipelined: signature.pipelined,
            ..self.member(kind, idx, idx + 1, next)
        });
        next.max(idx + 1)
    }

    /// Reads a package's (or type body's) declarations up to its own `END`.
    fn package_members(&self, mut idx: usize, members: &mut Vec<PlsqlMember>) -> usize {
        while idx < self.toks.len() && !self.is_slash_line(idx) {
            match self.word(idx) {
                "END" => return self.after_semicolon(idx),
                // A package body's initialization block shares the final END.
                "BEGIN" => return self.after_block(idx),
                "PROCEDURE" | "FUNCTION" => idx = self.subprogram_member(idx, members),
                "MEMBER" | "STATIC" | "CONSTRUCTOR" | "MAP" | "ORDER" | "OVERRIDING" | "FINAL"
                | "INSTANTIABLE" | "NOT"
                    if !self.is(idx + 1, ";") && self.modifies_subprogram(idx) =>
                {
                    idx += 1;
                }
                // Conditional compilation: both branches are listed.
                "$IF" | "$ELSIF" => {
                    while idx < self.toks.len() && !self.is(idx, "$THEN") {
                        idx += 1;
                    }
                    idx += 1;
                }
                "$ELSE" | "$END" | ";" => idx += 1,
                "PRAGMA" => idx = self.after_semicolon(idx),
                "CURSOR" => {
                    let next = self.after_semicolon(idx);
                    let (params, after) = self.params(idx + 2);
                    let is = self.find_top_level(after, |w| matches!(w, "IS" | ";"));
                    let returns = self.is(after, "RETURN") && is > after + 1;
                    members.push(PlsqlMember {
                        params,
                        return_type: returns.then(|| self.type_text(after + 1, is)),
                        has_body: self.is(is, "IS"),
                        ..self.member(PlsqlMemberKind::Cursor, idx, idx + 1, next)
                    });
                    idx = next;
                }
                "TYPE" | "SUBTYPE" => {
                    let next = self.after_semicolon(idx);
                    members.push(PlsqlMember {
                        definition: (idx + 3 < next).then(|| self.type_text(idx + 3, next - 1)),
                        ..self.member(PlsqlMemberKind::Type, idx, idx + 1, next)
                    });
                    idx = next;
                }
                _ => {
                    let next = self.after_semicolon(idx);
                    let (kind, from) = match self.word(idx + 1) {
                        "EXCEPTION" => (PlsqlMemberKind::Exception, idx + 2),
                        "CONSTANT" => (PlsqlMemberKind::Constant, idx + 2),
                        _ => (PlsqlMemberKind::Variable, idx + 1),
                    };
                    let to = self
                        .find_top_level(from, |w| matches!(w, ":=" | "DEFAULT" | ";" | "NOT"))
                        .min(next);
                    members.push(PlsqlMember {
                        definition: (to > from).then(|| self.type_text(from, to)),
                        ..self.member(kind, idx, idx, next)
                    });
                    idx = next;
                }
            }
        }
        idx
    }

    fn modifies_subprogram(&self, idx: usize) -> bool {
        (idx..(idx + 6).min(self.toks.len()))
            .take_while(|at| !self.is(*at, ";"))
            .any(|at| matches!(self.word(at), "PROCEDURE" | "FUNCTION"))
    }

    fn anonymous_block(&self, idx: usize) -> (PlsqlUnit, usize) {
        let next = self.after_subprogram_body(idx);
        let unit = PlsqlUnit {
            kind: PlsqlUnitKind::AnonymousBlock,
            owner: None,
            name: String::new(),
            params: Vec::new(),
            return_type: None,
            pipelined: false,
            wrapped: false,
            start: self.toks[idx].start,
            end: self.end_of(next.saturating_sub(1).max(idx)),
            line: self.toks[idx].line,
            members: Vec::new(),
        };
        (unit, next.max(idx + 1))
    }

    fn units(&self) -> Vec<PlsqlUnit> {
        let mut units = Vec::new();
        let mut idx = 0usize;
        while idx < self.toks.len() {
            if self.is(idx, "/") || self.is(idx, ";") {
                idx += 1;
                continue;
            }
            if let Some((unit, next)) = self.unit(idx) {
                units.push(unit);
                idx = next;
                continue;
            }
            if matches!(self.word(idx), "DECLARE" | "BEGIN") {
                let (unit, next) = self.anonymous_block(idx);
                units.push(unit);
                idx = next;
                continue;
            }
            // Any other statement or SQL*Plus line.
            idx += 1;
            while idx < self.toks.len()
                && !self.is(idx - 1, ";")
                && !self.is_slash_line(idx)
                && !(self.toks[idx].first_on_line
                    && matches!(self.word(idx), "CREATE" | "DECLARE" | "BEGIN"))
            {
                idx += 1;
            }
        }
        units
    }
}

/// Parse PL/SQL top-level units (`CREATE [OR REPLACE] PACKAGE [BODY]`,
/// `PROCEDURE`, `FUNCTION`, `TRIGGER`, `TYPE [BODY]`, or `DECLARE`/`BEGIN`
/// anonymous blocks) and their nested members into a structured outline.
/// `CREATE` is optional, because `ALL_SOURCE` stores units without it.
/// Subprograms, types and variables local to a member are not listed.
pub fn parse_plsql_outline(sql: &str) -> Vec<PlsqlUnit> {
    Parser {
        sql,
        toks: tokenize_plsql(sql),
    }
    .units()
}

/// One way a body member differs from its declaration in the specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParityDifference {
    ParamCount {
        spec: usize,
        body: usize,
    },
    ParamName {
        position: usize,
        spec: String,
        body: String,
    },
    ParamMode {
        param: String,
        spec: PlsqlParamMode,
        body: PlsqlParamMode,
    },
    ParamType {
        param: String,
        spec: String,
        body: String,
    },
    ReturnType {
        spec: String,
        body: String,
    },
    /// Declared as a procedure on one side and a function on the other.
    Kind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParityProblem {
    /// Declared in the specification, implemented nowhere in the body.
    Missing,
    /// The body has a member of that name, but its signature is different.
    Mismatch(ParityDifference),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParityIssue {
    pub kind: PlsqlMemberKind,
    pub name: String,
    pub spec_line: usize,
    pub body_line: Option<usize>,
    pub problem: ParityProblem,
}

fn type_key(data_type: &str) -> String {
    let mut out = String::new();
    let mut quoted = false;
    for c in data_type.chars() {
        if c == '"' {
            quoted = !quoted;
        }
        if quoted {
            out.push(c);
        } else if !c.is_whitespace() {
            out.extend(c.to_uppercase());
        }
    }
    out
}

fn first_difference(spec: &PlsqlMember, body: &PlsqlMember) -> Option<ParityDifference> {
    if spec.kind != body.kind {
        return Some(ParityDifference::Kind);
    }
    if spec.params.len() != body.params.len() {
        return Some(ParityDifference::ParamCount {
            spec: spec.params.len(),
            body: body.params.len(),
        });
    }
    for (idx, (s, b)) in spec.params.iter().zip(&body.params).enumerate() {
        if plsql_name_key(&s.name) != plsql_name_key(&b.name) {
            return Some(ParityDifference::ParamName {
                position: idx + 1,
                spec: s.name.clone(),
                body: b.name.clone(),
            });
        }
        if s.mode != b.mode {
            return Some(ParityDifference::ParamMode {
                param: s.name.clone(),
                spec: s.mode,
                body: b.mode,
            });
        }
        if type_key(&s.data_type) != type_key(&b.data_type) {
            return Some(ParityDifference::ParamType {
                param: s.name.clone(),
                spec: s.data_type.clone(),
                body: b.data_type.clone(),
            });
        }
    }
    let spec_return = spec.return_type.clone().unwrap_or_default();
    let body_return = body.return_type.clone().unwrap_or_default();
    (type_key(&spec_return) != type_key(&body_return)).then_some(ParityDifference::ReturnType {
        spec: spec_return,
        body: body_return,
    })
}

/// Compare a package specification against its package body: every public
/// procedure, function and query-less cursor needs an implementation with the
/// same signature. Overloads pair up by exact signature first, so only the
/// ones left over are reported. Forward declarations do not count as
/// implementations.
pub fn check_package_spec_body_parity(spec: &PlsqlUnit, body: &PlsqlUnit) -> Vec<ParityIssue> {
    // A specification may hold the implementation itself: a cursor's query,
    // or a call specification such as `AS LANGUAGE JAVA NAME '...'`.
    let needs_body = |m: &&PlsqlMember| {
        (m.kind.is_subprogram() || m.kind == PlsqlMemberKind::Cursor) && !m.has_body
    };
    let mut open: Vec<&PlsqlMember> = body.members.iter().filter(|m| m.has_body).collect();
    let mut unmatched = Vec::new();
    for member in spec.members.iter().filter(needs_body) {
        let key = plsql_name_key(&member.name);
        match open
            .iter()
            .position(|b| plsql_name_key(&b.name) == key && first_difference(member, b).is_none())
        {
            Some(at) => {
                open.remove(at);
            }
            None => unmatched.push(member),
        }
    }
    unmatched
        .into_iter()
        .map(|member| {
            let key = plsql_name_key(&member.name);
            // Prefer the leftover overload with the same number of parameters.
            let candidate = open
                .iter()
                .enumerate()
                .filter(|(_, b)| plsql_name_key(&b.name) == key)
                .min_by_key(|(_, b)| {
                    (
                        b.kind != member.kind,
                        b.params.len().abs_diff(member.params.len()),
                    )
                })
                .map(|(at, _)| at);
            let found = candidate.map(|at| open.remove(at));
            ParityIssue {
                kind: member.kind,
                name: member.name.clone(),
                spec_line: member.line,
                body_line: found.map(|b| b.line),
                problem: match found.and_then(|b| first_difference(member, b)) {
                    Some(difference) => ParityProblem::Mismatch(difference),
                    None => ParityProblem::Missing,
                },
            }
        })
        .collect()
}

/// One line of a package's outline: a member with where it is declared and
/// where it is implemented.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageOutlineEntry {
    pub member: PlsqlMember,
    /// Declared in the specification, so callable from outside.
    pub public: bool,
    pub spec_line: Option<usize>,
    pub body_line: Option<usize>,
}

/// The members of a package with specification and body side by side: public
/// ones in specification order, then the ones private to the body.
pub fn package_outline(
    spec: Option<&PlsqlUnit>,
    body: Option<&PlsqlUnit>,
) -> Vec<PackageOutlineEntry> {
    let mut open: Vec<&PlsqlMember> = body
        .iter()
        .flat_map(|b| &b.members)
        .filter(|m| m.has_body || !m.kind.is_subprogram())
        .collect();
    let mut entries: Vec<PackageOutlineEntry> = spec
        .iter()
        .flat_map(|s| &s.members)
        .map(|member| PackageOutlineEntry {
            member: member.clone(),
            public: true,
            spec_line: Some(member.line),
            body_line: None,
        })
        .collect();
    // Exact signatures pair up first, so an overload never takes the line of
    // another; then whatever shares the name.
    for exact in [true, false] {
        for entry in entries.iter_mut().filter(|e| e.body_line.is_none()) {
            let key = plsql_name_key(&entry.member.name);
            let found = open.iter().position(|b| {
                plsql_name_key(&b.name) == key
                    && (!exact || first_difference(&entry.member, b).is_none())
            });
            if let Some(at) = found {
                entry.body_line = Some(open.remove(at).line);
            }
        }
    }
    entries.extend(open.into_iter().map(|member| PackageOutlineEntry {
        member: member.clone(),
        public: false,
        spec_line: None,
        body_line: Some(member.line),
    }));
    entries
}

/// How the harness declares, fills and prints a value of some type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TypeClass {
    Text,
    NationalText,
    Number,
    DateTime,
    Interval,
    Boolean,
    Clob,
    Blob,
    Raw,
    Rowid,
    RefCursor,
    Xml,
    Json,
    Record,
    AssociativeArray,
    Collection,
    /// `%TYPE` of something this file does not declare.
    Anchored,
    /// Object types, vectors, and names that cannot be resolved from source.
    Other,
}

/// The class of a built-in type name, `None` for anything user-defined.
/// Accepts both source spellings and `ALL_ARGUMENTS.DATA_TYPE` values.
fn builtin_class(data_type: &str) -> Option<TypeClass> {
    let upper = data_type.trim().to_uppercase();
    let upper = upper.strip_prefix("PL/SQL ").unwrap_or(&upper);
    let first = upper
        .split(|c: char| c.is_whitespace() || c == '(')
        .next()
        .unwrap_or_default();
    Some(match first {
        "VARCHAR2" | "VARCHAR" | "CHAR" | "CHARACTER" | "STRING" | "LONG" => {
            if upper.starts_with("LONG RAW") {
                TypeClass::Raw
            } else {
                TypeClass::Text
            }
        }
        "NVARCHAR2" | "NCHAR" => TypeClass::NationalText,
        "NATIONAL" => TypeClass::NationalText,
        "NUMBER" | "NUMERIC" | "DECIMAL" | "DEC" | "INTEGER" | "INT" | "SMALLINT" | "FLOAT"
        | "REAL" | "DOUBLE" | "BINARY_INTEGER" | "PLS_INTEGER" | "BINARY_FLOAT"
        | "BINARY_DOUBLE" | "SIMPLE_INTEGER" | "SIMPLE_FLOAT" | "SIMPLE_DOUBLE" | "NATURAL"
        | "NATURALN" | "POSITIVE" | "POSITIVEN" | "SIGNTYPE" => TypeClass::Number,
        "DATE"
        | "TIMESTAMP"
        | "TIME"
        | "TIMESTAMP_UNCONSTRAINED"
        | "TIMESTAMP_TZ_UNCONSTRAINED"
        | "TIMESTAMP_LTZ_UNCONSTRAINED" => TypeClass::DateTime,
        "INTERVAL" | "DSINTERVAL_UNCONSTRAINED" | "YMINTERVAL_UNCONSTRAINED" => TypeClass::Interval,
        "BOOLEAN" => TypeClass::Boolean,
        "CLOB" | "NCLOB" => TypeClass::Clob,
        "BLOB" => TypeClass::Blob,
        "RAW" => TypeClass::Raw,
        "ROWID" | "UROWID" => TypeClass::Rowid,
        "SYS_REFCURSOR" => TypeClass::RefCursor,
        "REF" if upper.starts_with("REF CURSOR") => TypeClass::RefCursor,
        "XMLTYPE" | "SYS.XMLTYPE" | "OPAQUE/XMLTYPE" => TypeClass::Xml,
        "JSON" => TypeClass::Json,
        "RECORD" => TypeClass::Record,
        "TABLE" if upper.contains("INDEX BY") => TypeClass::AssociativeArray,
        "TABLE" | "VARRAY" | "VARYING" => TypeClass::Collection,
        "BFILE" | "VECTOR" | "OBJECT" | "OPAQUE" => TypeClass::Other,
        _ => return None,
    })
}

/// Classifies an `ALL_ARGUMENTS.DATA_TYPE` value, where `PL/SQL TABLE` is an
/// associative array and `TABLE` a nested table.
fn dictionary_class(data_type: &str) -> Option<TypeClass> {
    match data_type.trim().to_uppercase().as_str() {
        "PL/SQL TABLE" => Some(TypeClass::AssociativeArray),
        other => builtin_class(other),
    }
}

/// Types reached through a public synonym or a predefined name: qualifying
/// them with the routine's owner would break them.
const PUBLIC_TYPES: &[&str] = &[
    "ANYDATA",
    "ANYDATASET",
    "ANYTYPE",
    "DBURITYPE",
    "HTTPURITYPE",
    "JSON_ARRAY_T",
    "JSON_ELEMENT_T",
    "JSON_KEY_LIST",
    "JSON_OBJECT_T",
    "JSON_SCALAR_T",
    "SDO_GEOMETRY",
    "SDO_TOPO_GEOMETRY",
    "ST_GEOMETRY",
    "URITYPE",
    "XDBURITYPE",
];

/// A routine to test, as [`generate_plsql_test_harness_for`] needs it.
#[derive(Debug, Clone, Copy, Default)]
pub struct PlsqlHarnessTarget<'a> {
    /// `owner`, `package` and `name` are used as given: quote them first if
    /// they need it.
    pub owner: Option<&'a str>,
    pub package: Option<&'a str>,
    pub name: &'a str,
    pub params: &'a [PlsqlParam],
    pub return_type: Option<&'a str>,
    pub pipelined: bool,
    /// The members of the package specification, so types, constants and
    /// cursors it declares can be named from outside the package.
    pub package_members: &'a [PlsqlMember],
    /// Prefix the owner to tables and types the source names without one.
    /// Needed when the block runs in another schema.
    pub qualify_with_owner: bool,
    /// `ALL_ARGUMENTS.DATA_TYPE` per parameter, when known. It settles what
    /// `%TYPE` and object names stand for.
    pub param_types: &'a [String],
    pub return_data_type: Option<&'a str>,
}

struct LocalType {
    declaration: String,
    class: TypeClass,
    /// The type rejects NULL, so the variable needs a value at once.
    not_null: bool,
    /// A value the type accepts, for parameters without a default.
    sample: Option<String>,
}

impl LocalType {
    fn new(declaration: String, class: TypeClass, data_type: &str) -> Self {
        Self {
            declaration,
            class,
            not_null: false,
            sample: sample_value(class, data_type).map(str::to_string),
        }
    }
}

impl PlsqlHarnessTarget<'_> {
    fn owner_prefix(&self) -> String {
        match self.owner.map(str::trim).filter(|s| !s.is_empty()) {
            Some(owner) => format!("{owner}."),
            None => String::new(),
        }
    }

    fn package_prefix(&self) -> Option<String> {
        let package = self.package.map(str::trim).filter(|s| !s.is_empty())?;
        Some(format!("{}{package}.", self.owner_prefix()))
    }

    fn package_member(&self, name: &str) -> Option<&PlsqlMember> {
        let key = plsql_name_key(name);
        self.package_members
            .iter()
            .find(|m| plsql_name_key(&m.name) == key)
    }

    fn local_type(&self, data_type: &str, dictionary: Option<&str>) -> LocalType {
        let mut local = self.source_type(data_type, 0);
        if let Some(data_type) = dictionary
            && let Some(class) = dictionary_class(data_type)
        {
            local.class = class;
            local.sample = local
                .sample
                .or_else(|| sample_value(class, data_type).map(str::to_string));
        }
        local
    }

    fn source_type(&self, data_type: &str, nesting: usize) -> LocalType {
        let data_type = data_type.trim();
        let upper = data_type.to_uppercase();
        let owner_if_wanted = || {
            if self.qualify_with_owner {
                self.owner_prefix()
            } else {
                String::new()
            }
        };

        if let Some(anchor) = upper
            .ends_with("%TYPE")
            .then(|| &data_type[..data_type.len() - "%TYPE".len()])
        {
            let head = anchor.split('.').next().unwrap_or(anchor);
            let member = self.package_member(head);
            let prefix = match (
                member.and(self.package_prefix()),
                anchor.matches('.').count(),
            ) {
                (Some(prefix), _) => prefix,
                (None, 1) if !is_supplied_package(head) => owner_if_wanted(),
                _ => String::new(),
            };
            // The anchor's own declaration tells what it holds.
            let class = member
                .filter(|_| head == anchor && nesting < 8)
                .and_then(|m| m.definition.as_deref())
                .map_or(TypeClass::Anchored, |definition| {
                    self.source_type(definition, nesting + 1).class
                });
            return LocalType::new(format!("{prefix}{data_type}"), class, "");
        }
        if upper.ends_with("%ROWTYPE") {
            let anchor = &data_type[..data_type.len() - "%ROWTYPE".len()];
            let prefix = match self.package_member(anchor).and(self.package_prefix()) {
                Some(prefix) => prefix,
                None if !anchor.contains('.') => owner_if_wanted(),
                None => String::new(),
            };
            return LocalType::new(format!("{prefix}{data_type}"), TypeClass::Record, "");
        }
        if let Some(definition) = self
            .package_member(data_type)
            .filter(|m| m.kind == PlsqlMemberKind::Type)
            .and_then(|m| m.definition.as_deref())
            && nesting < 8
        {
            let declaration = format!("{}{data_type}", self.package_prefix().unwrap_or_default());
            if let Some(
                class @ (TypeClass::Record
                | TypeClass::AssociativeArray
                | TypeClass::Collection
                | TypeClass::RefCursor),
            ) = builtin_class(definition)
                && !definition.eq_ignore_ascii_case("SYS_REFCURSOR")
            {
                return LocalType::new(declaration, class, "");
            }
            // A subtype. One of a string without a length cannot declare a
            // variable, so its base type stands in.
            let (base, not_null) = split_not_null(definition);
            let base_type = self.source_type(base, nesting + 1);
            return LocalType {
                declaration: if unconstrained_string(base) {
                    base_type.declaration
                } else {
                    declaration
                },
                class: base_type.class,
                not_null: not_null || base_type.not_null,
                // `RANGE 1 .. 99` refuses 0, so its lower bound stands in.
                sample: range_start(base).or(base_type.sample),
            };
        }
        if let Some(class) = builtin_class(data_type) {
            return LocalType {
                declaration: builtin_declaration(data_type, &upper),
                class,
                not_null: matches!(
                    upper.as_str(),
                    "NATURALN" | "POSITIVEN" | "SIMPLE_INTEGER" | "SIMPLE_FLOAT" | "SIMPLE_DOUBLE"
                ),
                sample: sample_value(class, data_type).map(str::to_string),
            };
        }
        let prefix = if data_type.contains('.') || PUBLIC_TYPES.contains(&upper.as_str()) {
            String::new()
        } else {
            owner_if_wanted()
        };
        LocalType::new(format!("{prefix}{data_type}"), TypeClass::Other, "")
    }

    /// A default expression with the package's own constants, functions and
    /// types qualified, since the harness runs outside the package.
    fn outside_package(&self, expr: &str) -> String {
        let Some(prefix) = self.package_prefix() else {
            return expr.to_string();
        };
        let toks = tokenize_plsql(expr);
        let mut out = String::new();
        let mut copied = 0;
        for (idx, tok) in toks.iter().enumerate() {
            let text = &expr[tok.start..tok.end];
            let member_access = idx > 0 && toks[idx - 1].upper == ".";
            let argument_name = toks.get(idx + 1).is_some_and(|t| t.upper == "=")
                && toks.get(idx + 2).is_some_and(|t| t.upper == ">");
            if !member_access && !argument_name && self.package_member(text).is_some() {
                out.push_str(&expr[copied..tok.start]);
                out.push_str(&prefix);
                copied = tok.start;
            }
        }
        out.push_str(&expr[copied..]);
        out
    }
}

fn is_supplied_package(name: &str) -> bool {
    let upper = name.to_uppercase();
    [
        "DBMS_", "UTL_", "OWA", "APEX_", "SYS", "STANDARD", "HTP", "HTF",
    ]
    .iter()
    .any(|prefix| upper.starts_with(prefix))
}

fn split_not_null(definition: &str) -> (&str, bool) {
    let upper = definition.to_ascii_uppercase();
    match upper.find(" NOT NULL") {
        Some(at) => (definition[..at].trim(), true),
        None => (definition.trim(), false),
    }
}

fn range_start(definition: &str) -> Option<String> {
    let upper = definition.to_ascii_uppercase();
    let (_, range) = definition.split_at_checked(upper.find(" RANGE ")? + " RANGE ".len())?;
    let start = range.split("..").next()?.trim();
    (!start.is_empty()).then(|| start.to_string())
}

fn unconstrained_string(data_type: &str) -> bool {
    !data_type.contains('(')
        && matches!(
            builtin_class(data_type),
            Some(TypeClass::Text | TypeClass::NationalText | TypeClass::Raw)
        )
        && !data_type.to_uppercase().starts_with("LONG")
}

/// Parameters are declared without a length; local variables need one.
fn builtin_declaration(data_type: &str, upper: &str) -> String {
    if data_type.contains('(') {
        return data_type.to_string();
    }
    match builtin_class(data_type) {
        Some(TypeClass::Text) if upper != "LONG" => "VARCHAR2(32767)".to_string(),
        // PL/SQL counts national characters, two bytes each.
        Some(TypeClass::NationalText) => "NVARCHAR2(16383)".to_string(),
        Some(TypeClass::Raw) if upper == "RAW" => "RAW(32767)".to_string(),
        // The default precision holds two digits of days or years only.
        Some(TypeClass::Interval) if upper.starts_with("INTERVAL DAY") => {
            "DSINTERVAL_UNCONSTRAINED".to_string()
        }
        Some(TypeClass::Interval) if upper.starts_with("INTERVAL YEAR") => {
            "YMINTERVAL_UNCONSTRAINED".to_string()
        }
        _ => data_type.to_string(),
    }
}

fn sample_value(class: TypeClass, data_type: &str) -> Option<&'static str> {
    match class {
        TypeClass::Number if data_type.to_uppercase().starts_with("POSITIVE") => Some("1"),
        TypeClass::Number => Some("0"),
        TypeClass::DateTime if data_type.to_uppercase().starts_with("DATE") => Some("SYSDATE"),
        TypeClass::DateTime => Some("SYSTIMESTAMP"),
        TypeClass::Boolean => Some("FALSE"),
        TypeClass::Clob => Some("TO_CLOB('')"),
        TypeClass::Blob => Some("EMPTY_BLOB()"),
        TypeClass::Text | TypeClass::NationalText => Some("''"),
        _ => None,
    }
}

/// The statement that shows `var` after the call.
fn print_statement(label: &str, var: &str, class: TypeClass) -> String {
    let label = label.replace('\'', "''");
    // DBMS_OUTPUT takes 32767 bytes a line, label included.
    let value = match class {
        TypeClass::RefCursor => return format!("    DBMS_SQL.RETURN_RESULT({var});\n"),
        TypeClass::Boolean => {
            format!("CASE WHEN {var} THEN 'TRUE' WHEN NOT {var} THEN 'FALSE' ELSE 'NULL' END")
        }
        TypeClass::Text => format!("SUBSTRB({var}, 1, 32000)"),
        TypeClass::NationalText => format!("SUBSTRB(TO_CHAR({var}), 1, 32000)"),
        TypeClass::Clob => format!("DBMS_LOB.SUBSTR({var}, 8000, 1)"),
        TypeClass::Blob => format!("DBMS_LOB.GETLENGTH({var}) || ' bytes'"),
        TypeClass::Raw => format!("RAWTOHEX({var})"),
        TypeClass::Rowid => var.to_string(),
        TypeClass::Xml => {
            return format!(
                "    IF {var} IS NOT NULL THEN\n        DBMS_OUTPUT.PUT_LINE('{label} = ' || DBMS_LOB.SUBSTR({var}.getClobVal(), 8000, 1));\n    END IF;\n"
            );
        }
        TypeClass::Json => format!("JSON_SERIALIZE({var} RETURNING VARCHAR2(32000))"),
        TypeClass::AssociativeArray => format!("{var}.COUNT || ' elements'"),
        TypeClass::Collection => {
            format!("CASE WHEN {var} IS NULL THEN 'NULL' ELSE {var}.COUNT || ' elements' END")
        }
        TypeClass::Record | TypeClass::Other => {
            return format!(
                "    -- {var} has no single text value: print the parts you need, e.g. {var}.some_field\n"
            );
        }
        TypeClass::Number | TypeClass::DateTime | TypeClass::Interval | TypeClass::Anchored => {
            format!("TO_CHAR({var})")
        }
    };
    format!("    DBMS_OUTPUT.PUT_LINE('{label} = ' || {value});\n")
}

/// `v_<parameter>`, unique and inside the 30 bytes older servers allow.
fn variable_name(param: &str, taken: &mut HashSet<String>) -> String {
    let mut base: String = std::iter::once("v_".to_string())
        .chain(plsql_name_key(param).to_lowercase().chars().map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '$' | '#') {
                c.to_string()
            } else {
                "_".to_string()
            }
        }))
        .collect();
    base.truncate(30);
    let mut name = base.clone();
    let mut suffix = 2;
    while !taken.insert(name.clone()) {
        let tail = format!("_{suffix}");
        name = format!("{}{tail}", &base[..base.len().min(30 - tail.len())]);
        suffix += 1;
    }
    name
}

/// Generate a runnable Toad-style anonymous PL/SQL test harness for a
/// standalone or packaged `PROCEDURE` or `FUNCTION`.
///
/// Automatically declares local variables for every parameter and return value,
/// binds `IN` defaults, prints `OUT`/`IN OUT` scalars via `DBMS_OUTPUT.PUT_LINE`,
/// and returns `SYS_REFCURSOR` outputs via Oracle 12c+ `DBMS_SQL.RETURN_RESULT`.
pub fn generate_plsql_test_harness(
    owner: Option<&str>,
    package: Option<&str>,
    name: &str,
    params: &[PlsqlParam],
    return_type: Option<&str>,
) -> String {
    generate_plsql_test_harness_for(&PlsqlHarnessTarget {
        owner,
        package,
        name,
        params,
        return_type,
        ..PlsqlHarnessTarget::default()
    })
}

/// [`generate_plsql_test_harness`] with what is known about the package and
/// the resolved types around the routine.
pub fn generate_plsql_test_harness_for(target: &PlsqlHarnessTarget<'_>) -> String {
    let qualified = format!(
        "{}{}",
        target
            .package_prefix()
            .unwrap_or_else(|| target.owner_prefix()),
        target.name.trim()
    );

    let mut out = String::new();
    out.push_str("-- Generated PL/SQL Anonymous Block Test Harness\n");
    out.push_str("SET SERVEROUTPUT ON;\n\n");
    out.push_str("DECLARE\n");

    // A pipelined function can only be called from SQL.
    let rows = target.pipelined && target.return_type.is_some();
    let mut taken = HashSet::from(["v_return".to_string()]);
    let locals: Vec<(&PlsqlParam, String, LocalType)> = target
        .params
        .iter()
        .enumerate()
        .map(|(idx, p)| {
            let dictionary = target.param_types.get(idx).map(String::as_str);
            (
                p,
                variable_name(&p.name, &mut taken),
                target.local_type(&p.data_type, dictionary),
            )
        })
        .collect();

    for (p, var, local) in &locals {
        out.push_str(&format!("    {var} {}", local.declaration));
        let sample = local.sample.clone();
        let value = match (p.mode, &p.default_expr) {
            (PlsqlParamMode::Out, _) => sample.filter(|_| local.not_null),
            (_, Some(default)) => Some(target.outside_package(default)),
            (_, None) => sample,
        };
        match value {
            Some(value) => out.push_str(&format!(" := {value};\n")),
            None if p.mode == PlsqlParamMode::Out => out.push_str(";\n"),
            None => out.push_str("; -- set a value before the call\n"),
        }
    }
    let returned = target
        .return_type
        .map(|rt| target.local_type(rt, target.return_data_type));
    match &returned {
        Some(_) if rows => out.push_str("    v_return SYS_REFCURSOR;\n"),
        Some(local) => {
            let value = local
                .sample
                .as_ref()
                .filter(|_| local.not_null)
                .map(|value| format!(" := {value}"))
                .unwrap_or_default();
            out.push_str(&format!("    v_return {}{value};\n", local.declaration));
        }
        None => {}
    }

    out.push_str("BEGIN\n");
    if rows {
        out.push_str(&format!(
            "    OPEN v_return FOR SELECT * FROM TABLE({qualified}"
        ));
    } else if returned.is_some() {
        out.push_str(&format!("    v_return := {qualified}"));
    } else {
        out.push_str(&format!("    {qualified}"));
    }
    if !locals.is_empty() {
        out.push_str("(\n");
        for (idx, (p, var, _)) in locals.iter().enumerate() {
            let comma = if idx + 1 < locals.len() { "," } else { "" };
            out.push_str(&format!("        {} => {var}{comma}\n", p.name));
        }
        out.push_str("    )");
    }
    out.push_str(if rows { ");\n\n" } else { ";\n\n" });

    if let Some(local) = &returned {
        let class = if rows {
            TypeClass::RefCursor
        } else {
            local.class
        };
        out.push_str(&print_statement("RETURN", "v_return", class));
    }
    for (p, var, local) in &locals {
        if matches!(p.mode, PlsqlParamMode::Out | PlsqlParamMode::InOut) {
            out.push_str(&print_statement(&p.name, var, local.class));
        }
    }

    out.push_str("    -- ROLLBACK; -- Uncomment to keep test runs side-effect free\n");
    out.push_str("END;\n/\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(sql: &str) -> PlsqlUnit {
        let mut units = parse_plsql_outline(sql);
        assert_eq!(units.len(), 1, "{units:#?}");
        units.remove(0)
    }

    fn names(unit: &PlsqlUnit) -> Vec<&str> {
        unit.members.iter().map(|m| m.name.as_str()).collect()
    }

    fn harness(spec: &PlsqlUnit, name: &str) -> String {
        let member = spec.members.iter().find(|m| m.name == name).unwrap();
        generate_plsql_test_harness_for(&PlsqlHarnessTarget {
            owner: Some("APP"),
            package: Some(&spec.name),
            name: &member.name,
            params: &member.params,
            return_type: member.return_type.as_deref(),
            pipelined: member.pipelined,
            package_members: &spec.members,
            qualify_with_owner: true,
            ..PlsqlHarnessTarget::default()
        })
    }

    #[test]
    fn parses_package_spec_and_body_and_checks_parity() {
        let sql = r#"
CREATE OR REPLACE PACKAGE hr.emp_pkg AS
    c_max_rows CONSTANT NUMBER := 1000;
    e_not_found EXCEPTION;
    PROCEDURE raise_salary(p_emp_id IN NUMBER, p_pct IN NUMBER DEFAULT 5, p_new_sal OUT NUMBER);
    FUNCTION get_team(p_dept_id IN NUMBER) RETURN SYS_REFCURSOR;
    PROCEDURE orphan_proc(p_id IN NUMBER);
END emp_pkg;
/
CREATE OR REPLACE PACKAGE BODY hr.emp_pkg AS
    PROCEDURE raise_salary(p_emp_id IN NUMBER, p_pct IN NUMBER DEFAULT 5, p_new_sal OUT NUMBER) IS
    BEGIN
        p_new_sal := 100;
    END;
    FUNCTION get_team(p_dept_id IN NUMBER) RETURN SYS_REFCURSOR IS
        l_rc SYS_REFCURSOR;
    BEGIN
        RETURN l_rc;
    END;
END emp_pkg;
/
"#;
        let units = parse_plsql_outline(sql);
        assert_eq!(units.len(), 2);
        assert_eq!(units[0].kind, PlsqlUnitKind::PackageSpec);
        assert_eq!(units[0].owner.as_deref(), Some("hr"));
        assert_eq!(units[0].name, "emp_pkg");
        assert_eq!(units[0].members[0].kind, PlsqlMemberKind::Constant);
        assert_eq!(units[0].members[0].definition.as_deref(), Some("NUMBER"));
        assert_eq!(units[0].members[1].kind, PlsqlMemberKind::Exception);
        assert_eq!(names(&units[1]), ["raise_salary", "get_team"]);

        let parity = check_package_spec_body_parity(&units[0], &units[1]);
        assert_eq!(parity.len(), 1);
        assert_eq!(parity[0].name, "orphan_proc");
        assert_eq!(parity[0].problem, ParityProblem::Missing);
        assert_eq!(parity[0].spec_line, 7);
    }

    #[test]
    fn a_body_lists_only_its_own_members() {
        let body = unit(
            "PACKAGE BODY p IS
  g_count PLS_INTEGER := 0;
  PROCEDURE later(p_id NUMBER);
  PROCEDURE outer_one(p_id NUMBER) IS
    TYPE t_local IS TABLE OF NUMBER;
    e_local EXCEPTION;
    CURSOR c_local IS SELECT CASE WHEN 1 = 1 THEN 1 END x FROM dual;
    FUNCTION inner_fn RETURN NUMBER IS
    BEGIN
      IF 1 = 1 THEN RETURN 1; END IF;
      RETURN CASE WHEN 1 = 2 THEN 3 ELSE 4 END;
    END inner_fn;
  BEGIN
    <<rows>>
    FOR r IN (SELECT 1 a FROM dual) LOOP
      WHILE TRUE LOOP EXIT; END LOOP;
      CASE r.a WHEN 1 THEN NULL; ELSE NULL; END CASE;
      DECLARE
        PROCEDURE deeper IS BEGIN NULL; END;
      BEGIN
        deeper;
      EXCEPTION WHEN OTHERS THEN NULL;
      END;
    END LOOP rows;
  END outer_one;
  PROCEDURE later(p_id NUMBER) IS BEGIN NULL; END later;
  FUNCTION java_call(a NUMBER) RETURN NUMBER AS LANGUAGE JAVA NAME 'A.b(int) return int';
BEGIN
  g_count := 1;
END p;
",
        );
        assert_eq!(
            names(&body),
            ["g_count", "later", "outer_one", "later", "java_call"]
        );
        assert!(!body.members[1].has_body, "the first `later` is forward");
        assert!(body.members[3].has_body);
        assert_eq!(body.members[2].line, 4);
        assert_eq!(body.members[3].line, 26);
    }

    #[test]
    fn keywords_in_comments_strings_and_quoted_names_are_not_code() {
        let spec = unit(
            r#"PACKAGE p IS
  -- PROCEDURE commented(x NUMBER);
  /* FUNCTION also_commented RETURN NUMBER;
     END; */
  c_sql CONSTANT VARCHAR2(200) := q'[it's; END; PROCEDURE fake(x NUMBER);]';
  c_n CONSTANT NVARCHAR2(20) := nq'{END;}';
  c_plain CONSTANT VARCHAR2(20) := 'a''; END;';
  PROCEDURE "end"("Mixed Case" IN OUT NOCOPY VARCHAR2, "BEGIN" NUMBER);
  FUNCTION last_one RETURN "My Type";
END;
"#,
        );
        assert_eq!(
            names(&spec),
            ["c_sql", "c_n", "c_plain", "\"end\"", "last_one"]
        );
        let quoted = &spec.members[3];
        assert_eq!(quoted.line, 8);
        assert_eq!(quoted.params[0].name, "\"Mixed Case\"");
        assert_eq!(quoted.params[0].mode, PlsqlParamMode::InOut);
        assert_eq!(quoted.params[0].data_type, "VARCHAR2");
        assert_eq!(quoted.params[1].name, "\"BEGIN\"");
        assert_eq!(spec.members[4].return_type.as_deref(), Some("\"My Type\""));
    }

    #[test]
    fn defaults_keep_commas_parentheses_and_strings() {
        let proc = unit(
            "create or replace procedure p(
  a in varchar2 default nvl(substr('x,y)', 1, 2), 'z'), -- first, one
  b in date := to_date('2026-01-01', 'YYYY-MM-DD'),
  c in hr . emp . sal % type,
  d number)
is begin null; end;",
        );
        assert_eq!(proc.params.len(), 4);
        assert_eq!(
            proc.params[0].default_expr.as_deref(),
            Some("nvl(substr('x,y)', 1, 2), 'z')")
        );
        assert_eq!(
            proc.params[1].default_expr.as_deref(),
            Some("to_date('2026-01-01', 'YYYY-MM-DD')")
        );
        assert_eq!(proc.params[2].data_type, "hr.emp.sal%type");
        assert_eq!(proc.params[3].name, "d");
    }

    #[test]
    fn functions_returning_records_and_collections_keep_their_type() {
        let spec = unit(
            "PACKAGE p AUTHID CURRENT_USER AS
  TYPE t_rec IS RECORD (id NUMBER, name VARCHAR2(10));
  TYPE t_tab IS TABLE OF t_rec INDEX BY PLS_INTEGER;
  SUBTYPE t_code IS VARCHAR2(10);
  CURSOR c_emp(p_id NUMBER) RETURN emp%ROWTYPE;
  FUNCTION one(p_id NUMBER) RETURN t_rec RESULT_CACHE RELIES_ON (emp);
  FUNCTION many RETURN p.t_tab;
  FUNCTION rows_of RETURN sys.odcinumberlist PIPELINED;
  FUNCTION wait RETURN INTERVAL DAY TO SECOND DETERMINISTIC PARALLEL_ENABLE;
END;",
        );
        let returns: Vec<_> = spec
            .members
            .iter()
            .filter_map(|m| m.return_type.as_deref())
            .collect();
        assert_eq!(
            returns,
            [
                "emp%ROWTYPE",
                "t_rec",
                "p.t_tab",
                "sys.odcinumberlist",
                "INTERVAL DAY TO SECOND"
            ]
        );
        assert!(spec.members[6].pipelined);
        assert!(!spec.members[3].has_body);
        assert_eq!(spec.members[2].definition.as_deref(), Some("VARCHAR2(10)"));
    }

    #[test]
    fn wrapped_source_reports_itself_instead_of_noise() {
        let body =
            unit("PACKAGE BODY secret wrapped \na000000\n1f\nabcd\nPROCEDURE\n12 5a\nx/y=;\n");
        assert_eq!(body.kind, PlsqlUnitKind::PackageBody);
        assert!(body.wrapped);
        assert!(body.members.is_empty());
    }

    #[test]
    fn other_statements_and_unfinished_source_do_not_become_units() {
        assert!(parse_plsql_outline("DROP PACKAGE p;\nALTER TYPE t COMPILE;").is_empty());
        for text in [
            "PACKAGE",
            "CREATE OR REPLACE",
            "PACKAGE BODY p IS PROCEDURE",
            "PACKAGE BODY p IS PROCEDURE x(",
            "FUNCTION f(a",
            "PACKAGE p IS TYPE",
            "BEGIN",
            "x q'",
            "/*",
            "CREATE TRIGGER",
            "PACKAGE é IS ü NUMBER; END é;",
        ] {
            let _ = parse_plsql_outline(text);
        }
        let units = parse_plsql_outline(
            "SET SERVEROUTPUT ON\nBEGIN NULL; END;\n/\nCREATE TYPE t AS OBJECT (id NUMBER, MEMBER FUNCTION f(a NUMBER) RETURN NUMBER, MEMBER PROCEDURE g);\n/\nCREATE TYPE BODY t AS MEMBER FUNCTION f(a NUMBER) RETURN NUMBER IS BEGIN RETURN 1; END; MEMBER PROCEDURE g IS BEGIN NULL; END; END;\n/",
        );
        assert_eq!(units.len(), 3);
        assert_eq!(units[0].kind, PlsqlUnitKind::AnonymousBlock);
        assert_eq!(names(&units[1]), ["f", "g"]);
        assert_eq!(names(&units[2]), ["f", "g"]);
    }

    #[test]
    fn parity_pairs_overloads_and_names_the_difference() {
        let units = parse_plsql_outline(
            "PACKAGE p IS
  PROCEDURE put(a NUMBER);
  PROCEDURE put(a VARCHAR2);
  PROCEDURE put(a DATE, b NUMBER);
  PROCEDURE moded(a IN NUMBER);
  FUNCTION f(a NUMBER) RETURN NUMBER;
  PROCEDURE renamed(a NUMBER);
  PROCEDURE only_forward;
  PROCEDURE same(A in number, \"b\" emp.id%TYPE);
  CURSOR c RETURN emp%ROWTYPE;
  FUNCTION java_side(a NUMBER) RETURN NUMBER AS LANGUAGE JAVA NAME 'A.b(int) return int';
END;
/
PACKAGE BODY p IS
  PROCEDURE only_forward;
  PROCEDURE put(a VARCHAR2) IS BEGIN NULL; END;
  PROCEDURE put(a NUMBER) IS BEGIN NULL; END;
  PROCEDURE put(a DATE) IS BEGIN NULL; END;
  PROCEDURE moded(a IN OUT NUMBER) IS BEGIN NULL; END;
  FUNCTION f(a NUMBER) RETURN VARCHAR2 IS BEGIN RETURN 'x'; END;
  PROCEDURE renamed(b NUMBER) IS BEGIN NULL; END;
  procedure SAME(a number, \"b\" EMP . ID%type) is begin null; end;
END;
/",
        );
        let issues = check_package_spec_body_parity(&units[0], &units[1]);
        let found: Vec<_> = issues
            .iter()
            .map(|i| (i.name.as_str(), i.problem.clone()))
            .collect();
        assert_eq!(
            found,
            [
                (
                    "put",
                    ParityProblem::Mismatch(ParityDifference::ParamCount { spec: 2, body: 1 })
                ),
                (
                    "moded",
                    ParityProblem::Mismatch(ParityDifference::ParamMode {
                        param: "a".into(),
                        spec: PlsqlParamMode::In,
                        body: PlsqlParamMode::InOut
                    })
                ),
                (
                    "f",
                    ParityProblem::Mismatch(ParityDifference::ReturnType {
                        spec: "NUMBER".into(),
                        body: "VARCHAR2".into()
                    })
                ),
                (
                    "renamed",
                    ParityProblem::Mismatch(ParityDifference::ParamName {
                        position: 1,
                        spec: "a".into(),
                        body: "b".into()
                    })
                ),
                ("only_forward", ParityProblem::Missing),
                ("c", ParityProblem::Missing),
            ]
        );
    }

    #[test]
    fn an_outline_puts_specification_and_body_side_by_side() {
        let units = parse_plsql_outline(
            "PACKAGE p IS
  PROCEDURE put(a NUMBER);
  PROCEDURE put(a VARCHAR2);
  PROCEDURE gone;
END;
/
PACKAGE BODY p IS
  PROCEDURE helper(x NUMBER);
  PROCEDURE put(a VARCHAR2) IS BEGIN NULL; END;
  PROCEDURE put(a NUMBER) IS BEGIN NULL; END;
  PROCEDURE helper(x NUMBER) IS BEGIN NULL; END;
END;",
        );
        let lines: Vec<_> = package_outline(Some(&units[0]), Some(&units[1]))
            .into_iter()
            .map(|e| (e.member.name, e.public, e.spec_line, e.body_line))
            .collect();
        assert_eq!(
            lines,
            [
                ("put".to_string(), true, Some(2), Some(10)),
                ("put".to_string(), true, Some(3), Some(9)),
                ("gone".to_string(), true, Some(4), None),
                ("helper".to_string(), false, None, Some(11)),
            ]
        );
    }

    #[test]
    fn generates_anonymous_block_harness_with_out_and_refcursor() {
        let param = |name: &str, mode, data_type: &str, default: Option<&str>| PlsqlParam {
            name: name.into(),
            mode,
            data_type: data_type.into(),
            default_expr: default.map(Into::into),
        };
        let params = vec![
            param("p_emp_id", PlsqlParamMode::In, "NUMBER", Some("100")),
            param("p_new_sal", PlsqlParamMode::Out, "NUMBER", None),
            param("p_cursor", PlsqlParamMode::Out, "SYS_REFCURSOR", None),
        ];
        let harness = generate_plsql_test_harness(
            Some("HR"),
            Some("EMP_PKG"),
            "RAISE_SALARY",
            &params,
            Some("BOOLEAN"),
        );
        assert!(harness.contains("v_p_emp_id NUMBER := 100;"));
        assert!(harness.contains("v_return := HR.EMP_PKG.RAISE_SALARY("));
        assert!(harness.contains("DBMS_SQL.RETURN_RESULT(v_p_cursor);"));
        assert!(harness.contains("DBMS_OUTPUT.PUT_LINE('p_new_sal = ' || TO_CHAR(v_p_new_sal));"));
        assert!(harness.contains("CASE WHEN v_return THEN 'TRUE'"));
    }

    #[test]
    fn harness_declares_types_a_local_variable_can_have() {
        let spec = unit(include_str!("../../tests/fixtures/oracle_harness_spec.sql"));
        let scalars = harness(&spec, "scalars");
        for expected in [
            "v_p_text VARCHAR2(32767) := APP.sqlly_harness_t1.c_label;",
            "v_p_fixed VARCHAR2(32767);",
            "v_p_national NVARCHAR2(16383) := '';",
            "v_p_code APP.sqlly_harness_t1.t_code := 1;",
            "v_p_free VARCHAR2(32767)",
            "v_p_count SIMPLE_INTEGER := 0;",
            "v_mixed_case NUMBER := 0;",
            "\"Mixed Case\" => v_mixed_case",
        ] {
            assert!(scalars.contains(expected), "{expected}\n{scalars}");
        }
        let composite = harness(&spec, "composites");
        assert!(composite.contains("v_p_row APP.sqlly_harness_t1_tab%ROWTYPE;"));
        assert!(composite.contains("v_p_id APP.sqlly_harness_t1_tab.id%TYPE;"));
        assert!(composite.contains("v_p_rec APP.sqlly_harness_t1.t_rec;"));
        assert!(!composite.contains("TO_CHAR(v_p_rec)"));
        assert!(composite.contains("v_p_tab.COUNT"));
        assert!(harness(&spec, "nothing").contains("BEGIN\n    APP.sqlly_harness_t1.nothing;\n"));
        assert!(
            harness(&spec, "stream").contains("SELECT * FROM TABLE(APP.sqlly_harness_t1.stream(\n")
        );
    }

    #[test]
    fn dictionary_types_settle_what_an_anchor_holds() {
        let params = [PlsqlParam {
            name: "p".into(),
            mode: PlsqlParamMode::Out,
            data_type: "docs.body%TYPE".into(),
            default_expr: None,
        }];
        let mut target = PlsqlHarnessTarget {
            name: "x",
            params: &params,
            ..PlsqlHarnessTarget::default()
        };
        assert!(generate_plsql_test_harness_for(&target).contains("TO_CHAR(v_p)"));
        let types = ["BLOB".to_string()];
        target.param_types = &types;
        assert!(generate_plsql_test_harness_for(&target).contains("DBMS_LOB.GETLENGTH(v_p)"));
    }

    #[test]
    fn long_and_clashing_parameter_names_stay_valid_and_unique() {
        let mut taken = HashSet::from(["v_return".to_string()]);
        let long = "p_a_very_long_parameter_name_indeed";
        let first = variable_name(long, &mut taken);
        let second = variable_name(long, &mut taken);
        assert!(first.len() <= 30 && second.len() <= 30 && first != second);
        assert_ne!(variable_name("\"RETURN\"", &mut taken), "v_return");
    }
}
