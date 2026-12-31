//! XML for Analysis over HTTP, as [MS-SSAS] describes it: the requests this
//! driver sends and a reader that turns a response into rows as it arrives.
//!
//! Results are always asked for in tabular form, so a DAX query, a metadata
//! rowset and an MDX query (flattened by the server) read the same way: a
//! `root` element holding an inline schema and `row` elements. A response
//! may carry several, and errors may follow rows already sent.

use std::pin::Pin;
use std::task::{Context, Poll};

use quick_xml::escape::resolve_predefined_entity;
use quick_xml::events::{BytesStart, Event};
use quick_xml::reader::Reader;
use sqlly_core::{CellValue, ResultColumn, StudioError, StudioResult};
use tokio::io::AsyncBufRead;
use tokio_util::sync::CancellationToken;

use super::sink::{MAX_COLUMNS, Sink, column_label, too_many_columns};

pub(super) const EXECUTE_ACTION: &str = "urn:schemas-microsoft-com:xml-analysis:Execute";
pub(super) const DISCOVER_ACTION: &str = "urn:schemas-microsoft-com:xml-analysis:Discover";
const NAMESPACE: &str = "urn:schemas-microsoft-com:xml-analysis";
const SOAP: &str = "http://schemas.xmlsoap.org/soap/envelope/";

/// The most one row may hold, which also bounds a single value, tag or
/// message: far above what a model returns, far below what a reply with no
/// end would take.
const MAX_ROW_BYTES: usize = 64 * 1024 * 1024;
/// The most the names of a result's columns may take together.
const MAX_NAME_BYTES: usize = 4 * 1024 * 1024;
/// Elements inside elements. A rowset nested in a cell sits a dozen deep.
const MAX_DEPTH: usize = 256;
/// Messages kept from one reply, and characters of each.
const MAX_NOTICES: usize = 100;
const MAX_NOTICE_CHARS: usize = 10_000;
/// Attributes looked at on one element.
const MAX_ATTRIBUTES: usize = 256;

/// Where a request stands in a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Session<'a> {
    None,
    Begin,
    In(&'a str),
    End(&'a str),
}

/// `text` for XML content or a quoted attribute. Characters XML 1.0 cannot
/// carry at all become spaces.
pub(super) fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\r' => out.push_str("&#13;"),
            '\t' | '\n' => out.push(c),
            c if (c as u32) < 0x20 || matches!(c, '\u{fffe}' | '\u{ffff}') => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

fn elements(pairs: &[(&str, String)]) -> String {
    pairs
        .iter()
        .map(|(name, value)| format!("<{name}>{}</{name}>", escape(value)))
        .collect()
}

fn envelope(session: Session<'_>, body: &str) -> String {
    let header = match session {
        Session::None => String::new(),
        Session::Begin => format!(
            r#"<BeginSession soap:mustUnderstand="1" xmlns:soap="{SOAP}" xmlns="{NAMESPACE}"/>"#
        ),
        Session::In(id) => format!(
            r#"<Session soap:mustUnderstand="1" SessionId="{}" xmlns:soap="{SOAP}" xmlns="{NAMESPACE}"/>"#,
            escape(id)
        ),
        Session::End(id) => format!(
            r#"<EndSession soap:mustUnderstand="1" SessionId="{}" xmlns:soap="{SOAP}" xmlns="{NAMESPACE}"/>"#,
            escape(id)
        ),
    };
    format!(r#"<Envelope xmlns="{SOAP}"><Header>{header}</Header><Body>{body}</Body></Envelope>"#)
}

/// Run `statement`. `properties` go into the request's property list.
pub(super) fn execute(
    statement: &str,
    properties: &[(&str, String)],
    session: Session<'_>,
) -> String {
    envelope(
        session,
        &format!(
            r#"<Execute xmlns="{NAMESPACE}"><Command><Statement>{}</Statement></Command><Properties><PropertyList>{}</PropertyList></Properties></Execute>"#,
            escape(statement),
            elements(properties)
        ),
    )
}

/// Read a schema rowset.
pub(super) fn discover(
    request_type: &str,
    restrictions: &[(&str, String)],
    properties: &[(&str, String)],
) -> String {
    envelope(
        Session::None,
        &format!(
            r#"<Discover xmlns="{NAMESPACE}"><RequestType>{}</RequestType><Restrictions><RestrictionList>{}</RestrictionList></Restrictions><Properties><PropertyList>{}</PropertyList></Properties></Discover>"#,
            escape(request_type),
            elements(restrictions),
            elements(properties)
        ),
    )
}

/// Cancel whatever the session is running.
pub(super) fn cancel(session_id: &str) -> String {
    envelope(
        Session::None,
        &format!(
            r#"<Execute xmlns="{NAMESPACE}"><Command><Cancel xmlns="http://schemas.microsoft.com/analysisservices/2003/engine"><SessionID>{}</SessionID></Cancel></Command><Properties/></Execute>"#,
            escape(session_id)
        ),
    )
}

/// What a response said besides its rows.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Reply {
    pub session_id: Option<String>,
    pub rows: u64,
    pub result_sets: usize,
    /// The reader of the rows went away before the end.
    pub abandoned: bool,
    /// The server marked the result as failed.
    failed: bool,
    /// A result (`root`) arrived where XML for Analysis puts one.
    answered: bool,
}

struct Column {
    /// The element name, with characters XML cannot use as `_xHHHH_`.
    element: String,
    kind: String,
}

/// A cell being read.
struct Cell {
    column: Option<usize>,
    kind: Option<String>,
    null: bool,
    text: String,
    /// Element depth, to know when it ends.
    depth: usize,
}

#[derive(Default)]
struct Root {
    columns: Vec<Column>,
    labels: Vec<ResultColumn>,
    started: bool,
    /// Inside the type that describes a row.
    in_row_type: bool,
    row: Option<Vec<CellValue>>,
    /// Text in the row being read.
    row_bytes: usize,
    /// Length of the column names so far.
    name_bytes: usize,
    /// The column after the last cell read, where the next one usually is.
    next: usize,
}

/// An `Error` or `Warning` element, or a SOAP fault.
struct Notice {
    error: bool,
    text: String,
    line: String,
    column: String,
}

impl Notice {
    fn sentence(&self) -> String {
        if self.line.is_empty() {
            self.text.clone()
        } else if self.column.is_empty() {
            format!("{} (line {})", self.text, self.line)
        } else {
            format!("{} (line {}, column {})", self.text, self.line, self.column)
        }
    }
}

fn attribute(tag: &BytesStart<'_>, name: &str) -> Option<String> {
    // Without its duplicate check, which takes the square of their number.
    let mut attributes = tag.attributes();
    attributes.with_checks(false);
    attributes.flatten().take(MAX_ATTRIBUTES).find_map(|a| {
        let key: &str = a.key.as_ref();
        (key == name || key.rsplit_once(':').is_some_and(|(_, local)| local == name))
            .then(|| {
                a.normalized_value(quick_xml::XmlVersion::Implicit1_0)
                    .map(|v| v.into_owned())
                    .ok()
            })
            .flatten()
    })
}

fn local(tag: &BytesStart<'_>) -> String {
    tag.local_name().as_ref().to_string()
}

fn unreadable(detail: impl std::fmt::Display) -> StudioError {
    StudioError::QueryExecution(format!(
        "the server's reply is not a valid XML for Analysis response: {detail}"
    ))
}

fn not_xmla() -> StudioError {
    StudioError::QueryExecution(
        "the reply is not an Analysis Services response. Check that the address ends in msmdpump.dll and that no sign-in page or proxy answers in its place"
            .to_string(),
    )
}

fn row_too_large() -> StudioError {
    StudioError::QueryExecution(format!(
        "a row or message in the reply is larger than {} MB, the most SQLLY reads in one piece",
        MAX_ROW_BYTES / (1024 * 1024)
    ))
}

/// Whether a `root` under `path` is a result: `Envelope/Body/…Response/return`,
/// or a list of results inside it.
fn holds_a_result(path: &[String]) -> bool {
    matches!(path, [envelope, body, response, returned, ..]
        if envelope == "Envelope"
            && body == "Body"
            && response.ends_with("Response")
            && returned == "return")
}

/// Fails once more than [`MAX_ROW_BYTES`] were read since [`Self::rewind`]:
/// the XML reader gathers a whole tag or text before it hands it over.
struct Bounded<R> {
    inner: R,
    read: usize,
}

impl<R> Bounded<R> {
    fn rewind(&mut self) {
        self.read = 0;
    }
}

impl<R: AsyncBufRead + Unpin> tokio::io::AsyncRead for Bounded<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        out: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = out.filled().len();
        let polled = Pin::new(&mut self.inner).poll_read(cx, out);
        self.read += out.filled().len() - before;
        polled
    }
}

impl<R: AsyncBufRead + Unpin> AsyncBufRead for Bounded<R> {
    fn poll_fill_buf(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<&[u8]>> {
        let this = self.get_mut();
        if this.read > MAX_ROW_BYTES {
            return Poll::Ready(Err(std::io::ErrorKind::FileTooLarge.into()));
        }
        Pin::new(&mut this.inner).poll_fill_buf(cx)
    }

    fn consume(self: Pin<&mut Self>, amount: usize) {
        let this = self.get_mut();
        this.read += amount;
        Pin::new(&mut this.inner).consume(amount);
    }
}

/// Read a whole response, sending rows to `sink` as they are complete.
pub(super) async fn read_response<R: AsyncBufRead + Unpin>(
    body: R,
    sink: &mut Sink<'_, '_>,
    cancel: &CancellationToken,
) -> StudioResult<Reply> {
    let mut reader = Reader::from_reader(Bounded {
        inner: body,
        read: 0,
    });
    let mut buffer = Vec::new();
    let mut reply = Reply::default();
    let mut path: Vec<String> = Vec::new();
    let mut root: Option<Root> = None;
    let mut cell: Option<Cell> = None;
    let mut notices: Vec<Notice> = Vec::new();
    let mut fault = String::new();
    loop {
        buffer.clear();
        reader.get_mut().rewind();
        let in_envelope = path.first().is_some_and(|name| name == "Envelope");
        let event = sink
            .wait(cancel, reader.read_event_into_async(&mut buffer))
            .await?
            .map_err(|error| match error {
                quick_xml::Error::Io(io) if io.kind() == std::io::ErrorKind::FileTooLarge => {
                    row_too_large()
                }
                quick_xml::Error::Io(io) => unreadable(io),
                _ if !in_envelope => not_xmla(),
                error => unreadable(error),
            })?;
        // It may have arrived in one piece.
        if reader.get_ref().read > MAX_ROW_BYTES {
            return Err(row_too_large());
        }
        if let Event::Start(ref tag) | Event::Empty(ref tag) = event {
            if path.is_empty() && local(tag) != "Envelope" {
                return Err(not_xmla());
            }
            if path.len() >= MAX_DEPTH {
                return Err(unreadable("its elements are nested too deep"));
            }
        }
        match event {
            Event::Start(ref tag) => {
                let name = local(tag);
                open(
                    tag,
                    &name,
                    &path,
                    &mut root,
                    &mut cell,
                    &mut notices,
                    &mut reply,
                    sink,
                )
                .await?;
                path.push(name);
            }
            Event::Empty(ref tag) => {
                let name = local(tag);
                open(
                    tag,
                    &name,
                    &path,
                    &mut root,
                    &mut cell,
                    &mut notices,
                    &mut reply,
                    sink,
                )
                .await?;
                path.push(name);
                if !close(&mut path, &mut root, &mut cell, &mut reply, sink).await? {
                    return Ok(reply);
                }
            }
            Event::End(_) => {
                if !close(&mut path, &mut root, &mut cell, &mut reply, sink).await? {
                    return Ok(reply);
                }
            }
            Event::Text(ref t) => {
                let text = t.xml10_content();
                take_text(&text, &path, &mut root, &mut cell, &mut notices, &mut fault)?;
            }
            Event::CData(ref t) => {
                let text = t.xml10_content();
                take_text(&text, &path, &mut root, &mut cell, &mut notices, &mut fault)?;
            }
            Event::GeneralRef(ref r) => {
                let text = match r.resolve_char_ref().map_err(unreadable)? {
                    Some(c) => c.to_string(),
                    None => {
                        let name = r.xml10_content();
                        resolve_predefined_entity(&name)
                            .ok_or_else(|| unreadable(format!("unknown entity &{name};")))?
                            .to_string()
                    }
                };
                take_text(&text, &path, &mut root, &mut cell, &mut notices, &mut fault)?;
            }
            // A document type could only define entities, which are never
            // expanded here.
            Event::DocType(_) => return Err(not_xmla()),
            Event::Eof => break,
            _ => {}
        }
    }
    if !path.is_empty() {
        return Err(StudioError::QueryExecution(
            "the server's reply ended before it was complete".to_string(),
        ));
    }
    let mut errors: Vec<String> = Vec::new();
    for notice in &notices {
        let text = notice.sentence();
        if notice.error {
            if !errors.contains(&text) {
                errors.push(text);
            }
        } else {
            sink.message(text)?;
        }
    }
    let fault = fault.trim();
    if errors.is_empty() && !fault.is_empty() {
        errors.push(fault.to_string());
    }
    if errors.is_empty() && reply.failed {
        errors.push("the server reported a failure without saying why".to_string());
    }
    if errors.is_empty() && !reply.answered {
        return Err(not_xmla());
    }
    if errors.is_empty() {
        return Ok(reply);
    }
    if reply.rows > 0 {
        sink.message(
            "The server reported an error after sending some rows, so the result is incomplete."
                .to_string(),
        )?;
    }
    Err(StudioError::QueryExecution(errors.join("\n")))
}

#[allow(clippy::too_many_arguments)]
async fn open(
    tag: &BytesStart<'_>,
    name: &str,
    path: &[String],
    root: &mut Option<Root>,
    cell: &mut Option<Cell>,
    notices: &mut Vec<Notice>,
    reply: &mut Reply,
    sink: &mut Sink<'_, '_>,
) -> StudioResult<()> {
    let parent = path.last().map(String::as_str);
    if let Some(cell) = cell {
        // A rowset inside a cell: keep it as the XML it is.
        cell.text.push_str(&format!("<{name}>"));
        return count(root, name.len() + 2);
    }
    match name {
        "Session" if parent == Some("Header") => {
            reply.session_id = attribute(tag, "SessionId");
            return Ok(());
        }
        "Exception" => {
            reply.failed = true;
            return Ok(());
        }
        "Error" | "Warning" if matches!(parent, Some("Messages" | "detail")) => {
            if notices.len() >= MAX_NOTICES {
                reply.failed |= name == "Error";
                return Ok(());
            }
            let text = attribute(tag, "Description").unwrap_or_else(|| {
                format!(
                    "the server reported error {}",
                    attribute(tag, "ErrorCode").unwrap_or_default()
                )
            });
            notices.push(Notice {
                error: name == "Error",
                text: text.chars().take(MAX_NOTICE_CHARS).collect(),
                line: String::new(),
                column: String::new(),
            });
            return Ok(());
        }
        "root" if root.is_none() && holds_a_result(path) => {
            reply.answered = true;
            if attribute(tag, "xmlns").is_some_and(|ns| ns.ends_with(":mddataset")) {
                return Err(StudioError::QueryExecution(
                    "the server answered with a multidimensional dataset although a table was asked for"
                        .to_string(),
                ));
            }
            *root = Some(Root::default());
            return Ok(());
        }
        _ => {}
    }
    let Some(root) = root else { return Ok(()) };
    // `<complexType name="row"><sequence><element …>`: the row's columns. A
    // nested rowset's own columns sit deeper and are not the row's.
    if name == "complexType" && parent == Some("schema") {
        root.in_row_type = attribute(tag, "name").as_deref() == Some("row");
        return Ok(());
    }
    let depth = path.len();
    if name == "element"
        && root.in_row_type
        && depth >= 3
        && path[depth - 1] == "sequence"
        && path[depth - 2] == "complexType"
        && path[depth - 3] == "schema"
    {
        let Some(element) = attribute(tag, "name") else {
            return Ok(());
        };
        let label = attribute(tag, "field").unwrap_or_else(|| decode_name(&element));
        let kind = attribute(tag, "type").map_or_else(String::new, |t| local_type(&t));
        root.name_bytes += element.len() + label.len() + kind.len();
        if root.columns.len() >= MAX_COLUMNS || root.name_bytes > MAX_NAME_BYTES {
            return Err(too_many_columns());
        }
        root.labels.push(ResultColumn {
            name: column_label(&label),
            data_type: type_label(&kind).to_string(),
            nullable: attribute(tag, "minOccurs").as_deref() == Some("0"),
        });
        root.columns.push(Column { element, kind });
        return Ok(());
    }
    if name == "row" && parent == Some("root") {
        start(root, reply, sink).await?;
        root.row = Some(vec![CellValue::Null; root.columns.len()]);
        root.row_bytes = 0;
        root.next = 0;
        return Ok(());
    }
    if parent == Some("row") && root.row.is_some() {
        // Cells come in the order of the columns, with blanks left out.
        let column = (root.next..root.columns.len())
            .chain(0..root.next)
            .find(|&at| root.columns[at].element == name);
        root.next = column.map_or(root.next, |at| at + 1);
        *cell = Some(Cell {
            column,
            kind: attribute(tag, "type").map(|t| local_type(&t)),
            null: attribute(tag, "nil").is_some_and(|v| v == "true" || v == "1"),
            text: String::new(),
            depth: path.len(),
        });
    }
    Ok(())
}

/// Add `more` bytes to the row being read.
fn count(root: &mut Option<Root>, more: usize) -> StudioResult<()> {
    let Some(root) = root else { return Ok(()) };
    root.row_bytes += more;
    if root.row_bytes > MAX_ROW_BYTES {
        return Err(row_too_large());
    }
    Ok(())
}

/// Announce the result set once its columns are known.
async fn start(root: &mut Root, reply: &mut Reply, sink: &mut Sink<'_, '_>) -> StudioResult<()> {
    if root.started {
        return Ok(());
    }
    root.started = true;
    if root.columns.is_empty() {
        return Err(unreadable(
            "rows arrived without a description of their columns",
        ));
    }
    reply.result_sets += 1;
    sink.begin(std::mem::take(&mut root.labels)).await
}

/// End the innermost element. `false` when the rows' reader went away.
async fn close(
    path: &mut Vec<String>,
    root: &mut Option<Root>,
    cell: &mut Option<Cell>,
    reply: &mut Reply,
    sink: &mut Sink<'_, '_>,
) -> StudioResult<bool> {
    let name = path.pop().unwrap_or_default();
    if let Some(open) = cell {
        if open.depth < path.len() {
            open.text.push_str(&format!("</{name}>"));
            count(root, name.len() + 3)?;
            return Ok(true);
        }
        if let Some(done) = cell.take()
            && let Some(root) = root
            && let Some(at) = done.column
            && let Some(slot) = root.row.as_mut().and_then(|row| row.get_mut(at))
        {
            let kind = done.kind.as_deref().unwrap_or(&root.columns[at].kind);
            *slot = if done.null {
                CellValue::Null
            } else {
                value(kind, done.text)
            };
        }
        return Ok(true);
    }
    match name.as_str() {
        "row" => {
            if let Some(row) = root.as_mut().and_then(|r| r.row.take()) {
                reply.rows += 1;
                if !sink.push(row).await? {
                    reply.abandoned = true;
                    return Ok(false);
                }
            }
        }
        // The result has columns even when no row follows.
        "schema" => {
            if let Some(root) = root
                && !root.columns.is_empty()
            {
                start(root, reply, sink).await?;
            }
        }
        "root" => *root = None,
        _ => {}
    }
    Ok(true)
}

fn take_text(
    text: &str,
    path: &[String],
    root: &mut Option<Root>,
    cell: &mut Option<Cell>,
    notices: &mut [Notice],
    fault: &mut String,
) -> StudioResult<()> {
    if let Some(cell) = cell {
        cell.text.push_str(text);
        return count(root, text.len());
    }
    // A place in the query is a number, and a fault a sentence or a few.
    let add = |to: &mut String, text: &str, most: usize| {
        let room = most.saturating_sub(to.chars().count());
        to.extend(text.chars().take(room));
    };
    let mut up = path.iter().rev().map(String::as_str);
    match (up.next(), up.next()) {
        (Some("faultstring"), _) => add(fault, text, MAX_NOTICE_CHARS),
        (Some("Line"), Some("Start")) => {
            if let Some(notice) = notices.last_mut() {
                add(&mut notice.line, text.trim(), 20);
            }
        }
        (Some("Column"), Some("Start")) => {
            if let Some(notice) = notices.last_mut() {
                add(&mut notice.column, text.trim(), 20);
            }
        }
        _ => {}
    }
    Ok(())
}

fn local_type(name: &str) -> String {
    name.rsplit_once(':')
        .map_or(name, |(_, local)| local)
        .to_string()
}

fn type_label(kind: &str) -> &str {
    match kind {
        "" => "variant",
        "long" | "int" | "integer" | "short" | "byte" | "unsignedByte" | "unsignedShort"
        | "unsignedInt" | "unsignedLong" => "int64",
        "float" | "double" => "double",
        "base64Binary" => "binary",
        other => other,
    }
}

/// A cell's value from its text and XML Schema type.
fn value(kind: &str, text: String) -> CellValue {
    let trimmed = text.trim();
    match type_label(kind) {
        "int64" => trimmed
            .parse()
            .map_or_else(|_| CellValue::String(trimmed.to_string()), CellValue::I64),
        "double" => match trimmed {
            "INF" => CellValue::F64(f64::INFINITY),
            "-INF" => CellValue::F64(f64::NEG_INFINITY),
            _ => trimmed
                .parse()
                .map_or_else(|_| CellValue::String(trimmed.to_string()), CellValue::F64),
        },
        "boolean" => match trimmed {
            "true" | "1" => CellValue::Bool(true),
            "false" | "0" => CellValue::Bool(false),
            _ => CellValue::String(text),
        },
        "dateTime" => CellValue::String(trimmed.replacen('T', " ", 1)),
        "binary" => {
            use base64::Engine as _;
            let packed: String = text.split_whitespace().collect();
            base64::engine::general_purpose::STANDARD
                .decode(packed)
                .map_or_else(|_| CellValue::String(text), CellValue::Bytes)
        }
        _ => CellValue::String(text),
    }
}

/// Undo the `_xHHHH_` escapes in an element name.
fn decode_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut rest = name;
    while let Some(at) = rest.find("_x") {
        out.push_str(&rest[..at]);
        let code = rest
            .get(at + 2..at + 6)
            .filter(|_| rest.as_bytes().get(at + 6) == Some(&b'_'))
            .and_then(|hex| u32::from_str_radix(hex, 16).ok())
            .and_then(char::from_u32);
        match code {
            Some(c) => {
                out.push(c);
                rest = &rest[at + 7..];
            }
            None => {
                out.push_str("_x");
                rest = &rest[at + 2..];
            }
        }
    }
    out.push_str(rest);
    out
}
