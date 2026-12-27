//! Report definitions (RDL 2003/10 to 2016/01), shared datasets (RSD) and data
//! sources (RDS, both the designer's form and the server's).

use roxmltree::Node;
use serde::{Deserialize, Serialize};

use crate::error::{Result, SsrsError};
use crate::model::{CredentialRetrieval, DataSourceDefinition};
use crate::say;
use crate::xml::{self, MAX_DEFINITION_BYTES, child, child_bool, child_text, children, element};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CommandType {
    #[default]
    Text,
    StoredProcedure,
    TableDirect,
}

impl CommandType {
    fn parse(text: Option<String>) -> Self {
        match text.as_deref().map(str::trim) {
            Some("StoredProcedure") => Self::StoredProcedure,
            Some("TableDirect") => Self::TableDirect,
            _ => Self::Text,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RdlDataSource {
    pub name: String,
    /// A shared data source, by name or path.
    pub reference: Option<String>,
    pub provider: Option<String>,
    #[serde(serialize_with = "without_password")]
    pub connect_string: Option<String>,
    pub integrated_security: bool,
}

fn without_password<S: serde::Serializer>(
    text: &Option<String>,
    to: S,
) -> std::result::Result<S::Ok, S::Error> {
    text.as_deref()
        .map(|t| redact_connect_string(t).0)
        .serialize(to)
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RdlDataSet {
    pub name: String,
    /// Data source name for an embedded dataset, or path for a shared one.
    pub data_source: Option<String>,
    pub command_type: CommandType,
    pub command_text: String,
    /// Set when the dataset only points at a shared dataset.
    pub shared_reference: Option<String>,
    pub query_parameters: Vec<String>,
    /// Source column names the report maps.
    pub fields: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RdlParameter {
    pub name: String,
    pub data_type: String,
    pub prompt: Option<String>,
    pub hidden: bool,
    pub multi_value: bool,
    pub nullable: bool,
    /// Constant defaults or expressions; empty when there is none or a query
    /// supplies it.
    pub defaults: Vec<String>,
    pub default_from_query: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportDefinition {
    /// `2016/01` and so on; empty when the namespace is not a known one.
    pub schema: String,
    pub description: Option<String>,
    pub data_sources: Vec<RdlDataSource>,
    pub datasets: Vec<RdlDataSet>,
    pub parameters: Vec<RdlParameter>,
    /// Reports shown inside this one.
    pub subreports: Vec<String>,
    /// Reports this one links to.
    pub drillthrough: Vec<String>,
    /// Image locations outside the definition. `=` marks an expression.
    pub external_images: Vec<String>,
    /// Assemblies that must be installed on the report server.
    pub assemblies: Vec<String>,
    /// Third-party report items that must be installed on the report server.
    pub custom_items: Vec<String>,
    pub has_code: bool,
    pub has_report_parts: bool,
}

const REPORT_NAMESPACE: &str = "http://schemas.microsoft.com/sqlserver/reporting/";

pub fn parse_report(bytes: &[u8]) -> Result<ReportDefinition> {
    if bytes.len() > MAX_DEFINITION_BYTES {
        return Err(SsrsError::Invalid(say!(
            "errors.definition_too_large",
            "the report definition is too large to read"
        )));
    }
    let text = xml::decode(bytes)?;
    let doc = xml::parse(&text, MAX_DEFINITION_BYTES)?;
    let root = doc.root_element();
    if root.tag_name().name() != "Report" {
        return Err(SsrsError::Invalid(say!(
            "errors.not_a_report",
            "this is not a report definition: its root element is {element}",
            element = root.tag_name().name()
        )));
    }
    let schema = root
        .tag_name()
        .namespace()
        .and_then(|ns| ns.strip_prefix(REPORT_NAMESPACE))
        .and_then(|rest| rest.strip_suffix("/reportdefinition"))
        .unwrap_or_default()
        .to_owned();

    let mut report = ReportDefinition {
        schema,
        description: child_text(root, "Description").filter(|t| !t.trim().is_empty()),
        ..ReportDefinition::default()
    };
    if let Some(list) = child(root, "DataSources") {
        report.data_sources = children(list, "DataSource").map(data_source).collect();
    }
    if let Some(list) = child(root, "DataSets") {
        report.datasets = children(list, "DataSet").map(dataset).collect();
    }
    if let Some(list) = child(root, "ReportParameters") {
        report.parameters = children(list, "ReportParameter").map(parameter).collect();
    }
    report.has_code = child_text(root, "Code").is_some_and(|t| !t.trim().is_empty());
    if let Some(list) = child(root, "CodeModules") {
        report.assemblies = children(list, "CodeModule")
            .map(|n| xml::text(n).trim().to_owned())
            .filter(|t| !t.is_empty())
            .collect();
    }
    for node in root.descendants().filter(Node::is_element) {
        match node.tag_name().name() {
            "Subreport" => push_text(node, "ReportName", &mut report.subreports),
            "Drillthrough" => push_text(node, "ReportName", &mut report.drillthrough),
            "Image" if child_text(node, "Source").is_some_and(|s| s.trim() == "External") => {
                push_text(node, "Value", &mut report.external_images);
            }
            "CustomReportItem" => push_text(node, "Type", &mut report.custom_items),
            "ComponentMetadata" | "ComponentDefinition" => report.has_report_parts = true,
            _ => {}
        }
    }
    Ok(report)
}

fn push_text(node: Node<'_, '_>, name: &str, out: &mut Vec<String>) {
    if let Some(text) = child_text(node, name) {
        let text = text.trim().to_owned();
        if !text.is_empty() && !out.contains(&text) {
            out.push(text);
        }
    }
}

fn name_of(node: Node<'_, '_>) -> String {
    node.attribute("Name").unwrap_or_default().to_owned()
}

fn data_source(node: Node<'_, '_>) -> RdlDataSource {
    let connection = child(node, "ConnectionProperties");
    RdlDataSource {
        name: name_of(node),
        reference: child_text(node, "DataSourceReference")
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty()),
        provider: connection.and_then(|c| child_text(c, "DataProvider")),
        connect_string: connection.and_then(|c| child_text(c, "ConnectString")),
        integrated_security: connection.is_some_and(|c| child_bool(c, "IntegratedSecurity")),
    }
}

fn dataset(node: Node<'_, '_>) -> RdlDataSet {
    let query = child(node, "Query");
    let shared = child(node, "SharedDataSet");
    let parameters = query
        .and_then(|q| child(q, "QueryParameters").or_else(|| child(q, "DataSetParameters")))
        .into_iter()
        .flat_map(|list| {
            list.children()
                .filter(Node::is_element)
                .map(name_of)
                .collect::<Vec<_>>()
        })
        .collect();
    RdlDataSet {
        name: name_of(node),
        data_source: query
            .and_then(|q| {
                child_text(q, "DataSourceName").or_else(|| child_text(q, "DataSourceReference"))
            })
            .map(|t| t.trim().to_owned()),
        command_type: CommandType::parse(query.and_then(|q| child_text(q, "CommandType"))),
        command_text: query
            .and_then(|q| child_text(q, "CommandText"))
            .unwrap_or_default(),
        shared_reference: shared
            .and_then(|s| child_text(s, "SharedDataSetReference"))
            .map(|t| t.trim().to_owned()),
        query_parameters: parameters,
        fields: child(node, "Fields")
            .into_iter()
            .flat_map(|list| {
                children(list, "Field")
                    .filter_map(|f| child_text(f, "DataField"))
                    .collect::<Vec<_>>()
            })
            .collect(),
    }
}

fn parameter(node: Node<'_, '_>) -> RdlParameter {
    let default = child(node, "DefaultValue");
    RdlParameter {
        name: name_of(node),
        data_type: child_text(node, "DataType").unwrap_or_else(|| "String".into()),
        prompt: child_text(node, "Prompt"),
        hidden: child_bool(node, "Hidden"),
        multi_value: child_bool(node, "MultiValue"),
        nullable: child_bool(node, "Nullable"),
        defaults: default
            .and_then(|d| child(d, "Values"))
            .into_iter()
            .flat_map(|v| children(v, "Value").map(xml::text).collect::<Vec<_>>())
            .collect(),
        default_from_query: default.is_some_and(|d| child(d, "DataSetReference").is_some()),
    }
}

/// A shared dataset definition (`.rsd`).
pub fn parse_shared_dataset(bytes: &[u8]) -> Result<RdlDataSet> {
    let text = xml::decode(bytes)?;
    let doc = xml::parse(&text, MAX_DEFINITION_BYTES)?;
    let root = doc.root_element();
    if root.tag_name().name() != "SharedDataSet" {
        return Err(SsrsError::Invalid(say!(
            "errors.not_a_dataset",
            "this is not a shared dataset definition"
        )));
    }
    child(root, "DataSet").map(dataset).ok_or_else(|| {
        SsrsError::Invalid(say!(
            "errors.dataset_empty",
            "the shared dataset has no DataSet element"
        ))
    })
}

/// A data source file: the server's `DataSourceDefinition` or the designer's
/// `RptDataSource`. A password in either is ignored on purpose.
pub fn parse_data_source(bytes: &[u8]) -> Result<DataSourceDefinition> {
    let text = xml::decode(bytes)?;
    let doc = xml::parse(&text, MAX_DEFINITION_BYTES)?;
    let root = doc.root_element();
    match root.tag_name().name() {
        "DataSourceDefinition" => Ok(definition_from_node(root)),
        "RptDataSource" => {
            let connection = child(root, "ConnectionProperties").ok_or_else(|| {
                SsrsError::Invalid(say!(
                    "errors.source_empty",
                    "the data source has no ConnectionProperties"
                ))
            })?;
            let integrated = child_bool(connection, "IntegratedSecurity");
            let prompt = child_text(connection, "Prompt").filter(|t| !t.is_empty());
            Ok(DataSourceDefinition {
                extension: child_text(connection, "Extension").unwrap_or_else(|| "SQL".into()),
                connect_string: child_text(connection, "ConnectString").unwrap_or_default(),
                credentials: if integrated {
                    CredentialRetrieval::Integrated
                } else if prompt.is_some() {
                    CredentialRetrieval::Prompt
                } else {
                    CredentialRetrieval::None
                },
                prompt,
                ..DataSourceDefinition::default()
            })
        }
        other => Err(SsrsError::Invalid(say!(
            "errors.not_a_source",
            "this is not a data source file: its root element is {element}",
            element = other
        ))),
    }
}

/// Reads the element shape both SOAP and `.rds` files use.
pub(crate) fn definition_from_node(node: Node<'_, '_>) -> DataSourceDefinition {
    DataSourceDefinition {
        password_removed: false,
        extension: child_text(node, "Extension").unwrap_or_default(),
        connect_string: child_text(node, "ConnectString").unwrap_or_default(),
        use_original_connect_string: child_bool(node, "UseOriginalConnectString"),
        original_is_expression: child_bool(node, "OriginalConnectStringExpressionBased"),
        credentials: child_text(node, "CredentialRetrieval")
            .and_then(|t| CredentialRetrieval::from_wire(t.trim()))
            .unwrap_or(CredentialRetrieval::None),
        windows_credentials: child_bool(node, "WindowsCredentials"),
        impersonate_user: child_bool(node, "ImpersonateUser"),
        prompt: child_text(node, "Prompt").filter(|t| !t.is_empty()),
        user_name: child_text(node, "UserName").filter(|t| !t.is_empty()),
        enabled: child_text(node, "Enabled").is_none_or(|t| xml::is_true(&t)),
    }
}

/// `.rds` in the server's own shape, which keeps how it signs in. Never has a
/// password.
pub fn write_data_source(definition: &DataSourceDefinition) -> String {
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<DataSourceDefinition xmlns=\"http://schemas.microsoft.com/sqlserver/reporting/2006/03/reportdatasource\">\n",
    );
    let mut line = |name: &str, value: &str| {
        out.push_str("  ");
        out.push_str(&element(name, value));
        out.push('\n');
    };
    let yes_no = |value: bool| if value { "true" } else { "false" };
    line("Extension", &definition.extension);
    line("ConnectString", &definition.connect_string);
    line(
        "UseOriginalConnectString",
        yes_no(definition.use_original_connect_string),
    );
    line(
        "OriginalConnectStringExpressionBased",
        yes_no(definition.original_is_expression),
    );
    line("CredentialRetrieval", definition.credentials.wire_name());
    line("WindowsCredentials", yes_no(definition.windows_credentials));
    line("ImpersonateUser", yes_no(definition.impersonate_user));
    if let Some(prompt) = &definition.prompt {
        line("Prompt", prompt);
    }
    if let Some(user) = &definition.user_name {
        line("UserName", user);
    }
    line("Enabled", yes_no(definition.enabled));
    out.push_str("</DataSourceDefinition>\n");
    out
}

/// Keys that hold something to sign in with, whatever the provider calls them:
/// `Password`, `Jet OLEDB:Database Password`, `Proxy Pwd`, `Client Secret`.
fn is_secret_key(key: &str) -> bool {
    let key: String = key
        .chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect();
    ["password", "pwd", "secret", "accountkey", "accesstoken"]
        .iter()
        .any(|word| key.contains(word))
}

fn is_secret_part(part: &str) -> bool {
    part.split_once('=')
        .is_some_and(|(key, _)| is_secret_key(key))
}

/// Whether the value of a secret starts with a quote that never closes. Then
/// nobody knows where it ends, and everything after it may belong to it.
fn never_closes(part: &str) -> bool {
    let value = part.split_once('=').map_or("", |(_, v)| v.trim_start());
    let close = match value.chars().next() {
        Some(c @ ('"' | '\'')) => c,
        Some('{') => '}',
        _ => return false,
    };
    end_of_quoted(&value[1..], close).is_none()
}

/// A connection string with anything that signs in removed, for display and
/// for files. Report servers keep credentials apart, but people paste them in.
pub fn redact_connect_string(connect: &str) -> (String, bool) {
    if connect.trim_start().starts_with('=') {
        return redact_expression(connect);
    }
    let parts = split_connect_string(connect);
    if !parts.iter().any(|p| is_secret_part(p)) {
        return (connect.to_owned(), false);
    }
    let mut kept = Vec::new();
    for part in parts {
        if !is_secret_part(part) {
            kept.push(part);
        } else if never_closes(part) {
            break;
        }
    }
    (kept.join(";"), true)
}

/// A connection string put together by an expression. What follows a secret
/// key goes, up to the next `;` in a string, even where that is only a
/// parameter: from here nobody can tell.
fn redact_expression(expression: &str) -> (String, bool) {
    // The strings of the expression, one after the other, and where each of
    // their characters is.
    let mut text = String::new();
    let mut places: Vec<(usize, usize)> = Vec::new();
    let mut inside = false;
    let mut chars = expression.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        let mut end = at + c.len_utf8();
        if c == '"' {
            if !inside || chars.peek().is_none_or(|(_, next)| *next != '"') {
                inside = !inside;
                continue;
            }
            chars.next();
            end += 1;
        }
        if inside {
            text.push(c);
            places.extend(std::iter::repeat_n((at, end), c.len_utf8()));
        }
    }
    let parts = split_connect_string(&text);
    if !parts.iter().any(|p| is_secret_part(p)) {
        return (expression.to_owned(), false);
    }
    let mut out = String::new();
    let (mut start, mut copied) = (0, 0);
    for part in parts {
        let end = start + part.len();
        if is_secret_part(part) {
            out.push_str(&expression[copied..places[start].0]);
            match places.get(end).filter(|_| !never_closes(part)) {
                Some((semicolon, _)) => copied = *semicolon,
                None => {
                    out.push('"');
                    return (out, true);
                }
            }
        }
        start = end + 1;
    }
    out.push_str(&expression[copied..]);
    (out, true)
}

/// A definition without the passwords in its connection strings, when it has
/// any. For comparing and hashing, not for writing back.
pub(crate) fn without_typed_passwords(content: &[u8]) -> Option<String> {
    let text = xml::decode(content).ok()?;
    let document = xml::parse(&text, MAX_DEFINITION_BYTES).ok()?;
    let (mut out, mut copied) = (String::new(), 0);
    for node in document
        .descendants()
        .filter(|n| n.tag_name().name() == "ConnectString")
    {
        let (left, removed) = redact_connect_string(&xml::text(node));
        if removed {
            out.push_str(&text[copied..node.range().start]);
            out.push_str(&left);
            copied = node.range().end;
        }
    }
    (copied > 0).then(|| {
        out.push_str(&text[copied..]);
        out
    })
}

/// Splits on `;` outside quoted values. A quote counts only where a value
/// begins, so the one in `Database=O'Brien` hides nothing.
fn split_connect_string(connect: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut value_begins = false;
    let mut at = 0;
    while let Some(c) = connect[at..].chars().next() {
        let next = at + c.len_utf8();
        let close = match c {
            '"' | '\'' => Some(c),
            '{' => Some('}'),
            _ => None,
        };
        if value_begins
            && let Some(close) = close
            && let Some(end) = end_of_quoted(&connect[next..], close)
        {
            at = next + end;
            value_begins = false;
            continue;
        }
        match c {
            ';' => {
                parts.push(&connect[start..at]);
                start = next;
                value_begins = false;
            }
            '=' => value_begins = true,
            c if c.is_whitespace() => {}
            _ => value_begins = false,
        }
        at = next;
    }
    parts.push(&connect[start..]);
    parts
}

/// Just past the closing quote; two of them stand for one inside the value.
/// `None` when it never closes, and then it was no quote.
fn end_of_quoted(text: &str, close: char) -> Option<usize> {
    let mut at = 0;
    loop {
        at += text[at..].find(close)? + close.len_utf8();
        if !text[at..].starts_with(close) {
            return Some(at);
        }
        at += close.len_utf8();
    }
}

/// `(server, database)` out of a connection string, for matching and display.
pub fn connect_target(connect: &str) -> (Option<String>, Option<String>) {
    let mut server = None;
    let mut database = None;
    for part in split_connect_string(connect) {
        let Some((key, value)) = part.split_once('=') else {
            continue;
        };
        let value = value.trim().trim_matches(['"', '\'']).to_owned();
        if value.is_empty() {
            continue;
        }
        match key.trim().to_ascii_lowercase().as_str() {
            "data source" | "server" | "address" | "addr" | "network address" => {
                server = Some(value);
            }
            "initial catalog" | "database" => database = Some(value),
            _ => {}
        }
    }
    (server, database)
}

/// Points a connection string at another server, leaving the rest alone.
/// `None` when it is not on `from`.
pub fn replace_server(connect: &str, from: &str, to: &str) -> Option<String> {
    let plain = |s: &str| {
        let s = s.trim().to_ascii_lowercase();
        s.strip_prefix("tcp:").map(str::to_owned).unwrap_or(s)
    };
    if connect.trim_start().starts_with('=') || plain(&connect_target(connect).0?) != plain(from) {
        return None;
    }
    let parts: Vec<String> = split_connect_string(connect)
        .into_iter()
        .map(|part| match part.split_once('=') {
            Some((key, _))
                if matches!(
                    key.trim().to_ascii_lowercase().as_str(),
                    "data source" | "server" | "address" | "addr" | "network address"
                ) =>
            {
                if to.contains([';', '"', '\'']) {
                    format!("{key}=\"{}\"", to.replace('"', "\"\""))
                } else {
                    format!("{key}={to}")
                }
            }
            _ => part.to_owned(),
        })
        .collect();
    Some(parts.join(";"))
}

#[cfg(test)]
mod tests {

    #[test]
    fn finds_passwords_under_any_name_and_inside_expressions() {
        for (given, left) in [
            ("Data Source=a;Password=hunter2", "Data Source=a"),
            (
                "Provider=x;Jet OLEDB:Database Password=hunter2;Data Source=a",
                "Provider=x;Data Source=a",
            ),
            ("Data Source=a;Proxy Password = hunter2;", "Data Source=a;"),
            ("Data Source=a;Pass Word=hunter2", "Data Source=a"),
            ("Database=O'Brien;PWD=hunter2", "Database=O'Brien"),
            ("Data Source=a;Password='x;hunter2'", "Data Source=a"),
            (
                "Data Source=a;Password=\"x\"\";hunter2\";B=1",
                "Data Source=a;B=1",
            ),
            ("Dsn=a;Pwd={x;hunter2};B=1", "Dsn=a;B=1"),
            ("Data Source=a;Password=\"x;hunter2;B=1", "Data Source=a"),
            (
                "=\"Data Source=\" & Parameters!S.Value & \";Password=hunter2;B=1\"",
                "=\"Data Source=\" & Parameters!S.Value & \";;B=1\"",
            ),
            (
                "=\"Data Source=a;Pass\" & \"word=\" & \"hunter2\"",
                "=\"Data Source=a;\"",
            ),
            (
                "=\"A=1;Password=\"\"x;hunter2\"\";B=\" & Parameters!P.Value",
                "=\"A=1;;B=\" & Parameters!P.Value",
            ),
        ] {
            assert_eq!(
                redact_connect_string(given),
                (left.to_owned(), true),
                "{given}"
            );
        }
        for plain in [
            "Data Source=a;Initial Catalog=Sales;Persist Security Info=False",
            "=\"Data Source=\" & Parameters!Server.Value",
            "Data Source='a;b'",
        ] {
            assert_eq!(redact_connect_string(plain), (plain.to_owned(), false));
        }
    }
    #[test]
    fn servers_can_be_replaced() {
        assert_eq!(
            replace_server("Data Source=TCP:Db1;Initial Catalog=S", "db1", "db2").as_deref(),
            Some("Data Source=db2;Initial Catalog=S")
        );
        assert_eq!(replace_server("Data Source=db10", "db1", "db2"), None);
        assert_eq!(replace_server("=\"Data Source=db1\"", "db1", "db2"), None);
        assert_eq!(
            replace_server("Server=db1", "db1", "x;User ID=sa").as_deref(),
            Some("Server=\"x;User ID=sa\"")
        );
    }

    use super::*;

    fn report(year: &str) -> String {
        format!(
            r#"<?xml version="1.0"?>
<Report xmlns="http://schemas.microsoft.com/sqlserver/reporting/{year}/reportdefinition" xmlns:rd="http://schemas.microsoft.com/SQLServer/reporting/reportdesigner">
  <Description>Daily sales</Description>
  <DataSources>
    <DataSource Name="Shared"><DataSourceReference>/Data Sources/Sales</DataSourceReference></DataSource>
    <DataSource Name="Own"><ConnectionProperties><DataProvider>SQL</DataProvider><ConnectString>Data Source=db1;Initial Catalog=Sales</ConnectString><IntegratedSecurity>true</IntegratedSecurity></ConnectionProperties></DataSource>
  </DataSources>
  <DataSets>
    <DataSet Name="Orders">
      <Query><DataSourceName>Shared</DataSourceName><CommandText><![CDATA[SELECT Id FROM dbo.Orders WHERE Total < 5]]></CommandText>
        <QueryParameters><QueryParameter Name="@from"><Value>=Parameters!From.Value</Value></QueryParameter></QueryParameters></Query>
      <Fields><Field Name="Id"><DataField>Id</DataField><rd:TypeName>System.Int32</rd:TypeName></Field></Fields>
    </DataSet>
    <DataSet Name="Proc"><Query><DataSourceName>Own</DataSourceName><CommandType>StoredProcedure</CommandType><CommandText>dbo.GetTotals</CommandText></Query></DataSet>
    <DataSet Name="Regions"><SharedDataSet><SharedDataSetReference>/Datasets/Regions</SharedDataSetReference></SharedDataSet></DataSet>
  </DataSets>
  <ReportParameters>
    <ReportParameter Name="From"><DataType>DateTime</DataType><DefaultValue><Values><Value>=Today()</Value></Values></DefaultValue><Prompt>From</Prompt></ReportParameter>
    <ReportParameter Name="Region"><DataType>String</DataType><MultiValue>true</MultiValue><Hidden>true</Hidden><DefaultValue><DataSetReference><DataSetName>Regions</DataSetName></DataSetReference></DefaultValue></ReportParameter>
  </ReportParameters>
  <Code>Function A() : End Function</Code>
  <CodeModules><CodeModule>Acme.Util, Version=1.0</CodeModule></CodeModules>
  <Body><ReportItems>
    <Subreport Name="s"><ReportName>/Sales/Detail</ReportName></Subreport>
    <Textbox Name="t"><ActionInfo><Actions><Action><Drillthrough><ReportName>Detail</ReportName></Drillthrough></Action></Actions></ActionInfo></Textbox>
    <Image Name="i"><Source>External</Source><Value>http://intranet/logo.png</Value></Image>
    <CustomReportItem Name="c"><Type>Acme.Barcode</Type></CustomReportItem>
  </ReportItems></Body>
</Report>"#
        )
    }

    #[test]
    fn reads_every_schema_year() {
        for year in ["2003/10", "2005/01", "2008/01", "2010/01", "2016/01"] {
            let r = parse_report(report(year).as_bytes()).unwrap();
            assert_eq!(r.schema, year);
            assert_eq!(r.description.as_deref(), Some("Daily sales"));
            assert_eq!(
                r.data_sources[0].reference.as_deref(),
                Some("/Data Sources/Sales")
            );
            assert!(r.data_sources[1].integrated_security);
            assert_eq!(r.datasets.len(), 3);
            assert!(r.datasets[0].command_text.contains("Total < 5"));
            assert_eq!(r.datasets[0].query_parameters, ["@from"]);
            assert_eq!(r.datasets[0].fields, ["Id"]);
            assert_eq!(r.datasets[1].command_type, CommandType::StoredProcedure);
            assert_eq!(
                r.datasets[2].shared_reference.as_deref(),
                Some("/Datasets/Regions")
            );
            assert_eq!(r.parameters[0].defaults, ["=Today()"]);
            assert!(r.parameters[1].default_from_query && r.parameters[1].hidden);
            assert_eq!(r.subreports, ["/Sales/Detail"]);
            assert_eq!(r.drillthrough, ["Detail"]);
            assert_eq!(r.external_images, ["http://intranet/logo.png"]);
            assert_eq!(r.assemblies, ["Acme.Util, Version=1.0"]);
            assert_eq!(r.custom_items, ["Acme.Barcode"]);
            assert!(r.has_code);
        }
    }

    #[test]
    fn rejects_what_is_not_a_report() {
        assert!(parse_report(b"<html/>").is_err());
        assert!(parse_report(b"not xml").is_err());
        assert!(parse_report(b"").is_err());
    }

    #[test]
    fn shared_dataset() {
        let rsd = r#"<SharedDataSet xmlns="http://schemas.microsoft.com/sqlserver/reporting/2010/01/shareddatasetdefinition"><DataSet Name=""><Query><DataSourceReference>/Data Sources/Sales</DataSourceReference><CommandText>SELECT Name FROM dbo.Region</CommandText></Query><Fields><Field Name="Name"><DataField>Name</DataField></Field></Fields></DataSet></SharedDataSet>"#;
        let d = parse_shared_dataset(rsd.as_bytes()).unwrap();
        assert_eq!(d.data_source.as_deref(), Some("/Data Sources/Sales"));
        assert_eq!(d.command_text, "SELECT Name FROM dbo.Region");
    }

    #[test]
    fn data_source_files_round_trip_without_passwords() {
        let definition = DataSourceDefinition {
            connect_string: "Data Source=a&b;Initial Catalog=x".into(),
            credentials: CredentialRetrieval::Store,
            windows_credentials: true,
            user_name: Some("CORP\\svc".into()),
            ..DataSourceDefinition::default()
        };
        let text = write_data_source(&definition);
        assert!(!text.to_lowercase().contains("password"));
        assert_eq!(parse_data_source(text.as_bytes()).unwrap(), definition);

        let designer = r#"<RptDataSource Name="Sales"><ConnectionProperties><Extension>SQL</Extension><ConnectString>Data Source=.</ConnectString><IntegratedSecurity>true</IntegratedSecurity></ConnectionProperties><DataSourceID>x</DataSourceID></RptDataSource>"#;
        let d = parse_data_source(designer.as_bytes()).unwrap();
        assert_eq!(d.credentials, CredentialRetrieval::Integrated);
        assert_eq!(d.connect_string, "Data Source=.");
    }

    #[test]
    fn connection_string_helpers() {
        let (text, removed) = redact_connect_string("Server=a;Database=b;Uid=u;Pwd=\"p;q\"");
        assert!(removed);
        assert_eq!(text, "Server=a;Database=b;Uid=u");
        assert!(!redact_connect_string("Data Source=a").1);
        assert_eq!(
            connect_target("Data Source=tcp:a,1433; Initial Catalog='b c'"),
            (Some("tcp:a,1433".into()), Some("b c".into()))
        );
    }
}
