//! Presence plumbing: the 20 Hz outbound coalescer and the inbound remote
//! presence table (Spec §7).

use sqlly_diagram_model::{EntityId, Point, SessionId};
use sqlly_diagram_protocol::limits::DISPLAY_NAME_MAX_BYTES;
use sqlly_diagram_protocol::wire;

use crate::engine_api::EntityPosition;

/// Server-side presence palette (same hues as the room crate's
/// `DEFAULT_PALETTE`; duplicated here because the dependency graph keeps
/// client → room unlinked).
pub const REMOTE_PALETTE: [u32; 8] = [
    0xE548_4DFF, // red
    0x46A7_58FF, // green
    0x0090_FFFF, // blue
    0xFFB2_24FF, // amber
    0x8E4E_C6FF, // purple
    0x12A5_94FF, // teal
    0xE93D_82FF, // pink
    0x6E56_CFFF, // violet
];

/// The stable presence color for a session (Spec §7: colors are assigned
/// server-side; the wire `PresenceEvent` carries no color, so clients derive
/// one deterministically from the session id).
#[must_use]
pub fn presence_color(session: SessionId) -> u32 {
    REMOTE_PALETTE[(session.as_uuid().as_u128() % REMOTE_PALETTE.len() as u128) as usize]
}

/// The last sample the coalescer sent, for change detection.
#[derive(Clone, Debug, PartialEq, Default)]
struct LastSent {
    cursor: Option<(Point, bool)>,
    selection: Vec<EntityId>,
    drag: Option<EntityPosition>,
}

/// Latest staged presence not yet sent.
#[derive(Clone, Debug, PartialEq, Default)]
struct Staged {
    cursor: Option<(Point, bool)>,
    selection: Option<Vec<EntityId>>,
    drag: Option<Option<EntityPosition>>,
}

impl Staged {
    fn is_empty(&self) -> bool {
        self.cursor.is_none() && self.selection.is_none() && self.drag.is_none()
    }
}

/// Outbound presence coalescer: stages the latest cursor/selection/drag and
/// releases at most one sample per `interval_ms` (Spec §7: 20 Hz max,
/// movement-threshold gated).
#[derive(Debug)]
pub struct OutboundPresence {
    interval_ms: u64,
    threshold_units: i64,
    next_send_ms: u64,
    next_sequence: u64,
    last_sent: LastSent,
    wire_selection: Vec<Vec<u8>>,
    staged: Staged,
}

impl OutboundPresence {
    /// A coalescer with the given rate window and movement threshold.
    #[must_use]
    pub fn new(interval_ms: u64, threshold_units: i64) -> Self {
        Self {
            interval_ms,
            threshold_units,
            next_send_ms: 0,
            next_sequence: 1,
            last_sent: LastSent::default(),
            wire_selection: Vec::new(),
            staged: Staged::default(),
        }
    }

    /// Stage a cursor move. Returns `true` when presence traffic is due (an
    /// envelope can be taken at the next slot). Sub-threshold movement with
    /// unchanged visibility is dropped — Spec §7 publishes "only when moved
    /// beyond a small threshold or visibility/selection changes".
    pub fn stage_cursor(&mut self, point: Point, visible: bool) -> bool {
        if let Some((last, last_visible)) = &self.last_sent.cursor {
            let moved = (point.x.0.saturating_sub(last.x.0))
                .abs()
                .saturating_add((point.y.0.saturating_sub(last.y.0)).abs());
            if moved < self.threshold_units && visible == *last_visible {
                // Pure jitter: keep whatever else is staged, drop the move.
                return !self.staged.is_empty();
            }
        }
        self.staged.cursor = Some((point, visible));
        true
    }

    /// Stage a selection change (always publishes at the next slot).
    pub fn stage_selection(&mut self, selection: Vec<EntityId>) {
        self.wire_selection = selection
            .iter()
            .map(|id| id.as_uuid().as_bytes().to_vec())
            .collect();
        self.staged.selection = Some(selection);
    }

    /// Stage a drag preview change (always publishes at the next slot).
    pub fn stage_drag(&mut self, drag: Option<EntityPosition>) {
        self.staged.drag = Some(drag);
    }

    /// Take the next envelope when the rate window allows and something is
    /// staged. `None` = coalesced (nothing due).
    pub fn take_envelope(&mut self, now_ms: u64) -> Option<wire::ClientEnvelope> {
        if self.staged.is_empty() || now_ms < self.next_send_ms {
            return None;
        }
        let Staged {
            cursor,
            selection,
            drag,
        } = std::mem::take(&mut self.staged);

        // Merge with the last sent state for fields this batch didn't touch.
        let cursor = cursor.or(self.last_sent.cursor);
        if let Some(new_selection) = selection {
            self.last_sent.selection = new_selection;
        }
        let drag = drag.flatten().or(self.last_sent.drag);

        self.last_sent.cursor = cursor;
        self.last_sent.drag = drag;
        self.next_send_ms = now_ms + self.interval_ms;
        let sequence = self.next_sequence;
        self.next_sequence += 1;

        Some(wire::ClientEnvelope {
            body: Some(wire::client_envelope::Body::Presence(wire::Presence {
                sequence,
                cursor: cursor.map(|(point, visible)| wire::Cursor {
                    x: point.x.0,
                    y: point.y.0,
                    visible,
                }),
                selection: self.wire_selection.clone(),
                drag_preview: drag.map(|preview| wire::EntityPosition {
                    entity_id: preview.entity.as_uuid().as_bytes().to_vec(),
                    position: Some(wire::Point {
                        x: preview.position.x.0,
                        y: preview.position.y.0,
                    }),
                }),
            })),
        })
    }

    /// The sequence number the NEXT sample will carry (test introspection).
    #[must_use]
    pub fn next_sequence(&self) -> u64 {
        self.next_sequence
    }
}

/// A remote session's live presence as the local editor renders it.
#[derive(Clone, Debug, PartialEq)]
pub struct RemotePresence {
    /// Server-stamped display name (already length-bounded by the room).
    pub display_name: String,
    /// The last sample.
    pub presence: wire::Presence,
    /// `now_ms` of the last event for this session.
    pub last_update_ms: u64,
}

impl RemotePresence {
    /// The stable color for this remote session.
    #[must_use]
    pub fn color(&self, session: SessionId) -> u32 {
        presence_color(session)
    }

    /// The remote cursor in world coordinates, when visible.
    #[must_use]
    pub fn cursor(&self) -> Option<Point> {
        let cursor = self.presence.cursor.as_ref()?;
        if cursor.visible {
            Some(Point {
                x: sqlly_diagram_model::LogicalPx(cursor.x),
                y: sqlly_diagram_model::LogicalPx(cursor.y),
            })
        } else {
            None
        }
    }
}

/// Inbound remote presence table with TTL eviction (Spec §7: cursor
/// disappears on TTL expiry; stale sequences are dropped upstream).
#[derive(Debug, Default)]
pub struct RemotePresenceTable {
    entries: Vec<(SessionId, RemotePresence)>,
}

impl RemotePresenceTable {
    /// Upsert from a `PresenceEvent`.
    pub fn apply(
        &mut self,
        session: SessionId,
        display_name: &str,
        presence: wire::Presence,
        now_ms: u64,
    ) {
        let bounded = bound_name_str(display_name);
        match self.entries.iter_mut().find(|(id, _)| *id == session) {
            Some((_, entry)) => {
                if entry.display_name != bounded {
                    entry.display_name.clear();
                    entry.display_name.push_str(bounded);
                }
                entry.presence = presence;
                entry.last_update_ms = now_ms;
            }
            None => self.entries.push((
                session,
                RemotePresence {
                    display_name: bounded.to_owned(),
                    presence,
                    last_update_ms: now_ms,
                },
            )),
        }
    }

    /// Remove a session (departed event or TTL).
    pub fn remove(&mut self, session: SessionId) -> Option<RemotePresence> {
        let position = self.entries.iter().position(|(id, _)| *id == session)?;
        Some(self.entries.remove(position).1)
    }

    /// Sessions whose last event is older than `ttl_ms`.
    pub fn expired(&self, now_ms: u64, ttl_ms: u64) -> Vec<SessionId> {
        let mut expired: Vec<SessionId> = self
            .entries
            .iter()
            .filter(|(_, entry)| now_ms.saturating_sub(entry.last_update_ms) > ttl_ms)
            .map(|(session, _)| *session)
            .collect();
        expired.sort();
        expired
    }

    /// One remote's entry.
    #[must_use]
    pub fn get(&self, session: SessionId) -> Option<&RemotePresence> {
        self.entries
            .iter()
            .find(|(id, _)| *id == session)
            .map(|(_, entry)| entry)
    }

    /// All remotes.
    #[must_use]
    pub fn all(&self) -> &[(SessionId, RemotePresence)] {
        &self.entries
    }

    /// Number of tracked remotes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True when no remotes are tracked.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Bound a display name to the protocol limit (the client renders what the
/// room already bounded; re-bounding keeps hostile peers honest).
#[must_use]
pub fn bound_display_name(name: &str) -> String {
    bound_name_str(name).to_owned()
}

fn bound_name_str(name: &str) -> &str {
    if name.len() <= DISPLAY_NAME_MAX_BYTES {
        return name;
    }
    let mut cut = DISPLAY_NAME_MAX_BYTES;
    while cut > 0 && !name.is_char_boundary(cut) {
        cut -= 1;
    }
    &name[..cut]
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_diagram_model::LogicalPx;
    use uuid::Uuid;

    fn sid(n: u128) -> SessionId {
        SessionId::new(Uuid::from_u128(n))
    }

    fn point(x: i64) -> Point {
        Point {
            x: LogicalPx(x),
            y: LogicalPx(0),
        }
    }

    #[test]
    fn coalescer_releases_at_most_one_sample_per_interval() {
        let mut out = OutboundPresence::new(50, 1);
        // First sample: published immediately.
        assert!(out.stage_cursor(point(0), true));
        let first = out.take_envelope(0).expect("first sample sends");
        assert!(matches!(
            first.body,
            Some(wire::client_envelope::Body::Presence(_))
        ));

        // Rapid moves inside the window coalesce to nothing.
        assert!(out.stage_cursor(point(4000), true));
        assert!(out.take_envelope(10).is_none(), "inside the 50 ms window");
        assert!(out.take_envelope(49).is_none());

        // The window opens at 50 ms: the LATEST position goes out.
        let second = out.take_envelope(50).expect("window opened");
        match second.body {
            Some(wire::client_envelope::Body::Presence(p)) => {
                assert_eq!(p.sequence, 2);
                assert_eq!(p.cursor.unwrap().x, 4000);
            }
            other => panic!("expected presence, got {other:?}"),
        }
    }

    #[test]
    fn movement_below_threshold_is_not_published() {
        let mut out = OutboundPresence::new(50, 100);
        assert!(out.stage_cursor(point(0), true));
        let _ = out.take_envelope(0).unwrap();

        // 50 raw units < threshold 100: not published even past the window.
        assert!(!out.stage_cursor(point(50), true));
        assert!(out.take_envelope(1000).is_none());

        // Visibility flips always publish.
        assert!(out.stage_cursor(point(50), false));
        assert!(out.take_envelope(1100).is_some());
    }

    #[test]
    fn selection_and_drag_changes_publish_at_the_next_slot() {
        let mut out = OutboundPresence::new(50, 1);
        out.stage_selection(vec![EntityId::new(Uuid::from_u128(7))]);
        let envelope = out.take_envelope(0).expect("selection change publishes");
        match envelope.body {
            Some(wire::client_envelope::Body::Presence(p)) => {
                assert_eq!(p.selection.len(), 1);
                assert!(p.drag_preview.is_none());
            }
            other => panic!("expected presence, got {other:?}"),
        }

        // A staged drag merges with the current cursor.
        out.stage_cursor(point(10), true);
        out.stage_drag(Some(EntityPosition {
            entity: EntityId::new(Uuid::from_u128(7)),
            position: point(20),
        }));
        let envelope = out.take_envelope(60).unwrap();
        match envelope.body {
            Some(wire::client_envelope::Body::Presence(p)) => {
                let preview = p.drag_preview.expect("drag preview present");
                assert_eq!(preview.entity_id, Uuid::from_u128(7).as_bytes().to_vec());
            }
            other => panic!("expected presence, got {other:?}"),
        }
    }

    #[test]
    fn remote_table_upserts_expires_and_removes() {
        let mut table = RemotePresenceTable::default();
        table.apply(sid(1), "ana", wire::Presence::default(), 100);
        table.apply(sid(1), "ana!", wire::Presence::default(), 200);
        assert_eq!(table.len(), 1);
        assert_eq!(table.get(sid(1)).unwrap().display_name, "ana!");

        assert_eq!(table.expired(200, 45_000), vec![]);
        assert_eq!(table.expired(246_001, 45_000), vec![sid(1)]);
        assert!(table.remove(sid(1)).is_some());
        assert!(table.is_empty());
    }
}
