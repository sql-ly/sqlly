//! Editor-facing views of a dbt model: a same-length SQL stand-in for the
//! analyzers, the `ref` / `source` call under a position, completion
//! contexts inside those calls, and compiling a model to runnable SQL.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use super::project::DbtProject;
use super::render::{RenderContext, RenderError, Value, evaluate, render};
use super::template::{Expr, TagKind, has_jinja, parse_expr, scan_tags};

/// Stand-in for an expression the analyzers cannot see through: valid in
/// any value position and never shorter than a `{{x}}` tag.
const OPAQUE_VALUE: &str = "NULL";

/// The SQL the editor's analyzers (validation, completion, lints) should
/// read for a dbt model: every Jinja tag is replaced in place by the
/// relation or value it stands for, padded with spaces, and statements and
/// comments are blanked. Byte offsets and line breaks are preserved, so
/// diagnostics and caret positions computed on the result map straight
/// back onto the original text. Plain SQL is returned untouched.
///
/// `this` is the model's own relation ([`DbtProject::this_relation`]),
/// passed in so this per-keystroke pass never touches the disk.
pub fn analysis_text<'s>(
    src: &'s str,
    project: &DbtProject,
    this: Option<&super::project::Relation>,
) -> Cow<'s, str> {
    if !has_jinja(src) {
        return Cow::Borrowed(src);
    }
    let ctx = RenderContext {
        project: Some(project),
        this: this.cloned(),
        target: project.target.clone(),
        vars: Some(&project.vars),
        env: project.env.as_ref(),
    };
    let mut bytes = src.as_bytes().to_vec();
    for tag in scan_tags(src) {
        for b in &mut bytes[tag.span.clone()] {
            if *b != b'\n' && *b != b'\r' {
                *b = b' ';
            }
        }
        if tag.kind != TagKind::Expression || tag.unterminated {
            continue;
        }
        let inner = &src[tag.inner.clone()];
        let spellings: Vec<String> = match parse_expr(inner) {
            Ok(expr) if expr.call_name() == Some("config") => continue,
            Ok(_) => match evaluate(inner, &ctx) {
                Ok(Value::Relation(relation)) => relation.spellings(),
                Ok(Value::Str(s)) if s.is_empty() => continue,
                // A rendered literal (a `var()` inside quotes, a number)
                // reads best as itself; multi-line text cannot keep the
                // line breaks in place.
                Ok(value @ (Value::Str(_) | Value::Num(_))) => {
                    let text = value.to_text();
                    if text.contains(['\n', '\r']) {
                        vec![OPAQUE_VALUE.into()]
                    } else {
                        vec![text, OPAQUE_VALUE.into()]
                    }
                }
                _ => vec![OPAQUE_VALUE.into()],
            },
            Err(_) => vec![OPAQUE_VALUE.into()],
        };
        // Write into the tag's first line so the stand-in never straddles
        // a preserved line break.
        let first_line_end = src[tag.span.clone()]
            .find(['\n', '\r'])
            .map_or(tag.span.end, |i| tag.span.start + i);
        let room = first_line_end - tag.span.start;
        if let Some(text) = spellings.iter().find(|s| s.len() <= room) {
            bytes[tag.span.start..tag.span.start + text.len()].copy_from_slice(text.as_bytes());
        }
    }
    match String::from_utf8(bytes) {
        Ok(text) => Cow::Owned(text),
        Err(_) => Cow::Borrowed(src),
    }
}

/// A `ref()` or `source()` call found in a template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DbtCall {
    Ref {
        package: Option<String>,
        name: String,
    },
    Source {
        source: String,
        table: String,
    },
}

impl DbtCall {
    /// The file that defines the call's target: the model's .sql file or
    /// the .yml that declares the source.
    pub fn definition_path(&self, project: &DbtProject) -> Option<PathBuf> {
        match self {
            DbtCall::Ref { package, name } => project
                .find_ref(package.as_deref(), name)
                .and_then(|n| n.path.clone()),
            DbtCall::Source { source, table } => project
                .find_source(source, table)
                .and_then(|s| s.path.clone()),
        }
    }
}

/// The `ref` / `source` call whose Jinja tag contains byte `offset`.
pub fn call_at(src: &str, offset: usize) -> Option<DbtCall> {
    let tag = scan_tags(src)
        .into_iter()
        .find(|t| t.span.start <= offset && offset < t.span.end && t.kind != TagKind::Comment)?;
    let inner = &src[tag.inner.clone()];
    let expr = match tag.kind {
        TagKind::Statement => {
            // `{% set x = ref('y') %}`
            let (_, rest) = super::template::statement_parts(inner);
            parse_expr(rest.split_once('=').map_or(rest, |(_, v)| v)).ok()?
        }
        _ => parse_expr(inner).ok()?,
    };
    first_call(&expr)
}

fn first_call(expr: &Expr) -> Option<DbtCall> {
    let literal = |e: &Expr| match e {
        Expr::Str(s) => Some(s.clone()),
        _ => None,
    };
    match expr {
        Expr::Call { func, args, kwargs } => {
            match (func.as_ref(), args.as_slice()) {
                (Expr::Name(n), [model]) if n == "ref" => {
                    if let Some(name) = literal(model) {
                        return Some(DbtCall::Ref {
                            package: None,
                            name,
                        });
                    }
                }
                (Expr::Name(n), [package, model]) if n == "ref" => {
                    if let (Some(package), Some(name)) = (literal(package), literal(model)) {
                        return Some(DbtCall::Ref {
                            package: Some(package),
                            name,
                        });
                    }
                }
                (Expr::Name(n), [source, table]) if n == "source" => {
                    if let (Some(source), Some(table)) = (literal(source), literal(table)) {
                        return Some(DbtCall::Source { source, table });
                    }
                }
                _ => {}
            }
            args.iter()
                .chain(kwargs.iter().map(|(_, v)| v))
                .find_map(first_call)
                .or_else(|| first_call(func))
        }
        Expr::Attr(base, _) | Expr::Not(base) => first_call(base),
        Expr::Concat(parts) | Expr::List(parts) => parts.iter().find_map(first_call),
        Expr::And(a, b) | Expr::Or(a, b) => first_call(a).or_else(|| first_call(b)),
        Expr::Compare { left, right, .. } => first_call(left).or_else(|| first_call(right)),
        _ => None,
    }
}

/// What the caret is typing inside a `ref` / `source` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JinjaCompletionKind {
    /// `ref('…` (or the model argument of `ref('package', '…`).
    Model,
    /// `source('…`
    SourceName,
    /// `source('name', '…`
    SourceTable { source: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JinjaCompletion {
    pub kind: JinjaCompletionKind,
    /// Byte offset where the partial name starts (right after the quote).
    pub replace_start: usize,
    /// The partial name typed so far.
    pub prefix: String,
}

/// A completion context when `cursor` sits inside the first (or, for
/// `source`, second) string argument of a `ref` / `source` call in a Jinja
/// tag. The tag may still be unterminated while the user types.
pub fn completion_context(src: &str, cursor: usize) -> Option<JinjaCompletion> {
    if cursor > src.len() || !src.is_char_boundary(cursor) {
        return None;
    }
    let tag = scan_tags(src)
        .into_iter()
        .find(|t| t.kind != TagKind::Comment && t.inner.start <= cursor && cursor <= t.inner.end)?;
    let before = &src[tag.inner.start..cursor];
    let prefix_len = before
        .chars()
        .rev()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .map(char::len_utf8)
        .sum::<usize>();
    let replace_start = cursor - prefix_len;
    let head = before[..before.len() - prefix_len].trim_end_matches([' ', '\t']);
    let head = head.strip_suffix(['\'', '"'])?.trim_end();
    let prefix = src[replace_start..cursor].to_string();

    if let Some(call_head) = head.strip_suffix('(') {
        let name = trailing_ident(call_head.trim_end());
        let kind = match name {
            "ref" => JinjaCompletionKind::Model,
            "source" => JinjaCompletionKind::SourceName,
            _ => return None,
        };
        return Some(JinjaCompletion {
            kind,
            replace_start,
            prefix,
        });
    }
    // Second argument: `<fn>('first', '|`
    let head = head.strip_suffix(',')?.trim_end();
    let quote = head.chars().last().filter(|c| *c == '\'' || *c == '"')?;
    let inner_head = &head[..head.len() - 1];
    let open = inner_head.rfind(quote)?;
    let first_arg = &inner_head[open + 1..];
    let call_head = inner_head[..open].trim_end().strip_suffix('(')?;
    let kind = match trailing_ident(call_head.trim_end()) {
        "ref" => JinjaCompletionKind::Model,
        "source" => JinjaCompletionKind::SourceTable {
            source: first_arg.to_string(),
        },
        _ => return None,
    };
    Some(JinjaCompletion {
        kind,
        replace_start,
        prefix,
    })
}

fn trailing_ident(s: &str) -> &str {
    let len = s
        .chars()
        .rev()
        .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '.')
        .map(char::len_utf8)
        .sum::<usize>();
    &s[s.len() - len..]
}

/// Runnable SQL for a model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompiledModel {
    /// Rendered here from the editor text.
    Rendered(String),
    /// The model needs more than the small renderer handles; this is the
    /// SQL from the last `dbt compile`, which may predate unsaved edits.
    FromDbtCompile {
        sql: String,
        path: PathBuf,
        reason: RenderError,
    },
}

impl CompiledModel {
    pub fn sql(&self) -> &str {
        match self {
            CompiledModel::Rendered(sql) => sql,
            CompiledModel::FromDbtCompile { sql, .. } => sql,
        }
    }
}

/// Compile the model text `src` (the editor buffer of `file`) to SQL:
/// render it here when possible, else fall back to dbt's own compiled
/// output. The error is the render failure when no compiled file exists.
pub fn compile_model(
    project: &DbtProject,
    file: &Path,
    src: &str,
) -> Result<CompiledModel, RenderError> {
    let ctx = RenderContext::for_project(project, Some(file));
    match render(src, &ctx) {
        Ok(sql) => Ok(CompiledModel::Rendered(sql.trim().to_string())),
        Err(reason) => {
            let path = project.compiled_path_for(file).ok_or(reason.clone())?;
            match std::fs::read_to_string(&path) {
                Ok(sql) => Ok(CompiledModel::FromDbtCompile {
                    sql: sql.trim().to_string(),
                    path,
                    reason,
                }),
                Err(_) => Err(reason),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completion_inside_ref_and_source() {
        let src = "select * from {{ ref('ord";
        let c = completion_context(src, src.len()).unwrap();
        assert_eq!(c.kind, JinjaCompletionKind::Model);
        assert_eq!(c.prefix, "ord");
        assert_eq!(c.replace_start, src.len() - 3);

        let src = "from {{ source(\"raw\", '";
        let c = completion_context(src, src.len()).unwrap();
        assert_eq!(
            c.kind,
            JinjaCompletionKind::SourceTable {
                source: "raw".into()
            }
        );
        assert_eq!(c.prefix, "");

        let src = "from {{ source( 'r') }}";
        let c = completion_context(src, src.find("r')").unwrap() + 1).unwrap();
        assert_eq!(c.kind, JinjaCompletionKind::SourceName);
        assert_eq!(c.prefix, "r");

        let src = "from {{ ref('pkg', 'm') }}";
        let c = completion_context(src, src.find("m')").unwrap() + 1).unwrap();
        assert_eq!(c.kind, JinjaCompletionKind::Model);
    }

    #[test]
    fn no_completion_outside_calls_or_tags() {
        assert!(completion_context("select 'ord", 11).is_none());
        assert!(completion_context("{{ var('x", 9).is_none());
        assert!(completion_context("{# ref('x", 9).is_none());
        let src = "{{ ref('a') }} x";
        assert!(completion_context(src, src.len()).is_none());
    }

    #[test]
    fn call_at_finds_ref_and_source_under_offset() {
        let src = "select * from {{ ref('orders') }} o join {{ source('raw', 'customers') }} c";
        assert_eq!(
            call_at(src, src.find("orders").unwrap()),
            Some(DbtCall::Ref {
                package: None,
                name: "orders".into()
            })
        );
        assert_eq!(
            call_at(src, src.find("source").unwrap()),
            Some(DbtCall::Source {
                source: "raw".into(),
                table: "customers".into()
            })
        );
        assert_eq!(call_at(src, 2), None);
        let set = "{% set rel = ref('pkg', 'm') %}";
        assert_eq!(
            call_at(set, 5),
            Some(DbtCall::Ref {
                package: Some("pkg".into()),
                name: "m".into()
            })
        );
    }
}
