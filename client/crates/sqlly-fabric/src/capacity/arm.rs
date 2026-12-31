//! Pausing and resuming capacities through Azure Resource Manager.
//! <https://learn.microsoft.com/en-us/rest/api/microsoftfabric/fabric-capacities/suspend>
//!
//! These calls need an Azure token, not a Fabric one, and the Azure
//! permission `Microsoft.Fabric/capacities/suspend/action` or
//! `…/resume/action`. Being a Fabric capacity admin is not enough.

use serde::Serialize;
use serde_json::Value;

use crate::devops::{may_have_been_applied, not_sent};
use crate::plane::Plane;
use crate::rest::{
    ApiError, FabricClient, FabricTransport, Listing, Method, Page, Sleeper, encode_path_segment,
    json_str, non_empty,
};
use crate::write_plan::{ConfirmedWrite, WritePlan, WriteRisk};

const CAPACITY_API: &str = "2023-11-01";
const SUBSCRIPTION_API: &str = "2022-12-01";
/// State reads after a pause or resume, five seconds apart.
const MAX_STATE_READS: usize = 36;
const STATE_READ_SECS: u64 = 5;
/// State reads that show no change before a lost answer counts as an error.
const LOST_ANSWER_READS: usize = 6;

/// A Fabric capacity as an Azure resource.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ArmCapacity {
    /// `/subscriptions/…/providers/Microsoft.Fabric/capacities/{name}`.
    pub id: String,
    pub name: String,
    /// Azure region name.
    pub location: String,
    pub sku: String,
    /// `Active`, `Paused`, `Pausing` and so on.
    pub state: String,
}

impl ArmCapacity {
    pub fn is_paused(&self) -> bool {
        self.state.eq_ignore_ascii_case("Paused") || self.state.eq_ignore_ascii_case("Suspended")
    }

    pub fn is_active(&self) -> bool {
        self.state.eq_ignore_ascii_case("Active")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerAction {
    Pause,
    Resume,
}

/// The parts of a capacity's resource id, checked: the id comes from a
/// reply and becomes the URL of a write.
fn resource_path(id: &str) -> Result<String, ApiError> {
    let bad = || ApiError::InvalidResponse("not the Azure id of a Fabric capacity".into());
    let parts: Vec<&str> = id.trim_start_matches('/').split('/').collect();
    let [subs, sub, groups, group, providers, provider, kind, name] = parts[..] else {
        return Err(bad());
    };
    let fixed = [
        (subs, "subscriptions"),
        (groups, "resourceGroups"),
        (providers, "providers"),
        (provider, "Microsoft.Fabric"),
        (kind, "capacities"),
    ];
    let name_ok = (3..=63).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_uppercase() || b.is_ascii_digit());
    let sub_ok = sub.len() == 36 && sub.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-');
    if fixed.iter().any(|(a, b)| !a.eq_ignore_ascii_case(b))
        || !name_ok
        || !sub_ok
        || matches!(group, "" | "." | "..")
    {
        return Err(bad());
    }
    Ok(format!(
        "/subscriptions/{sub}/resourceGroups/{}/providers/Microsoft.Fabric/capacities/{name}",
        encode_path_segment(group)
    ))
}

fn capacity_url(id: &str, action: &str) -> Result<String, ApiError> {
    Ok(format!(
        "{}{}{action}?api-version={CAPACITY_API}",
        Plane::Arm.base_url().trim_end_matches('/'),
        resource_path(id)?
    ))
}

/// The change, ready to show and confirm. A pause stops everyone's work and
/// bills committed usage at once, so it is high risk; a resume starts the
/// capacity's hourly price again.
pub fn plan(capacity: &ArmCapacity, action: PowerAction) -> Result<WritePlan, ApiError> {
    let (operation, path, risk) = match action {
        PowerAction::Pause => ("capacity_pause", "/suspend", WriteRisk::High),
        PowerAction::Resume => ("capacity_resume", "/resume", WriteRisk::Medium),
    };
    Ok(WritePlan {
        operation,
        plane: Plane::Arm,
        method: Method::Post,
        url: capacity_url(&capacity.id, path)?,
        body: None,
        target: capacity.name.clone(),
        risk,
    })
}

fn parse_capacity(v: &Value) -> Option<ArmCapacity> {
    let nested = |outer: &str, key: &str| v.get(outer).and_then(|o| json_str(o, key));
    Some(ArmCapacity {
        id: non_empty(json_str(v, "id"))?,
        name: non_empty(json_str(v, "name"))?,
        location: json_str(v, "location").unwrap_or_default(),
        sku: nested("sku", "name").unwrap_or_default(),
        state: nested("properties", "state").unwrap_or_default(),
    })
}

/// An Azure list: `{value: […], nextLink}`.
fn parse_list<U>(body: &str, one: impl Fn(&Value) -> Option<U>) -> Result<Page<U>, ApiError> {
    let v: Value =
        serde_json::from_str(body).map_err(|e| ApiError::InvalidResponse(e.to_string()))?;
    let items = v
        .get("value")
        .and_then(Value::as_array)
        .ok_or_else(|| ApiError::InvalidResponse("Azure list without a value".into()))?;
    Ok(Page {
        items: items.iter().filter_map(one).collect(),
        continuation_token: None,
        continuation_uri: non_empty(json_str(&v, "nextLink")),
    })
}

impl<T: FabricTransport + ?Sized, S: Sleeper + ?Sized> FabricClient<'_, T, S> {
    /// The Azure resource id of a capacity, from Fabric (`GET
    /// /v1/capacities/{id}`). `None` for a capacity that is no Azure
    /// resource, such as a trial.
    pub async fn get_capacity_azure_id(
        &self,
        capacity_id: &str,
    ) -> Result<Option<String>, ApiError> {
        let url = format!(
            "{}/capacities/{}",
            self.base(),
            encode_path_segment(capacity_id)
        );
        let reply = self.retry_throttled(|| self.get_ok(&url)).await?;
        let v: Value = serde_json::from_str(&reply.body)
            .map_err(|e| ApiError::InvalidResponse(e.to_string()))?;
        Ok(non_empty(json_str(&v, "azureResourceId")))
    }
}

/// Methods for a client of [`Plane::Arm`].
impl<T: FabricTransport + ?Sized, S: Sleeper + ?Sized> FabricClient<'_, T, S> {
    /// Every Fabric capacity the account may see, over all its enabled
    /// subscriptions. A subscription that refuses is left out and makes the
    /// listing partial.
    pub async fn list_arm_capacities(&self) -> Result<Listing<ArmCapacity>, ApiError> {
        let subscriptions = self
            .list_paged(
                format!(
                    "{}/subscriptions?api-version={SUBSCRIPTION_API}",
                    self.base()
                ),
                |body| {
                    parse_list(body, |v| {
                        let enabled = json_str(v, "state").is_none_or(|s| s == "Enabled");
                        json_str(v, "subscriptionId").filter(|_| enabled)
                    })
                },
            )
            .await?;
        let mut out = Listing {
            items: Vec::new(),
            complete: subscriptions.complete,
        };
        for sub in &subscriptions.items {
            let url = format!(
                "{}/subscriptions/{}/providers/Microsoft.Fabric/capacities?api-version={CAPACITY_API}",
                self.base(),
                encode_path_segment(sub)
            );
            match self
                .list_paged(url, |body| parse_list(body, parse_capacity))
                .await
            {
                Ok(page) => {
                    out.complete &= page.complete;
                    out.items.extend(page.items);
                }
                Err(ApiError::Forbidden { .. } | ApiError::NotFound { .. }) => {
                    out.complete = false;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(out)
    }

    pub async fn get_arm_capacity(&self, id: &str) -> Result<ArmCapacity, ApiError> {
        let url = capacity_url(id, "")?;
        let reply = self.retry_throttled(|| self.get_ok(&url)).await?;
        serde_json::from_str::<Value>(&reply.body)
            .ok()
            .as_ref()
            .and_then(parse_capacity)
            .ok_or_else(|| ApiError::InvalidResponse("not a capacity".into()))
    }

    /// Sends a confirmed pause or resume, then reads the capacity until it
    /// has settled. `Ok` holds the last state read: when it is not the
    /// wanted one, Azure accepted the change and is still working on it.
    ///
    /// Nothing is sent when the capacity is not as `capacity`, which the user
    /// reviewed. After a lost answer the state decides; the error is returned
    /// only when no change shows.
    pub async fn change_power(
        &self,
        capacity: &ArmCapacity,
        action: PowerAction,
        write: ConfirmedWrite,
    ) -> Result<ArmCapacity, ApiError> {
        let now = self
            .get_arm_capacity(&capacity.id)
            .await
            .map_err(not_sent)?;
        if now.sku != capacity.sku || !now.state.eq_ignore_ascii_case(&capacity.state) {
            return Err(ApiError::NotSent {
                message: format!(
                    "{} changed since this was reviewed (now {}, {})",
                    now.name, now.sku, now.state
                ),
            });
        }
        // The Location of a 202 is an Azure operation that may answer without
        // a body, so the outcome is read from the capacity.
        let lost = match self.send_write_once(write).await {
            Ok(_) => None,
            Err(e) if may_have_been_applied(&e) => Some(e),
            Err(e) => return Err(e),
        };
        let mut last = now;
        let mut changed = false;
        for read in 1..=MAX_STATE_READS {
            self.sleeper.sleep_secs(STATE_READ_SECS).await;
            // A failed read must not report that the change was refused.
            if let Ok(now) = self.get_arm_capacity(&capacity.id).await {
                last = now;
                changed |= !last.state.eq_ignore_ascii_case(&capacity.state);
                let settled = match action {
                    PowerAction::Pause => last.is_paused(),
                    PowerAction::Resume => last.is_active(),
                };
                if settled {
                    break;
                }
            }
            if lost.is_some() && !changed && read >= LOST_ANSWER_READS {
                break;
            }
        }
        match lost {
            Some(e) if !changed => Err(e),
            _ => Ok(last),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rest::HttpReply;
    use crate::test_support::{FakeSleeper, FakeTransport, reply, reply_h, run};
    use crate::write_plan::Confirmation;

    const SUB: &str = "00000000-0000-0000-0000-000000000000";

    fn body(state: &str) -> String {
        format!(
            r#"{{"id":"/subscriptions/{SUB}/resourceGroups/my rg/providers/Microsoft.Fabric/capacities/f4capacity","name":"f4capacity","location":"westcentralus","sku":{{"name":"F4","tier":"Fabric"}},"properties":{{"state":"{state}"}}}}"#
        )
    }

    fn capacity() -> ArmCapacity {
        parse_capacity(&serde_json::from_str(&body("Active")).unwrap()).unwrap()
    }

    #[test]
    fn a_pause_needs_its_name_typed_and_a_resume_does_not() {
        let pause = plan(&capacity(), PowerAction::Pause).unwrap();
        assert!(pause.needs_typed_target());
        assert_eq!(
            pause.url,
            format!(
                "https://management.azure.com/subscriptions/{SUB}/resourceGroups/my%20rg/providers/Microsoft.Fabric/capacities/f4capacity/suspend?api-version=2023-11-01"
            )
        );
        let resume = plan(&capacity(), PowerAction::Resume).unwrap();
        assert!(!resume.needs_typed_target());
        assert!(resume.url.contains("/resume?"));
    }

    #[test]
    fn an_id_that_is_not_a_capacity_is_never_sent() {
        for id in [
            "",
            "/subscriptions/x/resourceGroups/g/providers/Microsoft.Fabric/capacities/abc",
            &format!(
                "/subscriptions/{SUB}/resourceGroups/../providers/Microsoft.Fabric/capacities/abc"
            ),
            &format!("/subscriptions/{SUB}/resourceGroups/g/providers/Microsoft.Sql/servers/abc"),
            &format!(
                "/subscriptions/{SUB}/resourceGroups/g/providers/Microsoft.Fabric/capacities/a?b=c"
            ),
        ] {
            assert!(resource_path(id).is_err(), "{id}");
        }
    }

    #[test]
    fn an_accepted_pause_is_read_from_the_capacity() {
        let t = FakeTransport::default();
        t.route(
            "/suspend?",
            vec![reply_h(
                202,
                &[("Location", "https://management.azure.com/op/1")],
                "",
            )],
        );
        t.route(
            "capacities/f4capacity?",
            vec![
                reply(200, &body("Active")),
                reply(500, ""),
                reply(200, &body("Pausing")),
                reply(200, &body("Paused")),
            ],
        );
        let s = FakeSleeper::default();
        let client = FabricClient::for_plane(Plane::Arm, &t, &s, "tok");
        let write = plan(&capacity(), PowerAction::Pause)
            .unwrap()
            .confirm(&Confirmation::TypedTarget("f4capacity".into()))
            .unwrap();
        let end = run(client.change_power(&capacity(), PowerAction::Pause, write)).unwrap();
        assert!(end.is_paused());
        let urls = t.urls();
        assert_eq!(urls.iter().filter(|u| u.contains("/suspend")).count(), 1);
        assert!(urls.iter().all(|u| !u.contains("/op/1")));
    }

    #[test]
    fn a_refused_pause_is_an_error_and_is_not_followed() {
        let (out, t) = pause(reply(403, ""), &["Active"]);
        assert!(matches!(out, Err(ApiError::Forbidden { .. })));
        assert_eq!(t.urls().len(), 2);
    }

    /// Pauses the reviewed active capacity; its state reads give `states`.
    fn pause(answer: HttpReply, states: &[&str]) -> (Result<ArmCapacity, ApiError>, FakeTransport) {
        let t = FakeTransport::default();
        t.route("/suspend?", vec![answer]);
        t.route(
            "capacities/f4capacity?",
            states.iter().map(|s| reply(200, &body(s))).collect(),
        );
        let s = FakeSleeper::default();
        let client = FabricClient::for_plane(Plane::Arm, &t, &s, "tok");
        let write = plan(&capacity(), PowerAction::Pause)
            .unwrap()
            .confirm(&Confirmation::TypedTarget("f4capacity".into()))
            .unwrap();
        let out = run(client.change_power(&capacity(), PowerAction::Pause, write));
        (out, t)
    }

    #[test]
    fn a_pause_whose_answer_was_lost_is_judged_by_the_state() {
        let (out, t) = pause(reply(504, ""), &["Active", "Active", "Pausing", "Paused"]);
        assert!(out.unwrap().is_paused());
        let sent = |t: &FakeTransport| t.urls().iter().filter(|u| u.contains("/suspend")).count();
        assert_eq!(sent(&t), 1);

        let (out, t) = pause(reply(504, ""), &["Active"]);
        assert!(matches!(out, Err(ApiError::Http { status: 504, .. })));
        assert_eq!(sent(&t), 1);
    }

    #[test]
    fn a_capacity_that_changed_since_the_review_is_left_alone() {
        let (out, t) = pause(reply(202, ""), &["Scaling"]);
        assert!(matches!(out, Err(ApiError::NotSent { .. })));
        assert!(t.urls().iter().all(|u| !u.contains("/suspend")));
    }

    #[test]
    fn a_trial_has_no_azure_id() {
        let t = FakeTransport::new(vec![
            reply(200, r#"{"id":"c","azureResourceId":"/subscriptions/x"}"#),
            reply(200, r#"{"id":"c"}"#),
        ]);
        let s = FakeSleeper::default();
        let client = FabricClient::new(&t, &s, "tok");
        let id = run(client.get_capacity_azure_id("c")).unwrap();
        assert_eq!(id.as_deref(), Some("/subscriptions/x"));
        assert_eq!(run(client.get_capacity_azure_id("c")).unwrap(), None);
        assert!(t.urls()[0].ends_with("/v1/capacities/c"));
    }

    #[test]
    fn a_refused_subscription_makes_the_listing_partial() {
        let t = FakeTransport::default();
        t.route(
            "subscriptions?",
            vec![reply(
                200,
                r#"{"value":[{"subscriptionId":"one","state":"Enabled"},{"subscriptionId":"two","state":"Enabled"},{"subscriptionId":"old","state":"Disabled"}]}"#,
            )],
        );
        t.route(
            "subscriptions/one/",
            vec![reply(200, &format!(r#"{{"value":[{}]}}"#, body("Active")))],
        );
        t.route("subscriptions/two/", vec![reply(403, "")]);
        let s = FakeSleeper::default();
        let client = FabricClient::for_plane(Plane::Arm, &t, &s, "tok");
        let out = run(client.list_arm_capacities()).unwrap();
        assert_eq!((out.items.len(), out.complete), (1, false));
        assert_eq!(out.items[0].sku, "F4");
        assert!(t.urls().iter().all(|u| !u.contains("/old/")));
    }
}
