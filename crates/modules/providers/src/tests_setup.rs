//! Stored plugin settings: sealing, round trip and binding to the provider.

use crate::config::shared_db;
use crate::tests::TempDir;
use crate::vault::Vault;
use std::sync::Arc;
use timbre_edge_sqlite::SharedDatabase;
use timbre_edge_sqlite::rusqlite::params;
use timbre_kernel::entity::ProviderId;
use timbre_kernel::providers::ConfigChange;
use timbre_kernel::{Ctx, Format, LogFilter, Logger, Registry, Resources, Secret, ThreadRuntime};

fn change(key: &str, value: Option<&str>) -> ConfigChange {
    ConfigChange {
        key: key.to_owned(),
        value: value.map(|v| Secret::new(v.to_owned())),
    }
}

fn values(
    vault: &Vault,
    ctx: &Ctx,
    key_path: &std::path::Path,
    id: &ProviderId,
) -> Vec<(String, String)> {
    vault
        .load_settings(ctx, key_path)
        .expect("load")
        .remove(id)
        .map_or_else(Vec::new, |s| {
            s.values
                .into_iter()
                .map(|(k, v)| (k, v.expose().clone()))
                .collect()
        })
}

#[test]
fn settings_are_sealed_bound_to_their_provider_and_survive_a_reload() {
    let dir = TempDir::new("settings");
    let key_path = dir.path().join("providers.key");
    let kernel = Registry::new()
        .module("providers", crate::register)
        .expect("register")
        .finish_with_resources(
            Logger::new(
                LogFilter::parse("error").unwrap_or_default(),
                Format::Json,
                Box::new(timbre_kernel::testing::Shared::default()),
                timbre_kernel::testing::fixed,
            ),
            Arc::new(ThreadRuntime::new()),
            Resources::new()
                .with(Arc::new(SharedDatabase::new(
                    dir.path().join("timbre.db"),
                    |_, _| Ok(()),
                )))
                .expect("db"),
        );
    kernel.check_config().expect("config");
    let ctx = Ctx::root(&kernel);
    let vault = Vault::default();
    let demo = ProviderId::parse("demo").expect("demo");
    let other = ProviderId::parse("other").expect("other");

    vault
        .store_settings(
            &ctx,
            &key_path,
            &demo,
            &[
                change("TIMBRE_SECRET", Some("s3cret-value")),
                change("TIMBRE_REGION", Some("kz")),
            ],
        )
        .expect("store");
    vault
        .store_settings(
            &ctx,
            &key_path,
            &demo,
            &[change("TIMBRE_SECRET", Some("rotated"))],
        )
        .expect("rotate");
    Vault::store_enabled(&ctx, &demo, false).expect("switch");

    let fresh = Vault::default();
    assert_eq!(
        values(&fresh, &ctx, &key_path, &demo),
        [
            ("TIMBRE_REGION".to_owned(), "kz".to_owned()),
            ("TIMBRE_SECRET".to_owned(), "rotated".to_owned()),
        ]
    );
    assert_eq!(
        fresh
            .load_settings(&ctx, &key_path)
            .expect("load")
            .get(&demo)
            .and_then(|s| s.enabled),
        Some(false)
    );

    let shared = shared_db(&ctx).expect("db");
    let db = shared.get(&ctx).expect("open");
    let blobs: Vec<Vec<u8>> = db
        .read(|sql| {
            let mut stmt = sql
                .prepare("SELECT secret_blob FROM providers_secret")
                .map_err(|_| crate::failures::ProvidersFailure::NotConfigured.boxed())?;
            let rows = stmt
                .query_map([], |r| r.get(0))
                .map_err(|_| crate::failures::ProvidersFailure::NotConfigured.boxed())?;
            Ok(rows.filter_map(Result::ok).collect())
        })
        .expect("blobs");
    assert_eq!(blobs.len(), 2);
    for blob in &blobs {
        for plain in [&b"rotated"[..], b"kz", b"s3cret-value"] {
            assert!(!blob.windows(plain.len()).any(|w| w == plain));
        }
    }

    // A row copied to another provider does not open under that provider.
    db.write(|tx| {
        tx.execute(
            "INSERT INTO providers_secret (provider, key_name, version, secret_blob, updated_at_ms)
             SELECT ?1, key_name, version, secret_blob, updated_at_ms FROM providers_secret WHERE provider = ?2 AND key_name = 'TIMBRE_SECRET'",
            params![other.as_str(), demo.as_str()],
        )
        .map_err(|_| crate::failures::ProvidersFailure::NotConfigured.boxed())?;
        Ok(())
    })
    .expect("copy");
    assert_eq!(values(&fresh, &ctx, &key_path, &other), Vec::new());

    vault
        .store_settings(&ctx, &key_path, &demo, &[change("TIMBRE_SECRET", None)])
        .expect("delete");
    assert_eq!(
        values(&Vault::default(), &ctx, &key_path, &demo),
        [("TIMBRE_REGION".to_owned(), "kz".to_owned())]
    );
}

fn lifecycle_entry(
    id: &ProviderId,
    dir: &std::path::Path,
    sha: &str,
    enabled: bool,
) -> crate::config::PluginEntry {
    crate::config::PluginEntry {
        id: id.clone(),
        binary: dir.join("missing-plugin"),
        sha256: sha.to_owned(),
        args: Vec::new(),
        env: Vec::new(),
        allowed_hosts: Vec::new(),
        extra_hosts: Vec::new(),
        proxy_url: None,
        requires_account: Some(false),
        enabled,
        version: None,
    }
}

fn lifecycle_kernel(dir: &TempDir) -> Arc<timbre_kernel::Kernel> {
    let kernel = Registry::new()
        .module("providers", crate::register)
        .expect("register")
        .finish_with_resources(
            Logger::new(
                LogFilter::parse("error").unwrap_or_default(),
                Format::Json,
                Box::new(timbre_kernel::testing::Shared::default()),
                timbre_kernel::testing::fixed,
            ),
            Arc::new(ThreadRuntime::new()),
            Resources::new()
                .with(Arc::new(SharedDatabase::new(
                    dir.path().join("timbre.db"),
                    |_, _| Ok(()),
                )))
                .expect("db"),
        );
    kernel.check_config().expect("config");
    kernel
}

#[test]
fn starting_plugin_reports_starting_setup_state_and_cached_real_version_across_restarts() {
    use crate::service::ProvidersService;
    use timbre_kernel::identity::UserName;
    use timbre_kernel::providers::{ProviderHealth, ProviderSetup, Providers, SetupState};

    let dir = TempDir::new("lifecycle");
    let kernel = lifecycle_kernel(&dir);
    let ctx = Ctx::root(&kernel);

    let sc = ProviderId::parse("soundcloud").expect("sc");
    let yandex = ProviderId::parse("yandex").expect("yandex");
    let disabled_id = ProviderId::parse("apple").expect("apple");
    let sha = "a".repeat(64);
    let service = ProvidersService::new();
    service.core.supervisor.configure(&[
        lifecycle_entry(&sc, dir.path(), &sha, true),
        lifecycle_entry(&yandex, dir.path(), &sha, true),
        lifecycle_entry(&disabled_id, dir.path(), &sha, false),
    ]);
    let alice = UserName::parse_canonical("alice").expect("alice");
    service
        .core
        .accounts
        .upsert(alice.clone(), yandex.clone(), Some("hexb1n".to_owned()));

    // Before HELLO completes: enabled plugins report Starting (never Ready/Linked
    // simultaneously) and an empty version instead of literal "unknown".
    let statuses =
        timbre_kernel::block_on(service.status(&ctx, &alice)).expect("provider statuses");
    let setup = timbre_kernel::block_on(service.setup_all(&ctx)).expect("setup statuses");
    for id in [&sc, &yandex] {
        let st = statuses
            .iter()
            .find(|s| &s.descriptor.id == id)
            .expect("status");
        let su = setup.iter().find(|s| &s.provider == id).expect("setup");
        assert_eq!(st.health, ProviderHealth::Starting);
        assert_eq!(su.state, SetupState::Starting);
        assert_ne!(st.descriptor.version, "unknown");
        assert_eq!(st.descriptor.version, "");
    }
    let disabled_status = statuses
        .iter()
        .find(|s| s.descriptor.id == disabled_id)
        .expect("disabled");
    let disabled_setup = setup
        .iter()
        .find(|s| s.provider == disabled_id)
        .expect("disabled setup");
    assert_eq!(disabled_status.health, ProviderHealth::Disabled);
    assert_eq!(disabled_setup.state, SetupState::Disabled);

    // Persisted HELLO metadata restores real display_name and version for
    // matching sha256 even while a plugin is starting or disabled.
    Vault::save_plugin_meta(&ctx, &sc, &sha, "SoundCloud", "0.1.7").expect("save sc");
    Vault::save_plugin_meta(&ctx, &disabled_id, &sha, "Apple Music", "0.1.6").expect("save apple");
    Vault::save_plugin_meta(&ctx, &yandex, &"b".repeat(64), "Yandex Music", "0.1.5")
        .expect("save stale yandex");
    service
        .core
        .supervisor
        .apply_cached_meta(Vault::load_plugin_meta(&ctx).expect("load meta"));

    let after = timbre_kernel::block_on(service.status(&ctx, &alice)).expect("after");
    let sc_st = after.iter().find(|s| s.descriptor.id == sc).expect("sc");
    assert_eq!(sc_st.descriptor.display_name, "SoundCloud");
    assert_eq!(sc_st.descriptor.version, "0.1.7");
    let apple_st = after
        .iter()
        .find(|s| s.descriptor.id == disabled_id)
        .expect("apple");
    assert_eq!(apple_st.descriptor.display_name, "Apple Music");
    assert_eq!(apple_st.descriptor.version, "0.1.6");
    let ya_st = after
        .iter()
        .find(|s| s.descriptor.id == yandex)
        .expect("yandex");
    assert_eq!(ya_st.descriptor.version, "");

    // Starting a broken binary transitions cleanly from Starting -> Failed / Error.
    timbre_edge_runtime::TokioRuntime::block_on(
        service.core.supervisor.start_all(&service.core, &ctx),
    )
    .expect("tokio runtime");
    let failed_statuses =
        timbre_kernel::block_on(service.status(&ctx, &alice)).expect("failed statuses");
    let failed_setup =
        timbre_kernel::block_on(service.setup_all(&ctx)).expect("failed setup statuses");
    let sc_failed = failed_statuses
        .iter()
        .find(|s| s.descriptor.id == sc)
        .expect("sc failed");
    let sc_setup_failed = failed_setup
        .iter()
        .find(|s| s.provider == sc)
        .expect("sc setup");
    assert_eq!(sc_failed.health, ProviderHealth::Failed);
    assert_eq!(sc_setup_failed.state, SetupState::Error);
    assert!(sc_setup_failed.last_error.is_some());
}
