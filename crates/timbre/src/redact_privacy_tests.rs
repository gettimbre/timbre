use super::scrub_privacy;

#[test]
fn privacy_scrub_removes_queries_users_ips_and_music_paths() {
    let sample = concat!(
        r#"{"event":"http.request","path":"/rest/search3.view?query=secret+artist&u=anuar&p=pw","#,
        r#""user":"anuar","username":"alice_admin","client":"192.168.1.42","peer":"2001:db8::99","#,
        r#""query":"private song name","file":"/mnt/nas/music/SecretAlbum/01.flac","#,
        r#""root":"/srv/private_flac/track.flac","home":"/home/anuar/Music/demo.mp3","ver":"0.1.13"}"#
    );
    let roots = vec!["/srv/private_flac".to_owned()];
    let cleaned = scrub_privacy(sample, &roots);

    for forbidden in [
        "secret+artist",
        "private song name",
        "anuar",
        "alice_admin",
        "192.168.1.42",
        "2001:db8::99",
        "/mnt/nas/music",
        "SecretAlbum",
        "/srv/private_flac",
    ] {
        assert!(
            !cleaned.contains(forbidden),
            "leaked `{forbidden}` in: {cleaned}"
        );
    }
    assert!(cleaned.contains("0.1.13"), "semver must remain: {cleaned}");
    assert!(cleaned.contains("?[redacted]"), "{cleaned}");
    assert!(cleaned.contains("[user]"), "{cleaned}");
    assert!(cleaned.contains("[ip]"), "{cleaned}");
    assert!(cleaned.contains("[music-root]"), "{cleaned}");
}

#[test]
fn scrub_privacy_closes_opus_round2_b1_leaked_lines() {
    let roots = vec!["/srv/private_flac".to_owned()];
    let cases = [
        (
            r#"{"ts":"2026-12-19T12:00:00Z","level":"info","event":"http.request","path":"/rest/search3.view?query=my private query&u=vasilisa_secret&p=***&v=1.16.1","status":200}"#,
            vec!["private query", "vasilisa_secret", "1.16.1"],
            r#""path":"/rest/search3.view?[redacted]""#,
        ),
        (
            r#"{"ts":"2026-12-19T12:00:01Z","level":"info","event":"http.request","path":"/api/v1/search?q=my encoded words","status":200}"#,
            vec!["encoded words"],
            r#""path":"/api/v1/search?[redacted]""#,
        ),
        (
            r#"{"ts":"2026-12-19T12:00:02Z","level":"info","event":"playlists.created","id":"pl-1","owner":"vasilisa_secret"}"#,
            vec!["vasilisa_secret"],
            r#""owner":"[user]""#,
        ),
        (
            r#"{"ts":"2026-12-19T12:00:03Z","level":"warn","event":"library.scan_failed","path":"/srv/private_flac/Private Artist Folder/Broken Secret Track.flac"}"#,
            vec![
                "/srv/private_flac",
                "Private Artist Folder",
                "Broken Secret Track.flac",
            ],
            r#""path":"[music-root]/[redacted-path]""#,
        ),
    ];

    for (line, forbidden, expected) in cases {
        let cleaned = scrub_privacy(line, &roots);
        for leak in forbidden {
            assert!(!cleaned.contains(leak), "leaked `{leak}` in: {cleaned}");
        }
        assert!(
            cleaned.contains(expected),
            "expected `{expected}` in: {cleaned}"
        );
    }

    // Plain-text fallback with `%20`, `+`, spaces, and already-prefixed `[music-root]`.
    let plain_root = r#"warn path="[music-root]/Private Artist Folder/Broken Secret Track.flac""#;
    let cleaned_root = scrub_privacy(plain_root, &roots);
    assert!(!cleaned_root.contains("Private Artist Folder"));
    assert!(!cleaned_root.contains("Broken Secret Track.flac"));
    assert!(cleaned_root.contains("[music-root]/[redacted-path]"));

    let plain_query =
        r#"GET path="/rest/search3.view?query=secret%20words+here&u=vasilisa_secret" 200"#;
    let cleaned_query = scrub_privacy(plain_query, &roots);
    assert!(!cleaned_query.contains("secret%20words"));
    assert!(!cleaned_query.contains("vasilisa_secret"));
    assert!(cleaned_query.contains("/rest/search3.view?[redacted]"));
}
