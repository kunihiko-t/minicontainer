#[cfg(unix)]
#[test]
fn non_utf8_argument_prints_usage_and_exits_2() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    use std::process::Command;

    let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .arg(OsString::from_vec(vec![0xff]))
        .output()
        .expect("xtask process starts");

    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8(output.stderr).expect("diagnostic is UTF-8"),
        "xtask argument is not valid UTF-8\n\nusage: cargo xtask <setup|check-host|check>\nusage: cargo xtask compat --minios-rev SHA40 [--multi]\nusage: cargo xtask dist --target TARGET --minictr PATH --kernel PATH [--version VERSION] [--output DIR]\nusage: cargo xtask fuzz --target <bundle|uart|oci> [--seed N] [--iters N] [--max-bytes N] [--input-timeout SECS] [--time-limit SECS] [--corpus DIR] [--output DIR] [--input FILE]\n"
    );
}

#[test]
fn utf8_cli_errors_print_usage_and_exit_2() {
    use std::process::Command;

    for (arguments, diagnostic) in [
        (Vec::<&str>::new(), "missing xtask command"),
        (vec!["run"], "unknown xtask command: run"),
        (
            vec!["compat"],
            "missing required xtask option: --minios-rev",
        ),
        (
            vec!["compat", "--minios-rev", "main"],
            "invalid value for xtask option: --minios-rev",
        ),
        (vec!["check", "extra"], "unexpected xtask argument: extra"),
        (
            vec!["check-host", "extra"],
            "unexpected xtask argument: extra",
        ),
        (vec!["dist"], "missing required xtask option: --target"),
        (vec!["fuzz"], "missing required xtask option: --target"),
        (
            vec!["fuzz", "--target", "qemu"],
            "invalid value for xtask option: --target",
        ),
        (
            vec!["fuzz", "--target", "bundle", "--seed", "seven"],
            "invalid value for xtask option: --seed",
        ),
        (
            vec![
                "dist",
                "--target",
                "t",
                "--minictr",
                "m",
                "--kernel",
                "k",
                "extra",
            ],
            "unexpected xtask argument: extra",
        ),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
            .args(arguments)
            .output()
            .expect("xtask process starts");

        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        assert_eq!(
            String::from_utf8(output.stderr).expect("diagnostic is UTF-8"),
            format!(
                "{diagnostic}\n\nusage: cargo xtask <setup|check-host|check>\nusage: cargo xtask compat --minios-rev SHA40 [--multi]\nusage: cargo xtask dist --target TARGET --minictr PATH --kernel PATH [--version VERSION] [--output DIR]\nusage: cargo xtask fuzz --target <bundle|uart|oci> [--seed N] [--iters N] [--max-bytes N] [--input-timeout SECS] [--time-limit SECS] [--corpus DIR] [--output DIR] [--input FILE]\n"
            )
        );
    }
}

#[cfg(unix)]
#[test]
fn operational_failure_prints_the_diagnostic_to_stderr_and_exits_1() {
    use std::{
        fs,
        os::unix::fs::PermissionsExt,
        process::{self, Command},
        sync::atomic::{AtomicU64, Ordering},
    };

    static NEXT_FIXTURE_ID: AtomicU64 = AtomicU64::new(0);

    let id = NEXT_FIXTURE_ID.fetch_add(1, Ordering::Relaxed);
    let fixture =
        std::env::temp_dir().join(format!("minicontainer-xtask-cli-{}-{id}", process::id()));
    fs::create_dir_all(&fixture).expect("must create executable fixture directory");
    let cargo = fixture.join("cargo");
    fs::write(
        &cargo,
        "#!/bin/sh\nprintf 'fixture cargo failure\\n' >&2\nexit 7\n",
    )
    .expect("must write fake Cargo executable");
    let mut permissions = fs::metadata(&cargo)
        .expect("must inspect fake Cargo executable")
        .permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&cargo, permissions).expect("must make fake Cargo executable runnable");

    let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .arg("check")
        .env("PATH", &fixture)
        .output()
        .expect("xtask process starts");
    fs::remove_dir_all(&fixture).expect("must remove executable fixture directory");

    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8(output.stdout).expect("progress output is UTF-8");
    assert!(stdout.contains("[1/20] cargo fmt --all -- --check"));
    assert!(stdout.contains("phase 1/20 failed (elapsed:"));
    assert!(stdout.contains("summary: FAILED at phase 1/20; 0 passed, 1 failed"));
    assert_eq!(
        String::from_utf8(output.stderr).expect("diagnostic is UTF-8"),
        "cargo fmt --all -- --check failed with status 7\n\
         stderr:\n\
         fixture cargo failure\n"
    );
}

// Catches `setup` and `check-host` exiting 0 without doing their work: with
// nothing on PATH, setup must name the missing rustc and its fix, and the
// gate must stop at its first Cargo phase saying Cargo is not installed.
#[cfg(unix)]
#[test]
fn commands_without_their_tools_on_path_name_what_is_missing_and_exit_1() {
    use std::{
        fs,
        process::{self, Command},
    };

    let empty =
        std::env::temp_dir().join(format!("minicontainer-xtask-empty-path-{}", process::id()));
    fs::create_dir_all(&empty).expect("must create an empty PATH directory");
    let run = |command: &str| {
        Command::new(env!("CARGO_BIN_EXE_xtask"))
            .arg(command)
            .env("PATH", &empty)
            .output()
            .expect("xtask process starts")
    };
    let setup = run("setup");
    let check_host = run("check-host");
    fs::remove_dir_all(&empty).expect("must remove the empty PATH directory");

    assert_eq!(setup.status.code(), Some(1));
    assert!(setup.stdout.is_empty());
    assert_eq!(
        String::from_utf8(setup.stderr).expect("diagnostic is UTF-8"),
        "rustc is not installed. Correct it with: rustup toolchain install 1.98.0\n"
    );

    assert_eq!(check_host.status.code(), Some(1));
    let stdout = String::from_utf8(check_host.stdout).expect("progress output is UTF-8");
    assert!(stdout.starts_with("[1/19] cargo fmt --all -- --check\n"));
    assert!(stdout.contains("summary: FAILED at phase 1/19; 0 passed, 1 failed"));
    assert_eq!(
        String::from_utf8(check_host.stderr).expect("diagnostic is UTF-8"),
        "could not start cargo fmt --all -- --check: cargo is not installed\n"
    );
}
