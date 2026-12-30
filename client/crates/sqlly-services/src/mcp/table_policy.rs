use serde::{Deserialize, Serialize};
use sqlly_core::{ConnectionKind, DatabaseType};

use crate::mcp::table_reader::{Named, Reads};

/// Schema- and table-level allow/deny list for MCP access control.
///
/// Patterns support `*` and `?` globs and are matched case-insensitively,
/// part by part from the right: `table`, `schema.table`,
/// `database.schema.table`. A deny pattern without a dot also denies every
/// table of a schema or database of that name; `*.name` means only tables.
/// Deny rules always take precedence over allow rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TablePolicy {
    #[serde(default)]
    pub allow: Vec<String>,
    #[serde(default)]
    pub deny: Vec<String>,
    /// The settings file that holds the lists, if there is one and it cannot
    /// be read. What it says is not known then, so no table is allowed.
    #[serde(skip)]
    pub unreadable: Option<String>,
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

/// How the lists read `pattern` before they compared from the right. Only
/// beside the reader: what this finds denied stays denied.
fn matched_before(pattern: &str, schema: Option<&str>, table: &str) -> bool {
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

/// The parts of a rule or a name from the right, without quotes. An empty
/// part is one that was left out (`hr..salaries`).
fn parts_of(text: &str) -> Vec<String> {
    let mut parts = vec![String::new()];
    let mut quote = None;
    for c in text.trim().chars() {
        match (quote, c) {
            (Some(end), _) if c == end => quote = None,
            (None, '"' | '`') => quote = Some(c),
            (None, '[') => quote = Some(']'),
            (None, '.') => parts.push(String::new()),
            _ => parts.last_mut().expect("never empty").push(c),
        }
    }
    let mut parts: Vec<String> = parts.iter().map(|part| part.trim().to_string()).collect();
    parts.reverse();
    parts
}

fn is_any(pattern: &str) -> bool {
    !pattern.is_empty() && pattern.chars().all(|c| c == '*')
}

/// Whether some name matches both patterns.
fn globs_meet(a: &str, b: &str) -> bool {
    let chars = |own: &str| own.to_lowercase().chars().collect::<Vec<char>>();
    let (a, b) = (chars(a), chars(b));
    // `row[j]`: whether `a[i..]` and `b[j..]` can meet, from the end.
    let mut below = vec![false; b.len() + 1];
    for i in (0..=a.len()).rev() {
        let mut row = vec![false; b.len() + 1];
        for j in (0..=b.len()).rev() {
            let (x, y) = (a.get(i), b.get(j));
            row[j] = match (x, y) {
                (None, None) => true,
                _ if x == Some(&'*') => below[j] || y.is_some() && row[j + 1],
                _ if y == Some(&'*') => row[j + 1] || x.is_some() && below[j],
                (Some(x), Some(y)) => (x == y || *x == '?' || *y == '?') && below[j + 1],
                _ => false,
            };
        }
        below = row;
    }
    below[0]
}

/// Whether every Oracle login finds this name in `SYS`. By its full name: a
/// table can be called `user_accounts`.
fn is_oracle_dictionary(name: &str) -> bool {
    const LISTS: &str = " arguments catalog cluster_hash_expressions clusters coll_types \
        col_comments col_privs cons_columns constraints data_files db_links dependencies \
        directories editions errors extents external_tables free_space identifiers ind_columns \
        ind_expressions ind_partitions ind_statistics ind_subpartitions indexes jobs \
        json_columns lobs log_groups method_params mview_logs mviews object_size objects \
        objects_ae part_indexes part_key_columns part_tables plsql_object_settings policies \
        procedures profiles queues recyclebin refresh registry role_privs roles \
        scheduler_job_log scheduler_job_run_details scheduler_jobs scheduler_programs \
        scheduler_schedules segments sequences snapshots source subpart_key_columns synonyms \
        sys_privs tab_cols tab_columns tab_comments tab_identity_cols tab_modifications \
        tab_partitions tab_privs tab_statistics tab_subpartitions tables tablespaces temp_files \
        triggers ts_quotas type_attrs type_methods types updatable_columns users varrays views \
        xml_tables ";
    let name = name.to_ascii_lowercase();
    if name.starts_with("v$") || name.starts_with("gv$") {
        return true;
    }
    ["user_", "all_", "dba_", "cdb_"].iter().any(|start| {
        name.strip_prefix(start)
            .is_some_and(|own| LISTS.split(' ').any(|list| !list.is_empty() && list == own))
    })
}

/// Where the names of a connection are looked up.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Place {
    engine: Option<DatabaseType>,
    database: Option<String>,
}

impl Place {
    pub fn of(engine: DatabaseType, database: Option<&str>) -> Self {
        let database = database.map(str::trim).filter(|own| !own.is_empty());
        Self {
            engine: Some(engine),
            database: database.map(str::to_string),
        }
    }

    fn kind(&self) -> Option<ConnectionKind> {
        self.engine.map(DatabaseType::connection_kind)
    }

    /// The schema of a name without one, where the engine leaves no choice.
    /// Elsewhere it depends on the login (`dbo`, `search_path`).
    fn schema(&self) -> Option<&str> {
        match self.kind()? {
            // These have databases in place of schemas.
            ConnectionKind::MySqlWire
            | ConnectionKind::ClickHouseHttp
            | ConnectionKind::KustoHttp => self.database.as_deref(),
            ConnectionKind::SqliteFile | ConnectionKind::HranaHttp | ConnectionKind::DuckDbFile => {
                Some("main")
            }
            _ => None,
        }
    }

    /// The schemas that a name without one can be in inside a view of the
    /// schema `own`. `known`: those that have such a table. Empty if it can
    /// be in any.
    pub fn schemas_inside(&self, own: &str, known: Vec<String>) -> Vec<String> {
        let has = |own: &str| known.iter().any(|schema| schema.eq_ignore_ascii_case(own));
        let own_or = |other: &str| {
            let mut schemas = vec![own.to_string()];
            // The login may not see a table that the view can read.
            if !has(own) {
                schemas.push(other.to_string());
            }
            schemas
        };
        match self.kind() {
            Some(
                ConnectionKind::MySqlWire
                | ConnectionKind::ClickHouseHttp
                | ConnectionKind::SnowflakeHttp
                | ConnectionKind::SqliteFile
                | ConnectionKind::HranaHttp,
            ) => vec![own.to_string()],
            Some(ConnectionKind::Tds) => own_or("dbo"),
            Some(ConnectionKind::OracleNet) => own_or("PUBLIC"),
            // The path of the login, or what was current when it was made.
            _ => known,
        }
    }

    /// Whether the server lists the objects of one schema at a time, which is
    /// a database there.
    pub fn lists_one_schema(&self) -> bool {
        matches!(
            self.kind(),
            Some(ConnectionKind::MySqlWire | ConnectionKind::ClickHouseHttp)
        )
    }

    /// Whether a statement can name a view of another database, and that
    /// database can be asked for its views.
    pub fn lists_one_database(&self) -> bool {
        matches!(
            self.kind(),
            Some(ConnectionKind::Tds | ConnectionKind::SnowflakeHttp)
        )
    }

    /// What `named` can be after `USE database`.
    pub fn after_use(&self, database: &str, named: &[Named]) -> Vec<Named> {
        let full = match (self.lists_one_schema(), self.lists_one_database()) {
            (true, _) => 2,
            (_, true) => 3,
            _ => return Vec::new(),
        };
        let short = named.iter().filter(|table| table.parts.len() < full);
        short
            .map(|table| {
                let mut parts = vec![database.to_string()];
                parts.resize(full - table.parts.len(), String::new());
                parts.extend_from_slice(&table.parts);
                Named {
                    parts,
                    ..table.clone()
                }
            })
            .collect()
    }

    /// A schema of MySQL or ClickHouse where nobody can make a view.
    pub fn is_only_of_the_server(schema: &str) -> bool {
        ["information_schema", "performance_schema"]
            .iter()
            .any(|own| own.eq_ignore_ascii_case(schema))
    }

    /// The database of a name without one, on engines with three-part names.
    fn catalog(&self) -> Option<&str> {
        match self.kind()? {
            ConnectionKind::Tds
            | ConnectionKind::PostgresWire
            | ConnectionKind::RedshiftWire
            | ConnectionKind::SnowflakeHttp => self.database.as_deref(),
            _ => None,
        }
    }

    /// Whether tables can be in different schemas here at all.
    fn has_schemas(&self) -> bool {
        self.kind() != Some(ConnectionKind::LanceLocal)
    }

    /// The readings of a name, each from the right with what is known filled
    /// in; `None` is a part that is not known.
    fn readings(&self, parts: &[String], moves: bool) -> Vec<Vec<Option<String>>> {
        let mut own: Vec<Option<String>> = parts
            .iter()
            .map(|part| Some(part.clone()).filter(|part| !part.is_empty()))
            .collect();
        own.resize(own.len().max(3), None);
        let mut all = vec![own.clone()];
        if self.kind() == Some(ConnectionKind::DuckDbFile) && parts.len() == 2 {
            // `a.b` can be a table of the schema or of the database `a`.
            all.push(vec![
                own[0].clone(),
                Some("main".to_string()),
                own[1].clone(),
            ]);
        }
        if !moves {
            // PostgreSQL looks there first.
            if self.kind() == Some(ConnectionKind::PostgresWire)
                && parts.len() == 1
                && parts[0].to_ascii_lowercase().starts_with("pg_")
            {
                all[0][1] = Some("pg_catalog".to_string());
            }
            if self.kind() == Some(ConnectionKind::OracleNet)
                && parts.len() == 1
                && is_oracle_dictionary(&parts[0])
            {
                all[0][1] = Some("SYS".to_string());
            }
            for own in &mut all {
                // A part that was left out (`hr..salaries`) stays unknown.
                if parts.len() == 1 {
                    own[1] = own[1].take().or(self.schema().map(str::to_string));
                }
                if parts.len() < 3 {
                    own[2] = own[2].take().or(self.catalog().map(str::to_string));
                }
            }
        }
        all
    }
}

/// How a name fits a rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Fit {
    No,
    /// It would if its schema, which is not known, were called like the rule.
    Hardly,
    /// It would if a part that is not known were the one of the rule.
    Maybe,
    /// By the name of its schema or database, for a rule without a dot.
    Place,
    Yes,
}

fn denies(rule: &str, own: &[Option<String>], wildcard: bool, place: &Place) -> Fit {
    let rule = parts_of(rule);
    let table = own[0].as_deref().unwrap_or_default();
    let fits_table = if wildcard {
        globs_meet(&rule[0], table)
    } else {
        matches_glob(&rule[0], table)
    };
    let [name] = rule.as_slice() else {
        if !fits_table {
            return Fit::No;
        }
        let mut fit = Fit::Yes;
        for (at, pattern) in rule.iter().enumerate().skip(1) {
            match own.get(at).and_then(Option::as_deref) {
                Some(part) if matches_glob(pattern, part) => {}
                Some(_) => return Fit::No,
                None if is_any(pattern) || pattern.is_empty() => {}
                None if !place.has_schemas() && is_any(&rule[0]) => return Fit::No,
                None => fit = Fit::Maybe,
            }
        }
        return fit;
    };
    if fits_table {
        return Fit::Yes;
    }
    if own[1..]
        .iter()
        .flatten()
        .any(|part| matches_glob(name, part))
    {
        return Fit::Place;
    }
    if own[1].is_none() && place.has_schemas() {
        Fit::Hardly
    } else {
        Fit::No
    }
}

fn permits(rule: &str, own: &[Option<String>], wildcard: bool) -> Fit {
    let rule = parts_of(rule);
    let table = own[0].as_deref().unwrap_or_default();
    // `events_*` is within `ev*`, and not within `events_?`.
    if wildcard && rule[0].contains('?') || !matches_glob(&rule[0], table) {
        return Fit::No;
    }
    let mut fit = Fit::Yes;
    for (at, pattern) in rule.iter().enumerate().skip(1) {
        match own.get(at).and_then(Option::as_deref) {
            Some(part) if matches_glob(pattern, part) => {}
            Some(_) => return Fit::No,
            None if is_any(pattern) => {}
            None => fit = Fit::Maybe,
        }
    }
    fit
}

/// The lists of one connection, and where its names are looked up.
#[derive(Debug, Clone, Default)]
pub(super) struct TableRules {
    pub policy: TablePolicy,
    pub place: Place,
}

/// What the lists say to a table.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Ruling {
    Fine,
    Refused(String),
    /// It depends on the schema that a name without one is in. `sure`: refuse
    /// if that cannot be found out.
    Depends {
        why: String,
        sure: bool,
    },
}

fn in_full(own: &[Option<String>]) -> &'static str {
    if own[1].is_none() {
        "Write the name with its schema, as schema.table"
    } else {
        "Write the full name, as database.schema.table"
    }
}

impl TableRules {
    pub fn is_empty(&self) -> bool {
        self.policy.is_empty()
    }

    /// Whether a table of the database's own list may be shown.
    pub fn allows_table(&self, schema: Option<&str>, table: &str) -> bool {
        if self.is_empty() {
            return true;
        }
        if self.policy.unreadable.is_some() {
            return false;
        }
        let schema = schema.filter(|own| !own.is_empty());
        let parts: Vec<String> = [Some(table), schema]
            .into_iter()
            .flatten()
            .map(str::to_string)
            .collect();
        let listed = schema.is_some();
        match self.ruling_on(&parts, false, false, false) {
            Ruling::Fine => true,
            Ruling::Refused(_) => false,
            // An engine that lists no schema has none for a rule to name.
            Ruling::Depends { .. } if listed => false,
            Ruling::Depends { .. } => self.policy.allows_table(None, table),
        }
    }

    pub fn allows_schema(&self, schema: &str) -> bool {
        self.policy.allows_schema_in(schema, &self.place)
    }

    /// The ruling on a table that a tool was given by name.
    pub fn on_parameter(&self, name: &str) -> Ruling {
        if self.is_empty() {
            return Ruling::Fine;
        }
        // Some tools split at every dot, and quote the parts themselves.
        let trim = |c: char| matches!(c, '"' | '`' | '[' | ']') || c.is_whitespace();
        let every: Vec<String> = name
            .rsplit('.')
            .map(|part| part.trim_matches(trim).to_string())
            .collect();
        let parts = parts_of(name);
        let ruling = match self.ruling_on(&every, false, false, false) {
            Ruling::Fine if parts != every => self.ruling_on(&parts, false, false, false),
            ruling => ruling,
        };
        let (schema, table) = split_before(name);
        match ruling {
            Ruling::Refused(_) => ruling,
            _ if self.policy.denied_before(schema, table) => {
                Ruling::Refused(self.refusal(name, None))
            }
            _ => ruling,
        }
    }

    /// The check of a name where nothing can be looked up.
    pub fn check_name(&self, name: &str) -> Result<(), String> {
        self.policy.readable()?;
        match self.on_parameter(name) {
            Ruling::Refused(why) | Ruling::Depends { why, sure: true } => Err(why),
            Ruling::Fine | Ruling::Depends { sure: false, .. } => Ok(()),
        }
    }

    pub fn on(&self, table: &Named, moves: bool) -> Ruling {
        let parts: Vec<String> = table.parts.iter().rev().cloned().collect();
        self.ruling_on(&parts, table.wildcard, moves, table.only_deny)
    }

    /// The ruling on `table` when its schema is `schema`.
    pub fn on_in_schema(&self, table: &Named, schema: &str) -> Ruling {
        let mut parts: Vec<String> = table.parts.iter().rev().cloned().collect();
        parts.resize(parts.len().max(2), String::new());
        parts[1] = schema.to_string();
        self.ruling_on(&parts, table.wildcard, false, table.only_deny)
    }

    fn refusal(&self, name: &str, rule: Option<(&str, Fit)>) -> String {
        let start = format!("refused: table `{name}` is denied by the MCP table policy");
        match rule {
            None => start,
            Some((rule, Fit::Place)) => format!(
                "{start} (rule `{rule}`, which also covers a schema or database of that name). \
                 To mean only tables, the rule has to be `*.{rule}`; the user can change it in \
                 Settings > AI > MCP"
            ),
            Some((rule, _)) => format!("{start} (rule `{rule}`)"),
        }
    }

    /// `parts` from the right.
    fn ruling_on(&self, parts: &[String], wildcard: bool, moves: bool, only_deny: bool) -> Ruling {
        let shown: Vec<&str> = parts.iter().rev().map(String::as_str).collect();
        let shown = shown.join(".");
        let shown = shown.trim_start_matches('.');
        let readings = self.place.readings(parts, moves);
        let mut worst: Option<(&str, Fit)> = None;
        for rule in &self.policy.deny {
            let rule = rule.trim();
            if rule.is_empty() {
                continue;
            }
            for own in &readings {
                let fit = denies(rule, own, wildcard, &self.place);
                if fit > worst.map_or(Fit::No, |(_, fit)| fit) {
                    worst = Some((rule, fit));
                }
            }
        }
        if let Some((_, Fit::Yes | Fit::Place)) = worst {
            return Ruling::Refused(self.refusal(shown, worst));
        }
        let mut depends = worst.map(|(rule, fit)| Ruling::Depends {
            why: format!(
                "refused: `{shown}` may be a table that is denied by the MCP table policy (rule \
                 `{rule}`). {}",
                in_full(&readings[0])
            ),
            sure: moves || fit == Fit::Maybe,
        });
        if !self.policy.allow.is_empty() && !only_deny {
            let rules = self
                .policy
                .allow
                .iter()
                .filter(|rule| !rule.trim().is_empty());
            let fits = rules.map(|rule| permits(rule, &readings[0], wildcard));
            match fits.max().unwrap_or(Fit::No) {
                Fit::Yes => {}
                Fit::No => {
                    let some: Vec<&str> = self
                        .policy
                        .allow
                        .iter()
                        .take(5)
                        .map(String::as_str)
                        .collect();
                    return Ruling::Refused(format!(
                        "refused: table `{shown}` is denied by the MCP table policy, which allows \
                         only {}{}",
                        some.join(", "),
                        if self.policy.allow.len() > 5 {
                            ", …"
                        } else {
                            ""
                        }
                    ));
                }
                _ => {
                    depends = Some(Ruling::Depends {
                        why: format!(
                            "refused: the MCP table policy allows tables by their schema or \
                             database, and `{shown}` does not name it. {}",
                            in_full(&readings[0])
                        ),
                        sure: true,
                    });
                }
            }
        }
        depends.unwrap_or(Ruling::Fine)
    }

    /// What a statement that asks the server about its objects may not ask.
    fn on_question(&self, sql: &str, words: &[String]) -> Result<(), String> {
        const LISTS: &[&str] = &[
            "tables", "views", "objects", "table", "columns", "fields", "create", "index",
            "indexes", "keys",
        ];
        let start = "refused: the MCP table policy limits this connection";
        let has = |own: &str| words.iter().any(|word| word.eq_ignore_ascii_case(own));
        let first = words.first().map(|word| word.to_ascii_lowercase());
        let lists_tables = ["tables", "views", "objects"].iter().any(|own| has(own));
        if lists_tables {
            return Err(format!(
                "{start}, and this statement lists all tables. Use list_tables"
            ));
        }
        for rule in self
            .policy
            .deny
            .iter()
            .filter(|rule| !rule.trim().is_empty())
        {
            let parts = parts_of(rule);
            // Of `hr.*`, the schema is the part that tells.
            let tells = parts.iter().find(|part| !is_any(part) && !part.is_empty());
            let hit = match tells {
                None => words.first(),
                Some(part) => words.iter().find(|word| matches_glob(part, word)),
            };
            if let Some(word) = hit {
                return Err(self.refusal(word, Some((rule.trim(), Fit::Yes))));
            }
        }
        // `SHOW server_version` names no table.
        let names_none = first.as_deref() == Some("show") && !LISTS.iter().any(|own| has(own));
        if self.policy.allow.is_empty() || names_none {
            return Ok(());
        }
        let found = extract_table_references_from_sql(sql);
        let allowed = |(schema, table): &(Option<String>, String)| {
            self.allows_table(schema.as_deref(), table)
        };
        if !found.is_empty() && found.iter().all(allowed) {
            return Ok(());
        }
        Err(format!(
            "{start}, and which table this statement asks about is not known. Use describe_table"
        ))
    }

    /// For words of a statement that may be anything: only a deny rule that
    /// they fit by name counts.
    fn on_mention(&self, chain: &str) -> Result<(), String> {
        let parts = parts_of(chain);
        for rule in self.policy.deny.iter().map(|rule| rule.trim()) {
            let pattern = parts_of(rule);
            if rule.is_empty() || parts.len() == 1 && is_any(rule) {
                continue;
            }
            // `hr.*` is broken by `SCHEMA hr` too.
            let whole = match pattern.as_slice() {
                [table, schema, ..] => {
                    is_any(table) && !is_any(schema) && matches_glob(schema, &parts[0])
                }
                _ => false,
            };
            if whole && parts.len() == 1 {
                return Err(self.refusal(chain, Some((rule, Fit::Yes))));
            }
            if is_any(&pattern[0]) && parts.len() == 1 {
                continue;
            }
            for own in self.place.readings(&parts, false) {
                let fit = denies(rule, &own, false, &self.place);
                if fit >= Fit::Maybe {
                    return Err(self.refusal(chain, Some((rule, fit))));
                }
            }
        }
        Ok(())
    }

    /// Refuses `sql` for what is certain, and gives the tables whose ruling
    /// depends on their schema.
    pub fn on_statement(
        &self,
        sql: &str,
        reads: Result<Reads, String>,
    ) -> Result<(Reads, Vec<(Named, Ruling)>), String> {
        self.policy.readable()?;
        // The search from before the reader stays beside it. Its refusal does
        // not know the rule, so the reader's goes first.
        let before = || -> Result<(), String> {
            for (schema, table) in extract_table_references_from_sql(sql) {
                if self.policy.denied_before(schema.as_deref(), &table) {
                    let name = schema.map_or(table.clone(), |schema| format!("{schema}.{table}"));
                    return Err(self.refusal(&name, None));
                }
            }
            Ok(())
        };
        let reads = match reads {
            Ok(reads) => reads,
            Err(why) => {
                before()?;
                return Err(format!(
                    "refused: the MCP table policy limits this connection, and {why}"
                ));
            }
        };
        if let Some(words) = &reads.about {
            self.on_question(sql, words)?;
            before()?;
            return Ok((reads, Vec::new()));
        }
        for chain in &reads.mentions {
            self.on_mention(chain)?;
        }
        // The parser does not report every table of such a statement.
        if !reads.mentions.is_empty()
            && let Some(name) = self.policy.not_allowed_before(sql)
        {
            return Err(self.refusal(&name, None));
        }
        let mut open = Vec::new();
        for table in &reads.tables {
            match self.on(table, reads.moves) {
                Ruling::Fine => {}
                Ruling::Refused(why) => return Err(why),
                ruling => open.push((table.clone(), ruling)),
            }
        }
        before()?;
        Ok((reads, open))
    }

    fn only_denies(&self) -> Self {
        Self {
            policy: TablePolicy {
                allow: Vec::new(),
                ..self.policy.clone()
            },
            place: self.place.clone(),
        }
    }

    /// Whether a deny rule covers `table`, which a view reads.
    pub fn denies(&self, table: &Named) -> bool {
        let ruling = self.only_denies().on(table, false);
        matches!(
            ruling,
            Ruling::Refused(_) | Ruling::Depends { sure: true, .. }
        )
    }

    /// The same, or it would in some schema.
    pub fn may_deny(&self, table: &Named) -> bool {
        self.only_denies().on(table, false) != Ruling::Fine
    }

    /// Whether a deny rule is about a schema or database as a whole.
    pub fn denies_a_whole_schema(&self) -> bool {
        let mut rules = self.policy.deny.iter().map(|rule| parts_of(rule));
        rules.any(|parts| is_any(&parts[0]) && parts[1..].iter().any(|own| !is_any(own)))
    }

    fn rules_without_a_dot(&self) -> impl Iterator<Item = String> + '_ {
        self.policy.deny.iter().filter_map(|rule| {
            let [name] = <[String; 1]>::try_from(parts_of(rule)).ok()?;
            Some(name).filter(|name| !name.is_empty())
        })
    }

    pub fn has_a_rule_without_a_dot(&self) -> bool {
        self.rules_without_a_dot().next().is_some()
    }

    /// Whether a rule without a dot covers a schema or database `name`.
    pub fn denies_place(&self, name: &str) -> bool {
        self.rules_without_a_dot()
            .any(|rule| matches_glob(&rule, name))
    }

    /// A name anywhere in `text` that a deny rule covers.
    pub fn denied_mention(&self, text: &str) -> Option<String> {
        let own = self.only_denies();
        crate::mcp::table_reader::mentions(text)
            .into_iter()
            .find(|name| own.on_mention(name).is_err())
    }
}

/// How a tool parameter was split before: at its last dot.
fn split_before(name: &str) -> (Option<&str>, &str) {
    let trim = |c: char| matches!(c, '"' | '`' | '[' | ']');
    match name.trim().rsplit_once('.') {
        Some((schema, table)) => (
            Some(schema.trim().trim_matches(trim)),
            table.trim().trim_matches(trim),
        ),
        None => (None, name.trim().trim_matches(trim)),
    }
}

/// Why the deny rules refuse a KQL query on `database`, if they do. The query
/// does not say which of its names are tables, so each counts.
///
/// Rules are read from the right: `db.Secret` and `cluster.db.Secret` deny
/// every `Secret`, since a bare name can be in any database. Only `db.*`, a
/// rule for all tables, needs its database: the connection's own, or any other
/// that the query names, since that can be a display name. If the own one is
/// not known, the rule applies.
pub(super) fn kql_refusal(
    deny: &[String],
    database: Option<&str>,
    query: &crate::masking::KqlNames,
) -> Option<String> {
    const DENIED: &str = "is denied by the MCP table policy";
    deny.iter().find_map(|rule| {
        let rule = rule.trim();
        let parts: Vec<&str> = rule
            .split('.')
            .map(|part| part.trim_matches(|c: char| c.is_whitespace() || "[]\"'`".contains(c)))
            .filter(|part| !part.is_empty())
            .collect();
        let (table, place) = parts.split_last()?;
        let names_all_tables = table.chars().all(|c| c == '*');
        if names_all_tables && let Some(place) = place.last() {
            return match (database, &query.elsewhere) {
                (Some(own), _) if matches_glob(place, own) => {
                    Some(format!("database `{own}` {DENIED} (rule `{rule}`)"))
                }
                (_, Some(other)) => Some(format!(
                    "the MCP table policy denies a whole database (rule `{rule}`), and `{other}` \
                     may be another name for it. Query only the connection's own database"
                )),
                (None, None) => Some(format!(
                    "the MCP table policy denies a whole database (rule `{rule}`), and this \
                     connection does not say which one it uses. Give the database"
                )),
                (Some(_), None) => None,
            };
        }
        // A rule without a dot covers a database of that name, too.
        let databases = database.into_iter().chain(query.elsewhere.as_deref());
        if place.is_empty()
            && !names_all_tables
            && let Some(own) = databases.into_iter().find(|own| matches_glob(table, own))
        {
            return Some(format!(
                "database `{own}` {DENIED} (rule `{rule}`, which also covers a database of that \
                 name). To mean only tables, the rule has to be `*.{rule}`; the user can change \
                 it in Settings > AI > MCP"
            ));
        }
        // `['a.b']` is one name.
        let hit = |own: &&String| matches_glob(table, own) || matches_glob(rule, own);
        let name = query.names.iter().find(hit)?;
        Some(format!(
            "`{name}` {DENIED} (rule `{rule}`). A column of that name counts, too, because KQL \
             does not tell them apart"
        ))
    })
}

/// Returns true if `narrow` is subsumed by `broad` (i.e. every table matched by
/// `narrow` is also matched by `broad`).
fn pattern_subsumed_by(narrow: &str, broad: &str) -> bool {
    if narrow.trim().is_empty() || broad.trim().is_empty() {
        return false;
    }
    let (narrow, broad) = (parts_of(narrow), parts_of(broad));
    broad
        .iter()
        .enumerate()
        .all(|(at, broad)| match narrow.get(at) {
            Some(narrow) => matches_glob(broad, narrow),
            None => is_any(broad),
        })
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

/// How a refusal goes on when the lists cannot be read. The app looks for it.
pub(super) const UNREADABLE: &str = "SQLLY cannot read the settings file";

impl TablePolicy {
    pub fn is_empty(&self) -> bool {
        self.allow.is_empty() && self.deny.is_empty() && self.unreadable.is_none()
    }

    /// The lists of a settings file that is there but cannot be read.
    pub fn of_unreadable(file: &std::path::Path) -> Self {
        Self {
            unreadable: Some(file.display().to_string()),
            ..Self::default()
        }
    }

    /// Refuse everything if the lists cannot be read.
    pub fn readable(&self) -> Result<(), String> {
        let Some(file) = &self.unreadable else {
            return Ok(());
        };
        Err(format!(
            "refused: {UNREADABLE} {file}, so it is not known which tables AI may read, and none \
             are allowed. Tell the user to repair the file, or to open Settings > AI > MCP in SQLLY"
        ))
    }

    /// Whether the lists denied a table before they read names from the right.
    fn denied_before(&self, schema: Option<&str>, table: &str) -> bool {
        let mut rules = self.deny.iter();
        rules.any(|rule| matched_before(rule, schema, table))
    }

    /// The table of `sql` that the allow list refused before there was a
    /// reader.
    fn not_allowed_before(&self, sql: &str) -> Option<String> {
        if self.allow.is_empty() {
            return None;
        }
        let found = extract_table_references_from_sql(sql);
        found.into_iter().find_map(|(schema, table)| {
            let mut rules = self.allow.iter();
            if rules.any(|rule| matched_before(rule, schema.as_deref(), &table)) {
                return None;
            }
            Some(schema.map_or(table.clone(), |schema| format!("{schema}.{table}")))
        })
    }

    /// Whether the lists refused `sql` before there was a reader.
    #[cfg(test)]
    pub(super) fn refused_before(&self, sql: &str) -> bool {
        let found = extract_table_references_from_sql(sql);
        let denied = |own: &(Option<String>, String)| self.denied_before(own.0.as_deref(), &own.1);
        found.iter().any(denied) || self.not_allowed_before(sql).is_some()
    }

    /// Returns whether a table is permitted under this policy, on a connection
    /// that is not known. Deny always wins; if `allow` is non-empty, at least
    /// one allow pattern must match.
    pub fn allows_table(&self, schema: Option<&str>, table: &str) -> bool {
        if self.unreadable.is_some() {
            return false;
        }
        let own = [Some(table.to_string()), schema.map(str::to_string), None];
        let place = Place::default();
        let refuses = |rule: &String| {
            let fit = denies(rule, &own, false, &place);
            fit >= Fit::Place
                // With no schema to tell, by a rule that names the table.
                || fit == Fit::Maybe && !is_any(&parts_of(rule)[0])
        };
        let mut deny = self.deny.iter().filter(|rule| !rule.trim().is_empty());
        if deny.any(refuses) {
            return false;
        }
        let mut allow = self.allow.iter().filter(|rule| !rule.trim().is_empty());
        self.allow.is_empty() || allow.any(|rule| permits(rule, &own, false) == Fit::Yes)
    }

    /// Returns whether a schema is permitted under this policy.
    /// Returns `false` if `deny` explicitly denies `schema.*` or `schema`.
    /// If `allow` is non-empty, returns `true` only if at least one allow
    /// pattern could match a table in `schema`.
    pub fn allows_schema(&self, schema: &str) -> bool {
        self.allows_schema_in(schema, &Place::default())
    }

    fn allows_schema_in(&self, schema: &str, place: &Place) -> bool {
        if self.unreadable.is_some() {
            return false;
        }
        let database = |parts: &[String]| match (parts.get(2), place.catalog()) {
            (Some(rule), Some(own)) => matches_glob(rule, own),
            _ => true,
        };
        let denied = self.deny.iter().any(|rule| {
            let parts = parts_of(rule);
            match parts.as_slice() {
                [name] => {
                    let whole = place.catalog().is_some_and(|own| matches_glob(name, own));
                    !name.is_empty() && (whole || matches_glob(name, schema))
                }
                [table, own, ..] => is_any(table) && matches_glob(own, schema) && database(&parts),
                [] => false,
            }
        });
        if denied {
            return false;
        }
        self.allow.is_empty()
            || self.allow.iter().any(|rule| {
                let parts = parts_of(rule);
                match parts.as_slice() {
                    [name] => !name.is_empty(),
                    [_, own, ..] => matches_glob(own, schema) && database(&parts),
                    [] => false,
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

        let unreadable = self.unreadable.clone();
        TablePolicy {
            allow,
            deny,
            unreadable: unreadable.or_else(|| override_policy.unreadable.clone()),
        }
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
    let ctes: std::collections::HashSet<String> = collect_cte_names(&tokens)
        .iter()
        .map(|cte| cte.to_ascii_lowercase())
        .collect();
    let mut seen = std::collections::HashSet::new();
    let mut results: Vec<(Option<String>, String)> = Vec::new();
    let mut skip_from_paren_depths: Vec<usize> = Vec::new();
    let mut paren_depth = 0usize;

    let mut push_ref = |r: (Option<String>, String)| {
        if r.0.is_none() && ctes.contains(&r.1.to_ascii_lowercase()) {
            return;
        }
        if seen.insert(r.clone()) {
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
    fn a_kql_rule_is_read_from_the_right() {
        let refusal = |rule: &str, database: Option<&str>, names: &[&str], elsewhere: &str| {
            let query = crate::masking::KqlNames {
                names: names.iter().map(ToString::to_string).collect(),
                elsewhere: Some(elsewhere.to_string()).filter(|own| !own.is_empty()),
            };
            kql_refusal(&[rule.to_string()], database, &query)
        };
        let broken = |rule: &str, database: Option<&str>, names: &[&str]| {
            refusal(rule, database, names, "").is_some()
        };
        let app = Some("app");
        for rule in [
            "Secret",
            "sec*",
            "app.Secret",
            "other.Secret",
            "c.app.Secret",
            "[app].[Secret]",
            " *.secret ",
            "app.Sec?et",
            "*",
            "app.*",
            "c.app.*",
            "*.*",
        ] {
            assert!(broken(rule, app, &["T", "Secret"]), "{rule}");
            assert!(broken(rule, None, &["Secret"]), "{rule}");
        }
        for rule in ["Secret", "app.Secret", "hr.*", "Sec", "", ".", "Secret.x"] {
            assert!(!broken(rule, app, &["T", "Secrets"]), "{rule}");
        }
        assert!(!broken("hr.*", app, &["hr", "T"]), "a column `hr`");
        for other in ["hr", "People and pay"] {
            let said = refusal("hr.*", app, &["T"], other).expect(other);
            assert!(said.contains(other), "{said}");
        }
        let said = refusal("app.*", app, &["T"], "").unwrap();
        assert!(said.contains("database `app` is denied"), "{said}");
        assert!(broken("hr.*", None, &["T"]), "the database is not known");
        assert!(broken("a.b", app, &["a.b"]), "one name with a dot");
    }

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
            ..TablePolicy::default()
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
            ..TablePolicy::default()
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
            ..TablePolicy::default()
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
            ..TablePolicy::default()
        };
        let over = TablePolicy {
            allow: vec!["public.orders".into(), "billing.invoices".into()],
            deny: vec!["public.temp_*".into()],
            ..TablePolicy::default()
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
            ..TablePolicy::default()
        };
        let over = TablePolicy {
            allow: vec!["billing.*".into()],
            deny: vec![],
            ..TablePolicy::default()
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
