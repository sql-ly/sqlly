//! What to look at before moving to Power BI Report Server, from Microsoft's
//! migration and deprecation pages. Every finding names its page.

use serde::{Deserialize, Serialize};

use crate::model::{CredentialRetrieval, ItemKind, ServerInfo};
use crate::rdl;
use crate::report::Inventory;
use crate::say;
use crate::text::Text;

const MIGRATE: &str =
    "https://learn.microsoft.com/en-us/power-bi/report-server/migrate-report-server";
const FAQ: &str =
    "https://learn.microsoft.com/en-us/sql/reporting-services/reporting-services-consolidation-faq";
const DEPRECATED: &str = "https://learn.microsoft.com/en-us/sql/reporting-services/deprecated-features-in-sql-server-reporting-services-ssrs";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Level {
    /// Does not come along, or breaks.
    Blocker,
    /// Needs someone to do something.
    Action,
    Info,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Finding {
    pub level: Level,
    pub title: Text,
    pub detail: Text,
    /// Items it is about; empty for the server as a whole.
    pub items: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub source: Option<String>,
}

pub fn check(inventory: &Inventory, server: Option<&ServerInfo>) -> Vec<Finding> {
    let mut out = Vec::new();
    let mut add = |level, title: Text, detail: Text, items: Vec<String>, source: Option<&str>| {
        out.push(Finding {
            level,
            title,
            detail,
            items,
            source: source.map(str::to_owned),
        });
    };
    if let Some(why) = &inventory.portal_unread {
        add(
            Level::Action,
            say!("readiness.portal.title", "The web portal could not be read"),
            why.clone(),
            Vec::new(),
            None,
        );
    }
    let of_kind = |kind: ItemKind| -> Vec<String> {
        inventory
            .items
            .iter()
            .filter(|i| i.kind == kind)
            .map(|i| i.path.clone())
            .collect()
    };
    let reports = |test: &dyn Fn(&crate::report::ReportEntry) -> bool| -> Vec<String> {
        inventory
            .entries
            .iter()
            .filter(|e| e.kind == ItemKind::Report && test(e))
            .map(|e| e.path.clone())
            .collect()
    };
    let mut add_items = |level, title: Text, detail: Text, items: Vec<String>, source| {
        if !items.is_empty() {
            add(level, title, detail, items, source);
        }
    };

    add_items(
        Level::Blocker,
        say!("readiness.mobile.title", "Mobile reports"),
        say!(
            "readiness.mobile.detail",
            "Deprecated since 2019. Microsoft points to Power BI reports instead; rebuild the ones still in use."
        ),
        of_kind(ItemKind::MobileReport),
        Some(DEPRECATED),
    );
    add_items(
        Level::Blocker,
        say!("readiness.models.title", "Report models"),
        say!(
            "readiness.models.detail",
            "Models (.smdl) cannot be carried by any of the APIs. Reports on them need a query against the database."
        ),
        of_kind(ItemKind::ReportModel),
        None,
    );
    add_items(
        Level::Action,
        say!("readiness.parts.title", "Report parts"),
        say!(
            "readiness.parts.detail",
            "The report part gallery is deprecated with no replacement. Reports keep the copies they already have."
        ),
        of_kind(ItemKind::ReportPart),
        Some(DEPRECATED),
    );
    add_items(
        Level::Action,
        say!(
            "readiness.assemblies.title",
            "Reports that need custom assemblies"
        ),
        say!(
            "readiness.assemblies.detail",
            "Install the same assemblies on the new server and allow them in its policy file, or these reports fail to run."
        ),
        reports(&|e| !e.definition.assemblies.is_empty()),
        None,
    );
    add_items(
        Level::Action,
        say!(
            "readiness.custom_items.title",
            "Reports with custom report items"
        ),
        say!(
            "readiness.custom_items.detail",
            "Each custom control has to be installed and registered on the new server."
        ),
        reports(&|e| !e.definition.custom_items.is_empty()),
        None,
    );
    add_items(
        Level::Action,
        say!("readiness.logins.title", "Stored logins"),
        say!(
            "readiness.logins.detail",
            "Copying items leaves these passwords behind; enter them again. Moving the report server database together with its encryption key keeps them."
        ),
        stored_logins(inventory),
        Some(MIGRATE),
    );
    add_items(
        Level::Action,
        say!(
            "readiness.typed_passwords.title",
            "Passwords inside connection strings"
        ),
        say!(
            "readiness.typed_passwords.detail",
            "A password is typed into the connection. Move it to a stored login before files are shared."
        ),
        typed_passwords(inventory),
        None,
    );
    add_items(
        Level::Action,
        say!("readiness.broken.title", "Reports with broken references"),
        say!(
            "readiness.broken.detail",
            "A data source or shared dataset these reports need is already missing. They fail today and will fail after the move."
        ),
        reports(&|e| {
            e.sources.iter().any(|s| s.broken)
                || e.datasets.iter().any(|d| {
                    d.shared_path.as_ref().is_some_and(|p| {
                        !inventory
                            .items
                            .iter()
                            .any(|i| crate::model::path_key(&i.path) == crate::model::path_key(p))
                    })
                })
        }),
        None,
    );
    add_items(
        Level::Action,
        say!("readiness.unreadable.title", "Items that could not be read"),
        say!(
            "readiness.unreadable.detail",
            "Nothing on this list was checked for these. Open them in a report designer."
        ),
        inventory
            .entries
            .iter()
            .filter(|e| e.problem.is_some())
            .map(|e| e.path.clone())
            .chain(
                inventory
                    .unread_sources
                    .iter()
                    .map(|(path, _)| path.clone()),
            )
            .collect(),
        None,
    );
    add_items(
        Level::Action,
        say!(
            "readiness.unknown_kind.title",
            "Items of a kind SQLly does not know"
        ),
        say!(
            "readiness.unknown_kind.detail",
            "They were not checked and are not copied. Look at them on the server."
        ),
        of_kind(ItemKind::Unknown),
        None,
    );
    add_items(
        Level::Action,
        say!("readiness.data_driven.title", "Data-driven subscriptions"),
        say!(
            "readiness.data_driven.detail",
            "They are not copied item by item and need the Enterprise edition. Moving the database keeps them."
        ),
        inventory
            .entries
            .iter()
            .filter(|e| e.subscriptions.iter().any(|s| s.data_driven))
            .map(|e| e.path.clone())
            .collect(),
        None,
    );
    add_items(
        Level::Info,
        say!("readiness.old_schema.title", "Older report definitions"),
        say!(
            "readiness.old_schema.detail",
            "Written for SQL Server 2008 or earlier. They still run; opening one in a current designer upgrades its format."
        ),
        reports(&|e| {
            ["/2003/", "/2005/", "/2008/"]
                .iter()
                .any(|y| e.definition.schema.contains(y))
        }),
        None,
    );
    add_items(
        Level::Info,
        say!("readiness.images.title", "Reports with external images"),
        say!(
            "readiness.images.detail",
            "The new server's unattended account must be able to reach these addresses."
        ),
        reports(&|e| !e.definition.external_images.is_empty()),
        None,
    );

    if server.is_none_or(|s| major(&s.version).is_none()) {
        add(
            Level::Info,
            say!(
                "readiness.version_unknown.title",
                "The server's version is not known"
            ),
            say!(
                "readiness.version_unknown.detail",
                "Whether it can be migrated depends on its version. Open the server itself to have that checked."
            ),
            Vec::new(),
            Some(MIGRATE),
        );
    }
    if let Some(server) = server {
        if server.product.contains("Power BI") {
            add(
                Level::Info,
                say!(
                    "readiness.already.title",
                    "This is already Power BI Report Server"
                ),
                say!(
                    "readiness.already.detail",
                    "Moving to another one follows the same steps. The two cannot share one machine."
                ),
                Vec::new(),
                Some(MIGRATE),
            );
        } else if major(&server.version).is_some_and(|m| m >= 16) {
            add(
                Level::Action,
                say!("readiness.recent.title", "Choose a recent release"),
                say!(
                    "readiness.recent.detail",
                    "Moving from the 2022 release needs Power BI Report Server of May 2025 or later."
                ),
                Vec::new(),
                Some(MIGRATE),
            );
        } else if major(&server.version).is_some_and(|m| m < 10) {
            add(
                Level::Blocker,
                say!(
                    "readiness.too_old.title",
                    "This server is too old to migrate"
                ),
                say!(
                    "readiness.too_old.detail",
                    "Microsoft supports migration from the 2008 release and later. Copy the items instead."
                ),
                Vec::new(),
                Some(MIGRATE),
            );
        }
    }
    add(
        Level::Action,
        say!("readiness.license.title", "Check the license"),
        say!(
            "readiness.license.detail",
            "Power BI Report Server comes with SQL Server 2025 Standard and Enterprise. For 2022 and earlier it takes Enterprise core licenses with active Software Assurance."
        ),
        Vec::new(),
        Some(FAQ),
    );
    add(
        Level::Action,
        say!(
            "readiness.backup.title",
            "Back up the encryption key and both databases"
        ),
        say!(
            "readiness.backup.detail",
            "There is no in-place upgrade. Stored logins can only be read with the key."
        ),
        Vec::new(),
        Some(MIGRATE),
    );
    add(
        Level::Info,
        say!("readiness.time.title", "Time you have"),
        say!(
            "readiness.time.detail",
            "The 2022 release gets security updates until January 11, 2033. There will be no newer Reporting Services."
        ),
        Vec::new(),
        Some(FAQ),
    );
    out.sort_by_key(|f| f.level);
    out
}

fn stored_logins(inventory: &Inventory) -> Vec<String> {
    let shared = inventory.items.iter().filter_map(|i| {
        inventory
            .data_sources
            .get(&crate::model::path_key(&i.path))
            .filter(|d| {
                i.kind == ItemKind::DataSource && d.credentials == CredentialRetrieval::Store
            })
            .map(|_| i.path.clone())
    });
    let embedded = inventory.entries.iter().flat_map(|e| {
        e.sources
            .iter()
            .filter(|s| {
                s.shared_path.is_none()
                    && s.definition
                        .as_ref()
                        .is_some_and(|d| d.credentials == CredentialRetrieval::Store)
            })
            .map(|s| format!("{}#{}", e.path, s.name))
    });
    shared.chain(embedded).collect()
}

fn typed_passwords(inventory: &Inventory) -> Vec<String> {
    let shared = inventory.items.iter().filter(|i| {
        inventory
            .data_sources
            .get(&crate::model::path_key(&i.path))
            .is_some_and(|d| i.kind == ItemKind::DataSource && d.has_typed_password())
    });
    let reports = inventory.entries.iter().filter(|e| {
        let on_server = e.sources.iter().any(|s| {
            s.shared_path.is_none()
                && s.definition
                    .as_ref()
                    .is_some_and(|d| d.has_typed_password())
        });
        let in_file = e.definition.data_sources.iter().any(|s| {
            s.connect_string
                .as_deref()
                .is_some_and(|c| rdl::redact_connect_string(c).1)
        });
        e.kind != ItemKind::LinkedReport && (on_server || in_file)
    });
    shared
        .map(|i| i.path.clone())
        .chain(reports.map(|e| e.path.clone()))
        .collect()
}

fn major(version: &str) -> Option<u32> {
    let digits: String = version
        .trim()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{CatalogItem, DataSourceDefinition};
    use crate::report::ReportEntry;

    #[test]
    fn findings_name_items_and_the_worst_come_first() {
        let mut custom = ReportEntry {
            path: "/R".into(),
            kind: ItemKind::Report,
            ..ReportEntry::default()
        };
        custom.definition.assemblies = vec!["Acme".into()];
        let inventory = Inventory {
            items: vec![
                CatalogItem::new("/R", ItemKind::Report),
                CatalogItem::new("/M", ItemKind::MobileReport),
            ],
            entries: vec![custom],
            ..Inventory::default()
        };
        let mut inventory = inventory;
        let shared = DataSourceDefinition {
            connect_string: "Data Source=a;Password=b".into(),
            ..DataSourceDefinition::default()
        };
        inventory
            .items
            .push(CatalogItem::new("/S", ItemKind::DataSource));
        inventory
            .items
            .push(CatalogItem::new("/Odd", ItemKind::Unknown));
        inventory.data_sources.insert("/s".into(), shared);
        inventory.unread_sources = vec![("/Hidden".into(), "no".into())];
        let findings = check(&inventory, None);
        for path in ["/S", "/Odd", "/Hidden"] {
            assert!(findings.iter().any(|f| f.items == [path]), "{path}");
        }
        assert!(
            findings
                .iter()
                .any(|f| f.title.to_string().contains("version is not known"))
        );
        assert_eq!(findings[0].items, ["/M"]);
        assert!(findings.iter().any(|f| f.items == ["/R"]));
        assert!(findings.windows(2).all(|w| w[0].level <= w[1].level));
    }

    #[test]
    fn versions_decide_the_advice() {
        let info = |version: &str| ServerInfo {
            product: "SQL Server Reporting Services".into(),
            version: version.into(),
            ..ServerInfo::default()
        };
        let titles = |version: &str| -> Vec<String> {
            check(&Inventory::default(), Some(&info(version)))
                .into_iter()
                .map(|f| f.title.to_string())
                .collect()
        };
        assert!(titles("16.0.1113.11").contains(&"Choose a recent release".to_owned()));
        assert!(titles("9.0.1").contains(&"This server is too old to migrate".to_owned()));
        assert_eq!(titles("15.0.1").len(), 3);
    }
}
