//! One report server: SOAP for paginated items, REST for the rest.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use bytes::Bytes;
use tokio::sync::OnceCell;
use url::Url;

use crate::error::{Result, SsrsError};
use crate::http::{Auth, TlsOptions, Transport};
use crate::library::{Library, Login, PortalItems, ReportServer, Wanted};
use crate::model::{
    CatalogItem, DataSourceBinding, DataSourceDefinition, ItemDataSource, ItemKind, ItemPolicies,
    ItemSettings, ParameterSetting, ServerInfo, SharedSchedule, Subscription, path_key,
};
use crate::rest::RestClient;
use crate::say;
use crate::secret::Secret;
use crate::soap::SoapClient;
use crate::text::Text;

/// The two addresses of a report server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Addresses {
    /// `https://host/ReportServer`
    pub service: Url,
    /// `https://host/Reports`
    pub portal: Url,
}

impl Addresses {
    /// Takes whichever address the user pasted and works out the other. Named
    /// instances add `_NAME` to both.
    pub fn parse(service: &str, portal: Option<&str>) -> Result<Self> {
        let service = clean_url(service)?;
        let portal = match portal.map(str::trim).filter(|p| !p.is_empty()) {
            Some(portal) => Some(clean_url(portal)?),
            None => None,
        };
        let folder = service.path().trim_matches('/').to_owned();
        let lower = folder.to_ascii_lowercase();
        let with_path = |path: String| {
            let mut url = service.clone();
            url.set_path(&path);
            url
        };
        let (service, guessed) = if folder.is_empty() {
            (
                with_path("/ReportServer".into()),
                with_path("/Reports".into()),
            )
        } else if lower == "reports" || lower.starts_with("reports_") {
            (
                with_path(format!("/ReportServer{}", &folder["reports".len()..])),
                service.clone(),
            )
        } else if lower == "reportserver" || lower.starts_with("reportserver_") {
            (
                service.clone(),
                with_path(format!("/Reports{}", &folder["reportserver".len()..])),
            )
        } else {
            (service.clone(), with_path("/Reports".into()))
        };
        Ok(Self {
            service,
            portal: portal.unwrap_or(guessed),
        })
    }
}

fn clean_url(text: &str) -> Result<Url> {
    let text = text.trim();
    let text = if text.contains("://") {
        text.to_owned()
    } else {
        format!("https://{text}")
    };
    let mut url = Url::parse(&text).map_err(|e| {
        SsrsError::Invalid(say!(
            "errors.address",
            "the address is not valid: {detail}",
            detail = e.to_string()
        ))
    })?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(SsrsError::Invalid(say!(
            "errors.account_in_address",
            "leave the account out of the address and enter it separately"
        )));
    }
    url.set_query(None);
    url.set_fragment(None);
    let path = url.path().trim_end_matches('/').to_owned();
    // Pasted from a browser: `/ReportServer/ReportService2010.asmx`,
    // `/Reports/browse/Sales`.
    let mut parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    if let Some(at) = parts.iter().position(|p| {
        p.to_ascii_lowercase().ends_with(".asmx")
            || matches!(*p, "browse" | "report" | "manage" | "api" | "Pages")
    }) && at > 0
    {
        parts.truncate(at);
    }
    let path = format!("/{}", parts.join("/"));
    url.set_path(&path);
    Ok(url)
}

#[derive(Debug, Clone)]
pub struct ConnectOptions {
    pub label: String,
    pub addresses: Addresses,
    pub auth: Auth,
    pub tls: TlsOptions,
    pub allow_plain_auth: bool,
}

#[derive(Debug)]
pub struct RemoteServer {
    label: String,
    soap: SoapClient,
    rest: RestClient,
    /// Whether there is a REST API, once the portal gave a clear answer.
    has_rest: OnceCell<bool>,
    /// What the last list of items could not say.
    last_list: Mutex<Option<PortalItems>>,
    schedules: OnceCell<Vec<SharedSchedule>>,
}

impl RemoteServer {
    /// Makes no request yet.
    pub fn new(options: ConnectOptions) -> Result<Self> {
        let transport = |origin: &Url| {
            Transport::new(
                origin,
                options.auth.clone(),
                &options.tls,
                options.allow_plain_auth,
            )
            .map(Arc::new)
        };
        let Addresses { service, portal } = &options.addresses;
        let soap = transport(service)?;
        let rest = if service.origin() == portal.origin() {
            soap.clone()
        } else {
            transport(portal)?
        };
        Ok(Self {
            label: options.label,
            soap: SoapClient::new(soap, service)?,
            rest: RestClient::new(rest, portal),
            has_rest: OnceCell::new(),
            last_list: Mutex::new(None),
            schedules: OnceCell::new(),
        })
    }

    /// Only "not found" means that there is none. Any other failure may be over
    /// a moment later, so it is not remembered. It does not stop the work that
    /// needs no portal.
    async fn portal(&self) -> PortalItems {
        let answer = self
            .has_rest
            .get_or_try_init(|| async {
                match self.rest.probe().await {
                    Ok(()) => Ok(true),
                    Err(SsrsError::NotFound { .. }) => Ok(false),
                    Err(error) => Err(error),
                }
            })
            .await;
        match answer {
            Ok(true) => PortalItems::Listed,
            Ok(false) => PortalItems::NoApi,
            Err(error) => PortalItems::Unread(portal_unread(&error)),
        }
    }

    async fn need_rest(&self) -> Result<&RestClient> {
        match self.portal().await {
            PortalItems::Listed => Ok(&self.rest),
            PortalItems::NoApi => Err(SsrsError::Unsupported(say!(
                "errors.needs_portal",
                "Power BI reports, workbooks and KPIs need the web portal's REST API: {detail}",
                detail = NO_REST
            ))),
            PortalItems::Unread(why) => Err(SsrsError::Unsupported(why)),
        }
    }

    fn remember_portal(&self, seen: PortalItems) {
        *self
            .last_list
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(seen);
    }
}

const NO_REST: &str = "the web portal has no REST API (it came with 2017)";

fn portal_unread(error: &SsrsError) -> Text {
    say!(
        "errors.portal_unread",
        "Power BI reports, workbooks and KPIs could not be read, because the web portal did not give them: {detail}",
        detail = error
    )
}

#[async_trait]
impl Library for RemoteServer {
    fn label(&self) -> String {
        self.label.clone()
    }

    async fn list(&self) -> Result<Vec<CatalogItem>> {
        let mut items = self.soap.list().await?;
        let mut portal = self.portal().await;
        if portal == PortalItems::Listed {
            match self.rest.list().await {
                // Either API may list the newer kinds; the portal knows them best.
                Ok(newer) => {
                    items.retain(|i| !newer.iter().any(|n| path_key(&n.path) == path_key(&i.path)));
                    items.extend(newer);
                }
                Err(error) => portal = PortalItems::Unread(portal_unread(&error)),
            }
        }
        self.remember_portal(portal);
        items.sort_by_key(|i| path_key(&i.path));
        Ok(items)
    }

    async fn definition(&self, item: &CatalogItem) -> Result<Bytes> {
        if item.kind.is_rest_only() {
            self.need_rest().await?.definition(item).await
        } else {
            self.soap.definition(&item.path).await
        }
    }

    async fn data_source(&self, path: &str) -> Result<DataSourceDefinition> {
        self.soap.data_source(path).await
    }

    async fn settings(&self, item: &CatalogItem, wanted: Wanted) -> Result<ItemSettings> {
        let path = item.path.as_str();
        let mut settings = ItemSettings::default();
        if item.kind.is_rest_only() {
            return Ok(settings);
        }
        if matches!(item.kind, ItemKind::Report | ItemKind::DataSet) {
            settings.data_sources = self.soap.item_data_sources(path).await?;
        }
        if item.kind == ItemKind::Report {
            settings.datasets = self.soap.dataset_references(path).await?;
        }
        if item.kind == ItemKind::Resource {
            settings.mime_type = self
                .soap
                .properties(path, &["MimeType"])
                .await?
                .into_iter()
                .find(|p| p.name.eq_ignore_ascii_case("MimeType"))
                .and_then(|p| p.value)
                .filter(|v| !v.is_empty());
        }
        if item.kind == ItemKind::LinkedReport {
            settings.link = self.soap.link(path).await?;
        }
        if item.kind.is_paginated() {
            settings.parameters = self.soap.parameters(path).await?;
        }
        if wanted.security {
            settings.policies = Some(self.soap.policies(path).await?);
        }
        if wanted.subscriptions && item.kind.is_paginated() {
            let schedules = self.schedules().await;
            settings.subscriptions = Some(self.soap.subscriptions(path, schedules).await?);
        }
        Ok(settings)
    }

    async fn schedules(&self) -> Result<Vec<SharedSchedule>> {
        self.schedules
            .get_or_try_init(|| self.soap.schedules())
            .await
            .cloned()
    }

    async fn portal_items(&self) -> PortalItems {
        let seen = self
            .last_list
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        match seen {
            Some(seen) => seen,
            None => self.portal().await,
        }
    }
}

#[async_trait]
impl ReportServer for RemoteServer {
    async fn info(&self) -> Result<ServerInfo> {
        let (product, version, edition) = self.soap.identify().await?;
        let rest_problem = match self.portal().await {
            PortalItems::Listed => None,
            PortalItems::NoApi => Some(NO_REST.to_owned()),
            PortalItems::Unread(why) => Some(why.to_string()),
        };
        Ok(ServerInfo {
            product,
            version,
            edition,
            rest: rest_problem.is_none(),
            rest_problem,
        })
    }

    async fn list_one(&self, path: &str) -> Result<Option<CatalogItem>> {
        // Listing the folder is the one call that gives an item with its
        // description on every version.
        let found = self
            .soap
            .children(crate::model::parent_path(path))
            .await?
            .into_iter()
            .find(|i| path_key(&i.path) == path_key(path));
        match found {
            Some(item) if !item.kind.is_rest_only() && item.kind != ItemKind::Unknown => {
                Ok(Some(item))
            }
            other => match self.portal().await {
                PortalItems::Listed => Ok(self.rest.find(path).await?.or(other)),
                // Not in the list, and the place that would know is silent.
                PortalItems::Unread(why) if other.is_none() => Err(SsrsError::Unsupported(why)),
                _ => Ok(other),
            },
        }
    }

    async fn create_folder(&self, item: &CatalogItem) -> Result<()> {
        self.soap.create_folder(item).await
    }

    async fn write_definition(
        &self,
        item: &CatalogItem,
        content: Bytes,
        overwrite: bool,
    ) -> Result<Vec<String>> {
        if item.kind.is_rest_only() {
            let rest = self.need_rest().await?;
            rest.write_definition(item, content, overwrite).await?;
            return Ok(Vec::new());
        }
        self.soap.write_definition(item, &content, overwrite).await
    }

    async fn write_data_source(
        &self,
        item: &CatalogItem,
        definition: &DataSourceDefinition,
        password: Option<&Secret>,
        overwrite: bool,
    ) -> Result<()> {
        self.soap
            .write_data_source(item, definition, password, overwrite)
            .await
    }

    async fn write_link(&self, item: &CatalogItem, target: &str, exists: bool) -> Result<()> {
        if exists {
            self.soap.set_link(item, target).await
        } else {
            self.soap.create_link(item, target).await
        }
    }

    async fn bind_data_sources(
        &self,
        item: &CatalogItem,
        sources: &[ItemDataSource],
        logins: &[(String, Login)],
    ) -> Result<()> {
        let sources: Vec<(ItemDataSource, Option<Secret>)> = sources
            .iter()
            .map(|source| {
                let login = logins.iter().find(|(name, _)| *name == source.name);
                let mut source = source.clone();
                if let (DataSourceBinding::Embedded { definition }, Some((_, login))) =
                    (&mut source.binding, login)
                {
                    definition.user_name = Some(login.user_name.clone());
                    definition.windows_credentials = login.windows;
                }
                (source, login.map(|(_, l)| l.password.clone()))
            })
            .collect();
        self.soap.set_data_sources(&item.path, &sources).await
    }

    async fn bind_datasets(&self, item: &CatalogItem, datasets: &[(String, String)]) -> Result<()> {
        self.soap.set_references(&item.path, datasets).await
    }

    async fn set_parameters(
        &self,
        item: &CatalogItem,
        parameters: &[ParameterSetting],
    ) -> Result<()> {
        self.soap.set_parameters(&item.path, parameters).await
    }

    async fn set_policies(&self, item: &CatalogItem, policies: &ItemPolicies) -> Result<()> {
        self.soap.set_policies(&item.path, policies).await
    }

    async fn create_schedule(&self, schedule: &SharedSchedule) -> Result<String> {
        self.soap.create_schedule(schedule).await
    }

    async fn create_subscription(&self, subscription: &Subscription) -> Result<String> {
        self.soap.create_subscription(subscription).await
    }

    async fn turn_off_or_remove(&self, report: &str, id: &str) -> Result<()> {
        self.soap.turn_off_or_remove(report, id).await
    }

    async fn disable_subscription(&self, report: &str, id: &str) -> Result<()> {
        self.soap.disable_subscription(report, id).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn either_address_gives_both() {
        for (given, service, portal) in [
            (
                "https://r/ReportServer",
                "https://r/ReportServer",
                "https://r/Reports",
            ),
            (
                "https://r/Reports",
                "https://r/ReportServer",
                "https://r/Reports",
            ),
            (
                "http://r:8080/Reports_SQL16/browse/Sales",
                "http://r:8080/ReportServer_SQL16",
                "http://r:8080/Reports_SQL16",
            ),
            ("r", "https://r/ReportServer", "https://r/Reports"),
            (
                "https://r/ReportServer/ReportService2010.asmx?wsdl",
                "https://r/ReportServer",
                "https://r/Reports",
            ),
            ("https://r/rs", "https://r/rs", "https://r/Reports"),
        ] {
            let addresses = Addresses::parse(given, None).unwrap();
            assert_eq!(addresses.service.as_str(), service, "{given}");
            assert_eq!(addresses.portal.as_str(), portal, "{given}");
        }
        assert!(Addresses::parse("https://u:p@r/ReportServer", None).is_err());
        let own = Addresses::parse("https://r/ReportServer", Some("https://p/web")).unwrap();
        assert_eq!(own.portal.as_str(), "https://p/web");
    }
}
