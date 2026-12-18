//! Deduplication and ranking unit tests for unified search.

use super::dedup::deduplicate_and_rank;
use super::quality::rank_local_track;
use super::tests::{cand, local_track, pid, remote_quality};
use timbre_kernel::entity::Delivery;
use timbre_kernel::providers::{LIBRARY_SOURCE, MatchMethod, QualityTier};

#[test]
fn dedup_merges_by_isrc_and_selects_best_playable_source() {
    let mut drm = cand(
        "spotify~s1",
        "spotify",
        "Night Drive",
        "Echo Unit",
        Some(214_000),
        remote_quality("spotify", Delivery::ClientDrm, Vec::new(), None, false).1,
    );
    drm.isrc = Some("US-ABC-26-00007".to_owned());

    let mut yandex = cand(
        "yandex~y1",
        "yandex",
        "Night Drive (2024 Remaster)",
        "Echo Unit",
        Some(214_500),
        remote_quality("yandex", Delivery::Bytes, Vec::new(), None, true).1,
    );
    yandex.isrc = Some("usabc2600007".to_owned());
    yandex.art_id = Some("pa~0123456789abcdef0123456789abcdef".to_owned());

    let mut tidal = cand(
        "tidal~t1",
        "tidal",
        "Night Drive",
        "Echo Unit",
        Some(214_100),
        remote_quality("tidal", Delivery::Bytes, Vec::new(), None, true).1,
    );
    tidal.isrc = Some("USABC2600007".to_owned());

    let out = deduplicate_and_rank(vec![drm, yandex, tidal], "night drive", &[], 10);
    assert_eq!(out.len(), 1);
    let item = &out[0];
    assert_eq!(item.id, "tidal~t1");
    assert_eq!(item.quality.tier, QualityTier::RemoteLossless);
    assert!(item.playable);
    assert_eq!(
        item.art_id.as_deref(),
        Some("pa~0123456789abcdef0123456789abcdef")
    );
    let source_ids: Vec<&str> = item.sources.iter().map(|s| s.source.as_str()).collect();
    assert_eq!(source_ids, ["tidal", "yandex", "spotify"]);
    assert_eq!(item.sources[1].match_method, Some(MatchMethod::Isrc));
    assert!(!item.sources[2].playable);
}

#[test]
fn dedup_matches_cyrillic_kazakh_latin_and_strips_official_video_and_feat() {
    let q_yandex = remote_quality("yandex", Delivery::Bytes, Vec::new(), None, true).1;
    let q_ytm = remote_quality("ytm", Delivery::Bytes, Vec::new(), None, true).1;
    let q_tidal = remote_quality("tidal", Delivery::Bytes, Vec::new(), None, true).1;

    let yandex = cand(
        "yandex~1",
        "yandex",
        "Жауап бар ма? (feat. Досым)",
        "Молданазар",
        Some(233_000),
        q_yandex.clone(),
    );
    let ytm = cand(
        "ytm~2",
        "ytm",
        "MOLDANAZAR - Zhauap Barma (Official Video)",
        "GAKKU TV",
        Some(235_500),
        q_ytm,
    );
    let tidal = cand(
        "tidal~3",
        "tidal",
        "Zhauap Bar Ma [Remastered 2023]",
        "Moldanazar, Dosym",
        Some(234_000),
        q_tidal,
    );
    let kz_cyr = cand(
        "yandex~kz",
        "yandex",
        "Қазақстан әні!",
        "Ғалымжан",
        Some(190_000),
        q_yandex.clone(),
    );
    let kz_lat = cand(
        "ytm~kz",
        "ytm",
        "Qazaqstan Ani (Official Audio)",
        "Galymzhan",
        Some(192_000),
        q_yandex,
    );

    let out = deduplicate_and_rank(vec![yandex, ytm, tidal], "moldanazar", &[], 10);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].id, "tidal~3");
    assert_eq!(out[0].sources.len(), 3);

    let kz = deduplicate_and_rank(vec![kz_cyr, kz_lat], "qazaqstan", &[], 10);
    assert_eq!(kz.len(), 1);
    assert_eq!(kz[0].sources.len(), 2);
}

#[test]
fn dedup_enforces_four_second_duration_window_and_separates_remixes_and_live() {
    let q_hi = remote_quality("tidal", Delivery::Bytes, Vec::new(), None, true).1;
    let q_mid = remote_quality("yandex", Delivery::Bytes, Vec::new(), None, true).1;

    let base = cand(
        "tidal~1",
        "tidal",
        "Horizon",
        "Echo",
        Some(200_000),
        q_hi.clone(),
    );
    let edge_ok = cand(
        "yandex~ok",
        "yandex",
        "Horizon",
        "Echo",
        Some(204_000),
        q_mid.clone(),
    );
    let edge_far = cand(
        "ytm~far",
        "ytm",
        "Horizon",
        "Echo",
        Some(204_001),
        q_mid.clone(),
    );
    let res = deduplicate_and_rank(vec![base, edge_ok, edge_far], "horizon", &[], 10);
    assert_eq!(res.len(), 2);
    assert_eq!(res[0].sources.len(), 2);
    assert_eq!(res[1].sources.len(), 1);

    let studio = cand(
        "tidal~s",
        "tidal",
        "Horizon",
        "Echo",
        Some(200_000),
        q_hi.clone(),
    );
    let remix = cand(
        "yandex~r",
        "yandex",
        "Horizon (Remix)",
        "Echo",
        Some(200_000),
        q_mid.clone(),
    );
    let live = cand(
        "ytm~l",
        "ytm",
        "Horizon (Live)",
        "Echo",
        Some(200_000),
        q_mid.clone(),
    );
    let acoustic = cand(
        "sc~a",
        "soundcloud",
        "Horizon (Acoustic)",
        "Echo",
        Some(200_000),
        q_mid,
    );
    let cyr_remix = cand(
        "yandex~cr",
        "yandex",
        "Horizon (Ремикс)",
        "Echo",
        Some(200_000),
        q_hi,
    );
    let separated = deduplicate_and_rank(
        vec![studio, remix, live, acoustic, cyr_remix],
        "horizon",
        &[],
        10,
    );
    assert_eq!(separated.len(), 4);
    assert!(
        separated
            .iter()
            .any(|i| i.title == "Horizon" && i.sources.len() == 1)
    );
}

#[test]
fn favorites_and_library_lift_to_top_without_duplicates_and_upgrade_quality() {
    let local_mp3 = rank_local_track(&local_track(
        "tr-fav",
        "Starlight",
        "Muse",
        Some("mp3"),
        Some(128),
        None,
    ));
    let mut fav_local = cand(
        "tr-fav",
        LIBRARY_SOURCE,
        "Starlight",
        "Muse",
        Some(240_000),
        local_mp3,
    );
    fav_local.in_library = true;
    fav_local.is_favorite = true;

    let tidal_flac = cand(
        "tidal~st",
        "tidal",
        "Starlight",
        "Muse",
        Some(240_500),
        remote_quality("tidal", Delivery::Bytes, Vec::new(), None, true).1,
    );
    let other_remote = cand(
        "tidal~other",
        "tidal",
        "Starlight Echo",
        "Other Band",
        Some(200_000),
        remote_quality("tidal", Delivery::Bytes, Vec::new(), None, true).1,
    );

    let out = deduplicate_and_rank(
        vec![other_remote, tidal_flac, fav_local],
        "starlight",
        &[pid("tidal")],
        10,
    );
    assert_eq!(out.len(), 2);
    assert!(out[0].in_library);
    assert!(out[0].is_favorite);
    assert_eq!(out[0].id, "tidal~st");
    assert_eq!(out[0].library_track_id.as_deref(), Some("tr-fav"));
    assert_eq!(out[0].sources.len(), 2);
    assert_eq!(out[0].sources[1].source, LIBRARY_SOURCE);
    assert!(!out[1].in_library);
}

#[test]
fn dedup_prefers_full_stream_over_preview_and_clears_preview_metadata() {
    use super::quality::rank_format_hint;
    use timbre_kernel::entity::PreviewInfo;

    let mut preview_cand = cand(
        "yandex~p1",
        "yandex",
        "Proyom",
        "SODA LUV",
        Some(30_000),
        rank_format_hint("mp3_320").expect("mp3_320 quality"),
    );
    preview_cand.isrc = Some("RUXXX2600001".to_owned());
    preview_cand.is_preview = true;
    preview_cand.meta.preview = Some(PreviewInfo {
        is_preview: true,
        full_duration_ms: Some(188_000),
    });

    let mut full_cand = cand(
        "soundcloud~sc1",
        "soundcloud",
        "Proyom",
        "SODA LUV",
        Some(188_000),
        rank_format_hint("mp3_128").expect("mp3_128 quality"),
    );
    full_cand.isrc = Some("RUXXX2600001".to_owned());
    full_cand.source_rank = 1;

    let items = deduplicate_and_rank(vec![preview_cand, full_cand], "SODA LUV Proyom", &[], 10);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].source, "soundcloud");
    assert_eq!(items[0].duration_ms, Some(188_000));
    assert!(items[0].meta.preview.is_none());
    assert!(
        items[0]
            .sources
            .iter()
            .any(|s| s.source == "soundcloud" && !s.is_preview)
    );
    assert!(
        items[0]
            .sources
            .iter()
            .any(|s| s.source == "yandex" && s.is_preview)
    );
}
