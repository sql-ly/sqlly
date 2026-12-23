use serde::{Deserialize, Serialize};

/// Schema- and table-level allow/deny list for MCP access control.
///
/// Patterns support `*` and `?` globs and are matched case-insensitively.
/// A pattern containing `.` matches `schema.table`; a bare pattern without `.`
/// matches the table name in any schema. Deny rules always take precedence over
/// allow rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TablePolicy {
    #[serde(default)]
    pub allow: Vec<String>,
    #[serde(default)]
    pub deny: Vec<String>,
}

/// Case-insensitive glob matching supporting `*` (zero or more characters) and
/// `?` (any single character).
pub fn matches_glob(pattern: &str, value: &str) -> bool {
    let pat: Vec<char> = pattern.chars().flat_map(char::to_lowercase).collect();
    let val: Vec<char> = value.chars().flat_map(char::to_lowercase).collect();

    let (mut pi, mut vi) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_vi = 0usize;

    while vi < val.len() {
        if pi < pat.len() && (pat[pi] == '?' || pat[pi] == val[vi]) {
            pi += 1;
            vi += 1;
        } else if pi < pat.len() && pat[pi] == '*' {
            star_pi = Some(pi);
            star_vi = vi;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_vi += 1;
            vi = star_vi;
        } else {
            return false;
        }
    }

    while pi < pat.len() && pat[pi] == '*' {
        pi += 1;
    }

    pi == pat.len()
}

fn split_pattern(pattern: &str) -> Option<(&str, &str)> {
    pattern.split_once('.')
}

fn pattern_matches_table(pattern: &str, schema: Option<&str>, table: &str) -> bool {
    let pattern = pattern.trim();
    if pattern.is_empty() {
        return false;
    }
    match split_pattern(pattern) {
        Some((pat_schema, pat_table)) => match schema {
            Some(s) => matches_glob(pat_schema, s) && matches_glob(pat_table, table),
            None => pat_schema == "*" && matches_glob(pat_table, table),
        },
        None => matches_glob(pattern, table),
    }
}

/// Returns true if `narrow` is subsumed by `broad` (i.e. every table matched by
/// `narrow` is also matched by `broad`).
fn pattern_subsumed_by(narrow: &str, broad: &str) -> bool {
    let narrow = narrow.trim();
    let broad = broad.trim();
    if narrow.is_empty() || broad.is_empty() {
        return false;
    }
    match (split_pattern(narrow), split_pattern(broad)) {
        (Some((ns, nt)), Some((bs, bt))) => matches_glob(bs, ns) && matches_glob(bt, nt),
        (Some((_, nt)), None) => matches_glob(broad, nt),
        (None, Some((bs, bt))) => bs == "*" && matches_glob(bt, narrow),
        (None, None) => matches_glob(broad, narrow),
    }
}

fn push_unique_ci(list: &mut Vec<String>, pattern: &str) {
    let trimmed = pattern.trim();
    if trimmed.is_empty() {
        return;
    }
    if !list
        .iter()
        .any(|existing| existing.eq_ignore_ascii_case(trimmed))
    {
        list.push(trimmed.to_string());
    }
}

impl TablePolicy {
    pub fn is_empty(&self) -> bool {
        self.allow.is_empty() && self.deny.is_empty()
    }

    /// Returns whether a table is permitted under this policy.
    /// Deny always wins; if `allow` is non-empty, at least one allow pattern
    /// must match.
    pub fn allows_table(&self, schema: Option<&str>, table: &str) -> bool {
        if self
            .deny
            .iter()
            .any(|pattern| pattern_matches_table(pattern, schema, table))
        {
            return false;
        }
        if self.allow.is_empty() {
            return true;
        }
        self.allow
            .iter()
            .any(|pattern| pattern_matches_table(pattern, schema, table))
    }

    /// Returns whether a schema is permitted under this policy.
    /// Returns `false` if `deny` explicitly denies `schema.*` or `schema`.
    /// If `allow` is non-empty, returns `true` only if at least one allow
    /// pattern could match a table in `schema`.
    pub fn allows_schema(&self, schema: &str) -> bool {
        let denied = self.deny.iter().any(|pattern| {
            let pattern = pattern.trim();
            if pattern.is_empty() {
                return false;
            }
            match split_pattern(pattern) {
                Some((pat_schema, pat_table)) => {
                    pat_table == "*" && matches_glob(pat_schema, schema)
                }
                None => matches_glob(pattern, schema),
            }
        });
        if denied {
            return false;
        }
        if self.allow.is_empty() {
            return true;
        }
        self.allow.iter().any(|pattern| {
            let pattern = pattern.trim();
            if pattern.is_empty() {
                return false;
            }
            match split_pattern(pattern) {
                Some((pat_schema, _)) => matches_glob(pat_schema, schema),
                None => true,
            }
        })
    }

    /// Merges an override policy on top of `self`.
    /// Deny lists are combined (union). Allow lists are narrowed (intersection):
    /// if both policies specify non-empty allow lists and their intersection is
    /// empty, `"*"` is added to `deny` so no table is permitted.
    pub fn merge(&self, override_policy: &TablePolicy) -> TablePolicy {
        let mut deny = Vec::new();
        for p in &self.deny {
            push_unique_ci(&mut deny, p);
        }
        for p in &override_policy.deny {
            push_unique_ci(&mut deny, p);
        }

        let allow = match (self.allow.is_empty(), override_policy.allow.is_empty()) {
            (true, true) => Vec::new(),
            (true, false) => {
                let mut out = Vec::new();
                for p in &override_policy.allow {
                    push_unique_ci(&mut out, p);
                }
                out
            }
            (false, true) => {
                let mut out = Vec::new();
                for p in &self.allow {
                    push_unique_ci(&mut out, p);
                }
                out
            }
            (false, false) => {
                let mut out = Vec::new();
                for o in &override_policy.allow {
                    if self.allow.iter().any(|b| pattern_subsumed_by(o, b)) {
                        push_unique_ci(&mut out, o);
                    }
                }
                for b in &self.allow {
                    if override_policy
                        .allow
                        .iter()
                        .any(|o| pattern_subsumed_by(b, o))
                    {
                        push_unique_ci(&mut out, b);
                    }
                }
                if out.is_empty() {
                    push_unique_ci(&mut deny, "*");
                }
                out
            }
        };

        TablePolicy { allow, deny }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SqlTok {
    Word(String),
    Quoted(String),
    Dot,
    Comma,
    LParen,
    RParen,
    Semi,
    Other,
}

impl SqlTok {
    fn is_keyword(&self, kw: &str) -> bool {
        matches!(self, Self::Word(w) if w.eq_ignore_ascii_case(kw))
    }

    fn ident_value(&self) -> Option<&str> {
        match self {
            Self::Word(w) | Self::Quoted(w) => Some(w.as_str()),
            _ => None,
        }
    }
}

fn tokenize_sql(sql: &str) -> Vec<SqlTok> {
    let chars: Vec<char> = sql.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;

    while i < chars.len() {
        let c = chars[i];

        if c.is_whitespace() {
            i += 1;
            continue;
        }

        // Line comment: -- ...
        if c == '-' && i + 1 < chars.len() && chars[i + 1] == '-' {
            i += 2;
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }

        // Block comment: /* ... */
        if c == '/' && i + 1 < chars.len() && chars[i + 1] == '*' {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i = (i + 2).min(chars.len());
            continue;
        }

        // Single-quoted string literal: '...'
        if c == '\'' {
            i += 1;
            while i < chars.len() {
                if chars[i] == '\'' {
                    if i + 1 < chars.len() && chars[i + 1] == '\'' {
                        i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            tokens.push(SqlTok::Other);
            continue;
        }

        // Double-quoted or backtick-quoted identifier: "foo" / `foo`
        if c == '"' || c == '`' {
            let quote = c;
            i += 1;
            let mut buf = String::new();
            while i < chars.len() {
                if chars[i] == quote {
                    if i + 1 < chars.len() && chars[i + 1] == quote {
                        buf.push(quote);
                        i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                } else {
                    buf.push(chars[i]);
                    i += 1;
                }
            }
            if !buf.is_empty() {
                tokens.push(SqlTok::Quoted(buf));
            }
            continue;
        }

        // Bracket-quoted identifier: [foo]
        if c == '[' {
            i += 1;
            let mut buf = String::new();
            while i < chars.len() {
                if chars[i] == ']' {
                    if i + 1 < chars.len() && chars[i + 1] == ']' {
                        buf.push(']');
                        i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                } else {
                    buf.push(chars[i]);
                    i += 1;
                }
            }
            if !buf.is_empty() {
                tokens.push(SqlTok::Quoted(buf));
            }
            continue;
        }

        match c {
            '.' => {
                tokens.push(SqlTok::Dot);
                i += 1;
            }
            ',' => {
                tokens.push(SqlTok::Comma);
                i += 1;
            }
            '(' => {
                tokens.push(SqlTok::LParen);
                i += 1;
            }
            ')' => {
                tokens.push(SqlTok::RParen);
                i += 1;
            }
            ';' => {
                tokens.push(SqlTok::Semi);
                i += 1;
            }
            _ if c.is_ascii_alphabetic() || c == '_' || c == '$' || !c.is_ascii() => {
                let start = i;
                i += 1;
                while i < chars.len()
                    && (chars[i].is_ascii_alphanumeric()
                        || chars[i] == '_'
                        || chars[i] == '$'
                        || !chars[i].is_ascii())
                {
                    i += 1;
                }
                let word: String = chars[start..i].iter().collect();
                tokens.push(SqlTok::Word(word));
            }
            _ => {
                tokens.push(SqlTok::Other);
                i += 1;
            }
        }
    }

    tokens
}

fn is_clause_boundary(tok: &SqlTok) -> bool {
    match tok {
        SqlTok::RParen | SqlTok::Semi | SqlTok::Comma => true,
        SqlTok::Word(w) => matches!(
            w.to_ascii_uppercase().as_str(),
            "WHERE"
                | "JOIN"
                | "INNER"
                | "LEFT"
                | "RIGHT"
                | "FULL"
                | "CROSS"
                | "NATURAL"
                | "OUTER"
                | "ON"
                | "USING"
                | "GROUP"
                | "ORDER"
                | "HAVING"
                | "LIMIT"
                | "OFFSET"
                | "UNION"
                | "INTERSECT"
                | "EXCEPT"
                | "SET"
                | "VALUES"
                | "RETURNING"
                | "WINDOW"
                | "FETCH"
                | "FOR"
                | "INTO"
                | "SELECT"
                | "FROM"
                | "UPDATE"
                | "DELETE"
                | "INSERT"
                | "WITH"
                | "QUALIFY"
        ),
        _ => false,
    }
}

fn is_non_table_from_function(tok: &SqlTok) -> bool {
    matches!(
        tok,
        SqlTok::Word(w)
            if matches!(
                w.to_ascii_uppercase().as_str(),
                "EXTRACT" | "TRIM" | "SUBSTRING" | "OVERLAY" | "POSITION"
            )
    )
}

/// Collects CTE names defined in `WITH [RECURSIVE] name [(cols)] AS (...)`
/// clauses so references to CTEs are not mistaken for physical tables.
fn collect_cte_names(tokens: &[SqlTok]) -> Vec<String> {
    let mut ctes = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        if tokens[i].is_keyword("WITH") {
            i += 1;
            if i < tokens.len() && tokens[i].is_keyword("RECURSIVE") {
                i += 1;
            }
            while let Some(name) = tokens.get(i).and_then(SqlTok::ident_value) {
                let mut j = i + 1;
                // Optional column list: cte(a, b)
                if matches!(tokens.get(j), Some(SqlTok::LParen)) {
                    let mut depth = 1usize;
                    j += 1;
                    while j < tokens.len() && depth > 0 {
                        match tokens[j] {
                            SqlTok::LParen => depth += 1,
                            SqlTok::RParen => depth -= 1,
                            _ => {}
                        }
                        j += 1;
                    }
                }
                if tokens.get(j).is_some_and(|t| t.is_keyword("AS")) {
                    j += 1;
                    // Optional MATERIALIZED / NOT MATERIALIZED
                    if tokens.get(j).is_some_and(|t| t.is_keyword("NOT")) {
                        j += 1;
                    }
                    if tokens.get(j).is_some_and(|t| t.is_keyword("MATERIALIZED")) {
                        j += 1;
                    }
                    if matches!(tokens.get(j), Some(SqlTok::LParen)) {
                        ctes.push(name.to_string());
                        // Skip the CTE body to check for a following `, next_cte AS (`
                        let mut depth = 1usize;
                        j += 1;
                        while j < tokens.len() && depth > 0 {
                            match tokens[j] {
                                SqlTok::LParen => depth += 1,
                                SqlTok::RParen => depth -= 1,
                                _ => {}
                            }
                            j += 1;
                        }
                        if matches!(tokens.get(j), Some(SqlTok::Comma)) {
                            i = j + 1;
                            continue;
                        }
                    }
                }
                break;
            }
        }
        i += 1;
    }
    ctes
}

fn parse_table_ref(tokens: &[SqlTok], mut idx: usize) -> Option<((Option<String>, String), usize)> {
    // Skip optional PostgreSQL `ONLY` or `LATERAL` modifiers.
    while idx < tokens.len()
        && (tokens[idx].is_keyword("ONLY") || tokens[idx].is_keyword("LATERAL"))
    {
        idx += 1;
    }

    // Subquery or function call like `FROM (SELECT ...)` is not a table name.
    if matches!(tokens.get(idx), Some(SqlTok::LParen) | None) {
        return None;
    }

    let first = tokens[idx].ident_value()?;
    // Guard against keywords like `SELECT` immediately following `FROM` in broken SQL.
    if matches!(tokens[idx], SqlTok::Word(_)) && is_clause_boundary(&tokens[idx]) {
        return None;
    }

    let mut parts = vec![first.to_string()];
    idx += 1;

    while idx + 1 < tokens.len() && matches!(tokens[idx], SqlTok::Dot) {
        if let Some(part) = tokens[idx + 1].ident_value() {
            parts.push(part.to_string());
            idx += 2;
        } else {
            break;
        }
    }

    // Table-valued function call like `FROM generate_series(1, 10)` -> skip.
    if matches!(tokens.get(idx), Some(SqlTok::LParen)) {
        return None;
    }

    let table_ref = match parts.len() {
        1 => (None, parts.pop().unwrap()),
        _ => {
            let table = parts.pop().unwrap();
            let schema = parts.pop().unwrap();
            (Some(schema), table)
        }
    };

    Some((table_ref, idx))
}

/// Lightweight SQL extractor that finds table references following `FROM`,
/// `JOIN`, `INTO`, `UPDATE`, and `TABLE` keywords (handling `"quoted"`,
/// `` `quoted` ``, and `[bracketed]` identifiers as well as `schema.table` and
/// `catalog.schema.table`).
pub fn extract_table_references_from_sql(sql: &str) -> Vec<(Option<String>, String)> {
    let tokens = tokenize_sql(sql);
    let ctes = collect_cte_names(&tokens);
    let mut results: Vec<(Option<String>, String)> = Vec::new();
    let mut skip_from_paren_depths: Vec<usize> = Vec::new();
    let mut paren_depth = 0usize;

    let mut push_ref = |r: (Option<String>, String)| {
        if r.0.is_none() && ctes.iter().any(|cte| cte.eq_ignore_ascii_case(&r.1)) {
            return;
        }
        if !results.contains(&r) {
            results.push(r);
        }
    };

    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i] {
            SqlTok::LParen => {
                paren_depth += 1;
                if i > 0 && is_non_table_from_function(&tokens[i - 1]) {
                    skip_from_paren_depths.push(paren_depth);
                }
                i += 1;
                continue;
            }
            SqlTok::RParen => {
                if skip_from_paren_depths.last() == Some(&paren_depth) {
                    skip_from_paren_depths.pop();
                }
                paren_depth = paren_depth.saturating_sub(1);
                i += 1;
                continue;
            }
            _ => {}
        }

        let is_from = tokens[i].is_keyword("FROM");
        let is_table_intro = (is_from && skip_from_paren_depths.last() != Some(&paren_depth))
            || tokens[i].is_keyword("JOIN")
            || tokens[i].is_keyword("INTO")
            || tokens[i].is_keyword("UPDATE")
            || tokens[i].is_keyword("TABLE");

        if !is_table_intro {
            i += 1;
            continue;
        }

        // Skip `CREATE TABLE IF NOT EXISTS` / `DROP TABLE IF EXISTS`.
        let mut next = i + 1;
        if tokens[i].is_keyword("TABLE") && tokens.get(next).is_some_and(|t| t.is_keyword("IF")) {
            next += 1;
            if tokens.get(next).is_some_and(|t| t.is_keyword("NOT")) {
                next += 1;
            }
            if tokens.get(next).is_some_and(|t| t.is_keyword("EXISTS")) {
                next += 1;
            }
        }

        if let Some((table_ref, mut after)) = parse_table_ref(&tokens, next) {
            push_ref(table_ref);

            // For `FROM`, also consume comma-separated table lists (`FROM a x, b y`).
            if is_from {
                loop {
                    // Optional alias: `AS alias` or bare `alias`.
                    if tokens.get(after).is_some_and(|t| t.is_keyword("AS")) {
                        after += 1;
                        if tokens.get(after).and_then(SqlTok::ident_value).is_some() {
                            after += 1;
                        }
                    } else if let Some(tok) = tokens.get(after)
                        && tok.ident_value().is_some()
                        && !is_clause_boundary(tok)
                    {
                        after += 1;
                    }

                    if matches!(tokens.get(after), Some(SqlTok::Comma)) {
                        after += 1;
                        if let Some((next_ref, next_after)) = parse_table_ref(&tokens, after) {
                            push_ref(next_ref);
                            after = next_after;
                            continue;
                        }
                    }
                    break;
                }
            }
            i = after;
        } else {
            i += 1;
        }
    }

    results
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_matching_supports_wildcards_and_case_insensitivity() {
        assert!(matches_glob("public.*", "public.users"));
        assert!(matches_glob("PUBLIC.*", "public.Users"));
        assert!(matches_glob("user_?", "user_1"));
        assert!(!matches_glob("user_?", "user_12"));
        assert!(matches_glob("*payment*", "billing_payment_methods"));
        assert!(matches_glob("*", "anything"));
        assert!(!matches_glob("analytics.*", "public.events"));
    }

    #[test]
    fn default_empty_policy_allows_everything() {
        let p = TablePolicy::default();
        assert!(p.is_empty());
        assert!(p.allows_table(Some("public"), "users"));
        assert!(p.allows_table(None, "users"));
        assert!(p.allows_schema("public"));
    }

    #[test]
    fn deny_always_beats_allow() {
        let p = TablePolicy {
            allow: vec!["public.*".into(), "billing.*".into()],
            deny: vec!["billing.payment_methods".into(), "public.secrets".into()],
        };
        assert!(p.allows_table(Some("public"), "orders"));
        assert!(!p.allows_table(Some("public"), "secrets"));
        assert!(p.allows_table(Some("billing"), "invoices"));
        assert!(!p.allows_table(Some("billing"), "payment_methods"));
        assert!(!p.allows_table(Some("auth"), "users"));
    }

    #[test]
    fn bare_table_pattern_matches_any_schema() {
        let p = TablePolicy {
            allow: vec![],
            deny: vec!["audit_*".into()],
        };
        assert!(!p.allows_table(Some("public"), "audit_log"));
        assert!(!p.allows_table(None, "audit_events"));
        assert!(p.allows_table(Some("public"), "orders"));
    }

    #[test]
    fn allows_schema_checks_deny_and_allow() {
        let p = TablePolicy {
            allow: vec!["public.*".into(), "analytics.daily_*".into()],
            deny: vec!["auth.*".into(), "internal".into()],
        };
        assert!(p.allows_schema("public"));
        assert!(p.allows_schema("analytics"));
        assert!(!p.allows_schema("auth"));
        assert!(!p.allows_schema("internal"));
        assert!(!p.allows_schema("billing"));
    }

    #[test]
    fn merge_combines_denies_and_narrows_allows() {
        let base = TablePolicy {
            allow: vec!["public.*".into(), "analytics.*".into()],
            deny: vec!["public.secrets".into()],
        };
        let over = TablePolicy {
            allow: vec!["public.orders".into(), "billing.invoices".into()],
            deny: vec!["public.temp_*".into()],
        };
        let merged = base.merge(&over);
        assert!(merged.allows_table(Some("public"), "orders"));
        assert!(!merged.allows_table(Some("public"), "users"));
        assert!(!merged.allows_table(Some("billing"), "invoices"));
        assert!(!merged.allows_table(Some("public"), "secrets"));
        assert!(!merged.allows_table(Some("public"), "temp_1"));
    }

    #[test]
    fn merge_disjoint_allows_denies_all() {
        let base = TablePolicy {
            allow: vec!["public.*".into()],
            deny: vec![],
        };
        let over = TablePolicy {
            allow: vec!["billing.*".into()],
            deny: vec![],
        };
        let merged = base.merge(&over);
        assert!(!merged.allows_table(Some("public"), "users"));
        assert!(!merged.allows_table(Some("billing"), "invoices"));
        assert!(!merged.allows_schema("public"));
    }

    #[test]
    fn extract_sql_handles_joins_quotes_and_ctes() {
        let sql = r#"
            WITH recent AS (
                SELECT * FROM "public"."orders"
            )
            SELECT r.id, EXTRACT(YEAR FROM r.created_at)
            FROM recent r
            INNER JOIN `analytics`.`customers` c ON c.id = r.customer_id
            LEFT JOIN [billing].[invoices] i ON i.order_id = r.id
            -- FROM ignored_in_comment
            /* JOIN also_ignored */
            WHERE r.note <> 'FROM fake_table'
        "#;
        let refs = extract_table_references_from_sql(sql);
        assert_eq!(
            refs,
            vec![
                (Some("public".into()), "orders".into()),
                (Some("analytics".into()), "customers".into()),
                (Some("billing".into()), "invoices".into()),
            ]
        );
    }

    #[test]
    fn extract_sql_handles_comma_joins_and_dml() {
        let refs = extract_table_references_from_sql(
            "SELECT * FROM public.a AS x, public.b y WHERE x.id = y.id",
        );
        assert_eq!(
            refs,
            vec![
                (Some("public".into()), "a".into()),
                (Some("public".into()), "b".into()),
            ]
        );

        let dml = extract_table_references_from_sql(
            "INSERT INTO app.events VALUES (1); UPDATE dbo.users SET active = 0; TRUNCATE TABLE logs;",
        );
        assert_eq!(
            dml,
            vec![
                (Some("app".into()), "events".into()),
                (Some("dbo".into()), "users".into()),
                (None, "logs".into()),
            ]
        );
    }
}
