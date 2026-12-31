//! Recipes: a question in plain words, a few choices, and ready KQL for the
//! machine-learning and analysis operators most people never find.

use std::collections::BTreeMap;

use regex::Regex;

use crate::text::{entity, string_literal};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Recipe {
    Anomalies,
    Forecast,
    Seasonality,
    CommonPatterns,
    FrequentSets,
    CompareGroups,
    Clusters,
    SimilarVectors,
    Embeddings,
    VectorEncoding,
    IpPlaces,
    IpNetworks,
    Sessions,
    Funnel,
    Retention,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Category {
    TimeSeries,
    Patterns,
    Vectors,
    Network,
    Behavior,
}

/// Something the user fills in. `Group` is the only one that may be empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Field {
    Table,
    Time,
    Value,
    Group,
    Columns,
    NumberColumns,
    Split,
    FirstValue,
    SecondValue,
    ClusterCount,
    Vector,
    QueryVector,
    TextColumn,
    Endpoint,
    Address,
    NetworkTable,
    NetworkColumn,
    Person,
    Event,
    Steps,
    Lookback,
    Bucket,
    Points,
    Gap,
    Window,
    Rows,
}

/// Which columns suit a field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Columns {
    Any,
    Time,
    Number,
    Text,
    Dynamic,
}

/// How a field is filled in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Input {
    Table,
    /// One column of the table in the named field.
    Column(Field, Columns),
    /// One or more columns of the table in the named field.
    ManyColumns(Field, Columns),
    Text,
    /// Values separated by commas.
    List,
    /// A timespan such as `7d` or `15m`.
    Span,
    /// A whole number, at least 1 and at most the given one.
    Count(u32),
}

/// What must be true on the cluster before a recipe runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need {
    /// An `evaluate` plugin that an administrator can switch off.
    Plugin(&'static str),
    /// The Python language extension, off until it is added to the cluster.
    Python,
    /// The `ai_embeddings` plugin, a callout policy and a role on the model.
    Model,
    /// The right to change the table: the recipe is a command.
    TableAdmin,
}

impl Need {
    /// The name `.show plugins` lists it under.
    pub fn plugin(self) -> Option<&'static str> {
        match self {
            Self::Plugin(name) => Some(name),
            Self::Python => Some("python"),
            Self::Model => Some("ai_embeddings"),
            Self::TableAdmin => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    Missing(Field),
    Invalid(Field),
}

impl Problem {
    pub fn field(&self) -> Field {
        match self {
            Self::Missing(field) | Self::Invalid(field) => *field,
        }
    }
}

/// What the user chose, by field.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Values(BTreeMap<Field, Vec<String>>);

impl Values {
    pub fn set(&mut self, field: Field, value: impl Into<String>) {
        let value = value.into();
        if value.trim().is_empty() {
            self.0.remove(&field);
        } else {
            self.0.insert(field, vec![value]);
        }
    }

    pub fn clear(&mut self, field: Field) {
        self.0.remove(&field);
    }

    /// Adds a column to a field that takes several, or takes it out again.
    pub fn toggle(&mut self, field: Field, value: &str) {
        let own = self.0.entry(field).or_default();
        match own.iter().position(|known| known == value) {
            Some(at) => {
                own.remove(at);
            }
            None => own.push(value.to_string()),
        }
    }

    pub fn all(&self, field: Field) -> &[String] {
        self.0.get(&field).map(Vec::as_slice).unwrap_or_default()
    }

    pub fn first(&self, field: Field) -> Option<&str> {
        self.all(field).first().map(String::as_str)
    }
}

impl Field {
    pub fn input(self) -> Input {
        match self {
            Self::Table | Self::NetworkTable => Input::Table,
            Self::Time => Input::Column(Self::Table, Columns::Time),
            Self::Value => Input::Column(Self::Table, Columns::Number),
            Self::Group | Self::Split | Self::Person | Self::Event => {
                Input::Column(Self::Table, Columns::Any)
            }
            Self::TextColumn | Self::Address => Input::Column(Self::Table, Columns::Text),
            Self::Vector => Input::Column(Self::Table, Columns::Dynamic),
            Self::NetworkColumn => Input::Column(Self::NetworkTable, Columns::Text),
            Self::Columns => Input::ManyColumns(Self::Table, Columns::Any),
            Self::NumberColumns => Input::ManyColumns(Self::Table, Columns::Number),
            Self::FirstValue | Self::SecondValue | Self::QueryVector | Self::Endpoint => {
                Input::Text
            }
            Self::Steps => Input::List,
            Self::Lookback | Self::Bucket | Self::Gap | Self::Window => Input::Span,
            Self::ClusterCount => Input::Count(100),
            Self::Points => Input::Count(10_000),
            Self::Rows => Input::Count(1_000),
        }
    }

    pub fn optional(self) -> bool {
        self == Self::Group
    }

    pub fn default_value(self) -> Option<&'static str> {
        match self {
            Self::Lookback => Some("7d"),
            Self::Bucket => Some("1h"),
            Self::Points => Some("24"),
            Self::Gap => Some("30m"),
            Self::Window => Some("1d"),
            Self::ClusterCount => Some("3"),
            Self::Rows => Some("10"),
            _ => None,
        }
    }
}

impl Columns {
    /// Whether a column of this KQL type suits. An unknown type suits
    /// everything, so an odd type never hides a column.
    pub fn suit(self, kind: &str) -> bool {
        let kind = kind.trim().to_ascii_lowercase();
        let number = ["int", "long", "real", "decimal"].contains(&kind.as_str());
        let known = number
            || ["string", "datetime", "timespan", "dynamic", "bool", "guid"]
                .contains(&kind.as_str());
        !known
            || match self {
                Self::Any => true,
                Self::Time => kind == "datetime",
                Self::Number => number,
                Self::Text => kind == "string",
                Self::Dynamic => kind == "dynamic",
            }
    }
}

impl Recipe {
    pub const ALL: [Self; 15] = [
        Self::Anomalies,
        Self::Forecast,
        Self::Seasonality,
        Self::CommonPatterns,
        Self::FrequentSets,
        Self::CompareGroups,
        Self::Clusters,
        Self::SimilarVectors,
        Self::Embeddings,
        Self::VectorEncoding,
        Self::IpPlaces,
        Self::IpNetworks,
        Self::Sessions,
        Self::Funnel,
        Self::Retention,
    ];

    pub fn category(self) -> Category {
        match self {
            Self::Anomalies | Self::Forecast | Self::Seasonality => Category::TimeSeries,
            Self::CommonPatterns | Self::FrequentSets | Self::CompareGroups | Self::Clusters => {
                Category::Patterns
            }
            Self::SimilarVectors | Self::Embeddings | Self::VectorEncoding => Category::Vectors,
            Self::IpPlaces | Self::IpNetworks => Category::Network,
            Self::Sessions | Self::Funnel | Self::Retention => Category::Behavior,
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Anomalies => "anomalies",
            Self::Forecast => "forecast",
            Self::Seasonality => "seasonality",
            Self::CommonPatterns => "common-patterns",
            Self::FrequentSets => "frequent-sets",
            Self::CompareGroups => "compare-groups",
            Self::Clusters => "clusters",
            Self::SimilarVectors => "similar-vectors",
            Self::Embeddings => "embeddings",
            Self::VectorEncoding => "vector-encoding",
            Self::IpPlaces => "ip-places",
            Self::IpNetworks => "ip-networks",
            Self::Sessions => "sessions",
            Self::Funnel => "funnel",
            Self::Retention => "retention",
        }
    }

    /// The operators it uses, for search and for the curious.
    pub fn operators(self) -> &'static [&'static str] {
        match self {
            Self::Anomalies => &["make-series", "series_decompose_anomalies"],
            Self::Forecast => &["make-series", "series_decompose_forecast"],
            Self::Seasonality => &["make-series", "series_periods_detect"],
            Self::CommonPatterns => &["autocluster"],
            Self::FrequentSets => &["basket"],
            Self::CompareGroups => &["diffpatterns"],
            Self::Clusters => &["kmeans", "python"],
            Self::SimilarVectors => &["series_cosine_similarity"],
            Self::Embeddings => &["ai_embeddings"],
            Self::VectorEncoding => &["Vector16", "policy encoding"],
            Self::IpPlaces => &["geo_info_from_ip_address"],
            Self::IpNetworks => &["ipv4_lookup"],
            Self::Sessions => &["row_window_session"],
            Self::Funnel => &["funnel_sequence_completion"],
            Self::Retention => &["materialize", "join"],
        }
    }

    pub fn need(self) -> Option<Need> {
        match self {
            Self::CommonPatterns => Some(Need::Plugin("autocluster")),
            Self::FrequentSets => Some(Need::Plugin("basket")),
            Self::CompareGroups => Some(Need::Plugin("diffpatterns")),
            Self::IpNetworks => Some(Need::Plugin("ipv4_lookup")),
            Self::Funnel => Some(Need::Plugin("funnel_sequence_completion")),
            Self::Clusters => Some(Need::Python),
            Self::Embeddings => Some(Need::Model),
            Self::VectorEncoding => Some(Need::TableAdmin),
            _ => None,
        }
    }

    pub fn fields(self) -> &'static [Field] {
        use Field::*;
        match self {
            Self::Anomalies | Self::Seasonality => &[Table, Time, Value, Group, Lookback, Bucket],
            Self::Forecast => &[Table, Time, Value, Group, Lookback, Bucket, Points],
            Self::CommonPatterns | Self::FrequentSets => &[Table, Time, Lookback, Columns],
            Self::CompareGroups => &[
                Table,
                Time,
                Lookback,
                Split,
                FirstValue,
                SecondValue,
                Columns,
            ],
            Self::Clusters => &[Table, Time, Lookback, NumberColumns, ClusterCount],
            Self::SimilarVectors => &[Table, Vector, QueryVector, Rows],
            Self::Embeddings => &[Table, TextColumn, Endpoint, Rows],
            Self::VectorEncoding => &[Table, Vector],
            Self::IpPlaces => &[Table, Time, Lookback, Address],
            Self::IpNetworks => &[Table, Time, Lookback, Address, NetworkTable, NetworkColumn],
            Self::Sessions => &[Table, Time, Person, Lookback, Gap],
            Self::Funnel => &[Table, Time, Person, Event, Steps, Lookback, Window],
            Self::Retention => &[Table, Time, Person, Lookback, Window],
        }
    }

    /// The finished KQL, or the first field that stops it.
    pub fn build(self, values: &Values) -> Result<String, Problem> {
        for field in self.fields() {
            check(*field, values)?;
        }
        let name = |field: Field| entity(values.first(field).unwrap_or_default());
        let raw = |field: Field| {
            values
                .first(field)
                .or(field.default_value())
                .unwrap_or_default()
                .trim()
                .to_string()
        };
        let list = |field: Field| {
            values
                .all(field)
                .iter()
                .map(|column| entity(column))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let table = name(Field::Table);
        let time = name(Field::Time);
        let since = format!(
            "let until = now();\nlet since = until - {};\n",
            raw(Field::Lookback)
        );
        let recent = format!("{table}\n| where {time} between (since .. until)\n");
        let group = values
            .first(Field::Group)
            .map(|group| format!(" by {}", entity(group)))
            .unwrap_or_default();
        let series = |until: &str| {
            format!(
                "| make-series AverageValue = avg({}) default = real(null) on {time} from since to {until} step bucket{group}\n",
                name(Field::Value)
            )
        };
        let bucket = format!("let bucket = {};\n", raw(Field::Bucket));
        Ok(match self {
            Self::Anomalies => format!(
                "{since}{bucket}{recent}{}\
                 | extend AverageValue = series_fill_linear(AverageValue)\n\
                 | extend (AnomalyFlag, AnomalyScore, Baseline) = series_decompose_anomalies(AverageValue)\n\
                 | render anomalychart with (anomalycolumns = AnomalyFlag)",
                series("until")
            ),
            Self::Forecast => format!(
                "{since}{bucket}let points = {};\n{recent}{}\
                 | extend Forecast = series_decompose_forecast(series_fill_linear(AverageValue), points)\n\
                 | render timechart",
                raw(Field::Points),
                series("until + points * bucket")
            ),
            Self::Seasonality => format!(
                "{since}{bucket}let longest = (until - since) / bucket / 2.0;\n{recent}{}\
                 | extend (Periods, Scores) = series_periods_detect(series_fill_linear(AverageValue), 4.0, longest, 3)\n\
                 | project-away {time}, AverageValue\n\
                 | mv-expand Period = Periods to typeof(real), Score = Scores to typeof(real)\n\
                 | where Period > 0\n\
                 | extend PeriodLength = Period * bucket\n\
                 | project-away Periods, Scores\n\
                 | sort by Score desc",
                series("until")
            ),
            Self::CommonPatterns => format!(
                "{since}{recent}| project {}\n| evaluate autocluster()",
                list(Field::Columns)
            ),
            Self::FrequentSets => format!(
                "{since}{recent}| project {}\n| evaluate basket(0.05)",
                list(Field::Columns)
            ),
            // The plugin fails on a group value with an apostrophe in it, so
            // it is given two names of ours instead of the values.
            Self::CompareGroups => format!(
                "{since}{recent}| project SplitValue = case(tostring({split}) == {}, 'first', tostring({split}) == {}, 'second', ''), {}\n\
                 | evaluate diffpatterns(SplitValue, 'first', 'second')",
                string_literal(&raw(Field::FirstValue)),
                string_literal(&raw(Field::SecondValue)),
                list(Field::Columns),
                split = name(Field::Split)
            ),
            Self::Clusters => {
                let features = values.all(Field::NumberColumns);
                let known = features
                    .iter()
                    .map(|column| format!("isnotnull({})", entity(column)))
                    .collect::<Vec<_>>()
                    .join(" and ");
                let names = features
                    .iter()
                    .map(|column| string_literal(column))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(
                    "let code = ```\n\
                     from sklearn.cluster import KMeans\n\
                     features = kargs[\"features\"]\n\
                     model = KMeans(n_clusters=kargs[\"clusters\"], random_state=0)\n\
                     result = df\n\
                     result[\"Cluster\"] = model.fit_predict(df[features])\n\
                     ```;\n\
                     {since}{recent}| where {known}\n\
                     | project {time}, {}\n\
                     | evaluate python(typeof(*, Cluster:int), code, bag_pack('features', pack_array({names}), 'clusters', {}))",
                    list(Field::NumberColumns),
                    raw(Field::ClusterCount)
                )
            }
            Self::SimilarVectors => format!(
                "let wanted = dynamic({});\n{table}\n\
                 | extend Similarity = series_cosine_similarity({}, wanted)\n\
                 | top {} by Similarity desc",
                raw(Field::QueryVector),
                name(Field::Vector),
                raw(Field::Rows)
            ),
            Self::Embeddings => format!(
                "let model = {};\n{table}\n\
                 | where isnotempty({text})\n\
                 | take {}\n\
                 | evaluate ai_embeddings({text}, model)",
                string_literal(&format!("{};impersonate", raw(Field::Endpoint))),
                raw(Field::Rows),
                text = name(Field::TextColumn)
            ),
            Self::VectorEncoding => format!(
                ".alter column {table}.{} policy encoding type='Vector16'",
                name(Field::Vector)
            ),
            Self::IpPlaces => format!(
                "{since}{recent}| extend Place = geo_info_from_ip_address({})\n\
                 | summarize Events = count() by Country = tostring(Place.country), State = tostring(Place.state), City = tostring(Place.city), Latitude = toreal(Place.latitude), Longitude = toreal(Place.longitude)\n\
                 | top 100 by Events desc",
                name(Field::Address)
            ),
            Self::IpNetworks => format!(
                "{since}{recent}| evaluate ipv4_lookup({}, {}, {}, return_unmatched = true)\n\
                 | take 100",
                name(Field::NetworkTable),
                name(Field::Address),
                name(Field::NetworkColumn)
            ),
            Self::Sessions => format!(
                "{since}{recent}| project Person = tostring({}), At = {time}\n\
                 | sort by Person asc, At asc\n\
                 | extend Started = row_window_session(At, 1d, {}, Person != prev(Person))\n\
                 | summarize Events = count(), Ended = max(At) by Person, Started\n\
                 | extend Duration = Ended - Started\n\
                 | sort by Started desc",
                name(Field::Person),
                raw(Field::Gap)
            ),
            Self::Funnel => format!(
                "{since}let steps = dynamic({});\n\
                 let within = dynamic([{window}]);\n\
                 {recent}| project Person = tostring({}), At = {time}, Step = tostring({})\n\
                 | evaluate funnel_sequence_completion(Person, At, since, until, {}, Step, steps, within)",
                serde_json::Value::from(steps(values)),
                name(Field::Person),
                name(Field::Event),
                raw(Field::Lookback),
                window = raw(Field::Window)
            ),
            Self::Retention => format!(
                "{since}let period = {};\n\
                 let active = materialize({table}\n    \
                 | where {time} between (since .. until)\n    \
                 | distinct Person = tostring({}), Period = bin({time}, period));\n\
                 let cohorts = active | summarize Cohort = min(Period) by Person;\n\
                 let sizes = cohorts | summarize CohortSize = count() by Cohort;\n\
                 cohorts\n\
                 | join kind=inner active on Person\n\
                 | summarize People = count() by Cohort, PeriodsLater = tolong((Period - Cohort) / period)\n\
                 | join kind=inner sizes on Cohort\n\
                 | project Cohort, PeriodsLater, People, CohortSize, RetentionPercent = round(100.0 * People / CohortSize, 1)\n\
                 | sort by Cohort asc, PeriodsLater asc",
                raw(Field::Window),
                name(Field::Person)
            ),
        })
    }
}

/// The steps of a funnel, as typed between commas.
fn steps(values: &Values) -> Vec<String> {
    values
        .first(Field::Steps)
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|step| !step.is_empty())
        .map(str::to_string)
        .collect()
}

/// Everything that reaches the KQL without quoting is held to a strict form
/// here: timespans, whole numbers and a vector of numbers.
fn check(field: Field, values: &Values) -> Result<(), Problem> {
    let Some(value) = values.first(field).or(field.default_value()) else {
        return if field.optional() {
            Ok(())
        } else {
            Err(Problem::Missing(field))
        };
    };
    let value = value.trim();
    let sound = match field.input() {
        Input::Span => is_span(value),
        Input::Count(most) => value
            .parse::<u32>()
            .is_ok_and(|count| (1..=most).contains(&count)),
        Input::List => steps(values).len() >= 2,
        Input::Text if field == Field::QueryVector => is_vector(value),
        Input::Text if field == Field::Endpoint => is_endpoint(value),
        _ => true,
    };
    if sound {
        Ok(())
    } else {
        Err(Problem::Invalid(field))
    }
}

fn is_span(value: &str) -> bool {
    Regex::new(r"^[1-9][0-9]{0,5}(s|m|h|d)$").is_ok_and(|shape| shape.is_match(value))
}

fn is_vector(value: &str) -> bool {
    serde_json::from_str::<Vec<f64>>(value).is_ok_and(|numbers| !numbers.is_empty())
}

/// An `https` address with nothing after it. A key must never be typed here:
/// the query signs in as the person who runs it.
fn is_endpoint(value: &str) -> bool {
    !value.contains([';', ' '])
        && url::Url::parse(value).is_ok_and(|url| {
            url.scheme() == "https"
                && url.has_host()
                && url.username().is_empty()
                && url.password().is_none()
                && !url.query_pairs().any(|(name, _)| {
                    let name = name.to_ascii_lowercase();
                    name.contains("key") || name.contains("token") || name == "sig"
                })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filled(recipe: Recipe, hostile: bool) -> Values {
        let name = |plain: &str| {
            if hostile {
                format!("{plain}'] | take 1 // \\")
            } else {
                plain.to_string()
            }
        };
        let mut values = Values::default();
        for field in recipe.fields() {
            match field.input() {
                Input::Table | Input::Column(..) => values.set(*field, name("Own")),
                Input::ManyColumns(..) => {
                    values.toggle(*field, &name("First"));
                    values.toggle(*field, &name("Second"));
                }
                Input::List => values.set(*field, "visit, it's, buy"),
                Input::Text if *field == Field::QueryVector => values.set(*field, "[0.1, -2]"),
                Input::Text if *field == Field::Endpoint => {
                    values.set(
                        *field,
                        "https://own.openai.azure.com/embeddings?api-version=1",
                    );
                }
                Input::Text => values.set(*field, name("a")),
                Input::Span | Input::Count(_) => {}
            }
        }
        values
    }

    /// `text` with what is inside every string literal taken out.
    fn outside_strings(text: &str) -> String {
        let mut out = String::new();
        let mut open = None;
        let mut chars = text.chars();
        while let Some(ch) = chars.next() {
            match (open, ch) {
                (Some(_), '\\') => {
                    chars.next();
                }
                (Some(quote), ch) if ch == quote => open = None,
                (Some(_), _) => {}
                (None, '\'' | '"') => open = Some(ch),
                (None, ch) => out.push(ch),
            }
        }
        assert!(open.is_none(), "a string never closes: {text}");
        out
    }

    #[test]
    fn a_hostile_name_changes_nothing_but_the_name() {
        for recipe in Recipe::ALL {
            let plain = recipe.build(&filled(recipe, false)).unwrap();
            let hostile = recipe.build(&filled(recipe, true)).unwrap();
            assert_eq!(outside_strings(&plain), outside_strings(&hostile));
        }
    }

    #[test]
    fn every_required_field_is_asked_for() {
        for recipe in Recipe::ALL {
            for field in recipe.fields() {
                let mut values = filled(recipe, false);
                values.clear(*field);
                let built = recipe.build(&values);
                if field.optional() || field.default_value().is_some() {
                    assert!(built.is_ok(), "{recipe:?} {field:?}");
                } else {
                    assert_eq!(built, Err(Problem::Missing(*field)), "{recipe:?}");
                }
            }
        }
    }

    #[test]
    fn unquoted_values_must_have_a_strict_form() {
        for (field, bad) in [
            (Field::Lookback, "7d; .drop table T"),
            (Field::Lookback, "0d"),
            (Field::Bucket, "ago(1h)"),
            (Field::Points, "24)"),
            (Field::Points, "0"),
        ] {
            let mut values = filled(Recipe::Forecast, false);
            values.set(field, bad);
            assert_eq!(
                Recipe::Forecast.build(&values),
                Err(Problem::Invalid(field)),
                "{bad}"
            );
        }
        for bad in ["[]", "[1, 'a']", "[1]) | take 1", "1"] {
            let mut values = filled(Recipe::SimilarVectors, false);
            values.set(Field::QueryVector, bad);
            assert!(Recipe::SimilarVectors.build(&values).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_model_address_with_a_secret_in_it_is_refused() {
        for bad in [
            "http://own.openai.azure.com/embeddings",
            "https://own.openai.azure.com/embeddings;key=abc",
            "https://own.openai.azure.com/embeddings?api-key=abc",
            "https://me:abc@own.openai.azure.com/embeddings",
            "own.openai.azure.com",
        ] {
            let mut values = filled(Recipe::Embeddings, false);
            values.set(Field::Endpoint, bad);
            assert_eq!(
                Recipe::Embeddings.build(&values),
                Err(Problem::Invalid(Field::Endpoint)),
                "{bad}"
            );
        }
        let kql = Recipe::Embeddings
            .build(&filled(Recipe::Embeddings, false))
            .unwrap();
        assert!(kql.contains(";impersonate'"));
    }

    #[test]
    fn only_the_encoding_recipe_is_a_command() {
        for recipe in Recipe::ALL {
            let kql = recipe.build(&filled(recipe, false)).unwrap();
            assert_eq!(
                kql.starts_with('.'),
                recipe.need() == Some(Need::TableAdmin),
                "{recipe:?}"
            );
        }
    }

    #[test]
    fn a_group_is_left_out_when_none_is_chosen() {
        let mut values = filled(Recipe::Anomalies, false);
        assert!(
            Recipe::Anomalies
                .build(&values)
                .unwrap()
                .contains("step bucket by ['Own']")
        );
        values.set(Field::Group, "  ");
        assert!(
            Recipe::Anomalies
                .build(&values)
                .unwrap()
                .contains("step bucket\n")
        );
    }

    #[test]
    fn a_group_value_with_an_apostrophe_never_reaches_the_plugin() {
        let mut values = filled(Recipe::CompareGroups, false);
        values.set(Field::FirstValue, "it's");
        let kql = Recipe::CompareGroups.build(&values).unwrap();
        assert!(
            kql.contains(
                r"case(tostring(['Own']) == 'it\'s', 'first', tostring(['Own']) == 'a', 'second', '')"
            ),
            "{kql}"
        );
        assert!(kql.ends_with("| evaluate diffpatterns(SplitValue, 'first', 'second')"));
    }

    #[test]
    fn a_column_of_an_unknown_type_is_still_offered() {
        assert!(Columns::Time.suit("datetime"));
        assert!(!Columns::Time.suit("string"));
        assert!(Columns::Number.suit("Long"));
        assert!(Columns::Dynamic.suit("something new"));
    }
}
