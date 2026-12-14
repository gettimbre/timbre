use super::{rewrite_pins, write_atomic};
use crate::failures::PINS_FAILED;

const OLD_A: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const OLD_B: &str = "2222222222222222222222222222222222222222222222222222222222222222";
const NEW: &str = "abcdefabcdefabcdefabcdefabcdefabcdefabcdefabcdefabcdefabcdef0123";

fn pins(list: &[(&str, &str)]) -> Vec<(String, String)> {
    list.iter()
        .map(|(id, pin)| ((*id).to_owned(), (*pin).to_owned()))
        .collect()
}

#[test]
fn only_the_pin_characters_change_and_every_other_byte_stays() {
    let text = format!(
        "# my server\r\n[server]\r\ndata_dir = \"data\"  # keep\r\n\r\n\
         [providers.plugins.alpha]\r\nbinary = \"C:/t/provider-alpha.exe\"\r\n\
         sha256   =  \"{OLD_A}\" # pinned by the installer\r\n\
         [providers.plugins.\"beta\"]\r\nbinary = \"C:/t/provider-beta.exe\"\r\nsha256 = '{OLD_B}'\r\n"
    );
    let out = rewrite_pins(&text, &pins(&[("alpha", NEW), ("beta", NEW)])).expect("rewrites");
    assert_eq!(out, text.replace(OLD_A, NEW).replace(OLD_B, NEW));

    let out = rewrite_pins(&text, &pins(&[("beta", NEW)])).expect("rewrites one");
    assert_eq!(out, text.replace(OLD_B, NEW));
}

#[test]
fn a_pin_that_is_not_hex_cannot_reach_the_file() {
    let text = format!("[providers.plugins.alpha]\nbinary = \"a\"\nsha256 = \"{OLD_A}\"\n");
    for injected in [
        "\"\n[server]\nlisten = [\"0.0.0.0:80\"]\n#",
        "ABCDEFABCDEFABCDEFABCDEFABCDEFABCDEFABCDEFABCDEFABCDEFABCDEF0123",
        &NEW[1..],
    ] {
        let error = rewrite_pins(&text, &pins(&[("alpha", injected)])).expect_err("refused");
        assert_eq!(error.code(), PINS_FAILED);
    }
}

#[test]
fn a_file_the_line_editor_would_misread_is_refused() {
    // A look-alike `sha256` line inside a multi-line string.
    let multi = format!(
        "[providers.plugins.alpha]\nbinary = \"a\"\nnote = \"\"\"\nsha256 = \"{OLD_B}\"\n\"\"\"\nsha256 = \"{OLD_A}\"\n"
    );
    // The pin as an inline table the line editor does not see at all.
    let inline =
        format!("[providers.plugins]\nalpha = {{ binary = \"a\", sha256 = \"{OLD_A}\" }}\n");
    // A plugin the file does not configure.
    let missing = "[providers.plugins.other]\nbinary = \"a\"\n".to_owned();
    for text in [multi, inline, missing] {
        let error = rewrite_pins(&text, &pins(&[("alpha", NEW)])).expect_err("refused");
        assert_eq!(error.code(), PINS_FAILED, "{text}");
    }
}

#[test]
fn the_atomic_write_replaces_the_file_and_leaves_no_temporary() {
    let dir = std::env::temp_dir().join(format!("timbre-release-pins-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    let path = dir.join("timbre.toml");
    std::fs::write(&path, b"old").expect("write");
    write_atomic(&path, b"new").expect("written");
    assert_eq!(std::fs::read(&path).expect("read"), b"new");
    let names: Vec<_> = std::fs::read_dir(&dir)
        .expect("list")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name())
        .collect();
    assert_eq!(names, [std::ffi::OsString::from("timbre.toml")]);
    #[cfg(unix)]
    {
        let link = dir.join("link.toml");
        std::os::unix::fs::symlink(&path, &link).expect("symlink");
        let error = write_atomic(&link, b"x").expect_err("a symlink is refused");
        assert_eq!(error.code(), PINS_FAILED);
        assert_eq!(std::fs::read(&path).expect("read"), b"new");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
