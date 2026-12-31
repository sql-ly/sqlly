//! The commands and queries a load sends. Names and values are quoted; what
//! each command destroys is stated by [`IngestMode::destroys`].

use chrono::Duration;
use serde_json::json;

use super::source::{Secrets, StorageSource};
use super::values::ScalarType;
use crate::RawTable;
use crate::text::{entity, string_literal};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnSpec {
    pub name: String,
    pub ty: ScalarType,
}

/// `(['a']:long, ['b']:string)`
pub fn schema_list(columns: &[ColumnSpec]) -> String {
    let list: Vec<String> = columns
        .iter()
        .map(|c| format!("{}:{}", entity(&c.name), c.ty.kql()))
        .collect();
    format!("({})", list.join(", "))
}

pub fn create_table(table: &str, columns: &[ColumnSpec]) -> String {
    format!(".create table {} {}", entity(table), schema_list(columns))
}

pub fn table_schema(table: &str) -> String {
    format!(".show table {} schema as json", entity(table))
}

/// The columns in the answer to [`table_schema`]. `None` when the answer is
/// not a schema or names a type this version does not know.
pub fn read_table_schema(table: &RawTable) -> Option<Vec<ColumnSpec>> {
    let schema = table.json(0, &["Schema"])?;
    schema
        .get("OrderedColumns")?
        .as_array()?
        .iter()
        .map(|column| {
            let ty = ["CslType", "Type"]
                .iter()
                .find_map(|key| ScalarType::parse(column.get(key)?.as_str()?))?;
            Some(ColumnSpec {
                name: column.get("Name")?.as_str()?.to_string(),
                ty,
            })
        })
        .collect()
}

/// Columns out of `a:string, ['b c']:long`, the form schema plugins answer
/// in. `None` when any part does not read.
pub fn parse_schema_text(text: &str) -> Option<Vec<ColumnSpec>> {
    let mut rest = text
        .trim()
        .trim_start_matches('(')
        .trim_end_matches(')')
        .trim();
    let mut columns = Vec::new();
    while !rest.is_empty() {
        let (name, after) = if let Some(body) = rest.strip_prefix("['") {
            let end = body.find("']")?;
            (body[..end].replace("\\'", "'"), &body[end + 2..])
        } else if let Some(body) = rest.strip_prefix("[\"") {
            let end = body.find("\"]")?;
            (body[..end].replace("\\\"", "\""), &body[end + 2..])
        } else {
            let end = rest.find(':')?;
            (rest[..end].trim().to_string(), &rest[end..])
        };
        let after = after.trim_start().strip_prefix(':')?;
        let end = after.find(',').unwrap_or(after.len());
        columns.push(ColumnSpec {
            name,
            ty: ScalarType::parse(&after[..end])?,
        });
        rest = after[end..].trim_start_matches(',').trim();
    }
    (!columns.is_empty()).then_some(columns)
}

/// How long the ingestion service collects files before loading them.
/// <https://learn.microsoft.com/kusto/management/batching-policy>
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BatchingPolicy {
    pub seconds: u32,
    pub items: u32,
    pub megabytes: u32,
}

impl Default for BatchingPolicy {
    fn default() -> Self {
        Self {
            seconds: 300,
            items: 500,
            megabytes: 1024,
        }
    }
}

impl BatchingPolicy {
    pub fn in_range(&self) -> bool {
        (10..=1800).contains(&self.seconds)
            && (1..=25_000).contains(&self.items)
            && (100..=4096).contains(&self.megabytes)
    }

    pub fn command(&self, table: &str) -> String {
        let policy = json!({
            "MaximumBatchingTimeSpan": format!(
                "{:02}:{:02}:{:02}",
                self.seconds / 3600,
                self.seconds % 3600 / 60,
                self.seconds % 60
            ),
            "MaximumNumberOfItems": self.items,
            "MaximumRawDataSizeMB": self.megabytes,
        });
        format!(
            ".alter table {} policy ingestionbatching {}",
            entity(table),
            string_literal(&policy.to_string())
        )
    }
}

pub fn streaming_policy(table: &str) -> String {
    format!(".show table {} policy streamingingestion", entity(table))
}

pub fn database_streaming_policy(database: &str) -> String {
    format!(
        ".show database {} policy streamingingestion",
        entity(database)
    )
}

/// `IsEnabled` in a streaming policy answer; `None` when no policy is set
/// or it does not read.
pub fn read_streaming_policy(table: &RawTable) -> Option<bool> {
    let policy = table.json(0, &["Policy"])?;
    policy.get("IsEnabled")?.as_bool()
}

/// The tag a load puts on its data so that its rows can be counted.
pub fn load_tag(id: &str) -> String {
    format!("sqlly-load:{id}")
}

fn tags(tag: &str) -> String {
    string_literal(&json!([tag]).to_string())
}

/// The data goes on as is after the first line, so nothing may follow it.
pub fn ingest_inline(table: &str, tag: &str, csv: &str) -> String {
    format!(
        ".ingest inline into table {} with (format='csv', tags={}) <|\n{csv}",
        entity(table),
        tags(tag)
    )
}

/// The extents a tagged load made, each with its `RowCount`.
pub fn landed_command(table: &str, tag: &str) -> String {
    format!(
        ".show table {} extents where tags has {}",
        entity(table),
        string_literal(tag)
    )
}

/// How the files of a storage load are read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileOptions {
    /// `csv`, `json`, `parquet` and so on.
    pub format: String,
    pub skip_header: bool,
    /// The name of a mapping stored on the table or database.
    pub mapping_name: Option<String>,
    /// A mapping written into the command, as JSON.
    pub mapping: Option<String>,
}

impl FileOptions {
    fn properties(&self) -> Vec<String> {
        let mut out = vec![format!("format={}", string_literal(&self.format))];
        if self.skip_header {
            out.push("ignoreFirstRecord=true".to_string());
        }
        // The service refuses a request that has both.
        if let Some(name) = &self.mapping_name {
            out.push(format!(
                "ingestionMappingReference={}",
                string_literal(name)
            ));
        } else if let Some(mapping) = &self.mapping {
            out.push(format!("ingestionMapping={}", string_literal(mapping)));
        }
        out
    }
}

fn locations(sources: &[StorageSource], secrets: Secrets) -> String {
    sources
        .iter()
        .map(|s| format!("    {}", s.literal(secrets)))
        .collect::<Vec<_>>()
        .join(",\n")
}

pub fn ingest_from_storage(
    table: &str,
    sources: &[StorageSource],
    options: &FileOptions,
    tag: Option<&str>,
    run_async: bool,
    secrets: Secrets,
) -> String {
    let mut properties = options.properties();
    properties.extend(tag.map(|tag| format!("tags={}", tags(tag))));
    format!(
        ".ingest {}into table {} (\n{}\n) with ({})",
        if run_async { "async " } else { "" },
        entity(table),
        locations(sources, secrets),
        properties.join(", ")
    )
}

/// Ask the cluster to work out the schema of files in storage. The answer
/// is one cell of schema text; see [`parse_schema_text`].
pub fn infer_storage_schema(
    sources: &[StorageSource],
    format: &str,
    first_row_is_header: bool,
    secrets: Secrets,
) -> String {
    let containers: Vec<String> = sources.iter().map(|s| s.literal(secrets)).collect();
    let header = if first_row_is_header {
        ", 'InferenceOptions': {'UseFirstRowAsHeader': true}"
    } else {
        ""
    };
    format!(
        "evaluate infer_storage_schema(dynamic({{'StorageContainers': [{}], 'DataFormat': {}{header}}}))",
        containers.join(", "),
        string_literal(format)
    )
}

/// An `externaldata` table over files, readable without loading them.
pub fn externaldata(
    columns: &[ColumnSpec],
    sources: &[StorageSource],
    options: &FileOptions,
    take: Option<u32>,
    secrets: Secrets,
) -> String {
    let mut out = format!(
        "externaldata{} [\n{}\n] with ({})",
        schema_list(columns),
        locations(sources, secrets),
        options.properties().join(", ")
    );
    if let Some(take) = take {
        out.push_str(&format!("\n| take {take}"));
    }
    out
}

/// The four ways to load the rows of a query.
/// <https://learn.microsoft.com/kusto/management/data-ingestion/ingest-from-query>
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IngestMode {
    Set,
    Append,
    SetOrAppend,
    SetOrReplace,
}

/// What a command takes away from the table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Destroys {
    Nothing,
    /// Every row the table has now.
    AllRows,
    /// Every row, and the columns the query does not produce.
    AllRowsAndSchema,
}

impl IngestMode {
    pub const ALL: [Self; 4] = [
        Self::Append,
        Self::SetOrAppend,
        Self::Set,
        Self::SetOrReplace,
    ];

    pub fn verb(self) -> &'static str {
        match self {
            Self::Set => ".set",
            Self::Append => ".append",
            Self::SetOrAppend => ".set-or-append",
            Self::SetOrReplace => ".set-or-replace",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueryIngest {
    pub mode: IngestMode,
    pub table: String,
    pub query: String,
    pub run_async: bool,
    /// Every node writes its part; for results past about 1 GB.
    pub distributed: bool,
    /// Add columns the query has and the table does not.
    pub extend_schema: bool,
    /// With [`IngestMode::SetOrReplace`]: give the table the query's schema.
    pub recreate_schema: bool,
    pub folder: String,
    /// Refuse to load twice under this name (`ingest-by:`).
    pub once_key: String,
}

impl QueryIngest {
    pub fn destroys(&self) -> Destroys {
        match self.mode {
            IngestMode::SetOrReplace if self.recreate_schema => Destroys::AllRowsAndSchema,
            IngestMode::SetOrReplace => Destroys::AllRows,
            _ => Destroys::Nothing,
        }
    }

    /// The query without a closing `;`, which would end the command early.
    fn body(&self) -> &str {
        self.query
            .trim()
            .trim_end_matches([';', ' ', '\t', '\r', '\n'])
    }

    /// [`Self::command`] for a query tab, where the page's own warning is out
    /// of sight.
    pub fn script(&self) -> String {
        let warning = match self.destroys() {
            Destroys::Nothing => return self.command(),
            Destroys::AllRows => "// Deletes every row the table has now.",
            Destroys::AllRowsAndSchema => {
                "// Deletes every row the table has now and replaces its columns."
            }
        };
        format!(
            "{warning}\n// Tables that an update policy fills from this one lose their rows too.\n{}",
            self.command()
        )
    }

    pub fn command(&self) -> String {
        let mut with = Vec::new();
        let extends = self.extend_schema && self.mode != IngestMode::Set;
        // Without `distributed`, the service names a column it adds by a
        // random ID when the query computes that column in a `project`.
        if self.distributed || extends {
            with.push("distributed=true".to_string());
        }
        if extends {
            with.push("extend_schema=true".to_string());
        }
        if self.recreate_schema && self.mode == IngestMode::SetOrReplace {
            with.push("recreate_schema=true".to_string());
        }
        if !self.folder.trim().is_empty() {
            with.push(format!("folder={}", string_literal(self.folder.trim())));
        }
        let key = self.once_key.trim();
        if !key.is_empty() {
            with.push(format!(
                "ingestIfNotExists={}",
                string_literal(&json!([key]).to_string())
            ));
            with.push(format!("tags={}", tags(&format!("ingest-by:{key}"))));
        }
        let with = if with.is_empty() {
            String::new()
        } else {
            format!(" with ({})", with.join(", "))
        };
        format!(
            "{} {}{}{with} <|\n{}",
            self.mode.verb(),
            if self.run_async { "async " } else { "" },
            entity(&self.table),
            self.body()
        )
    }

    /// The query's first rows, to look at before loading.
    pub fn preview(&self) -> String {
        format!("{}\n| take 50", self.body())
    }

    /// The query's columns: loading goes by position and type, not by name.
    pub fn schema_query(&self) -> String {
        format!(
            "{}\n| take 0\n| getschema\n| project ColumnOrdinal, ColumnName, ColumnType",
            self.body()
        )
    }
}

/// The columns in the answer to a `getschema` query, in order.
pub fn read_getschema(table: &RawTable) -> Option<Vec<ColumnSpec>> {
    if table.rows.is_empty() || table.truncated {
        return None;
    }
    let mut columns: Vec<(i64, ColumnSpec)> = (0..table.rows.len())
        .map(|row| {
            Some((
                table.integer(row, &["ColumnOrdinal"])?,
                ColumnSpec {
                    name: table.text(row, &["ColumnName"])?,
                    ty: ScalarType::parse(&table.text(row, &["ColumnType", "DataType"])?)?,
                },
            ))
        })
        .collect::<Option<_>>()?;
    columns.sort_by_key(|(ordinal, _)| *ordinal);
    Some(columns.into_iter().map(|(_, column)| column).collect())
}

/// Where rows of `from` would land wrong in `to`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SchemaMismatch {
    /// Same position, different type.
    Type {
        position: usize,
        from: ColumnSpec,
        to: ColumnSpec,
    },
    /// Types agree but the names do not: likely columns out of order.
    Name {
        position: usize,
        from: ColumnSpec,
        to: ColumnSpec,
    },
    Count {
        from: usize,
        to: usize,
    },
}

impl SchemaMismatch {
    /// Whether the load fails, rather than only looking wrong.
    pub fn is_fatal(&self) -> bool {
        !matches!(self, Self::Name { .. })
    }
}

/// Compare by position, as the service does.
pub fn compare_schemas(from: &[ColumnSpec], to: &[ColumnSpec]) -> Vec<SchemaMismatch> {
    let mut out = Vec::new();
    if from.len() != to.len() {
        out.push(SchemaMismatch::Count {
            from: from.len(),
            to: to.len(),
        });
    }
    for (at, (a, b)) in from.iter().zip(to).enumerate() {
        let (position, from, to) = (at + 1, a.clone(), b.clone());
        if a.ty != b.ty {
            out.push(SchemaMismatch::Type { position, from, to });
        } else if a.name != b.name {
            out.push(SchemaMismatch::Name { position, from, to });
        }
    }
    out
}

/// `text` as a KQL timespan literal, `90s`, `10m`, `1h`, `7d`; `None` when
/// it is not one.
pub fn duration_literal(text: &str) -> Option<(String, Duration)> {
    let text = text.trim();
    let at = text.find(|c: char| !c.is_ascii_digit())?;
    let n: i64 = text[..at].parse().ok()?;
    let duration = match &text[at..] {
        "s" => Duration::try_seconds(n)?,
        "m" => Duration::try_minutes(n)?,
        "h" => Duration::try_hours(n)?,
        "d" => Duration::try_days(n)?,
        _ => return None,
    };
    Some((format!("{n}{}", &text[at..]), duration))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Shell {
    Posix,
    PowerShell,
}

/// A LightIngest command line.
/// <https://learn.microsoft.com/azure/data-explorer/lightingest>
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LightIngest {
    /// `https://ingest-…`
    pub ingest_url: String,
    pub database: String,
    pub table: String,
    pub prefix: String,
    pub pattern: String,
    pub format: String,
    pub mapping_name: String,
    pub skip_header: bool,
    pub creation_time_pattern: String,
    pub tag: String,
    pub list_only: bool,
}

impl LightIngest {
    /// A credential goes in through the `SOURCE_SECRET` environment
    /// variable, so that it is not in the command or the shell's history.
    pub fn command(&self, source: &LightSource, shell: Shell) -> String {
        let quote = |text: &str| match shell {
            Shell::Posix => format!("'{}'", text.replace('\'', r"'\''")),
            Shell::PowerShell => format!("'{}'", text.replace('\'', "''")),
        };
        let mut args = vec![quote(&format!("{};Fed=True", self.ingest_url))];
        let source = match source {
            LightSource::Folder(path) => quote(&format!("-source:{}", path.trim())),
            LightSource::Storage(storage) => {
                let start = quote(&format!("-source:{}", storage.without_secret()));
                match (storage.has_secret(), shell) {
                    (false, _) => start,
                    (true, Shell::Posix) => format!("{start}\"$SOURCE_SECRET\""),
                    (true, Shell::PowerShell) => format!("({start} + $env:SOURCE_SECRET)"),
                }
            }
        };
        args.push(quote(&format!("-database:{}", self.database)));
        args.push(quote(&format!("-table:{}", self.table)));
        args.push(source);
        let mut arg = |name: &str, value: &str| {
            if !value.trim().is_empty() {
                args.push(quote(&format!("-{name}:{}", value.trim())));
            }
        };
        arg("prefix", &self.prefix);
        arg("pattern", &self.pattern);
        arg("format", &self.format);
        arg("mappingRef", &self.mapping_name);
        if self.skip_header {
            arg("ignoreFirst", "true");
        }
        arg("creationTimePattern", &self.creation_time_pattern);
        arg("tag", &self.tag);
        if self.list_only {
            arg("listOnly", "true");
        }
        let join = match shell {
            Shell::Posix => " \\\n  ",
            Shell::PowerShell => " `\n  ",
        };
        format!("LightIngest {}", args.join(join))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LightSource {
    Folder(String),
    Storage(StorageSource),
}

#[cfg(test)]
mod tests {
    use super::super::source::AuthKind;
    use super::*;

    fn column(name: &str, ty: ScalarType) -> ColumnSpec {
        ColumnSpec {
            name: name.into(),
            ty,
        }
    }

    fn blob() -> StorageSource {
        StorageSource::new(
            "https://a.blob.core.windows.net/c/f.csv",
            AuthKind::Signature,
            "",
            "sig=TOPSECRETTOPSECRET",
        )
        .unwrap()
    }

    #[test]
    fn hostile_names_stay_inside_their_quotes() {
        let name = "x'] (a:int) <| .drop table T //";
        for command in [
            create_table(name, &[column(name, ScalarType::Long)]),
            BatchingPolicy::default().command(name),
            ingest_inline(name, name, "1\n"),
            landed_command(name, name),
            table_schema(name),
        ] {
            assert!(!command.contains("x']"), "{command}");
            assert!(command.contains(r"x\']"), "{command}");
        }
    }

    #[test]
    fn a_storage_command_shows_no_credential_unless_it_is_sent() {
        let options = FileOptions {
            format: "csv".into(),
            skip_header: true,
            mapping_name: Some("m'1".into()),
            mapping: Some("[]".into()),
        };
        let build =
            |secrets| ingest_from_storage("T", &[blob()], &options, Some("t"), false, secrets);
        assert_eq!(
            build(Secrets::Sent),
            ".ingest into table ['T'] (\n    h'https://a.blob.core.windows.net/c/f.csv?sig=TOPSECRETTOPSECRET'\n) with (format='csv', ignoreFirstRecord=true, ingestionMappingReference='m\\'1', tags='[\"t\"]')"
        );
        assert!(!build(Secrets::Hidden).contains("TOPSECRET"));
        let columns = [column("a", ScalarType::Long)];
        let query = externaldata(&columns, &[blob()], &options, Some(5), Secrets::Hidden);
        assert!(query.starts_with("externaldata(['a']:long) ["), "{query}");
        assert!(query.ends_with("| take 5"));
        assert!(!query.contains("TOPSECRET"));
        assert!(infer_storage_schema(&[blob()], "csv", true, Secrets::Sent).contains("[h'https"));
    }

    fn from_query(mode: IngestMode) -> QueryIngest {
        QueryIngest {
            mode,
            table: "T".into(),
            query: "S | take 1;\n".into(),
            run_async: false,
            distributed: false,
            extend_schema: false,
            recreate_schema: false,
            folder: String::new(),
            once_key: String::new(),
        }
    }

    #[test]
    fn replacing_says_what_it_destroys() {
        for mode in IngestMode::ALL {
            let mut ingest = from_query(mode);
            ingest.recreate_schema = true;
            let destroys = ingest.destroys();
            if mode == IngestMode::SetOrReplace {
                assert_eq!(destroys, Destroys::AllRowsAndSchema);
                ingest.recreate_schema = false;
                assert_eq!(ingest.destroys(), Destroys::AllRows);
            } else {
                assert_eq!(destroys, Destroys::Nothing);
                assert!(!ingest.command().contains("recreate_schema"));
            }
        }
    }

    #[test]
    fn a_script_that_replaces_rows_names_the_tables_filled_from_it() {
        for mode in IngestMode::ALL {
            let mut ingest = from_query(mode);
            for recreate in [false, true] {
                ingest.recreate_schema = recreate;
                let script = ingest.script();
                assert!(script.ends_with(&ingest.command()), "{script}");
                assert_eq!(
                    script.contains("lose their rows too"),
                    ingest.destroys() != Destroys::Nothing,
                    "{script}"
                );
            }
        }
    }

    #[test]
    fn a_query_load_is_one_command() {
        let mut ingest = from_query(IngestMode::Append);
        assert_eq!(ingest.command(), ".append ['T'] <|\nS | take 1");
        ingest.run_async = true;
        ingest.once_key = "day 1".into();
        assert_eq!(
            ingest.command(),
            ".append async ['T'] with (ingestIfNotExists='[\"day 1\"]', tags='[\"ingest-by:day 1\"]') <|\nS | take 1"
        );
        ingest.run_async = false;
        ingest.once_key.clear();
        ingest.extend_schema = true;
        assert_eq!(
            ingest.command(),
            ".append ['T'] with (distributed=true, extend_schema=true) <|\nS | take 1"
        );
        // A closing comment must not swallow what is added.
        ingest.query = "S // all".into();
        assert_eq!(ingest.preview(), "S // all\n| take 50");
    }

    #[test]
    fn schemas_compare_by_position_as_the_service_does() {
        let table = [
            column("a", ScalarType::Long),
            column("b", ScalarType::String),
        ];
        assert!(compare_schemas(&table, &table).is_empty());
        let swapped = [
            column("b", ScalarType::String),
            column("a", ScalarType::Long),
        ];
        let found = compare_schemas(&swapped, &table);
        assert_eq!(found.len(), 2);
        assert!(found.iter().all(SchemaMismatch::is_fatal));
        let renamed = [
            column("x", ScalarType::Long),
            column("b", ScalarType::String),
        ];
        assert!(!compare_schemas(&renamed, &table)[0].is_fatal());
        assert!(compare_schemas(&table[..1], &table)[0].is_fatal());
    }

    #[test]
    fn schema_answers_read_and_unknown_types_do_not_pass() {
        let json = r#"{"Name":"T","OrderedColumns":[{"Name":"a b","Type":"System.Int64","CslType":"long"},{"Name":"c","Type":"System.Data.SqlTypes.SqlDecimal"}]}"#;
        let table = RawTable::from_text(&["TableName", "Schema"], &[&["T", json]]);
        assert_eq!(
            read_table_schema(&table).unwrap(),
            [
                column("a b", ScalarType::Long),
                column("c", ScalarType::Decimal)
            ]
        );
        let odd = RawTable::from_text(
            &["Schema"],
            &[&[r#"{"OrderedColumns":[{"Name":"a","CslType":"vector"}]}"#]],
        );
        assert_eq!(read_table_schema(&odd), None);
        assert_eq!(
            parse_schema_text("a:string, ['b c']:long,d:datetime").unwrap(),
            [
                column("a", ScalarType::String),
                column("b c", ScalarType::Long),
                column("d", ScalarType::DateTime)
            ]
        );
        assert_eq!(parse_schema_text("a"), None);
        let ordered = RawTable::from_text(
            &["ColumnOrdinal", "ColumnName", "ColumnType"],
            &[&["1", "b", "string"], &["0", "a", "long"]],
        );
        assert_eq!(read_getschema(&ordered).unwrap()[0].name, "a");
    }

    #[test]
    fn policies_read_and_write() {
        assert!(BatchingPolicy::default().in_range());
        let fast = BatchingPolicy {
            seconds: 10,
            ..BatchingPolicy::default()
        };
        assert!(fast.command("T").contains(r#""00:00:10""#));
        assert!(!BatchingPolicy { seconds: 9, ..fast }.in_range());
        let policy = RawTable::from_text(&["Policy"], &[&[r#"{"IsEnabled":true}"#]]);
        assert_eq!(read_streaming_policy(&policy), Some(true));
        let unset = RawTable::from_text(&["Policy"], &[&["null"]]);
        assert_eq!(read_streaming_policy(&unset), None);
        assert_eq!(duration_literal(" 10m ").unwrap().0, "10m");
        assert_eq!(duration_literal("10m); .drop"), None);
        assert_eq!(duration_literal("ten"), None);
    }

    #[test]
    fn light_ingest_quotes_for_each_shell_and_keeps_the_key_out() {
        let tool = LightIngest {
            ingest_url: "https://ingest-c.kusto.windows.net".into(),
            database: "my db".into(),
            table: "it's".into(),
            pattern: "*.csv".into(),
            format: "csv".into(),
            skip_header: true,
            ..LightIngest::default()
        };
        let source = LightSource::Storage(blob());
        let bash = tool.command(&source, Shell::Posix);
        assert!(bash.contains(r"'-table:it'\''s'"), "{bash}");
        assert!(bash.contains("f.csv?'\"$SOURCE_SECRET\""), "{bash}");
        let power = tool.command(&source, Shell::PowerShell);
        assert!(power.contains("'-table:it''s'"), "{power}");
        assert!(power.contains("f.csv?' + $env:SOURCE_SECRET)"), "{power}");
        assert!(!bash.contains("TOPSECRET") && !power.contains("TOPSECRET"));
        assert!(!bash.contains("-prefix"));
    }
}
