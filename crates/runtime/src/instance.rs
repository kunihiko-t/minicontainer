//! `<store root>/run/` 以下のinstance state file。
//!
//! 一つのrunはQEMU起動直後に一つの`<id>.state` fileを作り、通常経路では
//! 終了時に削除する。host crashで残ったfileは`minictr ps`がlive/stale/
//! corruptとして表示する。pid単体では再利用後の別processと区別できない
//! ため、記録時のprocess開始tokenとcomm名の照合をlivenessに使う。

use std::{
    error::Error,
    ffi::OsStr,
    fmt, fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// state fileのversion行。先頭が一致しないfileはcorruptとして扱う。
const STATE_VERSION: &[u8] = b"minicontainer-state-v1\n";
/// instance file名の接頭辞。
pub(crate) const INSTANCE_PREFIX: &str = "i-";
/// instance file名の接尾辞。
pub(crate) const STATE_SUFFIX: &str = ".state";
/// image labelの上限byte数。
const MAX_IMAGE_LEN: usize = 128;
/// comm名の上限byte数。kernelの`comm`は15byteへ切り詰められるため、
/// これを超える記録は手作りのfileだけでありcorruptとして扱う。
const MAX_COMM_LEN: usize = 64;
/// payload pathの上限byte数。
const MAX_PAYLOAD_LEN: usize = 1024;
/// 10進で書いたu32とu64の最大の桁数。
const U32_DIGITS: usize = u32::MAX.ilog10() as usize + 1;
const U64_DIGITS: usize = u64::MAX.ilog10() as usize + 1;
/// state fileの上限。version行と、各fieldが上限の長さを持つ6行の合計であり、
/// `register`が書けるstateはすべてこれに収まる。
const MAX_STATE_LEN: u64 = (STATE_VERSION.len()
    + "pid=\n".len()
    + U32_DIGITS
    + "token=\n".len()
    + U64_DIGITS
    + "comm=\n".len()
    + MAX_COMM_LEN
    + "image=\n".len()
    + MAX_IMAGE_LEN
    + "started=\n".len()
    + U64_DIGITS
    + "payload=\n".len()
    + MAX_PAYLOAD_LEN) as u64;
/// atomic書き込みの一時file名が衝突したときの再試行回数。
const TEMP_CREATE_ATTEMPTS: usize = 8;
/// kernelがprocessの`comm`へ保持するbyte数の上限 (TASK_COMM_LEN-1)。spawn
/// したprogram名はこの長さへ切り詰められてexec完了の確認値になる。
const KERNEL_COMM_LEN: usize = 15;
/// `register`がchildのexec完了を待つ上限。fork直後のchildは親のcommを
/// 引き継ぐため、exec前にidentityを記録すると消える名前を残すことになる。
const EXEC_PROBE_BUDGET: Duration = Duration::from_secs(2);
/// `status_of`がtransientな読み取り失敗を許す上限。exec途中のprocessは
/// 一瞬だけidentityを読めないため、即座にstaleへ倒さない。
const STATUS_PROBE_BUDGET: Duration = Duration::from_millis(250);
/// identity probeの再試行間隔。
const PROBE_INTERVAL: Duration = Duration::from_millis(1);

static NEXT_TEMP_FILE: AtomicU64 = AtomicU64::new(0);

/// 起動時に確定するinstance identityの記録。
///
/// `pid`単体は再利用で別processを指し得るため、`token` (process開始時刻の
/// opaque値) と`comm`で同じprocessかを照合する。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceState {
    /// QEMU childのPID。
    pub pid: u32,
    /// 記録時のprocess開始token。0は未対応platformで識別不能を表す。
    pub token: u64,
    /// 記録時に観測したcomm名。
    pub comm: String,
    /// `ps`のIMAGE列に出す呼び出し側label。
    pub image: String,
    /// state作成時点のunix epoch秒。`ps`のAGE列の起点。
    pub started: u64,
    /// run用に作られたpayload一時directory。`stop`が回収する対象であり、
    /// `minicontainer-run-*`のbasenameとTMPDIR直下という形状を検査して
    /// からでないと削除に使えない。
    pub payload: PathBuf,
}

/// `minictr ps`が表示する一行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstanceRow {
    /// parseできたstate。`status`はpid+token+commの照合結果。
    Known {
        /// file名のstem。instanceの公開名。
        id: String,
        /// 記録されたstate。
        state: InstanceState,
        /// pid identity照合の結果。
        status: InstanceStatus,
    },
    /// 上限超過・不正bytes・version不一致のfile。`id`だけは表示できる。
    Corrupt {
        /// file名のstem。
        id: String,
    },
}

/// 記録されたprocessが今も同じprocessとして生きているか。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstanceStatus {
    /// pidが生存し、tokenとcommが記録と一致した。
    Live,
    /// pidが死亡したか、再利用された別processだった。
    Stale,
}

impl InstanceStatus {
    /// `ps`のSTATE列の文字列。
    pub const fn name(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Stale => "stale",
        }
    }
}

/// instance state directory操作の失敗。
#[derive(Debug)]
pub enum InstanceError {
    /// state directoryまたはそのrootがsymlinkか不正な種類のfileだった。
    UnsafePath,
    /// image labelが上限を超えるかstate fileに書けない文字を含む。
    UnsafeImage,
    /// 記録対象のprocessを識別できなかった。死亡済みか、identityを取得
    /// できないplatformである。
    UnverifiableProcess,
    /// state fileやdirectoryの読み書きに失敗した。
    Io(io::Error),
}

impl fmt::Display for InstanceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsafePath => write!(formatter, "instance state path is unsafe"),
            Self::UnsafeImage => write!(formatter, "instance image label is unsafe"),
            Self::UnverifiableProcess => {
                write!(formatter, "instance process cannot be identified")
            }
            Self::Io(error) => write!(formatter, "instance state io failed: {error}"),
        }
    }
}

impl Error for InstanceError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for InstanceError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// 一つのrunが登録したinstance fileのhandle。cleanupで消す対象を保持する。
#[derive(Debug)]
pub struct InstanceHandle {
    /// file名のstem。`ps`のINSTANCE列に出る公開名。
    id: String,
    path: PathBuf,
    state: InstanceState,
}

impl InstanceHandle {
    /// 登録時のidentity。現在のPIDが別runへ再利用されても変わらない。
    pub fn state(&self) -> &InstanceState {
        &self.state
    }
    /// instanceの公開名。
    pub fn id(&self) -> &str {
        &self.id
    }
}

/// `<store root>/run/` に開いたinstance state directory。
///
/// 作成時にrootとdirectoryのsymlinkを拒否し、canonical pathがstore root内
/// に留まることを確認する。書き込みは一時file+renameでatomicに行い、list
/// はupdate途中のtorn readを観測しない。
#[derive(Debug)]
pub struct InstanceDir {
    root: PathBuf,
}

impl InstanceDir {
    /// store rootの`run/`を開く。無ければowner専用 (unix: 0700) で作る。
    ///
    /// rootと`run/`のsymlinkを拒否し、canonical pathがcanonical化した
    /// store rootの内側に留まることだけを受理する。
    pub fn open(store_root: &Path) -> Result<Self, InstanceError> {
        let root_meta = match fs::symlink_metadata(store_root) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                fs::create_dir_all(store_root)?;
                fs::symlink_metadata(store_root)?
            }
            Err(error) => return Err(error.into()),
        };
        if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
            return Err(InstanceError::UnsafePath);
        }
        let confined_root = fs::canonicalize(store_root)?;
        let root = store_root.join("run");
        match fs::symlink_metadata(&root) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(InstanceError::UnsafePath);
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                create_private_dir(&root)?;
            }
            Err(error) => return Err(error.into()),
        }
        let canonical = fs::canonicalize(&root)?;
        if !canonical.starts_with(&confined_root) {
            return Err(InstanceError::UnsafePath);
        }
        Ok(Self { root: canonical })
    }

    /// `pid`のprocessを記録し、公開名を持つhandleを返す。
    ///
    /// `program`はspawn時に指定した実行fileのpathまたは名前であり、その
    /// basename (kernelが15byteへ切り詰めた値) がcommに現れるまでprobeを
    /// 繰り返す。fork直後のchildはexec完了まで親のcommを引き継ぐため、
    /// この確認を省くと消えてしまう名前を記録して永久にstaleと誤判定する。
    ///
    /// `payload`はこのrun用の一時directoryであり、後の`stop`が回収対象を
    /// 知るために記録する。改行を含む・非UTF-8・相対path・1,024 byteを
    /// 超えるpathはstate fileへ書けないため`UnsafePath`で拒否する。
    ///
    /// process identityを取得できないplatform、既に死亡したprocess、期限
    /// 内に期待するcommへexecしなかったprocessは`UnverifiableProcess`で
    /// 拒否する。fileはatomicに置き換わるため、再利用されたpidのstale
    /// fileは新しい記録で上書きされる。
    pub fn register(
        &self,
        image: &str,
        pid: u32,
        program: &OsStr,
        payload: &Path,
    ) -> Result<InstanceHandle, InstanceError> {
        validate_image(image)?;
        let payload_text = payload.to_str().filter(|text| !text.contains('\n'));
        let payload = payload_text
            .and_then(validate_payload)
            .ok_or(InstanceError::UnsafePath)?;
        let expected = expected_comm(program).ok_or(InstanceError::UnverifiableProcess)?;
        let deadline = Instant::now() + EXEC_PROBE_BUDGET;
        let identity = loop {
            match probe_identity(pid) {
                Probe::Found(identity) if identity.comm.as_bytes() == expected => break identity,
                // exec前の親名や別名へのexecは待ち続ける。死亡やprobe失敗
                // と区別するため、Goneだけを即座の失敗にする。
                Probe::Found(_) | Probe::Transient => {
                    if Instant::now() >= deadline {
                        return Err(InstanceError::UnverifiableProcess);
                    }
                    thread::sleep(PROBE_INTERVAL);
                }
                Probe::Gone => return Err(InstanceError::UnverifiableProcess),
            }
        };
        if identity.token == 0 {
            return Err(InstanceError::UnverifiableProcess);
        }
        let state = InstanceState {
            pid,
            token: identity.token,
            comm: identity.comm,
            image: image.to_owned(),
            started: epoch_secs(),
            payload,
        };
        let id = format!("{INSTANCE_PREFIX}{pid}");
        let path = self.root.join(format!("{id}{STATE_SUFFIX}"));
        let _lock = self.lock_state_changes()?;
        atomic_write(&path, &state.encode())?;
        Ok(InstanceHandle { id, path, state })
    }

    /// 自分が登録した世代だけを消す。欠落・別世代への置換は成功として扱う。
    pub fn unregister(&self, handle: &InstanceHandle) -> Result<(), InstanceError> {
        if self.state_path(handle.id()).as_ref() != Some(&handle.path) {
            return Err(InstanceError::UnsafePath);
        }
        self.remove_state(handle.id(), handle.state())
    }

    /// state fileを一覧する。更新中のfileもrename済みの完全な内容だけを
    /// 読み、listの途中で消えたfileは結果から省く。
    pub fn list(&self) -> Result<Vec<InstanceRow>, InstanceError> {
        let mut rows = Vec::new();
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if !name.starts_with(INSTANCE_PREFIX) || !name.ends_with(STATE_SUFFIX) {
                continue;
            }
            // 公開名は`i-<pid>`で、file名から`.state`を除いた部分である。
            let id = name[..name.len() - STATE_SUFFIX.len()].to_owned();
            if let Some(row) = read_row(id, &entry.path())? {
                rows.push(row);
            }
        }
        rows.sort_by(|left, right| row_id(left).cmp(row_id(right)));
        Ok(rows)
    }

    /// 一つのinstance idのstate fileを読む。登録のないid、`i-<pid>`の
    /// 形を持たないid、listとの間で消えたfileは`None`であり、corruptな
    /// fileは`Corrupt`行として返す。
    pub fn lookup(&self, id: &str) -> Result<Option<InstanceRow>, InstanceError> {
        let Some(path) = self.state_path(id) else {
            return Ok(None);
        };
        read_row(id.to_owned(), &path)
    }

    /// idが`i-<pid>`のcanonicalな形を持つときだけstate fileのpathを返す。
    /// この形以外のfile名はinstance stateとして存在し得ないため、lookup
    /// の対象にもpath escapeの入口にもならない。
    pub(crate) fn state_path(&self, id: &str) -> Option<PathBuf> {
        let digits = id.strip_prefix(INSTANCE_PREFIX)?;
        if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        // `i-042`やu32に収まらない値はcanonicalなidではない。
        let pid = digits.parse::<u32>().ok()?;
        if id != format!("{INSTANCE_PREFIX}{pid}") {
            return None;
        }
        Some(self.root.join(format!("{id}{STATE_SUFFIX}")))
    }

    /// 停止前に読んだ世代だけを消し、後から登録された記録は保持する。
    pub(crate) fn remove_state(
        &self,
        id: &str,
        expected: &InstanceState,
    ) -> Result<(), InstanceError> {
        let Some(path) = self.state_path(id) else {
            return Ok(());
        };
        let _lock = self.lock_state_changes()?;
        match read_state_bytes(&path) {
            Ok(bytes) if bytes == expected.encode() => {}
            Ok(_) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        }
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    /// renameと比較・削除を同じlockで直列化する。lock fileはrenameしない。
    fn lock_state_changes(&self) -> Result<fs::File, InstanceError> {
        let mut options = fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let file = options.open(self.root.join(".state.lock"))?;
        if !file.metadata()?.is_file() {
            return Err(InstanceError::UnsafePath);
        }
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd as _;
            loop {
                // SAFETY: file owns this descriptor; closing it releases the advisory lock.
                if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
                    break;
                }
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error.into());
                }
            }
        }
        Ok(file)
    }
}

/// 一つのstate fileを行へ読み上げる。fileが無い・読み取り中に消えた場合は
/// `None`、symlinkや上限超過・parse不能は`Corrupt`行として返す。
pub(crate) fn read_row(id: String, path: &Path) -> Result<Option<InstanceRow>, InstanceError> {
    let bytes = match read_state_bytes(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Ok(Some(InstanceRow::Corrupt { id })),
    };
    Ok(Some(match InstanceState::parse(&bytes) {
        Some(state) => InstanceRow::Known {
            id,
            status: status_of(&state),
            state,
        },
        None => InstanceRow::Corrupt { id },
    }))
}

fn read_state_bytes(path: &Path) -> io::Result<Vec<u8>> {
    let check = |metadata: fs::Metadata| {
        if !metadata.is_file() || metadata.len() > MAX_STATE_LEN {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid instance state file",
            ))
        } else {
            Ok(())
        }
    };
    check(fs::symlink_metadata(path)?)?;
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    check(file.metadata()?)?;
    let mut bytes = Vec::new();
    file.take(MAX_STATE_LEN + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_STATE_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "instance state exceeds the largest valid state",
        ));
    }
    Ok(bytes)
}

fn row_id(row: &InstanceRow) -> &str {
    match row {
        InstanceRow::Known { id, .. } | InstanceRow::Corrupt { id } => id,
    }
}

/// 記録と現在のprocess identityを照合する。pidが生存しtoken (開始時刻) と
/// commが記録と一致するprocessだけがliveであり、死亡も再利用もstaleである。
/// exec途中のprocessは一瞬identityを読めないため、transientな失敗は短く
/// 再試行してからstaleへ倒す。
pub(crate) fn status_of(state: &InstanceState) -> InstanceStatus {
    let deadline = Instant::now() + STATUS_PROBE_BUDGET;
    loop {
        match probe_identity(state.pid) {
            Probe::Found(current) => {
                break if current.running
                    && state.token != 0
                    && current.token == state.token
                    && current.comm == state.comm
                {
                    InstanceStatus::Live
                } else {
                    InstanceStatus::Stale
                };
            }
            Probe::Gone => break InstanceStatus::Stale,
            Probe::Transient => {
                if Instant::now() >= deadline {
                    break InstanceStatus::Stale;
                }
                thread::sleep(PROBE_INTERVAL);
            }
        }
    }
}

/// `ps`のIMAGE列のlabelとして書ける文字列かを検査する。改行や`=`を含む
/// 値は行形式を壊すため拒否する。
fn validate_image(image: &str) -> Result<(), InstanceError> {
    let safe = !image.is_empty()
        && image.len() <= MAX_IMAGE_LEN
        && image
            .bytes()
            .all(|byte| matches!(byte, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b':' | b'/'));
    if safe {
        Ok(())
    } else {
        Err(InstanceError::UnsafeImage)
    }
}

fn epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// state fileの`payload=`行に書けるpathかを検査する。絶対pathで上限内で
/// あることだけを要求し、実際に削除してよいかの判断は`stop`がbasenameと
/// 親dirで別途行う。
fn validate_payload(text: &str) -> Option<PathBuf> {
    if text.is_empty() || text.len() > MAX_PAYLOAD_LEN {
        return None;
    }
    let path = PathBuf::from(text);
    path.is_absolute().then_some(path)
}

impl InstanceState {
    /// canonical text形式へ書き出す。行の順序はparse側が要求する順序と
    /// 常に一致する。
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(STATE_VERSION);
        bytes.extend_from_slice(format!("pid={}\n", self.pid).as_bytes());
        bytes.extend_from_slice(format!("token={}\n", self.token).as_bytes());
        bytes.extend_from_slice(format!("comm={}\n", self.comm).as_bytes());
        bytes.extend_from_slice(format!("image={}\n", self.image).as_bytes());
        bytes.extend_from_slice(format!("started={}\n", self.started).as_bytes());
        bytes.extend_from_slice(format!("payload={}\n", self.payload.to_string_lossy()).as_bytes());
        bytes
    }

    /// canonical text形式をparseする。version行とfieldの順序・必須性に
    /// 一致しない入力はすべて`None`であり、corruptとして扱われる。
    pub(crate) fn parse(bytes: &[u8]) -> Option<Self> {
        let rest = bytes.strip_prefix(STATE_VERSION)?;
        let mut lines = rest.split(|byte| *byte == b'\n');
        let pid = parse_field(lines.next(), b"pid=", |text| text.parse::<u32>().ok())?;
        let token = parse_field(lines.next(), b"token=", |text| text.parse::<u64>().ok())?;
        let comm = parse_field(lines.next(), b"comm=", |text| {
            (!text.is_empty() && text.len() <= MAX_COMM_LEN).then(|| text.to_owned())
        })?;
        let image = parse_field(lines.next(), b"image=", |text| {
            validate_image(text).ok().map(|()| text.to_owned())
        })?;
        let started = parse_field(lines.next(), b"started=", |text| text.parse::<u64>().ok())?;
        let payload = parse_field(lines.next(), b"payload=", validate_payload)?;
        // 最後の改行の後に残るもの、または余分な行は受け付けない。
        if lines.next() != Some(b"") || lines.next().is_some() {
            return None;
        }
        Some(Self {
            pid,
            token,
            comm,
            image,
            started,
            payload,
        })
    }
}

fn parse_field<'a, T>(
    line: Option<&'a [u8]>,
    prefix: &[u8],
    parse: impl FnOnce(&'a str) -> Option<T>,
) -> Option<T> {
    let value = line
        .and_then(|line| line.strip_prefix(prefix))
        .and_then(|value| std::str::from_utf8(value).ok())?;
    parse(value)
}

/// 同じpidのprocessを再利用と区別するための記録。
pub(crate) struct ProcessIdentity {
    /// 監視記録だけが使う終了済み判定。既存state v1のlive/stale規則は変えない。
    pub(crate) running: bool,
    /// process開始時刻のopaque値。単位はplatformごとに異なり、同じplatform
    /// の記録どうしの一致だけを見る。
    pub(crate) token: u64,
    /// 実行file名。kernelが15byteへ切り詰めた値。
    pub(crate) comm: String,
}

/// identity probe一回分の結果。
pub(crate) enum Probe {
    /// pidが存在し、identityを読めた。
    Found(ProcessIdentity),
    /// pidのprocessは存在しない。再試行しても回復しない。
    Gone,
    /// pidは存在するが一時的に読めなかった。exec途中のprocessはkernel内部
    /// の再構成で一瞬identityを返せないため、短い再試行で回復し得る。
    Transient,
}

/// spawnしたprogramのexec完了時にcommへ現れる期待値。basenameをkernelの
/// 上限である15 byteへ切り詰めたもの。
fn expected_comm(program: &OsStr) -> Option<&[u8]> {
    let name = Path::new(program).file_name()?;
    let bytes = name.as_encoded_bytes();
    Some(&bytes[..KERNEL_COMM_LEN.min(bytes.len())])
}

/// identityの一回分の読み取り。読めなかった理由は呼び出し側がpidの生死で
/// 分けるため、失敗は`None`に畳む。
pub(crate) fn probe_identity(pid: u32) -> Probe {
    match platform_identity(pid) {
        Some(identity) => Probe::Found(identity),
        // 読み取り失敗がexec途中のtransientか本当の死亡かはpidの存在で
        // 決める。`kill(pid, 0)`のESRCHだけが確実な不在である。
        None if process_exists(pid) => Probe::Transient,
        None => Probe::Gone,
    }
}

/// pidのprocessが存在するか。`kill(pid, 0)`はsignalを送らず存否だけを
/// 返し、ESRCHが不存在、成功とEPERMが存在を示す。
#[cfg(unix)]
pub(crate) fn process_exists(pid: u32) -> bool {
    // `kill`は0を自分のprocess group、負の値をgroupか全processとして読む。
    // 0とpid_tで負になる値は一つのprocessを指さないため、存在しないとする。
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pid == 0 {
        return false;
    }
    // SAFETY: signal 0は配送されず、pidの存否確認だけに使う。
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

#[cfg(not(unix))]
pub(crate) fn process_exists(_pid: u32) -> bool {
    false
}

#[cfg(target_os = "macos")]
fn platform_identity(pid: u32) -> Option<ProcessIdentity> {
    use std::mem::MaybeUninit;
    let mut info = MaybeUninit::<libc::proc_bsdinfo>::uninit();
    // SAFETY: `proc_pidinfo`は成功時に`info`をsize_of分だけ初期化する。
    // 戻り値が構造体サイズと一致しなければ初期化を仮定しない。
    // PROC_PIDTBSDINFOのarg=1でzombieも検索する。0では終了済みのPIDが
    // ESRCHになり、signal 0には存在するためTransientと誤認してしまう。
    let written = unsafe {
        libc::proc_pidinfo(
            pid as libc::pid_t,
            libc::PROC_PIDTBSDINFO,
            1,
            info.as_mut_ptr().cast::<libc::c_void>(),
            std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int,
        )
    };
    if written as usize != std::mem::size_of::<libc::proc_bsdinfo>() {
        return None;
    }
    // SAFETY: 戻り値の検査で初期化済みを確認した。
    let info = unsafe { info.assume_init() };
    // `pbi_comm`はNUL終端の実行file名。ASCIIだけを仮定し、NULまでを取る。
    let comm: String = info
        .pbi_comm
        .iter()
        .take_while(|byte| **byte != 0)
        .map(|byte| (*byte as u8) as char)
        .collect();
    Some(ProcessIdentity {
        running: info.pbi_status != libc::SZOMB,
        token: info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
        comm,
    })
}

#[cfg(target_os = "linux")]
fn platform_identity(pid: u32) -> Option<ProcessIdentity> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // comm (field 2) は空白や括弧を含み得るため、最後の`)`までを名前として
    // 取り、その後の空白区切りfieldとして数える。starttimeはfield 22であり、
    // `)`の後ではindex 19 (field 3起点) に来る。
    let open = stat.find('(')?;
    let close = stat.rfind(')')?;
    let comm = stat.get(open + 1..close)?.to_owned();
    let state = stat.get(close + 2..)?.split_whitespace().next()?;
    let starttime = stat
        .get(close + 2..)?
        .split_whitespace()
        .nth(19)?
        .parse::<u64>()
        .ok()?;
    Some(ProcessIdentity {
        running: !matches!(state, "Z" | "X" | "x"),
        token: starttime,
        comm,
    })
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
fn platform_identity(pid: u32) -> Option<ProcessIdentity> {
    let _ = pid;
    // process開始時刻を取得できないplatformではpid再利用を識別できないため、
    // 記録もlive判定も行わない。
    None
}

#[cfg(not(unix))]
fn platform_identity(_pid: u32) -> Option<ProcessIdentity> {
    None
}

/// `run/`をowner専用で作る。
fn create_private_dir(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(path)
}

/// 一時fileへ書いてrenameし、listが部分書き込みを観測しないようにする。
fn atomic_write(destination: &Path, bytes: &[u8]) -> io::Result<()> {
    let directory = destination.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "atomic destination has no parent directory",
        )
    })?;

    for _ in 0..TEMP_CREATE_ATTEMPTS {
        let sequence = NEXT_TEMP_FILE.fetch_add(1, Ordering::Relaxed);
        let temporary = directory.join(format!(
            ".minicontainer-state-{}-{sequence}",
            std::process::id()
        ));
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            // 通常umaskでも再接続のprivate検証を満たす。作成時から他ownerへ公開しない。
            options.mode(0o600);
        }
        let mut file = match options.open(&temporary) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        };

        let write_result = file.write_all(bytes).and_then(|()| file.sync_all());
        drop(file);
        if let Err(error) = write_result {
            let _ = fs::remove_file(&temporary);
            return Err(error);
        }
        if let Err(error) = fs::rename(&temporary, destination) {
            let _ = fs::remove_file(&temporary);
            return Err(error);
        }
        return Ok(());
    }

    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate a unique atomic temporary file",
    ))
}

#[cfg(test)]
mod tests {
    use super::{
        InstanceDir, InstanceError, InstanceRow, InstanceState, InstanceStatus, MAX_STATE_LEN,
        STATE_SUFFIX,
    };
    use std::{
        env,
        ffi::OsStr,
        fs,
        path::{Path, PathBuf},
        process::{Child, Command, Stdio},
        sync::atomic::{AtomicU64, Ordering},
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };

    const HELPER_ENV: &str = "MINICONTAINER_INSTANCE_HELPER";
    static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

    // Runs in a fresh copy of this test binary as a long-lived sleeper.
    #[test]
    #[ignore]
    fn instance_helper() {
        match env::var(HELPER_ENV).as_deref() {
            Ok("sleep") => std::thread::sleep(Duration::from_secs(30)),
            #[cfg(unix)]
            Ok("fifo-state") => {
                use std::os::unix::ffi::OsStrExt as _;
                let root = TempRoot(PathBuf::from(
                    env::var_os("MINICONTAINER_FIFO_STORE").unwrap(),
                ));
                let dir = open_dir(&root);
                let path = root.0.join("run/i-12345.state");
                let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
                // SAFETY: name is NUL terminated and belongs to this test's scratch directory.
                assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
                assert!(matches!(
                    dir.list().unwrap().as_slice(),
                    [InstanceRow::Corrupt { .. }]
                ));
                assert!(matches!(
                    dir.lookup("i-12345").unwrap(),
                    Some(InstanceRow::Corrupt { .. })
                ));
                assert!(matches!(
                    dir.stop("i-12345", Duration::ZERO),
                    Err(crate::StopError::Corrupt(_))
                ));
                assert!(path.exists(), "a corrupt state must not be deleted");
            }
            #[cfg(unix)]
            Ok("private-state") => {
                use crate::OutputSink as _;
                use std::os::unix::fs::PermissionsExt as _;
                let root = TempRoot::create();
                let mask = u32::from_str_radix(&env::var("MINICONTAINER_STATE_UMASK").unwrap(), 8)
                    .unwrap();
                // umaskはこのhelper processだけで変更し、親の並行testへ影響させない。
                unsafe {
                    libc::umask(mask as libc::mode_t);
                }
                let dir = open_dir(&root);
                let handle = dir
                    .register(
                        "hello",
                        std::process::id(),
                        helper_program().as_os_str(),
                        &payload_dir(),
                    )
                    .unwrap();
                let records = crate::RunRecords::open(&root.0).unwrap();
                let mut run = records.begin().unwrap();
                run.registered(handle.id(), handle.state()).unwrap();
                let state_path = dir.state_path(handle.id()).unwrap();
                let mode = fs::metadata(&state_path).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600, "state mode under umask {mask:o}");
                assert_eq!(
                    records.observe(run.id()).unwrap(),
                    crate::RecordedObservation::Running
                );
                assert_eq!(
                    records.active_instance(run.id()).unwrap().as_deref(),
                    Some(handle.id())
                );
                // 公開permissionへ変更されたstateは従来どおり拒否する。
                fs::set_permissions(&state_path, fs::Permissions::from_mode(0o644)).unwrap();
                assert_eq!(
                    records.active_instance(run.id()).unwrap_err().kind(),
                    std::io::ErrorKind::InvalidData
                );
                dir.unregister(&handle).unwrap();
            }
            mode => panic!("unknown instance helper mode: {mode:?}"),
        }
    }

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn create() -> Self {
            let sequence = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
            let root = env::temp_dir().join(format!(
                "minicontainer-instance-{}-{sequence}",
                std::process::id()
            ));
            fs::create_dir_all(&root).expect("a scratch root must be creatable");
            Self(root)
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn open_dir(root: &TempRoot) -> InstanceDir {
        InstanceDir::open(&root.0).expect("a scratch store root must open")
    }

    fn now_secs() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("the clock must be after the epoch")
            .as_secs()
    }

    /// sleeperがspawnするprogram (このtest binary自身) のpath。`register`
    /// はexec完了をcomm名で確認するため、呼び出し側がspawn時のprogramを
    /// そのまま渡す必要がある。
    fn helper_program() -> PathBuf {
        env::current_exe().expect("the test binary path must exist")
    }

    /// state fileへ記録するpayload dirの形だけを持つpath。registerは中身を
    /// 見ずtextとして書くだけなので、実在しなくてよい。
    fn payload_dir() -> PathBuf {
        env::temp_dir().join("minicontainer-run-test-0")
    }

    fn spawn_sleeper() -> Child {
        Command::new(env::current_exe().expect("the test binary path must exist"))
            .args([
                "--ignored",
                "--exact",
                "instance::tests::instance_helper",
                "--nocapture",
            ])
            .env(HELPER_ENV, "sleep")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("the sleeper helper must spawn")
    }

    /// 通常・寛容・厳格umaskでも、実registerからのstateを安全に再接続できる。
    #[test]
    #[cfg(unix)]
    fn registered_state_is_private_and_observable_independent_of_umask() {
        for mask in ["022", "000", "077"] {
            let output = Command::new(helper_program())
                .args([
                    "--ignored",
                    "--exact",
                    "instance::tests::instance_helper",
                    "--nocapture",
                ])
                .env(HELPER_ENV, "private-state")
                .env("MINICONTAINER_STATE_UMASK", mask)
                .stdin(Stdio::null())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "umask {mask}: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    // Catches a canonical state file failing to round-trip: fields must come
    // back byte-identical through encode and parse.
    #[test]
    fn state_round_trips_through_canonical_text() {
        let state = InstanceState {
            pid: 4242,
            token: 9_999_999,
            comm: "qemu-system-ris".to_owned(),
            image: "hello".to_owned(),
            started: 1_726_531_200,
            payload: PathBuf::from("/tmp/minicontainer-run-4242-0"),
        };

        let text = String::from_utf8(state.encode()).unwrap();
        assert_eq!(
            text,
            "minicontainer-state-v1\npid=4242\ntoken=9999999\ncomm=qemu-system-ris\nimage=hello\nstarted=1726531200\npayload=/tmp/minicontainer-run-4242-0\n"
        );
        assert_eq!(InstanceState::parse(text.as_bytes()), Some(state));
    }

    // Catches the parser accepting hand-edited or torn files: any deviation
    // from the canonical shape is a rejection, not a guess.
    #[test]
    fn state_parse_rejects_any_deviation() {
        let good = InstanceState {
            pid: 1,
            token: 2,
            comm: "qemu".to_owned(),
            image: "img".to_owned(),
            started: 3,
            payload: PathBuf::from("/tmp/run"),
        }
        .encode();
        let with_comm = |comm: &str| {
            format!(
                "minicontainer-state-v1\npid=1\ntoken=2\ncomm={comm}\nimage=i\nstarted=3\npayload=/r\n"
            )
        };
        let empty_comm = with_comm("");
        let long_comm = with_comm(&"c".repeat(65));
        let long_payload = format!(
            "minicontainer-state-v1\npid=1\ntoken=2\ncomm=q\nimage=i\nstarted=3\npayload=/{}\n",
            "p".repeat(1024)
        );

        for (name, bytes) in [
            (
                "wrong version",
                b"minicontainer-state-v2\npid=1\n".as_slice(),
            ),
            ("empty comm", empty_comm.as_bytes()),
            ("comm over 64 bytes", long_comm.as_bytes()),
            ("payload over 1024 bytes", long_payload.as_bytes()),
            ("empty", b"".as_slice()),
            (
                "missing field",
                b"minicontainer-state-v1\npid=1\ntoken=2\n".as_slice(),
            ),
            (
                "extra line",
                b"minicontainer-state-v1\npid=1\ntoken=2\ncomm=q\nimage=i\nstarted=3\npayload=/r\nx=y\n"
                    .as_slice(),
            ),
            (
                "bad pid",
                b"minicontainer-state-v1\npid=x\ntoken=2\ncomm=q\nimage=i\nstarted=3\npayload=/r\n".as_slice(),
            ),
            (
                "swapped order",
                b"minicontainer-state-v1\ntoken=2\npid=1\ncomm=q\nimage=i\nstarted=3\npayload=/r\n".as_slice(),
            ),
            (
                "empty image",
                b"minicontainer-state-v1\npid=1\ntoken=2\ncomm=q\nimage=\nstarted=3\npayload=/r\n".as_slice(),
            ),
            (
                "no trailing newline",
                b"minicontainer-state-v1\npid=1\ntoken=2\ncomm=q\nimage=i\nstarted=3\npayload=/r".as_slice(),
            ),
        ] {
            assert!(
                InstanceState::parse(bytes).is_none(),
                "{name} must be rejected"
            );
        }
        assert_eq!(InstanceState::parse(&good).unwrap().pid, 1);
    }

    // Catches a read limit below the largest state that register can write:
    // with every field at its limit, a 1024-byte payload path among them, the
    // file must still list as a known row rather than as corrupt.
    #[test]
    fn a_state_with_every_field_at_its_limit_lists_as_known() {
        let root = TempRoot::create();
        let dir = open_dir(&root);
        let largest = InstanceState {
            pid: u32::MAX,
            token: u64::MAX,
            comm: "c".repeat(64),
            image: "i".repeat(128),
            started: u64::MAX,
            payload: PathBuf::from(format!("/{}", "p".repeat(1023))),
        };
        let bytes = largest.encode();
        fs::write(root.0.join("run").join("i-4294967295.state"), &bytes).unwrap();

        assert_eq!(
            dir.list().unwrap(),
            vec![InstanceRow::Known {
                id: "i-4294967295".to_owned(),
                state: largest,
                status: InstanceStatus::Stale,
            }]
        );
        // 読み取り上限はこの最大のstateにちょうど一致する。
        assert_eq!(bytes.len() as u64, MAX_STATE_LEN);
    }

    // Catches renaming the STATE column values that `minictr ps` prints.
    #[test]
    fn statuses_print_as_live_and_stale() {
        assert_eq!(InstanceStatus::Live.name(), "live");
        assert_eq!(InstanceStatus::Stale.name(), "stale");
    }

    // Catches dropping the io::Error behind InstanceError::Io from the error
    // chain, or giving the other variants a source they do not have.
    #[test]
    fn only_io_errors_carry_a_source() {
        use std::error::Error as _;
        let io = InstanceError::Io(std::io::Error::other("disk full"));
        assert_eq!(
            io.source().map(ToString::to_string).as_deref(),
            Some("disk full")
        );
        for error in [
            InstanceError::UnsafePath,
            InstanceError::UnsafeImage,
            InstanceError::UnverifiableProcess,
        ] {
            assert!(error.source().is_none(), "{error}");
        }
    }

    // Catches following a symlinked root or run directory outside the store.
    #[test]
    #[cfg(unix)]
    fn open_rejects_symlinked_paths() {
        use std::os::unix::fs::symlink;
        let root = TempRoot::create();
        let target = TempRoot::create();

        symlink(&target.0, root.0.join("run")).unwrap();
        assert!(matches!(
            InstanceDir::open(&root.0),
            Err(InstanceError::UnsafePath)
        ));

        let symlinked = TempRoot::create();
        fs::remove_dir_all(&symlinked.0).unwrap();
        symlink(&target.0, &symlinked.0).unwrap();
        assert!(matches!(
            InstanceDir::open(&symlinked.0),
            Err(InstanceError::UnsafePath)
        ));
    }

    // Catches refusing to create a missing store or to reopen an existing one,
    // and accepting a store root or a run directory that is a regular file.
    #[test]
    fn open_creates_or_reopens_the_store_and_rejects_files_in_its_place() {
        let root = TempRoot::create();
        let store = root.0.join("nested").join("store");
        drop(InstanceDir::open(&store).unwrap());
        assert!(store.join("run").is_dir());
        InstanceDir::open(&store).unwrap();

        let file_root = root.0.join("file-root");
        fs::write(&file_root, b"").unwrap();
        assert!(matches!(
            InstanceDir::open(&file_root),
            Err(InstanceError::UnsafePath)
        ));

        let file_run = root.0.join("file-run");
        fs::create_dir(&file_run).unwrap();
        fs::write(file_run.join("run"), b"").unwrap();
        assert!(matches!(
            InstanceDir::open(&file_run),
            Err(InstanceError::UnsafePath)
        ));
    }

    // Catches recording a process that cannot be re-identified: a dead pid
    // or an empty identity must never become a file.
    #[test]
    fn register_rejects_an_unverifiable_process() {
        let root = TempRoot::create();
        let dir = open_dir(&root);
        assert!(matches!(
            dir.register("img", u32::MAX - 1, OsStr::new("sleep"), &payload_dir()),
            Err(InstanceError::UnverifiableProcess)
        ));
        assert!(dir.list().unwrap().is_empty());
    }

    // Catches a payload limit that is off by one or missing: register takes an
    // absolute path of up to 1024 bytes and refuses a longer one, a relative
    // one, or one with a newline before it probes the process.
    #[test]
    fn register_limits_the_payload_to_an_absolute_path_of_1024_bytes() {
        let root = TempRoot::create();
        let dir = open_dir(&root);
        let absolute = |len: usize| PathBuf::from(format!("/{}", "p".repeat(len - 1)));
        let register =
            |payload: &Path| dir.register("img", u32::MAX - 1, OsStr::new("sleep"), payload);

        // 1024 byteのpathは検査を通り、その先で存在しないprocessに止められる。
        assert!(matches!(
            register(&absolute(1024)),
            Err(InstanceError::UnverifiableProcess)
        ));
        for payload in [
            absolute(1025),
            PathBuf::from("relative/minicontainer-run-0"),
            PathBuf::from("/tmp/minicontainer-run-0\nx"),
        ] {
            assert!(
                matches!(register(&payload), Err(InstanceError::UnsafePath)),
                "{payload:?}"
            );
        }
        assert!(dir.list().unwrap().is_empty());
    }

    // Catches identity being recorded before exec completes: a child whose
    // comm still carries the launching program's name must not be recorded,
    // because the kernel rewrites comm at exec and the row would report
    // stale forever. The register call must wait for the post-exec name.
    #[test]
    fn register_waits_for_the_child_to_exec() {
        let root = TempRoot::create();
        let dir = open_dir(&root);
        // `sh`が先に走り、遅れて`sleep`へexecするchild。registerの呼び出し
        // 時点ではcommが"sh"であり、"sleep"が見えるまで待たなければ
        // ならない。
        let mut child = Command::new("sh")
            .args(["-c", "sleep 0.2; exec sleep 20"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("the delayed-exec helper must spawn");

        let handle = dir
            .register("hello", child.id(), OsStr::new("sleep"), &payload_dir())
            .unwrap();

        let rows = dir.list().unwrap();
        assert_eq!(rows.len(), 1);
        match &rows[0] {
            InstanceRow::Known { id, state, status } => {
                assert_eq!(id, handle.id());
                assert_eq!(*status, InstanceStatus::Live);
                assert_eq!(state.comm, "sleep");
            }
            InstanceRow::Corrupt { id } => panic!("expected a live row, got corrupt {id}"),
        }

        dir.unregister(&handle).unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
    }

    // Catches register waiting forever for a comm that never arrives: a
    // process that exec'd a different program must be rejected once the
    // probe budget expires rather than blocking or recording a wrong name.
    #[test]
    fn register_rejects_a_process_that_never_execs_the_expected_program() {
        let root = TempRoot::create();
        let dir = open_dir(&root);
        let mut sleeper = spawn_sleeper();

        let result = dir.register(
            "hello",
            sleeper.id(),
            OsStr::new("not-the-helper"),
            &payload_dir(),
        );

        assert!(matches!(result, Err(InstanceError::UnverifiableProcess)));
        assert!(dir.list().unwrap().is_empty());
        sleeper.kill().unwrap();
        sleeper.wait().unwrap();
    }

    // Catches a live process being reported as anything else: register, then
    // list while the sleeper is alive, and the row must be live with the
    // recorded identity.
    #[test]
    fn a_registered_process_lists_as_live() {
        let root = TempRoot::create();
        let dir = open_dir(&root);
        let mut sleeper = spawn_sleeper();
        let before = now_secs();
        let handle = dir
            .register(
                "hello",
                sleeper.id(),
                helper_program().as_os_str(),
                &payload_dir(),
            )
            .unwrap();
        let after = now_secs();

        let rows = dir.list().unwrap();
        assert_eq!(rows.len(), 1);
        match &rows[0] {
            InstanceRow::Known { id, state, status } => {
                assert_eq!(id, handle.id());
                assert_eq!(*status, InstanceStatus::Live);
                assert_eq!(state.pid, sleeper.id());
                assert_eq!(state.image, "hello");
                // `ps`のAGE列は登録時のepoch秒から数える。
                assert!(
                    (before..=after).contains(&state.started),
                    "started {} outside {before}..={after}",
                    state.started
                );
            }
            InstanceRow::Corrupt { id } => panic!("expected a live row, got corrupt {id}"),
        }

        dir.unregister(&handle).unwrap();
        sleeper.kill().unwrap();
        sleeper.wait().unwrap();
    }

    // Catches a dead pid reading as live: once the recorded process is gone,
    // the leftover file must show stale.
    #[test]
    fn a_dead_process_lists_as_stale() {
        let root = TempRoot::create();
        let dir = open_dir(&root);
        let mut sleeper = spawn_sleeper();
        dir.register(
            "hello",
            sleeper.id(),
            helper_program().as_os_str(),
            &payload_dir(),
        )
        .unwrap();
        sleeper.kill().unwrap();
        sleeper.wait().unwrap();

        let rows = dir.list().unwrap();
        assert_eq!(rows.len(), 1);
        match &rows[0] {
            InstanceRow::Known { status, .. } => assert_eq!(*status, InstanceStatus::Stale),
            InstanceRow::Corrupt { id } => panic!("expected a stale row, got corrupt {id}"),
        }
    }

    // An exited child can retain its PID, token and comm until its parent
    // reaps it. It must already be stale while that identity still exists.
    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn an_unreaped_process_lists_as_stale() {
        let root = TempRoot::create();
        let dir = open_dir(&root);
        let mut sleeper = spawn_sleeper();
        dir.register(
            "hello",
            sleeper.id(),
            helper_program().as_os_str(),
            &payload_dir(),
        )
        .unwrap();
        sleeper.kill().unwrap();
        let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::uninit();
        // SAFETY: waitid receives a valid output buffer and our own child PID.
        // WNOWAIT observes termination without reaping the child.
        let observed = unsafe {
            libc::waitid(
                libc::P_PID,
                sleeper.id() as libc::id_t,
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        let identity = super::probe_identity(sleeper.id());
        let rows = dir.list();
        sleeper.wait().unwrap();

        assert_eq!(observed, 0, "the child must exit without being reaped");
        assert!(matches!(
            identity,
            super::Probe::Found(identity) if !identity.running
        ));
        let rows = rows.unwrap();
        assert_eq!(rows.len(), 1);
        assert!(matches!(
            &rows[0],
            InstanceRow::Known {
                status: InstanceStatus::Stale,
                ..
            }
        ));
    }

    // Catches PID reuse being trusted: a live pid with a forged start token
    // must read as stale, not live.
    #[test]
    fn a_reused_pid_lists_as_stale() {
        let root = TempRoot::create();
        let dir = open_dir(&root);
        let mut sleeper = spawn_sleeper();
        let forged = InstanceState {
            pid: sleeper.id(),
            token: 1,
            comm: "not-the-real-comm".to_owned(),
            image: "hello".to_owned(),
            started: 0,
            payload: payload_dir(),
        };
        fs::write(
            root.0
                .join("run")
                .join(format!("i-{}{}", sleeper.id(), STATE_SUFFIX)),
            forged.encode(),
        )
        .unwrap();

        let rows = dir.list().unwrap();
        assert_eq!(rows.len(), 1);
        match &rows[0] {
            InstanceRow::Known { status, .. } => assert_eq!(*status, InstanceStatus::Stale),
            InstanceRow::Corrupt { id } => panic!("expected a stale row, got corrupt {id}"),
        }

        sleeper.kill().unwrap();
        sleeper.wait().unwrap();
    }

    // Catches corrupt files being hidden or crashing the listing: they must
    // surface as a corrupt row keyed by id.
    #[test]
    fn corrupt_and_oversized_files_list_as_corrupt() {
        let root = TempRoot::create();
        let dir = open_dir(&root);
        fs::write(
            root.0.join("run").join("i-garbage.state"),
            b"\x00\xffnot a state",
        )
        .unwrap();
        fs::write(root.0.join("run").join("i-huge.state"), vec![b'x'; 2048]).unwrap();
        // 無関係なfileはinstanceでもcorruptでもなく、黙って無視する。
        // 接頭辞か接尾辞の片方だけを持つ名前も無関係である。
        fs::write(root.0.join("run").join("README"), b"hi").unwrap();
        fs::write(root.0.join("run").join("not-state.txt"), b"hi").unwrap();
        fs::write(root.0.join("run").join("other.state"), b"hi").unwrap();
        fs::write(root.0.join("run").join("i-1.tmp"), b"hi").unwrap();

        let rows = dir.list().unwrap();
        assert_eq!(
            rows,
            vec![
                InstanceRow::Corrupt {
                    id: "i-garbage".to_owned()
                },
                InstanceRow::Corrupt {
                    id: "i-huge".to_owned()
                },
            ]
        );
    }

    // Catches a list concurrent with updates seeing a torn file: every read
    // must land on a complete generation or on none.
    #[test]
    fn list_never_observes_a_torn_state_file() {
        let root = TempRoot::create();
        let dir = open_dir(&root);
        let path = root.0.join("run").join("i-1.state");
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

        let writer_path = path.clone();
        let writer_stop = stop.clone();
        let writer = std::thread::spawn(move || {
            let mut counter = 0_u64;
            while !writer_stop.load(Ordering::Relaxed) {
                let state = InstanceState {
                    pid: 1,
                    token: counter,
                    comm: "qemu".to_owned(),
                    image: "img".to_owned(),
                    started: counter,
                    payload: PathBuf::from("/tmp/run"),
                };
                super::atomic_write(&writer_path, &state.encode()).unwrap();
                counter += 1;
            }
            counter
        });

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            for row in dir.list().unwrap() {
                assert!(
                    !matches!(row, InstanceRow::Corrupt { .. }),
                    "a torn or partial state file must never be observed"
                );
            }
        }
        stop.store(true, Ordering::Relaxed);
        assert!(writer.join().unwrap() > 0);
    }

    // Catches unregister failing a missing file: deleting an already-removed
    // instance must be an idempotent success so cleanup can run twice.
    #[test]
    fn unregister_is_idempotent() {
        let root = TempRoot::create();
        let dir = open_dir(&root);
        let mut sleeper = spawn_sleeper();
        let handle = dir
            .register(
                "hello",
                sleeper.id(),
                helper_program().as_os_str(),
                &payload_dir(),
            )
            .unwrap();

        dir.unregister(&handle).unwrap();
        dir.unregister(&handle).unwrap();
        assert!(dir.list().unwrap().is_empty());

        sleeper.kill().unwrap();
        sleeper.wait().unwrap();
    }

    #[test]
    fn unregister_preserves_a_replacement_state() {
        let root = TempRoot::create();
        let dir = open_dir(&root);
        let old = dir
            .register(
                "old",
                std::process::id(),
                helper_program().as_os_str(),
                &payload_dir(),
            )
            .unwrap();
        let new = dir
            .register(
                "new",
                std::process::id(),
                helper_program().as_os_str(),
                &payload_dir(),
            )
            .unwrap();

        dir.unregister(&old).unwrap();
        assert!(
            matches!(dir.lookup(new.id()).unwrap(), Some(InstanceRow::Known { state, .. }) if state == *new.state())
        );
        dir.unregister(&new).unwrap();
        assert!(dir.list().unwrap().is_empty());
    }

    #[test]
    fn stop_cleanup_preserves_a_replacement_state() {
        let root = TempRoot::create();
        let dir = open_dir(&root);
        let old = dir
            .register(
                "old",
                std::process::id(),
                helper_program().as_os_str(),
                &payload_dir(),
            )
            .unwrap();
        let new = dir
            .register(
                "new",
                std::process::id(),
                helper_program().as_os_str(),
                &payload_dir(),
            )
            .unwrap();

        dir.remove_state(old.id(), old.state()).unwrap();
        assert!(
            matches!(dir.lookup(new.id()).unwrap(), Some(InstanceRow::Known { state, .. }) if state == *new.state())
        );
        dir.unregister(&new).unwrap();
    }

    #[test]
    fn concurrent_registration_survives_old_cleanup() {
        let root = TempRoot::create();
        let dir = open_dir(&root);
        for _ in 0..32 {
            let old = dir
                .register(
                    "old",
                    std::process::id(),
                    helper_program().as_os_str(),
                    &payload_dir(),
                )
                .unwrap();
            let start = std::sync::Barrier::new(2);
            let (cleanup, replacement) = std::thread::scope(|scope| {
                let cleanup = scope.spawn(|| {
                    start.wait();
                    dir.unregister(&old)
                });
                let replacement = scope.spawn(|| {
                    start.wait();
                    dir.register(
                        "new",
                        std::process::id(),
                        helper_program().as_os_str(),
                        &payload_dir(),
                    )
                });
                (cleanup.join().unwrap(), replacement.join().unwrap())
            });
            cleanup.unwrap();
            let replacement = replacement.unwrap();
            assert!(
                matches!(dir.lookup(replacement.id()).unwrap(), Some(InstanceRow::Known { state, .. }) if state == *replacement.state())
            );
            dir.unregister(&replacement).unwrap();
        }
    }

    #[test]
    #[cfg(unix)]
    fn fifo_state_is_corrupt_without_blocking() {
        let root = TempRoot::create();
        let mut child = Command::new(helper_program())
            .args([
                "--ignored",
                "--exact",
                "instance::tests::instance_helper",
                "--nocapture",
            ])
            .env(HELPER_ENV, "fifo-state")
            .env("MINICONTAINER_FIFO_STORE", &root.0)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let timed_out = loop {
            if child.try_wait().unwrap().is_some() {
                break false;
            }
            if Instant::now() >= deadline {
                break true;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        if timed_out {
            child.kill().unwrap();
        }
        let output = child.wait_with_output().unwrap();
        assert!(!timed_out, "reading FIFO state must not block");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // Catches an unsafe image label producing a file that cannot be parsed
    // back: whitespace and '=' would corrupt the line format.
    #[test]
    fn register_rejects_an_unsafe_image_label() {
        let root = TempRoot::create();
        let dir = open_dir(&root);
        let mut sleeper = spawn_sleeper();

        for label in [
            "with space",
            "with=eq",
            "with\nnewline",
            "",
            &"x".repeat(200),
        ] {
            assert!(
                matches!(
                    dir.register(
                        label,
                        sleeper.id(),
                        helper_program().as_os_str(),
                        &payload_dir()
                    ),
                    Err(InstanceError::UnsafeImage)
                ),
                "{label:?} must be rejected"
            );
        }

        sleeper.kill().unwrap();
        sleeper.wait().unwrap();
    }

    // Catches opening the state lock through a planted symlink: the lock must
    // refuse to follow it rather than create the file it points to.
    #[test]
    #[cfg(unix)]
    fn state_changes_refuse_a_symlinked_lock_file() {
        use std::os::unix::fs::symlink;
        let root = TempRoot::create();
        let dir = open_dir(&root);
        let target = root.0.join("planted-lock");
        symlink(&target, root.0.join("run").join(".state.lock")).unwrap();
        let state = InstanceState {
            pid: 1,
            token: 2,
            comm: "qemu".to_owned(),
            image: "img".to_owned(),
            started: 3,
            payload: PathBuf::from("/tmp/run"),
        };

        assert!(matches!(
            dir.remove_state("i-1", &state),
            Err(InstanceError::Io(_))
        ));
        assert!(!target.exists(), "the lock must not create its target");
    }

    // Catches handing `kill` a pid that names a process group or every
    // process: 0 and values that turn negative as pid_t are not one process.
    #[test]
    #[cfg(unix)]
    fn only_a_single_live_pid_exists() {
        assert!(super::process_exists(std::process::id()));
        for pid in [0, u32::MAX, i32::MAX as u32 + 1] {
            assert!(!super::process_exists(pid), "pid {pid}");
        }
    }
}
