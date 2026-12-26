//! Which PL/SQL variables are visible at a source line.
//!
//! Oracle's debugger can read a variable by name but cannot list the names,
//! so the names come from the stored source.

use crate::query::oracle_plsql::{Tok, tokenize_plsql};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PlsqlVariableKind {
    Parameter,
    Local,
    /// The index or record of a `FOR` loop.
    LoopVariable,
    /// Declared at package level: lives as long as the session.
    Package,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlsqlVariable {
    /// As written, quotes included.
    pub name: String,
    pub kind: PlsqlVariableKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScopeKind {
    /// Package or type level.
    Unit,
    Routine,
    /// `DECLARE … BEGIN … END` or a bare `BEGIN … END`.
    Block,
    Loop,
    /// `IF` and `CASE`: nothing is declared, but they own an `END`.
    Plain,
}

#[derive(Debug)]
struct Scope {
    kind: ScopeKind,
    declaring: bool,
    variables: Vec<PlsqlVariable>,
}

impl Scope {
    fn new(kind: ScopeKind, declaring: bool) -> Self {
        Self {
            kind,
            declaring,
            variables: Vec::new(),
        }
    }
}

fn is_name(tok: &Tok) -> bool {
    tok.upper
        .chars()
        .next()
        .is_some_and(|c| c.is_alphabetic() || c == '"')
}

/// Index just past the `;` ending the statement at `from`, skipping `;` inside
/// parentheses.
fn after_semicolon(toks: &[Tok], from: usize) -> usize {
    let mut depth = 0i32;
    for (idx, tok) in toks.iter().enumerate().skip(from) {
        match tok.upper.as_str() {
            "(" => depth += 1,
            ")" => depth -= 1,
            ";" if depth <= 0 => return idx + 1,
            _ => {}
        }
    }
    toks.len()
}

/// The parameters of a routine header whose name is at `name`, and the index
/// of the token that ends the header (`IS`, `AS` or `;`).
fn header(toks: &[Tok], sql: &str, name: usize) -> (Vec<PlsqlVariable>, usize) {
    let mut params = Vec::new();
    let mut depth = 0i32;
    let mut expect_name = false;
    let mut idx = name + 1;
    while let Some(tok) = toks.get(idx) {
        match tok.upper.as_str() {
            "(" => {
                depth += 1;
                expect_name = depth == 1;
            }
            ")" => depth -= 1,
            "," if depth == 1 => expect_name = true,
            "IS" | "AS" | ";" if depth <= 0 => return (params, idx),
            _ => {
                if expect_name && is_name(tok) {
                    params.push(PlsqlVariable {
                        name: sql[tok.start..tok.end].to_string(),
                        kind: PlsqlVariableKind::Parameter,
                    });
                }
                expect_name = false;
            }
        }
        idx += 1;
    }
    (params, idx)
}

/// Whether `idx` starts a statement (so `IF`, `CASE`, … there are not part of
/// `END IF`).
fn closes(toks: &[Tok], idx: usize) -> bool {
    idx > 0 && toks[idx - 1].upper == "END"
}

/// The variables a debugger can ask for when execution is on `line` (from 1)
/// of `source`, innermost scope first. An inner name hides an outer one.
pub fn plsql_variables_at(source: &str, line: usize) -> Vec<PlsqlVariable> {
    let toks = tokenize_plsql(source);
    let mut scopes: Vec<Scope> = Vec::new();
    let mut idx = 0;
    while let Some(tok) = toks.get(idx) {
        if tok.line > line {
            break;
        }
        let declaring = scopes.last().is_none_or(|s| s.declaring);
        match tok.upper.as_str() {
            "PACKAGE" | "TYPE" if scopes.is_empty() => {
                while toks
                    .get(idx)
                    .is_some_and(|t| !matches!(t.upper.as_str(), "IS" | "AS"))
                {
                    idx += 1;
                }
                scopes.push(Scope::new(ScopeKind::Unit, true));
            }
            "TRIGGER" if scopes.is_empty() => {
                while toks
                    .get(idx + 1)
                    .is_some_and(|t| !matches!(t.upper.as_str(), "DECLARE" | "BEGIN"))
                {
                    idx += 1;
                }
            }
            "PROCEDURE" | "FUNCTION" if declaring => {
                let (params, end) = header(&toks, source, idx + 1);
                if toks.get(end).is_some_and(|t| t.upper != ";") {
                    let mut scope = Scope::new(ScopeKind::Routine, true);
                    scope.variables = params;
                    scopes.push(scope);
                }
                idx = end;
            }
            "DECLARE" => scopes.push(Scope::new(ScopeKind::Block, true)),
            "BEGIN" => match scopes.last_mut() {
                Some(scope) if scope.declaring => scope.declaring = false,
                _ => scopes.push(Scope::new(ScopeKind::Block, false)),
            },
            "FOR" if !declaring => {
                let name = toks.get(idx + 1).filter(|t| is_name(t));
                let is_loop = toks.get(idx + 2).is_some_and(|t| t.upper == "IN");
                if let (Some(name), true) = (name, is_loop) {
                    let mut scope = Scope::new(ScopeKind::Loop, false);
                    scope.variables.push(PlsqlVariable {
                        name: source[name.start..name.end].to_string(),
                        kind: PlsqlVariableKind::LoopVariable,
                    });
                    scopes.push(scope);
                    // The LOOP keyword belongs to this FOR.
                    while toks.get(idx).is_some_and(|t| t.upper != "LOOP") {
                        idx += 1;
                    }
                }
            }
            "LOOP" if !declaring && !closes(&toks, idx) => {
                scopes.push(Scope::new(ScopeKind::Loop, false));
            }
            "IF" | "CASE" if !declaring && !closes(&toks, idx) => {
                scopes.push(Scope::new(ScopeKind::Plain, false));
            }
            "END" => {
                scopes.pop();
                // `END name;`, `END LOOP;`: the word is no declaration.
                if toks.get(idx + 1).is_some_and(is_name)
                    && toks.get(idx + 2).is_none_or(|t| t.upper == ";")
                {
                    idx += 1;
                }
            }
            "TYPE" | "SUBTYPE" | "PRAGMA" | "CURSOR" if declaring => {
                idx = after_semicolon(&toks, idx) - 1;
            }
            _ if declaring && is_name(tok) => {
                if let Some(scope) = scopes.last_mut() {
                    let kind = match scope.kind {
                        ScopeKind::Unit => PlsqlVariableKind::Package,
                        _ => PlsqlVariableKind::Local,
                    };
                    scope.variables.push(PlsqlVariable {
                        name: source[tok.start..tok.end].to_string(),
                        kind,
                    });
                    idx = after_semicolon(&toks, idx) - 1;
                }
            }
            _ => {}
        }
        idx += 1;
    }
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for scope in scopes.iter().rev() {
        for variable in &scope.variables {
            if seen.insert(crate::query::oracle_plsql::plsql_name_key(&variable.name)) {
                out.push(variable.clone());
            }
        }
    }
    out
}

/// Words that look like a call (`COMMIT;`, `VALUES (`, `NVL(`) and never name
/// stored code.
const NOT_UNITS: [&str; 44] = [
    "AND",
    "AS",
    "AVG",
    "CAST",
    "CHAR",
    "CLOSE",
    "COALESCE",
    "COMMIT",
    "COUNT",
    "DECODE",
    "ELSIF",
    "END",
    "EXCEPTION",
    "EXISTS",
    "EXIT",
    "EXTRACT",
    "IF",
    "IN",
    "INTO",
    "MAX",
    "MIN",
    "NOT",
    "NULL",
    "NUMBER",
    "NVL",
    "ON",
    "OR",
    "RAISE",
    "RAW",
    "RETURN",
    "ROLLBACK",
    "ROUND",
    "SELECT",
    "SUBSTR",
    "SUM",
    "TO_CHAR",
    "TO_DATE",
    "TO_NUMBER",
    "TRIM",
    "TRUNC",
    "USING",
    "VALUES",
    "VARCHAR2",
    "WHERE",
];

/// The stored units a block may call, as `(owner, name)` in dictionary
/// spelling, in the order they appear: `a.b.c(` is package `b` of `a`, but
/// `a.b(` may be package `a` or routine `b` of schema `a`, so both are given.
/// Candidates only: the caller looks each one up.
pub fn called_units(block: &str) -> Vec<(Option<String>, String)> {
    let toks = tokenize_plsql(block);
    let key = |tok: &Tok| crate::query::oracle_plsql::plsql_name_key(&block[tok.start..tok.end]);
    let mut out: Vec<(Option<String>, String)> = Vec::new();
    let mut idx = 0;
    while idx < toks.len() {
        if !is_name(&toks[idx]) {
            idx += 1;
            continue;
        }
        let starts_statement = idx == 0
            || matches!(
                toks[idx - 1].upper.as_str(),
                ";" | "BEGIN" | "THEN" | "ELSE" | "LOOP"
            );
        let mut chain = vec![key(&toks[idx])];
        idx += 1;
        while toks.get(idx).is_some_and(|t| t.upper == ".") {
            let Some(part) = toks.get(idx + 1).filter(|t| is_name(t)) else {
                break;
            };
            chain.push(key(part));
            idx += 2;
        }
        let called = match toks.get(idx).map(|t| t.upper.as_str()) {
            Some("(") => true,
            Some(";") => starts_statement,
            _ => false,
        };
        // Oracle's own packages have no source to step through.
        let supplied = ["DBMS_", "UTL_", "HTP", "OWA_", "APEX_"]
            .iter()
            .any(|prefix| chain[0].starts_with(prefix));
        let word = chain.len() == 1 && NOT_UNITS.contains(&chain[0].as_str());
        if !called || supplied || word {
            continue;
        }
        let mut found = match chain.as_slice() {
            [name] => vec![(None, name.clone())],
            [first, second] => vec![(None, first.clone()), (Some(first.clone()), second.clone())],
            [owner, package, ..] => vec![(Some(owner.clone()), package.clone())],
            [] => Vec::new(),
        };
        found.retain(|unit| !out.contains(unit));
        out.append(&mut found);
    }
    out
}

/// Where the text Oracle stores for a `CREATE` statement begins: at the
/// `PROCEDURE`, `PACKAGE`, … keyword. Line 1 of the stored source is there.
pub fn stored_source_start(create: &str) -> usize {
    tokenize_plsql(create)
        .iter()
        .find(|tok| {
            matches!(
                tok.upper.as_str(),
                "PROCEDURE" | "FUNCTION" | "PACKAGE" | "TRIGGER" | "TYPE"
            )
        })
        .map_or(0, |tok| tok.start)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BODY: &str = "PACKAGE BODY demo_pkg AS
  g_calls NUMBER := 0;
  TYPE t_tab IS TABLE OF NUMBER INDEX BY PLS_INTEGER;
  FUNCTION inner_f(p_x NUMBER, p_y IN VARCHAR2 DEFAULT 'a, b') RETURN NUMBER IS
    l_y NUMBER;
  BEGIN
    l_y := CASE WHEN p_x > 1 THEN 2 ELSE 3 END;
    RETURN l_y;
  END;
  PROCEDURE later(p_z NUMBER);
  PROCEDURE outer_p(p_n IN NUMBER) IS
    CURSOR c(x NUMBER) IS SELECT 1 FROM dual;
    l_total NUMBER := 0;
    PROCEDURE nested(p_q NUMBER) IS
      l_total DATE;
    BEGIN
      NULL;
    END nested;
  BEGIN
    IF p_n > 0 THEN
      FOR i IN 1..p_n LOOP
        l_total := l_total + i;
      END LOOP;
    END IF;
    DECLARE
      l_inner NUMBER;
    BEGIN
      l_inner := 1;
    END;
    l_total := 2;
  END outer_p;
END demo_pkg;";

    fn names(line: usize) -> Vec<String> {
        plsql_variables_at(BODY, line)
            .into_iter()
            .map(|v| v.name)
            .collect()
    }

    #[test]
    fn a_routine_sees_its_parameters_locals_and_the_package() {
        assert_eq!(names(8), ["p_x", "p_y", "l_y", "g_calls"]);
    }

    #[test]
    fn loop_and_block_variables_come_and_go() {
        assert_eq!(names(22), ["i", "p_n", "l_total", "g_calls"]);
        assert_eq!(names(28), ["l_inner", "p_n", "l_total", "g_calls"]);
        assert_eq!(names(30), ["p_n", "l_total", "g_calls"]);
    }

    #[test]
    fn an_inner_name_hides_the_outer_one() {
        assert_eq!(names(17), ["p_q", "l_total", "p_n", "g_calls"]);
    }

    #[test]
    fn standalone_units_blocks_and_triggers_work() {
        let procedure = "PROCEDURE p(a NUMBER) AS\n  b NUMBER;\nBEGIN\n  b := a;\nEND;";
        let found = plsql_variables_at(procedure, 4);
        assert_eq!(found[0].kind, PlsqlVariableKind::Parameter);
        assert_eq!(found[1].kind, PlsqlVariableKind::Local);
        let block = "DECLARE\n  \"Mixed\" NUMBER;\nBEGIN\n  NULL;\nEND;";
        assert_eq!(plsql_variables_at(block, 4)[0].name, "\"Mixed\"");
        let trigger = "TRIGGER t BEFORE INSERT ON x FOR EACH ROW\nDECLARE\n  v NUMBER;\nBEGIN\n  v := 1;\nEND;";
        assert_eq!(plsql_variables_at(trigger, 5).len(), 1);
    }

    #[test]
    fn a_block_names_the_units_it_calls() {
        let unit = |owner: Option<&str>, name: &str| (owner.map(str::to_string), name.to_string());
        assert_eq!(
            called_units(
                "DECLARE n NUMBER; BEGIN refresh; app.orders.post(1); n := pkg.f(2); \
                 DBMS_OUTPUT.PUT_LINE('x.y(1)'); pkg.f(3); END;"
            ),
            [
                unit(None, "REFRESH"),
                unit(Some("APP"), "ORDERS"),
                unit(None, "PKG"),
                unit(Some("PKG"), "F"),
            ]
        );
    }

    #[test]
    fn stored_source_starts_at_the_unit_keyword() {
        let text = "CREATE OR REPLACE EDITIONABLE\nPACKAGE BODY p AS\nEND;";
        assert!(text[stored_source_start(text)..].starts_with("PACKAGE BODY"));
        assert_eq!(stored_source_start("SELECT 1"), 0);
    }

    #[test]
    fn damaged_source_never_panics() {
        for end in 0..BODY.len() {
            if BODY.is_char_boundary(end) {
                plsql_variables_at(&BODY[..end], 40);
                called_units(&BODY[..end]);
            }
        }
        assert!(plsql_variables_at("END; END; )(", 9).is_empty());
    }
}
