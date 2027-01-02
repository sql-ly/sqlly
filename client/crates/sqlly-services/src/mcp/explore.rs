//! Schema, query-safety, memory and connection tools for agents, plus what the
//! investigation tools in `mcp::investigate` share. Everything here reads
//! through [`McpHost::read`] or [`McpHost::count`], so one place applies the
//! rules set on a connection.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sqlly_ai::catalog::card::estimate_tokens;
use sqlly_ai::catalog::store::{CatalogStore, SyncCoverage};
use sqlly_ai::catalog::validation::{
    SqlIssueCode, SqlIssueSeverity, SqlValidationOptions, SqlValidationResult, validate_sql,
};
use sqlly_ai::catalog::wire::{
    CatalogColumn, CatalogForeignKey, CatalogObject, CatalogObjectKind, CatalogSource, SourceKind,
};
use sqlly_core::connection::ConnectionProfile;
use sqlly_core::{ConnectionKind, DatabaseType, ObjectKind};
use sqlly_intel::metadata::MetadataQuery;
use sqlly_intel::query::safety::is_single_statement_for;
use sqlly_lang::sqlmodel::Dialect;
use uuid::Uuid;

use super::host::{
    Access, McpHost, PLAN_LEFT_OUT, PlanForAgent, Purpose, Session, Table as Rows, check_read_only,
    default_schema, resolve_connection,
};
use super::memory;
use super::proposals::{Proposal, ProposalKind, new_proposal, write_proposal};
use super::rate_limit::RateClass;
use super::rules::identifiers;
use super::schema_model::{JoinStep, Link, Model, Routine, Table};
use crate::catalog::TenantScopePolicy;
use crate::identifier_quoting::qualified_identifier;
use crate::masking::table_column_is_masked;
use crate::notebook_security::redact::mask_secrets;

/// How long a schema is reused before it is read again.
const SCHEMA_TTL: Duration = Duration::from_secs(60);
/// How long one generated query may run.
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the database may take to explain a statement.
const PLAN_TIMEOUT: Duration = Duration::from_secs(10);
/// Views and routines whose text is read when looking for references.
const MAX_DEFINITIONS: usize = 400;
/// Columns read one table at a time when the engine has no bulk listing.
const MAX_SLOW_TABLES: usize = 200;

type Cached<T> = Mutex<HashMap<(Uuid, String), (Instant, Arc<T>)>>;

#[derive(Default)]
pub(in crate::mcp) struct SchemaCache {
    models: Cached<Model>,
    definitions: Cached<Vec<Definition>>,
}

impl SchemaCache {
    pub fn clear(&self) {
        self.models.lock().unwrap().clear();
        self.definitions.lock().unwrap().clear();
    }
}

/// The text of one view or routine.
pub(in crate::mcp) struct Definition {
    pub schema: String,
    pub name: String,
    pub kind: String,
    pub text: String,
}

fn cached<T>(cache: &Cached<T>, key: &(Uuid, String)) -> Option<Arc<T>> {
    let cache = cache.lock().unwrap();
    let (at, value) = cache.get(key)?;
    (at.elapsed() < SCHEMA_TTL).then(|| value.clone())
}

/// Which connections `list_connections` returns. Every field narrows.
#[derive(Debug, Clone, Default)]
pub struct ConnectionFilter {
    pub environment: Option<String>,
    pub client: Option<String>,
    pub project: Option<String>,
    pub server: Option<String>,
    pub engine: Option<String>,
    pub search: Option<String>,
}

impl ConnectionFilter {
    pub(in crate::mcp) fn matches(&self, profile: &ConnectionProfile) -> bool {
        let has = |wanted: &Option<String>, value: &str| {
            wanted.as_deref().is_none_or(|wanted| {
                value
                    .to_lowercase()
                    .contains(wanted.trim().to_lowercase().as_str())
            })
        };
        has(&self.environment, &environment_name(profile))
            && has(&self.client, profile.client.as_deref().unwrap_or_default())
            && has(
                &self.project,
                profile.project.as_deref().unwrap_or_default(),
            )
            && has(&self.server, &profile.server)
            && has(
                &self.engine,
                &format!(
                    "{:?} {}",
                    profile.database_type,
                    profile.database_type.display_name()
                ),
            )
            && has(
                &self.search,
                &[
                    profile.name.as_str(),
                    profile.server.as_str(),
                    profile.database.as_deref().unwrap_or_default(),
                    profile.client.as_deref().unwrap_or_default(),
                    profile.project.as_deref().unwrap_or_default(),
                ]
                .join(" "),
            )
    }
}

fn allowed(session: &Session, schema: &str, name: &str) -> bool {
    let schema = Some(schema).filter(|schema| !schema.is_empty());
    session.tables.allows_table(schema, name)
}

fn environment_name(profile: &ConnectionProfile) -> String {
    format!("{:?}", profile.environment)
}

/// Run one tool: rate limit, open the connection with its rules, audit.
macro_rules! tool {
    ($host:ident, $name:expr, $connection:expr, $database:expr, $sql:expr, |$session:ident| $body:expr) => {
        $host
            .audited($name, Some($connection), $database, $sql, async {
                $host.check_rate_limit(RateClass::Query)?;
                let $session = $host.session($connection, $database)?;
                let text: Result<String, String> = Box::pin(async { $body }).await;
                text.map(|text| (text, None))
            })
            .await
    };
}
pub(in crate::mcp) use tool;

impl McpHost {
    // ---- shared by the tools ------------------------------------------------

    /// A read SQLLY composed for a tool. It is recorded under the tool's name
    /// in the activity log, like a query the agent wrote.
    pub(in crate::mcp) async fn probe(
        &self,
        session: &Session,
        sql: &str,
        limit: usize,
    ) -> Result<Rows, String> {
        self.recorded(session, sql, Box::pin(self.read(session, sql, limit)))
            .await
    }

    /// Like [`Self::probe`] for a statement that returns only counts.
    pub(in crate::mcp) async fn probe_counts(
        &self,
        session: &Session,
        sql: &str,
    ) -> Result<Rows, String> {
        self.recorded(session, sql, Box::pin(self.count(session, sql)))
            .await
    }

    async fn recorded(
        &self,
        session: &Session,
        sql: &str,
        work: impl Future<Output = Result<Rows, String>>,
    ) -> Result<Rows, String> {
        let id = session.profile.id.0.to_string();
        self.audited(
            "generated_query",
            Some(&id),
            Some(&session.database),
            Some(sql),
            async {
                let rows = tokio::time::timeout(PROBE_TIMEOUT, work)
                    .await
                    .map_err(|_| "the query took longer than 30 seconds".to_string())??;
                let seen = rows.rows.len();
                Ok((rows, Some(seen)))
            },
        )
        .await
    }

    /// The tables of the database this agent may see, read in bulk and kept
    /// for a minute.
    pub(in crate::mcp) async fn schema(&self, session: &Session) -> Result<Arc<Model>, String> {
        let model = self.whole_schema(session).await?;
        if session.tables.is_empty() {
            return Ok(model);
        }
        Ok(Arc::new(
            model.only(|schema, name| allowed(session, schema, name)),
        ))
    }

    /// The table called `name`. One that the lists deny is refused, not called
    /// unknown, and so is a view that reads it.
    pub(in crate::mcp) async fn find_table(
        &self,
        session: &Session,
        model: &Model,
        name: &str,
    ) -> Result<usize, String> {
        self.check_table_allowed(&session.tables, &session.profile, name)
            .await?;
        model.find(name)
    }

    async fn whole_schema(&self, session: &Session) -> Result<Arc<Model>, String> {
        let key = (session.profile.id.0, session.database.to_lowercase());
        if let Some(model) = cached(&self.schemas.models, &key) {
            return Ok(model);
        }
        let (profile, database) = (&session.profile, session.database.as_str());
        let metadata = &self.services().metadata;
        let fallback = default_schema(profile);
        let mut gaps = Vec::new();
        let tables = metadata
            .list_tables(profile, database, None)
            .await
            .map_err(|error| error.to_string())?;
        let mut names: Vec<(String, String, bool)> = tables
            .into_iter()
            .map(|t| (t.schema.unwrap_or_else(|| fallback.clone()), t.name, false))
            .collect();
        match metadata.list_views(profile, database, None).await {
            Ok(views) => names.extend(
                views
                    .into_iter()
                    .map(|v| (v.schema.unwrap_or_else(|| fallback.clone()), v.name, true)),
            ),
            Err(error) => gaps.push(format!("views could not be listed: {error}")),
        }
        let columns = match metadata.list_all_columns(profile, database).await {
            Ok(columns) => columns,
            Err(_) => {
                if names.len() > MAX_SLOW_TABLES {
                    gaps.push(format!(
                        "this engine lists columns one table at a time; only {MAX_SLOW_TABLES} of {} objects were read",
                        names.len()
                    ));
                }
                let mut columns = Vec::new();
                for (schema, name, _) in names.iter().take(MAX_SLOW_TABLES) {
                    let nodes = metadata
                        .list_columns(profile, database, schema, name)
                        .await
                        .map_err(|error| error.to_string())?;
                    columns.extend(nodes.into_iter().map(|node| {
                        crate::metadata::BulkColumnRow {
                            schema: schema.clone(),
                            object: name.clone(),
                            column: node.name,
                            nullable: node
                                .detail
                                .as_deref()
                                .map(|detail| !detail.to_lowercase().contains("not null")),
                            type_name: node.detail,
                            is_identity: false,
                        }
                    }));
                }
                columns
            }
        };
        let keys = metadata
            .list_primary_keys(profile, database)
            .await
            .unwrap_or_else(|error| {
                gaps.push(format!("primary keys could not be read: {error}"));
                Vec::new()
            });
        let foreign_keys = metadata
            .list_foreign_keys(profile, database)
            .await
            .unwrap_or_else(|error| {
                gaps.push(format!("foreign keys could not be read: {error}"));
                Vec::new()
            });
        let routines = metadata
            .list_programmable_objects(profile, database, None)
            .await
            .map(|nodes| {
                nodes
                    .into_iter()
                    .filter(|node| node.kind != ObjectKind::View)
                    .map(|node| Routine {
                        schema: node.schema.unwrap_or_else(|| fallback.clone()),
                        name: node.name,
                        kind: kind_name(node.kind),
                    })
                    .collect()
            })
            .unwrap_or_else(|error| {
                gaps.push(format!("routines could not be listed: {error}"));
                Vec::new()
            });
        let mut model = Model::build(names, &columns, &keys, &foreign_keys, routines);
        model.gaps = gaps;
        let model = Arc::new(model);
        self.schemas
            .models
            .lock()
            .unwrap()
            .insert(key, (Instant::now(), model.clone()));
        Ok(model)
    }

    /// The text of every view and routine, up to [`MAX_DEFINITIONS`].
    async fn definitions(
        &self,
        session: &Session,
        model: &Model,
    ) -> Result<Arc<Vec<Definition>>, String> {
        let key = (session.profile.id.0, session.database.to_lowercase());
        // The policy can change while the text is cached, so it is not cached
        // when one applies.
        let cacheable = session.tables.is_empty();
        if cacheable && let Some(definitions) = cached(&self.schemas.definitions, &key) {
            return Ok(definitions);
        }
        let views = model
            .tables
            .iter()
            .filter(|t| t.is_view)
            .map(|t| (t.schema.clone(), t.name.clone(), "view".to_string()));
        let routines = model
            .routines
            .iter()
            .map(|r| (r.schema.clone(), r.name.clone(), r.kind.clone()));
        let mut out = Vec::new();
        for (schema, name, kind) in views.chain(routines).take(MAX_DEFINITIONS) {
            let query = MetadataQuery::ObjectDefinition {
                schema: schema.clone(),
                object: name.clone(),
            };
            let text = self
                .services()
                .metadata
                .object_definition_text(&session.profile, &session.database, &query)
                .await;
            if let Ok(Some(text)) = text {
                out.push(Definition {
                    schema,
                    name,
                    kind,
                    text,
                });
            }
        }
        let out = Arc::new(out);
        if cacheable {
            self.schemas
                .definitions
                .lock()
                .unwrap()
                .insert(key, (Instant::now(), out.clone()));
        }
        Ok(out)
    }

    /// Check `sql` against the database's tenant-scoping setting. Required
    /// mode refuses; Warn mode returns a note.
    pub(in crate::mcp) async fn tenant_check(
        &self,
        session: &Session,
        sql: &str,
    ) -> Result<Vec<String>, String> {
        let tenant = &session.tenant;
        if tenant.disabled || !speaks_sql(session.profile.database_type) {
            return Ok(Vec::new());
        }
        let checked = match self.schema(session).await {
            Ok(model) => validate(&model, session, sql, tenant.clone()),
            Err(error) => Err(error),
        };
        judge_tenant_scope(tenant.fail_closed, checked)
    }

    /// Whether one of `tables` has a masked column. Assumes so when a table or
    /// its columns are not known.
    pub(in crate::mcp) async fn any_table_has_masked_columns(
        &self,
        session: &Session,
        tables: &[(Option<String>, String)],
    ) -> bool {
        if tables.is_empty() {
            return false;
        }
        let Ok(model) = self.schema(session).await else {
            return true;
        };
        let own = &session.profile.masking;
        tables.iter().any(|(schema, name)| {
            let mut known = model
                .tables
                .iter()
                .filter(|table| {
                    let schema = schema.as_ref();
                    table.name.eq_ignore_ascii_case(name)
                        && schema.is_none_or(|own| table.schema.eq_ignore_ascii_case(own))
                })
                .peekable();
            known.peek().is_none()
                || known.any(|table| {
                    let masked = |column: &str| {
                        let schema = Some(table.schema.as_str()).filter(|s| !s.is_empty());
                        table_column_is_masked(&session.masking, own, schema, &table.name, column)
                    };
                    table.columns.is_empty()
                        || table.columns.iter().any(|column| masked(&column.name))
                })
        })
    }

    fn saved_terms(&self, session: &Session) -> Vec<(String, String)> {
        memory::recall(
            &memory::memory_path(),
            session.profile.id.0,
            &session.database,
            None,
            self.note_author(),
        )
        .unwrap_or_default()
        .into_iter()
        .map(|note| (note.title, note.text))
        .collect()
    }

    // ---- connections --------------------------------------------------------

    pub async fn list_connection_groups(&self) -> Result<String, String> {
        self.audited("list_connection_groups", None, None, None, async {
            self.check_rate_limit(RateClass::Query)?;
            let store = self.load_store()?;
            self.load_policy().readable()?;
            let visible = self.visible_connections(&store);
            let mut out = Vec::new();
            let mut section =
                |title: &str, value: &dyn Fn(&ConnectionProfile) -> Option<String>| {
                    let mut groups: std::collections::BTreeMap<String, Vec<&str>> =
                        Default::default();
                    for profile in &visible {
                        if let Some(group) = value(profile).filter(|group| !group.trim().is_empty())
                        {
                            groups.entry(group).or_default().push(&profile.name);
                        }
                    }
                    if !groups.is_empty() {
                        out.push(title.to_string());
                        for (group, names) in groups {
                            out.push(format!("  {group}: {}", names.join(", ")));
                        }
                    }
                };
            section("Environments", &|p| Some(environment_name(p)));
            section("Clients", &|p| p.client.clone());
            section("Projects", &|p| p.project.clone());
            section("Servers", &|p| Some(p.server.clone()));
            if out.is_empty() {
                out.push("(no connections exposed by policy)".into());
            }
            Ok((out.join("\n"), None))
        })
        .await
    }

    /// Every rule an agent works under on one connection, in plain words.
    pub async fn connection_rules(
        &self,
        connection: &str,
        database: Option<&str>,
    ) -> Result<String, String> {
        self.audited("get_connection_rules", Some(connection), database, None, async {
            self.check_rate_limit(RateClass::Query)?;
            let store = self.load_store()?;
            let policy = self.load_policy();
            let profile = resolve_connection(&store, connection)?;
            let id = profile.id.0;
            self.effective_table_policy(&policy, id).readable()?;
            if !self.visible_connections(&store).iter().any(|p| p.id == profile.id) {
                return Err("refused: this connection is not open to MCP in Settings ▸ AI ▸ MCP".into());
            }
            let rules = store.effective_rules(profile);
            let access = self.access(&store, &policy, profile);
            let full = policy.allows_full_production_access(id);
            let mut out = vec![format!(
                "{} ({}, {})",
                profile.name,
                profile.database_type.display_name(),
                environment_name(profile)
            )];
            if rules.production {
                out.push(if full {
                    "Production: the user gave agents full access, so the rules below are all that apply.".into()
                } else {
                    "Production: closed unless the user grants break-glass access, which lasts minutes and only covers reading.".to_string()
                });
            }
            out.push(match access {
                Access::NeedsBreakGlass => "Reading: refused, no break-glass access is active.".into(),
                Access::AppOnly => {
                    "Reading: only inside SQLLY, because connecting asks for Touch ID. Use open_in_app.".into()
                }
                _ => format!(
                    "Reading: SELECT only, in a session the database keeps read-only, up to {} rows per call.",
                    policy.max_rows
                ),
            });
            out.push(if rules.production && !full {
                "Changing data: refused on production without full access.".into()
            } else if rules.select_only {
                "Changing data: refused; this connection or one of its groups only allows SELECT.".into()
            } else if rules.approved_changes_only {
                "Changing data: refused; this connection or one of its groups only accepts data changes through an approved change request, which the user makes in SQLLY.".into()
            } else if self.workspace().config.read_only == Some(true) {
                "Changing data: refused; this workspace's .sqlly-mcp.json is read-only.".into()
            } else if !policy.allows_writes() || !policy.allows_writes_on(id) {
                "Changing data: refused; MCP is read-only for this connection.".into()
            } else {
                let mut line =
                    "Changing data: propose_write only; the user confirms each statement in SQLLY.".to_string();
                if rules.ai_review {
                    line.push_str(" SQLLY also reviews it with AI first.");
                }
                if rules.rollback_wrap {
                    line.push_str(" It runs inside a transaction that is rolled back unless unlocked.");
                }
                if rules.touch_id_for_changes {
                    line.push_str(" Touch ID is asked for.");
                }
                line
            });
            let tables = self.effective_table_policy(&policy, id);
            if !tables.allow.is_empty() {
                out.push(format!("Only these tables: {}", tables.allow.join(", ")));
            }
            if !tables.deny.is_empty() {
                out.push(format!("Never these tables: {}", tables.deny.join(", ")));
            }
            let masking = self.load_rules().masking();
            out.push(if masking.enabled {
                let patterns: Vec<&str> = masking
                    .patterns
                    .iter()
                    .chain(&profile.masking.include)
                    .map(|rule| rule.pattern.as_str())
                    .collect();
                let mut line = format!("Masked columns: {}", patterns.join(", "));
                if !profile.masking.exclude.is_empty() {
                    let shown: Vec<&str> = profile
                        .masking
                        .exclude
                        .iter()
                        .map(|rule| rule.pattern.as_str())
                        .collect();
                    line.push_str(&format!("; shown anyway: {}", shown.join(", ")));
                }
                line
            } else {
                "Masked columns: none, masking is off.".into()
            });
            if self.effective_pii_policy(&policy, access == Access::BreakGlass).enabled {
                out.push(
                    "Personal data (emails, card numbers, tokens and the like) is masked as well."
                        .into(),
                );
            }
            if let Some(database) = database.or(profile.database.as_deref()) {
                let shown = place(database);
                let tenant = self.load_rules().tenant_scope(&profile.server, database);
                out.push(if tenant.disabled {
                    format!("Tenant filter on {shown}: not required.")
                } else {
                    let column = tenant
                        .tenant_column_folds
                        .as_ref()
                        .map(|columns| columns.join(", "))
                        .unwrap_or_else(|| "the tenant column".into());
                    let effect = if tenant.fail_closed {
                        "required; a query without it is refused"
                    } else {
                        "expected; a query without it gets a warning"
                    };
                    format!("Tenant filter on {shown}: {column}, {effect}.")
                });
            }
            Ok((out.join("\n"), None))
        })
        .await
    }

    // ---- schema -------------------------------------------------------------

    pub async fn search_schema(
        &self,
        connection: &str,
        database: Option<&str>,
        query: &str,
        limit: usize,
    ) -> Result<String, String> {
        tool!(
            self,
            "search_schema",
            connection,
            database,
            None,
            |session| {
                let model = self.schema(&session).await?;
                let hits = model.search(query, &self.saved_terms(&session), limit.clamp(1, 50));
                if hits.is_empty() {
                    return Ok(format!(
                        "Nothing in the schema matches \"{query}\". Search looks at names and common business synonyms, not at data; try search_across_tables for a value, or tour_database for an overview."
                    ));
                }
                let mut out: Vec<String> = Vec::new();
                for hit in &hits {
                    let table = &model.tables[hit.table];
                    let mut line = format!(
                        "{}{}",
                        table.label(),
                        if table.is_view { " (view)" } else { "" }
                    );
                    if !hit.columns.is_empty() {
                        line.push_str(&format!(" [{}]", hit.columns.join(", ")));
                    }
                    line.push_str(&format!("  because {}", hit.why.join("; ")));
                    out.push(line);
                }
                let asked = super::schema_model::words(query);
                let routines: Vec<String> = model
                    .routines
                    .iter()
                    .filter(|routine| {
                        super::schema_model::words(&routine.name)
                            .iter()
                            .any(|word| word.len() > 2 && asked.contains(word))
                    })
                    .take(10)
                    .map(|routine| {
                        format!("{}.{} ({})", routine.schema, routine.name, routine.kind)
                    })
                    .collect();
                if !routines.is_empty() {
                    out.push(format!("Routines: {}", routines.join(", ")));
                }
                Ok(finish(out, &model))
            }
        )
    }

    pub async fn find_relationships(
        &self,
        connection: &str,
        database: Option<&str>,
        table: Option<&str>,
    ) -> Result<String, String> {
        tool!(
            self,
            "find_relationships",
            connection,
            database,
            None,
            |session| {
                let model = self.schema(&session).await?;
                let only = match table {
                    Some(name) => Some(self.find_table(&session, &model, name).await?),
                    None => None,
                };
                let links: Vec<&Link> = model
                    .links
                    .iter()
                    .filter(|link| only.is_none_or(|t| link.from == t || link.to == t))
                    .collect();
                let mut out: Vec<String> = links
                    .iter()
                    .take(200)
                    .map(|link| model.describe_link(link))
                    .collect();
                if links.len() > 200 {
                    out.push(format!("… {} more; pass table", links.len() - 200));
                }
                if out.is_empty() {
                    out.push("No declared or likely relationships found.".into());
                } else if links.iter().any(|link| !link.declared) {
                    out.push(
                    "Inferred links are guesses from names and types. check_referential_integrity with include_soft_fks checks them against the data."
                        .into(),
                );
                }
                Ok(finish(out, &model))
            }
        )
    }

    pub async fn plan_joins(
        &self,
        connection: &str,
        database: Option<&str>,
        tables: &[String],
    ) -> Result<String, String> {
        tool!(self, "plan_joins", connection, database, None, |session| {
            if tables.len() < 2 {
                return Err("name at least two tables to join".into());
            }
            let model = self.schema(&session).await?;
            let mut wanted = Vec::new();
            for name in tables {
                let table = self.find_table(&session, &model, name).await?;
                if !wanted.contains(&table) {
                    wanted.push(table);
                }
            }
            let steps = model.plan_joins(&wanted).map_err(|missing| {
                let names: Vec<String> = missing.iter().map(|t| model.tables[*t].label()).collect();
                format!(
                    "no relationship connects {} to the others, declared or inferred",
                    names.join(", ")
                )
            })?;
            Ok(finish(
                vec![describe_join_plan(
                    &model,
                    session.profile.database_type,
                    wanted[0],
                    &steps,
                )],
                &model,
            ))
        })
    }

    /// The smallest useful slice of the schema for one task, within `budget`
    /// tokens.
    pub async fn task_context(
        &self,
        connection: &str,
        database: Option<&str>,
        task: &str,
        budget: usize,
    ) -> Result<String, String> {
        tool!(
            self,
            "get_task_context",
            connection,
            database,
            None,
            |session| {
                let budget = budget.clamp(256, 8_000);
                let model = self.schema(&session).await?;
                let terms = self.saved_terms(&session);
                let hits = model.search(task, &terms, 8);
                if hits.is_empty() {
                    return Ok("No table matches this task by name. Try tour_database.".to_string());
                }
                let mut out = vec![format!(
                    "{} {} for: {task}",
                    session.profile.database_type.display_name(),
                    place(&session.database)
                )];
                let lower = task.to_lowercase();
                for (title, text) in &terms {
                    if lower.contains(&title.to_lowercase()) {
                        out.push(format!("note: {title}: {text}"));
                    }
                }
                // The closest matches, plus the best table for each word of the
                // task that those leave uncovered, then whatever joins them.
                let best = hits[0].score;
                let mut chosen: Vec<usize> = Vec::new();
                let mut covered: std::collections::HashSet<(bool, &String)> = Default::default();
                for hit in &hits {
                    let words = || {
                        let named = hit.named.iter().map(|word| (true, word));
                        named.chain(hit.matched.iter().map(|word| (false, word)))
                    };
                    let new_word = words().any(|word| !covered.contains(&word));
                    if !model.tables[hit.table].is_view
                        && chosen.len() < 5
                        && (new_word || hit.score * 2.0 >= best)
                    {
                        chosen.push(hit.table);
                        covered.extend(words());
                    }
                }
                if chosen.is_empty() {
                    chosen.push(hits[0].table);
                }
                let mut joins = Vec::new();
                for table in chosen.clone().into_iter().skip(1) {
                    if let Ok(steps) = model.plan_joins(&[chosen[0], table]) {
                        for step in steps {
                            let link = &model.links[step.link];
                            let line = format!("join: {}", model.describe_link(link));
                            if !joins.contains(&line) {
                                joins.push(line);
                            }
                            if !chosen.contains(&step.added) {
                                chosen.push(step.added);
                            }
                        }
                    }
                }
                let mut spent = estimate_tokens(&out.join("\n"));
                let mut left_out = Vec::new();
                for table in chosen {
                    let matched = hits
                        .iter()
                        .find(|hit| hit.table == table)
                        .map(|hit| hit.columns.clone())
                        .unwrap_or_default();
                    let full = describe_columns(&model, table, None);
                    let short = describe_columns(&model, table, Some(&matched));
                    let line = [full, short]
                        .into_iter()
                        .find(|line| spent + estimate_tokens(line) <= budget);
                    match line {
                        Some(line) => {
                            spent += estimate_tokens(&line);
                            out.push(line);
                        }
                        None => left_out.push(model.tables[table].label()),
                    }
                }
                for line in joins {
                    let cost = estimate_tokens(&line);
                    if spent + cost > budget {
                        break;
                    }
                    spent += cost;
                    out.push(line);
                }
                if !left_out.is_empty() {
                    out.push(format!("over budget: {}", left_out.join(", ")));
                }
                let whole: usize = (0..model.tables.len())
                    .map(|t| estimate_tokens(&describe_columns(&model, t, None)))
                    .sum();
                out.push(format!(
                    "about {spent} tokens; the whole schema is about {whole}"
                ));
                Ok(finish(out, &model))
            }
        )
    }

    /// What an object is made of and what depends on it.
    pub async fn trace_object(
        &self,
        connection: &str,
        database: Option<&str>,
        object: &str,
    ) -> Result<String, String> {
        tool!(
            self,
            "trace_object",
            connection,
            database,
            None,
            |session| {
                self.check_table_allowed(&session.tables, &session.profile, object)
                    .await?;
                let model = self.schema(&session).await?;
                let definitions = self.definitions(&session, &model).await?;
                let bare = bare_name(object);
                let mut out = Vec::new();
                let table = model.find(object);
                let definition = definitions
                    .iter()
                    .find(|d| d.name.eq_ignore_ascii_case(&bare));
                if table.is_err() && definition.is_none() {
                    return Err(
                        match model
                            .routines
                            .iter()
                            .find(|r| r.name.eq_ignore_ascii_case(&bare))
                        {
                            Some(routine) => format!(
                                "the text of {}.{} could not be read with this login",
                                routine.schema, routine.name
                            ),
                            None => table.unwrap_err(),
                        },
                    );
                }
                if let Ok(table) = table {
                    out.push(describe_columns(&model, table, None));
                    for (_, link) in model.links_of(table) {
                        let direction = if link.from == table {
                            "refers to"
                        } else {
                            "referred to by"
                        };
                        out.push(format!("{direction}: {}", model.describe_link(link)));
                    }
                    for trigger in self.triggers(&session, &model.tables[table]).await {
                        out.push(format!("trigger: {trigger}"));
                    }
                }
                if let Some(definition) = definition {
                    let touched = referenced_tables(&model, &definition.text, &bare);
                    let (writes, reads): (Vec<usize>, Vec<usize>) = touched
                        .into_iter()
                        .partition(|t| writes_to(&definition.text, &model.tables[*t].name));
                    let names = |tables: Vec<usize>| {
                        tables
                            .iter()
                            .map(|t| model.tables[*t].label())
                            .collect::<Vec<_>>()
                            .join(", ")
                    };
                    if !reads.is_empty() {
                        out.push(format!("reads: {}", names(reads)));
                    }
                    if !writes.is_empty() {
                        out.push(format!("writes: {}", names(writes)));
                    }
                }
                let dependents: Vec<String> = definitions
                    .iter()
                    .filter(|d| !d.name.eq_ignore_ascii_case(&bare) && mentions(&d.text, &bare))
                    .map(|d| format!("{}.{} ({})", d.schema, d.name, d.kind))
                    .collect();
                out.push(if dependents.is_empty() {
                    "used by: no view or routine in this database mentions it".into()
                } else {
                    format!("used by: {}", dependents.join(", "))
                });
                if let Some(definition) = definition {
                    out.push(format!(
                        "definition ({}):\n{}",
                        definition.kind,
                        clip(&mask_secrets(&definition.text).0, 12_000)
                    ));
                }
                out.push("Dependents come from names in view and routine text, so dynamic SQL and application code are not covered.".into());
                Ok(finish(out, &model))
            }
        )
    }

    async fn triggers(&self, session: &Session, table: &Table) -> Vec<String> {
        self.services()
            .metadata
            .list_triggers(
                &session.profile,
                &session.database,
                &table.schema,
                &table.name,
            )
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|node| match node.detail {
                Some(detail) if !detail.is_empty() => format!("{} ({detail})", node.name),
                _ => node.name,
            })
            .collect()
    }

    // ---- before running something -------------------------------------------

    /// Judge a statement without running it.
    pub async fn preflight_query(
        &self,
        connection: &str,
        database: Option<&str>,
        sql: &str,
    ) -> Result<String, String> {
        tool!(
            self,
            "preflight_query",
            connection,
            database,
            Some(sql),
            |session| {
                let engine = session.profile.database_type;
                if !engine.is_command_engine() {
                    self.check_sql_tables_allowed(&session.tables, &session.profile, sql)
                        .await?;
                }
                let mut out = Vec::new();
                let read_only = check_read_only(&session.profile, sql);
                out.push(match &read_only {
                Ok(()) => "Reads only: run_readonly_query will accept it.".into(),
                Err(reason) => format!(
                    "Changes something: {}. Only propose_write can carry it, and the user decides.",
                    reason.trim_start_matches("refused: ")
                ),
            });
                if !speaks_sql(engine) {
                    return Ok(out.join("\n"));
                }
                let model = self.schema(&session).await?;
                match validate(&model, &session, sql, session.tenant.clone()) {
                    Ok(result) => {
                        if !result.referenced_objects.is_empty() {
                            let tables: Vec<String> = result
                                .referenced_objects
                                .iter()
                                .map(|object| match &object.namespace {
                                    Some(schema) => format!("{schema}.{}", object.name),
                                    None => object.name.clone(),
                                })
                                .collect();
                            out.push(format!("Tables: {}", tables.join(", ")));
                        }
                        for issue in &result.issues {
                            let level = match issue.severity {
                                SqlIssueSeverity::Error => "problem",
                                SqlIssueSeverity::Info => "info",
                                _ => "warning",
                            };
                            out.push(format!("{level}: {}", issue.message));
                        }
                    }
                    Err(error) => out.push(format!("The schema check did not run: {error}")),
                }
                if session.masking.enabled {
                    let mut hidden: Vec<String> = identifiers(sql)
                        .into_iter()
                        .filter(|name| {
                            crate::masking::should_mask(
                                &session.masking,
                                &session.profile.masking,
                                name,
                                None,
                            )
                        })
                        .collect();
                    hidden.sort();
                    hidden.dedup();
                    if !hidden.is_empty() {
                        out.push(format!("Will come back masked: {}", hidden.join(", ")));
                    }
                }
                // Only a statement that cannot change anything goes near the server.
                if read_only.is_ok() {
                    match self.estimate_plan(&session, sql).await {
                        Ok(lines) => out.extend(lines),
                        Err(reason) => out.push(format!("No estimated plan: {reason}")),
                    }
                }
                Ok(finish(out, &model))
            }
        )
    }

    /// Ask the database how it would run `sql`. Nothing is executed.
    async fn estimate_plan(&self, session: &Session, sql: &str) -> Result<Vec<String>, String> {
        let engine = session.profile.database_type;
        let dialect =
            crate::plan_dialect(engine).ok_or("SQLLY does not read plans on this engine")?;
        // A second statement riding along with an EXPLAIN would run.
        if !is_single_statement_for(engine, sql) {
            return Err("only a single statement can be explained".into());
        }
        if super::broker::needs_app(&session.profile) {
            return Err("this connection is opened through SQLLY; use explain there".into());
        }
        let mut profile = session.profile.clone();
        // SHOWPLAN and EXPLAIN PLAN compile without running and cannot sit
        // inside a read-only wrap. Everywhere else the explain is read-only.
        profile.set_read_only_mode(!matches!(
            engine.connection_kind(),
            ConnectionKind::Tds | ConnectionKind::OracleNet
        ));
        let explain = sqlly_intel::plans::estimated_capture_sql(dialect, sql);
        let work = async {
            let handle = self
                .services()
                .queries
                .execute_full_values(&profile, None, &explain, 64)
                .await
                .map_err(|error| self.error_for_agent(&profile, sql, error.to_string()))?;
            match crate::plan_capture::collect_plan_documents(handle, dialect).await {
                (documents, _) if !documents.is_empty() => Ok(documents),
                (_, Some(message)) => Err(self.error_for_agent(&profile, sql, message)),
                _ => Err("the database returned no plan".to_string()),
            }
        };
        let documents = tokio::time::timeout(PLAN_TIMEOUT, work)
            .await
            .map_err(|_| "the database did not answer in time".to_string())??;
        let mut plans = Vec::new();
        for document in documents {
            match Box::pin(self.plan_for_agent(session, sql, dialect, document)).await {
                PlanForAgent::Whole { doc, plans: none } if none.is_empty() => {
                    sqlly_intel::plans::parse_captured_plan(dialect, &doc)
                        .map_err(|error| format!("the plan could not be read ({error})"))?;
                }
                PlanForAgent::Whole { plans: own, .. } | PlanForAgent::Masked(own) => {
                    plans.extend(own);
                }
                PlanForAgent::LeftOut => return Err(PLAN_LEFT_OUT.into()),
            }
        }
        let mut out = Vec::new();
        for plan in &plans {
            let story =
                sqlly_intel::plans::plan_story(plan, &sqlly_intel::plans::analyze_plan(plan));
            out.push(format!("Plan: {}", story.headline));
            if let Some(bottleneck) = &story.bottleneck {
                out.push(format!("  {}", bottleneck.message));
            }
            for finding in sqlly_intel::plans::findings_for_plan(plan).iter().take(5) {
                out.push(format!("  finding: {}", finding.summary));
                out.push(format!("    next: {}", finding.action));
                if let Some(sql) = &finding.action_sql {
                    out.push(format!("    sql: {}", sql.trim()));
                }
            }
        }
        if out.is_empty() {
            return Err("the database returned no plan".into());
        }
        Ok(out)
    }

    /// What a change to `table` would reach.
    pub async fn blast_radius(
        &self,
        connection: &str,
        database: Option<&str>,
        table: &str,
        filter: Option<&str>,
    ) -> Result<String, String> {
        tool!(
            self,
            "blast_radius",
            connection,
            database,
            filter,
            |session| {
                require_sql(&session)?;
                let engine = session.profile.database_type;
                let model = self.schema(&session).await?;
                let target = self.find_table(&session, &model, table).await?;
                let info = &model.tables[target];
                let condition = filter.map(str::trim).filter(|f| !f.is_empty());
                if let Some(condition) = condition {
                    check_fragment(engine, condition)?;
                }
                let from = quoted(engine, info);
                let matching = match condition {
                    Some(condition) => format!("SELECT COUNT(*) FROM {from} WHERE ({condition})"),
                    None => format!("SELECT COUNT(*) FROM {from}"),
                };
                let rows = self.probe_counts(&session, &matching).await?;
                let mut out = vec![match condition {
                    Some(condition) => {
                        format!("{} in {} match: {condition}", rows_of(&rows), info.label())
                    }
                    None => format!(
                        "{} in {}: the whole table, no filter given",
                        rows_of(&rows),
                        info.label()
                    ),
                }];
                let mut notes = rows.notes;
                let children: Vec<&Link> = model
                    .links
                    .iter()
                    .filter(|link| link.to == target && link.from != target)
                    .collect();
                for link in &children {
                    let child = &model.tables[link.from];
                    let on: Vec<String> = link
                        .from_columns
                        .iter()
                        .zip(&link.to_columns)
                        .map(|(from, to)| {
                            format!(
                                "t.{} = c.{}",
                                engine.quote_identifier(to),
                                engine.quote_identifier(from)
                            )
                        })
                        .collect();
                    // The filter's own column names resolve inside the subquery.
                    let mut inner = format!("SELECT 1 FROM {from} t WHERE {}", on.join(" AND "));
                    if let Some(condition) = condition {
                        inner.push_str(&format!(" AND ({condition})"));
                    }
                    let sql = format!(
                        "SELECT COUNT(*) FROM {} c WHERE EXISTS ({inner})",
                        quoted(engine, child)
                    );
                    let counted = match self.probe_counts(&session, &sql).await {
                        Ok(rows) => {
                            notes.extend(rows.notes.clone());
                            rows_of(&rows)
                        }
                        Err(error) => format!("uncounted rows ({error})"),
                    };
                    let effect = if link.declared {
                        "the foreign key will block a delete or cascade it"
                    } else {
                        "no foreign key, so these would be left pointing at nothing"
                    };
                    out.push(format!(
                        "{counted} in {} refer to them by {}; {effect}",
                        child.label(),
                        link.from_columns.join(", ")
                    ));
                }
                if children.is_empty() {
                    out.push("No table refers to this one.".into());
                }
                for trigger in self.triggers(&session, info).await {
                    out.push(format!("trigger that may fire: {trigger}"));
                }
                let definitions = self.definitions(&session, &model).await?;
                let dependents: Vec<String> = definitions
                    .iter()
                    .filter(|d| mentions(&d.text, &info.name))
                    .map(|d| format!("{}.{} ({})", d.schema, d.name, d.kind))
                    .collect();
                if !dependents.is_empty() {
                    out.push(format!(
                        "views and routines that use it: {}",
                        dependents.join(", ")
                    ));
                }
                notes.sort();
                notes.dedup();
                out.extend(notes.into_iter().map(|note| format!("note: {note}")));
                out.push("Nothing was changed.".into());
                Ok(finish(out, &model))
            }
        )
    }

    // ---- memory -------------------------------------------------------------

    pub async fn remember(
        &self,
        connection: &str,
        database: Option<&str>,
        title: &str,
        text: &str,
    ) -> Result<String, String> {
        tool!(self, "remember", connection, database, None, |session| {
            crate::pending_reset::may_save()?;
            let note = memory::remember(
                &memory::memory_path(),
                session.profile.id.0,
                &session.database,
                title,
                text,
                self.note_author(),
            )?;
            Ok(format!("saved as {}: {}", note.id, note.title))
        })
    }

    pub async fn recall(
        &self,
        connection: &str,
        database: Option<&str>,
        about: Option<&str>,
    ) -> Result<String, String> {
        tool!(self, "recall", connection, database, None, |session| {
            let notes = memory::recall(
                &memory::memory_path(),
                session.profile.id.0,
                &session.database,
                about,
                self.note_author(),
            )?;
            Ok(if notes.is_empty() {
                "(nothing saved for this database)".into()
            } else {
                notes
                    .iter()
                    .map(|note| {
                        format!(
                            "{}: {}  (id {}, saved {})",
                            note.title,
                            note.text,
                            note.id,
                            note.saved_at.format("%Y-%m-%d")
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            })
        })
    }

    pub async fn forget(&self, connection: &str, id: Uuid) -> Result<String, String> {
        self.audited("forget", Some(connection), None, None, async {
            self.check_rate_limit(RateClass::Query)?;
            let (profile, _) = self.resolve_runtime_profile(connection, None, Purpose::Open)?;
            if memory::forget(&memory::memory_path(), profile.id.0, id, self.note_author())? {
                Ok(("forgotten".to_string(), None))
            } else {
                Err("no note with that id on this connection".into())
            }
        })
        .await
    }

    // ---- SQLLY's own windows ------------------------------------------------

    fn hand_to_app(
        &self,
        kind: ProposalKind,
        connection: &str,
        database: Option<&str>,
        fill: impl FnOnce(&mut Proposal) -> Result<(), String>,
    ) -> Result<(Proposal, Option<usize>), String> {
        self.check_rate_limit(RateClass::Query)?;
        let (profile, database) =
            self.resolve_runtime_profile(connection, database, Purpose::Open)?;
        let mut proposal = new_proposal(
            kind,
            profile.id.0,
            Some(database).filter(|database| !database.is_empty()),
            None,
        );
        proposal.agent_key = self.agent_key();
        fill(&mut proposal)?;
        write_proposal(&proposal)?;
        Ok((proposal, None))
    }

    pub async fn open_diagram(
        &self,
        connection: &str,
        database: Option<&str>,
        tables: &[String],
        related: bool,
        title: Option<&str>,
    ) -> Result<Proposal, String> {
        // Checking names needs a read; a connection only the app can open
        // skips it and the app ignores what it cannot find.
        let mut labels: Vec<String> = tables.to_vec();
        let mut expanded_locally = false;
        if !tables.is_empty()
            && let Ok(session) = self.session(connection, database)
            && let Ok(model) = self.schema(&session).await
        {
            let mut wanted = Vec::new();
            for name in tables {
                wanted.push(self.find_table(&session, &model, name).await?);
            }
            if related {
                for table in wanted.clone() {
                    for (_, link) in model.links_of(table) {
                        for end in [link.from, link.to] {
                            if !wanted.contains(&end) {
                                wanted.push(end);
                            }
                        }
                    }
                }
                expanded_locally = true;
            }
            labels = wanted.iter().map(|t| model.tables[*t].label()).collect();
        }
        self.audited_sync("open_diagram", Some(connection), database, None, || {
            self.hand_to_app(ProposalKind::Diagram, connection, database, |proposal| {
                let store = self.load_store()?;
                let mut profile = resolve_connection(&store, connection)?.clone();
                if let Some(database) = database.filter(|name| !name.is_empty()) {
                    let database = crate::mcp::agent_database::chosen(&profile, database)?;
                    profile.database = Some(database);
                }
                let rules = self.table_rules(&self.load_policy(), &profile);
                for table in &labels {
                    rules.check_name(table)?;
                }
                proposal.tables = labels;
                proposal.include_related = related && !expanded_locally;
                proposal.title = title.map(str::to_string);
                Ok(())
            })
        })
    }

    /// Show one query's result in a window of its own. `directives` are the
    /// `-- sqlly …` lines that pick and configure the view.
    pub async fn open_result_window(
        &self,
        connection: &str,
        database: Option<&str>,
        sql: &str,
        directives: &[String],
        title: Option<&str>,
    ) -> Result<Proposal, String> {
        self.audited(
            "open_result_window",
            Some(connection),
            database,
            Some(sql),
            async {
                if let Ok(session) = self.session(connection, database) {
                    self.tenant_check(&session, sql).await?;
                }
                let store = self.load_store()?;
                let profile = resolve_connection(&store, connection)?;
                let mut profile = profile.clone();
                if let Some(database) = database.filter(|name| !name.is_empty()) {
                    let database = crate::mcp::agent_database::chosen(&profile, database)?;
                    profile.database = Some(database);
                }
                let tables = self.table_rules(&self.load_policy(), &profile);
                if profile.database_type.is_kql() {
                    let database = profile.database.as_deref().unwrap_or_default();
                    super::kusto::check_proposed_tables(&tables, database, sql)?;
                } else {
                    self.check_sql_tables_allowed(&tables, &profile, sql).await?;
                }
                self.hand_to_app(ProposalKind::Results, connection, database, |proposal| {
                    let store = self.load_store()?;
                    let profile = resolve_connection(&store, connection)?;
                    if store.effective_rules(profile).touch_id_to_connect {
                        return Err(
                            "refused: this connection asks for Touch ID before connecting, so only SQLLY can run queries on it; use open_in_app"
                                .into(),
                        );
                    }
                    check_read_only(profile, sql)?;
                    let mut text = directives.join("\n");
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(sql);
                    proposal.sql = Some(text);
                    proposal.title = title.map(str::to_string);
                    Ok(())
                })
            },
        )
        .await
    }

    pub fn run_app_command(&self, connection: &str, command: &str) -> Result<Proposal, String> {
        self.audited_sync("run_app_command", Some(connection), None, None, || {
            if !super::app_commands::is_allowed(command) {
                return Err(format!(
                    "refused: {command} is not a command agents can run; call list_app_commands"
                ));
            }
            self.hand_to_app(ProposalKind::Command, connection, None, |proposal| {
                proposal.command = Some(command.to_string());
                Ok(())
            })
        })
    }
}

/// Whether the engine runs SQL that the generated queries are written in.
fn speaks_sql(engine: DatabaseType) -> bool {
    !matches!(
        engine.connection_kind(),
        ConnectionKind::Resp
            | ConnectionKind::KustoHttp
            | ConnectionKind::DocStore
            | ConnectionKind::AnalysisServicesHttp
    )
}

pub(in crate::mcp) fn require_sql(session: &Session) -> Result<(), String> {
    let engine = session.profile.database_type;
    if speaks_sql(engine) {
        Ok(())
    } else {
        Err(format!(
            "this tool writes SQL, and {} does not speak it; use run_readonly_query",
            engine.display_name()
        ))
    }
}

fn judge_tenant_scope(
    required: bool,
    checked: Result<SqlValidationResult, String>,
) -> Result<Vec<String>, String> {
    let result = match checked {
        Ok(result) => result,
        Err(error) if required => {
            return Err(format!(
                "refused: this database requires a tenant filter and the query could not be checked ({error})"
            ));
        }
        Err(error) => {
            return Ok(vec![format!(
                "the tenant filter could not be checked: {error}"
            )]);
        }
    };
    let missing: Vec<&str> = result
        .issues
        .iter()
        .filter(|issue| issue.code == SqlIssueCode::TenantScopeMissingPredicate)
        .map(|issue| issue.message.as_str())
        .collect();
    if required {
        if !missing.is_empty() {
            return Err(format!("refused: {}", missing.join("; ")));
        }
        // A reference the check could not resolve may hide a tenant table.
        let unsure = result.issues.iter().find(|issue| {
            matches!(
                issue.code,
                SqlIssueCode::ParseError
                    | SqlIssueCode::UnresolvedTable
                    | SqlIssueCode::AmbiguousTable
                    | SqlIssueCode::CrossDatabaseReference
                    | SqlIssueCode::LexicalAmbiguity
                    | SqlIssueCode::ChangeInsideStatement
            )
        });
        if let Some(issue) = unsure {
            return Err(format!(
                "refused: this database requires a tenant filter and the query could not be checked ({})",
                issue.message
            ));
        }
    }
    Ok(missing.into_iter().map(str::to_string).collect())
}

/// Check `sql` against the schema without running it.
fn validate(
    model: &Model,
    session: &Session,
    sql: &str,
    tenant: TenantScopePolicy,
) -> Result<SqlValidationResult, String> {
    let objects: Vec<CatalogObject> = model
        .tables
        .iter()
        .enumerate()
        .map(|(index, table)| CatalogObject {
            schema: Some(table.schema.clone()),
            name: table.name.clone(),
            kind: if table.is_view {
                CatalogObjectKind::View
            } else {
                CatalogObjectKind::Table
            },
            columns: table
                .columns
                .iter()
                .zip(1..)
                .map(|(column, ordinal)| CatalogColumn {
                    name: column.name.clone(),
                    type_name: Some(column.type_name.clone()),
                    ordinal,
                    nullable: column.nullable,
                })
                .collect(),
            primary_key: table.primary_key.clone(),
            foreign_keys: model
                .links
                .iter()
                .filter(|link| link.declared && link.from == index)
                .map(|link| CatalogForeignKey {
                    columns: link.from_columns.clone(),
                    target_schema: Some(model.tables[link.to].schema.clone()),
                    target_table: model.tables[link.to].name.clone(),
                    target_columns: link.to_columns.clone(),
                })
                .collect(),
            parameters: Vec::new(),
            definition: None,
            source: CatalogSource {
                kind: SourceKind::Database,
                path: None,
                create_date: None,
                modify_date: None,
            },
        })
        .collect();
    let store = CatalogStore::open_in_memory().map_err(|error| error.to_string())?;
    store
        .sync_with_coverage(&objects, SyncCoverage::FullSource)
        .map_err(|error| error.to_string())?;
    let engine = session.profile.database_type;
    validate_sql(
        &store,
        sql,
        &SqlValidationOptions {
            dialect: engine.family(),
            engine: Some(engine),
            default_database: Some(session.database.clone()),
            default_schema: Some(default_schema(&session.profile)),
            allow_multiple_statements: false,
            require_tenant_filter: !tenant.disabled,
            fail_closed_tenant_filter: tenant.fail_closed,
            tenant_column_folds: tenant.tenant_column_folds,
            flag_unconstrained_mutations: true,
        },
    )
    .map_err(|error| error.to_string())
}

// ---- text helpers -----------------------------------------------------------

pub(in crate::mcp) fn quoted(engine: DatabaseType, table: &Table) -> String {
    qualified_identifier(engine, Some(table.schema.as_str()), &table.name)
}

/// `SELECT … LIMIT n` the way this engine writes it.
pub(in crate::mcp) fn limited(
    engine: DatabaseType,
    columns: &str,
    rest: &str,
    limit: usize,
) -> String {
    match engine.family() {
        Dialect::SqlServer => format!("SELECT TOP ({limit}) {columns} {rest}"),
        Dialect::Oracle => {
            format!("SELECT {columns} {rest} FETCH FIRST {limit} ROWS ONLY")
        }
        _ => format!("SELECT {columns} {rest} LIMIT {limit}"),
    }
}

pub(in crate::mcp) fn first_number(rows: &Rows) -> String {
    rows.rows
        .first()
        .and_then(|row| row.first())
        .cloned()
        .unwrap_or_else(|| "0".into())
}

fn rows_of(rows: &Rows) -> String {
    match first_number(rows).as_str() {
        "1" => "1 row".into(),
        count => format!("{count} rows"),
    }
}

pub(in crate::mcp) fn count_of(count: usize, thing: &str) -> String {
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} {thing}{plural}")
}

/// A database's name; for one kept in a file, the file's name.
pub(in crate::mcp) fn place(database: &str) -> String {
    database
        .rsplit(['/', '\\'])
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or(database)
        .to_string()
}

/// Refuse a piece of SQL that could step outside the spot it is placed in.
/// Counts are not masked, so nothing may add a column or a second SELECT.
pub(in crate::mcp) fn check_fragment(engine: DatabaseType, text: &str) -> Result<(), String> {
    let refuse = |what: &str| {
        Err(format!(
            "refused: {what} cannot be used inside \"{}\"; run the whole query with run_readonly_query instead",
            clip(text, 80)
        ))
    };
    let brackets = matches!(engine.family(), Dialect::SqlServer | Dialect::Sqlite);
    let mut depth = 0i32;
    let mut word = String::new();
    let mut quote: Option<char> = None;
    let mut previous = ' ';
    for c in text.chars().chain([' ']) {
        // Engines disagree on what a backslash does inside a string.
        if c == '\\' {
            return refuse("a backslash");
        }
        if let Some(end) = quote {
            if c == end {
                quote = None;
            }
            previous = ' ';
            continue;
        }
        if c.is_alphanumeric() || c == '_' {
            word.push(c.to_ascii_lowercase());
        } else {
            if ["union", "intersect", "except", "minus", "into"].contains(&word.as_str()) {
                return refuse(&word.to_uppercase());
            }
            word.clear();
        }
        match c {
            '\'' | '"' | '`' => quote = Some(c),
            '[' if brackets => quote = Some(']'),
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth < 0 {
                    return refuse("an unmatched )");
                }
            }
            ';' => return refuse("a semicolon"),
            '$' => return refuse("a $ outside quotes"),
            '#' if engine.family() == Dialect::MySql => return refuse("a comment"),
            '-' if previous == '-' => return refuse("a comment"),
            '*' if previous == '/' => return refuse("a comment"),
            _ => {}
        }
        previous = c;
    }
    if quote.is_some() {
        return refuse("an unfinished quote");
    }
    if depth != 0 {
        return refuse("an unmatched (");
    }
    Ok(())
}

pub(in crate::mcp) fn finish(mut out: Vec<String>, model: &Model) -> String {
    out.extend(model.gaps.iter().map(|gap| format!("note: {gap}")));
    out.join("\n")
}

/// `schema.table(col type, …)`; with `only`, just the key, link and named
/// columns plus a count of the rest.
pub(in crate::mcp) fn describe_columns(
    model: &Model,
    table: usize,
    only: Option<&[String]>,
) -> String {
    let info = &model.tables[table];
    let linked: Vec<&String> = model
        .links
        .iter()
        .filter(|link| link.from == table)
        .flat_map(|link| &link.from_columns)
        .collect();
    let mut left_out = 0;
    let columns: Vec<String> = info
        .columns
        .iter()
        .filter(|column| {
            let keep = only.is_none_or(|only| {
                only.contains(&column.name)
                    || info.primary_key.contains(&column.name)
                    || linked.contains(&&column.name)
            });
            left_out += usize::from(!keep);
            keep
        })
        .map(|column| {
            let mut text = format!("{} {}", column.name, column.type_name)
                .trim()
                .to_string();
            if info.primary_key.contains(&column.name) {
                text.push_str(" pk");
            }
            text
        })
        .collect();
    let rest = if left_out > 0 {
        format!(", … {left_out} more")
    } else {
        String::new()
    };
    format!("{}({}{rest})", info.label(), columns.join(", "))
}

/// The join as SQL, then what to watch for.
pub(in crate::mcp) fn describe_join_plan(
    model: &Model,
    engine: DatabaseType,
    root: usize,
    steps: &[JoinStep],
) -> String {
    let alias = |table: usize| {
        let position = if table == root {
            0
        } else {
            steps
                .iter()
                .position(|step| step.added == table)
                .map_or(0, |i| i + 1)
        };
        format!("t{}", position + 1)
    };
    let mut sql = format!(
        "FROM {} {}",
        quoted(engine, &model.tables[root]),
        alias(root)
    );
    let mut notes = Vec::new();
    for step in steps {
        let link = &model.links[step.link];
        let on: Vec<String> = link
            .from_columns
            .iter()
            .zip(&link.to_columns)
            .map(|(from, to)| {
                format!(
                    "{}.{} = {}.{}",
                    alias(link.from),
                    engine.quote_identifier(from),
                    alias(link.to),
                    engine.quote_identifier(to)
                )
            })
            .collect();
        sql.push_str(&format!(
            "\n{} {} {} ON {}",
            if step.optional { "LEFT JOIN" } else { "JOIN" },
            quoted(engine, &model.tables[step.added]),
            alias(step.added),
            on.join(" AND ")
        ));
        let (known, added) = (
            &model.tables[step.known].name,
            &model.tables[step.added].name,
        );
        if step.multiplies {
            notes.push(format!(
                "{added} can hold many rows per {known}, so {known} rows repeat. Aggregate {added} first if you sum anything from {known}."
            ));
        }
        if !link.declared {
            notes.push(format!(
                "{known} to {added} is inferred ({:.0}% confidence), not a declared foreign key.",
                link.confidence * 100.0
            ));
        }
        let others = model
            .links
            .iter()
            .filter(|other| {
                (other.from, other.to) == (link.from, link.to)
                    && other.from_columns != link.from_columns
            })
            .map(|other| other.from_columns.join(", "))
            .collect::<Vec<_>>();
        if !others.is_empty() {
            notes.push(format!(
                "{} also links to {} by {}; check which one you mean.",
                model.tables[link.from].name,
                model.tables[link.to].name,
                others.join(" and ")
            ));
        }
    }
    if steps.iter().filter(|step| step.multiplies).count() > 1 {
        notes.push(
            "More than one join multiplies rows, so totals across them will be too high.".into(),
        );
    }
    if steps.iter().any(|step| step.optional) {
        notes.push(
            "LEFT JOIN keeps rows with no match; use JOIN if you only want complete ones.".into(),
        );
    }
    let mut out = sql;
    for note in notes {
        out.push_str(&format!("\n- {note}"));
    }
    out
}

fn kind_name(kind: ObjectKind) -> String {
    match kind {
        ObjectKind::StoredProcedure => "procedure".into(),
        ObjectKind::ScalarFunction | ObjectKind::TableFunction | ObjectKind::AggregateFunction => {
            "function".into()
        }
        other => format!("{other:?}").to_lowercase(),
    }
}

fn bare_name(object: &str) -> String {
    object
        .rsplit('.')
        .next()
        .unwrap_or(object)
        .trim_matches(|c: char| matches!(c, '[' | ']' | '"' | '`') || c.is_whitespace())
        .to_string()
}

fn mentions(text: &str, name: &str) -> bool {
    identifiers(text)
        .iter()
        .any(|word| word.eq_ignore_ascii_case(name))
}

fn referenced_tables(model: &Model, text: &str, except: &str) -> Vec<usize> {
    let words: std::collections::HashSet<String> = identifiers(text)
        .into_iter()
        .map(|word| word.to_lowercase())
        .collect();
    model
        .tables
        .iter()
        .enumerate()
        .filter(|(_, table)| {
            !table.name.eq_ignore_ascii_case(except) && words.contains(&table.name.to_lowercase())
        })
        .map(|(index, _)| index)
        .collect()
}

/// Whether `text` names `table` as the target of a data change.
fn writes_to(text: &str, table: &str) -> bool {
    let words = identifiers(text);
    words.iter().enumerate().any(|(i, word)| {
        if !word.eq_ignore_ascii_case(table) {
            return false;
        }
        // The verb sits before an optional schema and INTO/FROM.
        words[i.saturating_sub(3)..i]
            .iter()
            .rev()
            .find_map(|before| match before.to_ascii_lowercase().as_str() {
                "update" | "into" | "delete" | "merge" | "truncate" => Some(true),
                "select" | "join" | "where" | "and" | "on" | "set" => Some(false),
                _ => None,
            })
            .unwrap_or(false)
    })
}

pub(in crate::mcp) fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let cut: String = text.chars().take(max).collect();
    format!("{cut}…")
}

#[cfg(test)]
mod tests {
    use super::super::schema_model::tests::shop;
    use super::*;

    #[test]
    fn a_join_plan_warns_about_repeated_rows_and_guesses() {
        let model = shop();
        let root = model.find("Customers").unwrap();
        let steps = model
            .plan_joins(&[root, model.find("Products").unwrap()])
            .unwrap();
        let text = describe_join_plan(&model, DatabaseType::SqlServer, root, &steps);
        assert!(
            text.starts_with("FROM [dbo].[Customers] t1\nLEFT JOIN [dbo].[Orders] t2 ON t2.[CustomerID] = t1.[CustomerID]"),
            "{text}"
        );
        assert!(text.contains("so Customers rows repeat"), "{text}");
        assert!(text.contains("is inferred"), "{text}");
        assert!(text.contains("totals across them"), "{text}");
    }

    #[test]
    fn short_column_lists_keep_keys_and_say_what_is_missing() {
        let model = shop();
        let orders = model.find("Orders").unwrap();
        assert_eq!(
            describe_columns(&model, orders, Some(&[])),
            "dbo.Orders(OrderID int pk, CustomerID int, … 1 more)"
        );
    }

    #[test]
    fn writes_are_told_apart_from_reads() {
        let text = "CREATE PROC p AS BEGIN INSERT INTO dbo.Audit (m) SELECT x FROM dbo.Orders o JOIN Customers c ON 1=1; DELETE FROM [dbo].[OrderDetails] WHERE 1=1 END";
        assert!(writes_to(text, "Audit"));
        assert!(writes_to(text, "OrderDetails"));
        assert!(!writes_to(text, "Orders"));
        assert!(!writes_to(text, "Customers"));
    }

    #[test]
    fn fragments_cannot_reach_outside_their_spot() {
        for (engine, text) in [
            (
                DatabaseType::Sqlite,
                "Orders o UNION SELECT ssn FROM people",
            ),
            (DatabaseType::Sqlite, "o.id), MAX(o.ssn"),
            (
                DatabaseType::Postgres,
                "1=1) UNION SELECT ssn FROM people --",
            ),
            (DatabaseType::Postgres, "x = $$'$$ UNION SELECT 1"),
            (DatabaseType::MySql, "1=1 # (("),
            (
                DatabaseType::MySql,
                r"a = 'x\' UNION SELECT ssn FROM people",
            ),
            (DatabaseType::Postgres, "a = [')'] /* ["),
            (DatabaseType::SqlServer, "a = 'x"),
            (DatabaseType::SqlServer, "a = 1; DROP TABLE t"),
        ] {
            assert!(check_fragment(engine, text).is_err(), "{engine:?} {text}");
        }
        for text in [
            "Orders o",
            "JOIN [Order Details] d ON d.OrderID = o.OrderID",
            "c.Name = 'Union; (Square' OR c.Id IN (1, 2)",
            "o.Total - o.Tax > 5",
        ] {
            assert_eq!(
                check_fragment(DatabaseType::SqlServer, text),
                Ok(()),
                "{text}"
            );
        }
    }

    #[test]
    fn limits_follow_the_engine() {
        assert_eq!(
            limited(DatabaseType::SqlServer, "a", "FROM t", 5),
            "SELECT TOP (5) a FROM t"
        );
        assert_eq!(
            limited(DatabaseType::Postgres, "a", "FROM t", 5),
            "SELECT a FROM t LIMIT 5"
        );
    }

    /// A change in parentheses is refused there, though each part names its
    /// tenant.
    #[test]
    fn required_tenant_scope_refuses_a_change_in_parentheses() {
        use sqlly_ai::catalog::validation::{SqlValidationOptions, validate_sql};
        let sql = "WITH a AS (DELETE FROM t WHERE tenant_id = 1 RETURNING 1) SELECT 1";
        for engine in [DatabaseType::Postgres, DatabaseType::DuckDb] {
            let options = SqlValidationOptions {
                dialect: engine.family(),
                engine: Some(engine),
                ..Default::default()
            };
            let store = CatalogStore::open_in_memory().unwrap();
            let mut checked = validate_sql(&store, sql, &options).unwrap();
            checked
                .issues
                .retain(|issue| issue.code == SqlIssueCode::ChangeInsideStatement);
            assert_eq!(checked.issues.len(), 1, "{engine:?}");
            let refused = judge_tenant_scope(true, Ok(checked)).unwrap_err();
            assert!(refused.contains("in parentheses changes data"), "{refused}");
        }
    }

    #[test]
    fn required_tenant_scope_refuses_what_it_cannot_check() {
        assert!(judge_tenant_scope(true, Err("no schema".into())).is_err());
        assert_eq!(
            judge_tenant_scope(false, Err("no schema".into()))
                .unwrap()
                .len(),
            1
        );
    }
}
