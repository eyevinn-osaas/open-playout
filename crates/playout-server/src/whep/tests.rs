use super::*;
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use http_body_util::BodyExt;
use playout_pipeline::monitor::{FakeBehavior, FakeCall, MonitorError};
use tower::ServiceExt;

const OFFER: &str = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\na=ice-ufrag:abcd\r\na=ice-pwd:0123456789012345678901\r\n";
const SENTINEL_SECRET: &str = "sentinel-turn-secret-xyz";
const SENTINEL_TOKEN: &str = "sentinel-api-token-abc";
const SENTINEL_VIEW: &str = "sentinel-view-token-def";

fn ice(policy: IcePolicy, rest: bool) -> IceSettings {
    IceSettings {
        policy,
        stun_urls: vec!["stun:stun.test:3478".into()],
        turn_urls: vec![
            "turn:turn.test:3478?transport=tcp".into(),
            "turns:turn.test:5349?transport=tcp".into(),
        ],
        static_cred: (!rest).then(|| ("alice".to_string(), SecretString::new("static-pw"))),
        rest: rest.then(|| RestCredConfig {
            secret: SecretString::new(SENTINEL_SECRET),
            ttl: Duration::from_secs(3600),
            label: "playout".into(),
        }),
        tls_ca_file: None,
        allow_udp: false,
    }
}

fn cfg(ice: IceSettings, origins: &[&str]) -> Arc<WhepConfig> {
    Arc::new(WhepConfig {
        enabled: true,
        cors_origins: origins.iter().map(|s| s.to_string()).collect(),
        ice,
        max_body_bytes: 64 * 1024,
        shims: Arc::new(TlsShims::none()),
        srt_view_url: Some(SecretString::new("srt://view.example:9000?streamid=v")),
        srt_view_url_derived: false,
        view_token: None,
    })
}

/// `cfg` with `MONITOR_VIEW_TOKEN` set.
fn with_view(c: Arc<WhepConfig>, view: &str) -> Arc<WhepConfig> {
    let mut c = (*c).clone();
    c.view_token = Some(SecretString::new(view));
    Arc::new(c)
}

fn authed(method: &str, uri: &str, token: Option<&str>, ct: &str, body: &str) -> Request<Body> {
    let mut r = Request::builder().method(method).uri(uri);
    if let Some(t) = token {
        r = r.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    if !ct.is_empty() {
        r = r.header(header::CONTENT_TYPE, ct);
    }
    r.body(Body::from(body.to_string())).unwrap()
}

const FRAG: &str = "a=ice-ufrag:abcd\r\na=ice-pwd:0123456789012345678901\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=mid:1\r\n\
a=candidate:1 1 udp 2113937151 192.0.2.1 5000 typ host\r\na=end-of-candidates\r\n";

/// Runs the whole `view` scope with `token`; returns the statuses and whether discovery
/// (OPTIONS and GET) carried TURN credentials.
async fn view_scope(app: &Router, token: Option<&str>) -> (Vec<StatusCode>, bool, bool) {
    let mut sts = Vec::new();
    for req in [
        authed("GET", "/monitor/status", token, "", ""),
        authed("GET", "/monitor/stats", token, "", ""),
        authed("POST", "/whep", token, "application/sdp", OFFER),
        authed(
            "PATCH",
            "/whep/fake-1",
            token,
            "application/trickle-ice-sdpfrag",
            FRAG,
        ),
        authed("DELETE", "/whep/fake-1", token, "", ""),
    ] {
        sts.push(send(app, req).await.0);
    }
    let creds = |h: &axum::http::HeaderMap| links(h).iter().any(|l| l.contains("credential="));
    let (_, h, _) = send(app, authed("OPTIONS", "/whep", token, "", "")).await;
    let opt = creds(&h);
    let (_, h, _) = send(app, authed("GET", "/whep", token, "", "")).await;
    (sts, opt, creds(&h))
}

const VIEW_OK: [StatusCode; 5] = [
    StatusCode::OK,
    StatusCode::OK,
    StatusCode::CREATED,
    StatusCode::NO_CONTENT,
    StatusCode::OK,
];

fn app(cfg: Arc<WhepConfig>, monitor: MonitorHandle, token: Option<&str>) -> Router {
    router_with(
        cfg,
        monitor,
        token.map(Arc::from),
        Arc::new(TlsShims::none()),
        Arc::new(|| 1_000_000),
    )
}

fn simple(monitor: MonitorHandle) -> Router {
    app(cfg(ice(IcePolicy::All, false), &["*"]), monitor, None)
}

async fn send(app: &Router, req: Request<Body>) -> (StatusCode, axum::http::HeaderMap, String) {
    let resp = app.clone().oneshot(req).await.unwrap();
    let (parts, body) = resp.into_parts();
    let bytes = body.collect().await.unwrap().to_bytes();
    (
        parts.status,
        parts.headers,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

fn post(body: &str) -> Request<Body> {
    Request::post("/whep")
        .header(header::CONTENT_TYPE, "application/sdp")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn patch(id: &str, ct: &str, body: &str) -> Request<Body> {
    Request::patch(format!("/whep/{id}"))
        .header(header::CONTENT_TYPE, ct)
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn links(h: &axum::http::HeaderMap) -> Vec<String> {
    h.get_all(header::LINK)
        .iter()
        .map(|v| v.to_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn post_creates_session_with_headers() {
    let m = MonitorHandle::fake(FakeBehavior::accept(4));
    let app = app(cfg(ice(IcePolicy::All, true), &["*"]), m.clone(), None);
    let (st, h, body) = send(&app, post(OFFER)).await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(h[header::CONTENT_TYPE], "application/sdp");
    assert_eq!(h[header::LOCATION], "/whep/fake-1");
    assert_eq!(h["accept-patch"], "application/trickle-ice-sdpfrag");
    assert!(h.contains_key(header::ETAG));
    assert!(body.starts_with("v=0"));
    let l = links(&h);
    assert_eq!(l.len(), 3);
    assert!(l[0].starts_with("<stun:stun.test:3478>; rel=\"ice-server\""));
    assert!(l[1].contains("username=\"1003600:playout\""), "{l:?}");
    assert!(l[1].contains("credential=\""));
    assert!(l[2].starts_with("<turns:turn.test:5349?transport=tcp>"));
    // The session handed to the monitor carries credentials and a max_age.
    match &m.fake_calls()[0] {
        FakeCall::Create {
            has_credentials,
            max_age,
            policy,
            ..
        } => {
            assert!(*has_credentials);
            assert_eq!(*max_age, Some(Duration::from_secs(3540)));
            assert_eq!(*policy, IcePolicy::All);
        }
        c => panic!("{c:?}"),
    }
}

#[tokio::test]
async fn post_error_mapping() {
    let cases = [
        (MonitorError::Disabled, 503, "monitor_disabled", false),
        (MonitorError::NotReady, 503, "not_ready", true),
        (MonitorError::Full { max: 2 }, 503, "monitor_full", true),
        (
            MonitorError::InvalidOffer("x".into()),
            400,
            "invalid_offer",
            false,
        ),
        (
            MonitorError::NoCommonCodec("vp8".into()),
            422,
            "no_common_codec",
            false,
        ),
        (
            MonitorError::GatherTimeout,
            504,
            "ice_gather_timeout",
            false,
        ),
        (
            MonitorError::Internal("boom".into()),
            503,
            "not_ready",
            true,
        ),
    ];
    for (e, status, code, retry) in cases {
        let m = MonitorHandle::fake(FakeBehavior::Unavailable {
            error: e,
            max_viewers: 2,
        });
        let (st, h, body) = send(&simple(m), post(OFFER)).await;
        assert_eq!(st.as_u16(), status, "{code}");
        assert_eq!(h[header::CONTENT_TYPE], "application/problem+json");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["code"], code);
        assert_eq!(h.contains_key(header::RETRY_AFTER), retry, "{code}");
        assert!(!body.contains("boom"));
    }
}

#[tokio::test]
async fn post_validation() {
    let m = MonitorHandle::fake(FakeBehavior::accept(4));
    let app = simple(m.clone());
    let req = Request::post("/whep")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(OFFER))
        .unwrap();
    assert_eq!(send(&app, req).await.0, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(send(&app, post("hello")).await.0, StatusCode::BAD_REQUEST);
    let big = format!("v=0\r\n{}", "a=x\r\n".repeat(20_000));
    let (st, _, body) = send(&app, post(&big)).await;
    assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(body.contains("payload_too_large"));
    assert!(
        m.fake_calls().is_empty(),
        "no session created for rejected requests"
    );
    // charset parameter on the content type is fine
    let req = Request::post("/whep")
        .header(header::CONTENT_TYPE, "application/sdp; charset=utf-8")
        .body(Body::from(OFFER))
        .unwrap();
    assert_eq!(send(&app, req).await.0, StatusCode::CREATED);
}

#[tokio::test]
async fn cap_is_503_with_retry_after() {
    let m = MonitorHandle::fake(FakeBehavior::accept(1));
    let app = simple(m);
    assert_eq!(send(&app, post(OFFER)).await.0, StatusCode::CREATED);
    let (st, h, _) = send(&app, post(OFFER)).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(h[header::RETRY_AFTER], "5");
}

#[tokio::test]
async fn auth_matrix() {
    let m = MonitorHandle::fake(FakeBehavior::accept(4));
    let app = app(
        cfg(ice(IcePolicy::All, true), &["*"]),
        m,
        Some(SENTINEL_TOKEN),
    );
    assert_eq!(send(&app, post(OFFER)).await.0, StatusCode::UNAUTHORIZED);
    let bad = Request::post("/whep")
        .header(header::CONTENT_TYPE, "application/sdp")
        .header(header::AUTHORIZATION, "Bearer nope")
        .body(Body::from(OFFER))
        .unwrap();
    assert_eq!(send(&app, bad).await.0, StatusCode::UNAUTHORIZED);
    let ok = Request::post("/whep")
        .header(header::CONTENT_TYPE, "application/sdp")
        .header(header::AUTHORIZATION, format!("Bearer {SENTINEL_TOKEN}"))
        .body(Body::from(OFFER))
        .unwrap();
    let (st, h, _) = send(&app, ok).await;
    assert_eq!(st, StatusCode::CREATED);
    assert!(links(&h).iter().any(|l| l.contains("credential=")));
    let del = Request::delete("/whep/fake-1").body(Body::empty()).unwrap();
    assert_eq!(send(&app, del).await.0, StatusCode::UNAUTHORIZED);
    let st = Request::get("/monitor/status").body(Body::empty()).unwrap();
    assert_eq!(send(&app, st).await.0, StatusCode::UNAUTHORIZED);
    // the viewer page itself is open and carries no secret
    let (st, _, html) = send(&app, Request::get("/monitor").body(Body::empty()).unwrap()).await;
    assert_eq!(st, StatusCode::OK);
    assert!(!html.contains(SENTINEL_TOKEN));
}

#[tokio::test]
async fn stats_needs_the_token_and_carries_the_srt_url() {
    let m = MonitorHandle::fake(FakeBehavior::accept(4));
    let a = app(
        cfg(ice(IcePolicy::All, false), &["*"]),
        m,
        Some(SENTINEL_TOKEN),
    );
    let (st, _, _) = send(
        &a,
        Request::get("/monitor/stats").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    let req = Request::get("/monitor/stats")
        .header(header::AUTHORIZATION, format!("Bearer {SENTINEL_TOKEN}"))
        .body(Body::empty())
        .unwrap();
    let (st, _, body) = send(&a, req).await;
    assert_eq!(st, StatusCode::OK);
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["srt_view_url"], "srt://view.example:9000?streamid=v");
    assert_eq!(v["srt_view_url_derived"], false);
    assert!(v["samples"].is_array());
    assert_eq!(v["interval_s"], 2);
}

/// `GET /monitor/stats` for a server started with `args` and output address `srt_uri`.
async fn stats_for(args: &[&str], srt_uri: &str) -> serde_json::Value {
    use clap::Parser;
    #[derive(Parser)]
    struct W {
        #[command(flatten)]
        w: WhepArgs,
    }
    let mut w = W::try_parse_from(args).unwrap().w;
    w.default_srt_view_url(srt_uri);
    let c = Arc::new(w.whep_config().unwrap());
    let a = app(
        c,
        MonitorHandle::fake(FakeBehavior::accept(4)),
        Some(SENTINEL_TOKEN),
    );
    let req = Request::get("/monitor/stats")
        .header(header::AUTHORIZATION, format!("Bearer {SENTINEL_TOKEN}"))
        .body(Body::empty())
        .unwrap();
    let (st, _, body) = send(&a, req).await;
    assert_eq!(st, StatusCode::OK);
    serde_json::from_str(&body).unwrap()
}

#[tokio::test]
async fn stats_marks_a_derived_srt_view_url() {
    let splice = "srt://h.example:30055?streamid=%23!%3A%3Ar%3Dabc%2Cm%3Dpublish";
    // explicit MONITOR_SRT_VIEW_URL wins and is not marked
    let v = stats_for(&["x", "--monitor-srt-view-url", "srt://view:1"], splice).await;
    assert_eq!(v["srt_view_url"], "srt://view:1");
    assert_eq!(v["srt_view_url_derived"], false);
    // derived from an SRT Splice publish address
    let v = stats_for(&["x"], splice).await;
    assert!(v["srt_view_url"].as_str().unwrap().contains("m%3Drequest"));
    assert_eq!(v["srt_view_url_derived"], true);
    // nothing to show: both null, like `srt_view_url` when absent
    let v = stats_for(&["x"], "srt://h:1?streamid=plain").await;
    assert!(v["srt_view_url"].is_null());
    assert!(v["srt_view_url_derived"].is_null());
}

#[tokio::test]
async fn get_discovery_matches_options() {
    let m = MonitorHandle::fake(FakeBehavior::accept(4));
    let a = app(
        cfg(ice(IcePolicy::Relay, true), &["*"]),
        m,
        Some(SENTINEL_TOKEN),
    );
    let get = |auth: bool| {
        let mut r = Request::get("/whep");
        if auth {
            r = r.header(header::AUTHORIZATION, format!("Bearer {SENTINEL_TOKEN}"));
        }
        r.body(Body::empty()).unwrap()
    };
    let (st, h, _) = send(&a, get(false)).await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    assert!(links(&h).iter().all(|l| !l.contains("credential=")));
    let (st, h, _) = send(&a, get(true)).await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    assert_eq!(h["x-ice-transport-policy"], "relay");
    assert!(links(&h).iter().any(|l| l.contains("credential=")));
}

#[tokio::test]
async fn options_discovery_and_credentials_policy() {
    let m = MonitorHandle::fake(FakeBehavior::accept(4));
    // no token: credentials are included
    let open = app(cfg(ice(IcePolicy::Relay, true), &["*"]), m.clone(), None);
    let req = Request::options("/whep").body(Body::empty()).unwrap();
    let (st, h, _) = send(&open, req).await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    assert_eq!(h["accept-post"], "application/sdp");
    assert_eq!(h["x-ice-transport-policy"], "relay");
    assert!(links(&h).iter().any(|l| l.contains("credential=")));
    assert_eq!(h[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
    // token required: no credentials unless the bearer is presented
    let closed = app(
        cfg(ice(IcePolicy::All, false), &["*"]),
        m,
        Some(SENTINEL_TOKEN),
    );
    let req = Request::options("/whep").body(Body::empty()).unwrap();
    let (st, h, _) = send(&closed, req).await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    assert_eq!(links(&h).len(), 3);
    assert!(links(&h)
        .iter()
        .all(|l| !l.contains("credential=") && !l.contains("alice")));
    let req = Request::options("/whep")
        .header(header::AUTHORIZATION, format!("Bearer {SENTINEL_TOKEN}"))
        .body(Body::empty())
        .unwrap();
    let (_, h, _) = send(&closed, req).await;
    assert!(links(&h)
        .iter()
        .any(|l| l.contains("username=\"alice\"") && l.contains("credential=\"static-pw\"")));
}

#[tokio::test]
async fn cors_origin_matrix() {
    let m = MonitorHandle::fake(FakeBehavior::accept(4));
    let app = app(
        cfg(ice(IcePolicy::All, false), &["http://ok.test"]),
        m,
        None,
    );
    let pre = |origin: &str| {
        Request::options("/whep")
            .header(header::ORIGIN, origin)
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
            .body(Body::empty())
            .unwrap()
    };
    let (st, h, _) = send(&app, pre("http://ok.test")).await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    assert_eq!(h[header::ACCESS_CONTROL_ALLOW_ORIGIN], "http://ok.test");
    assert_eq!(h[header::VARY], "Origin");
    assert!(h[header::ACCESS_CONTROL_EXPOSE_HEADERS]
        .to_str()
        .unwrap()
        .contains("Location"));
    assert!(h[header::ACCESS_CONTROL_ALLOW_METHODS]
        .to_str()
        .unwrap()
        .contains("PATCH"));
    assert_eq!(h[header::ACCESS_CONTROL_MAX_AGE], "600");
    let (_, h, _) = send(&app, pre("http://evil.test")).await;
    assert!(!h.contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN));
    // preflight for PATCH/DELETE on the session resource
    let req = Request::options("/whep/fake-1")
        .header(header::ORIGIN, "http://ok.test")
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&app, req).await.0, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn trickle_candidates_and_end() {
    let m = MonitorHandle::fake(FakeBehavior::accept(4));
    let app = simple(m.clone());
    send(&app, post(OFFER)).await;
    let frag = "a=ice-ufrag:abcd\r\na=ice-pwd:0123456789012345678901\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=mid:1\r\n\
a=candidate:1 1 udp 2113937151 192.0.2.1 5000 typ host\r\na=end-of-candidates\r\n";
    let (st, _, _) = send(
        &app,
        patch("fake-1", "application/trickle-ice-sdpfrag", frag),
    )
    .await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    let calls = m.fake_calls();
    assert!(calls.iter().any(|c| matches!(c, FakeCall::Candidate { mline_index: 0, candidate, .. } if candidate.starts_with("candidate:1 1 udp"))));
    assert!(calls
        .iter()
        .any(|c| matches!(c, FakeCall::Candidate { candidate, .. } if candidate.is_empty())));
    assert!(
        !calls
            .iter()
            .any(|c| matches!(c, FakeCall::IceRestart { .. })),
        "same ufrag is not a restart"
    );
}

#[tokio::test]
async fn patch_errors() {
    let m = MonitorHandle::fake(FakeBehavior::accept(4));
    let app = simple(m);
    send(&app, post(OFFER)).await;
    let ct = "application/trickle-ice-sdpfrag";
    assert_eq!(
        send(&app, patch("nope", ct, "a=end-of-candidates\r\n"))
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        send(
            &app,
            patch("fake-1", "text/plain", "a=end-of-candidates\r\n")
        )
        .await
        .0,
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    );
    let (st, _, body) = send(&app, patch("fake-1", ct, "garbage")).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert!(body.contains("invalid_offer"));
}

#[tokio::test]
async fn ice_restart_is_501_problem_json() {
    let m = MonitorHandle::fake(FakeBehavior::accept(4));
    let app = simple(m.clone());
    send(&app, post(OFFER)).await;
    let frag = "a=ice-ufrag:zzzz\r\na=ice-pwd:newnewnewnewnewnewnew\r\n";
    let (st, h, body) = send(
        &app,
        patch("fake-1", "application/trickle-ice-sdpfrag", frag),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_IMPLEMENTED);
    assert_eq!(h[header::CONTENT_TYPE], "application/problem+json");
    assert!(body.contains("not_implemented") && body.contains("POST /whep"));
    assert!(!m
        .fake_calls()
        .iter()
        .any(|c| matches!(c, FakeCall::IceRestart { .. })));
    // trickle with the unchanged ufrag still works
    let ok = format!(
        "a=ice-ufrag:abcd\r\na=ice-pwd:0123456789012345678901\r\n{}",
        "a=end-of-candidates\r\n"
    );
    let (st, _, _) = send(
        &app,
        patch("fake-1", "application/trickle-ice-sdpfrag", &ok),
    )
    .await;
    assert_eq!(st, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn close_reasons_surface_in_status() {
    let m = MonitorHandle::fake(FakeBehavior::accept(4));
    let app = simple(m.clone());
    send(&app, post(OFFER)).await;
    let del = Request::delete("/whep/fake-1").body(Body::empty()).unwrap();
    send(&app, del).await;
    let mut body = String::new();
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        let (_, _, b) = send(
            &app,
            Request::get("/monitor/status").body(Body::empty()).unwrap(),
        )
        .await;
        body = b;
        if body.contains("deleted") {
            break;
        }
    }
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["recent_closes"][0]["reason"], "deleted");
    assert_eq!(v["recent_closes"][0]["id"], "fake-1");
}

#[tokio::test]
async fn delete_is_404_when_unknown_and_second_time() {
    let m = MonitorHandle::fake(FakeBehavior::accept(4));
    let app = simple(m);
    send(&app, post(OFFER)).await;
    let del = || Request::delete("/whep/fake-1").body(Body::empty()).unwrap();
    assert_eq!(send(&app, del()).await.0, StatusCode::OK);
    let (st, _, body) = send(&app, del()).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert!(body.contains("unknown_session"));
}

#[tokio::test]
async fn status_and_viewer_page() {
    let m = MonitorHandle::fake(FakeBehavior::accept(4));
    let app = simple(m);
    send(&app, post(OFFER)).await;
    let (st, _, body) = send(
        &app,
        Request::get("/monitor/status").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["viewers"], 1);
    assert_eq!(v["capacity"], 4);
    assert_eq!(v["policy"], "all");
    assert_eq!(v["sessions"][0]["id"], "fake-1");
    for banned in ["credential", "username", "static-pw", "alice"] {
        assert!(!body.contains(banned));
    }
    let (st, h, html) = send(&app, Request::get("/monitor").body(Body::empty()).unwrap()).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(h[header::CACHE_CONTROL], "no-store");
    assert!(h[header::CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap()
        .contains("default-src 'self'"));
    assert!(html.contains("RTCPeerConnection"));
    // without #token=, TURN servers come without credentials: the viewer stops with a clear message
    let guard = html
        .find("TURN credentials are only given with the token")
        .expect("no-token TURN guard");
    assert!(html.contains("this monitor needs #token=... in the URL"));
    assert!(guard < html.find("new RTCPeerConnection").unwrap());
    assert!(
        !html.contains("http://") && !html.contains("https://"),
        "no external assets"
    );
}

#[tokio::test]
async fn secrets_never_in_responses_except_derived_link_credential() {
    let m = MonitorHandle::fake(FakeBehavior::accept(1));
    let app = app(
        cfg(ice(IcePolicy::All, true), &["*"]),
        m,
        Some(SENTINEL_TOKEN),
    );
    let ok = |method: &str, uri: &str, ct: &str, body: &str| {
        Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {SENTINEL_TOKEN}"))
            .header(header::CONTENT_TYPE, ct)
            .body(Body::from(body.to_string()))
            .unwrap()
    };
    let mut all = String::new();
    for req in [
        ok("POST", "/whep", "application/sdp", OFFER),
        ok("POST", "/whep", "application/sdp", OFFER), // 503 full
        ok("POST", "/whep", "text/plain", OFFER),
        ok(
            "PATCH",
            "/whep/fake-1",
            "application/trickle-ice-sdpfrag",
            "garbage",
        ),
        ok("GET", "/monitor/status", "", ""),
        ok("OPTIONS", "/whep", "", ""),
        ok("DELETE", "/whep/fake-1", "", ""),
        ok("DELETE", "/whep/fake-1", "", ""),
        Request::post("/whep").body(Body::empty()).unwrap(), // 401
    ] {
        let (_, h, body) = send(&app, req).await;
        all.push_str(&body);
        for (k, v) in &h {
            if k != header::LINK {
                all.push_str(v.to_str().unwrap_or(""));
            }
        }
    }
    assert!(!all.contains(SENTINEL_SECRET));
    assert!(!all.contains(SENTINEL_TOKEN));
}

#[test]
fn config_debug_hides_secrets() {
    let c = cfg(ice(IcePolicy::All, true), &["*"]);
    let d = format!("{c:?}");
    assert!(
        !d.contains(SENTINEL_SECRET) && !d.contains("static-pw"),
        "{d}"
    );
    let c = cfg(ice(IcePolicy::All, false), &["*"]);
    let d = format!("{c:?}");
    assert!(!d.contains("static-pw"), "{d}");
}

#[test]
fn status_relay_protocol_is_derived_from_turn_urls() {
    let mut v = serde_json::json!({"sessions": [
        {"selected_pair": {"local_type": "relay", "remote_type": "relay", "relay": true}},
        {"selected_pair": {"local_type": "host", "remote_type": "host", "relay": false}},
        {"selected_pair": null}]});
    handlers::annotate_relay_protocol(v.as_object_mut().unwrap(), &["tls"]);
    assert_eq!(v["turn_protocols"], serde_json::json!(["tls"]));
    assert_eq!(v["sessions"][0]["selected_pair"]["relay_protocol"], "tls");
    assert!(v["sessions"][1]["selected_pair"]["relay_protocol"].is_null());
    assert!(v["sessions"][2]["selected_pair"].is_null());
    // a mix of protocols cannot be attributed to one session
    let mut v = serde_json::json!({"sessions": [{"selected_pair": {"relay": true}}]});
    handlers::annotate_relay_protocol(v.as_object_mut().unwrap(), &["tcp", "tls"]);
    assert!(v["sessions"][0]["selected_pair"]["relay_protocol"].is_null());
}

#[tokio::test]
async fn view_token_authorises_the_view_scope_next_to_the_control_token() {
    let c = with_view(cfg(ice(IcePolicy::Relay, true), &["*"]), SENTINEL_VIEW);
    for token in [SENTINEL_VIEW, SENTINEL_TOKEN] {
        let a = app(
            c.clone(),
            MonitorHandle::fake(FakeBehavior::accept(4)),
            Some(SENTINEL_TOKEN),
        );
        assert_eq!(
            view_scope(&a, Some(token)).await,
            (VIEW_OK.to_vec(), true, true)
        );
    }
    let a = app(
        c,
        MonitorHandle::fake(FakeBehavior::accept(4)),
        Some(SENTINEL_TOKEN),
    );
    for token in [None, Some("nope")] {
        let (sts, opt, get) = view_scope(&a, token).await;
        assert!(
            sts.iter().all(|s| *s == StatusCode::UNAUTHORIZED),
            "{sts:?}"
        );
        assert!(!opt && !get);
    }
}

#[tokio::test]
async fn view_token_without_control_token_still_protects_the_monitor() {
    let c = with_view(cfg(ice(IcePolicy::Relay, true), &["*"]), SENTINEL_VIEW);
    let a = app(
        c.clone(),
        MonitorHandle::fake(FakeBehavior::accept(4)),
        None,
    );
    let (sts, opt, get) = view_scope(&a, None).await;
    assert!(
        sts.iter().all(|s| *s == StatusCode::UNAUTHORIZED),
        "{sts:?}"
    );
    assert!(!opt && !get);
    let a = app(c, MonitorHandle::fake(FakeBehavior::accept(4)), None);
    assert_eq!(
        view_scope(&a, Some(SENTINEL_VIEW)).await,
        (VIEW_OK.to_vec(), true, true)
    );
}

#[tokio::test]
async fn no_view_token_keeps_the_previous_behaviour() {
    // open server: everything passes without a bearer
    let a = app(
        cfg(ice(IcePolicy::Relay, true), &["*"]),
        MonitorHandle::fake(FakeBehavior::accept(4)),
        None,
    );
    assert_eq!(view_scope(&a, None).await, (VIEW_OK.to_vec(), true, true));
    // control token only: a would-be view token is just a wrong token
    let a = app(
        cfg(ice(IcePolicy::Relay, true), &["*"]),
        MonitorHandle::fake(FakeBehavior::accept(4)),
        Some(SENTINEL_TOKEN),
    );
    let (sts, opt, get) = view_scope(&a, Some(SENTINEL_VIEW)).await;
    assert!(
        sts.iter().all(|s| *s == StatusCode::UNAUTHORIZED),
        "{sts:?}"
    );
    assert!(!opt && !get);
}

#[tokio::test]
async fn view_token_never_in_responses_or_debug() {
    let c = with_view(cfg(ice(IcePolicy::All, true), &["*"]), SENTINEL_VIEW);
    assert!(!format!("{c:?}").contains(SENTINEL_VIEW));
    let a = app(
        c,
        MonitorHandle::fake(FakeBehavior::accept(1)),
        Some(SENTINEL_TOKEN),
    );
    let mut all = String::new();
    for req in [
        authed("GET", "/monitor", None, "", ""),
        authed(
            "POST",
            "/whep",
            Some(SENTINEL_VIEW),
            "application/sdp",
            OFFER,
        ),
        authed(
            "POST",
            "/whep",
            Some(SENTINEL_VIEW),
            "application/sdp",
            OFFER,
        ), // 503 full
        authed("POST", "/whep", Some(SENTINEL_VIEW), "text/plain", OFFER),
        authed(
            "PATCH",
            "/whep/fake-1",
            Some(SENTINEL_VIEW),
            "application/trickle-ice-sdpfrag",
            "garbage",
        ),
        authed("GET", "/monitor/status", Some(SENTINEL_VIEW), "", ""),
        authed("GET", "/monitor/stats", Some(SENTINEL_VIEW), "", ""),
        authed("OPTIONS", "/whep", Some(SENTINEL_VIEW), "", ""),
        authed("DELETE", "/whep/fake-1", Some(SENTINEL_VIEW), "", ""),
        authed("DELETE", "/whep/fake-1", Some(SENTINEL_VIEW), "", ""),
        authed("POST", "/whep", Some("wrong"), "application/sdp", OFFER), // 401
    ] {
        let (_, h, body) = send(&a, req).await;
        all.push_str(&body);
        for (_, v) in &h {
            all.push_str(v.to_str().unwrap_or(""));
        }
    }
    assert!(!all.contains(SENTINEL_VIEW));
    assert!(!all.contains(SENTINEL_TOKEN));
}

#[test]
fn monitor_view_token_flag_is_parsed_and_empty_means_unset() {
    use clap::Parser;
    #[derive(Parser)]
    struct W {
        #[command(flatten)]
        w: WhepArgs,
    }
    let c = |args: &[&str]| W::try_parse_from(args).unwrap().w.whep_config().unwrap();
    let set = c(&["x", "--monitor-view-token", SENTINEL_VIEW]);
    assert_eq!(
        set.view_token.as_ref().map(|t| t.expose()),
        Some(SENTINEL_VIEW)
    );
    assert!(!format!("{set:?}").contains(SENTINEL_VIEW));
    assert!(c(&["x", "--monitor-view-token", ""]).view_token.is_none());
    assert!(c(&["x"]).view_token.is_none());
}
