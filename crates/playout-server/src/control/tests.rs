use super::*;
use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt;
use playout_core::loudness::{LoudnessMeasured, LoudnessPreset};
use playout_core::scheduler::{Decision, Event, Scheduler, SchedulerConfig};
use serde_json::Value;
use std::collections::BTreeSet;
use tower::ServiceExt;

/// In-process controller for tests: a real (pure) `Scheduler` behind a mutex; the test sets the clock.
struct Fake {
    sched: std::sync::Mutex<Scheduler>,
    now: std::sync::atomic::AtomicI64,
    gone: std::sync::Mutex<Vec<String>>,
    /// Loudness settings; `None` = no loudness-capable pipeline (trait defaults, 501).
    loudness: Option<std::sync::Mutex<LoudnessSettings>>,
}

/// Measurement the fake reports, whether normalization is on or off (gated momentary = null).
const MEASURED: LoudnessMeasured = LoudnessMeasured {
    momentary_lufs: None,
    short_term_lufs: Some(-21.5),
    integrated_lufs: Some(-22.8),
    loudness_range_lu: Some(6.2),
    true_peak_dbtp: Some(-3.1),
};

const S: i64 = 1_000_000_000;

fn item_json(id: &str, secs: i64) -> Value {
    serde_json::json!({
        "id": id,
        "tams": {"store": "http://localhost:1", "flow_id": "00000000-0000-0000-0000-000000000001",
                 "timerange": format!("[0:0_{secs}:0)")}
    })
}

fn playlist_json(items: &[(&str, i64)]) -> Value {
    serde_json::json!({"id": "p", "items": items.iter().map(|(i, s)| item_json(i, *s)).collect::<Vec<_>>()})
}

impl Fake {
    fn new(items: &[(&str, i64)]) -> Arc<Self> {
        Self::build(items, true)
    }

    fn build(items: &[(&str, i64)], loudness_wired: bool) -> Arc<Self> {
        let mut pl: Playlist = serde_json::from_value(playlist_json(items)).unwrap();
        pl.revision = 1;
        let cfg = SchedulerConfig {
            preroll_lead_ns: 5 * S,
            ..SchedulerConfig::default()
        };
        let mut s = Scheduler::new(pl, cfg).unwrap();
        let ds = s.handle(0, Event::Start { index: 0 });
        Self::resolve_all(&mut s, 0, ds);
        Arc::new(Fake {
            sched: std::sync::Mutex::new(s),
            now: std::sync::atomic::AtomicI64::new(0),
            gone: Default::default(),
            loudness: loudness_wired.then(Default::default),
        })
    }

    fn resolve_all(s: &mut Scheduler, now: i64, mut ds: Vec<Decision>) -> Vec<Decision> {
        let mut i = 0;
        while i < ds.len() {
            if let Decision::Resolve { slot, .. } = ds[i].clone() {
                ds.extend(s.handle(
                    now,
                    Event::Resolved {
                        seq: slot.seq,
                        outcome: playout_core::scheduler::ResolveOutcome::Ready {
                            duration_ns: None,
                        },
                    },
                ));
            }
            i += 1;
        }
        ds
    }

    fn set_now(&self, secs: i64) {
        let t = secs * S;
        self.now.store(t, std::sync::atomic::Ordering::SeqCst);
        let mut s = self.sched.lock().unwrap();
        let ds = s.handle(t, Event::Tick);
        Self::resolve_all(&mut s, t, ds);
    }

    fn run(&self, ev: Event) -> Result<EditApplied, ControlError> {
        let t = self.now.load(std::sync::atomic::Ordering::SeqCst);
        let mut s = self.sched.lock().unwrap();
        let ds = s.handle(t, ev);
        let ds = Self::resolve_all(&mut s, t, ds);
        for d in ds {
            match d {
                Decision::EditApplied {
                    revision,
                    frozen_until_ns,
                    effect,
                    item_id,
                    expected_at_ns,
                    ..
                } => {
                    return Ok(EditApplied {
                        revision,
                        frozen_until_ns,
                        effects: vec![playout_core::control::EditEffect {
                            kind: effect,
                            item_id,
                            expected_at_ns,
                        }],
                        expected_at_ns,
                        unverified_items: vec![],
                    })
                }
                Decision::EditRejected { rejection, .. } => return Err(rejection.into()),
                _ => {}
            }
        }
        panic!("no answer")
    }

    fn preflight(&self, req: &EditRequest) -> Result<(), ControlError> {
        let gone = self.gone.lock().unwrap();
        let items: Vec<&playout_core::PlaylistItem> = match &req.op {
            playout_core::edit::EditOp::ReplaceItem { item, .. } => vec![item],
            playout_core::edit::EditOp::Append { items }
            | playout_core::edit::EditOp::Insert { items, .. } => items.iter().collect(),
            _ => vec![],
        };
        for it in items {
            if !it.tams.audio_flows.is_empty() {
                return Err(ControlError::Unsupported {
                    item_id: it.id.clone(),
                    feature: "audio_flows".into(),
                });
            }
            if gone.contains(&it.id) {
                return Err(ControlError::ItemGone {
                    item_id: it.id.clone(),
                });
            }
        }
        Ok(())
    }
}

impl LoudnessControl for Fake {
    fn loudness(&self) -> Result<LoudnessState, LoudnessControlError> {
        let Some(l) = &self.loudness else {
            return Err(LoudnessControlError::NotImplemented);
        };
        let settings = *l.lock().unwrap();
        Ok(
            LoudnessState::new(&settings, MEASURED)
                .expect("handlers only store validated settings"),
        )
    }
    async fn set_loudness(
        &self,
        settings: LoudnessSettings,
    ) -> Result<LoudnessState, LoudnessControlError> {
        let Some(l) = &self.loudness else {
            return Err(LoudnessControlError::NotImplemented);
        };
        *l.lock().unwrap() = settings;
        self.loudness()
    }
}

impl PlayoutControl for Fake {
    async fn edit(&self, req: EditRequest) -> Result<EditApplied, ControlError> {
        self.preflight(&req)?;
        self.run(Event::Edit {
            request_id: 0,
            request: req,
        })
    }
    async fn take(
        &self,
        item_id: &str,
        if_match: Option<u64>,
    ) -> Result<EditApplied, ControlError> {
        self.run(Event::Take {
            request_id: 0,
            item_id: item_id.into(),
            if_match,
        })
    }
    async fn cut(&self, if_match: Option<u64>) -> Result<EditApplied, ControlError> {
        self.run(Event::Cut {
            request_id: 0,
            if_match,
        })
    }
    fn playlist(&self) -> Arc<Playlist> {
        Arc::new(self.sched.lock().unwrap().playlist().clone())
    }
    fn view(&self) -> ControlView {
        let s = self.sched.lock().unwrap();
        let now = self.now.load(std::sync::atomic::Ordering::SeqCst);
        ControlView {
            revision: s.playlist().revision,
            on_air: s.current(),
            next: s.timeline(4).into_iter().skip(1).collect(),
            frozen_until_ns: s.editability(now).frozen_until_ns,
            now_ns: now,
            timeline_origin_unix_ns: 0,
            live_head_lag_ns: None,
            pending_cues: vec![],
            taking: None,
        }
    }
    fn events_since(&self, _: u64) -> Vec<StatusEvent> {
        vec![]
    }
}

type Resp = (StatusCode, Value, Option<String>, axum::http::HeaderMap);

async fn call_h(
    app: Router,
    method: &str,
    uri: &str,
    auth: Option<&str>,
    hdrs: &[(&str, &str)],
    body: Vec<u8>,
) -> Resp {
    let mut b = Request::builder().method(method).uri(uri);
    if let Some(a) = auth {
        b = b.header("authorization", a);
    }
    for (k, v) in hdrs {
        b = b.header(*k, *v);
    }
    let resp = app
        .oneshot(b.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let ct = headers
        .get("content-type")
        .map(|v| v.to_str().unwrap().to_string());
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let v = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, v, ct, headers)
}

async fn call(
    app: Router,
    method: &str,
    uri: &str,
    auth: Option<&str>,
    body: Vec<u8>,
) -> (StatusCode, Value, Option<String>) {
    let (s, v, c, _) = call_h(app, method, uri, auth, &[], body).await;
    (s, v, c)
}

fn app_with(token: Option<&str>, ctl: Arc<Fake>) -> Router {
    let cfg = ControlConfig {
        token: token.map(Arc::from),
        whep: None,
        ..Default::default()
    };
    router(&cfg, Some(ctl))
}

fn app(token: Option<&str>) -> Router {
    app_with(token, Fake::new(&[("A", 30), ("B", 30), ("C", 30)]))
}

fn body(v: Value) -> Vec<u8> {
    serde_json::to_vec(&v).unwrap()
}

#[test]
fn openapi_documents_every_route_and_error_code() {
    let doc: Value = serde_json::from_str(OPENAPI_JSON).expect("openapi.json is valid JSON");
    let paths = doc["paths"].as_object().unwrap();
    let documented: BTreeSet<(String, String)> = paths
        .iter()
        .flat_map(|(p, ops)| {
            ops.as_object()
                .unwrap()
                .keys()
                .filter(|k| {
                    ["get", "put", "patch", "post", "delete", "options"].contains(&k.as_str())
                })
                .map(move |m| (m.to_uppercase(), p.clone()))
                .collect::<Vec<_>>()
        })
        .collect();
    let implemented: BTreeSet<(String, String)> = ROUTES
        .iter()
        .chain(crate::whep::WHEP_ROUTES.iter())
        .map(|(m, p)| (m.to_string(), p.to_string()))
        .collect();
    assert_eq!(documented, implemented, "openapi.json and ROUTES differ");

    let codes: BTreeSet<&str> = doc["components"]["schemas"]["Problem"]["properties"]["code"]
        ["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    let known: BTreeSet<&str> = ERROR_CODES.iter().copied().collect();
    assert_eq!(codes, known, "Problem.code enum and ERROR_CODES differ");
}

#[tokio::test]
async fn get_playlist_returns_etag_of_the_revision() {
    let (s, v, _, h) = call_h(app(None), "GET", "/playlist", None, &[], vec![]).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(h.get("etag").unwrap(), "\"1\"");
    assert_eq!(v["items"].as_array().unwrap().len(), 3);
}

fn patch_replace(id: &str, with: &str) -> Vec<u8> {
    body(serde_json::json!({"op": "replace_item", "item_id": id, "item": item_json(with, 30)}))
}

#[tokio::test]
async fn s1_patch_with_if_match_applies_and_bumps_etag() {
    let ctl = Fake::new(&[("A", 30), ("B", 30), ("C", 30)]);
    ctl.set_now(5);
    for im in ["\"1\"", "1"] {
        let ctl = Fake::new(&[("A", 30), ("B", 30), ("C", 30)]);
        ctl.set_now(5);
        let (s, v, _, h) = call_h(
            app_with(None, ctl.clone()),
            "PATCH",
            "/playlist",
            None,
            &[("if-match", im)],
            patch_replace("C", "D"),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(v["revision"], 2);
        assert_eq!(h.get("etag").unwrap(), "\"2\"");
        assert_eq!(ctl.playlist().items[2].id, "D");
    }
}

#[tokio::test]
async fn s2_frozen_horizon_is_422_with_item_ids() {
    let ctl = Fake::new(&[("A", 30), ("B", 30), ("C", 30)]);
    ctl.set_now(25);
    let (s, v, ct, _) = call_h(
        app_with(None, ctl.clone()),
        "PATCH",
        "/playlist",
        None,
        &[("if-match", "\"1\"")],
        patch_replace("B", "D"),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(ct.as_deref(), Some("application/problem+json"));
    assert_eq!(v["code"], "frozen_horizon");
    assert_eq!(v["item_ids"][0], "B");
    assert!(v["frozen_until_ns"].as_i64().unwrap() >= 35 * S);
    assert_eq!(ctl.playlist().revision, 1);
    // with take: applied, effect took
    let mut b: Value = serde_json::from_slice(&patch_replace("B", "D")).unwrap();
    b["take"] = true.into();
    let (s, v, _, _) = call_h(
        app_with(None, ctl.clone()),
        "PATCH",
        "/playlist",
        None,
        &[("if-match", "1")],
        body(b),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["effects"][0]["kind"], "took");
}

#[tokio::test]
async fn s3_conflict_missing_and_malformed_if_match() {
    let ctl = Fake::new(&[("A", 30), ("B", 30), ("C", 30)]);
    let a = || app_with(None, ctl.clone());
    let (s, _, _, _) = call_h(
        a(),
        "PATCH",
        "/playlist",
        None,
        &[("if-match", "1")],
        patch_replace("C", "D"),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, v, _, _) = call_h(
        a(),
        "PATCH",
        "/playlist",
        None,
        &[("if-match", "1")],
        patch_replace("C", "E"),
    )
    .await;
    assert_eq!(
        (s, v["code"].as_str(), v["current_revision"].as_u64()),
        (StatusCode::CONFLICT, Some("revision_conflict"), Some(2))
    );
    let (s, v, _, _) = call_h(
        a(),
        "PATCH",
        "/playlist",
        None,
        &[],
        patch_replace("C", "E"),
    )
    .await;
    assert_eq!(
        (s, v["code"].as_str()),
        (
            StatusCode::PRECONDITION_REQUIRED,
            Some("precondition_required")
        )
    );
    for bad in ["W/\"2\"", "abc", "\"2"] {
        let (s, v, _, _) = call_h(
            a(),
            "PATCH",
            "/playlist",
            None,
            &[("if-match", bad)],
            patch_replace("C", "E"),
        )
        .await;
        assert_eq!(
            (s, v["code"].as_str()),
            (StatusCode::BAD_REQUEST, Some("invalid_json")),
            "{bad}"
        );
    }
    let (s, v, _, _) = call_h(
        a(),
        "PATCH",
        "/playlist",
        None,
        &[("if-match", "2")],
        b"{not json".to_vec(),
    )
    .await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::BAD_REQUEST, Some("invalid_json"))
    );
}

#[tokio::test]
async fn put_replaces_playlist_and_unknown_item_is_404() {
    let ctl = Fake::new(&[("A", 30), ("B", 30), ("C", 30)]);
    let a = || app_with(None, ctl.clone());
    let (s, _, _, _) = call_h(
        a(),
        "PUT",
        "/playlist",
        None,
        &[],
        body(playlist_json(&[("A", 30)])),
    )
    .await;
    assert_eq!(s, StatusCode::PRECONDITION_REQUIRED);
    let (s, v, _, _) = call_h(
        a(),
        "PUT",
        "/playlist",
        None,
        &[("if-match", "1")],
        body(playlist_json(&[("A", 30), ("B", 30), ("X", 30)])),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(ctl.playlist().items[2].id, "X");
    let (s, v, _, _) = call_h(
        a(),
        "PATCH",
        "/playlist",
        None,
        &[("if-match", "2")],
        patch_replace("nope", "D"),
    )
    .await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::NOT_FOUND, Some("unknown_item"))
    );
    let (s, v, _, _) = call_h(
        a(),
        "PUT",
        "/playlist",
        None,
        &[("if-match", "2")],
        body(serde_json::json!({"id":"p","items":[]})),
    )
    .await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("invalid_playlist"))
    );
}

#[tokio::test]
async fn s4_take_and_s5_cut_answer_202() {
    let ctl = Fake::new(&[("A", 60), ("B", 30), ("C", 30)]);
    ctl.set_now(10);
    let (s, v, _, _) = call_h(
        app_with(None, ctl.clone()),
        "POST",
        "/take",
        None,
        &[],
        body(serde_json::json!({"item_id":"C"})),
    )
    .await;
    assert_eq!(
        (s, v["code"].as_str()),
        (
            StatusCode::PRECONDITION_REQUIRED,
            Some("precondition_required")
        )
    );
    for (hdr, bd) in [
        (
            vec![("if-match", "\"1\"")],
            serde_json::json!({"item_id":"C"}),
        ),
        (vec![], serde_json::json!({"item_id":"C","if_match":1})),
    ] {
        let ctl = Fake::new(&[("A", 60), ("B", 30), ("C", 30)]);
        ctl.set_now(10);
        let (s, v, _, _) = call_h(app_with(None, ctl), "POST", "/take", None, &hdr, body(bd)).await;
        assert_eq!(s, StatusCode::ACCEPTED, "{v}");
        assert_eq!(v["effects"][0]["kind"], "took");
        assert_eq!(v["effects"][0]["item_id"], "C");
    }
    let (s, v, _, _) = call_h(
        app_with(None, ctl.clone()),
        "POST",
        "/take",
        None,
        &[("if-match", "1")],
        body(serde_json::json!({"item_id":"zzz"})),
    )
    .await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::NOT_FOUND, Some("unknown_item"))
    );
    let (s, v, _, _) = call_h(
        app_with(None, ctl.clone()),
        "POST",
        "/cut",
        None,
        &[("if-match", "1")],
        vec![],
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    assert!(v["expected_at_ns"].is_i64() || v["expected_at_ns"].is_null());
    let (s, v, _, _) = call_h(
        app_with(None, ctl),
        "POST",
        "/cut",
        None,
        &[("if-match", "7")],
        vec![],
    )
    .await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::CONFLICT, Some("revision_conflict"))
    );
}

#[tokio::test]
async fn preflight_errors_map_to_item_gone_and_unsupported() {
    let ctl = Fake::new(&[("A", 30), ("B", 30), ("C", 30)]);
    ctl.gone.lock().unwrap().push("D".into());
    let a = || app_with(None, ctl.clone());
    let (s, v, _, _) = call_h(
        a(),
        "PATCH",
        "/playlist",
        None,
        &[("if-match", "1")],
        patch_replace("C", "D"),
    )
    .await;
    assert_eq!(
        (s, v["code"].as_str(), v["item_id"].as_str()),
        (StatusCode::CONFLICT, Some("item_gone"), Some("D"))
    );
    let mut it = item_json("E", 30);
    it["tams"]["audio_flows"] = serde_json::json!(["00000000-0000-0000-0000-000000000002"]);
    let b = body(serde_json::json!({"op":"replace_item","item_id":"C","item":it}));
    let (s, v, _, _) = call_h(a(), "PATCH", "/playlist", None, &[("if-match", "1")], b).await;
    assert_eq!(
        (s, v["code"].as_str(), v["feature"].as_str()),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Some("unsupported"),
            Some("audio_flows")
        )
    );
}

#[tokio::test]
async fn subtitle_flows_validated_not_unsupported() {
    let ctl = Fake::new(&[("A", 30), ("B", 30), ("C", 30)]);
    let a = || app_with(None, ctl.clone());
    let with_subs = |lang: &str| {
        let mut it = item_json("E", 30);
        it["tams"]["subtitle_flows"] = serde_json::json!([
            {"flow_id": "00000000-0000-0000-0000-000000000003", "lang": lang}
        ]);
        body(serde_json::json!({"op":"replace_item","item_id":"C","item":it}))
    };
    let (s, v, _, _) = call_h(
        a(),
        "PATCH",
        "/playlist",
        None,
        &[("if-match", "1")],
        with_subs("SV"),
    )
    .await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("invalid_playlist"))
    );
    let (s, v, _, _) = call_h(
        a(),
        "PATCH",
        "/playlist",
        None,
        &[("if-match", "1")],
        with_subs("swe"),
    )
    .await;
    assert!(s.is_success(), "{s} {v}");
    assert_ne!(v["code"].as_str(), Some("unsupported"));
}

#[tokio::test]
async fn status_and_events() {
    let ctl = Fake::new(&[("A", 30), ("B", 30)]);
    ctl.set_now(3);
    let (s, v, _, _) = call_h(
        app_with(None, ctl.clone()),
        "GET",
        "/status",
        None,
        &[],
        vec![],
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["revision"], 1);
    assert_eq!(v["on_air"]["slot"]["item_id"], "A");
    let (s, v, _, _) = call_h(
        app_with(None, ctl.clone()),
        "GET",
        "/events?since=0",
        None,
        &[],
        vec![],
    )
    .await;
    assert_eq!((s, v.is_array()), (StatusCode::OK, true));
    let (s, _, _, _) = call_h(
        app_with(None, ctl),
        "GET",
        "/events?since=x",
        None,
        &[],
        vec![],
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn status_reports_each_playlist_source() {
    use super::PlaylistSource;
    for (src, want) in [
        (PlaylistSource::File, "file"),
        (PlaylistSource::Json, "json"),
        (PlaylistSource::Url, "url"),
        (PlaylistSource::Empty, "empty"),
    ] {
        let cfg = ControlConfig {
            playlist_source: src,
            ..Default::default()
        };
        let app = router(&cfg, Some(Fake::new(&[("A", 30)])));
        let (s, v, _, _) = call_h(app, "GET", "/status", None, &[], vec![]).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(v["playlist_source"], want);
        // Additive: the core view fields are still at the top level.
        assert_eq!(v["on_air"]["slot"]["item_id"], "A");
        assert!(v["timeline_origin_unix_ns"].is_i64());
    }
}

#[tokio::test]
async fn bearer_token_protects_control_routes_only() {
    let (s, v, _) = call(app(Some("s3cret")), "GET", "/status", None, vec![]).await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::UNAUTHORIZED, Some("unauthorized"))
    );
    let (s, _, _) = call(
        app(Some("s3cret")),
        "GET",
        "/status",
        Some("Bearer wrong"),
        vec![],
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (s, _, _) = call(
        app(Some("s3cret")),
        "GET",
        "/status",
        Some("Bearer s3cret"),
        vec![],
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _, _) = call(app(Some("s3cret")), "GET", "/health", None, vec![]).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _, _) = call(app(Some("s3cret")), "GET", "/openapi.json", None, vec![]).await;
    assert_eq!(s, StatusCode::OK);
}

#[tokio::test]
async fn oversized_body_is_413_problem_json_on_the_real_router() {
    let big = vec![b'a'; MAX_BODY_BYTES + 10];
    let (s, v, ct, _) = call_h(
        app(None),
        "PUT",
        "/playlist",
        None,
        &[("if-match", "1")],
        big,
    )
    .await;
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(ct.as_deref(), Some("application/problem+json"));
    assert_eq!(v["code"], "payload_too_large");
}

#[tokio::test]
async fn control_routes_are_503_until_the_pipeline_is_up() {
    let cfg = ControlConfig::default();
    let (s, v, _) = call(router::<Fake>(&cfg, None), "GET", "/status", None, vec![]).await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::SERVICE_UNAVAILABLE, Some("not_ready"))
    );
    let (s, v, _) = call(router::<Fake>(&cfg, None), "GET", "/ready", None, vec![]).await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::SERVICE_UNAVAILABLE, Some("not_ready"))
    );
    let (s, _, _) = call(app(None), "GET", "/ready", None, vec![]).await;
    assert_eq!(s, StatusCode::OK);
}

#[test]
fn problem_bodies_never_contain_secrets() {
    let e = ApiError::unauthorized();
    let text = e.body().to_string();
    assert!(!text.to_lowercase().contains("bearer s3cret"));
}

const VIEW: &str = "sentinel-view-token-ghi";
const CONTROL: &str = "sentinel-control-token-jkl";

fn app_scoped(control: Option<&str>, view: Option<&str>) -> Router {
    let cfg = ControlConfig {
        token: control.map(Arc::from),
        whep: Some(crate::whep::test_wiring(view)),
        ..Default::default()
    };
    router(&cfg, Some(Fake::new(&[("A", 30), ("B", 30), ("C", 30)])))
}

/// Status of every control route (`/playlist`, `/take`, `/cut`, `/status`, `/events`,
/// `/api/loudness`) with `auth`.
async fn control_statuses(app: &Router, auth: Option<&str>) -> Vec<StatusCode> {
    let auth = auth.map(|t| format!("Bearer {t}"));
    let mut out = Vec::new();
    for (m, uri, body) in [
        ("GET", "/playlist", vec![]),
        ("PATCH", "/playlist", patch_replace("A", "B")),
        ("PUT", "/playlist", body(playlist_json(&[("A", 30)]))),
        ("POST", "/take", body(serde_json::json!({"item_id": "B"}))),
        ("POST", "/cut", vec![]),
        ("GET", "/status", vec![]),
        ("GET", "/events", vec![]),
        ("GET", "/api/loudness", vec![]),
        (
            "PUT",
            "/api/loudness",
            body(serde_json::json!({"enabled": true, "preset": "r128"})),
        ),
    ] {
        let (s, _, _, _) = call_h(app.clone(), m, uri, auth.as_deref(), &[], body).await;
        out.push(s);
    }
    out
}

async fn view_status(app: &Router, uri: &str, auth: Option<&str>) -> StatusCode {
    let auth = auth.map(|t| format!("Bearer {t}"));
    call(app.clone(), "GET", uri, auth.as_deref(), vec![])
        .await
        .0
}

#[tokio::test]
async fn view_token_is_rejected_on_control_routes_and_accepted_on_the_monitor() {
    let app = app_scoped(Some(CONTROL), Some(VIEW));
    for s in control_statuses(&app, Some(VIEW)).await {
        assert_eq!(s, StatusCode::UNAUTHORIZED);
    }
    for uri in ["/monitor/status", "/monitor/stats"] {
        assert_eq!(view_status(&app, uri, Some(VIEW)).await, StatusCode::OK);
        assert_eq!(view_status(&app, uri, Some(CONTROL)).await, StatusCode::OK);
        assert_eq!(view_status(&app, uri, None).await, StatusCode::UNAUTHORIZED);
    }
    // the control token passes every control route (past auth: no 401)
    for s in control_statuses(&app, Some(CONTROL)).await {
        assert_ne!(s, StatusCode::UNAUTHORIZED);
    }
}

#[tokio::test]
async fn view_token_without_control_token_leaves_control_open_and_monitor_protected() {
    let app = app_scoped(None, Some(VIEW));
    for s in control_statuses(&app, None).await {
        assert_ne!(s, StatusCode::UNAUTHORIZED);
    }
    assert_eq!(
        view_status(&app, "/monitor/status", None).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        view_status(&app, "/monitor/status", Some(VIEW)).await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn without_view_token_monitor_follows_the_control_token() {
    let app = app_scoped(Some(CONTROL), None);
    assert_eq!(
        view_status(&app, "/monitor/status", Some(VIEW)).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        view_status(&app, "/monitor/status", Some(CONTROL)).await,
        StatusCode::OK
    );
    let app = app_scoped(None, None);
    assert_eq!(
        view_status(&app, "/monitor/status", None).await,
        StatusCode::OK
    );
}

/// Captured `tracing` output (all levels) for log scans.
#[derive(Clone, Default)]
struct Captured(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Captured {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

#[tokio::test(flavor = "current_thread")]
async fn tokens_never_reach_the_logs_and_open_control_is_warned() {
    let cap = Captured::default();
    let w = cap.clone();
    let sub = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(move || w.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(sub);

    let cfg = ControlConfig {
        token: None,
        whep: Some(crate::whep::test_wiring(Some(VIEW))),
        ..Default::default()
    };
    cfg.warn_if_open();
    let app = app_scoped(Some(CONTROL), Some(VIEW));
    // A callsite first registered by a parallel test (no subscriber on that thread) can cache
    // "never"; make sure the request-log callsite is registered, then recompute its interest.
    view_status(&app, "/health", None).await;
    tracing::callsite::rebuild_interest_cache();
    for t in [Some(VIEW), Some(CONTROL), Some("wrong")] {
        control_statuses(&app, t).await;
        view_status(&app, "/monitor/status", t).await;
        view_status(&app, "/monitor/stats", t).await;
    }
    let logs = cap.text();
    assert!(
        logs.contains("MONITOR_VIEW_TOKEN is set but CONTROL_API_TOKEN is not"),
        "{logs}"
    );
    assert!(
        logs.contains("path=\"/monitor/status\""),
        "request log captured: {logs}"
    );
    assert!(!logs.contains(VIEW) && !logs.contains(CONTROL), "{logs}");
}

#[test]
fn view_warning_only_when_the_view_token_is_set() {
    let mut cfg = ControlConfig::default();
    assert!(!cfg.view_protected());
    cfg.whep = Some(crate::whep::test_wiring(None));
    assert!(!cfg.view_protected());
    cfg.whep = Some(crate::whep::test_wiring(Some(VIEW)));
    assert!(cfg.view_protected());
}

fn assert_measured(v: &Value) {
    let m = v["measured"]
        .as_object()
        .expect("measured is always present");
    let keys: BTreeSet<&str> = m.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        BTreeSet::from([
            "momentaryLufs",
            "shortTermLufs",
            "integratedLufs",
            "loudnessRangeLu",
            "truePeakDbtp"
        ])
    );
    assert_eq!(m["momentaryLufs"], Value::Null);
    assert_eq!(m["shortTermLufs"], -21.5);
    assert_eq!(m["integratedLufs"], -22.8);
}

#[tokio::test]
async fn loudness_requires_the_bearer_token() {
    let put = || body(serde_json::json!({"enabled": true, "preset": "r128"}));
    for (m, b) in [("GET", vec![]), ("PUT", put())] {
        let (s, v, ct) = call(app(Some(CONTROL)), m, "/api/loudness", None, b).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED, "{m}");
        assert_eq!(v["code"], "unauthorized");
        assert_eq!(ct.as_deref(), Some("application/problem+json"));
    }
    let auth = format!("Bearer {CONTROL}");
    let (s, _, _) = call(
        app(Some(CONTROL)),
        "GET",
        "/api/loudness",
        Some(&auth),
        vec![],
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _, _) = call(
        app(Some(CONTROL)),
        "PUT",
        "/api/loudness",
        Some(&auth),
        put(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
}

#[tokio::test]
async fn loudness_get_reports_off_r128_with_measured() {
    let (s, v, ct) = call(app(None), "GET", "/api/loudness", None, vec![]).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(ct.as_deref(), Some("application/json"));
    assert_eq!(v["enabled"], false);
    assert_eq!(v["preset"], "r128");
    assert_eq!(v["targetLufs"], -23.0);
    assert_eq!(v["truePeakDbtp"], -1.0);
    assert_measured(&v);
}

#[tokio::test]
async fn loudness_off_on_round_trip() {
    let ctl = Fake::new(&[("A", 30)]);
    let put = |v: Value| {
        let app = app_with(None, ctl.clone());
        async move { call(app, "PUT", "/api/loudness", None, body(v)).await }
    };
    let get = || {
        let app = app_with(None, ctl.clone());
        async move { call(app, "GET", "/api/loudness", None, vec![]).await }
    };

    // on, custom target
    let (s, v, _) = put(serde_json::json!({
        "enabled": true, "preset": "custom", "targetLufs": -16, "truePeakDbtp": -1.5
    }))
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        (v["enabled"].clone(), v["preset"].clone()),
        (Value::Bool(true), Value::from("custom"))
    );
    assert_eq!(
        (v["targetLufs"].as_f64(), v["truePeakDbtp"].as_f64()),
        (Some(-16.0), Some(-1.5))
    );
    assert_measured(&v);
    let (_, g, _) = get().await;
    assert_eq!(g, v);

    // off again with a85: the preset target is resolved, measured still present
    let (s, v, _) = put(serde_json::json!({"enabled": false, "preset": "a85"})).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["enabled"], false);
    assert_eq!(
        (v["targetLufs"].as_f64(), v["truePeakDbtp"].as_f64()),
        (Some(-24.0), Some(-2.0))
    );
    assert_measured(&v);
    let (_, g, _) = get().await;
    assert_eq!(g, v);
    assert_eq!(*ctl.loudness.as_ref().unwrap().lock().unwrap(), {
        LoudnessSettings {
            enabled: false,
            preset: LoudnessPreset::A85,
            ..Default::default()
        }
    });
}

#[tokio::test]
async fn loudness_put_rejects_bad_json_and_unknown_fields_with_400() {
    for b in [
        b"{not json".to_vec(),
        vec![],
        body(serde_json::json!({"enabled": true, "preset": "r128", "gain": 3})),
        body(serde_json::json!({"enabled": true, "preset": "loud"})),
        body(serde_json::json!({"preset": "r128"})),
        body(serde_json::json!({"enabled": "yes", "preset": "r128"})),
    ] {
        let ctl = Fake::new(&[("A", 30)]);
        let (s, v, ct) = call(app_with(None, ctl.clone()), "PUT", "/api/loudness", None, b).await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        assert_eq!(v["code"], "invalid_json");
        assert_eq!(ct.as_deref(), Some("application/problem+json"));
        // nothing applied
        assert_eq!(
            *ctl.loudness.as_ref().unwrap().lock().unwrap(),
            LoudnessSettings::default()
        );
    }
}

#[tokio::test]
async fn loudness_put_rejects_rule_and_range_violations_with_422() {
    for (b, reason, field) in [
        (
            serde_json::json!({"enabled": true, "preset": "r128", "targetLufs": -23}),
            "loudness_field_not_allowed",
            "targetLufs",
        ),
        (
            serde_json::json!({"enabled": true, "preset": "a85", "truePeakDbtp": -2}),
            "loudness_field_not_allowed",
            "truePeakDbtp",
        ),
        (
            serde_json::json!({"enabled": true, "preset": "custom", "targetLufs": -20}),
            "loudness_field_required",
            "truePeakDbtp",
        ),
        (
            serde_json::json!({"enabled": true, "preset": "custom", "targetLufs": -41, "truePeakDbtp": -1}),
            "loudness_out_of_range",
            "targetLufs",
        ),
        (
            serde_json::json!({"enabled": false, "preset": "custom", "targetLufs": -20, "truePeakDbtp": 0.5}),
            "loudness_out_of_range",
            "truePeakDbtp",
        ),
    ] {
        let ctl = Fake::new(&[("A", 30)]);
        let (s, v, ct) = call(
            app_with(None, ctl.clone()),
            "PUT",
            "/api/loudness",
            None,
            body(b),
        )
        .await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{reason} {field}");
        assert_eq!(ct.as_deref(), Some("application/problem+json"));
        assert_eq!(v["code"], "invalid_loudness");
        assert_eq!(v["reason"], reason);
        assert_eq!(v["field"], field);
        if reason == "loudness_out_of_range" {
            assert!(v["min"].is_number() && v["max"].is_number());
        }
        assert_eq!(
            *ctl.loudness.as_ref().unwrap().lock().unwrap(),
            LoudnessSettings::default()
        );
    }
}

#[tokio::test]
async fn loudness_is_501_without_capable_pipeline_and_503_before_the_pipeline() {
    let unwired = || app_with(None, Fake::build(&[("A", 30)], false));
    let (s, v, _) = call(unwired(), "GET", "/api/loudness", None, vec![]).await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::NOT_IMPLEMENTED, Some("not_implemented"))
    );
    let b = body(serde_json::json!({"enabled": true, "preset": "r128"}));
    let (s, v, _) = call(unwired(), "PUT", "/api/loudness", None, b).await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::NOT_IMPLEMENTED, Some("not_implemented"))
    );
    // validation still runs first, so a bad body is 422 even without a loudness pipeline
    let b = body(serde_json::json!({"enabled": true, "preset": "r128", "targetLufs": -20}));
    let (s, _, _) = call(unwired(), "PUT", "/api/loudness", None, b).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);

    let cfg = ControlConfig::default();
    let (s, v, _) = call(
        router::<Fake>(&cfg, None),
        "GET",
        "/api/loudness",
        None,
        vec![],
    )
    .await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::SERVICE_UNAVAILABLE, Some("not_ready"))
    );
}

#[test]
fn loudness_control_invalid_maps_to_422_invalid_loudness() {
    let e: ApiError = LoudnessControlError::Invalid(LoudnessError::OutOfRange {
        field: "targetLufs",
        value: -2.0,
        min: -70.0,
        max: -5.0,
    })
    .into();
    assert_eq!(
        (e.status, e.code),
        (StatusCode::UNPROCESSABLE_ENTITY, "invalid_loudness")
    );
    assert_eq!(e.body()["reason"], "loudness_out_of_range");
    assert_eq!(e.body()["field"], "targetLufs");
    let e: ApiError = LoudnessControlError::NotImplemented.into();
    assert_eq!(
        (e.status, e.code),
        (StatusCode::NOT_IMPLEMENTED, "not_implemented")
    );
}

#[tokio::test]
async fn loudness_trait_defaults_are_not_implemented() {
    struct Bare;
    impl LoudnessControl for Bare {}
    assert_eq!(Bare.loudness(), Err(LoudnessControlError::NotImplemented));
    assert_eq!(
        Bare.set_loudness(LoudnessSettings::default()).await,
        Err(LoudnessControlError::NotImplemented)
    );
}

#[test]
fn openapi_loudness_schemas_match_the_core_types() {
    let doc: Value = serde_json::from_str(OPENAPI_JSON).unwrap();
    let schemas = &doc["components"]["schemas"];
    let props = |name: &str| -> BTreeSet<String> {
        schemas[name]["properties"]
            .as_object()
            .unwrap_or_else(|| panic!("{name} has properties"))
            .keys()
            .cloned()
            .collect()
    };
    let keys = |v: Value| -> BTreeSet<String> { v.as_object().unwrap().keys().cloned().collect() };

    let state = LoudnessState::new(&LoudnessSettings::default(), MEASURED).unwrap();
    let state = serde_json::to_value(state).unwrap();
    assert_eq!(props("LoudnessState"), keys(state.clone()));
    assert_eq!(props("LoudnessMeasured"), keys(state["measured"].clone()));
    let full = LoudnessSettings {
        enabled: true,
        preset: LoudnessPreset::Custom,
        target_lufs: Some(-20.0),
        true_peak_dbtp: Some(-1.0),
    };
    assert_eq!(
        props("LoudnessSettings"),
        keys(serde_json::to_value(full).unwrap())
    );
    assert_eq!(schemas["LoudnessSettings"]["additionalProperties"], false);
    let presets: Vec<Value> = [
        LoudnessPreset::R128,
        LoudnessPreset::A85,
        LoudnessPreset::Custom,
    ]
    .iter()
    .map(|p| serde_json::to_value(p).unwrap())
    .collect();
    assert_eq!(
        schemas["LoudnessPreset"]["enum"].as_array().unwrap(),
        &presets
    );
}
