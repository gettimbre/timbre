use super::{InstallKind, Probe};
use std::path::Path;

const SCOOP_FILES: &[&str] = &["manifest.json", "install.json"];

/// The kind of `path` when the files named in `beside` exist next to it.
fn kind(path: &str, homebrew_prefix: Option<&str>, beside: &[&str]) -> InstallKind {
    let exe = Path::new(path);
    let is_file = |candidate: &Path| {
        candidate.parent() == exe.parent()
            && candidate
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| beside.contains(&name))
    };
    InstallKind::classify(
        exe,
        &Probe {
            in_container: false,
            homebrew_prefix,
            is_file: &is_file,
        },
    )
}

#[test]
fn package_manager_layouts_are_recognised_wherever_they_are_rooted() {
    use InstallKind::{Homebrew, Scoop, Standalone, Winget};
    let plain = [
        (
            "C:\\Users\\a\\scoop\\apps\\timbre\\current\\timbre.exe",
            Scoop,
        ),
        (
            "\\\\?\\C:\\Users\\a\\scoop\\apps\\timbre\\0.1.3\\timbre.exe",
            Scoop,
        ),
        ("D:\\Tools\\apps\\timbre\\current\\timbre.exe", Standalone),
        ("/home/a/scoopy/apps/timbre", Standalone),
        (
            "C:\\Users\\a\\AppData\\Local\\Microsoft\\WinGet\\Packages\\Timbre_x\\timbre.exe",
            Winget,
        ),
        (
            "C:\\Users\\a\\AppData\\Local\\Microsoft\\WinGet\\Links\\timbre.exe",
            Winget,
        ),
        (
            "C:\\Program Files\\WinGet\\Packages\\Timbre.Timbre_Microsoft.Winget.Source_8wekyb3d8bbwe\\timbre.exe",
            Winget,
        ),
        ("C:\\Program Files\\WinGet\\Links\\timbre.exe", Winget),
        (
            "C:\\Program Files (x86)\\WinGet\\Packages\\Timbre.Timbre_x\\timbre.exe",
            Winget,
        ),
        ("C:\\tools\\wingetpackages\\timbre.exe", Standalone),
        ("/opt/homebrew/Cellar/timbre/0.1.3/bin/timbre", Homebrew),
        ("/usr/local/Cellar/timbre/0.1.3/bin/timbre", Homebrew),
        (
            "/home/linuxbrew/.linuxbrew/Cellar/timbre/0.1.3/bin/timbre",
            Homebrew,
        ),
        (
            "/home/u/.linuxbrew/Cellar/timbre/0.1.4/bin/timbre",
            Homebrew,
        ),
        (
            "/usr/local/Homebrew/Cellar/timbre/0.1.4/bin/timbre",
            Homebrew,
        ),
        ("/opt/homebrew/Caskroom/timbre/0.1.4/timbre", Homebrew),
        ("/home/a/my-cellar/timbre", Standalone),
        ("/usr/local/bin/timbre", Standalone),
        (
            "C:\\Users\\a\\AppData\\Local\\timbre\\bin\\timbre.exe",
            Standalone,
        ),
    ];
    for (path, expected) in plain {
        assert_eq!(kind(path, None, &[]), expected, "{path}");
    }

    // A Scoop root outside `scoop/`: only the files Scoop writes tell it.
    let with_files = [
        ("D:\\Tools\\apps\\timbre\\current\\timbre.exe", Scoop),
        ("D:\\Tools\\apps\\timbre\\0.1.4\\timbre.exe", Scoop),
        ("D:\\Tools\\apps\\timbre\\beta\\timbre.exe", Standalone),
    ];
    for (path, expected) in with_files {
        assert_eq!(kind(path, None, SCOOP_FILES), expected, "{path}");
    }
    assert_eq!(
        kind(
            "D:\\Tools\\apps\\timbre\\current\\timbre.exe",
            None,
            &["manifest.json"]
        ),
        Standalone
    );

    let brew = "/srv/brew/bin/timbre";
    assert_eq!(kind(brew, Some("/srv/brew"), &[]), Homebrew);
    assert_eq!(kind(brew, Some("/srv/brew/"), &[]), Homebrew);
    assert_eq!(kind(brew, Some("/srv/brewery"), &[]), Standalone);
    assert_eq!(kind(brew, Some(""), &[]), Standalone);
    assert_eq!(kind(brew, Some("srv/brew"), &[]), Standalone);
    assert_eq!(kind(brew, Some("/"), &[]), Standalone);
}

#[test]
fn a_container_or_a_package_manager_never_replaces_its_own_binary() {
    let is_file = |_: &Path| false;
    let in_container = Probe {
        in_container: true,
        homebrew_prefix: None,
        is_file: &is_file,
    };
    assert_eq!(
        InstallKind::classify(Path::new("/usr/local/bin/timbre"), &in_container),
        InstallKind::Docker
    );
    for kind in [
        InstallKind::Docker,
        InstallKind::Scoop,
        InstallKind::Homebrew,
        InstallKind::Winget,
    ] {
        assert!(
            !kind.self_updates(),
            "{kind:?} must never replace its own binary"
        );
    }
    assert!(InstallKind::Standalone.self_updates());
}
