//! Data connections: a stream that loads itself. They are Azure resources,
//! not cluster commands, so what is made here is text to review and deploy.
//!
//! <https://learn.microsoft.com/azure/templates/microsoft.kusto/clusters/databases/dataconnections>,
//! <https://learn.microsoft.com/cli/azure/kusto/data-connection>

use serde_json::{Map, Value, json};

const API_VERSION: &str = "2024-04-13";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ConnectionKind {
    EventHub,
    IotHub,
    EventGrid,
}

impl ConnectionKind {
    pub const ALL: [Self; 3] = [Self::EventHub, Self::IotHub, Self::EventGrid];

    fn name(self) -> &'static str {
        match self {
            Self::EventHub => "EventHub",
            Self::IotHub => "IotHub",
            Self::EventGrid => "EventGrid",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TemplateKind {
    Bicep,
    Arm,
    AzureCli,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DataConnection {
    pub kind: ConnectionKind,
    pub name: String,
    pub cluster: String,
    pub database: String,
    pub resource_group: String,
    pub location: String,
    /// The event hub, or the hub Event Grid delivers to.
    pub event_hub_id: String,
    pub iot_hub_id: String,
    pub shared_access_policy: String,
    pub storage_account_id: String,
    pub consumer_group: String,
    pub table: String,
    pub mapping: String,
    pub format: String,
    /// A resource id; empty to sign in with keys.
    pub managed_identity_id: String,
    /// Event Grid only: every file starts with a header line.
    pub skip_header: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ConnectionIssue {
    MissingName,
    MissingCluster,
    MissingDatabase,
    MissingConsumerGroup,
    BadEventHubId,
    BadIotHubId,
    MissingSharedAccessPolicy,
    BadStorageAccountId,
    BadManagedIdentityId,
    MissingFormat,
    /// JSON and Avro events need a mapping stored on the table.
    MissingMapping,
    /// Without a table every event must name its own.
    NoTable,
}

impl ConnectionIssue {
    pub fn is_fatal(self) -> bool {
        self != Self::NoTable
    }
}

fn is_resource(id: &str, kind: &str) -> bool {
    let id = id.trim().to_ascii_lowercase();
    id.starts_with("/subscriptions/")
        && id.contains(&format!("/providers/{}/", kind.to_ascii_lowercase()))
        && !id.contains(char::is_whitespace)
}

impl DataConnection {
    pub fn issues(&self) -> Vec<ConnectionIssue> {
        let mut out = Vec::new();
        for (value, issue) in [
            (&self.name, ConnectionIssue::MissingName),
            (&self.cluster, ConnectionIssue::MissingCluster),
            (&self.database, ConnectionIssue::MissingDatabase),
            (&self.consumer_group, ConnectionIssue::MissingConsumerGroup),
            (&self.format, ConnectionIssue::MissingFormat),
        ] {
            if value.trim().is_empty() {
                out.push(issue);
            }
        }
        let hub = self.kind != ConnectionKind::IotHub;
        if hub && !is_resource(&self.event_hub_id, "Microsoft.EventHub/namespaces") {
            out.push(ConnectionIssue::BadEventHubId);
        }
        match self.kind {
            ConnectionKind::IotHub => {
                if !is_resource(&self.iot_hub_id, "Microsoft.Devices/IotHubs") {
                    out.push(ConnectionIssue::BadIotHubId);
                }
                if self.shared_access_policy.trim().is_empty() {
                    out.push(ConnectionIssue::MissingSharedAccessPolicy);
                }
            }
            ConnectionKind::EventGrid => {
                if !is_resource(
                    &self.storage_account_id,
                    "Microsoft.Storage/storageAccounts",
                ) {
                    out.push(ConnectionIssue::BadStorageAccountId);
                }
            }
            ConnectionKind::EventHub => {}
        }
        let identity = self.managed_identity_id.trim();
        if !identity.is_empty() && !identity.starts_with("/subscriptions/") {
            out.push(ConnectionIssue::BadManagedIdentityId);
        }
        if self.table.trim().is_empty() {
            out.push(ConnectionIssue::NoTable);
        } else if self.mapping.trim().is_empty()
            && ["json", "multijson", "singlejson", "avro", "apacheavro"]
                .contains(&self.format.trim().to_ascii_lowercase().as_str())
        {
            out.push(ConnectionIssue::MissingMapping);
        }
        out
    }

    fn properties(&self) -> Map<String, Value> {
        let mut out = Map::new();
        let mut set = |name: &str, value: &str| {
            if !value.trim().is_empty() {
                out.insert(name.to_string(), json!(value.trim()));
            }
        };
        match self.kind {
            ConnectionKind::EventHub => set("eventHubResourceId", &self.event_hub_id),
            ConnectionKind::IotHub => {
                set("iotHubResourceId", &self.iot_hub_id);
                set("sharedAccessPolicyName", &self.shared_access_policy);
            }
            ConnectionKind::EventGrid => {
                set("storageAccountResourceId", &self.storage_account_id);
                set("eventHubResourceId", &self.event_hub_id);
                set("blobStorageEventType", "Microsoft.Storage.BlobCreated");
            }
        }
        set("consumerGroup", &self.consumer_group);
        set("tableName", &self.table);
        set("mappingRuleName", &self.mapping);
        set("dataFormat", &self.format.trim().to_ascii_uppercase());
        // An IoT hub connection signs in with its access policy only.
        if self.kind != ConnectionKind::IotHub {
            set("managedIdentityResourceId", &self.managed_identity_id);
        }
        if self.kind == ConnectionKind::EventGrid {
            out.insert("ignoreFirstRecord".into(), json!(self.skip_header));
        }
        out
    }

    pub fn template(&self, kind: TemplateKind) -> String {
        let trimmed = [&self.cluster, &self.database, &self.name].map(|part| part.trim());
        let full_name = trimmed.join("/");
        match kind {
            TemplateKind::Arm => {
                let template = json!({
                    "$schema": "https://schema.management.azure.com/schemas/2019-04-01/deploymentTemplate.json#",
                    "contentVersion": "1.0.0.0",
                    "resources": [{
                        "type": "Microsoft.Kusto/clusters/databases/dataConnections",
                        "apiVersion": API_VERSION,
                        "name": arm_text(&full_name),
                        "location": arm_text(self.location.trim()),
                        "kind": self.kind.name(),
                        "properties": self
                            .properties()
                            .into_iter()
                            .map(|(key, value)| {
                                let value = value.as_str().map(|v| json!(arm_text(v))).unwrap_or(value);
                                (key, value)
                            })
                            .collect::<Map<_, _>>(),
                    }],
                });
                serde_json::to_string_pretty(&template).unwrap_or_default()
            }
            TemplateKind::Bicep => {
                let mut out = format!(
                    "resource dataConnection 'Microsoft.Kusto/clusters/databases/dataConnections@{API_VERSION}' = {{\n  name: {}\n  location: {}\n  kind: '{}'\n  properties: {{\n",
                    bicep_text(&full_name),
                    bicep_text(self.location.trim()),
                    self.kind.name()
                );
                for (key, value) in self.properties() {
                    let value = value.as_str().map_or(value.to_string(), bicep_text);
                    out.push_str(&format!("    {key}: {value}\n"));
                }
                out.push_str("  }\n}\n");
                out
            }
            TemplateKind::AzureCli => self.azure_cli(),
        }
    }

    fn azure_cli(&self) -> String {
        let verb = match self.kind {
            ConnectionKind::EventHub => "event-hub",
            ConnectionKind::IotHub => "iot-hub",
            ConnectionKind::EventGrid => "event-grid",
        };
        let mut out = format!("az kusto data-connection {verb} create");
        let mut arg = |name: &str, value: &str| {
            let value = value.trim();
            if !value.is_empty() {
                out.push_str(&format!(
                    " \\\n  --{name} '{}'",
                    value.replace('\'', r"'\''")
                ));
            }
        };
        arg("resource-group", &self.resource_group);
        arg("cluster-name", &self.cluster);
        arg("database-name", &self.database);
        arg("name", &self.name);
        arg("location", &self.location);
        match self.kind {
            ConnectionKind::EventHub => arg("event-hub-resource-id", &self.event_hub_id),
            ConnectionKind::IotHub => {
                arg("iot-hub-resource-id", &self.iot_hub_id);
                arg("shared-access-policy-name", &self.shared_access_policy);
            }
            ConnectionKind::EventGrid => {
                arg("storage-account-resource-id", &self.storage_account_id);
                arg("event-hub-resource-id", &self.event_hub_id);
                arg("blob-storage-event-type", "Microsoft.Storage.BlobCreated");
                arg(
                    "ignore-first-record",
                    if self.skip_header { "true" } else { "false" },
                );
            }
        }
        arg("consumer-group", &self.consumer_group);
        arg("table-name", &self.table);
        arg("mapping-rule-name", &self.mapping);
        arg("data-format", &self.format.trim().to_ascii_uppercase());
        out
    }
}

/// ARM reads a value starting with `[` as an expression.
fn arm_text(value: &str) -> String {
    if value.starts_with('[') {
        format!("[{value}")
    } else {
        value.to_string()
    }
}

fn bicep_text(value: &str) -> String {
    let escaped = value
        .replace('\\', "\\\\")
        .replace('\'', "\\'")
        .replace("${", "\\${")
        .replace('\n', "\\n")
        .replace('\r', "\\r");
    format!("'{escaped}'")
}

#[cfg(test)]
mod tests {
    use super::*;

    const HUB: &str =
        "/subscriptions/0/resourceGroups/g/providers/Microsoft.EventHub/namespaces/n/eventhubs/h";

    fn connection(kind: ConnectionKind) -> DataConnection {
        DataConnection {
            kind,
            name: "c".into(),
            cluster: "cl".into(),
            database: "my ${db}".into(),
            resource_group: "g".into(),
            location: "westus".into(),
            event_hub_id: HUB.into(),
            iot_hub_id: "/subscriptions/0/resourceGroups/g/providers/Microsoft.Devices/IotHubs/i"
                .into(),
            shared_access_policy: "p".into(),
            storage_account_id:
                "/subscriptions/0/resourceGroups/g/providers/Microsoft.Storage/storageAccounts/s"
                    .into(),
            consumer_group: "$Default".into(),
            table: "it's".into(),
            mapping: "m".into(),
            format: "json".into(),
            managed_identity_id: String::new(),
            skip_header: true,
        }
    }

    #[test]
    fn each_kind_names_its_own_resources() {
        for (kind, has, has_not) in [
            (
                ConnectionKind::EventHub,
                "eventHubResourceId",
                "iotHubResourceId",
            ),
            (
                ConnectionKind::IotHub,
                "sharedAccessPolicyName",
                "eventHubResourceId",
            ),
            (
                ConnectionKind::EventGrid,
                "ignoreFirstRecord",
                "iotHubResourceId",
            ),
        ] {
            let connection = connection(kind);
            assert_eq!(connection.issues(), []);
            for template in [TemplateKind::Arm, TemplateKind::Bicep] {
                let text = connection.template(template);
                assert!(text.contains(has) && !text.contains(has_not), "{text}");
            }
        }
    }

    #[test]
    fn values_are_quoted_for_each_language() {
        let mut connection = connection(ConnectionKind::EventHub);
        connection.table = "[x] it's".into();
        let bicep = connection.template(TemplateKind::Bicep);
        assert!(bicep.contains(r"name: 'cl/my \${db}/c'"), "{bicep}");
        assert!(bicep.contains(r"tableName: '[x] it\'s'"), "{bicep}");
        let arm: Value = serde_json::from_str(&connection.template(TemplateKind::Arm)).unwrap();
        assert_eq!(arm["resources"][0]["properties"]["tableName"], "[[x] it's");
        let cli = connection.template(TemplateKind::AzureCli);
        assert!(cli.contains(r"--table-name '[x] it'\''s'"), "{cli}");
        assert!(cli.contains("--consumer-group '$Default'"), "{cli}");
    }

    #[test]
    fn missing_parts_are_named() {
        let mut connection = connection(ConnectionKind::EventGrid);
        connection.event_hub_id = "hub".into();
        connection.storage_account_id = HUB.into();
        connection.mapping.clear();
        assert_eq!(
            connection.issues(),
            [
                ConnectionIssue::BadEventHubId,
                ConnectionIssue::BadStorageAccountId,
                ConnectionIssue::MissingMapping
            ]
        );
        connection.table.clear();
        assert!(connection.issues().contains(&ConnectionIssue::NoTable));
        assert!(!ConnectionIssue::NoTable.is_fatal());
    }
}
