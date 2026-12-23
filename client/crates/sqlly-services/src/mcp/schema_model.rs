//! One database's schema as a graph: lookup, relationships, join planning and
//! search. Pure, so every MCP tool that reasons about structure shares it and
//! it can be tested without a database.

use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet};

use sqlly_ai::catalog::infer::{
    CandidateTargetIndex, InferenceColumn, InferenceObject, InferenceOptions, infer_relationships,
    normalize, singularize,
};

use crate::metadata::{BulkColumnRow, ForeignKeyRow, PrimaryKeyRow};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    pub type_name: String,
    pub nullable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
    pub schema: String,
    pub name: String,
    pub is_view: bool,
    pub columns: Vec<Column>,
    pub primary_key: Vec<String>,
}

impl Table {
    pub fn label(&self) -> String {
        if self.schema.is_empty() {
            self.name.clone()
        } else {
            format!("{}.{}", self.schema, self.name)
        }
    }

    pub fn column(&self, name: &str) -> Option<&Column> {
        self.columns
            .iter()
            .find(|column| column.name.eq_ignore_ascii_case(name))
    }
}

/// A link from a referencing table to the table it refers to.
#[derive(Debug, Clone, PartialEq)]
pub struct Link {
    pub name: String,
    pub from: usize,
    pub from_columns: Vec<String>,
    pub to: usize,
    pub to_columns: Vec<String>,
    /// False when guessed from names and types.
    pub declared: bool,
    pub confidence: f64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Routine {
    pub schema: String,
    pub name: String,
    pub kind: String,
}

#[derive(Debug, Clone, Default)]
pub struct Model {
    pub tables: Vec<Table>,
    pub links: Vec<Link>,
    pub routines: Vec<Routine>,
    /// What could not be read, so tools can say so.
    pub gaps: Vec<String>,
}

/// One join in a plan. `multiplies` is set when the step walks from a parent
/// to its children, which can repeat the rows already joined.
#[derive(Debug, Clone, PartialEq)]
pub struct JoinStep {
    pub link: usize,
    pub known: usize,
    pub added: usize,
    pub multiplies: bool,
    pub optional: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub table: usize,
    pub score: f64,
    pub columns: Vec<String>,
    pub why: Vec<String>,
    /// The words of the search this table answers.
    pub matched: Vec<String>,
    /// Those of them found in the table's own name.
    pub named: Vec<String>,
}

impl Model {
    pub fn build(
        names: Vec<(String, String, bool)>,
        columns: &[BulkColumnRow],
        keys: &[PrimaryKeyRow],
        foreign_keys: &[ForeignKeyRow],
        routines: Vec<Routine>,
    ) -> Self {
        let mut tables: Vec<Table> = names
            .into_iter()
            .map(|(schema, name, is_view)| Table {
                schema,
                name,
                is_view,
                columns: Vec::new(),
                primary_key: Vec::new(),
            })
            .collect();
        tables.sort_by_key(|table| table.label().to_lowercase());
        let index: HashMap<(String, String), usize> = tables
            .iter()
            .enumerate()
            .map(|(i, t)| ((t.schema.to_lowercase(), t.name.to_lowercase()), i))
            .collect();
        let at = |schema: &str, name: &str| {
            index
                .get(&(schema.to_lowercase(), name.to_lowercase()))
                .copied()
        };
        for row in columns {
            if let Some(i) = at(&row.schema, &row.object) {
                tables[i].columns.push(Column {
                    name: row.column.clone(),
                    type_name: row.type_name.clone().unwrap_or_default(),
                    nullable: row.nullable.unwrap_or(true),
                });
            }
        }
        let mut keys: Vec<&PrimaryKeyRow> = keys.iter().collect();
        keys.sort_by_key(|key| key.key_ordinal);
        for key in keys {
            if let Some(i) = at(&key.schema, &key.table) {
                tables[i].primary_key.push(key.column.clone());
            }
        }

        let mut grouped: BTreeMap<(String, usize, usize), Link> = BTreeMap::new();
        for row in foreign_keys {
            let (Some(from), Some(to)) = (
                at(&row.from_schema, &row.from_table),
                at(&row.to_schema, &row.to_table),
            ) else {
                continue;
            };
            let link = grouped
                .entry((row.constraint_name.clone(), from, to))
                .or_insert_with(|| Link {
                    name: row.constraint_name.clone(),
                    from,
                    from_columns: Vec::new(),
                    to,
                    to_columns: Vec::new(),
                    declared: true,
                    confidence: 1.0,
                });
            if !link.from_columns.contains(&row.from_column) {
                link.from_columns.push(row.from_column.clone());
                link.to_columns.push(row.to_column.clone());
            }
        }
        let mut links: Vec<Link> = grouped.into_values().collect();
        links.extend(infer_links(&tables, &links));
        Self {
            tables,
            links,
            routines,
            gaps: Vec::new(),
        }
    }

    /// Find a table by `schema.name` or bare name, quoted or not.
    pub fn find(&self, name: &str) -> Result<usize, String> {
        let parts: Vec<String> = name
            .split('.')
            .map(|part| {
                part.trim()
                    .trim_matches(|c| matches!(c, '[' | ']' | '"' | '`'))
                    .to_lowercase()
            })
            .filter(|part| !part.is_empty())
            .collect();
        let Some(bare) = parts.last() else {
            return Err("name a table".into());
        };
        let schema = parts.len().checked_sub(2).map(|i| parts[i].as_str());
        let matches: Vec<usize> = self
            .tables
            .iter()
            .enumerate()
            .filter(|(_, t)| {
                t.name.to_lowercase() == *bare
                    && schema.is_none_or(|schema| t.schema.to_lowercase() == schema)
            })
            .map(|(i, _)| i)
            .collect();
        match matches.as_slice() {
            [one] => Ok(*one),
            [] => {
                let near: Vec<String> = self
                    .search(bare, &[], 3)
                    .into_iter()
                    .map(|hit| self.tables[hit.table].label())
                    .collect();
                Err(if near.is_empty() {
                    format!("no table or view named {name}")
                } else {
                    format!(
                        "no table or view named {name}; did you mean {}?",
                        near.join(", ")
                    )
                })
            }
            many => Err(format!(
                "{name} is in more than one schema: {}",
                many.iter()
                    .map(|i| self.tables[*i].label())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        }
    }

    /// The same schema without the tables and routines `allowed` turns down.
    pub fn only(&self, allowed: impl Fn(&str, &str) -> bool) -> Self {
        let mut moved = vec![None; self.tables.len()];
        let mut tables = Vec::new();
        for (at, table) in self.tables.iter().enumerate() {
            if allowed(&table.schema, &table.name) {
                moved[at] = Some(tables.len());
                tables.push(table.clone());
            }
        }
        let links = self
            .links
            .iter()
            .filter_map(|link| {
                let (from, to) = (moved[link.from]?, moved[link.to]?);
                Some(Link {
                    from,
                    to,
                    ..link.clone()
                })
            })
            .collect();
        Self {
            tables,
            links,
            routines: self
                .routines
                .iter()
                .filter(|routine| allowed(&routine.schema, &routine.name))
                .cloned()
                .collect(),
            gaps: self.gaps.clone(),
        }
    }

    pub fn links_of(&self, table: usize) -> impl Iterator<Item = (usize, &Link)> {
        self.links
            .iter()
            .enumerate()
            .filter(move |(_, link)| link.from == table || link.to == table)
    }

    pub fn describe_link(&self, link: &Link) -> String {
        let source = if link.declared {
            "declared".to_string()
        } else {
            format!("inferred, {:.0}% confidence", link.confidence * 100.0)
        };
        format!(
            "{}({}) -> {}({})  [{source}]",
            self.tables[link.from].label(),
            link.from_columns.join(", "),
            self.tables[link.to].label(),
            link.to_columns.join(", ")
        )
    }

    /// The cheapest set of joins that connects `wanted`, in an order that can
    /// be written as one FROM clause. Declared links are preferred to guesses.
    /// `Err` holds the tables nothing connects.
    pub fn plan_joins(&self, wanted: &[usize]) -> Result<Vec<JoinStep>, Vec<usize>> {
        let Some(&root) = wanted.first() else {
            return Ok(Vec::new());
        };
        let mut joined: HashSet<usize> = HashSet::from([root]);
        let mut optional: HashSet<usize> = HashSet::new();
        let mut steps = Vec::new();
        loop {
            let missing: Vec<usize> = wanted
                .iter()
                .copied()
                .filter(|t| !joined.contains(t))
                .collect();
            if missing.is_empty() {
                return Ok(steps);
            }
            let Some(path) = self.shortest(&joined, &missing) else {
                return Err(missing);
            };
            for (link_index, known, added) in path {
                if !joined.insert(added) {
                    continue;
                }
                let link = &self.links[link_index];
                let to_parent = link.from == known;
                let nullable = link.from_columns.iter().any(|name| {
                    self.tables[link.from]
                        .column(name)
                        .is_some_and(|c| c.nullable)
                });
                // A nullable key, a missing child, or anything hanging off an
                // optional table can drop rows from an inner join.
                let is_optional = !to_parent || nullable || optional.contains(&known);
                if is_optional {
                    optional.insert(added);
                }
                steps.push(JoinStep {
                    link: link_index,
                    known,
                    added,
                    multiplies: !to_parent && !self.is_one_to_one(link),
                    optional: is_optional,
                });
            }
        }
    }

    /// A child whose whole primary key is the foreign key has at most one row
    /// per parent.
    fn is_one_to_one(&self, link: &Link) -> bool {
        let key = &self.tables[link.from].primary_key;
        !key.is_empty()
            && key.len() == link.from_columns.len()
            && key.iter().all(|column| {
                link.from_columns
                    .iter()
                    .any(|c| c.eq_ignore_ascii_case(column))
            })
    }

    /// Dijkstra from everything already joined to the nearest missing table,
    /// as `(link, from, to)` hops.
    fn shortest(
        &self,
        joined: &HashSet<usize>,
        missing: &[usize],
    ) -> Option<Vec<(usize, usize, usize)>> {
        // Whole numbers, so the heap can order them.
        let cost = |link: &Link| {
            if link.declared {
                10u32
            } else {
                12 + ((1.0 - link.confidence.clamp(0.0, 1.0)) * 20.0) as u32
            }
        };
        let mut best: HashMap<usize, u32> = joined.iter().map(|t| (*t, 0)).collect();
        let mut came: HashMap<usize, (usize, usize)> = HashMap::new();
        let mut start: Vec<usize> = joined.iter().copied().collect();
        start.sort_unstable();
        let mut heap: BinaryHeap<std::cmp::Reverse<(u32, usize)>> = start
            .into_iter()
            .map(|t| std::cmp::Reverse((0, t)))
            .collect();
        while let Some(std::cmp::Reverse((spent, at))) = heap.pop() {
            if missing.contains(&at) {
                let mut path = Vec::new();
                let mut node = at;
                while let Some((link, previous)) = came.get(&node) {
                    path.push((*link, *previous, node));
                    node = *previous;
                }
                path.reverse();
                return Some(path);
            }
            if spent > best.get(&at).copied().unwrap_or(u32::MAX) {
                continue;
            }
            for (index, link) in self.links_of(at) {
                let next = if link.from == at { link.to } else { link.from };
                let total = spent + cost(link);
                if total < best.get(&next).copied().unwrap_or(u32::MAX) {
                    best.insert(next, total);
                    came.insert(next, (index, at));
                    heap.push(std::cmp::Reverse((total, next)));
                }
            }
        }
        None
    }

    /// Rank tables against plain words. Matches names, word stems and a fixed
    /// list of business synonyms; `terms` adds the meanings saved with
    /// `remember`.
    pub fn search(&self, query: &str, terms: &[(String, String)], limit: usize) -> Vec<Hit> {
        let mut wanted: Vec<(String, f64, String)> = Vec::new();
        for word in words(query) {
            if STOP_WORDS.contains(&word.as_str()) {
                continue;
            }
            let stem = singularize(&word);
            for group in SYNONYMS {
                if group.contains(&stem.as_str()) {
                    for other in group.iter().filter(|other| **other != stem) {
                        wanted.push((other.to_string(), 0.6, word.clone()));
                    }
                }
            }
            wanted.push((stem, 1.0, word));
        }
        let lower = query.to_lowercase();
        for (term, meaning) in terms {
            if lower.contains(&term.to_lowercase()) {
                for word in words(meaning) {
                    if !STOP_WORDS.contains(&word.as_str()) {
                        wanted.push((singularize(&word), 0.8, term.clone()));
                    }
                }
            }
        }
        let mut hits: Vec<Hit> = self
            .tables
            .iter()
            .enumerate()
            .filter_map(|(index, table)| score_table(index, table, &wanted))
            .collect();
        hits.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.table.cmp(&b.table)));
        hits.truncate(limit);
        hits
    }

    /// Tables grouped by how they connect, biggest group first. Each group
    /// comes with its most connected table.
    pub fn areas(&self) -> Vec<(usize, Vec<usize>)> {
        let mut seen = HashSet::new();
        let mut areas = Vec::new();
        for start in 0..self.tables.len() {
            if self.tables[start].is_view || !seen.insert(start) {
                continue;
            }
            let mut group = vec![start];
            let mut next = 0;
            while next < group.len() {
                let at = group[next];
                next += 1;
                for (_, link) in self.links_of(at) {
                    let other = if link.from == at { link.to } else { link.from };
                    if !self.tables[other].is_view && seen.insert(other) {
                        group.push(other);
                    }
                }
            }
            let hub = *group
                .iter()
                .max_by_key(|t| (self.links_of(**t).count(), std::cmp::Reverse(**t)))
                .unwrap_or(&start);
            areas.push((hub, group));
        }
        areas.sort_by_key(|(_, group)| std::cmp::Reverse(group.len()));
        areas
    }
}

fn infer_links(tables: &[Table], declared: &[Link]) -> Vec<Link> {
    let objects: Vec<InferenceObject> = tables
        .iter()
        .enumerate()
        .map(|(index, table)| InferenceObject {
            object_key: index.to_string(),
            namespace: Some(table.schema.clone()),
            name: table.name.clone(),
            is_table_like: !table.is_view,
            columns: table
                .columns
                .iter()
                .map(|column| InferenceColumn {
                    name: column.name.clone(),
                    type_name: Some(column.type_name.clone()).filter(|t| !t.is_empty()),
                })
                .collect(),
        })
        .collect();
    let targets = CandidateTargetIndex::build(&objects);
    let options = InferenceOptions::default();
    let mut out = Vec::new();
    for (from, object) in objects.iter().enumerate() {
        let known: Vec<String> = declared
            .iter()
            .filter(|link| link.from == from)
            .flat_map(|link| link.from_columns.clone())
            .collect();
        for edge in infer_relationships(object, &targets, &known, &options) {
            let Ok(to) = edge.to_object_key.parse::<usize>() else {
                continue;
            };
            if to == from {
                continue;
            }
            out.push(Link {
                name: String::new(),
                from,
                from_columns: vec![edge.from_column],
                to,
                to_columns: vec![edge.to_column],
                declared: false,
                confidence: edge.confidence,
            });
        }
    }
    out
}

fn score_table(index: usize, table: &Table, wanted: &[(String, f64, String)]) -> Option<Hit> {
    let name_words: Vec<String> = words(&table.name).iter().map(|w| singularize(w)).collect();
    let folded = singularize(&normalize(&table.name));
    let mut score = 0.0;
    let mut columns: Vec<String> = Vec::new();
    let mut why: Vec<String> = Vec::new();
    let mut covered: HashSet<&str> = HashSet::new();
    let mut named: HashSet<&str> = HashSet::new();
    let explain = |asked: &str, found: &str| {
        if singularize(asked) == found {
            format!("\"{asked}\"")
        } else {
            format!("\"{asked}\" ~ {found}")
        }
    };
    for (word, weight, asked) in wanted {
        let mut best = 0.0f64;
        if folded == *word || name_words.len() == 1 && name_words[0] == *word {
            best = 10.0;
        } else if name_words.contains(word) {
            best = 6.0;
        } else if word.len() >= 4 && folded.contains(word.as_str()) {
            best = 3.0;
        }
        if best > 0.0 {
            named.insert(asked);
            why.push(format!("name matches {}", explain(asked, word)));
        }
        let mut column_hits = 0;
        for column in &table.columns {
            let matches = words(&column.name).iter().any(|w| singularize(w) == *word)
                || word.len() >= 4 && normalize(&column.name).contains(word.as_str());
            if matches {
                column_hits += 1;
                if !columns.contains(&column.name) {
                    columns.push(column.name.clone());
                }
            }
        }
        if column_hits > 0 {
            best += 2.0 + f64::from(column_hits.min(3) - 1) * 0.5;
            why.push(format!("columns match {}", explain(asked, word)));
        }
        if best > 0.0 {
            covered.insert(asked);
            score += best * weight;
        }
    }
    if score == 0.0 {
        return None;
    }
    // A table that answers more of the question beats one strong word.
    score *= 1.0 + (covered.len() as f64 - 1.0) * 0.5;
    if table.is_view {
        score *= 0.9;
    }
    let mut seen = HashSet::new();
    why.retain(|reason| seen.insert(reason.clone()));
    Some(Hit {
        table: index,
        score,
        columns,
        why,
        matched: covered.into_iter().map(str::to_string).collect(),
        named: named.into_iter().map(str::to_string).collect(),
    })
}

/// Split on separators and camel case: `OrderDetails_v2` -> order, details, v2.
pub fn words(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut current = String::new();
    let chars: Vec<char> = text.chars().collect();
    for (i, c) in chars.iter().enumerate() {
        if !c.is_alphanumeric() {
            if !current.is_empty() {
                out.push(std::mem::take(&mut current));
            }
            continue;
        }
        let starts_word = c.is_uppercase()
            && i > 0
            && (chars[i - 1].is_lowercase()
                || chars[i - 1].is_uppercase()
                    && chars.get(i + 1).is_some_and(|next| next.is_lowercase()));
        if starts_word && !current.is_empty() {
            out.push(std::mem::take(&mut current));
        }
        current.extend(c.to_lowercase());
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

const STOP_WORDS: &[&str] = &[
    "a", "an", "and", "any", "are", "as", "at", "by", "each", "every", "find", "for", "from",
    "get", "has", "have", "how", "in", "is", "it", "last", "list", "many", "me", "most", "much",
    "of", "on", "or", "our", "per", "show", "that", "the", "their", "they", "this", "to", "we",
    "what", "when", "where", "which", "who", "with",
];

const SYNONYMS: &[&[&str]] = &[
    &[
        "customer",
        "client",
        "account",
        "buyer",
        "consumer",
        "subscriber",
        "member",
    ],
    &[
        "order",
        "purchase",
        "sale",
        "transaction",
        "booking",
        "buy",
        "bought",
    ],
    &["invoice", "bill", "receipt", "statement"],
    &["payment", "charge", "remittance", "settlement"],
    &["employee", "staff", "worker", "personnel", "agent"],
    &["user", "login", "principal", "account"],
    &["product", "item", "sku", "article", "merchandise", "good"],
    &["vendor", "supplier", "seller", "provider"],
    &[
        "shipment", "shipping", "delivery", "dispatch", "freight", "shipper",
    ],
    &["address", "location", "site", "region", "territory"],
    &["price", "cost", "amount", "rate", "fee", "total"],
    &[
        "revenue", "sale", "income", "turnover", "amount", "price", "total", "order",
    ],
    &["date", "day", "week", "month", "quarter", "year", "when"],
    &["category", "type", "class", "group", "kind"],
    &["status", "state", "stage", "phase"],
    &["stock", "inventory", "quantity", "warehouse", "unit"],
    &["refund", "return", "reversal", "credit"],
    &["ticket", "case", "issue", "incident"],
    &["department", "division", "team", "unit"],
    &["phone", "telephone", "mobile", "fax"],
    &["discount", "promotion", "coupon", "rebate"],
];

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    fn column(object: &str, column: &str, type_name: &str, nullable: bool) -> BulkColumnRow {
        BulkColumnRow {
            schema: "dbo".into(),
            object: object.into(),
            column: column.into(),
            type_name: Some(type_name.into()),
            nullable: Some(nullable),
            is_identity: false,
        }
    }

    fn fk(name: &str, from: (&str, &str), to: (&str, &str)) -> ForeignKeyRow {
        ForeignKeyRow {
            constraint_name: name.into(),
            from_schema: "dbo".into(),
            from_table: from.0.into(),
            from_column: from.1.into(),
            to_schema: "dbo".into(),
            to_table: to.0.into(),
            to_column: to.1.into(),
        }
    }

    pub(in crate::mcp) fn shop() -> Model {
        let names = ["Customers", "Orders", "OrderDetails", "Products", "Audit"]
            .iter()
            .map(|n| ("dbo".to_string(), n.to_string(), false))
            .collect();
        let columns = [
            column("Customers", "CustomerID", "int", false),
            column("Customers", "CompanyName", "nvarchar", false),
            column("Orders", "OrderID", "int", false),
            column("Orders", "CustomerID", "int", true),
            column("Orders", "Freight", "money", true),
            column("OrderDetails", "OrderID", "int", false),
            column("OrderDetails", "ProductID", "int", false),
            column("OrderDetails", "Quantity", "int", false),
            column("Products", "ProductID", "int", false),
            column("Products", "ProductName", "nvarchar", false),
            column("Audit", "Message", "nvarchar", true),
        ];
        let key = |table: &str, column: &str, n: i64| PrimaryKeyRow {
            schema: "dbo".into(),
            table: table.into(),
            column: column.into(),
            key_ordinal: n,
        };
        Model::build(
            names,
            &columns,
            &[
                key("Customers", "CustomerID", 1),
                key("Orders", "OrderID", 1),
                key("OrderDetails", "ProductID", 2),
                key("OrderDetails", "OrderID", 1),
                key("Products", "ProductID", 1),
            ],
            &[
                fk(
                    "fk_o_c",
                    ("Orders", "CustomerID"),
                    ("Customers", "CustomerID"),
                ),
                fk("fk_d_o", ("OrderDetails", "OrderID"), ("Orders", "OrderID")),
            ],
            vec![],
        )
    }

    #[test]
    fn a_denied_table_takes_its_links_with_it() {
        let model = shop();
        let denied = model.tables[model.links[0].to].name.clone();
        let rest = model.only(|_, name| name != denied);
        assert_eq!(rest.tables.len(), model.tables.len() - 1);
        assert!(rest.find(&denied).is_err());
        for link in &rest.links {
            let whole = model
                .links
                .iter()
                .find(|other| other.name == link.name && other.from_columns == link.from_columns)
                .unwrap();
            assert_eq!(
                rest.tables[link.from].label(),
                model.tables[whole.from].label()
            );
            assert_eq!(rest.tables[link.to].label(), model.tables[whole.to].label());
        }
    }

    #[test]
    fn words_split_camel_case_and_separators() {
        assert_eq!(words("OrderDetails_v2"), ["order", "details", "v2"]);
        assert_eq!(words("HTTPStatus"), ["http", "status"]);
    }

    #[test]
    fn composite_keys_keep_their_order() {
        let model = shop();
        let table = &model.tables[model.find("orderdetails").unwrap()];
        assert_eq!(table.primary_key, ["OrderID", "ProductID"]);
    }

    #[test]
    fn find_takes_quoted_and_bare_names_and_suggests() {
        let model = shop();
        assert_eq!(model.find("[dbo].[Orders]"), model.find("orders"));
        let error = model.find("order").unwrap_err();
        assert!(error.contains("dbo.Orders"), "{error}");
        assert!(model.find("other.Orders").is_err());
    }

    #[test]
    fn an_undeclared_relationship_is_inferred_and_labelled() {
        let model = shop();
        let products = model.find("Products").unwrap();
        let link = model
            .links
            .iter()
            .find(|link| link.to == products)
            .expect("ProductID points at Products");
        assert!(!link.declared);
        assert!(model.describe_link(link).contains("inferred"));
    }

    #[test]
    fn a_join_plan_walks_through_the_tables_between() {
        let model = shop();
        let wanted = [
            model.find("Customers").unwrap(),
            model.find("Products").unwrap(),
        ];
        let steps = model.plan_joins(&wanted).unwrap();
        let added: Vec<String> = steps
            .iter()
            .map(|s| model.tables[s.added].name.clone())
            .collect();
        assert_eq!(added, ["Orders", "OrderDetails", "Products"]);
        assert!(steps[0].multiplies && steps[1].multiplies);
        assert!(!steps[2].multiplies);
    }

    #[test]
    fn a_nullable_key_makes_the_join_optional() {
        let model = shop();
        let wanted = [
            model.find("Orders").unwrap(),
            model.find("Customers").unwrap(),
        ];
        let steps = model.plan_joins(&wanted).unwrap();
        assert!(steps[0].optional && !steps[0].multiplies);
    }

    #[test]
    fn unconnected_tables_are_named() {
        let model = shop();
        let audit = model.find("Audit").unwrap();
        let orders = model.find("Orders").unwrap();
        assert_eq!(model.plan_joins(&[orders, audit]), Err(vec![audit]));
    }

    #[test]
    fn search_uses_synonyms_and_saved_terms() {
        let model = shop();
        let top = |query: &str, terms: &[(String, String)]| {
            model
                .search(query, terms, 1)
                .first()
                .map(|hit| model.tables[hit.table].name.clone())
        };
        assert_eq!(top("which clients", &[]).as_deref(), Some("Customers"));
        assert_eq!(top("merchandise", &[]).as_deref(), Some("Products"));
        assert_eq!(top("whales", &[]), None);
        let terms = [(
            "whales".to_string(),
            "customers with large orders".to_string(),
        )];
        assert!(top("whales", &terms).is_some());
    }

    #[test]
    fn areas_group_connected_tables() {
        let model = shop();
        let areas = model.areas();
        assert_eq!(areas[0].1.len(), 4);
        assert_eq!(areas[1].1.len(), 1);
    }
}
