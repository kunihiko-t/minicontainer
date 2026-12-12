//! opt-in監視の永続結果。CLIとinstance state v1を変更しない内部基盤。

use crate::instance::{InstanceState, Probe, probe_identity};
use crate::{
    OutputSink, ProcessBackend, RunOutcome, RunRequest, Runtime, RuntimeError, SessionEvent,
};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

const MAGIC: &[u8] = b"minicontainer-result-v1\n";
const MAX_RECORD: usize = 2 * 1024 * 1024;
const MAX_LOG: usize = 1024 * 1024;
const MAX_DIAGNOSTIC: usize = 4096;
/// 削除中の記録directoryの名前の接頭辞。`.`で始まり記録IDとは重ならない。
const REMOVING_PREFIX: &str = ".removing-";
static SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// cleanupを含めて確定した結果。guest codeをhost失敗と混同しない。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordedExit {
    /// PID順の最初の非zero codeと、PID順の結果。
    Guest {
        code: u32,
        process_exits: Vec<(u32, u32)>,
    },
    /// runtime、回収、記録streamの失敗。診断は上限付きで保存する。
    HostFailure { diagnostic: String },
}

/// 未確定の記録を成功とみなさない観測結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordedObservation {
    /// 未確定で、記録した監視processのidentityが現在も一致する。
    Running,
    /// 放棄、監視役喪失、identity不一致などで結果が不明。
    Unknown,
    /// QEMU終了の検査、reap、cleanupを終えた確定結果。
    Finished(RecordedExit),
}

/// wireにPIDのない共有出力。task別I/Oは提供しない。
#[derive(Debug, Clone, Copy)]
pub enum RecordStream {
    Stdout,
    Stderr,
}
impl RecordStream {
    fn name(self) -> &'static str {
        match self {
            Self::Stdout => "stdout.log",
            Self::Stderr => "stderr.log",
        }
    }
}

/// `results/`にある記録の名前。内容はまだ検査していない。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordEntry {
    /// canonicalな記録ID。状態は`observe`で読む。
    Record(String),
    /// 削除の途中で止まった記録のID。同じIDの`remove`で削除を終えられる。
    Removing(String),
}
impl RecordEntry {
    /// 記録ID。
    pub fn id(&self) -> &str {
        match self {
            Self::Record(id) | Self::Removing(id) => id,
        }
    }
}

/// `remove`の結果。拒否した記録には触れない。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Removal {
    /// 記録を削除した。途中で止まっていた削除を終えた場合も含む。
    Removed,
    /// 監視役が生きているか、生死を確かめられない。結果が未確定なので消さない。
    Running,
    /// QEMUへの停止用リンクが有効。消すと停止対象を辿れなくなるため、先に`stop`させる。
    LiveInstance(String),
}

/// 最終保存失敗でも、既に完了したruntimeの主結果を保持する。
#[derive(Debug)]
pub struct RecordingFailure {
    /// 永続保存の失敗理由。
    pub error: io::Error,
    /// 実行前の失敗はNone、実行後ならcleanupを含む主結果。
    pub run_result: Option<Result<RunOutcome, RuntimeError>>,
}
impl std::fmt::Display for RecordingFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "run recording failed: {}", self.error)
    }
}
impl std::error::Error for RecordingFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

/// 明示store/resultsのowner専用記録。既存run/から独立している。
pub struct RunRecords {
    root: PathBuf,
}
/// 一つの監視役に所有させるhandle。別processへの移譲は受け付けない。
pub struct RecordedRun {
    root: PathBuf,
    id: String,
    snapshot: Snapshot,
    stdout: File,
    stderr: File,
    log_bytes: usize,
    finalized: bool,
}

#[derive(Clone)]
struct Snapshot {
    pid: u32,
    token: u64,
    comm: String,
    boot: String,
    sequence: u64,
    abandoned: bool,
    result: Option<RecordedExit>,
    stdout_len: u64,
    stderr_len: u64,
}

impl RunRecords {
    /// symlink、非directory、別ownerや公開permissionの保存先は拒否する。
    /// 既存store自体のmodeを変更せず、results以下を0700/0600に限定する。
    pub fn open(store: &Path) -> io::Result<Self> {
        match fs::symlink_metadata(store) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => private_directory(store)?,
            Err(e) => return Err(e),
            Ok(meta) if !meta.is_dir() || meta.file_type().is_symlink() => return Err(invalid()),
            Ok(_) => {}
        }
        let store = fs::canonicalize(store)?;
        let root = store.join("results");
        match fs::symlink_metadata(&root) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => private_directory(&root)?,
            Err(e) => return Err(e),
            Ok(_) => {}
        }
        checked_directory(&root)?;
        Ok(Self { root })
    }

    /// QEMUを起動する前に、固有名のdirectoryと未確定snapshotをsyncする。
    pub fn begin(&self) -> io::Result<RecordedRun> {
        checked_directory(&self.root)?;
        let pid = std::process::id();
        let Probe::Found(identity) = probe_identity(pid) else {
            return Err(invalid());
        };
        if !identity.running || identity.token == 0 || identity.comm.len() > 64 {
            return Err(invalid());
        }
        let mut snapshot = Snapshot {
            pid,
            token: identity.token,
            comm: identity.comm,
            boot: boot_identity()?,
            sequence: 0,
            abandoned: false,
            result: None,
            stdout_len: 0,
            stderr_len: 0,
        };
        for _ in 0..64 {
            snapshot.sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let id = format!("r-{pid}-{}-{}", snapshot.token, snapshot.sequence);
            let root = self.root.join(&id);
            match private_directory(&root) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
                Ok(()) => {}
            }
            let create = || -> io::Result<_> {
                let stdout = private_file(&root.join("stdout.log"))?;
                let stderr = private_file(&root.join("stderr.log"))?;
                atomic_snapshot(&root, &snapshot)?;
                File::open(&self.root)?.sync_all()?;
                Ok(RecordedRun {
                    root: root.clone(),
                    id,
                    snapshot: snapshot.clone(),
                    stdout,
                    stderr,
                    log_bytes: 0,
                    finalized: false,
                })
            };
            return match create() {
                Ok(run) => Ok(run),
                Err(e) => {
                    let _ = fs::remove_dir_all(&root);
                    Err(e)
                }
            };
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "record name collisions",
        ))
    }

    fn directory(&self, id: &str) -> io::Result<PathBuf> {
        checked_directory(&self.root)?;
        if !canonical_record(id) {
            return Err(invalid());
        }
        let root = self.root.join(id);
        checked_directory(&root)?;
        Ok(root)
    }

    /// `results/`の記録を名前の文字列順に返す。名前がcanonicalな記録IDか、
    /// 削除途中の印を付けた記録IDのものだけを数え、内容は検査しない。
    pub fn list(&self) -> io::Result<Vec<RecordEntry>> {
        checked_directory(&self.root)?;
        let mut entries = Vec::new();
        for entry in fs::read_dir(&self.root)? {
            let name = entry?.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if canonical_record(name) {
                entries.push(RecordEntry::Record(name.to_owned()));
            } else if let Some(id) = name
                .strip_prefix(REMOVING_PREFIX)
                .filter(|id| canonical_record(id))
            {
                entries.push(RecordEntry::Removing(id.to_owned()));
            }
        }
        entries.sort_by(|left, right| left.id().cmp(right.id()));
        Ok(entries)
    }

    /// 記録IDの名前が`results/`に今もあるか。`list`の後に削除された記録と、
    /// 読めない記録を見分けるために使う。中身は検査しない。
    pub fn contains(&self, id: &str) -> bool {
        canonical_record(id) && fs::symlink_metadata(self.root.join(id)).is_ok()
    }

    /// 記録IDの記録か、その削除途中のdirectoryが`results/`に今も残っているか。
    /// 判定の後に別の削除で消えた記録を、消せなかった記録と見分けるために使う。
    /// 中身は検査しない。
    pub fn remains(&self, id: &str) -> bool {
        self.contains(id)
            || (canonical_record(id) && fs::symlink_metadata(self.removing(id)).is_ok())
    }

    /// 確定済みの記録と、監視役を失った未確定の記録を削除する。
    ///
    /// 監視役が生きている記録、生死を確かめられない記録、QEMUへの停止用リンクが
    /// 有効な記録は消さずに理由を返す。壊れた記録は`observe`と同じく読取errorとし、
    /// 消さない。検査を通った記録directoryは削除中の名前へrenameしてIDから外し、
    /// その後で中身を消す。中身の削除が途中で止まっても、同じIDの`remove`が
    /// 残りを消して削除を終える。
    pub fn remove(&self, id: &str) -> io::Result<Removal> {
        let verdict = self.check_remove(id)?;
        if verdict != Removal::Removed {
            return Ok(verdict);
        }
        let removing = self.removing(id);
        match fs::rename(self.root.join(id), &removing) {
            Ok(()) => File::open(&self.root)?.sync_all()?,
            // 削除途中の記録は、既に削除中の名前へ移っている。
            Err(e) if e.kind() == io::ErrorKind::NotFound => checked_directory(&removing)?,
            Err(e) => return Err(e),
        }
        fs::remove_dir_all(&removing)?;
        File::open(&self.root)?.sync_all()?;
        Ok(Removal::Removed)
    }

    /// `remove`が今その記録を消すかを、何も変えずに答える。`Removal::Removed`は
    /// 消せることを表し、削除途中の記録もここに入る。判定は`remove`と同じだが、
    /// 答えた後に監視役やinstanceの状態が変わり得るため、消すときは改めて
    /// `remove`を呼ぶ。壊れた記録と不正なIDはerrorになる。
    pub fn check_remove(&self, id: &str) -> io::Result<Removal> {
        if !canonical_record(id) {
            return Err(invalid());
        }
        match self.directory(id) {
            Ok(_) => Ok(self.refusal(id)?.unwrap_or(Removal::Removed)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                checked_directory(&self.removing(id))?;
                Ok(Removal::Removed)
            }
            Err(e) => Err(e),
        }
    }

    /// 削除途中の記録directoryの名前。
    fn removing(&self, id: &str) -> PathBuf {
        self.root.join(format!("{REMOVING_PREFIX}{id}"))
    }

    /// 記録を消してはいけない理由。監視役が書き込み得る記録は実行中として扱う。
    fn refusal(&self, id: &str) -> io::Result<Option<Removal>> {
        // 記録全体（確定済みならlogの長さも）を検証してから判定する。
        self.observe(id)?;
        if self.may_write(id)? {
            return Ok(Some(Removal::Running));
        }
        Ok(self.active_instance(id)?.map(Removal::LiveInstance))
    }

    /// 監視役がこの記録へまだ書き込み得るか。結果が確定した記録、handleを放棄
    /// した記録、別bootの記録、監視役が消えた記録には、もう誰も書き込まない。
    ///
    /// `observe`は生死を確かめられない監視役をUnknownへ倒すが、ここでは書き込み
    /// 得る側へ倒す。削除は取り消せず、logの追従は早く止めると残りを取りこぼす
    /// ためである。snapshotだけを読み、記録全体の検証は`observe`に任せる。
    pub fn may_write(&self, id: &str) -> io::Result<bool> {
        let root = self.directory(id)?;
        let snapshot = Snapshot::decode(&bounded_file(&root.join("snapshot"), MAX_RECORD)?)?;
        Ok(snapshot.result.is_none()
            && !snapshot.abandoned
            && boot_identity()? == snapshot.boot
            && match probe_identity(snapshot.pid) {
                Probe::Found(current) => {
                    current.running
                        && current.token == snapshot.token
                        && current.comm == snapshot.comm
                }
                Probe::Transient => true,
                Probe::Gone => false,
            })
    }

    /// 旧state fileを解釈・変換せず、明示されたrun記録だけを読む。
    /// 壊れた記録、未知version、欠落fileはerrorであり成功ではない。
    pub fn observe(&self, id: &str) -> io::Result<RecordedObservation> {
        let root = self.directory(id)?;
        let snapshot = Snapshot::decode(&bounded_file(&root.join("snapshot"), MAX_RECORD)?)?;
        if id
            != format!(
                "r-{}-{}-{}",
                snapshot.pid, snapshot.token, snapshot.sequence
            )
        {
            return Err(invalid());
        }
        if let Some(result) = snapshot.result {
            for (name, length) in [
                ("stdout.log", snapshot.stdout_len),
                ("stderr.log", snapshot.stderr_len),
            ] {
                if bounded_file(&root.join(name), MAX_LOG)?.len() as u64 != length {
                    return Err(invalid());
                }
            }
            return Ok(RecordedObservation::Finished(result));
        }
        Ok(
            if !snapshot.abandoned
                && boot_identity().ok().as_ref() == Some(&snapshot.boot)
                && matches!(probe_identity(snapshot.pid), Probe::Found(current)
                    if current.running && snapshot.token != 0 && current.token == snapshot.token && current.comm == snapshot.comm)
            {
                RecordedObservation::Running
            } else {
                RecordedObservation::Unknown
            },
        )
    }

    /// QEMU stateへの関連を読む。基盤のみで保存した旧記録には存在しない。
    pub fn instance(&self, id: &str) -> io::Result<Option<String>> {
        Ok(self
            .linked_instance(id)?
            .map(|state| format!("i-{}", state.pid)))
    }

    /// 記録が起動したQEMUについて、登録時に保存したstateを読む。QEMUの生死も
    /// 現bootかどうかも問わないため、確定した記録や監視役を失った記録でも返す。
    /// `record list`のIMAGE列とAGE列はこのstateから作る。基盤のみで保存した
    /// 旧記録と、QEMUを登録する前に終わった記録には存在しない。
    pub fn linked_instance(&self, id: &str) -> io::Result<Option<InstanceState>> {
        self.observe(id)?;
        let path = self.directory(id)?.join("instance");
        let bytes = match bounded_file(&path, 2048) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        linked_state(&bytes).map(Some)
    }

    /// 現boot・登録state・process identityが一致する停止用リンクだけを返す。
    /// 過去のPIDが他のrunへ再利用された場合は表示しない。
    pub fn active_instance(&self, id: &str) -> io::Result<Option<String>> {
        Ok(self.registered_instance(id)?.and_then(|(instance, state)| {
            matches!(probe_identity(state.pid), Probe::Found(identity)
                if identity.running && identity.token == state.token && identity.comm == state.comm)
            .then_some(instance)
        }))
    }

    /// 記録が起動したQEMUのstateがまだ登録されていれば、instance idと
    /// 起動時に保存したstateを返す。現bootで、登録中のstateが保存した
    /// stateと同じ場合だけを返し、PIDの再利用で別のrunが同じidへ登録した
    /// stateは返さない。processの生死は問わないため、QEMUが終わって
    /// 回収されずに残ったstateも返す。
    pub fn registered_instance(&self, id: &str) -> io::Result<Option<(String, InstanceState)>> {
        let Some(saved) = self.linked_instance(id)? else {
            return Ok(None);
        };
        let instance = format!("i-{}", saved.pid);
        let root = self.directory(id)?;
        let snapshot = Snapshot::decode(&bounded_file(&root.join("snapshot"), MAX_RECORD)?)?;
        if boot_identity().ok().as_ref() != Some(&snapshot.boot) {
            return Ok(None);
        }
        let state_path = self
            .root
            .parent()
            .ok_or_else(invalid)?
            .join("run")
            .join(format!("{instance}.state"));
        checked_directory(state_path.parent().ok_or_else(invalid)?)?;
        let bytes = match bounded_file(&state_path, 1024) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let current = InstanceState::parse(&bytes).ok_or_else(invalid)?;
        Ok((current == saved).then_some((instance, saved)))
    }

    /// 共有出力を上限付きで読む。firmware診断やtask別streamは提供しない。
    pub fn read_log(&self, id: &str, stream: RecordStream) -> io::Result<Vec<u8>> {
        bounded_file(&self.directory(id)?.join(stream.name()), MAX_LOG)
    }

    /// `read_log`と同じ検査をして、`offset` byte目以降だけを読む。logの追従が
    /// 増えた分だけを出すために使う。logは追記しかされないので、`offset`より
    /// 短いlogは壊れた記録として扱う。
    pub fn read_log_from(
        &self,
        id: &str,
        stream: RecordStream,
        offset: usize,
    ) -> io::Result<Vec<u8>> {
        bounded_file_from(&self.directory(id)?.join(stream.name()), MAX_LOG, offset)
    }
}

impl RecordedRun {
    /// PIDだけでは再利用されない固有の保存名。
    pub fn id(&self) -> &str {
        &self.id
    }

    fn owns_record(&self) -> bool {
        self.snapshot.pid == std::process::id()
            && boot_identity().ok().as_ref() == Some(&self.snapshot.boot)
            && matches!(probe_identity(self.snapshot.pid), Probe::Found(current)
                if current.running && current.token == self.snapshot.token && current.comm == self.snapshot.comm)
    }

    /// 既存runtimeがQEMUを所有しwait/reapとcleanupを終えるまで監視する。
    /// この関数自体はforkやdaemon登録をせず、呼び出しprocessが監視役になる。
    pub fn supervise<B: ProcessBackend>(
        self,
        runtime: &Runtime<B>,
        request: RunRequest<'_>,
    ) -> Result<Result<RunOutcome, RuntimeError>, RecordingFailure> {
        self.supervise_with_sink(runtime, request, &mut crate::Discard)
    }

    /// 保存を先に行い、その後observerへREADYやstate登録を通知する。
    pub fn supervise_with_sink<B: ProcessBackend, S: OutputSink>(
        mut self,
        runtime: &Runtime<B>,
        request: RunRequest<'_>,
        observer: &mut S,
    ) -> Result<Result<RunOutcome, RuntimeError>, RecordingFailure> {
        if !self.owns_record() {
            return Err(RecordingFailure {
                error: invalid(),
                run_result: None,
            });
        }
        let result = runtime.run_with_sink(
            request,
            &mut RecordedObserver {
                record: &mut self,
                observer,
            },
        );
        self.snapshot.result = Some(match &result {
            Ok(outcome) => RecordedExit::Guest {
                code: outcome.exit_code,
                process_exits: outcome
                    .process_exits
                    .iter()
                    .map(|p| (p.pid, p.code))
                    .collect(),
            },
            Err(error) => RecordedExit::HostFailure {
                diagnostic: bounded_diagnostic(&error.to_string()),
            },
        });
        let mut save = || -> io::Result<()> {
            self.snapshot.stdout_len = self.stdout.metadata()?.len();
            self.snapshot.stderr_len = self.stderr.metadata()?.len();
            if self
                .snapshot
                .stdout_len
                .checked_add(self.snapshot.stderr_len)
                .is_none_or(|n| n > MAX_LOG as u64)
            {
                return Err(invalid());
            }
            self.stdout.sync_all()?;
            self.stderr.sync_all()?;
            atomic_snapshot(&self.root, &self.snapshot)
        };
        if let Err(error) = save() {
            // Dropは未確定へ倒す。確定結果を永続保存できたとは返さない。
            self.snapshot.result = None;
            return Err(RecordingFailure {
                error,
                run_result: Some(result),
            });
        }
        self.finalized = true;
        Ok(result)
    }
}

impl OutputSink for RecordedRun {
    fn registered(&mut self, id: &str, state: &InstanceState) -> io::Result<()> {
        if !self.owns_record() || !canonical_instance(id) {
            return Err(invalid());
        }
        if id != format!("i-{}", state.pid) || state.token == 0 {
            return Err(invalid());
        }
        let mut bytes = b"minicontainer-instance-link-v1\n".to_vec();
        bytes.extend(state.encode());
        if bytes.len() > 2048 {
            return Err(invalid());
        }
        atomic_record_file(&self.root, "instance", &bytes)
    }
    fn push(&mut self, event: &SessionEvent) -> io::Result<()> {
        if !self.owns_record() {
            return Err(invalid());
        }
        let (file, length, bytes) = match event {
            SessionEvent::Stdout(bytes) => (&mut self.stdout, &mut self.snapshot.stdout_len, bytes),
            SessionEvent::Stderr(bytes) => (&mut self.stderr, &mut self.snapshot.stderr_len, bytes),
            _ => return Ok(()),
        };
        self.log_bytes = self
            .log_bytes
            .checked_add(bytes.len())
            .filter(|n| *n <= MAX_LOG)
            .ok_or_else(invalid)?;
        file.write_all(bytes)?;
        *length += bytes.len() as u64;
        Ok(())
    }
}

struct RecordedObserver<'a, S> {
    record: &'a mut RecordedRun,
    observer: &'a mut S,
}
impl<S: OutputSink> OutputSink for RecordedObserver<'_, S> {
    fn registered(&mut self, id: &str, state: &InstanceState) -> io::Result<()> {
        self.record.registered(id, state)?;
        self.observer.registered(id, state)
    }
    fn push(&mut self, event: &SessionEvent) -> io::Result<()> {
        self.record.push(event)?;
        self.observer.push(event)
    }
}
fn linked_state(bytes: &[u8]) -> io::Result<InstanceState> {
    let bytes = bytes
        .strip_prefix(b"minicontainer-instance-link-v1\n")
        .ok_or_else(invalid)?;
    let state = InstanceState::parse(bytes).ok_or_else(invalid)?;
    if state.pid == 0 || state.token == 0 {
        return Err(invalid());
    }
    Ok(state)
}
/// `r-<pid>-<token>-<sequence>`の各数値が先頭0のない10進である名前か。
fn canonical_record(id: &str) -> bool {
    let fields: Vec<_> = id.split('-').collect();
    fields.len() == 4
        && fields[0] == "r"
        && fields[1..]
            .iter()
            .all(|s| s.parse::<u64>().is_ok_and(|n| n.to_string() == *s))
}
fn canonical_instance(id: &str) -> bool {
    id.strip_prefix("i-")
        .and_then(|s| s.parse::<u32>().ok())
        .is_some_and(|pid| pid > 0 && id == format!("i-{pid}"))
}

impl Drop for RecordedRun {
    fn drop(&mut self) {
        if !self.finalized && self.owns_record() {
            self.snapshot.result = None;
            self.snapshot.abandoned = true;
            let _ = atomic_snapshot(&self.root, &self.snapshot);
        }
    }
}

fn bounded_diagnostic(text: &str) -> String {
    let mut end = text.len().min(MAX_DIAGNOSTIC);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}
fn boot_identity() -> io::Result<String> {
    #[cfg(target_os = "linux")]
    {
        let id = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
        Ok(id.trim().to_owned())
    }
    #[cfg(target_os = "macos")]
    {
        let mut value = libc::timeval {
            tv_sec: 0,
            tv_usec: 0,
        };
        let mut size = std::mem::size_of_val(&value);
        // SAFETY: NUL終端名とtimevalサイズの出力領域を渡し、変更値は渡さない。
        let result = unsafe {
            libc::sysctlbyname(
                c"kern.boottime".as_ptr(),
                (&mut value as *mut libc::timeval).cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if result != 0 || size != std::mem::size_of_val(&value) {
            return Err(io::Error::last_os_error());
        }
        Ok(format!("{}:{}", value.tv_sec, value.tv_usec))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        Err(invalid())
    }
}
fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid or unsafe run record")
}
fn private_directory(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(path)?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    File::open(parent)?.sync_all()
}
fn checked_directory(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(invalid());
    }
    private_metadata(&meta)
}
fn private_metadata(meta: &fs::Metadata) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        // SAFETY: geteuidは引数も副作用もなく現在の実効uidを返す。
        if meta.mode() & 0o077 != 0 || meta.uid() != unsafe { libc::geteuid() } {
            return Err(invalid());
        }
    }
    Ok(())
}
fn private_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path)
}
fn bounded_file(path: &Path, maximum: usize) -> io::Result<Vec<u8>> {
    bounded_file_from(path, maximum, 0)
}

/// symlinkでない所有者専用の通常fileを、全体が`maximum` byte以下であることを
/// 確かめながら`offset` byte目以降だけ読む。
fn bounded_file_from(path: &Path, maximum: usize, offset: usize) -> io::Result<Vec<u8>> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file()
        || meta.file_type().is_symlink()
        || meta.len() > maximum as u64
        || offset > maximum
    {
        return Err(invalid());
    }
    private_metadata(&meta)?;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = options.open(path)?;
    let actual = file.metadata()?;
    if !actual.is_file() || actual.len() < offset as u64 {
        return Err(invalid());
    }
    private_metadata(&actual)?;
    file.seek(SeekFrom::Start(offset as u64))?;
    let mut bytes = Vec::new();
    file.take((maximum - offset) as u64 + 1)
        .read_to_end(&mut bytes)?;
    if offset + bytes.len() > maximum {
        return Err(invalid());
    }
    Ok(bytes)
}
fn atomic_snapshot(root: &Path, snapshot: &Snapshot) -> io::Result<()> {
    atomic_record_file(root, "snapshot", &snapshot.encode())
}

fn atomic_record_file(root: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    checked_directory(root)?;
    let temporary = root.join(format!(
        ".snapshot-{}-{}",
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| {
        let mut file = private_file(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temporary, root.join(name))?;
        File::open(root)?.sync_all()
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

impl Snapshot {
    fn encode(&self) -> Vec<u8> {
        let mut bytes = MAGIC.to_vec();
        bytes.extend(self.pid.to_le_bytes());
        bytes.extend(self.token.to_le_bytes());
        push_blob(&mut bytes, self.comm.as_bytes());
        push_blob(&mut bytes, self.boot.as_bytes());
        bytes.extend(self.sequence.to_le_bytes());
        bytes.extend(self.stdout_len.to_le_bytes());
        bytes.extend(self.stderr_len.to_le_bytes());
        match &self.result {
            None => bytes.push(if self.abandoned { 3 } else { 0 }),
            Some(RecordedExit::Guest {
                code,
                process_exits,
            }) => {
                bytes.push(1);
                bytes.extend(code.to_le_bytes());
                bytes.extend((process_exits.len() as u32).to_le_bytes());
                for (pid, code) in process_exits {
                    bytes.extend(pid.to_le_bytes());
                    bytes.extend(code.to_le_bytes());
                }
            }
            Some(RecordedExit::HostFailure { diagnostic }) => {
                bytes.push(2);
                push_blob(&mut bytes, diagnostic.as_bytes());
            }
        }
        bytes
    }
    fn decode(mut bytes: &[u8]) -> io::Result<Self> {
        bytes = bytes.strip_prefix(MAGIC).ok_or_else(invalid)?;
        let pid = u32::from_le_bytes(take::<4>(&mut bytes)?);
        let token = u64::from_le_bytes(take::<8>(&mut bytes)?);
        let comm = read_text(&mut bytes, 64)?;
        let boot = read_text(&mut bytes, 128)?;
        let sequence = u64::from_le_bytes(take::<8>(&mut bytes)?);
        let stdout_len = u64::from_le_bytes(take::<8>(&mut bytes)?);
        let stderr_len = u64::from_le_bytes(take::<8>(&mut bytes)?);
        if pid == 0
            || token == 0
            || comm.is_empty()
            || boot.is_empty()
            || stdout_len
                .checked_add(stderr_len)
                .is_none_or(|n| n > MAX_LOG as u64)
        {
            return Err(invalid());
        }
        let state = take::<1>(&mut bytes)?[0];
        let result = match state {
            0 | 3 => None,
            1 => {
                let code = u32::from_le_bytes(take::<4>(&mut bytes)?);
                let count = u32::from_le_bytes(take::<4>(&mut bytes)?) as usize;
                if count > MAX_LOG / 8 || bytes.len() != count * 8 {
                    return Err(invalid());
                }
                let mut process_exits = Vec::new();
                for _ in 0..count {
                    let pid = u32::from_le_bytes(take::<4>(&mut bytes)?);
                    let result = u32::from_le_bytes(take::<4>(&mut bytes)?);
                    if process_exits
                        .last()
                        .is_some_and(|(previous, _)| *previous >= pid)
                    {
                        return Err(invalid());
                    }
                    process_exits.push((pid, result));
                }
                if !process_exits.is_empty()
                    && process_exits
                        .iter()
                        .map(|(_, code)| *code)
                        .find(|code| *code != 0)
                        .unwrap_or(0)
                        != code
                {
                    return Err(invalid());
                }
                Some(RecordedExit::Guest {
                    code,
                    process_exits,
                })
            }
            2 => Some(RecordedExit::HostFailure {
                diagnostic: read_text(&mut bytes, MAX_DIAGNOSTIC)?,
            }),
            _ => return Err(invalid()),
        };
        if !bytes.is_empty() {
            return Err(invalid());
        }
        Ok(Self {
            pid,
            token,
            comm,
            boot,
            sequence,
            abandoned: state == 3,
            result,
            stdout_len,
            stderr_len,
        })
    }
}
fn push_blob(bytes: &mut Vec<u8>, blob: &[u8]) {
    bytes.extend((blob.len() as u32).to_le_bytes());
    bytes.extend(blob);
}
fn take<const N: usize>(bytes: &mut &[u8]) -> io::Result<[u8; N]> {
    let (head, tail) = bytes.split_at_checked(N).ok_or_else(invalid)?;
    *bytes = tail;
    head.try_into().map_err(|_| invalid())
}
fn read_text(bytes: &mut &[u8], maximum: usize) -> io::Result<String> {
    let length = u32::from_le_bytes(take::<4>(bytes)?) as usize;
    if length > maximum {
        return Err(invalid());
    }
    let (head, tail) = bytes.split_at_checked(length).ok_or_else(invalid)?;
    *bytes = tail;
    String::from_utf8(head.to_vec()).map_err(|_| invalid())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        path::PathBuf,
        process::Command,
        sync::atomic::{AtomicU64, Ordering},
    };
    static TEST_SEQUENCE: AtomicU64 = AtomicU64::new(0);
    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "minicontainer-recording-{}-{}",
                std::process::id(),
                TEST_SEQUENCE.fetch_add(1, Ordering::Relaxed)
            ));
            Self(path)
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn reused_pid_or_replaced_state_has_no_active_link() {
        let temp = Temp::new();
        let records = RunRecords::open(&temp.0).unwrap();
        let mut run = records.begin().unwrap();
        let pid = std::process::id();
        let Probe::Found(identity) = probe_identity(pid) else {
            panic!("identity");
        };
        let mut state = InstanceState {
            pid,
            token: identity.token,
            comm: identity.comm,
            image: "hello".into(),
            started: 1,
            payload: PathBuf::from("/tmp/minicontainer-run-test"),
        };
        let id = format!("i-{pid}");
        run.registered(&id, &state).unwrap();
        let dir = temp.0.join("run");
        private_directory(&dir).unwrap();
        let file = format!("{id}.state");
        atomic_record_file(&dir, &file, &state.encode()).unwrap();
        assert_eq!(records.active_instance(run.id()).unwrap(), Some(id.clone()));
        assert_eq!(
            records.registered_instance(run.id()).unwrap(),
            Some((id.clone(), state.clone()))
        );
        state.token += 1;
        atomic_record_file(&dir, &file, &state.encode()).unwrap();
        assert_eq!(records.active_instance(run.id()).unwrap(), None);
        assert_eq!(records.registered_instance(run.id()).unwrap(), None);
        state.token -= 1;
        state.image = "other-run".into();
        atomic_record_file(&dir, &file, &state.encode()).unwrap();
        assert_eq!(records.active_instance(run.id()).unwrap(), None);
        assert_eq!(records.registered_instance(run.id()).unwrap(), None);
        fs::remove_file(dir.join(&file)).unwrap();
        assert_eq!(records.registered_instance(run.id()).unwrap(), None);
    }

    // QEMUが終わって回収されずに残ったstateは停止用リンクに出さないが、
    // 記録IDの`stop`が回収できるよう登録としては返す。
    #[test]
    fn a_registration_left_by_a_dead_qemu_is_registered_but_not_active() {
        let temp = Temp::new();
        let records = RunRecords::open(&temp.0).unwrap();
        let mut run = records.begin().unwrap();
        let pid = std::process::id();
        let Probe::Found(identity) = probe_identity(pid) else {
            panic!("identity");
        };
        let state = InstanceState {
            pid,
            token: identity.token + 1,
            comm: identity.comm,
            image: "hello".into(),
            started: 1,
            payload: PathBuf::from("/tmp/minicontainer-run-test"),
        };
        let id = format!("i-{pid}");
        run.registered(&id, &state).unwrap();
        let dir = temp.0.join("run");
        private_directory(&dir).unwrap();
        atomic_record_file(&dir, &format!("{id}.state"), &state.encode()).unwrap();
        assert_eq!(records.active_instance(run.id()).unwrap(), None);
        assert_eq!(
            records.registered_instance(run.id()).unwrap(),
            Some((id, state))
        );
    }

    #[test]
    fn instance_link_is_private_bounded_and_optional() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let temp = Temp::new();
        let records = RunRecords::open(&temp.0).unwrap();
        let mut run = records.begin().unwrap();
        assert_eq!(records.instance(run.id()).unwrap(), None);
        assert_eq!(records.linked_instance(run.id()).unwrap(), None);
        let identity = InstanceState {
            pid: 123,
            token: 99,
            comm: "qemu".into(),
            image: "hello".into(),
            started: 1,
            payload: PathBuf::from("/tmp/minicontainer-run-test"),
        };
        assert!(run.registered("i-01", &identity).is_err());
        run.registered("i-123", &identity).unwrap();
        assert_eq!(
            records.instance(run.id()).unwrap().as_deref(),
            Some("i-123")
        );
        assert_eq!(
            records.linked_instance(run.id()).unwrap(),
            Some(identity.clone())
        );
        let link = run.root.join("instance");
        assert_eq!(
            fs::metadata(&link).unwrap().permissions().mode() & 0o777,
            0o600
        );
        fs::write(&link, vec![b'x'; 2049]).unwrap();
        assert!(records.instance(run.id()).is_err());
        assert!(records.linked_instance(run.id()).is_err());
        // owner専用で読めても、中身がstateでないリンクは無いことにしない。
        atomic_record_file(
            &run.root,
            "instance",
            b"minicontainer-instance-link-v1\nbroken\n",
        )
        .unwrap();
        assert!(records.instance(run.id()).is_err());
        assert!(records.linked_instance(run.id()).is_err());
        fs::remove_file(&link).unwrap();
        symlink("snapshot", &link).unwrap();
        assert!(records.instance(run.id()).is_err());
        assert!(records.linked_instance(run.id()).is_err());
    }

    // 確定した記録も、登録時に保存したstateを`record list`へ渡せる。
    // 停止用リンクとしては返さない。
    #[test]
    fn a_finished_record_keeps_its_linked_state() {
        let temp = Temp::new();
        let records = RunRecords::open(&temp.0).unwrap();
        let mut run = records.begin().unwrap();
        let state = InstanceState {
            pid: 123,
            token: 99,
            comm: "qemu".into(),
            image: "hello".into(),
            started: 7,
            payload: PathBuf::from("/tmp/minicontainer-run-test"),
        };
        run.registered("i-123", &state).unwrap();
        // 実際の登録はstateを`run/`へ書くので、停止用リンクの検査にはdirectoryが要る。
        private_directory(&temp.0.join("run")).unwrap();
        let id = finish(run);
        assert!(matches!(
            records.observe(&id).unwrap(),
            RecordedObservation::Finished(_)
        ));
        assert_eq!(records.linked_instance(&id).unwrap(), Some(state));
        assert_eq!(records.active_instance(&id).unwrap(), None);
        assert_eq!(records.registered_instance(&id).unwrap(), None);
    }

    #[test]
    fn missing_and_malformed_records_are_not_success() {
        let temp = Temp::new();
        let records = RunRecords::open(&temp.0).unwrap();
        assert!(records.observe("../../outside").is_err());
        assert!(records.observe("r-1-1-0").is_err());
        let run = records.begin().unwrap();
        let path = records.root.join(run.id()).join("snapshot");
        fs::write(&path, b"minicontainer-result-v99\n").unwrap();
        assert!(records.observe(run.id()).is_err());
    }

    #[test]
    fn identity_mismatch_cannot_confirm_a_pending_result() {
        let temp = Temp::new();
        let records = RunRecords::open(&temp.0).unwrap();
        let run = records.begin().unwrap();
        let mut snapshot = run.snapshot.clone();
        snapshot.comm.push_str("-mismatch");
        atomic_snapshot(&run.root, &snapshot).unwrap();
        assert_eq!(
            records.observe(run.id()).unwrap(),
            RecordedObservation::Unknown
        );
    }

    #[test]
    fn abandoned_handle_is_unknown_even_if_process_is_alive() {
        let temp = Temp::new();
        let records = RunRecords::open(&temp.0).unwrap();
        let run = records.begin().unwrap();
        let id = run.id().to_owned();
        drop(run);
        assert_eq!(records.observe(&id).unwrap(), RecordedObservation::Unknown);
    }

    #[test]
    fn interrupted_publish_keeps_the_previous_unconfirmed_snapshot() {
        let temp = Temp::new();
        let records = RunRecords::open(&temp.0).unwrap();
        let run = records.begin().unwrap();
        fs::write(
            run.root.join(".snapshot-interrupted"),
            b"incomplete guest result",
        )
        .unwrap();
        assert_eq!(
            records.observe(run.id()).unwrap(),
            RecordedObservation::Running
        );
        let snapshot = fs::read(run.root.join("snapshot")).unwrap();
        for length in 0..snapshot.len() {
            assert!(Snapshot::decode(&snapshot[..length]).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn records_and_logs_are_private_and_symlinks_are_rejected() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
        let temp = Temp::new();
        let records = RunRecords::open(&temp.0).unwrap();
        let run = records.begin().unwrap();
        assert_eq!(fs::metadata(&records.root).unwrap().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(&run.root).unwrap().mode() & 0o777, 0o700);
        for name in ["snapshot", "stdout.log", "stderr.log"] {
            assert_eq!(
                fs::metadata(run.root.join(name)).unwrap().mode() & 0o777,
                0o600
            );
        }
        let stdout = run.root.join("stdout.log");
        fs::remove_file(&stdout).unwrap();
        symlink(run.root.join("snapshot"), &stdout).unwrap();
        assert!(records.read_log(run.id(), RecordStream::Stdout).is_err());
        fs::set_permissions(&records.root, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(RunRecords::open(&temp.0).is_err());
    }

    #[test]
    fn supervisor_process_death_leaves_unknown_on_reopen() {
        let temp = Temp::new();
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "recording::tests::record_child", "--nocapture"])
            .env("MINICTR_RECORD_TEST_STORE", &temp.0)
            .status()
            .unwrap();
        assert!(status.success());
        let id = fs::read_to_string(temp.0.join("test-id")).unwrap();
        assert_eq!(
            RunRecords::open(&temp.0).unwrap().observe(&id).unwrap(),
            RecordedObservation::Unknown
        );
    }

    #[test]
    fn inherited_handle_cannot_abandon_another_owner_record() {
        let temp = Temp::new();
        let records = RunRecords::open(&temp.0).unwrap();
        let mut run = records.begin().unwrap();
        let id = run.id().to_owned();
        run.snapshot.pid += 1;
        assert!(
            run.push(&SessionEvent::Stdout(b"foreign".to_vec()))
                .is_err()
        );
        drop(run);
        assert_eq!(records.observe(&id).unwrap(), RecordedObservation::Running);
        assert!(
            records
                .read_log(&id, RecordStream::Stdout)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_different_boot_cannot_be_reported_running() {
        let temp = Temp::new();
        let records = RunRecords::open(&temp.0).unwrap();
        let mut run = records.begin().unwrap();
        run.snapshot.boot.push_str("-previous-boot");
        atomic_snapshot(&run.root, &run.snapshot).unwrap();
        assert_eq!(
            records.observe(run.id()).unwrap(),
            RecordedObservation::Unknown
        );
    }

    #[cfg(unix)]
    #[test]
    fn dead_supervisor_is_unknown_before_the_parent_reaps_it() {
        use std::process::Stdio;
        let temp = Temp::new();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "recording::tests::record_child", "--nocapture"])
            .env("MINICTR_RECORD_TEST_STORE", &temp.0)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut bytes = Vec::new();
        child
            .stdout
            .take()
            .unwrap()
            .read_to_end(&mut bytes)
            .unwrap();
        // EOFはdescriptor閉鎖だけを示す。reap前の終了状態を期限付きで待ち、
        // descriptor閉鎖とprocess終了の間をassertする競合を避ける。
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while matches!(probe_identity(child.id()), Probe::Found(identity) if identity.running)
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let id = fs::read_to_string(temp.0.join("test-id")).unwrap();
        let observed = RunRecords::open(&temp.0).unwrap().observe(&id);
        let status = child.wait().unwrap();
        assert!(status.success());
        assert_eq!(observed.unwrap(), RecordedObservation::Unknown);
    }

    /// QEMUを起動せずに、確定済みの記録を作る。
    fn finished(records: &RunRecords) -> String {
        finish(records.begin().unwrap())
    }

    /// QEMUを起動せずに、`run`の結果を終了code 0で確定させる。
    fn finish(mut run: RecordedRun) -> String {
        run.snapshot.result = Some(RecordedExit::Guest {
            code: 0,
            process_exits: Vec::new(),
        });
        atomic_snapshot(&run.root, &run.snapshot).unwrap();
        run.finalized = true;
        run.id().to_owned()
    }

    #[test]
    fn logs_are_read_from_an_offset_and_never_shrink() {
        let temp = Temp::new();
        let records = RunRecords::open(&temp.0).unwrap();
        let mut run = records.begin().unwrap();
        run.push(&SessionEvent::Stdout(b"hello\n".to_vec()))
            .unwrap();
        let id = run.id().to_owned();
        let tail = |offset| records.read_log_from(&id, RecordStream::Stdout, offset);
        assert_eq!(tail(0).unwrap(), b"hello\n");
        assert_eq!(tail(2).unwrap(), b"llo\n");
        assert!(tail(6).unwrap().is_empty());
        // logは追記しかされないので、既に読んだ位置より短いlogは壊れている。
        assert!(tail(7).is_err());
        assert!(tail(MAX_LOG + 1).is_err());
        assert!(
            records
                .read_log_from(&id, RecordStream::Stderr, 0)
                .unwrap()
                .is_empty()
        );
        assert!(records.may_write(&id).unwrap());

        // 確定した記録には監視役がもう書き込まない。
        let done = finished(&records);
        assert!(!records.may_write(&done).unwrap());
        assert!(records.may_write("r-1-2-3").is_err());
    }

    #[test]
    fn list_names_only_canonical_records_in_order() {
        let temp = Temp::new();
        let records = RunRecords::open(&temp.0).unwrap();
        let first = records.begin().unwrap();
        let second = records.begin().unwrap();
        for name in ["r-01-2-3", "notes", ".removing-junk", ".removing-r-1-2-3"] {
            fs::create_dir(records.root.join(name)).unwrap();
        }
        fs::write(records.root.join("r-7-8-9.tmp"), b"not a record").unwrap();
        let mut expected = vec![
            RecordEntry::Record(first.id().to_owned()),
            RecordEntry::Record(second.id().to_owned()),
            RecordEntry::Removing("r-1-2-3".to_owned()),
        ];
        expected.sort_by(|left, right| left.id().cmp(right.id()));
        assert_eq!(records.list().unwrap(), expected);
        assert!(records.contains(first.id()));
        assert!(!records.contains("r-1-2-3"));
        assert!(!records.contains("notes"));
    }

    #[test]
    fn finished_records_are_removed_and_an_interrupted_removal_finishes_on_retry() {
        let temp = Temp::new();
        let records = RunRecords::open(&temp.0).unwrap();
        let id = finished(&records);
        // 事前検査は消せると答えるだけで、記録には触れない。
        assert_eq!(records.check_remove(&id).unwrap(), Removal::Removed);
        assert!(records.contains(&id) && records.remains(&id));
        assert_eq!(records.remove(&id).unwrap(), Removal::Removed);
        assert_eq!(fs::read_dir(&records.root).unwrap().count(), 0);
        assert!(!records.remains(&id));
        assert_eq!(
            records.observe(&id).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            records.remove(&id).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );

        // renameの後、中身を消す前に止まった削除。IDからは外れ、listには削除途中として出る。
        let id = finished(&records);
        let removing = records.root.join(format!("{REMOVING_PREFIX}{id}"));
        fs::rename(records.root.join(&id), &removing).unwrap();
        assert!(records.observe(&id).is_err());
        assert_eq!(
            records.list().unwrap(),
            vec![RecordEntry::Removing(id.clone())]
        );
        assert_eq!(records.check_remove(&id).unwrap(), Removal::Removed);
        assert!(removing.is_dir());
        // 削除途中の記録はIDの名前には無いが、まだ残っている。
        assert!(!records.contains(&id) && records.remains(&id));
        assert_eq!(records.remove(&id).unwrap(), Removal::Removed);
        assert!(records.list().unwrap().is_empty());
        assert!(!removing.exists());
        assert!(!records.remains(&id));
    }

    #[test]
    fn records_without_a_live_supervisor_are_removed() {
        let temp = Temp::new();
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "recording::tests::record_child", "--nocapture"])
            .env("MINICTR_RECORD_TEST_STORE", &temp.0)
            .status()
            .unwrap();
        assert!(status.success());
        let lost = fs::read_to_string(temp.0.join("test-id")).unwrap();
        let records = RunRecords::open(&temp.0).unwrap();
        let abandoned = records.begin().unwrap().id().to_owned();
        let mut previous_boot = records.begin().unwrap();
        previous_boot.snapshot.boot.push_str("-previous-boot");
        atomic_snapshot(&previous_boot.root, &previous_boot.snapshot).unwrap();
        for id in [lost, abandoned, previous_boot.id().to_owned()] {
            assert_eq!(records.observe(&id).unwrap(), RecordedObservation::Unknown);
            assert!(!records.may_write(&id).unwrap());
            assert_eq!(records.check_remove(&id).unwrap(), Removal::Removed);
            assert_eq!(records.remove(&id).unwrap(), Removal::Removed);
            assert!(records.observe(&id).is_err());
        }
        assert!(records.list().unwrap().is_empty());
    }

    #[test]
    fn running_records_and_live_instance_links_are_kept() {
        let temp = Temp::new();
        let records = RunRecords::open(&temp.0).unwrap();
        let run = records.begin().unwrap();
        assert!(records.may_write(run.id()).unwrap());
        assert_eq!(records.check_remove(run.id()).unwrap(), Removal::Running);
        assert_eq!(records.remove(run.id()).unwrap(), Removal::Running);
        assert_eq!(
            records.observe(run.id()).unwrap(),
            RecordedObservation::Running
        );

        // 監視役を失っても、QEMUのstateと照合できる停止用リンクが有効な間は消さない。
        let mut linked = records.begin().unwrap();
        let pid = std::process::id();
        let Probe::Found(identity) = probe_identity(pid) else {
            panic!("identity");
        };
        let state = InstanceState {
            pid,
            token: identity.token,
            comm: identity.comm,
            image: "hello".into(),
            started: 1,
            payload: PathBuf::from("/tmp/minicontainer-run-test"),
        };
        let instance = format!("i-{pid}");
        linked.registered(&instance, &state).unwrap();
        let dir = temp.0.join("run");
        private_directory(&dir).unwrap();
        let file = format!("{instance}.state");
        atomic_record_file(&dir, &file, &state.encode()).unwrap();
        let id = linked.id().to_owned();
        drop(linked);
        assert_eq!(records.observe(&id).unwrap(), RecordedObservation::Unknown);
        // 監視役はもう書き込まないが、停止用リンクがあるので消さない。
        assert!(!records.may_write(&id).unwrap());
        assert_eq!(
            records.check_remove(&id).unwrap(),
            Removal::LiveInstance(instance.clone())
        );
        assert_eq!(
            records.remove(&id).unwrap(),
            Removal::LiveInstance(instance)
        );
        assert!(records.contains(&id));
        // `stop`がstateを回収した後は消せる。
        fs::remove_file(dir.join(file)).unwrap();
        assert_eq!(records.remove(&id).unwrap(), Removal::Removed);
    }

    #[cfg(unix)]
    #[test]
    fn corrupt_records_bad_ids_and_symlinks_are_not_removed() {
        use std::os::unix::fs::symlink;
        let temp = Temp::new();
        let records = RunRecords::open(&temp.0).unwrap();
        for id in ["../../outside", "r-01-2-3", "i-12", ""] {
            assert!(records.check_remove(id).is_err(), "{id}");
            assert!(records.remove(id).is_err(), "{id}");
            assert!(!records.remains(id), "{id}");
        }
        let id = records.begin().unwrap().id().to_owned();
        fs::write(
            records.root.join(&id).join("snapshot"),
            b"minicontainer-result-v99\n",
        )
        .unwrap();
        assert!(records.check_remove(&id).is_err());
        assert!(records.remove(&id).is_err());
        assert!(records.root.join(&id).is_dir());

        // 削除途中の名前がsymlinkなら辿らずに拒否する。
        let outside = Temp::new();
        fs::create_dir(&outside.0).unwrap();
        fs::write(outside.0.join("kept"), b"kept").unwrap();
        symlink(
            &outside.0,
            records.root.join(format!("{REMOVING_PREFIX}r-9-9-9")),
        )
        .unwrap();
        assert!(records.check_remove("r-9-9-9").is_err());
        assert!(records.remove("r-9-9-9").is_err());
        assert!(outside.0.join("kept").exists());
    }

    #[test]
    fn record_child() {
        if let Some(path) = std::env::var_os("MINICTR_RECORD_TEST_STORE") {
            let store = PathBuf::from(path);
            let run = RunRecords::open(&store).unwrap().begin().unwrap();
            fs::write(store.join("test-id"), run.id()).unwrap();
            // destructorを通さず監視役だけが終了する経路を再現する。
            std::process::exit(0);
        }
    }
}
