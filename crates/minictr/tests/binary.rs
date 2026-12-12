//! build済みの`minictr` binaryを起動し、`main`が引数を`real_main`へ渡して
//! その終了codeでprocessを終えることを確かめる。

use std::process::{Command, Output};

fn minictr(argument: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_minictr"))
        .arg(argument)
        .output()
        .unwrap()
}

// Catches `main` not running the CLI: `--version` must print the package
// version and exit 0.
#[test]
fn the_binary_prints_its_version() {
    let output = minictr("--version");

    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!("minictr {}\n", env!("CARGO_PKG_VERSION"))
    );
}

// Catches `main` dropping real_main's exit code: an unknown command is a
// usage error, so the process must name it on stderr and exit with
// `USAGE_EXIT` (2).
#[test]
fn the_binary_exits_with_the_usage_error_code() {
    let output = minictr("no-such-command");

    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).starts_with("minictr: "));
}
