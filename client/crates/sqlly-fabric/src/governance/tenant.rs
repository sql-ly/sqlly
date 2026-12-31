//! The tenant's settings, as `GET /v1/admin/tenantsettings` lists them.
//! Fabric administrators only; 25 requests a minute.
//! <https://learn.microsoft.com/en-us/rest/api/fabric/admin/tenants/list-tenant-settings>

use serde::Serialize;
use serde_json::Value;

use super::{CallFailure, Pages};
use crate::rest::{
    ApiError, FabricClient, FabricTransport, Page, Sleeper, json_str, non_empty, parse_page,
    required_str,
};

/// Who a setting is on for.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub enum SwitchState {
    #[default]
    Off,
    Everyone,
    /// On for some: only `only`, or everyone, without `except`. Whether a
    /// given person is in one of the groups is not known here.
    Groups {
        only: Vec<String>,
        except: Vec<String>,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct TenantSwitch {
    pub name: String,
    pub title: String,
    pub group: Option<String>,
    pub state: SwitchState,
    /// A capacity, domain or workspace administrator may have set it
    /// differently for their part of the tenant.
    pub overridable: bool,
}

impl TenantSwitch {
    /// Whether this is the setting documented as `title`. Previews carry a
    /// "(preview)" suffix, which comes and goes.
    pub fn has_title(&self, title: &str) -> bool {
        fn plain(s: &str) -> String {
            let lower = s.trim().to_lowercase();
            lower
                .strip_suffix("(preview)")
                .unwrap_or(&lower)
                .trim()
                .to_string()
        }
        plain(&self.title) == plain(title)
    }

    pub fn matches(&self, needle: &str) -> bool {
        let needle = needle.trim().to_lowercase();
        [&self.title, &self.name]
            .into_iter()
            .chain(self.group.as_ref())
            .any(|s| s.to_lowercase().contains(&needle))
    }
}

pub fn parse_tenant_switches(body: &str) -> Result<Page<TenantSwitch>, ApiError> {
    parse_page(body, |v| {
        let name = required_str(v, "settingName")?;
        let enabled = v
            .get("enabled")
            .and_then(Value::as_bool)
            .ok_or_else(|| ApiError::InvalidResponse(format!("setting {name} has no state")))?;
        let groups = |key: &str| -> Vec<String> {
            v.get(key)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|g| {
                    non_empty(json_str(g, "name")).or_else(|| non_empty(json_str(g, "graphId")))
                })
                .collect()
        };
        let (only, except) = (
            groups("enabledSecurityGroups"),
            groups("excludedSecurityGroups"),
        );
        let on = |key: &str| v.get(key).and_then(Value::as_bool).unwrap_or(false);
        Ok(TenantSwitch {
            title: non_empty(json_str(v, "title")).unwrap_or_else(|| name.clone()),
            name,
            group: non_empty(json_str(v, "tenantSettingGroup")),
            state: match enabled {
                false => SwitchState::Off,
                true if only.is_empty() && except.is_empty() => SwitchState::Everyone,
                true => SwitchState::Groups { only, except },
            },
            overridable: on("delegateToCapacity")
                || on("delegateToDomain")
                || on("delegateToWorkspace"),
        })
    })
}

impl<T: FabricTransport + ?Sized, S: Sleeper + ?Sized> FabricClient<'_, T, S> {
    pub async fn list_tenant_switches(&self) -> Result<Pages<TenantSwitch>, CallFailure> {
        self.list_explained(
            format!("{}/admin/tenantsettings", self.base()),
            parse_tenant_switches,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_turn_an_enabled_setting_into_a_partial_one() {
        let page = parse_tenant_switches(
            r#"{"value":[
              {"settingName":"A","title":"Certification","enabled":true},
              {"settingName":"B","title":"Create Datamarts (Preview)","enabled":true,"delegateToCapacity":true,
               "enabledSecurityGroups":[{"graphId":"g","name":"Makers"}],
               "excludedSecurityGroups":[{"graphId":"x"}]},
              {"settingName":"C","enabled":false,"enabledSecurityGroups":[{"graphId":"g","name":"Makers"}]}
            ]}"#,
        )
        .unwrap();
        assert_eq!(page.items[0].state, SwitchState::Everyone);
        assert_eq!(
            page.items[1].state,
            SwitchState::Groups {
                only: vec!["Makers".into()],
                except: vec!["x".into()]
            }
        );
        assert!(page.items[1].overridable);
        assert!(page.items[1].has_title("Create datamarts"));
        assert_eq!(page.items[2].state, SwitchState::Off);
        assert_eq!(page.items[2].title, "C");
    }

    #[test]
    fn a_setting_without_a_state_is_not_read_as_off() {
        assert!(parse_tenant_switches(r#"{"value":[{"settingName":"A"}]}"#).is_err());
    }
}
