//! Read `CREATE PROPERTY GRAPH` statements back into [`PropertyGraph`]s.
//!
//! The translators need the graph a query runs against (labels, keys, edge
//! endpoint columns). On a connection that information comes from the
//! catalog; this reader also takes it from DDL in the editor, so a script
//! that creates a graph and then queries it converts without a round trip.
//!
//! It accepts the ISO SQL/PGQ form PostgreSQL 19, Oracle 23ai and DuckPGQ
//! share (`VERTEX|NODE TABLES`, `EDGE|RELATIONSHIP TABLES`, `KEY`, `SOURCE
//! KEY … REFERENCES`, `LABEL`, `DEFAULT LABEL`, `PROPERTIES (…)`, `NO
//! PROPERTIES`, `PROPERTIES ALL COLUMNS`). Anything it does not understand
//! inside an element is skipped to the next comma, so a half-typed statement
//! still yields the elements before the damage.

use super::{SqlTok, join_tokens, sql_tokens};
use sqlly_lang::graph::{
    EdgeConnection, EdgeEndpoint, EdgeTable, LabelDef, PropertyDef, PropertyGraph, TableRef,
    VertexTable,
};
use sqlly_lang::sqlmodel::Dialect;

/// Every `CREATE [OR REPLACE] [TEMP[ORARY]] PROPERTY GRAPH` in `text`.
pub fn parse_create_property_graphs(text: &str, dialect: Dialect) -> Vec<PropertyGraph> {
    let toks = sql_tokens(text, dialect);
    let mut out = Vec::new();
    let mut i = 0;
    while i < toks.len() {
        if toks[i].is_word("create")
            && let Some(start) = graph_header(&toks, i + 1)
        {
            let mut p = DdlParser {
                toks: &toks,
                pos: start,
            };
            if let Some(g) = p.graph() {
                out.push(g);
            }
            i = p.pos.max(i + 1);
            continue;
        }
        i += 1;
    }
    out
}

/// Position after `PROPERTY GRAPH` when `toks[at..]` continues a CREATE
/// statement for a property graph.
fn graph_header(toks: &[SqlTok], mut at: usize) -> Option<usize> {
    if toks.get(at)?.is_word("or") && toks.get(at + 1)?.is_word("replace") {
        at += 2;
    }
    if toks
        .get(at)
        .is_some_and(|t| t.is_word("temp") || t.is_word("temporary"))
    {
        at += 1;
    }
    (toks.get(at)?.is_word("property") && toks.get(at + 1)?.is_word("graph")).then_some(at + 2)
}

struct DdlParser<'a> {
    toks: &'a [SqlTok],
    pos: usize,
}

impl<'a> DdlParser<'a> {
    fn peek(&self) -> Option<&'a SqlTok> {
        self.toks.get(self.pos)
    }

    fn at_word(&self, w: &str) -> bool {
        self.peek().is_some_and(|t| t.is_word(w))
    }

    fn eat_word(&mut self, w: &str) -> bool {
        if self.at_word(w) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn at_punct(&self, p: &str) -> bool {
        self.peek().is_some_and(|t| t.is_punct(p))
    }

    fn eat_punct(&mut self, p: &str) -> bool {
        if self.at_punct(p) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn name(&mut self) -> Option<String> {
        let t = self.peek()?;
        if t.is_name() {
            self.pos += 1;
            Some(t.value.clone())
        } else {
            None
        }
    }

    /// `a` or `a.b` (the last part is the name).
    fn qualified(&mut self) -> Option<TableRef> {
        let first = self.name()?;
        if self.at_punct(".") && self.toks.get(self.pos + 1).is_some_and(SqlTok::is_name) {
            self.pos += 1;
            let second = self.name()?;
            return Some(TableRef::new(Some(&first), &second));
        }
        Some(TableRef::new(None, &first))
    }

    /// `( a, b )` of plain names.
    fn name_list(&mut self) -> Option<Vec<String>> {
        if !self.eat_punct("(") {
            return None;
        }
        let mut out = Vec::new();
        while let Some(t) = self.peek() {
            if t.is_punct(")") {
                self.pos += 1;
                return Some(out);
            }
            if t.is_punct(",") {
                self.pos += 1;
                continue;
            }
            match self.name() {
                Some(n) => out.push(n),
                None => self.pos += 1,
            }
        }
        Some(out)
    }

    fn graph(&mut self) -> Option<PropertyGraph> {
        let name = self.qualified()?;
        let mut g = PropertyGraph::new(&name.name);
        g.schema = name.schema;
        loop {
            if self.eat_word("vertex") || self.eat_word("node") {
                if !self.eat_word("tables") {
                    break;
                }
                self.element_list(|p| p.vertex_table().map(Element::Vertex), &mut g);
            } else if self.eat_word("edge") || self.eat_word("relationship") {
                if !self.eat_word("tables") {
                    break;
                }
                self.element_list(|p| p.edge_table().map(Element::Edge), &mut g);
            } else {
                break;
            }
        }
        Some(g)
    }

    fn element_list(
        &mut self,
        mut one: impl FnMut(&mut Self) -> Option<Element>,
        g: &mut PropertyGraph,
    ) {
        if !self.eat_punct("(") {
            return;
        }
        loop {
            let Some(t) = self.peek() else { return };
            if t.is_punct(")") {
                self.pos += 1;
                return;
            }
            if t.is_punct(";") {
                return;
            }
            let before = self.pos;
            match one(self) {
                Some(Element::Vertex(v)) => g.vertex_tables.push(v),
                Some(Element::Edge(e)) => g.edge_tables.push(e),
                None => {}
            }
            self.skip_to_element_end();
            self.eat_punct(",");
            if self.pos == before {
                self.pos += 1;
            }
        }
    }

    /// Skip to the `,` or `)` that ends the current element, over nested
    /// parens.
    fn skip_to_element_end(&mut self) {
        let mut depth = 0usize;
        while let Some(t) = self.peek() {
            if t.is_punct("(") {
                depth += 1;
            } else if t.is_punct(")") {
                if depth == 0 {
                    return;
                }
                depth -= 1;
            } else if (t.is_punct(",") && depth == 0) || t.is_punct(";") {
                return;
            }
            self.pos += 1;
        }
    }

    fn table_and_alias(&mut self) -> Option<(TableRef, String)> {
        let table = self.qualified()?;
        let alias = if self.eat_word("as") {
            self.name()?
        } else {
            table.name.clone()
        };
        Some((table, alias))
    }

    fn vertex_table(&mut self) -> Option<VertexTable> {
        let (table, alias) = self.table_and_alias()?;
        let mut key = Vec::new();
        if self.eat_word("key") {
            key = self.name_list().unwrap_or_default();
        }
        let labels = self.labels(&alias);
        Some(VertexTable {
            alias,
            table,
            key,
            labels,
        })
    }

    fn edge_table(&mut self) -> Option<EdgeTable> {
        let (table, alias) = self.table_and_alias()?;
        let mut key = Vec::new();
        if self.eat_word("key") {
            key = self.name_list().unwrap_or_default();
        }
        let source = if self.eat_word("source") {
            self.endpoint()
        } else {
            None
        };
        let destination = if self.eat_word("destination") {
            self.endpoint()
        } else {
            None
        };
        let labels = self.labels(&alias);
        let connections = match (source, destination) {
            (Some(source), Some(destination)) => vec![EdgeConnection {
                source,
                destination,
            }],
            _ => Vec::new(),
        };
        Some(EdgeTable {
            alias,
            table,
            key,
            connections,
            labels,
        })
    }

    /// `[KEY (cols) REFERENCES] vertex [(cols)]`.
    fn endpoint(&mut self) -> Option<EdgeEndpoint> {
        let mut edge_columns = Vec::new();
        if self.eat_word("key") {
            edge_columns = self.name_list().unwrap_or_default();
            if !self.eat_word("references") {
                return None;
            }
        }
        let vertex = self.name()?;
        let vertex_columns = if self.at_punct("(") {
            self.name_list().unwrap_or_default()
        } else {
            Vec::new()
        };
        Some(EdgeEndpoint {
            vertex,
            edge_columns,
            vertex_columns,
        })
    }

    /// Label and property clauses. With none, the element gets one label
    /// named after its alias.
    fn labels(&mut self, alias: &str) -> Vec<LabelDef> {
        let mut out: Vec<LabelDef> = Vec::new();
        loop {
            if self.eat_word("default") {
                if self.eat_word("label") {
                    out.push(LabelDef::new(alias, &[]));
                    self.properties(out.last_mut());
                    continue;
                }
                break;
            }
            if self.eat_word("label") {
                match self.name() {
                    Some(n) => out.push(LabelDef::new(&n, &[])),
                    None => break,
                }
                self.properties(out.last_mut());
                continue;
            }
            if self.at_word("properties") || self.at_word("no") {
                if out.is_empty() {
                    out.push(LabelDef::new(alias, &[]));
                }
                self.properties(out.last_mut());
                continue;
            }
            break;
        }
        if out.is_empty() {
            out.push(LabelDef::new(alias, &[]));
        }
        out
    }

    /// `PROPERTIES (a, b AS c, expr AS d)`, `PROPERTIES ALL COLUMNS`,
    /// `NO PROPERTIES`. All-columns leaves the list empty (unknown here).
    fn properties(&mut self, label: Option<&mut LabelDef>) {
        if self.eat_word("no") {
            self.eat_word("properties");
            return;
        }
        if !self.eat_word("properties") {
            return;
        }
        if self.eat_word("all") {
            self.eat_word("columns");
            return;
        }
        if !self.eat_punct("(") {
            return;
        }
        let mut props = Vec::new();
        let mut item: Vec<&SqlTok> = Vec::new();
        let mut depth = 0usize;
        while let Some(t) = self.peek() {
            self.pos += 1;
            if t.is_punct("(") {
                depth += 1;
            } else if t.is_punct(")") {
                if depth == 0 {
                    break;
                }
                depth -= 1;
            } else if t.is_punct(",") && depth == 0 {
                props.extend(property_item(&item));
                item.clear();
                continue;
            }
            item.push(t);
        }
        props.extend(property_item(&item));
        if let Some(label) = label {
            label.properties = props;
        }
    }
}

enum Element {
    Vertex(VertexTable),
    Edge(EdgeTable),
}

/// One `PROPERTIES` entry: `col`, `col AS name` or `expr AS name`.
fn property_item(item: &[&SqlTok]) -> Option<PropertyDef> {
    match item {
        [] => None,
        [one] if one.is_name() => Some(PropertyDef::column(&one.value)),
        _ => {
            let n = item.len();
            if n >= 3 && item[n - 2].is_word("as") && item[n - 1].is_name() {
                let name = item[n - 1].value.clone();
                let expr = join_tokens(&item[..n - 2]);
                let same_column =
                    n == 3 && item[0].is_name() && item[0].value.eq_ignore_ascii_case(&name);
                let expression = (!same_column).then_some(expr);
                Some(PropertyDef {
                    name,
                    expression,
                    data_type: None,
                })
            } else {
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) const ORG_DDL: &str = "CREATE PROPERTY GRAPH org.chart
  VERTEX TABLES (
    org.employee KEY (emp_id) LABEL employee PROPERTIES (emp_id, name, title, dept, salary)
  )
  EDGE TABLES (
    org.employee AS reports KEY (emp_id)
      SOURCE KEY (emp_id) REFERENCES employee (emp_id)
      DESTINATION KEY (manager_id) REFERENCES employee (emp_id)
      LABEL reports_to NO PROPERTIES
  );";

    #[test]
    fn reads_the_org_chart_graph() {
        let gs = parse_create_property_graphs(ORG_DDL, Dialect::Postgres);
        assert_eq!(gs.len(), 1);
        let g = &gs[0];
        assert_eq!(g.schema.as_deref(), Some("org"));
        assert_eq!(g.name, "chart");
        let v = &g.vertex_tables[0];
        assert_eq!(v.alias, "employee");
        assert_eq!(v.table.display(), "org.employee");
        assert_eq!(v.key, vec!["emp_id"]);
        assert_eq!(v.labels[0].name, "employee");
        assert_eq!(v.labels[0].properties.len(), 5);
        let e = &g.edge_tables[0];
        assert_eq!(e.alias, "reports");
        assert_eq!(e.labels[0].name, "reports_to");
        assert!(e.labels[0].properties.is_empty());
        let c = &e.connections[0];
        assert_eq!(c.source.vertex, "employee");
        assert_eq!(c.source.edge_columns, vec!["emp_id"]);
        assert_eq!(c.destination.edge_columns, vec!["manager_id"]);
        assert_eq!(c.destination.vertex_columns, vec!["emp_id"]);
        assert!(g.validate().is_empty(), "{:?}", g.validate());
    }

    #[test]
    fn defaults_labels_and_reads_expressions() {
        let ddl = "create or replace property graph g
            node tables (person key (id) properties (id, salary * 12 as pay), city)
            relationship tables (lives KEY (id) SOURCE person DESTINATION city
               DEFAULT LABEL LABEL resident PROPERTIES ALL COLUMNS, broken SOURCE (";
        let gs = parse_create_property_graphs(ddl, Dialect::Postgres);
        let g = &gs[0];
        assert_eq!(g.vertex_tables.len(), 2);
        let pay = &g.vertex_tables[0].labels[0].properties[1];
        assert_eq!(pay.name, "pay");
        assert_eq!(pay.expression.as_deref(), Some("salary * 12"));
        assert_eq!(g.vertex_tables[1].labels[0].name, "city");
        let lives = &g.edge_tables[0];
        let names: Vec<&str> = lives.labels.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(names, vec!["lives", "resident"]);
        assert_eq!(lives.connections[0].source.vertex, "person");
        assert!(lives.connections[0].source.edge_columns.is_empty());
    }

    #[test]
    fn ignores_other_statements_and_never_panics() {
        assert!(
            parse_create_property_graphs("CREATE TABLE t (a int)", Dialect::Postgres).is_empty()
        );
        for cut in 0..ORG_DDL.len() {
            if ORG_DDL.is_char_boundary(cut) {
                let _ = parse_create_property_graphs(&ORG_DDL[..cut], Dialect::Postgres);
            }
        }
    }
}
