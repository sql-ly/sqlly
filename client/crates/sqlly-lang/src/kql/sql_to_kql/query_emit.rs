//! Query planning and emission: joins, filter, aggregation, projection,
//! ordering and limits become the KQL pipeline and its clause mappings.

use super::ast::*;
use super::expr_emit::*;
use super::types::{Caveat, CaveatKind, Mapping, MappingKind, Span, UnsupportedKind};
use crate::kql::json_path::quote_identifier;

pub(super) struct Builder {
    pub(super) out: String,
    pub(super) mappings: Vec<Mapping>,
}

impl Builder {
    pub(super) fn stage(&mut self, kind: MappingKind, sql: Span, text: &str) {
        if !self.out.is_empty() {
            self.out.push_str("\n| ");
        }
        let start = self.out.len();
        self.out.push_str(text);
        self.mappings.push(Mapping {
            sql_range: sql,
            kql_range: Span::new(start, self.out.len()),
            kind,
        });
    }

    /// Point a second clause at the stage just emitted (`ORDER BY` and
    /// `TOP` both become one `top N by …`).
    fn also_maps(&mut self, kind: MappingKind, sql: Span) {
        if let Some(last) = self.mappings.last().copied() {
            self.mappings.push(Mapping {
                sql_range: sql,
                kql_range: last.kql_range,
                kind,
            });
        }
    }
}

pub(super) fn translate_query(q: &Query) -> TResult<(String, Vec<Mapping>, Vec<Caveat>)> {
    let mut tx = Tx::for_query(q);
    for t in std::iter::once(&q.from).chain(q.joins.iter().map(|j| &j.table)) {
        if t.database_dropped {
            tx.caveat(CaveatKind::DatabaseQualifierDropped, t.span);
        } else if t.qualifier_dropped {
            tx.caveat(CaveatKind::SchemaQualifierDropped, t.span);
        }
    }
    plan_join_renames(&mut tx, q)?;

    let mut b = Builder {
        out: String::new(),
        mappings: Vec::new(),
    };
    b.stage(
        MappingKind::Source,
        q.from.span,
        &quote_identifier(&q.from.name),
    );
    emit_joins(&mut tx, &mut b, q)?;

    if let Some((w, span)) = &q.where_ {
        if contains_aggregate(w) {
            return unsupported(UnsupportedKind::Syntax, w.span);
        }
        let text = tx.expr(strip_parens(w), false)?;
        b.stage(MappingKind::Filter, *span, &format!("where {text}"));
    }

    let shape = select_shape(&mut tx, q)?;
    let (mut out_items, order) = if shape.agg_mode {
        let (items, agg) = plan_aggregate(&mut tx, q)?;
        b.stage(MappingKind::Aggregate, agg.span, &agg.text);
        if let Some((h, hs)) = agg.having {
            b.stage(MappingKind::Having, hs, &format!("where {h}"));
        }
        (items, agg.order)
    } else {
        let items = plan_rows(&mut tx, q)?;
        let order = order_terms(&mut tx, q, &items, false)?;
        (items, order)
    };
    dedupe_output_names(&mut tx, q, &mut out_items);
    emit_order_projection_limit(&mut tx, &mut b, q, shape, &out_items, order)?;
    Ok((b.out, b.mappings, tx.caveats))
}

/// Every expression in the query, for column collection.
fn query_exprs(q: &Query) -> Vec<&Expr> {
    let mut all: Vec<&Expr> = Vec::new();
    for it in &q.items {
        if let Item::Expr { e, .. } = it {
            all.push(e);
        }
    }
    all.extend(q.joins.iter().map(|j| &j.on));
    all.extend(q.where_.iter().map(|(e, _)| e));
    all.extend(q.group_by.iter().flat_map(|(l, _)| l.iter()));
    all.extend(q.having.iter().map(|(e, _)| e));
    all.extend(q.order_by.iter().flat_map(|(l, _)| l.iter().map(|t| &t.e)));
    all
}

/// Rename every referenced right-side join column so KQL's automatic
/// `col1` suffixing can never make a reference point at the wrong side.
fn plan_join_renames(tx: &mut Tx, q: &Query) -> TResult<()> {
    if q.joins.is_empty() {
        return Ok(());
    }
    let mut refs: Vec<(usize, String, Span)> = Vec::new();
    let mut err = None;
    for e in query_exprs(q) {
        visit(e, &mut |x| {
            if let ExprKind::Column {
                qual: Some(qual),
                name,
            } = &x.kind
            {
                match tx.resolve(qual) {
                    Some(i) => refs.push((i, name.clone(), x.span)),
                    None => err = err.or(Some(x.span)),
                }
            }
        });
    }
    if let Some(span) = err {
        return unsupported(UnsupportedKind::UnknownTable, span);
    }
    for (i, name, span) in refs {
        if i == 0
            || tx.tables[i]
                .renames
                .iter()
                .any(|(o, _)| o.eq_ignore_ascii_case(&name))
        {
            continue;
        }
        let prefix = alias_part(tx.tables[i].alias.as_deref().unwrap_or(&tx.tables[i].name));
        let new = format!("{prefix}_{name}");
        tx.tables[i].renames.push((name, new));
        tx.caveat(CaveatKind::JoinColumnsRenamed, span);
    }
    Ok(())
}

/// One `join kind=… (…) on …` stage per SQL join.
fn emit_joins(tx: &mut Tx, b: &mut Builder, q: &Query) -> TResult<()> {
    for (k, j) in q.joins.iter().enumerate() {
        let right = k + 1;
        let mut conds = Vec::new();
        let mut stack = vec![strip_parens(&j.on)];
        while let Some(c) = stack.pop() {
            match &c.kind {
                ExprKind::And(v) => stack.extend(v.iter().rev().map(strip_parens)),
                ExprKind::Cmp(CmpOp::Eq, l, r) => {
                    let side = |e: &Expr| match &strip_parens(e).kind {
                        ExprKind::Column {
                            qual: Some(q),
                            name,
                        } => tx.resolve(q).map(|i| (i, q.clone(), name.clone())),
                        _ => None,
                    };
                    let (Some(a), Some(bb)) = (side(l), side(r)) else {
                        return unsupported(UnsupportedKind::JoinCondition, c.span);
                    };
                    let (left, rt) = if bb.0 == right && a.0 < right {
                        (a, bb)
                    } else if a.0 == right && bb.0 < right {
                        (bb, a)
                    } else {
                        return unsupported(UnsupportedKind::JoinCondition, c.span);
                    };
                    let ln = tx.column_name(Some(&left.1), &left.2, c.span)?;
                    let rn = tx.column_name(Some(&rt.1), &rt.2, c.span)?;
                    // Join keys match by value: text keys that differ only
                    // in case match in a case-insensitive SQL collation and
                    // do not match here.
                    tx.caveat(CaveatKind::CaseSensitiveColumnMatch, c.span);
                    conds.push(format!(
                        "$left.{} == $right.{}",
                        quote_identifier(&ln),
                        quote_identifier(&rn)
                    ));
                }
                _ => return unsupported(UnsupportedKind::JoinCondition, c.span),
            }
        }
        let kind = match j.kind {
            JoinKind::Inner => "inner",
            JoinKind::Left => "leftouter",
            JoinKind::Right => "rightouter",
            JoinKind::Full => "fullouter",
        };
        tx.caveat(CaveatKind::ExplicitJoinKind, j.span);
        let mut rhs = quote_identifier(&j.table.name).into_owned();
        let renames = &tx.tables[right].renames;
        if !renames.is_empty() {
            let list: Vec<String> = renames
                .iter()
                .map(|(o, n)| format!("{} = {}", quote_identifier(n), quote_identifier(o)))
                .collect();
            rhs = format!("{rhs} | project-rename {}", list.join(", "));
        }
        b.stage(
            MappingKind::Join,
            j.span,
            &format!("join kind={kind} ({rhs}) on {}", conds.join(", ")),
        );
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct SelectShape {
    agg_mode: bool,
    has_star: bool,
}

/// Classify the select list and refuse the shapes that cannot be emitted.
fn select_shape(tx: &mut Tx, q: &Query) -> TResult<SelectShape> {
    let has_joins = !q.joins.is_empty();
    let agg_mode = q.group_by.is_some()
        || q.having.is_some()
        || q.items
            .iter()
            .any(|it| matches!(it, Item::Expr { e, .. } if contains_aggregate(e)));

    // Output names users will see: aliases first so generated names avoid them.
    for it in &q.items {
        if let Item::Expr { alias: Some(a), .. } = it {
            tx.used.push(a.clone());
        }
    }

    let star_count = q
        .items
        .iter()
        .filter(|i| matches!(i, Item::Star(..)))
        .count();
    if star_count > 1 {
        return unsupported(UnsupportedKind::Syntax, q.select_span);
    }
    for it in &q.items {
        if let Item::Star(Some(qual), span) = it
            && (has_joins || tx.resolve(qual).is_none())
        {
            return unsupported(UnsupportedKind::Syntax, *span);
        }
        if let Item::Star(_, span) = it {
            if agg_mode {
                return unsupported(UnsupportedKind::NonGroupedColumn, *span);
            }
            if has_joins {
                tx.caveat(CaveatKind::JoinSelectStar, *span);
            }
        }
    }
    // `ORDER BY 2` counts output columns, and `*` expands to an unknown
    // number of them, so an ordinal beside a star cannot be resolved.
    if star_count == 1
        && let Some((list, _)) = &q.order_by
        && let Some(t) = list
            .iter()
            .find(|t| matches!(strip_parens(&t.e).kind, ExprKind::Number(_)))
    {
        return unsupported(UnsupportedKind::Syntax, t.e.span);
    }
    Ok(SelectShape {
        agg_mode,
        has_star: star_count == 1,
    })
}

/// Names already claimed in the select list, so a generated `ColumnN` never
/// collides with a user alias or a bare column.
fn claimed_names(q: &Query) -> Vec<&str> {
    q.items
        .iter()
        .filter_map(|it| match it {
            Item::Expr { alias: Some(a), .. } => Some(a.as_str()),
            Item::Expr { e, alias: None } => match &strip_parens(e).kind {
                ExprKind::Column { name, .. } => Some(name.as_str()),
                _ => None,
            },
            Item::Star(..) => None,
        })
        .collect()
}

fn unnamed_column(counter: &mut usize, claimed: &[&str]) -> String {
    loop {
        *counter += 1;
        let name = format!("Column{counter}");
        if !claimed.contains(&name.as_str()) {
            return name;
        }
    }
}

/// The `summarize … by …` key list; registers each key in `tx.groups`.
fn group_keys(tx: &mut Tx, q: &Query) -> TResult<Vec<String>> {
    let mut keys = Vec::new();
    let Some((list, _)) = &q.group_by else {
        return Ok(keys);
    };
    for g in list {
        if contains_aggregate(g) {
            return unsupported(UnsupportedKind::Syntax, g.span);
        }
        let text = tx.expr(g, false)?;
        if tx.groups.iter().any(|(t, _)| *t == text) {
            continue;
        }
        if let ExprKind::Column { qual, name } = &strip_parens(g).kind {
            let n = tx.column_name(qual.as_deref(), name, g.span)?;
            tx.caveat(CaveatKind::CaseSensitiveColumnMatch, g.span);
            tx.used.push(n.clone());
            keys.push(text.clone());
            tx.groups.push((text, n));
            continue;
        }
        let alias = q.items.iter().find_map(|it| match it {
            Item::Expr { e, alias: Some(a) } => {
                let saved = tx.caveats.len();
                let same = tx.expr(e, false).ok().as_deref() == Some(text.as_str());
                tx.caveats.truncate(saved);
                same.then(|| a.clone())
            }
            _ => None,
        });
        let n = match alias {
            Some(a) => a,
            None => tx.unique_name("group"),
        };
        keys.push(format!("{} = {text}", quote_identifier(&n)));
        tx.groups.push((text, n));
    }
    Ok(keys)
}

struct Aggregated {
    /// The `summarize …` stage.
    text: String,
    span: Span,
    having: Option<(String, Span)>,
    order: Option<Vec<String>>,
}

/// Plan an aggregated query: the output items and the summarize stage.
fn plan_aggregate(tx: &mut Tx, q: &Query) -> TResult<(Vec<OutItem>, Aggregated)> {
    let keys = group_keys(tx, q)?;
    // Aliased aggregates keep the alias as their summarize name.
    for it in &q.items {
        if let Item::Expr { e, alias: Some(a) } = it {
            let inner = strip_parens(e);
            if matches!(&inner.kind, ExprKind::Func { name, .. } if is_aggregate_name(name)) {
                let before = tx.aggs.len();
                tx.agg_name(inner)?;
                if tx.aggs.len() > before
                    && let Some(last) = tx.aggs.last_mut()
                {
                    tx.used.retain(|u| *u != last.1);
                    last.1 = a.clone();
                }
            }
        }
    }
    let claimed = claimed_names(q);
    let mut unnamed = 0usize;
    let mut out_items: Vec<OutItem> = Vec::new();
    for it in &q.items {
        if let Item::Expr { e, alias } = it {
            let text = tx.expr(e, true)?;
            let name = match (alias, &strip_parens(e).kind) {
                (Some(a), _) => a.clone(),
                (None, ExprKind::Column { name, .. }) => name.clone(),
                (None, ExprKind::Func { name, .. }) if is_aggregate_name(name) => {
                    tx.agg_name(strip_parens(e))?
                }
                _ => unnamed_column(&mut unnamed, &claimed),
            };
            out_items.push(OutItem { name, text });
        }
    }
    let having = match &q.having {
        Some((h, span)) => Some((tx.expr(strip_parens(h), true)?, *span)),
        None => None,
    };
    // ORDER BY may reference more aggregates; register them before emitting.
    let order = order_terms(tx, q, &out_items, true)?;
    let aggs: Vec<String> = tx
        .aggs
        .iter()
        .map(|(t, n)| format!("{} = {t}", quote_identifier(n)))
        .collect();
    let mut text = String::from("summarize");
    if !aggs.is_empty() {
        text.push(' ');
        text.push_str(&aggs.join(", "));
    }
    if !keys.is_empty() {
        text.push_str(" by ");
        text.push_str(&keys.join(", "));
    }
    let span = q.group_by.as_ref().map_or(q.select_span, |(_, s)| *s);
    Ok((
        out_items,
        Aggregated {
            text,
            span,
            having,
            order,
        },
    ))
}

/// Output items of a query with no aggregation.
fn plan_rows(tx: &mut Tx, q: &Query) -> TResult<Vec<OutItem>> {
    let claimed = claimed_names(q);
    let mut unnamed = 0usize;
    let mut out_items = Vec::new();
    for it in &q.items {
        if let Item::Expr { e, alias } = it {
            let text = tx.expr(e, false)?;
            let name = match (alias, &strip_parens(e).kind) {
                (Some(a), _) => a.clone(),
                (None, ExprKind::Column { name, .. }) => name.clone(),
                _ => unnamed_column(&mut unnamed, &claimed),
            };
            out_items.push(OutItem { name, text });
        }
    }
    Ok(out_items)
}

/// SQL allows two output columns with one name (`a.id, b.id`); KQL's
/// `project` does not. Later duplicates get a numeric suffix and a caveat.
fn dedupe_output_names(tx: &mut Tx, q: &Query, items: &mut [OutItem]) {
    let spans: Vec<Span> = q
        .items
        .iter()
        .filter_map(|it| match it {
            Item::Expr { e, .. } => Some(e.span),
            Item::Star(..) => None,
        })
        .collect();
    for i in 0..items.len() {
        if !items[..i].iter().any(|p| p.name == items[i].name) {
            continue;
        }
        let base = items[i].name.clone();
        let mut n = 1;
        let mut name = format!("{base}{n}");
        while items.iter().any(|p| p.name == name) {
            n += 1;
            name = format!("{base}{n}");
        }
        items[i].name = name;
        if let Some(span) = spans.get(i) {
            tx.caveat(CaveatKind::OutputColumnRenamed, *span);
        }
    }
}

/// Sort, projection, DISTINCT and row limit, in the order KQL needs them.
fn emit_order_projection_limit(
    tx: &mut Tx,
    b: &mut Builder,
    q: &Query,
    shape: SelectShape,
    out_items: &[OutItem],
    order: Option<Vec<String>>,
) -> TResult<()> {
    let SelectShape { agg_mode, has_star } = shape;
    let order_span = q.order_by.as_ref().map(|(_, s)| *s);
    let limit = q.top.or(q.limit);
    let mut limit_emitted = false;
    // Without DISTINCT, sort before the projection so ORDER BY can use any
    // input column; `project` keeps the sorted order. ORDER BY one term with
    // TOP is KQL's `top N by …`, which takes no second term.
    if !q.distinct
        && let (Some(terms), Some(span)) = (&order, order_span)
    {
        match limit {
            Some((n, limit_span)) if terms.len() > 1 => {
                b.stage(
                    MappingKind::Sort,
                    span,
                    &format!("sort by {}", terms.join(", ")),
                );
                b.stage(MappingKind::Limit, limit_span, &format!("take {n}"));
                limit_emitted = true;
            }
            Some((n, limit_span)) => {
                b.stage(
                    MappingKind::Sort,
                    span,
                    &format!("top {n} by {}", terms.join(", ")),
                );
                b.also_maps(MappingKind::Limit, limit_span);
                limit_emitted = true;
            }
            None => b.stage(
                MappingKind::Sort,
                span,
                &format!("sort by {}", terms.join(", ")),
            ),
        }
    }
    let identity = |it: &OutItem| it.text == quote_identifier(&it.name);
    let render = |it: &OutItem| {
        if identity(it) {
            it.text.clone()
        } else {
            format!("{} = {}", quote_identifier(&it.name), it.text)
        }
    };
    if has_star {
        if !out_items.is_empty() {
            let list: Vec<String> = out_items.iter().map(render).collect();
            b.stage(
                MappingKind::Project,
                q.select_span,
                &format!("extend {}", list.join(", ")),
            );
        }
    } else {
        let summarize_cols: Vec<String> = tx
            .groups
            .iter()
            .map(|(_, n)| n.clone())
            .chain(tx.aggs.iter().map(|(_, n)| n.clone()))
            .collect();
        let same_as_summarize = agg_mode
            && out_items.len() == summarize_cols.len()
            && out_items
                .iter()
                .zip(&summarize_cols)
                .all(|(it, c)| identity(it) && it.name == *c);
        if !same_as_summarize {
            let list: Vec<String> = out_items.iter().map(render).collect();
            b.stage(
                MappingKind::Project,
                q.select_span,
                &format!("project {}", list.join(", ")),
            );
        }
    }
    if q.distinct {
        let cols = if has_star {
            "*".to_string()
        } else {
            out_items
                .iter()
                .map(|it| quote_identifier(&it.name).into_owned())
                .collect::<Vec<_>>()
                .join(", ")
        };
        // `distinct` compares values exactly: 'NY' and 'ny' stay two rows.
        tx.caveat(CaveatKind::CaseSensitiveColumnMatch, q.select_span);
        b.stage(
            MappingKind::Distinct,
            q.select_span,
            &format!("distinct {cols}"),
        );
        if let Some((list, span)) = &q.order_by {
            let mut terms = Vec::new();
            for t in list {
                let name = distinct_order_name(tx, &t.e, out_items, has_star)?;
                terms.push(format!("{name} {}", direction(tx, t.dir, t.e.span)));
            }
            b.stage(
                MappingKind::Sort,
                *span,
                &format!("sort by {}", terms.join(", ")),
            );
        }
    }
    if let Some((n, span)) = limit
        && !limit_emitted
    {
        if q.order_by.is_none() {
            tx.caveat(CaveatKind::TopWithoutOrder, span);
        }
        b.stage(MappingKind::Limit, span, &format!("take {n}"));
    }
    Ok(())
}

pub(super) fn direction(tx: &mut Tx, dir: Option<SortDir>, span: Span) -> &'static str {
    match dir {
        Some(SortDir::Desc) => "desc",
        Some(SortDir::Asc) => "asc",
        None => {
            tx.caveat(CaveatKind::SortDirectionDefaulted, span);
            "asc"
        }
    }
}

pub(super) fn ordinal(e: &Expr, items: &[OutItem]) -> Option<Result<usize, Span>> {
    match &strip_parens(e).kind {
        ExprKind::Number(n) => Some(
            n.parse::<usize>()
                .ok()
                .filter(|k| *k >= 1 && *k <= items.len())
                .map(|k| k - 1)
                .ok_or(e.span),
        ),
        _ => None,
    }
}

/// `sort by` terms for a non-DISTINCT query, in input (pre-project) terms.
fn order_terms(
    tx: &mut Tx,
    q: &Query,
    items: &[OutItem],
    post: bool,
) -> TResult<Option<Vec<String>>> {
    let Some((list, _)) = &q.order_by else {
        return Ok(None);
    };
    if q.distinct {
        return Ok(None);
    }
    let mut terms = Vec::new();
    for t in list {
        let e = &t.e;
        let text = match ordinal(e, items) {
            Some(Ok(k)) => items[k].text.clone(),
            Some(Err(span)) => return unsupported(UnsupportedKind::Syntax, span),
            None => {
                let alias_hit = match &strip_parens(e).kind {
                    ExprKind::Column { qual: None, name } => q
                        .items
                        .iter()
                        .zip(items_with_alias(q, items))
                        .find_map(|(it, out)| match (it, out) {
                            (Item::Expr { alias: Some(a), .. }, Some(o))
                                if a.eq_ignore_ascii_case(name) =>
                            {
                                Some(o.text.clone())
                            }
                            _ => None,
                        }),
                    _ => None,
                };
                match alias_hit {
                    Some(t) => t,
                    None => {
                        if is_column(e) {
                            // Sorting text is ordinal in KQL.
                            tx.caveat(CaveatKind::CaseSensitiveColumnMatch, e.span);
                        }
                        tx.expr(e, post)?
                    }
                }
            }
        };
        terms.push(format!("{text} {}", direction(tx, t.dir, e.span)));
    }
    Ok(Some(terms))
}

/// Pairs each SELECT item with its output item (`None` for `*`).
fn items_with_alias<'a>(q: &Query, items: &'a [OutItem]) -> Vec<Option<&'a OutItem>> {
    let mut it = items.iter();
    q.items
        .iter()
        .map(|i| match i {
            Item::Star(..) => None,
            Item::Expr { .. } => it.next(),
        })
        .collect()
}

fn distinct_order_name(
    tx: &mut Tx,
    e: &Expr,
    items: &[OutItem],
    has_star: bool,
) -> TResult<String> {
    if let Some(r) = ordinal(e, items) {
        return match r {
            Ok(k) => Ok(quote_identifier(&items[k].name).into_owned()),
            Err(span) => unsupported(UnsupportedKind::Syntax, span),
        };
    }
    if is_column(e) {
        // Sorting text is ordinal in KQL.
        tx.caveat(CaveatKind::CaseSensitiveColumnMatch, e.span);
    }
    if let ExprKind::Column { qual: None, name } = &strip_parens(e).kind
        && let Some(it) = items.iter().find(|it| it.name.eq_ignore_ascii_case(name))
    {
        return Ok(quote_identifier(&it.name).into_owned());
    }
    let saved = tx.caveats.len();
    let text = tx.expr(e, false);
    tx.caveats.truncate(saved);
    let text = text?;
    if let Some(it) = items.iter().find(|it| it.text == text) {
        return Ok(quote_identifier(&it.name).into_owned());
    }
    if has_star && matches!(strip_parens(e).kind, ExprKind::Column { .. }) {
        return Ok(text);
    }
    unsupported(UnsupportedKind::Syntax, e.span)
}
