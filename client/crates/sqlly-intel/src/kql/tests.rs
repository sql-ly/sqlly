//! Table-driven completion contexts, hover, signature help, lint and value
//! completion across the KQL provider. Each case is a script with a
//! `{c}` caret marker, the labels that must be offered and the ones that must
//! not.

use super::*;

pub(crate) fn schema() -> KqlSchema {
    let mut storm = KqlTable::new(
        "StormEvents",
        vec![
            KqlColumn::new("StartTime", KqlType::DateTime),
            KqlColumn::new("EndTime", KqlType::DateTime),
            KqlColumn::new("EpisodeId", KqlType::Int),
            KqlColumn::new("State", KqlType::String),
            KqlColumn::new("EventType", KqlType::String),
            KqlColumn::new("DamageProperty", KqlType::Long),
            KqlColumn::new("DamageCrops", KqlType::Long),
            KqlColumn::new("Source", KqlType::String),
            KqlColumn::new("StormSummary", KqlType::Dynamic),
            KqlColumn::new("Event Narrative", KqlType::String),
        ],
    );
    storm.row_count = Some(60_000);
    let mut logs = KqlTable::new(
        "AppLogs",
        vec![
            KqlColumn::new("TimeGenerated", KqlType::DateTime),
            KqlColumn::new("Level", KqlType::String),
            KqlColumn::new("Message", KqlType::String),
            KqlColumn::new("Computer", KqlType::String),
            KqlColumn::new("DurationMs", KqlType::Real),
            KqlColumn::new("Properties", KqlType::Dynamic),
            KqlColumn::new("OperationId", KqlType::Guid),
        ],
    );
    logs.row_count = Some(2_000_000_000);
    let population = KqlTable::new(
        "PopulationData",
        vec![
            KqlColumn::new("State", KqlType::String),
            KqlColumn::new("Population", KqlType::Long),
        ],
    );
    let mut view = KqlTable::new(
        "DailyStorms",
        vec![
            KqlColumn::new("Day", KqlType::DateTime),
            KqlColumn::new("State", KqlType::String),
            KqlColumn::new("Count", KqlType::Long),
        ],
    );
    view.kind = KqlEntityKind::MaterializedView;
    let mut func = KqlTable::new("TopStates", vec![KqlColumn::new("State", KqlType::String)]);
    func.kind = KqlEntityKind::Function;
    func.parameters = Some("(n:long)".into());
    let mut schema = KqlSchema::new("Samples", vec![storm, logs, population, view, func]);
    schema.set_dynamic_paths(
        "StormEvents",
        "StormSummary",
        DynamicPaths {
            paths: vec![
                ("TotalDamages".into(), KqlType::Long),
                ("Details.Location".into(), KqlType::String),
                ("Details.Description".into(), KqlType::String),
            ],
        },
    );
    schema
}

pub(crate) fn at(marked: &str) -> (String, usize) {
    let cursor = marked.find("{c}").expect("caret marker");
    (marked.replacen("{c}", "", 1), cursor)
}

pub(crate) fn run(marked: &str) -> KqlCompletion {
    let (text, cursor) = at(marked);
    let schema = schema();
    complete(&text, cursor, KqlCompletionOptions::new(&schema))
}

fn labels(c: &KqlCompletion) -> Vec<String> {
    c.items.iter().map(|i| i.label.clone()).collect()
}

struct Case {
    text: &'static str,
    has: &'static [&'static str],
    not: &'static [&'static str],
    /// The label that must rank first, when the case pins one.
    first: Option<&'static str>,
}

const fn case(
    text: &'static str,
    has: &'static [&'static str],
    not: &'static [&'static str],
) -> Case {
    Case {
        text,
        has,
        not,
        first: None,
    }
}

const fn top(text: &'static str, first: &'static str, not: &'static [&'static str]) -> Case {
    Case {
        text,
        has: &[],
        not,
        first: Some(first),
    }
}

const ALL_STORM: &[&str] = &["StartTime", "State", "EventType", "DamageProperty"];

const CASES: &[Case] = &[
    // --- Source position: tables, views, functions, lets, source keywords
    case(
        "{c}",
        &[
            "StormEvents",
            "AppLogs",
            "DailyStorms",
            "TopStates",
            "let",
            "union",
            "cluster",
            "print",
            "range",
            "datatable",
        ],
        &["where", "State"],
    ),
    case("Sto{c}", &["StormEvents"], &["AppLogs", "State"]),
    top("Sto{c}", "StormEvents", &[]),
    top("app{c}", "AppLogs", &[]),
    top("pd{c}", "PopulationData", &[]),
    case("se{c}", &["StormEvents", "search"], &[]),
    top("Daily{c}", "DailyStorms", &[]),
    case("Top{c}", &["TopStates"], &["StormEvents"]),
    case("let x = 1;\n{c}", &["StormEvents"], &["where"]),
    case(
        "let recent = StormEvents | take 5;\nre{c}",
        &["recent"],
        &[],
    ),
    case(
        "let recent = StormEvents | take 5;\n{c}",
        &["recent", "StormEvents"],
        &[],
    ),
    case(
        "StormEvents | take 1;\n{c}",
        &["AppLogs", "StormEvents"],
        &["where"],
    ),
    case(
        "cluster('help').database('Samples').{c}",
        &["StormEvents", "AppLogs"],
        &["where", "let"],
    ),
    case(
        "cluster('help').database('Samples').Sto{c}",
        &["StormEvents"],
        &["AppLogs"],
    ),
    case("database('Samples').{c}", &["StormEvents"], &["union"]),
    case("  {c}", &["StormEvents"], &[]),
    case("// note\n{c}", &["StormEvents"], &[]),
    case("un{c}", &["union"], &["StormEvents"]),
    case("pri{c}", &["print"], &[]),
    // --- After a pipe: operators
    case(
        "StormEvents | {c}",
        &[
            "where",
            "project",
            "extend",
            "summarize",
            "take",
            "join",
            "render",
            "mv-expand",
            "project-away",
            "make-series",
        ],
        &["State", "StormEvents"],
    ),
    top("StormEvents | {c}", "where", &[]),
    top("StormEvents | wh{c}", "where", &[]),
    top("StormEvents | su{c}", "summarize", &[]),
    top("StormEvents | proj{c}", "project", &[]),
    case(
        "StormEvents | proj{c}",
        &[
            "project",
            "project-away",
            "project-rename",
            "project-keep",
            "project-reorder",
        ],
        &["where"],
    ),
    case(
        "StormEvents | project-{c}",
        &["project-away", "project-rename", "project-keep"],
        &["project", "where"],
    ),
    top(
        "StormEvents | project-a{c}",
        "project-away",
        &["project-rename"],
    ),
    top("StormEvents | mv-{c}", "mv-expand", &[]),
    case(
        "StormEvents | mv-{c}",
        &["mv-expand", "mv-apply"],
        &["make-series"],
    ),
    top("StormEvents | make-{c}", "make-series", &[]),
    case(
        "StormEvents\n| where State == 'X'\n| {c}",
        &["summarize", "project"],
        &["StormEvents"],
    ),
    case(
        "StormEvents | where State == 'a|b' | {c}",
        &["summarize"],
        &["State"],
    ),
    case("StormEvents | take 5 | {c}", &["count", "render"], &[]),
    top("StormEvents | ta{c}", "take", &[]),
    top("StormEvents | ord{c}", "order", &[]),
    top("StormEvents | ren{c}", "render", &[]),
    case("StormEvents | sum{c}", &["summarize"], &["sum"]),
    case("StormEvents | lo{c}", &["lookup"], &[]),
    case("StormEvents | ev{c}", &["evaluate"], &[]),
    case("StormEvents | j{c}", &["join"], &[]),
    case("StormEvents | getsch{c}", &["getschema"], &[]),
    case("StormEvents | dis{c}", &["distinct"], &[]),
    case(
        "StormEvents | sort by State | {c}",
        &["take", "top"],
        &["asc"],
    ),
    // --- where: columns, functions, predicate operators
    case(
        "StormEvents | where {c}",
        ALL_STORM,
        &["where", "count", "dcount", "AppLogs"],
    ),
    case(
        "StormEvents | where {c}",
        &["isnotempty", "ago", "strlen", "Event Narrative"],
        &["sum", "make_list"],
    ),
    top("StormEvents | where Stat{c}", "State", &[]),
    case(
        "StormEvents | where st{c}",
        &["State", "StartTime", "StormSummary"],
        &["where"],
    ),
    top("StormEvents | where dp{c}", "DamageProperty", &[]),
    case("StormEvents | where et{c}", &["EventType", "EndTime"], &[]),
    case(
        "StormEvents | where State {c}",
        &["==", "has", "contains", "in", "startswith", "!has", "and"],
        &["State", "strlen"],
    ),
    top("StormEvents | where State ha{c}", "has", &[]),
    case(
        "StormEvents | where State ha{c}",
        &["has", "has_any", "has_all"],
        &["State"],
    ),
    case(
        "StormEvents | where StartTime > ago(7d) and {c}",
        ALL_STORM,
        &["and"],
    ),
    case(
        "StormEvents | where StartTime > ago(7d) or Da{c}",
        &["DamageProperty", "DamageCrops"],
        &["State"],
    ),
    case("StormEvents | where not({c}", &["State", "isempty"], &[]),
    case(
        "StormEvents | where isnotempty({c}",
        &["State", "Source"],
        &["count"],
    ),
    case(
        "StormEvents | where strlen(State) > 3 | where {c}",
        ALL_STORM,
        &[],
    ),
    case(
        "StormEvents | where DamageProperty > 0 // comment {c}",
        &[],
        &["State", "where"],
    ),
    case(
        "StormEvents | where Source == 'a' and {c}",
        &["EventType"],
        &[],
    ),
    case("StormEvents | filter {c}", &["State"], &[]),
    case(
        "StormEvents | where StartTime between (ago(1d) .. {c}",
        &["now", "ago"],
        &[],
    ),
    case(
        "StormEvents | where ['Event Narrative'] {c}",
        &["has", "contains"],
        &[],
    ),
    // --- project family
    case("StormEvents | project {c}", ALL_STORM, &["where", "count"]),
    case(
        "StormEvents | project State, {c}",
        &["EventType", "StartTime"],
        &[],
    ),
    case(
        "StormEvents | project State, Day = startofday({c}",
        &["StartTime", "EndTime"],
        &[],
    ),
    case(
        "StormEvents | project State, Day = startofday({c}",
        &["StartTime", "EndTime"],
        &[],
    ),
    case(
        "StormEvents | project ev{c}",
        &["EventType", "Event Narrative"],
        &[],
    ),
    case(
        "StormEvents | project State | where {c}",
        &["State"],
        &["EventType", "StartTime"],
    ),
    case(
        "StormEvents | project State, Kind = EventType | where {c}",
        &["State", "Kind"],
        &["EventType"],
    ),
    case(
        "StormEvents | project-away State | where {c}",
        &["EventType", "StartTime"],
        &["State"],
    ),
    case(
        "StormEvents | project-away Damage* | where {c}",
        &["State"],
        &["DamageProperty", "DamageCrops"],
    ),
    case(
        "StormEvents | project-away {c}",
        ALL_STORM,
        &["strlen", "count"],
    ),
    case(
        "StormEvents | project-keep State, EventType | where {c}",
        &["State", "EventType"],
        &["StartTime"],
    ),
    case("StormEvents | project-keep {c}", &["State"], &["strlen"]),
    case(
        "StormEvents | project-rename Kind = {c}",
        &["EventType", "State"],
        &["strlen"],
    ),
    case(
        "StormEvents | project-rename Kind = EventType | where {c}",
        &["Kind", "State"],
        &["EventType"],
    ),
    case("StormEvents | project-reorder {c}", &["State"], &[]),
    case(
        "StormEvents | project-reorder State {c}",
        &["asc", "desc"],
        &["State"],
    ),
    case(
        "StormEvents | project State | project {c}",
        &["State"],
        &["EventType"],
    ),
    case(
        "StormEvents | project Loc = StormSummary.Details.Location | where {c}",
        &["Loc"],
        &["State"],
    ),
    // --- extend
    case("StormEvents | extend {c}", ALL_STORM, &["count", "dcount"]),
    case(
        "StormEvents | extend Total = DamageProperty + {c}",
        &["DamageCrops"],
        &[],
    ),
    case(
        "StormEvents | extend Total = DamageProperty + DamageCrops | where {c}",
        &["Total", "State"],
        &[],
    ),
    case(
        "StormEvents | extend Total = DamageProperty + DamageCrops | where To{c}",
        &["Total"],
        &["State"],
    ),
    case("StormEvents | extend a = 1, b = {c}", &["State"], &[]),
    case(
        "StormEvents | extend Hour = hourofday(StartTime) | summarize count() by {c}",
        &["Hour", "State"],
        &[],
    ),
    case(
        "StormEvents | extend Len = strlen(State) | project {c}",
        &["Len", "State"],
        &[],
    ),
    case(
        "StormEvents | extend Duration = EndTime - StartTime | where Duration {c}",
        &[">", "==", "between"],
        &[],
    ),
    case(
        "StormEvents | extend x = tolower({c}",
        &["State", "tostring"],
        &[],
    ),
    case(
        "StormEvents | extend x = tolower({c}",
        &["State", "Source"],
        &[],
    ),
    case(
        "StormEvents | extend x = iff(DamageProperty > 0, {c}",
        &["State"],
        &[],
    ),
    case(
        "StormEvents | extend {c}",
        &["iff", "case", "strcat", "bin"],
        &["arg_max"],
    ),
    case("StormEvents | extend d = sum({c}", &["DamageProperty"], &[]),
    // --- summarize
    case(
        "StormEvents | summarize {c}",
        &[
            "count",
            "dcount",
            "sum",
            "avg",
            "arg_max",
            "make_list",
            "make_set",
            "make_bag",
            "percentile",
            "countif",
            "sumif",
        ],
        &["where"],
    ),
    top("StormEvents | summarize {c}", "count", &[]),
    top("StormEvents | summarize dc{c}", "dcount", &[]),
    case(
        "StormEvents | summarize dc{c}",
        &["dcount", "dcountif"],
        &["State"],
    ),
    top("StormEvents | summarize arg{c}", "arg_max", &[]),
    case(
        "StormEvents | summarize count() {c}",
        &["by"],
        &["State", "count"],
    ),
    case(
        "StormEvents | summarize count() by {c}",
        ALL_STORM,
        &["count", "dcount", "by"],
    ),
    case(
        "StormEvents | summarize count() by {c}",
        &["bin", "startofday"],
        &["make_list"],
    ),
    case(
        "StormEvents | summarize count() by {c}",
        &["StartTime", "EndTime"],
        &[],
    ),
    case(
        "StormEvents | summarize count() by State, {c}",
        &["EventType"],
        &[],
    ),
    case(
        "StormEvents | summarize dcount({c}",
        ALL_STORM,
        &["count", "make_list"],
    ),
    case(
        "StormEvents | summarize sum({c}",
        &["DamageProperty", "DamageCrops"],
        &["sum"],
    ),
    case(
        "StormEvents | summarize arg_max(StartTime, {c}",
        &["State"],
        &[],
    ),
    case(
        "StormEvents | summarize countif({c}",
        &["State", "isnotempty"],
        &[],
    ),
    case(
        "StormEvents | summarize Total = sum(DamageProperty) by State | where {c}",
        &["Total", "State"],
        &["DamageProperty", "EventType"],
    ),
    case(
        "StormEvents | summarize count() by State | where {c}",
        &["count_", "State"],
        &["EventType"],
    ),
    case(
        "StormEvents | summarize dcount(EventType) by State | sort by {c}",
        &["dcount_EventType", "State"],
        &[],
    ),
    case(
        "StormEvents | summarize make_set(EventType) by State | mv-expand {c}",
        &["set_EventType"],
        &[],
    ),
    case(
        "StormEvents | summarize arg_max(StartTime, *) by State | where {c}",
        ALL_STORM,
        &[],
    ),
    case(
        "StormEvents | summarize percentiles(DamageProperty, 50, 95) | project {c}",
        &[
            "percentile_DamageProperty_50",
            "percentile_DamageProperty_95",
        ],
        &["State"],
    ),
    case(
        "StormEvents | summarize count() by bin(StartTime, 1d) | render {c}",
        &["timechart", "columnchart"],
        &[],
    ),
    case(
        "StormEvents | summarize round(avg({c}",
        &["DamageProperty"],
        &[],
    ),
    case(
        "StormEvents | summarize n = count() by State | top 5 by {c}",
        &["n", "State"],
        &["EventType"],
    ),
    case("StormEvents | count | where {c}", &["Count"], &["State"]),
    case(
        "StormEvents | distinct State, EventType | where {c}",
        &["State", "EventType"],
        &["StartTime"],
    ),
    case("StormEvents | distinct {c}", &["State"], &["count"]),
    // --- sort / order / top
    case("StormEvents | sort {c}", &["by"], &["State"]),
    case("StormEvents | sort by {c}", ALL_STORM, &["by"]),
    case(
        "StormEvents | sort by StartTime {c}",
        &["asc", "desc", "nulls first", "nulls last"],
        &["State"],
    ),
    case(
        "StormEvents | order by StartTime desc, {c}",
        &["State"],
        &[],
    ),
    case("StormEvents | top 10 {c}", &["by"], &["State"]),
    case("StormEvents | top 10 by {c}", &["DamageProperty"], &[]),
    case(
        "StormEvents | top 10 by DamageProperty {c}",
        &["desc", "asc"],
        &[],
    ),
    case("StormEvents | top {c}", &[], &["State", "by"]),
    // --- join / lookup / union
    case(
        "StormEvents | join {c}",
        &["kind=", "PopulationData", "StormEvents"],
        &["State"],
    ),
    case(
        "StormEvents | join kind={c}",
        &[
            "inner",
            "leftouter",
            "innerunique",
            "leftanti",
            "fullouter",
            "rightsemi",
        ],
        &["State", "PopulationData"],
    ),
    top("StormEvents | join kind={c}", "innerunique", &[]),
    top("StormEvents | join kind=left{c}", "leftouter", &[]),
    case(
        "StormEvents | join kind=inner ({c}",
        &["PopulationData", "StormEvents"],
        &["State", "where"],
    ),
    case(
        "StormEvents | join kind=inner (Pop{c}",
        &["PopulationData"],
        &["StormEvents"],
    ),
    case(
        "StormEvents | join kind=inner (PopulationData | {c}",
        &["where", "project"],
        &["StormEvents"],
    ),
    case(
        "StormEvents | join kind=inner (PopulationData | where {c}",
        &["Population", "State"],
        &["EventType", "StartTime"],
    ),
    case(
        "StormEvents | join (PopulationData | project {c}",
        &["Population"],
        &["EventType"],
    ),
    case(
        "StormEvents | join kind=inner (PopulationData) {c}",
        &["on"],
        &["State"],
    ),
    case(
        "StormEvents | join kind=inner (PopulationData) on {c}",
        &["State", "$left", "$right"],
        &["Population"],
    ),
    top(
        "StormEvents | join kind=inner (PopulationData) on {c}",
        "State",
        &[],
    ),
    case(
        "StormEvents | join kind=inner (PopulationData) on $left.{c}",
        &["State", "EventType"],
        &["Population"],
    ),
    case(
        "StormEvents | join kind=inner (PopulationData) on $left.State == $right.{c}",
        &["State", "Population"],
        &["EventType"],
    ),
    case(
        "StormEvents | join kind=inner (PopulationData) on State | where {c}",
        &["Population", "State", "State1", "EventType"],
        &[],
    ),
    case(
        "StormEvents | join kind=leftanti (PopulationData) on State | where {c}",
        &["EventType"],
        &["Population"],
    ),
    case(
        "StormEvents | join kind=rightsemi (PopulationData) on State | where {c}",
        &["Population"],
        &["EventType"],
    ),
    case(
        "StormEvents | lookup kind={c}",
        &["leftouter", "inner"],
        &["fullouter"],
    ),
    case(
        "StormEvents | lookup (PopulationData) on State | where {c}",
        &["Population", "EventType"],
        &["State1"],
    ),
    case(
        "StormEvents | union {c}",
        &["AppLogs", "PopulationData", "kind=", "withsource="],
        &["State"],
    ),
    case(
        "StormEvents | union kind={c}",
        &["outer", "inner"],
        &["leftouter"],
    ),
    case(
        "StormEvents | union PopulationData | where {c}",
        &["Population", "EventType", "State"],
        &[],
    ),
    case(
        "union StormEvents, PopulationData | where {c}",
        &["Population", "EventType"],
        &[],
    ),
    case(
        "union withsource=Src StormEvents, PopulationData | where {c}",
        &["Src", "Population"],
        &[],
    ),
    case("union {c}", &["StormEvents", "PopulationData"], &["where"]),
    // --- mv-expand / mv-apply / parse
    case(
        "StormEvents | mv-expand {c}",
        &["StormSummary", "bagexpansion=", "with_itemindex="],
        &["strlen"],
    ),
    top("StormEvents | mv-expand {c}", "StormSummary", &[]),
    case(
        "StormEvents | mv-expand bagexpansion={c}",
        &["bag", "array"],
        &[],
    ),
    case(
        "StormEvents | mv-expand StormSummary {c}",
        &["to typeof(", "limit"],
        &[],
    ),
    case(
        "StormEvents | mv-expand with_itemindex=Idx StormSummary | where {c}",
        &["Idx", "StormSummary"],
        &[],
    ),
    case(
        "StormEvents | mv-apply StormSummary {c}",
        &["on", "to typeof("],
        &[],
    ),
    case("StormEvents | parse {c}", &["Source", "kind="], &[]),
    case(
        "StormEvents | parse kind={c}",
        &["regex", "simple", "relaxed"],
        &[],
    ),
    case("StormEvents | parse Source {c}", &["with"], &[]),
    case(
        "StormEvents | parse Source with * \"by \" Reporter | where {c}",
        &["Reporter", "Source"],
        &[],
    ),
    case(
        "StormEvents | parse Source with Kind:string \" \" N:long | where {c}",
        &["Kind", "N"],
        &[],
    ),
    case(
        "StormEvents | parse-kv Source as (Who:string, Code:long) with (pair_delimiter=',') | where {c}",
        &["Who", "Code"],
        &[],
    ),
    // --- dynamic paths
    case(
        "StormEvents | where StormSummary.{c}",
        &["TotalDamages", "Details"],
        &["State", "Location"],
    ),
    case(
        "StormEvents | where StormSummary.Details.{c}",
        &["Location", "Description"],
        &["TotalDamages"],
    ),
    case(
        "StormEvents | where StormSummary.Det{c}",
        &["Details"],
        &["TotalDamages"],
    ),
    case(
        "StormEvents | extend loc = tostring(StormSummary.Details.{c}",
        &["Location"],
        &[],
    ),
    case(
        "StormEvents | where State.{c}",
        &[],
        &["TotalDamages", "State"],
    ),
    case("AppLogs | where Properties.{c}", &[], &["Level"]),
    // --- make-series
    case(
        "StormEvents | make-series {c}",
        &["count", "avg", "sum"],
        &["where"],
    ),
    case(
        "StormEvents | make-series n = count() {c}",
        &["on", "default=", "by", "step"],
        &[],
    ),
    case(
        "StormEvents | make-series n = count() on {c}",
        &["StartTime", "EndTime"],
        &[],
    ),
    case(
        "StormEvents | make-series n = count() on {c}",
        &["StartTime"],
        &["make_list"],
    ),
    case(
        "StormEvents | make-series n = count() on StartTime from {c}",
        &["ago", "now", "datetime_add"],
        &[],
    ),
    case(
        "StormEvents | make-series n = count() on StartTime step 1d by {c}",
        &["State"],
        &[],
    ),
    case(
        "StormEvents | make-series n = count() on StartTime step 1d by State | extend s = series_{c}",
        &["series_decompose_anomalies", "series_fir"],
        &[],
    ),
    case(
        "StormEvents | make-series n = count() on StartTime step 1d by State | where {c}",
        &["n", "State", "StartTime"],
        &["EventType"],
    ),
    // --- render
    case(
        "StormEvents | summarize count() by State | render {c}",
        &[
            "columnchart",
            "piechart",
            "barchart",
            "timechart",
            "table",
            "card",
        ],
        &["State", "with"],
    ),
    case(
        "StormEvents | render time{c}",
        &["timechart", "timepivot"],
        &["piechart"],
    ),
    case("StormEvents | render timechart {c}", &["with"], &[]),
    case(
        "StormEvents | render timechart with ({c}",
        &["title", "xtitle", "ycolumns", "kind", "legend"],
        &[],
    ),
    case(
        "StormEvents | render timechart with (title='x', {c}",
        &["xtitle", "ytitle"],
        &[],
    ),
    case(
        "StormEvents | render columnchart with (kind={c}",
        &["stacked", "unstacked", "stacked100"],
        &[],
    ),
    // --- evaluate / take / misc operators
    case(
        "StormEvents | evaluate {c}",
        &["bag_unpack", "pivot", "autocluster"],
        &["State"],
    ),
    case(
        "StormEvents | evaluate bag_unpack({c}",
        &["StormSummary"],
        &[],
    ),
    case("StormEvents | take {c}", &[], &["State", "where"]),
    case("StormEvents | take 10{c}", &[], &["State"]),
    case(
        "StormEvents | evaluate bag_unpack(StormSummary) | where {c}",
        &["State"],
        &[],
    ),
    case("StormEvents | as T1 | where {c}", &["State"], &[]),
    case(
        "StormEvents | serialize | extend r = row_number() | where {c}",
        &["r", "State"],
        &[],
    ),
    case(
        "StormEvents | getschema | where {c}",
        &["ColumnName", "DataType"],
        &["State"],
    ),
    case("StormEvents | sample 10 | where {c}", &["State"], &[]),
    case("StormEvents | unknownop | where {c}", &["State"], &[]),
    case(
        "StormEvents | extend x = 1 | invoke TopStates() | where {c}",
        &["State"],
        &[],
    ),
    // --- lets and other sources
    case(
        "let threshold = 100;\nStormEvents | where DamageProperty > {c}",
        &["threshold", "DamageCrops"],
        &["State"],
    ),
    case(
        "let big = StormEvents | where DamageProperty > 1000 | project State, DamageProperty;\nbig | where {c}",
        &["State", "DamageProperty"],
        &["EventType"],
    ),
    case(
        "let big = StormEvents | project State;\nbig | join kind=inner (PopulationData) on {c}",
        &["State"],
        &[],
    ),
    case(
        "let f = (n:long) { StormEvents | where {c} };",
        &["State", "DamageProperty"],
        &[],
    ),
    case(
        "let f = (n:long) { StormEvents | {c} };",
        &["where", "take"],
        &[],
    ),
    case(
        "let s = materialize(StormEvents | summarize c = count() by State);\ns | where {c}",
        &["c", "State"],
        &["EventType"],
    ),
    case("let r = StormEvents | where {c}", &["State"], &[]),
    case(
        "range x from 1 to 10 step 1 | where {c}",
        &["x"],
        &["State"],
    ),
    case(
        "range t from ago(1d) to now() step 1h | extend h = {c}",
        &["t"],
        &[],
    ),
    case("print n = 1, s = 'x' | where {c}", &["n", "s"], &[]),
    case(
        "datatable (Name:string, Age:long) ['a', 1] | where {c}",
        &["Name", "Age"],
        &[],
    ),
    case(
        "cluster('help').database('Samples').StormEvents | where {c}",
        &["State"],
        &[],
    ),
    case(
        "StormEvents | where StartTime > ago(1d);\nPopulationData | where {c}",
        &["Population", "State"],
        &["EventType"],
    ),
    case(
        "StormEvents | where StartTime > ago(1d);\nPopulationData | {c}",
        &["where"],
        &[],
    ),
    case("print {c}", &["now", "strlen"], &[]),
    case(
        "set notruncation;\nStormEvents | where {c}",
        &["State"],
        &[],
    ),
    // --- nothing to offer
    case(".show tables {c}", &[], &["where", "StormEvents"]),
    case("StormEvents | where State == 'Tex' // {c}", &[], &["State"]),
    case("StormEvents | take 1{c}0", &[], &["State"]),
    case(
        "StormEvents | extend Total = {c}",
        &["DamageProperty"],
        &["where"],
    ),
    case("StormEvents | as {c}", &[], &["State"]),
    case("let {c}", &[], &["StormEvents"]),
    // --- quoting and ranking
    case(
        "StormEvents | project Event{c}",
        &["EventType", "Event Narrative"],
        &[],
    ),
    top("StormEvents | where DamageC{c}", "DamageCrops", &[]),
    top("AppLogs | where tg{c}", "TimeGenerated", &[]),
    top("AppLogs | where dm{c}", "DurationMs", &[]),
    top("AppLogs | where lev{c}", "Level", &[]),
    top(
        "AppLogs | where TimeGenerated > ago(1h) | summarize avg({c}",
        "DurationMs",
        &[],
    ),
    case("AppLogs | where Properties.{c}", &[], &["Message"]),
    case(
        "AppLogs | summarize count() by Computer, bin(TimeGenerated, 5m) | where {c}",
        &["Computer", "TimeGenerated", "count_"],
        &["Level"],
    ),
    case(
        "AppLogs | extend p = Properties | mv-expand p | where {c}",
        &["p", "Level"],
        &[],
    ),
    case("AppLogs | where Level in ({c}", &["\"\""], &["where"]),
    case(
        "AppLogs | where TimeGenerated > {c}",
        &["ago", "now", "TimeGenerated"],
        &["Level", "strlen"],
    ),
    case("AppLogs | where OperationId == {c}", &["guid()"], &[]),
    case(
        "DailyStorms | where {c}",
        &["Day", "State", "Count"],
        &["EventType"],
    ),
    case("TopStates(5) | where {c}", &["State"], &[]),
];

#[test]
fn kql_completion_contexts() {
    assert!(CASES.len() >= 200, "{} contexts", CASES.len());
    let mut failures = Vec::new();
    for (n, case) in CASES.iter().enumerate() {
        let got = run(case.text);
        let labels = labels(&got);
        for want in case.has {
            if !labels.iter().any(|l| l == want) {
                failures.push(format!(
                    "#{n} {:?}: missing {want:?}; got {:?} ({})",
                    case.text,
                    &labels[..labels.len().min(25)],
                    got.reason
                ));
            }
        }
        for bad in case.not {
            if labels.iter().any(|l| l == bad) {
                failures.push(format!(
                    "#{n} {:?}: unexpected {bad:?} ({})",
                    case.text, got.reason
                ));
            }
        }
        if let Some(first) = case.first
            && labels.first().map(String::as_str) != Some(first)
        {
            failures.push(format!(
                "#{n} {:?}: first should be {first:?}, got {:?}",
                case.text,
                &labels[..labels.len().min(5)]
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{} failures:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn kql_insert_text_quotes_names_and_opens_calls() {
    let c = run("StormEvents | project Event{c}");
    let narrative = c
        .items
        .iter()
        .find(|i| i.label == "Event Narrative")
        .unwrap();
    assert_eq!(narrative.insert_text, "['Event Narrative']");
    let c = run("StormEvents | summarize {c}");
    let count = c.items.iter().find(|i| i.label == "count").unwrap();
    assert_eq!(count.insert_text, "count()");
    let dcount = c.items.iter().find(|i| i.label == "dcount").unwrap();
    assert_eq!(dcount.insert_text, "dcount(");
    let c = run("StormEvents | {c}");
    let where_ = c.items.iter().find(|i| i.label == "where").unwrap();
    assert_eq!(where_.insert_text, "where ");
    assert!(
        c.items
            .iter()
            .any(|i| i.kind == crate::intellisense::CompletionKind::Snippet
                && i.insert_text.contains("${1:"))
    );
    let last_plain = c
        .items
        .iter()
        .rposition(|i| i.kind != crate::intellisense::CompletionKind::Snippet)
        .unwrap();
    let first_snippet = c
        .items
        .iter()
        .position(|i| i.kind == crate::intellisense::CompletionKind::Snippet)
        .unwrap();
    assert!(first_snippet > last_plain, "templates follow the operators");
    let c = run("StormEvents | project-a{c}");
    assert_eq!(c.replace_start, "StormEvents | ".len());
    let c = run("StormEvents | join kind={c}");
    assert_eq!(c.items[0].insert_text, "innerunique");
}

#[test]
fn kql_columns_carry_type_and_origin_in_detail() {
    let c = run("StormEvents | extend Total = DamageProperty + DamageCrops | where {c}");
    let total = c.items.iter().find(|i| i.label == "Total").unwrap();
    assert_eq!(total.detail, "long · extend (stage 2)");
    let state = c.items.iter().find(|i| i.label == "State").unwrap();
    assert_eq!(state.detail, "string · StormEvents");
    let c = run("StormEvents | evaluate bag_unpack(StormSummary) | where {c}");
    assert!(!c.exact_scope);
    let state = c.items.iter().find(|i| i.label == "State").unwrap();
    assert!(state.detail.ends_with("inferred"));
}

#[test]
fn kql_type_fit_ranks_matching_columns_first() {
    let c = run("StormEvents | extend d = startofday({c}");
    let pos = |l: &str| c.items.iter().position(|i| i.label == l).unwrap();
    assert!(pos("StartTime") < pos("State"));
    assert!(pos("EndTime") < pos("DamageProperty"));
}

#[test]
fn kql_history_boosts_recent_choices() {
    let (text, cursor) = at("StormEvents | where {c}");
    let schema = schema();
    let mut history = crate::intellisense::AcceptHistory::default();
    for _ in 0..3 {
        history.record("Source");
    }
    let mut options = KqlCompletionOptions::new(&schema);
    options.history = Some(&history);
    let c = complete(&text, cursor, options);
    assert_eq!(c.items[0].label, "Source");
}

// ---------------------------------------------------------------------------
// Value completion
// ---------------------------------------------------------------------------

fn complete_with_values(marked: &str, catalog: &KqlValueCatalog) -> KqlCompletion {
    let (text, cursor) = at(marked);
    let schema = schema();
    let mut options = KqlCompletionOptions::new(&schema);
    options.values = Some(catalog);
    complete(&text, cursor, options)
}

#[test]
fn kql_value_positions_request_a_bounded_sample() {
    for marked in [
        "StormEvents | where State == \"{c}",
        "StormEvents | where State =~ '{c}",
        "StormEvents | where State != {c}",
        "StormEvents | where State has \"{c}",
        "StormEvents | where State !has \"{c}",
        "StormEvents | where State startswith \"{c}",
        "StormEvents | where State in ({c}",
        "StormEvents | where State in (\"TEXAS\", \"{c}",
        "StormEvents | where State !in ({c}",
        "StormEvents | where State has_any (\"{c}",
        "StormEvents | where State contains \"{c}",
        "StormEvents | where State == {c}",
    ] {
        let c = run(marked);
        let req = c
            .value_request
            .as_ref()
            .unwrap_or_else(|| panic!("no request for {marked}: {}", c.reason));
        assert_eq!(req.column, "State", "{marked}");
        assert!(req.query.contains("| take 10000"), "{}", req.query);
        assert!(req.query.ends_with("| top 50 by n desc"), "{}", req.query);
    }
}

#[test]
fn kql_value_request_keeps_the_time_scope_and_source() {
    let c = run(
        "StormEvents | where StartTime > ago(7d) | where EventType == \"Flood\" | where State == \"{c}",
    );
    let req = c.value_request.unwrap();
    assert_eq!(
        req.query,
        "StormEvents\n| where StartTime > ago(7d)\n| take 10000\n| summarize n = count() by State\n| top 50 by n desc"
    );
    let c = run(
        "cluster('help').database('Samples').StormEvents | where StartTime between (ago(2d) .. now()) | where State == '{c}",
    );
    let req = c.value_request.unwrap();
    assert!(req.query.starts_with("cluster('help').database('Samples').StormEvents\n| where StartTime between (ago(2d) .. now())\n"), "{}", req.query);
    // A computed column cannot be sampled from the table.
    let c = run("StormEvents | extend Kind = tolower(EventType) | where Kind == \"{c}");
    assert!(c.value_request.is_none());
    // A join's right-side column samples its own table.
    let c =
        run("StormEvents | join kind=inner (PopulationData) on State | where Population == {c}");
    assert!(
        c.value_request
            .unwrap()
            .query
            .starts_with("PopulationData\n| take")
    );
    // Disconnected: no request.
    let (text, cursor) = at("StormEvents | where State == \"{c}");
    let schema = schema();
    let mut options = KqlCompletionOptions::new(&schema);
    options.allow_value_requests = false;
    assert!(complete(&text, cursor, options).value_request.is_none());
}

#[test]
fn kql_sampled_values_fill_the_popup_with_escaped_literals() {
    let catalog = KqlValueCatalog::new();
    let first = run("StormEvents | where State == \"TE{c}");
    let req = first.value_request.unwrap();
    // No time filter in the pipeline: the typed text is not sent (it would
    // scan the table); the popup narrows the sample itself.
    assert_eq!(req.partial, "");
    assert!(!req.query.contains("contains"), "{}", req.query);
    let timed = run("StormEvents | where StartTime > ago(1d) | where State == \"TE{c}")
        .value_request
        .unwrap();
    assert_eq!(timed.partial, "TE");
    assert!(timed.query.contains("contains \"TE\""), "{}", timed.query);
    catalog.insert(
        req.key.clone(),
        sampled_values_from_rows([("TEXAS", "120"), ("TENNESSEE", "80"), ("TE\"ST\\", "1")]),
    );
    let c = complete_with_values("StormEvents | where State == \"TE{c}", &catalog);
    assert!(c.values_sampled);
    assert!(c.value_request.is_none());
    let labels: Vec<_> = c.items.iter().map(|i| i.label.as_str()).collect();
    assert_eq!(&labels[..3], ["TEXAS", "TENNESSEE", "TE\"ST\\"]);
    assert_eq!(c.items[2].insert_text, r#""TE\"ST\\""#);
    let start = "StormEvents | where State == ".len();
    assert_eq!(c.items[0].replace_span, Some((start, start + 3)));
    assert!(c.items[0].detail.starts_with("sampled"));
    // Single quotes stay single quotes.
    let unfiltered = run("StormEvents | where State == '{c}")
        .value_request
        .unwrap();
    catalog.insert(unfiltered.key, sampled_values_from_rows([("O'HARE", "3")]));
    let c = complete_with_values("StormEvents | where State == '{c}", &catalog);
    assert_eq!(c.items[0].insert_text, r"'O\'HARE'");
    // An unfiltered set that was not cut short answers a narrower partial.
    let c = complete_with_values("StormEvents | where State == 'O{c}", &catalog);
    assert!(c.values_sampled, "{}", c.reason);
    // Numbers insert bare.
    let req = run("StormEvents | where DamageProperty == {c}")
        .value_request
        .unwrap();
    catalog.insert(req.key, sampled_values_from_rows([("5000", "9")]));
    let c = complete_with_values("StormEvents | where DamageProperty == {c}", &catalog);
    assert_eq!(c.items[0].insert_text, "5000");
}

#[test]
fn kql_case_hint_points_at_the_sampled_spelling() {
    let catalog = KqlValueCatalog::new();
    // Nothing sampled yet: no hint, and nothing is requested by the lint.
    let text = "StormEvents\n| where StartTime > ago(7d)\n| where State == \"Texas\"\n| count";
    assert!(case_hints(text, &schema(), &catalog).is_empty());

    // Values sampled earlier for value completion (another time scope and
    // partial) still count for the column.
    let req = run("StormEvents | where State == \"TE{c}")
        .value_request
        .unwrap();
    catalog.insert(
        req.key,
        sampled_values_from_rows([("TEXAS", "1372"), ("TENNESSEE", "80")]),
    );
    let hints = case_hints(text, &schema(), &catalog);
    assert_eq!(hints.len(), 1, "{hints:?}");
    let h = &hints[0];
    assert_eq!(h.code, "KQL007");
    assert_eq!(h.severity, KqlSeverity::Info);
    assert_eq!(&text[h.start..h.end], "\"Texas\"");
    assert!(h.message.contains("\"TEXAS\""), "{}", h.message);
    assert!(h.message.contains("=~"), "{}", h.message);
    assert!(h.evidence.contains("sampled"), "{}", h.evidence);
    let fix = h.fix.as_ref().unwrap();
    assert!(fix.changes_semantics);
    // A bare action: the editor adds the one "(changes results)" marker.
    assert_eq!(fix.title, "Use \"TEXAS\"");
    assert_eq!(fix.edits[0].text, "\"TEXAS\"");

    // Single quotes stay single quotes.
    let single = "StormEvents | where State == 'texas'";
    let h = &case_hints(single, &schema(), &catalog)[0];
    assert_eq!(h.fix.as_ref().unwrap().edits[0].text, "'TEXAS'");

    // Quiet when the value is spelled as sampled, when no sampled value is
    // even a case-insensitive match, for =~, and for computed columns.
    for quiet in [
        "StormEvents | where State == \"TEXAS\"",
        "StormEvents | where State == \"Ohio\"",
        "StormEvents | where State =~ \"Texas\"",
        "StormEvents | extend State = tolower(EventType) | where State == \"Texas\"",
    ] {
        assert!(case_hints(quiet, &schema(), &catalog).is_empty(), "{quiet}");
    }
}

// ---------------------------------------------------------------------------
// Hover and signature help
// ---------------------------------------------------------------------------

fn hover(marked: &str) -> Option<KqlHover> {
    let (text, offset) = at(marked);
    hover_at(&text, offset, &schema()).map(|(h, _)| h)
}

#[test]
fn kql_hover_cards() {
    match hover("StormEvents | su{c}mmarize count() by State") {
        Some(KqlHover::Operator(op)) => {
            assert_eq!(op.name, "summarize");
            assert!(op.syntax.contains("by"));
        }
        other => panic!("{other:?}"),
    }
    match hover("StormEvents | summarize dco{c}unt(State)") {
        Some(KqlHover::Function(f)) => assert_eq!(f.name, "dcount"),
        other => panic!("{other:?}"),
    }
    match hover("StormEvents | extend Total = DamageProperty * 2 | where To{c}tal > 0") {
        Some(KqlHover::Column {
            column,
            origin,
            exact,
        }) => {
            assert_eq!(column.name, "Total");
            assert_eq!(column.ty, KqlType::Long);
            assert_eq!(origin, "extend (stage 2)");
            assert!(exact);
        }
        other => panic!("{other:?}"),
    }
    match hover("StormEvents | where St{c}ate == 'x'") {
        Some(KqlHover::Column { origin, .. }) => assert_eq!(origin, "StormEvents"),
        other => panic!("{other:?}"),
    }
    match hover("Storm{c}Events | take 1") {
        Some(KqlHover::Table(t)) => assert_eq!(t.name, "StormEvents"),
        other => panic!("{other:?}"),
    }
    match hover("StormEvents | join kind=left{c}outer (PopulationData) on State") {
        Some(KqlHover::Word { word, context, .. }) => {
            assert_eq!(word.name, "leftouter");
            assert_eq!(context, "join kind");
        }
        other => panic!("{other:?}"),
    }
    match hover("StormEvents | render time{c}chart") {
        Some(KqlHover::Word { word, .. }) => assert_eq!(word.name, "timechart"),
        other => panic!("{other:?}"),
    }
    assert!(hover("StormEvents | where State == 'Te{c}xas'").is_none());
    // Every hover maps onto an existing card.
    let info = hover("StormEvents | su{c}mmarize count()")
        .unwrap()
        .into_hover_info();
    assert!(matches!(info, crate::intellisense::HoverInfo::Command(_)));
    let info = hover("StormEvents | where St{c}ate == 'x'")
        .unwrap()
        .into_hover_info();
    assert!(matches!(
        info,
        crate::intellisense::HoverInfo::Column { .. }
    ));
}

#[test]
fn kql_signature_help_follows_the_argument() {
    let (text, cursor) = at("StormEvents | extend s = substring(State, 1, {c}");
    let help = signature_help_at(&text, cursor, &schema()).unwrap();
    assert!(help.label.starts_with("substring(source"));
    assert_eq!(help.active_parameter, Some(2));
    assert!(help.parameter_docs[2].starts_with("long — "));
    let (text, cursor) = at("StormEvents | summarize percentiles(DamageProperty, 50, 90, {c}");
    let help = signature_help_at(&text, cursor, &schema()).unwrap();
    assert_eq!(help.active_parameter, Some(1), "variadic tail");
    let (text, cursor) = at("StormEvents | where strlen(tolower({c}))");
    let help = signature_help_at(&text, cursor, &schema()).unwrap();
    assert!(help.label.starts_with("tolower("));
    let (text, cursor) = at("StormEvents | where State in ({c}");
    assert!(signature_help_at(&text, cursor, &schema()).is_none());
    let (text, cursor) = at("StormEvents | take 1 | {c}");
    assert!(signature_help_at(&text, cursor, &schema()).is_none());
}

// ---------------------------------------------------------------------------
// Lint
// ---------------------------------------------------------------------------

fn codes(text: &str) -> Vec<&'static str> {
    diagnostics(text, &schema())
        .into_iter()
        .map(|d| d.code)
        .collect()
}

#[test]
fn kql_lint_flags_each_rule_with_evidence() {
    assert_eq!(codes("Storms | take 1"), ["KQL001"]);
    let d = diagnostics("stormevents | take 1", &schema());
    assert_eq!(d[0].severity, KqlSeverity::Error);
    assert_eq!(d[0].fix.as_ref().unwrap().edits[0].text, "StormEvents");
    assert_eq!(codes("StormEvents | where Stat == 'x'"), ["KQL002"]);
    let d = diagnostics("StormEvents | where state == 'x'", &schema());
    assert!(d[0].message.contains("did you mean 'State'"));
    assert!(!d[0].fix.as_ref().unwrap().changes_semantics);
    assert_eq!(codes("StormEvents | extend n = count()"), ["KQL003"]);
    assert_eq!(codes("StormEvents | where dcount(State) > 1"), ["KQL003"]);
    assert_eq!(codes("AppLogs | summarize count() by Level"), ["KQL004"]);
    assert!(
        codes("AppLogs | where TimeGenerated > ago(1h) | summarize count() by Level").is_empty()
    );
    assert!(
        codes("StormEvents | summarize count() by State").is_empty(),
        "small table"
    );
    let d = diagnostics("StormEvents | join (PopulationData) on State", &schema());
    assert_eq!(d.iter().map(|d| d.code).collect::<Vec<_>>(), ["KQL005"]);
    let fix = d[0].fix.as_ref().unwrap();
    assert!(!fix.changes_semantics);
    assert_eq!(fix.edits[0].text, " kind=innerunique");
    let d = diagnostics("StormEvents | where Source contains \"Trained\"", &schema());
    assert_eq!(d.iter().map(|d| d.code).collect::<Vec<_>>(), ["KQL006"]);
    assert!(
        d[0].fix.as_ref().unwrap().changes_semantics,
        "has differs from contains"
    );
    assert!(!d[0].evidence.is_empty());
}

#[test]
fn kql_lint_stays_quiet_when_unsure() {
    for text in [
        "StormEvents | where State == 'x' | project State, n = 1 | where n > 0",
        "StormEvents | evaluate bag_unpack(StormSummary) | where Anything == 1",
        "let t = 5; StormEvents | where DamageProperty > t",
        "StormEvents | summarize n = count(), dcount(State) by bin(StartTime, 1d)",
        "StormEvents | where Source contains \"ab\"",
        "StormEvents | where Source contains \"a-b c\"",
        "StormEvents | join kind=inner (PopulationData | summarize max(Population) by State) on State",
        "StormEvents | extend m = toscalar(StormEvents | summarize max(DamageProperty))",
        "StormEvents | project-away Damage*",
        "StormEvents | where StormSummary.TotalDamages > 0",
        "StormEvents | extend a = 1, b = a + 1 | where b > 1",
        "StormEvents | mv-expand with_itemindex=i StormSummary | where i > 0",
        "StormEvents | parse Source with A \" \" B | where A == B",
        ".show tables",
        "range x from 1 to 3 step 1 | where x > 1",
        "StormEvents | sort by StartTime desc nulls last, State | take 1",
        "StormEvents | where State in~ ('a', 'b')",
        "StormEvents | where ['Event Narrative'] has 'flood'",
        "StormEvents | where isnotempty(State) and not(isempty(Source))",
        "StormEvents | lookup kind=leftouter PopulationData on State",
    ] {
        let d = diagnostics(text, &schema());
        let unexpected: Vec<_> = d.iter().filter(|d| d.code != "KQL005").collect();
        assert!(unexpected.is_empty(), "{text}: {unexpected:?}");
    }
}

// ---------------------------------------------------------------------------
// Service seam, statements, performance
// ---------------------------------------------------------------------------

#[test]
fn kql_native_service_answers_through_the_trait() {
    let service: Box<dyn KqlLanguageService> = Box::new(NativeKqlService);
    let schema = schema();
    let (text, cursor) = at("StormEvents | where {c}");
    let c = service.complete(&text, cursor, KqlCompletionOptions::new(&schema));
    assert!(c.items.iter().any(|i| i.label == "State"));
    assert!(service.hover("StormEvents | take 1", 15, &schema).is_some());
    assert!(
        service
            .signature_help("print strlen(", 13, &schema)
            .is_some()
    );
    assert_eq!(service.diagnostics("Nope", &schema).len(), 1);
    assert_eq!(service.name(), "native");
}

#[test]
fn kql_statement_ranges() {
    let text = "let x = 1;\nStormEvents\n| take x;\n\nPopulationData | count";
    let second = text.find("StormEvents").unwrap();
    assert_eq!(
        statement_range_at(text, second + 3),
        Some((second, text.find(";\n\n").unwrap()))
    );
    let third = text.find("PopulationData").unwrap();
    assert_eq!(
        statement_range_at(text, text.len()),
        Some((third, text.len()))
    );
}

/// A 200-line script: lets, joins, summaries and comments.
pub(crate) fn long_script() -> String {
    let mut s = String::new();
    s.push_str("let threshold = 1000;\nlet big = StormEvents | where DamageProperty > threshold | project State, DamageProperty, StartTime;\n");
    while s.lines().count() < 190 {
        s.push_str("StormEvents\n| where StartTime > ago(7d) // recent\n| where State has \"TEXAS\" and EventType != 'Hail'\n| extend Total = DamageProperty + DamageCrops, Day = startofday(StartTime)\n| join kind=leftouter (PopulationData | project State, Population) on State\n| summarize Damage = sum(Total), Events = count() by Day, State\n| order by Damage desc\n| take 10;\n");
    }
    s.push_str("big\n| join kind=inner (PopulationData) on State\n| extend PerCapita = todouble(DamageProperty) / Population\n| summarize avg(PerCapita) by bin(StartTime, 1d), State\n| where ");
    s
}

// A wall-clock budget, so not part of the default run (a loaded build agent
// fails it for reasons that are not the code's): `-- --ignored` runs it.
#[test]
#[ignore = "wall-clock budget; run with -- --ignored on an idle machine"]
fn kql_completion_is_fast_on_a_200_line_script() {
    let text = long_script();
    assert!(text.lines().count() >= 195);
    let schema = schema();
    let cursor = text.len();
    let mut times = Vec::new();
    for i in 0..40 {
        // Alternate texts so the parse cache is exercised both cold and warm.
        let t = if i % 2 == 0 {
            text.clone()
        } else {
            format!("{text}S")
        };
        let c = t.len();
        let start = std::time::Instant::now();
        let out = complete(&t, c, KqlCompletionOptions::new(&schema));
        times.push(start.elapsed());
        assert!(!out.items.is_empty());
    }
    let _ = cursor;
    times.sort();
    let p95 = times[(times.len() * 95) / 100 - 1];
    // Debug builds are several times slower than release; the release
    // numbers are in benches/kql_completion.rs.
    assert!(p95 < std::time::Duration::from_millis(150), "p95 {p95:?}");
}

#[test]
fn kql_query_blocks_split_on_blank_lines_outside_strings() {
    let text = "// header only\n\nStormEvents\n| take 1\n\n  \nlet s = ```a\n\nb```;\nprint s\r\n";
    let blocks: Vec<&str> = query_blocks(text)
        .into_iter()
        .map(|(s, e)| &text[s..e])
        .collect();
    assert_eq!(
        blocks,
        ["StormEvents\n| take 1", "let s = ```a\n\nb```;\nprint s"]
    );
}

#[test]
fn kql_query_ranges_keep_what_runs_as_one_request_together() {
    let script = ".execute database script with (ThrowOnErrors = true) <|\n\n\
                  .create table A (a: long)\n\n.create-or-alter function F() { A\n\n| count }";
    let query = "let n = 1;\n\nStormEvents\n\n| take n";
    let text = format!("{script}\n\n{query}\n\n.show tables");
    let ranges: Vec<&str> = query_ranges(&text)
        .into_iter()
        .map(|(s, e)| &text[s..e])
        .collect();
    assert_eq!(ranges, [script, query, ".show tables"]);
}

#[test]
fn kql_arithmetic_types_follow_numeric_promotion() {
    let detail = |text: &str, label: &str| {
        let c = run(text);
        c.items
            .iter()
            .find(|i| i.label == label)
            .unwrap_or_else(|| panic!("{label} in {text}"))
            .detail
            .clone()
    };
    let q = "StormEvents | extend r = DamageProperty * 1000000.0 / EpisodeId | where {c}";
    assert!(detail(q, "r").starts_with("real"), "{}", detail(q, "r"));
    let q = "StormEvents | extend n = DamageProperty / EpisodeId | where {c}";
    assert!(detail(q, "n").starts_with("long"));
    let q = "StormEvents | extend e = EpisodeId % 7 | where {c}";
    assert!(detail(q, "e").starts_with("long"));
    let q = "StormEvents | extend d = EndTime - StartTime | where {c}";
    assert!(detail(q, "d").starts_with("timespan"));
    let q = "StormEvents | extend t = StartTime + 1d | where {c}";
    assert!(detail(q, "t").starts_with("datetime"));
    let q = "StormEvents | extend m = -DamageProperty * 2.5 | where {c}";
    assert!(detail(q, "m").starts_with("real"));
    // A string operand gives no confident type.
    let q = "StormEvents | extend s = State + 1 | where {c}";
    assert!(!detail(q, "s").starts_with("string"), "{}", detail(q, "s"));
}

#[test]
fn kql_unknown_column_is_an_error_with_the_closest_name() {
    let d = diagnostics("StormEvents\n| where Sate == 'TEXAS'", &schema());
    assert_eq!(d.len(), 1, "{d:?}");
    assert_eq!(d[0].code, "KQL002");
    assert_eq!(d[0].severity, KqlSeverity::Error);
    assert_eq!(d[0].message, "Unknown column 'Sate'. Did you mean 'State'?");
    let fix = d[0].fix.as_ref().expect("fix");
    assert_eq!(fix.edits[0].text, "State");
    assert!(!fix.changes_semantics);
    assert!(
        d[0].evidence
            .starts_with("where (stage 2) receives 10 columns: StartTime, EndTime"),
        "{}",
        d[0].evidence
    );
    assert!(d[0].evidence.ends_with("and 2 more"), "{}", d[0].evidence);
    let d = diagnostics("StormEvents | where Zzzzzz == 1", &schema());
    assert_eq!(d[0].message, "Unknown column 'Zzzzzz' at this stage.");
    assert!(d[0].fix.is_none());
}

#[test]
fn kql_blank_line_inside_a_pipeline_is_flagged_with_a_fix() {
    let text = "StormEvents\n| where State == 'TEXAS'\n\n| count";
    let d: Vec<_> = diagnostics(text, &schema())
        .into_iter()
        .filter(|d| d.code == "KQL008")
        .collect();
    assert_eq!(d.len(), 1, "{d:?}");
    assert_eq!(d[0].start, text.rfind('|').unwrap());
    // SQLLY runs it, so this is advice.
    assert_eq!(d[0].severity, KqlSeverity::Info);
    let fix = d[0].fix.as_ref().unwrap();
    let mut fixed = text.to_string();
    fixed.replace_range(fix.edits[0].start..fix.edits[0].end, &fix.edits[0].text);
    assert_eq!(fixed, "StormEvents\n| where State == 'TEXAS'\n| count");
    assert!(codes("StormEvents\n| count\n\nStormEvents | take 1").is_empty());
    for text in ["| count", "let n = 1;\n\n| count"] {
        let d = diagnostics(text, &schema());
        let d = d.iter().find(|d| d.code == "KQL008").expect(text);
        assert_eq!(d.severity, KqlSeverity::Error, "{text}");
        assert!(d.fix.is_none(), "{text}");
    }
    for quiet in [
        // Inside brackets no tool ends the query.
        "let f = () {\nStormEvents\n\n| count\n};\nf()",
        ".ingest inline into table T <|\n1,a\n\n| b",
    ] {
        assert!(!codes(quiet).contains(&"KQL008"), "{quiet}");
    }
}

#[test]
fn valid_kql_is_not_flagged() {
    for text in [
        // Two names for one call.
        "StormEvents | summarize (a, b) = arg_max(StartTime, State) | where a > ago(1d) and b == 'x'",
        "StormEvents | extend (a, b) = series_stats(StormSummary) | project a, b",
        "StormEvents | summarize s = arg_max(StartTime, State) by EventType | project s, State",
        // Names only the service knows.
        "StormEvents | project tostring(StormSummary.a) | where StormSummary_a == 'x'",
        "StormEvents | mv-expand StormSummary.items | where isnotnull(StormSummary_items)",
        "StormEvents | summarize dcount(tostring(StormSummary.a)) | where dcount_a > 1",
        "union (StormEvents | project a = 1), (StormEvents | project a = 'x') | where a_long == 1",
        // Literals.
        "StormEvents | where EventType == tostring(uuid(74be27de-1e4e-49d9-b579-fe0b331d3642))",
        "StormEvents | extend d = double(nan), e = real(+inf), f = dynamic({'a': [1]})",
        "let on = true; let off = false; let none = dynamic(null); print on, off, none",
        // `any` and `all` over the edges of a path.
        "StormEvents | make-graph State --> EventType | graph-match (a)-[e*1..3]->(b) where any(e, w > 1) project a.x",
        "macro-expand entity_group [cluster('a').database('b')] as X (X.StormEvents | count)",
        "let g = entity_group [cluster('a').database('b')]; macro-expand g as X (X.StormEvents | count)",
        "StormEvents | sort by State granny-asc",
        // Not KQL.
        "StormEvents | take 1\n\n--\nselect a from b where c = count(d)",
        ".ingest inline into table T <|\n1,http://example.com\n2,it's",
    ] {
        assert!(codes(text).is_empty(), "{text}: {:?}", codes(text));
    }
    // What is known for certain is still said.
    assert_eq!(codes("StormEvents | extend (a, b) = f(Stat)"), ["KQL002"]);
}

#[test]
fn kql_treats_sqlly_directive_lines_as_comments() {
    let text = "-- sqlly grid: pivot rows=State\nStormEvents\n| where State == 'x'";
    assert_eq!(mask_sqlly_directives(text).len(), text.len());
    assert!(mask_sqlly_directives(text).starts_with("// sqlly"));
    assert!(codes(text).is_empty(), "{:?}", codes(text));
    // Highlighted as a comment.
    let (tokens, _) = classify_line("  -- sqlly format: off", KqlLineState::default());
    assert_eq!(tokens.len(), 1);
    assert_eq!(tokens[0].kind, KqlTokenKind::Comment);
    // No completion inside it.
    let cursor = "-- sqlly gr".len();
    let c = complete(text, cursor, KqlCompletionOptions::new(&schema()));
    assert!(
        c.items.is_empty(),
        "{:?}",
        c.items.first().map(|i| &i.label)
    );
    // It neither splits nor forms a query block of its own.
    let blocks = query_blocks("-- sqlly grid: x\n\nStormEvents | take 1");
    assert_eq!(blocks.len(), 1);
    // Other `--` text is untouched.
    let other = "print -- 1";
    assert_eq!(mask_sqlly_directives(other), other);
}

/// With word-start matches for the typed prefix, mid-word matches drop out:
/// `Ev` lists the `Event…` columns, not `prev()` or `array_reverse()`.
#[test]
fn prefix_matches_push_out_mid_word_matches() {
    let c = run("StormEvents\n| where Ev{c}");
    let got = labels(&c);
    assert!(got.iter().any(|l| l == "EventType"), "{got:?}");
    for mid_word in ["array_reverse", "prev", "reverse"] {
        assert!(!got.iter().any(|l| l == mid_word), "{mid_word} in {got:?}");
    }
    // With no word-start match, a substring match still shows.
    let c = run("StormEvents\n| where verse{c}");
    assert!(
        labels(&c).iter().any(|l| l == "array_reverse"),
        "{:?}",
        labels(&c)
    );
}

/// Window functions are offered only where the row set is serialized.
#[test]
fn window_functions_need_a_serialized_row_set() {
    let has = |text: &str, name: &str| labels(&run(text)).iter().any(|l| l == name);
    assert!(!has("StormEvents\n| extend p = {c}", "row_number"));
    assert!(!has("StormEvents\n| where {c}", "prev"));
    assert!(has(
        "StormEvents\n| sort by StartTime\n| extend p = {c}",
        "row_number"
    ));
    assert!(has("StormEvents\n| serialize r = {c}", "row_number"));
    assert!(!has(
        "StormEvents\n| sort by StartTime\n| summarize count() by State\n| extend p = {c}",
        "row_number"
    ));
}

/// A stage operator written after an operand, with no pipe before it, is
/// flagged with a fix that inserts the pipe; operators that start their own
/// stage, or sit inside a subquery, are left alone.
#[test]
fn a_stage_word_used_as_an_operand_asks_for_a_pipe() {
    let text = "StormEvents\n| where State == \"TEXAS\" and Ev where State == \"X\"";
    let d = diagnostics(text, &schema());
    let lint = d.iter().find(|d| d.code == "KQL009").expect("KQL009");
    assert_eq!(&text[lint.start..lint.end], "where");
    assert!(lint.start > text.find("Ev").unwrap());
    let fix = lint.fix.as_ref().expect("fix");
    let mut fixed = text.to_string();
    fixed.replace_range(fix.edits[0].start..fix.edits[0].end, &fix.edits[0].text);
    assert!(fixed.contains("Ev | where State"), "{fixed}");
    assert!(!fix.changes_semantics);
    // A source with no pipe before its first operator.
    assert!(codes("StormEvents where State == \"X\"").contains(&"KQL009"));
    for ok in [
        "StormEvents\n| where State == \"X\"\n| project State",
        "StormEvents\n| top 3 by DamageProperty desc",
        "StormEvents\n| join kind=inner (PopulationData | where Population > 1) on State",
        "StormEvents\n| sort by StartTime desc",
    ] {
        assert!(!codes(ok).contains(&"KQL009"), "{ok}: {:?}", codes(ok));
    }
}

// ---------------------------------------------------------------------------
// Lint regressions: no false positives, and fixes that leave a valid query
// ---------------------------------------------------------------------------

pub(crate) fn apply_fix(text: &str, d: &KqlDiagnostic) -> String {
    let fix = d.fix.as_ref().expect("fix");
    let mut out = text.to_string();
    for edit in fix.edits.iter().rev() {
        out.replace_range(edit.start..edit.end, &edit.text);
    }
    out
}

/// The text inside `guid(…)` and `datetime(…)` is a literal, whatever the
/// lexer makes of its pieces (`74` + `be27de`, a trailing `Z`).
#[test]
fn literal_bodies_are_not_unknown_columns() {
    for ok in [
        "AppLogs | where OperationId == guid(74be27de-1e4e-49d9-b579-fe0b331d3642)",
        "AppLogs | where TimeGenerated > datetime(2024-01-15T10:30:00Z)",
        "AppLogs | where TimeGenerated > datetime(2024-01-15) and DurationMs > time(1.02:03:04)",
        "AppLogs | extend d = TimeGenerated - timespan(1d)",
    ] {
        assert!(!codes(ok).contains(&"KQL002"), "{ok}: {:?}", codes(ok));
    }
    // A misspelled column next to such a literal is still caught.
    let text = "AppLogs | where OperationIdd == guid(74be27de-1e4e-49d9-b579-fe0b331d3642)";
    let d = diagnostics(text, &schema());
    assert_eq!(d.len(), 1, "{d:?}");
    assert_eq!(&text[d[0].start..d[0].end], "OperationIdd");
}

#[test]
fn declared_query_parameters_are_known_names() {
    let text =
        "declare query_parameters(p:string, n:long = 5);\nStormEvents | where State == p | take n";
    assert!(codes(text).is_empty(), "{:?}", codes(text));
    // And typed: a string parameter completes like a string value.
    let (text, cursor) =
        at("declare query_parameters(since:datetime);\nStormEvents | where StartTime > {c}");
    let c = complete(&text, cursor, KqlCompletionOptions::new(&schema()));
    assert!(labels(&c).iter().any(|l| l == "since"), "{:?}", labels(&c));
}

/// `project` takes no wildcards: `a * b` there is arithmetic and produces a
/// column, which later stages may use.
#[test]
fn arithmetic_in_project_is_not_a_wildcard() {
    let text = "StormEvents | project DamageProperty * DamageCrops | where Column1 > 0";
    assert!(codes(text).is_empty(), "{:?}", codes(text));
    let text = "StormEvents | project Total = DamageProperty*DamageCrops | where Total > 0";
    assert!(codes(text).is_empty(), "{:?}", codes(text));
    // The wildcard operators still take patterns.
    let text = "StormEvents | project-away Damage* | where DamageCrops > 0";
    assert_eq!(codes(text), ["KQL002"]);
    let text = "StormEvents | project-keep Damage*, State | where DamageCrops > 0 and State != ''";
    assert!(codes(text).is_empty(), "{:?}", codes(text));
}

/// The rename fix writes a name that needs brackets with its brackets.
#[test]
fn the_unknown_column_fix_quotes_names_that_need_it() {
    let text = "StormEvents | where EventNarrative has 'hail'";
    let d = diagnostics(text, &schema());
    let lint = d.iter().find(|d| d.code == "KQL002").expect("KQL002");
    assert_eq!(
        apply_fix(text, lint),
        "StormEvents | where ['Event Narrative'] has 'hail'"
    );
    assert!(
        codes(&apply_fix(text, lint)).is_empty(),
        "the fixed query lints clean"
    );
}

/// `find … where … project …` and `graph-match … where … project …` take
/// stage words as their own clauses; a column named like a stage word is an
/// operand. None of them is missing a pipe.
#[test]
fn stage_words_that_are_clauses_or_columns_are_left_alone() {
    let mut schema = schema();
    schema.tables.push(KqlTable::new(
        "Jobs",
        vec![
            KqlColumn::new("order", KqlType::Long),
            KqlColumn::new("filter", KqlType::String),
            KqlColumn::new("a", KqlType::Long),
        ],
    ));
    let lint = |text: &str| -> Vec<&'static str> {
        diagnostics(text, &schema)
            .into_iter()
            .map(|d| d.code)
            .collect()
    };
    for ok in [
        "find in (StormEvents) where State == 'X' project State",
        "search in (StormEvents) \"hail\" | take 1",
        "StormEvents | make-graph State --> EventType | graph-match (a)-[e]->(b) where a.State == 'X' project a.State",
        "Jobs | sort by order",
        "Jobs | where a == 1 and filter == 'x'",
        "Jobs | top 5 by order desc",
    ] {
        assert!(!lint(ok).contains(&"KQL009"), "{ok}: {:?}", lint(ok));
    }
    // The real mistake is still caught.
    assert!(lint("Jobs | where a == 1 take 5").contains(&"KQL009"));
}

/// The blank-line fix never deletes a comment that sits in the gap.
#[test]
fn the_blank_line_fix_keeps_a_comment_in_the_gap() {
    let text = "StormEvents\n| where State == 'TEXAS'\n\n// note\n\n| take 5";
    let d: Vec<_> = diagnostics(text, &schema())
        .into_iter()
        .filter(|d| d.code == "KQL008")
        .collect();
    assert_eq!(d.len(), 1, "{d:?}");
    assert!(d[0].fix.is_none(), "no fix that would delete `// note`");
}

/// Unit suffixes containing `e` are timespans, not reals.
#[test]
fn number_literals_are_typed_in_one_place() {
    use super::analysis::number_literal_type;
    for (text, ty) in [
        ("5minutes", KqlType::TimeSpan),
        ("1second", KqlType::TimeSpan),
        ("1d", KqlType::TimeSpan),
        ("1.5h", KqlType::TimeSpan),
        ("1e5", KqlType::Real),
        ("1.5", KqlType::Real),
        ("42", KqlType::Long),
        ("0x1e", KqlType::Long),
    ] {
        assert_eq!(number_literal_type(text), ty, "{text}");
    }
}

/// The script is analysed once per text and schema, and again when either
/// changes: a stale analysis would lint against the wrong columns.
#[test]
fn script_analysis_is_shared_until_the_text_or_schema_changes() {
    use super::analysis::all_pipelines;
    let schema = schema();
    let text = "let x = 1;\nStormEvents | where State == 'X'";
    let first = all_pipelines(text, &schema);
    assert!(std::rc::Rc::ptr_eq(&first, &all_pipelines(text, &schema)));
    assert!(first.lets.contains_key("x"));
    assert!(!std::rc::Rc::ptr_eq(
        &first,
        &all_pipelines("StormEvents | take 1", &schema)
    ));
    let other = KqlSchema::new("Samples", vec![]);
    let again = all_pipelines(text, &schema);
    assert!(!std::rc::Rc::ptr_eq(&again, &all_pipelines(text, &other)));
}

// ---------------------------------------------------------------------------
// Services, several queries, schemas that arrive in parts
// ---------------------------------------------------------------------------

#[test]
fn what_the_service_does_not_run_is_offered_last_and_says_so() {
    use sqlly_lang::kql::dialect::KqlDialect;
    let graph = schema().with_dialect(KqlDialect::ResourceGraph);
    let (text, cursor) = at("StormEvents | {c}");
    let c = complete(&text, cursor, KqlCompletionOptions::new(&graph));
    let place = |label: &str| {
        c.items
            .iter()
            .position(|i| i.label == label)
            .unwrap_or_else(|| panic!("{label}"))
    };
    assert!(place("where") < place("mv-apply"));
    assert!(place("distinct") < place("make-series"));
    assert!(
        c.items[place("mv-apply")]
            .detail
            .starts_with("Not supported in Azure Resource Graph.")
    );
    let (hover, _) = hover_at("StormEvents | mv-apply x", 16, &graph).unwrap();
    let KqlHover::Operator(op) = hover else {
        panic!("{hover:?}")
    };
    assert!(
        op.summary
            .ends_with("Not supported in Azure Resource Graph.")
    );
    let (hover, _) = hover_at("StormEvents | mv-apply x", 16, &schema()).unwrap();
    let KqlHover::Operator(op) = hover else {
        panic!("{hover:?}")
    };
    assert!(!op.summary.contains("Not supported"));
}

#[test]
fn a_table_whose_columns_are_not_loaded_yet_is_not_linted() {
    let schema = KqlSchema::new("db", vec![KqlTable::new("Huge", vec![])]);
    assert!(diagnostics("Huge | where Anything == 1", &schema).is_empty());
}

#[test]
fn each_query_of_a_script_has_its_own_columns_and_range() {
    let text = "let n = 5;\n\nStormEvents\n| take n\n\n-- sqlly grid: x\nPopulationData\n| where Population > 1";
    let ranges: Vec<_> = query_ranges(text)
        .into_iter()
        .map(|(s, e)| &text[s..e])
        .collect();
    assert_eq!(
        ranges,
        [
            "let n = 5;\n\nStormEvents\n| take n",
            "-- sqlly grid: x\nPopulationData\n| where Population > 1"
        ]
    );
    assert!(codes(text).is_empty(), "{:?}", codes(text));
    let (text, cursor) = at("StormEvents\n| take 5\n\nPop{c}");
    let c = complete(&text, cursor, KqlCompletionOptions::new(&schema()));
    assert_eq!(c.items[0].label, "PopulationData");
}

/// Every part of the text up to a key press, with the caret at every place.
#[test]
fn no_text_under_way_and_no_caret_panics() {
    const TEXTS: &[&str] = &[
        "--",
        "-- a",
        "--\n\n",
        "\n--\n  ",
        " -- \n SELECT",
        "--\r\nSELECT 1\r\n\r\n",
        "--\nSELECT 1  \n\n\t",
        "--\nEXPLAIN SELECT [Stä",
        "--\nSELECT 'é\u{1F600}",
        "StormEvents\n\n--\nSELECT * FROM StormEvents s, \n\n  \n",
        "--\nSELECT 1\n\nStormEvents | take 1\n\n",
        "/* a */",
        "// ä\n",
        "-- sqlly é\nT",
        "let x = 'a\u{1F600}\\'; x",
        "StormEvents | where State == \"\u{e9}",
        "StormEvents | where ['Event Narrative'] has @'é\\' | ",
        "StormEvents | where State in ('A',\u{a0}",
        "print h```a\n\n\u{1F600}```, ~~~é",
        "['Stä'] | extend é = 1.é | project ",
        "StormEvents | where StartTime > ago(1d) | summarize count() by bin(",
        ".show tables | where é",
        "declare query_parameters(a:string='é",
        "cluster('é').database(\"\u{1F600}\").",
        "| | ((]])};;\n\n;",
    ];
    let schema = schema();
    for whole in TEXTS {
        let ends = whole.char_indices().map(|(at, c)| at + c.len_utf8());
        for text in std::iter::once(0).chain(ends).map(|end| &whole[..end]) {
            let found = diagnostics(text, &schema);
            line_states(text);
            query_blocks(text);
            let _ = sqlly_lang::kql::format::format_kql(text);
            sqlly_lang::kql::queries::requests(text);
            sqlly_lang::kql::sql_to_kql::translate_tsql(text);
            for caret in (0..=text.len()).filter(|at| text.is_char_boundary(*at)) {
                let options = KqlCompletionOptions::new(&schema);
                let offered = complete(text, caret, options);
                for item in &offered.items {
                    let (start, end) = item.replace_span.unwrap_or((caret, caret));
                    assert!(text.get(start..end).is_some(), "{text:?} at {caret}");
                }
                cursor_context(text, caret, &schema);
                hover_at(text, caret, &schema);
                signature_help_at(text, caret, &schema);
                code_actions(text, caret, &schema, &found);
                references_at(text, caret, &schema);
                let _ = rename_edits(text, caret, "other", &schema);
                statement_range_at(text, caret);
                sqlly_lang::kql::debug_plan::plan_debug(text, caret);
                sqlly_lang::kql::format::detect_time_range(text, caret);
                let _ = sqlly_lang::kql::format::format_kql_part(text, 0..caret);
            }
        }
    }
}
