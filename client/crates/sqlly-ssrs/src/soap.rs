//! `ReportService2010.asmx`: the API every native-mode server since 2008 R2
//! has, Power BI Report Server included.
//!
//! .NET reads message elements in schema order and drops the ones out of
//! order without a word, so every element below is written in WSDL order.

use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use bytes::Bytes;
use chrono::{DateTime, NaiveDateTime, Utc};
use hyper::{Method, StatusCode};
use roxmltree::Node;
use url::Url;

use crate::error::{Result, SsrsError};
use crate::http::{Request, Response, Transport, redirect_target};
use crate::model::{
    CatalogItem, CredentialRetrieval, DataSetReference, DataSourceBinding, DataSourceDefinition,
    ItemDataSource, ItemKind, ItemPolicies, NameValue, ParameterSetting, Policy, SharedSchedule,
    Subscription, is_secret_setting,
};
use crate::rdl::definition_from_node;
use crate::say;
use crate::secret::Secret;
use crate::xml::{
    MAX_RESPONSE_BYTES, child, child_bool, child_text, children, decode, element, inner_xml_plain,
    is_true, parse, text,
};

pub const NAMESPACE: &str =
    "http://schemas.microsoft.com/sqlserver/reporting/2010/03/01/ReportServer";

#[derive(Debug, Clone, Default)]
struct Banner {
    number: String,
    version: String,
    edition: String,
}

#[derive(Debug)]
pub struct SoapClient {
    transport: Arc<Transport>,
    endpoint: Url,
    banner: Mutex<Banner>,
}

impl SoapClient {
    /// `service` is the web service address, such as `https://host/ReportServer`.
    pub fn new(transport: Arc<Transport>, service: &Url) -> Result<Self> {
        let endpoint = Url::parse(&format!(
            "{}/ReportService2010.asmx",
            service.as_str().trim_end_matches('/')
        ))
        .map_err(|e| SsrsError::Invalid(e.to_string().into()))?;
        Ok(Self {
            transport,
            endpoint,
            banner: Mutex::default(),
        })
    }

    /// Calls an operation and hands its response element to `read`.
    async fn call<T>(
        &self,
        operation: &str,
        path: &str,
        arguments: &str,
        read: impl FnOnce(Node<'_, '_>) -> Result<T>,
    ) -> Result<T> {
        let envelope = format!(
            r#"<?xml version="1.0" encoding="utf-8"?><soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><soap:Body><{operation} xmlns="{NAMESPACE}">{arguments}</{operation}></soap:Body></soap:Envelope>"#
        );
        let mut request = Request::new(Method::POST, self.endpoint.clone())
            .header("soapaction", format!("\"{NAMESPACE}/{operation}\""))
            .body("text/xml; charset=utf-8", Bytes::from(envelope));
        if matches!(operation, "CreateCatalogItem" | "GetItemDefinition") {
            request.timeout = crate::http::TRANSFER_TIMEOUT;
        }
        let response = self.transport.send(request).await?;
        let body = readable_body(&response)?;
        let document = parse(&body, MAX_RESPONSE_BYTES).map_err(|_| not_soap(&response))?;
        let envelope = document.root_element();
        let body = child(envelope, "Body").ok_or_else(|| not_soap(&response))?;
        if let Some(fault) = child(body, "Fault") {
            return Err(fault_error(fault, path));
        }
        if let Some(header) = child(envelope, "Header").and_then(|h| child(h, "ServerInfoHeader")) {
            *self.banner.lock().unwrap_or_else(|e| e.into_inner()) = Banner {
                number: child_text(header, "ReportServerVersionNumber").unwrap_or_default(),
                version: child_text(header, "ReportServerVersion").unwrap_or_default(),
                edition: child_text(header, "ReportServerEdition").unwrap_or_default(),
            };
        }
        let answer = child(body, &format!("{operation}Response"))
            .ok_or_else(|| SsrsError::Protocol(format!("no answer to {operation}")))?;
        read(answer)
    }

    /// `(product, version, edition)`, from a harmless call.
    pub async fn identify(&self) -> Result<(String, String, String)> {
        self.call("GetItemType", "/", &element("ItemPath", "/"), |_| Ok(()))
            .await?;
        let banner = self
            .banner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let product = if banner.version.contains("Power BI") {
            "Power BI Report Server"
        } else {
            "SQL Server Reporting Services"
        };
        Ok((product.to_owned(), banner.number, banner.edition))
    }

    pub async fn list(&self) -> Result<Vec<CatalogItem>> {
        self.list_under("/", true).await
    }

    /// Direct children of a folder.
    pub async fn children(&self, folder: &str) -> Result<Vec<CatalogItem>> {
        self.list_under(folder, false).await
    }

    async fn list_under(&self, folder: &str, recursive: bool) -> Result<Vec<CatalogItem>> {
        let arguments = format!(
            "{}<Recursive>{recursive}</Recursive>",
            element("ItemPath", folder)
        );
        self.call("ListChildren", folder, &arguments, |answer| {
            Ok(child(answer, "CatalogItems")
                .into_iter()
                .flat_map(|list| children(list, "CatalogItem"))
                .filter_map(read_item)
                .collect())
        })
        .await
    }

    pub async fn properties(&self, path: &str, names: &[&str]) -> Result<Vec<NameValue>> {
        let wanted: String = names
            .iter()
            .map(|n| format!("<Property>{}</Property>", element("Name", n)))
            .collect();
        let arguments = format!(
            "{}<Properties>{wanted}</Properties>",
            element("ItemPath", path)
        );
        self.call("GetProperties", path, &arguments, |answer| {
            Ok(child(answer, "Values")
                .into_iter()
                .flat_map(|list| children(list, "Property"))
                .map(|p| NameValue {
                    name: child_text(p, "Name").unwrap_or_default(),
                    value: child_text(p, "Value"),
                })
                .collect())
        })
        .await
    }

    pub async fn definition(&self, path: &str) -> Result<Bytes> {
        self.call(
            "GetItemDefinition",
            path,
            &element("ItemPath", path),
            |answer| {
                let encoded: String = child_text(answer, "Definition")
                    .unwrap_or_default()
                    .split_whitespace()
                    .collect();
                BASE64.decode(encoded).map(Bytes::from).map_err(|_| {
                    SsrsError::Protocol(format!("the definition of {path} is damaged"))
                })
            },
        )
        .await
    }

    pub async fn data_source(&self, path: &str) -> Result<DataSourceDefinition> {
        self.call(
            "GetDataSourceContents",
            path,
            &element("DataSource", path),
            |answer| {
                child(answer, "Definition")
                    .map(definition_from_node)
                    .ok_or_else(|| SsrsError::Protocol(format!("{path} has no definition")))
            },
        )
        .await
    }

    pub async fn item_data_sources(&self, path: &str) -> Result<Vec<ItemDataSource>> {
        self.call(
            "GetItemDataSources",
            path,
            &element("ItemPath", path),
            |answer| {
                Ok(child(answer, "DataSources")
                    .into_iter()
                    .flat_map(|list| children(list, "DataSource"))
                    .map(|source| ItemDataSource {
                        name: child_text(source, "Name").unwrap_or_default(),
                        binding: read_binding(source),
                    })
                    .collect())
            },
        )
        .await
    }

    pub async fn dataset_references(&self, path: &str) -> Result<Vec<DataSetReference>> {
        let arguments = format!(
            "{}{}",
            element("ItemPath", path),
            element("ReferenceItemType", "DataSet")
        );
        self.call("GetItemReferences", path, &arguments, |answer| {
            Ok(child(answer, "ItemReferences")
                .into_iter()
                .flat_map(|list| children(list, "ItemReferenceData"))
                .map(|r| DataSetReference {
                    name: child_text(r, "Name").unwrap_or_default(),
                    path: child_text(r, "Reference").filter(|p| p.starts_with('/')),
                })
                .collect())
        })
        .await
    }

    pub async fn parameters(&self, path: &str) -> Result<Vec<ParameterSetting>> {
        let arguments = format!(
            "{}<ForRendering>false</ForRendering>",
            element("ItemPath", path)
        );
        self.call("GetItemParameters", path, &arguments, |answer| {
            Ok(child(answer, "Parameters")
                .into_iter()
                .flat_map(|list| children(list, "ItemParameter"))
                .map(read_parameter)
                .collect())
        })
        .await
    }

    pub async fn link(&self, path: &str) -> Result<Option<String>> {
        self.call("GetItemLink", path, &element("ItemPath", path), |answer| {
            Ok(child_text(answer, "Link").filter(|l| !l.is_empty()))
        })
        .await
    }

    pub async fn policies(&self, path: &str) -> Result<ItemPolicies> {
        self.call("GetPolicies", path, &element("ItemPath", path), |answer| {
            let mut policies: Vec<Policy> = child(answer, "Policies")
                .into_iter()
                .flat_map(|list| children(list, "Policy"))
                .map(|p| Policy {
                    account: child_text(p, "GroupUserName").unwrap_or_default(),
                    roles: child(p, "Roles")
                        .into_iter()
                        .flat_map(|r| children(r, "Role"))
                        .filter_map(|r| child_text(r, "Name"))
                        .collect(),
                })
                .collect();
            policies.sort();
            Ok(ItemPolicies {
                inherited: child_bool(answer, "InheritParent"),
                policies,
            })
        })
        .await
    }

    pub async fn schedules(&self) -> Result<Vec<SharedSchedule>> {
        self.call("ListSchedules", "/", "", |answer| {
            Ok(child(answer, "Schedules")
                .into_iter()
                .flat_map(|list| children(list, "Schedule"))
                .map(|s| SharedSchedule {
                    id: child_text(s, "ScheduleID").unwrap_or_default(),
                    name: child_text(s, "Name").unwrap_or_default(),
                    definition_xml: child(s, "Definition")
                        .map(inner_xml_plain)
                        .unwrap_or_default(),
                    description: child_text(s, "Description").filter(|d| !d.is_empty()),
                    next_run: child_date(s, "NextRunTime"),
                    paused: child_text(s, "ScheduleStateName")
                        .is_some_and(|state| state.eq_ignore_ascii_case("Paused")),
                })
                .collect())
        })
        .await
    }

    /// Subscriptions of one report, with the schedule each one follows. Not
    /// knowing the shared schedules only matters to one that uses them.
    pub async fn subscriptions(
        &self,
        path: &str,
        schedules: Result<Vec<SharedSchedule>>,
    ) -> Result<Vec<Subscription>> {
        let mut list: Vec<Subscription> = self
            .call(
                "ListSubscriptions",
                path,
                &element("ItemPathOrSiteURL", path),
                |answer| {
                    Ok(child(answer, "SubscriptionItems")
                        .into_iter()
                        .flat_map(|list| children(list, "Subscription"))
                        .map(|s| read_subscription(s, path))
                        .collect())
                },
            )
            .await?;
        for subscription in list.iter_mut().filter(|s| !s.data_driven) {
            let id = element("SubscriptionID", &subscription.id);
            let details = self
                .call("GetSubscriptionProperties", path, &id, |answer| {
                    let (extension, settings) = read_extension(child(answer, "ExtensionSettings"));
                    Ok((
                        extension,
                        settings,
                        child_text(answer, "MatchData").unwrap_or_default(),
                        child(answer, "Parameters")
                            .map(read_values)
                            .unwrap_or_default(),
                    ))
                })
                .await;
            // Deleted since the list was read.
            let (extension, settings, match_data, parameters) = match details {
                Err(e) if e.is_not_found() => continue,
                other => other?,
            };
            subscription.delivery_extension = extension;
            subscription.delivery_settings = settings;
            subscription.parameters = parameters;
            let id = match_data.trim();
            if !id.is_empty() && !id.starts_with('<') {
                let known = schedules.as_ref().map_err(Clone::clone)?;
                if let Some(schedule) = known.iter().find(|s| s.id.eq_ignore_ascii_case(id)) {
                    subscription.shared_schedule = Some(schedule.name.clone());
                    subscription.active &= !schedule.paused;
                }
            }
            subscription.match_data = match_data;
        }
        Ok(list)
    }

    // Writes.

    pub async fn create_folder(&self, item: &CatalogItem) -> Result<()> {
        let arguments = format!(
            "{}{}{}",
            element("Folder", item.name()),
            element("Parent", item.parent()),
            properties(item)
        );
        self.call("CreateFolder", &item.path, &arguments, |_| Ok(()))
            .await
    }

    pub async fn write_definition(
        &self,
        item: &CatalogItem,
        content: &[u8],
        overwrite: bool,
    ) -> Result<Vec<String>> {
        let arguments = format!(
            "{}{}{}<Overwrite>{overwrite}</Overwrite><Definition>{}</Definition>{}",
            element("ItemType", item.kind.wire_name()),
            element("Name", item.name()),
            element("Parent", item.parent()),
            BASE64.encode(content),
            properties(item)
        );
        self.call("CreateCatalogItem", &item.path, &arguments, |answer| {
            Ok(child(answer, "Warnings")
                .into_iter()
                .flat_map(|list| children(list, "Warning"))
                .filter_map(|w| child_text(w, "Message"))
                .collect())
        })
        .await
    }

    pub async fn write_data_source(
        &self,
        item: &CatalogItem,
        definition: &DataSourceDefinition,
        password: Option<&Secret>,
        overwrite: bool,
    ) -> Result<()> {
        let arguments = format!(
            "{}{}<Overwrite>{overwrite}</Overwrite><Definition>{}</Definition>{}",
            element("DataSource", item.name()),
            element("Parent", item.parent()),
            definition_xml(definition, password),
            properties(item)
        );
        self.call("CreateDataSource", &item.path, &arguments, |_| Ok(()))
            .await
    }

    pub async fn create_link(&self, item: &CatalogItem, target: &str) -> Result<()> {
        let arguments = format!(
            "{}{}{}{}",
            element("ItemPath", item.name()),
            element("Parent", item.parent()),
            element("Link", target),
            properties(item)
        );
        self.call("CreateLinkedItem", &item.path, &arguments, |_| Ok(()))
            .await
    }

    pub async fn set_link(&self, item: &CatalogItem, target: &str) -> Result<()> {
        let arguments = format!(
            "{}{}",
            element("ItemPath", &item.path),
            element("Link", target)
        );
        self.call("SetItemLink", &item.path, &arguments, |_| Ok(()))
            .await?;
        let arguments = format!("{}{}", element("ItemPath", &item.path), properties(item));
        self.call("SetProperties", &item.path, &arguments, |_| Ok(()))
            .await
            .map_err(|e| SsrsError::HalfWritten(Box::new(e)))
    }

    pub async fn set_data_sources(
        &self,
        path: &str,
        sources: &[(ItemDataSource, Option<Secret>)],
    ) -> Result<()> {
        let list: String = sources
            .iter()
            .filter_map(|(source, password)| {
                let binding = match &source.binding {
                    DataSourceBinding::Shared { path } => format!(
                        "<DataSourceReference>{}</DataSourceReference>",
                        element("Reference", path)
                    ),
                    DataSourceBinding::Embedded { definition } => format!(
                        "<DataSourceDefinition>{}</DataSourceDefinition>",
                        definition_xml(definition, password.as_ref())
                    ),
                    DataSourceBinding::Broken => return None,
                };
                Some(format!(
                    "<DataSource>{}{binding}</DataSource>",
                    element("Name", &source.name)
                ))
            })
            .collect();
        if list.is_empty() {
            return Ok(());
        }
        let arguments = format!(
            "{}<DataSources>{list}</DataSources>",
            element("ItemPath", path)
        );
        self.call("SetItemDataSources", path, &arguments, |_| Ok(()))
            .await
    }

    pub async fn set_references(&self, path: &str, references: &[(String, String)]) -> Result<()> {
        if references.is_empty() {
            return Ok(());
        }
        let list: String = references
            .iter()
            .map(|(name, to)| {
                format!(
                    "<ItemReference>{}{}</ItemReference>",
                    element("Name", name),
                    element("Reference", to)
                )
            })
            .collect();
        let arguments = format!(
            "{}<ItemReferences>{list}</ItemReferences>",
            element("ItemPath", path)
        );
        self.call("SetItemReferences", path, &arguments, |_| Ok(()))
            .await
    }

    pub async fn set_parameters(&self, path: &str, parameters: &[ParameterSetting]) -> Result<()> {
        if parameters.is_empty() {
            return Ok(());
        }
        let list: String = parameters.iter().map(parameter_xml).collect();
        let arguments = format!(
            "{}<Parameters>{list}</Parameters>",
            element("ItemPath", path)
        );
        self.call("SetItemParameters", path, &arguments, |_| Ok(()))
            .await
    }

    pub async fn set_policies(&self, path: &str, wanted: &ItemPolicies) -> Result<()> {
        if wanted.inherited {
            // Fails when the item already inherits, as a new one does.
            if self.policies(path).await?.inherited {
                return Ok(());
            }
            return self
                .call(
                    "InheritParentSecurity",
                    path,
                    &element("ItemPath", path),
                    |_| Ok(()),
                )
                .await;
        }
        let list: String = wanted
            .policies
            .iter()
            .map(|p| {
                let roles: String = p
                    .roles
                    .iter()
                    .map(|r| format!("<Role>{}</Role>", element("Name", r)))
                    .collect();
                format!(
                    "<Policy>{}<Roles>{roles}</Roles></Policy>",
                    element("GroupUserName", &p.account)
                )
            })
            .collect();
        let arguments = format!("{}<Policies>{list}</Policies>", element("ItemPath", path));
        self.call("SetPolicies", path, &arguments, |_| Ok(())).await
    }

    pub async fn create_schedule(&self, schedule: &SharedSchedule) -> Result<String> {
        // Rebuilt from parsed XML: the text may come from an edited manifest.
        let wrapped = format!("<d>{}</d>", schedule.definition_xml);
        let definition = inner_xml_plain(parse(&wrapped, 1024 * 1024)?.root_element());
        let arguments = format!(
            "{}<ScheduleDefinition>{definition}</ScheduleDefinition>",
            element("Name", &schedule.name)
        );
        self.call("CreateSchedule", &schedule.name, &arguments, |answer| {
            child_text(answer, "ScheduleID")
                .ok_or_else(|| SsrsError::Protocol("the schedule got no id".into()))
        })
        .await
    }

    /// `subscription.match_data` must already be right for this server. Returns
    /// the id.
    pub async fn create_subscription(&self, subscription: &Subscription) -> Result<String> {
        let path = &subscription.report;
        let arguments = format!(
            "{}<ExtensionSettings>{}<ParameterValues>{}</ParameterValues></ExtensionSettings>{}{}{}<Parameters>{}</Parameters>",
            element("ItemPath", path),
            element("Extension", &subscription.delivery_extension),
            values_xml("ParameterValue", &subscription.delivery_settings),
            element(
                "Description",
                subscription.description.as_deref().unwrap_or_default()
            ),
            element("EventType", &subscription.event_type),
            element("MatchData", &subscription.match_data),
            values_xml("ParameterValue", &subscription.parameters),
        );
        self.call("CreateSubscription", path, &arguments, |answer| {
            child_text(answer, "SubscriptionID")
                .filter(|id| !id.trim().is_empty())
                .ok_or_else(|| SsrsError::Protocol("the subscription got no id".into()))
        })
        .await
    }

    pub async fn turn_off_or_remove(&self, path: &str, id: &str) -> Result<()> {
        if let Err(error) = self.disable_subscription(path, id).await {
            let id = element("SubscriptionID", id);
            // Servers before 2016 cannot switch one off. Better none than one
            // that starts mailing people from a test server.
            self.call("DeleteSubscription", path, &id, |_| Ok(()))
                .await
                .map_err(|undo| {
                    SsrsError::Unsupported(say!("errors.subscription_stuck", "the subscription was created and could be neither turned off ({off}) nor removed ({remove}). Remove it on the server", off = &error, remove = undo))
                })?;
            if !error.is_refusal() {
                return Err(error);
            }
            return Err(SsrsError::Unsupported(say!(
                "errors.subscription_not_off",
                "this server cannot turn a subscription off, so it was not kept ({detail}). Copy subscriptions turned on, or create it by hand",
                detail = error
            )));
        }
        Ok(())
    }

    pub async fn disable_subscription(&self, path: &str, id: &str) -> Result<()> {
        let id = element("SubscriptionID", id);
        self.call("DisableSubscription", path, &id, |_| Ok(()))
            .await
    }
}

fn readable_body(response: &Response) -> Result<String> {
    if let Some(target) = redirect_target(response) {
        return Err(SsrsError::Protocol(format!(
            "the server redirects to {target}. Use that address if you trust it; servers with a sign-in page are not supported"
        )));
    }
    match response.status {
        StatusCode::NOT_FOUND => Err(SsrsError::Protocol(
            "there is no report server web service at this address. It usually ends in /ReportServer".into(),
        )),
        StatusCode::FORBIDDEN if !is_xml(response) => Err(SsrsError::Forbidden(
            say!("errors.no_web_service", "the account may not use the report server web service"),
        )),
        _ => decode(&response.body),
    }
}

fn is_xml(response: &Response) -> bool {
    response
        .headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("xml"))
}

fn not_soap(response: &Response) -> SsrsError {
    SsrsError::Protocol(format!(
        "the server answered {} with something other than a web service message",
        response.status
    ))
}

fn fault_error(fault: Node<'_, '_>, path: &str) -> SsrsError {
    let detail = child(fault, "detail");
    let code = detail
        .and_then(|d| child_text(d, "ErrorCode"))
        .unwrap_or_default();
    let message = detail
        .and_then(|d| child_text(d, "Message"))
        .filter(|m| !m.is_empty())
        .or_else(|| child_text(fault, "faultstring"))
        .unwrap_or_else(|| "the report server reported an error without details".into());
    server_error(&code, message, path)
}

/// Report server error codes, which both APIs share.
pub(crate) fn server_error(code: &str, message: String, path: &str) -> SsrsError {
    match code {
        "rsItemNotFound" | "rsSubscriptionNotFound" | "rsScheduleNotFound" => {
            SsrsError::NotFound { path: path.into() }
        }
        "rsItemAlreadyExists" => SsrsError::AlreadyExists { path: path.into() },
        "rsAccessDenied" => SsrsError::Forbidden(message.into()),
        _ => SsrsError::Server {
            code: code.to_owned(),
            message,
        },
    }
}

fn child_date(node: Node<'_, '_>, name: &str) -> Option<DateTime<Utc>> {
    child_text(node, name).and_then(|t| read_date(&t))
}

pub(crate) fn read_date(text: &str) -> Option<DateTime<Utc>> {
    let text = text.trim();
    DateTime::parse_from_rfc3339(text)
        .map(|d| d.with_timezone(&Utc))
        .ok()
        .or_else(|| {
            NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f")
                .ok()
                .map(|d| d.and_utc())
        })
        // "Never" comes as the year 1.
        .filter(|d| d.timestamp() > 0)
}

fn read_item(node: Node<'_, '_>) -> Option<CatalogItem> {
    let type_name = child_text(node, "TypeName").unwrap_or_default();
    Some(CatalogItem {
        id: child_text(node, "ID").unwrap_or_default(),
        path: child_text(node, "Path").filter(|p| p.starts_with('/') && p.len() > 1)?,
        kind: ItemKind::from_soap(&type_name),
        type_name,
        description: child_text(node, "Description").filter(|d| !d.is_empty()),
        hidden: child_bool(node, "Hidden"),
        size: child_text(node, "Size").and_then(|s| s.trim().parse().ok()),
        modified: child_date(node, "ModifiedDate"),
        modified_by: child_text(node, "ModifiedBy"),
        mime_type: None,
    })
}

fn read_binding(source: Node<'_, '_>) -> DataSourceBinding {
    if let Some(reference) = child(source, "DataSourceReference") {
        return match child_text(reference, "Reference").filter(|r| !r.is_empty()) {
            Some(path) => DataSourceBinding::Shared { path },
            None => DataSourceBinding::Broken,
        };
    }
    match child(source, "DataSourceDefinition") {
        Some(definition) => DataSourceBinding::Embedded {
            definition: definition_from_node(definition),
        },
        None => DataSourceBinding::Broken,
    }
}

fn is_nil(node: Node<'_, '_>) -> bool {
    node.attributes()
        .any(|a| a.name() == "nil" && is_true(a.value()))
}

fn read_parameter(node: Node<'_, '_>) -> ParameterSetting {
    let default_from_query = child_bool(node, "DefaultValuesQueryBased");
    ParameterSetting {
        name: child_text(node, "Name").unwrap_or_default(),
        data_type: child_text(node, "ParameterTypeName").unwrap_or_default(),
        prompt: child_text(node, "Prompt"),
        prompt_user: child_bool(node, "PromptUser"),
        nullable: child_bool(node, "Nullable"),
        allow_blank: child_bool(node, "AllowBlank"),
        multi_value: child_bool(node, "MultiValue"),
        default_from_query,
        defaults: child(node, "DefaultValues")
            .filter(|_| !default_from_query)
            .map(|list| {
                children(list, "Value")
                    .map(|v| (!is_nil(v)).then(|| text(v)))
                    .collect()
            }),
    }
}

/// Only what `SetItemParameters` can change: prompt, visibility and defaults.
fn parameter_xml(parameter: &ParameterSetting) -> String {
    let mut out = element("Name", &parameter.name);
    if let Some(prompt) = &parameter.prompt {
        out.push_str(&element("Prompt", prompt));
    }
    out.push_str(&format!(
        "<PromptUser>{}</PromptUser>",
        parameter.prompt_user
    ));
    if !parameter.default_from_query {
        out.push_str("<DefaultValuesQueryBased>false</DefaultValuesQueryBased>");
        if let Some(defaults) = &parameter.defaults {
            out.push_str("<DefaultValues>");
            for value in defaults {
                match value {
                    Some(value) => out.push_str(&element("Value", value)),
                    None => out.push_str(r#"<Value xsi:nil="true"/>"#),
                }
            }
            out.push_str("</DefaultValues>");
        }
    }
    format!("<ItemParameter>{out}</ItemParameter>")
}

fn read_extension(node: Option<Node<'_, '_>>) -> (String, Vec<NameValue>) {
    let Some(node) = node else {
        return Default::default();
    };
    (
        child_text(node, "Extension").unwrap_or_default(),
        child(node, "ParameterValues")
            .map(read_values)
            .unwrap_or_default(),
    )
}

fn read_values(list: Node<'_, '_>) -> Vec<NameValue> {
    children(list, "ParameterValue")
        .map(|v| NameValue {
            name: child_text(v, "Name").unwrap_or_default(),
            value: child(v, "Value").filter(|v| !is_nil(*v)).map(text),
        })
        .filter(|v| !is_secret_setting(&v.name))
        .collect()
}

fn values_xml(name: &str, values: &[NameValue]) -> String {
    values
        .iter()
        .filter(|v| !is_secret_setting(&v.name))
        .map(|v| {
            let value = v
                .value
                .as_deref()
                .map(|t| element("Value", t))
                .unwrap_or_default();
            format!("<{name}>{}{value}</{name}>", element("Name", &v.name))
        })
        .collect()
}

fn read_subscription(node: Node<'_, '_>, report: &str) -> Subscription {
    let (delivery_extension, delivery_settings) = read_extension(child(node, "DeliverySettings"));
    // Any flag inside `Active` says why it does not run: `DisabledByUser` when
    // somebody turned it off (2016 and later), the others when the server gave
    // up on it. Microsoft's own scripts also go by the status.
    let flagged = child(node, "Active").is_some_and(|a| {
        a.children()
            .filter(Node::is_element)
            .any(|f| is_true(&text(f)))
    });
    let status = child_text(node, "Status");
    let disabled = status
        .as_deref()
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("disabled"));
    Subscription {
        id: child_text(node, "SubscriptionID").unwrap_or_default(),
        report: report.to_owned(),
        owner: child_text(node, "Owner"),
        description: child_text(node, "Description").filter(|d| !d.is_empty()),
        data_driven: child_bool(node, "IsDataDriven"),
        delivery_extension,
        delivery_settings,
        event_type: child_text(node, "EventType").unwrap_or_default(),
        status,
        last_run: child_date(node, "LastExecuted"),
        active: !flagged && !disabled,
        ..Subscription::default()
    }
}

fn definition_xml(definition: &DataSourceDefinition, password: Option<&Secret>) -> String {
    let mut out = format!(
        "{}{}<UseOriginalConnectString>{}</UseOriginalConnectString><OriginalConnectStringExpressionBased>{}</OriginalConnectStringExpressionBased><CredentialRetrieval>{}</CredentialRetrieval><WindowsCredentials>{}</WindowsCredentials><ImpersonateUser>{}</ImpersonateUser>",
        element("Extension", &definition.extension),
        element("ConnectString", &definition.connect_string),
        definition.use_original_connect_string,
        definition.original_is_expression,
        definition.credentials.wire_name(),
        definition.windows_credentials,
        definition.impersonate_user,
    );
    // Without one the server makes up its own, and the item would look changed.
    out.push_str(&element(
        "Prompt",
        definition.prompt.as_deref().unwrap_or_default(),
    ));
    if definition.credentials == CredentialRetrieval::Store {
        if let Some(user) = &definition.user_name {
            out.push_str(&element("UserName", user));
        }
        if let Some(password) = password {
            out.push_str(&element("Password", password.expose()));
        }
    }
    out.push_str(&format!("<Enabled>{}</Enabled>", definition.enabled));
    out
}

fn properties(item: &CatalogItem) -> String {
    let mut list = vec![("Description", item.description.clone().unwrap_or_default())];
    list.push((
        "Hidden",
        if item.hidden { "True" } else { "False" }.to_owned(),
    ));
    if let Some(mime) = &item.mime_type {
        list.push(("MimeType", mime.clone()));
    }
    let list: String = list
        .iter()
        .map(|(name, value)| {
            format!(
                "<Property>{}{}</Property>",
                element("Name", name),
                element("Value", value)
            )
        })
        .collect();
    format!("<Properties>{list}</Properties>")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert!(read_date("2024-05-01T10:00:00.123+02:00").is_some());
        assert!(read_date("2024-05-01T10:00:00.1234567").is_some());
        assert!(read_date("0001-01-01T00:00:00").is_none());
        assert!(read_date("yesterday").is_none());
    }

    #[test]
    fn faults_become_errors_people_can_act_on() {
        let fault = |code: &str| {
            format!(
                r#"<Fault><faultcode>soap:Server</faultcode><faultstring>System.Web... ---&gt; long</faultstring><detail><ErrorCode xmlns="x">{code}</ErrorCode><Message xmlns="x">The item cannot be found.</Message></detail></Fault>"#
            )
        };
        let read = |code: &str| {
            let text = fault(code);
            let doc = parse(&text, 10_000).unwrap();
            fault_error(doc.root_element(), "/A")
        };
        assert_eq!(
            read("rsItemNotFound"),
            SsrsError::NotFound { path: "/A".into() }
        );
        assert_eq!(
            read("rsItemAlreadyExists"),
            SsrsError::AlreadyExists { path: "/A".into() }
        );
        assert!(matches!(read("rsAccessDenied"), SsrsError::Forbidden(_)));
        assert!(matches!(read("rsInternalError"), SsrsError::Server { .. }));
    }

    #[test]
    fn a_password_is_sent_only_for_stored_credentials() {
        let password = Secret::new("p<w");
        let stored = DataSourceDefinition {
            credentials: CredentialRetrieval::Store,
            user_name: Some("svc".into()),
            ..DataSourceDefinition::default()
        };
        let xml = definition_xml(&stored, Some(&password));
        assert!(xml.contains("<UserName>svc</UserName><Password>p&lt;w</Password><Enabled>"));
        let integrated = DataSourceDefinition::default();
        assert!(!definition_xml(&integrated, Some(&password)).contains("Password"));
    }

    #[test]
    fn parameters_keep_null_and_query_defaults() {
        let doc = r#"<ItemParameter xmlns:xsi="i"><Name>P</Name><Nullable>true</Nullable><PromptUser>true</PromptUser><DefaultValues><Value xsi:nil="true"/><Value>a</Value></DefaultValues></ItemParameter>"#;
        let doc = parse(doc, 10_000).unwrap();
        let parameter = read_parameter(doc.root_element());
        assert_eq!(parameter.defaults, Some(vec![None, Some("a".into())]));
        assert!(parameter_xml(&parameter).contains(r#"<Value xsi:nil="true"/><Value>a</Value>"#));
        let from_query = ParameterSetting {
            default_from_query: true,
            ..parameter
        };
        assert!(!parameter_xml(&from_query).contains("Default"));
    }
}
