//! `minictr run`の実QEMU end-to-end検証。
//!
//! pin留めしたminiOS source revisionからguest kernelをbuildし、決定的なhello
//! MiniBundleを一時storeへimportして`hello` tagを作り、`minictr run`の標準出力、
//! 標準エラー出力、終了code、QEMU回収、一時directory cleanupを確認する。
//!
//! timeout、malformed-frame、出力上限の経路では、非0終了と一時領域の非残留
//! に加え、失敗時にguest出力を転送しないことも検査する。malformed-frame経路
//! はminiOSを経由せず、不正control headerをUARTへ直接書く最小supervisor
//! kernelをQEMU `-kernel` で起動し、`SessionError::Protocol` になることを
//! 検査する (guestはcontrol headerを直接書けないため)。出力上限経路は1 MiB
//! を超える連打guestをminiOS経由で走らせ、`SessionError::GuestOutputTooLarge`
//! になることを検査する。割り込み経路は回転中のguestへSIGINTを`minictr`の
//! group宛に送り、125終了とQEMU・一時領域の非残留を検査する。SIGTERM経路は
//! `minictr`のPIDだけへ送り、別groupのQEMUへhost転送が届くことと同じ後始末
//! を検査する。
//!
//! 実kernelのwire契約 (pin `9be99255a59d58d19db25b835af0e28a8d2a4036` の
//! `run_boot_payload`、`console::enter_control_mode`、`user::run` から確認):
//! Ready frameの後にcontrol modeへ入り、以降のUARTはcontrol frameだけになる。
//! `write`はStdout/Stderr frame、`exit`はExit frame (u32 LE) として届く。Exit
//! の後、kernelはresource回収を検証し、成功すれば`println!`がDiagnostic frame
//! (`MiniOS payload: ok code=N`) になってhostへ届いてからshutdownする。回収
//! 失敗やfatal trapでは`emergency_print`がGuestError frameになる。guestは
//! control headerを直接書けないため、不正headerのprotocol破損はguest経由で
//! 再現できず、malformed fixtureのsupervisor kernelが直接書いた不正headerで
//! frame層の失敗を検査する。

use std::{
    ffi::{OsStr, OsString},
    fmt, io,
    path::{Path, PathBuf},
    process::ExitStatus,
    process::{Child, Command},
    thread,
    time::{Duration, Instant},
};

use crate::tools;

/// E2Eがbuildして起動するminiOS sourceの公開URL。
pub const MINIOS_REPO_URL: &str = "https://github.com/kunihiko-t/minios.git";
/// E2EがbuildするminiOS kernelのpin留めrevision (copy_to_user一本化のmerge commit)。
pub const MINIOS_KERNEL_REV: &str = "307613cc0a07368930ce85b871b73c071182f3ba";
/// E2E kernelが実装するGuest ABI tag。変更時は別承認のABI更新が必要である。
pub const MINIOS_ABI_TAG: &str = "minios-abi-v0.2.0";
/// E2Eが解決するimage tag。
pub const E2E_IMAGE: &str = "hello";
/// hello guestが報告する終了code。
pub const E2E_EXIT_CODE: i32 = 42;
/// hello guestの標準出力。
pub const E2E_STDOUT: &[u8] = b"hello stdout\n";
/// hello guestの標準エラー出力。
pub const E2E_STDERR: &[u8] = b"hello stderr\n";
/// 同梱guest例のrelease ELF。GuestExampleBuild位相の成果物でroot基準。
const GUEST_HELLO_ELF: &str = "target/guest-hello/riscv64gc-unknown-none-elf/release/guest-hello";
/// 同梱guest例の標準出力。
const GUEST_HELLO_STDOUT: &[u8] = b"hello from guest\n";
/// 同梱guest例の標準エラー出力。
const GUEST_HELLO_STDERR: &[u8] = b"guest stderr\n";
/// stdin echoの同梱guest例のrelease ELF。GuestEchoBuild位相の成果物。
const GUEST_ECHO_ELF: &str = "target/guest-echo/riscv64gc-unknown-none-elf/release/guest-echo";
/// echo guestを登録するE2Eのimage tag。
const E2E_ECHO_IMAGE: &str = "echo";

const RISCV_TARGET: &str = "riscv64gc-unknown-none-elf";
const KERNEL_BUILD_TIMEOUT: Duration = Duration::from_secs(600);
const QEMU_RUN_TIMEOUT: Duration = Duration::from_secs(180);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
const CHECKOUT_TIMEOUT: Duration = Duration::from_secs(120);
const HAPPY_PATH_TIMEOUT_MS: &str = "30000";
/// output-cap経路は1 MiB超を実UART速度 (~77 KiB/s) で流すため、happy path
/// より長い期限が要る。
const OUTPUT_CAP_TIMEOUT_MS: &str = "90000";
const SPIN_TIMEOUT_MS: &str = "800";
const POLL_INTERVAL: Duration = Duration::from_millis(50);
/// 割り込み経路でQEMU出現を待つ上限。`minictr`自体の30秒期限より短くし、
/// signal前に自己timeoutで終わる空振りを防ぐ。
const INTERRUPT_BOOT_TIMEOUT: Duration = Duration::from_secs(20);
/// QEMU出現後にguestを回してからSIGINTを送るまでの待ち時間。
const INTERRUPT_SETTLE: Duration = Duration::from_secs(2);
/// SIGINT後の`minictr`終了を待つ上限。
const INTERRUPT_EXIT_TIMEOUT: Duration = Duration::from_secs(30);
/// stress節の反復回数。全scenario合計26回、E2E全体に数十秒を足す量に抑える。
const STRESS_RUN_ITERS: usize = 5;
const STRESS_TIMEOUT_ITERS: usize = 5;
const STRESS_SIGNAL_ITERS: usize = 3;
const STRESS_DETACH_ITERS: usize = 3;
const STRESS_DETACH_EXIT_ITERS: usize = 5;
const STRESS_CRASH_ITERS: usize = 2;
/// stress節で回転するguestのimage tag。`hello`は正常終了するguestへ使う。
const E2E_SPIN_IMAGE: &str = "spin";

/// 実QEMU E2Eが失敗した理由。
#[derive(Debug)]
pub enum E2EError {
    /// 前提program (QEMU、Git) が使えない。
    Tool(crate::tools::ToolError),
    /// 外部commandの起動または実行が失敗した。
    Command { command: String, message: String },
    /// 外部commandが非0終了した。
    CommandFailed {
        command: String,
        status: Option<i32>,
        stdout: String,
        stderr: String,
    },
    /// miniOS checkoutのHEADが選択したrevisionと異なる。
    UnexpectedKernelRev { expected: String, actual: String },
    /// miniOS checkoutに未commitの変更がある。
    DirtyCheckout { directory: PathBuf, status: String },
    /// `minictr` binaryがworkspace build成果物に存在しない。
    MissingMinictr(PathBuf),
    /// 同梱guest例のELFがguest build成果物に存在しない。
    MissingGuestElf(PathBuf),
    /// guestの実行結果が期待と異なる。
    UnexpectedRun {
        case: &'static str,
        expected: String,
        actual: String,
    },
    /// run後に一時payload directoryが残留した。
    PayloadLeftover(Vec<PathBuf>),
    /// run後にQEMU processが残留した。
    QemuLeftover(Vec<u32>),
    /// stress節の一iterationが失敗した。scenarioとiteration番号を残す。
    StressIteration {
        /// 失敗したscenario名。
        scenario: &'static str,
        /// 失敗したiteration番号(0始まり)。
        iteration: usize,
        /// 内側の失敗。
        source: Box<E2EError>,
    },
    /// 一時storeの準備または後始末が失敗した。
    Store(String),
    /// 制限時間内に操作が終わらなかった。
    TimedOut { command: String },
    /// outputの書き出しが失敗した。
    Output(io::Error),
}

impl fmt::Display for E2EError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tool(error) => error.fmt(formatter),
            Self::Command { command, message } => {
                write!(formatter, "could not run {command}: {message}")
            }
            Self::CommandFailed {
                command,
                status,
                stdout,
                stderr,
            } => {
                write!(
                    formatter,
                    "{command} failed with status {}",
                    status
                        .map(|value| value.to_string())
                        .unwrap_or_else(|| "unknown".to_owned())
                )?;
                if !stdout.is_empty() {
                    write!(formatter, "\nstdout:\n{}", stdout.trim_end())?;
                }
                if !stderr.is_empty() {
                    write!(formatter, "\nstderr:\n{}", stderr.trim_end())?;
                }
                Ok(())
            }
            Self::UnexpectedKernelRev { expected, actual } => write!(
                formatter,
                "miniOS checkout revision {actual} does not match the selected E2E revision {expected}"
            ),
            Self::DirtyCheckout { directory, status } => write!(
                formatter,
                "miniOS checkout at {} is not clean; refusing to build from a dirty tree:\n{}",
                directory.display(),
                status.trim_end()
            ),
            Self::MissingMinictr(path) => write!(
                formatter,
                "minictr binary is missing at {}; run the workspace build phase first",
                path.display()
            ),
            Self::MissingGuestElf(path) => write!(
                formatter,
                "guest example ELF is missing at {}; run the guest example build phase first",
                path.display()
            ),
            Self::UnexpectedRun {
                case,
                expected,
                actual,
            } => write!(
                formatter,
                "E2E case {case} diverged: expected {expected}, got {actual}"
            ),
            Self::PayloadLeftover(paths) => {
                write!(formatter, "temporary payload directories remain: ")?;
                for (index, path) in paths.iter().enumerate() {
                    if index > 0 {
                        write!(formatter, ", ")?;
                    }
                    write!(formatter, "{}", path.display())?;
                }
                Ok(())
            }
            Self::QemuLeftover(pids) => {
                write!(formatter, "QEMU processes remain after the run: ")?;
                for (index, pid) in pids.iter().enumerate() {
                    if index > 0 {
                        write!(formatter, ", ")?;
                    }
                    write!(formatter, "{pid}")?;
                }
                Ok(())
            }
            Self::StressIteration {
                scenario,
                iteration,
                source,
            } => write!(
                formatter,
                "stress {scenario} iteration {iteration} failed: {source}"
            ),
            Self::Store(message) => write!(formatter, "E2E store failure: {message}"),
            Self::TimedOut { command } => {
                write!(formatter, "{command} did not finish within the E2E limit")
            }
            Self::Output(error) => write!(formatter, "could not write E2E transcript: {error}"),
        }
    }
}

impl std::error::Error for E2EError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Tool(error) => Some(error),
            Self::StressIteration { source, .. } => Some(source.as_ref()),
            Self::Output(error) => Some(error),
            _ => None,
        }
    }
}

/// release gateの最終phaseとして実QEMU E2Eを実行し、transcriptを返す。
pub fn run_e2e(workspace: &Path) -> Result<String, E2EError> {
    run_revision_e2e(workspace, MINIOS_KERNEL_REV, false)
}

/// リリースpinを変更せず、選択したrevisionで同じE2E契約を検証する。
pub(crate) fn run_compat(workspace: &Path, revision: &str) -> Result<String, E2EError> {
    run_revision_e2e(workspace, revision, true)
}

/// multi-task fault分離を実装したMiniOS #88の統合commit。
pub const MINIOS_MULTI_MIN_REV: &str = "805e6cc1c44da516d6a8b66028aa328893341a21";

/// 既存E2Eの成功後、公開CLI経由でmulti-task fault分離を検証する。
pub(crate) fn run_compat_multi(workspace: &Path, revision: &str) -> Result<String, E2EError> {
    let mut preparation = String::new();
    let checkout = match std::env::var_os("MINICTR_E2E_MINIOS_DIR") {
        Some(path) => {
            let directory = PathBuf::from(path);
            if !directory.is_absolute() {
                return Err(E2EError::Store(
                    "MINICTR_E2E_MINIOS_DIRは絶対pathで指定してください".into(),
                ));
            }
            directory
        }
        None => {
            let directory = workspace
                .join("target/compat")
                .join(revision)
                .join("minios");
            prepare_checkout(
                &directory,
                &mut |line| {
                    preparation.push_str(line);
                    preparation.push('\n');
                },
                MINIOS_REPO_URL,
                revision,
            )?;
            directory
        }
    };
    verify_checkout_rev(&checkout, revision)?;
    verify_clean_checkout(&checkout)?;
    verify_multi_ancestor(&checkout, revision, MINIOS_MULTI_MIN_REV)?;
    let mut transcript = preparation;
    transcript.push_str(&run_compat(workspace, revision)?);
    let kernel = ensure_kernel(workspace, revision, true, &mut |_| {})?;
    verify_checkout_rev(&checkout, revision)?;
    verify_clean_checkout(&checkout)?;
    let target = workspace
        .join("target/compat")
        .join(revision)
        .join("multi-guest-target");
    run_checked(
        "cargo",
        &multi_guest_build_args(&target),
        Some(&checkout),
        &[],
        KERNEL_BUILD_TIMEOUT,
    )?;
    verify_clean_checkout(&checkout)?;
    let guest_root = target.join(RISCV_TARGET).join("debug");
    let fault = guest_root.join("minios-guest-proc-fault");
    let survivor = guest_root.join("minios-guest-sched-b");
    let minictr = workspace.join("target/debug/minictr");
    for (cpus, extra) in multi_cpu_variants() {
        let normal = run_multi_build_path(
            &minictr,
            &kernel,
            &[
                ("first", survivor.as_path(), vec![]),
                ("second", survivor.as_path(), vec![]),
            ],
            &extra,
        )?;
        check_multi_normal_result(normal.status, &normal.stdout, &normal.stderr)?;
        transcript.push_str(&format!("e2e: multi-task normal成功 (cpus={cpus}, pid0=7, pid1=7, b1/b2/b3各2回, minictr pid={}, qemu before={:?} after={:?}, elapsed={:.1}s)\n", normal.minictr_pid, normal.qemu_before, normal.qemu_after, normal.elapsed.as_secs_f64()));
        for mode in ["illegal", "store"] {
            let report = run_multi_fault_path(&minictr, &kernel, &fault, &survivor, mode, &extra)?;
            transcript.push_str(&format!("e2e: multi-task {mode}分離成功 (cpus={cpus}, pid0=70, pid1=7, b3到達, minictr pid={}, qemu before={:?} after={:?}, elapsed={:.1}s)\n", report.minictr_pid, report.qemu_before, report.qemu_after, report.elapsed.as_secs_f64()));
        }
    }
    Ok(transcript)
}

/// multi-taskの各caseを走らせるvCPU数と、`minictr run`へ足すoption。
/// 既定の1 vCPUに加えて`--cpus 2`でも走らせる。MiniOSが二つ目のhartでも
/// processを実行する版では、どちらのhartもtaskを実行しうる。
fn multi_cpu_variants() -> [(u32, Vec<OsString>); 2] {
    [
        (1, Vec::new()),
        (2, vec![OsString::from("--cpus"), OsString::from("2")]),
    ]
}

fn verify_multi_ancestor(checkout: &Path, revision: &str, required: &str) -> Result<(), E2EError> {
    run_checked(
        "git",
        &[
            OsString::from("-C"),
            checkout.as_os_str().to_owned(),
            OsString::from("merge-base"),
            OsString::from("--is-ancestor"),
            OsString::from(required),
            OsString::from(revision),
        ],
        None,
        &[],
        COMMAND_TIMEOUT,
    )
    .map_err(|error| {
        E2EError::Store(format!(
            "multi-task E2EにはMiniOS #88 ({required})の子孫revisionが必要です: {error}"
        ))
    })?;
    Ok(())
}

fn multi_guest_build_args(target: &Path) -> Vec<OsString> {
    let mut args: Vec<OsString> = [
        "build",
        "-p",
        "minios-guest",
        "--bin",
        "minios-guest-proc-fault",
        "--bin",
        "minios-guest-sched-b",
        "--target",
        RISCV_TARGET,
        "--locked",
        "--target-dir",
    ]
    .into_iter()
    .map(OsString::from)
    .collect();
    args.push(target.as_os_str().to_owned());
    args
}

fn read_guest_fixture(path: &Path) -> Result<Vec<u8>, E2EError> {
    std::fs::read(path).map_err(|_| E2EError::MissingGuestElf(path.to_owned()))
}

/// 公開build-multi/exportで登録と決定的なbundle bytesを確認して起動する。
/// `extra`は`minictr run`へ渡すrun optionで、空なら既定の資源で起動する。
fn run_multi_build_path(
    minictr: &Path,
    kernel: &Path,
    images: &[(&str, &Path, Vec<&str>)],
    extra: &[OsString],
) -> Result<CaseReport, E2EError> {
    let elfs = images
        .iter()
        .map(|(_, path, _)| read_guest_fixture(path))
        .collect::<Result<Vec<_>, _>>()?;
    let specs = images
        .iter()
        .zip(&elfs)
        .map(|((name, _, args), elf)| minicontainer_bundle::ImageSpec { name, args, elf })
        .collect::<Vec<_>>();
    let expected = minicontainer_bundle::build_multi(&specs)
        .map_err(|error| E2EError::Store(error.to_string()))?;
    let scratch = TempDir::create("minictr-e2e-multi-")?;
    let bundle = scratch.path().join("multi.mcb");
    let store = TempStore::empty();
    let stdout = run_checked(
        minictr,
        &minictr_multi_build_args(&store.path, images),
        None,
        &[],
        COMMAND_TIMEOUT,
    )?;
    parse_build_output(&stdout, E2E_IMAGE)?;
    run_checked(
        minictr,
        &minictr_image_args(
            &store.path,
            "export",
            &[
                OsString::from(E2E_IMAGE),
                OsString::from("--output"),
                bundle.as_os_str().to_owned(),
            ],
        ),
        None,
        &[],
        COMMAND_TIMEOUT,
    )?;
    let actual = std::fs::read(&bundle).map_err(|error| E2EError::Store(error.to_string()))?;
    if actual != expected {
        return Err(E2EError::UnexpectedRun {
            case: "multi-task build/export bytes",
            expected: format!("build_multiの{} bytesと完全一致", expected.len()),
            actual: format!("exportの{} bytesが不一致", actual.len()),
        });
    }
    let report = run_case_in_store(minictr, store, kernel, HAPPY_PATH_TIMEOUT_MS, extra)?;
    let scratch_path = scratch.path().to_owned();
    drop(scratch);
    if scratch_path.exists() {
        return Err(E2EError::Store(format!(
            "multi-task fixture directoryが残留しました: {}",
            scratch_path.display()
        )));
    }
    Ok(report)
}

fn minictr_multi_build_args(store: &Path, images: &[(&str, &Path, Vec<&str>)]) -> Vec<OsString> {
    let mut extra = vec![OsString::from(E2E_IMAGE)];
    for (name, elf, args) in images {
        extra.extend([
            OsString::from("--image"),
            OsString::from(name),
            elf.as_os_str().to_owned(),
        ]);
        for arg in args {
            extra.extend([OsString::from("--arg"), OsString::from(arg)]);
        }
    }
    minictr_image_args(store, "build-multi", &extra)
}

fn run_multi_fault_path(
    minictr: &Path,
    kernel: &Path,
    fault: &Path,
    survivor: &Path,
    mode: &str,
    extra: &[OsString],
) -> Result<CaseReport, E2EError> {
    let report = run_multi_build_path(
        minictr,
        kernel,
        &[("fault", fault, vec![mode]), ("survivor", survivor, vec![])],
        extra,
    )?;
    check_multi_fault_result(report.status, &report.stdout, &report.stderr)?;
    Ok(report)
}

/// 到着順は任意だが、期待したPID結果を過不足なく要求する。
fn process_result_lines_match(stderr: &[u8], expected: &[u8]) -> bool {
    let mut actual = stderr
        .split_inclusive(|byte| *byte == b'\n')
        .collect::<Vec<_>>();
    let mut expected = expected
        .split_inclusive(|byte| *byte == b'\n')
        .collect::<Vec<_>>();
    actual.sort_unstable();
    expected.sort_unstable();
    actual == expected
}

/// PIDなしのUART streamが二つのb1→b2→b3の合流であることを確認する。
fn check_multi_normal_result(
    status: Option<i32>,
    stdout: &[u8],
    stderr: &[u8],
) -> Result<(), E2EError> {
    let mut counts = [0; 3];
    let mut valid = stdout.ends_with(b"\n");
    for line in stdout.split_inclusive(|byte| *byte == b'\n') {
        let index = match line {
            b"b1\n" => 0,
            b"b2\n" => 1,
            b"b3\n" => 2,
            _ => {
                valid = false;
                break;
            }
        };
        counts[index] += 1;
        if counts[index] > 2 || (index > 0 && counts[index] > counts[index - 1]) {
            valid = false;
        }
    }
    let expected_stderr = b"minictr: process pid=0 code=7\nminictr: process pid=1 code=7\n";
    if status != Some(7)
        || !valid
        || counts != [2, 2, 2]
        || !process_result_lines_match(stderr, expected_stderr)
    {
        return Err(E2EError::UnexpectedRun {
            case: "multi-task normal",
            expected: "exit 7、順序を保つb1/b2/b3各2回、pid0=7とpid1=7の結果行".into(),
            actual: format!(
                "status {status:?}, stdout {:?}, stderr {:?}",
                String::from_utf8_lossy(stdout),
                String::from_utf8_lossy(stderr)
            ),
        });
    }
    Ok(())
}

fn check_multi_fault_result(
    status: Option<i32>,
    stdout: &[u8],
    stderr: &[u8],
) -> Result<(), E2EError> {
    let expected_stderr = b"minictr: process pid=0 code=70\nminictr: process pid=1 code=7\n";
    if status != Some(70)
        || stdout != b"b1\nb2\nb3\n"
        || !process_result_lines_match(stderr, expected_stderr)
    {
        return Err(E2EError::UnexpectedRun {
            case: "multi-task fault分離",
            expected: "exit 70、b1/b2/b3、pid0=70とpid1=7の結果行".into(),
            actual: format!(
                "status {status:?}, stdout {:?}, stderr {:?}",
                String::from_utf8_lossy(stdout),
                String::from_utf8_lossy(stderr)
            ),
        });
    }
    Ok(())
}

fn run_revision_e2e(
    workspace: &Path,
    revision: &str,
    compatibility: bool,
) -> Result<String, E2EError> {
    let mut transcript = String::new();
    let mut log = |line: &str| {
        transcript.push_str(line);
        transcript.push('\n');
    };

    log("e2e: checking QEMU and Git availability");
    let qemu_version =
        tools::require_program("qemu-system-riscv64", &["--version"]).map_err(E2EError::Tool)?;
    let qemu_version = tools::parse_qemu_version(&qemu_version).map_err(E2EError::Tool)?;
    let git_version = tools::require_program("git", &["--version"]).map_err(E2EError::Tool)?;
    tools::parse_git_version(&git_version).map_err(E2EError::Tool)?;
    log(&format!(
        "e2e: QEMU {qemu_version}; {}",
        git_version.lines().next().unwrap_or("git version unknown")
    ));

    log(&format!("e2e: ensuring miniOS revision {revision}"));
    let kernel = ensure_kernel(workspace, revision, compatibility, &mut log)?;
    log(&format!(
        "e2e: kernel ready at {} (rev {revision}, abi {MINIOS_ABI_TAG})",
        kernel.display()
    ));

    let minictr = workspace.join("target/debug/minictr");
    if !minictr.is_file() {
        return Err(E2EError::MissingMinictr(minictr));
    }

    log("e2e: happy path (`minictr run hello` returns stdout, stderr, exit 42)");
    let happy = run_happy_path(&minictr, &kernel, workspace)?;
    log(&format!(
        "e2e: happy path passed (minictr pid={}, qemu before={:?} after={:?}, elapsed={:.1}s)",
        happy.minictr_pid,
        happy.qemu_before,
        happy.qemu_after,
        happy.elapsed.as_secs_f64()
    ));

    log("e2e: timeout path (a spinning guest exits 125 without leftovers)");
    let timeout = run_timeout_path(&minictr, &kernel)?;
    log(&format!(
        "e2e: timeout path passed (minictr pid={}, qemu before={:?} after={:?}, elapsed={:.1}s)",
        timeout.minictr_pid,
        timeout.qemu_before,
        timeout.qemu_after,
        timeout.elapsed.as_secs_f64()
    ));

    log(
        "e2e: malformed-frame path (a raw kernel writes a bad header, exits 125 without leftovers)",
    );
    let malformed = run_malformed_frame_path(&minictr)?;
    log(&format!(
        "e2e: malformed-frame path passed (minictr pid={}, qemu before={:?} after={:?}, elapsed={:.1}s)",
        malformed.minictr_pid,
        malformed.qemu_before,
        malformed.qemu_after,
        malformed.elapsed.as_secs_f64()
    ));

    log("e2e: output-cap path (a chatty guest exceeds 1 MiB, exits 125 without leftovers)");
    let capped = run_output_cap_path(&minictr, &kernel)?;
    log(&format!(
        "e2e: output-cap path passed (minictr pid={}, qemu before={:?} after={:?}, elapsed={:.1}s)",
        capped.minictr_pid,
        capped.qemu_before,
        capped.qemu_after,
        capped.elapsed.as_secs_f64()
    ));

    log("e2e: resources path (`--memory 256 --cpus 2` keeps stdout, stderr, exit 42)");
    let resourced = run_resources_path(&minictr, &kernel)?;
    log(&format!(
        "e2e: resources path passed (minictr pid={}, qemu before={:?} after={:?}, elapsed={:.1}s)",
        resourced.minictr_pid,
        resourced.qemu_before,
        resourced.qemu_after,
        resourced.elapsed.as_secs_f64()
    ));

    log("e2e: interrupt path (SIGINT to a running group exits 125 without leftovers)");
    let interrupted = run_interrupt_path(&minictr, &kernel)?;
    log(&format!(
        "e2e: interrupt path passed (minictr pid={}, qemu before={:?} after={:?}, elapsed={:.1}s)",
        interrupted.minictr_pid,
        interrupted.qemu_before,
        interrupted.qemu_after,
        interrupted.elapsed.as_secs_f64()
    ));

    log("e2e: sigterm path (SIGTERM to the minictr pid exits 125 without leftovers)");
    let terminated = run_sigterm_path(&minictr, &kernel)?;
    log(&format!(
        "e2e: sigterm path passed (minictr pid={}, qemu before={:?} after={:?}, elapsed={:.1}s)",
        terminated.minictr_pid,
        terminated.qemu_before,
        terminated.qemu_after,
        terminated.elapsed.as_secs_f64()
    ));

    log("e2e: crash path (a SIGKILLed minictr leaves its instance; ps reports stale)");
    let crashed = run_orphan_path(&minictr, &kernel)?;
    log(&format!(
        "e2e: crash path passed (minictr pid={}, qemu before={:?} after={:?}, elapsed={:.1}s)",
        crashed.minictr_pid,
        crashed.qemu_before,
        crashed.qemu_after,
        crashed.elapsed.as_secs_f64()
    ));

    log("e2e: detached path (run -d prints an id, stop collects it)");
    let detached = run_detached_path(&minictr, &kernel)?;
    log(&format!(
        "e2e: detached path passed (minictr pid={}, qemu before={:?} after={:?}, elapsed={:.1}s)",
        detached.minictr_pid,
        detached.qemu_before,
        detached.qemu_after,
        detached.elapsed.as_secs_f64()
    ));

    log(
        "e2e: detached exit path (a detached guest that exits leaves a stale row; stop collects it)",
    );
    let detached_exit = run_detached_exit_path(&minictr, &kernel, workspace)?;
    log(&format!(
        "e2e: detached exit path passed (minictr pid={}, qemu before={:?} after={:?}, elapsed={:.1}s)",
        detached_exit.minictr_pid,
        detached_exit.qemu_before,
        detached_exit.qemu_after,
        detached_exit.elapsed.as_secs_f64()
    ));

    log(
        "e2e: multi detached exit path (a detached manifest v2 run leaves a stale row; stop collects it)",
    );
    let multi_detached = run_multi_detached_exit_path(&minictr, &kernel)?;
    log(&format!(
        "e2e: multi detached exit path passed (minictr pid={}, qemu before={:?} after={:?}, elapsed={:.1}s)",
        multi_detached.minictr_pid,
        multi_detached.qemu_before,
        multi_detached.qemu_after,
        multi_detached.elapsed.as_secs_f64()
    ));

    log("e2e: stdin echo path (piped bytes echo back, EOF exits 42)");
    let echoed = run_stdin_echo_path(&minictr, &kernel, workspace)?;
    log(&format!(
        "e2e: stdin echo path passed (minictr pid={}, qemu before={:?} after={:?}, elapsed={:.1}s)",
        echoed.minictr_pid,
        echoed.qemu_before,
        echoed.qemu_after,
        echoed.elapsed.as_secs_f64()
    ));

    run_supervised_startup_failures(&minictr)?;
    run_supervised_multi(&minictr, &kernel)?;
    log("e2e: manifest v2の監視起動・status --waitの終了code 42とPID別結果・2 task分の保存log成功");
    run_supervised_cli(&minictr, &kernel, workspace)?;
    log(
        "e2e: 監視CLIの再接続・保存logの表示・記録の一覧と削除・短命guest・timeout・記録IDでのstop・signal・監視役喪失と手動回収成功",
    );
    run_recorded_foundation(&minictr, &kernel)?;
    log("e2e: 監視記録の正常終了・timeout・stop競合、再読取とcleanup成功");

    log("e2e: cli surface pass (QEMUを要しない公開commandを実storeへ実行)");
    run_cli_surface(&minictr, workspace)?;
    log("e2e: cli surface passed");

    log("e2e: stress section (bounded loops over a shared store)");
    let stress = run_stress(&minictr, &kernel, workspace)?;
    log(&format!("e2e: stress passed ({stress})"));

    Ok(transcript)
}

/// 内部監視APIを実QEMUで試す。公開CLI/detached/state v1は変更しない。
/// READYを送らない実QEMU kernelで、親の起動中断が監視役へ伝わることを検査する。
fn run_supervised_startup_failures(minictr: &Path) -> Result<(), E2EError> {
    use minicontainer_runtime::{InstanceDir, RecordedExit, RecordedObservation, RunRecords};
    let problem = |message: String| E2EError::Store(format!("supervised startup: {message}"));
    for interrupted in [false, true] {
        let before = qemu_pids()?;
        let payloads = payload_temp_leftovers();
        let store = prepare_store(&hello_elf_bytes())?;
        let root = store.path.clone();
        let kernel = root.join("no-ready-kernel");
        std::fs::write(&kernel, build_elf_at(KERNEL_ENTRY, &[LOOP]))
            .map_err(|e| problem(e.to_string()))?;
        let args = vec![
            OsString::from("start"),
            OsString::from("--store"),
            root.as_os_str().to_owned(),
            OsString::from("--kernel"),
            kernel.as_os_str().to_owned(),
            OsString::from("--timeout-ms"),
            OsString::from(if interrupted { "5000" } else { "500" }),
            OsString::from(E2E_IMAGE),
        ];
        let completed = if interrupted {
            let spawned = spawn_in_own_group(minictr, &args, None, &[], None)?;
            let spawned = wait_for_qemu_boot(spawned, &before)?;
            signal_process(spawned.pid, libc::SIGINT).map_err(|e| problem(e.to_string()))?;
            wait_for_exit(spawned, INTERRUPT_EXIT_TIMEOUT)?
        } else {
            run_with_timeout(minictr, &args, None, &[], COMMAND_TIMEOUT)?
        };
        if completed.status.code() != Some(125) || !completed.stdout.is_empty() {
            return Err(problem(format!("READYなしの起動が成功扱い: {completed:?}")));
        }
        let directory = root.join("results");
        let records = RunRecords::open(&root).map_err(|e| problem(e.to_string()))?;
        let entries = std::fs::read_dir(directory).map_err(|e| problem(e.to_string()))?;
        let mut count = 0;
        for entry in entries {
            let id = entry
                .map_err(|e| problem(e.to_string()))?
                .file_name()
                .to_string_lossy()
                .into_owned();
            if !matches!(
                records.observe(&id).map_err(|e| problem(e.to_string()))?,
                RecordedObservation::Finished(RecordedExit::HostFailure { .. })
            ) {
                return Err(problem("中断した監視結果が確定host失敗でない".into()));
            }
            count += 1;
        }
        if count != 1 {
            return Err(problem(format!("監視記録数が不正: {count}")));
        }
        if !InstanceDir::open(&root)
            .and_then(|d| d.list())
            .map_err(|e| problem(e.to_string()))?
            .is_empty()
        {
            return Err(problem("起動中断後にstateが残留".into()));
        }
        check_case_leftovers(&before, &payloads, store, &root)?;
    }
    Ok(())
}

/// manifest v2のbundleを`start`で監視起動し、別processの`status --wait`と
/// `logs`で保存結果を読む。2つのtaskはともに42で終わるため、PID順で最初の
/// 非zero codeである42が記録の終了codeになり、`status`はPID別の結果を
/// stderrへ出す。
fn run_supervised_multi(minictr: &Path, kernel: &Path) -> Result<(), E2EError> {
    let problem = |message: String| E2EError::Store(format!("supervised multi: {message}"));
    let before = qemu_pids()?;
    let payloads = payload_temp_leftovers();
    let store = TempStore::with_bundle(&multi_hello_bundle()?)?;
    let root = store.path.clone();
    let args = |verb: &str, extra: &[&OsStr]| -> Vec<OsString> {
        let mut values = vec![
            OsString::from(verb),
            OsString::from("--store"),
            root.as_os_str().to_owned(),
        ];
        values.extend(extra.iter().map(|value| value.to_os_string()));
        values
    };
    let verification = (|| -> Result<(), E2EError> {
        let started = run_checked(
            minictr,
            &args(
                "start",
                &[
                    OsStr::new("--kernel"),
                    kernel.as_os_str(),
                    OsStr::new("--timeout-ms"),
                    OsStr::new("10000"),
                    OsStr::new(E2E_IMAGE),
                ],
            ),
            None,
            &[],
            COMMAND_TIMEOUT,
        )?;
        let id = std::str::from_utf8(&started)
            .map_err(|e| problem(e.to_string()))?
            .trim()
            .to_owned();
        if !id.starts_with("r-") {
            return Err(problem(format!("起動IDが不正: {id}")));
        }
        let status = run_with_timeout(
            minictr,
            &args(
                "status",
                &[
                    OsStr::new("--wait"),
                    OsStr::new("--timeout-ms"),
                    OsStr::new("12000"),
                    OsStr::new(&id),
                ],
            ),
            None,
            &[],
            COMMAND_TIMEOUT,
        )?;
        // PID別の結果はforeground実行と同じ診断行でstderrへ出る。
        if status.status.code() != Some(E2E_EXIT_CODE)
            || !status.stdout.starts_with(b"exited\t42\t")
            || status.stderr != b"minictr: process pid=0 code=42\nminictr: process pid=1 code=42\n"
        {
            return Err(problem(format!("v2の保存結果が不正: {status:?}")));
        }
        let logs = run_with_timeout(
            minictr,
            &args("logs", &[OsStr::new(&id)]),
            None,
            &[],
            COMMAND_TIMEOUT,
        )?;
        if logs.status.code() != Some(0)
            || logs.stdout != [E2E_STDOUT, E2E_STDOUT].concat()
            || logs.stderr != [E2E_STDERR, E2E_STDERR].concat()
        {
            return Err(problem(format!("v2の保存logが不正: {logs:?}")));
        }
        // `--tail 1`は二つのlogのそれぞれで末尾1行だけを出す。
        let tail = run_with_timeout(
            minictr,
            &args(
                "logs",
                &[OsStr::new("--tail"), OsStr::new("1"), OsStr::new(&id)],
            ),
            None,
            &[],
            COMMAND_TIMEOUT,
        )?;
        if tail.status.code() != Some(0) || tail.stdout != E2E_STDOUT || tail.stderr != E2E_STDERR {
            return Err(problem(format!("v2の保存logの末尾が不正: {tail:?}")));
        }
        Ok(())
    })();
    // 検証の失敗を残骸の検査より先に報告する。
    let leftovers = check_case_leftovers(&before, &payloads, store, &root);
    verification?;
    leftovers.map(|_| ())
}

/// `record list`の表から各行のAGE列を外す。AGE列は実行時刻で変わるため、
/// header行は`AGE`、記録の行はE2Eの実行時間に収まる2時間未満の経過時間
/// （`<数字>s`か`<数字>m`）であることだけを確かめる。E2Eの記録はすべてQEMUを
/// 登録しているので、記録の行の`-`は受け付けない。形が違えば`None`を返す。
fn record_table_without_age(stdout: &[u8]) -> Option<String> {
    let mut table = String::new();
    let lines = std::str::from_utf8(stdout).ok()?.split_inclusive('\n');
    for (index, line) in lines.enumerate() {
        let (rest, age) = line.strip_suffix('\n')?.rsplit_once('\t')?;
        let fresh = age.strip_suffix(['s', 'm']).is_some_and(|digits| {
            !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
        });
        if !(if index == 0 { age == "AGE" } else { fresh }) {
            return None;
        }
        table.push_str(rest);
        table.push('\n');
    }
    Some(table)
}

/// 実CLIを別processから再接続し、保存結果と旧state回収を確認する。
fn run_supervised_cli(minictr: &Path, kernel: &Path, workspace: &Path) -> Result<(), E2EError> {
    use minicontainer_runtime::{InstanceDir, InstanceRow, RecordStream, RunRecords};
    let problem = |message: String| E2EError::Store(format!("supervised CLI: {message}"));
    let echo = std::fs::read(workspace.join(GUEST_ECHO_ELF)).map_err(|e| problem(e.to_string()))?;
    for case in [
        "normal",
        "normal",
        "normal",
        "normal",
        "echo",
        "timeout",
        "stop",
        "interrupt",
        "lost",
    ] {
        let before = qemu_pids()?;
        let payloads = payload_temp_leftovers();
        let guest_success = case == "normal" || case == "echo";
        let store = prepare_store(&if case == "echo" {
            echo.clone()
        } else if case == "normal" {
            hello_elf_bytes()
        } else {
            spin_elf_bytes()
        })?;
        let root = store.path.clone();
        let args = |verb: &str, extra: &[&str]| -> Vec<OsString> {
            let mut values = vec![
                OsString::from(verb),
                OsString::from("--store"),
                root.as_os_str().to_owned(),
            ];
            values.extend(extra.iter().map(OsString::from));
            values
        };
        let record = |subcommand: &str, extra: &[&str]| -> Vec<OsString> {
            let mut values = vec![OsString::from("record")];
            values.extend(args(subcommand, extra));
            values
        };
        let mut start = args(
            "start",
            &[
                "--timeout-ms",
                if case == "timeout" { "5000" } else { "10000" },
            ],
        );
        start.extend([
            OsString::from("--kernel"),
            kernel.as_os_str().to_owned(),
            OsString::from(E2E_IMAGE),
        ]);
        let bytes = run_checked(minictr, &start, None, &[], COMMAND_TIMEOUT)?;
        let id = std::str::from_utf8(&bytes)
            .map_err(|e| problem(e.to_string()))?
            .trim()
            .to_owned();
        let monitor = id
            .split('-')
            .nth(1)
            .and_then(|s| s.parse::<u32>().ok())
            .ok_or_else(|| problem(format!("起動IDが不正: {id}")))?;
        let records = RunRecords::open(&root).map_err(|e| problem(e.to_string()))?;
        let instance = records
            .instance(&id)
            .map_err(|e| problem(e.to_string()))?
            .ok_or_else(|| problem("QEMU関連IDがない".into()))?;
        let inspect = |wait: bool, timeout: &str| {
            let mut query = args("status", &["--timeout-ms", timeout]);
            if wait {
                query.push(OsString::from("--wait"));
            }
            query.push(OsString::from(&id));
            run_with_timeout(minictr, &query, None, &[], COMMAND_TIMEOUT)
        };
        // まだ消せない記録は、既定のpruneにも`--force`にも候補として出ない。
        let prune_keeps = |reason: &str| -> Result<(), E2EError> {
            for flags in [&[][..], &["--force"][..]] {
                let pruned =
                    run_with_timeout(minictr, &record("prune", flags), None, &[], COMMAND_TIMEOUT)?;
                if pruned.status.code() != Some(0)
                    || !pruned.stdout.is_empty()
                    || !root.join("results").join(&id).is_dir()
                {
                    return Err(problem(format!("{reason}をpruneの候補にした: {pruned:?}")));
                }
            }
            Ok(())
        };
        // `logs --follow`は監視役が書き込み得る間は追従し、記録が確定してから
        // 終わる。終了直後の`status`は待たずに確定結果を返せなければならない。
        let follow = |stdout: &[u8], stderr: &[u8], settled: &[u8]| -> Result<(), E2EError> {
            let followed = run_with_timeout(
                minictr,
                &args("logs", &["--follow", &id]),
                None,
                &[],
                COMMAND_TIMEOUT,
            )?;
            if followed.status.code() != Some(0)
                || followed.stdout != stdout
                || followed.stderr != stderr
            {
                return Err(problem(format!(
                    "{case}: logs --followの出力が不正: {followed:?}"
                )));
            }
            let after = inspect(false, "1000")?;
            if !after.stdout.starts_with(settled) {
                return Err(problem(format!(
                    "{case}: logs --followが記録の確定前に終わった: {after:?}"
                )));
            }
            Ok(())
        };
        let verification = (|| -> Result<(), E2EError> {
            if case == "normal" {
                // 起動直後から追従し、実行の終わりまでの出力を過不足なく出す。
                follow(E2E_STDOUT, E2E_STDERR, b"exited\t42\t")?;
            }
            if !guest_success {
                let running = inspect(false, "1000")?;
                if !running.status.success() || !running.stdout.starts_with(b"running\t-\ti-") {
                    return Err(problem(format!("実行中の再接続失敗: {running:?}")));
                }
                let expired = inspect(true, "20")?;
                if expired.status.code() != Some(125) || !expired.stdout.starts_with(b"running\t-")
                {
                    return Err(problem("待機timeoutが実行を停止した".into()));
                }
                let legacy = run_with_timeout(
                    minictr,
                    &args("status", &[&instance]),
                    None,
                    &[],
                    COMMAND_TIMEOUT,
                )?;
                if legacy.status.code() != Some(125) || !legacy.stdout.starts_with(b"unknown\t-") {
                    return Err(problem("旧stateを確定結果として扱った".into()));
                }
                let running_logs =
                    run_with_timeout(minictr, &args("logs", &[&id]), None, &[], COMMAND_TIMEOUT)?;
                if running_logs.status.code() != Some(0) {
                    return Err(problem(format!("実行中の記録のlogs失敗: {running_logs:?}")));
                }
                let instance_logs = run_with_timeout(
                    minictr,
                    &args("logs", &[&instance]),
                    None,
                    &[],
                    COMMAND_TIMEOUT,
                )?;
                if instance_logs.status.code() != Some(2) || !instance_logs.stdout.is_empty() {
                    return Err(problem("logsがinstance idを受理した".into()));
                }
                let listed =
                    run_with_timeout(minictr, &record("list", &[]), None, &[], COMMAND_TIMEOUT)?;
                if listed.status.code() != Some(0)
                    || record_table_without_age(&listed.stdout)
                        != Some(format!(
                            "RECORD\tSTATE\tCODE\tINSTANCE\tIMAGE\n{id}\trunning\t-\t{instance}\t{E2E_IMAGE}\n"
                        ))
                {
                    return Err(problem(format!("実行中の記録の一覧が不正: {listed:?}")));
                }
                let kept = run_with_timeout(
                    minictr,
                    &record("remove", &[&id]),
                    None,
                    &[],
                    COMMAND_TIMEOUT,
                )?;
                if kept.status.code() != Some(125)
                    || !kept.stdout.is_empty()
                    || !root.join("results").join(&id).is_dir()
                {
                    return Err(problem(format!("実行中の記録を削除した: {kept:?}")));
                }
                prune_keeps("実行中の記録")?;
            }
            match case {
                // 記録IDで止めると、監視役が結果を確定させてから記録IDを出す。
                // 終了直後の`status`は待たずにfailedを返し、二度目の`stop`は
                // 止める登録が無いので何も出さずに125で終わる。
                "stop" => {
                    let stopped = run_checked(
                        minictr,
                        &args("stop", &["--timeout-ms", "100", &id]),
                        None,
                        &[],
                        COMMAND_TIMEOUT,
                    )?;
                    if stopped != format!("{id}\n").into_bytes() {
                        return Err(problem(format!("記録IDのstopの出力が不正: {stopped:?}")));
                    }
                    let after = inspect(false, "1000")?;
                    if after.stdout != b"failed\t125\t-\n" {
                        return Err(problem(format!(
                            "記録IDのstopが結果の確定前に終わった: {after:?}"
                        )));
                    }
                    let again = run_with_timeout(
                        minictr,
                        &args("stop", &[&id]),
                        None,
                        &[],
                        COMMAND_TIMEOUT,
                    )?;
                    if again.status.code() != Some(125) || !again.stdout.is_empty() {
                        return Err(problem(format!(
                            "二度目の記録IDのstopが成功した: {again:?}"
                        )));
                    }
                }
                "interrupt" => {
                    signal_process(monitor, libc::SIGTERM).map_err(|e| problem(e.to_string()))?
                }
                // 出力しないguestを実行中から追従し、期限で実行が終わるまで待つ。
                "timeout" => follow(b"", b"", b"failed\t125\t")?,
                "lost" => {
                    signal_process(monitor, libc::SIGKILL).map_err(|e| problem(e.to_string()))?;
                    let deadline = Instant::now() + Duration::from_secs(3);
                    loop {
                        let observation = inspect(false, "1000")?;
                        if observation.stdout.starts_with(b"unknown\t-") {
                            break;
                        }
                        if Instant::now() >= deadline {
                            return Err(problem("監視役喪失をunknownにできない".into()));
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                    let kept = run_with_timeout(
                        minictr,
                        &record("remove", &[&id]),
                        None,
                        &[],
                        COMMAND_TIMEOUT,
                    )?;
                    if kept.status.code() != Some(125)
                        || !kept.stdout.is_empty()
                        || !root.join("results").join(&id).is_dir()
                    {
                        return Err(problem(format!(
                            "停止用リンクのある記録を削除した: {kept:?}"
                        )));
                    }
                    prune_keeps("停止用リンクのある記録")?;
                    run_checked(
                        minictr,
                        &args("stop", &["--timeout-ms", "100", &instance]),
                        None,
                        &[],
                        COMMAND_TIMEOUT,
                    )?;
                }
                _ => {}
            }
            let result = inspect(true, "5000")?;
            let expected = if guest_success {
                b"exited\t42\t".as_slice()
            } else if case == "lost" {
                b"unknown\t-\t".as_slice()
            } else {
                b"failed\t125\t".as_slice()
            };
            // v1の記録はPID別の結果を持たないため、stderrには何も出ない。
            if result.status.code() != Some(if guest_success { 42 } else { 125 })
                || !result.stdout.starts_with(expected)
                || !result.stderr.is_empty()
            {
                return Err(problem(format!("{case}: 保存結果が不正: {result:?}")));
            }
            if case == "normal"
                && (records
                    .read_log(&id, RecordStream::Stdout)
                    .map_err(|e| problem(e.to_string()))?
                    != E2E_STDOUT
                    || records
                        .read_log(&id, RecordStream::Stderr)
                        .map_err(|e| problem(e.to_string()))?
                        != E2E_STDERR)
            {
                return Err(problem("保存共有出力が不一致".into()));
            }
            if guest_success {
                let (stdout, stderr) = if case == "normal" {
                    (E2E_STDOUT, E2E_STDERR)
                } else {
                    (b"".as_slice(), b"".as_slice())
                };
                let shown =
                    run_with_timeout(minictr, &args("logs", &[&id]), None, &[], COMMAND_TIMEOUT)?;
                if shown.status.code() != Some(0)
                    || shown.stdout != stdout
                    || shown.stderr != stderr
                {
                    return Err(problem(format!(
                        "{case}: logsの出力が保存logと不一致: {shown:?}"
                    )));
                }
            }
            if case == "echo"
                && (!records
                    .read_log(&id, RecordStream::Stdout)
                    .map_err(|e| problem(e.to_string()))?
                    .is_empty()
                    || !records
                        .read_log(&id, RecordStream::Stderr)
                        .map_err(|e| problem(e.to_string()))?
                        .is_empty())
            {
                return Err(problem("監視起動のecho EOF出力が空でない".into()));
            }
            let repeated = inspect(false, "1000")?;
            if !repeated.stdout.starts_with(expected) {
                return Err(problem("最終結果の再読取が不一致".into()));
            }
            if !InstanceDir::open(&root)
                .and_then(|d| d.list())
                .map_err(|e| problem(e.to_string()))?
                .is_empty()
            {
                return Err(problem("stateが残留".into()));
            }
            // 確定した記録にも、QEMUの登録時に保存したimageと経過時間が残る。
            let mut table = format!("RECORD\tSTATE\tCODE\tINSTANCE\tIMAGE\n{id}\t").into_bytes();
            table.extend_from_slice(expected);
            table.extend_from_slice(format!("-\t{E2E_IMAGE}\n").as_bytes());
            let listed =
                run_with_timeout(minictr, &record("list", &[]), None, &[], COMMAND_TIMEOUT)?;
            if listed.status.code() != Some(0)
                || record_table_without_age(&listed.stdout).map(String::into_bytes) != Some(table)
            {
                return Err(problem(format!("{case}: 記録の一覧が不正: {listed:?}")));
            }
            let candidates =
                run_with_timeout(minictr, &record("prune", &[]), None, &[], COMMAND_TIMEOUT)?;
            if candidates.status.code() != Some(0)
                || candidates.stdout != format!("{id}\n").into_bytes()
                || !root.join("results").join(&id).is_dir()
            {
                return Err(problem(format!(
                    "{case}: pruneの候補が不正: {candidates:?}"
                )));
            }
            // 削除は`record remove`と`record prune --force`の両方で確かめる。
            let removal = if case == "normal" || case == "lost" {
                record("prune", &["--force"])
            } else {
                record("remove", &[&id])
            };
            let removed = run_with_timeout(minictr, &removal, None, &[], COMMAND_TIMEOUT)?;
            if removed.status.code() != Some(0)
                || removed.stdout != format!("{id} removed\n").into_bytes()
            {
                return Err(problem(format!("{case}: 記録を削除できない: {removed:?}")));
            }
            let gone = inspect(false, "1000")?;
            let listed =
                run_with_timeout(minictr, &record("list", &[]), None, &[], COMMAND_TIMEOUT)?;
            let left = std::fs::read_dir(root.join("results"))
                .map_err(|e| problem(e.to_string()))?
                .count();
            if gone.status.code() != Some(125)
                || !gone.stdout.is_empty()
                || listed.stdout != b"RECORD\tSTATE\tCODE\tINSTANCE\tIMAGE\tAGE\n"
                || left != 0
            {
                return Err(problem(format!(
                    "{case}: 削除後に記録が残る: {gone:?} {listed:?} {left}"
                )));
            }
            Ok(())
        })();
        if verification.is_err() {
            let _ = signal_process(monitor, libc::SIGTERM);
            if let Ok(dir) = InstanceDir::open(&root)
                && let Ok(rows) = dir.list()
            {
                for row in rows {
                    if let InstanceRow::Known { id, .. } = row {
                        let _ = dir.stop(&id, Duration::from_millis(100));
                    }
                }
            }
        }
        verification?;
        check_case_leftovers(&before, &payloads, store, &root)?;
    }
    Ok(())
}

fn run_recorded_foundation(minictr: &Path, kernel: &Path) -> Result<(), E2EError> {
    use minicontainer_runtime::{
        InstanceDir, InstanceRegistration, InstanceRow, RecordStream, RecordedExit,
        RecordedObservation, RunRecords, RunRequest, Runtime,
    };
    let problem = |error: String| E2EError::Store(format!("recorded runtime: {error}"));
    for case in ["normal", "timeout", "stop"] {
        let store = TempStore::empty();
        let root = store.path.clone();
        let before = qemu_pids()?;
        let payloads = payload_temp_leftovers();
        let records = RunRecords::open(&root).map_err(|e| problem(e.to_string()))?;
        let run = records.begin().map_err(|e| problem(e.to_string()))?;
        let id = run.id().to_owned();
        if records.observe(&id).map_err(|e| problem(e.to_string()))? != RecordedObservation::Running
        {
            return Err(problem("未確定記録がRunningではない".into()));
        }
        let instances = InstanceDir::open(&root).map_err(|e| problem(e.to_string()))?;
        let stopper = if case == "stop" {
            let store = root.clone();
            let minictr = minictr.to_owned();
            Some(thread::spawn(move || -> Result<(), String> {
                let dir = InstanceDir::open(&store).map_err(|e| e.to_string())?;
                let deadline = Instant::now() + Duration::from_secs(3);
                loop {
                    let rows = dir.list().map_err(|e| e.to_string())?;
                    if let Some(InstanceRow::Known { id, .. }) = rows.first() {
                        let output = Command::new(minictr)
                            .args([
                                OsStr::new("stop"),
                                OsStr::new("--store"),
                                store.as_os_str(),
                                OsStr::new("--timeout-ms"),
                                OsStr::new("100"),
                                OsStr::new(id),
                            ])
                            .output()
                            .map_err(|e| e.to_string())?;
                        return if output.status.success() {
                            Ok(())
                        } else {
                            Err(String::from_utf8_lossy(&output.stderr).into_owned())
                        };
                    }
                    if Instant::now() >= deadline {
                        return Err("stop対象のstateが現れない".into());
                    }
                    thread::sleep(Duration::from_millis(10));
                }
            }))
        } else {
            None
        };
        let bundle = hello_bundle_bytes(&if case == "normal" {
            hello_elf_bytes()
        } else {
            spin_elf_bytes()
        })?;
        let result = run
            .supervise(
                &Runtime::default(),
                RunRequest {
                    bundle: &bundle,
                    kernel,
                    deadline: Duration::from_millis(if case == "timeout" { 300 } else { 5000 }),
                    resources: minicontainer_runtime::QemuResources::DEFAULT,
                    input: None,
                    interrupts: None,
                    instances: Some(InstanceRegistration {
                        dir: &instances,
                        image: "recorded",
                        program: OsStr::new("qemu-system-riscv64"),
                    }),
                },
            )
            .map_err(|e| problem(e.to_string()))?;
        if let Some(stopper) = stopper {
            stopper
                .join()
                .map_err(|_| problem("stop threadがpanic".into()))?
                .map_err(problem)?;
        }
        let observed = RunRecords::open(&root)
            .and_then(|r| r.observe(&id))
            .map_err(|e| problem(e.to_string()))?;
        match (case, &result, observed) {
            (
                "normal",
                Ok(outcome),
                RecordedObservation::Finished(RecordedExit::Guest { code: 42, .. }),
            ) if outcome.exit_code == 42 => {
                if records
                    .read_log(&id, RecordStream::Stdout)
                    .map_err(|e| problem(e.to_string()))?
                    != E2E_STDOUT
                    || records
                        .read_log(&id, RecordStream::Stderr)
                        .map_err(|e| problem(e.to_string()))?
                        != E2E_STDERR
                {
                    return Err(problem("共有logがguest出力と一致しない".into()));
                }
            }
            (
                "timeout" | "stop",
                Err(_),
                RecordedObservation::Finished(RecordedExit::HostFailure { .. }),
            ) => {}
            (_, _, observed) => return Err(problem(format!("{case}: {result:?}, {observed:?}"))),
        }
        if !instances
            .list()
            .map_err(|e| problem(e.to_string()))?
            .is_empty()
        {
            return Err(problem("実行stateが残留".into()));
        }
        check_case_leftovers(&before, &payloads, store, &root)?;
    }
    Ok(())
}

/// 選択したrevisionのminiOS kernelをbuildし、そのbinary pathを返す。
///
/// 通常のcacheは`target/e2e/minios`、互換性検査は`target/compat/<revision>/minios`
/// に置く。存在すれば選択した
/// revisionへ更新して再利用する。fetchはrevisionが欠けているときだけ行い、
/// checkout後はrevisionとcleanさを毎回検証する。`MINICTR_E2E_MINIOS_DIR`が
/// 絶対pathで与えられた場合はそのcheckoutを読み取り専用として扱い、fetchや
/// checkoutやin-place buildで書き換えず、target directoryだけworkspace側へ
/// 隔離してbuildする。
fn ensure_kernel(
    workspace: &Path,
    revision: &str,
    compatibility: bool,
    log: &mut dyn FnMut(&str),
) -> Result<PathBuf, E2EError> {
    ensure_kernel_from(
        workspace,
        revision,
        compatibility,
        std::env::var_os("MINICTR_E2E_MINIOS_DIR").map(PathBuf::from),
        log,
        build_kernel,
    )
}

fn ensure_kernel_from(
    workspace: &Path,
    revision: &str,
    compatibility: bool,
    external: Option<PathBuf>,
    log: &mut dyn FnMut(&str),
    build: impl FnOnce(&Path, Option<&Path>) -> Result<PathBuf, E2EError>,
) -> Result<PathBuf, E2EError> {
    match external {
        Some(directory) => {
            verify_checkout_rev(&directory, revision)?;
            verify_clean_checkout(&directory)?;
            let target_dir = if compatibility {
                workspace
                    .join("target/compat")
                    .join(revision)
                    .join("override-target")
            } else {
                workspace.join("target/e2e/minios-override-target")
            };
            std::fs::create_dir_all(&target_dir)
                .map_err(|error| E2EError::Store(error.to_string()))?;
            build(&directory, Some(&target_dir))
        }
        None => {
            let directory = if compatibility {
                workspace
                    .join("target/compat")
                    .join(revision)
                    .join("minios")
            } else {
                workspace.join("target/e2e/minios")
            };
            prepare_checkout(&directory, log, MINIOS_REPO_URL, revision)?;
            // 環境のCARGO_TARGET_DIRより選択したcheckoutのbuild先を優先する。
            let target_dir = directory.join("target");
            build(&directory, Some(&target_dir))
        }
    }
}

/// 選択したkernelのcheckoutを用意し、初回失敗時はdirectoryごと破棄して
/// fresh cloneから一度だけ再試行する。CI cacheから復元した壊れたcheckout
/// が残ると、再試行なしでは同じ失敗を繰り返してgateが赤信号のまま固まる。
/// 再試行も失敗したときは再試行のerrorを返す。初回errorの要約はtranscript
/// に残す。
fn prepare_checkout(
    directory: &Path,
    log: &mut dyn FnMut(&str),
    repo_url: &str,
    rev: &str,
) -> Result<(), E2EError> {
    match prepare_checkout_once(directory, repo_url, rev) {
        Ok(()) => Ok(()),
        Err(first) => {
            let summary = first.to_string();
            let summary = summary.lines().next().unwrap_or("unknown failure");
            log(&format!(
                "e2e: checkout unusable ({summary}); discarding and re-cloning once"
            ));
            let _ = std::fs::remove_dir_all(directory);
            prepare_checkout_once(directory, repo_url, rev)
        }
    }
}

fn prepare_checkout_once(directory: &Path, repo_url: &str, rev: &str) -> Result<(), E2EError> {
    if !directory.join(".git").exists() {
        if let Some(parent) = directory.parent() {
            std::fs::create_dir_all(parent).map_err(|error| E2EError::Store(error.to_string()))?;
        }
        run_checked(
            "git",
            &[
                OsString::from("clone"),
                OsString::from(repo_url),
                directory.as_os_str().to_owned(),
            ],
            None,
            &[],
            KERNEL_BUILD_TIMEOUT,
        )?;
    }
    if !rev_present(directory, rev) {
        run_checked(
            "git",
            &[
                OsString::from("-C"),
                directory.as_os_str().to_owned(),
                OsString::from("fetch"),
                OsString::from("origin"),
                OsString::from(rev),
            ],
            None,
            &[],
            KERNEL_BUILD_TIMEOUT,
        )?;
    }
    run_checked(
        "git",
        &[
            OsString::from("-C"),
            directory.as_os_str().to_owned(),
            OsString::from("checkout"),
            OsString::from(rev),
        ],
        None,
        &[],
        CHECKOUT_TIMEOUT,
    )?;
    verify_checkout_rev(directory, rev)?;
    verify_clean_checkout(directory)
}

fn rev_present(directory: &Path, rev: &str) -> bool {
    run_checked(
        "git",
        &[
            OsString::from("-C"),
            directory.as_os_str().to_owned(),
            OsString::from("cat-file"),
            OsString::from("-e"),
            OsString::from(rev),
        ],
        None,
        &[],
        COMMAND_TIMEOUT,
    )
    .is_ok()
}

fn verify_checkout_rev(directory: &Path, expected_rev: &str) -> Result<(), E2EError> {
    let stdout = run_checked(
        "git",
        &[
            OsString::from("-C"),
            directory.as_os_str().to_owned(),
            OsString::from("rev-parse"),
            OsString::from("HEAD"),
        ],
        None,
        &[],
        COMMAND_TIMEOUT,
    )?;
    let actual = String::from_utf8_lossy(&stdout).trim().to_owned();
    if actual != expected_rev {
        return Err(E2EError::UnexpectedKernelRev {
            expected: expected_rev.to_owned(),
            actual,
        });
    }
    Ok(())
}

/// checkoutに未commitの変更や未trackのfileが残っていないことを確認する。
/// build対象がpin留めsourceと同一であることの証拠になる。
fn verify_clean_checkout(directory: &Path) -> Result<(), E2EError> {
    let stdout = run_checked(
        "git",
        &[
            OsString::from("-C"),
            directory.as_os_str().to_owned(),
            OsString::from("status"),
            OsString::from("--porcelain"),
        ],
        None,
        &[],
        COMMAND_TIMEOUT,
    )?;
    let status = String::from_utf8_lossy(&stdout).into_owned();
    if status.trim().is_empty() {
        Ok(())
    } else {
        Err(E2EError::DirtyCheckout {
            directory: directory.to_path_buf(),
            status,
        })
    }
}

fn build_kernel(checkout: &Path, target_dir: Option<&Path>) -> Result<PathBuf, E2EError> {
    let args: Vec<OsString> = [
        "build",
        "-p",
        "minios-kernel",
        "--bin",
        "minios-kernel",
        "--target",
        RISCV_TARGET,
        "--locked",
    ]
    .iter()
    .map(OsString::from)
    .collect();
    let target_string;
    let mut extra_env: Vec<(&str, &str)> = Vec::new();
    if let Some(directory) = target_dir {
        target_string = directory.display().to_string();
        extra_env.push(("CARGO_TARGET_DIR", target_string.as_str()));
    }
    run_checked(
        "cargo",
        &args,
        Some(checkout),
        &extra_env,
        KERNEL_BUILD_TIMEOUT,
    )?;
    let default_target = checkout.join("target");
    let root = target_dir.unwrap_or(&default_target);
    Ok(root.join(format!("{RISCV_TARGET}/debug/minios-kernel")))
}

/// 決定的なhello MiniBundleを一時storeへimportして`hello` tagを作る。
fn prepare_store(elf: &[u8]) -> Result<TempStore, E2EError> {
    TempStore::with_bundle(&hello_bundle_bytes(elf)?)
}

/// 決定的なhello MiniBundle bytesを作る。
fn hello_bundle_bytes(elf: &[u8]) -> Result<Vec<u8>, E2EError> {
    bundle_bytes(E2E_IMAGE, elf)
}

/// hello guestを2つ並べたmanifest v2のMiniBundle bytesを作る。
///
/// 2つのtaskはどちらも`E2E_STDOUT`と`E2E_STDERR`を1回のwriteで出して42で
/// 終わる。同じbytesを出すため、hartでの実行順にかかわらず共有streamは各
/// 出力の2回分になる。
fn multi_hello_bundle() -> Result<Vec<u8>, E2EError> {
    let elf = hello_elf_bytes();
    minicontainer_bundle::build_multi(&[
        minicontainer_bundle::ImageSpec {
            name: "one",
            args: &[],
            elf: &elf,
        },
        minicontainer_bundle::ImageSpec {
            name: "two",
            args: &[],
            elf: &elf,
        },
    ])
    .map_err(|error| E2EError::Store(error.to_string()))
}

/// manifest名`name`の決定的なMiniBundle bytesを作る。
fn bundle_bytes(name: &str, elf: &[u8]) -> Result<Vec<u8>, E2EError> {
    minicontainer_bundle::build(minicontainer_bundle::ImageSpec {
        name,
        args: &[],
        elf,
    })
    .map_err(|error| E2EError::Store(error.to_string()))
}

/// 一つのE2E caseの観測結果。PIDとQEMU snapshotがreapの証拠になる。
struct CaseReport {
    minictr_pid: u32,
    qemu_before: Vec<u32>,
    qemu_after: Vec<u32>,
    elapsed: Duration,
    status: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

/// 一時storeとQEMU snapshotを用意して`minictr run`を一回実行し、cleanupまで
/// 検証する。`minictr`の終了を待ってから出力を読むのではなく、reader thread
/// が両pipeを並行drainするため、大出力でもdeadlockしない。
fn run_case(
    minictr: &Path,
    elf: &[u8],
    kernel: &Path,
    timeout_ms: &str,
) -> Result<CaseReport, E2EError> {
    run_case_in_store(minictr, prepare_store(elf)?, kernel, timeout_ms, &[])
}

/// 用意済みの一時storeで`minictr run`を一回実行し、cleanupまで検証する。
/// `extra`は`--cpus 2`のようなrun optionで、image名の直前に入る。
fn run_case_in_store(
    minictr: &Path,
    store: TempStore,
    kernel: &Path,
    timeout_ms: &str,
    extra: &[OsString],
) -> Result<CaseReport, E2EError> {
    let store_path = store.path.clone();
    let qemu_before = qemu_pids()?;
    let payload_before = payload_temp_leftovers();
    let started = Instant::now();
    let outcome =
        run_minictr_with_extra_args(minictr, &store.path, kernel, timeout_ms, E2E_IMAGE, extra);
    let elapsed = started.elapsed();
    let qemu_after = check_case_leftovers(&qemu_before, &payload_before, store, &store_path)?;
    let completed = outcome?;
    Ok(CaseReport {
        minictr_pid: completed.pid,
        qemu_before,
        qemu_after,
        elapsed,
        status: completed.status.code(),
        stdout: completed.stdout,
        stderr: completed.stderr,
    })
}

/// `minictr`の成否にかかわらず、QEMU、payload、一時storeの全検査を実行し、
/// 終了後のsnapshotを返す。どれか一つでも`?`で即返すと、後続の残留物を
/// 見逃す。QEMU snapshotはkillせず観測だけ行い、新規残留があれば失敗に
/// する。報告は固定順 (QEMU残留、snapshot失敗、payload残留、store残留) の
/// 最初の失敗に決める。
fn check_case_leftovers(
    qemu_before: &[u32],
    payload_before: &[PathBuf],
    store: TempStore,
    store_path: &Path,
) -> Result<Vec<u32>, E2EError> {
    let mut failure: Option<E2EError> = None;
    let mut check = |result: Result<(), E2EError>| {
        if failure.is_none() {
            failure = result.err();
        }
    };
    let mut qemu_after = Vec::new();
    match qemu_pids() {
        Ok(pids) => {
            check(check_no_new_qemu(qemu_before, &pids));
            qemu_after = pids;
        }
        Err(error) => check(Err(error)),
    }
    check(check_no_leftovers(payload_before));
    drop(store);
    if store_path.exists() {
        check(Err(E2EError::Store(format!(
            "temporary store was not removed: {}",
            store_path.display()
        ))));
    }
    if let Some(error) = failure {
        return Err(error);
    }
    Ok(qemu_after)
}

fn run_happy_path(minictr: &Path, kernel: &Path, workspace: &Path) -> Result<CaseReport, E2EError> {
    let elf = workspace.join(GUEST_HELLO_ELF);
    let elf_len = std::fs::metadata(&elf)
        .map(|metadata| metadata.len())
        .map_err(|_| E2EError::MissingGuestElf(elf.clone()))?;
    let store = TempStore::empty();
    let digest = run_image_build(minictr, &store.path, &elf)?;
    run_image_inspect(minictr, &store.path, &digest, elf_len)?;
    let report = run_case_in_store(minictr, store, kernel, HAPPY_PATH_TIMEOUT_MS, &[])?;

    if report.status != Some(E2E_EXIT_CODE) {
        return Err(E2EError::UnexpectedRun {
            case: "happy-path exit code",
            expected: format!("exit {}", E2E_EXIT_CODE),
            actual: format!("status {:?}", report.status),
        });
    }
    if report.stdout != GUEST_HELLO_STDOUT {
        return Err(E2EError::UnexpectedRun {
            case: "happy-path stdout",
            expected: format!("{:?}", GUEST_HELLO_STDOUT),
            actual: format!("{:?}", report.stdout),
        });
    }
    if report.stderr != GUEST_HELLO_STDERR {
        return Err(E2EError::UnexpectedRun {
            case: "happy-path stderr",
            expected: format!("{:?}", GUEST_HELLO_STDERR),
            actual: format!("{:?}", report.stderr),
        });
    }
    Ok(report)
}

/// 公開`image build`で同梱guestを一時storeへ登録し、digestを返す。
fn run_image_build(minictr: &Path, store: &Path, elf: &Path) -> Result<String, E2EError> {
    let args = minictr_build_args(store, E2E_IMAGE, elf);
    let stdout = run_checked(minictr, &args, None, &[], COMMAND_TIMEOUT)?;
    parse_build_output(&stdout, E2E_IMAGE)
}

/// 公開`image inspect`の安定した5行をbuild結果と突き合わせる。
fn run_image_inspect(
    minictr: &Path,
    store: &Path,
    digest: &str,
    elf_len: u64,
) -> Result<(), E2EError> {
    let args = minictr_inspect_args(store, E2E_IMAGE);
    let stdout = run_checked(minictr, &args, None, &[], COMMAND_TIMEOUT)?;
    check_inspect_output(&stdout, E2E_IMAGE, digest, elf_len)
}

fn minictr_build_args(store: &Path, image: &str, elf: &Path) -> Vec<OsString> {
    vec![
        OsString::from("image"),
        OsString::from("build"),
        OsString::from("--store"),
        store.as_os_str().to_owned(),
        OsString::from(image),
        elf.as_os_str().to_owned(),
    ]
}

fn minictr_inspect_args(store: &Path, image: &str) -> Vec<OsString> {
    vec![
        OsString::from("image"),
        OsString::from("inspect"),
        OsString::from("--store"),
        store.as_os_str().to_owned(),
        OsString::from(image),
    ]
}

/// QEMUを要しない公開commandを一時storeへ一回ずつ実行し、文書に記した
/// command面が実binaryで動くことを確認する。`image pull-oci`だけは実
/// registryを要するため対象外であり、unit testが担保する。
fn run_cli_surface(minictr: &Path, workspace: &Path) -> Result<(), E2EError> {
    let stdout = run_checked(
        minictr,
        &[OsString::from("--version")],
        None,
        &[],
        COMMAND_TIMEOUT,
    )?;
    let version_line = format!("minictr {}\n", env!("CARGO_PKG_VERSION"));
    check_cli_output("cli surface --version", &stdout, &version_line)?;

    let stdout = run_checked(
        minictr,
        &[OsString::from("help")],
        None,
        &[],
        COMMAND_TIMEOUT,
    )?;
    check_cli_output("cli surface help", &stdout, "usage: minictr run")?;
    check_cli_output("cli surface help", &stdout, "image pull-oci")?;

    let elf = workspace.join(GUEST_HELLO_ELF);
    if !elf.is_file() {
        return Err(E2EError::MissingGuestElf(elf));
    }
    let store = TempStore::empty();
    let digest = run_image_build(minictr, &store.path, &elf)?;

    let stdout = run_checked(
        minictr,
        &minictr_image_args(&store.path, "list", &[]),
        None,
        &[],
        COMMAND_TIMEOUT,
    )?;
    check_cli_output("cli surface image list", &stdout, "TAG\tDIGEST")?;
    check_cli_output(
        "cli surface image list",
        &stdout,
        &format!("{E2E_IMAGE}\tsha256:{digest}"),
    )?;

    let stdout = run_checked(
        minictr,
        &minictr_image_args(
            &store.path,
            "tag",
            &[OsString::from(E2E_IMAGE), OsString::from("alias")],
        ),
        None,
        &[],
        COMMAND_TIMEOUT,
    )?;
    check_cli_output(
        "cli surface image tag",
        &stdout,
        &format!("alias sha256:{digest}"),
    )?;

    let export_dir = TempDir::create("minictr-e2e-export-")?;
    let export_file = export_dir.path().join("hello.mcb");
    let stdout = run_checked(
        minictr,
        &minictr_image_args(
            &store.path,
            "export",
            &[
                OsString::from(E2E_IMAGE),
                OsString::from("--output"),
                export_file.as_os_str().to_owned(),
            ],
        ),
        None,
        &[],
        COMMAND_TIMEOUT,
    )?;
    check_cli_output(
        "cli surface image export",
        &stdout,
        &format!("{E2E_IMAGE} sha256:{digest}"),
    )?;
    if !export_file.is_file() {
        return Err(E2EError::UnexpectedRun {
            case: "cli surface image export",
            expected: format!("exported file {}", export_file.display()),
            actual: "no exported file".to_owned(),
        });
    }

    let second = TempStore::empty();
    let stdout = run_checked(
        minictr,
        &minictr_image_args(
            &second.path,
            "import",
            &[OsString::from("copy"), export_file.as_os_str().to_owned()],
        ),
        None,
        &[],
        COMMAND_TIMEOUT,
    )?;
    check_cli_output(
        "cli surface image import",
        &stdout,
        &format!("copy sha256:{digest}"),
    )?;

    let stdout = run_checked(
        minictr,
        &minictr_image_args(&second.path, "remove", &[OsString::from("copy")]),
        None,
        &[],
        COMMAND_TIMEOUT,
    )?;
    check_cli_output("cli surface image remove", &stdout, "copy removed")?;

    let stdout = run_checked(
        minictr,
        &minictr_image_args(&second.path, "list", &[]),
        None,
        &[],
        COMMAND_TIMEOUT,
    )?;
    if String::from_utf8_lossy(&stdout).contains("copy") {
        return Err(E2EError::UnexpectedRun {
            case: "cli surface image list after remove",
            expected: "no `copy` row".to_owned(),
            actual: format!("output {:?}", String::from_utf8_lossy(&stdout)),
        });
    }

    // removeしたblobはorphanになり、`--force`なしのpruneは候補の表示だけを
    // 行う。`--force`で実削除し、いずれも成功を確認する。
    let stdout = run_checked(
        minictr,
        &minictr_image_args(&second.path, "prune", &[]),
        None,
        &[],
        COMMAND_TIMEOUT,
    )?;
    check_cli_output(
        "cli surface image prune",
        &stdout,
        &format!("sha256:{digest}"),
    )?;

    // `--force`の前なら、pruneが出したdigestへtagを付け直してblobを
    // 参照へ戻せる。付け直したblobはpruneの候補から外れる。
    let stdout = run_checked(
        minictr,
        &minictr_image_args(
            &second.path,
            "tag",
            &[
                OsString::from(format!("sha256:{digest}")),
                OsString::from("restored"),
            ],
        ),
        None,
        &[],
        COMMAND_TIMEOUT,
    )?;
    check_cli_output(
        "cli surface image tag by digest",
        &stdout,
        &format!("restored sha256:{digest}"),
    )?;
    let stdout = run_checked(
        minictr,
        &minictr_image_args(&second.path, "prune", &[]),
        None,
        &[],
        COMMAND_TIMEOUT,
    )?;
    if !stdout.is_empty() {
        return Err(E2EError::UnexpectedRun {
            case: "cli surface image prune after tag",
            expected: "no prune candidates".to_owned(),
            actual: format!("output {:?}", String::from_utf8_lossy(&stdout)),
        });
    }
    let stdout = run_checked(
        minictr,
        &minictr_image_args(&second.path, "remove", &[OsString::from("restored")]),
        None,
        &[],
        COMMAND_TIMEOUT,
    )?;
    check_cli_output(
        "cli surface image remove after tag",
        &stdout,
        "restored removed",
    )?;
    run_checked(
        minictr,
        &minictr_image_args(&second.path, "prune", &[OsString::from("--force")]),
        None,
        &[],
        COMMAND_TIMEOUT,
    )?;
    Ok(())
}

/// `minictr image <verb> [--store store] <extra...>`の引数列を作る。
fn minictr_image_args(store: &Path, verb: &str, extra: &[OsString]) -> Vec<OsString> {
    let mut args = vec![
        OsString::from("image"),
        OsString::from(verb),
        OsString::from("--store"),
        store.as_os_str().to_owned(),
    ];
    args.extend_from_slice(extra);
    args
}

/// 公開commandのstdoutが期待片を含むことを確認する。
fn check_cli_output(case: &'static str, stdout: &[u8], expected: &str) -> Result<(), E2EError> {
    let text = String::from_utf8_lossy(stdout);
    if !text.contains(expected) {
        return Err(E2EError::UnexpectedRun {
            case,
            expected: format!("output containing {expected:?}"),
            actual: format!("output {text:?}"),
        });
    }
    Ok(())
}

/// `image build`の成功行から小文字16進64桁のdigestを抜き出す。
fn parse_build_output(output: &[u8], image: &str) -> Result<String, E2EError> {
    let unexpected = |actual: String| E2EError::UnexpectedRun {
        case: "happy-path image build output",
        expected: format!("{image} sha256:<64 lowercase hex digits>"),
        actual,
    };
    let text = String::from_utf8_lossy(output);
    let line = text
        .strip_suffix('\n')
        .ok_or_else(|| unexpected(format!("{text:?}")))?;
    let (tag, digest) = line
        .split_once(' ')
        .ok_or_else(|| unexpected(format!("{line:?}")))?;
    let digest = digest
        .strip_prefix("sha256:")
        .ok_or_else(|| unexpected(format!("{line:?}")))?;
    if tag != image
        || digest.len() != 64
        || !digest
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return Err(unexpected(format!("{line:?}")));
    }
    Ok(digest.to_owned())
}

/// `image inspect`の5行がbuild結果と一致することを確認する。
fn check_inspect_output(
    output: &[u8],
    image: &str,
    digest: &str,
    elf_len: u64,
) -> Result<(), E2EError> {
    let expected = format!(
        "tag: {image}\nname: {image}\ndigest: sha256:{digest}\nargs: 0\nelf-bytes: {elf_len}\n"
    );
    if output != expected.as_bytes() {
        return Err(E2EError::UnexpectedRun {
            case: "happy-path image inspect output",
            expected: format!("{expected:?}"),
            actual: format!("{:?}", String::from_utf8_lossy(output)),
        });
    }
    Ok(())
}

fn run_timeout_path(minictr: &Path, kernel: &Path) -> Result<CaseReport, E2EError> {
    let report = run_case(minictr, &spin_elf_bytes(), kernel, SPIN_TIMEOUT_MS)?;

    if report.status != Some(125) {
        return Err(E2EError::UnexpectedRun {
            case: "timeout exit code",
            expected: "exit 125".to_owned(),
            actual: format!("status {:?}", report.status),
        });
    }
    if report.stdout == E2E_STDOUT {
        return Err(E2EError::UnexpectedRun {
            case: "timeout stdout",
            expected: "absence of the happy-path marker".to_owned(),
            actual: format!("{:?}", report.stdout),
        });
    }
    if !String::from_utf8_lossy(&report.stderr).contains("deadline elapsed") {
        return Err(E2EError::UnexpectedRun {
            case: "timeout diagnostic",
            expected: "a deadline-elapsed failure".to_owned(),
            actual: String::from_utf8_lossy(&report.stderr).into_owned(),
        });
    }
    Ok(report)
}

fn run_malformed_frame_path(minictr: &Path) -> Result<CaseReport, E2EError> {
    // miniOS kernelではなくfixture kernelを起動する。storeとpayloadは用意
    // するが (runtimeが要求するため)、fixtureはそれらを無視してUARTへ不正
    // headerだけを書く。
    let dir = TempDir::create("minictr-e2e-malformed-kernel-")?;
    let kernel = dir.path().join("kernel.elf");
    std::fs::write(&kernel, malformed_frame_kernel_bytes())
        .map_err(|error| E2EError::Store(error.to_string()))?;
    let report = run_case(minictr, &hello_elf_bytes(), &kernel, HAPPY_PATH_TIMEOUT_MS)?;

    if report.status != Some(125) {
        return Err(E2EError::UnexpectedRun {
            case: "malformed-frame exit code",
            expected: "exit 125".to_owned(),
            actual: format!("status {:?}", report.status),
        });
    }
    if report.stdout == E2E_STDOUT {
        return Err(E2EError::UnexpectedRun {
            case: "malformed-frame stdout",
            expected: "absence of the happy-path marker".to_owned(),
            actual: format!("{:?}", report.stdout),
        });
    }
    if !String::from_utf8_lossy(&report.stderr).contains("invalid UART control frame") {
        return Err(E2EError::UnexpectedRun {
            case: "malformed-frame diagnostic",
            expected: "an invalid-UART-frame protocol failure".to_owned(),
            actual: String::from_utf8_lossy(&report.stderr).into_owned(),
        });
    }
    Ok(report)
}

fn run_output_cap_path(minictr: &Path, kernel: &Path) -> Result<CaseReport, E2EError> {
    let report = run_case(minictr, &chatty_elf_bytes(), kernel, OUTPUT_CAP_TIMEOUT_MS)?;

    if report.status != Some(125) {
        return Err(E2EError::UnexpectedRun {
            case: "output-cap exit code",
            expected: "exit 125".to_owned(),
            actual: format!("status {:?}", report.status),
        });
    }
    // The cap counts displayed bytes: up to 1 MiB streams to the consumer
    // before the first byte past the cap refuses the run.
    if report.stdout.is_empty() || report.stdout.len() > 1024 * 1024 {
        return Err(E2EError::UnexpectedRun {
            case: "output-cap stdout",
            expected: "1 to 1048576 streamed bytes before the refusal".to_owned(),
            actual: format!("{} forwarded bytes", report.stdout.len()),
        });
    }
    if !String::from_utf8_lossy(&report.stderr).contains("guest output exceeds 1 MiB") {
        return Err(E2EError::UnexpectedRun {
            case: "output-cap diagnostic",
            expected: "an output-cap host failure".to_owned(),
            actual: String::from_utf8_lossy(&report.stderr).into_owned(),
        });
    }
    Ok(report)
}

fn run_resources_path(minictr: &Path, kernel: &Path) -> Result<CaseReport, E2EError> {
    let extra = [
        OsString::from("--memory"),
        OsString::from("256"),
        OsString::from("--cpus"),
        OsString::from("2"),
    ];
    let report = run_case_in_store(
        minictr,
        prepare_store(&hello_elf_bytes())?,
        kernel,
        HAPPY_PATH_TIMEOUT_MS,
        &extra,
    )?;

    if report.status != Some(E2E_EXIT_CODE) {
        return Err(E2EError::UnexpectedRun {
            case: "resources exit code",
            expected: format!("exit {}", E2E_EXIT_CODE),
            actual: format!("status {:?}", report.status),
        });
    }
    if report.stdout != E2E_STDOUT {
        return Err(E2EError::UnexpectedRun {
            case: "resources stdout",
            expected: format!("{:?}", E2E_STDOUT),
            actual: format!("{:?}", report.stdout),
        });
    }
    if report.stderr != E2E_STDERR {
        return Err(E2EError::UnexpectedRun {
            case: "resources stderr",
            expected: format!("{:?}", E2E_STDERR),
            actual: format!("{:?}", report.stderr),
        });
    }
    Ok(report)
}

/// `minictr`のQEMUが現れるまで待ち、起動中のrunへsignalできる状態を
/// 確認する。待ち時間内に現れなければ起動したrunを残さずtimeout error、
/// 途中で`minictr`が終われば空振りとしてerrorにする。
fn wait_for_qemu_boot(
    mut spawned: SpawnedChild,
    qemu_before: &[u32],
) -> Result<SpawnedChild, E2EError> {
    let deadline = Instant::now() + INTERRUPT_BOOT_TIMEOUT;
    loop {
        match spawned.child.try_wait() {
            Ok(Some(_)) => {
                let error = E2EError::UnexpectedRun {
                    case: "interrupt pre-signal liveness",
                    expected: "a running minictr".to_owned(),
                    actual: "minictr exited before the interrupt".to_owned(),
                };
                terminate_spawned(spawned);
                return Err(error);
            }
            Ok(None) => {}
            Err(error) => {
                let failure = E2EError::Command {
                    command: spawned.command_line.clone(),
                    message: error.to_string(),
                };
                terminate_spawned(spawned);
                return Err(failure);
            }
        }
        let current_qemu = match qemu_pids() {
            Ok(pids) => pids,
            Err(error) => {
                terminate_spawned(spawned);
                return Err(error);
            }
        };
        let booted = current_qemu.iter().any(|pid| !qemu_before.contains(pid));
        if booted {
            return Ok(spawned);
        }
        if Instant::now() >= deadline {
            let error = E2EError::TimedOut {
                command: format!("{} (waiting for QEMU boot)", spawned.command_line),
            };
            terminate_spawned(spawned);
            return Err(error);
        }
        thread::sleep(POLL_INTERVAL);
    }
}

/// SIGINT直前に`minictr`がまだ走っていることを確認する。終わっていれば
/// groupを掃除して空振りとしてerrorにする。
fn assert_minictr_running(mut spawned: SpawnedChild) -> Result<SpawnedChild, E2EError> {
    match spawned.child.try_wait() {
        Ok(None) => Ok(spawned),
        Ok(Some(_)) => {
            let error = E2EError::UnexpectedRun {
                case: "interrupt pre-signal liveness",
                expected: "a running minictr".to_owned(),
                actual: "minictr exited before the interrupt".to_owned(),
            };
            terminate_spawned(spawned);
            Err(error)
        }
        Err(error) => {
            let failure = E2EError::Command {
                command: spawned.command_line.clone(),
                message: error.to_string(),
            };
            terminate_spawned(spawned);
            Err(failure)
        }
    }
}

/// SIGINTを`minictr`のprocess group宛に送る経路。QEMUは`minictr`と別の
/// groupにいるためgroup宛signalは`minictr`だけへ届き、QEMUへの到達は
/// host側の転送が担う。
fn run_interrupt_path(minictr: &Path, kernel: &Path) -> Result<CaseReport, E2EError> {
    run_signal_path(minictr, kernel, "SIGINT", |pid| {
        signal_process_group(pid, libc::SIGINT)
    })
}

/// SIGTERMを`minictr`のPIDだけへ送る経路。group宛ではないため、QEMUが
/// 止まるのはhostが転送した場合だけである。
fn run_sigterm_path(minictr: &Path, kernel: &Path) -> Result<CaseReport, E2EError> {
    run_signal_path(minictr, kernel, "SIGTERM", |pid| {
        signal_process(pid, libc::SIGTERM)
    })
}

/// 回転中のrunへ`send`でsignalを送り、125終了・signalを名指す診断・
/// QEMUと一時領域の非残留を検査する。
fn run_signal_path(
    minictr: &Path,
    kernel: &Path,
    signal_name: &'static str,
    send: impl FnOnce(u32) -> io::Result<()>,
) -> Result<CaseReport, E2EError> {
    let store = prepare_store(&spin_elf_bytes())?;
    let store_path = store.path.clone();
    let qemu_before = qemu_pids()?;
    let payload_before = payload_temp_leftovers();
    let started = Instant::now();
    let spawned = spawn_minictr(
        minictr,
        &store.path,
        kernel,
        HAPPY_PATH_TIMEOUT_MS,
        E2E_IMAGE,
    )?;
    let outcome = (|| {
        let spawned = wait_for_qemu_boot(spawned, &qemu_before)?;
        thread::sleep(INTERRUPT_SETTLE);
        let spawned = assert_minictr_running(spawned)?;
        if let Err(error) = send(spawned.pid) {
            let failure = E2EError::Command {
                command: format!("send {signal_name} to minictr {}", spawned.pid),
                message: error.to_string(),
            };
            terminate_spawned(spawned);
            return Err(failure);
        }
        wait_for_exit(spawned, INTERRUPT_EXIT_TIMEOUT)
    })();
    let elapsed = started.elapsed();
    let qemu_after = check_case_leftovers(&qemu_before, &payload_before, store, &store_path)?;
    let completed = outcome?;
    let report = CaseReport {
        minictr_pid: completed.pid,
        qemu_before,
        qemu_after,
        elapsed,
        status: completed.status.code(),
        stdout: completed.stdout,
        stderr: completed.stderr,
    };
    if report.status != Some(125) {
        return Err(E2EError::UnexpectedRun {
            case: "signal exit code",
            expected: "exit 125".to_owned(),
            actual: format!(
                "status {:?} after {signal_name} (stderr: {})",
                report.status,
                String::from_utf8_lossy(&report.stderr)
            ),
        });
    }
    let expected = format!("run interrupted by {signal_name}");
    if !String::from_utf8_lossy(&report.stderr).contains(&expected) {
        return Err(E2EError::UnexpectedRun {
            case: "signal diagnostic",
            expected: format!("an {signal_name} interrupt diagnostic on stderr"),
            actual: format!("stderr: {}", String::from_utf8_lossy(&report.stderr)),
        });
    }
    Ok(report)
}

/// host crashを真似る経路。`minictr`をSIGKILLしてcleanupを回避し、孤児に
/// なったQEMUを殺したあと`minictr ps`がそのinstanceをstaleとして表示する
/// ことを確認する。crashが残したpayload directoryはharnessが除去する。
fn run_orphan_path(minictr: &Path, kernel: &Path) -> Result<CaseReport, E2EError> {
    let store = prepare_store(&spin_elf_bytes())?;
    let store_path = store.path.clone();
    let qemu_before = qemu_pids()?;
    let payload_before = payload_temp_leftovers();
    let started = Instant::now();
    let spawned = spawn_minictr(
        minictr,
        &store.path,
        kernel,
        HAPPY_PATH_TIMEOUT_MS,
        E2E_IMAGE,
    )?;
    // QEMU pidを外へ返し、失敗経路でも孤児を放置しないようにする。
    let mut qemu_pid = None;
    let outcome = (|| {
        let mut spawned = wait_for_qemu_boot(spawned, &qemu_before)?;
        qemu_pid = match qemu_pids() {
            Ok(pids) => pids.into_iter().find(|pid| !qemu_before.contains(pid)),
            Err(error) => {
                terminate_spawned(spawned);
                return Err(error);
            }
        };
        let Some(qemu_pid) = qemu_pid else {
            terminate_spawned(spawned);
            return Err(E2EError::UnexpectedRun {
                case: "crash-path QEMU discovery",
                expected: "a freshly booted QEMU pid".to_owned(),
                actual: "no new QEMU process".to_owned(),
            });
        };
        // run中のinstanceはliveとして見えなければならない。登録はQEMU起動
        // 直後に行われるため、boot観測からの僅かな遅れを許す。
        if let Err(error) = wait_for_ps_row(minictr, &store_path, E2E_IMAGE, qemu_pid, "live") {
            // 行が出なかった理由をrun側の状態から絞る。minictrが既に終わって
            // いれば登録失敗、走っていれば表示かidentity照合の問題である。
            let _ = signal_process_group(spawned.pid, libc::SIGKILL);
            let _ = spawned.child.kill();
            let exited = spawned.child.wait().ok();
            let stdout = join_reader(spawned.stdout_reader, &spawned.command_line)
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                .unwrap_or_default();
            let stderr = join_reader(spawned.stderr_reader, &spawned.command_line)
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                .unwrap_or_default();
            let _ = signal_process(qemu_pid, libc::SIGKILL);
            return Err(E2EError::UnexpectedRun {
                case: "crash-path ps live row",
                expected: format!("a live i-{qemu_pid} row"),
                actual: format!(
                    "{error}; minictr exit {exited:?} (stdout: {stdout}, stderr: {stderr})"
                ),
            });
        }
        // hostを即死させてcleanupを回避する。QEMUは別groupで生き続ける。
        if let Err(error) = signal_process(spawned.pid, libc::SIGKILL) {
            let failure = E2EError::Command {
                command: format!("send SIGKILL to minictr {}", spawned.pid),
                message: error.to_string(),
            };
            terminate_spawned(spawned);
            let _ = signal_process(qemu_pid, libc::SIGKILL);
            return Err(failure);
        }
        let status = match spawned.child.wait() {
            Ok(status) => status,
            Err(error) => {
                let failure = E2EError::Command {
                    command: spawned.command_line.clone(),
                    message: error.to_string(),
                };
                terminate_spawned(spawned);
                let _ = signal_process(qemu_pid, libc::SIGKILL);
                return Err(failure);
            }
        };
        let stdout = join_reader(spawned.stdout_reader, &spawned.command_line);
        let stderr = join_reader(spawned.stderr_reader, &spawned.command_line);
        // 孤児になったQEMUを殺し、pid死亡をpsのstale表示へ繋ぐ。
        let _ = signal_process(qemu_pid, libc::SIGKILL);
        wait_for_ps_row(minictr, &store_path, E2E_IMAGE, qemu_pid, "stale")?;
        Ok(CompletedProcess {
            pid: spawned.pid,
            status,
            stdout: stdout?,
            stderr: stderr?,
        })
    })();
    let elapsed = started.elapsed();
    if let Some(pid) = qemu_pid {
        let _ = signal_process(pid, libc::SIGKILL);
    }
    // crashが残したpayload directoryはharnessが除去してから残留検査へ。
    remove_stray_payloads(&payload_before);
    let qemu_after = check_case_leftovers(&qemu_before, &payload_before, store, &store_path)?;
    let completed = outcome?;
    Ok(CaseReport {
        minictr_pid: completed.pid,
        qemu_before,
        qemu_after,
        elapsed,
        status: completed.status.code(),
        stdout: completed.stdout,
        stderr: completed.stderr,
    })
}

/// detached runの契約: `run --detach`はguest Readyを確認してからinstance
/// idだけを出力して終了し、QEMUはhostの後も生き続ける。`stop`はそのidを
/// echoし、QEMUとpayloadとstate fileを回収する。
fn run_detached_path(minictr: &Path, kernel: &Path) -> Result<CaseReport, E2EError> {
    let store = prepare_store(&spin_elf_bytes())?;
    let store_path = store.path.clone();
    let qemu_before = qemu_pids()?;
    let payload_before = payload_temp_leftovers();
    let started = Instant::now();
    let mut qemu_pid = None;
    let outcome = (|| {
        let completed = run_minictr_with_extra_args(
            minictr,
            &store.path,
            kernel,
            HAPPY_PATH_TIMEOUT_MS,
            E2E_IMAGE,
            &[OsString::from("--detach")],
        )?;
        if !completed.status.success() {
            return Err(E2EError::UnexpectedRun {
                case: "detached run exit",
                expected: "exit 0 with an instance id".to_owned(),
                actual: format!(
                    "status {:?} (stderr: {})",
                    completed.status.code(),
                    String::from_utf8_lossy(&completed.stderr)
                ),
            });
        }
        // stdoutはid一行だけである。`i-<pid>`の形と、psがliveを示すことを
        // 検査する。
        let id = String::from_utf8_lossy(&completed.stdout).trim().to_owned();
        let pid = id
            .strip_prefix("i-")
            .and_then(|digits| digits.parse::<u32>().ok())
            .filter(|pid| id == format!("i-{pid}"));
        let Some(pid) = pid else {
            return Err(E2EError::UnexpectedRun {
                case: "detached run output",
                expected: "a bare i-<pid> instance id".to_owned(),
                actual: format!(
                    "stdout: {:?}, stderr: {}",
                    String::from_utf8_lossy(&completed.stdout),
                    String::from_utf8_lossy(&completed.stderr)
                ),
            });
        };
        qemu_pid = Some(pid);
        wait_for_ps_row(minictr, &store_path, E2E_IMAGE, pid, "live")?;
        // `stop`はidをechoして0で終わる。QEMUはorphanとしてlaunchdに
        // reapされるため、stop内の消失待ちは実経路どおりに動く。
        let stop_args = [
            OsString::from("stop"),
            OsString::from("--store"),
            store_path.as_os_str().to_owned(),
            OsString::from(&id),
        ];
        let stopped = run_with_timeout(minictr, &stop_args, None, &[], COMMAND_TIMEOUT)?;
        if !stopped.status.success() || String::from_utf8_lossy(&stopped.stdout).trim() != id {
            return Err(E2EError::UnexpectedRun {
                case: "detached stop",
                expected: format!("exit 0 echoing {id}"),
                actual: format!(
                    "status {:?} (stdout: {:?}, stderr: {})",
                    stopped.status.code(),
                    String::from_utf8_lossy(&stopped.stdout),
                    String::from_utf8_lossy(&stopped.stderr)
                ),
            });
        }
        // state fileが消えた後はps行も消える。QEMU自体はstopがESRCHまで
        // 待った時点で既に死んでいる。
        let ps = run_with_timeout(
            minictr,
            &[
                OsString::from("ps"),
                OsString::from("--store"),
                store_path.as_os_str().to_owned(),
            ],
            None,
            &[],
            COMMAND_TIMEOUT,
        )?;
        if String::from_utf8_lossy(&ps.stdout)
            .lines()
            .any(|line| line.starts_with(&id))
        {
            return Err(E2EError::UnexpectedRun {
                case: "detached post-stop ps",
                expected: "no instance rows".to_owned(),
                actual: format!("ps output: {}", String::from_utf8_lossy(&ps.stdout)),
            });
        }
        Ok(completed)
    })();
    let elapsed = started.elapsed();
    if let Some(pid) = qemu_pid {
        let _ = signal_process(pid, libc::SIGKILL);
    }
    remove_stray_payloads(&payload_before);
    let qemu_after = check_case_leftovers(&qemu_before, &payload_before, store, &store_path)?;
    let completed = outcome?;
    Ok(CaseReport {
        minictr_pid: completed.pid,
        qemu_before,
        qemu_after,
        elapsed,
        status: completed.status.code(),
        stdout: completed.stdout,
        stderr: completed.stderr,
    })
}

/// detached exitの契約: detached QEMUにはsupervisorが居ないためguestの
/// Exit frameは誰も読まず、guestの終了でkernelがQEMUを止める。`ps`は
/// 残ったstate fileを`stale`と出し、`stop`はidをechoしてstate fileだけを
/// 回収する。
fn run_detached_exit_path(
    minictr: &Path,
    kernel: &Path,
    workspace: &Path,
) -> Result<CaseReport, E2EError> {
    let elf = workspace.join(GUEST_HELLO_ELF);
    if !elf.is_file() {
        return Err(E2EError::MissingGuestElf(elf));
    }
    let store = TempStore::empty();
    run_image_build(minictr, &store.path, &elf)?;
    detached_exit_case(minictr, kernel, store)
}

/// manifest v2の`run --detach`。2つのhello imageがともに終わるとkernelが
/// QEMUを止め、v1と同じくstale行を`stop`で回収できる。
fn run_multi_detached_exit_path(minictr: &Path, kernel: &Path) -> Result<CaseReport, E2EError> {
    let store = TempStore::with_bundle(&multi_hello_bundle()?)?;
    detached_exit_case(minictr, kernel, store)
}

/// `store`の`E2E_IMAGE`をdetachedで起動し、guestの終了でstaleになった行を
/// `stop`で回収する。storeはこの関数が消す。
fn detached_exit_case(
    minictr: &Path,
    kernel: &Path,
    store: TempStore,
) -> Result<CaseReport, E2EError> {
    let store_path = store.path.clone();
    let qemu_before = qemu_pids()?;
    let payload_before = payload_temp_leftovers();
    let started = Instant::now();
    let mut qemu_pid = None;
    let outcome = (|| {
        let completed = run_minictr_with_extra_args(
            minictr,
            &store.path,
            kernel,
            HAPPY_PATH_TIMEOUT_MS,
            E2E_IMAGE,
            &[OsString::from("--detach")],
        )?;
        if !completed.status.success() {
            return Err(E2EError::UnexpectedRun {
                case: "detached exit run exit",
                expected: "exit 0 with an instance id".to_owned(),
                actual: format!(
                    "status {:?} (stderr: {})",
                    completed.status.code(),
                    String::from_utf8_lossy(&completed.stderr)
                ),
            });
        }
        let id = String::from_utf8_lossy(&completed.stdout).trim().to_owned();
        let pid = id
            .strip_prefix("i-")
            .and_then(|digits| digits.parse::<u32>().ok())
            .filter(|pid| id == format!("i-{pid}"));
        let Some(pid) = pid else {
            return Err(E2EError::UnexpectedRun {
                case: "detached exit run output",
                expected: "a bare i-<pid> instance id".to_owned(),
                actual: format!(
                    "stdout: {:?}, stderr: {}",
                    String::from_utf8_lossy(&completed.stdout),
                    String::from_utf8_lossy(&completed.stderr)
                ),
            });
        };
        qemu_pid = Some(pid);
        // guestは即座に終了し、kernelがQEMUを止める。state fileは残るため、
        // ps行はliveからstaleへ変わる。
        wait_for_ps_row(minictr, &store_path, E2E_IMAGE, pid, "stale")?;
        // QEMUは既に死んでいるため、`stop`はstate fileの回収だけを行い、
        // idをechoして0で終わる。
        let stop_args = [
            OsString::from("stop"),
            OsString::from("--store"),
            store_path.as_os_str().to_owned(),
            OsString::from(&id),
        ];
        let stopped = run_with_timeout(minictr, &stop_args, None, &[], COMMAND_TIMEOUT)?;
        if !stopped.status.success() || String::from_utf8_lossy(&stopped.stdout).trim() != id {
            return Err(E2EError::UnexpectedRun {
                case: "detached exit stop",
                expected: format!("exit 0 echoing {id}"),
                actual: format!(
                    "status {:?} (stdout: {:?}, stderr: {})",
                    stopped.status.code(),
                    String::from_utf8_lossy(&stopped.stdout),
                    String::from_utf8_lossy(&stopped.stderr)
                ),
            });
        }
        let ps = run_with_timeout(
            minictr,
            &[
                OsString::from("ps"),
                OsString::from("--store"),
                store_path.as_os_str().to_owned(),
            ],
            None,
            &[],
            COMMAND_TIMEOUT,
        )?;
        if String::from_utf8_lossy(&ps.stdout)
            .lines()
            .any(|line| line.starts_with(&id))
        {
            return Err(E2EError::UnexpectedRun {
                case: "detached exit post-stop ps",
                expected: "no instance rows".to_owned(),
                actual: format!("ps output: {}", String::from_utf8_lossy(&ps.stdout)),
            });
        }
        Ok(completed)
    })();
    let elapsed = started.elapsed();
    if let Some(pid) = qemu_pid {
        let _ = signal_process(pid, libc::SIGKILL);
    }
    remove_stray_payloads(&payload_before);
    let qemu_after = check_case_leftovers(&qemu_before, &payload_before, store, &store_path)?;
    let completed = outcome?;
    Ok(CaseReport {
        minictr_pid: completed.pid,
        qemu_before,
        qemu_after,
        elapsed,
        status: completed.status.code(),
        stdout: completed.stdout,
        stderr: completed.stderr,
    })
}

/// stdin転送経路。`guest-echo`へpipeしたbinary入力がそのままstdoutへ戻り、
/// EOF後にguestが42で終わることを検証する。入力はkernel stagingの4 KiBを
/// 跨ぐ長さにして、複数`STDIN` frameへの分割を兼ねて検査する。二回目の
/// 実行では空入力だけを送り、即座のEOFでも同じ終了codeになることを見る。
fn run_stdin_echo_path(
    minictr: &Path,
    kernel: &Path,
    workspace: &Path,
) -> Result<CaseReport, E2EError> {
    let elf = workspace.join(GUEST_ECHO_ELF);
    if !elf.is_file() {
        return Err(E2EError::MissingGuestElf(elf));
    }
    let store = TempStore::empty();
    let args = minictr_build_args(&store.path, E2E_ECHO_IMAGE, &elf);
    run_checked(minictr, &args, None, &[], COMMAND_TIMEOUT)?;

    // 0x00-0xFAを一周するbinary byte列。UTF-8としては不正な並びを含み、
    // テキスト扱いされないことも同時に確認する。
    let mut input = vec![0_u8; 10 * 1024 + 7];
    for (index, byte) in input.iter_mut().enumerate() {
        *byte = (index % 251) as u8;
    }
    let report = run_case_stdin(minictr, store, kernel, HAPPY_PATH_TIMEOUT_MS, &input)?;

    if report.status != Some(E2E_EXIT_CODE) {
        return Err(E2EError::UnexpectedRun {
            case: "stdin echo exit code",
            expected: format!("exit {}", E2E_EXIT_CODE),
            actual: format!(
                "status {:?} (stderr: {})",
                report.status,
                String::from_utf8_lossy(&report.stderr)
            ),
        });
    }
    if report.stdout != input {
        return Err(E2EError::UnexpectedRun {
            case: "stdin echo stdout",
            expected: format!("{} echoed bytes", input.len()),
            actual: format!(
                "{} bytes {:?}",
                report.stdout.len(),
                &report.stdout[..report.stdout.len().min(64)]
            ),
        });
    }
    if !report.stderr.is_empty() {
        return Err(E2EError::UnexpectedRun {
            case: "stdin echo stderr",
            expected: "no stderr output".to_owned(),
            actual: format!("{:?}", report.stderr),
        });
    }

    // 空入力のEOFだけでも同じ終了codeへ辿り着くことを確認する。
    let store = TempStore::empty();
    let args = minictr_build_args(&store.path, E2E_ECHO_IMAGE, &elf);
    run_checked(minictr, &args, None, &[], COMMAND_TIMEOUT)?;
    let empty = run_case_stdin(minictr, store, kernel, HAPPY_PATH_TIMEOUT_MS, &[])?;
    if empty.status != Some(E2E_EXIT_CODE) || !empty.stdout.is_empty() {
        return Err(E2EError::UnexpectedRun {
            case: "stdin echo empty input",
            expected: format!("exit {} with no output", E2E_EXIT_CODE),
            actual: format!(
                "status {:?}, {} stdout bytes (stderr: {})",
                empty.status,
                empty.stdout.len(),
                String::from_utf8_lossy(&empty.stderr)
            ),
        });
    }
    Ok(report)
}

/// stdin bytesを`minictr run`へpipeし、cleanupまで検証する`run_case_in_store`
/// のstdin版。
fn run_case_stdin(
    minictr: &Path,
    store: TempStore,
    kernel: &Path,
    timeout_ms: &str,
    input: &[u8],
) -> Result<CaseReport, E2EError> {
    let store_path = store.path.clone();
    let qemu_before = qemu_pids()?;
    let payload_before = payload_temp_leftovers();
    let started = Instant::now();
    let args = minictr_run_args(&store.path, kernel, timeout_ms, E2E_ECHO_IMAGE);
    let outcome = run_with_timeout_stdin(
        minictr,
        &args,
        None,
        &[],
        Some(input.to_vec()),
        QEMU_RUN_TIMEOUT,
    );
    let elapsed = started.elapsed();
    let qemu_after = check_case_leftovers(&qemu_before, &payload_before, store, &store_path)?;
    let completed = outcome?;
    Ok(CaseReport {
        minictr_pid: completed.pid,
        qemu_before,
        qemu_after,
        elapsed,
        status: completed.status.code(),
        stdout: completed.stdout,
        stderr: completed.stderr,
    })
}

/// stress節の開始時に取るhost snapshot。各iteration後と節の終わりに、
/// QEMUとpayload directoryの差分が無いことを確認する。
struct StressBaseline {
    qemu: Vec<u32>,
    payload: Vec<PathBuf>,
}

fn stress_baseline() -> Result<StressBaseline, E2EError> {
    Ok(StressBaseline {
        qemu: qemu_pids()?,
        payload: payload_temp_leftovers(),
    })
}

/// snapshot以降に増えたQEMUとpayload directoryを両方報告する。
/// QEMUの掃除に失敗してもpayload側の残留も見るため、失敗はまとめて拾う。
fn check_stress_leftovers(baseline: &StressBaseline) -> Result<(), E2EError> {
    let mut failure: Option<E2EError> = None;
    let mut check = |result: Result<(), E2EError>| {
        if failure.is_none() {
            failure = result.err();
        }
    };
    match qemu_pids() {
        Ok(pids) => check(check_no_new_qemu(&baseline.qemu, &pids)),
        Err(error) => check(Err(error)),
    }
    check(check_no_leftovers(&baseline.payload));
    match failure {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// scenario名とiteration番号つきで失敗を包み、成功時は値をそのまま返す。
fn stress_iter<T>(
    scenario: &'static str,
    iteration: usize,
    result: Result<T, E2EError>,
) -> Result<T, E2EError> {
    result.map_err(|source| E2EError::StressIteration {
        scenario,
        iteration,
        source: Box::new(source),
    })
}

/// stress節用の共有store。正常終了する`hello`と回転する`spin`の二tagを
/// 登録し、全scenarioが同じstore (と同じ`run/` state directory) を使う。
fn stress_store(hello_elf: &[u8]) -> Result<TempStore, E2EError> {
    let store = TempStore::empty();
    let inner = minicontainer_bundle::Store::new(&store.path)
        .map_err(|error| E2EError::Store(error.to_string()))?;
    for (tag, bytes) in [
        (E2E_IMAGE, hello_bundle_bytes(hello_elf)?),
        (
            E2E_SPIN_IMAGE,
            bundle_bytes(E2E_SPIN_IMAGE, &spin_elf_bytes())?,
        ),
    ] {
        let digest = inner
            .import(&bytes)
            .map_err(|error| E2EError::Store(error.to_string()))?;
        inner
            .tag(tag, digest)
            .map_err(|error| E2EError::Store(error.to_string()))?;
    }
    Ok(store)
}

/// 正常終了するguestを1回runし、exit 42を確認する。
fn stress_foreground_once(minictr: &Path, store: &Path, kernel: &Path) -> Result<(), E2EError> {
    let completed = run_minictr(minictr, store, kernel, HAPPY_PATH_TIMEOUT_MS, E2E_IMAGE)?;
    if completed.status.code() != Some(E2E_EXIT_CODE) {
        return Err(E2EError::UnexpectedRun {
            case: "stress foreground exit code",
            expected: format!("exit {E2E_EXIT_CODE}"),
            actual: format!(
                "status {:?} (stderr: {})",
                completed.status.code(),
                String::from_utf8_lossy(&completed.stderr)
            ),
        });
    }
    Ok(())
}

/// timeoutで打ち切られるspin guestを1回runし、125を確認する。
fn stress_timeout_once(minictr: &Path, store: &Path, kernel: &Path) -> Result<(), E2EError> {
    let completed = run_minictr(minictr, store, kernel, SPIN_TIMEOUT_MS, E2E_SPIN_IMAGE)?;
    if completed.status.code() != Some(125) {
        return Err(E2EError::UnexpectedRun {
            case: "stress timeout exit code",
            expected: "exit 125".to_owned(),
            actual: format!(
                "status {:?} (stderr: {})",
                completed.status.code(),
                String::from_utf8_lossy(&completed.stderr)
            ),
        });
    }
    Ok(())
}

/// 回転中のrunへsignalを1回送り、125とsignal名の診断を確認する。
fn stress_signal_once(
    minictr: &Path,
    store: &Path,
    kernel: &Path,
    qemu_before: &[u32],
    signal_name: &'static str,
    send: impl FnOnce(u32) -> io::Result<()>,
) -> Result<(), E2EError> {
    let spawned = spawn_minictr(
        minictr,
        store,
        kernel,
        HAPPY_PATH_TIMEOUT_MS,
        E2E_SPIN_IMAGE,
    )?;
    let outcome = (|| {
        let spawned = wait_for_qemu_boot(spawned, qemu_before)?;
        thread::sleep(INTERRUPT_SETTLE);
        let spawned = assert_minictr_running(spawned)?;
        if let Err(error) = send(spawned.pid) {
            let failure = E2EError::Command {
                command: format!("send {signal_name} to minictr {}", spawned.pid),
                message: error.to_string(),
            };
            terminate_spawned(spawned);
            return Err(failure);
        }
        wait_for_exit(spawned, INTERRUPT_EXIT_TIMEOUT)
    })();
    let completed = outcome?;
    if completed.status.code() != Some(125)
        || !String::from_utf8_lossy(&completed.stderr)
            .contains(&format!("run interrupted by {signal_name}"))
    {
        return Err(E2EError::UnexpectedRun {
            case: "stress signal exit",
            expected: format!("exit 125 with a {signal_name} diagnostic"),
            actual: format!(
                "status {:?} (stderr: {})",
                completed.status.code(),
                String::from_utf8_lossy(&completed.stderr)
            ),
        });
    }
    Ok(())
}

/// detached runを1回行い、`stop`で回収する。失敗経路でもQEMUを孤児に
/// しないため、判明したpidは必ずSIGKILLで落とす。
fn stress_detach_once(minictr: &Path, store: &Path, kernel: &Path) -> Result<(), E2EError> {
    let mut qemu_pid = None;
    let result = (|| {
        let completed = run_minictr_with_extra_args(
            minictr,
            store,
            kernel,
            HAPPY_PATH_TIMEOUT_MS,
            E2E_SPIN_IMAGE,
            &[OsString::from("--detach")],
        )?;
        if !completed.status.success() {
            return Err(E2EError::UnexpectedRun {
                case: "stress detach run",
                expected: "exit 0 with an instance id".to_owned(),
                actual: format!(
                    "status {:?} (stderr: {})",
                    completed.status.code(),
                    String::from_utf8_lossy(&completed.stderr)
                ),
            });
        }
        let id = String::from_utf8_lossy(&completed.stdout).trim().to_owned();
        let pid = id
            .strip_prefix("i-")
            .and_then(|digits| digits.parse::<u32>().ok())
            .filter(|pid| id == format!("i-{pid}"));
        let Some(pid) = pid else {
            return Err(E2EError::UnexpectedRun {
                case: "stress detach output",
                expected: "a bare i-<pid> instance id".to_owned(),
                actual: format!(
                    "stdout: {:?}, stderr: {}",
                    String::from_utf8_lossy(&completed.stdout),
                    String::from_utf8_lossy(&completed.stderr)
                ),
            });
        };
        qemu_pid = Some(pid);
        wait_for_ps_row(minictr, store, E2E_SPIN_IMAGE, pid, "live")?;
        let stop_args = [
            OsString::from("stop"),
            OsString::from("--store"),
            store.as_os_str().to_owned(),
            OsString::from(&id),
        ];
        let stopped = run_with_timeout(minictr, &stop_args, None, &[], COMMAND_TIMEOUT)?;
        if !stopped.status.success() || String::from_utf8_lossy(&stopped.stdout).trim() != id {
            return Err(E2EError::UnexpectedRun {
                case: "stress detach stop",
                expected: format!("exit 0 echoing {id}"),
                actual: format!(
                    "status {:?} (stdout: {:?}, stderr: {})",
                    stopped.status.code(),
                    String::from_utf8_lossy(&stopped.stdout),
                    String::from_utf8_lossy(&stopped.stderr)
                ),
            });
        }
        Ok(())
    })();
    if let Some(pid) = qemu_pid {
        let _ = signal_process(pid, libc::SIGKILL);
    }
    result
}

/// `minictr`をSIGKILLしてhost crashを真似し、孤児QEMUも落としたあと
/// `stop`がstale instanceを回収することを1回確認する。
fn stress_crash_once(
    minictr: &Path,
    store: &Path,
    kernel: &Path,
    qemu_before: &[u32],
) -> Result<(), E2EError> {
    let spawned = spawn_minictr(
        minictr,
        store,
        kernel,
        HAPPY_PATH_TIMEOUT_MS,
        E2E_SPIN_IMAGE,
    )?;
    let mut qemu_pid = None;
    let result = (|| {
        let mut spawned = wait_for_qemu_boot(spawned, qemu_before)?;
        let pid = match qemu_pids() {
            Ok(pids) => pids.into_iter().find(|pid| !qemu_before.contains(pid)),
            Err(error) => {
                terminate_spawned(spawned);
                return Err(error);
            }
        };
        let Some(pid) = pid else {
            terminate_spawned(spawned);
            return Err(E2EError::UnexpectedRun {
                case: "stress crash QEMU discovery",
                expected: "a freshly booted QEMU pid".to_owned(),
                actual: "no new QEMU process".to_owned(),
            });
        };
        qemu_pid = Some(pid);
        if let Err(error) = wait_for_ps_row(minictr, store, E2E_SPIN_IMAGE, pid, "live") {
            terminate_spawned(spawned);
            let _ = signal_process(pid, libc::SIGKILL);
            return Err(error);
        }
        if let Err(error) = signal_process(spawned.pid, libc::SIGKILL) {
            let failure = E2EError::Command {
                command: format!("send SIGKILL to minictr {}", spawned.pid),
                message: error.to_string(),
            };
            terminate_spawned(spawned);
            let _ = signal_process(pid, libc::SIGKILL);
            return Err(failure);
        }
        if let Err(error) = spawned.child.wait() {
            let failure = E2EError::Command {
                command: spawned.command_line.clone(),
                message: error.to_string(),
            };
            let _ = signal_process(pid, libc::SIGKILL);
            return Err(failure);
        }
        let _ = join_reader(spawned.stdout_reader, &spawned.command_line);
        let _ = join_reader(spawned.stderr_reader, &spawned.command_line);
        // 孤児QEMUを落としてinstanceをstaleへ倒し、記録された回復経路
        // (`stop`)でpayloadとstateを回収する。
        let _ = signal_process(pid, libc::SIGKILL);
        wait_for_ps_row(minictr, store, E2E_SPIN_IMAGE, pid, "stale")?;
        let id = format!("i-{pid}");
        let stop_args = [
            OsString::from("stop"),
            OsString::from("--store"),
            store.as_os_str().to_owned(),
            OsString::from(&id),
        ];
        let stopped = run_with_timeout(minictr, &stop_args, None, &[], COMMAND_TIMEOUT)?;
        if !stopped.status.success() || String::from_utf8_lossy(&stopped.stdout).trim() != id {
            return Err(E2EError::UnexpectedRun {
                case: "stress crash stop",
                expected: format!("exit 0 echoing {id}"),
                actual: format!(
                    "status {:?} (stdout: {:?}, stderr: {})",
                    stopped.status.code(),
                    String::from_utf8_lossy(&stopped.stdout),
                    String::from_utf8_lossy(&stopped.stderr)
                ),
            });
        }
        Ok(())
    })();
    if let Some(pid) = qemu_pid {
        let _ = signal_process(pid, libc::SIGKILL);
    }
    result
}

/// 共有storeの`run/`にinstance state fileが残っていないことを確認する。
fn check_no_state_files(store: &Path) -> Result<(), E2EError> {
    let mut stray: Vec<PathBuf> = std::fs::read_dir(store.join("run"))
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| {
                    path.file_name()
                        .map(|name| name.to_string_lossy().ends_with(".state"))
                        .unwrap_or(false)
                })
                .collect()
        })
        .unwrap_or_default();
    stray.sort();
    if stray.is_empty() {
        return Ok(());
    }
    let names: Vec<String> = stray
        .iter()
        .map(|path| path.display().to_string())
        .collect();
    Err(E2EError::Store(format!(
        "instance state files remain: {}",
        names.join(", ")
    )))
}

/// `minictr ps`がinstance行を一つも出さないことを確認する。
fn check_ps_rows_empty(minictr: &Path, store: &Path) -> Result<(), E2EError> {
    let args = [
        OsString::from("ps"),
        OsString::from("--store"),
        store.as_os_str().to_owned(),
    ];
    let ps = run_with_timeout(minictr, &args, None, &[], COMMAND_TIMEOUT)?;
    let text = String::from_utf8_lossy(&ps.stdout);
    if !ps.status.success() || text.lines().any(|line| line.starts_with("i-")) {
        return Err(E2EError::UnexpectedRun {
            case: "stress final ps",
            expected: "no instance rows".to_owned(),
            actual: format!(
                "status {:?}, ps output: {}",
                ps.status.code(),
                text.trim_end()
            ),
        });
    }
    Ok(())
}

/// 反復起動・timeout・signal・detach・crashの各scenarioを共有storeへ
/// bounded回だけ実行する。短いguestのdetached終了は独立storeで反復し、
/// READY通知とQEMU終了の競合も検査する。共有storeの累積漏れを見るため、
/// instance stateとps行は節の終わりにまとめて検査し、各iterationでは
/// QEMUとpayloadの残留をiteration番号つきで報告する。
fn run_stress(minictr: &Path, kernel: &Path, workspace: &Path) -> Result<String, E2EError> {
    let elf = workspace.join(GUEST_HELLO_ELF);
    let hello_elf = std::fs::read(&elf).map_err(|_| E2EError::MissingGuestElf(elf.clone()))?;
    let store = stress_store(&hello_elf)?;
    let store_path = store.path.clone();
    let baseline = stress_baseline()?;
    let started = Instant::now();

    for iteration in 0..STRESS_RUN_ITERS {
        let outcome = stress_foreground_once(minictr, &store_path, kernel)
            .and_then(|()| check_stress_leftovers(&baseline));
        stress_iter("foreground", iteration, outcome)?;
    }
    for iteration in 0..STRESS_TIMEOUT_ITERS {
        let outcome = stress_timeout_once(minictr, &store_path, kernel)
            .and_then(|()| check_stress_leftovers(&baseline));
        stress_iter("timeout", iteration, outcome)?;
    }
    for iteration in 0..STRESS_SIGNAL_ITERS {
        let outcome = stress_signal_once(
            minictr,
            &store_path,
            kernel,
            &baseline.qemu,
            "SIGINT",
            |pid| signal_process_group(pid, libc::SIGINT),
        )
        .and_then(|()| check_stress_leftovers(&baseline));
        stress_iter("SIGINT", iteration, outcome)?;
    }
    for iteration in 0..STRESS_SIGNAL_ITERS {
        let outcome = stress_signal_once(
            minictr,
            &store_path,
            kernel,
            &baseline.qemu,
            "SIGTERM",
            |pid| signal_process(pid, libc::SIGTERM),
        )
        .and_then(|()| check_stress_leftovers(&baseline));
        stress_iter("SIGTERM", iteration, outcome)?;
    }
    for iteration in 0..STRESS_DETACH_ITERS {
        let outcome = stress_detach_once(minictr, &store_path, kernel)
            .and_then(|()| check_stress_leftovers(&baseline));
        stress_iter("detach", iteration, outcome)?;
    }
    for iteration in 0..STRESS_DETACH_EXIT_ITERS {
        let outcome = run_detached_exit_path(minictr, kernel, workspace)
            .and_then(|_| check_stress_leftovers(&baseline));
        stress_iter("detached exit", iteration, outcome)?;
    }
    for iteration in 0..STRESS_CRASH_ITERS {
        let outcome = stress_crash_once(minictr, &store_path, kernel, &baseline.qemu)
            .and_then(|()| check_stress_leftovers(&baseline));
        stress_iter("crash", iteration, outcome)?;
    }

    check_no_state_files(&store_path)?;
    check_ps_rows_empty(minictr, &store_path)?;
    check_stress_leftovers(&baseline)?;
    drop(store);
    if store_path.exists() {
        return Err(E2EError::Store(format!(
            "stress store was not removed: {}",
            store_path.display()
        )));
    }
    let total = STRESS_RUN_ITERS
        + STRESS_TIMEOUT_ITERS
        + 2 * STRESS_SIGNAL_ITERS
        + STRESS_DETACH_ITERS
        + STRESS_DETACH_EXIT_ITERS
        + STRESS_CRASH_ITERS;
    Ok(format!(
        "{total} iterations in {:.1}s",
        started.elapsed().as_secs_f64()
    ))
}

/// `minictr ps`が`qemu_pid`の行を`status`で表示するまでpollする。QEMUの
/// 登録と死亡の観測には僅かな遅れがあるため、即時確認ではなく期限付きで
/// 待つ。
fn wait_for_ps_row(
    minictr: &Path,
    store: &Path,
    image: &str,
    qemu_pid: u32,
    status: &str,
) -> Result<(), E2EError> {
    let deadline = Instant::now() + INTERRUPT_BOOT_TIMEOUT;
    let expected = format!("i-{qemu_pid}\t{qemu_pid}\t{image}\t{status}\t");
    let args = [
        OsString::from("ps"),
        OsString::from("--store"),
        store.as_os_str().to_owned(),
    ];
    loop {
        // deadline到達時点では直前のpollが必ず成功しているため、最後のps
        // 出力をそのまま診断へ載せられる。
        let text = match run_with_timeout(minictr, &args, None, &[], COMMAND_TIMEOUT) {
            Ok(completed) if completed.status.success() => {
                String::from_utf8_lossy(&completed.stdout).into_owned()
            }
            Ok(completed) => {
                return Err(E2EError::UnexpectedRun {
                    case: "crash-path ps exit code",
                    expected: "a successful minictr ps".to_owned(),
                    actual: format!(
                        "status {:?} (stderr: {})",
                        completed.status.code(),
                        String::from_utf8_lossy(&completed.stderr)
                    ),
                });
            }
            Err(error) => return Err(error),
        };
        if text.lines().any(|line| line.starts_with(&expected)) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(E2EError::UnexpectedRun {
                case: "crash-path ps row",
                expected: format!("a {status} i-{qemu_pid} row within the E2E limit"),
                actual: format!("last ps output: {}", text.trim_end()),
            });
        }
        thread::sleep(POLL_INTERVAL);
    }
}

/// crash経路が残したpayload directoryを除去する。`before`に無かった
/// `minicontainer-run-*`だけを消し、検査前のbaselineを汚さない。
fn remove_stray_payloads(before: &[PathBuf]) {
    for path in payload_temp_leftovers() {
        if !before.contains(&path) {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

fn minictr_run_args(store: &Path, kernel: &Path, timeout_ms: &str, image: &str) -> Vec<OsString> {
    vec![
        OsString::from("run"),
        OsString::from("--store"),
        store.as_os_str().to_owned(),
        OsString::from("--kernel"),
        kernel.as_os_str().to_owned(),
        OsString::from("--timeout-ms"),
        OsString::from(timeout_ms),
        OsString::from(image),
    ]
}

fn run_minictr(
    minictr: &Path,
    store: &Path,
    kernel: &Path,
    timeout_ms: &str,
    image: &str,
) -> Result<CompletedProcess, E2EError> {
    run_minictr_with_extra_args(minictr, store, kernel, timeout_ms, image, &[])
}

fn run_minictr_with_extra_args(
    minictr: &Path,
    store: &Path,
    kernel: &Path,
    timeout_ms: &str,
    image: &str,
    extra: &[OsString],
) -> Result<CompletedProcess, E2EError> {
    let mut args = minictr_run_args(store, kernel, timeout_ms, image);
    let image_at = args.len() - 1;
    args.splice(image_at..image_at, extra.iter().cloned());
    run_with_timeout(minictr, &args, None, &[], QEMU_RUN_TIMEOUT)
}

/// `minictr run`を自groupのleaderとして起動し、待たずに返す。signalを
/// 送ってから終了を観測する経路が使う。
fn spawn_minictr(
    minictr: &Path,
    store: &Path,
    kernel: &Path,
    timeout_ms: &str,
    image: &str,
) -> Result<SpawnedChild, E2EError> {
    spawn_in_own_group(
        minictr,
        &minictr_run_args(store, kernel, timeout_ms, image),
        None,
        &[],
        None,
    )
}

/// 起動済みの子を期限まで待つ。期限切れではgroupへSIGKILLを送って回収し、
/// 残骸を残さずにtimeout errorを返す。
fn wait_for_exit(
    mut spawned: SpawnedChild,
    timeout: Duration,
) -> Result<CompletedProcess, E2EError> {
    let deadline = Instant::now() + timeout;
    loop {
        match spawned.child.try_wait() {
            Ok(Some(status)) => {
                let stdout = join_reader(spawned.stdout_reader, &spawned.command_line)?;
                let stderr = join_reader(spawned.stderr_reader, &spawned.command_line)?;
                return Ok(CompletedProcess {
                    pid: spawned.pid,
                    status,
                    stdout,
                    stderr,
                });
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = signal_process_group(spawned.pid, libc::SIGKILL);
                    let _ = spawned.child.kill();
                    let _ = spawned.child.wait();
                    join_reader(spawned.stdout_reader, &spawned.command_line).ok();
                    join_reader(spawned.stderr_reader, &spawned.command_line).ok();
                    return Err(E2EError::TimedOut {
                        command: spawned.command_line,
                    });
                }
                thread::sleep(POLL_INTERVAL);
            }
            Err(error) => {
                let _ = signal_process_group(spawned.pid, libc::SIGKILL);
                let _ = spawned.child.kill();
                let _ = spawned.child.wait();
                join_reader(spawned.stdout_reader, &spawned.command_line).ok();
                join_reader(spawned.stderr_reader, &spawned.command_line).ok();
                return Err(E2EError::Command {
                    command: spawned.command_line,
                    message: error.to_string(),
                });
            }
        }
    }
}

/// 終了した外部commandの出力。
#[derive(Debug)]
struct CompletedProcess {
    /// 観測した子process ID。transcriptへ記録する。
    pid: u32,
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

/// 外部commandを起動し、両pipeをreader threadで並行drainしながら終了を待つ。
///
/// 先に終了だけを待つ実装は、pipe buffer (通常64 KiB) が埋まると子がblock
/// してdeadlockする。子は自前のUnix process groupのleaderとして起動するた
/// め、timeout時とwait error時はgroup全体へsignalしてから直接の子をkill・
/// wait・joinする。`minictr`が残したQEMUのような孫processもorphan化しない。
/// 自groupのleaderとして起動した子と、その出力をdrainするreader。
struct SpawnedChild {
    child: Child,
    pid: u32,
    stdout_reader: thread::JoinHandle<io::Result<Vec<u8>>>,
    stderr_reader: thread::JoinHandle<io::Result<Vec<u8>>>,
    command_line: String,
}

/// commandを自前のprocess groupのleaderとして起動し、両pipeのdrainを
/// 始める。group宛のsignalはharnessへ届かず、子の子孫まで届く。
///
/// `stdin_data`があるときは子のstdinをpipeへ向け、writer threadがbytesを
/// 書き切ってから閉じる (guest側EOF)。`None`ではstdinを`/dev/null`へ向け、
/// 非TTY入力として即座にEOFが届く — xtaskのstdin継承に依存しない決定的な
/// 入力にするためである。
fn spawn_in_own_group(
    program: impl AsRef<OsStr>,
    args: &[OsString],
    current_dir: Option<&Path>,
    extra_env: &[(&str, &str)],
    stdin_data: Option<Vec<u8>>,
) -> Result<SpawnedChild, E2EError> {
    use std::process::Stdio;

    let command_line = command_line(&program, args);
    let mut command = Command::new(program);
    command.args(args);
    if let Some(directory) = current_dir {
        command.current_dir(directory);
    }
    for (key, value) in extra_env {
        command.env(key, value);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
    }
    let mut child = command
        .stdin(match &stdin_data {
            Some(_) => Stdio::piped(),
            None => Stdio::null(),
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| E2EError::Command {
            command: command_line.clone(),
            message: error.to_string(),
        })?;
    if let Some(bytes) = stdin_data {
        use std::io::Write as _;
        let mut pipe = child
            .stdin
            .take()
            .expect("piped stdin must be available after spawn");
        // 子の早期終了でpipeが閉じてもharnessは失敗にしない。書き込み側の
        // threadがdropでpipeを閉じるまでがEOFの区切りである。
        thread::spawn(move || {
            let _ = pipe.write_all(&bytes);
        });
    }
    let pid = child.id();
    let stdout_pipe = child
        .stdout
        .take()
        .expect("piped stdout must be available after spawn");
    let stderr_pipe = child
        .stderr
        .take()
        .expect("piped stderr must be available after spawn");
    let stdout_reader = thread::spawn(move || read_all(stdout_pipe));
    let stderr_reader = thread::spawn(move || read_all(stderr_pipe));
    Ok(SpawnedChild {
        child,
        pid,
        stdout_reader,
        stderr_reader,
        command_line,
    })
}

fn run_with_timeout(
    program: impl AsRef<OsStr>,
    args: &[OsString],
    current_dir: Option<&Path>,
    extra_env: &[(&str, &str)],
    timeout: Duration,
) -> Result<CompletedProcess, E2EError> {
    run_with_timeout_stdin(program, args, current_dir, extra_env, None, timeout)
}

/// `run_with_timeout`にstdin bytesを供給する版。`None`は`/dev/null`。
fn run_with_timeout_stdin(
    program: impl AsRef<OsStr>,
    args: &[OsString],
    current_dir: Option<&Path>,
    extra_env: &[(&str, &str)],
    stdin_data: Option<Vec<u8>>,
    timeout: Duration,
) -> Result<CompletedProcess, E2EError> {
    let SpawnedChild {
        mut child,
        pid,
        stdout_reader,
        stderr_reader,
        command_line,
    } = spawn_in_own_group(program, args, current_dir, extra_env, stdin_data)?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let stdout = join_reader(stdout_reader, &command_line)?;
                let stderr = join_reader(stderr_reader, &command_line)?;
                return Ok(CompletedProcess {
                    pid,
                    status,
                    stdout,
                    stderr,
                });
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = signal_process_group(pid, libc::SIGKILL);
                    let _ = child.kill();
                    let _ = child.wait();
                    join_reader(stdout_reader, &command_line).ok();
                    join_reader(stderr_reader, &command_line).ok();
                    return Err(E2EError::TimedOut {
                        command: command_line,
                    });
                }
                thread::sleep(POLL_INTERVAL);
            }
            Err(error) => {
                let _ = signal_process_group(pid, libc::SIGKILL);
                let _ = child.kill();
                let _ = child.wait();
                join_reader(stdout_reader, &command_line).ok();
                join_reader(stderr_reader, &command_line).ok();
                return Err(E2EError::Command {
                    command: command_line,
                    message: error.to_string(),
                });
            }
        }
    }
}

/// harnessの子のprocess group全体へsignalを送る。子は `process_group(0)`
/// で自groupのleaderとして起動するため、PIDはPGIDと等しく、子孫 (timeout
/// した`minictr`が残したQEMUなど) まで届く。既死groupのerrorは無視する。
/// SIGKILLで止める呼び出し側は、必ず直接のkillとwaitも行う。
///
/// 外部の`kill` binaryは使わない。procpsの`kill`は`-pgid`形式をexit 0の
/// まま黙って無視し、孫processを生かしたまま残す。`kill(2)`を直接呼ぶ。
fn signal_process_group(pid: u32, signal: libc::c_int) -> io::Result<()> {
    let target = -(pid as libc::pid_t);
    // SAFETY: `kill(2)`の第一引数が負のときはprocess groupを指定する。
    // `pid`はspawn直後の子のPIDで`pid_t`に収まる。
    let result = unsafe { libc::kill(target, signal) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// harnessの子のPIDだけへsignalを送る。group宛では届かない別groupの子孫
/// (host転送を待つQEMUなど) には届かない。
fn signal_process(pid: u32, signal: libc::c_int) -> io::Result<()> {
    // SAFETY: `pid`はspawn直後の子のPIDで`pid_t`に収まる。
    let result = unsafe { libc::kill(pid as libc::pid_t, signal) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// 起動途中または待機失敗の子groupをbest effortで停止し、直接の子と
/// reader threadを回収する。
fn terminate_spawned(mut spawned: SpawnedChild) {
    let _ = signal_process_group(spawned.pid, libc::SIGKILL);
    let _ = spawned.child.kill();
    let _ = spawned.child.wait();
    join_reader(spawned.stdout_reader, &spawned.command_line).ok();
    join_reader(spawned.stderr_reader, &spawned.command_line).ok();
}

fn read_all(mut stream: impl io::Read + Send + 'static) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).map(|_| bytes)
}

fn join_reader(
    reader: thread::JoinHandle<io::Result<Vec<u8>>>,
    command_line: &str,
) -> Result<Vec<u8>, E2EError> {
    reader
        .join()
        .map_err(|_| E2EError::Command {
            command: command_line.to_owned(),
            message: "output reader panicked".to_owned(),
        })?
        .map_err(|error| E2EError::Command {
            command: command_line.to_owned(),
            message: error.to_string(),
        })
}

fn command_line(program: impl AsRef<OsStr>, args: &[OsString]) -> String {
    let arguments = args
        .iter()
        .map(|argument| argument.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ");
    format!("{} {arguments}", program.as_ref().to_string_lossy())
}

/// 外部commandを実行し、非0終了を型付きerrorへ変える。
fn run_checked(
    program: impl AsRef<OsStr>,
    args: &[OsString],
    current_dir: Option<&Path>,
    extra_env: &[(&str, &str)],
    timeout: Duration,
) -> Result<Vec<u8>, E2EError> {
    let command = command_line(&program, args);
    let completed = run_with_timeout(program, args, current_dir, extra_env, timeout)?;
    if !completed.status.success() {
        return Err(E2EError::CommandFailed {
            command,
            status: completed.status.code(),
            stdout: String::from_utf8_lossy(&completed.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&completed.stderr).into_owned(),
        });
    }
    Ok(completed.stdout)
}

/// 一時storeを所有し、drop時にdirectoryごと削除する。
struct TempStore {
    path: PathBuf,
}

impl TempStore {
    /// 公開CLIがimportする空の一時store pathを予約する。directory自体は
    /// `Store::new`が作り、`Drop`が消す。
    fn empty() -> Self {
        let path = std::env::temp_dir().join(format!(
            "minictr-e2e-store-{}-{}",
            std::process::id(),
            next_temp_id()
        ));
        Self { path }
    }

    fn with_bundle(bundle: &[u8]) -> Result<Self, E2EError> {
        let path = std::env::temp_dir().join(format!(
            "minictr-e2e-store-{}-{}",
            std::process::id(),
            next_temp_id()
        ));
        let store = minicontainer_bundle::Store::new(&path)
            .map_err(|error| E2EError::Store(error.to_string()))?;
        let digest = store
            .import(bundle)
            .map_err(|error| E2EError::Store(error.to_string()))?;
        store
            .tag(E2E_IMAGE, digest)
            .map_err(|error| E2EError::Store(error.to_string()))?;
        Ok(Self { path })
    }
}

impl Drop for TempStore {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// 一時scratch directoryを所有し、drop時に再帰削除する。失敗経路でも
/// harnessの残骸を残さないためのguardである。
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn create(prefix: &str) -> Result<Self, E2EError> {
        for _ in 0..128 {
            let path = std::env::temp_dir().join(format!(
                "{prefix}{}-{}",
                std::process::id(),
                next_temp_id()
            ));
            match std::fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(E2EError::Store(error.to_string())),
            }
        }
        Err(E2EError::Store(
            "could not allocate a unique temporary directory".to_owned(),
        ))
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

fn next_temp_id() -> u64 {
    NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed)
}

/// 実行中のrunが残した一時payload directoryを集める。
fn payload_temp_leftovers() -> Vec<PathBuf> {
    payload_temp_leftovers_in(&std::env::temp_dir())
}

fn payload_temp_leftovers_in(directory: &Path) -> Vec<PathBuf> {
    let mut leftovers = Vec::new();
    let Ok(entries) = std::fs::read_dir(directory) else {
        return leftovers;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with("minicontainer-run-") {
            leftovers.push(entry.path());
        }
    }
    leftovers.sort();
    leftovers
}

fn check_no_leftovers(before: &[PathBuf]) -> Result<(), E2EError> {
    let after = payload_temp_leftovers();
    let fresh: Vec<PathBuf> = after
        .into_iter()
        .filter(|path| !before.contains(path))
        .collect();
    if fresh.is_empty() {
        Ok(())
    } else {
        Err(E2EError::PayloadLeftover(fresh))
    }
}

/// 実行中の`qemu-system-riscv64` process IDを集める。
fn qemu_pids() -> Result<Vec<u32>, E2EError> {
    let stdout = run_checked(
        "ps",
        &[OsString::from("-eo"), OsString::from("pid,args")],
        None,
        &[],
        COMMAND_TIMEOUT,
    )?;
    Ok(parse_qemu_pids(&String::from_utf8_lossy(&stdout)))
}

fn parse_qemu_pids(text: &str) -> Vec<u32> {
    let mut pids: Vec<u32> = text
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid: u32 = fields.next()?.parse().ok()?;
            let executable = fields.next()?;
            (Path::new(executable).file_name() == Some(OsStr::new("qemu-system-riscv64")))
                .then_some(pid)
        })
        .collect();
    pids.sort_unstable();
    pids
}

/// 実行中の全process IDを集める (読み取り専用。killはしない)。
#[cfg(test)]
fn all_pids() -> Result<Vec<u32>, E2EError> {
    let stdout = run_checked(
        "ps",
        &[OsString::from("-eo"), OsString::from("pid")],
        None,
        &[],
        COMMAND_TIMEOUT,
    )?;
    Ok(String::from_utf8_lossy(&stdout)
        .split_whitespace()
        .filter_map(|field| field.parse().ok())
        .collect())
}

fn check_no_new_qemu(before: &[u32], after: &[u32]) -> Result<(), E2EError> {
    let fresh: Vec<u32> = after
        .iter()
        .copied()
        .filter(|pid| !before.contains(pid))
        .collect();
    if fresh.is_empty() {
        Ok(())
    } else {
        Err(E2EError::QemuLeftover(fresh))
    }
}

// 決定的なE2E guest ELF
//
// U-modeで`write`と`exit`だけを使う単一PT_LOADの静的RV64 ELFを手でencode
// する。loaderの検証対象となる入力であり、loader自体の複製ではない。
const ELF_ENTRY: u64 = 0x0010_0000;
const ELF_OFFSET: u64 = 0x1000;
const ELF_ALIGN: u64 = 0x1000;

/// QEMU virt `-kernel` がsupervisor binaryを配置するaddress。
const KERNEL_ENTRY: u64 = 0x8020_0000;
/// QEMU virt UART (16550互換) の送信register。
const UART_TX_OFFSET: i16 = 0;

const REG_X0: u32 = 0;
const REG_SP: u32 = 2;
const REG_T0: u32 = 5;
const REG_T1: u32 = 6;
const REG_S0: u32 = 8;
const REG_A0: u32 = 10;
const REG_A1: u32 = 11;
const REG_A2: u32 = 12;
const REG_A7: u32 = 17;

const fn lui(rd: u32, imm: u32) -> u32 {
    ((imm & 0xf_ffff) << 12) | (rd << 7) | 0x0037
}

const fn addi(rd: u32, rs1: u32, imm: i16) -> u32 {
    (((imm as u32) & 0xfff) << 20) | (rs1 << 15) | (rd << 7) | 0x0013
}

const fn sb(rs2: u32, rs1: u32, imm: i16) -> u32 {
    let imm = imm as u32;
    (((imm >> 5) & 0x7f) << 25) | (rs2 << 20) | (rs1 << 15) | ((imm & 0x1f) << 7) | 0x0023
}

const ECALL: u32 = 0x0000_0073;
const LOOP: u32 = 0x0000_006f;

/// 標準出力と標準エラー出力へ一行ずつ書き、`exit(42)`するguest。
fn hello_elf_bytes() -> Vec<u8> {
    let mut code: Vec<u32> = Vec::new();
    code.push(addi(REG_S0, REG_SP, -64));
    emit_string(&mut code, E2E_STDOUT, 0);
    emit_write(&mut code, 1, E2E_STDOUT.len());
    emit_string(&mut code, E2E_STDERR, 0);
    emit_write(&mut code, 2, E2E_STDERR.len());
    code.push(addi(REG_A0, REG_X0, E2E_EXIT_CODE as i16));
    code.push(addi(REG_A7, REG_X0, 2));
    code.push(ECALL);
    code.push(LOOP);
    build_elf(&code)
}

/// 終了せず回り続けるguest。host timeout経路の入力である。
fn spin_elf_bytes() -> Vec<u8> {
    build_elf(&[LOOP])
}

/// 1 MiBを大きく超える出力を連打してから、killされるまで回り続けるguest。
///
/// 1024 byteの`write`を1400回 (約1.37 MiB) 展開し、hostの出力合計上限に
/// 当ててからspinする。上限が効かなければhost timeoutで終わるため、E2Eの
/// 診断照合が上限の有無を判定する。分岐encodingを持ち込まず、展開した
/// `write`と末尾のspinだけで組む。
fn chatty_elf_bytes() -> Vec<u8> {
    const CHATTY_WRITES: usize = 1400;
    const CHATTY_LEN: usize = 1024;
    let mut code: Vec<u32> = Vec::new();
    code.push(addi(REG_S0, REG_SP, -(CHATTY_LEN as i16)));
    emit_string(&mut code, &[b'O'; CHATTY_LEN], 0);
    for _ in 0..CHATTY_WRITES {
        emit_write(&mut code, 1, CHATTY_LEN);
    }
    code.push(LOOP);
    build_elf(&code)
}

/// 不正control headerをUARTへ直接書く最小supervisor kernel。
///
/// miniOSを経由せずQEMU `-kernel` で起動する。virt UART MMIOへ`MCF1`と
/// 未知kind `0xFF` のheaderを書いた後、killされるまで回り続ける。guestは
/// control headerを直接書けないため、これが実QEMUでのprotocol破損経路の
/// 入力になる。16550の送信FIFO (16 byte) に収まる12 byteだけを連続store
/// するので、送信可能pollなしで欠落しない。
fn malformed_frame_kernel_bytes() -> Vec<u8> {
    const HEADER: [u8; 12] = [
        0x4D, 0x43, 0x46, 0x31, // MCF1
        0xFF, // 未知kind: decoderが即座にheader errorを返す
        0x00, 0x00, 0x00, // flags + reserved
        0x00, 0x00, 0x00, 0x00, // payload_len (検査に届く前にkindで失敗する)
    ];
    let mut code: Vec<u32> = Vec::new();
    code.push(lui(REG_T0, 0x10000));
    for byte in HEADER {
        code.push(addi(REG_T1, REG_X0, i16::from(byte)));
        code.push(sb(REG_T1, REG_T0, UART_TX_OFFSET));
    }
    code.push(LOOP);
    build_elf_at(KERNEL_ENTRY, &code)
}

fn emit_string(code: &mut Vec<u32>, bytes: &[u8], base: i16) {
    for (index, byte) in bytes.iter().enumerate() {
        code.push(addi(REG_T0, REG_X0, i16::from(*byte)));
        code.push(sb(
            REG_T0,
            REG_S0,
            base + i16::try_from(index).expect("E2E string must be short"),
        ));
    }
}

fn emit_write(code: &mut Vec<u32>, descriptor: i16, len: usize) {
    code.push(addi(REG_A0, REG_X0, descriptor));
    code.push(addi(REG_A1, REG_S0, 0));
    code.push(addi(
        REG_A2,
        REG_X0,
        i16::try_from(len).expect("E2E write must be short"),
    ));
    code.push(addi(REG_A7, REG_X0, 1));
    code.push(ECALL);
}

fn build_elf(code: &[u32]) -> Vec<u8> {
    build_elf_at(ELF_ENTRY, code)
}

fn build_elf_at(entry: u64, code: &[u32]) -> Vec<u8> {
    let code_bytes: Vec<u8> = code.iter().flat_map(|word| word.to_le_bytes()).collect();
    let mut bytes = vec![0u8; ELF_OFFSET as usize + code_bytes.len()];
    bytes[0..4].copy_from_slice(b"\x7fELF");
    bytes[4] = 2;
    bytes[5] = 1;
    bytes[6] = 1;
    bytes[16..18].copy_from_slice(&2u16.to_le_bytes());
    bytes[18..20].copy_from_slice(&243u16.to_le_bytes());
    bytes[20..24].copy_from_slice(&1u32.to_le_bytes());
    bytes[24..32].copy_from_slice(&entry.to_le_bytes());
    bytes[32..40].copy_from_slice(&64u64.to_le_bytes());
    bytes[52..54].copy_from_slice(&64u16.to_le_bytes());
    bytes[54..56].copy_from_slice(&56u16.to_le_bytes());
    bytes[56..58].copy_from_slice(&1u16.to_le_bytes());
    let header = 64;
    bytes[header..header + 4].copy_from_slice(&1u32.to_le_bytes());
    bytes[header + 4..header + 8].copy_from_slice(&5u32.to_le_bytes());
    bytes[header + 8..header + 16].copy_from_slice(&ELF_OFFSET.to_le_bytes());
    bytes[header + 16..header + 24].copy_from_slice(&entry.to_le_bytes());
    bytes[header + 24..header + 32].copy_from_slice(&entry.to_le_bytes());
    bytes[header + 32..header + 40].copy_from_slice(&(code_bytes.len() as u64).to_le_bytes());
    bytes[header + 40..header + 48].copy_from_slice(&(code_bytes.len() as u64).to_le_bytes());
    bytes[header + 48..header + 56].copy_from_slice(&ELF_ALIGN.to_le_bytes());
    bytes[ELF_OFFSET as usize..].copy_from_slice(&code_bytes);
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    // Catches documentation that still names a stale miniOS kernel
    // revision. `MINIOS_KERNEL_REV` is the only source of truth; a
    // revision bump must update every doc that spells the revision out.
    // 外部checkoutは変更せず、対象SHAの隔離targetだけへbuildする。
    #[test]
    fn compat_external_checkout_is_verified_before_build_and_preserved() {
        let source = TempDir::create("minictr-compat-source-").unwrap();
        let revision = commit_fixture(source.path(), "source");
        let workspace = TempDir::create("minictr-compat-work-").unwrap();
        let selected_target = workspace
            .path()
            .join("target/compat")
            .join(&revision)
            .join("override-target");
        let result = ensure_kernel_from(
            workspace.path(),
            &revision,
            true,
            Some(source.path().to_owned()),
            &mut |_| {},
            |checkout, target| {
                assert_eq!(checkout, source.path());
                assert_eq!(target, Some(selected_target.as_path()));
                Ok(selected_target.join("kernel"))
            },
        )
        .unwrap();
        assert_eq!(result, selected_target.join("kernel"));
        assert_eq!(git_head(source.path()), revision);
        verify_clean_checkout(source.path()).unwrap();
        assert!(!source.path().join("target").exists());
        assert!(
            git_output(source.path(), &["remote"])
                .unwrap()
                .stdout
                .is_empty()
        );

        let mismatch = ensure_kernel_from(
            workspace.path(),
            MINIOS_KERNEL_REV,
            true,
            Some(source.path().to_owned()),
            &mut |_| {},
            |_, _| panic!("不一致のcheckoutをbuildしてはいけない"),
        );
        assert!(matches!(
            mismatch,
            Err(E2EError::UnexpectedKernelRev { .. })
        ));
        std::fs::write(source.path().join("untracked"), b"keep").unwrap();
        let dirty = ensure_kernel_from(
            workspace.path(),
            &revision,
            true,
            Some(source.path().to_owned()),
            &mut |_| {},
            |_, _| panic!("変更のあるcheckoutをbuildしてはいけない"),
        );
        assert!(matches!(dirty, Err(E2EError::DirtyCheckout { .. })));
        assert_eq!(
            std::fs::read(source.path().join("untracked")).unwrap(),
            b"keep"
        );
        assert_eq!(git_head(source.path()), revision);
    }

    // 二つの候補とrelease pinがcacheを共有せず、外部のCARGO_TARGET_DIRを使わない。
    #[test]
    fn compat_cached_revisions_have_explicit_separate_build_targets() {
        let workspace = TempDir::create("minictr-compat-cache-").unwrap();
        let origin = TempDir::create("minictr-compat-origin-").unwrap();
        let mut locations = Vec::new();
        for label in ["first", "second"] {
            let revision = commit_fixture(origin.path(), label);
            let checkout = workspace
                .path()
                .join("target/compat")
                .join(&revision)
                .join("minios");
            std::fs::create_dir_all(checkout.parent().unwrap()).unwrap();
            git(
                workspace.path(),
                &[
                    "clone",
                    "--quiet",
                    origin.path().to_str().unwrap(),
                    checkout.to_str().unwrap(),
                ],
            );
            let expected_target = checkout.join("target");
            ensure_kernel_from(
                workspace.path(),
                &revision,
                true,
                None,
                &mut |_| {},
                |source, target| {
                    assert_eq!(source, checkout);
                    assert_eq!(
                        target,
                        Some(expected_target.as_path()),
                        "build先は必ず明示する"
                    );
                    Ok(expected_target.join("kernel"))
                },
            )
            .unwrap();
            locations.push(checkout);
        }
        assert_ne!(locations[0], locations[1]);
        assert!(!workspace.path().join("target/e2e/minios").exists());
    }

    /// 対象commitを含まないrevisionと欠けたcommitをQEMU起動前に拒否する。
    #[test]
    fn multi_revision_requires_the_fault_isolation_ancestor() {
        let source = TempDir::create("minictr-multi-gate-").unwrap();
        let old = commit_fixture(source.path(), "old");
        let required = commit_fixture(source.path(), "fault isolation");
        let selected = commit_fixture(source.path(), "candidate");
        verify_multi_ancestor(source.path(), &selected, &required).unwrap();
        verify_multi_ancestor(source.path(), &required, &required).unwrap();
        let error = verify_multi_ancestor(source.path(), &old, &required).unwrap_err();
        assert!(error.to_string().contains("子孫revisionが必要"));
        assert!(verify_multi_ancestor(source.path(), &selected, &"0".repeat(40)).is_err());
        assert_eq!(git_head(source.path()), selected);
        verify_clean_checkout(source.path()).unwrap();
    }

    /// 候補guest buildは指定targetへ隔離し、lockfileと二つのfixtureを選ぶ。
    #[test]
    fn multi_guest_plan_selects_existing_fixtures_and_isolates_target() {
        let target = Path::new("/workspace/target/compat/candidate/multi-guest-target");
        assert_eq!(
            multi_guest_build_args(target),
            [
                "build",
                "-p",
                "minios-guest",
                "--bin",
                "minios-guest-proc-fault",
                "--bin",
                "minios-guest-sched-b",
                "--target",
                RISCV_TARGET,
                "--locked",
                "--target-dir",
                target.to_str().unwrap(),
            ]
            .map(OsString::from)
        );
    }

    /// 全taskの結果とsurvivor最終出力を要求し、集約codeだけで成功にしない。
    #[test]
    fn multi_fault_result_requires_survival_and_both_process_results() {
        let stdout = b"b1\nb2\nb3\n";
        let stderr = b"minictr: process pid=0 code=70\nminictr: process pid=1 code=7\n";
        check_multi_fault_result(Some(70), stdout, stderr).unwrap();
        assert!(check_multi_fault_result(Some(7), stdout, stderr).is_err());
        assert!(check_multi_fault_result(Some(70), b"b1\nb2\n", stderr).is_err());
        assert!(
            check_multi_fault_result(Some(70), stdout, b"minictr: process pid=0 code=70\n")
                .is_err()
        );
        assert!(
            check_multi_fault_result(
                Some(70),
                stdout,
                b"minictr: process pid=0 code=70\nminictr: process pid=1 code=0\n"
            )
            .is_err()
        );
    }

    /// 公開commandはimage順序を保ち、argを対応imageに結び付ける。
    #[test]
    fn multi_build_uses_public_command_and_preserves_image_order() {
        let images = [
            ("fault", Path::new("/tmp/fault"), vec!["store"]),
            ("survivor", Path::new("/tmp/survivor"), vec![]),
        ];
        assert_eq!(
            minictr_multi_build_args(Path::new("/tmp/store"), &images),
            [
                "image",
                "build-multi",
                "--store",
                "/tmp/store",
                "hello",
                "--image",
                "fault",
                "/tmp/fault",
                "--arg",
                "store",
                "--image",
                "survivor",
                "/tmp/survivor"
            ]
            .map(OsString::from)
        );
    }

    /// UARTの集約streamはPIDを付けず、二つの順序付き出力分を要求する。
    #[test]
    fn multi_normal_result_checks_stream_counts_and_process_results() {
        let stderr = b"minictr: process pid=0 code=7\nminictr: process pid=1 code=7\n";
        for stdout in [
            b"b1\nb1\nb2\nb2\nb3\nb3\n".as_slice(),
            b"b1\nb2\nb3\nb1\nb2\nb3\n".as_slice(),
        ] {
            check_multi_normal_result(Some(7), stdout, stderr).unwrap();
            check_multi_normal_result(
                Some(7),
                stdout,
                b"minictr: process pid=1 code=7\nminictr: process pid=0 code=7\n",
            )
            .unwrap();
        }
        for stdout in [
            b"b1\nb2\nb3\n".as_slice(),
            b"b2\nb1\nb1\nb2\nb3\nb3\n".as_slice(),
            b"b1\nb1\nb2\nb2\nb3\nb3\nextra\n".as_slice(),
            b"b1\nb1\nb2\nb2\nb3\nb3".as_slice(),
            b"b1\nb1\nb1\nb2\nb2\nb3\nb3\n".as_slice(),
        ] {
            assert!(check_multi_normal_result(Some(7), stdout, stderr).is_err());
        }
        assert!(check_multi_normal_result(Some(0), b"b1\nb1\nb2\nb2\nb3\nb3\n", stderr).is_err());
        assert!(check_multi_normal_result(Some(7), b"b1\nb1\nb2\nb2\nb3\nb3\n", b"").is_err());
    }

    // 終了順序はPID順と一致する保証がない。結果の欠落・重複は拒否する。
    #[test]
    fn multi_fault_results_accept_either_exit_order_without_duplicates() {
        check_multi_fault_result(
            Some(70),
            b"b1\nb2\nb3\n",
            b"minictr: process pid=1 code=7\nminictr: process pid=0 code=70\n",
        )
        .unwrap();
        assert!(
            check_multi_fault_result(
                Some(70),
                b"b1\nb2\nb3\n",
                b"minictr: process pid=0 code=70\nminictr: process pid=0 code=70\n"
            )
            .is_err()
        );
        assert!(
            check_multi_normal_result(
                Some(7),
                b"b1\nb1\nb2\nb2\nb3\nb3\n",
                b"minictr: process pid=0 code=7\nminictr: process pid=0 code=7\n"
            )
            .is_err()
        );
    }

    #[test]
    fn docs_name_the_pinned_kernel_revision() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut stale = Vec::new();
        for relative in crate::docs::markdown_files(&root).expect("markdown scan must work") {
            // release notesは当時のpinを記す履歴、hidden dir配下の作業記録は
            // 公開文書ではないため、いずれも現行pinの対象外とする。
            let hidden = relative
                .components()
                .any(|component| component.as_os_str().to_string_lossy().starts_with('.'));
            let notes = relative
                .file_name()
                .is_some_and(|name| name.to_string_lossy().ends_with("-release-notes.md"));
            if hidden || notes {
                continue;
            }
            let contents = std::fs::read_to_string(root.join(&relative))
                .expect("tracked markdown must be readable");
            for (line, text) in contents.lines().enumerate() {
                if !text.to_ascii_lowercase().contains("minios") {
                    continue;
                }
                // 明示compat commandの候補SHAはrelease pinとは独立である。
                // 同じ行の他のSHAは引き続きrelease pinとして検査する。
                let compatibility_revision = text
                    .split_once("cargo xtask compat --minios-rev ")
                    .and_then(|(_, arguments)| arguments.split_whitespace().next())
                    .filter(|revision| {
                        revision.len() == 40
                            && revision
                                .bytes()
                                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                    });
                for token in text.split(|c: char| !c.is_ascii_hexdigit() || c.is_ascii_uppercase())
                {
                    if token.len() == 40
                        && token != MINIOS_KERNEL_REV
                        && Some(token) != compatibility_revision
                    {
                        stale.push(format!("{}:{}: {token}", relative.display(), line + 1));
                    }
                }
                let mut rest = text;
                while let Some(offset) = rest.find("minios-abi-v") {
                    rest = &rest[offset..];
                    let end = rest
                        .find(|c: char| {
                            !(c.is_ascii_digit() || c == '.' || c.is_ascii_lowercase() || c == '-')
                        })
                        .unwrap_or(rest.len());
                    let tag = &rest[..end];
                    if tag != MINIOS_ABI_TAG {
                        stale.push(format!("{}:{}: {tag}", relative.display(), line + 1));
                    }
                    rest = &rest[end..];
                }
            }
        }
        assert!(
            stale.is_empty(),
            "stale miniOS revisions in docs (expected {MINIOS_KERNEL_REV}):\n{}",
            stale.join("\n")
        );
    }

    fn elf_header(bytes: &[u8]) -> (u16, u16, u32, u64, u16) {
        let kind = u16::from_le_bytes(bytes[16..18].try_into().unwrap());
        let machine = u16::from_le_bytes(bytes[18..20].try_into().unwrap());
        let version = u32::from_le_bytes(bytes[20..24].try_into().unwrap());
        let entry = u64::from_le_bytes(bytes[24..32].try_into().unwrap());
        let phnum = u16::from_le_bytes(bytes[56..58].try_into().unwrap());
        (kind, machine, version, entry, phnum)
    }

    // Catches emitting a guest ELF that the miniOS static loader would
    // reject before the guest ever runs (wrong class, type, machine, or
    // entry alignment).
    #[test]
    fn hello_elf_is_a_single_load_static_riscv_executable() {
        let bytes = hello_elf_bytes();

        assert_eq!(&bytes[0..4], b"\x7fELF");
        assert_eq!(bytes[4], 2, "must be a 64-bit object");
        assert_eq!(bytes[5], 1, "must be little-endian");
        let (kind, machine, version, entry, phnum) = elf_header(&bytes);
        assert_eq!(kind, 2, "must be ET_EXEC");
        assert_eq!(machine, 243, "must be EM_RISCV");
        assert_eq!(version, 1);
        assert_eq!(entry, ELF_ENTRY);
        assert_eq!(phnum, 1);

        let header = 64;
        assert_eq!(
            u32::from_le_bytes(bytes[header..header + 4].try_into().unwrap()),
            1
        );
        let flags = u32::from_le_bytes(bytes[header + 4..header + 8].try_into().unwrap());
        assert_eq!(
            flags & 0b101,
            0b101,
            "segment must be readable and executable"
        );
        assert_eq!(
            u64::from_le_bytes(bytes[header + 16..header + 24].try_into().unwrap()),
            ELF_ENTRY
        );
    }

    // Catches a hello guest that cannot spell its contract: the code must
    // contain the write/exit ecalls and spell both output lines.
    #[test]
    fn hello_elf_spells_both_outputs_and_exit_42() {
        let bytes = hello_elf_bytes();
        let code = &bytes[ELF_OFFSET as usize..];

        let ecalls = code
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|word| **word == ECALL.to_le_bytes())
            .count();
        assert_eq!(ecalls, 3, "write, write, exit");
        for needle in [E2E_STDOUT, E2E_STDERR] {
            for byte in needle {
                let encoded = addi(REG_T0, REG_X0, i16::from(*byte)).to_le_bytes();
                assert!(
                    code.windows(4).any(|word| word == encoded),
                    "guest must materialize byte {byte:#04x}"
                );
            }
        }
        let exit_42 = addi(REG_A0, REG_X0, 42).to_le_bytes();
        assert!(code.windows(4).any(|word| word == exit_42));
    }

    // Catches an output-cap fixture that emits less than the host
    // accepts: the guest must spell 1400 unrolled 1024-byte writes and
    // then spin, so only a missing host cap can let it survive.
    #[test]
    fn chatty_elf_spells_a_burst_over_1_mib_then_spins() {
        let bytes = chatty_elf_bytes();
        let code = &bytes[ELF_OFFSET as usize..];

        let ecalls = code
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|word| **word == ECALL.to_le_bytes())
            .count();
        assert_eq!(ecalls, 1400, "unrolled write burst");
        let materialized = addi(REG_T0, REG_X0, i16::from(b'O')).to_le_bytes();
        assert!(code.windows(4).any(|word| word == materialized));
        assert_eq!(&code[code.len() - 4..], LOOP.to_le_bytes());
        let (kind, machine, _, entry, phnum) = elf_header(&bytes);
        assert_eq!((kind, machine, entry, phnum), (2, 243, ELF_ENTRY, 1));
    }

    // Catches a timeout fixture that could exit on its own, which would turn
    // the timeout E2E into a flaky happy path.
    #[test]
    fn spin_elf_never_emits_an_ecall() {
        let bytes = spin_elf_bytes();
        let code = &bytes[ELF_OFFSET as usize..];

        assert_eq!(code, LOOP.to_le_bytes());
        let (kind, machine, _, entry, phnum) = elf_header(&bytes);
        assert_eq!((kind, machine, entry, phnum), (2, 243, ELF_ENTRY, 1));
    }

    // Catches a malformed-frame kernel that QEMU would not boot as a
    // supervisor binary: entry and load address must be the virt
    // `-kernel` address, not the miniOS payload entry.
    #[test]
    fn malformed_frame_kernel_is_a_supervisor_elf_at_the_kernel_address() {
        let bytes = malformed_frame_kernel_bytes();

        assert_eq!(&bytes[0..4], b"\x7fELF");
        assert_eq!(bytes[4], 2, "must be a 64-bit object");
        assert_eq!(bytes[5], 1, "must be little-endian");
        let (kind, machine, _, entry, phnum) = elf_header(&bytes);
        assert_eq!((kind, machine, entry, phnum), (2, 243, KERNEL_ENTRY, 1));

        let header = 64;
        let paddr = u64::from_le_bytes(bytes[header + 16..header + 24].try_into().unwrap());
        assert_eq!(paddr, KERNEL_ENTRY, "QEMU loads the kernel at its paddr");
        let ppaddr = u64::from_le_bytes(bytes[header + 24..header + 32].try_into().unwrap());
        assert_eq!(
            ppaddr, KERNEL_ENTRY,
            "QEMU riscv loads segments at p_paddr, which must equal the entry"
        );
    }

    // Catches a malformed-frame kernel that cannot corrupt the control
    // stream: it must write MCF1 plus an invalid header to the virt UART
    // and then spin without any supervisor call.
    #[test]
    fn malformed_frame_kernel_writes_a_bad_header_then_spins() {
        let bytes = malformed_frame_kernel_bytes();
        let code = &bytes[ELF_OFFSET as usize..];
        let words: Vec<u32> = code
            .as_chunks::<4>()
            .0
            .iter()
            .map(|word| u32::from_le_bytes(*word))
            .collect();

        assert_eq!(words[0], 0x1000_02b7, "lui t0,0x10000 maps the UART");
        assert_eq!(
            *words.last().unwrap(),
            LOOP,
            "the kernel spins until killed"
        );
        assert!(
            !words.contains(&ECALL),
            "no supervisor call may precede the malformed bytes"
        );
        for byte in [0x4Du8, 0x43, 0x46, 0x31, 0xFF, 0, 0, 0, 0, 0, 0, 0] {
            let materialize = addi(REG_T1, REG_X0, i16::from(byte)).to_le_bytes();
            let store = sb(REG_T1, REG_T0, 0).to_le_bytes();
            let position = code
                .windows(8)
                .position(|window| window[0..4] == materialize && window[4..8] == store);
            assert!(
                position.is_some(),
                "kernel must store byte {byte:#04x} to the UART"
            );
        }
        assert_eq!(
            words
                .iter()
                .filter(|word| **word == sb(REG_T1, REG_T0, 0))
                .count(),
            12,
            "exactly one 12-byte malformed header is written"
        );
    }

    // Catches a hello bundle that the MiniBundle validator rejects, which
    // would fail the E2E before QEMU ever boots.
    #[test]
    fn hello_bundle_round_trips_through_the_validator() {
        let bundle = hello_bundle_bytes(&hello_elf_bytes()).unwrap();
        let parsed = minicontainer_bundle::parse(&bundle).unwrap();

        assert_eq!(parsed.manifest.name(), E2E_IMAGE);
        assert_eq!(parsed.elf, hello_elf_bytes());
    }

    // Catches the E2E accepting a `record list` row whose AGE column is
    // missing, `-`, malformed or implausibly old for a run it just made.
    #[test]
    fn record_tables_are_compared_without_their_age_column() {
        let table = b"RECORD\tSTATE\tCODE\tINSTANCE\tIMAGE\tAGE\n\
            r-1-2-0\texited\t42\t-\thello\t3s\n\
            r-1-2-1\trunning\t-\ti-9\thello\t2m\n";
        assert_eq!(
            record_table_without_age(table).as_deref(),
            Some(
                "RECORD\tSTATE\tCODE\tINSTANCE\tIMAGE\n\
                r-1-2-0\texited\t42\t-\thello\n\
                r-1-2-1\trunning\t-\ti-9\thello\n"
            )
        );
        let header = "RECORD\tSTATE\tCODE\tINSTANCE\tIMAGE\tAGE\n";
        for broken in [
            "RECORD\tSTATE\tCODE\tINSTANCE\tIMAGE\n".to_owned(),
            format!("{header}r-1-2-0\texited\t42\t-\thello\t-\n"),
            format!("{header}r-1-2-0\texited\t42\t-\thello\t3h\n"),
            format!("{header}r-1-2-0\texited\t42\t-\thello\ts\n"),
            format!("{header}r-1-2-0\texited\t42\t-\thello\t3s"),
            format!("{header}r-1-2-0\n"),
        ] {
            assert_eq!(
                record_table_without_age(broken.as_bytes()),
                None,
                "{broken:?}"
            );
        }
    }

    // Catches an empty leftover scan that misses names or reports an
    // unreadable directory as leftovers.
    #[test]
    fn leftover_scan_finds_only_payload_roots() {
        let directory = TempDir::create("minictr-e2e-scan-").expect("a scratch directory");
        std::fs::create_dir(directory.path().join("minicontainer-run-1-2")).unwrap();
        std::fs::write(directory.path().join("other"), b"x").unwrap();

        let found = payload_temp_leftovers_in(directory.path());

        assert_eq!(found, vec![directory.path().join("minicontainer-run-1-2")]);
    }

    // Catches losing the pinned kernel revision or ABI tag to an edit.
    #[test]
    fn pinned_inputs_stay_documented() {
        assert_eq!(MINIOS_REPO_URL, "https://github.com/kunihiko-t/minios.git");
        assert_eq!(MINIOS_KERNEL_REV.len(), 40);
        assert_eq!(MINIOS_ABI_TAG, "minios-abi-v0.2.0");
    }

    const HELPER_ENV: &str = "MINICTR_E2E_OUTPUT_HELPER";
    const PIDFILE_ENV: &str = "MINICTR_E2E_PIDFILE";

    // Runs in a fresh copy of this test binary. The parent exercises large
    // piped output and timeouts without requiring QEMU in unit tests.
    #[test]
    #[ignore]
    fn e2e_output_helper() {
        use std::io::Write as _;

        match std::env::var(HELPER_ENV).as_deref() {
            Ok("flood") => {
                let stdout = std::io::stdout();
                let mut out = stdout.lock();
                for _ in 0..64 {
                    out.write_all(&[0x41; 4096]).unwrap();
                }
                drop(out);
                let stderr = std::io::stderr();
                let mut err = stderr.lock();
                for _ in 0..64 {
                    err.write_all(&[0x45; 4096]).unwrap();
                }
            }
            Ok("sleep") => std::thread::sleep(Duration::from_secs(30)),
            Ok("family") => {
                // Spawn a grandchild that outlives this helper, record both
                // PIDs, then sleep so the harness must time out and reap the
                // whole descendant set. The leaked `Child` handle is
                // intentional: dropping it without waiting orphans the
                // grandchild, exactly like a killed `minictr` orphans QEMU.
                let exe = std::env::current_exe().unwrap();
                let grandchild = std::process::Command::new(&exe)
                    .args(helper_args())
                    .env(HELPER_ENV, "sleeper")
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .unwrap();
                let record = format!("{} {}", std::process::id(), grandchild.id());
                std::mem::forget(grandchild);
                if let Ok(path) = std::env::var(PIDFILE_ENV) {
                    std::fs::write(path, record).unwrap();
                }
                std::thread::sleep(Duration::from_secs(120));
            }
            Ok("sleeper") => std::thread::sleep(Duration::from_secs(120)),
            mode => panic!("unknown E2E helper mode: {mode:?}"),
        }
    }

    fn helper_args() -> Vec<OsString> {
        vec![
            OsString::from("--exact"),
            OsString::from("runtime::tests::e2e_output_helper"),
            OsString::from("--nocapture"),
            OsString::from("--ignored"),
        ]
    }

    // Catches waiting for the child before draining its pipes: once either
    // pipe fills, the child blocks forever and the harness hangs.
    #[test]
    fn drain_captures_large_output_without_deadlock() {
        let program = std::env::current_exe().expect("the test binary path must exist");
        let completed = run_with_timeout(
            &program,
            &helper_args(),
            None,
            &[(HELPER_ENV, "flood")],
            Duration::from_secs(60),
        )
        .expect("the flood helper must complete");

        assert!(completed.status.success());
        assert!(
            completed
                .stdout
                .iter()
                .filter(|byte| **byte == 0x41)
                .count()
                >= 262_144,
            "all flooded stdout must be captured, got {} bytes",
            completed.stdout.len(),
        );
        assert!(
            completed
                .stderr
                .iter()
                .filter(|byte| **byte == 0x45)
                .count()
                >= 262_144,
            "all flooded stderr must be captured, got {} bytes",
            completed.stderr.len()
        );
    }

    // Catches a broken interrupt harness: SIGINT to the spawned group
    // must stop the sleeper without touching the test runner itself.
    // The runner surviving this test proves the group isolation.
    #[test]
    fn spawned_group_receives_sigint_without_touching_the_runner() {
        let program = std::env::current_exe().expect("the test binary path must exist");
        let spawned = spawn_in_own_group(
            &program,
            &helper_args(),
            None,
            &[(HELPER_ENV, "sleep")],
            None,
        )
        .expect("the sleep helper must spawn");
        std::thread::sleep(Duration::from_millis(500));
        signal_process_group(spawned.pid, libc::SIGINT)
            .expect("SIGINT must reach the spawned process group");
        let completed =
            wait_for_exit(spawned, Duration::from_secs(10)).expect("SIGINT must stop the sleeper");

        assert_ne!(
            completed.status.code(),
            Some(0),
            "a SIGINT death must not look like success"
        );
    }

    // Catches leaking the child or its reader threads when the E2E limit
    // expires: the runner kills, reaps, and reports promptly.
    #[test]
    fn timeout_kills_and_reaps_promptly() {
        let program = std::env::current_exe().expect("the test binary path must exist");
        let started = Instant::now();
        let error = run_with_timeout(
            &program,
            &helper_args(),
            None,
            &[(HELPER_ENV, "sleep")],
            Duration::from_millis(200),
        )
        .expect_err("the sleep helper must exceed the limit");

        assert!(
            matches!(error, E2EError::TimedOut { .. }),
            "expected a timeout, got {error}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the timeout must reap promptly instead of waiting out the child"
        );
    }

    // Catches orphaning a grandchild when the harness times out: the
    // timeout handler itself must terminate the whole descendant set.
    // This test performs no cleanup kill of its own; it only polls and
    // asserts that both recorded PIDs are gone.
    #[test]
    fn timeout_reaps_an_orphaned_grandchild() {
        let dir = TempDir::create("minictr-e2e-family-").expect("a scratch directory");
        let pidfile = dir.path().join("pids");
        let pidfile_str = pidfile.to_str().expect("a UTF-8 scratch path").to_owned();
        let program = std::env::current_exe().expect("the test binary path must exist");
        let error = run_with_timeout(
            &program,
            &helper_args(),
            None,
            &[(HELPER_ENV, "family"), (PIDFILE_ENV, pidfile_str.as_str())],
            Duration::from_millis(500),
        )
        .expect_err("the family helper must exceed the limit");
        assert!(
            matches!(error, E2EError::TimedOut { .. }),
            "expected a timeout, got {error}"
        );

        let (helper_pid, grand_pid) = wait_pidfile(&pidfile);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let present = all_pids().expect("a process snapshot");
            if !present.contains(&helper_pid) && !present.contains(&grand_pid) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "pids {helper_pid} and {grand_pid} must not survive the timeout"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Reads two PIDs written by the family helper, waiting up to 10 seconds.
    fn wait_pidfile(path: &Path) -> (u32, u32) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(text) = std::fs::read_to_string(path) {
                let mut fields = text.split_whitespace();
                if let (Some(first), Some(second)) = (fields.next(), fields.next())
                    && let (Ok(helper), Ok(grand)) = (first.parse(), second.parse())
                {
                    return (helper, grand);
                }
            }
            assert!(
                Instant::now() < deadline,
                "the family helper must record its PIDs promptly"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    // Catches misreading the process snapshot used as QEMU reap evidence.
    #[test]
    fn qemu_pid_snapshot_parses_ps_output() {
        let text = "  PID ARGS\n    1 /sbin/launchd\n  432 qemu-system-riscv64 -machine virt -m 128M\n  433 /usr/bin/ps -eo pid,args\n  434 /opt/homebrew/bin/qemu-system-riscv64 -machine virt\n  435 muse review qemu-system-riscv64 output\n  436 /tmp/qemu-system-riscv64-wrapper\n";

        assert_eq!(parse_qemu_pids(text), vec![432, 434]);
        assert!(parse_qemu_pids("  PID ARGS\n").is_empty());
        assert!(parse_qemu_pids("").is_empty());
    }

    // Catches missing a fresh QEMU PID or blaming a pre-existing one: the
    // leftover check compares exact PID sets and never signals anything.
    #[test]
    fn new_qemu_check_reports_only_fresh_pids() {
        assert!(check_no_new_qemu(&[7, 9], &[7, 9]).is_ok());
        assert!(check_no_new_qemu(&[], &[]).is_ok());
        assert!(
            matches!(
                check_no_new_qemu(&[7], &[7, 9]),
                Err(E2EError::QemuLeftover(leftovers)) if leftovers == vec![9]
            ),
            "only the fresh PID may be reported"
        );
    }

    // Catches test fixtures inheriting a developer's init.defaultBranch,
    // which makes the harness behave differently across hosts.
    #[test]
    fn fixture_repository_uses_an_explicit_main_branch() {
        let directory = TempDir::create("minictr-e2e-git-").expect("a scratch directory");
        init_fixture_repository(directory.path());

        let output = git_output(directory.path(), &["branch", "--show-current"])
            .unwrap_or_else(|diagnostic| panic!("{diagnostic}"));
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "main");
    }

    // Catches fixture Git failures losing the command, status, or stderr
    // needed to diagnose a host-specific test failure.
    #[test]
    fn git_fixture_failure_preserves_its_diagnostics() {
        let directory = TempDir::create("minictr-e2e-git-").expect("a scratch directory");
        let diagnostic = git_output(directory.path(), &["rev-parse", "HEAD"])
            .expect_err("rev-parse outside a repository must fail");

        assert!(diagnostic.contains("git [\"rev-parse\", \"HEAD\"] failed with status"));
        assert!(diagnostic.contains("stdout:\n"));
        let (_, stderr) = diagnostic
            .split_once("stderr:\n")
            .expect("diagnostic must label stderr");
        assert!(!stderr.trim().is_empty(), "Git must explain the failure");
    }

    // Catches building the E2E kernel from a dirty checkout, where local
    // modifications would silently replace the pinned source.
    #[test]
    fn dirty_checkout_is_reported() {
        let directory = TempDir::create("minictr-e2e-git-").expect("a scratch directory");
        init_fixture_repository(directory.path());
        git(
            directory.path(),
            &[
                "-c",
                "user.email=test@example.com",
                "-c",
                "user.name=test",
                "commit",
                "--quiet",
                "--allow-empty",
                "-m",
                "init",
            ],
        );

        verify_clean_checkout(directory.path()).expect("a clean checkout must pass");

        std::fs::write(directory.path().join("dirty.txt"), b"dirty").unwrap();
        assert!(
            matches!(
                verify_clean_checkout(directory.path()),
                Err(E2EError::DirtyCheckout { .. })
            ),
            "an untracked file must fail the cleanliness check"
        );
    }

    fn git(current_dir: &Path, args: &[&str]) {
        git_output(current_dir, args).unwrap_or_else(|diagnostic| panic!("{diagnostic}"));
    }

    fn git_output(current_dir: &Path, args: &[&str]) -> Result<std::process::Output, String> {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(current_dir)
            .output()
            .map_err(|error| format!("could not run git {args:?}: {error}"))?;
        if output.status.success() {
            return Ok(output);
        }
        Err(format!(
            "git {args:?} failed with status {}\nstdout:\n{}\nstderr:\n{}",
            output
                .status
                .code()
                .map_or_else(|| "unknown".to_owned(), |code| code.to_string()),
            String::from_utf8_lossy(&output.stdout).trim_end(),
            String::from_utf8_lossy(&output.stderr).trim_end()
        ))
    }

    fn init_fixture_repository(directory: &Path) {
        git(directory, &["init", "--quiet"]);
        git(directory, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    }

    fn commit_fixture(directory: &Path, message: &str) -> String {
        init_fixture_repository(directory);
        git(
            directory,
            &[
                "-c",
                "user.email=test@example.com",
                "-c",
                "user.name=test",
                "commit",
                "--quiet",
                "--allow-empty",
                "-m",
                message,
            ],
        );
        git_head(directory)
    }

    fn git_head(directory: &Path) -> String {
        let output = git_output(directory, &["rev-parse", "HEAD"])
            .unwrap_or_else(|diagnostic| panic!("{diagnostic}"));
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    // Catches a poisoned checkout failing the gate permanently: when the
    // first attempt fails (e.g. a stale CI cache whose remote no longer
    // serves the rev), prepare_checkout discards the checkout and recovers
    // from a fresh clone instead of failing.
    #[test]
    fn prepare_checkout_recovers_from_a_poisoned_checkout() {
        let origin = TempDir::create("minictr-e2e-origin-").expect("a scratch directory");
        let rev = commit_fixture(origin.path(), "origin");
        let scratch = TempDir::create("minictr-e2e-poison-").expect("a scratch directory");
        let checkout = scratch.path().join("checkout");
        std::fs::create_dir(&checkout).expect("a poison directory");
        commit_fixture(&checkout, "poison");
        git(
            &checkout,
            &["remote", "add", "origin", "definitely-not-a-repository"],
        );

        let mut transcript = String::new();
        let mut log = |line: &str| {
            transcript.push_str(line);
            transcript.push('\n');
        };
        prepare_checkout(
            &checkout,
            &mut log,
            origin.path().to_str().expect("a UTF-8 scratch path"),
            &rev,
        )
        .expect("the retry must recover from a fresh clone");

        assert_eq!(
            git_head(&checkout),
            rev,
            "the recovered checkout must point at the rev"
        );
        assert!(
            transcript.contains("discarding and re-cloning once"),
            "the recovery must be visible in the transcript: {transcript}"
        );
    }

    // Catches retrying a checkout that already succeeded: the fresh-clone
    // retry must only run after a failure, never on the happy path.
    #[test]
    fn prepare_checkout_skips_retry_when_first_attempt_succeeds() {
        let origin = TempDir::create("minictr-e2e-origin-").expect("a scratch directory");
        let rev = commit_fixture(origin.path(), "origin");
        let scratch = TempDir::create("minictr-e2e-fresh-").expect("a scratch directory");
        let checkout = scratch.path().join("checkout");

        let mut transcript = String::new();
        let mut log = |line: &str| {
            transcript.push_str(line);
            transcript.push('\n');
        };
        prepare_checkout(
            &checkout,
            &mut log,
            origin.path().to_str().expect("a UTF-8 scratch path"),
            &rev,
        )
        .expect("a fresh clone must succeed");

        assert_eq!(
            git_head(&checkout),
            rev,
            "the fresh checkout must point at the rev"
        );
        assert!(
            !transcript.contains("discarding and re-cloning once"),
            "a successful first attempt must not retry: {transcript}"
        );
    }

    // Catches swallowing the retry outcome: when the fresh clone also
    // fails, prepare_checkout reports the retry failure after attempting
    // the recovery exactly once.
    #[test]
    fn prepare_checkout_reports_the_retry_failure() {
        let scratch = TempDir::create("minictr-e2e-broken-").expect("a scratch directory");
        let checkout = scratch.path().join("checkout");

        let mut transcript = String::new();
        let mut log = |line: &str| {
            transcript.push_str(line);
            transcript.push('\n');
        };
        let error = prepare_checkout(
            &checkout,
            &mut log,
            "definitely-not-a-repository",
            "missing",
        )
        .expect_err("an unusable origin must fail even after the retry");

        assert!(
            matches!(error, E2EError::CommandFailed { .. }),
            "the retry failure must surface, got {error}"
        );
        assert!(
            transcript.contains("discarding and re-cloning once"),
            "the attempted recovery must be visible in the transcript: {transcript}"
        );
    }

    // Catches leaking a harness scratch directory when a later step fails.
    #[test]
    fn temp_dir_guard_removes_its_root_on_drop() {
        let path = {
            let guard = TempDir::create("minictr-e2e-tmp-").expect("a scratch directory");
            std::fs::write(guard.path().join("file"), b"x").unwrap();
            assert!(guard.path().is_dir());
            guard.path().to_path_buf()
        };

        assert!(!path.exists(), "the scratch root must not survive the drop");
    }

    // Catches a happy path that prepares its store through the Store API
    // instead of the public `image build` command.
    #[test]
    fn happy_path_build_uses_public_image_build_command() {
        let args = minictr_build_args(
            Path::new("/tmp/store"),
            "hello",
            Path::new("/tmp/guest-hello"),
        );

        assert_eq!(
            args,
            vec![
                OsString::from("image"),
                OsString::from("build"),
                OsString::from("--store"),
                OsString::from("/tmp/store"),
                OsString::from("hello"),
                OsString::from("/tmp/guest-hello"),
            ]
        );
    }

    // Catches accepting a malformed `image build` success line as a digest.
    #[test]
    fn happy_path_build_parses_the_digest_line() {
        let digest = "ab".repeat(32);
        let line = format!("hello sha256:{digest}\n");

        assert_eq!(
            parse_build_output(line.as_bytes(), "hello").expect("a valid line must parse"),
            digest
        );
        assert!(
            parse_build_output(b"hello sha256:xyz\n", "hello").is_err(),
            "a short digest must not parse"
        );
        assert!(
            parse_build_output(b"other sha256:ab\n", "hello").is_err(),
            "another image tag must not parse"
        );
        let upper = format!("hello sha256:{}\n", "AB".repeat(32));
        assert!(
            parse_build_output(upper.as_bytes(), "hello").is_err(),
            "an uppercase digest must not parse"
        );
    }

    // Catches a happy path that skips the public `image inspect` command.
    #[test]
    fn happy_path_inspect_uses_public_image_inspect_command() {
        let args = minictr_inspect_args(Path::new("/tmp/store"), "hello");

        assert_eq!(
            args,
            vec![
                OsString::from("image"),
                OsString::from("inspect"),
                OsString::from("--store"),
                OsString::from("/tmp/store"),
                OsString::from("hello"),
            ]
        );
    }

    // Catches accepting a drifted `image inspect` output as the happy image.
    #[test]
    fn happy_path_inspect_checks_five_stable_lines() {
        let digest = "cd".repeat(32);
        let output = format!(
            "tag: hello\nname: hello\ndigest: sha256:{digest}\nargs: 0\nelf-bytes: 60456\n"
        );

        check_inspect_output(output.as_bytes(), "hello", &digest, 60456)
            .expect("matching inspect output must pass");
        assert!(
            check_inspect_output(output.as_bytes(), "hello", &digest, 7).is_err(),
            "a wrong ELF length must fail"
        );
        assert!(
            check_inspect_output(b"tag: hello\n", "hello", &digest, 60456).is_err(),
            "a truncated inspect output must fail"
        );
    }

    // Catches a stress wrapper that drops the scenario, iteration, or inner failure.
    #[test]
    fn stress_iter_reports_the_failed_iteration_and_its_cause() {
        let inner = E2EError::PayloadLeftover(vec![PathBuf::from("/tmp/minicontainer-run-9")]);
        let error = stress_iter("timeout", 2, Err::<(), E2EError>(inner)).unwrap_err();

        let text = error.to_string();
        assert!(text.contains("stress timeout iteration 2 failed"), "{text}");
        assert!(text.contains("/tmp/minicontainer-run-9"), "{text}");
        assert!(std::error::Error::source(&error).is_some());
    }

    // Catches a stress wrapper that also fails successful iterations.
    #[test]
    fn stress_iter_passes_a_successful_value_through() {
        assert_eq!(stress_iter("foreground", 0, Ok(7_u32)).unwrap(), 7);
    }

    // Catches a clean host reported as a leak, and a baseline that cannot be taken.
    #[test]
    fn stress_baseline_then_an_unchanged_host_reports_no_leftovers() {
        let baseline = stress_baseline().expect("baseline snapshot must be readable");
        check_stress_leftovers(&baseline).expect("an unchanged host must pass");
    }

    // Catches the final state check missing or inventing leftovers.
    #[test]
    fn check_no_state_files_reports_every_stray_state_file() {
        let scratch = TempDir::create("minictr-e2e-stress-state-").expect("scratch dir must exist");
        let run = scratch.path.join("run");
        std::fs::create_dir(&run).expect("run dir must exist");
        check_no_state_files(&scratch.path).expect("an empty run dir must pass");

        std::fs::write(run.join("i-11.state"), b"x").expect("state file must exist");
        std::fs::write(run.join("i-12.state"), b"x").expect("state file must exist");
        std::fs::write(run.join("other.bin"), b"x").expect("non-state file must exist");
        let error = check_no_state_files(&scratch.path).unwrap_err();
        let text = error.to_string();
        assert!(text.contains("i-11.state"), "{text}");
        assert!(text.contains("i-12.state"), "{text}");
        assert!(!text.contains("other.bin"), "{text}");
    }

    // Catches the shared store losing one of the two tags.
    #[test]
    fn stress_store_registers_the_hello_and_spin_tags() {
        let store = stress_store(b"elf-bytes").expect("stress store must build");
        let inner = minicontainer_bundle::Store::new(&store.path).expect("store must reopen");
        for tag in [E2E_IMAGE, E2E_SPIN_IMAGE] {
            inner
                .resolve(tag)
                .unwrap_or_else(|_| panic!("tag {tag} must resolve"));
        }
    }
}
