//! TTML subtitle data flows: flow check, segment listing and object fetch for one
//! `subtitle_flows` entry of a playlist item (issue #37, step 3).
//!
//! Only fetching lives here. Re-timing, clipping at in/out points, splitting into
//! documents of at most 5 s and PES packetising are pure functions in `playout-core`
//! (step 4); mux injection is in `playout-pipeline` (step 5). The caller turns any error
//! from this module into empty documents plus a log line, never into a video/audio failure.

use crate::client::TamsClient;
use crate::error::{TamsError, UnavailableKind};
use crate::model::{Flow, FlowKind, SegmentQuery};
use crate::secret::redact_url;
use crate::timerange::TimeRange;
use playout_core::{MediaSegment, SubtitleFlow};
use tracing::{debug, warn};
use uuid::Uuid;

/// The only accepted container/codec MIME type of a subtitle data flow.
pub const TTML_MIME: &str = "application/ttml+xml";

/// Safety cap for one TTML object (1 MiB).
///
/// This is not the delivery limit: one DVB-TTML segment must fit in one PES, i.e. below
/// 65535 bytes (`docs/SPIKE-TTML.md`; GStreamer 1.26 splits larger non-video PES). Objects
/// between that and this cap are fetched and split into smaller documents later (step 4).
pub const MAX_TTML_BYTES: u64 = 1024 * 1024;

/// One fetched TTML object with its TAMS timing.
///
/// Times are exact integer TAI nanoseconds as listed by the store. `ts_offset_ns` and
/// `object_range_ns` are carried unchanged, exactly as for video [`MediaSegment`]s; the
/// consumer applies them (TTML timestamps inside the document are object time, so
/// `object time + ts_offset = flow time`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TtmlSegment {
    pub object_id: String,
    /// Segment timerange start in the flow (inclusive).
    pub start_ns: i64,
    /// Segment timerange end in the flow (exclusive).
    pub end_ns: i64,
    /// `ts_offset` of the segment (0 when absent).
    pub ts_offset_ns: i64,
    /// `object_timerange` when the store reported it.
    pub object_range_ns: Option<(i64, i64)>,
    /// The raw object bytes (checked to be UTF-8, not parsed).
    pub bytes: Vec<u8>,
}

/// The MIME essence of a type string: lowercase, parameters (`; charset=...`) dropped.
fn mime_essence(s: &str) -> String {
    s.split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

/// Check that `flow` is a TTML data flow: `format` is `urn:x-nmos:format:data` and the
/// `container` (or, when the store gives no container, the `codec`) is
/// `application/ttml+xml`. Every value that is present must be TTML. Anything else is
/// [`TamsError::FormatUnknown`].
pub fn check_ttml_flow(flow: &Flow) -> Result<(), TamsError> {
    if flow.kind != FlowKind::Data {
        return Err(TamsError::FormatUnknown(format!(
            "subtitle flow {} is {:?}, not a data flow",
            flow.id, flow.kind
        )));
    }
    let mut seen = false;
    for (field, v) in [("container", &flow.container), ("codec", &flow.codec)] {
        if let Some(v) = v {
            seen = true;
            if mime_essence(v) != TTML_MIME {
                return Err(TamsError::FormatUnknown(format!(
                    "subtitle flow {} {field} {v:?} is not {TTML_MIME}",
                    flow.id
                )));
            }
        }
    }
    if !seen {
        return Err(TamsError::FormatUnknown(format!(
            "subtitle flow {} has neither container nor codec; expected {TTML_MIME}",
            flow.id
        )));
    }
    Ok(())
}

impl TamsClient {
    /// Fetch the TTML objects of one subtitle flow over an item's timerange (the same
    /// bounded range the video uses, `TamsRef::timerange`), in time order.
    ///
    /// Steps: `GET /flows/{id}` and [`check_ttml_flow`]; list all segments over the range
    /// (paged; a truncated listing is [`TamsError::Truncated`], never partial); fetch each
    /// object through its presigned `get_urls` with the credential-free object client,
    /// capped at [`MAX_TTML_BYTES`], renewing the URLs once via
    /// [`refresh_segment`](Self::refresh_segment) when they are rejected as expired.
    ///
    /// Subtitle flows are sparse, so gaps between segments are not an error (no coverage
    /// check); segments not overlapping the range are dropped.
    ///
    /// Errors (ADR 0001 §14): [`TamsError::Gone`] for a 404 flow, no segments in range,
    /// a segment without URLs or a removed object; [`TamsError::FormatUnknown`] for a
    /// non-TTML flow or a non-UTF-8 object; [`TamsError::Invalid`] for an unbounded or bad
    /// timerange or an object over the cap; [`TamsError::Unavailable`]/`Truncated` when
    /// the state is unknown. Live (open-ended) ranges are not supported yet.
    pub async fn fetch_ttml_segments(
        &self,
        sub: &SubtitleFlow,
        timerange: &str,
    ) -> Result<Vec<TtmlSegment>, TamsError> {
        let flow_id = sub.flow_id;
        let range: TimeRange = timerange.parse()?;
        let Some((in_ns, out_ns)) = range.bounds() else {
            return Err(TamsError::Invalid(format!(
                "subtitle flow {flow_id} ({}): timerange {timerange:?} must be bounded and non-empty (live subtitles are not supported yet)",
                sub.lang
            )));
        };

        let flow = self.get_flow(flow_id).await?;
        check_ttml_flow(&flow)?;

        let q = SegmentQuery::new().timerange(range);
        let mut segs = self.list_segments(flow_id, &q).await?;
        segs.retain(|s| s.start_ns < out_ns && s.end_ns > in_ns);
        if segs.is_empty() {
            return Err(TamsError::gone(format!(
                "subtitle flow {flow_id} has no segments in {range}"
            )));
        }
        segs.sort_by_key(|s| (s.start_ns, s.end_ns));
        if let Some(s) = segs.iter().find(|s| s.urls.is_empty()) {
            return Err(TamsError::gone(format!(
                "subtitle segment {} has no get_urls",
                s.object_id
            )));
        }

        let mut out = Vec::with_capacity(segs.len());
        for seg in segs {
            let bytes = self
                .fetch_segment_object(flow_id, &seg, MAX_TTML_BYTES)
                .await?;
            if std::str::from_utf8(&bytes).is_err() {
                return Err(TamsError::FormatUnknown(format!(
                    "subtitle object {} is not UTF-8",
                    seg.object_id
                )));
            }
            out.push(TtmlSegment {
                object_id: seg.object_id,
                start_ns: seg.start_ns,
                end_ns: seg.end_ns,
                ts_offset_ns: seg.ts_offset_ns,
                object_range_ns: seg.object_range_ns,
                bytes,
            });
        }
        debug!(
            "TAMS: fetched {} TTML segments of subtitle flow {flow_id} ({})",
            out.len(),
            sub.lang
        );
        Ok(out)
    }

    /// Fetch one segment's object from its presigned URLs (in order, first success wins).
    /// If every URL fails and at least one was rejected as expired (401/403), the URLs are
    /// renewed once with [`refresh_segment`](Self::refresh_segment) and tried again.
    /// Presigned URLs are fetched without credentials (see [`fetch_object`](Self::fetch_object)).
    pub async fn fetch_segment_object(
        &self,
        flow_id: Uuid,
        seg: &MediaSegment,
        max_bytes: u64,
    ) -> Result<Vec<u8>, TamsError> {
        let (res, expired) = self.fetch_any_url(seg, max_bytes).await;
        if res.is_ok() || !expired {
            return res;
        }
        warn!(
            "TAMS: URLs of object {} rejected (expired?); renewing",
            seg.object_id
        );
        let fresh = self.refresh_segment(flow_id, seg).await?;
        self.fetch_any_url(&fresh, max_bytes).await.0
    }

    /// Try each URL in order. Returns the first success, else the most telling error
    /// (an unknown-state error wins over gone), and whether an expiry-type rejection was seen.
    async fn fetch_any_url(
        &self,
        seg: &MediaSegment,
        max_bytes: u64,
    ) -> (Result<Vec<u8>, TamsError>, bool) {
        let mut expired = false;
        let mut err: Option<TamsError> = None;
        for url in &seg.urls {
            match self.fetch_object(url, max_bytes).await {
                Ok(b) => return (Ok(b), expired),
                Err(e) => {
                    if matches!(
                        e,
                        TamsError::Unavailable {
                            kind: UnavailableKind::Auth,
                            status: Some(401 | 403),
                            ..
                        }
                    ) {
                        expired = true;
                    }
                    debug!(
                        "TAMS: object {} via {}: {e}",
                        seg.object_id,
                        redact_url(url)
                    );
                    if err.as_ref().is_none_or(|prev| !prev.is_unknown()) {
                        err = Some(e);
                    }
                }
            }
        }
        let e = err.unwrap_or_else(|| {
            TamsError::gone(format!("segment {} has no get_urls", seg.object_id))
        });
        (Err(e), expired)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn flow(v: serde_json::Value) -> Flow {
        Flow::parse(&v).unwrap()
    }

    #[test]
    fn ttml_flow_check() {
        let ok = |c: serde_json::Value| {
            let mut v = json!({"id": "f", "format": "urn:x-nmos:format:data"});
            v.as_object_mut()
                .unwrap()
                .extend(c.as_object().unwrap().clone());
            check_ttml_flow(&flow(v))
        };
        assert!(ok(json!({"container": "application/ttml+xml"})).is_ok());
        assert!(ok(json!({"container": "Application/TTML+XML; charset=utf-8"})).is_ok());
        assert!(ok(json!({"codec": "application/ttml+xml"})).is_ok());
        assert!(ok(json!({"container": TTML_MIME, "codec": TTML_MIME})).is_ok());
        for bad in [
            json!({}),
            json!({"container": "text/vtt"}),
            json!({"container": "application/ttml+xml", "codec": "text/vtt"}),
            json!({"container": "video/mp2t"}),
        ] {
            assert!(
                matches!(ok(bad.clone()), Err(TamsError::FormatUnknown(_))),
                "{bad}"
            );
        }
        let video = flow(json!({"id": "f", "format": "urn:x-nmos:format:video",
            "container": "application/ttml+xml"}));
        assert!(matches!(
            check_ttml_flow(&video),
            Err(TamsError::FormatUnknown(_))
        ));
    }
}
