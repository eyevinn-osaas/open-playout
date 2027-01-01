//! TTML subtitle flow fetch (issue #37, step 3) against a wiremock gateway + object store.

use playout_core::SubtitleFlow;
use serde_json::{json, Value};
use std::time::Duration;
use tams_client::{TamsClient, TamsError, MAX_TTML_BYTES};
use uuid::Uuid;
use wiremock::matchers::{method, path, query_param, query_param_is_missing};
use wiremock::{Match, Mock, MockServer, Request, ResponseTemplate};

const SUB: &str = "44444444-4444-4444-4444-444444444444";
const S: i64 = 1_000_000_000;

fn sub() -> SubtitleFlow {
    SubtitleFlow {
        flow_id: SUB.parse::<Uuid>().unwrap(),
        lang: "swe".into(),
    }
}

fn ttml_flow() -> Value {
    json!({"id": SUB, "source_id": "s", "format": "urn:x-nmos:format:data",
           "codec": "application/ttml+xml", "container": "application/ttml+xml"})
}

fn doc(n: u32) -> String {
    format!(
        r#"<tt xmlns="http://www.w3.org/ns/ttml" xml:lang="sv"><body><div><p>line {n}</p></div></body></tt>"#
    )
}

fn seg(obj: &Url, id: &str, s: i64, e: i64, off: &str) -> Value {
    json!({"object_id": id, "timerange": format!("[{s}:0_{e}:0)"), "ts_offset": off,
           "get_urls": [{"url": format!("{}/{id}?X-Amz-Signature=SIG", obj.0), "label": "s3"}]})
}

struct Url(String);

/// Matches requests that carry none of the credential headers.
struct NoCredentials;
impl Match for NoCredentials {
    fn matches(&self, r: &Request) -> bool {
        !r.headers.contains_key("authorization") && !r.headers.contains_key("x-jwt")
    }
}

async fn gateway() -> (MockServer, TamsClient) {
    let gw = MockServer::start().await;
    let c = TamsClient::builder(gw.uri())
        .retries(0, Duration::ZERO)
        .static_token("GATEWAY-TOKEN")
        .build()
        .unwrap();
    (gw, c)
}

async fn mount_flow(gw: &MockServer, body: Value) {
    Mock::given(method("GET"))
        .and(path(format!("/flows/{SUB}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(gw)
        .await;
}

async fn mount_object(obj: &MockServer, id: &str, body: &[u8]) {
    Mock::given(method("GET"))
        .and(path(format!("/{id}")))
        .and(NoCredentials)
        .respond_with(ResponseTemplate::new(200).set_body_bytes(body.to_vec()))
        .mount(obj)
        .await;
}

async fn mount_segments(gw: &MockServer, segs: Vec<Value>) {
    Mock::given(method("GET"))
        .and(path(format!("/flows/{SUB}/segments")))
        .respond_with(ResponseTemplate::new(200).set_body_json(Value::Array(segs)))
        .mount(gw)
        .await;
}

#[tokio::test]
async fn happy_path_two_segments_in_order_with_bytes_and_no_credentials_to_objects() {
    let (gw, c) = gateway().await;
    let obj = MockServer::start().await;
    let o = Url(obj.uri());
    mount_flow(&gw, ttml_flow()).await;
    // Listed out of order; the result is sorted.
    mount_segments(
        &gw,
        vec![
            seg(&o, "t2", 12, 14, "0:0"),
            seg(&o, "t1", 10, 12, "-10:500000000"),
        ],
    )
    .await;
    mount_object(&obj, "t1", doc(1).as_bytes()).await;
    mount_object(&obj, "t2", doc(2).as_bytes()).await;

    let got = c.fetch_ttml_segments(&sub(), "[10:0_14:0)").await.unwrap();
    assert_eq!(got.len(), 2);
    assert_eq!(got[0].object_id, "t1");
    assert_eq!((got[0].start_ns, got[0].end_ns), (10 * S, 12 * S));
    // TAMS sign applies to the whole timestamp: "-10:500000000" is -10.5 s.
    assert_eq!(got[0].ts_offset_ns, -10_500_000_000);
    assert_eq!(got[0].bytes, doc(1).as_bytes());
    assert_eq!(got[1].object_id, "t2");
    assert_eq!((got[1].start_ns, got[1].end_ns), (12 * S, 14 * S));
    assert_eq!(got[1].bytes, doc(2).as_bytes());

    // Objects were requested without credentials (NoCredentials matcher) and the gateway
    // did get the bearer token.
    let objs = obj.received_requests().await.unwrap();
    assert_eq!(objs.len(), 2);
    assert!(objs
        .iter()
        .all(|r| !r.headers.contains_key("authorization")));
    let gws = gw.received_requests().await.unwrap();
    assert!(gws
        .iter()
        .all(|r| r.headers.get("authorization").unwrap() == "Bearer GATEWAY-TOKEN"));
    let q = gws[1].url.query().unwrap_or("");
    assert!(q.contains("timerange="), "{q}");
}

#[tokio::test]
async fn non_data_flow_is_rejected() {
    let (gw, c) = gateway().await;
    mount_flow(
        &gw,
        json!({"id": SUB, "format": "urn:x-nmos:format:video", "container": "application/ttml+xml"}),
    )
    .await;
    let e = c
        .fetch_ttml_segments(&sub(), "[0:0_10:0)")
        .await
        .unwrap_err();
    assert!(matches!(e, TamsError::FormatUnknown(_)), "{e}");
    assert!(!e.is_gone() && !e.is_unknown());
}

#[tokio::test]
async fn wrong_mime_is_rejected() {
    let (gw, c) = gateway().await;
    mount_flow(
        &gw,
        json!({"id": SUB, "format": "urn:x-nmos:format:data", "container": "text/vtt"}),
    )
    .await;
    let e = c
        .fetch_ttml_segments(&sub(), "[0:0_10:0)")
        .await
        .unwrap_err();
    assert!(matches!(e, TamsError::FormatUnknown(_)), "{e}");
    // No listing was attempted.
    assert_eq!(gw.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn flow_404_is_gone() {
    let (gw, c) = gateway().await;
    Mock::given(method("GET"))
        .and(path(format!("/flows/{SUB}")))
        .respond_with(ResponseTemplate::new(404))
        .mount(&gw)
        .await;
    let e = c
        .fetch_ttml_segments(&sub(), "[0:0_10:0)")
        .await
        .unwrap_err();
    assert!(e.is_gone(), "{e}");
}

#[tokio::test]
async fn flow_500_is_unknown_not_gone() {
    let (gw, c) = gateway().await;
    Mock::given(method("GET"))
        .and(path(format!("/flows/{SUB}")))
        .respond_with(ResponseTemplate::new(500))
        .mount(&gw)
        .await;
    let e = c
        .fetch_ttml_segments(&sub(), "[0:0_10:0)")
        .await
        .unwrap_err();
    assert!(e.is_unknown() && !e.is_gone(), "{e}");
}

#[tokio::test]
async fn empty_segment_list_is_gone() {
    let (gw, c) = gateway().await;
    mount_flow(&gw, ttml_flow()).await;
    mount_segments(&gw, vec![]).await;
    let e = c
        .fetch_ttml_segments(&sub(), "[0:0_10:0)")
        .await
        .unwrap_err();
    assert!(matches!(e, TamsError::Gone { .. }), "{e}");
}

#[tokio::test]
async fn paging_across_two_pages() {
    let (gw, c) = gateway().await;
    let obj = MockServer::start().await;
    let o = Url(obj.uri());
    mount_flow(&gw, ttml_flow()).await;
    let p = format!("/flows/{SUB}/segments");
    Mock::given(method("GET"))
        .and(path(&p))
        .and(query_param_is_missing("page"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("X-Paging-NextKey", "k2")
                .set_body_json(json!([seg(&o, "a", 0, 2, "0:0")])),
        )
        .mount(&gw)
        .await;
    Mock::given(method("GET"))
        .and(path(&p))
        .and(query_param("page", "k2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([seg(&o, "b", 2, 4, "0:0")])))
        .mount(&gw)
        .await;
    mount_object(&obj, "a", doc(1).as_bytes()).await;
    mount_object(&obj, "b", doc(2).as_bytes()).await;
    let got = c.fetch_ttml_segments(&sub(), "[0:0_4:0)").await.unwrap();
    let ids: Vec<_> = got.iter().map(|s| s.object_id.as_str()).collect();
    assert_eq!(ids, ["a", "b"]);
}

#[tokio::test]
async fn truncated_listing_is_an_error() {
    let gw = MockServer::start().await;
    let c = TamsClient::builder(gw.uri())
        .retries(0, Duration::ZERO)
        .no_auth()
        .max_pages(1)
        .build()
        .unwrap();
    mount_flow(&gw, ttml_flow()).await;
    Mock::given(method("GET"))
        .and(path(format!("/flows/{SUB}/segments")))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("X-Paging-NextKey", "k2")
                .set_body_json(json!([seg(
                    &Url("https://o.example".into()),
                    "a",
                    0,
                    2,
                    "0:0"
                )])),
        )
        .mount(&gw)
        .await;
    let e = c
        .fetch_ttml_segments(&sub(), "[0:0_4:0)")
        .await
        .unwrap_err();
    assert!(matches!(e, TamsError::Truncated { .. }), "{e}");
}

#[tokio::test]
async fn expired_url_is_renewed_once() {
    let (gw, c) = gateway().await;
    let obj = MockServer::start().await;
    mount_flow(&gw, ttml_flow()).await;
    let p = format!("/flows/{SUB}/segments");
    let old = json!({"object_id": "t1", "timerange": "[0:0_2:0)",
        "get_urls": [{"url": format!("{}/old?X-Amz-Signature=OLD", obj.uri())}]});
    let new = json!({"object_id": "t1", "timerange": "[0:0_2:0)",
        "get_urls": [{"url": format!("{}/new?X-Amz-Signature=NEW", obj.uri())}]});
    // First listing (the item range) returns the old URL; the refresh listing (the
    // segment's own span) returns the new one.
    Mock::given(method("GET"))
        .and(path(&p))
        .and(query_param("timerange", "[0:0_4:0)"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([old])))
        .mount(&gw)
        .await;
    Mock::given(method("GET"))
        .and(path(&p))
        .and(query_param("timerange", "[0:0_2:0)"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([new])))
        .mount(&gw)
        .await;
    Mock::given(method("GET"))
        .and(path("/old"))
        .respond_with(ResponseTemplate::new(403))
        .mount(&obj)
        .await;
    mount_object(&obj, "new", doc(7).as_bytes()).await;
    let got = c.fetch_ttml_segments(&sub(), "[0:0_4:0)").await.unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].bytes, doc(7).as_bytes());
}

#[tokio::test]
async fn object_errors_are_typed() {
    let (gw, c) = gateway().await;
    let obj = MockServer::start().await;
    let o = Url(obj.uri());
    mount_flow(&gw, ttml_flow()).await;
    mount_segments(
        &gw,
        vec![
            seg(&o, "bin", 0, 2, "0:0"),
            seg(&o, "big", 2, 4, "0:0"),
            seg(&o, "missing", 4, 6, "0:0"),
        ],
    )
    .await;
    mount_object(&obj, "bin", &[0xff, 0xfe, 0x00]).await;
    mount_object(&obj, "big", &vec![b'a'; MAX_TTML_BYTES as usize + 1]).await;
    Mock::given(method("GET"))
        .and(path("/missing"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&obj)
        .await;
    let e = c
        .fetch_ttml_segments(&sub(), "[0:0_2:0)")
        .await
        .unwrap_err();
    assert!(matches!(e, TamsError::FormatUnknown(_)), "{e}");
    let e = c
        .fetch_ttml_segments(&sub(), "[2:0_4:0)")
        .await
        .unwrap_err();
    assert!(matches!(e, TamsError::Invalid(_)), "{e}");
    let e = c
        .fetch_ttml_segments(&sub(), "[4:0_6:0)")
        .await
        .unwrap_err();
    assert!(e.is_gone(), "{e}");
    assert!(!e.to_string().contains("SIG"), "{e}");
}

#[tokio::test]
async fn open_or_bad_timerange_is_invalid_without_network() {
    let (gw, c) = gateway().await;
    for tr in ["[0:0_", "nonsense", "[5:0_5:0)"] {
        let e = c.fetch_ttml_segments(&sub(), tr).await.unwrap_err();
        assert!(matches!(e, TamsError::Invalid(_)), "{tr}: {e}");
    }
    assert!(gw.received_requests().await.unwrap().is_empty());
}
