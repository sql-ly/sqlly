//! The tools that write a script: loading from storage and from a query,
//! mappings, `externaldata`, LightIngest and data connections.

use std::rc::Rc;

use sqlly_kusto::ingest_plan::commands::{
    ColumnSpec, Destroys, FileOptions, IngestMode, LightIngest, LightSource, QueryIngest, Shell,
    externaldata, infer_storage_schema, ingest_from_storage, parse_schema_text,
};
use sqlly_kusto::ingest_plan::queue::ingest_host;
use sqlly_kusto::ingest_plan::source::{AuthKind, Secrets, SourceError, StorageSource};
use sqlly_kusto::mapping::{Mapping, MappingIssue, MappingKind, show_mappings};
use sqlly_kusto::transforms::connection::{
    ConnectionIssue, ConnectionKind, DataConnection, TemplateKind,
};

use super::super::StudioContext;
use super::forms::{Compare, Issue, Kind, Name, Output, Spec, Submission, Test, Values};
use crate::localization::{count, format, text};

/// Bare format names go into commands unquoted in places, so only the
/// documented ones pass.
const FORMATS: &[&str] = &[
    "csv",
    "tsv",
    "tsve",
    "psv",
    "scsv",
    "sohsv",
    "txt",
    "raw",
    "json",
    "multijson",
    "avro",
    "apacheavro",
    "parquet",
    "orc",
    "w3clogfile",
];

fn line(name: Name) -> (Name, Kind) {
    (name, Kind::Line(String::new()))
}

/// The address, sign-in and credential fields, in the order
/// [`source_from`] reads them.
pub fn source_fields() -> Vec<(Name, Kind)> {
    let sign_ins = AuthKind::ALL
        .iter()
        .map(|auth| {
            text(match auth {
                AuthKind::Impersonate => "kusto_studio.ingest.sign_in.own_account",
                AuthKind::Signature => "kusto_studio.ingest.sign_in.sas",
                AuthKind::ManagedIdentity => "kusto_studio.ingest.sign_in.managed_identity",
                AuthKind::AccountKey => "kusto_studio.ingest.sign_in.account_key",
                AuthKind::AwsKeys => "kusto_studio.ingest.sign_in.aws_keys",
                AuthKind::Public => "kusto_studio.ingest.sign_in.public",
            })
        })
        .collect();
    vec![
        line(Name::Address),
        (Name::SignIn, Kind::Choice(sign_ins)),
        (Name::Secret, Kind::Secret),
        line(Name::Identity),
    ]
}

pub fn source_from(values: &Values) -> Result<StorageSource, Issue> {
    let auth = values.choice(Name::SignIn, &AuthKind::ALL);
    let secret = if auth.is_secret() {
        values.text(Name::Secret)
    } else {
        String::new()
    };
    StorageSource::new(
        &values.text(Name::Address),
        auth,
        &values.text(Name::Identity),
        &secret,
    )
    .map_err(|error| match error {
        SourceError::BadAddress => Issue::fatal(text("kusto_studio.ingest.issue.bad_address")),
        SourceError::MissingSecret => Issue::missing(Name::Secret),
        SourceError::MissingIdentity => Issue::missing(Name::Identity),
        SourceError::TwoCredentials => {
            Issue::fatal(text("kusto_studio.ingest.issue.two_credentials"))
        }
    })
}

/// The columns typed as `name:type, …`; `None`, with an issue, when they do
/// not read.
pub fn columns_from(values: &Values, issues: &mut Vec<Issue>) -> Option<Vec<ColumnSpec>> {
    let typed = values.text(Name::Columns);
    if typed.trim().is_empty() {
        issues.push(Issue::missing(Name::Columns));
        return None;
    }
    let columns = parse_schema_text(&typed);
    if columns.is_none() {
        issues.push(Issue::fatal(text("kusto_studio.ingest.issue.bad_columns")));
    }
    columns
}

pub fn required(values: &Values, names: &[Name], issues: &mut Vec<Issue>) {
    issues.extend(
        names
            .iter()
            .filter(|name| values.text(**name).trim().is_empty())
            .map(|name| Issue::missing(*name)),
    );
}

fn file_options(values: &Values, issues: &mut Vec<Issue>) -> FileOptions {
    let format_name = values.text(Name::Format).trim().to_ascii_lowercase();
    if !FORMATS.contains(&format_name.as_str()) {
        issues.push(Issue::fatal(format(
            "kusto_studio.ingest.issue.unknown_format",
            &[("formats", FORMATS.join(", "))],
        )));
    }
    let mapping = values.text(Name::Mapping).trim().to_string();
    let needs_mapping = matches!(
        MappingKind::for_format(&format_name),
        Some(MappingKind::Json | MappingKind::Avro)
    );
    if needs_mapping && mapping.is_empty() {
        issues.push(Issue::note(text(
            "kusto_studio.ingest.issue.mapping_advised",
        )));
    }
    FileOptions {
        format: format_name,
        skip_header: values.flag(Name::Header),
        mapping_name: (!mapping.is_empty()).then_some(mapping),
        mapping: None,
    }
}

/// What to say when the script on screen has a placeholder for a credential.
pub fn hidden_note(source: &StorageSource, issues: &mut Vec<Issue>) {
    if source.has_secret() {
        issues.push(Issue::note(text("kusto_studio.ingest.issue.secret_hidden")));
    }
}

pub fn storage() -> Spec {
    let mut fields = vec![line(Name::Table)];
    fields.extend(source_fields());
    fields.extend([
        (Name::Format, Kind::Line("csv".into())),
        (Name::Header, Kind::Flag(false)),
        line(Name::Mapping),
        (Name::Async, Kind::Flag(false)),
    ]);
    Spec {
        id: "kusto-ingest-storage",
        title: text("kusto_studio.ingest.storage.title"),
        about: text("kusto_studio.ingest.storage.about"),
        docs: "https://learn.microsoft.com/kusto/management/data-ingestion/ingest-from-storage",
        fields,
        build: Rc::new(|values: &Values| {
            let mut out = Output::default();
            required(values, &[Name::Table], &mut out.issues);
            let options = file_options(values, &mut out.issues);
            let source = match source_from(values) {
                Ok(source) => source,
                Err(issue) => {
                    out.issues.push(issue);
                    return out;
                }
            };
            hidden_note(&source, &mut out.issues);
            let table = values.text(Name::Table).trim().to_string();
            let run_async = values.flag(Name::Async);
            let sources = [source.clone()];
            let command =
                |secrets| ingest_from_storage(&table, &sources, &options, None, run_async, secrets);
            out.script = command(Secrets::Hidden);
            out.tests = vec![Test {
                label: text("kusto_studio.ingest.storage.infer_button"),
                query: infer_storage_schema(
                    &sources,
                    &options.format,
                    options.skip_header,
                    Secrets::Sent,
                ),
                source: Some(source.clone()),
            }];
            out.send = Some(Submission {
                command: command(Secrets::Sent),
                table,
                source,
                counts_files: !run_async,
            });
            out
        }),
    }
}

pub fn external_data() -> Spec {
    let mut fields = source_fields();
    fields.extend([
        (Name::Columns, Kind::Area(String::new())),
        (Name::Format, Kind::Line("csv".into())),
        (Name::Header, Kind::Flag(false)),
        line(Name::Mapping),
    ]);
    Spec {
        id: "kusto-ingest-externaldata",
        title: text("kusto_studio.ingest.external_data.title"),
        about: text("kusto_studio.ingest.external_data.about"),
        docs: "https://learn.microsoft.com/kusto/query/externaldata-operator",
        fields,
        build: Rc::new(|values: &Values| {
            let mut out = Output::default();
            let options = file_options(values, &mut out.issues);
            let columns = columns_from(values, &mut out.issues);
            match (source_from(values), columns) {
                (Ok(source), Some(columns)) => {
                    hidden_note(&source, &mut out.issues);
                    let sources = [source.clone()];
                    out.script = externaldata(&columns, &sources, &options, None, Secrets::Hidden);
                    out.tests = vec![Test {
                        label: text("kusto_studio.ingest.external_data.preview_button"),
                        query: externaldata(&columns, &sources, &options, Some(50), Secrets::Sent),
                        source: Some(source),
                    }];
                }
                (Err(issue), _) => out.issues.push(issue),
                (Ok(_), None) => {}
            }
            out
        }),
    }
}

pub fn from_query() -> Spec {
    Spec {
        id: "kusto-ingest-query",
        title: text("kusto_studio.ingest.from_query.title"),
        about: text("kusto_studio.ingest.from_query.about"),
        docs: "https://learn.microsoft.com/kusto/management/data-ingestion/ingest-from-query",
        fields: vec![
            (
                Name::Mode,
                Kind::Choice(
                    IngestMode::ALL
                        .iter()
                        .map(|m| m.verb().to_string())
                        .collect(),
                ),
            ),
            line(Name::Table),
            (Name::Query, Kind::Area(String::new())),
            (Name::Async, Kind::Flag(false)),
            (Name::Distributed, Kind::Flag(false)),
            (Name::ExtendSchema, Kind::Flag(false)),
            (Name::RecreateSchema, Kind::Flag(false)),
            line(Name::Folder),
            line(Name::OnceKey),
        ],
        build: Rc::new(|values: &Values| {
            let mut out = Output::default();
            required(values, &[Name::Table, Name::Query], &mut out.issues);
            let ingest = QueryIngest {
                mode: values.choice(Name::Mode, &IngestMode::ALL),
                table: values.text(Name::Table).trim().to_string(),
                query: values.text(Name::Query),
                run_async: values.flag(Name::Async),
                distributed: values.flag(Name::Distributed),
                extend_schema: values.flag(Name::ExtendSchema),
                recreate_schema: values.flag(Name::RecreateSchema),
                folder: values.text(Name::Folder),
                once_key: values.text(Name::OnceKey),
            };
            let table = [("table", ingest.table.clone())];
            match ingest.destroys() {
                Destroys::Nothing => {}
                Destroys::AllRows => out.issues.push(Issue::note(format(
                    "kusto_studio.ingest.from_query.replaces_rows",
                    &table,
                ))),
                Destroys::AllRowsAndSchema => out.issues.push(Issue::note(format(
                    "kusto_studio.ingest.from_query.replaces_schema",
                    &table,
                ))),
            }
            out.script = ingest.script();
            out.tests = vec![Test {
                label: text("kusto_studio.ingest.from_query.preview_button"),
                query: ingest.preview(),
                source: None,
            }];
            // A table that takes the query's schema has nothing to match.
            if ingest.mode != IngestMode::Set && ingest.destroys() != Destroys::AllRowsAndSchema {
                out.compare = Some(Compare {
                    query: ingest.schema_query(),
                    table: ingest.table,
                });
            }
            out
        }),
    }
}

fn mapping_issue(issue: &MappingIssue) -> Issue {
    let of = |key: &str, column: &String| format(key, &[("column", column.clone())]);
    let message = match issue {
        MappingIssue::Empty => text("kusto_studio.ingest.mapping.empty"),
        MappingIssue::NoColumn { entry } => format(
            "kusto_studio.ingest.mapping.no_column",
            &[("entry", count(*entry))],
        ),
        MappingIssue::RepeatedColumn { column } => {
            of("kusto_studio.ingest.mapping.repeated_column", column)
        }
        MappingIssue::NoSource { column } => of("kusto_studio.ingest.mapping.no_source", column),
        MappingIssue::BadPosition { column } => {
            of("kusto_studio.ingest.mapping.bad_position", column)
        }
        MappingIssue::BadPath { column } => of("kusto_studio.ingest.mapping.bad_path", column),
        MappingIssue::UnreachableField { column } => {
            of("kusto_studio.ingest.mapping.unreachable_field", column)
        }
        MappingIssue::ConstantAndSource { column } => {
            of("kusto_studio.ingest.mapping.constant_and_source", column)
        }
        MappingIssue::TransformNotAllowed { column, transform } => format(
            "kusto_studio.ingest.mapping.transform_not_allowed",
            &[
                ("column", column.clone()),
                ("transform", transform.name().to_string()),
            ],
        ),
        MappingIssue::TransformNeedsDatetime { column } => {
            of("kusto_studio.ingest.mapping.needs_datetime", column)
        }
        MappingIssue::UnknownColumn { column } => {
            of("kusto_studio.ingest.mapping.unknown_column", column)
        }
        MappingIssue::Unfilled { column } => of("kusto_studio.ingest.mapping.unfilled", column),
    };
    Issue {
        fatal: issue.is_fatal(),
        text: message,
    }
}

pub fn mapping() -> Spec {
    Spec {
        id: "kusto-ingest-mapping",
        title: text("kusto_studio.ingest.mapping.title"),
        about: text("kusto_studio.ingest.mapping.about"),
        docs: "https://learn.microsoft.com/kusto/management/mappings",
        fields: vec![
            line(Name::Table),
            line(Name::Mapping),
            (
                Name::MappingKind,
                Kind::Choice(
                    MappingKind::ALL
                        .iter()
                        .map(|kind| kind.keyword().to_ascii_uppercase())
                        .collect(),
                ),
            ),
            (Name::Columns, Kind::Area(String::new())),
            (Name::MappingJson, Kind::Area(String::new())),
        ],
        build: Rc::new(|values: &Values| {
            let mut out = Output::default();
            required(values, &[Name::Table, Name::Mapping], &mut out.issues);
            let kind = values.choice(Name::MappingKind, &MappingKind::ALL);
            let Some(columns) = columns_from(values, &mut out.issues) else {
                return out;
            };
            let typed = values.text(Name::MappingJson);
            let mapping = if typed.trim().is_empty() {
                Mapping::identity(kind, &columns)
            } else {
                match Mapping::parse(kind, &typed) {
                    Some(mapping) => mapping,
                    None => {
                        out.issues
                            .push(Issue::fatal(text("kusto_studio.ingest.mapping.unreadable")));
                        return out;
                    }
                }
            };
            out.issues
                .extend(mapping.issues(Some(&columns)).iter().map(mapping_issue));
            let table = values.text(Name::Table);
            out.script = mapping.command(table.trim(), values.text(Name::Mapping).trim());
            out.tests = vec![Test {
                label: text("kusto_studio.ingest.mapping.show_button"),
                query: show_mappings(table.trim()),
                source: None,
            }];
            out
        }),
    }
}

pub fn light_ingest(ctx: &StudioContext) -> Spec {
    let ingest_url = sqlly_core::KustoEndpoint::parse(&ctx.profile.server)
        .map(|endpoint| format!("https://{}", ingest_host(&endpoint.host)))
        .unwrap_or_default();
    let database = ctx.database();
    let mut fields = vec![line(Name::Table)];
    fields.extend(source_fields());
    fields.extend([
        line(Name::Prefix),
        (Name::Pattern, Kind::Line("*.csv".into())),
        (Name::Format, Kind::Line("csv".into())),
        (Name::Header, Kind::Flag(false)),
        line(Name::Mapping),
        line(Name::CreationTime),
        line(Name::Tag),
        (Name::ListOnly, Kind::Flag(true)),
        (
            Name::Shell,
            Kind::Choice(vec!["bash".to_string(), "PowerShell".to_string()]),
        ),
    ]);
    Spec {
        id: "kusto-ingest-light",
        title: text("kusto_studio.ingest.light.title"),
        about: text("kusto_studio.ingest.light.about"),
        docs: "https://learn.microsoft.com/azure/data-explorer/lightingest",
        fields,
        build: Rc::new(move |values: &Values| {
            let mut out = Output {
                foreign: true,
                ..Output::default()
            };
            required(values, &[Name::Table], &mut out.issues);
            let options = file_options(values, &mut out.issues);
            let address = values.text(Name::Address);
            // A local folder needs no sign-in, so it is not a storage source.
            let source = if !address.trim().is_empty() && !address.contains("://") {
                LightSource::Folder(address.trim().to_string())
            } else {
                match source_from(values) {
                    Ok(source) => LightSource::Storage(source),
                    Err(issue) => {
                        out.issues.push(issue);
                        return out;
                    }
                }
            };
            if matches!(&source, LightSource::Storage(source) if source.has_secret()) {
                out.issues.push(Issue::note(text(
                    "kusto_studio.ingest.light.secret_variable",
                )));
            }
            if values.flag(Name::ListOnly) {
                out.issues.push(Issue::note(text(
                    "kusto_studio.ingest.light.list_only_note",
                )));
            }
            let tool = LightIngest {
                ingest_url: ingest_url.clone(),
                database: database.clone(),
                table: values.text(Name::Table).trim().to_string(),
                prefix: values.text(Name::Prefix),
                pattern: values.text(Name::Pattern),
                format: options.format,
                mapping_name: options.mapping_name.unwrap_or_default(),
                skip_header: options.skip_header,
                creation_time_pattern: values.text(Name::CreationTime),
                tag: values.text(Name::Tag),
                list_only: values.flag(Name::ListOnly),
            };
            let shell = values.choice(Name::Shell, &[Shell::Posix, Shell::PowerShell]);
            out.script = tool.command(&source, shell);
            out
        }),
    }
}

fn connection_issue(issue: ConnectionIssue) -> Issue {
    let bad_id = |name: Name| {
        Issue::fatal(format(
            "kusto_studio.ingest.connection.bad_resource_id",
            &[("field", name.label())],
        ))
    };
    match issue {
        ConnectionIssue::MissingName => Issue::missing(Name::Renamed),
        ConnectionIssue::MissingCluster => Issue::missing(Name::Cluster),
        ConnectionIssue::MissingDatabase => {
            Issue::fatal(text("kusto_studio.ingest.connection.no_database"))
        }
        ConnectionIssue::MissingConsumerGroup => Issue::missing(Name::ConsumerGroup),
        ConnectionIssue::MissingSharedAccessPolicy => Issue::missing(Name::AccessPolicy),
        ConnectionIssue::MissingFormat => Issue::missing(Name::Format),
        ConnectionIssue::MissingMapping => Issue::missing(Name::Mapping),
        ConnectionIssue::BadEventHubId => bad_id(Name::EventHub),
        ConnectionIssue::BadIotHubId => bad_id(Name::IotHub),
        ConnectionIssue::BadStorageAccountId => bad_id(Name::StorageAccount),
        ConnectionIssue::BadManagedIdentityId => bad_id(Name::IdentityResource),
        ConnectionIssue::NoTable => Issue::note(text("kusto_studio.ingest.connection.no_table")),
    }
}

pub fn connection(ctx: &StudioContext) -> Spec {
    let cluster = sqlly_core::KustoEndpoint::parse(&ctx.profile.server)
        .ok()
        .and_then(|endpoint| endpoint.host.split('.').next().map(str::to_string))
        .unwrap_or_default();
    let database = ctx.database();
    const OUTPUTS: [TemplateKind; 3] = [
        TemplateKind::Bicep,
        TemplateKind::Arm,
        TemplateKind::AzureCli,
    ];
    Spec {
        id: "kusto-ingest-connection",
        title: text("kusto_studio.ingest.connection.title"),
        about: text("kusto_studio.ingest.connection.about"),
        docs: "https://learn.microsoft.com/azure/data-explorer/create-event-hubs-connection",
        fields: vec![
            (
                Name::Kind,
                Kind::Choice(vec![
                    "Event Hub".to_string(),
                    "IoT Hub".to_string(),
                    "Event Grid".to_string(),
                ]),
            ),
            (
                Name::Output,
                Kind::Choice(vec![
                    "Bicep".to_string(),
                    "ARM".to_string(),
                    "Azure CLI".to_string(),
                ]),
            ),
            line(Name::Renamed),
            (Name::Cluster, Kind::Line(cluster)),
            line(Name::ResourceGroup),
            line(Name::Location),
            line(Name::EventHub),
            line(Name::IotHub),
            line(Name::AccessPolicy),
            line(Name::StorageAccount),
            (Name::ConsumerGroup, Kind::Line("$Default".into())),
            line(Name::Table),
            line(Name::Mapping),
            (Name::Format, Kind::Line("json".into())),
            line(Name::IdentityResource),
            (Name::Header, Kind::Flag(false)),
        ],
        build: Rc::new(move |values: &Values| {
            let mut out = Output {
                foreign: true,
                ..Output::default()
            };
            let output = values.choice(Name::Output, &OUTPUTS);
            required(values, &[Name::Location], &mut out.issues);
            if output == TemplateKind::AzureCli {
                required(values, &[Name::ResourceGroup], &mut out.issues);
                if !values.text(Name::IdentityResource).trim().is_empty() {
                    out.issues.push(Issue::note(text(
                        "kusto_studio.ingest.connection.cli_identity",
                    )));
                }
            }
            let connection = DataConnection {
                kind: values.choice(Name::Kind, &ConnectionKind::ALL),
                name: values.text(Name::Renamed),
                cluster: values.text(Name::Cluster),
                database: database.clone(),
                resource_group: values.text(Name::ResourceGroup),
                location: values.text(Name::Location),
                event_hub_id: values.text(Name::EventHub),
                iot_hub_id: values.text(Name::IotHub),
                shared_access_policy: values.text(Name::AccessPolicy),
                storage_account_id: values.text(Name::StorageAccount),
                consumer_group: values.text(Name::ConsumerGroup),
                table: values.text(Name::Table),
                mapping: values.text(Name::Mapping),
                format: values.text(Name::Format),
                managed_identity_id: values.text(Name::IdentityResource),
                skip_header: values.flag(Name::Header),
            };
            out.issues
                .extend(connection.issues().into_iter().map(connection_issue));
            out.script = connection.template(output);
            out
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A data connection takes the full resource ID, everything else an
    /// object ID or `system`, so the two fields must not look the same.
    #[test]
    fn a_data_connection_asks_for_the_resource_id_of_its_identity() {
        assert_ne!(Name::IdentityResource.label(), Name::Identity.label());
        let issue = connection_issue(ConnectionIssue::BadManagedIdentityId);
        assert!(issue.text.contains(&Name::IdentityResource.label()));
    }
}
