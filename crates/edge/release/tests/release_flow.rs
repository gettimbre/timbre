//! The release client and the install steps against a loopback server that
//! answers the way GitHub does.
#![expect(clippy::expect_used, reason = "test setup helpers")]

mod common;

use common::{Server, TempDir, archive, ctx, ok, redirect, sha256_hex};
use timbre_edge_fetch::failures::{
    HOST_FORBIDDEN, INVALID_URL, SCHEME_FORBIDDEN, TOO_MANY_REDIRECTS,
};
use timbre_edge_fetch::{FetchRequest, Fetcher};
use timbre_edge_release::failures::{CHECKSUM_MISMATCH, PINS_FAILED};
use timbre_edge_release::{
    Latest, PluginPin, ReleaseClient, Repo, Source, Version, archive_name, binary_name,
    fetch_verified, install_plugins, install_server, plan_plugins,
};

fn client(server: &Server) -> ReleaseClient {
    ReleaseClient::new(Source::loopback(server.port)).expect("client")
}

fn v(text: &str) -> Version {
    Version::parse(text).expect("version")
}

#[test]
fn an_unchanged_answer_costs_a_304_and_requests_carry_nothing_but_fixed_headers() {
    let server = Server::start(|seen, _| {
        if seen.header("if-none-match") == Some("\"abc\"") {
            return (304, Vec::new(), Vec::new());
        }
        (
            200,
            vec![("etag".to_owned(), "\"abc\"".to_owned())],
            br#"{"tag_name":"v0.1.5","name":"x"}"#.to_vec(),
        )
    });
    let ctx = ctx();
    let client = client(&server);
    let first = client.latest(&ctx, Repo::Server, None).expect("lookup");
    assert_eq!(
        first,
        Latest::Found {
            version: v("0.1.5"),
            etag: Some("\"abc\"".to_owned()),
            release_notes: None,
            published_at: None,
        }
    );
    let second = client
        .latest(&ctx, Repo::Server, Some("\"abc\""))
        .expect("lookup");
    assert_eq!(second, Latest::NotModified);

    let seen = server.seen();
    assert_eq!(seen.len(), 2);
    for request in &seen {
        assert_eq!(request.method, "GET");
        assert_eq!(request.path, "/api/repos/gettimbre/timbre/releases/latest");
        assert_eq!(
            request.header("user-agent"),
            Some(concat!("timbre/", env!("CARGO_PKG_VERSION")))
        );
        let mut names: Vec<&str> = request
            .headers
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        names.sort_unstable();
        names.retain(|name| *name != "if-none-match");
        assert_eq!(
            names,
            ["accept", "accept-encoding", "host", "user-agent"],
            "no other header leaves"
        );
        assert_eq!(request.header("accept-encoding"), Some("identity"));
    }
}

#[test]
fn a_rate_limited_api_falls_back_to_the_release_page_redirect() {
    let server = Server::start(|seen, port| match seen.path.as_str() {
        "/api/repos/gettimbre/timbre-providers/releases/latest" => {
            (403, Vec::new(), b"rate limited".to_vec())
        }
        "/web/gettimbre/timbre-providers/releases/latest" => redirect(format!(
            "http://127.0.0.1:{port}/web/gettimbre/timbre-providers/releases/tag/v0.1.3"
        )),
        _ => ok("release page"),
    });
    let found = client(&server)
        .latest(&ctx(), Repo::Providers, None)
        .expect("fallback");
    assert_eq!(
        found,
        Latest::Found {
            version: v("0.1.3"),
            etag: None,
            release_notes: None,
            published_at: None,
        }
    );
    let methods: Vec<String> = server
        .seen()
        .iter()
        .map(|seen| seen.method.clone())
        .collect();
    assert_eq!(methods, ["GET", "HEAD", "HEAD"]);
}

#[test]
fn every_redirect_hop_is_checked_against_the_release_hosts() {
    let server = Server::start(|seen, port| match seen.path.as_str() {
        p if p.ends_with("/to-localhost") => redirect(format!("http://localhost:{port}/x")),
        p if p.ends_with("/to-foreign") => redirect("https://github.com.evil.example/x"),
        p if p.ends_with("/to-userinfo") => redirect("https://github.com@evil.example/x"),
        p => {
            // `/web/.../download/v1.0.0/hop-<n>` redirects to hop n+1.
            let hop: u32 = p
                .rsplit('-')
                .next()
                .and_then(|n| n.parse().ok())
                .unwrap_or(0);
            redirect(format!(
                "http://127.0.0.1:{port}/web/gettimbre/timbre/releases/download/v1.0.0/hop-{}",
                hop + 1
            ))
        }
    });
    let ctx = ctx();
    let client = client(&server);
    let version = v("1.0.0");
    for (name, code) in [
        ("to-localhost", HOST_FORBIDDEN),
        ("to-foreign", HOST_FORBIDDEN),
        ("to-userinfo", INVALID_URL),
        ("hop-0", TOO_MANY_REDIRECTS),
    ] {
        let error = client
            .download(&ctx, Repo::Server, &version, name)
            .expect_err("the redirect must be refused");
        assert_eq!(error.code(), code, "{name}");
    }
    // Five hops were followed and the sixth refused.
    let hops = server
        .seen()
        .iter()
        .filter(|seen| seen.path.contains("/hop-"))
        .count();
    assert_eq!(hops, 6);
}

#[test]
fn the_github_policy_refuses_plain_http_and_hosts_off_the_list() {
    let ctx = ctx();
    let fetcher = Fetcher::new(Source::github().policy().clone()).expect("fetcher");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    for (url, code) in [
        (
            "http://github.com/gettimbre/timbre/releases/latest",
            SCHEME_FORBIDDEN,
        ),
        ("https://github.com.evil.example/x", HOST_FORBIDDEN),
        ("https://gist.github.com/x", HOST_FORBIDDEN),
        ("https://raw.githubusercontent.com/x", HOST_FORBIDDEN),
    ] {
        let error = runtime
            .block_on(fetcher.fetch_bytes(&ctx, FetchRequest::get(url)))
            .err()
            .expect("refused before any connection");
        assert_eq!(error.code(), code, "{url}");
    }
}

/// A server publishing `files` as release `tag` of `repo`, with `sums`
/// overriding the archive bytes the checksum is computed over.
fn release(repo: Repo, tag: &str, files: &[(&str, &[u8])], served: Option<Vec<u8>>) -> Server {
    let version = Version::from_tag(tag).expect("tag");
    let name = archive_name(repo, &version).expect("supported platform");
    let real = archive(&name, files);
    let sums = format!(
        "{}  {name}\n{}  other-target.zip\n",
        sha256_hex(&real),
        "0".repeat(64)
    );
    let body = served.unwrap_or(real);
    let prefix = format!("/web/{}/releases/download/{tag}/", repo.slug());
    Server::start(move |seen, _| match seen.path.strip_prefix(&prefix) {
        Some("SHA256SUMS.txt") => ok(sums.clone()),
        Some(asset) if asset == name => ok(body.clone()),
        _ => (404, Vec::new(), Vec::new()),
    })
}

#[test]
fn a_verified_release_replaces_the_server_binary_and_keeps_the_old_one() {
    let exe_name = binary_name("timbre");
    let server = release(
        Repo::Server,
        "v0.1.5",
        &[("LICENSE", b"l"), (exe_name.as_str(), b"server 0.1.5")],
        None,
    );
    let dir = TempDir::new("server");
    let exe = dir.0.join(&exe_name);
    std::fs::write(&exe, b"server 0.1.4").expect("write");
    let ctx = ctx();
    let entries =
        fetch_verified(&ctx, &client(&server), Repo::Server, &v("0.1.5")).expect("verified");
    let replaced = install_server(&ctx, &entries, &exe).expect("installed");
    assert_eq!(std::fs::read(&exe).expect("read"), b"server 0.1.5");
    assert_eq!(
        replaced.old().map(|old| std::fs::read(old).expect("read")),
        Some(b"server 0.1.4".to_vec())
    );
}

#[test]
fn a_tampered_archive_is_refused_before_it_is_unpacked() {
    // Not even an archive: unpacking it first would fail differently.
    let server = release(
        Repo::Server,
        "v0.1.5",
        &[(binary_name("timbre").as_str(), b"server 0.1.5")],
        Some(b"../../evil".to_vec()),
    );
    let error = fetch_verified(&ctx(), &client(&server), Repo::Server, &v("0.1.5"))
        .expect_err("the checksum differs");
    assert_eq!(error.code(), CHECKSUM_MISMATCH);
}

fn plugin_setup(dir: &TempDir, layout: &str) -> (std::path::PathBuf, Vec<PluginPin>, String) {
    let alpha = dir.0.join(binary_name("provider-alpha"));
    let beta = dir.0.join(binary_name("provider-beta"));
    let gamma = dir.0.join(binary_name("provider-gamma"));
    std::fs::write(&alpha, b"alpha 0.1.2").expect("write");
    std::fs::write(&beta, b"beta 0.1.3").expect("write");
    std::fs::write(&gamma, b"gamma local").expect("write");
    let pins = vec![
        PluginPin {
            id: "alpha".to_owned(),
            binary: alpha.clone(),
            sha256: sha256_hex(b"alpha 0.1.2"),
        },
        PluginPin {
            id: "beta".to_owned(),
            binary: beta.clone(),
            sha256: sha256_hex(b"beta 0.1.3"),
        },
        PluginPin {
            id: "gamma".to_owned(),
            binary: gamma.clone(),
            sha256: sha256_hex(b"gamma local"),
        },
    ];
    let quoted = |path: &std::path::Path| path.display().to_string().replace('\\', "/");
    let text = if layout == "tables" {
        format!(
            "[server]\ndata_dir = \"data\"\n\n# plugins\n[providers.plugins.alpha]\nbinary = \"{}\"\nsha256 = \"{}\"\n\n\
             [providers.plugins.beta]\nbinary = \"{}\"\nsha256 = \"{}\"\nenabled = true\n\n\
             [providers.plugins.gamma]\nbinary = \"{}\"\nsha256 = \"{}\"\n",
            quoted(&alpha),
            sha256_hex(b"alpha 0.1.2"),
            quoted(&beta),
            sha256_hex(b"beta 0.1.3"),
            quoted(&gamma),
            sha256_hex(b"gamma local"),
        )
    } else {
        format!(
            "[providers.plugins]\nalpha = {{ binary = \"{}\", sha256 = \"{}\" }}\n",
            quoted(&alpha),
            sha256_hex(b"alpha 0.1.2"),
        )
    };
    let config = dir.0.join("timbre.toml");
    std::fs::write(&config, &text).expect("write");
    (config, pins, text)
}

fn plugin_release() -> Server {
    let alpha = binary_name("provider-alpha");
    let beta = binary_name("provider-beta");
    let delta = binary_name("provider-delta");
    release(
        Repo::Providers,
        "v0.1.3",
        &[
            ("README.md", b"r"),
            (alpha.as_str(), b"alpha 0.1.3"),
            (beta.as_str(), b"beta 0.1.3"),
            (delta.as_str(), b"delta 0.1.3"),
        ],
        None,
    )
}

#[test]
fn changed_plugins_are_swapped_and_repinned_and_the_rest_of_the_config_stays() {
    let server = plugin_release();
    let dir = TempDir::new("plugins");
    let (config, pins, text) = plugin_setup(&dir, "tables");
    let ctx = ctx();
    let entries =
        fetch_verified(&ctx, &client(&server), Repo::Providers, &v("0.1.3")).expect("verified");
    let plan = plan_plugins(&entries, &pins);
    let changed: Vec<&str> = plan.changes.iter().map(|(id, ..)| id.as_str()).collect();
    assert_eq!(changed, ["alpha"]);
    assert_eq!(plan.current, ["beta"]);
    assert_eq!(plan.absent, ["gamma"]);

    install_plugins(&ctx, &config, &plan).expect("installed");
    let alpha = &pins.first().expect("alpha").binary;
    assert_eq!(std::fs::read(alpha).expect("read"), b"alpha 0.1.3");
    assert_eq!(
        std::fs::read_to_string(&config).expect("read"),
        text.replace(&sha256_hex(b"alpha 0.1.2"), &sha256_hex(b"alpha 0.1.3"))
    );
    let old = alpha.with_file_name(format!("{}.old", binary_name("provider-alpha")));
    assert_eq!(std::fs::read(old).expect("old kept"), b"alpha 0.1.2");
}

#[test]
fn a_config_that_cannot_be_repinned_leaves_every_binary_alone() {
    let server = plugin_release();
    let dir = TempDir::new("plugins-inline");
    let (config, pins, text) = plugin_setup(&dir, "inline");
    let ctx = ctx();
    let entries =
        fetch_verified(&ctx, &client(&server), Repo::Providers, &v("0.1.3")).expect("verified");
    let plan = plan_plugins(&entries, &pins);
    let error = install_plugins(&ctx, &config, &plan).expect_err("cannot be repinned");
    assert_eq!(error.code(), PINS_FAILED);
    let alpha = &pins.first().expect("alpha").binary;
    assert_eq!(std::fs::read(alpha).expect("read"), b"alpha 0.1.2");
    assert_eq!(std::fs::read_to_string(&config).expect("read"), text);
}
