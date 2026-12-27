//! The inventory: every report with its queries, sources and subscriptions.

use std::collections::BTreeMap;

use futures::StreamExt;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::error::{Result, SsrsError};
use crate::library::{Library, Wanted};
use crate::model::{
    CatalogItem, DataSourceBinding, DataSourceDefinition, ItemKind, Subscription, is_under,
    join_path, parent_path, path_key,
};
use crate::rdl::{self, CommandType, RdlDataSet, RdlDataSource, ReportDefinition};
use crate::sqlrefs::{SqlUsage, Uncertainty, analyze};
use crate::text::Text;

/// Requests in flight while reading a server. Report servers are often small
/// machines that also run the reports.
const PARALLEL_READS: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataSetEntry {
    pub name: String,
    pub data_source: Option<String>,
    pub provider: String,
    pub server: Option<String>,
    pub database: Option<String>,
    pub command_type: CommandType,
    pub command_text: String,
    pub usage: SqlUsage,
    /// Set when the query lives in a shared dataset.
    pub shared_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceEntry {
    pub name: String,
    pub shared_path: Option<String>,
    pub broken: bool,
    pub definition: Option<DataSourceDefinition>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportEntry {
    pub path: String,
    pub kind: ItemKind,
    pub description: Option<String>,
    pub modified: Option<chrono::DateTime<chrono::Utc>>,
    pub modified_by: Option<String>,
    pub definition: ReportDefinition,
    pub sources: Vec<SourceEntry>,
    pub datasets: Vec<DataSetEntry>,
    pub subscriptions: Vec<Subscription>,
    /// The report a linked report shows.
    pub link: Option<String>,
    /// Why part of this entry is missing.
    pub problem: Option<Text>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Inventory {
    pub label: String,
    /// Every catalog item, whatever its kind.
    pub items: Vec<CatalogItem>,
    /// Reports, linked reports and shared datasets.
    pub entries: Vec<ReportEntry>,
    pub data_sources: BTreeMap<String, DataSourceDefinition>,
    /// Shared data sources that could not be read, and why.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unread_sources: Vec<(String, Text)>,
    /// Why Power BI reports, workbooks and KPIs may be missing from `items`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub portal_unread: Option<Text>,
}

#[derive(Debug, Clone, Default)]
pub struct InventoryOptions {
    /// Folders or items; empty means everything.
    pub scope: Vec<String>,
    pub subscriptions: bool,
}

pub fn in_scope(path: &str, scope: &[String]) -> bool {
    scope.is_empty() || scope.iter().any(|s| is_under(path, s))
}

/// Reads everything. One unreadable report becomes an entry with a problem;
/// only losing the server stops the read.
pub async fn read_inventory(
    library: &dyn Library,
    options: &InventoryOptions,
    cancel: &CancellationToken,
    progress: &(dyn Fn(usize, usize) + Send + Sync),
) -> Result<Inventory> {
    let items = library.list().await?;
    let portal_unread = library.portal_items().await.unread();
    let stop = || {
        if cancel.is_cancelled() {
            Err(SsrsError::Cancelled)
        } else {
            Ok(())
        }
    };
    stop()?;

    // Shared data sources and datasets are read even outside the scope: a
    // report in scope may lean on them.
    let mut data_sources = BTreeMap::new();
    let mut unread_sources = Vec::new();
    let sources = items.iter().filter(|i| i.kind == ItemKind::DataSource);
    let mut reads = futures::stream::iter(sources)
        .map(|item| async move { (item.path.clone(), library.data_source(&item.path).await) })
        .buffered(PARALLEL_READS);
    while let Some((path, result)) = reads.next().await {
        stop()?;
        match result {
            Ok(definition) => {
                data_sources.insert(path_key(&path), definition);
            }
            Err(error) if error.is_fatal_for_server() => return Err(error),
            Err(error) => unread_sources.push((path, error.text())),
        }
    }
    drop(reads);

    let names = NameIndex::new(&items);
    let mut shared: BTreeMap<String, DataSetEntry> = BTreeMap::new();
    let mut entries: Vec<ReportEntry> = Vec::new();
    let datasets = items.iter().filter(|i| i.kind == ItemKind::DataSet);
    let mut reads = futures::stream::iter(datasets)
        .map(|item| async move { (item, read_shared_dataset(library, item).await) })
        .buffered(PARALLEL_READS);
    while let Some((item, result)) = reads.next().await {
        stop()?;
        let mut entry = entry_for(item);
        match result {
            Ok((definition, source)) => {
                let source_path = source.or_else(|| {
                    definition
                        .data_source
                        .as_deref()
                        .and_then(|r| names.find(r, &item.path, ItemKind::DataSource))
                });
                let connection = source_path
                    .as_deref()
                    .and_then(|p| data_sources.get(&path_key(p)));
                let dataset = dataset_entry(&definition, connection, None, Some(&item.path));
                entry.sources = vec![SourceEntry {
                    name: source_path.clone().unwrap_or_default(),
                    broken: source_path.is_none(),
                    shared_path: source_path,
                    definition: connection.cloned(),
                }];
                shared.insert(path_key(&item.path), dataset.clone());
                entry.datasets = vec![dataset];
            }
            Err(error) if error.is_fatal_for_server() => return Err(error),
            Err(error) => {
                entry.problem = Some(error.text());
                entry.datasets = vec![unreadable()];
            }
        }
        if in_scope(&item.path, &options.scope) {
            entries.push(entry);
        }
    }
    drop(reads);

    let reports: Vec<&CatalogItem> = items
        .iter()
        .filter(|i| i.kind.is_paginated() && in_scope(&i.path, &options.scope))
        .collect();
    let total = reports.len();
    progress(0, total);
    let context = Context {
        library,
        data_sources: &data_sources,
        shared: &shared,
        names: &names,
        subscriptions: options.subscriptions,
    };
    let mut done = 0;
    let mut reads = futures::stream::iter(reports)
        .map(|item| read_report(&context, item))
        .buffered(PARALLEL_READS);
    while let Some(entry) = reads.next().await {
        stop()?;
        entries.push(entry?);
        done += 1;
        progress(done, total);
    }
    drop(reads);

    // A linked report runs its target's queries.
    let targets: BTreeMap<String, (Vec<DataSetEntry>, ReportDefinition)> = entries
        .iter()
        .filter(|e| e.kind == ItemKind::Report)
        .map(|e| {
            (
                path_key(&e.path),
                (e.datasets.clone(), e.definition.clone()),
            )
        })
        .collect();
    for entry in &mut entries {
        if let Some((datasets, definition)) = entry
            .link
            .as_deref()
            .and_then(|link| targets.get(&path_key(link)))
        {
            entry.datasets.clone_from(datasets);
            entry.definition = definition.clone();
        }
    }
    entries.sort_by_key(|e| path_key(&e.path));
    Ok(Inventory {
        label: library.label(),
        items,
        entries,
        data_sources,
        unread_sources,
        portal_unread,
    })
}

struct Context<'a> {
    library: &'a dyn Library,
    data_sources: &'a BTreeMap<String, DataSourceDefinition>,
    shared: &'a BTreeMap<String, DataSetEntry>,
    names: &'a NameIndex,
    subscriptions: bool,
}

fn entry_for(item: &CatalogItem) -> ReportEntry {
    ReportEntry {
        path: item.path.clone(),
        kind: item.kind,
        description: item.description.clone(),
        modified: item.modified,
        modified_by: item.modified_by.clone(),
        ..ReportEntry::default()
    }
}

/// Stands in for queries nobody could read, so impact search says "cannot
/// tell" for the report instead of leaving it out.
fn unreadable() -> DataSetEntry {
    DataSetEntry {
        usage: SqlUsage {
            uncertain: Some(Uncertainty::Unreadable),
            ..SqlUsage::default()
        },
        ..DataSetEntry::default()
    }
}

async fn read_shared_dataset(
    library: &dyn Library,
    item: &CatalogItem,
) -> Result<(RdlDataSet, Option<String>)> {
    let definition = rdl::parse_shared_dataset(&library.definition(item).await?)?;
    let settings = library.settings(item, Wanted::default()).await?;
    let source = settings.data_sources.iter().find_map(|s| match &s.binding {
        DataSourceBinding::Shared { path } => Some(path.clone()),
        _ => None,
    });
    Ok((definition, source))
}

async fn read_report(context: &Context<'_>, item: &CatalogItem) -> Result<ReportEntry> {
    let mut entry = entry_for(item);
    let wanted = Wanted {
        security: false,
        subscriptions: context.subscriptions,
    };
    let settings = match context.library.settings(item, wanted).await {
        Ok(settings) => settings,
        Err(error) if error.is_fatal_for_server() => return Err(error),
        Err(error) => {
            entry.problem = Some(error.text());
            Default::default()
        }
    };
    entry.link = settings.link.clone();
    entry.subscriptions = settings.subscriptions.clone().unwrap_or_default();
    if item.kind == ItemKind::LinkedReport {
        // Filled in from the target later; unreadable until then.
        entry.datasets = vec![unreadable()];
        return Ok(entry);
    }
    let definition = match context.library.definition(item).await {
        Ok(bytes) => rdl::parse_report(&bytes),
        Err(error) if error.is_fatal_for_server() => return Err(error),
        Err(error) => Err(error),
    };
    let definition = match definition {
        Ok(definition) => definition,
        Err(error) => {
            entry.problem = Some(error.text());
            entry.datasets = vec![unreadable()];
            return Ok(entry);
        }
    };
    entry.sources = definition
        .data_sources
        .iter()
        .map(|source| {
            let bound = settings
                .data_sources
                .iter()
                .find(|s| s.name.eq_ignore_ascii_case(&source.name));
            source_entry(context, item, source, bound.map(|b| &b.binding))
        })
        .collect();
    entry.datasets = definition
        .datasets
        .iter()
        .map(|dataset| {
            if let Some(reference) = &dataset.shared_reference {
                let path = settings
                    .datasets
                    .iter()
                    .find(|d| d.name.eq_ignore_ascii_case(&dataset.name))
                    .and_then(|d| d.path.clone())
                    .or_else(|| context.names.find(reference, &item.path, ItemKind::DataSet));
                let shared = path
                    .as_deref()
                    .and_then(|p| context.shared.get(&path_key(p)));
                return match shared {
                    Some(shared) => DataSetEntry {
                        name: dataset.name.clone(),
                        ..shared.clone()
                    },
                    None => DataSetEntry {
                        name: dataset.name.clone(),
                        shared_path: path.or_else(|| Some(reference.clone())),
                        ..unreadable()
                    },
                };
            }
            let source = entry
                .sources
                .iter()
                .find(|s| Some(&s.name) == dataset.data_source.as_ref());
            dataset_entry(
                dataset,
                source.and_then(|s| s.definition.as_ref()),
                dataset.data_source.clone(),
                None,
            )
        })
        .collect();
    entry.definition = definition;
    Ok(entry)
}

fn source_entry(
    context: &Context<'_>,
    item: &CatalogItem,
    source: &RdlDataSource,
    binding: Option<&DataSourceBinding>,
) -> SourceEntry {
    let shared = |path: String| SourceEntry {
        name: source.name.clone(),
        definition: context.data_sources.get(&path_key(&path)).cloned(),
        broken: false,
        shared_path: Some(path),
    };
    match binding {
        Some(DataSourceBinding::Shared { path }) => shared(path.clone()),
        Some(DataSourceBinding::Broken) => SourceEntry {
            name: source.name.clone(),
            shared_path: source.reference.clone(),
            broken: true,
            definition: None,
        },
        Some(DataSourceBinding::Embedded { definition }) => SourceEntry {
            name: source.name.clone(),
            definition: Some(definition.clone()),
            ..SourceEntry::default()
        },
        None => match &source.reference {
            Some(reference) => {
                match context
                    .names
                    .find(reference, &item.path, ItemKind::DataSource)
                {
                    Some(path) => shared(path),
                    None => SourceEntry {
                        name: source.name.clone(),
                        shared_path: Some(reference.clone()),
                        broken: true,
                        definition: None,
                    },
                }
            }
            None => SourceEntry {
                name: source.name.clone(),
                definition: Some(DataSourceDefinition {
                    extension: source.provider.clone().unwrap_or_else(|| "SQL".into()),
                    connect_string: source.connect_string.clone().unwrap_or_default(),
                    ..DataSourceDefinition::default()
                }),
                ..SourceEntry::default()
            },
        },
    }
}

fn dataset_entry(
    dataset: &RdlDataSet,
    connection: Option<&DataSourceDefinition>,
    data_source: Option<String>,
    shared_path: Option<&str>,
) -> DataSetEntry {
    // Unknown stays unknown: the query may be for any kind of database.
    let provider = connection.map(|c| c.extension.clone()).unwrap_or_default();
    let (server, database) = connection
        .filter(|c| !c.connect_string.trim_start().starts_with('='))
        .map(|c| rdl::connect_target(&c.connect_string))
        .unwrap_or_default();
    DataSetEntry {
        name: dataset.name.clone(),
        data_source,
        server,
        database,
        command_type: dataset.command_type,
        usage: analyze(&dataset.command_text, dataset.command_type, &provider),
        command_text: dataset.command_text.clone(),
        provider,
        shared_path: shared_path.map(str::to_owned),
    }
}

/// Finds what a definition points at: an absolute path, a name in the same
/// folder, or the only item of that name anywhere.
pub struct NameIndex {
    paths: BTreeMap<(ItemKind, String), String>,
    names: BTreeMap<(ItemKind, String), Vec<String>>,
}

impl NameIndex {
    pub fn new(items: &[CatalogItem]) -> Self {
        let mut index = Self {
            paths: BTreeMap::new(),
            names: BTreeMap::new(),
        };
        for item in items {
            index
                .paths
                .insert((item.kind, path_key(&item.path)), item.path.clone());
            index
                .names
                .entry((item.kind, path_key(item.name())))
                .or_default()
                .push(item.path.clone());
        }
        index
    }

    pub fn find(&self, reference: &str, from: &str, kind: ItemKind) -> Option<String> {
        if reference.starts_with('=') {
            return None;
        }
        let at = |path: String| self.paths.get(&(kind, path_key(&path))).cloned();
        if reference.starts_with('/') {
            return at(reference.to_owned());
        }
        // Report Builder stores `Name`, projects store `Name` or `Name.rds`.
        let bare = [".rds", ".rsd", ".rdl"]
            .iter()
            .find_map(|e| reference.strip_suffix(e))
            .unwrap_or(reference);
        at(join_path(parent_path(from), bare)).or_else(|| {
            match self.names.get(&(kind, path_key(bare)))?.as_slice() {
                [only] => Some(only.clone()),
                _ => None,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::folder::FolderLibrary;
    use crate::impact::{Confidence, ImpactTarget, search};
    use crate::sqlrefs::ObjectName;

    const NS: &str = "http://schemas.microsoft.com/sqlserver/reporting/2016/01/reportdefinition";

    #[tokio::test]
    async fn a_plain_folder_gives_a_full_inventory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("Sales.rds"),
            r#"<RptDataSource Name="Sales"><ConnectionProperties><Extension>SQL</Extension><ConnectString>Data Source=db1;Initial Catalog=SalesDb</ConnectString></ConnectionProperties></RptDataSource>"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("Regions.rsd"),
            r#"<SharedDataSet><DataSet Name=""><Query><DataSourceReference>Sales</DataSourceReference><CommandText>SELECT Name FROM dbo.Region</CommandText></Query></DataSet></SharedDataSet>"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("Daily.rdl"),
            format!(
                r#"<Report xmlns="{NS}"><DataSources><DataSource Name="S"><DataSourceReference>Sales</DataSourceReference></DataSource></DataSources><DataSets><DataSet Name="A"><Query><DataSourceName>S</DataSourceName><CommandText>SELECT Id FROM dbo.Orders</CommandText></Query></DataSet><DataSet Name="B"><SharedDataSet><SharedDataSetReference>Regions</SharedDataSetReference></SharedDataSet></DataSet></DataSets></Report>"#
            ),
        )
        .unwrap();
        std::fs::write(dir.path().join("Broken.rdl"), "<Report").unwrap();

        let library = FolderLibrary::open(dir.path()).unwrap();
        let inventory = read_inventory(
            &library,
            &InventoryOptions::default(),
            &CancellationToken::new(),
            &|_, _| {},
        )
        .await
        .unwrap();
        let daily = inventory
            .entries
            .iter()
            .find(|e| e.path == "/Daily")
            .unwrap();
        assert_eq!(daily.sources[0].shared_path.as_deref(), Some("/Sales"));
        assert_eq!(daily.datasets[0].database.as_deref(), Some("SalesDb"));
        assert_eq!(daily.datasets[1].shared_path.as_deref(), Some("/Regions"));
        let broken = inventory
            .entries
            .iter()
            .find(|e| e.path == "/Broken")
            .unwrap();
        assert!(broken.problem.is_some());

        let hits = search(
            &inventory,
            &ImpactTarget {
                object: ObjectName::parse("SalesDb.dbo.Region").unwrap(),
                ..ImpactTarget::default()
            },
        )
        .hits;
        let named: Vec<_> = hits
            .iter()
            .map(|h| (h.path.as_str(), h.confidence))
            .collect();
        assert_eq!(
            named,
            [
                ("/Daily", Confidence::Certain),
                ("/Regions", Confidence::Certain),
                ("/Broken", Confidence::Unknown)
            ]
        );
    }

    #[tokio::test]
    async fn cancel_stops_the_read() {
        let dir = tempfile::tempdir().unwrap();
        let library = FolderLibrary::open(dir.path()).unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let result =
            read_inventory(&library, &InventoryOptions::default(), &cancel, &|_, _| {}).await;
        assert_eq!(result.unwrap_err(), SsrsError::Cancelled);
    }
}
