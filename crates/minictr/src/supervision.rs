//! 監視起動と保存結果への再接続。従来のdetachとは独立した経路。
//!
//! manifest v1とv2のbundleを受け付ける。v2のguest要件（minor 2以上の`Ready`と
//! 全PIDの`ProcExit`）はforeground実行と同じruntimeの規則で確かめる。
use super::*;
use minicontainer_runtime::{
    RecordEntry, RecordStream, RecordedExit, RecordedObservation, Removal, RunRecords,
};
use std::{
    os::fd::AsRawFd,
    os::unix::process::CommandExt,
    process::{Child, Command as ProcessCommand, Stdio},
    time::Instant,
};

const MONITOR: &str = "__minictr-supervise-v1";
const CONTROL_LIMIT: usize = 4096;
const POLL: Duration = Duration::from_millis(10);
/// `logs --follow`が記録を読み直す間隔。
const FOLLOW_POLL: Duration = Duration::from_millis(100);

pub fn monitor_dispatch() -> Option<i32> {
    dispatch(std::env::args_os().skip(1), monitor)
}

/// 先頭の引数が監視役の隠しsubcommandなら残りを`run`へ渡し、その終了codeを返す。
/// 通常のcommand lineには`None`を返し、`run`を呼ばない。
fn dispatch(
    mut args: impl Iterator<Item = OsString>,
    run: impl FnOnce(Vec<OsString>) -> io::Result<()>,
) -> Option<i32> {
    if args.next().as_deref() != Some(OsStr::new(MONITOR)) {
        return None;
    }
    Some(match run(args.collect()) {
        Ok(()) => 0,
        Err(_) => RUNTIME_EXIT,
    })
}

/// 監視役が`start`へ返す制御出力。記録の`record`、QEMU登録時の`instance`、
/// READYの`ready`を一行ずつ書き、`start`の`Control`が同じ順で読む。
struct Handshake<W>(W);
impl<W: Write> Handshake<W> {
    fn record(&mut self, id: &str) -> io::Result<()> {
        writeln!(self.0, "record {id}")?;
        self.0.flush()
    }
}
impl<W: Write> OutputSink for Handshake<W> {
    fn registered(
        &mut self,
        id: &str,
        _state: &minicontainer_runtime::InstanceState,
    ) -> io::Result<()> {
        writeln!(self.0, "instance {id}")?;
        self.0.flush()
    }
    fn push(&mut self, event: &SessionEvent) -> io::Result<()> {
        if matches!(event, SessionEvent::Ready) {
            writeln!(self.0, "ready")?;
            self.0.flush()?;
        }
        Ok(())
    }
}

/// `start`が監視役のcommand lineで渡す値。
#[derive(Debug, PartialEq)]
struct MonitorArgs {
    store: PathBuf,
    kernel: PathBuf,
    image: String,
    timeout: Duration,
    resources: QemuResources,
}

impl MonitorArgs {
    /// 監視役が受け取った引数を読む。数、十進の数値、資源の範囲、0でない期限、
    /// UTF-8のimage名を、記録を作る前にすべて確かめる。
    fn parse(args: &[OsString]) -> io::Result<Self> {
        let [store, kernel, image, timeout, memory, cpus] = args else {
            return Err(invalid("監視引数が不正"));
        };
        let number = |arg: &OsString| -> io::Result<u64> {
            arg.to_str()
                .and_then(|s| s.parse::<u64>().ok())
                .ok_or_else(|| invalid("監視資源値が不正"))
        };
        let timeout = Duration::from_millis(number(timeout)?);
        let resources = QemuResources {
            memory_mib: u32::try_from(number(memory)?).map_err(|_| invalid("memory"))?,
            cpus: u32::try_from(number(cpus)?).map_err(|_| invalid("cpus"))?,
        };
        if !(QemuResources::MIN_MEMORY_MIB..=QemuResources::MAX_MEMORY_MIB)
            .contains(&resources.memory_mib)
            || !(QemuResources::MIN_CPUS..=QemuResources::MAX_CPUS).contains(&resources.cpus)
        {
            return Err(invalid("監視資源値が範囲外"));
        }
        if timeout.is_zero() {
            return Err(invalid("監視期限が不正"));
        }
        let image = image.to_str().ok_or_else(|| invalid("image"))?.to_owned();
        Ok(Self {
            store: store.into(),
            kernel: kernel.into(),
            image,
            timeout,
            resources,
        })
    }
}

/// 監視役へ渡す引数を、隠しsubcommandの後ろに置く順で並べる。順はstore、kernel、
/// image、期限(ms)、memory(MiB)、vCPU数で、[`MonitorArgs::parse`]が同じ順で読む。
fn monitor_args(run: &ResolvedRun) -> [OsString; 6] {
    [
        run.store.clone().into_os_string(),
        run.kernel.clone().into_os_string(),
        run.image.clone().into(),
        run.timeout.as_millis().to_string().into(),
        run.memory_mib.to_string().into(),
        run.cpus.to_string().into(),
    ]
}

fn monitor(args: Vec<OsString>) -> io::Result<()> {
    let args = MonitorArgs::parse(&args)?;
    let bundle = read_bundle(io::stdin())?;
    install_signal_handlers();
    let records = RunRecords::open(&args.store)?;
    let run = records.begin()?;
    let mut handshake = Handshake(io::stdout());
    handshake.record(run.id())?;
    let instances = InstanceDir::open(&args.store).map_err(|e| invalid(&e.to_string()))?;
    // superviseはQEMUの実statusとcleanup後にのみ最終結果を保存する。
    let _outcome = run
        .supervise_with_sink(
            &Runtime::default(),
            RunRequest {
                bundle: &bundle,
                kernel: &args.kernel,
                deadline: args.timeout,
                resources: args.resources,
                input: None,
                interrupts: Some(&CliInterrupts),
                instances: Some(InstanceRegistration {
                    dir: &instances,
                    image: &args.image,
                    program: OsStr::new(QEMU_PROGRAM),
                }),
            },
            &mut handshake,
        )
        .map_err(|e| invalid(&e.to_string()))?;
    Ok(())
}
/// 監視役の標準入力からbundleを読む。上限を1 byte超えた所で読むのをやめ、
/// 上限を超える入力は`validate_bundle`が拒否する。
fn read_bundle(input: impl Read) -> io::Result<Vec<u8>> {
    let mut bundle = Vec::new();
    input.take(MAX_BUNDLE_LEN + 1).read_to_end(&mut bundle)?;
    validate_bundle(&bundle)?;
    Ok(bundle)
}
/// 監視役を起動する前に、MiniBundleとして読めることだけを確かめる。
fn validate_bundle(bundle: &[u8]) -> io::Result<()> {
    parse(bundle).map_err(|e| invalid(&e.to_string()))?;
    Ok(())
}
fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
fn nonblocking(fd: i32) -> io::Result<()> {
    // 所有済みpipeだけを設定し、他processのdescriptorを変更しない。
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags == -1 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[derive(Default)]
struct Control {
    bytes: Vec<u8>,
    consumed: usize,
    record: Option<String>,
    instance: bool,
    ready: bool,
}
impl Control {
    fn push(&mut self, bytes: &[u8], pid: u32) -> io::Result<()> {
        if self.bytes.len().saturating_add(bytes.len()) > CONTROL_LIMIT {
            return Err(invalid("監視制御出力が上限を超えた"));
        }
        self.bytes.extend_from_slice(bytes);
        while let Some(end) = self.bytes[self.consumed..].iter().position(|b| *b == b'\n') {
            let end = self.consumed + end;
            let line = std::str::from_utf8(&self.bytes[self.consumed..end])
                .map_err(|_| invalid("制御出力がUTF-8でない"))?;
            if let Some(id) = line.strip_prefix("record ") {
                if self.record.is_some()
                    || !cli::is_record_id(id)
                    || id.split('-').nth(1).and_then(|s| s.parse::<u32>().ok()) != Some(pid)
                {
                    return Err(invalid("監視IDが不正"));
                }
                self.record = Some(id.to_owned());
            } else if let Some(id) = line.strip_prefix("instance ") {
                if self.record.is_none() || self.instance || !canonical_instance(id) {
                    return Err(invalid("instance通知が不正"));
                }
                self.instance = true;
            } else if line == "ready" {
                if self.record.is_none() || !self.instance || self.ready {
                    return Err(invalid("READY通知が不正"));
                }
                self.ready = true;
            } else {
                return Err(invalid("未知の制御出力"));
            }
            self.consumed = end + 1;
        }
        Ok(())
    }
}
fn canonical_instance(id: &str) -> bool {
    id.strip_prefix("i-")
        .and_then(|s| s.parse::<u32>().ok())
        .is_some_and(|pid| pid > 0 && id == format!("i-{pid}"))
}

pub fn start(args: &ResolvedRun, stdout: &mut dyn Write, stderr: &mut dyn Write) -> i32 {
    // storeの失敗は表示に`minictr: `を含むため、`run`と同じくそのまま書く。
    let bundle = match RealStore.resolve(&args.store, &args.image) {
        Ok(bundle) => bundle,
        Err(error) => {
            let _ = writeln!(stderr, "{error}");
            return RUNTIME_EXIT;
        }
    };
    let result = (|| -> io::Result<()> {
        validate_bundle(&bundle)?;
        install_signal_handlers();
        let deadline = Instant::now()
            .checked_add(args.timeout)
            .ok_or_else(|| invalid("起動期限が不正"))?;
        let mut child = ProcessCommand::new(std::env::current_exe()?)
            .arg(MONITOR)
            .args(monitor_args(args))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()?;
        let mut control = Control::default();
        let startup = (|| -> io::Result<()> {
            let mut input = child
                .stdin
                .take()
                .ok_or_else(|| invalid("監視入力pipeがない"))?;
            let mut output = child
                .stdout
                .take()
                .ok_or_else(|| invalid("監視出力pipeがない"))?;
            nonblocking(input.as_raw_fd())?;
            nonblocking(output.as_raw_fd())?;
            feed_bundle(&mut input, &bundle, deadline)?;
            drop(input);
            await_ready(&mut output, &mut control, child.id(), deadline, || {
                Ok(child.try_wait()?.is_some())
            })?;
            let id = control
                .record
                .as_deref()
                .ok_or_else(|| invalid("監視IDがない"))?;
            writeln!(stdout, "{id}")?;
            stdout.flush()?;
            Ok(())
        })();
        if let Err(error) = startup {
            if let Some(id) = &control.record {
                let _ = writeln!(stderr, "minictr: record={id}");
            }
            if let Err(cleanup) = cancel_monitor(&mut child, CANCEL_BUDGET) {
                let _ = writeln!(
                    stderr,
                    "minictr: 監視役の回収未確認: {cleanup}; record={}",
                    control.record.as_deref().unwrap_or("unknown")
                );
            }
            return Err(error);
        }
        Ok(())
    })();
    match result {
        Ok(()) => 0,
        Err(e) => {
            let _ = writeln!(stderr, "minictr: {e}");
            RUNTIME_EXIT
        }
    }
}
/// 非blockingの監視入力pipeへbundleを書き切る。満杯か割り込みで書けなければ
/// `POLL`だけ待って続きから書き直し、書くたびに期限と中断を確かめる。
fn feed_bundle(input: &mut impl Write, bundle: &[u8], deadline: Instant) -> io::Result<()> {
    let mut offset = 0;
    while offset < bundle.len() {
        check_start(deadline)?;
        match input.write(&bundle[offset..]) {
            Ok(0) => return Err(invalid("監視入力pipeが閉じた")),
            Ok(n) => offset += n,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                std::thread::sleep(POLL)
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
fn await_ready(
    output: &mut impl Read,
    control: &mut Control,
    pid: u32,
    deadline: Instant,
    mut exited_now: impl FnMut() -> io::Result<bool>,
) -> io::Result<()> {
    let mut exited = false;
    loop {
        drain_control(output, control, pid)?;
        if control.ready {
            return Ok(());
        }
        if exited {
            return Err(invalid("READY前に監視役が終了した"));
        }
        if exited_now()? {
            // drainとexit観測の隙間の通知を、終了確認後に再度drainする。
            exited = true;
            continue;
        }
        check_start(deadline)?;
        std::thread::sleep(POLL);
    }
}

fn drain_control(output: &mut impl Read, control: &mut Control, pid: u32) -> io::Result<()> {
    let mut bytes = [0u8; 512];
    loop {
        match output.read(&mut bytes) {
            Ok(0) => return Ok(()),
            Ok(n) => control.push(&bytes[..n], pid)?,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

fn check_start(deadline: Instant) -> io::Result<()> {
    if CliInterrupts.poll().is_some() {
        return Err(invalid("起動待機が中断された"));
    }
    if Instant::now() >= deadline {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "起動待機の期限切れ",
        ));
    }
    Ok(())
}
/// 起動に失敗した監視役のprocess groupがSIGTERMで終わるのを待つ上限。
const CANCEL_BUDGET: Duration = Duration::from_secs(3);

/// READY前に失敗した監視役のprocess group全体へSIGTERMを送り、`budget`まで
/// 監視役の終了を待って回収する。既に終わっていれば何も送らない。
fn cancel_monitor(child: &mut Child, budget: Duration) -> io::Result<()> {
    if child.try_wait()?.is_some() {
        return Ok(());
    }
    // 未回収の直接childだけをsignal対象にするため、PID再利用を経由しない。
    if unsafe { libc::kill(-(child.id() as i32), libc::SIGTERM) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let deadline = Instant::now() + budget;
    loop {
        if child.try_wait()?.is_some() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "既存ps/stopで回収する必要がある",
            ));
        }
        std::thread::sleep(POLL);
    }
}

pub fn status(
    args: &ResolvedStop,
    wait: bool,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let result = (|| -> io::Result<i32> {
        if args.id.starts_with("i-") {
            let _ = InstanceDir::open(&args.store)
                .and_then(|dir| dir.lookup(&args.id))
                .map_err(|e| invalid(&e.to_string()))?;
            writeln!(stdout, "unknown\t-\t{}", args.id)?;
            return Ok(RUNTIME_EXIT);
        }
        install_signal_handlers();
        let deadline = Instant::now()
            .checked_add(args.timeout)
            .ok_or_else(|| invalid("観測期限が不正"))?;
        let records = RunRecords::open(&args.store)?;
        loop {
            let observation = records.observe(&args.id)?;
            let instance = records
                .active_instance(&args.id)?
                .unwrap_or_else(|| "-".into());
            let (state, code) = columns(&observation);
            let exit = status_code(&observation, wait);
            if !wait || state != "running" {
                if let RecordedObservation::Finished(RecordedExit::Guest {
                    process_exits, ..
                }) = &observation
                {
                    write_process_exits(stderr, process_exits);
                }
                writeln!(stdout, "{state}\t{code}\t{instance}")?;
                return Ok(exit);
            }
            if Instant::now() >= deadline || CliInterrupts.poll().is_some() {
                writeln!(stdout, "running\t-\t{instance}")?;
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "結果待機を中断した。実行は継続する",
                ));
            }
            std::thread::sleep(POLL);
        }
    })();
    match result {
        Ok(code) => code,
        Err(e) => {
            let _ = writeln!(stderr, "minictr: {e}");
            RUNTIME_EXIT
        }
    }
}

/// `status`の終了code。通常queryはrunningとexitedを0にし、`--wait`はexitedの
/// guest codeを返す。0〜255で表せないguest code、failed、unknownは125である。
/// 表せないguest codeでもCODE列（`columns`）は保存した値のまま出す。
fn status_code(observation: &RecordedObservation, wait: bool) -> i32 {
    match observation {
        RecordedObservation::Running => 0,
        RecordedObservation::Finished(RecordedExit::Guest { code, .. }) if wait => {
            i32::try_from(*code)
                .ok()
                .filter(|c| *c <= 255)
                .unwrap_or(RUNTIME_EXIT)
        }
        RecordedObservation::Finished(RecordedExit::Guest { .. }) => 0,
        RecordedObservation::Unknown
        | RecordedObservation::Finished(RecordedExit::HostFailure { .. }) => RUNTIME_EXIT,
    }
}

/// v2の記録が保存したPID別の結果を、foreground実行と同じ診断行でPID順に書く。
///
/// v1の記録はPID別の結果を持たないため何も書かない。診断は補助情報であり、
/// stderrへ書けなくても`status`の結果と終了codeは変えない。
fn write_process_exits(stderr: &mut dyn Write, process_exits: &[(u32, u32)]) {
    for (pid, code) in process_exits {
        if writeln!(stderr, "minictr: process pid={pid} code={code}").is_err() {
            return;
        }
    }
    let _ = stderr.flush();
}

/// 記録の`STATE`列と`CODE`列。`status`と`record list`が同じ判定を使う。
fn columns(observation: &RecordedObservation) -> (&'static str, String) {
    match observation {
        RecordedObservation::Running => ("running", "-".into()),
        RecordedObservation::Unknown => ("unknown", "-".into()),
        RecordedObservation::Finished(RecordedExit::Guest { code, .. }) => {
            ("exited", code.to_string())
        }
        RecordedObservation::Finished(RecordedExit::HostFailure { .. }) => {
            ("failed", RUNTIME_EXIT.to_string())
        }
    }
}

/// storeの監視記録を`RECORD STATE CODE INSTANCE IMAGE AGE`の表で一覧する。
///
/// STATE・CODE・INSTANCEの判定は`status`と同じである。IMAGEとAGEは記録が
/// QEMUを登録したときに保存したstateから作り、確定した記録でも出す。
/// 登録の無い記録ではどちらも`-`になる。読めない記録は`corrupt`、削除が途中で
/// 止まった記録は`removing`として出して一覧を続け、一覧の途中で削除された
/// 記録は出さない。表を組み立て終えてから書くため、`results/`を読めないとき
/// に表が途中まで出ることはない。
pub fn record_list(
    args: &cli::ResolvedRecordList,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let table = (|| -> io::Result<String> {
        let records = RunRecords::open(&args.store)?;
        let now = unix_now();
        let mut table = String::from("RECORD\tSTATE\tCODE\tINSTANCE\tIMAGE\tAGE\n");
        for entry in records.list()? {
            let row = match &entry {
                RecordEntry::Record(id) => {
                    let observed = records.observe(id).and_then(|observation| {
                        Ok((
                            observation,
                            records.active_instance(id)?,
                            records.linked_instance(id)?,
                        ))
                    });
                    match observed {
                        Ok((observation, instance, linked)) => {
                            let (state, code) = columns(&observation);
                            let instance = instance.unwrap_or_else(|| "-".into());
                            let (image, age) = linked.map_or_else(
                                || ("-".into(), "-".into()),
                                |linked| {
                                    let age = format_age(now.saturating_sub(linked.started));
                                    (linked.image, age)
                                },
                            );
                            format!("{id}\t{state}\t{code}\t{instance}\t{image}\t{age}")
                        }
                        Err(_) if !records.contains(id) => continue,
                        Err(_) => format!("{id}\tcorrupt\t-\t-\t-\t-"),
                    }
                }
                RecordEntry::Removing(id) => format!("{id}\tremoving\t-\t-\t-\t-"),
            };
            table.push_str(&row);
            table.push('\n');
        }
        Ok(table)
    })();
    let written = table.and_then(|table| {
        stdout.write_all(table.as_bytes())?;
        stdout.flush()
    });
    match written {
        Ok(()) => 0,
        Err(e) => {
            let _ = writeln!(stderr, "minictr: {e}");
            RUNTIME_EXIT
        }
    }
}

/// 監視記録を削除し、標準出力へ`<記録ID> removed`を一行出す。
///
/// 実行中の記録、QEMUへの停止用リンクが有効な記録、壊れた記録は消さずに
/// 125で終わる。削除が途中で止まった記録は、同じIDの指定で削除を終える。
pub fn record_remove(
    args: &cli::ResolvedRecordRemove,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let removed = (|| -> io::Result<()> {
        let records = RunRecords::open(&args.store)?;
        match records.remove(&args.id)? {
            Removal::Removed => {
                writeln!(stdout, "{} removed", args.id)?;
                stdout.flush()
            }
            Removal::Running => Err(io::Error::other(format!(
                "記録{}は実行中のため削除しない（`status --wait`で終了を待つか、instanceを`stop`で止める）",
                args.id
            ))),
            Removal::LiveInstance(instance) => Err(io::Error::other(format!(
                "記録{}は動作中のinstance {instance}を指すため削除しない（先に`stop`で回収する）",
                args.id
            ))),
        }
    })();
    match removed {
        Ok(()) => 0,
        Err(e) => {
            let _ = writeln!(stderr, "minictr: {e}");
            RUNTIME_EXIT
        }
    }
}

/// `record remove`が今消す監視記録をまとめて扱う。既定と`--dry-run`は候補の
/// 記録IDを一行ずつ出すだけで何も変えず、`--force`は候補を消して
/// `<記録ID> removed`を一行ずつ出す。
///
/// 候補は確定済みの記録、監視役を失った記録、削除が途中で止まった記録である。
/// 実行中の記録とQEMUへの停止用リンクが有効な記録は候補にせず、何も出さない。
/// 各記録は`record remove`と同じ検査で一度だけ判定する。`--force`は候補表示を
/// 使い回さず、各記録を`remove`でその時点の状態から判定してそのまま消す。
/// 一覧の後に別の削除で消えた記録は飛ばす。壊れた記録と削除に失敗した記録は
/// 標準エラー出力へ理由を出して残りを続け、最後に125で終わる。
pub fn record_prune(
    args: &cli::ResolvedRecordPrune,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let listed = RunRecords::open(&args.store).and_then(|records| {
        let entries = records.list()?;
        Ok((records, entries))
    });
    let (records, entries) = match listed {
        Ok(listed) => listed,
        Err(e) => {
            let _ = writeln!(stderr, "minictr: {e}");
            return RUNTIME_EXIT;
        }
    };
    // 同じIDの記録と削除途中のdirectoryが並んでも、判定は一度にする。
    let mut ids: Vec<&str> = entries.iter().map(RecordEntry::id).collect();
    ids.dedup();
    let mut failed = false;
    for id in ids {
        let verdict = if args.force {
            records.remove(id)
        } else {
            records.check_remove(id)
        };
        let line = match verdict {
            Ok(Removal::Removed) if args.force => format!("{id} removed"),
            Ok(Removal::Removed) => id.to_owned(),
            Ok(Removal::Running | Removal::LiveInstance(_)) => continue,
            Err(_) if !records.remains(id) => continue,
            Err(e) => {
                let _ = writeln!(stderr, "minictr: 記録{id}を削除できない: {e}");
                failed = true;
                continue;
            }
        };
        if let Err(e) = writeln!(stdout, "{line}") {
            let _ = writeln!(stderr, "minictr: {e}");
            return RUNTIME_EXIT;
        }
    }
    if let Err(e) = stdout.flush() {
        let _ = writeln!(stderr, "minictr: {e}");
        return RUNTIME_EXIT;
    }
    if failed { RUNTIME_EXIT } else { 0 }
}

/// 監視記録の共有stdout/stderr logを、hostのstdoutとstderrへそれぞれ出す。
///
/// 記録の検証は`status`と同じ`observe`が行い、確定済みの記録では保存長と
/// logの長さの一致も確かめる。未確定の記録はその時点までに保存したbyteを
/// 出すだけで、実行の成否は表さない（状態は`status`が答える）。
/// 二つのlogを読み切ってから書くため、読取失敗で出力が途中まで出ることはない。
/// `--tail N`では、二つのlogのそれぞれで末尾N行だけを出す（`tail_start`）。
///
/// `--follow`では`follow`が、監視役が書き込み得る間は増えた分を出し続ける。
pub fn logs(args: &cli::ResolvedLogs, stdout: &mut dyn Write, stderr: &mut dyn Write) -> i32 {
    if args.follow {
        install_signal_handlers();
        let followed = RunRecords::open(&args.store).and_then(|records| {
            follow(
                &records,
                &args.id,
                args.tail,
                &CliInterrupts,
                FOLLOW_POLL,
                stdout,
                stderr,
            )
        });
        return match followed {
            Ok(()) => 0,
            Err(e) => {
                let _ = writeln!(stderr, "minictr: {e}");
                RUNTIME_EXIT
            }
        };
    }
    let saved = (|| -> io::Result<(Vec<u8>, Vec<u8>)> {
        let records = RunRecords::open(&args.store)?;
        records.observe(&args.id)?;
        Ok((
            records.read_log(&args.id, RecordStream::Stdout)?,
            records.read_log(&args.id, RecordStream::Stderr)?,
        ))
    })();
    let written = saved.and_then(|(out, err)| {
        stdout.write_all(tail_of(&out, args.tail))?;
        stdout.flush()?;
        stderr.write_all(tail_of(&err, args.tail))?;
        stderr.flush()
    });
    match written {
        Ok(()) => 0,
        Err(e) => {
            let _ = writeln!(stderr, "minictr: {e}");
            RUNTIME_EXIT
        }
    }
}

/// 記録のlogを、監視役が書き込み得る間は増えた分ずつ出し続ける。
///
/// 各周回は、監視役が書き込み得るかを先に判定してから二つのlogを読む。
/// 書き込み得ないと判定した後に読んだlogには監視役が書いたbyteが全て入って
/// いるので、その周回を出し終えたら終わる。確定済みの記録では`observe`が
/// 保存長とlogの長さの一致を確かめるため、出したbyteの合計は`logs`と同じに
/// なる。実行を止めるのは`stop`の役目であり、signalで中断しても実行は続く。
/// 途中で読めなくなった場合、それまでに出したbyteはそのまま残る。
///
/// `tail`があれば、追従を始める時点の保存分は末尾`tail`行だけを出し、
/// その後に増えた分は全て出す。logは短くならないため、始める位置はその後の
/// 周回でも有効である。
fn follow(
    records: &RunRecords,
    id: &str,
    tail: Option<usize>,
    interrupts: &dyn InterruptSource,
    poll: Duration,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> io::Result<()> {
    let (mut out, mut err) = match tail {
        None => (0, 0),
        Some(lines) => {
            records.observe(id)?;
            let start = |stream| {
                records
                    .read_log(id, stream)
                    .map(|bytes| tail_start(&bytes, lines))
            };
            (start(RecordStream::Stdout)?, start(RecordStream::Stderr)?)
        }
    };
    loop {
        let writing = records.may_write(id)?;
        records.observe(id)?;
        out += copy_new(records, id, RecordStream::Stdout, out, stdout)?;
        err += copy_new(records, id, RecordStream::Stderr, err, stderr)?;
        if !writing {
            return Ok(());
        }
        if interrupts.poll().is_some() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "logの追従を中断した。実行は継続する",
            ));
        }
        std::thread::sleep(poll);
    }
}

/// `lines`の指定があれば`bytes`の末尾`lines`行を、なければ全体を返す。
fn tail_of(bytes: &[u8], lines: Option<usize>) -> &[u8] {
    lines.map_or(bytes, |lines| &bytes[tail_start(bytes, lines)..])
}

/// `bytes`の末尾`lines`行が始まるoffsetを返す。行は`\n`で終わり、改行で
/// 終わらない最後の行も1行と数える。`lines`が行数以上なら0を返す。
fn tail_start(bytes: &[u8], lines: usize) -> usize {
    if lines == 0 {
        return bytes.len();
    }
    // 最後の改行は最後の行の終わりなので、行の区切りとしては数えない。
    let body = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    body.iter()
        .enumerate()
        .rev()
        .filter(|&(_, &byte)| byte == b'\n')
        .nth(lines - 1)
        .map_or(0, |(index, _)| index + 1)
}

/// logの`offset` byte目以降に増えた分を書き、書いたbyte数を返す。
fn copy_new(
    records: &RunRecords,
    id: &str,
    stream: RecordStream,
    offset: usize,
    sink: &mut dyn Write,
) -> io::Result<usize> {
    let bytes = records.read_log_from(id, stream, offset)?;
    if !bytes.is_empty() {
        sink.write_all(&bytes)?;
        sink.flush()?;
    }
    Ok(bytes.len())
}

/// 記録IDの`stop`がQEMUを止めた後、監視役が結果を確定させるまで待つ上限。
/// 監視役に残る仕事はQEMUの回収と結果の保存だけなので、この期限に届くのは
/// 異常である。
const SETTLE_BUDGET: Duration = Duration::from_secs(5);

/// 記録IDの`stop`。記録が起動したQEMUを従来の`stop`と同じ照合と手順で
/// 止めて回収し、監視役が結果を確定させてから記録IDを出す。終了直後の
/// `status`は待たずに確定結果を返す。保存結果とlogは消さない。
///
/// 止めるのは、記録が起動時に保存したstateと同じ登録だけである。監視役を
/// 失った記録のQEMUも止め、既に終わったQEMUが残したstateは回収する。
/// 登録が無い記録（確定済みの記録、旧記録、PIDの再利用で別runの登録へ
/// 置き換わった記録）には何もせず125で終わる。
pub fn stop(args: &ResolvedStop, stdout: &mut dyn Write, stderr: &mut dyn Write) -> i32 {
    let stopped = RunRecords::open(&args.store).and_then(|records| {
        let stopped = stop_record(&records, &args.store, &args.id, args.timeout)?;
        settle(&records, &args.id, SETTLE_BUDGET, POLL)?;
        Ok(stopped)
    });
    match stopped {
        Ok((instance, outcome)) => {
            if outcome == StopOutcome::AlreadyGone {
                let _ = writeln!(
                    stderr,
                    "minictr: instance {instance} was already gone; collected its state"
                );
            }
            let _ = writeln!(stdout, "{}", args.id);
            0
        }
        Err(e) => {
            let _ = writeln!(stderr, "minictr: {e}");
            RUNTIME_EXIT
        }
    }
}

/// 記録が登録したQEMUを止め、instance idと停止の結果を返す。
fn stop_record(
    records: &RunRecords,
    store: &Path,
    id: &str,
    grace: Duration,
) -> io::Result<(String, StopOutcome)> {
    let Some((instance, state)) = records.registered_instance(id)? else {
        let (state, _) = columns(&records.observe(id)?);
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("記録{id}には止めるQEMUの登録がない（{state}）"),
        ));
    };
    let report = InstanceDir::open(store)
        .map_err(|e| io::Error::other(e.to_string()))?
        .stop_registered(&instance, &state, grace)
        .map_err(|e| io::Error::other(e.to_string()))?;
    Ok((instance, report.outcome))
}

/// 監視役が記録へ書き込み得なくなるまで待つ。監視役を失った記録はすぐ返る。
fn settle(records: &RunRecords, id: &str, budget: Duration, poll: Duration) -> io::Result<()> {
    let deadline = Instant::now() + budget;
    while records.may_write(id)? {
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "QEMUは止めたが、監視役が結果を確定させない",
            ));
        }
        std::thread::sleep(poll);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use minicontainer_runtime::RecordedRun;
    use std::{
        cell::RefCell, collections::VecDeque, io::BufRead, os::unix::ffi::OsStringExt, rc::Rc,
    };

    /// `record list`のheader行。
    const LIST_HEADER: &str = "RECORD\tSTATE\tCODE\tINSTANCE\tIMAGE\tAGE\n";

    /// `logs`と`record`の検査用store。dropで丸ごと消す。
    struct LogStore(PathBuf);
    impl LogStore {
        fn new(name: &str) -> Self {
            let root =
                std::env::temp_dir().join(format!("minictr-logs-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            Self(root)
        }
        fn args(&self, id: &str) -> cli::ResolvedLogs {
            cli::ResolvedLogs {
                id: id.into(),
                follow: false,
                tail: None,
                store: self.0.clone(),
            }
        }
        /// `record list`の表を出し、終了codeと標準出力を返す。
        fn list(&self) -> (i32, String) {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = record_list(
                &cli::ResolvedRecordList {
                    store: self.0.clone(),
                },
                &mut out,
                &mut err,
            );
            (code, String::from_utf8(out).unwrap())
        }
        /// `record remove`を実行し、終了code、標準出力、標準エラー出力を返す。
        fn remove(&self, id: &str) -> (i32, Vec<u8>, Vec<u8>) {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = record_remove(
                &cli::ResolvedRecordRemove {
                    id: id.into(),
                    store: self.0.clone(),
                },
                &mut out,
                &mut err,
            );
            (code, out, err)
        }
        /// `record prune`を実行し、終了code、標準出力、標準エラー出力を返す。
        fn prune(&self, force: bool) -> (i32, String, String) {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = record_prune(
                &cli::ResolvedRecordPrune {
                    force,
                    store: self.0.clone(),
                },
                &mut out,
                &mut err,
            );
            (
                code,
                String::from_utf8(out).unwrap(),
                String::from_utf8(err).unwrap(),
            )
        }
        /// 記録IDへ`status`を実行し、終了code、標準出力、標準エラー出力を返す。
        fn status(&self, id: &str, wait: bool, timeout: Duration) -> (i32, String, String) {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = status(
                &ResolvedStop {
                    id: id.into(),
                    store: self.0.clone(),
                    timeout,
                },
                wait,
                &mut out,
                &mut err,
            );
            (
                code,
                String::from_utf8(out).unwrap(),
                String::from_utf8(err).unwrap(),
            )
        }
    }
    impl Drop for LogStore {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn logs_split_saved_output_back_onto_stdout_and_stderr() {
        let store = LogStore::new("saved");
        let mut run = RunRecords::open(&store.0).unwrap().begin().unwrap();
        run.push(&SessionEvent::Stdout(b"hello\n".to_vec()))
            .unwrap();
        run.push(&SessionEvent::Stderr(b"warn\n".to_vec())).unwrap();
        run.push(&SessionEvent::Stdout(b"bye\n".to_vec())).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());

        // 監視役が生きている未確定の記録でも、保存済みのbyteをそのまま出す。
        assert_eq!(logs(&store.args(run.id()), &mut out, &mut err), 0);
        assert_eq!(out, b"hello\nbye\n");
        assert_eq!(err, b"warn\n");
    }

    #[test]
    fn tail_keeps_the_last_lines_of_a_log() {
        let cases: [(&[u8], usize, &[u8]); 11] = [
            (b"a\nb\nc\n", 1, b"c\n"),
            (b"a\nb\nc\n", 2, b"b\nc\n"),
            (b"a\nb\nc\n", 3, b"a\nb\nc\n"),
            (b"a\nb\nc\n", 9, b"a\nb\nc\n"),
            (b"a\nb\nc\n", 0, b""),
            // 改行で終わらない最後の行も1行と数える。
            (b"a\nb", 1, b"b"),
            (b"a\nb", 2, b"a\nb"),
            // 空の行も1行である。
            (b"a\n\n\n", 2, b"\n\n"),
            (b"\n", 1, b"\n"),
            (b"", 3, b""),
            // `\r`は行の一部として残る。
            (b"a\r\nb\r\n", 1, b"b\r\n"),
        ];
        for (bytes, lines, expected) in cases {
            assert_eq!(tail_of(bytes, Some(lines)), expected, "{bytes:?} {lines}");
        }
        assert_eq!(tail_of(b"a\nb\n", None), b"a\nb\n");
    }

    #[test]
    fn logs_tail_prints_the_last_lines_of_each_stream() {
        let store = LogStore::new("tail");
        let mut run = RunRecords::open(&store.0).unwrap().begin().unwrap();
        run.push(&SessionEvent::Stdout(b"one\ntwo\n".to_vec()))
            .unwrap();
        run.push(&SessionEvent::Stderr(b"warn\nlast".to_vec()))
            .unwrap();
        run.push(&SessionEvent::Stdout(b"three\n".to_vec()))
            .unwrap();
        let cases: [(usize, &[u8], &[u8]); 3] = [
            (1, b"three\n", b"last"),
            (2, b"two\nthree\n", b"warn\nlast"),
            (0, b"", b""),
        ];
        for (tail, stdout, stderr) in cases {
            let mut args = store.args(run.id());
            args.tail = Some(tail);
            let (mut out, mut err) = (Vec::new(), Vec::new());

            // 行はstreamごとに数え、二つのlogのそれぞれから末尾を出す。
            assert_eq!(logs(&args, &mut out, &mut err), 0, "{tail}");
            assert_eq!(out, stdout, "{tail}");
            assert_eq!(err, stderr, "{tail}");
        }
    }

    #[test]
    fn logs_fail_without_output_when_the_record_cannot_be_read() {
        let store = LogStore::new("missing");
        RunRecords::open(&store.0).unwrap();
        for follow in [false, true] {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let mut args = store.args("r-1-2-3");
            args.follow = follow;
            args.tail = Some(1);

            assert_eq!(logs(&args, &mut out, &mut err), RUNTIME_EXIT);
            assert!(out.is_empty());
            assert!(err.starts_with(b"minictr: "), "{err:?}");
        }
    }

    /// `follow`が書いた内容を周回の途中でも覗ける出力先。
    #[derive(Clone, Default)]
    struct Shared(Rc<RefCell<Vec<u8>>>);
    impl Write for Shared {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// `follow`が周回の終わりに問い合わせる中断源。問い合わせの度にそれまでの
    /// 出力を控え、記録へ書き足し、二度目には書き足してから監視役の記録handle
    /// を手放す。`interrupt`なら最初の問い合わせで中断を返す。
    struct Script {
        run: RefCell<Option<RecordedRun>>,
        stdout: Shared,
        stderr: Shared,
        seen: RefCell<Vec<(Vec<u8>, Vec<u8>)>>,
        interrupt: bool,
    }
    impl Script {
        fn new(run: RecordedRun, interrupt: bool) -> Self {
            Self {
                run: RefCell::new(Some(run)),
                stdout: Shared::default(),
                stderr: Shared::default(),
                seen: RefCell::new(Vec::new()),
                interrupt,
            }
        }
        fn follow(&self, records: &RunRecords, id: &str, tail: Option<usize>) -> io::Result<()> {
            let (mut out, mut err) = (self.stdout.clone(), self.stderr.clone());
            follow(records, id, tail, self, Duration::ZERO, &mut out, &mut err)
        }
    }
    impl InterruptSource for Script {
        fn poll(&self) -> Option<SignalObservation> {
            let seen = (
                self.stdout.0.borrow().clone(),
                self.stderr.0.borrow().clone(),
            );
            self.seen.borrow_mut().push(seen);
            if self.interrupt {
                return Some(SignalObservation {
                    first: HostSignal::Interrupt,
                    count: 1,
                });
            }
            let mut slot = self.run.borrow_mut();
            let run = slot
                .as_mut()
                .expect("follow continued after the supervisor stopped");
            if self.seen.borrow().len() == 1 {
                run.push(&SessionEvent::Stdout(b"bye\n".to_vec())).unwrap();
                run.push(&SessionEvent::Stderr(b"done\n".to_vec())).unwrap();
            } else {
                // 監視役が止まる直前に書いたbyteも取りこぼさない。
                run.push(&SessionEvent::Stdout(b"tail\n".to_vec())).unwrap();
                *slot = None;
            }
            None
        }
    }

    #[test]
    fn logs_follow_prints_new_output_until_the_supervisor_stops_writing() {
        let store = LogStore::new("follow");
        let records = RunRecords::open(&store.0).unwrap();
        let mut run = records.begin().unwrap();
        let id = run.id().to_owned();
        run.push(&SessionEvent::Stdout(b"hello\n".to_vec()))
            .unwrap();
        run.push(&SessionEvent::Stderr(b"warn\n".to_vec())).unwrap();
        let script = Script::new(run, false);

        // 周回ごとに増えた分だけを出し、監視役が止まった後の周回で読み切って終わる。
        script.follow(&records, &id, None).unwrap();
        assert_eq!(
            *script.seen.borrow(),
            [
                (b"hello\n".to_vec(), b"warn\n".to_vec()),
                (b"hello\nbye\n".to_vec(), b"warn\ndone\n".to_vec()),
            ]
        );
        assert_eq!(*script.stdout.0.borrow(), b"hello\nbye\ntail\n");
        assert_eq!(*script.stderr.0.borrow(), b"warn\ndone\n");

        // もう書き込まれない記録では、`logs`と同じ内容を出してすぐ終わる。
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut args = store.args(&id);
        args.follow = true;
        assert_eq!(logs(&args, &mut out, &mut err), 0);
        assert_eq!(out, b"hello\nbye\ntail\n");
        assert_eq!(err, b"warn\ndone\n");
    }

    #[test]
    fn logs_follow_with_tail_starts_from_the_last_saved_lines() {
        let cases: [(usize, &[u8], &[u8]); 2] = [
            (1, b"hello\nbye\ntail\n", b"warn\ndone\n"),
            (0, b"bye\ntail\n", b"done\n"),
        ];
        for (tail, stdout, stderr) in cases {
            let store = LogStore::new(&format!("follow-tail-{tail}"));
            let records = RunRecords::open(&store.0).unwrap();
            let mut run = records.begin().unwrap();
            let id = run.id().to_owned();
            run.push(&SessionEvent::Stdout(b"old\nhello\n".to_vec()))
                .unwrap();
            run.push(&SessionEvent::Stderr(b"warn\n".to_vec())).unwrap();
            let script = Script::new(run, false);

            // 始める時点の保存分は末尾だけを出し、その後に増えた分は全て出す。
            script.follow(&records, &id, Some(tail)).unwrap();
            assert_eq!(*script.stdout.0.borrow(), stdout, "{tail}");
            assert_eq!(*script.stderr.0.borrow(), stderr, "{tail}");
        }

        // もう書き込まれない記録では、`--tail`だけの`logs`と同じ内容を出してすぐ終わる。
        let store = LogStore::new("follow-tail-settled");
        let mut run = RunRecords::open(&store.0).unwrap().begin().unwrap();
        run.push(&SessionEvent::Stdout(b"a\nb\nc\n".to_vec()))
            .unwrap();
        let id = run.id().to_owned();
        drop(run);
        let mut args = store.args(&id);
        args.follow = true;
        args.tail = Some(2);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(logs(&args, &mut out, &mut err), 0);
        assert_eq!(out, b"b\nc\n");
        assert!(err.is_empty());
    }

    #[test]
    fn logs_follow_stops_on_a_signal_and_leaves_the_run_alone() {
        let store = LogStore::new("follow-signal");
        let records = RunRecords::open(&store.0).unwrap();
        let mut run = records.begin().unwrap();
        let id = run.id().to_owned();
        run.push(&SessionEvent::Stdout(b"hello\n".to_vec()))
            .unwrap();
        let script = Script::new(run, true);

        let error = script.follow(&records, &id, None).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        // 中断までに出したbyteは残り、実行は続いている。
        assert_eq!(*script.stdout.0.borrow(), b"hello\n");
        assert!(script.stderr.0.borrow().is_empty());
        assert_eq!(records.observe(&id).unwrap(), RecordedObservation::Running);
    }

    #[test]
    fn stop_by_record_collects_its_qemu_and_returns_after_the_supervisor_settles() {
        let store = LogStore::new("stop");
        let records = RunRecords::open(&store.0).unwrap();
        let mut run = records.begin().unwrap();
        let id = run.id().to_owned();
        let stop_record = |id: &str| {
            let args = ResolvedStop {
                id: id.into(),
                store: store.0.clone(),
                timeout: Duration::from_millis(100),
            };
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = stop(&args, &mut out, &mut err);
            (code, out, String::from_utf8(err).unwrap())
        };

        // QEMUを登録する前の記録には止めるものがない。
        let (code, out, err) = stop_record(&id);
        assert_eq!((code, out.as_slice()), (RUNTIME_EXIT, &b""[..]));
        assert!(err.contains("（running）"), "{err}");

        // 既に終わったQEMUの登録を残したまま、監視役が結果を確定させる前に
        // 止める。実在しないpidなので、processには触れずに残骸だけを回収する。
        let payload = std::env::temp_dir().join(format!(
            "minicontainer-run-stop-record-{}",
            std::process::id()
        ));
        std::fs::create_dir(&payload).unwrap();
        let instance = "i-4294967294";
        let state_file = InstanceDir::open(&store.0)
            .map(|_| store.0.join("run").join(format!("{instance}.state")))
            .unwrap();
        std::fs::write(
            &state_file,
            format!(
                "minicontainer-state-v1\npid=4294967294\ntoken=1\ncomm=dead\nimage=gone\nstarted=0\npayload={}\n",
                payload.display()
            ),
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&state_file, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let state = minicontainer_runtime::InstanceState {
            pid: 4_294_967_294,
            token: 1,
            comm: "dead".into(),
            image: "gone".into(),
            started: 0,
            payload: payload.clone(),
        };
        run.registered(instance, &state).unwrap();

        // 監視役は少し後に書き込みをやめる。`stop`はそれまで戻らない。
        let supervisor = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(run);
        });
        let started = Instant::now();
        let (code, out, err) = stop_record(&id);
        assert!(started.elapsed() >= Duration::from_millis(300));
        supervisor.join().unwrap();
        assert_eq!((code, out), (0, format!("{id}\n").into_bytes()));
        assert_eq!(
            err,
            format!("minictr: instance {instance} was already gone; collected its state\n")
        );
        assert!(!payload.exists());
        assert!(!state_file.exists());
        assert_eq!(records.observe(&id).unwrap(), RecordedObservation::Unknown);

        // 二度目は止める登録が無い。無い記録は読取失敗として扱う。
        let (code, out, err) = stop_record(&id);
        assert_eq!((code, out.as_slice()), (RUNTIME_EXIT, &b""[..]));
        assert!(err.contains("（unknown）"), "{err}");
        let (code, out, err) = stop_record("r-1-2-3");
        assert_eq!((code, out.as_slice()), (RUNTIME_EXIT, &b""[..]));
        assert!(err.starts_with("minictr: "), "{err}");
    }

    // Production break caught: `status` hiding which task failed in a v2
    // record, or printing results for v1 records that have none.
    #[test]
    fn process_exits_are_written_in_pid_order_like_a_foreground_run() {
        let mut err = Vec::new();
        write_process_exits(&mut err, &[(0, 70), (1, 0), (5, 42)]);
        assert_eq!(
            String::from_utf8(err).unwrap(),
            "minictr: process pid=0 code=70\nminictr: process pid=1 code=0\nminictr: process pid=5 code=42\n"
        );

        let mut err = Vec::new();
        write_process_exits(&mut err, &[]);
        assert!(err.is_empty());
    }

    // Catches a write failure on stderr panicking `status` instead of
    // leaving its result line and exit code alone.
    #[test]
    fn process_exits_ignore_a_failing_stderr() {
        struct Closed;
        impl Write for Closed {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::from(io::ErrorKind::BrokenPipe))
            }
            fn flush(&mut self) -> io::Result<()> {
                Err(io::Error::from(io::ErrorKind::BrokenPipe))
            }
        }
        write_process_exits(&mut Closed, &[(0, 1), (1, 2)]);
    }

    #[test]
    fn record_list_shows_status_columns_and_marks_unreadable_records() {
        let store = LogStore::new("list");
        let records = RunRecords::open(&store.0).unwrap();
        assert_eq!(store.list(), (0, LIST_HEADER.into()));

        let running = records.begin().unwrap();
        let abandoned = records.begin().unwrap().id().to_owned();
        let broken = records.begin().unwrap().id().to_owned();
        // QEMUを登録した記録は、監視役を失った後も登録時のimageと経過時間を
        // 出す。実在しないpidのstateなので停止用リンクは無く、INSTANCEは`-`。
        InstanceDir::open(&store.0).unwrap();
        let mut run = records.begin().unwrap();
        let state = minicontainer_runtime::InstanceState {
            pid: 4_294_967_294,
            token: 1,
            comm: "dead".into(),
            image: "hello".into(),
            started: unix_now() - 300,
            payload: std::env::temp_dir().join("minicontainer-run-list"),
        };
        run.registered("i-4294967294", &state).unwrap();
        let linked = run.id().to_owned();
        drop(run);
        let broken_link = records.begin().unwrap().id().to_owned();
        let results = store.0.join("results");
        std::fs::write(results.join(&broken).join("snapshot"), b"broken").unwrap();
        // 権限の検査を通り、中身の解析で失敗するリンクにする。
        let link = results.join(&broken_link).join("instance");
        std::fs::write(&link, b"minicontainer-instance-link-v1\nbroken\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&link, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        std::fs::create_dir(results.join("notes")).unwrap();
        std::fs::create_dir(results.join(".removing-r-1-2-3")).unwrap();
        let mut rows = [
            format!("{}\trunning\t-\t-\t-\t-", running.id()),
            format!("{abandoned}\tunknown\t-\t-\t-\t-"),
            format!("{linked}\tunknown\t-\t-\thello\t5m"),
            format!("{broken}\tcorrupt\t-\t-\t-\t-"),
            format!("{broken_link}\tcorrupt\t-\t-\t-\t-"),
            "r-1-2-3\tremoving\t-\t-\t-\t-".to_owned(),
        ];
        rows.sort();
        let (code, table) = store.list();
        assert_eq!(code, 0);
        assert_eq!(table, format!("{LIST_HEADER}{}\n", rows.join("\n")));
    }

    #[test]
    fn record_remove_keeps_running_records_and_removes_settled_ones() {
        let store = LogStore::new("remove");
        let records = RunRecords::open(&store.0).unwrap();
        let run = records.begin().unwrap();
        let id = run.id().to_owned();

        let (code, out, err) = store.remove(&id);
        assert_eq!(code, RUNTIME_EXIT);
        assert!(out.is_empty());
        assert!(err.starts_with(b"minictr: "), "{err:?}");
        assert!(store.0.join("results").join(&id).is_dir());

        // handleを放棄した記録は監視役が書き込まないので消せる。
        drop(run);
        let (code, out, err) = store.remove(&id);
        assert_eq!((code, out), (0, format!("{id} removed\n").into_bytes()));
        assert!(err.is_empty());
        assert_eq!(store.list(), (0, LIST_HEADER.into()));

        // 既に無い記録の削除は読取失敗として扱う。
        let (code, out, _) = store.remove(&id);
        assert_eq!(code, RUNTIME_EXIT);
        assert!(out.is_empty());
    }

    #[test]
    fn record_prune_lists_then_removes_what_record_remove_would() {
        let store = LogStore::new("prune");
        let records = RunRecords::open(&store.0).unwrap();
        assert_eq!(store.prune(false), (0, String::new(), String::new()));
        assert_eq!(store.prune(true), (0, String::new(), String::new()));

        let running = records.begin().unwrap();
        // handleを放棄した記録と、削除が途中で止まった記録は候補になる。
        let abandoned = records.begin().unwrap().id().to_owned();
        let interrupted = records.begin().unwrap().id().to_owned();
        let results = store.0.join("results");
        std::fs::rename(
            results.join(&interrupted),
            results.join(format!(".removing-{interrupted}")),
        )
        .unwrap();
        let broken = records.begin().unwrap().id().to_owned();
        std::fs::write(results.join(&broken).join("snapshot"), b"broken").unwrap();
        let mut candidates = [abandoned, interrupted];
        candidates.sort();

        // 既定は候補を出すだけで消さない。壊れた記録は理由を出して125にする。
        let (code, out, err) = store.prune(false);
        assert_eq!(code, RUNTIME_EXIT);
        assert_eq!(out, format!("{}\n", candidates.join("\n")));
        assert!(
            err.starts_with(&format!("minictr: 記録{broken}を削除できない: ")),
            "{err}"
        );
        assert_eq!(std::fs::read_dir(&results).unwrap().count(), 4);

        // `--force`は同じ候補を消し、実行中の記録と壊れた記録は残す。
        let (code, out, err) = store.prune(true);
        assert_eq!(code, RUNTIME_EXIT);
        assert_eq!(
            out,
            candidates
                .iter()
                .map(|id| format!("{id} removed\n"))
                .collect::<String>()
        );
        assert!(err.contains(&broken), "{err}");
        assert!(results.join(running.id()).is_dir());
        assert!(results.join(&broken).is_dir());
        assert_eq!(std::fs::read_dir(&results).unwrap().count(), 2);

        // 壊れた記録を片付けると、実行中の記録だけが残り候補はない。
        std::fs::remove_dir_all(results.join(&broken)).unwrap();
        assert_eq!(store.prune(true), (0, String::new(), String::new()));
        let id = running.id().to_owned();
        drop(running);
        assert_eq!(store.prune(false), (0, format!("{id}\n"), String::new()));
        assert_eq!(
            store.prune(true),
            (0, format!("{id} removed\n"), String::new())
        );
        assert_eq!(store.list(), (0, LIST_HEADER.into()));
    }

    #[test]
    fn ready_written_between_would_block_and_exit_is_drained() {
        struct Pipe {
            first: bool,
            bytes: io::Cursor<Vec<u8>>,
        }
        impl Read for Pipe {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                if self.first {
                    self.first = false;
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                self.bytes.read(buffer)
            }
        }
        let mut pipe = Pipe {
            first: true,
            bytes: io::Cursor::new(b"record r-12-3-4\ninstance i-99\nready\n".to_vec()),
        };
        let mut control = Control::default();
        let mut polls = 0;
        await_ready(
            &mut pipe,
            &mut control,
            12,
            Instant::now() + Duration::from_secs(1),
            || {
                polls += 1;
                Ok(true)
            },
        )
        .unwrap();
        assert_eq!(polls, 1);
        assert!(control.ready);
    }

    #[test]
    fn control_handles_split_ready_and_short_exit() {
        let mut control = Control::default();
        for bytes in [b"record r-12-3-4\ninstance i-99\nrea".as_slice(), b"dy\n"] {
            control.push(bytes, 12).unwrap();
        }
        assert!(control.ready);
        assert_eq!(control.record.as_deref(), Some("r-12-3-4"));
    }
    #[test]
    fn control_refuses_forgery_duplicates_and_oversize() {
        for bytes in [
            b"ready\n".as_slice(),
            b"record r-13-3-4\n",
            b"record r-12-3-4\nrecord r-12-3-4\n",
            b"record r-12-3-4\ninstance i-01\n",
        ] {
            assert!(Control::default().push(bytes, 12).is_err());
        }
        assert!(
            Control::default()
                .push(&vec![b'x'; CONTROL_LIMIT + 1], 12)
                .is_err()
        );
    }

    // Catches accepting monitor lines out of order or twice: the record comes
    // first, then the instance, then READY, each exactly once.
    #[test]
    fn control_takes_record_instance_and_ready_once_in_order() {
        for bytes in [
            b"instance i-99\n".as_slice(),
            b"record r-12-3-4\nready\n",
            b"record r-12-3-4\ninstance i-99\ninstance i-99\n",
            b"record r-12-3-4\ninstance i-99\nready\nready\n",
            // PID 0のinstanceは無い。
            b"record r-12-3-4\ninstance i-0\n",
        ] {
            assert!(
                Control::default().push(bytes, 12).is_err(),
                "{}",
                String::from_utf8_lossy(bytes)
            );
        }
    }

    // Catches an off-by-one at the control output cap, or a cap that counts
    // each read instead of everything the monitor has written.
    #[test]
    fn control_caps_the_accumulated_output() {
        let mut control = Control::default();
        control.push(&vec![b'x'; CONTROL_LIMIT - 1], 12).unwrap();
        control.push(b"x", 12).unwrap();
        assert!(control.push(b"x", 12).is_err());
    }

    /// 決めた順に結果を返し、尽きるとWouldBlockを返す監視役のpipe。
    struct Reads(VecDeque<io::Result<&'static [u8]>>);
    impl Read for Reads {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            match self.0.pop_front() {
                Some(Ok(bytes)) => {
                    buffer[..bytes.len()].copy_from_slice(bytes);
                    Ok(bytes.len())
                }
                Some(Err(error)) => Err(error),
                None => Err(io::ErrorKind::WouldBlock.into()),
            }
        }
    }

    // Catches losing control output after an interrupted read, or taking a
    // broken monitor pipe for "nothing to read yet".
    #[test]
    fn drain_control_retries_interrupted_reads_and_reports_pipe_errors() {
        let mut control = Control::default();
        let mut pipe = Reads(VecDeque::from([
            Err(io::ErrorKind::Interrupted.into()),
            Ok(b"record r-12-3-4\n".as_slice()),
        ]));
        drain_control(&mut pipe, &mut control, 12).unwrap();
        assert_eq!(control.record.as_deref(), Some("r-12-3-4"));

        let mut pipe = Reads(VecDeque::from([Err(io::Error::other("broken pipe"))]));
        let error = drain_control(&mut pipe, &mut Control::default(), 12).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Other);
    }

    // Catches a startup wait that ignores its deadline.
    #[test]
    fn check_start_fails_once_the_deadline_has_passed() {
        check_start(Instant::now() + Duration::from_secs(60)).unwrap();
        let error = check_start(Instant::now()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }

    /// 書き込みごとの結果を台本の順に返すpipe。`Ok(n)`なら先頭のn byteだけを
    /// 受け取る。台本にない書き込みはテストの失敗にする。
    struct Writes {
        script: VecDeque<io::Result<usize>>,
        received: Vec<u8>,
    }
    impl Writes {
        fn new(script: impl IntoIterator<Item = io::Result<usize>>) -> Self {
            Self {
                script: script.into_iter().collect(),
                received: Vec::new(),
            }
        }
    }
    impl Write for Writes {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let accepted = self.script.pop_front().expect("台本にない書き込み")?;
            let accepted = accepted.min(bytes.len());
            self.received.extend_from_slice(&bytes[..accepted]);
            Ok(accepted)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    // Catches losing or repeating bytes after a partial write, giving up on
    // a full or interrupted pipe, or writing again once the bundle is in.
    #[test]
    fn feed_bundle_resumes_partial_writes_and_retries_a_full_pipe() {
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut pipe = Writes::new([
            Ok(3),
            Err(io::ErrorKind::WouldBlock.into()),
            Ok(2),
            Err(io::ErrorKind::Interrupted.into()),
            Ok(usize::MAX),
        ]);
        feed_bundle(&mut pipe, b"0123456789", deadline).unwrap();
        assert_eq!(pipe.received, b"0123456789");
        assert!(pipe.script.is_empty());
        // 空のbundleでは一度も書かない。
        feed_bundle(&mut Writes::new([]), b"", deadline).unwrap();
    }

    // Catches a closed or broken monitor pipe being retried until the
    // deadline instead of failing the start at once.
    #[test]
    fn feed_bundle_fails_at_once_on_a_closed_or_broken_pipe() {
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut pipe = Writes::new([Ok(4), Ok(0)]);
        let error = feed_bundle(&mut pipe, b"0123456789", deadline).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(pipe.received, b"0123");
        let mut pipe = Writes::new([Err(io::ErrorKind::BrokenPipe.into())]);
        let error = feed_bundle(&mut pipe, b"0123456789", deadline).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    }

    // Catches `start` hanging on a monitor that never drains its input: a
    // full pipe is retried only until the startup deadline.
    #[test]
    fn feed_bundle_gives_up_on_a_full_pipe_at_the_deadline() {
        let begin = Instant::now();
        let full = std::iter::repeat_with(|| Err(io::ErrorKind::WouldBlock.into()));
        let mut pipe = Writes::new(full.take(1000));
        let deadline = begin + Duration::from_millis(100);
        let error = feed_bundle(&mut pipe, b"0123456789", deadline).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(begin.elapsed() >= Duration::from_millis(100));
        assert!(pipe.received.is_empty());
    }

    // Catches the hidden monitor command being taken for an ordinary command
    // line, or its arguments and result being lost on the way to `monitor`.
    #[test]
    fn dispatch_runs_only_the_hidden_monitor_command() {
        let line = |args: &[&str]| args.iter().map(OsString::from).collect::<Vec<_>>();
        let unused = |_: Vec<OsString>| -> io::Result<()> { panic!("監視役として扱った") };
        assert_eq!(dispatch(line(&[]).into_iter(), unused), None);
        assert_eq!(dispatch(line(&["run", "hello"]).into_iter(), unused), None);
        // 隠しsubcommandは先頭の引数だけで見分ける。
        assert_eq!(dispatch(line(&["run", MONITOR]).into_iter(), unused), None);
        let ran = dispatch(line(&[MONITOR, "a", "b"]).into_iter(), |args| {
            assert_eq!(args, line(&["a", "b"]));
            Ok(())
        });
        assert_eq!(ran, Some(0));
        let failed = dispatch(line(&[MONITOR]).into_iter(), |_| Err(invalid("x")));
        assert_eq!(failed, Some(RUNTIME_EXIT));
        // 実際の監視役も、引数が不正なら標準入力を読む前に失敗する。
        let rejected = dispatch(line(&[MONITOR, "only"]).into_iter(), monitor);
        assert_eq!(rejected, Some(RUNTIME_EXIT));
        // テスト自身のcommand lineは監視役の起動ではない。
        assert_eq!(monitor_dispatch(), None);
    }

    // Catches `start` and the monitor disagreeing on the order or encoding of
    // the monitor's arguments, including store paths that are not UTF-8.
    #[test]
    fn monitor_args_round_trip_through_the_command_line() {
        let store = PathBuf::from(OsString::from_vec(b"/data/\xffstore".to_vec()));
        let run = cli::ResolvedRun {
            image: "hello".into(),
            store: store.clone(),
            kernel: "/boot/kernel.elf".into(),
            timeout: Duration::from_millis(2500),
            memory_mib: 384,
            cpus: 3,
            detach: false,
        };
        let args = monitor_args(&run);
        let mut expected = vec![store.clone().into_os_string()];
        expected.extend(["/boot/kernel.elf", "hello", "2500", "384", "3"].map(OsString::from));
        assert_eq!(args.to_vec(), expected);
        assert_eq!(
            MonitorArgs::parse(&args).unwrap(),
            MonitorArgs {
                store,
                kernel: "/boot/kernel.elf".into(),
                image: "hello".into(),
                timeout: Duration::from_millis(2500),
                resources: QemuResources {
                    memory_mib: 384,
                    cpus: 3,
                },
            }
        );
    }

    // Catches the monitor starting QEMU with arguments `start` never sends: a
    // wrong count, values that are not decimal numbers, resources outside the
    // CLI's ranges, a zero timeout or an image name that is not UTF-8.
    #[test]
    fn monitor_args_refuse_what_start_never_sends() {
        let with = |index: usize, value: &[u8]| {
            let mut args = ["/s", "/k", "hello", "1000", "128", "1"].map(OsString::from);
            args[index] = OsString::from_vec(value.to_vec());
            MonitorArgs::parse(&args)
        };
        // 範囲の両端は受け付ける。
        for (index, value) in [(3, "1"), (4, "128"), (4, "8192"), (5, "1"), (5, "8")] {
            with(index, value.as_bytes()).unwrap();
        }
        for (index, value) in [
            (3, b"0".as_slice()),
            (3, b"-1"),
            (3, b"1e3"),
            (3, b" 1"),
            (3, b""),
            (3, b"18446744073709551616"),
            (4, b"127"),
            (4, b"8193"),
            // u32に収まらない値は範囲検査の前に拒否する。
            (4, b"4294967424"),
            (4, b"\xff"),
            (5, b"0"),
            (5, b"9"),
            (5, b"4294967297"),
            (2, b"\xff"),
        ] {
            let error = with(index, value).unwrap_err();
            assert_eq!(
                error.kind(),
                io::ErrorKind::InvalidData,
                "{index}: {value:?}"
            );
        }
        let seven = ["/s", "/k", "hello", "1000", "128", "1", "x"].map(OsString::from);
        for args in [&seven[..], &seven[..5]] {
            let error = MonitorArgs::parse(args).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        }
    }

    // Catches the monitor cutting a bundle at the size limit, or accepting
    // input longer than the limit by reading only the first part of it.
    #[test]
    fn read_bundle_takes_the_largest_bundle_and_nothing_longer() {
        let elf = vec![0; MAX_BUNDLE_LEN as usize - 128];
        let bundle = minicontainer_bundle::build_multi(&[ImageSpec {
            name: "a",
            args: &[],
            elf: &elf,
        }])
        .unwrap();
        assert_eq!(bundle.len() as u64, MAX_BUNDLE_LEN);
        assert_eq!(read_bundle(bundle.as_slice()).unwrap(), bundle);
        // 先頭が正しいbundleでも、上限を超える入力は拒否する。
        let longer = bundle.as_slice().chain(b"!".as_slice());
        let error = read_bundle(longer).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        // 読めなかった入力は空のbundleとして扱わず、その失敗を返す。
        let broken = Reads(VecDeque::from([Err(io::ErrorKind::BrokenPipe.into())]));
        let error = read_bundle(broken).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    }

    // Catches the startup pipes staying blocking, or file status flags other
    // than O_NONBLOCK being changed or toggled back.
    #[test]
    fn nonblocking_adds_o_nonblock_to_both_pipe_ends() {
        let (reader, writer) = io::pipe().unwrap();
        // 読む側のflagsは0、書く側はO_WRONLYの1で、どちらも残す。
        for fd in [reader.as_raw_fd(), writer.as_raw_fd()] {
            let before = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            assert_eq!(before & libc::O_NONBLOCK, 0);
            // 二度目でも外れない。
            for _ in 0..2 {
                nonblocking(fd).unwrap();
                let after = unsafe { libc::fcntl(fd, libc::F_GETFL) };
                assert_eq!(after, before | libc::O_NONBLOCK, "fd {fd}");
            }
        }
        let error = nonblocking(-1).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EBADF));
    }

    // Catches `start` handing its monitor a bundle the monitor cannot read.
    #[test]
    fn validate_bundle_accepts_only_readable_bundles() {
        let bundle = build(ImageSpec {
            name: "hello",
            args: &[],
            elf: b"_",
        })
        .unwrap();
        validate_bundle(&bundle).unwrap();
        for broken in [&bundle[..bundle.len() - 1], b"".as_slice()] {
            let error = validate_bundle(broken).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        }
    }

    // Catches the monitor and `start` drifting apart on the control lines:
    // the record, the registration and READY come out as the lines `start`
    // accepts, and other events write nothing.
    #[test]
    fn handshake_writes_the_lines_start_accepts() {
        let mut handshake = Handshake(Vec::new());
        handshake.record("r-12-3-4").unwrap();
        let state = minicontainer_runtime::InstanceState {
            pid: 99,
            token: 1,
            comm: "qemu".into(),
            image: "hello".into(),
            started: 0,
            payload: std::env::temp_dir().join("minicontainer-run-handshake"),
        };
        handshake.registered("i-99", &state).unwrap();
        handshake
            .push(&SessionEvent::Stdout(b"hi\n".to_vec()))
            .unwrap();
        handshake.push(&SessionEvent::Ready).unwrap();
        assert_eq!(handshake.0, b"record r-12-3-4\ninstance i-99\nready\n");

        let mut control = Control::default();
        control.push(&handshake.0, 12).unwrap();
        assert!(control.ready);
    }

    /// `script`を新しいprocess groupの`sh`で起動し、最初の行に書かれたPIDを読む。
    fn spawn_group(script: &str) -> (Child, u32) {
        let mut child = ProcessCommand::new("sh")
            .args(["-c", script])
            .stdout(Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let mut line = String::new();
        io::BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        (child, line.trim().parse().unwrap())
    }

    /// processが終わったか。回収待ちのzombieもsignalは受けるため、Linuxでは
    /// procfsのstateも見る。
    fn gone(pid: u32) -> bool {
        let signalable = unsafe { libc::kill(pid as i32, 0) } == 0;
        !signalable
            || std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
                stat.rsplit(')')
                    .next()
                    .is_some_and(|rest| rest.trim_start().starts_with('Z'))
            })
    }

    // Catches a failed start leaving the monitor's process group behind:
    // SIGTERM goes to the whole group, not just the monitor, and the monitor
    // is reaped before `cancel_monitor` returns.
    #[test]
    fn cancel_monitor_terminates_the_whole_group_and_reaps_the_monitor() {
        // 監視役のprocess groupにいる子processを背景のsleepで模す。QEMUは
        // 自分のgroupで動き、SIGTERMを受けた監視役のruntimeが転送して回収する。
        let (mut monitor, grandchild) = spawn_group("sleep 30 & echo $!; wait");
        cancel_monitor(&mut monitor, Duration::from_secs(5)).unwrap();
        assert!(monitor.try_wait().unwrap().is_some());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !gone(grandchild) {
            assert!(
                Instant::now() < deadline,
                "pid {grandchild} survived the group SIGTERM"
            );
            std::thread::sleep(POLL);
        }

        // 既に回収した監視役には何も送らない。送れば存在しないgroupで失敗する。
        let (mut exited, _) = spawn_group("echo $$");
        exited.wait().unwrap();
        cancel_monitor(&mut exited, Duration::ZERO).unwrap();
    }

    // Catches giving up before the budget, or waiting past it, when the
    // monitor's group does not answer SIGTERM.
    #[test]
    fn cancel_monitor_gives_up_after_its_budget() {
        // SIGTERMを無視する設定はexec後のsleepにも引き継がれる。
        let (mut monitor, _) = spawn_group("trap '' TERM; sleep 30 & echo $!; wait");
        let budget = Duration::from_millis(200);
        let started = Instant::now();
        let result = cancel_monitor(&mut monitor, budget);
        let elapsed = started.elapsed();
        // 後片付けはgroupごとSIGKILLで行う。
        unsafe { libc::kill(-(monitor.id() as i32), libc::SIGKILL) };
        monitor.wait().unwrap();
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(elapsed >= budget, "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
    }

    // Catches `status` waiting without `--wait`, answering at once with it,
    // or overstaying its deadline after the supervisor lets go of the record.
    #[test]
    fn status_answers_at_once_and_waits_only_with_wait() {
        let store = LogStore::new("status");
        let records = RunRecords::open(&store.0).unwrap();
        let run = records.begin().unwrap();
        let id = run.id().to_owned();
        let long = Duration::from_secs(5);
        let short = Duration::from_millis(100);

        // 通常queryは実行中の記録を待たずに0で答える。
        assert_eq!(
            store.status(&id, false, long),
            (0, "running\t-\t-\n".into(), String::new())
        );

        // `--wait`は期限まで待ち、実行中のまま125で終える。実行には触れない。
        let started = Instant::now();
        let (code, out, err) = store.status(&id, true, short);
        assert!(started.elapsed() >= short);
        assert_eq!((code, out.as_str()), (RUNTIME_EXIT, "running\t-\t-\n"));
        assert!(err.starts_with("minictr: "), "{err}");
        assert_eq!(records.observe(&id).unwrap(), RecordedObservation::Running);

        // 待つ間に監視役が記録を手放せば、期限を待たずにunknownの125で終える。
        let supervisor = std::thread::spawn(move || {
            std::thread::sleep(short);
            drop(run);
        });
        let started = Instant::now();
        let answer = store.status(&id, true, long);
        supervisor.join().unwrap();
        assert!(started.elapsed() < long);
        assert_eq!(
            answer,
            (RUNTIME_EXIT, "unknown\t-\t-\n".into(), String::new())
        );
        assert_eq!(
            store.status(&id, false, long),
            (RUNTIME_EXIT, "unknown\t-\t-\n".into(), String::new())
        );

        // 無い記録は読取失敗の125で、標準出力へは何も出さない。
        let (code, out, err) = store.status("r-1-2-3", false, long);
        assert_eq!((code, out.as_str()), (RUNTIME_EXIT, ""));
        assert!(err.starts_with("minictr: "), "{err}");
    }

    // Catches `--wait` returning the guest code without being asked, or
    // squeezing a code that does not fit an exit status into one.
    #[test]
    fn status_codes_follow_the_documented_table() {
        let exited = |code| {
            RecordedObservation::Finished(RecordedExit::Guest {
                code,
                process_exits: Vec::new(),
            })
        };
        let failed = RecordedObservation::Finished(RecordedExit::HostFailure {
            diagnostic: "qemu failed".into(),
        });
        let cases = [
            (RecordedObservation::Running, false, 0),
            (exited(42), false, 0),
            (exited(0), true, 0),
            (exited(42), true, 42),
            (exited(255), true, 255),
            (exited(256), true, RUNTIME_EXIT),
            (exited(u32::MAX), true, RUNTIME_EXIT),
            (failed.clone(), false, RUNTIME_EXIT),
            (failed, true, RUNTIME_EXIT),
            (RecordedObservation::Unknown, false, RUNTIME_EXIT),
            (RecordedObservation::Unknown, true, RUNTIME_EXIT),
        ];
        for (observation, wait, expected) in cases {
            assert_eq!(
                status_code(&observation, wait),
                expected,
                "{observation:?} wait={wait}"
            );
        }
        // 表せないcodeでも、CODE列は保存した値のまま出す。
        assert_eq!(columns(&exited(256)), ("exited", "256".to_owned()));
    }
}
