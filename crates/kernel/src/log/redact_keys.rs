//! Key classification for secret log fields, context maps, and URL query
//! parameters.

const SECRET_EXACT_KEYS: &[&str] = &[
    "p",
    "t",
    "s",
    "pw",
    "pwd",
    "key",
    "sig",
    "sid",
    "token",
    "secret",
    "cookie",
    "setcookie",
    "authorization",
    "proxyauthorization",
    "xtimbrekey",
    "xapikey",
    "xauthtoken",
    "apikey",
    "password",
    "passwd",
    "credential",
    "credentials",
    "session",
    "sessionid",
    "sessionkey",
    "privatekey",
    "accesstoken",
    "refreshtoken",
    "idtoken",
    "clientsecret",
    "oauthcode",
    "transcodeparams",
    "bearer",
    "jwt",
    "signature",
    "proxyurl",
    "httpproxy",
    "httpsproxy",
    "allproxy",
    "timbreproxyurl",
    "timbreproviderproxy",
];

const SECRET_SUBSTRINGS: &[&str] = &[
    "secret",
    "token",
    "password",
    "passwd",
    "cookie",
    "apikey",
    "timbrekey",
    "authorization",
    "credential",
    "privatekey",
    "signature",
    "sessionid",
    "sessionkey",
    "transcodeparams",
];

const SAFE_KEY_NAMES: &[&str] = &[
    "artkey",
    "cachekey",
    "musicalkey",
    "sortkey",
    "primarykey",
    "keykind",
];

const EXTRA_QUERY_SECRETS: &[&str] = &[
    "code",
    "auth",
    "state",
    "k",
    "access",
    "expires",
    "policy",
    "keypairid",
    "hdnea",
    "hdnts",
];

fn normalize_key(key: &str) -> String {
    key.bytes()
        .filter(u8::is_ascii_alphanumeric)
        .map(|b| char::from(b.to_ascii_lowercase()))
        .collect()
}

/// Returns `true` when a structured log field or diagnostic context key names
/// a secret (API key, auth header, cookie, password, token, session id).
#[must_use]
pub fn is_secret_field_key(key: &str) -> bool {
    let norm = normalize_key(key);
    if norm.is_empty() {
        return false;
    }
    let s = norm.as_str();
    SECRET_EXACT_KEYS.contains(&s)
        || SECRET_SUBSTRINGS.iter().any(|part| s.contains(part))
        || (s.ends_with("key") && !SAFE_KEY_NAMES.contains(&s))
}

/// Returns `true` when a URL query parameter name may carry a secret, auth
/// token, OAuth code, or CDN signature.
#[must_use]
pub fn is_secret_query_key(key: &str) -> bool {
    is_secret_field_key(key) || EXTRA_QUERY_SECRETS.contains(&normalize_key(key).as_str())
}
