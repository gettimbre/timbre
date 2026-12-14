use crate::config::{Settings, env_disables};
use std::sync::Arc;
use timbre_edge_config::Config;
use timbre_kernel::testing::Shared;
use timbre_kernel::{Ctx, Format, LogFilter, Logger, Registry, Resources, ThreadRuntime};

fn ctx_with(toml: &str) -> (Ctx, Shared, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "timbre-updates-{}-{}",
        std::process::id(),
        toml.len()
    ));
    std::fs::create_dir_all(&dir).expect("dir");
    let path = dir.join("timbre.toml");
    std::fs::write(&path, toml).expect("write");
    let config = Config::load_file_only(&path).expect("config");
    let sink = Shared::default();
    let logger = Logger::new(
        LogFilter::parse("debug").expect("filter"),
        Format::Json,
        Box::new(sink.clone()),
        timbre_kernel::testing::fixed,
    );
    let resources = Resources::new().with(Arc::new(config)).expect("resources");
    let kernel =
        Registry::new().finish_with_resources(logger, Arc::new(ThreadRuntime::new()), resources);
    (Ctx::root(&kernel), sink, dir)
}

#[test]
fn the_environment_switch_turns_the_check_off() {
    for value in ["1", "true", "YES", " 1 "] {
        assert!(env_disables(Some(value)), "{value:?}");
    }
    for value in [None, Some(""), Some("0"), Some("no"), Some("false")] {
        assert!(!env_disables(value), "{value:?}");
    }
}

#[test]
fn the_config_switch_turns_the_check_off_and_the_cache_lives_in_the_data_dir() {
    let (ctx, _, dir) = ctx_with("[server]\ndata_dir = \"d\"\n[updates]\ncheck = false\n");
    let settings = Settings::load(&ctx).expect("settings");
    assert!(!settings.check);
    assert_eq!(
        settings.cache,
        std::path::Path::new("d").join("updates.json")
    );
    let _ = std::fs::remove_dir_all(dir);

    let (ctx, _, dir) = ctx_with("[updates]\nchek = false\n");
    assert!(
        Settings::load(&ctx).is_err(),
        "a misspelt key must not pass as the default"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_disabled_check_ends_the_job_without_asking_anyone() {
    let (ctx, sink, dir) = ctx_with("[updates]\ncheck = false\n");
    let (sent, received) = std::sync::mpsc::channel();
    let job_ctx = ctx.clone();
    std::thread::spawn(move || {
        let _ = sent.send(timbre_kernel::block_on(crate::check::job(job_ctx)).is_ok());
    });
    let finished = received.recv_timeout(std::time::Duration::from_secs(10));
    assert_eq!(finished, Ok(true), "the job must end at once");
    ctx.kernel().flush_log();
    assert_eq!(sink.lines_for("updates.check_disabled").len(), 1);
    assert_eq!(sink.lines_for("release.looked_up"), Vec::<String>::new());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn startup_removes_the_old_plugin_binaries_an_update_left() {
    let dir = std::env::temp_dir().join(format!("timbre-updates-stale-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("dir");
    let binary = dir.join("provider-alpha.exe");
    std::fs::write(&binary, b"new").expect("write");
    std::fs::write(dir.join("provider-alpha.exe.old"), b"old").expect("write");
    std::fs::write(dir.join("provider-alpha.exe.1.old"), b"older").expect("write");
    let toml = format!(
        "[providers.plugins.alpha]\nbinary = \"{}\"\nsha256 = \"{}\"\n",
        binary.display().to_string().replace('\\', "/"),
        "0".repeat(64)
    );
    let (ctx, _, config_dir) = ctx_with(&toml);
    crate::on_started(&ctx, &timbre_kernel::signals::Started).expect("handled");
    let mut left: Vec<String> = std::fs::read_dir(&dir)
        .expect("list")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    left.sort();
    assert_eq!(left, ["provider-alpha.exe", "provider-alpha.exe.lock"]);
    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_dir_all(config_dir);
}

#[test]
fn plugin_paths_are_read_like_the_server_reads_them() {
    let toml = format!(
        "[providers.plugins.alpha]\nbinary = \"provider-alpha.exe\"\nsha256 = \"{zero}\"\n\
         [providers.plugins.beta]\nbinary = '\\\\server\\share\\provider-beta.exe'\nsha256 = \"{zero}\"\n",
        zero = "0".repeat(64)
    );
    let (ctx, _, dir) = ctx_with(&toml);
    let configured = crate::commands::configured(&ctx).expect("configured");
    let pins: Vec<(&str, &std::path::Path)> = configured
        .pins
        .iter()
        .map(|pin| (pin.id.as_str(), pin.binary.as_path()))
        .collect();
    assert_eq!(pins, [("alpha", dir.join("provider-alpha.exe").as_path())]);
    let refused: Vec<&str> = configured
        .refused
        .iter()
        .map(|(id, _)| id.as_str())
        .collect();
    assert_eq!(refused, ["beta"]);
    let _ = std::fs::remove_dir_all(dir);
}
