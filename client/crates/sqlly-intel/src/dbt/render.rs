//! A deliberately small Jinja renderer for dbt models.
//!
//! It renders `ref`, `source`, `this`, `config`, `var`, `env_var`,
//! `target.*`, `is_incremental()` (always false — a fresh build), simple
//! `{% if %}` / `{% elif %}` / `{% else %}` branches and `{% set x = … %}`.
//! Everything else — macros, loops, filters, `adapter` calls — is reported
//! as [`RenderError::Unsupported`] so the caller can fall back to the SQL a
//! real `dbt compile` produced.

use std::collections::BTreeMap;
use std::path::Path;

use super::project::{DbtProject, DbtTarget, LoadOptions, Relation};
use super::template::{Expr, TagKind, parse_expr, scan_tags, statement_parts};

/// A runtime value.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    None,
    Bool(bool),
    Num(String),
    Str(String),
    List(Vec<Value>),
    Dict(Vec<(String, Value)>),
    Relation(Relation),
    Target,
}

impl Value {
    /// The text Jinja would print for this value.
    pub fn to_text(&self) -> String {
        match self {
            Value::None => "None".into(),
            Value::Bool(true) => "True".into(),
            Value::Bool(false) => "False".into(),
            Value::Num(n) => n.clone(),
            Value::Str(s) => s.clone(),
            Value::List(items) => format!(
                "[{}]",
                items.iter().map(Value::repr).collect::<Vec<_>>().join(", ")
            ),
            Value::Dict(entries) => format!(
                "{{{}}}",
                entries
                    .iter()
                    .map(|(k, v)| format!("'{k}': {}", v.repr()))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Value::Relation(relation) => relation.render(),
            Value::Target => String::new(),
        }
    }

    fn repr(&self) -> String {
        match self {
            Value::Str(s) => format!("'{s}'"),
            other => other.to_text(),
        }
    }

    fn truthy(&self) -> bool {
        match self {
            Value::None => false,
            Value::Bool(b) => *b,
            Value::Num(n) => !n.trim_matches(|c| c == '0' || c == '.').is_empty(),
            Value::Str(s) => !s.is_empty(),
            Value::List(items) => !items.is_empty(),
            Value::Dict(entries) => !entries.is_empty(),
            Value::Relation(_) | Value::Target => true,
        }
    }
}

/// Why a template could not be rendered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenderError {
    /// A construct outside the small renderer: a macro call, loop, filter,
    /// `adapter` call, … The string names it as written.
    Unsupported(String),
    /// `ref()` to a model the project does not define.
    UnknownRef(String),
    /// `source()` to a source table the project does not declare.
    UnknownSource(String, String),
    /// `ref()` to an ephemeral model, which dbt inlines as a CTE.
    EphemeralRef(String),
    /// `var()` with no value and no default.
    MissingVar(String),
    /// `env_var()` with no value and no default.
    MissingEnvVar(String),
    /// Broken template structure (unterminated tag, unbalanced `if`).
    Syntax(String),
}

/// Everything a template can see while rendering.
#[derive(Debug, Clone)]
pub struct RenderContext<'a> {
    pub project: Option<&'a DbtProject>,
    pub this: Option<Relation>,
    pub target: DbtTarget,
    pub vars: Option<&'a BTreeMap<String, Value>>,
    /// Environment for `env_var()`; `None` reads the process environment.
    pub env: Option<&'a BTreeMap<String, String>>,
}

impl<'a> RenderContext<'a> {
    /// Context for a file of `project` (`this` resolves when `file` is one
    /// of its models).
    pub fn for_project(project: &'a DbtProject, file: Option<&Path>) -> Self {
        Self {
            project: Some(project),
            this: file.and_then(|f| project.this_relation(f)),
            target: project.target.clone(),
            vars: Some(&project.vars),
            env: project.env.as_ref(),
        }
    }

    fn env_var(&self, name: &str) -> Option<String> {
        match self.env {
            Some(map) => map.get(name).cloned(),
            None => std::env::var(name).ok(),
        }
    }
}

/// Render a whole template.
pub fn render(template: &str, ctx: &RenderContext<'_>) -> Result<String, RenderError> {
    let mut renderer = Renderer {
        ctx,
        locals: BTreeMap::new(),
    };
    renderer.render(template)
}

/// Evaluate one expression (the inside of a `{{ … }}`) to its text.
pub fn evaluate(expr_src: &str, ctx: &RenderContext<'_>) -> Result<Value, RenderError> {
    let expr =
        parse_expr(expr_src).map_err(|_| RenderError::Unsupported(expr_src.trim().into()))?;
    Renderer {
        ctx,
        locals: BTreeMap::new(),
    }
    .eval(&expr)
}

/// Render a profile or source value such as `"{{ env_var('SCHEMA', 'dev') }}"`.
pub(crate) fn render_text_with_env(value: &str, options: &LoadOptions) -> Option<String> {
    if !super::template::has_jinja(value) {
        return Some(value.to_string());
    }
    let ctx = RenderContext {
        project: None,
        this: None,
        target: DbtTarget::default(),
        vars: None,
        env: options.env.as_ref(),
    };
    render(value, &ctx).ok().map(|s| s.trim().to_string())
}

struct IfFrame {
    parent_active: bool,
    taken: bool,
    active: bool,
}

struct Renderer<'c, 'a> {
    ctx: &'c RenderContext<'a>,
    locals: BTreeMap<String, Value>,
}

impl Renderer<'_, '_> {
    fn render(&mut self, src: &str) -> Result<String, RenderError> {
        let mut out = String::with_capacity(src.len());
        let mut stack: Vec<IfFrame> = Vec::new();
        let mut pos = 0;
        let mut trim_next = false;
        let active = |stack: &[IfFrame]| stack.last().is_none_or(|f| f.active);
        for tag in scan_tags(src) {
            if active(&stack) {
                let text = &src[pos..tag.span.start];
                out.push_str(if trim_next { text.trim_start() } else { text });
                if tag.trim_before {
                    out.truncate(out.trim_end().len());
                }
            }
            trim_next = tag.trim_after;
            pos = tag.span.end;
            if tag.unterminated {
                return Err(RenderError::Syntax("unterminated tag".into()));
            }
            let inner = &src[tag.inner.clone()];
            match tag.kind {
                TagKind::Comment => {}
                TagKind::Expression => {
                    if active(&stack) {
                        let expr = parse_expr(inner)
                            .map_err(|_| RenderError::Unsupported(inner.trim().into()))?;
                        out.push_str(&self.eval(&expr)?.to_text());
                    }
                }
                TagKind::Statement => {
                    let (keyword, rest) = statement_parts(inner);
                    match keyword {
                        "if" => {
                            let parent_active = active(&stack);
                            let cond = parent_active && self.condition(rest)?;
                            stack.push(IfFrame {
                                parent_active,
                                taken: cond,
                                active: cond,
                            });
                        }
                        "elif" => {
                            let frame = stack
                                .last()
                                .ok_or_else(|| RenderError::Syntax("elif without if".into()))?;
                            let cond =
                                frame.parent_active && !frame.taken && self.condition(rest)?;
                            let frame = stack.last_mut().expect("checked above");
                            frame.active = cond;
                            frame.taken |= cond;
                        }
                        "else" => {
                            let frame = stack
                                .last_mut()
                                .ok_or_else(|| RenderError::Syntax("else without if".into()))?;
                            frame.active = frame.parent_active && !frame.taken;
                            frame.taken = true;
                        }
                        "endif" => {
                            stack
                                .pop()
                                .ok_or_else(|| RenderError::Syntax("endif without if".into()))?;
                        }
                        "set" if rest.contains('=') => {
                            if active(&stack) {
                                let (name, value) = rest.split_once('=').expect("checked");
                                let name = name.trim();
                                if name.is_empty()
                                    || !name.chars().all(|c| c.is_alphanumeric() || c == '_')
                                {
                                    return Err(RenderError::Unsupported(format!(
                                        "{{% set {name} %}}"
                                    )));
                                }
                                let expr = parse_expr(value)
                                    .map_err(|_| RenderError::Unsupported(value.trim().into()))?;
                                let value = self.eval(&expr)?;
                                self.locals.insert(name.to_string(), value);
                            }
                        }
                        // A snapshot file's block wrapper: the body is the
                        // snapshot's select.
                        "snapshot" | "endsnapshot" => {}
                        other => {
                            return Err(RenderError::Unsupported(format!("{{% {other} %}}")));
                        }
                    }
                }
            }
        }
        if active(&stack) {
            let text = &src[pos..];
            out.push_str(if trim_next { text.trim_start() } else { text });
        }
        if !stack.is_empty() {
            return Err(RenderError::Syntax("missing endif".into()));
        }
        Ok(out)
    }

    fn condition(&mut self, src: &str) -> Result<bool, RenderError> {
        let expr = parse_expr(src).map_err(|_| RenderError::Unsupported(src.trim().into()))?;
        Ok(self.eval(&expr)?.truthy())
    }

    fn string_arg(&mut self, expr: &Expr) -> Result<String, RenderError> {
        Ok(self.eval(expr)?.to_text())
    }

    fn eval(&mut self, expr: &Expr) -> Result<Value, RenderError> {
        match expr {
            Expr::Str(s) => Ok(Value::Str(s.clone())),
            Expr::Num(n) => Ok(Value::Num(n.clone())),
            Expr::Bool(b) => Ok(Value::Bool(*b)),
            Expr::None => Ok(Value::None),
            Expr::List(items) => Ok(Value::List(
                items
                    .iter()
                    .map(|i| self.eval(i))
                    .collect::<Result<_, _>>()?,
            )),
            Expr::Dict(entries) => {
                let mut out = Vec::new();
                for (k, v) in entries {
                    let key = self.string_arg(k)?;
                    out.push((key, self.eval(v)?));
                }
                Ok(Value::Dict(out))
            }
            Expr::Concat(parts) => {
                let mut text = String::new();
                for part in parts {
                    text.push_str(&self.eval(part)?.to_text());
                }
                Ok(Value::Str(text))
            }
            Expr::Not(inner) => Ok(Value::Bool(!self.eval(inner)?.truthy())),
            Expr::And(a, b) => {
                let left = self.eval(a)?;
                if !left.truthy() {
                    return Ok(left);
                }
                self.eval(b)
            }
            Expr::Or(a, b) => {
                let left = self.eval(a)?;
                if left.truthy() {
                    return Ok(left);
                }
                self.eval(b)
            }
            Expr::Compare { left, equal, right } => {
                let l = self.eval(left)?;
                let r = self.eval(right)?;
                let same = match (&l, &r) {
                    (Value::None, Value::None) => true,
                    (Value::None, _) | (_, Value::None) => false,
                    _ => l.to_text() == r.to_text(),
                };
                Ok(Value::Bool(same == *equal))
            }
            Expr::Name(name) => self.name(name),
            Expr::Attr(base, attr) => {
                let value = self.eval(base)?;
                self.attribute(&value, attr)
                    .ok_or_else(|| RenderError::Unsupported(dotted(expr)))
            }
            Expr::Call { func, args, .. } => match func.as_ref() {
                Expr::Name(name) => self.call(name, args),
                _ => Err(RenderError::Unsupported(format!("{}()", dotted(func)))),
            },
        }
    }

    fn name(&self, name: &str) -> Result<Value, RenderError> {
        if let Some(value) = self.locals.get(name) {
            return Ok(value.clone());
        }
        match name {
            "this" => self
                .ctx
                .this
                .clone()
                .map(Value::Relation)
                .ok_or_else(|| RenderError::Unsupported("this".into())),
            "target" => Ok(Value::Target),
            other => Err(RenderError::Unsupported(other.into())),
        }
    }

    fn attribute(&self, value: &Value, attr: &str) -> Option<Value> {
        let text = |v: &Option<String>| v.clone().map_or(Value::None, Value::Str);
        match value {
            Value::Target => {
                let target = &self.ctx.target;
                Some(match attr {
                    "name" => text(&target.name),
                    "schema" | "dataset" => text(&target.schema),
                    "database" | "dbname" | "project" => text(&target.database),
                    "type" => text(&target.adapter),
                    "profile_name" => text(&target.profile_name),
                    _ => return None,
                })
            }
            Value::Relation(relation) => Some(match attr {
                "identifier" | "name" | "table" => Value::Str(relation.identifier.clone()),
                "schema" => text(&relation.schema),
                "database" => text(&relation.database),
                _ => return None,
            }),
            Value::Dict(entries) => entries
                .iter()
                .find(|(k, _)| k == attr)
                .map(|(_, v)| v.clone()),
            _ => None,
        }
    }

    fn call(&mut self, name: &str, args: &[Expr]) -> Result<Value, RenderError> {
        match name {
            "ref" => {
                let mut strings = Vec::new();
                for arg in args {
                    strings.push(self.string_arg(arg)?);
                }
                let (package, model) = match strings.as_slice() {
                    [model] => (None, model.clone()),
                    [package, model] => (Some(package.clone()), model.clone()),
                    _ => return Err(RenderError::Unsupported("ref()".into())),
                };
                let project = self
                    .ctx
                    .project
                    .ok_or_else(|| RenderError::Unsupported("ref()".into()))?;
                let node = project
                    .find_ref(package.as_deref(), &model)
                    .ok_or_else(|| RenderError::UnknownRef(model.clone()))?;
                if node.materialized.as_deref() == Some("ephemeral") {
                    return Err(RenderError::EphemeralRef(model));
                }
                Ok(Value::Relation(node.relation.clone()))
            }
            "source" => {
                let [source, table] = args else {
                    return Err(RenderError::Unsupported("source()".into()));
                };
                let source = self.string_arg(source)?;
                let table = self.string_arg(table)?;
                let project = self
                    .ctx
                    .project
                    .ok_or_else(|| RenderError::Unsupported("source()".into()))?;
                project
                    .find_source(&source, &table)
                    .map(|s| Value::Relation(s.relation.clone()))
                    .ok_or(RenderError::UnknownSource(source, table))
            }
            "var" => {
                let Some(first) = args.first() else {
                    return Err(RenderError::Unsupported("var()".into()));
                };
                let key = self.string_arg(first)?;
                if let Some(value) = self.ctx.vars.and_then(|vars| vars.get(&key)) {
                    return Ok(value.clone());
                }
                match args.get(1) {
                    Some(default) => self.eval(default),
                    None => Err(RenderError::MissingVar(key)),
                }
            }
            "env_var" => {
                let Some(first) = args.first() else {
                    return Err(RenderError::Unsupported("env_var()".into()));
                };
                let key = self.string_arg(first)?;
                if let Some(value) = self.ctx.env_var(&key) {
                    return Ok(Value::Str(value));
                }
                match args.get(1) {
                    Some(default) => self.eval(default),
                    None => Err(RenderError::MissingEnvVar(key)),
                }
            }
            // Model configuration only steers where dbt builds the model;
            // the project loader already read it. It renders to nothing.
            "config" => Ok(Value::Str(String::new())),
            // A direct run of the compiled model behaves like a full
            // refresh, so incremental-only filters are left out.
            "is_incremental" => Ok(Value::Bool(false)),
            other => Err(RenderError::Unsupported(format!("{other}()"))),
        }
    }
}

fn dotted(expr: &Expr) -> String {
    match expr {
        Expr::Name(name) => name.clone(),
        Expr::Attr(base, attr) => format!("{}.{attr}", dotted(base)),
        Expr::Call { func, .. } => format!("{}()", dotted(func)),
        _ => "expression".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx_without_project() -> RenderContext<'static> {
        RenderContext {
            project: None,
            this: Some(Relation {
                database: None,
                schema: Some("analytics".into()),
                identifier: "orders".into(),
                rendered: None,
            }),
            target: DbtTarget {
                name: Some("dev".into()),
                schema: Some("analytics".into()),
                ..DbtTarget::default()
            },
            vars: None,
            env: None,
        }
    }

    #[test]
    fn renders_this_target_and_comments() {
        let ctx = ctx_without_project();
        let out = render(
            "{# header #}select * from {{ this }} where s = '{{ target.schema }}'",
            &ctx,
        )
        .unwrap();
        assert_eq!(out, "select * from analytics.orders where s = 'analytics'");
    }

    #[test]
    fn if_else_branches_and_incremental_is_false() {
        let ctx = ctx_without_project();
        let src = "select 1\n{% if is_incremental() %}where x > 0{% elif target.name == 'dev' %}limit 10{% else %}limit 1{% endif %}";
        assert_eq!(render(src, &ctx).unwrap(), "select 1\nlimit 10");
        let nested = "{% if false %}{% if true %}a{% else %}b{% endif %}{% else %}c{% endif %}";
        assert_eq!(render(nested, &ctx).unwrap(), "c");
    }

    #[test]
    fn whitespace_control_trims_adjacent_text() {
        let ctx = ctx_without_project();
        assert_eq!(render("a   {{- 'b' -}}   c", &ctx).unwrap(), "abc");
        assert_eq!(
            render("select\n{%- if true %}\n  1\n{%- endif %}", &ctx).unwrap(),
            "select\n  1"
        );
    }

    #[test]
    fn set_assigns_locals() {
        let ctx = ctx_without_project();
        assert_eq!(
            render(
                "{% set cutoff = '2024-01-01' %}where d > '{{ cutoff }}'",
                &ctx
            )
            .unwrap(),
            "where d > '2024-01-01'"
        );
    }

    #[test]
    fn var_and_env_var_use_defaults() {
        let env = BTreeMap::from([("DBT_USER".to_string(), "matt".to_string())]);
        let vars = BTreeMap::from([("limit".to_string(), Value::Num("5".into()))]);
        let mut ctx = ctx_without_project();
        ctx.env = Some(&env);
        ctx.vars = Some(&vars);
        assert_eq!(
            render(
                "{{ var('limit') }} {{ var('other', 'x') }} {{ env_var('DBT_USER') }} {{ env_var('NOPE', 'd') }}",
                &ctx
            )
            .unwrap(),
            "5 x matt d"
        );
        assert_eq!(
            render("{{ var('missing') }}", &ctx),
            Err(RenderError::MissingVar("missing".into()))
        );
        assert_eq!(
            render("{{ env_var('NOPE') }}", &ctx),
            Err(RenderError::MissingEnvVar("NOPE".into()))
        );
    }

    #[test]
    fn config_renders_to_nothing() {
        let ctx = ctx_without_project();
        assert_eq!(
            render("{{ config(materialized='table') }}\nselect 1", &ctx).unwrap(),
            "\nselect 1"
        );
    }

    #[test]
    fn macros_loops_filters_and_adapter_are_unsupported() {
        let ctx = ctx_without_project();
        assert_eq!(
            render("{{ dbt_utils.star(from=ref('a')) }}", &ctx),
            Err(RenderError::Unsupported("dbt_utils.star()".into()))
        );
        assert_eq!(
            render("{% for c in cols %}{{ c }}{% endfor %}", &ctx),
            Err(RenderError::Unsupported("{% for %}".into()))
        );
        assert!(matches!(
            render("{{ 'a' | upper }}", &ctx),
            Err(RenderError::Unsupported(_))
        ));
        assert_eq!(
            render("{{ adapter.quote('x') }}", &ctx),
            Err(RenderError::Unsupported("adapter.quote()".into()))
        );
        assert_eq!(
            render("{% macro m() %}{% endmacro %}", &ctx),
            Err(RenderError::Unsupported("{% macro %}".into()))
        );
        assert_eq!(
            render("{% set x %}a{% endset %}", &ctx),
            Err(RenderError::Unsupported("{% set %}".into()))
        );
    }

    #[test]
    fn unbalanced_blocks_are_syntax_errors() {
        let ctx = ctx_without_project();
        assert!(matches!(
            render("{% if true %}a", &ctx),
            Err(RenderError::Syntax(_))
        ));
        assert!(matches!(
            render("{% endif %}", &ctx),
            Err(RenderError::Syntax(_))
        ));
        assert!(matches!(
            render("{{ this", &ctx),
            Err(RenderError::Syntax(_))
        ));
    }

    #[test]
    fn ref_without_a_project_is_unsupported() {
        let ctx = ctx_without_project();
        assert!(matches!(
            render("{{ ref('a') }}", &ctx),
            Err(RenderError::Unsupported(_))
        ));
    }
}
