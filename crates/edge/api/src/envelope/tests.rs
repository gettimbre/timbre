use super::*;
use crate::failures::{INVALID_JSON, SERIALIZATION_FAILED, UNSUPPORTED_MEDIA_TYPE};
use crate::model_activity::{CreatePlaylistRequest, SavePlayQueueRequest, UpdatePlaylistRequest};
use crate::model_stream::StreamDecisionRequest;
use serde::ser::{Error as SerError, Serializer};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use timbre_kernel::http::Method;

#[derive(Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct Sample {
    #[serde(default)]
    full: bool,
    #[serde(default)]
    note: PatchField<String>,
}

fn req(headers: &[(&str, &str)], body: &[u8], from_trusted_proxy: bool) -> Request {
    Request {
        method: Method::Post,
        path: "/api/v1/test".to_owned(),
        param: None,
        params: Vec::new(),
        query: Vec::new(),
        headers: headers
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.as_bytes().to_vec()))
            .collect(),
        peer: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 1),
        client: IpAddr::V4(Ipv4Addr::LOCALHOST),
        from_trusted_proxy,
        body: if body.is_empty() {
            Body::Empty
        } else {
            Body::Bytes(body.to_vec())
        },
    }
}

#[test]
fn strict_json_body_enforces_content_type_and_denies_unknown_fields() {
    let ok: Sample = parse_json_body(&req(
        &[("content-type", "application/json; charset=utf-8")],
        br#"{"full":true,"note":null}"#,
        false,
    ))
    .expect("valid json");
    assert_eq!(
        ok,
        Sample {
            full: true,
            note: PatchField::Clear,
        }
    );

    let omitted: Sample = parse_json_body(&req(
        &[("content-type", "APPLICATION/JSON")],
        br#"{"full":false}"#,
        false,
    ))
    .expect("omitted field");
    assert_eq!(omitted.note, PatchField::Unchanged);

    let set: Sample = parse_json_body(&req(
        &[("content-type", "application/json")],
        br#"{"note":"hi"}"#,
        false,
    ))
    .expect("set");
    assert_eq!(set.note, PatchField::Set("hi".to_owned()));

    let wrong_ct = parse_json_body::<Sample>(&req(
        &[("content-type", "text/plain")],
        br#"{"full":true}"#,
        false,
    ))
    .expect_err("wrong content type");
    assert_eq!(wrong_ct.status(), 415);
    assert_eq!(wrong_ct.code(), UNSUPPORTED_MEDIA_TYPE);

    let unknown = parse_json_body::<Sample>(&req(
        &[("content-type", "application/json")],
        br#"{"full":true,"extra":1}"#,
        false,
    ))
    .expect_err("unknown field");
    assert_eq!(unknown.status(), 400);
    assert_eq!(unknown.code(), INVALID_JSON);

    let empty_req =
        parse_json_body::<Sample>(&req(&[("content-type", "application/json")], b"", false))
            .expect_err("empty required body");
    assert_eq!(empty_req.status(), 400);
    assert_eq!(empty_req.code(), INVALID_JSON);
}

#[test]
fn duplicate_content_type_and_empty_body_csrf_rules_are_enforced() {
    let dup = parse_json_body::<Sample>(&req(
        &[
            ("content-type", "application/json"),
            ("content-type", "application/json"),
        ],
        br#"{"full":true}"#,
        false,
    ))
    .expect_err("duplicate content-type");
    assert_eq!(dup.status(), 415);
    assert_eq!(dup.code(), UNSUPPORTED_MEDIA_TYPE);

    let opt_dup = parse_optional_json_body::<Sample>(&req(
        &[
            ("content-type", "application/json"),
            ("content-type", "text/plain"),
        ],
        b"",
        false,
    ))
    .expect_err("duplicate content-type on empty body");
    assert_eq!(opt_dup.status(), 415);

    let opt_empty_bad_ct =
        parse_optional_json_body::<Sample>(&req(&[("content-type", "text/plain")], b"", false))
            .expect_err("bad content-type on empty body");
    assert_eq!(opt_empty_bad_ct.status(), 415);

    let opt_empty_ok: Sample =
        parse_optional_json_body(&req(&[], b"", false)).expect("direct empty optional body");
    assert_eq!(opt_empty_ok, Sample::default());

    let opt_non_empty_no_ct =
        parse_optional_json_body::<Sample>(&req(&[], br#"{"full":true}"#, false))
            .expect_err("non-empty body without content-type");
    assert_eq!(opt_non_empty_no_ct.status(), 415);

    // State-changing optional-body POST behind a trusted proxy requires
    // `Content-Type: application/json` even when the body is empty.
    let csrf_blocked = parse_optional_json_mutation::<Sample>(&req(&[], b"", true))
        .expect_err("trusted-proxy mutation without content-type");
    assert_eq!(csrf_blocked.status(), 415);
    assert_eq!(csrf_blocked.code(), UNSUPPORTED_MEDIA_TYPE);

    let csrf_allowed: Sample =
        parse_optional_json_mutation(&req(&[("content-type", "application/json")], b"", true))
            .expect("trusted-proxy mutation with json content-type");
    assert_eq!(csrf_allowed, Sample::default());
}

#[test]
fn serialization_failure_returns_500_no_store_with_declared_code() {
    struct Broken;
    impl Serialize for Broken {
        fn serialize<S: Serializer>(&self, _serializer: S) -> Result<S::Ok, S::Error> {
            Err(S::Error::custom("cannot serialize"))
        }
    }

    let resp = json_public(&Broken);
    assert_eq!(resp.status, 500);
    assert_eq!(resp.header("cache-control"), Some(b"no-store".as_slice()));
    let parsed: serde_json::Value =
        serde_json::from_slice(resp.body.as_bytes().expect("body")).expect("json");
    assert_eq!(parsed["error"]["code"], SERIALIZATION_FAILED.as_str());
}

#[test]
fn bounded_deserialization_rejects_oversized_arrays_without_accepting_them() {
    let ok_codecs = vec!["flac"; MAX_CODEC_ARRAY_LEN];
    let ok_json = serde_json::json!({ "direct_play_codecs": ok_codecs });
    let parsed: StreamDecisionRequest = serde_json::from_value(ok_json).expect("at cap");
    assert_eq!(
        parsed.direct_play_codecs.expect("codecs").len(),
        MAX_CODEC_ARRAY_LEN
    );

    let over_codecs = vec!["flac"; MAX_CODEC_ARRAY_LEN + 1];
    let over_json = serde_json::json!({ "direct_play_codecs": over_codecs });
    assert!(serde_json::from_value::<StreamDecisionRequest>(over_json).is_err());

    let over_targets = vec!["opus"; MAX_CODEC_ARRAY_LEN + 1];
    let over_targets_json = serde_json::json!({ "transcode_targets": over_targets });
    assert!(serde_json::from_value::<StreamDecisionRequest>(over_targets_json).is_err());

    // Build an oversized JSON array directly as bytes to exercise the streaming
    // visitor ceiling (`MAX_TRACK_ARRAY_LEN + 1`) on playlist and queue DTOs.
    let mut big_strings = String::from(r#"{"track_ids":["#);
    for idx in 0..=MAX_TRACK_ARRAY_LEN {
        if idx > 0 {
            big_strings.push(',');
        }
        big_strings.push_str(r#""1""#);
    }
    big_strings.push_str("]}");
    assert!(serde_json::from_str::<SavePlayQueueRequest>(&big_strings).is_err());

    let create_json = format!(
        r#"{{"name":"x","track_ids":{}}}"#,
        &big_strings[13..big_strings.len() - 1]
    );
    assert!(serde_json::from_str::<CreatePlaylistRequest>(&create_json).is_err());

    let mut big_indices = String::from(r#"{"remove_indices":["#);
    for idx in 0..=MAX_TRACK_ARRAY_LEN {
        if idx > 0 {
            big_indices.push(',');
        }
        big_indices.push('0');
    }
    big_indices.push_str("]}");
    assert!(serde_json::from_str::<UpdatePlaylistRequest>(&big_indices).is_err());

    // Null optional arrays still deserialize as None.
    let null_patch: UpdatePlaylistRequest = serde_json::from_str(
        r#"{"replace_track_ids":null,"add_track_ids":null,"remove_indices":null}"#,
    )
    .expect("null optional arrays");
    assert_eq!(null_patch.replace_track_ids, None);
    assert_eq!(null_patch.add_track_ids, None);
    assert_eq!(null_patch.remove_indices, None);
}

#[test]
fn failure_envelope_includes_structured_reason_in_body_and_header() {
    #[derive(Debug)]
    struct ReasonedFailure;
    impl Failure for ReasonedFailure {
        fn code(&self) -> FailureCode {
            SERIALIZATION_FAILED
        }
        fn status(&self) -> u16 {
            502
        }
        fn public_message(&self) -> &'static str {
            "Upstream source failed."
        }
        fn reason(&self) -> Option<&'static str> {
            Some("upstream_error")
        }
    }

    let resp = from_failure(&ReasonedFailure);
    assert_eq!(resp.status, 502);
    assert_eq!(
        resp.header("x-timbre-error-reason"),
        Some(b"upstream_error".as_slice())
    );
    let parsed: serde_json::Value =
        serde_json::from_slice(resp.body.as_bytes().expect("body")).expect("json");
    assert_eq!(parsed["error"]["code"], SERIALIZATION_FAILED.as_str());
    assert_eq!(parsed["error"]["reason"], "upstream_error");

    let plain = json_error(400, INVALID_JSON, "Bad JSON.");
    assert_eq!(plain.header("x-timbre-error-reason"), None);
    let plain_parsed: serde_json::Value =
        serde_json::from_slice(plain.body.as_bytes().expect("body")).expect("json");
    assert!(plain_parsed["error"].get("reason").is_none());
}
