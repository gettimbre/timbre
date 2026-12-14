use super::{PluginPin, plan_plugins, plugin_binary, refuse_downgrade};
use crate::archive::Entry;
use crate::failures::DOWNGRADE_REFUSED;
use crate::version::Version;
use std::path::{Path, PathBuf};

#[test]
fn a_configured_binary_that_is_not_there_is_never_planned_for_an_update() {
    let dir = std::env::temp_dir().join(format!("timbre-release-plan-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("provider-dir")).expect("dir");
    std::fs::write(dir.join("provider-alpha"), b"old alpha").expect("write");
    let pin = |id: &str, binary: PathBuf| PluginPin {
        id: id.to_owned(),
        binary,
        sha256: "0".repeat(64),
    };
    let plugins = [
        pin("alpha", dir.join("provider-alpha")),
        pin("beta", dir.join("provider-beta")),
        pin("dir", dir.join("provider-dir")),
    ];
    let entries: Vec<Entry> = ["provider-alpha", "provider-beta", "provider-dir"]
        .into_iter()
        .map(|path| Entry {
            path: path.to_owned(),
            bytes: b"new".to_vec(),
        })
        .collect();
    let plan = plan_plugins(&entries, &plugins);
    let changed: Vec<&str> = plan.changes.iter().map(|(id, ..)| id.as_str()).collect();
    assert_eq!(changed, ["alpha"]);
    assert_eq!(plan.missing, ["beta", "dir"]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn plugin_paths_are_read_from_the_config_directory_and_shares_are_refused() {
    let config_dir = Path::new("/etc/timbre");
    assert_eq!(
        plugin_binary(Some(config_dir), "provider-x"),
        Ok(config_dir.join("provider-x"))
    );
    assert_eq!(
        plugin_binary(Some(config_dir), "plugins/provider-x"),
        Ok(config_dir.join("plugins/provider-x"))
    );
    let absolute = if cfg!(windows) {
        "C:\\timbre\\provider-x.exe"
    } else {
        "/opt/timbre/provider-x"
    };
    assert_eq!(
        plugin_binary(Some(config_dir), absolute),
        Ok(PathBuf::from(absolute))
    );
    assert_eq!(
        plugin_binary(None, "provider-x"),
        Ok(PathBuf::from("provider-x"))
    );
    for refused in [
        "\\\\server\\share\\provider-x.exe",
        "//server/share/provider-x.exe",
        "\\\\?\\C:\\timbre\\provider-x.exe",
        "\\\\.\\C:\\timbre\\provider-x.exe",
        "\\/server/provider-x",
    ] {
        assert!(
            plugin_binary(Some(config_dir), refused).is_err(),
            "{refused}"
        );
    }
}

#[test]
fn an_older_release_than_the_installed_one_is_refused() {
    let v = |text: &str| Version::parse(text).expect("version");
    let error = refuse_downgrade(Some(&v("0.1.3")), &v("0.1.2")).expect_err("downgrade");
    assert_eq!(error.code(), DOWNGRADE_REFUSED);
    assert!(refuse_downgrade(Some(&v("0.1.3")), &v("0.1.3")).is_ok());
    assert!(refuse_downgrade(Some(&v("0.1.3")), &v("0.1.4")).is_ok());
    assert!(refuse_downgrade(None, &v("0.1.2")).is_ok());
}
