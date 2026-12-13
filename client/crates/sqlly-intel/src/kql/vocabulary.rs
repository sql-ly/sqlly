//! The built-in KQL vocabulary: tabular operators (with syntax, a short
//! description, a snippet and the keywords each takes), scalar and
//! aggregation functions (every overload with typed, documented parameters),
//! join kinds, `render` visualizations and their properties, and the
//! `evaluate` plugins.
//!
//! The functions and operators live in `data/kql/*.txt` beside this crate in
//! a one-line-per-entry format (see the files' headers), embedded at compile
//! time and parsed once on first use, never on the keystroke path after that.
//! Functions parse into the same [`BuiltinFunction`] the SQL dialects use, so
//! the editor's hover card and signature help render them unchanged.

use std::collections::HashMap;
use std::sync::OnceLock;

use crate::intellisense::builtins::{BuiltinFunction, FunctionParam, FunctionSignature};

use super::schema::KqlType;

const FUNCTIONS_TXT: &str = include_str!("../../data/kql/functions.txt");
const OPERATORS_TXT: &str = include_str!("../../data/kql/operators.txt");

/// The category that marks a function valid only where rows are grouped.
pub const AGGREGATION_CATEGORY: &str = "Aggregation";

/// One tabular operator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperatorDoc {
    /// Lower-case name as written after `|` (`project-away`).
    pub name: String,
    /// Broad family (`filter`, `project`, `aggregate`, …).
    pub group: String,
    pub syntax: String,
    pub summary: String,
    /// Editor snippet with `${n:placeholder}` stops; empty when the plain
    /// name is all there is to insert.
    pub snippet: String,
    /// Words the operator takes after its name (`by`, `kind=`, `on`).
    pub keywords: Vec<String>,
}

/// A fixed word with a short meaning (join kind, chart type, plugin).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeywordDoc {
    pub name: &'static str,
    pub doc: &'static str,
}

pub const JOIN_KINDS: &[KeywordDoc] = &[
    KeywordDoc {
        name: "innerunique",
        doc: "The default: de-duplicates the left side by key, then returns every match.",
    },
    KeywordDoc {
        name: "inner",
        doc: "Returns every combination of matching left and right rows.",
    },
    KeywordDoc {
        name: "leftouter",
        doc: "All left rows, with right columns filled where a match exists.",
    },
    KeywordDoc {
        name: "rightouter",
        doc: "All right rows, with left columns filled where a match exists.",
    },
    KeywordDoc {
        name: "fullouter",
        doc: "All rows from both sides, matched where possible.",
    },
    KeywordDoc {
        name: "leftanti",
        doc: "Left rows with no match on the right; only left columns.",
    },
    KeywordDoc {
        name: "rightanti",
        doc: "Right rows with no match on the left; only right columns.",
    },
    KeywordDoc {
        name: "leftsemi",
        doc: "Left rows that have a match on the right; only left columns.",
    },
    KeywordDoc {
        name: "rightsemi",
        doc: "Right rows that have a match on the left; only right columns.",
    },
    KeywordDoc {
        name: "leftantisemi",
        doc: "An alias of leftanti.",
    },
    KeywordDoc {
        name: "rightantisemi",
        doc: "An alias of rightanti.",
    },
];

pub const LOOKUP_KINDS: &[KeywordDoc] = &[
    KeywordDoc {
        name: "leftouter",
        doc: "The default: every left row, with dimension columns where a key matches.",
    },
    KeywordDoc {
        name: "inner",
        doc: "Only the left rows whose key matches a dimension row.",
    },
];

pub const UNION_KINDS: &[KeywordDoc] = &[
    KeywordDoc {
        name: "outer",
        doc: "The default: every column of every leg, null where a leg lacks it.",
    },
    KeywordDoc {
        name: "inner",
        doc: "Only the columns every leg has.",
    },
];

pub const PARSE_KINDS: &[KeywordDoc] = &[
    KeywordDoc {
        name: "simple",
        doc: "The default: literal text between the extracted columns.",
    },
    KeywordDoc {
        name: "regex",
        doc: "The pattern's literals are regular expressions.",
    },
    KeywordDoc {
        name: "relaxed",
        doc: "Like simple, but a value that does not convert becomes null.",
    },
];

pub const BAG_EXPANSION_KINDS: &[KeywordDoc] = &[
    KeywordDoc {
        name: "bag",
        doc: "The default: each property becomes a single-entry bag.",
    },
    KeywordDoc {
        name: "array",
        doc: "Each property becomes a two-element [key, value] array.",
    },
];

pub const RENDER_CHARTS: &[KeywordDoc] = &[
    KeywordDoc {
        name: "timechart",
        doc: "A line chart with time on the x-axis.",
    },
    KeywordDoc {
        name: "columnchart",
        doc: "Vertical bars.",
    },
    KeywordDoc {
        name: "barchart",
        doc: "Horizontal bars.",
    },
    KeywordDoc {
        name: "linechart",
        doc: "A line chart.",
    },
    KeywordDoc {
        name: "areachart",
        doc: "An area chart.",
    },
    KeywordDoc {
        name: "stackedareachart",
        doc: "A stacked area chart.",
    },
    KeywordDoc {
        name: "piechart",
        doc: "A pie chart.",
    },
    KeywordDoc {
        name: "scatterchart",
        doc: "A scatter plot.",
    },
    KeywordDoc {
        name: "anomalychart",
        doc: "A time chart that marks anomalies from series_decompose_anomalies.",
    },
    KeywordDoc {
        name: "ladderchart",
        doc: "Intervals over time as horizontal bars.",
    },
    KeywordDoc {
        name: "pivotchart",
        doc: "A pivot table and chart.",
    },
    KeywordDoc {
        name: "timepivot",
        doc: "An interactive timeline of events.",
    },
    KeywordDoc {
        name: "card",
        doc: "A single value.",
    },
    KeywordDoc {
        name: "table",
        doc: "The default: a plain table.",
    },
    KeywordDoc {
        name: "treemap",
        doc: "Hierarchical data as nested rectangles.",
    },
    KeywordDoc {
        name: "3Dchart",
        doc: "A three-dimensional chart.",
    },
];

pub const RENDER_PROPERTIES: &[KeywordDoc] = &[
    KeywordDoc {
        name: "title",
        doc: "The chart title.",
    },
    KeywordDoc {
        name: "xtitle",
        doc: "The x-axis title.",
    },
    KeywordDoc {
        name: "ytitle",
        doc: "The y-axis title.",
    },
    KeywordDoc {
        name: "xcolumn",
        doc: "The column for the x-axis.",
    },
    KeywordDoc {
        name: "ycolumns",
        doc: "The columns for the y-axis.",
    },
    KeywordDoc {
        name: "series",
        doc: "The columns that split the data into series.",
    },
    KeywordDoc {
        name: "kind",
        doc: "default, stacked, stacked100 or unstacked.",
    },
    KeywordDoc {
        name: "legend",
        doc: "visible or hidden.",
    },
    KeywordDoc {
        name: "xaxis",
        doc: "linear or log.",
    },
    KeywordDoc {
        name: "yaxis",
        doc: "linear or log.",
    },
    KeywordDoc {
        name: "ymin",
        doc: "The lowest y value shown.",
    },
    KeywordDoc {
        name: "ymax",
        doc: "The highest y value shown.",
    },
    KeywordDoc {
        name: "accumulate",
        doc: "Add up the values: true or false.",
    },
    KeywordDoc {
        name: "ysplit",
        doc: "none, axes or panels.",
    },
];

pub const RENDER_KINDS: &[KeywordDoc] = &[
    KeywordDoc {
        name: "default",
        doc: "Each series on its own.",
    },
    KeywordDoc {
        name: "stacked",
        doc: "Series stacked on each other.",
    },
    KeywordDoc {
        name: "stacked100",
        doc: "Series stacked to 100 percent.",
    },
    KeywordDoc {
        name: "unstacked",
        doc: "Series drawn independently.",
    },
];

pub const PLUGINS: &[KeywordDoc] = &[
    KeywordDoc {
        name: "bag_unpack",
        doc: "Turns the keys of a property-bag column into columns.",
    },
    KeywordDoc {
        name: "pivot",
        doc: "Rotates the values of a column into columns.",
    },
    KeywordDoc {
        name: "narrow",
        doc: "Unpivots a wide table into Row, Column, Value.",
    },
    KeywordDoc {
        name: "autocluster",
        doc: "Finds common patterns of discrete attributes.",
    },
    KeywordDoc {
        name: "basket",
        doc: "Finds frequent patterns of discrete attributes.",
    },
    KeywordDoc {
        name: "diffpatterns",
        doc: "Compares two sets of rows and finds what differs.",
    },
    KeywordDoc {
        name: "preview",
        doc: "Returns a sample of rows and the total count.",
    },
    KeywordDoc {
        name: "schema_merge",
        doc: "Merges tabular schema definitions.",
    },
    KeywordDoc {
        name: "sequence_detect",
        doc: "Finds sequences of events.",
    },
    KeywordDoc {
        name: "funnel_sequence",
        doc: "Counts users through a sequence of states.",
    },
    KeywordDoc {
        name: "active_users_count",
        doc: "Counts distinct active users over a lookback window.",
    },
    KeywordDoc {
        name: "dcount_intersect",
        doc: "Distinct counts of the intersections of sets.",
    },
    KeywordDoc {
        name: "ipv4_lookup",
        doc: "Looks up IPv4 addresses in a range table.",
    },
    KeywordDoc {
        name: "python",
        doc: "Runs a Python script over the rows (sandboxed).",
    },
    KeywordDoc {
        name: "r",
        doc: "Runs an R script over the rows (sandboxed).",
    },
];

/// Words that start a statement or a source rather than name a table.
pub const SOURCE_KEYWORDS: &[KeywordDoc] = &[
    KeywordDoc {
        name: "let",
        doc: "Binds a name to a value, a table or a function for the rest of the query.",
    },
    KeywordDoc {
        name: "union",
        doc: "Combines the rows of two or more tables.",
    },
    KeywordDoc {
        name: "range",
        doc: "Generates a single-column table of values.",
    },
    KeywordDoc {
        name: "print",
        doc: "Returns one row with the given scalar values.",
    },
    KeywordDoc {
        name: "datatable",
        doc: "Creates an inline table from literal values.",
    },
    KeywordDoc {
        name: "search",
        doc: "Searches text across tables.",
    },
    KeywordDoc {
        name: "find",
        doc: "Finds rows matching a predicate across tables.",
    },
    KeywordDoc {
        name: "materialize",
        doc: "Caches a subquery result for reuse.",
    },
    KeywordDoc {
        name: "cluster",
        doc: "Refers to another cluster: cluster('name').database('db').Table.",
    },
    KeywordDoc {
        name: "database",
        doc: "Refers to another database: database('db').Table.",
    },
    KeywordDoc {
        name: "externaldata",
        doc: "Reads a table from external storage.",
    },
];

/// String and comparison operators written as words. They separate two
/// operands, so the word after one is a value, never a column list.
pub const WORD_OPERATORS: &[&str] = &[
    "has",
    "has_cs",
    "hasprefix",
    "hasprefix_cs",
    "hassuffix",
    "hassuffix_cs",
    "has_any",
    "has_all",
    "contains",
    "contains_cs",
    "startswith",
    "startswith_cs",
    "endswith",
    "endswith_cs",
    "matches",
    "regex",
    "in",
    "in~",
    "between",
    "and",
    "or",
    "not",
    "like",
];

/// Comparison operators offered after an operand in a predicate, in the order
/// people reach for them.
pub const PREDICATE_OPERATORS: &[&str] = &[
    "==",
    "!=",
    "<",
    ">",
    "<=",
    ">=",
    "=~",
    "!~",
    "has",
    "!has",
    "contains",
    "!contains",
    "startswith",
    "endswith",
    "in",
    "!in",
    "in~",
    "has_any",
    "has_all",
    "between",
    "matches regex",
    "and",
    "or",
];

pub struct KqlVocabulary {
    pub operators: Vec<OperatorDoc>,
    operator_index: HashMap<String, usize>,
    pub functions: Vec<BuiltinFunction>,
    pub(crate) function_return_types: Vec<KqlType>,
    function_index: HashMap<String, usize>,
}

impl KqlVocabulary {
    pub fn operator(&self, name: &str) -> Option<&OperatorDoc> {
        if let Some(&i) = self.operator_index.get(name) {
            return Some(&self.operators[i]);
        }
        let key = name.to_ascii_lowercase();
        self.operator_index.get(&key).map(|&i| &self.operators[i])
    }

    /// A function by name. KQL names are case-sensitive and all lower case,
    /// but a mistyped case still deserves its hover.
    pub fn function(&self, name: &str) -> Option<&BuiltinFunction> {
        if let Some(&i) = self.function_index.get(name) {
            return Some(&self.functions[i]);
        }
        let key = name.to_ascii_lowercase();
        self.function_index.get(&key).map(|&i| &self.functions[i])
    }

    pub fn is_aggregate(&self, name: &str) -> bool {
        self.function(name)
            .is_some_and(|f| f.category == AGGREGATION_CATEGORY)
    }

    /// The return type of a function's first overload, when it names one.
    pub fn return_type(&self, name: &str) -> KqlType {
        if let Some(&i) = self.function_index.get(name) {
            return self.function_return_types[i];
        }
        let key = name.to_ascii_lowercase();
        self.function_index
            .get(&key)
            .map(|&i| self.function_return_types[i])
            .unwrap_or(KqlType::Unknown)
    }
}

/// The parsed vocabulary, built on first use.
pub fn vocabulary() -> &'static KqlVocabulary {
    static VOCABULARY: OnceLock<KqlVocabulary> = OnceLock::new();
    VOCABULARY.get_or_init(|| {
        KqlVocabulary {
            operators: Vec::new(),
            operator_index: HashMap::new(),
            functions: Vec::new(),
            function_return_types: Vec::new(),
            function_index: HashMap::new(),
        }
        .load()
    })
}

impl KqlVocabulary {
    fn load(mut self) -> Self {
        for line in data_lines(OPERATORS_TXT) {
            let fields: Vec<&str> = line.split('|').collect();
            if fields.len() != 6 {
                debug_assert!(false, "operators.txt: bad line {line:?}");
                continue;
            }
            let doc = OperatorDoc {
                name: fields[0].trim().to_ascii_lowercase(),
                group: fields[1].trim().to_string(),
                syntax: fields[2].trim().to_string(),
                summary: fields[3].trim().to_string(),
                snippet: fields[4].trim().to_string(),
                keywords: fields[5]
                    .split(',')
                    .map(str::trim)
                    .filter(|k| !k.is_empty())
                    .map(str::to_string)
                    .collect(),
            };
            self.operator_index
                .insert(doc.name.clone(), self.operators.len());
            self.operators.push(doc);
        }
        for line in data_lines(FUNCTIONS_TXT) {
            let fields: Vec<&str> = line.split('|').collect();
            if fields.len() != 5 {
                debug_assert!(false, "functions.txt: bad line {line:?}");
                continue;
            }
            let name = fields[0].trim();
            let signature = parse_signature(fields[2].trim(), fields[3].trim());
            match self.function_index.get(name) {
                Some(&i) => self.functions[i].signatures.push(signature),
                None => {
                    let return_type = KqlType::parse(&signature.returns);
                    self.function_index
                        .insert(name.to_string(), self.functions.len());
                    self.function_return_types.push(return_type);
                    self.functions.push(BuiltinFunction {
                        name: name.to_string(),
                        category: fields[1].trim().to_string(),
                        summary: fields[4].trim().to_string(),
                        signatures: vec![signature],
                        example: None,
                        niladic: false,
                    });
                }
            }
        }
        self
    }
}

fn data_lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
}

fn parse_signature(returns: &str, params: &str) -> FunctionSignature {
    let mut variadic = false;
    let params = params
        .split(';')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (head, doc) = p.split_once('=').unwrap_or((p, ""));
            let (name, ty) = head.split_once(':').unwrap_or((head, "any"));
            let mut ty = ty.trim();
            let mut optional = false;
            if let Some(rest) = ty.strip_suffix('*') {
                variadic = true;
                ty = rest;
            }
            if let Some(rest) = ty.strip_suffix('?') {
                optional = true;
                ty = rest;
            }
            FunctionParam {
                name: name.trim().to_string(),
                ty: ty.to_string(),
                doc: doc.trim().to_string(),
                optional,
                values: Vec::new(),
            }
        })
        .collect();
    FunctionSignature {
        params,
        returns: returns.to_string(),
        variadic,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_files_parse_completely() {
        let v = vocabulary();
        let raw_ops = data_lines(OPERATORS_TXT).count();
        assert_eq!(v.operators.len(), raw_ops, "every operator line parses");
        let distinct_functions: std::collections::HashSet<_> = data_lines(FUNCTIONS_TXT)
            .map(|l| l.split('|').next().unwrap())
            .collect();
        assert_eq!(v.functions.len(), distinct_functions.len());
        assert!(v.functions.len() >= 200, "{} functions", v.functions.len());
        for f in &v.functions {
            assert!(!f.summary.is_empty(), "{} has a summary", f.name);
            for sig in &f.signatures {
                for p in &sig.params {
                    assert!(!p.doc.is_empty(), "{}.{} documented", f.name, p.name);
                }
            }
        }
    }

    #[test]
    fn lookups_and_categories() {
        let v = vocabulary();
        assert!(v.is_aggregate("dcount"));
        assert!(v.is_aggregate("arg_max"));
        assert!(!v.is_aggregate("strlen"));
        assert_eq!(v.return_type("strlen"), KqlType::Long);
        assert_eq!(v.return_type("ago"), KqlType::DateTime);
        assert_eq!(v.operator("Project-Away").unwrap().name, "project-away");
        let join = v.operator("join").unwrap();
        assert!(join.keywords.iter().any(|k| k == "kind="));
        assert!(!join.snippet.is_empty());
        let substring = v.function("substring").unwrap();
        assert!(substring.signatures[0].params[2].optional);
        assert!(v.function("strcat").unwrap().signatures[0].variadic);
    }
}
