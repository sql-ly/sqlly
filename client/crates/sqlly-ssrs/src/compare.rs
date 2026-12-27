//! Two places with reports side by side: servers, folders, or one of each.

use std::collections::BTreeMap;

use futures::StreamExt;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::error::{Result, SsrsError};
use crate::library::{Library, Wanted};
use crate::model::{CatalogItem, ItemKind, path_key};
use crate::report::in_scope;
use crate::say;
use crate::state::{
    Difference, ItemState, differences, password_not_compared, read_state, same_subscription,
};
use crate::text::Text;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Side {
    OnlyLeft,
    OnlyRight,
    Different,
    Same,
    /// One side could not be read, so nothing is claimed.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Compared {
    pub path: String,
    pub kind: ItemKind,
    pub side: Side,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub differences: Vec<Difference>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<Text>,
}

pub async fn compare(
    left: &dyn Library,
    right: &dyn Library,
    scope: &[String],
    wanted: Wanted,
    cancel: &CancellationToken,
    progress: &(dyn Fn(usize, usize) + Send + Sync),
) -> Result<Vec<Compared>> {
    let index = |items: Vec<CatalogItem>| -> BTreeMap<String, CatalogItem> {
        items
            .into_iter()
            .filter(|i| in_scope(&i.path, scope))
            .map(|i| (path_key(&i.path), i))
            .collect()
    };
    let (a, b) = futures::try_join!(left.list(), right.list())?;
    let (a, b) = (index(a), index(b));
    let portals = (
        left.portal_items().await.unread(),
        right.portal_items().await.unread(),
    );
    let mut keys: Vec<&String> = a.keys().chain(b.keys()).collect();
    keys.sort();
    keys.dedup();
    let total = keys.len();
    let mut out = Vec::with_capacity(total);
    let mut rows = futures::stream::iter(keys)
        .map(|key| {
            let pair = (a.get(key), b.get(key));
            let portals = &portals;
            async move {
                match pair {
                    (Some(l), Some(r)) => compare_item(left, right, l, r, wanted).await,
                    (Some(l), None) => Ok(alone(l, Side::OnlyLeft, &portals.1)),
                    (None, Some(r)) => Ok(alone(r, Side::OnlyRight, &portals.0)),
                    (None, None) => Err(SsrsError::Protocol("an item vanished".into())),
                }
            }
        })
        .buffered(4);
    while let Some(row) = rows.next().await {
        if cancel.is_cancelled() {
            return Err(SsrsError::Cancelled);
        }
        out.push(row?);
        progress(out.len(), total);
    }
    drop(rows);
    // Neither side may have listed what the portal alone knows.
    if let Some(why) = portals.0.or(portals.1) {
        out.push(Compared {
            note: Some(why),
            ..row(&CatalogItem::new("/", ItemKind::Unknown), Side::Unknown)
        });
    }
    Ok(out)
}

/// On one side only, unless the other could not say.
fn alone(item: &CatalogItem, side: Side, other_unread: &Option<Text>) -> Compared {
    match other_unread {
        Some(why) if item.kind.is_rest_only() => Compared {
            note: Some(why.clone()),
            ..row(item, Side::Unknown)
        },
        _ => row(item, side),
    }
}

fn row(item: &CatalogItem, side: Side) -> Compared {
    Compared {
        path: item.path.clone(),
        kind: item.kind,
        side,
        differences: Vec::new(),
        note: None,
    }
}

async fn compare_item(
    left: &dyn Library,
    right: &dyn Library,
    l: &CatalogItem,
    r: &CatalogItem,
    wanted: Wanted,
) -> Result<Compared> {
    if l.kind != r.kind {
        return Ok(Compared {
            note: Some(say!(
                "compare.kinds",
                "different kinds under one name: {left} and {right}",
                left = l.kind,
                right = r.kind
            )),
            ..row(l, Side::Different)
        });
    }
    if l.kind == ItemKind::Folder && !wanted.security {
        return Ok(row(l, Side::Same));
    }
    if !l.kind.can_transfer() {
        return Ok(Compared {
            note: Some(say!(
                "compare.not_compared",
                "items of this kind are not compared: {kind}",
                kind = l.kind
            )),
            ..row(l, Side::Unknown)
        });
    }
    let states = futures::join!(read_state(left, l, wanted), read_state(right, r, wanted));
    let (a, b) = match states {
        (Ok(a), Ok(b)) => (a, b),
        (Err(e), _) | (_, Err(e)) if e.is_fatal_for_server() => return Err(e),
        (Err(e), _) | (_, Err(e)) => {
            return Ok(Compared {
                note: Some(e.text()),
                ..row(l, Side::Unknown)
            });
        }
    };
    let mut found = differences(&a, &b, l.kind);
    let mut only_file = false;
    // One direction misses what only the right side has, unless the left is a
    // plain file that says nothing about it.
    for extra in differences(&b, &a, l.kind) {
        let silent = match extra {
            Difference::DataSources => a.settings.data_sources.is_empty(),
            Difference::Datasets => a.settings.datasets.is_empty(),
            Difference::Parameters => a.settings.parameters.is_empty(),
            Difference::Link => a.settings.link.is_none(),
            _ => false,
        };
        only_file |= silent;
        if !silent && !found.contains(&extra) {
            found.push(extra);
        }
    }
    if on_off_differs(&a, &b) && !found.contains(&Difference::Subscriptions) {
        found.push(Difference::Subscriptions);
    }
    let subscriptions = |s: &ItemState| s.settings.subscriptions.clone().unwrap_or_default();
    let note = if password_not_compared(&a, &b) {
        Some(say!(
            "compare.password_unknown",
            "a password in a connection string could not be compared"
        ))
    } else if only_file {
        Some(say!(
            "compare.only_file",
            "only the file was compared; it does not say how the item is set up"
        ))
    } else if [&a, &b]
        .iter()
        .any(|s| subscriptions(s).iter().any(|s| s.data_driven))
    {
        Some(say!(
            "compare.data_driven",
            "the query of a data-driven subscription is not compared"
        ))
    } else {
        None
    };
    found.sort_unstable();
    Ok(Compared {
        side: if found.is_empty() {
            Side::Same
        } else {
            Side::Different
        },
        differences: found,
        note,
        ..row(l, Side::Same)
    })
}

/// A copy that is off is no difference to a plan, but it is one to a reader.
fn on_off_differs(a: &ItemState, b: &ItemState) -> bool {
    let all = |s: &ItemState| s.settings.subscriptions.clone().unwrap_or_default();
    let others = all(b);
    all(a).iter().any(|s| {
        let same: Vec<_> = others.iter().filter(|o| same_subscription(s, o)).collect();
        !same.is_empty() && same.iter().all(|o| o.active != s.active)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::folder::FolderLibrary;

    #[tokio::test]
    async fn folders_side_by_side() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        for (dir, name, text) in [
            (&a, "Same.rdl", "<Report>\n</Report>"),
            (&b, "same.rdl", "<Report>\r\n</Report>"),
            (&a, "Changed.rdl", "<Report>1</Report>"),
            (&b, "Changed.rdl", "<Report>2</Report>"),
            (&a, "Left.rdl", "<Report/>"),
            (&b, "Right.rdl", "<Report/>"),
        ] {
            std::fs::write(dir.path().join(name), text).unwrap();
        }
        let left = FolderLibrary::open(a.path()).unwrap();
        let right = FolderLibrary::open(b.path()).unwrap();
        let rows = compare(
            &left,
            &right,
            &[],
            Wanted::default(),
            &CancellationToken::new(),
            &|_, _| {},
        )
        .await
        .unwrap();
        let found: Vec<_> = rows.iter().map(|r| (r.path.as_str(), r.side)).collect();
        assert_eq!(
            found,
            [
                ("/Changed", Side::Different),
                ("/Left", Side::OnlyLeft),
                ("/Right", Side::OnlyRight),
                ("/Same", Side::Same)
            ]
        );
    }
}
