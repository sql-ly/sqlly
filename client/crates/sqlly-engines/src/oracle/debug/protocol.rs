//! The PL/SQL sent to `DBMS_DEBUG` and how its answers are read.
//!
//! Every call is one anonymous block that packs its answer into a single text
//! bind, fields split by [`FIELD`] and rows by [`ROW`].

use super::{DebugFrame, DebugUnit, DebugUnitKind};
use sqlly_intel::query::oracle_plsql::plsql_name_key;

pub(super) const FIELD: char = '\u{1f}';
pub(super) const ROW: char = '\u{1e}';
/// Ends an output line that was cut short.
pub(super) const CUT: char = '\u{1d}';

pub(super) mod rc {
    pub const SUCCESS: i64 = 0;
    pub const NO_DEBUG_INFO: i64 = 2;
    pub const NO_SUCH_OBJECT: i64 = 3;
    /// There is no such package.
    pub const BAD_HANDLE: i64 = 16;

    /// The name is not in the place asked; it may be in another.
    pub fn not_here(code: i64) -> bool {
        matches!(code, NO_SUCH_OBJECT | NO_DEBUG_INFO | BAD_HANDLE)
    }

    pub const ILLEGAL_LINE: i64 = 12;
    pub const INDEXED_TABLE: i64 = 18;

    /// The name asked for exists.
    pub fn exists(code: i64) -> bool {
        matches!(code, SUCCESS | NULL_VALUE | INDEXED_TABLE | NULL_COLLECTION)
    }

    pub const NULL_VALUE: i64 = 32;
    pub const TIMEOUT: i64 = 31;
    pub const NULL_COLLECTION: i64 = 40;
}

pub(super) mod reason {
    pub const INTERPRETER_STARTING: i64 = 2;
    pub const BREAKPOINT: i64 = 3;
    pub const ENTER: i64 = 6;
    pub const EXCEPTION: i64 = 11;
    pub const EXIT: i64 = 15;
    pub const KERNEL_EXIT: i64 = 25;
}

pub(super) mod flag {
    pub const EXCEPTION: i64 = 2;
    pub const ANY_CALL: i64 = 12;
    pub const NEXT_LINE: i64 = 32;
    pub const ANY_RETURN: i64 = 512;
    pub const ABORT: i64 = 8192;
}

const RUNTIME_INFO: &str = "TO_CHAR(n)||CHR(31)||TO_CHAR(r.reason)||CHR(31)||TO_CHAR(r.line#)||CHR(31)||TO_CHAR(r.terminated)||CHR(31)||TO_CHAR(r.oer)";
const WANTED: &str = "DBMS_DEBUG.INFO_GETSTACKDEPTH+DBMS_DEBUG.INFO_GETBREAKPOINT+DBMS_DEBUG.INFO_GETLINEINFO+DBMS_DEBUG.INFO_GETOERINFO";

/// Registers the target session and answers with its debug id. A debugger
/// that goes away aborts the program after `:1` seconds.
pub(super) const INITIALIZE: &str = "DECLARE n BINARY_INTEGER; BEGIN \
  DBMS_OUTPUT.ENABLE(NULL); \
  :res := DBMS_DEBUG.INITIALIZE; \
  n := DBMS_DEBUG.SET_TIMEOUT(:1); \
  DBMS_DEBUG.SET_TIMEOUT_BEHAVIOUR(DBMS_DEBUG.ABORT_ON_TIMEOUT); \
  DBMS_DEBUG.DEBUG_ON; END;";

pub(super) const ATTACH: &str = "DECLARE n BINARY_INTEGER; BEGIN \
  DBMS_DEBUG.ATTACH_SESSION(:1); n := DBMS_DEBUG.SET_TIMEOUT(:2); END;";

pub(super) const DEBUG_OFF: &str = "BEGIN DBMS_DEBUG.DEBUG_OFF; END;";
pub(super) const DETACH: &str = "BEGIN DBMS_DEBUG.DETACH_SESSION; END;";
pub(super) const PING: &str = "BEGIN DBMS_DEBUG.PING; END;";

pub(super) fn synchronize() -> String {
    format!(
        "DECLARE r DBMS_DEBUG.RUNTIME_INFO; n BINARY_INTEGER; BEGIN n := DBMS_DEBUG.SYNCHRONIZE(r, {WANTED}); :res := {RUNTIME_INFO}; END;"
    )
}

pub(super) fn resume(flags: i64) -> String {
    format!(
        "DECLARE r DBMS_DEBUG.RUNTIME_INFO; n BINARY_INTEGER; BEGIN n := DBMS_DEBUG.CONTINUE(r, {flags}, {WANTED}); :res := {RUNTIME_INFO}; END;"
    )
}

/// The innermost frames first, as many as fit.
pub(super) const BACKTRACE: &str = "DECLARE b DBMS_DEBUG.BACKTRACE_TABLE; s VARCHAR2(8000); BEGIN \
  DBMS_DEBUG.PRINT_BACKTRACE(b); \
  FOR i IN REVERSE 1..b.COUNT LOOP \
    EXIT WHEN NVL(LENGTHB(s), 0) > 3300; \
    s := s || i || CHR(31) || b(i).owner || CHR(31) || b(i).name || CHR(31) || TO_CHAR(b(i).line#) \
      || CHR(31) || TO_CHAR(b(i).namespace) || CHR(31) || b(i).entrypointname || CHR(30); \
  END LOOP; :res := s; END;";

/// Binds: namespace, owner, name, line.
pub(super) const SET_BREAKPOINT: &str = "DECLARE p DBMS_DEBUG.PROGRAM_INFO; b BINARY_INTEGER; n BINARY_INTEGER; BEGIN \
  p.namespace := :1; p.owner := :2; p.name := :3; p.dblink := NULL; \
  n := DBMS_DEBUG.SET_BREAKPOINT(p, :4, b, 0, 0); \
  :res := TO_CHAR(n) || CHR(31) || TO_CHAR(b); END;";

pub(super) const DELETE_BREAKPOINT: &str = "DECLARE n BINARY_INTEGER; BEGIN n := DBMS_DEBUG.DELETE_BREAKPOINT(:1); :res := TO_CHAR(n); END;";

/// Binds: variable, frame.
///
/// A `DATE` comes back in the session's format, which usually has no time,
/// and Oracle drops what follows the first space of a format it is given. So
/// the year with its sign, the day and the time are asked for apart. Only a
/// `DATE` answers differently to different formats.
pub(super) const GET_VALUE: &str = "DECLARE v VARCHAR2(32767); y VARCHAR2(32767); d VARCHAR2(32767); t VARCHAR2(32767); \
  x VARCHAR2(4000) := :1; f BINARY_INTEGER := :2; n BINARY_INTEGER; BEGIN \
  n := DBMS_DEBUG.GET_VALUE(x, f, v, NULL); \
  IF n = 0 AND LENGTHB(v) < 100 AND DBMS_DEBUG.GET_VALUE(x, f, d, 'MM-DD') = 0 \
     AND DBMS_DEBUG.GET_VALUE(x, f, t, 'HH24:MI:SS') = 0 AND d <> t \
     AND DBMS_DEBUG.GET_VALUE(x, f, y, 'SYYYY') = 0 THEN v := TRIM(y) || '-' || d || ' ' || t; END IF; \
  :res := TO_CHAR(n) || CHR(31) || CASE WHEN LENGTHB(v) > 3800 THEN '1' ELSE '0' END || CHR(31) || SUBSTRB(v, 1, 3800); END;";

/// Binds: owner (empty for the current schema), package, namespace, variable.
/// Numbered as they first appear, because they are bound by position.
pub(super) const GET_PACKAGE_VALUE: &str = "DECLARE v VARCHAR2(32767); y VARCHAR2(32767); d VARCHAR2(32767); t VARCHAR2(32767); \
  x VARCHAR2(4000); p DBMS_DEBUG.PROGRAM_INFO; n BINARY_INTEGER; BEGIN \
  p.owner := NVL(:1, SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA')); p.name := :2; p.namespace := :3; x := :4; \
  n := DBMS_DEBUG.GET_VALUE(x, p, v, NULL); \
  IF n = 0 AND LENGTHB(v) < 100 AND DBMS_DEBUG.GET_VALUE(x, p, d, 'MM-DD') = 0 \
     AND DBMS_DEBUG.GET_VALUE(x, p, t, 'HH24:MI:SS') = 0 AND d <> t \
     AND DBMS_DEBUG.GET_VALUE(x, p, y, 'SYYYY') = 0 THEN v := TRIM(y) || '-' || d || ' ' || t; END IF; \
  :res := TO_CHAR(n) || CHR(31) || CASE WHEN LENGTHB(v) > 3800 THEN '1' ELSE '0' END || CHR(31) || SUBSTRB(v, 1, 3800); END;";

/// Binds: collection, frame. Answers with the element count and first indexes.
pub(super) const GET_INDEXES: &str = "DECLARE e DBMS_DEBUG.INDEX_TABLE; p DBMS_DEBUG.PROGRAM_INFO; n BINARY_INTEGER; s VARCHAR2(4000); i BINARY_INTEGER; c PLS_INTEGER := 0; BEGIN \
  n := DBMS_DEBUG.GET_INDEXES(:1, :2, p, e); s := TO_CHAR(n) || CHR(31) || TO_CHAR(e.COUNT); \
  IF n = 0 THEN i := e.FIRST; WHILE i IS NOT NULL AND c < 100 LOOP s := s || CHR(31) || TO_CHAR(e(i)); i := e.NEXT(i); c := c + 1; END LOOP; END IF; \
  :res := s; END;";

/// The same for a collection at package level. Binds as
/// [`GET_PACKAGE_VALUE`]. With a frame number Oracle would look in the frame
/// instead, and find a local of the same name.
pub(super) const GET_PACKAGE_INDEXES: &str = "DECLARE e DBMS_DEBUG.INDEX_TABLE; p DBMS_DEBUG.PROGRAM_INFO; n BINARY_INTEGER; s VARCHAR2(4000); i BINARY_INTEGER; c PLS_INTEGER := 0; BEGIN \
  p.owner := NVL(:1, SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA')); p.name := :2; p.namespace := :3; \
  n := DBMS_DEBUG.GET_INDEXES(:4, NULL, p, e); s := TO_CHAR(n) || CHR(31) || TO_CHAR(e.COUNT); \
  IF n = 0 THEN i := e.FIRST; WHILE i IS NOT NULL AND c < 100 LOOP s := s || CHR(31) || TO_CHAR(e(i)); i := e.NEXT(i); c := c + 1; END LOOP; END IF; \
  :res := s; END;";

/// Binds: frame, assignment statement.
pub(super) const SET_VALUE: &str =
    "DECLARE n BINARY_INTEGER; BEGIN n := DBMS_DEBUG.SET_VALUE(:1, :2); :res := TO_CHAR(n); END;";

/// Binds: owner (empty for the current schema), package, namespace,
/// assignment statement. The statement names the variable without its package.
pub(super) const SET_PACKAGE_VALUE: &str = "DECLARE p DBMS_DEBUG.PROGRAM_INFO; n BINARY_INTEGER; BEGIN \
  p.owner := NVL(:1, SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA')); p.name := :2; p.namespace := :3; \
  n := DBMS_DEBUG.SET_VALUE(p, :4); :res := TO_CHAR(n); END;";

/// A package variable as Oracle wants it asked for: the package by name and
/// the variable without a qualifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PackageVariable {
    /// Empty for the current schema.
    pub owner: String,
    pub package: String,
    pub namespace: i64,
    pub name: String,
}

/// Split a dotted name at the dots outside double quotes.
fn dotted(name: &str) -> Vec<&str> {
    let (mut parts, mut from, mut quoted) = (Vec::new(), 0, false);
    for (at, c) in name.char_indices() {
        match c {
            '"' => quoted = !quoted,
            '.' if !quoted => {
                parts.extend(name.get(from..at));
                from = at + 1;
            }
            _ => {}
        }
    }
    parts.extend(name.get(from..));
    parts
}

/// Where a name the frame does not know may live, likeliest first: the
/// package being run, then `package.variable` and `owner.package.variable`.
/// Each is looked up in the specification and then the body.
pub(super) fn package_variables(name: &str, home: Option<&DebugUnit>) -> Vec<PackageVariable> {
    let owner = home.map_or(String::new(), |unit| unit.owner.clone());
    let mut places = Vec::new();
    if let Some(unit) = home.filter(|unit| unit.kind == DebugUnitKind::PackageBody) {
        places.push((owner.clone(), unit.name.clone(), name.to_string()));
    }
    let parts = dotted(name);
    if let [package, rest @ ..] = parts.as_slice()
        && !rest.is_empty()
    {
        places.push((owner, plsql_name_key(package), rest.join(".")));
    }
    if let [owner, package, rest @ ..] = parts.as_slice()
        && !rest.is_empty()
    {
        places.push((
            plsql_name_key(owner),
            plsql_name_key(package),
            rest.join("."),
        ));
    }
    places
        .into_iter()
        .flat_map(|(owner, package, name)| {
            [DebugUnitKind::Program, DebugUnitKind::PackageBody].map(|kind| PackageVariable {
                owner: owner.clone(),
                package: package.clone(),
                namespace: kind.namespace(),
                name: name.clone(),
            })
        })
        .collect()
}

/// `DBMS_OUTPUT` lines, up to about 3.5 KB a call; answers more = 1 when
/// lines are left.
pub(super) const READ_OUTPUT: &str = "DECLARE l VARCHAR2(32767); st INTEGER; s VARCHAR2(8000); m NUMBER := 0; BEGIN \
  LOOP DBMS_OUTPUT.GET_LINE(l, st); EXIT WHEN st <> 0; \
    s := s || SUBSTRB(l, 1, 1800) || CASE WHEN LENGTHB(l) > 1800 THEN CHR(29) END || CHR(30); \
    IF LENGTHB(s) > 1800 THEN m := 1; EXIT; END IF; END LOOP; \
  :res := TO_CHAR(m) || CHR(31) || s; END;";

/// What the target answered to `SYNCHRONIZE` or `CONTINUE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RuntimeInfo {
    pub rc: i64,
    pub reason: i64,
    pub line: i64,
    pub terminated: bool,
    pub error_code: i64,
}

fn number(field: Option<&str>) -> i64 {
    field.and_then(|t| t.trim().parse().ok()).unwrap_or(0)
}

pub(super) fn parse_runtime(text: &str) -> RuntimeInfo {
    let mut fields = text.split(FIELD);
    RuntimeInfo {
        // An unreadable answer must never look like success.
        rc: fields
            .next()
            .and_then(|t| t.trim().parse().ok())
            .unwrap_or(-1),
        reason: number(fields.next()),
        line: number(fields.next()),
        terminated: number(fields.next()) == 1,
        error_code: number(fields.next()),
    }
}

pub(super) fn parse_backtrace(text: &str) -> Vec<DebugFrame> {
    text.split(ROW)
        .filter(|row| !row.is_empty())
        .map(|row| {
            let f: Vec<&str> = row.split(FIELD).collect();
            let at = |i: usize| f.get(i).copied().unwrap_or("");
            let kind = match number(f.get(4).copied()) {
                2 => DebugUnitKind::PackageBody,
                3 => DebugUnitKind::Trigger,
                _ => DebugUnitKind::Program,
            };
            DebugFrame {
                number: number(f.first().copied()),
                unit: (!at(2).is_empty() && at(2) != "<hidden>").then(|| DebugUnit {
                    owner: at(1).to_string(),
                    name: at(2).to_string(),
                    kind,
                }),
                line: number(f.get(3).copied()).max(0) as usize,
                routine: at(5).to_string(),
            }
        })
        .collect()
}
