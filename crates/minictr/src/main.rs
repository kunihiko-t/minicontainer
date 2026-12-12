//! `minictr` binary: store resolveとhost runtime、host入出力を接続する。

mod cli;
mod multi_build;
mod supervision;

use std::{
    ffi::{OsStr, OsString},
    fs::{File, OpenOptions},
    io::{self, IsTerminal, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicI32, AtomicU32, AtomicU64, Ordering},
    time::Duration,
};

use minicontainer_bundle::{
    Bundle, ImageSpec, MAX_BUNDLE_LEN, Store, TagRecord, build, format_digest, parse, parse_digest,
};
use minicontainer_runtime::{
    DetachRequest, DetachedInstance, DetachedRuntime, HostSignal, InstanceDir,
    InstanceRegistration, InstanceRow, InterruptSource, OutputSink, QemuResources, RunOutcome,
    RunRequest, Runtime, RuntimeError, SessionEvent, SignalObservation, StopError, StopOutcome,
    SystemDetachBackend, SystemProcessBackend,
};

use cli::{
    Command, Environ, ImageCommand, RealEnv, RecordCommand, ResolvedBuild, ResolvedDoctor,
    ResolvedExport, ResolvedExportOci, ResolvedImport, ResolvedImportOci, ResolvedInspect,
    ResolvedList, ResolvedPrune, ResolvedPs, ResolvedPullOci, ResolvedRemove, ResolvedRun,
    ResolvedStop, ResolvedTag, VERSION, help, parse_os, resolve, resolve_build,
    resolve_build_multi, resolve_doctor, resolve_export, resolve_export_oci, resolve_import,
    resolve_import_oci, resolve_inspect, resolve_list, resolve_logs, resolve_prune, resolve_ps,
    resolve_pull_oci, resolve_record_list, resolve_record_prune, resolve_record_remove,
    resolve_remove, resolve_stop, resolve_tag,
};

/// usage errorのprocess終了code。
pub const USAGE_EXIT: i32 = 2;
/// host側失敗のprocess終了code。
pub const RUNTIME_EXIT: i32 = 125;
/// 一つ以上のdoctor診断項目が失敗したときのprocess終了code。
pub const DOCTOR_EXIT: i32 = 1;

fn main() {
    if let Some(code) = supervision::monitor_dispatch() {
        std::process::exit(code);
    }
    let code = real_main(
        std::env::args_os().skip(1),
        &RealEnv,
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    );
    std::process::exit(code);
}

/// OS引数からparse、resolve、実行までを行う。
pub fn real_main(
    arguments: impl IntoIterator<Item = OsString>,
    env: &dyn Environ,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let command = match parse_os(arguments) {
        Ok(command) => command,
        Err(error) => {
            let _ = writeln!(stderr, "minictr: {error}");
            let _ = writeln!(stderr, "{help}", help = help());
            return USAGE_EXIT;
        }
    };
    match command {
        Command::Help => {
            let _ = writeln!(stdout, "{help}", help = help());
            0
        }
        Command::Version => {
            let _ = writeln!(stdout, "minictr {version}", version = VERSION);
            0
        }
        Command::Run(args) => {
            let resolved = match resolve(&args, env) {
                Ok(resolved) => resolved,
                Err(error) => {
                    let _ = writeln!(stderr, "minictr: {error}");
                    let _ = writeln!(stderr, "{help}", help = help());
                    return USAGE_EXIT;
                }
            };
            run_resolved(&resolved, &RealRunner, &RealStore, stdout, stderr)
        }
        Command::Start(args) => match resolve(&args, env) {
            Ok(resolved) => supervision::start(&resolved, stdout, stderr),
            Err(error) => {
                let _ = writeln!(stderr, "minictr: {error}");
                USAGE_EXIT
            }
        },
        Command::Status(args) => match resolve_stop(&args.query, env) {
            Ok(resolved) => supervision::status(&resolved, args.wait, stdout, stderr),
            Err(error) => {
                let _ = writeln!(stderr, "minictr: {error}");
                USAGE_EXIT
            }
        },
        Command::Logs(args) => match resolve_logs(&args, env) {
            Ok(resolved) => supervision::logs(&resolved, stdout, stderr),
            Err(error) => {
                let _ = writeln!(stderr, "minictr: {error}");
                USAGE_EXIT
            }
        },
        Command::Record(command) => match command {
            RecordCommand::List(args) => match resolve_record_list(&args, env) {
                Ok(resolved) => supervision::record_list(&resolved, stdout, stderr),
                Err(error) => {
                    let _ = writeln!(stderr, "minictr: {error}");
                    USAGE_EXIT
                }
            },
            RecordCommand::Remove(args) => match resolve_record_remove(&args, env) {
                Ok(resolved) => supervision::record_remove(&resolved, stdout, stderr),
                Err(error) => {
                    let _ = writeln!(stderr, "minictr: {error}");
                    USAGE_EXIT
                }
            },
            RecordCommand::Prune(args) => match resolve_record_prune(&args, env) {
                Ok(resolved) => supervision::record_prune(&resolved, stdout, stderr),
                Err(error) => {
                    let _ = writeln!(stderr, "minictr: {error}");
                    USAGE_EXIT
                }
            },
        },
        Command::Doctor(args) => {
            let resolved = match resolve_doctor(&args, env) {
                Ok(resolved) => resolved,
                Err(error) => {
                    let _ = writeln!(stderr, "minictr: {error}");
                    let _ = writeln!(stderr, "{help}", help = help());
                    return USAGE_EXIT;
                }
            };
            doctor_resolved(&resolved, &RealQemuProbe, stdout, stderr)
        }
        Command::Ps(args) => {
            let resolved = match resolve_ps(&args, env) {
                Ok(resolved) => resolved,
                Err(error) => {
                    let _ = writeln!(stderr, "minictr: {error}");
                    let _ = writeln!(stderr, "{help}", help = help());
                    return USAGE_EXIT;
                }
            };
            ps_resolved(&resolved, stdout, stderr)
        }
        Command::Stop(args) => {
            let resolved = match resolve_stop(&args, env) {
                Ok(resolved) => resolved,
                Err(error) => {
                    let _ = writeln!(stderr, "minictr: {error}");
                    let _ = writeln!(stderr, "{help}", help = help());
                    return USAGE_EXIT;
                }
            };
            stop_resolved(&resolved, stdout, stderr)
        }
        Command::Image(command) => match command {
            ImageCommand::Build(args) => {
                let resolved = match resolve_build(&args, env) {
                    Ok(resolved) => resolved,
                    Err(error) => {
                        let _ = writeln!(stderr, "minictr: {error}");
                        let _ = writeln!(stderr, "{help}", help = help());
                        return USAGE_EXIT;
                    }
                };
                build_resolved(&resolved, &RealStore, stdout, stderr)
            }
            ImageCommand::BuildMulti(args) => {
                let resolved = match resolve_build_multi(&args, env) {
                    Ok(resolved) => resolved,
                    Err(error) => {
                        let _ = writeln!(stderr, "minictr: {error}");
                        let _ = writeln!(stderr, "{help}", help = help());
                        return USAGE_EXIT;
                    }
                };
                multi_build::build_resolved(&resolved, &RealStore, stdout, stderr)
            }
            ImageCommand::Import(args) => {
                let resolved = match resolve_import(&args, env) {
                    Ok(resolved) => resolved,
                    Err(error) => {
                        let _ = writeln!(stderr, "minictr: {error}");
                        let _ = writeln!(stderr, "{help}", help = help());
                        return USAGE_EXIT;
                    }
                };
                import_resolved(&resolved, &RealStore, stdout, stderr)
            }
            ImageCommand::Export(args) => {
                let resolved = match resolve_export(&args, env) {
                    Ok(resolved) => resolved,
                    Err(error) => {
                        let _ = writeln!(stderr, "minictr: {error}");
                        let _ = writeln!(stderr, "{help}", help = help());
                        return USAGE_EXIT;
                    }
                };
                export_resolved(&resolved, &RealStore, stdout, stderr)
            }
            ImageCommand::List(args) => {
                let resolved = match resolve_list(&args, env) {
                    Ok(resolved) => resolved,
                    Err(error) => {
                        let _ = writeln!(stderr, "minictr: {error}");
                        let _ = writeln!(stderr, "{help}", help = help());
                        return USAGE_EXIT;
                    }
                };
                list_resolved(&resolved, &RealStore, stdout, stderr)
            }
            ImageCommand::Inspect(args) => {
                let resolved = match resolve_inspect(&args, env) {
                    Ok(resolved) => resolved,
                    Err(error) => {
                        let _ = writeln!(stderr, "minictr: {error}");
                        let _ = writeln!(stderr, "{help}", help = help());
                        return USAGE_EXIT;
                    }
                };
                inspect_resolved(&resolved, &RealStore, stdout, stderr)
            }
            ImageCommand::Tag(args) => {
                let resolved = match resolve_tag(&args, env) {
                    Ok(resolved) => resolved,
                    Err(error) => {
                        let _ = writeln!(stderr, "minictr: {error}");
                        let _ = writeln!(stderr, "{help}", help = help());
                        return USAGE_EXIT;
                    }
                };
                tag_resolved(&resolved, &RealStore, stdout, stderr)
            }
            ImageCommand::Remove(args) => {
                let resolved = match resolve_remove(&args, env) {
                    Ok(resolved) => resolved,
                    Err(error) => {
                        let _ = writeln!(stderr, "minictr: {error}");
                        let _ = writeln!(stderr, "{help}", help = help());
                        return USAGE_EXIT;
                    }
                };
                remove_resolved(&resolved, &RealStore, stdout, stderr)
            }
            ImageCommand::Prune(args) => {
                let resolved = match resolve_prune(&args, env) {
                    Ok(resolved) => resolved,
                    Err(error) => {
                        let _ = writeln!(stderr, "minictr: {error}");
                        let _ = writeln!(stderr, "{help}", help = help());
                        return USAGE_EXIT;
                    }
                };
                prune_resolved(&resolved, &RealStore, stdout, stderr)
            }
            ImageCommand::ExportOci(args) => {
                let resolved = match resolve_export_oci(&args, env) {
                    Ok(resolved) => resolved,
                    Err(error) => {
                        let _ = writeln!(stderr, "minictr: {error}");
                        let _ = writeln!(stderr, "{help}", help = help());
                        return USAGE_EXIT;
                    }
                };
                export_oci_resolved(&resolved, &RealStore, stdout, stderr)
            }
            ImageCommand::ImportOci(args) => {
                let resolved = match resolve_import_oci(&args, env) {
                    Ok(resolved) => resolved,
                    Err(error) => {
                        let _ = writeln!(stderr, "minictr: {error}");
                        let _ = writeln!(stderr, "{help}", help = help());
                        return USAGE_EXIT;
                    }
                };
                import_oci_resolved(&resolved, &RealStore, stdout, stderr)
            }
            ImageCommand::PullOci(args) => {
                let resolved = match resolve_pull_oci(&args, env) {
                    Ok(resolved) => resolved,
                    Err(error) => {
                        let _ = writeln!(stderr, "minictr: {error}");
                        let _ = writeln!(stderr, "{help}", help = help());
                        return USAGE_EXIT;
                    }
                };
                pull_oci_resolved(&resolved, &RealStore, stdout, stderr)
            }
        },
    }
}

/// bundle取得の境界。testでは一時storeや偽装で差し替える。
pub trait ImageStore {
    /// image tagを検証済みbundle bytesとして返す。
    fn resolve(&self, store_root: &Path, image: &str) -> Result<Vec<u8>, StoreError>;
    /// digestで指定した検証済みbundle bytesを返す。
    fn resolve_digest(&self, store_root: &Path, digest: [u8; 32]) -> Result<Vec<u8>, StoreError>;
    /// bundle bytesをstoreへimportしてdigestを返す。
    fn import(&self, store_root: &Path, bytes: &[u8]) -> Result<[u8; 32], StoreError>;
    /// digestへimage tagを付ける。
    fn tag(&self, store_root: &Path, name: &str, digest: [u8; 32]) -> Result<(), StoreError>;
    /// 登録済みtagをbyte順で返す。
    fn list_tags(&self, store_root: &Path) -> Result<Vec<TagRecord>, StoreError>;
    /// 一つのtagだけを削除する。blobは保持する。
    fn remove_tag(&self, store_root: &Path, name: &str) -> Result<(), StoreError>;
    /// どのtagからも参照されないblobのdigestをbyte順で返す。
    fn orphans(&self, store_root: &Path) -> Result<Vec<[u8; 32]>, StoreError>;
    /// 未参照blobを一つ削除する。参照中は拒否する。
    fn remove_blob(&self, store_root: &Path, digest: [u8; 32]) -> Result<(), StoreError>;
}

/// bundle store失敗の公開分類。
#[derive(Debug)]
pub enum StoreError {
    /// store操作が失敗した。
    Store(minicontainer_bundle::StoreError),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Store(error) => write!(formatter, "minictr: {error}"),
        }
    }
}

/// 実際のcontent-addressed store。
pub struct RealStore;

impl ImageStore for RealStore {
    fn resolve(&self, store_root: &Path, image: &str) -> Result<Vec<u8>, StoreError> {
        let store = Store::new(store_root).map_err(StoreError::Store)?;
        store.resolve(image).map_err(StoreError::Store)
    }

    fn resolve_digest(&self, store_root: &Path, digest: [u8; 32]) -> Result<Vec<u8>, StoreError> {
        let store = Store::new(store_root).map_err(StoreError::Store)?;
        store.resolve_digest(digest).map_err(StoreError::Store)
    }

    fn import(&self, store_root: &Path, bytes: &[u8]) -> Result<[u8; 32], StoreError> {
        let store = Store::new(store_root).map_err(StoreError::Store)?;
        store.import(bytes).map_err(StoreError::Store)
    }

    fn tag(&self, store_root: &Path, name: &str, digest: [u8; 32]) -> Result<(), StoreError> {
        let store = Store::new(store_root).map_err(StoreError::Store)?;
        store.tag(name, digest).map_err(StoreError::Store)
    }

    fn list_tags(&self, store_root: &Path) -> Result<Vec<TagRecord>, StoreError> {
        let store = Store::new(store_root).map_err(StoreError::Store)?;
        store.list_tags().map_err(StoreError::Store)
    }

    fn remove_tag(&self, store_root: &Path, name: &str) -> Result<(), StoreError> {
        let store = Store::new(store_root).map_err(StoreError::Store)?;
        store.remove_tag(name).map_err(StoreError::Store)
    }

    fn orphans(&self, store_root: &Path) -> Result<Vec<[u8; 32]>, StoreError> {
        let store = Store::new(store_root).map_err(StoreError::Store)?;
        store.orphans().map_err(StoreError::Store)
    }

    fn remove_blob(&self, store_root: &Path, digest: [u8; 32]) -> Result<(), StoreError> {
        let store = Store::new(store_root).map_err(StoreError::Store)?;
        store.remove_blob(digest).map_err(StoreError::Store)
    }
}

/// image build失敗の公開分類。
#[derive(Debug)]
pub enum BuildError {
    /// ELF入力の読み取りが失敗した。
    ElfIo(std::io::Error),
    /// ELF入力が6 MiB上限を超えた。
    ElfTooLarge,
    /// MiniBundleの構築が失敗した。
    Bundle(minicontainer_bundle::BundleError),
    /// store操作が失敗した。
    Store(minicontainer_bundle::StoreError),
}

impl std::fmt::Display for BuildError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ElfIo(error) => write!(formatter, "failed to read ELF input: {error}"),
            Self::ElfTooLarge => formatter.write_str("ELF input exceeds the 6 MiB payload limit"),
            Self::Bundle(error) => write!(formatter, "invalid MiniBundle: {error}"),
            Self::Store(error) => write!(formatter, "{error}"),
        }
    }
}

impl From<minicontainer_bundle::BundleError> for BuildError {
    fn from(error: minicontainer_bundle::BundleError) -> Self {
        Self::Bundle(error)
    }
}

impl From<StoreError> for BuildError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::Store(error) => Self::Store(error),
        }
    }
}

/// image import失敗の公開分類。
#[derive(Debug)]
pub enum ImportError {
    /// bundle fileの読み取りが失敗した。
    BundleIo(std::io::Error),
    /// bundle fileが6 MiB上限を超えた。
    BundleTooLarge,
    /// MiniBundleの検証が失敗した。
    Bundle(minicontainer_bundle::BundleError),
    /// store操作が失敗した。
    Store(minicontainer_bundle::StoreError),
}

impl std::fmt::Display for ImportError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BundleIo(error) => write!(formatter, "failed to read bundle input: {error}"),
            Self::BundleTooLarge => {
                formatter.write_str("bundle input exceeds the 6 MiB bundle limit")
            }
            Self::Bundle(error) => write!(formatter, "invalid MiniBundle: {error}"),
            Self::Store(error) => write!(formatter, "{error}"),
        }
    }
}

impl From<minicontainer_bundle::BundleError> for ImportError {
    fn from(error: minicontainer_bundle::BundleError) -> Self {
        Self::Bundle(error)
    }
}

impl From<StoreError> for ImportError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::Store(error) => Self::Store(error),
        }
    }
}

/// image export失敗の公開分類。
#[derive(Debug)]
pub enum ExportError {
    /// digest指定の形式が不正である。
    InvalidDigest(String),
    /// 出力先に既存のfileがある。
    OutputExists(PathBuf),
    /// 出力fileの書き出しが失敗した。
    OutputIo(std::io::Error),
    /// store操作が失敗した。
    Store(minicontainer_bundle::StoreError),
}

impl std::fmt::Display for ExportError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidDigest(image) => write!(
                formatter,
                "invalid digest `{image}`; expected sha256:<64 lowercase hex digits>"
            ),
            Self::OutputExists(path) => write!(
                formatter,
                "output file already exists at {}",
                path.to_string_lossy()
            ),
            Self::OutputIo(error) => write!(formatter, "failed to write output file: {error}"),
            Self::Store(error) => write!(formatter, "{error}"),
        }
    }
}

impl From<StoreError> for ExportError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::Store(error) => Self::Store(error),
        }
    }
}

impl From<minicontainer_bundle::BundleError> for ExportError {
    fn from(error: minicontainer_bundle::BundleError) -> Self {
        Self::Store(minicontainer_bundle::StoreError::Bundle(error))
    }
}

impl From<InvalidDigestRef> for ExportError {
    fn from(error: InvalidDigestRef) -> Self {
        Self::InvalidDigest(error.0)
    }
}

/// image tag失敗の公開分類。
#[derive(Debug)]
pub enum TagError {
    /// SOURCEのdigest指定の形式が不正である。
    InvalidDigest(String),
    /// store操作が失敗した。
    Store(minicontainer_bundle::StoreError),
}

impl std::fmt::Display for TagError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidDigest(image) => write!(
                formatter,
                "invalid digest `{image}`; expected sha256:<64 lowercase hex digits>"
            ),
            Self::Store(error) => write!(formatter, "{error}"),
        }
    }
}

impl From<StoreError> for TagError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::Store(error) => Self::Store(error),
        }
    }
}

impl From<minicontainer_bundle::BundleError> for TagError {
    fn from(error: minicontainer_bundle::BundleError) -> Self {
        Self::Store(minicontainer_bundle::StoreError::Bundle(error))
    }
}

impl From<InvalidDigestRef> for TagError {
    fn from(error: InvalidDigestRef) -> Self {
        Self::InvalidDigest(error.0)
    }
}

/// `Runner::run`と`execute`へ渡すrunの不変入力。`RunRequest`のCLI側の形。
pub struct RunSpec<'a> {
    /// 実行するMiniBundle bytes。
    pub bundle: &'a [u8],
    /// QEMUが起動するminiOS kernel。
    pub kernel: &'a Path,
    /// UART control eventを待つ全体の期限。
    pub timeout: Duration,
    /// QEMUへ渡すguest resource量。
    pub resources: QemuResources,
    /// instance stateを書くdirectoryと`ps`の表示label。`None`なら記録しない。
    pub instances: Option<InstanceRegistration<'a>>,
    /// guestへ転送するstdin stream。`None`のrunは`STDIN` frameを送らない。
    /// TTYでは`io::empty()` (即EOF)、非TTYでは実stdinを渡す。
    pub input: Option<Box<dyn Read + Send>>,
}

/// guest実行の境界。testではQEMUなしの偽装で差し替える。
pub trait Runner {
    /// bundleをQEMU上で実行し、guest出力を書き出しながらoutcomeを返す。
    ///
    /// guestのstdout chunkは`stdout`へ、stderr chunkは`stderr`へ、runの終了を
    /// 待たず書き出す。書き出し失敗はrunを中断する型付きerrorとして返す。
    /// `spec.instances`があれば、runtimeはQEMU起動直後にinstance stateを
    /// 記録し、終了時に消す。
    fn run(
        &self,
        spec: RunSpec<'_>,
        stdout: &mut dyn Write,
        stderr: &mut dyn Write,
    ) -> Result<RunOutcome, RuntimeError>;

    /// bundleをQEMU上でdetachedに起動し、guest Readyの確認後にinstanceを
    /// 返す。戻った後の停止と回収は`minictr stop`へ委ねられる。
    fn detach(&self, spec: RunSpec<'_>) -> Result<DetachedInstance, RuntimeError>;
}

/// guest出力をhostの標準入出力へ逐次転送するsink。
struct CliSink<'a> {
    stdout: &'a mut dyn Write,
    stderr: &'a mut dyn Write,
}

impl<'a> CliSink<'a> {
    fn new(stdout: &'a mut dyn Write, stderr: &'a mut dyn Write) -> Self {
        Self { stdout, stderr }
    }
}

impl OutputSink for CliSink<'_> {
    fn push(&mut self, event: &SessionEvent) -> io::Result<()> {
        // pipe越しでも進行が見えるよう、chunkごとにflushする。
        // v2のタスク終了だけをPID付きで表示し、全体codeはexecuteが写像する。
        match event {
            SessionEvent::Stdout(bytes) => {
                self.stdout.write_all(bytes)?;
                self.stdout.flush()
            }
            SessionEvent::Stderr(bytes) => {
                self.stderr.write_all(bytes)?;
                self.stderr.flush()
            }
            SessionEvent::ProcExit(result) => {
                writeln!(
                    self.stderr,
                    "minictr: process pid={} code={}",
                    result.pid, result.code
                )?;
                self.stderr.flush()
            }
            SessionEvent::Ready | SessionEvent::Diagnostic(_) | SessionEvent::Exit(_) => Ok(()),
        }
    }
}

/// 実際のhost runtime。
pub struct RealRunner;

/// 最初に届いたsignal番号。0は未着を表す。
static RECORDED_SIGNAL: AtomicI32 = AtomicI32::new(0);
/// 届いたsignalの累計数。
static RECORDED_COUNT: AtomicU32 = AtomicU32::new(0);

/// `RealRunner`がruntimeへ供給するsignalの観測点。
struct CliInterrupts;

impl InterruptSource for CliInterrupts {
    fn poll(&self) -> Option<SignalObservation> {
        observe_signals(&RECORDED_SIGNAL, &RECORDED_COUNT)
    }
}

fn observe_signals(first: &AtomicI32, count: &AtomicU32) -> Option<SignalObservation> {
    let recorded = HostSignal::from_signo(first.load(Ordering::Acquire))?;
    Some(SignalObservation {
        first: recorded,
        count: count.load(Ordering::Acquire),
    })
}

extern "C" fn record_signal(signal: libc::c_int) {
    // handler内ではasync-signal-safeなatomicのstoreのみを行う。最初のsignal
    // だけが転送対象として意味を持ち、以降は数だけを数える。
    RECORDED_SIGNAL
        .compare_exchange(0, signal, Ordering::AcqRel, Ordering::Acquire)
        .ok();
    RECORDED_COUNT.fetch_add(1, Ordering::AcqRel);
}

impl Runner for RealRunner {
    fn run(
        &self,
        spec: RunSpec<'_>,
        stdout: &mut dyn Write,
        stderr: &mut dyn Write,
    ) -> Result<RunOutcome, RuntimeError> {
        install_signal_handlers();
        let interrupts = CliInterrupts;
        let runtime = Runtime::new(SystemProcessBackend::new());
        runtime.run_with_sink(
            RunRequest {
                bundle: spec.bundle,
                kernel: spec.kernel,
                deadline: spec.timeout,
                resources: spec.resources,
                input: spec.input,
                interrupts: Some(&interrupts),
                instances: spec.instances,
            },
            &mut CliSink::new(stdout, stderr),
        )
    }

    fn detach(&self, spec: RunSpec<'_>) -> Result<DetachedInstance, RuntimeError> {
        install_signal_handlers();
        let interrupts = CliInterrupts;
        let runtime = DetachedRuntime::new(SystemDetachBackend::new());
        // detached runはstate記録が必須である。`run_resolved`は常に登録情報を
        // 渡すが、Noneのspecを受けた場合は追跡不能なinstanceを残さないよう
        // 拒否する。
        let Some(instances) = spec.instances else {
            return Err(RuntimeError::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a detached run requires instance state",
            )));
        };
        runtime.run(DetachRequest {
            bundle: spec.bundle,
            kernel: spec.kernel,
            deadline: spec.timeout,
            resources: spec.resources,
            interrupts: Some(&interrupts),
            instances,
        })
    }
}

/// SIGINT/SIGTERMを捕捉してruntimeへ報告するhandlerを設定する。
/// QEMUは別のprocess groupにいるため端末のCtrl-Cは直接届かず、この経路
/// だけが全signalの入口になる。捕捉するhandlerはexec後にdefaultへ戻る
/// ため、QEMUへ設定を継承しない。
fn install_signal_handlers() {
    // SAFETY: handler内ではsignal-safeでない処理を一切行わない。
    unsafe {
        libc::signal(
            libc::SIGINT,
            record_signal as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGTERM,
            record_signal as *const () as libc::sighandler_t,
        );
    }
}

/// 解決済みrunを実行し、process終了codeを返す。
pub fn run_resolved(
    resolved: &ResolvedRun,
    runner: &dyn Runner,
    store: &dyn ImageStore,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let bundle = match store.resolve(&resolved.store, &resolved.image) {
        Ok(bundle) => bundle,
        Err(error) => {
            let _ = writeln!(stderr, "{error}");
            return RUNTIME_EXIT;
        }
    };
    // instance stateを書けないstoreではrunを始めない。追跡できないQEMUを
    // 起動したままにしないため、runnerへ渡す前にdirectoryの開放を確認する。
    let instances_dir = match InstanceDir::open(&resolved.store) {
        Ok(dir) => dir,
        Err(error) => {
            let _ = writeln!(stderr, "minictr: {error}");
            return RUNTIME_EXIT;
        }
    };
    // 非TTYのstdinだけをguestへ転送する。TTYでは対話入力を待たずEOFだけを
    // 送り、detached runはstdin経路を持たない。
    let input: Option<Box<dyn Read + Send>> = if resolved.detach {
        None
    } else if io::stdin().is_terminal() {
        Some(Box::new(io::empty()))
    } else {
        Some(Box::new(io::stdin()))
    };
    let spec = RunSpec {
        bundle: &bundle,
        kernel: &resolved.kernel,
        timeout: resolved.timeout,
        resources: QemuResources {
            memory_mib: resolved.memory_mib,
            cpus: resolved.cpus,
        },
        instances: Some(InstanceRegistration {
            dir: &instances_dir,
            image: &resolved.image,
            program: OsStr::new(QEMU_PROGRAM),
        }),
        input,
    };
    if resolved.detach {
        return match runner.detach(spec) {
            Ok(instance) => {
                // detached runの結果はinstance idだけである。scriptから
                // `minictr stop`へ渡せるよう装飾なしで出す。
                let _ = writeln!(stdout, "{}", instance.id);
                0
            }
            Err(error) => {
                let _ = writeln!(stderr, "minictr: {error}");
                RUNTIME_EXIT
            }
        };
    }
    execute(spec, runner, stdout, stderr)
}

/// 解決済み`image build`を実行し、process終了codeを返す。
pub fn build_resolved(
    resolved: &ResolvedBuild,
    store: &dyn ImageStore,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let digest = match build_and_store(resolved, store) {
        Ok(digest) => digest,
        Err(error) => {
            let _ = writeln!(stderr, "minictr: {error}");
            return RUNTIME_EXIT;
        }
    };
    if let Err(error) = writeln!(
        stdout,
        "{image} sha256:{digest}",
        image = resolved.image,
        digest = format_digest(digest)
    ) {
        let _ = writeln!(stderr, "minictr: failed to write stdout: {error}");
        return RUNTIME_EXIT;
    }
    // `main` ends with `process::exit`, which skips destructors, so a piped
    // success line must be flushed explicitly before reporting success.
    if let Err(error) = stdout.flush() {
        let _ = writeln!(stderr, "minictr: failed to flush stdout: {error}");
        return RUNTIME_EXIT;
    }
    0
}

/// 解決済み`image import`を実行し、process終了codeを返す。
pub fn import_resolved(
    resolved: &ResolvedImport,
    store: &dyn ImageStore,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let digest = match import_and_store(resolved, store) {
        Ok(digest) => digest,
        Err(error) => {
            let _ = writeln!(stderr, "minictr: {error}");
            return RUNTIME_EXIT;
        }
    };
    if let Err(error) = writeln!(
        stdout,
        "{image} sha256:{digest}",
        image = resolved.image,
        digest = format_digest(digest)
    ) {
        let _ = writeln!(stderr, "minictr: failed to write stdout: {error}");
        return RUNTIME_EXIT;
    }
    // `main` ends with `process::exit`, which skips destructors, so a piped
    // success line must be flushed explicitly before reporting success.
    if let Err(error) = stdout.flush() {
        let _ = writeln!(stderr, "minictr: failed to flush stdout: {error}");
        return RUNTIME_EXIT;
    }
    0
}

/// 解決済み`image export`を実行し、process終了codeを返す。
pub fn export_resolved(
    resolved: &ResolvedExport,
    store: &dyn ImageStore,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let digest = match export_and_write(resolved, store) {
        Ok(digest) => digest,
        Err(error) => {
            let _ = writeln!(stderr, "minictr: {error}");
            return RUNTIME_EXIT;
        }
    };
    if let Err(error) = writeln!(
        stdout,
        "{image} sha256:{digest}",
        image = resolved.image,
        digest = format_digest(digest)
    ) {
        let _ = writeln!(stderr, "minictr: failed to write stdout: {error}");
        return RUNTIME_EXIT;
    }
    // `main` ends with `process::exit`, which skips destructors, so a piped
    // success line must be flushed explicitly before reporting success.
    if let Err(error) = stdout.flush() {
        let _ = writeln!(stderr, "minictr: failed to flush stdout: {error}");
        return RUNTIME_EXIT;
    }
    0
}

/// 解決済み`image list`を実行し、process終了codeを返す。
pub fn list_resolved(
    resolved: &ResolvedList,
    store: &dyn ImageStore,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let records = match store.list_tags(&resolved.store) {
        Ok(records) => records,
        Err(error) => {
            let _ = writeln!(stderr, "{error}");
            return RUNTIME_EXIT;
        }
    };
    if let Err(error) = writeln!(stdout, "TAG\tDIGEST") {
        let _ = writeln!(stderr, "minictr: failed to write stdout: {error}");
        return RUNTIME_EXIT;
    }
    for record in &records {
        if let Err(error) = writeln!(
            stdout,
            "{name}\tsha256:{digest}",
            name = record.name,
            digest = format_digest(record.digest),
        ) {
            let _ = writeln!(stderr, "minictr: failed to write stdout: {error}");
            return RUNTIME_EXIT;
        }
    }
    if let Err(error) = stdout.flush() {
        let _ = writeln!(stderr, "minictr: failed to flush stdout: {error}");
        return RUNTIME_EXIT;
    }
    0
}

/// AGE列の起点と比べる現在のunix epoch秒。時計がepochより前なら0とする。
fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// `ps`と`record list`のAGE列の表示。記録時刻からの経過秒を最短の単位へ畳む。
fn format_age(seconds: u64) -> String {
    if seconds < 120 {
        format!("{seconds}s")
    } else if seconds < 7_200 {
        format!("{}m", seconds / 60)
    } else if seconds < 172_800 {
        format!("{}h", seconds / 3_600)
    } else {
        format!("{}d", seconds / 86_400)
    }
}

/// 解決済み`ps`を実行し、process終了codeを返す。
pub fn ps_resolved(resolved: &ResolvedPs, stdout: &mut dyn Write, stderr: &mut dyn Write) -> i32 {
    let dir = match InstanceDir::open(&resolved.store) {
        Ok(dir) => dir,
        Err(error) => {
            let _ = writeln!(stderr, "minictr: {error}");
            return RUNTIME_EXIT;
        }
    };
    let rows = match dir.list() {
        Ok(rows) => rows,
        Err(error) => {
            let _ = writeln!(stderr, "minictr: {error}");
            return RUNTIME_EXIT;
        }
    };
    let now = unix_now();
    if let Err(error) = writeln!(stdout, "INSTANCE\tPID\tIMAGE\tSTATE\tAGE") {
        let _ = writeln!(stderr, "minictr: failed to write stdout: {error}");
        return RUNTIME_EXIT;
    }
    for row in &rows {
        let line = match row {
            InstanceRow::Known { id, state, status } => format!(
                "{id}\t{pid}\t{image}\t{status}\t{age}",
                pid = state.pid,
                image = state.image,
                status = status.name(),
                age = format_age(now.saturating_sub(state.started)),
            ),
            // parse不能なfileは識別子だけを残し、残りの列を欠損として出す。
            InstanceRow::Corrupt { id } => format!("{id}\t-\t-\tcorrupt\t-"),
        };
        if let Err(error) = writeln!(stdout, "{line}") {
            let _ = writeln!(stderr, "minictr: failed to write stdout: {error}");
            return RUNTIME_EXIT;
        }
    }
    if let Err(error) = stdout.flush() {
        let _ = writeln!(stderr, "minictr: failed to flush stdout: {error}");
        return RUNTIME_EXIT;
    }
    0
}

/// 解決済み`stop`を実行し、process終了codeを返す。
///
/// 成功時はinstance idだけをstdoutへ出す。既に消えていたinstanceは
/// 残骸の回収だけを行い、その旨をstderrへ報告して成功とする。記録IDは
/// `supervision::stop`が記録の登録したQEMUを止める。
pub fn stop_resolved(
    resolved: &ResolvedStop,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    if resolved.id.starts_with("r-") {
        return supervision::stop(resolved, stdout, stderr);
    }
    let dir = match InstanceDir::open(&resolved.store) {
        Ok(dir) => dir,
        Err(error) => {
            let _ = writeln!(stderr, "minictr: {error}");
            return RUNTIME_EXIT;
        }
    };
    match dir.stop(&resolved.id, resolved.timeout) {
        Ok(report) => {
            if report.outcome == StopOutcome::AlreadyGone {
                let _ = writeln!(
                    stderr,
                    "minictr: instance {} was already gone; collected its state",
                    report.id
                );
            }
            let _ = writeln!(stdout, "{}", report.id);
            0
        }
        Err(error @ StopError::InvalidId(_)) => {
            let _ = writeln!(stderr, "minictr: {error}");
            let _ = writeln!(stderr, "{help}", help = help());
            USAGE_EXIT
        }
        Err(error) => {
            let _ = writeln!(stderr, "minictr: {error}");
            RUNTIME_EXIT
        }
    }
}

/// 解決済み`image inspect`を実行し、process終了codeを返す。
pub fn inspect_resolved(
    resolved: &ResolvedInspect,
    store: &dyn ImageStore,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let bytes = match store.resolve(&resolved.store, &resolved.image) {
        Ok(bytes) => bytes,
        Err(error) => {
            let _ = writeln!(stderr, "{error}");
            return RUNTIME_EXIT;
        }
    };
    let bundle = match parse(&bytes) {
        Ok(bundle) => bundle,
        Err(error) => {
            let _ = writeln!(stderr, "minictr: invalid stored bundle: {error}");
            return RUNTIME_EXIT;
        }
    };
    let mut output = format!(
        "tag: {tag}\nname: {name}\ndigest: sha256:{digest}\nargs: {args}\nelf-bytes: {elf}\n",
        tag = resolved.image,
        name = bundle.manifest.name(),
        digest = format_digest(bundle.header.digest),
        args = bundle.manifest.args().count(),
        elf = bundle.elf.len(),
    );
    // v1の出力は安定した5行のまま変えない。v2では先頭5行が先頭imageと
    // ELF領域合計しか表さないため、image数とimageごとの行を後ろへ足す。
    // imageの番号は起動時のPIDと同じである。
    if bundle.manifest.version() >= 2 {
        output.push_str(&format_manifest_images(&bundle));
    }
    if let Err(error) = stdout.write_all(output.as_bytes()) {
        let _ = writeln!(stderr, "minictr: failed to write stdout: {error}");
        return RUNTIME_EXIT;
    }
    if let Err(error) = stdout.flush() {
        let _ = writeln!(stderr, "minictr: failed to flush stdout: {error}");
        return RUNTIME_EXIT;
    }
    0
}

/// manifestの`images: N`行と、imageごとの`image I: NAME args=K elf-bytes=B`行。
/// `elf=`を持たないv1の単一imageはELF領域全体を占める。
fn format_manifest_images(bundle: &Bundle<'_>) -> String {
    let images: Vec<_> = bundle.manifest.images().collect();
    let mut lines = format!("images: {}\n", images.len());
    for (index, image) in images.iter().enumerate() {
        let elf_bytes = image
            .elf()
            .map_or(bundle.elf.len() as u64, |range| range.end - range.start);
        lines.push_str(&format!(
            "image {index}: {name} args={args} elf-bytes={elf_bytes}\n",
            name = image.name(),
            args = image.args().count(),
        ));
    }
    lines
}

/// `run`と同じQEMU program。runtimeの起動commandと対にする。
const QEMU_PROGRAM: &str = "qemu-system-riscv64";

/// QEMU version確認の境界。testでは偽装で差し替える。
pub trait QemuProbe {
    /// `qemu-system-riscv64 --version`の標準出力を返す。
    fn version_output(&self) -> Result<String, QemuError>;
}

/// QEMU検査が失敗した理由。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QemuError {
    /// programが見つからない。
    Missing,
    /// version確認が非0終了した。
    Failed { status: Option<i32> },
    /// version行を読めない。
    Malformed,
    /// versionが互換性下限未満である。
    TooOld(Version),
}

/// 実際のQEMU version確認。
pub struct RealQemuProbe;

impl QemuProbe for RealQemuProbe {
    fn version_output(&self) -> Result<String, QemuError> {
        let mut command = std::process::Command::new(QEMU_PROGRAM);
        command.arg("--version");
        version_command_output(&mut command)
    }
}

/// version確認のcommandを実行し、標準出力を返す。programが無ければ
/// `Missing`、起動できないか成功で終わらなければ`Failed`である。
fn version_command_output(command: &mut std::process::Command) -> Result<String, QemuError> {
    let output = command.output().map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => QemuError::Missing,
        _ => QemuError::Failed { status: None },
    })?;
    if !output.status.success() {
        return Err(QemuError::Failed {
            status: output.status.code(),
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// 三要素のtool version。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version {
    major: u32,
    minor: u32,
    patch: u32,
}

impl Version {
    const fn new(major: u32, minor: u32, patch: u32) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// QEMUの互換性下限。`cargo xtask setup`の検査と対にする。
const QEMU_FLOOR: Version = Version::new(8, 2, 0);

/// QEMU version行をparseし、互換性下限を検査する。
fn parse_qemu_version(output: &str) -> Result<Version, QemuError> {
    let token = output
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("QEMU emulator version "))
        .and_then(|version| version.split_whitespace().next())
        .ok_or(QemuError::Malformed)?;
    let version = parse_numeric_version(token).ok_or(QemuError::Malformed)?;
    if version < QEMU_FLOOR {
        return Err(QemuError::TooOld(version));
    }
    Ok(version)
}

fn parse_numeric_version(token: &str) -> Option<Version> {
    let mut components = token.split('.');
    let major = components.next()?.parse().ok()?;
    let minor = components.next()?.parse().ok()?;
    let patch = components.next()?.parse().ok()?;
    if components.next().is_some() {
        return None;
    }
    Some(Version::new(major, minor, patch))
}

/// host別のQEMU導入手順。`cargo xtask setup`の案内と対にする。
fn qemu_install_hint() -> &'static str {
    #[cfg(target_os = "macos")]
    return "brew install qemu";
    #[cfg(target_os = "linux")]
    return "sudo apt-get install qemu-system-misc";
    #[allow(unreachable_code)]
    "install a QEMU package that provides qemu-system-riscv64"
}

/// host別のQEMU更新手順。`cargo xtask setup`の案内と対にする。
fn qemu_upgrade_hint() -> &'static str {
    #[cfg(target_os = "macos")]
    return "brew upgrade qemu";
    #[cfg(target_os = "linux")]
    return "sudo apt-get update && sudo apt-get install qemu-system-misc";
    #[allow(unreachable_code)]
    "upgrade the installed QEMU package"
}

fn qemu_failure(error: QemuError) -> String {
    match error {
        QemuError::Missing => format!(
            "{QEMU_PROGRAM} is not installed; fix: {}",
            qemu_install_hint()
        ),
        QemuError::Failed { status } => format!(
            "{QEMU_PROGRAM} --version failed with status {}; fix: reinstall QEMU",
            status
                .map(|value| value.to_string())
                .unwrap_or_else(|| "unknown".to_owned())
        ),
        QemuError::Malformed => {
            format!("could not parse {QEMU_PROGRAM} --version output; fix: reinstall QEMU")
        }
        QemuError::TooOld(version) => format!(
            "QEMU {version} is too old ({QEMU_FLOOR} or newer is required); fix: {}",
            qemu_upgrade_hint()
        ),
    }
}

/// QEMUの存在とversion下限を検査する。成功時は表示用のprogramとversionを返す。
fn check_qemu(probe: &dyn QemuProbe) -> Result<String, String> {
    let version = probe
        .version_output()
        .and_then(|output| parse_qemu_version(&output))
        .map_err(qemu_failure)?;
    Ok(format!("{QEMU_PROGRAM} {version}"))
}

/// kernel fileの存在と種別をmetadataだけで検査する。成功時は表示用の
/// pathとbyte数を返す。環境は変更しない。
fn check_kernel(kernel: &Path) -> Result<String, String> {
    let path = display_path(kernel);
    let metadata = std::fs::metadata(kernel).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => format!(
            "kernel file is missing at {path}; fix: build the miniOS kernel and pass --kernel PATH"
        ),
        _ => format!("cannot stat kernel file at {path}; fix: check the path"),
    })?;
    if !metadata.is_file() {
        return Err(format!(
            "kernel path is not a file at {path}; fix: build the miniOS kernel and pass --kernel PATH"
        ));
    }
    if metadata.len() == 0 {
        return Err(format!(
            "kernel file is empty at {path}; fix: rebuild the miniOS kernel and pass --kernel PATH"
        ));
    }
    Ok(format!("{path} ({} bytes)", metadata.len()))
}

/// store rootの存在と種別をmetadataだけで検査する。成功時は表示用の
/// pathを返す。`Store::new`と違い、存在しないstoreを作らない。
fn check_store(store: &Path) -> Result<String, String> {
    let path = display_path(store);
    let metadata = std::fs::metadata(store).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => format!(
            "store root is missing at {path}; fix: run minictr image build --store {path} IMAGE ELF"
        ),
        _ => format!("cannot stat store root at {path}; fix: check the path"),
    })?;
    if !metadata.is_dir() {
        return Err(format!(
            "store root is not a directory at {path}; fix: pass --store PATH or set MINICTR_STORE"
        ));
    }
    Ok(path)
}

/// 診断行へ載せるpath表示。非UTF-8は置換し、改行はescapeして一行を保つ。
fn display_path(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\r', "\\r")
        .replace('\n', "\\n")
}

/// 解決済みdoctorを実行し、process終了codeを返す。QEMU、kernel、store
/// の検査をすべて列挙し、一つでも失敗したら1で終わる。環境は変更しない。
pub fn doctor_resolved(
    resolved: &ResolvedDoctor,
    probe: &dyn QemuProbe,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let checks = [
        ("qemu", check_qemu(probe)),
        ("kernel", check_kernel(&resolved.kernel)),
        ("store", check_store(&resolved.store)),
    ];
    let total = checks.len();
    let mut passed = 0;
    let mut report = String::new();
    for (name, result) in &checks {
        match result {
            Ok(detail) => {
                passed += 1;
                report.push_str(&format!("{name}: ok {detail}\n"));
            }
            Err(reason) => {
                report.push_str(&format!("{name}: fail {reason}\n"));
            }
        }
    }
    report.push_str(&format!("summary: passed {passed}/{total} checks\n"));
    if let Err(error) = stdout.write_all(report.as_bytes()) {
        let _ = writeln!(stderr, "minictr: failed to write stdout: {error}");
        return RUNTIME_EXIT;
    }
    if let Err(error) = stdout.flush() {
        let _ = writeln!(stderr, "minictr: failed to flush stdout: {error}");
        return RUNTIME_EXIT;
    }
    if passed == total { 0 } else { DOCTOR_EXIT }
}

/// 解決済み`image remove`を実行し、process終了codeを返す。
pub fn remove_resolved(
    resolved: &ResolvedRemove,
    store: &dyn ImageStore,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    if let Err(error) = store.remove_tag(&resolved.store, &resolved.image) {
        let _ = writeln!(stderr, "{error}");
        return RUNTIME_EXIT;
    }
    if let Err(error) = writeln!(stdout, "{image} removed", image = resolved.image) {
        let _ = writeln!(stderr, "minictr: failed to write stdout: {error}");
        return RUNTIME_EXIT;
    }
    if let Err(error) = stdout.flush() {
        let _ = writeln!(stderr, "minictr: failed to flush stdout: {error}");
        return RUNTIME_EXIT;
    }
    0
}

/// 解決済み`image tag`を実行し、process終了codeを返す。
pub fn tag_resolved(
    resolved: &ResolvedTag,
    store: &dyn ImageStore,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let digest = match tag_image(resolved, store) {
        Ok(digest) => digest,
        Err(error) => {
            let _ = writeln!(stderr, "minictr: {error}");
            return RUNTIME_EXIT;
        }
    };
    if let Err(error) = writeln!(
        stdout,
        "{target} sha256:{digest}",
        target = resolved.target,
        digest = format_digest(digest)
    ) {
        let _ = writeln!(stderr, "minictr: failed to write stdout: {error}");
        return RUNTIME_EXIT;
    }
    // `main` ends with `process::exit`, which skips destructors, so a piped
    // success line must be flushed explicitly before reporting success.
    if let Err(error) = stdout.flush() {
        let _ = writeln!(stderr, "minictr: failed to flush stdout: {error}");
        return RUNTIME_EXIT;
    }
    0
}

/// 解決済み`image prune`を実行し、process終了codeを返す。`--force`の
/// ない呼び出しは候補の表示だけで削除しない。
pub fn prune_resolved(
    resolved: &ResolvedPrune,
    store: &dyn ImageStore,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let orphans = match store.orphans(&resolved.store) {
        Ok(orphans) => orphans,
        Err(error) => {
            let _ = writeln!(stderr, "{error}");
            return RUNTIME_EXIT;
        }
    };
    if resolved.force {
        prune_force(&resolved.store, store, &orphans, stdout, stderr)
    } else {
        prune_list(&orphans, stdout, stderr)
    }
}

/// 候補の表示だけを行い、削除しない。
fn prune_list(orphans: &[[u8; 32]], stdout: &mut dyn Write, stderr: &mut dyn Write) -> i32 {
    for digest in orphans {
        if let Err(error) = writeln!(stdout, "sha256:{}", format_digest(*digest)) {
            let _ = writeln!(stderr, "minictr: failed to write stdout: {error}");
            return RUNTIME_EXIT;
        }
    }
    if let Err(error) = stdout.flush() {
        let _ = writeln!(stderr, "minictr: failed to flush stdout: {error}");
        return RUNTIME_EXIT;
    }
    0
}

/// 候補を一つずつ削除する。削除直前に参照状態を再確認し、再参照は
/// 飛ばす。store側も参照中blobの削除を拒否する。部分失敗は個別に
/// 報告し、一つでもあればhost失敗で終わる。
fn prune_force(
    store_root: &Path,
    store: &dyn ImageStore,
    orphans: &[[u8; 32]],
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let mut failed = false;
    for digest in orphans {
        let line = format!("sha256:{}", format_digest(*digest));
        let records = match store.list_tags(store_root) {
            Ok(records) => records,
            Err(StoreError::Store(inner)) => {
                let _ = writeln!(stderr, "minictr: failed to re-check references: {inner}");
                failed = true;
                continue;
            }
        };
        if records.iter().any(|record| record.digest == *digest) {
            let _ = writeln!(stderr, "minictr: {line} is referenced; skipping");
            continue;
        }
        match store.remove_blob(store_root, *digest) {
            Ok(()) => {
                if let Err(error) = writeln!(stdout, "{line}") {
                    let _ = writeln!(stderr, "minictr: failed to write stdout: {error}");
                    return RUNTIME_EXIT;
                }
            }
            Err(StoreError::Store(minicontainer_bundle::StoreError::BlobReferenced)) => {
                let _ = writeln!(stderr, "minictr: {line} is referenced; skipping");
            }
            Err(StoreError::Store(inner)) => {
                let _ = writeln!(stderr, "minictr: failed to remove {line}: {inner}");
                failed = true;
            }
        }
    }
    if let Err(error) = stdout.flush() {
        let _ = writeln!(stderr, "minictr: failed to flush stdout: {error}");
        return RUNTIME_EXIT;
    }
    if failed { RUNTIME_EXIT } else { 0 }
}

/// storeのbundle bytesをOCI Image Layoutへexportし、成功行を出す。
pub fn export_oci_resolved(
    resolved: &ResolvedExportOci,
    store: &dyn ImageStore,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let bytes = match store.resolve(&resolved.store, &resolved.image) {
        Ok(bytes) => bytes,
        Err(error) => {
            let _ = writeln!(stderr, "{error}");
            return RUNTIME_EXIT;
        }
    };
    let exported = match minicontainer_oci::export_bundle(&bytes, &resolved.output) {
        Ok(exported) => exported,
        Err(error) => {
            let _ = writeln!(stderr, "minictr: {error}");
            return RUNTIME_EXIT;
        }
    };
    if let Err(error) = writeln!(
        stdout,
        "{image} oci-layout sha256:{digest}",
        image = resolved.image,
        digest = format_digest(exported.index)
    ) {
        let _ = writeln!(stderr, "minictr: failed to write stdout: {error}");
        return RUNTIME_EXIT;
    }
    if let Err(error) = stdout.flush() {
        let _ = writeln!(stderr, "minictr: failed to flush stdout: {error}");
        return RUNTIME_EXIT;
    }
    0
}

/// OCI Image Layoutを検証してstoreへimportし、成功行を出す。検証が通る
/// までstoreを変更しない。
pub fn import_oci_resolved(
    resolved: &ResolvedImportOci,
    store: &dyn ImageStore,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let bundle = match minicontainer_oci::import_bundle(&resolved.dir) {
        Ok(bundle) => bundle,
        Err(error) => {
            let _ = writeln!(stderr, "minictr: {error}");
            return RUNTIME_EXIT;
        }
    };
    let digest = match store.import(&resolved.store, &bundle) {
        Ok(digest) => digest,
        Err(error) => {
            let _ = writeln!(stderr, "{error}");
            return RUNTIME_EXIT;
        }
    };
    if let Err(error) = store.tag(&resolved.store, &resolved.image, digest) {
        let _ = writeln!(stderr, "{error}");
        return RUNTIME_EXIT;
    }
    if let Err(error) = writeln!(
        stdout,
        "{image} sha256:{digest}",
        image = resolved.image,
        digest = format_digest(digest)
    ) {
        let _ = writeln!(stderr, "minictr: failed to write stdout: {error}");
        return RUNTIME_EXIT;
    }
    if let Err(error) = stdout.flush() {
        let _ = writeln!(stderr, "minictr: failed to flush stdout: {error}");
        return RUNTIME_EXIT;
    }
    0
}

/// registryから匿名pullしてstoreへimportし、成功行を出す。参照のparseと
/// pullの検証が通るまでstoreを変更しない。
pub fn pull_oci_resolved(
    resolved: &ResolvedPullOci,
    store: &dyn ImageStore,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let reference = match minicontainer_oci::parse_reference(&resolved.reference) {
        Ok(reference) => reference,
        Err(error) => {
            let _ = writeln!(stderr, "minictr: {error}");
            return RUNTIME_EXIT;
        }
    };
    let bundle = match minicontainer_oci::pull_bundle(
        &reference,
        &minicontainer_oci::PullOptions::default(),
    ) {
        Ok(bundle) => bundle,
        Err(error) => {
            let _ = writeln!(stderr, "minictr: {error}");
            return RUNTIME_EXIT;
        }
    };
    let digest = match store.import(&resolved.store, &bundle) {
        Ok(digest) => digest,
        Err(error) => {
            let _ = writeln!(stderr, "{error}");
            return RUNTIME_EXIT;
        }
    };
    if let Err(error) = store.tag(&resolved.store, &resolved.image, digest) {
        let _ = writeln!(stderr, "{error}");
        return RUNTIME_EXIT;
    }
    if let Err(error) = writeln!(
        stdout,
        "{image} sha256:{digest}",
        image = resolved.image,
        digest = format_digest(digest)
    ) {
        let _ = writeln!(stderr, "minictr: failed to write stdout: {error}");
        return RUNTIME_EXIT;
    }
    if let Err(error) = stdout.flush() {
        let _ = writeln!(stderr, "minictr: failed to flush stdout: {error}");
        return RUNTIME_EXIT;
    }
    0
}

/// ELFのmetadata確認、上限付きread、bundle構築、import、tagを順に行う。
/// ELFの中身は検証せずminiOSのloaderへ委ねる。tag失敗後に残る未参照
/// blobは消さない。同じbytesは再利用でき、rollbackのほうがstore操作を
/// 複雑にするためである。
fn build_and_store(
    resolved: &ResolvedBuild,
    store: &dyn ImageStore,
) -> Result<[u8; 32], BuildError> {
    let elf = read_elf(&resolved.elf)?;
    let args: Vec<&str> = resolved.args.iter().map(String::as_str).collect();
    let bundle = build(ImageSpec {
        name: &resolved.image,
        args: &args,
        elf: &elf,
    })?;
    let digest = store.import(&resolved.store, &bundle)?;
    store.tag(&resolved.store, &resolved.image, digest)?;
    Ok(digest)
}

/// ELF入力をmetadata確認つきの上限付きで読む。本体を読む前に6 MiBを
/// 超える入力を拒否し、metadata確認後に伸びた入力もsentinelで拒否する。
fn read_elf(path: &Path) -> Result<Vec<u8>, BuildError> {
    read_elf_with(path, &|path| File::open(path))
}

/// `read_elf`の本体。open境界だけを注入可能にし、metadata確認を先に
/// 行う順序は変えない。
fn read_elf_with(
    path: &Path,
    open: &dyn Fn(&Path) -> std::io::Result<File>,
) -> Result<Vec<u8>, BuildError> {
    read_bounded_with(path, open).map_err(|error| match error {
        BoundedReadError::Io(error) => BuildError::ElfIo(error),
        BoundedReadError::TooLarge => BuildError::ElfTooLarge,
    })
}

/// bundle file入力をmetadata確認つきの上限付きで読む。本体を読む前に
/// 6 MiBを超える入力を拒否し、metadata確認後に伸びた入力もsentinelで拒否する。
fn read_bundle(path: &Path) -> Result<Vec<u8>, ImportError> {
    read_bundle_with(path, &|path| File::open(path))
}

/// `read_bundle`の本体。open境界だけを注入可能にし、metadata確認を先に
/// 行う順序は変えない。
fn read_bundle_with(
    path: &Path,
    open: &dyn Fn(&Path) -> std::io::Result<File>,
) -> Result<Vec<u8>, ImportError> {
    read_bounded_with(path, open).map_err(|error| match error {
        BoundedReadError::Io(error) => ImportError::BundleIo(error),
        BoundedReadError::TooLarge => ImportError::BundleTooLarge,
    })
}

/// 上限付き入力読みの失敗。呼び出し側が用途別のerrorへ写像する。
#[derive(Debug)]
enum BoundedReadError {
    /// 入力の読み取りが失敗した。
    Io(std::io::Error),
    /// 入力が6 MiB上限を超えた。
    TooLarge,
}

/// metadata確認つき上限付きreadの共有本体。open境界だけを注入可能にし、
/// 種類別のerrorへの写像は呼び出し側が行う。
fn read_bounded_with(
    path: &Path,
    open: &dyn Fn(&Path) -> std::io::Result<File>,
) -> Result<Vec<u8>, BoundedReadError> {
    read_bounded_with_limit(path, open, MAX_BUNDLE_LEN)
}

/// 複数ELFの合計にも上限を適用し、伸長したfileをsentinelで検出する。
fn read_bounded_with_limit(
    path: &Path,
    open: &dyn Fn(&Path) -> std::io::Result<File>,
    limit: u64,
) -> Result<Vec<u8>, BoundedReadError> {
    if std::fs::metadata(path).map_err(BoundedReadError::Io)?.len() > limit {
        return Err(BoundedReadError::TooLarge);
    }
    let file = open(path).map_err(BoundedReadError::Io)?;
    if file.metadata().map_err(BoundedReadError::Io)?.len() > limit {
        return Err(BoundedReadError::TooLarge);
    }
    let mut bounded = file.take(limit + 1);
    let mut bytes = Vec::new();
    bounded
        .read_to_end(&mut bytes)
        .map_err(BoundedReadError::Io)?;
    let len = u64::try_from(bytes.len()).map_err(|_| BoundedReadError::TooLarge)?;
    if len > limit {
        return Err(BoundedReadError::TooLarge);
    }
    Ok(bytes)
}

/// bundle fileの上限付きread、検証、import、tagを順に行う。検証より
/// 先にstoreへ触れないため、不正bundleではstoreを変更しない。manifest
/// 内のnameは書き換えず、CLIのtagだけを付ける。
fn import_and_store(
    resolved: &ResolvedImport,
    store: &dyn ImageStore,
) -> Result<[u8; 32], ImportError> {
    let bytes = read_bundle(&resolved.file)?;
    parse(&bytes)?;
    let digest = store.import(&resolved.store, &bytes)?;
    store.tag(&resolved.store, &resolved.image, digest)?;
    Ok(digest)
}

/// tag名と`sha256:`付きdigest指定の区別。
enum ImageRef<'a> {
    Tag(&'a str),
    Digest([u8; 32]),
}

/// `sha256:`で始まるが64桁の小文字16進数を続けないIMAGE。
#[derive(Debug)]
pub struct InvalidDigestRef(String);

/// IMAGEをtagまたはdigest指定に分ける。`sha256:`接頭辞のない64桁は
/// digestではなくtagとして扱う。
fn split_image_ref(image: &str) -> Result<ImageRef<'_>, InvalidDigestRef> {
    let Some(encoded) = image.strip_prefix("sha256:") else {
        return Ok(ImageRef::Tag(image));
    };
    let digest = parse_digest(encoded).ok_or_else(|| InvalidDigestRef(image.to_owned()))?;
    Ok(ImageRef::Digest(digest))
}

/// tagまたはdigest指定のIMAGEを、storeが検証したbundle bytesとして返す。
fn resolve_image_ref<E>(
    store: &dyn ImageStore,
    store_root: &Path,
    image: &str,
) -> Result<Vec<u8>, E>
where
    E: From<InvalidDigestRef> + From<StoreError>,
{
    let bytes = match split_image_ref(image)? {
        ImageRef::Tag(name) => store.resolve(store_root, name)?,
        ImageRef::Digest(digest) => store.resolve_digest(store_root, digest)?,
    };
    Ok(bytes)
}

/// bundleの解決、出力先の存在確認、atomic書き出しを順に行う。解決に
/// 失敗したら出力先へ触れず、既存の出力先は上書きしない。
fn export_and_write(
    resolved: &ResolvedExport,
    store: &dyn ImageStore,
) -> Result<[u8; 32], ExportError> {
    let bytes = resolve_image_ref::<ExportError>(store, &resolved.store, &resolved.image)?;
    write_output_file(&resolved.output, &bytes)?;
    Ok(parse(&bytes)?.header.digest)
}

/// SOURCEを検証済みbundleとして解決してから、そのdigestへTARGETを付ける。
/// 解決に失敗したらstoreを変えない。既存のTARGETは`image import`と同じく
/// atomicに置き換える。
fn tag_image(resolved: &ResolvedTag, store: &dyn ImageStore) -> Result<[u8; 32], TagError> {
    let bytes = resolve_image_ref::<TagError>(store, &resolved.store, &resolved.source)?;
    let digest = parse(&bytes)?.header.digest;
    store.tag(&resolved.store, &resolved.target, digest)?;
    Ok(digest)
}

/// 既存の出力先を拒否してからatomicに書き出す。
fn write_output_file(destination: &Path, bytes: &[u8]) -> Result<(), ExportError> {
    match std::fs::symlink_metadata(destination) {
        Ok(_) => {
            return Err(ExportError::OutputExists(destination.to_path_buf()));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(ExportError::OutputIo(error)),
    }
    atomic_write_file(destination, bytes).map_err(ExportError::OutputIo)
}

static NEXT_EXPORT_FILE: AtomicU64 = AtomicU64::new(0);
const EXPORT_TEMP_ATTEMPTS: usize = 128;

/// 一時fileへの書き出しとrenameで出力先をatomicに作る。storeの
/// `atomic_write`と同じ手順で、失敗時は一時fileを残さない。
fn atomic_write_file(destination: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let directory = destination.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "atomic destination has no parent directory",
        )
    })?;

    for _ in 0..EXPORT_TEMP_ATTEMPTS {
        let sequence = NEXT_EXPORT_FILE.fetch_add(1, Ordering::Relaxed);
        let temporary = directory.join(format!(
            ".minicontainer-export-{}-{sequence}",
            std::process::id()
        ));
        let mut file = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        };

        let write_result = file.write_all(bytes).and_then(|()| file.sync_all());
        drop(file);
        if let Err(error) = write_result {
            let _ = std::fs::remove_file(&temporary);
            return Err(error);
        }
        if let Err(error) = std::fs::rename(&temporary, destination) {
            let _ = std::fs::remove_file(&temporary);
            return Err(error);
        }
        return Ok(());
    }

    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not allocate a unique atomic temporary file",
    ))
}

/// 取得済みbundleを実行し、guest入出力をhostへ接続する。
pub fn execute(
    spec: RunSpec<'_>,
    runner: &dyn Runner,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    // Guest bytes are already streamed to stdout and stderr while the run
    // is in progress; only the exit code mapping and the final flush remain.
    let outcome = match runner.run(spec, stdout, stderr) {
        Ok(outcome) => outcome,
        Err(error) => {
            let _ = writeln!(stderr, "minictr: {error}");
            return RUNTIME_EXIT;
        }
    };
    // `main` ends with `process::exit`, which skips destructors, so buffered
    // standard streams must be flushed explicitly before reporting success.
    if let Err(error) = stdout.flush() {
        let _ = writeln!(stderr, "minictr: failed to flush stdout: {error}");
        return RUNTIME_EXIT;
    }
    if let Err(error) = stderr.flush() {
        let _ = writeln!(stderr, "minictr: failed to flush stderr: {error}");
        return RUNTIME_EXIT;
    }
    match u8::try_from(outcome.exit_code) {
        Ok(code) => i32::from(code),
        Err(_) => {
            let _ = writeln!(
                stderr,
                "minictr: guest exit code {} is outside 0-255",
                outcome.exit_code
            );
            RUNTIME_EXIT
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use minicontainer_bundle::{ImageSpec, build};
    use std::{
        cell::{Cell, RefCell},
        collections::VecDeque,
        ffi::OsString,
        io,
        sync::atomic::{AtomicU64, Ordering},
    };

    static NEXT_TEMP_STORE: AtomicU64 = AtomicU64::new(0);

    struct UnusedEnv;

    impl Environ for UnusedEnv {
        fn store_override(&self) -> Option<OsString> {
            None
        }

        fn kernel_override(&self) -> Option<OsString> {
            None
        }

        fn home(&self) -> Option<OsString> {
            None
        }
    }

    struct FakeRunner {
        results: RefCell<VecDeque<Result<RunOutcome, RuntimeError>>>,
        detach_result: RefCell<Option<Result<DetachedInstance, RuntimeError>>>,
    }

    impl FakeRunner {
        fn ok(outcome: RunOutcome) -> Self {
            Self {
                results: RefCell::new(VecDeque::from([Ok(outcome)])),
                detach_result: RefCell::new(None),
            }
        }

        fn err(error: RuntimeError) -> Self {
            Self {
                results: RefCell::new(VecDeque::from([Err(error)])),
                detach_result: RefCell::new(None),
            }
        }

        fn detaching(result: Result<DetachedInstance, RuntimeError>) -> Self {
            Self {
                results: RefCell::new(VecDeque::new()),
                detach_result: RefCell::new(Some(result)),
            }
        }
    }

    /// `execute`呼び出しの既定入力。`kernel`はfake runnerが触れないため
    /// 実在しないpathでよい。
    fn spec(bundle: &[u8]) -> RunSpec<'_> {
        RunSpec {
            bundle,
            kernel: Path::new("/kernel"),
            timeout: Duration::from_secs(5),
            resources: QemuResources::DEFAULT,
            instances: None,
            input: None,
        }
    }

    impl Runner for FakeRunner {
        fn run(
            &self,
            _spec: RunSpec<'_>,
            stdout: &mut dyn Write,
            stderr: &mut dyn Write,
        ) -> Result<RunOutcome, RuntimeError> {
            let outcome = self.results.borrow_mut().pop_front().expect("one run")?;
            // Simulates the streaming RealRunner: guest bytes reach the host
            // writers during the run, and a broken pipe aborts it as a
            // consumer failure.
            stdout
                .write_all(&outcome.stdout)
                .map_err(RuntimeError::Consumer)?;
            stderr
                .write_all(&outcome.stderr)
                .map_err(RuntimeError::Consumer)?;
            Ok(outcome)
        }

        fn detach(&self, _spec: RunSpec<'_>) -> Result<DetachedInstance, RuntimeError> {
            self.detach_result
                .borrow_mut()
                .take()
                .expect("one detach call")
        }
    }

    struct FakeStore {
        result: Result<Vec<u8>, String>,
    }

    impl ImageStore for FakeStore {
        fn resolve(&self, _store_root: &Path, _image: &str) -> Result<Vec<u8>, StoreError> {
            self.result
                .clone()
                .map_err(|_| StoreError::Store(minicontainer_bundle::StoreError::UnsafeStorePath))
        }

        fn resolve_digest(
            &self,
            _store_root: &Path,
            _digest: [u8; 32],
        ) -> Result<Vec<u8>, StoreError> {
            panic!("run tests do not resolve digests");
        }

        fn import(&self, _store_root: &Path, _bytes: &[u8]) -> Result<[u8; 32], StoreError> {
            panic!("run tests do not import bundles");
        }

        fn tag(
            &self,
            _store_root: &Path,
            _name: &str,
            _digest: [u8; 32],
        ) -> Result<(), StoreError> {
            panic!("run tests do not tag bundles");
        }

        fn list_tags(&self, _store_root: &Path) -> Result<Vec<TagRecord>, StoreError> {
            panic!("run tests do not list tags");
        }

        fn remove_tag(&self, _store_root: &Path, _name: &str) -> Result<(), StoreError> {
            panic!("run tests do not remove tags");
        }

        fn orphans(&self, _store_root: &Path) -> Result<Vec<[u8; 32]>, StoreError> {
            panic!("run tests do not list orphans");
        }

        fn remove_blob(&self, _store_root: &Path, _digest: [u8; 32]) -> Result<(), StoreError> {
            panic!("run tests do not remove blobs");
        }
    }

    struct QueryStore {
        bundle: Vec<u8>,
        records: Vec<TagRecord>,
    }

    impl ImageStore for QueryStore {
        fn resolve(&self, _store_root: &Path, _image: &str) -> Result<Vec<u8>, StoreError> {
            Ok(self.bundle.clone())
        }

        fn resolve_digest(
            &self,
            _store_root: &Path,
            _digest: [u8; 32],
        ) -> Result<Vec<u8>, StoreError> {
            panic!("image query tests do not resolve digests");
        }

        fn import(&self, _store_root: &Path, _bytes: &[u8]) -> Result<[u8; 32], StoreError> {
            panic!("image query tests do not import bundles");
        }

        fn tag(
            &self,
            _store_root: &Path,
            _name: &str,
            _digest: [u8; 32],
        ) -> Result<(), StoreError> {
            panic!("image query tests do not tag bundles");
        }

        fn list_tags(&self, _store_root: &Path) -> Result<Vec<TagRecord>, StoreError> {
            Ok(self.records.clone())
        }

        fn remove_tag(&self, _store_root: &Path, _name: &str) -> Result<(), StoreError> {
            panic!("image query tests do not remove tags");
        }

        fn orphans(&self, _store_root: &Path) -> Result<Vec<[u8; 32]>, StoreError> {
            panic!("image query tests do not list orphans");
        }

        fn remove_blob(&self, _store_root: &Path, _digest: [u8; 32]) -> Result<(), StoreError> {
            panic!("image query tests do not remove blobs");
        }
    }

    struct RecordingStore {
        calls: RefCell<Vec<String>>,
        imported: RefCell<Vec<u8>>,
        tagged: RefCell<Vec<(String, [u8; 32])>>,
        digest: [u8; 32],
        fail_tag: bool,
    }

    impl RecordingStore {
        fn ok(digest: [u8; 32]) -> Self {
            Self {
                calls: RefCell::new(Vec::new()),
                imported: RefCell::new(Vec::new()),
                tagged: RefCell::new(Vec::new()),
                digest,
                fail_tag: false,
            }
        }

        fn tag_fails(digest: [u8; 32]) -> Self {
            Self {
                calls: RefCell::new(Vec::new()),
                imported: RefCell::new(Vec::new()),
                tagged: RefCell::new(Vec::new()),
                digest,
                fail_tag: true,
            }
        }
    }

    impl ImageStore for RecordingStore {
        fn resolve(&self, _store_root: &Path, _image: &str) -> Result<Vec<u8>, StoreError> {
            panic!("image build tests do not resolve tags");
        }

        fn resolve_digest(
            &self,
            _store_root: &Path,
            _digest: [u8; 32],
        ) -> Result<Vec<u8>, StoreError> {
            panic!("image build tests do not resolve digests");
        }

        fn import(&self, _store_root: &Path, bytes: &[u8]) -> Result<[u8; 32], StoreError> {
            self.calls.borrow_mut().push("import".to_owned());
            *self.imported.borrow_mut() = bytes.to_vec();
            Ok(self.digest)
        }

        fn tag(&self, _store_root: &Path, name: &str, digest: [u8; 32]) -> Result<(), StoreError> {
            self.calls.borrow_mut().push(format!("tag {name}"));
            self.tagged.borrow_mut().push((name.to_owned(), digest));
            if self.fail_tag {
                return Err(StoreError::Store(
                    minicontainer_bundle::StoreError::UnsafeStorePath,
                ));
            }
            Ok(())
        }

        fn list_tags(&self, _store_root: &Path) -> Result<Vec<TagRecord>, StoreError> {
            panic!("image build tests do not list tags");
        }

        fn remove_tag(&self, _store_root: &Path, _name: &str) -> Result<(), StoreError> {
            panic!("image build tests do not remove tags");
        }

        fn orphans(&self, _store_root: &Path) -> Result<Vec<[u8; 32]>, StoreError> {
            panic!("image build tests do not list orphans");
        }

        fn remove_blob(&self, _store_root: &Path, _digest: [u8; 32]) -> Result<(), StoreError> {
            panic!("image build tests do not remove blobs");
        }
    }

    fn resolved_build(elf: &Path) -> ResolvedBuild {
        ResolvedBuild {
            image: "hello".to_owned(),
            elf: elf.to_path_buf(),
            args: vec!["fast".to_owned()],
            store: Path::new("/store").to_path_buf(),
        }
    }

    fn write_temp_elf(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let id = NEXT_TEMP_STORE.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "minictr-test-elf-{}-{id}-{name}",
            std::process::id()
        ));
        std::fs::write(&path, bytes).unwrap();
        path
    }

    fn outcome(stdout: &[u8], stderr: &[u8], exit_code: u32) -> RunOutcome {
        RunOutcome {
            process_exits: Vec::new(),
            stdout: stdout.to_vec(),
            stderr: stderr.to_vec(),
            exit_code,
            diagnostics: Vec::new(),
        }
    }

    /// `run`の解決済み入力。`store`はrunがinstance stateを書くため、
    /// 実在するscratch rootを指す。呼び出し側が`config.store`を消す。
    fn resolved() -> ResolvedRun {
        ResolvedRun {
            image: "hello".to_owned(),
            store: temp_store_root("resolved-run"),
            kernel: Path::new("/kernel").to_path_buf(),
            timeout: Duration::from_secs(5),
            memory_mib: 128,
            cpus: 1,
            detach: false,
        }
    }

    struct FailingWriter {
        message: &'static str,
    }

    impl Write for FailingWriter {
        fn write(&mut self, _bytes: &[u8]) -> io::Result<usize> {
            Err(io::Error::other(self.message))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct FailAfterWriter {
        remaining: usize,
        message: &'static str,
    }

    impl Write for FailAfterWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.remaining == 0 {
                return Err(io::Error::other(self.message));
            }
            let written = bytes.len().min(self.remaining);
            self.remaining -= written;
            Ok(written)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Buffers writes like a piped standard stream and reports the buffered
    /// bytes only through an explicit flush, which can fail.
    struct FlushFailingWriter {
        buffered: Vec<u8>,
        message: &'static str,
    }

    impl Write for FlushFailingWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.buffered.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::other(self.message))
        }
    }

    // Catches losing guest bytes or remapping a normal guest exit code.
    #[test]
    fn forwards_guest_streams_and_exit_code() {
        let runner = FakeRunner::ok(outcome(b"out", b"err", 42));
        let store = FakeStore {
            result: Ok(vec![1, 2, 3]),
        };
        let config = resolved();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = run_resolved(&config, &runner, &store, &mut stdout, &mut stderr);

        assert_eq!(code, 42);
        assert_eq!(stdout, b"out");
        assert_eq!(stderr, b"err");
        std::fs::remove_dir_all(&config.store).unwrap();
    }

    // Catches dropping configured resource limits between resolve and run:
    // the runner observes the exact values carried by ResolvedRun.
    #[test]
    fn forwards_configured_limits_to_the_runner() {
        struct RecordingRunner {
            seen: RefCell<Option<QemuResources>>,
        }

        impl Runner for RecordingRunner {
            fn run(
                &self,
                spec: RunSpec<'_>,
                _stdout: &mut dyn Write,
                _stderr: &mut dyn Write,
            ) -> Result<RunOutcome, RuntimeError> {
                *self.seen.borrow_mut() = Some(spec.resources);
                Ok(outcome(b"", b"", 0))
            }

            fn detach(&self, _spec: RunSpec<'_>) -> Result<DetachedInstance, RuntimeError> {
                panic!("this test does not detach")
            }
        }

        let runner = RecordingRunner {
            seen: RefCell::new(None),
        };
        let store = FakeStore {
            result: Ok(vec![1, 2, 3]),
        };
        let mut config = resolved();
        config.memory_mib = 256;
        config.cpus = 2;
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = run_resolved(&config, &runner, &store, &mut stdout, &mut stderr);

        assert_eq!(code, 0);
        assert_eq!(
            *runner.seen.borrow(),
            Some(QemuResources {
                memory_mib: 256,
                cpus: 2,
            })
        );
        std::fs::remove_dir_all(&config.store).unwrap();
    }

    // Catches a run reaching the runner without its instance registration:
    // the runner must see the state directory and the image label so the
    // runtime can record the QEMU process before the loop starts.
    #[test]
    fn run_passes_the_instance_registration_to_the_runner() {
        struct CapturingRunner {
            seen: RefCell<Option<String>>,
        }

        impl Runner for CapturingRunner {
            fn run(
                &self,
                spec: RunSpec<'_>,
                _stdout: &mut dyn Write,
                _stderr: &mut dyn Write,
            ) -> Result<RunOutcome, RuntimeError> {
                *self.seen.borrow_mut() = spec
                    .instances
                    .map(|registration| registration.image.to_owned());
                Ok(outcome(b"", b"", 0))
            }

            fn detach(&self, _spec: RunSpec<'_>) -> Result<DetachedInstance, RuntimeError> {
                panic!("this test does not detach")
            }
        }

        let root = temp_store_root("run-instances");
        let runner = CapturingRunner {
            seen: RefCell::new(None),
        };
        let store = FakeStore {
            result: Ok(vec![1, 2, 3]),
        };
        let mut config = resolved();
        let unused = std::mem::replace(&mut config.store, root.clone());
        std::fs::remove_dir_all(&unused).unwrap();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = run_resolved(&config, &runner, &store, &mut stdout, &mut stderr);

        assert_eq!(code, 0);
        assert_eq!(*runner.seen.borrow(), Some("hello".to_owned()));
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches a run starting without a usable state directory: an unsafe
    // store must stop the run before the runner is invoked, not degrade to
    // an untracked QEMU.
    #[test]
    #[cfg(unix)]
    fn run_fails_when_instance_state_is_unavailable() {
        use std::os::unix::fs::symlink;

        struct NeverRunner;

        impl Runner for NeverRunner {
            fn run(
                &self,
                _spec: RunSpec<'_>,
                _stdout: &mut dyn Write,
                _stderr: &mut dyn Write,
            ) -> Result<RunOutcome, RuntimeError> {
                panic!("the runner must not run without a state directory")
            }

            fn detach(&self, _spec: RunSpec<'_>) -> Result<DetachedInstance, RuntimeError> {
                panic!("the runner must not run without a state directory")
            }
        }

        let target = temp_store_root("run-instances-target");
        let link = temp_store_root("run-instances-link");
        std::fs::remove_dir_all(&link).unwrap();
        symlink(&target, &link).unwrap();
        let store = FakeStore {
            result: Ok(vec![1, 2, 3]),
        };
        let mut config = resolved();
        let unused = std::mem::replace(&mut config.store, link.clone());
        std::fs::remove_dir_all(&unused).unwrap();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = run_resolved(&config, &NeverRunner, &store, &mut stdout, &mut stderr);

        assert_eq!(code, RUNTIME_EXIT);
        assert!(String::from_utf8_lossy(&stderr).contains("instance state"));
        std::fs::remove_file(&link).unwrap();
        std::fs::remove_dir_all(&target).unwrap();
    }

    // Catches a detached run printing anything but the bare instance id:
    // scripts feed stdout into `minictr stop`, so it must carry only the id.
    #[test]
    fn run_detach_prints_the_instance_id() {
        let runner = FakeRunner::detaching(Ok(DetachedInstance {
            id: "i-7".to_owned(),
            pid: 7,
        }));
        let store = FakeStore {
            result: Ok(vec![1, 2, 3]),
        };
        let mut config = resolved();
        config.detach = true;
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = run_resolved(&config, &runner, &store, &mut stdout, &mut stderr);

        assert_eq!(code, 0);
        assert_eq!(stdout, b"i-7\n");
        assert!(stderr.is_empty());
        std::fs::remove_dir_all(&config.store).unwrap();
    }

    // Catches a failed detached start looking like success or leaking an id:
    // the handshake failure must surface as a runtime error with no id.
    #[test]
    fn run_detach_maps_a_boot_failure_to_a_runtime_error() {
        let runner = FakeRunner::detaching(Err(RuntimeError::DetachedBoot {
            status: minicontainer_runtime::ProcessStatus {
                code: Some(1),
                success: false,
            },
            diagnostics: "qemu: could not open kernel".to_owned(),
        }));
        let store = FakeStore {
            result: Ok(vec![1, 2, 3]),
        };
        let mut config = resolved();
        config.detach = true;
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = run_resolved(&config, &runner, &store, &mut stdout, &mut stderr);

        assert_eq!(code, RUNTIME_EXIT);
        assert!(stdout.is_empty(), "a failed detach must not print an id");
        assert!(String::from_utf8_lossy(&stderr).contains("QEMU exited"));
        std::fs::remove_dir_all(&config.store).unwrap();
    }

    // Catches stop collecting a dead instance's debris: a stale row must be
    // reported, the payload dir and state file removed, and the id printed.
    #[test]
    fn stop_collects_a_stale_instance() {
        let root = temp_store_root("stop-stale");
        let payload = std::env::temp_dir().join(format!(
            "minicontainer-run-stop-test-{}",
            std::process::id()
        ));
        std::fs::create_dir(&payload).unwrap();
        // `open`で`run/`を作ってからstate fileを置く。pid 2^32-2は
        // 実在しないためstaleとして分類される。
        InstanceDir::open(&root).unwrap();
        let stale = "i-4294967294";
        std::fs::write(
            root.join("run").join(format!("{stale}.state")),
            format!(
                "minicontainer-state-v1\npid=4294967294\ntoken=1\ncomm=dead\nimage=gone\nstarted=0\npayload={}\n",
                payload.display()
            ),
        )
        .unwrap();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = real_main(
            [
                OsString::from("stop"),
                OsString::from("--store"),
                root.clone().into_os_string(),
                OsString::from(stale),
            ],
            &UnusedEnv,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, 0);
        assert_eq!(stdout, format!("{stale}\n").as_bytes());
        assert!(String::from_utf8_lossy(&stderr).contains("already gone"));
        assert!(!payload.exists(), "the stale payload dir must be removed");
        assert!(!root.join("run").join(format!("{stale}.state")).exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches a double stop (or stopping a never-registered id) reporting
    // success: without a state file the command must fail as unknown.
    #[test]
    fn stop_reports_an_unknown_instance() {
        let root = temp_store_root("stop-unknown");
        std::fs::create_dir_all(root.join("run")).unwrap();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = real_main(
            [
                OsString::from("stop"),
                OsString::from("--store"),
                root.clone().into_os_string(),
                OsString::from("i-4242"),
            ],
            &UnusedEnv,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, RUNTIME_EXIT);
        assert!(stdout.is_empty());
        assert!(String::from_utf8_lossy(&stderr).contains("not registered"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches stop signaling a process it cannot identify: a corrupt state
    // file must fail without touching the process or removing the file.
    #[test]
    fn stop_refuses_a_corrupt_state() {
        let root = temp_store_root("stop-corrupt");
        std::fs::create_dir_all(root.join("run")).unwrap();
        let path = root.join("run").join("i-7.state");
        std::fs::write(&path, b"\x00\xffnot a state").unwrap();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = real_main(
            [
                OsString::from("stop"),
                OsString::from("--store"),
                root.clone().into_os_string(),
                OsString::from("i-7"),
            ],
            &UnusedEnv,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, RUNTIME_EXIT);
        assert!(String::from_utf8_lossy(&stderr).contains("corrupt"));
        assert!(path.exists(), "a corrupt state file must survive stop");
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches a malformed id reaching `stop`: the CLI must reject it as a
    // usage error before any state directory is opened.
    #[test]
    fn stop_rejects_a_noncanonical_id_as_a_usage_error() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = real_main(
            [OsString::from("stop"), OsString::from("x-1")],
            &UnusedEnv,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, USAGE_EXIT);
        assert!(String::from_utf8_lossy(&stderr).contains("invalid instance id"));
    }

    // Catches mapping a nonzero guest exit to success or to a host error.
    #[test]
    fn preserves_a_nonzero_guest_exit() {
        let runner = FakeRunner::ok(outcome(b"", b"", 3));
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = execute(spec(b"bundle"), &runner, &mut stdout, &mut stderr);

        assert_eq!(code, 3);
        assert!(stderr.is_empty());
    }

    // Catches truncating a guest exit code that does not fit a Unix status.
    #[test]
    fn maps_an_out_of_range_guest_exit_to_a_host_error() {
        let runner = FakeRunner::ok(outcome(b"out", b"", 256));
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = execute(spec(b"bundle"), &runner, &mut stdout, &mut stderr);

        assert_eq!(code, RUNTIME_EXIT);
        assert_eq!(stdout, b"out");
        assert!(String::from_utf8_lossy(&stderr).contains("outside 0-255"));
    }

    // Catches reporting a host runtime failure as a guest exit.
    #[test]
    fn maps_a_runtime_failure_to_a_host_error() {
        let runner = FakeRunner::err(RuntimeError::Io(io::Error::other("qemu gone")));
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = execute(spec(b"bundle"), &runner, &mut stdout, &mut stderr);

        assert_eq!(code, RUNTIME_EXIT);
        assert!(String::from_utf8_lossy(&stderr).contains("minictr:"));
    }

    // Catches mapping an interrupted run to anything but the documented host
    // failure: SIGINT/SIGTERM abort the run as exit 125 with the signal named
    // in the diagnostic.
    #[test]
    fn maps_an_interrupted_run_to_a_host_error() {
        let runner = FakeRunner::err(RuntimeError::Interrupted(HostSignal::Terminate));
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = execute(spec(b"bundle"), &runner, &mut stdout, &mut stderr);

        assert_eq!(code, RUNTIME_EXIT);
        assert!(
            String::from_utf8_lossy(&stderr).contains("interrupted by SIGTERM"),
            "the interrupt diagnostic must name the signal, got {:?}",
            String::from_utf8_lossy(&stderr)
        );
    }

    // Catches the handler-facing observation dropping or reordering the first
    // signal: no signal must report nothing, and a recorded SIGINT/SIGTERM
    // must surface with its cumulative count.
    #[test]
    fn signal_observation_reports_first_signal_and_count() {
        let first = AtomicI32::new(0);
        let count = AtomicU32::new(0);
        assert_eq!(observe_signals(&first, &count), None);

        first.store(libc::SIGINT, Ordering::SeqCst);
        count.store(1, Ordering::SeqCst);
        assert_eq!(
            observe_signals(&first, &count),
            Some(SignalObservation {
                first: HostSignal::Interrupt,
                count: 1,
            })
        );

        first.store(libc::SIGTERM, Ordering::SeqCst);
        count.store(3, Ordering::SeqCst);
        assert_eq!(
            observe_signals(&first, &count),
            Some(SignalObservation {
                first: HostSignal::Terminate,
                count: 3,
            })
        );
    }

    // Catches the CLI losing Ctrl-C or SIGTERM: once the handlers are
    // installed, a signal must be recorded instead of killing minictr, the
    // first one kept and later ones only counted. A child run of this test
    // binary raises the signals, so the handlers and the recorded signal never
    // reach other tests.
    #[test]
    fn installed_handlers_record_the_first_signal_and_count_the_rest() {
        const CHILD: &str = "MINICTR_TEST_SIGNAL_CHILD";
        if std::env::var_os(CHILD).is_some() {
            install_signal_handlers();
            assert_eq!(CliInterrupts.poll(), None);
            // SAFETY: raiseは呼び出したthreadへ配送し、handlerはatomicを
            // 更新するだけである。
            unsafe {
                libc::raise(libc::SIGINT);
                libc::raise(libc::SIGTERM);
            }
            assert_eq!(
                CliInterrupts.poll(),
                Some(SignalObservation {
                    first: HostSignal::Interrupt,
                    count: 2,
                })
            );
            return;
        }
        // test名は`module_path!`から先頭のcrate名を除いたpathで始まる。
        let module = module_path!().split_once("::").unwrap().1;
        let name =
            format!("{module}::installed_handlers_record_the_first_signal_and_count_the_rest");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        // handlerが無ければ子はSIGINTで終わる。filterが外れると0件のまま
        // 成功するため、1件を走らせたことも見る。
        assert!(
            output.status.success() && stdout.contains("running 1 test"),
            "{:?}\n{stdout}{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // Catches ignoring a broken host stdout pipe and exiting zero.
    #[test]
    fn maps_a_stdout_write_failure_to_a_host_error() {
        let runner = FakeRunner::ok(outcome(b"out", b"", 0));
        let mut stdout = FailingWriter {
            message: "stdout broken",
        };
        let mut stderr = Vec::new();

        let code = execute(spec(b"bundle"), &runner, &mut stdout, &mut stderr);

        assert_eq!(code, RUNTIME_EXIT);
        assert!(
            String::from_utf8_lossy(&stderr).contains("output consumer failed"),
            "stderr was {:?}",
            String::from_utf8_lossy(&stderr)
        );
    }

    // Catches ignoring a broken host stderr pipe and exiting zero.
    #[test]
    fn maps_a_stderr_write_failure_to_a_host_error() {
        let runner = FakeRunner::ok(outcome(b"", b"err", 0));
        let mut stdout = Vec::new();
        let mut stderr = FailingWriter {
            message: "stderr broken",
        };

        let code = execute(spec(b"bundle"), &runner, &mut stdout, &mut stderr);

        assert_eq!(code, RUNTIME_EXIT);
        assert_eq!(stdout, b"");
    }

    // Catches losing buffered guest bytes when the host stdout flush fails:
    // without an explicit flush, `process::exit` would still report success.
    #[test]
    fn maps_a_stdout_flush_failure_to_a_host_error() {
        let runner = FakeRunner::ok(outcome(b"out", b"", 42));
        let mut stdout = FlushFailingWriter {
            buffered: Vec::new(),
            message: "stdout flush broken",
        };
        let mut stderr = Vec::new();

        let code = execute(spec(b"bundle"), &runner, &mut stdout, &mut stderr);

        assert_eq!(code, RUNTIME_EXIT);
        assert!(
            String::from_utf8_lossy(&stderr).contains("failed to flush stdout"),
            "stderr was {:?}",
            String::from_utf8_lossy(&stderr)
        );
    }

    // Catches losing buffered guest bytes when the host stderr flush fails.
    #[test]
    fn maps_a_stderr_flush_failure_to_a_host_error() {
        let runner = FakeRunner::ok(outcome(b"", b"err", 42));
        let mut stdout = Vec::new();
        let mut stderr = FlushFailingWriter {
            buffered: Vec::new(),
            message: "stderr flush broken",
        };

        let code = execute(spec(b"bundle"), &runner, &mut stdout, &mut stderr);

        assert_eq!(code, RUNTIME_EXIT);
        assert_eq!(stdout, b"");
    }

    /// Exposes written bytes only through an explicit flush, like a piped
    /// standard stream observed from the reader side.
    struct FlushGatedWriter {
        buffered: Vec<u8>,
        visible: Vec<u8>,
    }

    impl FlushGatedWriter {
        fn new() -> Self {
            Self {
                buffered: Vec::new(),
                visible: Vec::new(),
            }
        }

        fn visible(&self) -> &[u8] {
            &self.visible
        }
    }

    impl Write for FlushGatedWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.buffered.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.visible
                .extend_from_slice(std::mem::take(&mut self.buffered).as_slice());
            Ok(())
        }
    }

    // Catches routing guest bytes to the wrong host stream: stdout chunks go
    // to stdout, stderr chunks to stderr, and protocol events are ignored.
    #[test]
    fn cli_sink_forwards_each_chunk_to_its_own_stream() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        {
            let mut sink = CliSink::new(&mut stdout, &mut stderr);
            sink.push(&SessionEvent::Ready).unwrap();
            sink.push(&SessionEvent::Stdout(b"out\n".to_vec())).unwrap();
            sink.push(&SessionEvent::Diagnostic(b"diag".to_vec()))
                .unwrap();
            sink.push(&SessionEvent::Stderr(b"err\n".to_vec())).unwrap();
            sink.push(&SessionEvent::Exit(0)).unwrap();
        }

        assert_eq!(stdout, b"out\n");
        assert_eq!(stderr, b"err\n");
    }

    // PID別結果をstderrへ即時公開し、stdoutと混ぜない。
    #[test]
    fn cli_sink_flushes_process_exit_results() {
        let mut stdout = Vec::new();
        let mut stderr = FlushGatedWriter::new();
        let mut sink = CliSink::new(&mut stdout, &mut stderr);
        sink.push(&SessionEvent::ProcExit(
            minios_abi::control::ProcExitPayload { pid: 1, code: 70 },
        ))
        .unwrap();
        assert!(stdout.is_empty());
        assert_eq!(stderr.visible(), b"minictr: process pid=1 code=70\n");
    }

    // Catches holding a chunk past the guest's next frame when piped: each
    // chunk is flushed before push returns, so progress stays observable.
    #[test]
    fn cli_sink_flushes_each_chunk_before_push_returns() {
        let mut stdout = FlushGatedWriter::new();
        let mut stderr = Vec::new();
        {
            let mut sink = CliSink::new(&mut stdout, &mut stderr);
            sink.push(&SessionEvent::Stdout(b"no newline yet".to_vec()))
                .unwrap();
            assert_eq!(stdout.visible(), b"no newline yet");
        }
    }

    // Catches swallowing a broken pipe mid-run: the write error propagates so
    // the runtime aborts with a typed consumer failure.
    #[test]
    fn cli_sink_propagates_a_mid_run_write_failure() {
        let mut stdout = FailingWriter {
            message: "pipe gone",
        };
        let mut stderr = Vec::new();
        let mut sink = CliSink::new(&mut stdout, &mut stderr);

        assert!(sink.push(&SessionEvent::Stdout(b"out".to_vec())).is_err());
    }

    // Catches reporting a store failure as usage or as a guest exit.
    #[test]
    fn maps_a_store_failure_to_a_host_error() {
        struct FailingStore;
        impl ImageStore for FailingStore {
            fn resolve(&self, _root: &Path, _image: &str) -> Result<Vec<u8>, StoreError> {
                Err(StoreError::Store(
                    minicontainer_bundle::StoreError::RootNotAbsolute,
                ))
            }

            fn resolve_digest(
                &self,
                _root: &Path,
                _digest: [u8; 32],
            ) -> Result<Vec<u8>, StoreError> {
                panic!("run tests do not resolve digests");
            }

            fn import(&self, _root: &Path, _bytes: &[u8]) -> Result<[u8; 32], StoreError> {
                panic!("run tests do not import bundles");
            }

            fn tag(&self, _root: &Path, _name: &str, _digest: [u8; 32]) -> Result<(), StoreError> {
                panic!("run tests do not tag bundles");
            }

            fn list_tags(&self, _root: &Path) -> Result<Vec<TagRecord>, StoreError> {
                panic!("run tests do not list tags");
            }

            fn remove_tag(&self, _root: &Path, _name: &str) -> Result<(), StoreError> {
                panic!("run tests do not remove tags");
            }

            fn orphans(&self, _root: &Path) -> Result<Vec<[u8; 32]>, StoreError> {
                panic!("run tests do not list orphans");
            }

            fn remove_blob(&self, _root: &Path, _digest: [u8; 32]) -> Result<(), StoreError> {
                panic!("run tests do not remove blobs");
            }
        }

        let runner = FakeRunner::ok(outcome(b"", b"", 0));
        let config = resolved();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = run_resolved(&config, &runner, &FailingStore, &mut stdout, &mut stderr);

        assert_eq!(code, RUNTIME_EXIT);
        assert!(String::from_utf8_lossy(&stderr).contains("minictr:"));
        std::fs::remove_dir_all(&config.store).unwrap();
    }

    // Catches exiting nonzero without telling the operator how to invoke us.
    #[test]
    fn usage_errors_print_usage_and_exit_2() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = real_main(
            [OsString::from("run")],
            &UnusedEnv,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, USAGE_EXIT);
        assert!(String::from_utf8_lossy(&stderr).contains("usage: minictr run"));
    }

    // Catches rejecting undecodable OS arguments with a panic or success.
    #[cfg(unix)]
    #[test]
    fn non_utf8_argument_prints_usage_and_exits_2() {
        use std::os::unix::ffi::OsStringExt;

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = real_main(
            [OsString::from("run"), OsString::from_vec(vec![0xff])],
            &UnusedEnv,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, USAGE_EXIT);
        assert!(String::from_utf8_lossy(&stderr).contains("usage: minictr run"));
    }

    // Catches printing help to stderr or exiting nonzero for a help request.
    #[test]
    fn help_commands_print_help_to_stdout_and_exit_0() {
        for argv in [[OsString::from("help")], [OsString::from("--help")]] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();

            let code = real_main(argv, &UnusedEnv, &mut stdout, &mut stderr);

            assert_eq!(code, 0);
            assert_eq!(stdout, format!("{}\n", help()).into_bytes());
            assert!(stderr.is_empty());
        }
    }

    // Catches reporting the version anywhere but stdout, or with unstable text.
    #[test]
    fn version_command_prints_name_and_version_and_exits_0() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = real_main(
            [OsString::from("--version")],
            &UnusedEnv,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, 0);
        assert_eq!(stdout, b"minictr 1.2.0\n");
        assert!(stderr.is_empty());
    }

    // Catches resolving a real bundle through a temporary store.
    #[test]
    fn resolves_a_real_bundle_from_a_temporary_store() {
        let id = NEXT_TEMP_STORE.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("minictr-test-store-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let bytes = build(ImageSpec {
            name: "hello",
            args: &[],
            elf: b"ELF",
        })
        .unwrap();
        let digest = Store::new(&root).unwrap().import(&bytes).unwrap();
        Store::new(&root).unwrap().tag("hello", digest).unwrap();

        let resolved = Store::new(&root).unwrap().resolve("hello").unwrap();
        assert_eq!(resolved, bytes);
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches returning success when the store cannot even be opened.
    #[test]
    fn operational_failure_prints_the_diagnostic_to_stderr_and_exits_125() {
        let runner = FakeRunner::ok(outcome(b"", b"", 0));
        let store = FakeStore {
            result: Err("no such image".to_owned()),
        };
        let config = resolved();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = run_resolved(&config, &runner, &store, &mut stdout, &mut stderr);

        assert_eq!(code, RUNTIME_EXIT);
        assert!(!stderr.is_empty());
        std::fs::remove_dir_all(&config.store).unwrap();
    }

    // Catches reordering build, import, and tag, or printing anything but
    // the single `IMAGE sha256:DIGEST` success line.
    #[test]
    fn build_imports_tags_and_reports_the_digest_in_order() {
        let elf_path = write_temp_elf("order.elf", b"ELF");
        let digest = [0xab; 32];
        let store = RecordingStore::ok(digest);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = build_resolved(&resolved_build(&elf_path), &store, &mut stdout, &mut stderr);

        let expected_bundle = build(ImageSpec {
            name: "hello",
            args: &["fast"],
            elf: b"ELF",
        })
        .unwrap();
        assert_eq!(code, 0);
        assert_eq!(
            stdout,
            format!("hello sha256:{}\n", "ab".repeat(32)).into_bytes()
        );
        assert!(stderr.is_empty());
        assert_eq!(store.calls.borrow().as_slice(), ["import", "tag hello"]);
        assert_eq!(*store.imported.borrow(), expected_bundle);
        assert_eq!(
            store.tagged.borrow().as_slice(),
            [("hello".to_owned(), digest)]
        );
        std::fs::remove_file(&elf_path).unwrap();
    }

    // Catches reading an ELF larger than the 6 MiB boot window into memory:
    // the metadata length rejects it before import runs.
    #[test]
    fn rejects_an_elf_larger_than_the_bundle_limit_before_importing() {
        let id = NEXT_TEMP_STORE.fetch_add(1, Ordering::Relaxed);
        let elf_path = std::env::temp_dir().join(format!(
            "minictr-test-oversized-elf-{}-{id}",
            std::process::id()
        ));
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&elf_path)
            .unwrap();
        file.set_len(minicontainer_bundle::MAX_BUNDLE_LEN + 1)
            .unwrap();
        drop(file);
        let store = RecordingStore::ok([0; 32]);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = build_resolved(&resolved_build(&elf_path), &store, &mut stdout, &mut stderr);

        assert_eq!(code, RUNTIME_EXIT);
        assert!(stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&stderr).contains("exceeds the 6 MiB"),
            "stderr was {:?}",
            String::from_utf8_lossy(&stderr)
        );
        assert!(store.calls.borrow().is_empty());
        std::fs::remove_file(&elf_path).unwrap();
    }

    // Catches removing the metadata pre-check: an ELF whose metadata length
    // already exceeds the 6 MiB limit must be rejected before the open
    // boundary runs. A sentinel-only read returns the same error, so this
    // test observes the open boundary directly instead of the result alone.
    #[test]
    fn rejects_an_oversized_elf_before_opening_it() {
        let id = NEXT_TEMP_STORE.fetch_add(1, Ordering::Relaxed);
        let elf_path = std::env::temp_dir().join(format!(
            "minictr-test-unopened-oversized-elf-{}-{id}",
            std::process::id()
        ));
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&elf_path)
            .unwrap();
        file.set_len(minicontainer_bundle::MAX_BUNDLE_LEN + 1)
            .unwrap();
        drop(file);
        let opened = Cell::new(false);

        let result = read_elf_with(&elf_path, &|_| {
            opened.set(true);
            Err(std::io::Error::other("open must not run"))
        });

        assert!(matches!(result, Err(BuildError::ElfTooLarge)));
        assert!(!opened.get(), "oversized ELF must not reach open");
        std::fs::remove_file(&elf_path).unwrap();
    }

    // Catches the bounded read rejecting an input of exactly the limit or
    // truncating it: both metadata checks and the final length check must
    // let `limit` bytes through whole.
    #[test]
    fn bounded_read_accepts_an_input_of_exactly_the_limit() {
        let elf_path = write_temp_elf("at-limit.elf", b"12345678");

        let bytes = read_bounded_with_limit(&elf_path, &|path| File::open(path), 8).unwrap();

        assert_eq!(bytes, b"12345678");
        std::fs::remove_file(&elf_path).unwrap();
    }

    // Catches the sentinel read stopping at the limit: an input whose
    // metadata reports no length, like a device or a file that grew after
    // the check, must still be cut off and rejected one byte past the limit.
    #[test]
    #[cfg(unix)]
    fn bounded_read_rejects_an_endless_input_past_the_limit() {
        // `/dev/zero`はmetadata上0 byteだが、読めば際限なく0を返す。
        let result = read_bounded_with_limit(Path::new("/dev/zero"), &|path| File::open(path), 8);

        assert!(
            matches!(result, Err(BoundedReadError::TooLarge)),
            "{result:?}"
        );
    }

    // Catches reporting success or exiting zero when tagging the imported
    // bundle fails.
    #[test]
    fn maps_a_tag_failure_to_a_host_error_without_a_success_line() {
        let elf_path = write_temp_elf("tag-fail.elf", b"ELF");
        let store = RecordingStore::tag_fails([0xab; 32]);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = build_resolved(&resolved_build(&elf_path), &store, &mut stdout, &mut stderr);

        assert_eq!(code, RUNTIME_EXIT);
        assert!(stdout.is_empty());
        assert!(!stderr.is_empty());
        assert_eq!(store.calls.borrow().as_slice(), ["import", "tag hello"]);
        std::fs::remove_file(&elf_path).unwrap();
    }

    // Catches reporting success when the ELF input cannot be read.
    #[test]
    fn maps_a_missing_elf_to_a_host_error() {
        let id = NEXT_TEMP_STORE.fetch_add(1, Ordering::Relaxed);
        let elf_path = std::env::temp_dir().join(format!(
            "minictr-test-missing-elf-{}-{id}.elf",
            std::process::id()
        ));
        let store = RecordingStore::ok([0; 32]);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = build_resolved(&resolved_build(&elf_path), &store, &mut stdout, &mut stderr);

        assert_eq!(code, RUNTIME_EXIT);
        assert!(stdout.is_empty());
        assert!(!stderr.is_empty());
        assert!(store.calls.borrow().is_empty());
    }

    // Catches wiring `image build` to anything but parse, store resolution,
    // bounded ELF read, bundle build, import, and tag.
    #[test]
    fn image_build_registers_a_tag_through_the_public_cli() {
        let id = NEXT_TEMP_STORE.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "minictr-test-build-store-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let elf_path = root.join("hello.elf");
        std::fs::write(&elf_path, b"ELF").unwrap();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = real_main(
            [
                OsString::from("image"),
                OsString::from("build"),
                OsString::from("--store"),
                root.clone().into_os_string(),
                OsString::from("hello"),
                elf_path.into_os_string(),
            ],
            &UnusedEnv,
            &mut stdout,
            &mut stderr,
        );

        let expected_bundle = build(ImageSpec {
            name: "hello",
            args: &[],
            elf: b"ELF",
        })
        .unwrap();
        assert_eq!(code, 0);
        assert!(stderr.is_empty());
        let stored = Store::new(&root).unwrap().resolve("hello").unwrap();
        assert_eq!(stored, expected_bundle);
        let digest = minicontainer_bundle::parse(&stored).unwrap().header.digest;
        assert_eq!(
            stdout,
            format!(
                "hello sha256:{}\n",
                minicontainer_bundle::format_digest(digest)
            )
            .into_bytes()
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    // 公開CLIがimage順・引数・ELF bytesを変えず、同じ入力を同じbundleにする。
    #[test]
    fn multi_build_public_cli_is_deterministic_and_matches_builder() {
        let root = temp_store_root("multi-build");
        let first = root.join("first elf");
        let second = root.join("second elf");
        std::fs::write(&first, b"FIRST").unwrap();
        std::fs::write(&second, b"SECOND").unwrap();
        let mut lines = Vec::new();
        for _ in 0..2 {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let code = real_main(
                [
                    OsString::from("image"),
                    OsString::from("build-multi"),
                    OsString::from("tasks"),
                    OsString::from("--store"),
                    root.clone().into_os_string(),
                    OsString::from("--image"),
                    OsString::from("first"),
                    first.clone().into_os_string(),
                    OsString::from("--arg"),
                    OsString::from("two words"),
                    OsString::from("--image"),
                    OsString::from("second"),
                    second.clone().into_os_string(),
                ],
                &UnusedEnv,
                &mut stdout,
                &mut stderr,
            );
            assert_eq!(code, 0, "{}", String::from_utf8_lossy(&stderr));
            assert!(stderr.is_empty());
            lines.push(stdout);
        }
        assert_eq!(lines[0], lines[1]);
        let stored = Store::new(&root).unwrap().resolve("tasks").unwrap();
        let expected = minicontainer_bundle::build_multi(&[
            ImageSpec {
                name: "first",
                args: &["two words"],
                elf: b"FIRST",
            },
            ImageSpec {
                name: "second",
                args: &[],
                elf: b"SECOND",
            },
        ])
        .unwrap();
        assert_eq!(stored, expected);
        assert_eq!(parse(&stored).unwrap().manifest.version(), 2);
        std::fs::remove_dir_all(root).unwrap();
    }

    // 第二imageの読み取り失敗やmanifest不正でstoreを部分登録しない。
    #[test]
    fn multi_build_invalid_inputs_leave_store_untouched() {
        let root = temp_store_root("multi-build-errors");
        let good = root.join("good");
        let empty = root.join("empty");
        let missing = root.join("missing");
        std::fs::write(&good, b"GOOD").unwrap();
        std::fs::write(&empty, b"").unwrap();
        for (name, path, argument) in [
            ("second", &missing, "ok"),
            ("second", &empty, "ok"),
            ("../invalid", &good, "ok"),
            ("second", &good, "bad\narg"),
        ] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let code = real_main(
                [
                    OsString::from("image"),
                    OsString::from("build-multi"),
                    OsString::from("tasks"),
                    OsString::from("--store"),
                    root.clone().into_os_string(),
                    OsString::from("--image"),
                    OsString::from("first"),
                    good.clone().into_os_string(),
                    OsString::from("--image"),
                    OsString::from(name),
                    path.clone().into_os_string(),
                    OsString::from("--arg"),
                    OsString::from(argument),
                ],
                &UnusedEnv,
                &mut stdout,
                &mut stderr,
            );
            assert_eq!(code, RUNTIME_EXIT);
            assert!(stdout.is_empty());
            assert!(!stderr.is_empty());
            assert!(!root.join("blobs").exists());
            assert!(!root.join("tags").exists());
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    // 個別file、合計payload、manifestの上限を超えてもtag/blobを作らない。
    #[test]
    fn multi_build_size_limits_and_unsafe_tags_do_not_mutate_store() {
        let root = temp_store_root("multi-build-limits");
        let elf = root.join("elf");
        let huge = root.join("huge");
        std::fs::write(&elf, b"ELF").unwrap();
        let file = File::create(&huge).unwrap();
        file.set_len(MAX_BUNDLE_LEN + 1).unwrap();
        for (tag, first, second, argument) in [
            ("tasks", &elf, &huge, String::new()),
            ("..", &elf, &elf, String::new()),
            ("../escape", &elf, &elf, String::new()),
            ("tasks", &elf, &elf, "a".repeat(257)),
        ] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let code = real_main(
                [
                    "image".into(),
                    "build-multi".into(),
                    OsString::from(tag),
                    "--store".into(),
                    root.clone().into_os_string(),
                    "--image".into(),
                    "first".into(),
                    first.clone().into_os_string(),
                    "--image".into(),
                    "second".into(),
                    second.clone().into_os_string(),
                    "--arg".into(),
                    argument.into(),
                ],
                &UnusedEnv,
                &mut stdout,
                &mut stderr,
            );
            assert_eq!(code, RUNTIME_EXIT);
            assert!(stdout.is_empty());
            assert!(!root.join("tags").exists());
            assert!(!root.join("blobs").exists());
        }
        file.set_len(MAX_BUNDLE_LEN / 2).unwrap();
        let mut stderr = Vec::new();
        assert_eq!(
            real_main(
                [
                    "image".into(),
                    "build-multi".into(),
                    "tasks".into(),
                    "--store".into(),
                    root.clone().into_os_string(),
                    "--image".into(),
                    "first".into(),
                    huge.clone().into_os_string(),
                    "--image".into(),
                    "second".into(),
                    huge.clone().into_os_string(),
                ],
                &UnusedEnv,
                &mut Vec::new(),
                &mut stderr
            ),
            RUNTIME_EXIT
        );
        assert!(!root.join("tags").exists());
        assert!(!root.join("blobs").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    // Catches the multi-image build forgetting what it has already read: the
    // 6 MiB limit covers the inputs together, so once they fill it the next
    // input is rejected as too large before any later input is opened.
    #[test]
    fn multi_build_stops_reading_once_the_inputs_fill_the_limit() {
        let root = temp_store_root("multi-build-budget");
        let full = root.join("full");
        let small = root.join("small");
        let missing = root.join("missing");
        File::create(&full)
            .unwrap()
            .set_len(MAX_BUNDLE_LEN)
            .unwrap();
        std::fs::write(&small, b"ELF").unwrap();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = real_main(
            [
                "image".into(),
                "build-multi".into(),
                "tasks".into(),
                "--store".into(),
                root.clone().into_os_string(),
                "--image".into(),
                "first".into(),
                full.clone().into_os_string(),
                "--image".into(),
                "second".into(),
                small.clone().into_os_string(),
                "--image".into(),
                "third".into(),
                missing.clone().into_os_string(),
            ],
            &UnusedEnv,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, RUNTIME_EXIT);
        assert!(stdout.is_empty());
        // 3個目の不在に触れる前に、合計の上限超過で止まる。
        assert_eq!(
            String::from_utf8_lossy(&stderr),
            "minictr: invalid MiniBundle: MiniBundle exceeds the 6 MiB payload limit\n"
        );
        assert!(!root.join("blobs").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    // 通常fileへ解決するsymlinkと空白pathを許可し、directory/FIFOは待たずに拒否する。
    #[test]
    #[cfg(unix)]
    fn multi_build_handles_os_paths_and_rejects_special_files() {
        use std::os::unix::fs::symlink;
        let root = temp_store_root("multi-build-os-paths");
        let elf = root.join("elf with spaces");
        let link = root.join("symlink");
        let fifo = root.join("fifo");
        std::fs::write(&elf, b"ELF").unwrap();
        symlink(&elf, &link).unwrap();
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        for (path, expected) in [
            (&root, RUNTIME_EXIT),
            (&fifo, RUNTIME_EXIT),
            (&link, 0),
            (&elf, 0),
        ] {
            let mut stderr = Vec::new();
            assert_eq!(
                real_main(
                    [
                        "image".into(),
                        "build-multi".into(),
                        "tasks".into(),
                        "--store".into(),
                        root.clone().into_os_string(),
                        "--image".into(),
                        "first".into(),
                        path.clone().into_os_string(),
                    ],
                    &UnusedEnv,
                    &mut Vec::new(),
                    &mut stderr
                ),
                expected,
                "{}",
                String::from_utf8_lossy(&stderr)
            );
        }
        assert_eq!(
            parse(&Store::new(&root).unwrap().resolve("tasks").unwrap())
                .unwrap()
                .manifest
                .version(),
            2
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    // Linuxのfilesystem上で非UTF8 filenameを実際に読めることを確認する。
    // macOS CIではfilename作成自体がEILSEQになるため、pathのbyte保持は
    // Unix共通のparser test、特殊file/symlinkは上の共通testで検証する。
    #[test]
    #[cfg(target_os = "linux")]
    fn multi_build_reads_non_utf8_filenames_on_linux() {
        use std::os::unix::ffi::OsStringExt;
        let root = temp_store_root("multi-build-non-utf8");
        let elf = root.join(OsString::from_vec(b"elf-\xff".to_vec()));
        std::fs::write(&elf, b"ELF").unwrap();
        let mut stderr = Vec::new();
        assert_eq!(
            real_main(
                [
                    "image".into(),
                    "build-multi".into(),
                    "tasks".into(),
                    "--store".into(),
                    root.clone().into_os_string(),
                    "--image".into(),
                    "first".into(),
                    elf.into_os_string(),
                ],
                &UnusedEnv,
                &mut Vec::new(),
                &mut stderr
            ),
            0,
            "{}",
            String::from_utf8_lossy(&stderr)
        );
        assert_eq!(
            parse(&Store::new(&root).unwrap().resolve("tasks").unwrap())
                .unwrap()
                .elf,
            b"ELF"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    // 各imageの引数上限内でも合計manifest長を検証し、入力fileへ進まない。
    #[test]
    fn multi_build_rejects_aggregate_manifest_length_before_opening_inputs() {
        let root = temp_store_root("multi-build-manifest");
        let mut arguments = vec![
            OsString::from("image"),
            "build-multi".into(),
            "tasks".into(),
            "--store".into(),
            root.clone().into_os_string(),
        ];
        for name in ["first", "second"] {
            arguments.extend([
                "--image".into(),
                name.into(),
                root.join("missing").into_os_string(),
            ]);
            for _ in 0..8 {
                arguments.extend(["--arg".into(), "a".repeat(256).into()]);
            }
        }
        let mut stderr = Vec::new();
        assert_eq!(
            real_main(arguments, &UnusedEnv, &mut Vec::new(), &mut stderr),
            RUNTIME_EXIT
        );
        assert!(String::from_utf8_lossy(&stderr).contains("manifest"));
        assert!(!String::from_utf8_lossy(&stderr).contains("failed to read ELF"));
        assert!(!root.join("tags").exists());
        assert!(!root.join("blobs").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    // 不正な再構築が既存tagの内容を壊さない。
    #[test]
    fn multi_build_failure_preserves_an_existing_tag() {
        let root = temp_store_root("multi-build-preserve");
        let existing = build(ImageSpec {
            name: "original",
            args: &[],
            elf: b"ORIGINAL",
        })
        .unwrap();
        let store = Store::new(&root).unwrap();
        let digest = store.import(&existing).unwrap();
        store.tag("tasks", digest).unwrap();
        let elf = root.join("elf");
        std::fs::write(&elf, b"NEW").unwrap();
        assert_eq!(
            real_main(
                [
                    "image".into(),
                    "build-multi".into(),
                    "tasks".into(),
                    "--store".into(),
                    root.clone().into_os_string(),
                    "--image".into(),
                    "first".into(),
                    elf.into_os_string(),
                    "--image".into(),
                    "second".into(),
                    root.join("missing").into_os_string(),
                ],
                &UnusedEnv,
                &mut Vec::new(),
                &mut Vec::new()
            ),
            RUNTIME_EXIT
        );
        assert_eq!(store.resolve("tasks").unwrap(), existing);
        assert_eq!(store.list_tags().unwrap().len(), 1);
        assert!(store.orphans().unwrap().is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    // Catches drifting list output from the stable header and byte-sorted `TAG\tDIGEST` rows.
    #[test]
    fn image_list_prints_header_and_byte_sorted_tags() {
        let id = NEXT_TEMP_STORE.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "minictr-test-list-store-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let store = Store::new(&root).unwrap();
        let first = build(ImageSpec {
            name: "a",
            args: &[],
            elf: b"first",
        })
        .unwrap();
        let second = build(ImageSpec {
            name: "a",
            args: &[],
            elf: b"second",
        })
        .unwrap();
        let first_digest = store.import(&first).unwrap();
        let second_digest = store.import(&second).unwrap();
        store.tag("b", first_digest).unwrap();
        store.tag("a", second_digest).unwrap();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = real_main(
            [
                OsString::from("image"),
                OsString::from("list"),
                OsString::from("--store"),
                root.clone().into_os_string(),
            ],
            &UnusedEnv,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, 0);
        assert!(stderr.is_empty());
        assert_eq!(
            stdout,
            format!(
                "TAG\tDIGEST\na\tsha256:{}\nb\tsha256:{}\n",
                minicontainer_bundle::format_digest(second_digest),
                minicontainer_bundle::format_digest(first_digest),
            )
            .into_bytes()
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches printing phantom rows or failing for an empty store instead of the header alone.
    #[test]
    fn image_list_prints_header_only_for_an_empty_store() {
        let id = NEXT_TEMP_STORE.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "minictr-test-list-empty-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = real_main(
            [
                OsString::from("image"),
                OsString::from("list"),
                OsString::from("--store"),
                root.clone().into_os_string(),
            ],
            &UnusedEnv,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, 0);
        assert!(stderr.is_empty());
        assert_eq!(stdout, b"TAG\tDIGEST\n");
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches the AGE column drifting between units: boundaries must fold
    // seconds into minutes, hours, and days without dropping or duplicating.
    #[test]
    fn ps_age_folds_into_the_shortest_unit() {
        assert_eq!(format_age(0), "0s");
        assert_eq!(format_age(59), "59s");
        assert_eq!(format_age(119), "119s");
        assert_eq!(format_age(120), "2m");
        assert_eq!(format_age(7_199), "119m");
        assert_eq!(format_age(7_200), "2h");
        assert_eq!(format_age(172_799), "47h");
        assert_eq!(format_age(172_800), "2d");
        assert_eq!(format_age(30_000_000), "347d");
    }

    // Catches `ps` printing phantom rows or failing for an empty store
    // instead of the header alone.
    #[test]
    fn ps_prints_header_only_for_an_empty_store() {
        let root = temp_store_root("ps-empty");
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = real_main(
            [
                OsString::from("ps"),
                OsString::from("--store"),
                root.clone().into_os_string(),
            ],
            &UnusedEnv,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, 0);
        assert!(stderr.is_empty());
        assert_eq!(stdout, b"INSTANCE\tPID\tIMAGE\tSTATE\tAGE\n");
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches `ps` hiding state or reordering columns: a known row prints
    // its identity and status, a corrupt row keeps only its id, and every
    // row stays on the documented five-column layout.
    #[test]
    fn ps_lists_live_stale_and_corrupt_rows() {
        let root = temp_store_root("ps-rows");
        let dir = InstanceDir::open(&root).unwrap();
        let own = std::process::id();
        let own_exe = std::env::current_exe().unwrap();
        dir.register(
            "hello",
            own,
            own_exe.as_os_str(),
            Path::new("/tmp/minicontainer-run-ps-test"),
        )
        .unwrap();
        std::fs::write(
            root.join("run").join("i-4294967294.state"),
            b"minicontainer-state-v1\npid=4294967294\ntoken=1\ncomm=dead\nimage=gone\nstarted=0\npayload=/tmp/minicontainer-run-gone\n",
        )
        .unwrap();
        std::fs::write(root.join("run").join("i-junk.state"), b"\x00\xffnope").unwrap();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = real_main(
            [
                OsString::from("ps"),
                OsString::from("--store"),
                root.clone().into_os_string(),
            ],
            &UnusedEnv,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, 0);
        assert!(stderr.is_empty());
        let text = String::from_utf8(stdout).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "INSTANCE\tPID\tIMAGE\tSTATE\tAGE");
        assert_eq!(lines.len(), 4);
        let live = format!("i-{own}\t{own}\thello\tlive");
        for line in &lines[1..] {
            let columns: Vec<&str> = line.split('\t').collect();
            assert_eq!(columns.len(), 5, "a ps row must keep five columns: {line}");
            if line.starts_with(&live) {
                assert!(columns[4].ends_with('s'), "a fresh row ages in seconds");
            } else if line.starts_with("i-4294967294") {
                assert_eq!(
                    &columns[..4],
                    ["i-4294967294", "4294967294", "gone", "stale"]
                );
            } else {
                assert_eq!(*line, "i-junk\t-\t-\tcorrupt\t-");
            }
        }
        assert!(text.contains(&live));
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches `ps` treating an unsafe store as success or as a usage error.
    #[test]
    #[cfg(unix)]
    fn ps_fails_for_an_unsafe_store() {
        use std::os::unix::fs::symlink;

        let target = temp_store_root("ps-target");
        let link = temp_store_root("ps-link");
        std::fs::remove_dir_all(&link).unwrap();
        symlink(&target, &link).unwrap();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = real_main(
            [
                OsString::from("ps"),
                OsString::from("--store"),
                link.clone().into_os_string(),
            ],
            &UnusedEnv,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, RUNTIME_EXIT);
        assert!(stdout.is_empty());
        assert!(String::from_utf8_lossy(&stderr).contains("instance state"));
        std::fs::remove_file(&link).unwrap();
        std::fs::remove_dir_all(&target).unwrap();
    }

    // Catches a missing HOME reaching the `ps` table as a store failure.
    #[test]
    fn ps_maps_a_missing_default_store_to_usage_error() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = real_main([OsString::from("ps")], &UnusedEnv, &mut stdout, &mut stderr);

        assert_eq!(code, USAGE_EXIT);
        assert!(stdout.is_empty());
        assert!(String::from_utf8_lossy(&stderr).contains("usage: minictr run"));
    }

    // Catches ps output write or flush failures being reported as success.
    #[test]
    fn ps_maps_output_failures_to_host_error() {
        let root = temp_store_root("ps-writes");
        let resolved = ResolvedPs {
            store: root.clone(),
        };
        let mut stderr = Vec::new();

        assert_eq!(
            ps_resolved(
                &resolved,
                &mut FailingWriter {
                    message: "ps write broken",
                },
                &mut stderr,
            ),
            RUNTIME_EXIT
        );
        assert!(String::from_utf8_lossy(&stderr).contains("failed to write stdout"));

        let mut stderr = Vec::new();
        assert_eq!(
            ps_resolved(
                &resolved,
                &mut FlushFailingWriter {
                    buffered: Vec::new(),
                    message: "ps flush broken",
                },
                &mut stderr,
            ),
            RUNTIME_EXIT
        );
        assert!(String::from_utf8_lossy(&stderr).contains("failed to flush stdout"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches mapping a missing default store path differently between image queries.
    #[test]
    fn image_queries_map_missing_default_store_to_usage_error() {
        for argv in [
            vec![OsString::from("image"), OsString::from("list")],
            vec![
                OsString::from("image"),
                OsString::from("inspect"),
                OsString::from("hello"),
            ],
        ] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();

            let code = real_main(argv, &UnusedEnv, &mut stdout, &mut stderr);

            assert_eq!(code, USAGE_EXIT);
            assert!(stdout.is_empty());
            assert!(String::from_utf8_lossy(&stderr).contains("usage: minictr run"));
        }
    }

    // Catches mapping store-opening failures to success or usage errors.
    #[test]
    fn image_queries_map_store_failures_to_host_error() {
        for argv in [
            vec![
                OsString::from("image"),
                OsString::from("list"),
                OsString::from("--store"),
                OsString::from("relative-store"),
            ],
            vec![
                OsString::from("image"),
                OsString::from("inspect"),
                OsString::from("--store"),
                OsString::from("relative-store"),
                OsString::from("hello"),
            ],
        ] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();

            let code = real_main(argv, &UnusedEnv, &mut stdout, &mut stderr);

            assert_eq!(code, RUNTIME_EXIT);
            assert!(stdout.is_empty());
            assert!(String::from_utf8_lossy(&stderr).contains("minictr:"));
        }
    }

    // Catches image query output write or flush failures being reported as success.
    #[test]
    fn image_queries_map_output_failures_to_host_error() {
        let bundle = build(ImageSpec {
            name: "hello",
            args: &[],
            elf: b"ELF",
        })
        .unwrap();
        let store = QueryStore {
            bundle,
            records: vec![TagRecord {
                name: "hello".to_owned(),
                digest: [0x5a; 32],
            }],
        };
        let list = ResolvedList {
            store: Path::new("/store").to_path_buf(),
        };
        let inspect = ResolvedInspect {
            image: "hello".to_owned(),
            store: Path::new("/store").to_path_buf(),
        };

        let mut stderr = Vec::new();
        assert_eq!(
            list_resolved(
                &list,
                &store,
                &mut FailingWriter {
                    message: "list write broken",
                },
                &mut stderr,
            ),
            RUNTIME_EXIT
        );
        assert!(String::from_utf8_lossy(&stderr).contains("failed to write stdout"));

        let mut stderr = Vec::new();
        assert_eq!(
            list_resolved(
                &list,
                &store,
                &mut FailAfterWriter {
                    remaining: b"TAG\tDIGEST\n".len(),
                    message: "list row write broken",
                },
                &mut stderr,
            ),
            RUNTIME_EXIT
        );
        assert!(String::from_utf8_lossy(&stderr).contains("failed to write stdout"));

        let mut stderr = Vec::new();
        assert_eq!(
            list_resolved(
                &list,
                &store,
                &mut FlushFailingWriter {
                    buffered: Vec::new(),
                    message: "list flush broken",
                },
                &mut stderr,
            ),
            RUNTIME_EXIT
        );
        assert!(String::from_utf8_lossy(&stderr).contains("failed to flush stdout"));

        let mut stderr = Vec::new();
        assert_eq!(
            inspect_resolved(
                &inspect,
                &store,
                &mut FailingWriter {
                    message: "inspect write broken",
                },
                &mut stderr,
            ),
            RUNTIME_EXIT
        );
        assert!(String::from_utf8_lossy(&stderr).contains("failed to write stdout"));

        let mut stderr = Vec::new();
        assert_eq!(
            inspect_resolved(
                &inspect,
                &store,
                &mut FlushFailingWriter {
                    buffered: Vec::new(),
                    message: "inspect flush broken",
                },
                &mut stderr,
            ),
            RUNTIME_EXIT
        );
        assert!(String::from_utf8_lossy(&stderr).contains("failed to flush stdout"));
    }

    // Catches drifting inspect output from the stable five lines for tag, manifest, digest, args, and ELF bytes.
    #[test]
    fn image_inspect_prints_the_stable_five_lines() {
        let id = NEXT_TEMP_STORE.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "minictr-test-inspect-store-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let store = Store::new(&root).unwrap();
        let bytes = build(ImageSpec {
            name: "inner",
            args: &["first", "second"],
            elf: b"ELF-bytes",
        })
        .unwrap();
        let digest = store.import(&bytes).unwrap();
        store.tag("outer", digest).unwrap();
        let header_digest = minicontainer_bundle::parse(&bytes).unwrap().header.digest;
        assert_eq!(digest, header_digest);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = real_main(
            [
                OsString::from("image"),
                OsString::from("inspect"),
                OsString::from("--store"),
                root.clone().into_os_string(),
                OsString::from("outer"),
            ],
            &UnusedEnv,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, 0);
        assert!(stderr.is_empty());
        assert_eq!(
            stdout,
            format!(
                "tag: outer\nname: inner\ndigest: sha256:{}\nargs: 2\nelf-bytes: 9\n",
                minicontainer_bundle::format_digest(header_digest),
            )
            .into_bytes()
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches inspect hiding every image after the first of a manifest v2 bundle:
    // the five stable lines stay and are followed by the image count and one line
    // per image, numbered by the PID the image starts as.
    #[test]
    fn image_inspect_lists_each_image_of_a_v2_bundle() {
        let id = NEXT_TEMP_STORE.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "minictr-test-inspect-v2-store-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let store = Store::new(&root).unwrap();
        let bytes = minicontainer_bundle::build_multi(&[
            ImageSpec {
                name: "fault",
                args: &["illegal"],
                elf: b"ELF-fault",
            },
            ImageSpec {
                name: "survivor",
                args: &[],
                elf: b"ELF-survivor-bytes",
            },
        ])
        .unwrap();
        let digest = store.import(&bytes).unwrap();
        store.tag("tasks", digest).unwrap();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = real_main(
            [
                OsString::from("image"),
                OsString::from("inspect"),
                OsString::from("--store"),
                root.clone().into_os_string(),
                OsString::from("tasks"),
            ],
            &UnusedEnv,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, 0);
        assert!(stderr.is_empty());
        assert_eq!(
            String::from_utf8(stdout).unwrap(),
            format!(
                "tag: tasks\nname: fault\ndigest: sha256:{}\nargs: 1\nelf-bytes: 27\n\
                 images: 2\nimage 0: fault args=1 elf-bytes=9\n\
                 image 1: survivor args=0 elf-bytes=18\n",
                minicontainer_bundle::format_digest(digest),
            )
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches hiding a dangling tag from the listing or inspecting it without failing through resolve.
    #[test]
    fn dangling_tag_is_listed_but_inspect_fails() {
        let id = NEXT_TEMP_STORE.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("minictr-test-dangling-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = Store::new(&root).unwrap();
        let digest = [0x5a; 32];
        store.tag("dangling", digest).unwrap();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = real_main(
            [
                OsString::from("image"),
                OsString::from("list"),
                OsString::from("--store"),
                root.clone().into_os_string(),
            ],
            &UnusedEnv,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, 0);
        assert!(stderr.is_empty());
        assert_eq!(
            stdout,
            format!(
                "TAG\tDIGEST\ndangling\tsha256:{}\n",
                minicontainer_bundle::format_digest(digest),
            )
            .into_bytes()
        );

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = real_main(
            [
                OsString::from("image"),
                OsString::from("inspect"),
                OsString::from("--store"),
                root.clone().into_os_string(),
                OsString::from("dangling"),
            ],
            &UnusedEnv,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, RUNTIME_EXIT);
        assert!(stdout.is_empty());
        assert!(!stderr.is_empty());
        std::fs::remove_dir_all(&root).unwrap();
    }

    struct FakeQemuProbe {
        output: Result<String, QemuError>,
    }

    impl FakeQemuProbe {
        fn ok(output: &str) -> Self {
            Self {
                output: Ok(output.to_owned()),
            }
        }

        fn err(error: QemuError) -> Self {
            Self { output: Err(error) }
        }
    }

    impl QemuProbe for FakeQemuProbe {
        fn version_output(&self) -> Result<String, QemuError> {
            self.output.clone()
        }
    }

    // Catches the real probe misreading how `--version` ended: a missing
    // program must be Missing, a program that cannot start or does not
    // succeed must be Failed with its exit status when it has one, and a
    // successful run must hand back its stdout unchanged.
    #[test]
    #[cfg(unix)]
    fn version_command_output_maps_how_the_command_ended() {
        let shell = |script: &str| {
            let mut command = std::process::Command::new("sh");
            command.args(["-c", script]);
            command
        };
        assert_eq!(
            version_command_output(&mut shell("echo 'QEMU emulator version 9.2.0'")),
            Ok("QEMU emulator version 9.2.0\n".to_owned())
        );
        assert_eq!(
            version_command_output(&mut shell("exit 3")),
            Err(QemuError::Failed { status: Some(3) })
        );
        // signalで終わった子は終了codeを持たない。
        assert_eq!(
            version_command_output(&mut shell("kill -KILL $$")),
            Err(QemuError::Failed { status: None })
        );
        let missing = DoctorScratch::missing("qemu");
        assert_eq!(
            version_command_output(&mut std::process::Command::new(&missing.path)),
            Err(QemuError::Missing)
        );
        // directoryは実行できず、NotFound以外の理由で起動に失敗する。
        assert_eq!(
            version_command_output(&mut std::process::Command::new(std::env::temp_dir())),
            Err(QemuError::Failed { status: None })
        );
    }

    // Catches a doctor fix losing its host package command: the install and
    // upgrade hints must spell out the same commands `cargo xtask setup`
    // prints on this host.
    #[test]
    fn qemu_fixes_name_the_host_package_commands() {
        let (install, upgrade) = if cfg!(target_os = "macos") {
            ("brew install qemu", "brew upgrade qemu")
        } else if cfg!(target_os = "linux") {
            (
                "sudo apt-get install qemu-system-misc",
                "sudo apt-get update && sudo apt-get install qemu-system-misc",
            )
        } else {
            (
                "install a QEMU package that provides qemu-system-riscv64",
                "upgrade the installed QEMU package",
            )
        };
        assert_eq!(
            qemu_failure(QemuError::Missing),
            format!("qemu-system-riscv64 is not installed; fix: {install}")
        );
        assert_eq!(
            qemu_failure(QemuError::TooOld(Version::new(8, 1, 0))),
            format!("QEMU 8.1.0 is too old (8.2.0 or newer is required); fix: {upgrade}")
        );
    }

    /// doctor fixture用の所有つき一時path。drop時にfileもdirectoryも消す。
    struct DoctorScratch {
        path: std::path::PathBuf,
    }

    impl DoctorScratch {
        fn create(prefix: &str) -> Self {
            let id = NEXT_TEMP_STORE.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "minictr-test-doctor-{}-{id}-{prefix}",
                std::process::id()
            ));
            Self { path }
        }

        fn missing(prefix: &str) -> Self {
            Self::create(prefix)
        }

        fn file(prefix: &str, bytes: &[u8]) -> Self {
            let scratch = Self::create(prefix);
            std::fs::write(&scratch.path, bytes).unwrap();
            scratch
        }

        fn dir(prefix: &str) -> Self {
            let scratch = Self::create(prefix);
            std::fs::create_dir_all(&scratch.path).unwrap();
            scratch
        }
    }

    impl Drop for DoctorScratch {
        fn drop(&mut self) {
            if std::fs::remove_dir_all(&self.path).is_err() {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }

    fn resolved_doctor(kernel: &Path, store: &Path) -> ResolvedDoctor {
        ResolvedDoctor {
            store: store.to_path_buf(),
            kernel: kernel.to_path_buf(),
        }
    }

    fn directory_snapshot(dir: &Path) -> Vec<OsString> {
        let mut entries: Vec<OsString> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        entries.sort();
        entries
    }

    // Catches drifting the all-pass doctor report or its exit code.
    #[test]
    fn doctor_reports_all_checks_passing_and_exits_0() {
        let probe = FakeQemuProbe::ok("QEMU emulator version 8.2.2\n");
        let kernel = DoctorScratch::file("kernel", b"kernel-bytes");
        let store = DoctorScratch::dir("store");
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = doctor_resolved(
            &resolved_doctor(&kernel.path, &store.path),
            &probe,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, 0);
        assert_eq!(
            String::from_utf8_lossy(&stdout),
            format!(
                "qemu: ok qemu-system-riscv64 8.2.2\nkernel: ok {} (12 bytes)\nstore: ok {}\nsummary: passed 3/3 checks\n",
                kernel.path.to_string_lossy(),
                store.path.to_string_lossy(),
            )
        );
        assert!(stderr.is_empty());
    }

    // Catches hiding a failing check: every failure is listed and the
    // exit code reports the diagnosis, not success.
    #[test]
    fn doctor_lists_every_failure_and_exits_1() {
        let probe = FakeQemuProbe::err(QemuError::Missing);
        let kernel = DoctorScratch::missing("kernel");
        let store = DoctorScratch::missing("store");
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = doctor_resolved(
            &resolved_doctor(&kernel.path, &store.path),
            &probe,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, DOCTOR_EXIT);
        let report = String::from_utf8_lossy(&stdout);
        assert!(
            report.contains(&format!(
                "qemu: fail qemu-system-riscv64 is not installed; fix: {}",
                qemu_install_hint()
            )),
            "unexpected report: {report}"
        );
        assert!(
            report.contains(&format!(
                "kernel: fail kernel file is missing at {}",
                kernel.path.to_string_lossy()
            )),
            "unexpected report: {report}"
        );
        assert!(
            report.contains(&format!(
                "store: fail store root is missing at {}",
                store.path.to_string_lossy()
            )),
            "unexpected report: {report}"
        );
        assert!(report.ends_with("summary: passed 0/3 checks\n"));
        assert!(stderr.is_empty());
    }

    // Catches miscounting the summary when only some checks pass.
    #[test]
    fn doctor_counts_a_partial_pass() {
        let probe = FakeQemuProbe::ok("QEMU emulator version 9.0.0\n");
        let kernel = DoctorScratch::missing("kernel");
        let store = DoctorScratch::missing("store");
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = doctor_resolved(
            &resolved_doctor(&kernel.path, &store.path),
            &probe,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, DOCTOR_EXIT);
        let report = String::from_utf8_lossy(&stdout);
        assert!(report.contains("qemu: ok qemu-system-riscv64 9.0.0\n"));
        assert!(report.contains("kernel: fail "));
        assert!(report.contains("store: fail "));
        assert!(report.ends_with("summary: passed 1/3 checks\n"));
        assert!(stderr.is_empty());
    }

    // Catches accepting a QEMU below the 8.2.0 floor, an unreadable
    // version line, or a probe failure without its status.
    #[test]
    fn qemu_check_rejects_old_malformed_and_failed_versions() {
        assert_eq!(
            parse_qemu_version("QEMU emulator version 8.2.0\n"),
            Ok(Version::new(8, 2, 0))
        );
        assert_eq!(
            parse_qemu_version("QEMU emulator version 11.1.0 (custom)\nCopyright"),
            Ok(Version::new(11, 1, 0))
        );
        assert_eq!(
            parse_qemu_version("QEMU emulator version 7.2.9\n"),
            Err(QemuError::TooOld(Version::new(7, 2, 9)))
        );
        for output in [
            "",
            "qemu 8.2.0\n",
            "QEMU emulator version 8.2\n",
            "QEMU emulator version 8.2.0.1\n",
            "QEMU emulator version x.y.z\n",
        ] {
            assert_eq!(
                parse_qemu_version(output),
                Err(QemuError::Malformed),
                "output must not parse: {output:?}"
            );
        }

        let probe = FakeQemuProbe::err(QemuError::Failed { status: Some(3) });
        assert_eq!(
            check_qemu(&probe),
            Err(
                "qemu-system-riscv64 --version failed with status 3; fix: reinstall QEMU"
                    .to_owned()
            )
        );
        let probe = FakeQemuProbe::err(QemuError::Failed { status: None });
        assert!(
            check_qemu(&probe)
                .unwrap_err()
                .contains("failed with status unknown")
        );
        let probe = FakeQemuProbe::ok("QEMU emulator version 7.2.0\n");
        assert!(
            check_qemu(&probe)
                .unwrap_err()
                .contains("8.2.0 or newer is required")
        );
    }

    // Catches accepting a kernel path that run cannot use: a directory,
    // an empty file, or an unstattable path.
    #[test]
    fn kernel_check_rejects_unusable_paths() {
        let dir = DoctorScratch::dir("kernel-dir");
        assert!(
            check_kernel(&dir.path)
                .unwrap_err()
                .contains("is not a file")
        );

        let empty = DoctorScratch::file("kernel-empty", b"");
        assert!(check_kernel(&empty.path).unwrap_err().contains("is empty"));

        let reason = check_kernel(Path::new("kernel\0name")).unwrap_err();
        assert!(reason.starts_with("cannot stat kernel file"));

        let good = DoctorScratch::file("kernel-ok", b"12345");
        assert_eq!(
            check_kernel(&good.path),
            Ok(format!("{} (5 bytes)", good.path.to_string_lossy()))
        );
    }

    // Catches accepting a store root that cannot hold images, and
    // creating a missing store as a side effect.
    #[test]
    fn store_check_rejects_unusable_roots_without_creating_them() {
        let file = DoctorScratch::file("store-file", b"x");
        assert!(
            check_store(&file.path)
                .unwrap_err()
                .contains("is not a directory")
        );

        let reason = check_store(Path::new("store\0name")).unwrap_err();
        assert!(reason.starts_with("cannot stat store root"));

        let missing = DoctorScratch::missing("store-never-created");
        assert!(
            check_store(&missing.path)
                .unwrap_err()
                .contains("is missing")
        );
        assert!(!missing.path.exists(), "doctor must not create the store");
    }

    // Catches breaking the one-line report with undecodable or multiline paths.
    #[test]
    fn display_path_sanitizes_lossy_and_multiline_paths() {
        use std::os::unix::ffi::OsStringExt;

        let raw = OsString::from_vec(vec![0x2f, 0x74, 0xff, 0x0a, 0x70]);
        assert_eq!(display_path(Path::new(&raw)), "/t\u{fffd}\\np");
        assert_eq!(display_path(Path::new("a\rb")), "a\\rb");
    }

    // Catches doctor changing the environment: a failing diagnosis must
    // leave the filesystem exactly as it found it.
    #[test]
    fn doctor_changes_nothing_on_failure() {
        let parent = DoctorScratch::dir("parent");
        let before = directory_snapshot(&parent.path);
        let probe = FakeQemuProbe::err(QemuError::Missing);
        let kernel = parent.path.join("kernel");
        let store = parent.path.join("store");
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = doctor_resolved(
            &resolved_doctor(&kernel, &store),
            &probe,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, DOCTOR_EXIT);
        assert_eq!(directory_snapshot(&parent.path), before);
    }

    // Catches panicking on undecodable store or kernel paths.
    #[test]
    fn doctor_renders_non_utf8_paths_without_panicking() {
        use std::os::unix::ffi::OsStringExt;

        let probe = FakeQemuProbe::ok("QEMU emulator version 8.2.0\n");
        let raw = OsString::from_vec(vec![0x2f, 0x74, 0x6d, 0x70, 0xff]);
        let kernel = Path::new(&raw).to_path_buf();
        let store = Path::new(&raw).to_path_buf();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = doctor_resolved(
            &resolved_doctor(&kernel, &store),
            &probe,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, DOCTOR_EXIT);
        let report = String::from_utf8(stdout).expect("the report is UTF-8");
        assert!(report.contains("kernel: fail kernel file is missing at /tmp\u{fffd}"));
        assert!(report.contains("store: fail store root is missing at /tmp\u{fffd}"));
        assert!(stderr.is_empty());
    }

    // Catches ignoring a broken stdout pipe and exiting as diagnosed.
    #[test]
    fn doctor_stdout_write_failure_is_a_host_error() {
        let probe = FakeQemuProbe::ok("QEMU emulator version 8.2.0\n");
        let kernel = DoctorScratch::file("kernel", b"bytes");
        let store = DoctorScratch::dir("store");
        let mut stdout = FailingWriter {
            message: "doctor pipe",
        };
        let mut stderr = Vec::new();

        let code = doctor_resolved(
            &resolved_doctor(&kernel.path, &store.path),
            &probe,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, RUNTIME_EXIT);
        assert!(String::from_utf8_lossy(&stderr).contains("failed to write stdout"));
    }

    // Catches running diagnostics without resolvable paths: a missing
    // HOME is a usage error, not a diagnosis.
    #[test]
    fn doctor_without_home_is_a_usage_error() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = real_main(
            [OsString::from("doctor")],
            &UnusedEnv,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, USAGE_EXIT);
        assert!(stdout.is_empty());
        let diagnostic = String::from_utf8_lossy(&stderr);
        assert!(diagnostic.contains("without HOME"));
        assert!(diagnostic.contains("usage: minictr doctor"));
    }

    fn resolved_import(file: &Path, store: &Path) -> ResolvedImport {
        ResolvedImport {
            image: "hello".to_owned(),
            file: file.to_path_buf(),
            store: store.to_path_buf(),
        }
    }

    fn write_temp_bundle(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let id = NEXT_TEMP_STORE.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "minictr-test-bundle-{}-{id}-{name}",
            std::process::id()
        ));
        std::fs::write(&path, bytes).unwrap();
        path
    }

    fn temp_store_root(prefix: &str) -> std::path::PathBuf {
        let id = NEXT_TEMP_STORE.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("minictr-test-{prefix}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn fixture_bundle(name: &str, elf: &[u8]) -> Vec<u8> {
        build(ImageSpec {
            name,
            args: &[],
            elf,
        })
        .unwrap()
    }

    // Catches wiring `image import` to anything but parse, store resolution,
    // bounded file read, validation, import, and tag.
    #[test]
    fn image_import_registers_a_tag_through_the_public_cli() {
        let root = temp_store_root("import-store");
        let bytes = fixture_bundle("origin", b"ELF");
        let file_path = root.join("hello.mcb");
        std::fs::write(&file_path, &bytes).unwrap();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = real_main(
            [
                OsString::from("image"),
                OsString::from("import"),
                OsString::from("--store"),
                root.clone().into_os_string(),
                OsString::from("hello"),
                file_path.into_os_string(),
            ],
            &UnusedEnv,
            &mut stdout,
            &mut stderr,
        );

        let stored = Store::new(&root).unwrap().resolve("hello").unwrap();
        assert_eq!(code, 0);
        assert!(stderr.is_empty());
        assert_eq!(stored, bytes);
        let digest = minicontainer_bundle::parse(&stored).unwrap().header.digest;
        assert_eq!(
            stdout,
            format!(
                "hello sha256:{}\n",
                minicontainer_bundle::format_digest(digest)
            )
            .into_bytes()
        );
        assert_eq!(
            minicontainer_bundle::parse(&stored)
                .unwrap()
                .manifest
                .name(),
            "origin"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches changing the store for an invalid bundle: validation runs
    // before any store call, so even layout directories stay untouched.
    #[test]
    fn image_import_rejects_an_invalid_bundle_without_touching_the_store() {
        let parent = temp_store_root("import-invalid");
        let file_path = parent.join("broken.mcb");
        std::fs::write(&file_path, b"not a bundle").unwrap();
        let store_path = parent.join("store");
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = real_main(
            [
                OsString::from("image"),
                OsString::from("import"),
                OsString::from("--store"),
                store_path.clone().into_os_string(),
                OsString::from("hello"),
                file_path.into_os_string(),
            ],
            &UnusedEnv,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, RUNTIME_EXIT);
        assert!(stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&stderr).contains("invalid MiniBundle"),
            "stderr was {:?}",
            String::from_utf8_lossy(&stderr)
        );
        assert!(
            !store_path.exists(),
            "an invalid bundle must not create the store"
        );
        std::fs::remove_dir_all(&parent).unwrap();
    }

    // Catches duplicating blob storage: re-importing identical bytes
    // reports the same digest and keeps a single content-addressed file.
    #[test]
    fn image_import_reuses_an_identical_blob() {
        let root = temp_store_root("import-duplicate");
        let file_path = write_temp_bundle("duplicate.mcb", &fixture_bundle("a", b"ELF"));
        let first = import_resolved(
            &resolved_import(&file_path, &root),
            &RealStore,
            &mut Vec::new(),
            &mut Vec::new(),
        );
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let second = import_resolved(
            &resolved_import(&file_path, &root),
            &RealStore,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(first, 0);
        assert_eq!(second, 0);
        assert!(stderr.is_empty());
        let digest =
            minicontainer_bundle::parse(&Store::new(&root).unwrap().resolve("hello").unwrap())
                .unwrap()
                .header
                .digest;
        assert_eq!(
            stdout,
            format!(
                "hello sha256:{}\n",
                minicontainer_bundle::format_digest(digest)
            )
            .into_bytes()
        );
        let blobs = std::fs::read_dir(root.join("images/sha256"))
            .unwrap()
            .count();
        assert_eq!(blobs, 1);
        std::fs::remove_file(&file_path).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches losing the previous tag content or the replaced blob:
    // retagging resolves to the new bytes while both blobs stay stored.
    #[test]
    fn image_import_atomically_replaces_a_tag() {
        let root = temp_store_root("import-replace");
        let first_path = write_temp_bundle("first.mcb", &fixture_bundle("a", b"first"));
        let second_path = write_temp_bundle("second.mcb", &fixture_bundle("a", b"second"));

        let first = import_resolved(
            &resolved_import(&first_path, &root),
            &RealStore,
            &mut Vec::new(),
            &mut Vec::new(),
        );
        let second = import_resolved(
            &resolved_import(&second_path, &root),
            &RealStore,
            &mut Vec::new(),
            &mut Vec::new(),
        );

        assert_eq!(first, 0);
        assert_eq!(second, 0);
        let stored = Store::new(&root).unwrap().resolve("hello").unwrap();
        assert_eq!(stored, fixture_bundle("a", b"second"));
        let blobs = std::fs::read_dir(root.join("images/sha256"))
            .unwrap()
            .count();
        assert_eq!(blobs, 2);
        std::fs::remove_file(&first_path).unwrap();
        std::fs::remove_file(&second_path).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches reading a bundle file larger than the 6 MiB limit into
    // memory: the metadata length rejects it before import runs.
    #[test]
    fn rejects_a_bundle_larger_than_the_limit_before_importing() {
        let id = NEXT_TEMP_STORE.fetch_add(1, Ordering::Relaxed);
        let file_path = std::env::temp_dir().join(format!(
            "minictr-test-oversized-bundle-{}-{id}",
            std::process::id()
        ));
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&file_path)
            .unwrap();
        file.set_len(minicontainer_bundle::MAX_BUNDLE_LEN + 1)
            .unwrap();
        drop(file);
        let store = RecordingStore::ok([0; 32]);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = import_resolved(
            &resolved_import(&file_path, Path::new("/store")),
            &store,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, RUNTIME_EXIT);
        assert!(stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&stderr).contains("exceeds the 6 MiB"),
            "stderr was {:?}",
            String::from_utf8_lossy(&stderr)
        );
        assert!(store.calls.borrow().is_empty());
        std::fs::remove_file(&file_path).unwrap();
    }

    // Catches removing the metadata pre-check: a bundle file whose
    // metadata length already exceeds the 6 MiB limit must be rejected
    // before the open boundary runs.
    #[test]
    fn rejects_an_oversized_bundle_before_opening_it() {
        let id = NEXT_TEMP_STORE.fetch_add(1, Ordering::Relaxed);
        let file_path = std::env::temp_dir().join(format!(
            "minictr-test-unopened-oversized-bundle-{}-{id}",
            std::process::id()
        ));
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&file_path)
            .unwrap();
        file.set_len(minicontainer_bundle::MAX_BUNDLE_LEN + 1)
            .unwrap();
        drop(file);
        let opened = Cell::new(false);

        let result = read_bundle_with(&file_path, &|_| {
            opened.set(true);
            Err(std::io::Error::other("open must not run"))
        });

        assert!(matches!(result, Err(ImportError::BundleTooLarge)));
        assert!(!opened.get(), "oversized bundle must not reach open");
        std::fs::remove_file(&file_path).unwrap();
    }

    // Catches reporting success when the bundle file cannot be read.
    #[test]
    fn maps_a_missing_bundle_file_to_a_host_error() {
        let id = NEXT_TEMP_STORE.fetch_add(1, Ordering::Relaxed);
        let file_path = std::env::temp_dir().join(format!(
            "minictr-test-missing-bundle-{}-{id}.mcb",
            std::process::id()
        ));
        let store = RecordingStore::ok([0; 32]);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = import_resolved(
            &resolved_import(&file_path, Path::new("/store")),
            &store,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, RUNTIME_EXIT);
        assert!(stdout.is_empty());
        assert!(!stderr.is_empty());
        assert!(store.calls.borrow().is_empty());
    }

    // Catches importing without validating: an invalid bundle must fail
    // before the first store call.
    #[test]
    fn maps_an_invalid_bundle_to_a_host_error_without_store_calls() {
        let file_path = write_temp_bundle("invalid.mcb", b"not a bundle");
        let store = RecordingStore::ok([0; 32]);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = import_resolved(
            &resolved_import(&file_path, Path::new("/store")),
            &store,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, RUNTIME_EXIT);
        assert!(stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&stderr).contains("invalid MiniBundle"),
            "stderr was {:?}",
            String::from_utf8_lossy(&stderr)
        );
        assert!(store.calls.borrow().is_empty());
        std::fs::remove_file(&file_path).unwrap();
    }

    // Catches reporting success or exiting zero when tagging the
    // imported bundle fails.
    #[test]
    fn maps_an_import_tag_failure_to_a_host_error_without_a_success_line() {
        let file_path = write_temp_bundle("tag-fail.mcb", &fixture_bundle("a", b"ELF"));
        let store = RecordingStore::tag_fails([0xab; 32]);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = import_resolved(
            &resolved_import(&file_path, Path::new("/store")),
            &store,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, RUNTIME_EXIT);
        assert!(stdout.is_empty());
        assert!(!stderr.is_empty());
        assert_eq!(store.calls.borrow().as_slice(), ["import", "tag hello"]);
        std::fs::remove_file(&file_path).unwrap();
    }

    // Catches ignoring a broken stdout pipe or flush and exiting zero.
    #[test]
    fn maps_import_output_failures_to_host_errors() {
        let file_path = write_temp_bundle("output-fail.mcb", &fixture_bundle("a", b"ELF"));
        let resolved = resolved_import(&file_path, Path::new("/store"));

        let mut stderr = Vec::new();
        assert_eq!(
            import_resolved(
                &resolved,
                &RecordingStore::ok([0xab; 32]),
                &mut FailingWriter {
                    message: "import write broken",
                },
                &mut stderr,
            ),
            RUNTIME_EXIT
        );
        assert!(String::from_utf8_lossy(&stderr).contains("failed to write stdout"));

        let mut stderr = Vec::new();
        assert_eq!(
            import_resolved(
                &resolved,
                &RecordingStore::ok([0xab; 32]),
                &mut FlushFailingWriter {
                    buffered: Vec::new(),
                    message: "import flush broken",
                },
                &mut stderr,
            ),
            RUNTIME_EXIT
        );
        assert!(String::from_utf8_lossy(&stderr).contains("failed to flush stdout"));
        std::fs::remove_file(&file_path).unwrap();
    }

    // Catches panicking on an undecodable bundle file path.
    #[test]
    fn maps_a_non_utf8_bundle_path_to_a_host_error() {
        use std::os::unix::ffi::OsStringExt;

        let raw = OsString::from_vec(vec![0x2f, 0x74, 0x6d, 0x70, 0xff]);
        let file_path = Path::new(&raw).to_path_buf();
        let store = RecordingStore::ok([0; 32]);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = import_resolved(
            &resolved_import(&file_path, Path::new("/store")),
            &store,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, RUNTIME_EXIT);
        assert!(stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&stderr).contains("failed to read bundle input"),
            "stderr was {:?}",
            String::from_utf8_lossy(&stderr)
        );
        assert!(store.calls.borrow().is_empty());
    }

    fn resolved_export(image: &str, output: &Path, store: &Path) -> ResolvedExport {
        ResolvedExport {
            image: image.to_owned(),
            output: output.to_path_buf(),
            store: store.to_path_buf(),
        }
    }

    fn temp_export_root(prefix: &str) -> std::path::PathBuf {
        let id = NEXT_TEMP_STORE.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("minictr-test-{prefix}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn export_fixture(root: &Path, tag: &str) -> Vec<u8> {
        let elf_path = root.join("app.elf");
        std::fs::write(&elf_path, b"ELF").unwrap();
        let code = real_main(
            [
                OsString::from("image"),
                OsString::from("build"),
                OsString::from("--store"),
                root.as_os_str().to_owned(),
                OsString::from(tag),
                elf_path.into_os_string(),
            ],
            &UnusedEnv,
            &mut Vec::new(),
            &mut Vec::new(),
        );
        assert_eq!(code, 0);
        Store::new(root).unwrap().resolve(tag).unwrap()
    }

    // Catches wiring `image export` to anything but image resolution,
    // output refusal, and atomic file creation.
    #[test]
    fn image_export_round_trips_bytes_through_the_public_cli() {
        let root = temp_export_root("export-roundtrip");
        let expected = export_fixture(&root, "hello");
        let output = root.join("hello.mcb");
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = real_main(
            [
                OsString::from("image"),
                OsString::from("export"),
                OsString::from("--store"),
                root.clone().into_os_string(),
                OsString::from("hello"),
                OsString::from("--output"),
                output.clone().into_os_string(),
            ],
            &UnusedEnv,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, 0);
        assert!(stderr.is_empty());
        assert_eq!(std::fs::read(&output).unwrap(), expected);
        let digest = minicontainer_bundle::parse(&expected)
            .unwrap()
            .header
            .digest;
        assert_eq!(
            stdout,
            format!(
                "hello sha256:{}\n",
                minicontainer_bundle::format_digest(digest)
            )
            .into_bytes()
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches resolving a digest reference as a tag, or a tag as a digest.
    #[test]
    fn image_export_resolves_a_digest_reference() {
        let root = temp_export_root("export-digest");
        let expected = export_fixture(&root, "hello");
        let digest = minicontainer_bundle::parse(&expected)
            .unwrap()
            .header
            .digest;
        let reference = format!("sha256:{}", minicontainer_bundle::format_digest(digest));
        let output = root.join("by-digest.mcb");
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = real_main(
            [
                OsString::from("image"),
                OsString::from("export"),
                OsString::from("--store"),
                root.clone().into_os_string(),
                OsString::from(&reference),
                OsString::from("--output"),
                output.clone().into_os_string(),
            ],
            &UnusedEnv,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, 0);
        assert!(stderr.is_empty());
        assert_eq!(std::fs::read(&output).unwrap(), expected);
        assert_eq!(
            stdout,
            format!(
                "{reference} sha256:{}\n",
                minicontainer_bundle::format_digest(digest)
            )
            .into_bytes()
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches accepting a malformed digest reference, or treating a bare
    // hex tag as a digest.
    #[test]
    fn image_export_rejects_malformed_digest_references() {
        let root = temp_export_root("export-bad-digest");
        export_fixture(&root, "hello");

        for reference in [
            "sha256:xyz".to_owned(),
            format!("sha256:{}", "AB".repeat(32)),
            format!("sha256:{}", "ab".repeat(31)),
        ] {
            let output = root.join("bad.mcb");
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let code = export_resolved(
                &resolved_export(&reference, &output, &root),
                &RealStore,
                &mut stdout,
                &mut stderr,
            );

            assert_eq!(code, RUNTIME_EXIT, "reference: {reference}");
            assert!(stdout.is_empty());
            assert!(
                String::from_utf8_lossy(&stderr).contains("invalid digest"),
                "stderr was {:?}",
                String::from_utf8_lossy(&stderr)
            );
            assert!(!output.exists());
        }

        let bare_hex = "ab".repeat(32);
        let output = root.join("bare.mcb");
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = export_resolved(
            &resolved_export(&bare_hex, &output, &root),
            &RealStore,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, RUNTIME_EXIT);
        assert!(
            !String::from_utf8_lossy(&stderr).contains("invalid digest"),
            "a bare hex tag must resolve as a tag: {:?}",
            String::from_utf8_lossy(&stderr)
        );
        assert!(!output.exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches writing an output file for an image that does not resolve.
    #[test]
    fn image_export_rejects_missing_images_without_writing() {
        let root = temp_export_root("export-missing");
        export_fixture(&root, "hello");

        for reference in ["absent".to_owned(), format!("sha256:{}", "11".repeat(32))] {
            let output = root.join("missing.mcb");
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let code = export_resolved(
                &resolved_export(&reference, &output, &root),
                &RealStore,
                &mut stdout,
                &mut stderr,
            );

            assert_eq!(code, RUNTIME_EXIT, "reference: {reference}");
            assert!(stdout.is_empty());
            assert!(!stderr.is_empty());
            assert!(!output.exists(), "reference: {reference}");
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches exporting bytes that no longer match their digest, and
    // leaving a partial output behind.
    #[test]
    fn image_export_rejects_a_corrupt_blob_without_writing() {
        let root = temp_export_root("export-corrupt");
        let expected = export_fixture(&root, "hello");
        let digest = minicontainer_bundle::parse(&expected)
            .unwrap()
            .header
            .digest;
        let blob = root.join(format!(
            "images/sha256/{}.mcb",
            minicontainer_bundle::format_digest(digest)
        ));
        let mut corrupted = expected.clone();
        let last = corrupted.len() - 1;
        corrupted[last] ^= 0x01;
        std::fs::write(&blob, &corrupted).unwrap();
        let output = root.join("corrupt.mcb");
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = export_resolved(
            &resolved_export("hello", &output, &root),
            &RealStore,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, RUNTIME_EXIT);
        assert!(stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&stderr).contains("digest"),
            "stderr was {:?}",
            String::from_utf8_lossy(&stderr)
        );
        assert!(!output.exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches overwriting an existing output, changing it in place, or
    // leaving a temporary file beside it.
    #[test]
    fn image_export_refuses_to_overwrite_existing_outputs() {
        let root = temp_export_root("export-exists");
        export_fixture(&root, "hello");

        let file_path = root.join("taken.mcb");
        std::fs::write(&file_path, b"precious").unwrap();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = export_resolved(
            &resolved_export("hello", &file_path, &root),
            &RealStore,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, RUNTIME_EXIT);
        assert!(stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&stderr).contains("already exists"),
            "stderr was {:?}",
            String::from_utf8_lossy(&stderr)
        );
        assert_eq!(std::fs::read(&file_path).unwrap(), b"precious");

        let dir_path = root.join("taken-dir");
        std::fs::create_dir(&dir_path).unwrap();
        let code = export_resolved(
            &resolved_export("hello", &dir_path, &root),
            &RealStore,
            &mut Vec::new(),
            &mut Vec::new(),
        );
        assert_eq!(code, RUNTIME_EXIT);

        let mut entries: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        entries.sort();
        assert!(
            entries
                .iter()
                .all(|name| { !name.to_string_lossy().starts_with(".minicontainer-export-") }),
            "no temporary file may survive: {entries:?}"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches succeeding when the output directory cannot hold the file.
    #[test]
    fn image_export_reports_an_unwritable_parent() {
        let root = temp_export_root("export-parent");
        export_fixture(&root, "hello");
        let output = root.join("absent-dir").join("hello.mcb");
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = export_resolved(
            &resolved_export("hello", &output, &root),
            &RealStore,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, RUNTIME_EXIT);
        assert!(stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&stderr).contains("failed to write output file"),
            "stderr was {:?}",
            String::from_utf8_lossy(&stderr)
        );
        assert!(!root.join("absent-dir").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches atomic_write_file treating every open failure as a taken
    // temporary name: a missing directory must report its own NotFound at
    // once instead of exhausting the retries.
    #[test]
    fn atomic_write_reports_a_missing_directory_as_not_found() {
        let root = temp_export_root("atomic-missing-dir");

        let error = atomic_write_file(&root.join("absent").join("out.mcb"), b"bundle").unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::NotFound, "{error}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches atomic_write_file giving up on a taken temporary name instead
    // of trying the next one: leftover temporaries must neither block the
    // write nor be overwritten.
    #[test]
    fn atomic_write_skips_temporary_names_that_already_exist() {
        let root = temp_export_root("atomic-taken-temp");
        let next = NEXT_EXPORT_FILE.load(Ordering::Relaxed);
        // 並行する他のtestも番号を進めるため、続く16個をまとめて塞ぐ。
        let taken: Vec<_> = (next..next + 16)
            .map(|sequence| {
                root.join(format!(
                    ".minicontainer-export-{}-{sequence}",
                    std::process::id()
                ))
            })
            .collect();
        for path in &taken {
            std::fs::write(path, b"stale").unwrap();
        }
        let destination = root.join("out.mcb");

        atomic_write_file(&destination, b"bundle").unwrap();

        assert_eq!(std::fs::read(&destination).unwrap(), b"bundle");
        for path in &taken {
            assert_eq!(std::fs::read(path).unwrap(), b"stale");
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches ignoring a broken stdout pipe or flush and exiting zero.
    #[test]
    fn maps_export_output_failures_to_host_errors() {
        let root = temp_export_root("export-output-fail");
        export_fixture(&root, "hello");
        let resolved = resolved_export("hello", &root.join("hello.mcb"), &root);

        let mut stderr = Vec::new();
        assert_eq!(
            export_resolved(
                &resolved,
                &RealStore,
                &mut FailingWriter {
                    message: "export write broken",
                },
                &mut stderr,
            ),
            RUNTIME_EXIT
        );
        assert!(String::from_utf8_lossy(&stderr).contains("failed to write stdout"));

        let output = root.join("flush.mcb");
        let resolved = resolved_export("hello", &output, &root);
        let mut stderr = Vec::new();
        assert_eq!(
            export_resolved(
                &resolved,
                &RealStore,
                &mut FlushFailingWriter {
                    buffered: Vec::new(),
                    message: "export flush broken",
                },
                &mut stderr,
            ),
            RUNTIME_EXIT
        );
        assert!(String::from_utf8_lossy(&stderr).contains("failed to flush stdout"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches panicking on an undecodable output path whose parent is
    // missing. The filesystem never sees the name on this path.
    #[test]
    fn image_export_handles_a_non_utf8_output_without_a_parent() {
        use std::os::unix::ffi::OsStringExt;

        let root = temp_export_root("export-nonutf8");
        export_fixture(&root, "hello");

        let raw = OsString::from_vec(vec![0x6f, 0x75, 0x74, 0xff]);
        let output = root.join("absent").join(Path::new(&raw));
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = export_resolved(
            &resolved_export("hello", &output, &root),
            &RealStore,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, RUNTIME_EXIT);
        assert!(stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&stderr).contains("failed to write output file"),
            "stderr was {:?}",
            String::from_utf8_lossy(&stderr)
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches refusing a byte name the filesystem accepts: Linux stores
    // arbitrary bytes, so export must succeed there.
    #[cfg(target_os = "linux")]
    #[test]
    fn image_export_writes_a_non_utf8_output_on_linux() {
        use std::os::unix::ffi::OsStringExt;

        let root = temp_export_root("export-nonutf8-linux");
        let expected = export_fixture(&root, "hello");

        let raw = OsString::from_vec(vec![0x6f, 0x75, 0x74, 0xff]);
        let output = root.join(Path::new(&raw));
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = export_resolved(
            &resolved_export("hello", &output, &root),
            &RealStore,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, 0);
        assert!(stderr.is_empty());
        assert_eq!(std::fs::read(&output).unwrap(), expected);
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches panicking on, or littering after, a byte name the
    // filesystem rejects: APFS refuses non-UTF-8 names, so the rename
    // fails and the temporary file must not survive.
    #[cfg(target_os = "macos")]
    #[test]
    fn image_export_cleans_up_after_a_rejected_non_utf8_output_on_macos() {
        use std::os::unix::ffi::OsStringExt;

        let root = temp_export_root("export-nonutf8-macos");
        export_fixture(&root, "hello");

        let raw = OsString::from_vec(vec![0x6f, 0x75, 0x74, 0xff]);
        let output = root.join(Path::new(&raw));
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = export_resolved(
            &resolved_export("hello", &output, &root),
            &RealStore,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, RUNTIME_EXIT);
        assert!(stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&stderr).contains("failed to write output file"),
            "stderr was {:?}",
            String::from_utf8_lossy(&stderr)
        );
        assert!(!output.exists());
        let turds = std::fs::read_dir(&root)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".minicontainer-export-")
            })
            .count();
        assert_eq!(turds, 0);
        std::fs::remove_dir_all(&root).unwrap();
    }

    fn resolved_remove(image: &str, store: &Path) -> ResolvedRemove {
        ResolvedRemove {
            image: image.to_owned(),
            store: store.to_path_buf(),
        }
    }

    fn temp_remove_root(prefix: &str) -> std::path::PathBuf {
        let id = NEXT_TEMP_STORE.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("minictr-test-{prefix}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn remove_fixture(root: &Path) {
        let store = Store::new(root).unwrap();
        let bytes = build(ImageSpec {
            name: "a",
            args: &[],
            elf: b"ELF",
        })
        .unwrap();
        let digest = store.import(&bytes).unwrap();
        store.tag("first", digest).unwrap();
        store.tag("second", digest).unwrap();
    }

    // Catches wiring `image remove` to anything but tag deletion and a
    // stable success line.
    #[test]
    fn image_remove_deletes_one_tag_through_the_public_cli() {
        let root = temp_remove_root("remove-cli");
        remove_fixture(&root);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = real_main(
            [
                OsString::from("image"),
                OsString::from("remove"),
                OsString::from("--store"),
                root.clone().into_os_string(),
                OsString::from("first"),
            ],
            &UnusedEnv,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, 0);
        assert_eq!(stdout, b"first removed\n");
        assert!(stderr.is_empty());
        let store = Store::new(&root).unwrap();
        assert!(store.resolve("first").is_err());
        assert!(store.resolve("second").is_ok());
        assert_eq!(
            std::fs::read_dir(root.join("images/sha256"))
                .unwrap()
                .count(),
            1
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches `start` adding a second `minictr: ` to the store error, and
    // starting a supervisor or creating a record for a tag that does not exist.
    #[test]
    fn start_reports_a_missing_tag_like_run() {
        let root = temp_remove_root("start-missing");
        remove_fixture(&root);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = real_main(
            [
                OsString::from("start"),
                OsString::from("--store"),
                root.clone().into_os_string(),
                OsString::from("--kernel"),
                root.join("absent-kernel").into_os_string(),
                OsString::from("absent"),
            ],
            &UnusedEnv,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, RUNTIME_EXIT);
        assert!(stdout.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&stderr),
            "minictr: tag `absent` does not exist\n"
        );
        assert!(!root.join("results").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches reporting a missing tag as success or as a bare I/O error.
    #[test]
    fn image_remove_reports_a_missing_tag() {
        let root = temp_remove_root("remove-missing");
        remove_fixture(&root);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = real_main(
            [
                OsString::from("image"),
                OsString::from("remove"),
                OsString::from("--store"),
                root.clone().into_os_string(),
                OsString::from("absent"),
            ],
            &UnusedEnv,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, RUNTIME_EXIT);
        assert!(stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&stderr).contains("tag `absent` does not exist"),
            "stderr was {:?}",
            String::from_utf8_lossy(&stderr)
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches deleting through a symlinked tag entry.
    #[cfg(unix)]
    #[test]
    fn image_remove_refuses_a_symlinked_tag() {
        use std::os::unix::fs::symlink;

        let root = temp_remove_root("remove-symlink");
        let outside = temp_remove_root("remove-symlink-outside");
        remove_fixture(&root);
        let link = root.join("tags/first");
        std::fs::remove_file(&link).unwrap();
        let target = outside.join("precious");
        std::fs::write(&target, b"precious").unwrap();
        symlink(&target, &link).unwrap();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = remove_resolved(
            &resolved_remove("first", &root),
            &RealStore,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, RUNTIME_EXIT);
        assert!(stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&stderr)
                .contains("store path is a symlink or leaves the store root"),
            "stderr was {:?}",
            String::from_utf8_lossy(&stderr)
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"precious");
        assert!(link.is_symlink());
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
    }

    // Catches reporting success when the tags directory cannot be changed.
    #[cfg(unix)]
    #[test]
    fn image_remove_reports_a_read_only_store() {
        use std::os::unix::fs::PermissionsExt;

        let root = temp_remove_root("remove-readonly");
        remove_fixture(&root);
        let tags = root.join("tags");
        make_read_only(&tags);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = remove_resolved(
            &resolved_remove("first", &root),
            &RealStore,
            &mut stdout,
            &mut stderr,
        );

        let mut permissions = std::fs::metadata(&tags).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&tags, permissions).unwrap();

        assert_eq!(code, RUNTIME_EXIT);
        assert!(stdout.is_empty());
        assert!(!stderr.is_empty());
        assert!(Store::new(&root).unwrap().resolve("first").is_ok());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Makes `dir` read-only and proves that creating an entry in it now
    /// fails. Root ignores permission bits, so tests that inject a store
    /// failure this way must run as a non-root user; the probe reports that
    /// instead of letting the operation succeed into a wrong exit code.
    #[cfg(unix)]
    fn make_read_only(dir: &Path) {
        let mut permissions = std::fs::metadata(dir).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(dir, permissions).unwrap();
        let probe = dir.join(".read-only-probe");
        let writable = std::fs::write(&probe, b"").is_ok();
        let _ = std::fs::remove_file(&probe);
        assert!(
            !writable,
            "{} still accepts new entries: root ignores permission bits, \
             so run the host checks as a non-root user",
            dir.display()
        );
    }

    // Catches ignoring a broken stdout pipe or flush and exiting zero.
    #[test]
    fn maps_remove_output_failures_to_host_errors() {
        let root = temp_remove_root("remove-output-fail");
        remove_fixture(&root);

        let mut stderr = Vec::new();
        assert_eq!(
            remove_resolved(
                &resolved_remove("first", &root),
                &RealStore,
                &mut FailingWriter {
                    message: "remove write broken",
                },
                &mut stderr,
            ),
            RUNTIME_EXIT
        );
        assert!(String::from_utf8_lossy(&stderr).contains("failed to write stdout"));

        let mut stderr = Vec::new();
        assert_eq!(
            remove_resolved(
                &resolved_remove("second", &root),
                &RealStore,
                &mut FlushFailingWriter {
                    buffered: Vec::new(),
                    message: "remove flush broken",
                },
                &mut stderr,
            ),
            RUNTIME_EXIT
        );
        assert!(String::from_utf8_lossy(&stderr).contains("failed to flush stdout"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    fn resolved_tag(source: &str, target: &str, store: &Path) -> ResolvedTag {
        ResolvedTag {
            source: source.to_owned(),
            target: target.to_owned(),
            store: store.to_path_buf(),
        }
    }

    /// Runs `minictr image tag --store <root> <source> <target>` through
    /// the public entry point and returns the exit code and both streams.
    fn run_image_tag(root: &Path, source: &str, target: &str) -> (i32, Vec<u8>, Vec<u8>) {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = real_main(
            [
                OsString::from("image"),
                OsString::from("tag"),
                OsString::from("--store"),
                root.as_os_str().to_owned(),
                OsString::from(source),
                OsString::from(target),
            ],
            &UnusedEnv,
            &mut stdout,
            &mut stderr,
        );
        (code, stdout, stderr)
    }

    /// The digest that `remove_fixture` tags as both `first` and `second`.
    fn fixture_digest(root: &Path) -> [u8; 32] {
        Store::new(root)
            .unwrap()
            .list_tags()
            .unwrap()
            .into_iter()
            .find(|record| record.name == "first")
            .unwrap()
            .digest
    }

    // Catches wiring `image tag` to anything but pointing a new tag at the
    // resolved digest, or printing anything but the stable success line.
    #[test]
    fn image_tag_adds_a_tag_through_the_public_cli() {
        let root = temp_remove_root("tag-cli");
        remove_fixture(&root);
        let digest = fixture_digest(&root);

        let (code, stdout, stderr) = run_image_tag(&root, "first", "third");

        assert_eq!(code, 0, "stderr was {:?}", String::from_utf8_lossy(&stderr));
        assert_eq!(
            stdout,
            format!("third sha256:{}\n", format_digest(digest)).into_bytes()
        );
        assert!(stderr.is_empty());
        let store = Store::new(&root).unwrap();
        assert_eq!(
            store.resolve("third").unwrap(),
            store.resolve("first").unwrap()
        );
        assert!(store.resolve("second").is_ok());
        assert_eq!(
            std::fs::read_dir(root.join("images/sha256"))
                .unwrap()
                .count(),
            1
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches losing the way back after `image remove`: until `image prune
    // --force` deletes the blob, its digest can be tagged again, and the
    // blob then stops being a prune candidate.
    #[test]
    fn image_tag_restores_a_removed_tag_from_its_digest() {
        let root = temp_remove_root("tag-restore");
        remove_fixture(&root);
        let digest = fixture_digest(&root);
        let store = Store::new(&root).unwrap();
        store.remove_tag("first").unwrap();
        store.remove_tag("second").unwrap();
        assert_eq!(store.orphans().unwrap(), vec![digest]);
        let reference = format!("sha256:{}", format_digest(digest));

        let (code, stdout, stderr) = run_image_tag(&root, &reference, "restored");

        assert_eq!(code, 0, "stderr was {:?}", String::from_utf8_lossy(&stderr));
        assert_eq!(
            stdout,
            format!("restored sha256:{}\n", format_digest(digest)).into_bytes()
        );
        assert!(stderr.is_empty());
        assert!(store.orphans().unwrap().is_empty());
        assert!(store.resolve("restored").is_ok());
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches refusing an existing TARGET, changing it in place, or leaving
    // a temporary file beside it: an existing tag is replaced atomically,
    // like `image import` does.
    #[test]
    fn image_tag_replaces_an_existing_target() {
        let root = temp_remove_root("tag-replace");
        remove_fixture(&root);
        let digest = fixture_digest(&root);
        let store = Store::new(&root).unwrap();
        let other = build(ImageSpec {
            name: "b",
            args: &[],
            elf: b"OTHER",
        })
        .unwrap();
        let other_digest = store.import(&other).unwrap();
        store.tag("other", other_digest).unwrap();

        let (code, stdout, stderr) = run_image_tag(&root, "first", "other");

        assert_eq!(code, 0, "stderr was {:?}", String::from_utf8_lossy(&stderr));
        assert_eq!(
            stdout,
            format!("other sha256:{}\n", format_digest(digest)).into_bytes()
        );
        assert_eq!(
            store.resolve("other").unwrap(),
            store.resolve("first").unwrap()
        );
        assert_eq!(store.orphans().unwrap(), vec![other_digest]);
        let mut names: Vec<String> = std::fs::read_dir(root.join("tags"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["first", "other", "second"]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches accepting a malformed digest SOURCE, or treating a bare hex
    // SOURCE as a digest, and tagging anything when SOURCE does not resolve.
    #[test]
    fn image_tag_rejects_sources_that_do_not_resolve() {
        let root = temp_remove_root("tag-bad-source");
        remove_fixture(&root);
        let hex = format_digest(fixture_digest(&root));
        let cases = [
            (
                "sha256:abc".to_owned(),
                "invalid digest `sha256:abc`".to_owned(),
            ),
            (
                format!("sha256:{}", hex.to_uppercase()),
                "invalid digest".to_owned(),
            ),
            (hex.clone(), format!("tag `{hex}` does not exist")),
            (
                "absent".to_owned(),
                "tag `absent` does not exist".to_owned(),
            ),
            (
                format!("sha256:{}", "00".repeat(32)),
                "store filesystem operation failed".to_owned(),
            ),
        ];
        for (source, expected) in cases {
            let (code, stdout, stderr) = run_image_tag(&root, &source, "copy");

            assert_eq!(code, RUNTIME_EXIT, "source {source}");
            assert!(stdout.is_empty(), "source {source}");
            let stderr = String::from_utf8_lossy(&stderr);
            assert!(
                stderr.contains(&expected),
                "source {source}: stderr was {stderr:?}"
            );
            assert!(!root.join("tags/copy").exists(), "source {source}");
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches writing a TARGET that is not a plain tag name, such as a path
    // or a digest-looking name that later lookups would misread.
    #[test]
    fn image_tag_rejects_invalid_target_names() {
        let root = temp_remove_root("tag-bad-target");
        remove_fixture(&root);
        let digest = fixture_digest(&root);
        let digest_name = format!("sha256:{}", format_digest(digest));
        for (target, expected) in [
            ("../escape", "invalid store tag"),
            ("..", "path traversal"),
            ("with space", "invalid store tag"),
            (digest_name.as_str(), "invalid store tag"),
        ] {
            let (code, stdout, stderr) = run_image_tag(&root, "first", target);

            assert_eq!(code, RUNTIME_EXIT, "target {target}");
            assert!(stdout.is_empty(), "target {target}");
            let stderr = String::from_utf8_lossy(&stderr);
            assert!(
                stderr.contains(expected),
                "target {target}: stderr was {stderr:?}"
            );
        }
        assert!(!root.join("escape").exists());
        let tags = Store::new(&root).unwrap().list_tags().unwrap();
        assert_eq!(tags.len(), 2);
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches tagging bytes that no longer match their digest.
    #[test]
    fn image_tag_refuses_a_corrupt_source_blob() {
        let root = temp_remove_root("tag-corrupt");
        remove_fixture(&root);
        let digest = fixture_digest(&root);
        let blob = root.join(format!("images/sha256/{}.mcb", format_digest(digest)));
        let mut corrupted = std::fs::read(&blob).unwrap();
        let last = corrupted.len() - 1;
        corrupted[last] ^= 0x01;
        std::fs::write(&blob, &corrupted).unwrap();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = tag_resolved(
            &resolved_tag("first", "copy", &root),
            &RealStore,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, RUNTIME_EXIT);
        assert!(stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&stderr).contains("digest"),
            "stderr was {:?}",
            String::from_utf8_lossy(&stderr)
        );
        assert!(!root.join("tags/copy").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches a missing HOME reaching the store as a host error instead of
    // the usage error every other image command reports.
    #[test]
    fn image_tag_maps_a_missing_default_store_to_usage_error() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = real_main(
            [
                OsString::from("image"),
                OsString::from("tag"),
                OsString::from("hello"),
                OsString::from("copy"),
            ],
            &UnusedEnv,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, USAGE_EXIT);
        assert!(stdout.is_empty());
        assert!(String::from_utf8_lossy(&stderr).contains("usage: minictr run"));
    }

    // Catches ignoring a broken stdout pipe or flush and exiting zero.
    #[test]
    fn maps_tag_output_failures_to_host_errors() {
        let root = temp_remove_root("tag-output-fail");
        remove_fixture(&root);

        let mut stderr = Vec::new();
        assert_eq!(
            tag_resolved(
                &resolved_tag("first", "third", &root),
                &RealStore,
                &mut FailingWriter {
                    message: "tag write broken",
                },
                &mut stderr,
            ),
            RUNTIME_EXIT
        );
        assert!(String::from_utf8_lossy(&stderr).contains("failed to write stdout"));

        let mut stderr = Vec::new();
        assert_eq!(
            tag_resolved(
                &resolved_tag("first", "fourth", &root),
                &RealStore,
                &mut FlushFailingWriter {
                    buffered: Vec::new(),
                    message: "tag flush broken",
                },
                &mut stderr,
            ),
            RUNTIME_EXIT
        );
        assert!(String::from_utf8_lossy(&stderr).contains("failed to flush stdout"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    fn resolved_prune(force: bool, store: &Path) -> ResolvedPrune {
        ResolvedPrune {
            force,
            store: store.to_path_buf(),
        }
    }

    fn temp_prune_root(prefix: &str) -> std::path::PathBuf {
        let id = NEXT_TEMP_STORE.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("minictr-test-{prefix}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    /// Imports one referenced and two orphaned blobs, returning the
    /// referenced digest and both orphan digests in sorted order.
    fn prune_fixture(root: &Path) -> ([u8; 32], Vec<[u8; 32]>) {
        let store = Store::new(root).unwrap();
        let mut orphans = Vec::new();
        for elf in ["orphan-a", "orphan-b"] {
            let bytes = build(ImageSpec {
                name: "a",
                args: &[],
                elf: elf.as_bytes(),
            })
            .unwrap();
            orphans.push(store.import(&bytes).unwrap());
        }
        let bytes = build(ImageSpec {
            name: "a",
            args: &[],
            elf: b"kept",
        })
        .unwrap();
        let kept = store.import(&bytes).unwrap();
        store.tag("kept", kept).unwrap();
        orphans.sort();
        (kept, orphans)
    }

    fn digest_lines(digests: &[[u8; 32]]) -> Vec<u8> {
        let mut output = String::new();
        for digest in digests {
            output.push_str(&format!("sha256:{}\n", format_digest(*digest)));
        }
        output.into_bytes()
    }

    struct ScriptedPruneStore {
        orphans: Vec<[u8; 32]>,
        snapshots: RefCell<VecDeque<Result<Vec<TagRecord>, StoreError>>>,
        refuse: Vec<[u8; 32]>,
        fail: Vec<[u8; 32]>,
        removed: RefCell<Vec<[u8; 32]>>,
    }

    impl ScriptedPruneStore {
        fn new(orphans: Vec<[u8; 32]>) -> Self {
            Self {
                orphans,
                snapshots: RefCell::new(VecDeque::new()),
                refuse: Vec::new(),
                fail: Vec::new(),
                removed: RefCell::new(Vec::new()),
            }
        }
    }

    impl ImageStore for ScriptedPruneStore {
        fn resolve(&self, _root: &Path, _image: &str) -> Result<Vec<u8>, StoreError> {
            panic!("prune tests do not resolve tags");
        }

        fn resolve_digest(&self, _root: &Path, _digest: [u8; 32]) -> Result<Vec<u8>, StoreError> {
            panic!("prune tests do not resolve digests");
        }

        fn import(&self, _root: &Path, _bytes: &[u8]) -> Result<[u8; 32], StoreError> {
            panic!("prune tests do not import bundles");
        }

        fn tag(&self, _root: &Path, _name: &str, _digest: [u8; 32]) -> Result<(), StoreError> {
            panic!("prune tests do not tag bundles");
        }

        fn list_tags(&self, _root: &Path) -> Result<Vec<TagRecord>, StoreError> {
            self.snapshots.borrow_mut().pop_front().expect("snapshot")
        }

        fn remove_tag(&self, _root: &Path, _name: &str) -> Result<(), StoreError> {
            panic!("prune tests do not remove tags");
        }

        fn orphans(&self, _root: &Path) -> Result<Vec<[u8; 32]>, StoreError> {
            Ok(self.orphans.clone())
        }

        fn remove_blob(&self, _root: &Path, digest: [u8; 32]) -> Result<(), StoreError> {
            if self.refuse.contains(&digest) {
                return Err(StoreError::Store(
                    minicontainer_bundle::StoreError::BlobReferenced,
                ));
            }
            if self.fail.contains(&digest) {
                return Err(StoreError::Store(minicontainer_bundle::StoreError::Io(
                    std::io::Error::other("remove boom"),
                )));
            }
            self.removed.borrow_mut().push(digest);
            Ok(())
        }
    }

    // Catches deleting in dry-run mode or listing out of order: the
    // default run only prints sorted candidates.
    #[test]
    fn image_prune_dry_run_lists_orphans_without_deleting() {
        let root = temp_prune_root("prune-dry-run");
        let (_kept, orphans) = prune_fixture(&root);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = prune_resolved(
            &resolved_prune(false, &root),
            &RealStore,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, 0);
        assert_eq!(stdout, digest_lines(&orphans));
        assert!(stderr.is_empty());
        assert_eq!(
            std::fs::read_dir(root.join("images/sha256"))
                .unwrap()
                .count(),
            3
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches deleting a referenced blob: force mode removes only the
    // orphans and reports each deletion.
    #[test]
    fn image_prune_force_deletes_only_orphans() {
        let root = temp_prune_root("prune-force");
        let (kept, orphans) = prune_fixture(&root);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = prune_resolved(
            &resolved_prune(true, &root),
            &RealStore,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, 0);
        assert_eq!(stdout, digest_lines(&orphans));
        assert!(stderr.is_empty());
        assert!(Store::new(&root).unwrap().resolve("kept").is_ok());
        assert_eq!(
            Store::new(&root).unwrap().orphans().unwrap(),
            Vec::<[u8; 32]>::new()
        );
        let kept_path = root.join(format!(
            "images/sha256/{}.mcb",
            minicontainer_bundle::format_digest(kept)
        ));
        assert!(kept_path.exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches failing an empty prune: nothing to delete exits zero with
    // empty output.
    #[test]
    fn image_prune_force_with_no_orphans_succeeds_quietly() {
        let root = temp_prune_root("prune-empty");
        Store::new(&root).unwrap();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = prune_resolved(
            &resolved_prune(true, &root),
            &RealStore,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, 0);
        assert!(stdout.is_empty());
        assert!(stderr.is_empty());
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches deleting without re-checking: a tag created after the
    // snapshot must skip deletion instead of orphaning the new tag.
    #[test]
    fn image_prune_skips_a_blob_referenced_after_the_snapshot() {
        let digest = [0xab; 32];
        let store = ScriptedPruneStore::new(vec![digest]);
        store.snapshots.borrow_mut().push_back(Ok(vec![TagRecord {
            name: "late".to_owned(),
            digest,
        }]));
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = prune_resolved(
            &resolved_prune(true, Path::new("/store")),
            &store,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, 0);
        assert!(stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&stderr).contains("is referenced; skipping"),
            "stderr was {:?}",
            String::from_utf8_lossy(&stderr)
        );
        assert!(store.removed.borrow().is_empty());
    }

    // Catches ignoring the store-side refusal: a blob the store reports
    // as referenced maps to a skip, not a failure.
    #[test]
    fn image_prune_maps_a_store_refusal_to_a_skip() {
        let digest = [0xab; 32];
        let mut store = ScriptedPruneStore::new(vec![digest]);
        store.snapshots.borrow_mut().push_back(Ok(Vec::new()));
        store.refuse.push(digest);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = prune_resolved(
            &resolved_prune(true, Path::new("/store")),
            &store,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, 0);
        assert!(stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&stderr).contains("is referenced; skipping"),
            "stderr was {:?}",
            String::from_utf8_lossy(&stderr)
        );
        assert!(store.removed.borrow().is_empty());
    }

    // Catches stopping at the first failure or hiding it: every blob is
    // attempted, each failure is reported, and the exit code reflects it.
    #[test]
    fn image_prune_reports_each_partial_failure() {
        let first = [0x11; 32];
        let second = [0x22; 32];
        let third = [0x33; 32];
        let mut store = ScriptedPruneStore::new(vec![first, second, third]);
        store.snapshots.borrow_mut().push_back(Ok(Vec::new()));
        store.snapshots.borrow_mut().push_back(Ok(Vec::new()));
        store
            .snapshots
            .borrow_mut()
            .push_back(Err(StoreError::Store(
                minicontainer_bundle::StoreError::Io(std::io::Error::other("tags boom")),
            )));
        store.fail.push(second);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = prune_resolved(
            &resolved_prune(true, Path::new("/store")),
            &store,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, RUNTIME_EXIT);
        assert_eq!(stdout, digest_lines(&[first]));
        let diagnostic = String::from_utf8_lossy(&stderr);
        assert!(
            diagnostic.contains(&format!(
                "failed to remove sha256:{}",
                format_digest(second)
            )),
            "stderr was {diagnostic:?}"
        );
        assert!(
            diagnostic.contains("failed to re-check references"),
            "stderr was {diagnostic:?}"
        );
        assert_eq!(store.removed.borrow().as_slice(), [first]);
    }

    // Catches deleting through a symlinked blob name.
    #[cfg(unix)]
    #[test]
    fn image_prune_reports_a_symlinked_blob_without_following_it() {
        use std::os::unix::fs::symlink;

        let root = temp_prune_root("prune-symlink");
        let outside = temp_prune_root("prune-symlink-outside");
        let store = Store::new(&root).unwrap();
        let bytes = build(ImageSpec {
            name: "a",
            args: &[],
            elf: b"ELF",
        })
        .unwrap();
        let digest = store.import(&bytes).unwrap();
        let link = root.join(format!(
            "images/sha256/{}.mcb",
            minicontainer_bundle::format_digest(digest)
        ));
        std::fs::remove_file(&link).unwrap();
        let target = outside.join("precious");
        std::fs::write(&target, b"precious").unwrap();
        symlink(&target, &link).unwrap();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = prune_resolved(
            &resolved_prune(true, &root),
            &RealStore,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, RUNTIME_EXIT);
        assert!(stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&stderr)
                .contains("store path is a symlink or leaves the store root"),
            "stderr was {:?}",
            String::from_utf8_lossy(&stderr)
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"precious");
        assert!(link.is_symlink());
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
    }

    // Catches reporting success when the blob directory cannot be changed.
    #[cfg(unix)]
    #[test]
    fn image_prune_reports_a_read_only_store() {
        use std::os::unix::fs::PermissionsExt;

        let root = temp_prune_root("prune-readonly");
        let (_kept, orphans) = prune_fixture(&root);
        let images = root.join("images/sha256");
        make_read_only(&images);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = prune_resolved(
            &resolved_prune(true, &root),
            &RealStore,
            &mut stdout,
            &mut stderr,
        );

        let mut permissions = std::fs::metadata(&images).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&images, permissions).unwrap();

        assert_eq!(code, RUNTIME_EXIT);
        assert!(stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&stderr).contains("failed to remove"),
            "stderr was {:?}",
            String::from_utf8_lossy(&stderr)
        );
        assert_eq!(Store::new(&root).unwrap().orphans().unwrap(), orphans);
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches wiring `image prune` to anything but snapshot, re-check,
    // and delete through the public CLI.
    #[test]
    fn image_prune_runs_dry_run_and_force_through_the_public_cli() {
        let root = temp_prune_root("prune-cli");
        let (_kept, orphans) = prune_fixture(&root);

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = real_main(
            [
                OsString::from("image"),
                OsString::from("prune"),
                OsString::from("--store"),
                root.clone().into_os_string(),
            ],
            &UnusedEnv,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, 0);
        assert_eq!(stdout, digest_lines(&orphans));
        assert!(stderr.is_empty());
        assert_eq!(Store::new(&root).unwrap().orphans().unwrap(), orphans);

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = real_main(
            [
                OsString::from("image"),
                OsString::from("prune"),
                OsString::from("--store"),
                root.clone().into_os_string(),
                OsString::from("--force"),
            ],
            &UnusedEnv,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, 0);
        assert_eq!(stdout, digest_lines(&orphans));
        assert!(stderr.is_empty());
        assert_eq!(
            Store::new(&root).unwrap().orphans().unwrap(),
            Vec::<[u8; 32]>::new()
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches ignoring a broken stdout pipe or flush and exiting zero.
    #[test]
    fn maps_prune_output_failures_to_host_errors() {
        let root = temp_prune_root("prune-output-fail");
        prune_fixture(&root);

        let mut stderr = Vec::new();
        assert_eq!(
            prune_resolved(
                &resolved_prune(false, &root),
                &RealStore,
                &mut FailingWriter {
                    message: "prune write broken",
                },
                &mut stderr,
            ),
            RUNTIME_EXIT
        );
        assert!(String::from_utf8_lossy(&stderr).contains("failed to write stdout"));

        let mut stderr = Vec::new();
        assert_eq!(
            prune_resolved(
                &resolved_prune(false, &root),
                &RealStore,
                &mut FlushFailingWriter {
                    buffered: Vec::new(),
                    message: "prune flush broken",
                },
                &mut stderr,
            ),
            RUNTIME_EXIT
        );
        assert!(String::from_utf8_lossy(&stderr).contains("failed to flush stdout"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches drifting export-oci output from the stable success line and
    // catches exporting anything but the resolved bundle bytes.
    #[test]
    fn image_export_oci_writes_a_layout_for_the_resolved_image() {
        let id = NEXT_TEMP_STORE.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "minictr-test-export-oci-store-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let store = Store::new(&root).unwrap();
        let elf: Vec<u8> = (0..16).collect();
        let bytes = build(ImageSpec {
            name: "hello",
            args: &[],
            elf: &elf,
        })
        .unwrap();
        let digest = store.import(&bytes).unwrap();
        store.tag("hello", digest).unwrap();
        let output = root.join("layout");

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = real_main(
            [
                OsString::from("image"),
                OsString::from("export-oci"),
                OsString::from("--store"),
                root.clone().into_os_string(),
                OsString::from("hello"),
                OsString::from("--output"),
                output.clone().into_os_string(),
            ],
            &UnusedEnv,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, 0);
        assert!(stderr.is_empty());
        assert_eq!(
            String::from_utf8(stdout).unwrap(),
            "hello oci-layout sha256:f1eaff19e582d40560022d45a8819cfd28a657bd9f88c318008ef46f1759634c\n"
        );
        let layer =
            std::fs::read(output.join(
                "blobs/sha256/5b5bfa03d58cf705f1e4b2b25c7deff040dacd6d07c9530bb413af759873b07d",
            ))
            .unwrap();
        assert_eq!(layer, bytes, "the layer blob is the stored bundle");
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches overwriting an existing destination or succeeding without
    // `--output`.
    #[test]
    fn image_export_oci_rejects_existing_destinations_and_missing_output() {
        let id = NEXT_TEMP_STORE.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "minictr-test-export-oci-clash-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let store = Store::new(&root).unwrap();
        let bytes = build(ImageSpec {
            name: "hello",
            args: &[],
            elf: b"ELF-bytes",
        })
        .unwrap();
        let digest = store.import(&bytes).unwrap();
        store.tag("hello", digest).unwrap();
        let output = root.join("layout");
        std::fs::create_dir_all(&output).unwrap();

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = real_main(
            [
                OsString::from("image"),
                OsString::from("export-oci"),
                OsString::from("--store"),
                root.clone().into_os_string(),
                OsString::from("hello"),
                OsString::from("--output"),
                output.clone().into_os_string(),
            ],
            &UnusedEnv,
            &mut stdout,
            &mut stderr,
        );
        assert_eq!(code, RUNTIME_EXIT);
        assert!(stdout.is_empty());
        assert!(String::from_utf8_lossy(&stderr).contains("oci destination already exists"));

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = real_main(
            [
                OsString::from("image"),
                OsString::from("export-oci"),
                OsString::from("--store"),
                root.clone().into_os_string(),
                OsString::from("hello"),
            ],
            &UnusedEnv,
            &mut stdout,
            &mut stderr,
        );
        assert_eq!(code, USAGE_EXIT);
        assert!(stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&stderr)
                .contains("missing output for `minictr image export-oci`")
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches importing anything but the validated layout bytes and catches
    // drifting import-oci output from the stable success line.
    #[test]
    fn image_import_oci_registers_the_validated_layout() {
        let id = NEXT_TEMP_STORE.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "minictr-test-import-oci-store-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let elf: Vec<u8> = (0..16).collect();
        let bytes = build(ImageSpec {
            name: "hello",
            args: &[],
            elf: &elf,
        })
        .unwrap();
        let layout = root.join("layout");
        minicontainer_oci::export_bundle(&bytes, &layout).unwrap();

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = real_main(
            [
                OsString::from("image"),
                OsString::from("import-oci"),
                OsString::from("--store"),
                root.clone().into_os_string(),
                OsString::from("restored"),
                layout.into_os_string(),
            ],
            &UnusedEnv,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, 0);
        assert!(stderr.is_empty());
        assert_eq!(
            String::from_utf8(stdout).unwrap(),
            "restored sha256:a3a75769783c1925c0577edfb63476e053cc4e6535e0a09feb0f97e5aeb7b771\n"
        );
        let store = Store::new(&root).unwrap();
        assert_eq!(store.resolve("restored").unwrap(), bytes);
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches changing the store when the layout is invalid.
    #[test]
    fn image_import_oci_leaves_the_store_unchanged_on_invalid_layout() {
        let id = NEXT_TEMP_STORE.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "minictr-test-import-oci-invalid-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let layout = root.join("layout");
        std::fs::create_dir_all(&layout).unwrap();
        std::fs::write(layout.join("index.json"), b"{}").unwrap();

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = real_main(
            [
                OsString::from("image"),
                OsString::from("import-oci"),
                OsString::from("--store"),
                root.clone().into_os_string(),
                OsString::from("broken"),
                layout.into_os_string(),
            ],
            &UnusedEnv,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, RUNTIME_EXIT);
        assert!(stdout.is_empty());
        assert!(!stderr.is_empty());
        assert!(
            !root.join("tags/broken").exists(),
            "an invalid layout must not create a tag"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches pulling from a malformed reference without touching the
    // network or the store.
    #[test]
    fn image_pull_oci_rejects_a_malformed_reference() {
        let id = NEXT_TEMP_STORE.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "minictr-test-pull-oci-badref-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = real_main(
            [
                OsString::from("image"),
                OsString::from("pull-oci"),
                OsString::from("--store"),
                root.clone().into_os_string(),
                OsString::from("hello"),
                OsString::from("not-a-reference"),
            ],
            &UnusedEnv,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(code, RUNTIME_EXIT);
        assert!(stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&stderr)
                .contains("reference must be host/repository@sha256:<hex>")
        );
        assert!(
            !root.join("tags/hello").exists(),
            "a bad reference must not create a tag"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
