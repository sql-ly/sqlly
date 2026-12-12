//! KQL completion: the items for the caret's slot ([`super::analysis`]),
//! ranked by context, type fit, how well the typed prefix matches (prefix,
//! word start, camel-hump or underscore initials such as `tg` for
//! `TimeGenerated`), and what the user accepted before.

use std::collections::HashSet;

use super::analysis::{
    ColumnOrigin, CursorContext, ExprSlot, LetBinding, Scope, ScopeColumn, Slot, ValueSlot,
    cursor_context,
};
use super::schema::{KqlEntityKind, KqlSchema, KqlType};
use super::values::{
    KqlValueCatalog, KqlValueRequest, SampleSource, build_value_request, template_items,
    value_items,
};
use super::vocabulary::{AGGREGATION_CATEGORY, KeywordDoc, SOURCE_KEYWORDS, vocabulary};
use crate::intellisense::{
    AcceptHistory, CompletionItem, CompletionKind, CompletionSource, MatchTier, object_match_tier,
};

/// The vocabulary category of functions valid only on a serialized row set.
const WINDOW_CATEGORY: &str = "Window";

/// Most items one popup carries.
pub const MAX_ITEMS: usize = 300;

/// What completion needs besides the text.
#[derive(Debug, Clone, Copy)]
pub struct KqlCompletionOptions<'a> {
    pub schema: &'a KqlSchema,
    /// What the user accepted before (recently used names rank first).
    pub history: Option<&'a AcceptHistory>,
    /// Sampled values the app already fetched.
    pub values: Option<&'a KqlValueCatalog>,
    /// Whether a value position may ask the app to sample the table. Off for
    /// a disconnected tab; the app also refuses while a request is in flight.
    pub allow_value_requests: bool,
}

impl<'a> KqlCompletionOptions<'a> {
    pub fn new(schema: &'a KqlSchema) -> Self {
        Self {
            schema,
            history: None,
            values: None,
            allow_value_requests: true,
        }
    }
}

/// The popup's items, where they replace from, and a value request when the
/// caret sits in a value position whose values are not sampled yet.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct KqlCompletion {
    pub items: Vec<CompletionItem>,
    pub replace_start: usize,
    /// Why the list is what it is (for the feedback report).
    pub reason: String,
    pub stage_index: usize,
    /// Lower-cased operator of the caret's stage ("" for the source).
    pub operator: String,
    /// False when the columns offered are a best guess (an operator the
    /// engine does not model came earlier).
    pub exact_scope: bool,
    pub value_request: Option<KqlValueRequest>,
    /// True when the items include sampled values.
    pub values_sampled: bool,
}

/// Words that must be bracket-quoted when used as a column or table name.
const RESERVED: &[&str] = &[
    "and",
    "or",
    "not",
    "by",
    "on",
    "with",
    "where",
    "project",
    "extend",
    "summarize",
    "let",
    "in",
    "has",
    "contains",
    "between",
    "true",
    "false",
    "asc",
    "desc",
    "of",
    "to",
    "from",
    "step",
    "kind",
    "typeof",
    "join",
    "union",
    "take",
    "limit",
    "sort",
    "order",
    "top",
    "as",
    "set",
    "null",
    "print",
    "range",
    "render",
    "count",
    "distinct",
    "evaluate",
    "parse",
    "dynamic",
    "datetime",
    "timespan",
    "bool",
    "int",
    "long",
    "real",
    "string",
    "decimal",
    "guid",
];

/// `name` as KQL needs it written: bare when it is a plain identifier, else
/// `['name']` with quotes and backslashes escaped.
pub fn quote_name(name: &str) -> String {
    let plain = name
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !RESERVED.contains(&name.to_ascii_lowercase().as_str());
    if plain {
        // The shared quoter knows the operator words this list does not.
        sqlly_lang::kql::json_path::quote_identifier(name).into_owned()
    } else {
        format!("[{}]", sqlly_lang::kql::json_path::string_literal(name))
    }
}

fn tier_bonus(tier: MatchTier) -> i32 {
    match tier {
        MatchTier::Exact => 60,
        MatchTier::Prefix => 50,
        MatchTier::WordPrefix => 35,
        MatchTier::Abbreviation => 30,
        MatchTier::Substring => 20,
        MatchTier::Fuzzy => 5,
    }
}

/// How often an operator is reached for; ties the popup order to habit.
fn operator_weight(name: &str) -> i32 {
    match name {
        "where" => 30,
        "project" | "extend" | "summarize" => 25,
        "take" => 20,
        "join" | "sort" | "top" | "order" => 15,
        "distinct" | "count" | "render" | "project-away" => 10,
        "mv-expand" | "parse" | "union" | "lookup" | "make-series" | "limit" | "project-rename" => {
            8
        }
        _ => 0,
    }
}

/// How often a function is reached for, so `count` leads `any` and `ago`
/// leads `acos` when nothing is typed yet.
fn function_weight(name: &str) -> i32 {
    match name {
        "count" => 14,
        "dcount" | "sum" | "avg" | "ago" | "bin" | "tostring" | "isnotempty" => 12,
        "min" | "max" | "arg_max" | "make_list" | "make_set" | "countif" | "percentile" | "now"
        | "strlen" | "iff" | "isempty" | "tolower" | "startofday" | "todatetime" | "toint"
        | "tolong" | "parse_json" | "strcat" | "extract" | "round" | "format_datetime"
        | "datetime_diff" => 8,
        "any" | "iif" | "todouble" | "toboolean" => -10,
        _ => 0,
    }
}

struct Builder<'a> {
    prefix: String,
    replace_start: usize,
    cursor: usize,
    history: Option<&'a AcceptHistory>,
    items: Vec<CompletionItem>,
    seen: HashSet<(String, u8)>,
    /// Items matched only mid-word (a plain substring): dropped when
    /// any other item matched the typed prefix (start, word start, initials
    /// or a loose fuzzy run such as `se` for `StormEvents`), so `Ev` lists the
    /// `Event…` columns, not `prev` or `array_reverse`.
    weak: HashSet<(String, u8)>,
    /// Whether any item matched at a word start (prefix, word prefix or
    /// initials).
    strong: bool,
}

impl Builder<'_> {
    #[allow(clippy::too_many_arguments)]
    fn push(
        &mut self,
        label: &str,
        insert: String,
        kind: CompletionKind,
        source: CompletionSource,
        base: i32,
        detail: String,
    ) {
        // Matched once per item: the tier gives both the score and whether
        // the match is a weak (mid-word) one.
        let tier = if self.prefix.is_empty() {
            None
        } else {
            match object_match_tier(&self.prefix, label) {
                Some(tier) => Some(tier),
                None => return,
            }
        };
        let bonus = tier.map_or(0, tier_bonus);
        if !self.seen.insert((label.to_string(), kind as u8)) {
            return;
        }
        match tier {
            Some(MatchTier::Substring) => {
                self.weak.insert((label.to_string(), kind as u8));
            }
            Some(_) => self.strong = true,
            None => {}
        }
        let recent = self.history.map_or(0, |h| h.boost(label));
        self.items.push(CompletionItem {
            label: label.to_string(),
            insert_text: insert,
            kind,
            source,
            score: base + bonus + recent,
            detail,
            replace_span: Some((self.replace_start, self.cursor)),
        });
    }

    /// Whether `label` can be listed for what is typed. The loops over the
    /// whole function list and schema ask this before they format an item's
    /// insert text and detail, so only the matches pay for those strings.
    fn accepts(&self, label: &str) -> bool {
        self.prefix.is_empty() || object_match_tier(&self.prefix, label).is_some()
    }

    fn keyword(&mut self, word: &str, base: i32, detail: &str) {
        let insert = if word.ends_with('=') || word.ends_with('(') {
            word.to_string()
        } else {
            format!("{word} ")
        };
        self.push(
            word,
            insert,
            CompletionKind::Keyword,
            CompletionSource::Keyword,
            base,
            detail.to_string(),
        );
    }

    fn choices(&mut self, list: &[KeywordDoc]) {
        for (i, k) in list.iter().enumerate() {
            self.push(
                k.name,
                k.name.to_string(),
                CompletionKind::Keyword,
                CompletionSource::Builtin,
                100 - i as i32,
                k.doc.to_string(),
            );
        }
    }

    fn column(&mut self, col: &ScopeColumn, base: i32, exact: bool) {
        if !self.accepts(&col.name) {
            return;
        }
        let mut detail = col.ty.name().to_string();
        match &col.origin {
            ColumnOrigin::Table { table, .. } => {
                if !detail.is_empty() {
                    detail.push_str(" · ");
                }
                detail.push_str(table);
            }
            ColumnOrigin::Stage { index, operator } => {
                if !detail.is_empty() {
                    detail.push_str(" · ");
                }
                detail.push_str(&format!("{operator} (stage {})", index + 1));
            }
        }
        let mut base = base;
        if !exact {
            detail.push_str(" · inferred");
            base -= 5;
        }
        self.push(
            &col.name,
            quote_name(&col.name),
            CompletionKind::Column,
            CompletionSource::Inferred,
            base,
            detail,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn functions(
        &mut self,
        scalars: bool,
        aggregates: bool,
        scalar_base: i32,
        aggregate_base: i32,
        expect: Option<KqlType>,
        strict: bool,
        serialized: bool,
    ) {
        for f in &vocabulary().functions {
            let aggregate = f.category == AGGREGATION_CATEGORY;
            if (aggregate && !aggregates) || (!aggregate && !scalars) {
                continue;
            }
            // `prev()`, `row_number()` and the other window functions need a
            // serialized row set; elsewhere they are a run-time error.
            if (f.category == WINDOW_CATEGORY && !serialized) || !self.accepts(&f.name) {
                continue;
            }
            let mut base = function_weight(&f.name)
                + if aggregate {
                    aggregate_base
                } else {
                    scalar_base
                };
            if let Some(want) = expect {
                let returns = KqlType::parse(&f.signatures[0].returns);
                if returns != KqlType::Unknown {
                    let fits = returns == want || (returns.is_numeric() && want.is_numeric());
                    if strict && !fits {
                        continue;
                    }
                    base += if fits { 15 } else { -15 };
                }
            }
            let niladic = f.signatures.iter().all(|s| s.params.is_empty());
            let insert = if niladic {
                format!("{}()", f.name)
            } else {
                format!("{}(", f.name)
            };
            let (label, _) = f.label(0);
            let detail = format!("{label} → {}", f.signatures[0].returns);
            self.push(
                &f.name,
                insert,
                CompletionKind::Function,
                CompletionSource::Builtin,
                base,
                detail,
            );
        }
    }

    fn tables(&mut self, schema: &KqlSchema, lets: &[(String, LetBinding)], base: i32) {
        for t in &schema.tables {
            if !self.accepts(&t.name) {
                continue;
            }
            let (kind, detail) = match t.kind {
                KqlEntityKind::Function => (
                    CompletionKind::Function,
                    format!("function{}", t.parameters.as_deref().unwrap_or("()")),
                ),
                other => (CompletionKind::Table, other.label().to_string()),
            };
            let insert = match (t.kind, t.parameters.as_deref()) {
                (KqlEntityKind::Function, Some(p)) if p != "()" => {
                    format!("{}(", quote_name(&t.name))
                }
                (KqlEntityKind::Function, _) => format!("{}()", quote_name(&t.name)),
                _ => quote_name(&t.name),
            };
            self.push(
                &t.name,
                insert,
                kind,
                CompletionSource::LiveMetadata,
                base,
                detail,
            );
        }
        for (name, binding) in lets {
            if matches!(binding, LetBinding::Tabular(_) | LetBinding::Function) {
                self.push(
                    name,
                    quote_name(name),
                    CompletionKind::Table,
                    CompletionSource::Inferred,
                    base + 5,
                    "let".to_string(),
                );
            }
        }
    }

    fn scalar_lets(&mut self, lets: &[(String, LetBinding)], base: i32) {
        for (name, binding) in lets {
            if let LetBinding::Scalar(ty) = binding {
                let detail = if ty.name().is_empty() {
                    "let".to_string()
                } else {
                    format!("let · {}", ty.name())
                };
                self.push(
                    name,
                    quote_name(name),
                    CompletionKind::Parameter,
                    CompletionSource::Inferred,
                    base,
                    detail,
                );
            }
        }
    }
}

/// Completion at `cursor` in `text`.
pub fn complete(text: &str, cursor: usize, options: KqlCompletionOptions<'_>) -> KqlCompletion {
    // `cursor_context` normalizes the text itself (once).
    let ctx = cursor_context(text, cursor, options.schema);
    complete_in_context(&ctx, cursor.min(text.len()), options)
}

/// Completion for an already-analysed caret context.
pub fn complete_in_context(
    ctx: &CursorContext,
    cursor: usize,
    options: KqlCompletionOptions<'_>,
) -> KqlCompletion {
    let mut b = Builder {
        prefix: ctx.prefix.clone(),
        replace_start: ctx.replace_start,
        cursor,
        history: options.history,
        items: Vec::new(),
        seen: HashSet::new(),
        weak: HashSet::new(),
        strong: false,
    };
    let mut out = KqlCompletion {
        stage_index: ctx.stage_index,
        operator: ctx.operator.clone(),
        exact_scope: ctx.input.exact,
        ..KqlCompletion::default()
    };
    let schema = options.schema;
    let reason;
    match &ctx.slot {
        Slot::Nothing => reason = "nothing to complete here".to_string(),
        Slot::Source => {
            b.tables(schema, &ctx.lets, 100);
            for (i, k) in SOURCE_KEYWORDS.iter().enumerate() {
                let insert = match k.name {
                    "cluster" | "database" => format!("{}('", k.name),
                    _ => format!("{} ", k.name),
                };
                b.push(
                    k.name,
                    insert,
                    CompletionKind::Keyword,
                    CompletionSource::Keyword,
                    60 - i as i32,
                    k.doc.to_string(),
                );
            }
            reason = format!(
                "source of a tabular expression: {} tables",
                schema.tables.len()
            );
        }
        Slot::Operator => {
            for op in &vocabulary().operators {
                b.push(
                    &op.name,
                    format!("{} ", op.name),
                    CompletionKind::Keyword,
                    CompletionSource::Builtin,
                    100 + operator_weight(&op.name),
                    op.summary.clone(),
                );
            }
            // Templates follow the plain operator names, never ahead of one.
            for op in &vocabulary().operators {
                if op.snippet.is_empty() {
                    continue;
                }
                let label = snippet_label(&op.snippet);
                if !b.accepts(&op.name) {
                    continue;
                }
                let saved = std::mem::take(&mut b.prefix);
                b.push(
                    &label,
                    op.snippet.clone(),
                    CompletionKind::Snippet,
                    CompletionSource::Snippet,
                    40,
                    op.syntax.clone(),
                );
                b.prefix = saved;
            }
            reason = format!("operator after a pipe (stage {})", ctx.stage_index + 1);
        }
        Slot::Tables => {
            b.tables(schema, &[], 100);
            reason = "table of another database".to_string();
        }
        Slot::Choice(list) => {
            b.choices(list);
            reason = format!("fixed words of `{}`", ctx.operator);
        }
        Slot::JoinSide { right } => {
            let scope = if *right {
                ctx.right.as_ref().unwrap_or(&ctx.input)
            } else {
                &ctx.input
            };
            for c in scope.columns.iter() {
                b.column(c, 100, scope.exact);
            }
            reason = format!(
                "columns of the join's {} side",
                if *right { "right" } else { "left" }
            );
        }
        Slot::DynamicPath { column, parent } => {
            if let ColumnOrigin::Table {
                table,
                column: name,
            } = &column.origin
                && let Some(paths) = schema.dynamic_paths_for(table, name)
            {
                for (key, ty) in paths.children(parent) {
                    let insert = quote_name(&key);
                    b.push(
                        &key,
                        insert,
                        CompletionKind::Column,
                        CompletionSource::LiveMetadata,
                        100,
                        format!(
                            "{} · sampled path",
                            if ty.name().is_empty() {
                                "dynamic"
                            } else {
                                ty.name()
                            }
                        ),
                    );
                }
            }
            reason = format!("path inside dynamic column {}", column.name);
        }
        Slot::Expression(slot) => {
            expression_items(&mut b, ctx, slot, schema);
            reason = format!(
                "expression in `{}` (stage {}){}",
                if ctx.operator.is_empty() {
                    "source"
                } else {
                    &ctx.operator
                },
                ctx.stage_index + 1,
                if slot.after_operand {
                    " after an operand"
                } else {
                    ""
                }
            );
        }
        Slot::Value(slot) => {
            let (r, request, sampled) = value_completion(&mut b, ctx, slot, options, cursor);
            reason = r;
            out.value_request = request;
            out.values_sampled = sampled;
        }
    }
    let mut items = b.items;
    if b.strong {
        items.retain(|i| !b.weak.contains(&(i.label.clone(), i.kind as u8)));
    }
    // Best score first, ties by name ignoring case. The key is built once
    // per item: every table ties on its base score, so a comparator that
    // lower-cased both labels would allocate on nearly every comparison.
    items.sort_by_cached_key(|i| (std::cmp::Reverse(i.score), i.label.to_lowercase()));
    items.truncate(MAX_ITEMS);
    out.items = items;
    out.replace_start = ctx.replace_start;
    out.reason = reason;
    out
}

fn snippet_label(snippet: &str) -> String {
    // `${1:Column}` → `Column`
    let mut out = String::new();
    let mut rest = snippet;
    while let Some(at) = rest.find("${") {
        out.push_str(&rest[..at]);
        let tail = &rest[at + 2..];
        let Some(close) = tail.find('}') else { break };
        let inner = &tail[..close];
        out.push_str(inner.split_once(':').map_or(inner, |(_, v)| v));
        rest = &tail[close + 1..];
    }
    out.push_str(rest);
    out
}

fn expression_items(b: &mut Builder<'_>, ctx: &CursorContext, slot: &ExprSlot, schema: &KqlSchema) {
    if slot.after_operand {
        for (i, k) in slot.keywords.iter().enumerate() {
            b.keyword(k, 110 - i as i32, "");
        }
        return;
    }
    for (i, k) in slot.keywords.iter().enumerate() {
        b.keyword(k, 60 - i as i32, "");
    }
    if slot.tables {
        b.tables(schema, &ctx.lets, 100);
    }
    if slot.columns {
        // A join's `on`: keys present on both sides first.
        let both: HashSet<&str> = ctx
            .right
            .as_ref()
            .map(|r| r.columns.iter().map(|c| c.name.as_str()).collect())
            .unwrap_or_default();
        let exact = ctx.input.exact;
        for c in ctx.input.columns.iter() {
            if slot.strict
                && let Some(want) = slot.expect
                && c.ty != KqlType::Unknown
                && !(c.ty == want || (want.is_numeric() && c.ty.is_numeric()))
            {
                continue;
            }
            let mut base = 100;
            if let Some(want) = slot.expect.or(slot.prefer)
                && c.ty != KqlType::Unknown
            {
                base += if c.ty == want || (want.is_numeric() && c.ty.is_numeric()) {
                    20
                } else {
                    -10
                };
            }
            if both.contains(c.name.as_str()) {
                base += 15;
            }
            if slot.prefer_aggregates {
                base -= 40;
            }
            b.column(c, base, exact);
        }
        b.scalar_lets(&ctx.lets, 90);
    }
    if slot.scalars || slot.aggregates {
        let scalar_base = if slot.prefer_aggregates { 50 } else { 70 };
        b.functions(
            slot.scalars,
            slot.aggregates,
            scalar_base,
            105,
            slot.expect,
            slot.strict,
            ctx.serialized,
        );
    }
}

fn value_completion(
    b: &mut Builder<'_>,
    ctx: &CursorContext,
    slot: &ValueSlot,
    options: KqlCompletionOptions<'_>,
    cursor: usize,
) -> (String, Option<KqlValueRequest>, bool) {
    // Values replace from the opening quote, not just the typed word.
    b.replace_start = slot.replace_start;
    let source = sample_source(ctx, &slot.column);
    let request = source.as_ref().and_then(|s| build_value_request(slot, s));
    let mut sampled = false;
    let mut pending = None;
    if let Some(req) = &request {
        let cached = options.values.and_then(|c| c.get(&req.key)).or_else(|| {
            // A set fetched without a partial covers any partial when it was not cut short.
            let unfiltered = build_value_request(
                &ValueSlot {
                    partial: String::new(),
                    ..slot.clone()
                },
                source.as_ref()?,
            )?;
            let set = options.values?.get(&unfiltered.key)?;
            (set.values.len() < super::values::TOP_VALUES).then_some(set)
        });
        match cached {
            Some(values) => {
                let items = value_items(slot, &values, cursor);
                sampled = !items.is_empty();
                b.items.extend(items);
            }
            None if options.allow_value_requests => pending = Some(req.clone()),
            None => {}
        }
    }
    let saved = std::mem::take(&mut b.prefix);
    for item in template_items(slot, cursor) {
        b.items.push(item);
    }
    b.prefix = saved;
    if slot.quote.is_none() && !slot.list {
        // Comparing with another column of the same type is fine too.
        b.replace_start = ctx.replace_start;
        for c in ctx
            .input
            .columns
            .iter()
            .filter(|c| c.name != slot.column.name)
        {
            if c.ty == slot.column.ty || c.ty == KqlType::Unknown {
                b.column(c, 60, ctx.input.exact);
            }
        }
    }
    let reason = format!(
        "value for {} {}{}",
        slot.column.name,
        slot.operator,
        match (&request, sampled) {
            (_, true) => " (sampled values)",
            (Some(_), false) => " (values not sampled yet)",
            (None, _) => " (column is computed; no sampling)",
        }
    );
    (reason, pending, sampled)
}

fn sample_source(ctx: &CursorContext, column: &ScopeColumn) -> Option<SampleSource> {
    let ColumnOrigin::Table { table, .. } = &column.origin else {
        return None;
    };
    let input: &Scope = &ctx.input;
    if input.source_table.as_deref() == Some(table.as_str())
        && let Some(expr) = &input.source_expr
    {
        return Some(SampleSource {
            source_expr: expr.clone(),
            table: table.clone(),
            time_filters: ctx.time_filters.clone(),
        });
    }
    Some(SampleSource {
        source_expr: quote_name(table),
        table: table.clone(),
        time_filters: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_quoted_only_when_needed() {
        assert_eq!(quote_name("State"), "State");
        assert_eq!(quote_name("_x1"), "_x1");
        assert_eq!(quote_name("Event Type"), "['Event Type']");
        assert_eq!(quote_name("1st"), "['1st']");
        assert_eq!(quote_name("by"), "['by']");
        assert_eq!(quote_name("a-b"), "['a-b']");
        assert_eq!(quote_name("it's"), "['it\\'s']");
    }

    #[test]
    fn snippet_labels_drop_placeholders() {
        assert_eq!(
            snippet_label("summarize ${1:count()} by ${2:Column}"),
            "summarize count() by Column"
        );
        assert_eq!(snippet_label("take ${1:10}"), "take 10");
    }
}
