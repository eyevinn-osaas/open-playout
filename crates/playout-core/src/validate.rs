//! Playlist validation (see [`crate::Playlist::validate`]).

use crate::{Playlist, PlaylistError, PlaylistItem};
use std::collections::HashMap;
use uuid::Uuid;

pub(crate) fn item_duration_ns(index: usize, it: &PlaylistItem) -> Result<i64, PlaylistError> {
    if it.tams.is_live() {
        // Live items are clock-bounded by their time budget.
        return match it.duration_ms {
            Some(ms) if ms > 0 => i64::try_from(ms)
                .ok()
                .and_then(|m| m.checked_mul(1_000_000))
                .ok_or(PlaylistError::LiveNeedsDuration {
                    item: it.id.clone(),
                }),
            _ => Err(PlaylistError::LiveNeedsDuration {
                item: it.id.clone(),
            }),
        };
    }
    let (s, e) = it.tams.range_ns().map_err(|source| match source {
        crate::timerange::TimeRangeError::Unbounded => PlaylistError::UnboundedTimerange {
            item: it.id.clone(),
        },
        source => PlaylistError::InvalidTimerange {
            item: it.id.clone(),
            source,
        },
    })?;
    if e <= s {
        return Err(PlaylistError::BadTimerange(index));
    }
    e.checked_sub(s)
        .ok_or_else(|| PlaylistError::InvalidTimerange {
            item: it.id.clone(),
            source: crate::timerange::TimeRangeError::Overflow(it.tams.timerange.clone()),
        })
}

fn check_store(item: &str, store: &str) -> Result<(), PlaylistError> {
    let bad = |reason: &str| PlaylistError::InvalidStore {
        item: item.to_string(),
        reason: reason.to_string(),
    };
    let lower = store.to_ascii_lowercase();
    let rest = if let Some(r) = lower.strip_prefix("https://") {
        r
    } else if let Some(r) = lower.strip_prefix("http://") {
        r
    } else {
        return Err(bad("scheme must be http or https"));
    };
    if store.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(bad("must not contain whitespace"));
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return Err(bad("missing host"));
    }
    if authority.contains('@') {
        return Err(bad("credentials in url are not allowed"));
    }
    // host[:port]; bracketed IPv6 allowed.
    let host = if let Some(r) = authority.strip_prefix('[') {
        r.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    if host.is_empty() {
        return Err(bad("missing host"));
    }
    Ok(())
}

pub(crate) fn validate_playlist(p: &Playlist) -> Result<(), PlaylistError> {
    if p.items.is_empty() {
        return Err(PlaylistError::Empty);
    }
    let mut seen: HashMap<&str, usize> = HashMap::new();
    for (i, it) in p.items.iter().enumerate() {
        if it.id.trim().is_empty() {
            return Err(PlaylistError::EmptyItemId { index: i });
        }
        if let Some(&first) = seen.get(it.id.as_str()) {
            return Err(PlaylistError::DuplicateItemId {
                id: it.id.clone(),
                first,
                second: i,
            });
        }
        seen.insert(&it.id, i);

        let dur = item_duration_ns(i, it)?;
        check_store(&it.id, &it.tams.store)?;
        if let Some(st) = &it.start_time {
            if p.loop_playlist {
                return Err(PlaylistError::InvalidStartTime {
                    item: it.id.clone(),
                    reason: "start_time is not allowed in a looping playlist".into(),
                });
            }
            if crate::rfc3339::parse_unix_ns(st).is_none() {
                return Err(PlaylistError::InvalidStartTime {
                    item: it.id.clone(),
                    reason: "not a valid RFC 3339 timestamp".into(),
                });
            }
        } else if it.on_overrun.is_some() {
            return Err(PlaylistError::InvalidStartTime {
                item: it.id.clone(),
                reason: "on_overrun requires start_time".into(),
            });
        }

        let mut flows: Vec<Uuid> = Vec::new();
        let mut add = |field: String, id: Uuid| -> Result<(), PlaylistError> {
            if id.is_nil() {
                return Err(PlaylistError::NilFlowId {
                    item: it.id.clone(),
                    field,
                });
            }
            if flows.contains(&id) {
                return Err(PlaylistError::DuplicateFlow {
                    item: it.id.clone(),
                    flow: id,
                });
            }
            flows.push(id);
            Ok(())
        };
        add("flow_id".into(), it.tams.flow_id)?;
        for (k, a) in it.tams.audio_flows.iter().enumerate() {
            add(format!("audio_flows[{k}]"), *a)?;
        }
        for (k, sf) in it.tams.subtitle_flows.iter().enumerate() {
            add(format!("subtitle_flows[{k}].flow_id"), sf.flow_id)?;
        }
        check_subtitle_langs(it)?;

        for (k, cue) in it.scte35.iter().enumerate() {
            cue.check(dur).map_err(|reason| PlaylistError::InvalidCue {
                item: it.id.clone(),
                cue_index: k,
                reason,
            })?;
        }
    }
    Ok(())
}

/// `lang` of each subtitle flow must be an ISO 639-2 code (3 lowercase ASCII letters; format
/// only, no code list) and unique within the item: without a purpose field a receiver cannot
/// tell two entries with the same language apart.
fn check_subtitle_langs(it: &PlaylistItem) -> Result<(), PlaylistError> {
    let err = |index: usize, reason: String| PlaylistError::InvalidSubtitleFlow {
        item: it.id.clone(),
        index,
        reason,
    };
    for (k, sf) in it.tams.subtitle_flows.iter().enumerate() {
        let lang = sf.lang.as_str();
        if lang.len() != 3 || !lang.bytes().all(|b| b.is_ascii_lowercase()) {
            return Err(err(
                k,
                format!("lang {lang:?} must be an ISO 639-2 code of 3 lowercase ASCII letters"),
            ));
        }
        if let Some(first) = it.tams.subtitle_flows[..k]
            .iter()
            .position(|o| o.lang == sf.lang)
        {
            return Err(err(
                k,
                format!("lang {lang:?} already used by subtitle_flows[{first}]"),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CueAnchor, Scte35Cue, SubtitleFlow, TamsRef};

    fn item(id: &str, tr: &str) -> PlaylistItem {
        PlaylistItem {
            id: id.into(),
            title: None,
            start_time: None,
            tams: TamsRef {
                store: "https://tams.example.com".into(),
                flow_id: Uuid::from_u128(1),
                audio_flows: vec![],
                subtitle_flows: vec![],
                timerange: tr.into(),
                live_edge: false,
            },
            scte35: vec![],
            duration_ms: None,
            on_overrun: None,
        }
    }
    fn pl(items: Vec<PlaylistItem>) -> Playlist {
        Playlist {
            id: "p".into(),
            revision: 1,
            name: None,
            loop_playlist: false,
            items,
        }
    }

    #[test]
    fn valid_ok() {
        assert!(pl(vec![item("a", "[0:0_10:0)"), item("b", "[5:0_6:0)")])
            .validate()
            .is_ok());
    }

    #[test]
    fn empty_and_ids() {
        assert!(matches!(pl(vec![]).validate(), Err(PlaylistError::Empty)));
        assert!(matches!(
            pl(vec![item(" ", "[0:0_1:0)")]).validate(),
            Err(PlaylistError::EmptyItemId { index: 0 })
        ));
        let e = pl(vec![
            item("a", "[0:0_1:0)"),
            item("b", "[0:0_1:0)"),
            item("a", "[0:0_1:0)"),
        ])
        .validate();
        assert!(matches!(
            e,
            Err(PlaylistError::DuplicateItemId {
                first: 0,
                second: 2,
                ..
            })
        ));
    }

    #[test]
    fn timeranges() {
        assert!(matches!(
            pl(vec![item("a", "garbage")]).validate(),
            Err(PlaylistError::InvalidTimerange { .. })
        ));
        assert!(matches!(
            pl(vec![item("a", "[5:0_5:0)")]).validate(),
            Err(PlaylistError::BadTimerange(0))
        ));
        assert!(matches!(
            pl(vec![item("a", "[5:0_4:0)")]).validate(),
            Err(PlaylistError::BadTimerange(0))
        ));
        assert!(matches!(
            pl(vec![item("a", "[5:0_)")]).validate(),
            Err(PlaylistError::LiveNeedsDuration { .. })
        ));
    }

    #[test]
    fn store_urls() {
        for (url, ok) in [
            ("http://localhost:8000", true),
            ("HTTPS://tams.example.com/path", true),
            ("http://[::1]:8080", true),
            ("ftp://x", false),
            ("tams.example.com", false),
            ("https://", false),
            ("https://user:pw@host", false),
            ("https://ho st", false),
            ("https:///x", false),
        ] {
            let mut it = item("a", "[0:0_1:0)");
            it.tams.store = url.into();
            assert_eq!(pl(vec![it]).validate().is_ok(), ok, "{url}");
        }
    }

    #[test]
    fn flows() {
        let mut it = item("a", "[0:0_1:0)");
        it.tams.flow_id = Uuid::nil();
        assert!(matches!(
            pl(vec![it]).validate(),
            Err(PlaylistError::NilFlowId { .. })
        ));
        let mut it = item("a", "[0:0_1:0)");
        it.tams.audio_flows = vec![Uuid::from_u128(1)];
        assert!(matches!(
            pl(vec![it]).validate(),
            Err(PlaylistError::DuplicateFlow { .. })
        ));
    }

    #[test]
    fn cues() {
        let mut it = item("a", "[0:0_10:0)");
        it.scte35 = vec![Scte35Cue::SpliceIn {
            event_id: 1,
            anchor: CueAnchor::ItemStart,
            offset_ms: 99 * 3600 * 1000,
        }];
        assert!(matches!(
            pl(vec![it]).validate(),
            Err(PlaylistError::InvalidCue { cue_index: 0, .. })
        ));
    }

    fn sub(id: u128, lang: &str) -> SubtitleFlow {
        SubtitleFlow {
            flow_id: Uuid::from_u128(id),
            lang: lang.into(),
        }
    }

    #[test]
    fn subtitle_flow_ids() {
        let mut it = item("a", "[0:0_1:0)");
        it.tams.subtitle_flows = vec![sub(0, "swe")];
        match pl(vec![it]).validate() {
            Err(PlaylistError::NilFlowId { field, .. }) => {
                assert_eq!(field, "subtitle_flows[0].flow_id")
            }
            other => panic!("unexpected {other:?}"),
        }
        // Same id as the video flow.
        let mut it = item("a", "[0:0_1:0)");
        it.tams.subtitle_flows = vec![sub(1, "swe")];
        assert!(matches!(
            pl(vec![it]).validate(),
            Err(PlaylistError::DuplicateFlow { flow, .. }) if flow == Uuid::from_u128(1)
        ));
        // Same id as an audio flow.
        let mut it = item("a", "[0:0_1:0)");
        it.tams.audio_flows = vec![Uuid::from_u128(2)];
        it.tams.subtitle_flows = vec![sub(2, "swe")];
        assert!(matches!(
            pl(vec![it]).validate(),
            Err(PlaylistError::DuplicateFlow { flow, .. }) if flow == Uuid::from_u128(2)
        ));
        // Repeated within subtitle_flows.
        let mut it = item("a", "[0:0_1:0)");
        it.tams.subtitle_flows = vec![sub(3, "swe"), sub(3, "eng")];
        assert!(matches!(
            pl(vec![it]).validate(),
            Err(PlaylistError::DuplicateFlow { flow, .. }) if flow == Uuid::from_u128(3)
        ));
    }

    #[test]
    fn subtitle_flow_langs() {
        for (lang, ok) in [
            ("swe", true),
            ("und", true),
            ("sv", false),
            ("SWE", false),
            ("sw1", false),
            ("swed", false),
            ("", false),
            ("åäö", false),
        ] {
            let mut it = item("a", "[0:0_1:0)");
            it.tams.subtitle_flows = vec![sub(2, lang)];
            let r = pl(vec![it]).validate();
            if ok {
                assert!(r.is_ok(), "{lang:?}: {r:?}");
            } else {
                assert!(
                    matches!(r, Err(PlaylistError::InvalidSubtitleFlow { index: 0, .. })),
                    "{lang:?}: {r:?}"
                );
            }
        }
        // Repeated lang within one item.
        let mut it = item("a", "[0:0_1:0)");
        it.tams.subtitle_flows = vec![sub(2, "swe"), sub(3, "eng"), sub(4, "swe")];
        assert!(matches!(
            pl(vec![it]).validate(),
            Err(PlaylistError::InvalidSubtitleFlow { index: 2, .. })
        ));
        // Same lang on two items is fine.
        let mut a = item("a", "[0:0_1:0)");
        a.tams.subtitle_flows = vec![sub(2, "swe")];
        let mut b = item("b", "[0:0_1:0)");
        b.tams.subtitle_flows = vec![sub(3, "swe")];
        assert!(pl(vec![a, b]).validate().is_ok());
    }

    #[test]
    fn subtitle_flows_serde() {
        let it = item("a", "[0:0_1:0)");
        let v = serde_json::to_value(&it.tams).unwrap();
        assert!(v.get("subtitle_flows").is_none(), "{v}");
        let back: TamsRef = serde_json::from_value(v).unwrap();
        assert!(back.subtitle_flows.is_empty());

        let mut r = it.tams.clone();
        r.subtitle_flows = vec![sub(2, "swe"), sub(3, "eng")];
        let json = serde_json::to_string(&r).unwrap();
        let parsed: TamsRef = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, r);
        assert_eq!(serde_json::to_string(&parsed).unwrap(), json);

        let base = r#""store":"https://t.example","flow_id":"00000000-0000-0000-0000-000000000001","timerange":"[0:0_1:0)""#;
        for bad in [
            r#"[{"flow_id":"00000000-0000-0000-0000-000000000002"}]"#,
            r#"[{"lang":"swe"}]"#,
        ] {
            let s = format!(r#"{{{base},"subtitle_flows":{bad}}}"#);
            assert!(serde_json::from_str::<TamsRef>(&s).is_err(), "{s}");
        }
        let s = format!(
            r#"{{{base},"subtitle_flows":[{{"flow_id":"00000000-0000-0000-0000-000000000002","lang":"swe"}}]}}"#
        );
        let ok: TamsRef = serde_json::from_str(&s).unwrap();
        assert_eq!(ok.subtitle_flows, vec![sub(2, "swe")]);
    }
}
