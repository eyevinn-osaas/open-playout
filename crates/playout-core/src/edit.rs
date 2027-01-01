//! Live playlist edits (ADR 0001 §12, M3): vocabulary and the pure [`apply`] function
//! `(Playlist, EditRequest, HorizonView) -> Result<Playlist, EditRejection>`.
//!
//! **Status: Phase 0 stub.** [`apply`] currently returns [`EditRejection::NotImplemented`]; the
//! types are final (names may still change until the scheduler slice M3a lands).
//!
//! Semantics:
//! * Optimistic concurrency: `if_match` must equal the current [`crate::Playlist::revision`]
//!   or the edit is rejected with [`EditRejection::RevisionMismatch`] (HTTP 409, `revision_conflict`).
//! * Atomicity: an edit either applies completely (revision + 1) or not at all.
//! * Frozen horizon: items reported frozen by
//!   [`Scheduler::editability`](crate::scheduler::Scheduler::editability) may not be touched
//!   unless `take` is set, which requests an explicit immediate cut.

use crate::scheduler::HorizonView;
use crate::{Playlist, PlaylistItem};
use serde::{Deserialize, Serialize};

/// Frozen-horizon configuration: items starting within `duration_ns` of "now", plus the
/// on-air and pre-rolled items, cannot be edited without an explicit take (default 10 s).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrozenHorizon {
    /// Horizon length in nanoseconds.
    pub duration_ns: i64,
}

impl Default for FrozenHorizon {
    fn default() -> Self {
        Self {
            duration_ns: 10_000_000_000,
        }
    }
}

/// Where to insert items.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InsertPosition {
    /// Before the item with this id.
    Before(String),
    /// After the item with this id.
    After(String),
    /// At this index (0 = first).
    Index(usize),
}

/// One atomic edit operation on a playlist.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum EditOp {
    /// Replace the whole playlist content (items, name, loop); id is kept.
    Replace {
        /// New playlist; its `revision` is ignored and set by the server.
        playlist: Playlist,
    },
    /// Insert items at a position.
    Insert {
        /// Where to insert.
        at: InsertPosition,
        /// Items to insert, in order.
        items: Vec<PlaylistItem>,
    },
    /// Remove items by id.
    Remove {
        /// Ids to remove.
        item_ids: Vec<String>,
    },
    /// Replace one item, keeping its position.
    ReplaceItem {
        /// Id of the item to replace.
        item_id: String,
        /// The new item (its id may differ).
        item: PlaylistItem,
    },
    /// Append items at the end.
    Append {
        /// Items to append, in order.
        items: Vec<PlaylistItem>,
    },
}

/// A request to edit a playlist.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EditRequest {
    /// Revision the client based the edit on (`If-Match`). `None` = unconditional.
    #[serde(default)]
    pub if_match: Option<u64>,
    /// Allow touching frozen items by cutting immediately (explicit take/cut).
    #[serde(default)]
    pub take: bool,
    /// The operation.
    #[serde(flatten)]
    pub op: EditOp,
}

/// Why an edit is rejected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum EditRejection {
    /// `if_match` differs from the current revision.
    RevisionMismatch {
        /// Current revision.
        current: u64,
    },
    /// The edit touches items inside the frozen horizon and `take` was not set.
    TouchesFrozenItems {
        /// Ids of the frozen items concerned.
        item_ids: Vec<String>,
        /// Items starting before this timeline time (ns) are frozen.
        frozen_until_ns: i64,
    },
    /// A referenced item id does not exist.
    UnknownItem {
        /// The id.
        item_id: String,
    },
    /// The resulting playlist is invalid.
    Invalid {
        /// Validation message.
        message: String,
    },
    /// Stub marker: the operation is not implemented yet. Removed when [`apply`] lands (M3a).
    NotImplemented,
}

/// Apply `req` to `pl` and return the new playlist with `revision + 1`, or reject it.
///
/// Pure and atomic: on `Err` nothing changed. Order of checks:
/// 1. `req.if_match` (when present) must equal `pl.revision` (`RevisionMismatch`);
/// 2. referenced ids must exist (`UnknownItem`);
/// 3. the resulting playlist must validate (`Invalid`);
/// 4. unless `req.take`, the frozen items of `view` must be unchanged in content (ids, timerange,
///    cues, ...), keep their relative order and stay adjacent to each other (`TouchesFrozenItems`).
///    New items directly after the last frozen item are allowed.
pub fn apply(
    pl: &Playlist,
    req: &EditRequest,
    view: &HorizonView,
) -> Result<Playlist, EditRejection> {
    if let Some(m) = req.if_match {
        if m != pl.revision {
            return Err(EditRejection::RevisionMismatch {
                current: pl.revision,
            });
        }
    }
    let unknown = |id: &str| EditRejection::UnknownItem {
        item_id: id.to_string(),
    };
    let pos = |id: &str| pl.items.iter().position(|i| i.id == id);

    let mut next = pl.clone();
    next.revision = pl.revision.saturating_add(1);
    match &req.op {
        EditOp::Replace { playlist } => {
            next.items = playlist.items.clone();
            next.name = playlist.name.clone();
            next.loop_playlist = playlist.loop_playlist;
        }
        EditOp::Insert { at, items } => {
            let idx = match at {
                InsertPosition::Before(id) => pos(id).ok_or_else(|| unknown(id))?,
                InsertPosition::After(id) => pos(id).ok_or_else(|| unknown(id))? + 1,
                InsertPosition::Index(i) => {
                    if *i > pl.items.len() {
                        return Err(EditRejection::Invalid {
                            message: format!("insert index {i} is beyond the end"),
                        });
                    }
                    *i
                }
            };
            next.items.splice(idx..idx, items.iter().cloned());
        }
        EditOp::Remove { item_ids } => {
            for id in item_ids {
                pos(id).ok_or_else(|| unknown(id))?;
            }
            next.items.retain(|i| !item_ids.contains(&i.id));
        }
        EditOp::ReplaceItem { item_id, item } => {
            let i = pos(item_id).ok_or_else(|| unknown(item_id))?;
            next.items[i] = item.clone();
        }
        EditOp::Append { items } => next.items.extend(items.iter().cloned()),
    }
    next.validate().map_err(|e| EditRejection::Invalid {
        message: e.to_string(),
    })?;
    if !req.take {
        let touched = touched_frozen(pl, &next, view);
        if !touched.is_empty() {
            return Err(EditRejection::TouchesFrozenItems {
                item_ids: touched,
                frozen_until_ns: view.frozen_until_ns,
            });
        }
    }
    Ok(next)
}

/// Frozen item ids of `old` that `new` removed, changed, reordered or separated by an insertion.
pub(crate) fn touched_frozen(old: &Playlist, new: &Playlist, view: &HorizonView) -> Vec<String> {
    let n_old = old.items.len();
    let n_new = new.items.len();
    let frozen: Vec<usize> = view
        .items
        .iter()
        .filter(|i| matches!(i.state, crate::scheduler::Editability::Frozen(_)))
        .map(|i| i.index)
        .filter(|&i| i < n_old)
        .collect();
    let new_idx = |id: &str| new.items.iter().position(|i| i.id == id);
    let mut bad: Vec<String> = Vec::new();
    let mut mark = |id: &str| {
        if !bad.iter().any(|b| b == id) {
            bad.push(id.to_string());
        }
    };
    for &i in &frozen {
        let it = &old.items[i];
        match new_idx(&it.id) {
            Some(j) if new.items[j] == *it => {}
            _ => mark(&it.id),
        }
    }
    // Adjacency/order of consecutive frozen items.
    for w in frozen.windows(2).map(|w| (w[0], w[1])).chain(
        // wrap-around pair of a looping playlist
        (old.loop_playlist && n_old > 0)
            .then(|| (frozen.last().copied(), frozen.first().copied()))
            .into_iter()
            .filter_map(|(a, b)| match (a, b) {
                (Some(a), Some(b)) if a == n_old - 1 && b == 0 => Some((a, b)),
                _ => None,
            }),
    ) {
        let (a, b) = (&old.items[w.0].id, &old.items[w.1].id);
        let adjacent_in_old = w.1 == w.0 + 1 || (old.loop_playlist && w.0 == n_old - 1 && w.1 == 0);
        if !adjacent_in_old {
            continue;
        }
        if let (Some(ja), Some(jb)) = (new_idx(a), new_idx(b)) {
            let ok = jb == ja + 1 || (new.loop_playlist && n_new > 0 && ja == n_new - 1 && jb == 0);
            if !ok {
                mark(b);
            }
        }
    }
    bad
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduler::{Editability, FrozenReason, ItemEditability};
    use crate::{PlaylistItem, TamsRef};

    fn item(id: &str) -> PlaylistItem {
        PlaylistItem {
            id: id.into(),
            tams: TamsRef {
                store: "http://x".into(),
                flow_id: uuid::Uuid::from_u128(1),
                timerange: "[0:0_30:0)".into(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn pl(ids: &[&str]) -> Playlist {
        Playlist {
            id: "p".into(),
            revision: 3,
            name: None,
            loop_playlist: false,
            items: ids.iter().map(|i| item(i)).collect(),
        }
    }

    /// `A` on air, `B` frozen, the rest editable.
    fn view(p: &Playlist) -> HorizonView {
        HorizonView {
            now_ns: 0,
            frozen_until_ns: 35_000_000_000,
            items: p
                .items
                .iter()
                .enumerate()
                .map(|(index, it)| ItemEditability {
                    index,
                    item_id: it.id.clone(),
                    state: match index {
                        0 => Editability::Frozen(FrozenReason::OnAir),
                        1 => Editability::Frozen(FrozenReason::WithinHorizon),
                        _ => Editability::Editable,
                    },
                })
                .collect(),
        }
    }

    fn req(if_match: Option<u64>, take: bool, op: EditOp) -> EditRequest {
        EditRequest { if_match, take, op }
    }

    fn replace(id: &str, with: &str) -> EditOp {
        EditOp::ReplaceItem {
            item_id: id.into(),
            item: item(with),
        }
    }

    fn ids(p: &Playlist) -> Vec<&str> {
        p.items.iter().map(|i| i.id.as_str()).collect()
    }

    #[test]
    fn editable_item_replaced_and_revision_bumped() {
        let p = pl(&["A", "B", "C"]);
        let n = apply(&p, &req(Some(3), false, replace("C", "D")), &view(&p)).unwrap();
        assert_eq!(ids(&n), ["A", "B", "D"]);
        assert_eq!(n.revision, 4);
        assert_eq!(p.revision, 3, "input untouched");
    }

    #[test]
    fn revision_mismatch_and_unconditional() {
        let p = pl(&["A", "B", "C"]);
        assert_eq!(
            apply(&p, &req(Some(2), false, replace("C", "D")), &view(&p)),
            Err(EditRejection::RevisionMismatch { current: 3 })
        );
        assert!(apply(&p, &req(None, false, replace("C", "D")), &view(&p)).is_ok());
    }

    #[test]
    fn frozen_items_cannot_change_without_take() {
        let p = pl(&["A", "B", "C"]);
        for op in [
            replace("B", "D"),
            replace("A", "D"),
            EditOp::Remove {
                item_ids: vec!["B".into()],
            },
            EditOp::Insert {
                at: InsertPosition::After("A".into()),
                items: vec![item("X")],
            },
        ] {
            let r = apply(&p, &req(None, false, op.clone()), &view(&p));
            assert!(
                matches!(
                    r,
                    Err(EditRejection::TouchesFrozenItems {
                        frozen_until_ns: 35_000_000_000,
                        ..
                    })
                ),
                "{op:?} -> {r:?}"
            );
            assert!(apply(&p, &req(None, true, op), &view(&p)).is_ok());
        }
        let Err(EditRejection::TouchesFrozenItems { item_ids, .. }) =
            apply(&p, &req(None, false, replace("B", "D")), &view(&p))
        else {
            panic!()
        };
        assert_eq!(item_ids, ["B"]);
    }

    #[test]
    fn insert_directly_after_last_frozen_item_is_allowed() {
        let p = pl(&["A", "B", "C"]);
        let n = apply(
            &p,
            &req(
                None,
                false,
                EditOp::Insert {
                    at: InsertPosition::After("B".into()),
                    items: vec![item("X")],
                },
            ),
            &view(&p),
        )
        .unwrap();
        assert_eq!(ids(&n), ["A", "B", "X", "C"]);
    }

    #[test]
    fn unknown_ids_invalid_results_and_append() {
        let p = pl(&["A", "B", "C"]);
        assert_eq!(
            apply(&p, &req(None, false, replace("Z", "D")), &view(&p)),
            Err(EditRejection::UnknownItem {
                item_id: "Z".into()
            })
        );
        // duplicate id after the edit
        assert!(matches!(
            apply(&p, &req(None, false, replace("C", "A")), &view(&p)),
            Err(EditRejection::Invalid { .. })
        ));
        // removing everything is invalid
        assert!(matches!(
            apply(
                &p,
                &req(
                    None,
                    true,
                    EditOp::Remove {
                        item_ids: vec!["A".into(), "B".into(), "C".into()]
                    }
                ),
                &view(&p)
            ),
            Err(EditRejection::Invalid { .. })
        ));
        let n = apply(
            &p,
            &req(
                None,
                false,
                EditOp::Append {
                    items: vec![item("E")],
                },
            ),
            &view(&p),
        )
        .unwrap();
        assert_eq!(ids(&n), ["A", "B", "C", "E"]);
    }

    #[test]
    fn replace_keeps_id_and_applies_loop_flag() {
        let p = pl(&["A", "B", "C"]);
        let mut np = pl(&["A", "B", "Q"]);
        np.loop_playlist = true;
        np.id = "other".into();
        let n = apply(
            &p,
            &req(None, false, EditOp::Replace { playlist: np }),
            &view(&p),
        )
        .unwrap();
        assert_eq!((n.id.as_str(), n.revision, n.loop_playlist), ("p", 4, true));
        assert_eq!(ids(&n), ["A", "B", "Q"]);
    }

    #[test]
    fn subtitle_flows_validated_and_frozen() {
        let p = pl(&["A", "B", "C"]);
        let sub = |lang: &str| crate::SubtitleFlow {
            flow_id: uuid::Uuid::from_u128(9),
            lang: lang.into(),
        };
        // Invalid lang on an editable item -> Invalid.
        let mut bad = item("C");
        bad.tams.subtitle_flows = vec![sub("SV")];
        let op = EditOp::ReplaceItem {
            item_id: "C".into(),
            item: bad,
        };
        assert!(matches!(
            apply(&p, &req(None, false, op), &view(&p)),
            Err(EditRejection::Invalid { message }) if message.contains("subtitle_flows[0]")
        ));
        // Valid subtitle_flows on an editable item is accepted.
        let mut good = item("C");
        good.tams.subtitle_flows = vec![sub("swe")];
        let op = EditOp::ReplaceItem {
            item_id: "C".into(),
            item: good.clone(),
        };
        let n = apply(&p, &req(None, false, op), &view(&p)).unwrap();
        assert_eq!(n.items[2].tams.subtitle_flows, good.tams.subtitle_flows);
        // Changing subtitle_flows on a frozen item needs a take.
        let mut b = item("B");
        b.tams.subtitle_flows = vec![sub("swe")];
        let op = EditOp::ReplaceItem {
            item_id: "B".into(),
            item: b,
        };
        let Err(EditRejection::TouchesFrozenItems { item_ids, .. }) =
            apply(&p, &req(None, false, op.clone()), &view(&p))
        else {
            panic!("expected TouchesFrozenItems")
        };
        assert_eq!(item_ids, ["B"]);
        assert!(apply(&p, &req(None, true, op), &view(&p)).is_ok());
    }
}
