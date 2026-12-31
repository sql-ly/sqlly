//! Reads every definition into one [`ColumnGraph`].
//!
//! Order matters only for column lists: known tables first, then views in
//! the order they read each other, then the code that writes. Everything
//! else is resolved by name against the finished graph.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use super::graph::{
    Builder, ColumnGraph, DatasetKind, Evidence, Limits, NotRead, Place, Process, ProcessId,
    ProcessKind, Site, Unknown, UnknownReason, mentions,
};
use super::mentions::{ALL, Extent, SourceId, Spans};
use super::relation::{Gap, Relation, Write};
use super::sql::{
    Loose, Module, ModuleKind, Name, Routines, SqlFlavor, SqlHome, SqlReader, read_order, script,
};
use super::{mlang, openlineage, pipeline, pyspark, semantic};
use crate::definition::{DecodedDefinition, PartKind};
use crate::model::{Item, ItemType, ResourceKey};

/// A table or view whose complete column list a catalog or a Delta log gave.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KnownTable {
    pub item: ResourceKey,
    pub schema: String,
    pub name: String,
    pub columns: Vec<String>,
}

/// One SQL module read from a catalog (`sys.sql_modules`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogModule {
    pub item: ResourceKey,
    pub schema: String,
    pub name: String,
    /// `None` when the signed-in identity may not see the text.
    pub sql: Option<String>,
}

/// Everything one build reads. All of it is already loaded: building never
/// calls a service.
#[derive(Clone, Copy, Default)]
pub struct Input<'a> {
    pub items: &'a [Item],
    /// `(id, display name)`.
    pub workspaces: &'a [(String, String)],
    pub definitions: &'a [(ResourceKey, &'a DecodedDefinition)],
    pub tables: &'a [KnownTable],
    pub modules: &'a [CatalogModule],
    /// Extra IDs that name an item, as a user mapped them.
    pub aliases: &'a [(String, ResourceKey)],
    /// OpenLineage text: one event, a JSON array, or one event per line.
    pub events: &'a [(String, String)],
    /// Items whose definition was refused, with the reason.
    pub refused: &'a [(ResourceKey, String)],
    /// Items whose SQL was read from their catalog, with or without modules.
    pub sql_read: &'a [ResourceKey],
    /// Workspaces whose items could not be listed, with the reason.
    pub unlisted: &'a [(String, String)],
    /// `(path, text)` of files that belong to no item, such as scripts next
    /// to the item folders. They are searched, not followed.
    pub loose: &'a [(String, String)],
}

/// Whether an item of this type can hold code or mappings that move columns.
pub fn can_hold_lineage(t: &ItemType) -> bool {
    matches!(
        t,
        ItemType::Warehouse
            | ItemType::SqlEndpoint
            | ItemType::SqlDatabase
            | ItemType::DataPipeline
            | ItemType::CopyJob
            | ItemType::Dataflow
            | ItemType::Notebook
            | ItemType::SparkJobDefinition
            | ItemType::SemanticModel
            | ItemType::Report
    )
}

/// Why an item of a type no reader knows is listed as not read. `None` for
/// types that hold no code: their contents are read where they are used.
fn unread_type(t: &ItemType) -> Option<String> {
    (!can_hold_lineage(t) && *t != ItemType::Lakehouse).then(|| {
        format!(
            "Columns are not followed in items of this type ({}). Its text, where there is any, was searched for names.",
            t.api_name()
        )
    })
}

struct Pending {
    item: ResourceKey,
    path: String,
    source: Option<SourceId>,
    module: Module,
    /// Where it is defined: the item, unless `USE` went elsewhere.
    place: Place,
    home: SqlHome,
}

struct PendingScript {
    item: ResourceKey,
    path: String,
    source: Option<SourceId>,
    script: Loose,
    home: SqlHome,
}

/// What the SQL files and catalogs hold, before any of it is read.
#[derive(Default)]
struct Sql {
    modules: Vec<Pending>,
    scripts: Vec<PendingScript>,
    added: Vec<(Place, Vec<String>, Vec<Name>)>,
}

type SqlKey = (Place, String, String);

impl Pending {
    fn key(&self) -> SqlKey {
        let (schema, name) = schema_and_name(&self.module.name);
        (
            self.place.clone(),
            schema.to_lowercase(),
            name.to_lowercase(),
        )
    }
}

/// Stack for the reading thread. A DataFrame chain or an M query of a
/// thousand steps nests that deep; the pages are only used when it does.
#[cfg(not(target_arch = "wasm32"))]
const STACK: usize = 256 * 1024 * 1024;

/// Builds the graph. `cancelled` is asked between items; `None` means it
/// said yes. `progress` gets `(done, total)` in items.
pub fn build(
    input: &Input<'_>,
    limits: Limits,
    cancelled: &(dyn Fn() -> bool + Sync),
    progress: &mut (dyn FnMut(usize, usize) + Send),
) -> Option<ColumnGraph> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        std::thread::scope(|s| {
            std::thread::Builder::new()
                .name("fabric-lineage".into())
                .stack_size(STACK)
                .spawn_scoped(s, || read_all(input, limits, cancelled, progress))
                .ok()?
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        })
    }
    #[cfg(target_arch = "wasm32")]
    read_all(input, limits, cancelled, progress)
}

fn read_all(
    input: &Input<'_>,
    limits: Limits,
    cancelled: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(usize, usize),
) -> Option<ColumnGraph> {
    let mut b = Builder::new(input.items, input.workspaces, limits);
    for (id, key) in input.aliases {
        b.alias_item(id, key);
    }
    // Files as the readers want them, and the ones that are not text.
    let mut parts_unread: BTreeMap<ResourceKey, String> = BTreeMap::new();
    let readable: Vec<(ResourceKey, Cow<'_, DecodedDefinition>)> = input
        .definitions
        .iter()
        .map(|(key, def)| {
            let (def, problem) = readable(&mut b, key, def, limits.item_bytes);
            if let Some(problem) = problem {
                parts_unread.insert(key.clone(), problem);
            }
            (key.clone(), def)
        })
        .collect();
    let definitions: Vec<(ResourceKey, &DecodedDefinition)> = readable
        .iter()
        .map(|(k, d)| (k.clone(), d.as_ref()))
        .collect();

    let total = input.definitions.len() + input.modules.len();
    let mut done = 0;
    let mut tick = |n: usize| {
        done += n;
        progress(done, total);
    };

    for (key, def) in &definitions {
        pyspark::learn_item_ids(&mut b, key, def);
    }
    for t in input.tables {
        let id = b.dataset(
            Place::Item(t.item.clone()),
            &t.schema,
            &t.name,
            DatasetKind::Table,
        );
        b.set_known(id, &t.columns);
    }
    for (key, def) in &definitions {
        shortcuts(&mut b, key, def);
    }

    let too_big = |def: &DecodedDefinition| text_bytes(def) > limits.item_bytes;

    // SQL modules, from warehouse definitions and from catalogs.
    let mut sql = Sql::default();
    let mut read_items: BTreeSet<ResourceKey> = BTreeSet::new();
    for (key, def) in &definitions {
        if cancelled() {
            return None;
        }
        if !b.is_store(key) {
            continue;
        }
        let home = b.canonical(key);
        for part in &def.parts {
            let lower = part.path.to_lowercase();
            if !lower.ends_with(".sql") || lower.starts_with(".sharedqueries/") {
                // Someone's saved query is not part of the warehouse; the
                // search still finds what it names.
                continue;
            }
            let Some(text) = part.text.as_deref() else {
                continue;
            };
            if too_big(def) {
                continue;
            }
            read_items.insert(key.clone());
            let source = b.graph.texts.find_source(&home, &part.path);
            queue_sql(&mut b, &home, &part.path, source, text, &mut sql);
        }
    }
    for m in input.modules {
        if cancelled() {
            return None;
        }
        let home = b.canonical(&m.item);
        read_items.insert(m.item.clone());
        read_items.insert(home.clone());
        let name = format!("{}.{}", m.schema, m.name);
        match &m.sql {
            Some(text) => {
                let source = b.keep_text(&home, "", text);
                queue_sql(&mut b, &home, "", source, text, &mut sql);
            }
            None => {
                let process = b.process(Process {
                    item: Some(home.clone()),
                    kind: ProcessKind::View,
                    name: name.clone(),
                    path: String::new(),
                    line: 1,
                    defines: None,
                });
                b.unknown(Unknown {
                    process,
                    line: 1,
                    reason: UnknownReason::NotReadable,
                    subject: name,
                    candidates: Vec::new(),
                    tables: Vec::new(),
                    mentions: BTreeSet::new(),
                    target: b.find_dataset(&Place::Item(home.clone()), &m.schema, &m.name),
                });
            }
        }
    }
    let stores_read: BTreeSet<ResourceKey> = input
        .modules
        .iter()
        .map(|m| &m.item)
        .chain(input.sql_read)
        .map(|k| b.canonical(k))
        .collect();
    read_items.extend(input.sql_read.iter().cloned());
    b.graph.sql_read = read_items.iter().map(|k| b.canonical(k)).collect();
    let listed: BTreeSet<&ResourceKey> = definitions
        .iter()
        .filter(|(_, d)| {
            d.parts
                .iter()
                .any(|p| p.path == SHORTCUTS && p.text.is_some())
        })
        .map(|(k, _)| k)
        .collect();
    b.graph.no_shortcuts = input
        .items
        .iter()
        .filter(|i| i.item_type == ItemType::Lakehouse && !listed.contains(&i.key))
        .map(|i| i.key.clone())
        .collect();
    let routines = sql_modules(&mut b, &sql, cancelled)?;
    tick(input.modules.len());

    // The code that moves data.
    let mut models = Vec::new();
    let mut reports = Vec::new();
    for (key, def) in &definitions {
        if cancelled() {
            return None;
        }
        let bytes = text_bytes(def);
        if bytes > limits.item_bytes {
            b.graph.truncated = true;
            b.graph.not_read.push(NotRead {
                item: key.clone(),
                reason: format!("{bytes} bytes, over the limit of {}", limits.item_bytes),
            });
            tick(1);
            continue;
        }
        b.next_item();
        unusable_parts(&mut b, key, def);
        if let Some(reason) = parts_unread.remove(key) {
            b.graph.not_read.push(NotRead {
                item: key.clone(),
                reason,
            });
        }
        if def.parts.iter().all(|p| p.path == ".platform") {
            b.graph.not_read.push(NotRead {
                item: key.clone(),
                reason: "Its definition holds nothing but .platform.".into(),
            });
            tick(1);
            continue;
        }
        match b.item_type(key).cloned() {
            Some(ItemType::Notebook | ItemType::SparkJobDefinition) => {
                pyspark::read_item(&mut b, key, def, &routines);
                read_items.insert(key.clone());
            }
            Some(ItemType::DataPipeline) => {
                pipeline::read_pipeline(&mut b, key, def, &routines);
                read_items.insert(key.clone());
            }
            Some(ItemType::CopyJob) => {
                pipeline::read_copy_job(&mut b, key, def, &routines);
                read_items.insert(key.clone());
            }
            Some(ItemType::Dataflow) => {
                mlang::read_dataflow(&mut b, key, def, &routines);
                read_items.insert(key.clone());
            }
            Some(ItemType::SemanticModel) => models.push((key, *def)),
            Some(ItemType::Report) => reports.push((key, *def)),
            Some(t) => {
                if let Some(reason) = unread_type(&t) {
                    b.graph.not_read.push(NotRead {
                        item: key.clone(),
                        reason,
                    });
                }
            }
            None => {}
        }
        tick(1);
    }
    for (key, def) in models {
        if cancelled() {
            return None;
        }
        b.next_item();
        semantic::read_model(&mut b, key, def, &routines);
        read_items.insert(key.clone());
    }
    for (key, def) in reports {
        if cancelled() {
            return None;
        }
        b.next_item();
        semantic::read_report(&mut b, key, def);
        read_items.insert(key.clone());
    }
    for (name, text) in input.events {
        if !openlineage::import(&mut b, name, text, cancelled) {
            return None;
        }
    }

    b.as_run();
    loose_files(&mut b, input.loose);
    for item in input.items {
        // An endpoint and the item that owns its tables hold the same SQL.
        if item.item_type == ItemType::SqlEndpoint && stores_read.contains(&b.canonical(&item.key))
        {
            read_items.insert(item.key.clone());
        }
    }

    let refused: HashMap<&ResourceKey, &String> =
        input.refused.iter().map(|(k, r)| (k, r)).collect();
    let over: BTreeSet<ResourceKey> = b.graph.not_read.iter().map(|n| n.item.clone()).collect();
    for item in input.items {
        if read_items.contains(&item.key) || over.contains(&item.key) {
            continue;
        }
        let why = refused.get(&item.key).map(|r| (*r).clone());
        let reason = if can_hold_lineage(&item.item_type) {
            why.unwrap_or_default()
        } else {
            match why.or_else(|| unread_type(&item.item_type)) {
                Some(reason) => reason,
                None => continue,
            }
        };
        b.graph.not_read.push(NotRead {
            item: item.key.clone(),
            reason,
        });
    }
    read_items.retain(|k| b.item_type(k).is_some_and(can_hold_lineage) && !over.contains(k));
    b.graph.inspected = read_items;
    let mut unread: BTreeMap<ResourceKey, String> = BTreeMap::new();
    for n in std::mem::take(&mut b.graph.not_read) {
        let reason = unread.entry(n.item).or_default();
        if !reason.is_empty() && !n.reason.is_empty() {
            reason.push(' ');
        }
        reason.push_str(&n.reason);
    }
    b.graph.not_read = unread
        .into_iter()
        .map(|(item, reason)| NotRead { item, reason })
        .collect();
    b.graph.unlisted.extend_from_slice(input.unlisted);
    Some(b.finish())
}

/// Keeps the text of files outside items for the search. Code among them is
/// said to be unread: a name it builds while it runs is not found this way.
fn loose_files(b: &mut Builder, files: &[(String, String)]) {
    const CODE: &[&str] = &[
        "bim", "cs", "dax", "ipynb", "java", "js", "kql", "m", "pq", "ps1", "py", "r", "scala",
        "sh", "sql", "tmdl", "ts",
    ];
    let key = ResourceKey {
        workspace_id: String::new(),
        item_id: String::new(),
    };
    for (path, text) in files {
        let reason = if b.keep_text(&key, path, text).is_none() {
            "Not read: no room is left to keep its text."
        } else if CODE.contains(&extension(path).as_str()) {
            "Columns are not followed in files outside item folders. Its text was searched for names."
        } else {
            continue;
        };
        b.graph.unlisted.push((path.clone(), reason.into()));
    }
}

fn extension(path: &str) -> String {
    let file = path.rsplit('/').next().unwrap_or(path);
    file.rsplit_once('.')
        .map_or(String::new(), |(_, ext)| ext.to_ascii_lowercase())
}

fn text_bytes(def: &DecodedDefinition) -> usize {
    def.parts
        .iter()
        .filter_map(|p| p.text.as_ref())
        .map(String::len)
        .sum()
}

/// An item with parts that could not be decoded was not read in full, so it
/// is listed with the reason, whatever its other parts gave.
fn unusable_parts(b: &mut Builder, key: &ResourceKey, def: &DecodedDefinition) {
    let Some(first) = def.rejected.first() else {
        return;
    };
    let more = match def.rejected.len() - 1 {
        0 => String::new(),
        n => format!(" and {n} more"),
    };
    b.graph.not_read.push(NotRead {
        item: key.clone(),
        reason: format!(
            "Could not decode {}{more}; the rest was read.",
            first.raw_path
        ),
    });
}

/// Files nobody would write a column name in.
pub fn is_picture(path: &str) -> bool {
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "bmp"
            | "ico"
            | "webp"
            | "tif"
            | "tiff"
            | "woff"
            | "woff2"
            | "ttf"
            | "otf"
            | "eot"
            | "mp4"
            | "webm"
    )
}

/// Text in UTF-16, which some editors and `sqlcmd` write: by its byte-order
/// mark, or by the zero bytes that every other Latin letter leaves.
fn utf16(bytes: &[u8]) -> Option<String> {
    let (little, body) = match bytes {
        [0xFF, 0xFE, rest @ ..] => (true, rest),
        [0xFE, 0xFF, rest @ ..] => (false, rest),
        _ => {
            let head = &bytes[..bytes.len().min(4096)];
            let zeros = |odd: usize| {
                head.iter()
                    .skip(odd)
                    .step_by(2)
                    .filter(|b| **b == 0)
                    .count()
            };
            let (even, odd, half) = (zeros(0), zeros(1), head.len() / 2);
            if half < 2 || even.max(odd) * 2 < half || even.min(odd) * 8 > half {
                return None;
            }
            (odd > even, bytes)
        }
    };
    if body.len() % 2 != 0 {
        return None;
    }
    let units: Vec<u16> = body
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| {
            if little {
                u16::from_le_bytes(*c)
            } else {
                u16::from_be_bytes(*c)
            }
        })
        .collect();
    String::from_utf16(&units).ok()
}

/// The bytes of a file as text, when that is what they are.
pub fn as_text(bytes: &[u8]) -> Option<String> {
    let clean = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    match std::str::from_utf8(clean) {
        Ok(t) if !t.contains('\0') => Some(t.to_string()),
        _ => utf16(bytes),
    }
}

/// A definition with every text part decoded and without byte-order marks,
/// and what to say about parts that are not text. All text is kept for the
/// search, in the very form the readers get.
fn readable<'d>(
    b: &mut Builder,
    key: &ResourceKey,
    def: &'d DecodedDefinition,
    item_bytes: usize,
) -> (Cow<'d, DecodedDefinition>, Option<String>) {
    let home = if b.is_store(key) {
        b.canonical(key)
    } else {
        key.clone()
    };
    let mut out = Cow::Borrowed(def);
    let mut strange: Vec<&str> = Vec::new();
    let mut full = false;
    for (i, part) in def.parts.iter().enumerate() {
        let mut latin = None;
        let fixed: Option<String> = match &part.text {
            Some(t) if t.contains('\0') => utf16(&part.bytes),
            Some(t) => t.strip_prefix('\u{feff}').map(|t| t.replace("\r\n", "\n")),
            None if is_picture(&part.path) || part.bytes.is_empty() => continue,
            None => {
                let text = utf16(&part.bytes).map(|t| t.replace("\r\n", "\n"));
                if text.is_none() {
                    strange.push(&part.path);
                    // Every byte is a character in Latin-1: enough to find a
                    // name in, not to trust one read from it.
                    if part.bytes.len() <= item_bytes {
                        latin = Some(part.bytes.iter().map(|b| *b as char).collect::<String>());
                    }
                }
                text
            }
        };
        if let Some(fixed) = fixed {
            let slot = &mut out.to_mut().parts[i];
            if slot.kind == PartKind::Binary {
                slot.kind = crate::definition::part_kind(&slot.path, fixed.as_bytes());
            }
            slot.text = Some(fixed);
        }
        if part.path == ".platform" {
            continue;
        }
        let text = latin.as_deref().or(out.parts[i].text.as_deref());
        let text = text.map(|t| without_outputs(&part.path, t));
        if let Some(text) = text
            && b.keep_text(&home, &part.path, &text).is_none()
        {
            full = true;
        }
    }
    let mut problem = None;
    if let Some(first) = strange.first() {
        let more = match strange.len() - 1 {
            0 => String::new(),
            n => format!(" and {n} more"),
        };
        problem = Some(format!(
            "{first}{more} could not be read: not UTF-8 or UTF-16 text. The rest was read."
        ));
    }
    if full {
        problem = Some("Not searched for names: over the limit for all items together.".into());
    }
    (out, problem)
}

fn queue_sql(
    b: &mut Builder,
    home: &ResourceKey,
    path: &str,
    source: Option<SourceId>,
    text: &str,
    sql: &mut Sql,
) {
    match script(text) {
        Ok(found) => {
            for module in found.modules {
                let (place, home_now) = SqlHome::after_use(b, home, module.db.as_ref());
                let new = Pending {
                    item: home.clone(),
                    path: path.to_string(),
                    source,
                    module,
                    place,
                    home: home_now,
                };
                // In one file the later statement is the one that counts: a
                // stub, then its `ALTER`.
                let key = new.key();
                let old = sql
                    .modules
                    .iter()
                    .rposition(|p| p.source == source && source.is_some() && p.key() == key);
                match old {
                    Some(at) if new.module.kind != ModuleKind::Table => {
                        sql.modules[at] = new;
                    }
                    _ => sql.modules.push(new),
                }
            }
            for script in found.loose {
                let (_, home_now) = SqlHome::after_use(b, home, script.db.as_ref());
                sql.scripts.push(PendingScript {
                    item: home.clone(),
                    path: path.to_string(),
                    source,
                    script,
                    home: home_now,
                });
            }
            for (table, columns, db) in found.added {
                let (place, _) = SqlHome::after_use(b, home, db.as_ref());
                sql.added.push((place, table, columns));
            }
        }
        Err(_) => {
            let process = b.process(Process {
                item: Some(home.clone()),
                kind: ProcessKind::Script,
                name: path.to_string(),
                path: path.to_string(),
                line: 1,
                defines: None,
            });
            if let Some(source) = source {
                b.graph.texts.bind(process, source);
            }
            b.unknown(Unknown {
                process,
                line: 1,
                reason: UnknownReason::NotParsed,
                subject: text.to_string(),
                candidates: Vec::new(),
                tables: Vec::new(),
                mentions: mentions(text),
                target: None,
            });
        }
    }
}

fn schema_and_name(parts: &[String]) -> (String, String) {
    let name = parts.last().cloned().unwrap_or_default();
    let schema = parts
        .len()
        .checked_sub(2)
        .map_or("dbo".to_string(), |i| parts[i].clone());
    (schema, name)
}

pub fn tsql_home(store: &ResourceKey) -> SqlHome {
    SqlHome::new(
        SqlFlavor::Tsql,
        store.workspace_id.clone(),
        Some(store.clone()),
    )
}

/// Tables, then views in reading order, then procedures.
fn sql_modules(b: &mut Builder, sql: &Sql, cancelled: &dyn Fn() -> bool) -> Option<Routines> {
    let pending = &sql.modules;
    let mut routines = Routines::new();
    // Two files that define the same thing: both are read, and neither is
    // taken as its column list unless they agree.
    let mut lists: HashMap<SqlKey, Vec<Vec<String>>> = HashMap::new();
    for p in pending {
        let names = p
            .module
            .columns
            .iter()
            .map(|c| c.text.to_lowercase())
            .collect();
        lists.entry(p.key()).or_default().push(names);
    }
    let disputed = |key: &SqlKey, kind: ModuleKind| {
        lists.get(key).is_some_and(|l| {
            l.len() > 1 && (kind != ModuleKind::Table || l.iter().any(|x| *x != l[0]))
        })
    };
    let mut processes: Vec<Option<ProcessId>> = vec![None; pending.len()];
    let mut views: HashMap<SqlKey, usize> = HashMap::new();
    for (i, p) in pending.iter().enumerate() {
        let (schema, name) = schema_and_name(&p.module.name);
        let place = p.place.clone();
        let key = p.key();
        let kind = match p.module.kind {
            ModuleKind::Table => {
                let id = b.dataset(place, &schema, &name, DatasetKind::Table);
                if let Some(source) = p.source {
                    for c in &p.module.columns {
                        let at = b.graph.texts.place(source, c.line, None);
                        let site = Site::Col(c.col).id(c.line);
                        b.graph.texts.mark(source, &c.text, at, site, true);
                    }
                    let at = b.graph.texts.place(source, p.module.line, None);
                    b.graph.texts.mark(source, &name, at, ALL, true);
                }
                if disputed(&key, ModuleKind::Table) {
                    b.graph.unlisted.push((
                        format!("{}.{schema}.{name}", b.graph.place_name(&p.place)),
                        "Its files give it different column lists, so none was used.".into(),
                    ));
                } else {
                    let names: Vec<String> =
                        p.module.columns.iter().map(|c| c.text.clone()).collect();
                    b.set_known(id, &names);
                }
                continue;
            }
            ModuleKind::View => ProcessKind::View,
            ModuleKind::TableFunction | ModuleKind::FilledTable | ModuleKind::ScalarFunction => {
                ProcessKind::Function
            }
            ModuleKind::Procedure | ModuleKind::Trigger => ProcessKind::Procedure,
        };
        let is_view = p.module.kind.is_source();
        let defines = is_view.then(|| b.dataset(place, &schema, &name, DatasetKind::View));
        let process = b.process(Process {
            item: Some(p.item.clone()),
            kind,
            name: format!("{schema}.{name}"),
            path: p.path.clone(),
            line: p.module.line,
            defines,
        });
        if let Some(source) = p.source {
            b.graph.texts.bind(process, source);
            let at = b.graph.texts.place(source, p.module.line, None);
            b.graph.texts.mark(source, &name, at, ALL, true);
        }
        processes[i] = Some(process);
        if is_view {
            views.insert(key, i);
        } else if let (Place::Item(store), schema, name) = key {
            routines.insert((store, schema, name), process);
        }
    }
    for (place, table, columns) in &sql.added {
        let (schema, name) = schema_and_name(table);
        if let Some(id) = b.find_dataset(place, &schema, &name) {
            for c in columns {
                b.add_known(id, &c.text);
            }
        }
    }
    let reads: Vec<Vec<usize>> = pending
        .iter()
        .enumerate()
        .map(|(i, p)| {
            if !p.module.kind.is_source() {
                return Vec::new();
            }
            let deps: BTreeSet<usize> = p
                .module
                .names()
                .iter()
                .filter_map(|parts| {
                    let store = match parts.as_slice() {
                        [db, _, _] => Place::Item(b.store_by_name(&p.item.workspace_id, db)?),
                        _ => p.place.clone(),
                    };
                    let (schema, name) = schema_and_name(parts);
                    views.get(&(store, schema, name)).copied()
                })
                .filter(|d| *d != i)
                .collect();
            deps.into_iter().collect()
        })
        .collect();
    let order = read_order(&reads);
    for views_first in [true, false] {
        for &i in &order {
            if cancelled() {
                return None;
            }
            let p = &pending[i];
            let is_view = p.module.kind.is_source();
            if is_view != views_first {
                continue;
            }
            let Some(process) = processes[i] else {
                continue;
            };
            let target = b.graph.processes[process as usize].defines;
            b.next_item();
            let mut reader = SqlReader::new(b, p.home.clone(), process, &routines);
            match target {
                Some(target) if is_view => {
                    let rel = reader.read_view(&p.module);
                    let sure = !disputed(&p.key(), p.module.kind);
                    define_view(b, process, target, &rel, p.module.line, sure);
                }
                _ => reader.read_body(&p.module),
            }
        }
    }
    for p in &sql.scripts {
        if cancelled() {
            return None;
        }
        let name = [&p.script.name, &p.path]
            .into_iter()
            .find(|n| !n.is_empty())
            .map_or("script", |n| n.as_str());
        let process = b.process(Process {
            item: Some(p.item.clone()),
            kind: ProcessKind::Script,
            name: name.to_string(),
            path: p.path.clone(),
            line: p.script.line,
            defines: None,
        });
        if let Some(source) = p.source {
            b.graph.texts.bind(process, source);
        }
        b.next_item();
        SqlReader::new(b, p.home.clone(), process, &routines).read_loose(&p.script);
    }
    Some(routines)
}

fn define_view(
    b: &mut Builder,
    process: ProcessId,
    target: u32,
    rel: &Relation,
    line: u32,
    sure: bool,
) {
    b.write_by_name(
        Write {
            target,
            process,
            evidence: Evidence::Parsed,
            line,
        },
        rel,
    );
    if sure && rel.closed() && rel.fields.iter().all(|f| !f.name.is_empty()) {
        let names: Vec<String> = rel.fields.iter().map(|f| f.name.clone()).collect();
        b.set_known(target, &names);
    }
}

const SHORTCUTS: &str = "shortcuts.metadata.json";

/// A OneLake table shortcut shows the target's table under another address:
/// the same columns, declared. A shortcut to a whole schema does so for
/// every table in it.
fn shortcuts(b: &mut Builder, key: &ResourceKey, def: &DecodedDefinition) {
    let Some(text) = def
        .parts
        .iter()
        .find(|p| p.path == SHORTCUTS)
        .and_then(|p| p.text.as_deref())
    else {
        return;
    };
    let shortcut = |b: &mut Builder, name: String| {
        b.process(Process {
            item: Some(key.clone()),
            kind: ProcessKind::Shortcut,
            name,
            path: SHORTCUTS.into(),
            line: 1,
            defines: None,
        })
    };
    let Ok(list) = serde_json::from_str::<serde_json::Value>(text) else {
        let process = shortcut(b, "shortcuts".into());
        let gap = Gap::new(UnknownReason::NotParsed, text, 1);
        b.gap(process, &gap, "");
        return;
    };
    let spans = Spans::of(text);
    // Lakehouses with schemas say which one is the default.
    let schemas = def
        .parts
        .iter()
        .find(|p| p.path == "lakehouse.metadata.json")
        .and_then(|p| p.text.as_deref())
        .and_then(|t| serde_json::from_str::<serde_json::Value>(t).ok())
        .is_some_and(|v| v.get("defaultSchema").is_some());
    for (i, s) in list.as_array().into_iter().flatten().enumerate() {
        let text = |p: &str| {
            s.pointer(p)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        };
        b.extent = spans.get(&format!("/{i}")).map(|r| Extent {
            from: r.start,
            to: r.end,
            exact: false,
        });
        let folder = text("/path");
        let name = text("/name");
        let own = format!("{}/{name}", folder.trim_matches('/'));
        let to = pyspark::table_path(&own);
        let target_item = text("/target/oneLake/itemId");
        let target_path = text("/target/oneLake/path");
        let from = pyspark::table_path(&target_path);
        let process = shortcut(
            b,
            to.as_ref().map_or_else(
                || own.clone(),
                |(schema, table)| format!("{schema}.{table}"),
            ),
        );
        let place = if target_item == crate::evidence::EMPTY_GUID {
            Some(Place::Item(key.clone()))
        } else if target_item.is_empty() {
            None
        } else {
            Some(b.item_by_id(&target_item).map_or_else(
                || Place::External(format!("OneLake item {target_item}")),
                Place::Item,
            ))
        };
        let whole = target_path.trim_matches('/').eq_ignore_ascii_case("Tables");
        let folder_only = folder.trim_matches('/').eq_ignore_ascii_case("Tables");
        if let Some(place) = &place
            && folder_only
            && (schemas || whole)
            && (whole || target_path.trim_matches('/').matches('/').count() == 1)
        {
            let theirs = match (&from, whole) {
                (Some((_, schema)), false) => schema.clone(),
                _ => "dbo".to_string(),
            };
            b.saw(process, &name, 1, Site::Next);
            b.saw(process, &theirs, 1, Site::Next);
            b.schema_shortcut(key, &name, place.clone(), &theirs, process);
            b.extent = None;
            continue;
        }
        match (place, from, to) {
            (Some(place), Some((from_schema, from_table)), Some((schema, table))) => {
                b.saw(process, &from_table, 1, Site::Next);
                b.saw(process, &table, 1, Site::Next);
                let from = b.dataset(place, &from_schema, &from_table, DatasetKind::Table);
                let to = b.dataset(Place::Item(key.clone()), &schema, &table, DatasetKind::View);
                b.mirror(process, from, to);
            }
            // Files, another cloud, or a table seen as files: no column can
            // be named here, but whatever reads it reads something else.
            (place, from, to) => {
                let mut gap = Gap::new(
                    if place.is_some() {
                        UnknownReason::NotFollowed
                    } else {
                        UnknownReason::OutsideSource
                    },
                    s.get("target")
                        .map_or_else(|| own.clone(), ToString::to_string),
                    1,
                );
                if let (Some(place), Some((schema, table))) = (place, from) {
                    gap.tables
                        .push(b.dataset(place, &schema, &table, DatasetKind::Table));
                }
                let to = to.map(|(schema, table)| {
                    b.dataset(Place::Item(key.clone()), &schema, &table, DatasetKind::View)
                });
                b.gap_into(process, &gap, "", to);
            }
        }
        b.extent = None;
    }
}

/// A notebook file with what its cells printed blanked out: results are not
/// code. Every line and byte stays where it is.
fn without_outputs<'t>(path: &str, text: &'t str) -> Cow<'t, str> {
    if !path.to_lowercase().ends_with(".ipynb") {
        return Cow::Borrowed(text);
    }
    let spans = Spans::of(text);
    let mut bytes = Cow::Borrowed(text.as_bytes());
    for i in 0.. {
        let cell = format!("/cells/{i}");
        let Some(whole) = spans.exact(&cell) else {
            break;
        };
        if let Some(r) = spans.exact(&format!("{cell}/outputs"))
            && r.end <= whole.end
        {
            for b in &mut bytes.to_mut()[r.start as usize..r.end as usize] {
                if *b != b'\n' {
                    *b = b' ';
                }
            }
        }
    }
    match bytes {
        Cow::Borrowed(_) => Cow::Borrowed(text),
        Cow::Owned(b) => String::from_utf8(b).map_or(Cow::Borrowed(text), Cow::Owned),
    }
}
