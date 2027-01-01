//! Client behaviour against a wiremock-simulated TAMS gateway / OSC token service.

use playout_core::{PlaylistItem, TamsRef};
use serde_json::{json, Value};
use std::time::Duration;
use tams_client::{
    AuthHeader, FlowKind, Secret, SegmentQuery, TamsClient, TamsClientBuilder, TamsError,
    TimeRange, UnavailableKind,
};
use uuid::Uuid;
use wiremock::matchers::{header, method, path, query_param, query_param_is_missing};
use wiremock::{Match, Mock, MockServer, Request, ResponseTemplate};

const FLOW: &str = "11111111-1111-1111-1111-111111111111";
const AUDIO: &str = "22222222-2222-2222-2222-222222222222";
const MULTI: &str = "33333333-3333-3333-3333-333333333333";

fn fid(s: &str) -> Uuid {
    s.parse().unwrap()
}

fn builder(server: &MockServer) -> TamsClientBuilder {
    TamsClient::builder(server.uri()).retries(0, Duration::ZERO)
}

fn video_flow(id: &str) -> Value {
    json!({
        "id": id, "source_id": "s", "format": "urn:x-nmos:format:video",
        "codec": "video/h264", "container": "video/mp2t",
        "essence_parameters": {"frame_rate": {"numerator": 25, "denominator": 1},
                               "frame_width": 1280, "frame_height": 720}
    })
}

fn seg(obj: &str, s: i64, e: i64) -> Value {
    json!({
        "object_id": obj,
        "timerange": format!("[{s}:0_{e}:0)"),
        "ts_offset": "0:0",
        "get_urls": [{"url": format!("https://objects.example/{obj}?X-Amz-Signature=SIGSECRET"), "label": "s3"}]
    })
}

fn item(store: &str, flow: &str, tr: &str) -> PlaylistItem {
    PlaylistItem {
        id: "it1".into(),
        title: None,
        start_time: None,
        tams: TamsRef {
            store: store.into(),
            flow_id: fid(flow),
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

/// Matches requests that carry none of the credential headers.
struct NoCredentials;
impl Match for NoCredentials {
    fn matches(&self, r: &Request) -> bool {
        !r.headers.contains_key("authorization") && !r.headers.contains_key("x-jwt")
    }
}

async fn mount_flow(server: &MockServer, id: &str, body: Value) {
    Mock::given(method("GET"))
        .and(path(format!("/flows/{id}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(server)
        .await;
}

async fn mount_segments(server: &MockServer, id: &str, segs: Vec<Value>) {
    Mock::given(method("GET"))
        .and(path(format!("/flows/{id}/segments")))
        .respond_with(ResponseTemplate::new(200).set_body_json(Value::Array(segs)))
        .mount(server)
        .await;
}

// ---------------------------------------------------------------- flows / auth

#[tokio::test]
async fn get_flow_sends_static_bearer_and_parses() {
    let s = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/flows/{FLOW}")))
        .and(header("authorization", "Bearer static-secret"))
        .respond_with(ResponseTemplate::new(200).set_body_json(video_flow(FLOW)))
        .expect(1)
        .mount(&s)
        .await;
    let c = builder(&s).static_token("static-secret").build().unwrap();
    let f = c.get_flow(fid(FLOW)).await.unwrap();
    assert_eq!(f.kind, FlowKind::Video);
    assert_eq!(f.essence.frame_rate, Some((25, 1)));
    assert!(!format!("{c:?}").contains("static-secret"));
}

#[tokio::test]
async fn no_auth_sends_no_credentials() {
    let s = MockServer::start().await;
    Mock::given(method("GET"))
        .and(NoCredentials)
        .respond_with(ResponseTemplate::new(200).set_body_json(video_flow(FLOW)))
        .expect(1)
        .mount(&s)
        .await;
    builder(&s)
        .no_auth()
        .build()
        .unwrap()
        .get_flow(fid(FLOW))
        .await
        .unwrap();
}

#[tokio::test]
async fn x_jwt_header_option() {
    let s = MockServer::start().await;
    Mock::given(method("GET"))
        .and(header("x-jwt", "Bearer tok"))
        .and(|r: &Request| !r.headers.contains_key("authorization"))
        .respond_with(ResponseTemplate::new(200).set_body_json(video_flow(FLOW)))
        .expect(1)
        .mount(&s)
        .await;
    builder(&s)
        .static_token("tok")
        .auth_header(AuthHeader::XJwt)
        .build()
        .unwrap()
        .get_flow(fid(FLOW))
        .await
        .unwrap();
}

#[tokio::test]
async fn http_status_classification() {
    let s = MockServer::start().await;
    for (id, code) in [
        ("a", 404u16),
        ("b", 401),
        ("c", 403),
        ("d", 500),
        ("e", 503),
    ] {
        let _ = id;
        let flow = format!("00000000-0000-0000-0000-000000000{code:03}");
        Mock::given(method("GET"))
            .and(path(format!("/flows/{flow}")))
            .respond_with(ResponseTemplate::new(code).set_body_string("body"))
            .mount(&s)
            .await;
    }
    let c = builder(&s).static_token("t").build().unwrap();
    let get = |code: u16| {
        let c = c.clone();
        async move {
            c.get_flow(fid(&format!("00000000-0000-0000-0000-000000000{code:03}")))
                .await
        }
    };
    assert!(matches!(get(404).await, Err(TamsError::Gone { .. })));
    for code in [401u16, 403] {
        assert!(matches!(
            get(code).await,
            Err(TamsError::Unavailable { kind: UnavailableKind::Auth, status: Some(c), .. }) if c == code
        ));
    }
    for code in [500u16, 503] {
        let e = get(code).await.unwrap_err();
        assert!(
            matches!(
                e,
                TamsError::Unavailable {
                    kind: UnavailableKind::Server,
                    ..
                }
            ),
            "{e}"
        );
        assert!(e.is_unknown() && !e.is_gone());
    }
}

#[tokio::test]
async fn transient_failures_are_retried() {
    let s = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(2)
        .mount(&s)
        .await;
    mount_flow(&s, FLOW, video_flow(FLOW)).await;
    let c = TamsClient::builder(s.uri())
        .retries(2, Duration::from_millis(1))
        .build()
        .unwrap();
    c.get_flow(fid(FLOW)).await.unwrap();
    let reqs = s.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 3);
}

#[tokio::test]
async fn unresponsive_server_is_unavailable_network() {
    // A listener that never accepts: the request hangs until our timeout.
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let c = TamsClient::builder(format!("http://{}", l.local_addr().unwrap()))
        .retries(0, Duration::ZERO)
        .timeout(Duration::from_millis(200))
        .build()
        .unwrap();
    let e = c.get_flow(fid(FLOW)).await.unwrap_err();
    assert!(
        matches!(
            e,
            TamsError::Unavailable {
                kind: UnavailableKind::Network,
                ..
            }
        ),
        "{e}"
    );
    drop(l);
}

// ---------------------------------------------------------------- OSC

async fn token_server(token: &str) -> MockServer {
    let t = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/servicetoken"))
        .and(header("x-pat-jwt", "Bearer PAT-SECRET"))
        .and(wiremock::matchers::body_json(
            json!({"serviceId": "eyevinn-tams-gateway"}),
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"token": token, "expiry": 4_000_000_000u64})),
        )
        .mount(&t)
        .await;
    t
}

fn osc(server: &MockServer, tokens: &MockServer) -> TamsClientBuilder {
    builder(server)
        .osc("PAT-SECRET")
        .osc_service_id("eyevinn-tams-gateway")
        .osc_token_url(format!("{}/servicetoken", tokens.uri()))
        .osc_retry(5, Duration::from_millis(1))
        .allow_gateway(server.uri())
}

#[tokio::test]
async fn osc_mints_sat_once_and_caches() {
    let gw = MockServer::start().await;
    let tok = token_server("SAT-1").await;
    Mock::given(method("GET"))
        .and(path(format!("/flows/{FLOW}")))
        .and(header("authorization", "Bearer SAT-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(video_flow(FLOW)))
        .expect(3)
        .mount(&gw)
        .await;
    let c = osc(&gw, &tok).build().unwrap();
    for _ in 0..3 {
        c.get_flow(fid(FLOW)).await.unwrap();
    }
    let mints = tok.received_requests().await.unwrap();
    assert_eq!(mints.len(), 1, "SAT must be cached");
    let dbg = format!("{c:?}");
    assert!(
        !dbg.contains("PAT-SECRET") && !dbg.contains("SAT-1"),
        "{dbg}"
    );
}

#[tokio::test]
async fn osc_401_drops_cached_sat_and_retries_once() {
    let gw = MockServer::start().await;
    let tok = MockServer::start().await;
    // Token service hands out SAT-OLD first, then SAT-NEW.
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"token": "SAT-OLD", "expiry": 4_000_000_000u64})),
        )
        .up_to_n_times(1)
        .mount(&tok)
        .await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"token": "SAT-NEW", "expiry": 4_000_000_000u64})),
        )
        .mount(&tok)
        .await;
    Mock::given(method("GET"))
        .and(header("authorization", "Bearer SAT-OLD"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&gw)
        .await;
    Mock::given(method("GET"))
        .and(header("authorization", "Bearer SAT-NEW"))
        .respond_with(ResponseTemplate::new(200).set_body_json(video_flow(FLOW)))
        .mount(&gw)
        .await;
    let c = osc(&gw, &tok).build().unwrap();
    c.get_flow(fid(FLOW)).await.unwrap();
    assert_eq!(tok.received_requests().await.unwrap().len(), 2);
    assert_eq!(gw.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn osc_401_twice_gives_auth_error_without_looping() {
    let gw = MockServer::start().await;
    let tok = token_server("SAT-1").await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&gw)
        .await;
    let c = osc(&gw, &tok).build().unwrap();
    let e = c.get_flow(fid(FLOW)).await.unwrap_err();
    assert!(
        matches!(
            e,
            TamsError::Unavailable {
                kind: UnavailableKind::Auth,
                status: Some(401),
                ..
            }
        ),
        "{e}"
    );
    assert_eq!(
        gw.received_requests().await.unwrap().len(),
        2,
        "exactly one retry"
    );
}

#[tokio::test]
async fn osc_mint_retries_flaky_token_service() {
    let gw = MockServer::start().await;
    let tok = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(4)
        .mount(&tok)
        .await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"token": "SAT-OK", "expiry": 4_000_000_000u64})),
        )
        .mount(&tok)
        .await;
    mount_flow(&gw, FLOW, video_flow(FLOW)).await;
    let c = osc(&gw, &tok).build().unwrap();
    c.get_flow(fid(FLOW)).await.unwrap();
    assert_eq!(tok.received_requests().await.unwrap().len(), 5);
}

#[tokio::test]
async fn osc_mint_gives_up_after_five_attempts_as_unavailable() {
    let gw = MockServer::start().await;
    let tok = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(502))
        .mount(&tok)
        .await;
    let c = osc(&gw, &tok).build().unwrap();
    let e = c.get_flow(fid(FLOW)).await.unwrap_err();
    assert!(
        matches!(
            e,
            TamsError::Unavailable {
                kind: UnavailableKind::Auth,
                ..
            }
        ),
        "{e}"
    );
    assert_eq!(tok.received_requests().await.unwrap().len(), 5);
    assert!(
        gw.received_requests().await.unwrap().is_empty(),
        "no unauthenticated request leaks"
    );
    assert!(!e.to_string().contains("PAT-SECRET"));
}

#[tokio::test]
async fn osc_rejected_pat_is_not_retried() {
    let gw = MockServer::start().await;
    let tok = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&tok)
        .await;
    let c = osc(&gw, &tok).build().unwrap();
    assert!(c.get_flow(fid(FLOW)).await.is_err());
    assert_eq!(tok.received_requests().await.unwrap().len(), 1);
}

#[test]
fn osc_build_checks() {
    // service id derived from an OSC host
    assert!(
        TamsClient::builder("https://acme-gw.eyevinn-tams-gateway.auto.prod.osaas.io")
            .osc("pat")
            .build()
            .is_ok()
    );
    // SAT for a different service than the host's: refused
    assert!(
        TamsClient::builder("https://acme-gw.eyevinn-tams-gateway.auto.prod.osaas.io")
            .osc("pat")
            .osc_service_id("something-else")
            .build()
            .is_err()
    );
    // non-OSC host, not allow-listed: refused (no id derivable)
    assert!(TamsClient::builder("https://tams.example.com")
        .osc("pat")
        .build()
        .is_err());
    // explicit id but host not OSC and not allow-listed: refused
    assert!(TamsClient::builder("https://tams.example.com")
        .osc("pat")
        .osc_service_id("eyevinn-tams-gateway")
        .build()
        .is_err());
    // http OSC host: refused
    assert!(
        TamsClient::builder("http://acme-gw.eyevinn-tams-gateway.auto.prod.osaas.io")
            .osc("pat")
            .build()
            .is_err()
    );
    // missing PAT
    assert!(
        TamsClient::builder("https://acme-gw.eyevinn-tams-gateway.auto.prod.osaas.io")
            .auth(tams_client::AuthMode::Osc, None)
            .build()
            .is_err()
    );
    // static with empty token == no auth
    assert!(TamsClient::builder("https://tams.example.com")
        .auth(tams_client::AuthMode::Static, Some(Secret::new("")))
        .build()
        .is_ok());
    // user info refused
    assert!(TamsClient::builder("https://u:p@tams.example.com")
        .build()
        .is_err());
    assert!(TamsClient::builder("ftp://tams.example.com")
        .build()
        .is_err());
}

// ---------------------------------------------------------------- segments

#[tokio::test]
async fn segment_query_parameters_and_parsing() {
    let s = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/flows/{FLOW}/segments")))
        .and(query_param("timerange", "[0:0_10:0)"))
        .and(query_param("limit", "5"))
        .and(query_param("reverse_order", "true"))
        .and(query_param("include_object_timerange", "true"))
        .and(query_param("newer_than", "3:500000000"))
        .and(query_param("wait_ms", "2000"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "object_id": "o1", "timerange": "[1:0_3:0)", "ts_offset": "-2:0",
            "object_timerange": "[3:0_5:0)",
            "get_urls": [{"url": "https://objects.example/o1?sig=1"}, {"url": "https://mirror.example/o1?sig=2"}]
        }])))
        .expect(1)
        .mount(&s)
        .await;
    let c = builder(&s).build().unwrap();
    let q = SegmentQuery::new()
        .timerange("[0:0_10:0)".parse().unwrap())
        .limit(5)
        .reverse_order(true)
        .long_poll(3_500_000_000, 2000);
    let segs = c.list_segments(fid(FLOW), &q).await.unwrap();
    assert_eq!(segs.len(), 1);
    let s0 = &segs[0];
    assert_eq!(
        (s0.start_ns, s0.end_ns, s0.ts_offset_ns),
        (1_000_000_000, 3_000_000_000, -2_000_000_000)
    );
    assert_eq!(s0.object_range_ns, Some((3_000_000_000, 5_000_000_000)));
    assert_eq!(s0.urls.len(), 2);
}

#[tokio::test]
async fn paging_via_x_paging_nextkey() {
    let s = MockServer::start().await;
    let p = format!("/flows/{FLOW}/segments");
    Mock::given(method("GET"))
        .and(path(&p))
        .and(query_param_is_missing("page"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("X-Paging-NextKey", "k2")
                .set_body_json(json!([seg("a", 0, 2), seg("b", 2, 4)])),
        )
        .mount(&s)
        .await;
    Mock::given(method("GET"))
        .and(path(&p))
        .and(query_param("page", "k2"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("X-Paging-NextKey", "k3")
                .set_body_json(json!([seg("c", 4, 6)])),
        )
        .mount(&s)
        .await;
    Mock::given(method("GET"))
        .and(path(&p))
        .and(query_param("page", "k3"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([seg("d", 6, 8)])))
        .mount(&s)
        .await;
    let c = builder(&s).page_size(2).build().unwrap();
    let all = c
        .list_segments(fid(FLOW), &SegmentQuery::new())
        .await
        .unwrap();
    let ids: Vec<_> = all.iter().map(|s| s.object_id.as_str()).collect();
    assert_eq!(ids, ["a", "b", "c", "d"]);
}

#[tokio::test]
async fn paging_via_link_header_relative_and_absolute() {
    let s = MockServer::start().await;
    let p = format!("/flows/{FLOW}/segments");
    Mock::given(method("GET"))
        .and(path(&p))
        .and(query_param_is_missing("page"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Link", format!("<{p}?page=2>; rel=\"next\"").as_str())
                .set_body_json(json!([seg("a", 0, 2)])),
        )
        .mount(&s)
        .await;
    Mock::given(method("GET"))
        .and(path(&p))
        .and(query_param("page", "2"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header(
                    "Link",
                    format!("<{}{p}?page=3>; rel=\"next\"", s.uri()).as_str(),
                )
                .set_body_json(json!([seg("b", 2, 4)])),
        )
        .mount(&s)
        .await;
    Mock::given(method("GET"))
        .and(path(&p))
        .and(query_param("page", "3"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([seg("c", 4, 6)])))
        .mount(&s)
        .await;
    let c = builder(&s).static_token("tok").build().unwrap();
    let all = c
        .list_segments(fid(FLOW), &SegmentQuery::new())
        .await
        .unwrap();
    assert_eq!(all.len(), 3);
    // credentials were sent on every page
    for r in s.received_requests().await.unwrap() {
        assert!(r.headers.contains_key("authorization"));
    }
}

#[tokio::test]
async fn cross_origin_link_is_refused_and_gets_no_request() {
    let gw = MockServer::start().await;
    let evil = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header(
                    "Link",
                    format!("<{}/steal?page=2>; rel=\"next\"", evil.uri()).as_str(),
                )
                .set_body_json(json!([seg("a", 0, 2)])),
        )
        .mount(&gw)
        .await;
    let c = builder(&gw).static_token("tok").build().unwrap();
    let e = c
        .list_segments(fid(FLOW), &SegmentQuery::new())
        .await
        .unwrap_err();
    assert!(
        matches!(
            e,
            TamsError::Unavailable {
                kind: UnavailableKind::Protocol,
                ..
            }
        ),
        "{e}"
    );
    assert!(evil.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn cross_origin_redirect_is_refused_and_gets_no_request() {
    let gw = MockServer::start().await;
    let evil = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("Location", format!("{}/x", evil.uri()).as_str()),
        )
        .mount(&gw)
        .await;
    let c = builder(&gw)
        .static_token("tok")
        .auth_header(AuthHeader::Both)
        .build()
        .unwrap();
    let e = c.get_flow(fid(FLOW)).await.unwrap_err();
    assert!(
        matches!(
            e,
            TamsError::Unavailable {
                kind: UnavailableKind::Protocol,
                ..
            }
        ),
        "{e}"
    );
    assert!(evil.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn same_origin_redirect_is_followed() {
    let gw = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/flows/{FLOW}")))
        .respond_with(ResponseTemplate::new(302).insert_header("Location", "/moved"))
        .mount(&gw)
        .await;
    Mock::given(method("GET"))
        .and(path("/moved"))
        .and(header("authorization", "Bearer tok"))
        .respond_with(ResponseTemplate::new(200).set_body_json(video_flow(FLOW)))
        .mount(&gw)
        .await;
    builder(&gw)
        .static_token("tok")
        .build()
        .unwrap()
        .get_flow(fid(FLOW))
        .await
        .unwrap();
}

#[tokio::test]
async fn truncated_listing_is_an_error_not_partial() {
    let s = MockServer::start().await;
    // Every page claims another page follows (distinct keys).
    let p = format!("/flows/{FLOW}/segments");
    for i in 0..10 {
        let m = Mock::given(method("GET")).and(path(&p));
        let m = if i == 0 {
            m.and(query_param_is_missing("page"))
        } else {
            m.and(query_param("page", format!("k{i}")))
        };
        m.respond_with(
            ResponseTemplate::new(200)
                .insert_header("X-Paging-NextKey", format!("k{}", i + 1).as_str())
                .set_body_json(json!([seg(&format!("o{i}"), i, i + 1)])),
        )
        .mount(&s)
        .await;
    }
    let c = builder(&s).max_pages(3).build().unwrap();
    let e = c
        .list_segments(fid(FLOW), &SegmentQuery::new())
        .await
        .unwrap_err();
    assert!(matches!(e, TamsError::Truncated { max_pages: 3 }), "{e}");
    assert!(e.is_unknown());
    // The caller who really wants pages can still walk them manually.
    let page = c
        .list_segments_page(fid(FLOW), &SegmentQuery::new(), None)
        .await
        .unwrap();
    assert_eq!(page.segments.len(), 1);
    assert!(page.next.is_some());
}

#[tokio::test]
async fn paging_loop_is_detected() {
    let s = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("X-Paging-NextKey", "same")
                .set_body_json(json!([seg("a", 0, 2)])),
        )
        .mount(&s)
        .await;
    let c = builder(&s).max_pages(50).build().unwrap();
    let e = c
        .list_segments(fid(FLOW), &SegmentQuery::new())
        .await
        .unwrap_err();
    assert!(
        matches!(
            e,
            TamsError::Unavailable {
                kind: UnavailableKind::Protocol,
                ..
            }
        ),
        "{e}"
    );
}

#[tokio::test]
async fn malformed_listing_is_protocol_error() {
    let s = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{\"not\":\"an array\"}"))
        .mount(&s)
        .await;
    let e = builder(&s)
        .build()
        .unwrap()
        .list_segments(fid(FLOW), &SegmentQuery::new())
        .await
        .unwrap_err();
    assert!(matches!(
        e,
        TamsError::Unavailable {
            kind: UnavailableKind::Protocol,
            ..
        }
    ));
}

#[tokio::test]
async fn long_poll_filters_when_store_ignores_extension() {
    let s = MockServer::start().await;
    // A store without the extension: answers at once with everything from the timerange start.
    mount_segments(
        &s,
        FLOW,
        vec![seg("old", 0, 4), seg("new2", 8, 10), seg("new1", 4, 8)],
    )
    .await;
    let c = builder(&s).build().unwrap();
    let segs = c
        .wait_for_segments_after(fid(FLOW), 4_000_000_000, Duration::from_millis(50))
        .await
        .unwrap();
    let ids: Vec<_> = segs.iter().map(|s| s.object_id.as_str()).collect();
    assert_eq!(ids, ["new1", "new2"]);
    let r = &s.received_requests().await.unwrap()[0];
    let q = r.url.query().unwrap();
    assert!(
        q.contains("newer_than=4%3A0") && q.contains("wait_ms=50"),
        "{q}"
    );
}

// ---------------------------------------------------------------- presigned objects

#[tokio::test]
async fn presigned_fetch_has_no_credentials_and_maps_errors() {
    let obj = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/ok"))
        .and(NoCredentials)
        .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![1u8, 2, 3]))
        .mount(&obj)
        .await;
    Mock::given(method("GET"))
        .and(path("/gone"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&obj)
        .await;
    Mock::given(method("GET"))
        .and(path("/expired"))
        .respond_with(ResponseTemplate::new(403))
        .mount(&obj)
        .await;
    Mock::given(method("GET"))
        .and(path("/big"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![0u8; 100]))
        .mount(&obj)
        .await;
    let gw = MockServer::start().await;
    let c = builder(&gw).static_token("GATEWAY-TOKEN").build().unwrap();
    let u = |p: &str| format!("{}{p}?X-Amz-Signature=SIG", obj.uri());
    assert_eq!(
        c.fetch_object(&u("/ok"), 1000).await.unwrap(),
        vec![1, 2, 3]
    );
    assert!(matches!(
        c.fetch_object(&u("/gone"), 1000).await,
        Err(TamsError::Gone { .. })
    ));
    let e = c.fetch_object(&u("/expired"), 1000).await.unwrap_err();
    assert!(matches!(
        e,
        TamsError::Unavailable {
            status: Some(403),
            ..
        }
    ));
    assert!(
        !e.to_string().contains("SIG"),
        "presigned query must not appear in errors: {e}"
    );
    assert!(matches!(
        c.fetch_object(&u("/big"), 10).await,
        Err(TamsError::Invalid(_))
    ));
    assert!(c.fetch_object("ftp://x/y", 10).await.is_err());
}

#[tokio::test]
async fn refresh_segment_returns_fresh_urls_or_gone() {
    let s = MockServer::start().await;
    let fresh = json!({"object_id": "o1", "timerange": "[0:0_2:0)",
        "get_urls": [{"url": "https://objects.example/o1?sig=NEW"}]});
    mount_segments(&s, FLOW, vec![fresh]).await;
    let c = builder(&s).build().unwrap();
    let old = playout_core::MediaSegment {
        object_id: "o1".into(),
        urls: vec!["https://objects.example/o1?sig=OLD".into()],
        start_ns: 0,
        end_ns: 2_000_000_000,
        ts_offset_ns: 0,
        object_range_ns: None,
    };
    let n = c.refresh_segment(fid(FLOW), &old).await.unwrap();
    assert_eq!(n.urls, vec!["https://objects.example/o1?sig=NEW"]);
    let mut other = old.clone();
    other.object_id = "deleted".into();
    assert!(matches!(
        c.refresh_segment(fid(FLOW), &other).await,
        Err(TamsError::Gone { .. })
    ));
    // listing asked for exactly the segment's span
    let q = s.received_requests().await.unwrap()[0]
        .url
        .query()
        .unwrap()
        .to_string();
    assert!(q.contains("timerange=%5B0%3A0_2%3A0%29"), "{q}");
}

// ---------------------------------------------------------------- resolve

#[tokio::test]
async fn resolve_happy_path_orders_segments_and_fills_format() {
    let s = MockServer::start().await;
    mount_flow(&s, FLOW, video_flow(FLOW)).await;
    // Store returns them out of order.
    mount_segments(
        &s,
        FLOW,
        vec![seg("c", 4, 6), seg("a", 0, 2), seg("b", 2, 4)],
    )
    .await;
    let c = builder(&s).static_token("t").build().unwrap();
    let clip = c
        .resolve(&item(&s.uri(), FLOW, "[1:500000000_5:0)"))
        .await
        .unwrap();
    assert_eq!(clip.item_id, "it1");
    assert_eq!((clip.in_ns, clip.out_ns), (1_500_000_000, 5_000_000_000));
    assert_eq!(clip.duration_ns(), 3_500_000_000);
    let ids: Vec<_> = clip.segments.iter().map(|s| s.object_id.as_str()).collect();
    assert_eq!(ids, ["a", "b", "c"]);
    assert_eq!(clip.format.width, Some(1280));
    assert_eq!(clip.format.height, Some(720));
    assert_eq!(clip.format.frame_rate, Some((25, 1)));
    assert_eq!(clip.format.video_codec.as_deref(), Some("video/h264"));
    assert_eq!(clip.format.container.as_deref(), Some("video/mp2t"));
    // first/last segments extend beyond the trim; clip has the exact in/out
    assert!(clip.segments[0].start_ns < clip.in_ns && clip.segments[2].end_ns > clip.out_ns);
}

#[tokio::test]
async fn resolve_accepts_trailing_slash_store_and_drops_non_overlapping() {
    let s = MockServer::start().await;
    mount_flow(&s, FLOW, video_flow(FLOW)).await;
    mount_segments(
        &s,
        FLOW,
        vec![seg("far", 100, 102), seg("a", 0, 2), seg("edge", 2, 4)],
    )
    .await;
    let c = builder(&s).build().unwrap();
    let clip = c
        .resolve(&item(&format!("{}/", s.uri()), FLOW, "[0:0_2:0)"))
        .await
        .unwrap();
    // `edge` starts exactly at the exclusive end: excluded.
    let ids: Vec<_> = clip.segments.iter().map(|s| s.object_id.as_str()).collect();
    assert_eq!(ids, ["a"]);
}

#[tokio::test]
async fn resolve_multi_flow_reads_members_for_video_and_audio() {
    let s = MockServer::start().await;
    mount_flow(
        &s,
        MULTI,
        json!({"id": MULTI, "format": "urn:x-nmos:format:multi", "container": "video/mp2t",
               "flow_collection": [
                 {"id": FLOW, "role": "video", "container_mapping": {"track_index": 0}},
                 {"id": AUDIO, "role": "audio", "container_mapping": {"track_index": 1, "audio_track": {}}}]}),
    )
    .await;
    mount_flow(&s, FLOW, video_flow(FLOW)).await;
    mount_flow(
        &s,
        AUDIO,
        json!({"id": AUDIO, "format": "urn:x-nmos:format:audio", "codec": "audio/aac",
               "essence_parameters": {"sample_rate": 48000, "channels": 2}}),
    )
    .await;
    mount_segments(&s, MULTI, vec![seg("a", 0, 2), seg("b", 2, 4)]).await;
    let c = builder(&s).build().unwrap();
    let clip = c
        .resolve(&item(&s.uri(), MULTI, "[0:0_4:0)"))
        .await
        .unwrap();
    let f = &clip.format;
    assert_eq!(
        (f.width, f.height, f.frame_rate),
        (Some(1280), Some(720), Some((25, 1)))
    );
    assert_eq!(f.audio_channels, Some(2));
    assert_eq!(f.audio_sample_rate, Some(48000));
    assert_eq!(f.container.as_deref(), Some("video/mp2t"));
    assert_eq!(f.video_codec.as_deref(), Some("video/h264"));
}

#[tokio::test]
async fn resolve_multi_flow_audio_channels_from_container_mapping() {
    let s = MockServer::start().await;
    mount_flow(
        &s,
        MULTI,
        json!({"id": MULTI, "format": "urn:x-nmos:format:multi", "container": "video/mp2t",
               "essence_parameters": {"frame_rate": {"numerator": 30000, "denominator": 1001},
                                      "frame_width": 1920, "frame_height": 1080},
               "flow_collection": [
                 {"id": "not-a-uuid", "role": "audio",
                  "container_mapping": {"audio_track": {"channels": 6}}}]}),
    )
    .await;
    mount_segments(&s, MULTI, vec![seg("a", 0, 4)]).await;
    let clip = builder(&s)
        .build()
        .unwrap()
        .resolve(&item(&s.uri(), MULTI, "[0:0_4:0)"))
        .await
        .unwrap();
    assert_eq!(clip.format.audio_channels, Some(6));
    assert_eq!(clip.format.frame_rate, Some((30000, 1001)));
}

#[tokio::test]
async fn resolve_gone_cases() {
    let s = MockServer::start().await;
    // unknown flow: 404
    let c = builder(&s).build().unwrap();
    let e = c
        .resolve(&item(&s.uri(), FLOW, "[0:0_2:0)"))
        .await
        .unwrap_err();
    assert!(e.is_gone() && matches!(e, TamsError::Gone { .. }), "{e}");

    // flow exists, no segments in range
    mount_flow(&s, FLOW, video_flow(FLOW)).await;
    mount_segments(&s, FLOW, vec![]).await;
    let e = c
        .resolve(&item(&s.uri(), FLOW, "[0:0_2:0)"))
        .await
        .unwrap_err();
    assert!(matches!(e, TamsError::Gone { .. }), "{e}");

    // segment without URLs (object deleted)
    let s2 = MockServer::start().await;
    mount_flow(&s2, FLOW, video_flow(FLOW)).await;
    mount_segments(
        &s2,
        FLOW,
        vec![json!({"object_id": "o", "timerange": "[0:0_2:0)", "get_urls": []})],
    )
    .await;
    let e = builder(&s2)
        .build()
        .unwrap()
        .resolve(&item(&s2.uri(), FLOW, "[0:0_2:0)"))
        .await
        .unwrap_err();
    assert!(matches!(e, TamsError::Gone { .. }), "{e}");
}

#[tokio::test]
async fn resolve_gap_is_not_covered() {
    let s = MockServer::start().await;
    mount_flow(&s, FLOW, video_flow(FLOW)).await;
    mount_segments(&s, FLOW, vec![seg("a", 0, 2), seg("b", 3, 4)]).await;
    let c = builder(&s).build().unwrap();
    let e = c
        .resolve(&item(&s.uri(), FLOW, "[0:0_4:0)"))
        .await
        .unwrap_err();
    assert!(
        matches!(
            e,
            TamsError::NotCovered {
                from_ns: 2_000_000_000,
                to_ns: 3_000_000_000
            }
        ),
        "{e}"
    );
    assert!(e.is_gone());
    // tail beyond the data
    let e = c
        .resolve(&item(&s.uri(), FLOW, "[3:0_9:0)"))
        .await
        .unwrap_err();
    assert!(
        matches!(
            e,
            TamsError::NotCovered {
                from_ns: 4_000_000_000,
                to_ns: 9_000_000_000
            }
        ),
        "{e}"
    );
}

#[tokio::test]
async fn resolve_unknown_state_is_not_gone() {
    let s = MockServer::start().await;
    mount_flow(&s, FLOW, video_flow(FLOW)).await;
    Mock::given(method("GET"))
        .and(path(format!("/flows/{FLOW}/segments")))
        .respond_with(ResponseTemplate::new(500))
        .mount(&s)
        .await;
    let e = builder(&s)
        .build()
        .unwrap()
        .resolve(&item(&s.uri(), FLOW, "[0:0_2:0)"))
        .await
        .unwrap_err();
    assert!(e.is_unknown() && !e.is_gone(), "{e}");
}

#[tokio::test]
async fn resolve_format_unknown() {
    let s = MockServer::start().await;
    let mut no_rate = video_flow(FLOW);
    no_rate["essence_parameters"]
        .as_object_mut()
        .unwrap()
        .remove("frame_rate");
    mount_flow(&s, FLOW, no_rate).await;
    let mut mp4 = video_flow(AUDIO);
    mp4["container"] = json!("video/mp4");
    mount_flow(&s, AUDIO, mp4).await;
    mount_flow(
        &s,
        MULTI,
        json!({"id": MULTI, "format": "urn:x-nmos:format:audio", "essence_parameters": {"channels": 2}}),
    )
    .await;
    let c = builder(&s).build().unwrap();
    for f in [FLOW, AUDIO, MULTI] {
        let e = c
            .resolve(&item(&s.uri(), f, "[0:0_2:0)"))
            .await
            .unwrap_err();
        assert!(matches!(e, TamsError::FormatUnknown(_)), "{f}: {e}");
    }
}

#[tokio::test]
async fn resolve_rejects_bad_input_without_network() {
    let s = MockServer::start().await;
    let c = builder(&s).static_token("t").build().unwrap();
    // foreign store origin: the client must not talk to it, nor send its token
    let e = c
        .resolve(&item("https://other.example", FLOW, "[0:0_2:0)"))
        .await
        .unwrap_err();
    assert!(matches!(e, TamsError::Invalid(_)), "{e}");
    // unbounded / empty / garbage timeranges
    for tr in ["[0:0_", "()", "[2:0_1:0)", "garbage"] {
        let e = c.resolve(&item(&s.uri(), FLOW, tr)).await.unwrap_err();
        assert!(matches!(e, TamsError::Invalid(_)), "{tr}: {e}");
    }
    // separate audio flows are not supported (fail loudly instead of dropping audio)
    let mut it = item(&s.uri(), FLOW, "[0:0_2:0)");
    it.tams.audio_flows = vec![fid(AUDIO)];
    assert!(matches!(
        c.resolve(&it).await,
        Err(TamsError::FormatUnknown(_))
    ));
    assert!(s.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn resolve_works_through_osc_auth_end_to_end() {
    let gw = MockServer::start().await;
    let tok = token_server("SAT-E2E").await;
    for p in [format!("/flows/{FLOW}"), format!("/flows/{FLOW}/segments")] {
        let body = if p.ends_with("segments") {
            json!([seg("a", 0, 2)])
        } else {
            video_flow(FLOW)
        };
        Mock::given(method("GET"))
            .and(path(p))
            .and(header("authorization", "Bearer SAT-E2E"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(1)
            .mount(&gw)
            .await;
    }
    let c = osc(&gw, &tok).build().unwrap();
    let clip = c
        .resolve(&item(&gw.uri(), FLOW, "[0:0_2:0)"))
        .await
        .unwrap();
    assert_eq!(clip.segments.len(), 1);
    // The presigned URL in the clip is whatever the gateway sent; no SAT got mixed in.
    assert!(!clip.segments[0].urls[0].contains("SAT-E2E"));
}

#[test]
fn timerange_type_is_reexported() {
    let r: TimeRange = "[0:0_10:0)".parse().unwrap();
    assert_eq!(r.duration_ns(), Some(10_000_000_000));
}

#[tokio::test]
async fn error_messages_never_contain_secrets() {
    let gw = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
        .mount(&gw)
        .await;
    let c = builder(&gw).static_token("TOPSECRET").build().unwrap();
    let e = c.get_flow(fid(FLOW)).await.unwrap_err();
    assert!(!format!("{e} {e:?}").contains("TOPSECRET"));
}
