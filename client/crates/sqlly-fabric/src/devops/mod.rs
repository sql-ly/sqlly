//! Git status and sync, deployment checks, jobs and alerts.

pub mod alerts;
pub mod deploy;
pub mod git;
pub mod repoint;
pub mod report;
pub mod runs;
pub mod sample;
pub mod schedule_edit;
pub mod variables;
pub mod warehouse_schema;

use crate::definition::{DecodedDefinition, decode_definition};
use crate::model::{Inventory, Item, ListingFailure, ResourceKey};
use crate::rest::{ApiError, FabricClient, FabricTransport, Sleeper};

/// Why a confirmed change was not sent, or how sending it failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SendError {
    /// What the user reviewed is no longer what Fabric reports. Nothing was
    /// sent.
    ChangedSinceReview,
    Api(ApiError),
}

impl From<ApiError> for SendError {
    fn from(e: ApiError) -> Self {
        Self::Api(e)
    }
}

impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ChangedSinceReview => {
                f.write_str("Fabric changed since this was reviewed, so nothing was sent")
            }
            Self::Api(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for SendError {}

/// Whether a failed send may still have reached Fabric and done its work.
pub fn may_have_been_applied(e: &ApiError) -> bool {
    match e {
        ApiError::Transport(_)
        | ApiError::InvalidResponse(_)
        | ApiError::OperationPending { .. } => true,
        // 408: a proxy gave up waiting for the service.
        ApiError::Http { status, .. } => *status >= 500 || *status == 408,
        _ => false,
    }
}

/// Whether Fabric took a change on and then reported that it failed. Such a
/// change can be in place in part: a warehouse deployment, for one, runs its
/// statements without a transaction.
/// <https://learn.microsoft.com/fabric/data-warehouse/deploy-pipelines>
pub fn failed_after_start(e: &ApiError) -> bool {
    matches!(e, ApiError::OperationFailed { .. })
}

/// The error of the read that comes before a change. Nothing was sent yet, so
/// it must not pass for a change whose answer was lost.
pub(crate) fn not_sent(e: ApiError) -> ApiError {
    if may_have_been_applied(&e) {
        ApiError::NotSent {
            message: format!("the current state could not be read: {e}"),
        }
    } else {
        e
    }
}

/// Definitions one check reads at most.
pub const MAX_DEFINITIONS: usize = 200;
const DEFINITION_CONCURRENCY: usize = 5;
const MAX_PART_BYTES: usize = 5 * 1024 * 1024;

/// What a check over many items could not look at. Shown with its result, so
/// a partial check never looks like a full one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Coverage {
    /// Items whose definition was read.
    pub read: usize,
    /// Items, or whole workspaces, that could not be read.
    pub unread: Vec<(String, ListingFailure)>,
    /// Items left out because of [`MAX_DEFINITIONS`].
    pub left_out: usize,
}

impl Coverage {
    pub fn is_partial(&self) -> bool {
        !self.unread.is_empty() || self.left_out > 0
    }

    /// Names the workspaces whose items could not even be listed.
    fn add_unlisted(&mut self, inv: &Inventory, workspaces: &[String]) {
        self.unread.extend(
            inv.failed_workspaces
                .iter()
                .filter(|w| workspaces.contains(&w.id))
                .map(|w| (w.name.clone(), w.kind)),
        );
    }
}

impl<T: FabricTransport + ?Sized, S: Sleeper + ?Sized> FabricClient<'_, T, S> {
    async fn read_items(
        &self,
        items: &[&Item],
        mut on_each: impl FnMut(usize, usize),
    ) -> (Vec<(Item, DecodedDefinition)>, Coverage) {
        let wanted = &items[..items.len().min(MAX_DEFINITIONS)];
        let keys: Vec<ResourceKey> = wanted.iter().map(|i| i.key.clone()).collect();
        let mut done = 0;
        let replies = self
            .get_definitions(&keys, DEFINITION_CONCURRENCY, |_, _| {
                done += 1;
                on_each(done, keys.len());
            })
            .await;
        let mut coverage = Coverage {
            left_out: items.len() - wanted.len(),
            ..Default::default()
        };
        let mut out = Vec::new();
        for (key, reply) in replies {
            let Some(item) = wanted.iter().find(|i| i.key == key) else {
                continue;
            };
            match reply {
                Ok(raw) => {
                    coverage.read += 1;
                    out.push((Item::clone(item), decode_definition(&raw, MAX_PART_BYTES)));
                }
                Err(e) => coverage
                    .unread
                    .push((item.display_name.clone(), e.listing_failure())),
            }
        }
        (out, coverage)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ItemType;
    use crate::test_support::{FakeTransport, NoSleep, reply, run};

    #[test]
    fn a_gateway_that_gave_up_may_have_passed_the_change_on() {
        let http = |status| ApiError::Http {
            status,
            error_code: None,
            message: String::new(),
            request_id: None,
        };
        assert!(may_have_been_applied(&http(408)));
        assert!(may_have_been_applied(&http(504)));
        assert!(!may_have_been_applied(&http(409)));
        assert!(!may_have_been_applied(&not_sent(http(504))));
        assert!(!failed_after_start(&not_sent(http(504))));
        assert!(failed_after_start(&ApiError::OperationFailed {
            message: String::new()
        }));
        assert_eq!(not_sent(http(409)), http(409));
    }

    #[test]
    fn a_partial_check_says_so() {
        let http = FakeTransport::always(reply(
            403,
            r#"{"errorCode":"InsufficientPrivileges","message":"no"}"#,
        ));
        let client = FabricClient::new(&http, &NoSleep, "t");
        let item = Item {
            key: ResourceKey {
                workspace_id: "ws".into(),
                item_id: "m".into(),
            },
            item_type: ItemType::SemanticModel,
            display_name: "Sales".into(),
            description: None,
            folder_id: None,
        };
        let (read, coverage) = run(client.read_items(&[&item], |_, _| {}));
        assert!(read.is_empty());
        assert!(coverage.is_partial());
        assert_eq!(
            coverage.unread,
            [("Sales".to_string(), ListingFailure::NoAccess)]
        );
    }
}
