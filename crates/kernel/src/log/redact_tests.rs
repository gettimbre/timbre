use super::*;
use crate::log::redact_keys::is_secret_field_key;

#[test]
fn redactor_scrubs_headers_cookies_auth_schemes_and_url_query_secrets() {
    let raw = "X-Timbre-Key: tk_secret_123, Authorization: Bearer eyJhbGci.payload.sig, \
               Cookie: sid=abc; theme=dark\n\
               Set-Cookie: session=xyz; HttpOnly\n\
               GET https://user:pass@cdn.example.com/audio?token=tok999&api_key=ak123&p=mypw&t=hash&s=salt&fmt=flac";
    let clean = sanitize_text(raw);
    for leaked in [
        "tk_secret_123",
        "eyJhbGci",
        "sid=abc",
        "session=xyz",
        "user:pass",
        "tok999",
        "ak123",
        "mypw",
        "hash",
        "salt",
    ] {
        assert!(!clean.contains(leaked), "leaked `{leaked}` in `{clean}`");
    }
    assert!(clean.contains("fmt=flac"), "safe query param kept: {clean}");
    assert!(clean.contains(REDACTED));
}

#[test]
fn secret_field_keys_protect_credentials_without_hiding_error_codes() {
    assert!(is_secret_field_key("X-Timbre-Key"));
    assert!(is_secret_field_key("cookie"));
    assert!(is_secret_field_key("set_cookie"));
    assert!(is_secret_field_key("authorization"));
    assert!(is_secret_field_key("access_token"));
    assert!(is_secret_field_key("password"));
    assert!(is_secret_field_key("proxy_url"));
    assert!(is_secret_field_key("HTTP_PROXY"));
    assert!(is_secret_field_key("HTTPS_PROXY"));
    assert!(is_secret_field_key("ALL_PROXY"));
    assert!(is_secret_field_key("TIMBRE_PROVIDER_PROXY"));
    assert!(!is_secret_field_key("proxy"));
    assert!(!is_secret_field_key("code"));
    assert!(!is_secret_field_key("reason"));
    assert!(!is_secret_field_key("art_key"));
    assert!(!is_secret_field_key("provider"));
}

#[test]
fn redactor_scrubs_proxy_url_credentials_for_socks5h_and_http() {
    let raw =
        "dialing socks5h://alice:SuperSecret99@proxy.lan:1080 and http://u:p4ss@10.0.0.2:3128";
    let clean = sanitize_single_line(raw);
    assert!(!clean.contains("SuperSecret99"), "leaked password: {clean}");
    assert!(!clean.contains("alice:"), "leaked username: {clean}");
    assert!(
        !clean.contains("p4ss"),
        "leaked http proxy password: {clean}"
    );
    assert!(clean.contains("socks5h://"), "{clean}");
    assert!(clean.contains("@proxy.lan:1080"), "{clean}");
    assert!(clean.contains("@10.0.0.2:3128"), "{clean}");
}
