//! `minictr`のargument parseと既定path解決。
//!
//! parseはUTF-8のimage名とoption名だけを受け付け、storeとkernelの値は
//! OS pathとして非UTF-8 byteも透過的に扱う。

use std::{ffi::OsString, fmt, path::PathBuf, time::Duration};

use minicontainer_runtime::QemuResources;

/// `--timeout-ms`を省略したときの待ち時間。
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);
/// `stop`がSIGTERMの効果を待つ既定の猶予。runのsignal graceと揃える。
const DEFAULT_STOP_TIMEOUT: Duration = Duration::from_secs(2);

/// `minictr` binaryのversion。`--version`がそのまま表示する。
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// `minictr`が公開するcommand。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// help全文を表示する。
    Help,
    /// binary名とversionを表示する。
    Version,
    /// MiniBundleを一つのQEMU仮想machineで実行する。
    Run(RunArgs),
    /// READYを確認して監視記録IDを返す。
    Start(RunArgs),
    /// 保存された実行結果を読む。
    Status(StatusArgs),
    /// 監視記録に保存した共有stdout/stderrを表示する。
    Logs(LogsArgs),
    /// 監視記録を一覧し、不要になった記録を削除する。
    Record(RecordCommand),
    /// host環境を実行前に診断する。
    Doctor(DoctorArgs),
    /// 記録済みinstanceのlive/stale/corrupt状態を一覧する。
    Ps(PsArgs),
    /// 記録済みinstanceを停止して残骸を回収する。
    Stop(StopArgs),
    /// imageのbuildなどstore内容を操作する。
    Image(ImageCommand),
}

/// 監視記録の再接続用引数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusArgs {
    pub query: StopArgs,
    pub wait: bool,
}

/// `logs` commandの型付き引数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogsArgs {
    /// `start`が返した記録ID (`r-<pid>-<token>-<seq>`)。
    pub id: String,
    /// `--follow`。監視役が書き込み得る間は増えた分を出し続ける。
    pub follow: bool,
    /// `--tail N`。stdoutとstderrのそれぞれで、保存分の末尾N行だけを出す。
    pub tail: Option<usize>,
    /// `--store`の指定値。`None`なら環境とHOMEから解決する。
    pub store: Option<PathBuf>,
}

/// `record` commandの型付きsubcommand。対象は`start`の保存記録だけである。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordCommand {
    /// storeの監視記録を状態つきで一覧する。
    List(RecordListArgs),
    /// 一つの監視記録を削除する。
    Remove(RecordRemoveArgs),
    /// 消せる監視記録をまとめて一覧し、`--force`の指定時だけ削除する。
    Prune(RecordPruneArgs),
}

/// `record list`の型付き引数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordListArgs {
    /// `--store`の指定値。`None`なら環境とHOMEから解決する。
    pub store: Option<PathBuf>,
}

/// `record remove`の型付き引数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordRemoveArgs {
    /// `start`が返した記録ID (`r-<pid>-<token>-<seq>`)。
    pub id: String,
    /// `--store`の指定値。`None`なら環境とHOMEから解決する。
    pub store: Option<PathBuf>,
}

/// `record prune`の型付き引数。flagは`image prune`と同じである。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordPruneArgs {
    /// `--dry-run`の指定有無。既定動作と同じく削除しない。
    pub dry_run: bool,
    /// `--force`の指定有無。指定時だけ削除する。
    pub force: bool,
    /// `--store`の指定値。`None`なら環境とHOMEから解決する。
    pub store: Option<PathBuf>,
}

/// `image` commandの型付きsubcommand。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageCommand {
    /// 静的ELFからMiniBundleを構築してstoreへ登録する。
    Build(ImageBuildArgs),
    /// 複数の静的ELFからv2 MiniBundleを構築する。
    BuildMulti(ImageBuildMultiArgs),
    /// MiniBundle fileを検証してstoreへ登録する。
    Import(ImageImportArgs),
    /// storeのMiniBundleを検証してfileへ書き出す。
    Export(ImageExportArgs),
    /// 登録済みtagを一覧する。
    List(ImageListArgs),
    /// 一つのtagのmanifestを確認する。
    Inspect(ImageInspectArgs),
    /// tagかdigestで解決したimageへ別のtagを付ける。
    Tag(ImageTagArgs),
    /// 一つのtagだけを削除する。
    Remove(ImageRemoveArgs),
    /// 未参照blobを検出して掃除する。
    Prune(ImagePruneArgs),
    /// storeのimageをOCI Image Layoutへexportする。
    ExportOci(ImageExportOciArgs),
    /// OCI Image Layoutを検証してstoreへimportする。
    ImportOci(ImageImportOciArgs),
    /// registryから匿名pullしてstoreへimportする。
    PullOci(ImagePullOciArgs),
}

/// `image build`の型付き引数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageBuildArgs {
    /// store内で付けるimage tag。
    pub image: String,
    /// 読み取る静的ELFのpath。
    pub elf: PathBuf,
    /// manifestへ格納するguest引数。
    pub args: Vec<String>,
    /// `--store`の指定値。`None`なら環境とHOMEから解決する。
    pub store: Option<PathBuf>,
}

/// multi-image bundle内の一つのimage。入力順がguest PID順になる。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageInput {
    /// manifest内のimage名。
    pub name: String,
    /// 読み取る静的ELFのpath。
    pub elf: PathBuf,
    /// このimageへ渡すguest引数。
    pub args: Vec<String>,
}

/// `image build-multi`の型付き引数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageBuildMultiArgs {
    /// store内で付けるimage tag。
    pub image: String,
    /// 入力順のimage群。
    pub images: Vec<ImageInput>,
    /// 明示的なstore path。
    pub store: Option<PathBuf>,
}

/// `image build-multi`の解決済み入力。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedBuildMulti {
    /// store内で付けるimage tag。
    pub image: String,
    /// 入力順のimage群。
    pub images: Vec<ImageInput>,
    /// bundle storeのroot。
    pub store: PathBuf,
}

/// `image import`の型付き引数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageImportArgs {
    /// store内で付けるimage tag。
    pub image: String,
    /// 読み取るMiniBundle fileのpath。
    pub file: PathBuf,
    /// `--store`の指定値。`None`なら環境とHOMEから解決する。
    pub store: Option<PathBuf>,
}

/// `image export`の型付き引数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageExportArgs {
    /// store内で解決するimage tagまたは`sha256:`付きdigest。
    pub image: String,
    /// 書き出す先のfile path。
    pub output: PathBuf,
    /// `--store`の指定値。`None`なら環境とHOMEから解決する。
    pub store: Option<PathBuf>,
}

/// `image list`の型付き引数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageListArgs {
    /// `--store`の指定値。`None`なら環境とHOMEから解決する。
    pub store: Option<PathBuf>,
}

/// `ps`の型付き引数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PsArgs {
    /// `--store`の指定値。`None`なら環境とHOMEから解決する。
    pub store: Option<PathBuf>,
}

/// `image inspect`の型付き引数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageInspectArgs {
    /// store内で解決するimage tag。
    pub image: String,
    /// `--store`の指定値。`None`なら環境とHOMEから解決する。
    pub store: Option<PathBuf>,
}

/// `image tag`の型付き引数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageTagArgs {
    /// store内で解決するimage tagまたは`sha256:`付きdigest。
    pub source: String,
    /// 新しく付けるimage tag。
    pub target: String,
    /// `--store`の指定値。`None`なら環境とHOMEから解決する。
    pub store: Option<PathBuf>,
}

/// `image remove`の型付き引数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageRemoveArgs {
    /// store内で削除するimage tag。
    pub image: String,
    /// `--store`の指定値。`None`なら環境とHOMEから解決する。
    pub store: Option<PathBuf>,
}

/// `image prune`の型付き引数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImagePruneArgs {
    /// `--dry-run`の指定有無。既定動作と同じく削除しない。
    pub dry_run: bool,
    /// `--force`の指定有無。指定時だけ削除する。
    pub force: bool,
    /// `--store`の指定値。`None`なら環境とHOMEから解決する。
    pub store: Option<PathBuf>,
}

/// `image export-oci`の型付き引数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageExportOciArgs {
    /// store内で解決するimage tag。
    pub image: String,
    /// layoutを書き出す先のdirectory。
    pub output: PathBuf,
    /// `--store`の指定値。`None`なら環境とHOMEから解決する。
    pub store: Option<PathBuf>,
}

/// `image import-oci`の型付き引数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageImportOciArgs {
    /// store内で付けるimage tag。
    pub image: String,
    /// 読み取るOCI Image Layoutのdirectory。
    pub dir: PathBuf,
    /// `--store`の指定値。`None`なら環境とHOMEから解決する。
    pub store: Option<PathBuf>,
}

/// `image pull-oci`の型付き引数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImagePullOciArgs {
    /// store内で付けるimage tag。
    pub image: String,
    /// digest pinのpull参照。
    pub reference: String,
    /// `--store`の指定値。`None`なら環境とHOMEから解決する。
    pub store: Option<PathBuf>,
}

/// `run` commandの型付き引数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunArgs {
    /// store内で解決するimage tag。
    pub image: String,
    /// `--store`の指定値。`None`なら環境とHOMEから解決する。
    pub store: Option<PathBuf>,
    /// `--kernel`の指定値。`None`なら環境とHOMEから解決する。
    pub kernel: Option<PathBuf>,
    /// UART control eventを待つ全体の期限。
    pub timeout: Duration,
    /// guest memory量 (MiB)。
    pub memory_mib: u32,
    /// guest vCPU数。
    pub cpus: u32,
    /// detached runを要求する。`true`ならguest Readyまでの起動確認だけを
    /// 行い、instance idを返して終了する。
    pub detach: bool,
}

/// `stop` commandの型付き引数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StopArgs {
    /// 停止するinstanceの公開名 (`i-<pid>`) か、`start`が返した記録ID
    /// (`r-<pid>-<token>-<seq>`)。
    pub id: String,
    /// `--store`の指定値。`None`なら環境とHOMEから解決する。
    pub store: Option<PathBuf>,
    /// SIGTERMからSIGKILLへ進むまでの猶予。
    pub timeout: Duration,
}

/// `doctor` commandの型付き引数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorArgs {
    /// `--store`の指定値。`None`なら環境とHOMEから解決する。
    pub store: Option<PathBuf>,
    /// `--kernel`の指定値。`None`なら環境とHOMEから解決する。
    pub kernel: Option<PathBuf>,
}

/// `doctor`に必要な不変入力を解決した結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedDoctor {
    /// bundle storeのroot。
    pub store: PathBuf,
    /// miniOS kernelのpath。
    pub kernel: PathBuf,
}

/// `run`に必要な不変入力を解決した結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRun {
    /// 解決するimage tag。
    pub image: String,
    /// bundle storeのroot。
    pub store: PathBuf,
    /// miniOS kernelのpath。
    pub kernel: PathBuf,
    /// UART control eventを待つ全体の期限。
    pub timeout: Duration,
    /// guest memory量 (MiB)。
    pub memory_mib: u32,
    /// guest vCPU数。
    pub cpus: u32,
    /// detached runを要求する。
    pub detach: bool,
}

/// `stop`に必要な不変入力を解決した結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedStop {
    /// 停止するinstanceの公開名か記録ID。
    pub id: String,
    /// bundle storeのroot。
    pub store: PathBuf,
    /// SIGTERMからSIGKILLへ進むまでの猶予。
    pub timeout: Duration,
}

/// `logs`に必要な不変入力を解決した結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedLogs {
    /// 表示する記録ID。
    pub id: String,
    /// 監視役が書き込み得る間は追従するか。
    pub follow: bool,
    /// 指定があれば、streamごとに保存分の末尾この行数だけを出す。
    pub tail: Option<usize>,
    /// bundle storeのroot。
    pub store: PathBuf,
}

/// `record list`に必要な不変入力を解決した結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRecordList {
    /// bundle storeのroot。監視記録はその`results/`以下にある。
    pub store: PathBuf,
}

/// `record remove`に必要な不変入力を解決した結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRecordRemove {
    /// 削除する記録ID。
    pub id: String,
    /// bundle storeのroot。
    pub store: PathBuf,
}

/// `record prune`に必要な不変入力を解決した結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRecordPrune {
    /// 削除を実行するかどうか。
    pub force: bool,
    /// bundle storeのroot。監視記録はその`results/`以下にある。
    pub store: PathBuf,
}

/// `image build`に必要な不変入力を解決した結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedBuild {
    /// store内で付けるimage tag。
    pub image: String,
    /// 読み取る静的ELFのpath。
    pub elf: PathBuf,
    /// manifestへ格納するguest引数。
    pub args: Vec<String>,
    /// bundle storeのroot。
    pub store: PathBuf,
}

/// `image import`に必要な不変入力を解決した結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedImport {
    /// store内で付けるimage tag。
    pub image: String,
    /// 読み取るMiniBundle fileのpath。
    pub file: PathBuf,
    /// bundle storeのroot。
    pub store: PathBuf,
}

/// `image export`に必要な不変入力を解決した結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedExport {
    /// store内で解決するimage tagまたは`sha256:`付きdigest。
    pub image: String,
    /// 書き出す先のfile path。
    pub output: PathBuf,
    /// bundle storeのroot。
    pub store: PathBuf,
}

/// `image list`に必要な不変入力を解決した結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedList {
    /// bundle storeのroot。
    pub store: PathBuf,
}

/// `ps`に必要な不変入力を解決した結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPs {
    /// bundle storeのroot。instance stateはその`run/`以下にある。
    pub store: PathBuf,
}

/// `image inspect`に必要な不変入力を解決した結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedInspect {
    /// store内で解決するimage tag。
    pub image: String,
    /// bundle storeのroot。
    pub store: PathBuf,
}

/// `image tag`に必要な不変入力を解決した結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTag {
    /// store内で解決するimage tagまたは`sha256:`付きdigest。
    pub source: String,
    /// 新しく付けるimage tag。
    pub target: String,
    /// bundle storeのroot。
    pub store: PathBuf,
}

/// `image remove`に必要な不変入力を解決した結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRemove {
    /// store内で削除するimage tag。
    pub image: String,
    /// bundle storeのroot。
    pub store: PathBuf,
}

/// `image prune`に必要な不変入力を解決した結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPrune {
    /// 削除を実行するかどうか。
    pub force: bool,
    /// bundle storeのroot。
    pub store: PathBuf,
}

/// `image export-oci`に必要な不変入力を解決した結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedExportOci {
    /// store内で解決するimage tag。
    pub image: String,
    /// layoutを書き出す先のdirectory。
    pub output: PathBuf,
    /// bundle storeのroot。
    pub store: PathBuf,
}

/// `image import-oci`に必要な不変入力を解決した結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedImportOci {
    /// store内で付けるimage tag。
    pub image: String,
    /// 読み取るOCI Image Layoutのdirectory。
    pub dir: PathBuf,
    /// bundle storeのroot。
    pub store: PathBuf,
}

/// `image pull-oci`に必要な不変入力を解決した結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPullOci {
    /// store内で付けるimage tag。
    pub image: String,
    /// digest pinのpull参照。
    pub reference: String,
    /// bundle storeのroot。
    pub store: PathBuf,
}

/// command parseまたは既定path解決が失敗した理由。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliError {
    /// commandが一つも与えられなかった。
    MissingCommand,
    /// 対応していないcommand。
    UnknownCommand(String),
    /// `run`にimageが与えられなかった。
    MissingImage,
    /// `stop`にinstance idも記録IDも与えられなかった。
    MissingStopId,
    /// statusの観測IDがない。
    MissingStatusId,
    /// `logs`に記録IDが与えられなかった。
    MissingLogsId,
    /// `record remove`に記録IDが与えられなかった。
    MissingRemoveId,
    /// `logs`や`record remove`の記録IDが`r-<pid>-<token>-<seq>`のcanonicalな形ではない。
    InvalidRecordId(String),
    /// `stop`や`status`のidが`i-<pid>`の形でも記録IDの形でもない。
    InvalidInstanceId(String),
    /// `image build`にimageが与えられなかった。
    MissingBuildImage,
    /// multi-image buildにtagがない。
    MissingBuildMultiImage,
    /// image群の数が1から4の範囲外である。
    InvalidImageCount(usize),
    /// image名が重複している。
    DuplicateImageName(String),
    /// image群より前に引数が指定された。
    ArgBeforeImage,
    /// `image build`にELF pathが与えられなかった。
    MissingElf,
    /// `image import`にimageが与えられなかった。
    MissingImportImage,
    /// `image import`にbundle file pathが与えられなかった。
    MissingFile,
    /// `image export`にimageが与えられなかった。
    MissingExportImage,
    /// `image export`に`--output`が与えられなかった。
    MissingOutput,
    /// `image inspect`にimageが与えられなかった。
    MissingInspectImage,
    /// `image tag`に付け先のimageが与えられなかった。
    MissingTagSource,
    /// `image tag`に新しいtagが与えられなかった。
    MissingTagTarget,
    /// `image remove`にimageが与えられなかった。
    MissingRemoveImage,
    /// `image export-oci`にimageが与えられなかった。
    MissingExportOciImage,
    /// `image export-oci`に`--output`が与えられなかった。
    MissingExportOciOutput,
    /// `image import-oci`にimageが与えられなかった。
    MissingImportOciImage,
    /// `image import-oci`にlayout directoryが与えられなかった。
    MissingImportOciDir,
    /// `image pull-oci`にimageが与えられなかった。
    MissingPullOciImage,
    /// `image pull-oci`にpull参照が与えられなかった。
    MissingPullOciReference,
    /// 余分なpositional引数。
    UnexpectedArgument(String),
    /// 対応していないoption。
    UnknownOption(String),
    /// 同じoptionが二回以上与えられた。
    DuplicateOption(&'static str),
    /// optionの値が欠けている。
    MissingValue(&'static str),
    /// 両立しないoptionが同時に与えられた。
    ConflictingOptions(&'static str, &'static str),
    /// 値を取らないoptionに値が与えられた。
    UnexpectedValue(&'static str),
    /// `--timeout-ms`が非負整数として読めない。
    InvalidTimeout(String),
    /// `--timeout-ms`が0である。
    ZeroTimeout,
    /// `--memory`が整数として読めない。
    InvalidMemory(String),
    /// `--memory`が公開範囲の外にある。
    MemoryOutOfRange(u32),
    /// `--cpus`が整数として読めない。
    InvalidCpus(String),
    /// `--cpus`が公開範囲の外にある。
    CpusOutOfRange(u32),
    /// `--tail`が非負の10進整数として読めない。
    InvalidTail(String),
    /// command、option名、imageをUTF-8として読めない。
    NonUtf8Argument(OsString),
    /// HOMEがなく既定pathを作れない。
    MissingHome,
}

impl fmt::Display for CliError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingCommand => formatter.write_str("missing minictr command"),
            Self::UnknownCommand(command) => {
                write!(formatter, "unknown minictr command: {command}")
            }
            Self::MissingImage => formatter.write_str("missing image for `minictr run`"),
            Self::MissingStatusId => {
                formatter.write_str("missing observation id for `minictr status`")
            }
            Self::MissingStopId => {
                formatter.write_str("missing instance or record id for `minictr stop`")
            }
            Self::MissingLogsId => formatter.write_str("missing record id for `minictr logs`"),
            Self::MissingRemoveId => {
                formatter.write_str("missing record id for `minictr record remove`")
            }
            Self::InvalidRecordId(id) => write!(formatter, "invalid record id: {id}"),
            Self::InvalidInstanceId(id) => {
                write!(formatter, "invalid instance id: {id}")
            }
            Self::MissingBuildImage => {
                formatter.write_str("missing image for `minictr image build`")
            }
            Self::MissingBuildMultiImage => {
                formatter.write_str("missing tag for `minictr image build-multi`")
            }
            Self::InvalidImageCount(count) => write!(
                formatter,
                "image build-multi requires 1 to 4 images, got {count}"
            ),
            Self::DuplicateImageName(name) => write!(formatter, "duplicate image name: {name}"),
            Self::ArgBeforeImage => formatter.write_str("--arg requires a preceding --image"),
            Self::MissingElf => formatter.write_str("missing ELF for `minictr image build`"),
            Self::MissingImportImage => {
                formatter.write_str("missing image for `minictr image import`")
            }
            Self::MissingFile => formatter.write_str("missing file for `minictr image import`"),
            Self::MissingExportImage => {
                formatter.write_str("missing image for `minictr image export`")
            }
            Self::MissingOutput => formatter.write_str("missing output for `minictr image export`"),
            Self::MissingInspectImage => {
                formatter.write_str("missing image for `minictr image inspect`")
            }
            Self::MissingTagSource => {
                formatter.write_str("missing source image for `minictr image tag`")
            }
            Self::MissingTagTarget => {
                formatter.write_str("missing target tag for `minictr image tag`")
            }
            Self::MissingRemoveImage => {
                formatter.write_str("missing image for `minictr image remove`")
            }
            Self::MissingExportOciImage => {
                formatter.write_str("missing image for `minictr image export-oci`")
            }
            Self::MissingExportOciOutput => {
                formatter.write_str("missing output for `minictr image export-oci`")
            }
            Self::MissingImportOciImage => {
                formatter.write_str("missing image for `minictr image import-oci`")
            }
            Self::MissingImportOciDir => {
                formatter.write_str("missing layout directory for `minictr image import-oci`")
            }
            Self::MissingPullOciImage => {
                formatter.write_str("missing image for `minictr image pull-oci`")
            }
            Self::MissingPullOciReference => {
                formatter.write_str("missing reference for `minictr image pull-oci`")
            }
            Self::UnexpectedArgument(argument) => {
                write!(formatter, "unexpected minictr argument: {argument}")
            }
            Self::UnknownOption(option) => {
                write!(formatter, "unknown minictr option: {option}")
            }
            Self::DuplicateOption(option) => {
                write!(formatter, "duplicate minictr option: {option}")
            }
            Self::MissingValue(option) => {
                write!(formatter, "missing value for minictr option: {option}")
            }
            Self::ConflictingOptions(first, second) => write!(
                formatter,
                "options `{first}` and `{second}` cannot be combined"
            ),
            Self::UnexpectedValue(option) => {
                write!(formatter, "option `{option}` takes no value")
            }
            Self::InvalidTimeout(value) => {
                write!(formatter, "invalid minictr timeout: {value}")
            }
            Self::ZeroTimeout => formatter.write_str("minictr timeout must not be zero"),
            Self::InvalidMemory(value) => {
                write!(formatter, "invalid minictr memory: {value}")
            }
            Self::MemoryOutOfRange(value) => write!(
                formatter,
                "minictr memory must be {}-{} MiB, got {value}",
                QemuResources::MIN_MEMORY_MIB,
                QemuResources::MAX_MEMORY_MIB
            ),
            Self::InvalidCpus(value) => {
                write!(formatter, "invalid minictr cpus: {value}")
            }
            Self::CpusOutOfRange(value) => write!(
                formatter,
                "minictr cpus must be {}-{}, got {value}",
                QemuResources::MIN_CPUS,
                QemuResources::MAX_CPUS
            ),
            Self::InvalidTail(value) => {
                write!(formatter, "invalid minictr tail line count: {value}")
            }
            Self::NonUtf8Argument(_) => formatter.write_str("minictr argument is not valid UTF-8"),
            Self::MissingHome => {
                formatter.write_str("cannot resolve the default minictr path without HOME")
            }
        }
    }
}

impl std::error::Error for CliError {}

/// 公開command syntax。
pub fn help() -> &'static str {
    "usage: minictr run [--detach] [--store PATH] [--kernel PATH] [--timeout-ms N] [--memory MIB] [--cpus N] IMAGE\nusage: minictr start [--store PATH] [--kernel PATH] [--timeout-ms N] [--memory MIB] [--cpus N] IMAGE\nusage: minictr status [--store PATH] [--wait] [--timeout-ms N] ID\nusage: minictr logs [--store PATH] [--follow] [--tail N] r-<pid>-<token>-<seq>\nusage: minictr record list [--store PATH]\nusage: minictr record remove [--store PATH] r-<pid>-<token>-<seq>\nusage: minictr record prune [--store PATH] [--dry-run] [--force]\nusage: minictr ps [--store PATH]\nusage: minictr stop [--store PATH] [--timeout-ms N] ID\nusage: minictr doctor [--store PATH] [--kernel PATH]\nusage: minictr image build [--store PATH] [--arg VALUE]... IMAGE ELF\nusage: minictr image build-multi TAG --image NAME ELF [--arg VALUE]... [--image NAME ELF [--arg VALUE]...]... [--store PATH]\nusage: minictr image import [--store PATH] IMAGE FILE\nusage: minictr image export [--store PATH] IMAGE --output PATH\nusage: minictr image list [--store PATH]\nusage: minictr image inspect [--store PATH] IMAGE\nusage: minictr image tag [--store PATH] SOURCE TARGET\nusage: minictr image remove [--store PATH] IMAGE\nusage: minictr image prune [--store PATH] [--dry-run] [--force]\nusage: minictr image export-oci [--store PATH] IMAGE --output DIR\nusage: minictr image import-oci [--store PATH] IMAGE DIR\nusage: minictr image pull-oci [--store PATH] IMAGE REFERENCE"
}

/// OS引数からcommandをparseする。
pub fn parse_os(arguments: impl IntoIterator<Item = OsString>) -> Result<Command, CliError> {
    let mut arguments = arguments.into_iter();
    let command = arguments.next().ok_or(CliError::MissingCommand)?;
    let command = command.into_string().map_err(CliError::NonUtf8Argument)?;
    match command.as_str() {
        "help" | "--help" => return parse_bare_command(arguments, Command::Help),
        "--version" => return parse_bare_command(arguments, Command::Version),
        "run" | "start" => {}
        "status" => return parse_status(arguments),
        "logs" => return parse_logs(arguments),
        "record" => {
            let subcommand = arguments.next().ok_or(CliError::MissingCommand)?;
            let subcommand = subcommand
                .into_string()
                .map_err(CliError::NonUtf8Argument)?;
            match subcommand.as_str() {
                "list" => return parse_record_list(arguments),
                "remove" => return parse_record_remove(arguments),
                "prune" => return parse_record_prune(arguments),
                unknown => return Err(CliError::UnknownCommand(unknown.to_owned())),
            }
        }
        "doctor" => return parse_doctor(arguments),
        "ps" => return parse_ps(arguments),
        "stop" => return parse_stop(arguments),
        "image" => {
            let subcommand = arguments.next().ok_or(CliError::MissingCommand)?;
            let subcommand = subcommand
                .into_string()
                .map_err(CliError::NonUtf8Argument)?;
            match subcommand.as_str() {
                "build" => return parse_image_build(arguments),
                "build-multi" => return parse_image_build_multi(arguments),
                "import" => return parse_image_import(arguments),
                "export" => return parse_image_export(arguments),
                "list" => return parse_image_list(arguments),
                "inspect" => return parse_image_inspect(arguments),
                "tag" => return parse_image_tag(arguments),
                "remove" => return parse_image_remove(arguments),
                "prune" => return parse_image_prune(arguments),
                "export-oci" => return parse_image_export_oci(arguments),
                "import-oci" => return parse_image_import_oci(arguments),
                "pull-oci" => return parse_image_pull_oci(arguments),
                unknown => return Err(CliError::UnknownCommand(unknown.to_owned())),
            }
        }
        unknown => return Err(CliError::UnknownCommand(unknown.to_owned())),
    }

    let mut image: Option<String> = None;
    let mut store: Option<PathBuf> = None;
    let mut kernel: Option<PathBuf> = None;
    let mut timeout: Option<Duration> = None;
    let mut memory_mib: Option<u32> = None;
    let mut cpus: Option<u32> = None;
    let mut detach = false;

    // `--opt=value`はoption位置のtokenだけを分割する。`--store`や`--kernel`が
    // 消費した値はOS pathとして不透明に扱い、`--`で始まり`=`を含むpathを
    // 壊さない。
    let pending: Vec<OsString> = arguments.collect();
    let mut rest = pending.into_iter().peekable();
    while let Some(argument) = rest.next() {
        if is_option(&argument) {
            let text = argument.into_string().map_err(CliError::NonUtf8Argument)?;
            let (name, inline_value) = match text.split_once('=') {
                Some((name, value)) => (name.to_owned(), Some(OsString::from(value))),
                None => (text, None),
            };
            match name.as_str() {
                "--store" => {
                    if store.is_some() {
                        return Err(CliError::DuplicateOption("--store"));
                    }
                    let value = match inline_value {
                        Some(value) => value,
                        None => rest.next().ok_or(CliError::MissingValue("--store"))?,
                    };
                    store = Some(PathBuf::from(value));
                }
                "--kernel" => {
                    if kernel.is_some() {
                        return Err(CliError::DuplicateOption("--kernel"));
                    }
                    let value = match inline_value {
                        Some(value) => value,
                        None => rest.next().ok_or(CliError::MissingValue("--kernel"))?,
                    };
                    kernel = Some(PathBuf::from(value));
                }
                "--timeout-ms" => {
                    if timeout.is_some() {
                        return Err(CliError::DuplicateOption("--timeout-ms"));
                    }
                    let value = match inline_value {
                        Some(value) => value,
                        None => rest.next().ok_or(CliError::MissingValue("--timeout-ms"))?,
                    };
                    let value = value.into_string().map_err(CliError::NonUtf8Argument)?;
                    timeout = Some(parse_timeout(&value)?);
                }
                "--memory" => {
                    if memory_mib.is_some() {
                        return Err(CliError::DuplicateOption("--memory"));
                    }
                    let value = match inline_value {
                        Some(value) => value,
                        None => rest.next().ok_or(CliError::MissingValue("--memory"))?,
                    };
                    let value = value.into_string().map_err(CliError::NonUtf8Argument)?;
                    memory_mib = Some(parse_memory(&value)?);
                }
                "--cpus" => {
                    if cpus.is_some() {
                        return Err(CliError::DuplicateOption("--cpus"));
                    }
                    let value = match inline_value {
                        Some(value) => value,
                        None => rest.next().ok_or(CliError::MissingValue("--cpus"))?,
                    };
                    let value = value.into_string().map_err(CliError::NonUtf8Argument)?;
                    cpus = Some(parse_cpus(&value)?);
                }
                "--detach" => {
                    if command == "start" {
                        return Err(CliError::UnknownOption(name));
                    }
                    if inline_value.is_some() {
                        return Err(CliError::UnexpectedValue("--detach"));
                    }
                    if detach {
                        return Err(CliError::DuplicateOption("--detach"));
                    }
                    detach = true;
                }
                unknown => return Err(CliError::UnknownOption(unknown.to_owned())),
            }
            continue;
        }

        let text = argument.into_string().map_err(CliError::NonUtf8Argument)?;
        if image.is_some() {
            return Err(CliError::UnexpectedArgument(text));
        }
        image = Some(text);
    }

    let Some(image) = image else {
        return Err(CliError::MissingImage);
    };
    let args = RunArgs {
        image,
        store,
        kernel,
        timeout: timeout.unwrap_or(DEFAULT_TIMEOUT),
        memory_mib: memory_mib.unwrap_or(QemuResources::DEFAULT_MEMORY_MIB),
        cpus: cpus.unwrap_or(QemuResources::DEFAULT_CPUS),
        detach,
    };
    Ok(if command == "start" {
        Command::Start(args)
    } else {
        Command::Run(args)
    })
}

/// `image build`の引数をparseする。optionはIMAGEとELFの前後どこに
/// 置いてもよく、`--arg`だけが複数回の指定を蓄積する。
fn parse_image_build(arguments: impl IntoIterator<Item = OsString>) -> Result<Command, CliError> {
    let mut image: Option<String> = None;
    let mut elf: Option<PathBuf> = None;
    let mut args: Vec<String> = Vec::new();
    let mut store: Option<PathBuf> = None;

    // `run`と同じく`--opt=value`はoption位置のtokenだけを分割し、
    // 消費した値はOS pathまたはUTF-8引数として不透明に扱う。
    let pending: Vec<OsString> = arguments.into_iter().collect();
    let mut rest = pending.into_iter().peekable();
    while let Some(argument) = rest.next() {
        if is_option(&argument) {
            let text = argument.into_string().map_err(CliError::NonUtf8Argument)?;
            let (name, inline_value) = match text.split_once('=') {
                Some((name, value)) => (name.to_owned(), Some(OsString::from(value))),
                None => (text, None),
            };
            match name.as_str() {
                "--store" => {
                    if store.is_some() {
                        return Err(CliError::DuplicateOption("--store"));
                    }
                    let value = match inline_value {
                        Some(value) => value,
                        None => rest.next().ok_or(CliError::MissingValue("--store"))?,
                    };
                    store = Some(PathBuf::from(value));
                }
                "--arg" => {
                    let value = match inline_value {
                        Some(value) => value,
                        None => rest.next().ok_or(CliError::MissingValue("--arg"))?,
                    };
                    let value = value.into_string().map_err(CliError::NonUtf8Argument)?;
                    args.push(value);
                }
                unknown => return Err(CliError::UnknownOption(unknown.to_owned())),
            }
            continue;
        }

        if image.is_none() {
            let text = argument.into_string().map_err(CliError::NonUtf8Argument)?;
            image = Some(text);
            continue;
        }
        if elf.is_none() {
            elf = Some(PathBuf::from(argument));
            continue;
        }
        let text = argument.into_string().map_err(CliError::NonUtf8Argument)?;
        return Err(CliError::UnexpectedArgument(text));
    }

    let Some(image) = image else {
        return Err(CliError::MissingBuildImage);
    };
    let Some(elf) = elf else {
        return Err(CliError::MissingElf);
    };
    Ok(Command::Image(ImageCommand::Build(ImageBuildArgs {
        image,
        elf,
        args,
        store,
    })))
}

/// image群を入力順に蓄積し、`--arg`を直前のimageへ結び付ける。
fn parse_image_build_multi(
    arguments: impl IntoIterator<Item = OsString>,
) -> Result<Command, CliError> {
    let mut image = None;
    let mut images: Vec<ImageInput> = Vec::new();
    let mut store = None;
    let mut rest = arguments.into_iter();
    while let Some(argument) = rest.next() {
        if is_option(&argument) {
            let text = argument.into_string().map_err(CliError::NonUtf8Argument)?;
            let (name, inline_value) = match text.split_once('=') {
                Some((name, value)) => (name.to_owned(), Some(OsString::from(value))),
                None => (text, None),
            };
            match name.as_str() {
                "--store" => {
                    if store.is_some() {
                        return Err(CliError::DuplicateOption("--store"));
                    }
                    let value = inline_value
                        .or_else(|| rest.next())
                        .ok_or(CliError::MissingValue("--store"))?;
                    store = Some(PathBuf::from(value));
                }
                "--image" => {
                    let value = inline_value
                        .or_else(|| rest.next())
                        .ok_or(CliError::MissingValue("--image"))?;
                    let name = value.into_string().map_err(CliError::NonUtf8Argument)?;
                    let elf = rest.next().ok_or(CliError::MissingValue("--image ELF"))?;
                    if images.iter().any(|input| input.name == name) {
                        return Err(CliError::DuplicateImageName(name));
                    }
                    images.push(ImageInput {
                        name,
                        elf: PathBuf::from(elf),
                        args: Vec::new(),
                    });
                    if images.len() > 4 {
                        return Err(CliError::InvalidImageCount(images.len()));
                    }
                }
                "--arg" => {
                    let input = images.last_mut().ok_or(CliError::ArgBeforeImage)?;
                    let value = inline_value
                        .or_else(|| rest.next())
                        .ok_or(CliError::MissingValue("--arg"))?;
                    input
                        .args
                        .push(value.into_string().map_err(CliError::NonUtf8Argument)?);
                }
                unknown => return Err(CliError::UnknownOption(unknown.to_owned())),
            }
        } else {
            let text = argument.into_string().map_err(CliError::NonUtf8Argument)?;
            if image.replace(text.clone()).is_some() {
                return Err(CliError::UnexpectedArgument(text));
            }
        }
    }
    let image = image.ok_or(CliError::MissingBuildMultiImage)?;
    if images.is_empty() {
        return Err(CliError::InvalidImageCount(0));
    }
    Ok(Command::Image(ImageCommand::BuildMulti(
        ImageBuildMultiArgs {
            image,
            images,
            store,
        },
    )))
}

/// `image import`の引数をparseする。optionはIMAGEとFILEの前後どこに
/// 置いてもよい。
fn parse_image_import(arguments: impl IntoIterator<Item = OsString>) -> Result<Command, CliError> {
    let mut image: Option<String> = None;
    let mut file: Option<PathBuf> = None;
    let mut store: Option<PathBuf> = None;

    let pending: Vec<OsString> = arguments.into_iter().collect();
    let mut rest = pending.into_iter().peekable();
    while let Some(argument) = rest.next() {
        if is_option(&argument) {
            let text = argument.into_string().map_err(CliError::NonUtf8Argument)?;
            let (name, inline_value) = match text.split_once('=') {
                Some((name, value)) => (name.to_owned(), Some(OsString::from(value))),
                None => (text, None),
            };
            match name.as_str() {
                "--store" => {
                    if store.is_some() {
                        return Err(CliError::DuplicateOption("--store"));
                    }
                    let value = match inline_value {
                        Some(value) => value,
                        None => rest.next().ok_or(CliError::MissingValue("--store"))?,
                    };
                    store = Some(PathBuf::from(value));
                }
                unknown => return Err(CliError::UnknownOption(unknown.to_owned())),
            }
            continue;
        }

        if image.is_none() {
            let text = argument.into_string().map_err(CliError::NonUtf8Argument)?;
            image = Some(text);
            continue;
        }
        if file.is_none() {
            file = Some(PathBuf::from(argument));
            continue;
        }
        let text = argument.into_string().map_err(CliError::NonUtf8Argument)?;
        return Err(CliError::UnexpectedArgument(text));
    }

    let Some(image) = image else {
        return Err(CliError::MissingImportImage);
    };
    let Some(file) = file else {
        return Err(CliError::MissingFile);
    };
    Ok(Command::Image(ImageCommand::Import(ImageImportArgs {
        image,
        file,
        store,
    })))
}

/// `image export`の引数をparseする。IMAGEを一つ取り、`--output`は必須で
/// `--store`と共に前後どこに置いてもよい。
fn parse_image_export(arguments: impl IntoIterator<Item = OsString>) -> Result<Command, CliError> {
    let mut image: Option<String> = None;
    let mut output: Option<PathBuf> = None;
    let mut store: Option<PathBuf> = None;

    let pending: Vec<OsString> = arguments.into_iter().collect();
    let mut rest = pending.into_iter().peekable();
    while let Some(argument) = rest.next() {
        if is_option(&argument) {
            let text = argument.into_string().map_err(CliError::NonUtf8Argument)?;
            let (name, inline_value) = match text.split_once('=') {
                Some((name, value)) => (name.to_owned(), Some(OsString::from(value))),
                None => (text, None),
            };
            match name.as_str() {
                "--store" => {
                    if store.is_some() {
                        return Err(CliError::DuplicateOption("--store"));
                    }
                    let value = match inline_value {
                        Some(value) => value,
                        None => rest.next().ok_or(CliError::MissingValue("--store"))?,
                    };
                    store = Some(PathBuf::from(value));
                }
                "--output" => {
                    if output.is_some() {
                        return Err(CliError::DuplicateOption("--output"));
                    }
                    let value = match inline_value {
                        Some(value) => value,
                        None => rest.next().ok_or(CliError::MissingValue("--output"))?,
                    };
                    output = Some(PathBuf::from(value));
                }
                unknown => return Err(CliError::UnknownOption(unknown.to_owned())),
            }
            continue;
        }

        let text = argument.into_string().map_err(CliError::NonUtf8Argument)?;
        if image.is_some() {
            return Err(CliError::UnexpectedArgument(text));
        }
        image = Some(text);
    }

    let Some(image) = image else {
        return Err(CliError::MissingExportImage);
    };
    let Some(output) = output else {
        return Err(CliError::MissingOutput);
    };
    Ok(Command::Image(ImageCommand::Export(ImageExportArgs {
        image,
        output,
        store,
    })))
}

/// `image list`の引数をparseする。positionalは取らない。
fn parse_image_list(arguments: impl IntoIterator<Item = OsString>) -> Result<Command, CliError> {
    let store = parse_store_only(arguments)?;
    Ok(Command::Image(ImageCommand::List(ImageListArgs { store })))
}

/// `ps`の引数をparseする。`--store`だけを取り、positionalは取らない。
fn parse_ps(arguments: impl IntoIterator<Item = OsString>) -> Result<Command, CliError> {
    let store = parse_store_only(arguments)?;
    Ok(Command::Ps(PsArgs { store }))
}

/// `record list`の引数をparseする。`--store`だけを取り、positionalは取らない。
fn parse_record_list(arguments: impl IntoIterator<Item = OsString>) -> Result<Command, CliError> {
    let store = parse_store_only(arguments)?;
    Ok(Command::Record(RecordCommand::List(RecordListArgs {
        store,
    })))
}

/// `--store`だけを取り、positionalを取らないcommandの引数をparseする。
fn parse_store_only(
    arguments: impl IntoIterator<Item = OsString>,
) -> Result<Option<PathBuf>, CliError> {
    let mut store: Option<PathBuf> = None;

    let pending: Vec<OsString> = arguments.into_iter().collect();
    let mut rest = pending.into_iter().peekable();
    while let Some(argument) = rest.next() {
        if is_option(&argument) {
            let text = argument.into_string().map_err(CliError::NonUtf8Argument)?;
            let (name, inline_value) = match text.split_once('=') {
                Some((name, value)) => (name.to_owned(), Some(OsString::from(value))),
                None => (text, None),
            };
            match name.as_str() {
                "--store" => {
                    if store.is_some() {
                        return Err(CliError::DuplicateOption("--store"));
                    }
                    let value = match inline_value {
                        Some(value) => value,
                        None => rest.next().ok_or(CliError::MissingValue("--store"))?,
                    };
                    store = Some(PathBuf::from(value));
                }
                unknown => return Err(CliError::UnknownOption(unknown.to_owned())),
            }
            continue;
        }

        let text = argument.into_string().map_err(CliError::NonUtf8Argument)?;
        return Err(CliError::UnexpectedArgument(text));
    }

    Ok(store)
}

/// `status`は停止用path/期限解決を共有する。記録IDはruntimeでも再検証する。
fn parse_status(arguments: impl IntoIterator<Item = OsString>) -> Result<Command, CliError> {
    let mut wait = false;
    let mut pending = Vec::new();
    let mut value = false;
    for arg in arguments {
        if value {
            value = false;
            pending.push(arg);
            continue;
        }
        if arg == "--store" || arg == "--timeout-ms" {
            value = true;
        }
        if arg == "--wait" {
            if wait {
                return Err(CliError::DuplicateOption("--wait"));
            }
            wait = true;
        } else {
            pending.push(arg);
        }
    }
    let Command::Stop(query) = parse_observation(pending).map_err(|e| {
        if matches!(e, CliError::MissingStopId) {
            CliError::MissingStatusId
        } else {
            e
        }
    })?
    else {
        unreachable!()
    };
    Ok(Command::Status(StatusArgs { query, wait }))
}

/// `logs`の引数をparseする。
fn parse_logs(arguments: impl IntoIterator<Item = OsString>) -> Result<Command, CliError> {
    let target = parse_record_target(arguments, true, CliError::MissingLogsId)?;
    Ok(Command::Logs(LogsArgs {
        id: target.id,
        follow: target.follow,
        tail: target.tail,
        store: target.store,
    }))
}

/// `record remove`の引数をparseする。
fn parse_record_remove(arguments: impl IntoIterator<Item = OsString>) -> Result<Command, CliError> {
    let target = parse_record_target(arguments, false, CliError::MissingRemoveId)?;
    Ok(Command::Record(RecordCommand::Remove(RecordRemoveArgs {
        id: target.id,
        store: target.store,
    })))
}

/// `record prune`の引数をparseする。flagの規則は`image prune`と同じである。
fn parse_record_prune(arguments: impl IntoIterator<Item = OsString>) -> Result<Command, CliError> {
    let flags = parse_prune_flags(arguments)?;
    Ok(Command::Record(RecordCommand::Prune(RecordPruneArgs {
        dry_run: flags.dry_run,
        force: flags.force,
        store: flags.store,
    })))
}

/// 記録IDを一つ取るcommandの引数。
struct RecordTarget {
    id: String,
    store: Option<PathBuf>,
    follow: bool,
    tail: Option<usize>,
}

/// 記録IDを一つ取るcommandの引数をparseする。`--store`と、`logs`がtrueの
/// ときだけ受け付ける値なしの`--follow`と`--tail N`は、記録IDの前後どこに
/// 置いてもよい。対象は`start`の保存記録だけなので、`i-<pid>`や期限は受け
/// 付けず、記録IDはstoreを引く前にcanonicalな形だけへ絞る。記録IDがなければ
/// `missing`を返す。
fn parse_record_target(
    arguments: impl IntoIterator<Item = OsString>,
    logs: bool,
    missing: CliError,
) -> Result<RecordTarget, CliError> {
    let mut id: Option<String> = None;
    let mut store: Option<PathBuf> = None;
    let mut follow = false;
    let mut tail: Option<usize> = None;

    let mut rest = arguments.into_iter();
    while let Some(argument) = rest.next() {
        if is_option(&argument) {
            let text = argument.into_string().map_err(CliError::NonUtf8Argument)?;
            let (name, inline_value) = match text.split_once('=') {
                Some((name, value)) => (name.to_owned(), Some(OsString::from(value))),
                None => (text, None),
            };
            match name.as_str() {
                "--follow" if logs => {
                    if inline_value.is_some() {
                        return Err(CliError::UnexpectedValue("--follow"));
                    }
                    if follow {
                        return Err(CliError::DuplicateOption("--follow"));
                    }
                    follow = true;
                }
                "--tail" if logs => {
                    if tail.is_some() {
                        return Err(CliError::DuplicateOption("--tail"));
                    }
                    let value = match inline_value {
                        Some(value) => value,
                        None => rest.next().ok_or(CliError::MissingValue("--tail"))?,
                    };
                    let value = value.into_string().map_err(CliError::NonUtf8Argument)?;
                    tail = Some(parse_tail(&value)?);
                }
                "--store" => {
                    if store.is_some() {
                        return Err(CliError::DuplicateOption("--store"));
                    }
                    let value = match inline_value {
                        Some(value) => value,
                        None => rest.next().ok_or(CliError::MissingValue("--store"))?,
                    };
                    store = Some(PathBuf::from(value));
                }
                unknown => return Err(CliError::UnknownOption(unknown.to_owned())),
            }
            continue;
        }

        let text = argument.into_string().map_err(CliError::NonUtf8Argument)?;
        if id.is_some() {
            return Err(CliError::UnexpectedArgument(text));
        }
        id = Some(text);
    }

    let id = id.ok_or(missing)?;
    if !is_record_id(&id) {
        return Err(CliError::InvalidRecordId(id));
    }
    Ok(RecordTarget {
        id,
        store,
        follow,
        tail,
    })
}

/// `--tail`の値を読む。`tail -n +N`のような符号付きの形と取り違えないよう、
/// ASCIIの数字だけからなる値を受け付ける。
fn parse_tail(value: &str) -> Result<usize, CliError> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(CliError::InvalidTail(value.to_owned()));
    }
    value
        .parse()
        .map_err(|_| CliError::InvalidTail(value.to_owned()))
}

/// `status`は`stop`と同じ構文で、同じ二種類のIDを受理する。
fn parse_observation(arguments: Vec<OsString>) -> Result<Command, CliError> {
    parse_stop(arguments)
}

/// `stop`の引数をparseする。`--store`と`--timeout-ms`はIDの前後
/// どこに置いてもよい。IDは`i-<pid>`か記録ID (`r-<pid>-<token>-<seq>`)
/// のcanonicalな形だけを受理する。
fn parse_stop(arguments: impl IntoIterator<Item = OsString>) -> Result<Command, CliError> {
    let mut id: Option<String> = None;
    let mut store: Option<PathBuf> = None;
    let mut timeout: Option<Duration> = None;

    let pending: Vec<OsString> = arguments.into_iter().collect();
    let mut rest = pending.into_iter().peekable();
    while let Some(argument) = rest.next() {
        if is_option(&argument) {
            let text = argument.into_string().map_err(CliError::NonUtf8Argument)?;
            let (name, inline_value) = match text.split_once('=') {
                Some((name, value)) => (name.to_owned(), Some(OsString::from(value))),
                None => (text, None),
            };
            match name.as_str() {
                "--store" => {
                    if store.is_some() {
                        return Err(CliError::DuplicateOption("--store"));
                    }
                    let value = match inline_value {
                        Some(value) => value,
                        None => rest.next().ok_or(CliError::MissingValue("--store"))?,
                    };
                    store = Some(PathBuf::from(value));
                }
                "--timeout-ms" => {
                    if timeout.is_some() {
                        return Err(CliError::DuplicateOption("--timeout-ms"));
                    }
                    let value = match inline_value {
                        Some(value) => value,
                        None => rest.next().ok_or(CliError::MissingValue("--timeout-ms"))?,
                    };
                    let value = value.into_string().map_err(CliError::NonUtf8Argument)?;
                    timeout = Some(parse_timeout(&value)?);
                }
                unknown => return Err(CliError::UnknownOption(unknown.to_owned())),
            }
            continue;
        }

        let text = argument.into_string().map_err(CliError::NonUtf8Argument)?;
        if id.is_some() {
            return Err(CliError::UnexpectedArgument(text));
        }
        id = Some(text);
    }

    let Some(id) = id else {
        return Err(CliError::MissingStopId);
    };
    if !is_instance_id(&id) && !is_record_id(&id) {
        return Err(CliError::InvalidInstanceId(id));
    }
    Ok(Command::Stop(StopArgs {
        id,
        store,
        timeout: timeout.unwrap_or(DEFAULT_STOP_TIMEOUT),
    }))
}

/// 保存名のcanonical表記だけを受理し、path traversalを排除する。
pub fn is_record_id(id: &str) -> bool {
    let parts: Vec<_> = id.split('-').collect();
    parts.len() == 4
        && parts[0] == "r"
        && parts[1..].iter().enumerate().all(|(index, digits)| {
            digits.parse::<u64>().is_ok_and(|n| {
                n.to_string() == *digits
                    && (index > 1 || n > 0)
                    && (index != 0 || n <= u32::MAX as u64)
            })
        })
}

/// `i-<pid>`のcanonicalな形かを検査する。`i-042`やu32に収まらない値は
/// state file名として存在し得ないため受理しない。
fn is_instance_id(id: &str) -> bool {
    let Some(digits) = id.strip_prefix("i-") else {
        return false;
    };
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    let Ok(pid) = digits.parse::<u32>() else {
        return false;
    };
    id == format!("i-{pid}")
}

/// `image inspect`の引数をparseする。optionはIMAGEの前後どこに置いてもよい。
fn parse_image_inspect(arguments: impl IntoIterator<Item = OsString>) -> Result<Command, CliError> {
    let mut image: Option<String> = None;
    let mut store: Option<PathBuf> = None;

    let pending: Vec<OsString> = arguments.into_iter().collect();
    let mut rest = pending.into_iter().peekable();
    while let Some(argument) = rest.next() {
        if is_option(&argument) {
            let text = argument.into_string().map_err(CliError::NonUtf8Argument)?;
            let (name, inline_value) = match text.split_once('=') {
                Some((name, value)) => (name.to_owned(), Some(OsString::from(value))),
                None => (text, None),
            };
            match name.as_str() {
                "--store" => {
                    if store.is_some() {
                        return Err(CliError::DuplicateOption("--store"));
                    }
                    let value = match inline_value {
                        Some(value) => value,
                        None => rest.next().ok_or(CliError::MissingValue("--store"))?,
                    };
                    store = Some(PathBuf::from(value));
                }
                unknown => return Err(CliError::UnknownOption(unknown.to_owned())),
            }
            continue;
        }

        let text = argument.into_string().map_err(CliError::NonUtf8Argument)?;
        if image.is_some() {
            return Err(CliError::UnexpectedArgument(text));
        }
        image = Some(text);
    }

    let Some(image) = image else {
        return Err(CliError::MissingInspectImage);
    };
    Ok(Command::Image(ImageCommand::Inspect(ImageInspectArgs {
        image,
        store,
    })))
}

/// `doctor`の引数をparseする。`--store`と`--kernel`だけを取り、
/// positionalは取らない。
fn parse_doctor(arguments: impl IntoIterator<Item = OsString>) -> Result<Command, CliError> {
    let mut store: Option<PathBuf> = None;
    let mut kernel: Option<PathBuf> = None;

    let pending: Vec<OsString> = arguments.into_iter().collect();
    let mut rest = pending.into_iter().peekable();
    while let Some(argument) = rest.next() {
        if is_option(&argument) {
            let text = argument.into_string().map_err(CliError::NonUtf8Argument)?;
            let (name, inline_value) = match text.split_once('=') {
                Some((name, value)) => (name.to_owned(), Some(OsString::from(value))),
                None => (text, None),
            };
            match name.as_str() {
                "--store" => {
                    if store.is_some() {
                        return Err(CliError::DuplicateOption("--store"));
                    }
                    let value = match inline_value {
                        Some(value) => value,
                        None => rest.next().ok_or(CliError::MissingValue("--store"))?,
                    };
                    store = Some(PathBuf::from(value));
                }
                "--kernel" => {
                    if kernel.is_some() {
                        return Err(CliError::DuplicateOption("--kernel"));
                    }
                    let value = match inline_value {
                        Some(value) => value,
                        None => rest.next().ok_or(CliError::MissingValue("--kernel"))?,
                    };
                    kernel = Some(PathBuf::from(value));
                }
                unknown => return Err(CliError::UnknownOption(unknown.to_owned())),
            }
            continue;
        }

        let text = argument.into_string().map_err(CliError::NonUtf8Argument)?;
        return Err(CliError::UnexpectedArgument(text));
    }

    Ok(Command::Doctor(DoctorArgs { store, kernel }))
}

/// `image tag`の引数をparseする。SOURCEとTARGETを順に一つずつ取り、
/// `--store`を前後どこに置いてもよい。どちらもtagとしてUTF-8に限る。
fn parse_image_tag(arguments: impl IntoIterator<Item = OsString>) -> Result<Command, CliError> {
    let mut source: Option<String> = None;
    let mut target: Option<String> = None;
    let mut store: Option<PathBuf> = None;

    let pending: Vec<OsString> = arguments.into_iter().collect();
    let mut rest = pending.into_iter().peekable();
    while let Some(argument) = rest.next() {
        if is_option(&argument) {
            let text = argument.into_string().map_err(CliError::NonUtf8Argument)?;
            let (name, inline_value) = match text.split_once('=') {
                Some((name, value)) => (name.to_owned(), Some(OsString::from(value))),
                None => (text, None),
            };
            match name.as_str() {
                "--store" => {
                    if store.is_some() {
                        return Err(CliError::DuplicateOption("--store"));
                    }
                    let value = match inline_value {
                        Some(value) => value,
                        None => rest.next().ok_or(CliError::MissingValue("--store"))?,
                    };
                    store = Some(PathBuf::from(value));
                }
                unknown => return Err(CliError::UnknownOption(unknown.to_owned())),
            }
            continue;
        }

        let text = argument.into_string().map_err(CliError::NonUtf8Argument)?;
        if source.is_none() {
            source = Some(text);
        } else if target.is_none() {
            target = Some(text);
        } else {
            return Err(CliError::UnexpectedArgument(text));
        }
    }

    let Some(source) = source else {
        return Err(CliError::MissingTagSource);
    };
    let Some(target) = target else {
        return Err(CliError::MissingTagTarget);
    };
    Ok(Command::Image(ImageCommand::Tag(ImageTagArgs {
        source,
        target,
        store,
    })))
}

/// `image remove`の引数をparseする。`inspect`と同じくIMAGEを一つ取り、
/// `--store`を前後どこに置いてもよい。
fn parse_image_remove(arguments: impl IntoIterator<Item = OsString>) -> Result<Command, CliError> {
    let mut image: Option<String> = None;
    let mut store: Option<PathBuf> = None;

    let pending: Vec<OsString> = arguments.into_iter().collect();
    let mut rest = pending.into_iter().peekable();
    while let Some(argument) = rest.next() {
        if is_option(&argument) {
            let text = argument.into_string().map_err(CliError::NonUtf8Argument)?;
            let (name, inline_value) = match text.split_once('=') {
                Some((name, value)) => (name.to_owned(), Some(OsString::from(value))),
                None => (text, None),
            };
            match name.as_str() {
                "--store" => {
                    if store.is_some() {
                        return Err(CliError::DuplicateOption("--store"));
                    }
                    let value = match inline_value {
                        Some(value) => value,
                        None => rest.next().ok_or(CliError::MissingValue("--store"))?,
                    };
                    store = Some(PathBuf::from(value));
                }
                unknown => return Err(CliError::UnknownOption(unknown.to_owned())),
            }
            continue;
        }

        let text = argument.into_string().map_err(CliError::NonUtf8Argument)?;
        if image.is_some() {
            return Err(CliError::UnexpectedArgument(text));
        }
        image = Some(text);
    }

    let Some(image) = image else {
        return Err(CliError::MissingRemoveImage);
    };
    Ok(Command::Image(ImageCommand::Remove(ImageRemoveArgs {
        image,
        store,
    })))
}

/// `image prune`の引数をparseする。
fn parse_image_prune(arguments: impl IntoIterator<Item = OsString>) -> Result<Command, CliError> {
    let flags = parse_prune_flags(arguments)?;
    Ok(Command::Image(ImageCommand::Prune(ImagePruneArgs {
        dry_run: flags.dry_run,
        force: flags.force,
        store: flags.store,
    })))
}

/// `image prune`と`record prune`が共有するflag。
struct PruneFlags {
    dry_run: bool,
    force: bool,
    store: Option<PathBuf>,
}

/// prune系commandの引数をparseする。positionalは取らず、`--store`と
/// 値なしflagの`--dry-run`と`--force`だけを一度ずつ指定できる。
/// `--dry-run`と`--force`は同時に指定できない。
fn parse_prune_flags(
    arguments: impl IntoIterator<Item = OsString>,
) -> Result<PruneFlags, CliError> {
    let mut dry_run = false;
    let mut force = false;
    let mut store: Option<PathBuf> = None;

    let pending: Vec<OsString> = arguments.into_iter().collect();
    let mut rest = pending.into_iter().peekable();
    while let Some(argument) = rest.next() {
        if is_option(&argument) {
            let text = argument.into_string().map_err(CliError::NonUtf8Argument)?;
            let (name, inline_value) = match text.split_once('=') {
                Some((name, value)) => (name.to_owned(), Some(OsString::from(value))),
                None => (text, None),
            };
            match name.as_str() {
                "--store" => {
                    if store.is_some() {
                        return Err(CliError::DuplicateOption("--store"));
                    }
                    let value = match inline_value {
                        Some(value) => value,
                        None => rest.next().ok_or(CliError::MissingValue("--store"))?,
                    };
                    store = Some(PathBuf::from(value));
                }
                "--dry-run" => {
                    if inline_value.is_some() {
                        return Err(CliError::UnexpectedValue("--dry-run"));
                    }
                    if dry_run {
                        return Err(CliError::DuplicateOption("--dry-run"));
                    }
                    dry_run = true;
                }
                "--force" => {
                    if inline_value.is_some() {
                        return Err(CliError::UnexpectedValue("--force"));
                    }
                    if force {
                        return Err(CliError::DuplicateOption("--force"));
                    }
                    force = true;
                }
                unknown => return Err(CliError::UnknownOption(unknown.to_owned())),
            }
            continue;
        }

        let text = argument.into_string().map_err(CliError::NonUtf8Argument)?;
        return Err(CliError::UnexpectedArgument(text));
    }

    if dry_run && force {
        return Err(CliError::ConflictingOptions("--dry-run", "--force"));
    }
    Ok(PruneFlags {
        dry_run,
        force,
        store,
    })
}

/// `image export-oci`の引数をparseする。IMAGEを一つ取り、`--output`は必須で
/// `--store`は任意である。
fn parse_image_export_oci(
    arguments: impl IntoIterator<Item = OsString>,
) -> Result<Command, CliError> {
    let mut image: Option<String> = None;
    let mut output: Option<PathBuf> = None;
    let mut store: Option<PathBuf> = None;

    let pending: Vec<OsString> = arguments.into_iter().collect();
    let mut rest = pending.into_iter().peekable();
    while let Some(argument) = rest.next() {
        if is_option(&argument) {
            let text = argument.into_string().map_err(CliError::NonUtf8Argument)?;
            let (name, inline_value) = match text.split_once('=') {
                Some((name, value)) => (name.to_owned(), Some(OsString::from(value))),
                None => (text, None),
            };
            match name.as_str() {
                "--store" => {
                    if store.is_some() {
                        return Err(CliError::DuplicateOption("--store"));
                    }
                    let value = match inline_value {
                        Some(value) => value,
                        None => rest.next().ok_or(CliError::MissingValue("--store"))?,
                    };
                    store = Some(PathBuf::from(value));
                }
                "--output" => {
                    if output.is_some() {
                        return Err(CliError::DuplicateOption("--output"));
                    }
                    let value = match inline_value {
                        Some(value) => value,
                        None => rest.next().ok_or(CliError::MissingValue("--output"))?,
                    };
                    output = Some(PathBuf::from(value));
                }
                unknown => return Err(CliError::UnknownOption(unknown.to_owned())),
            }
            continue;
        }

        let text = argument.into_string().map_err(CliError::NonUtf8Argument)?;
        if image.is_some() {
            return Err(CliError::UnexpectedArgument(text));
        }
        image = Some(text);
    }

    let Some(image) = image else {
        return Err(CliError::MissingExportOciImage);
    };
    let Some(output) = output else {
        return Err(CliError::MissingExportOciOutput);
    };
    Ok(Command::Image(ImageCommand::ExportOci(
        ImageExportOciArgs {
            image,
            output,
            store,
        },
    )))
}

/// `image import-oci`の引数をparseする。IMAGEとDIRの二つを取り、`--store`
/// は任意である。
fn parse_image_import_oci(
    arguments: impl IntoIterator<Item = OsString>,
) -> Result<Command, CliError> {
    let mut image: Option<String> = None;
    let mut dir: Option<PathBuf> = None;
    let mut store: Option<PathBuf> = None;

    let pending: Vec<OsString> = arguments.into_iter().collect();
    let mut rest = pending.into_iter().peekable();
    while let Some(argument) = rest.next() {
        if is_option(&argument) {
            let text = argument.into_string().map_err(CliError::NonUtf8Argument)?;
            let (name, inline_value) = match text.split_once('=') {
                Some((name, value)) => (name.to_owned(), Some(OsString::from(value))),
                None => (text, None),
            };
            match name.as_str() {
                "--store" => {
                    if store.is_some() {
                        return Err(CliError::DuplicateOption("--store"));
                    }
                    let value = match inline_value {
                        Some(value) => value,
                        None => rest.next().ok_or(CliError::MissingValue("--store"))?,
                    };
                    store = Some(PathBuf::from(value));
                }
                unknown => return Err(CliError::UnknownOption(unknown.to_owned())),
            }
            continue;
        }

        if image.is_none() {
            let text = argument.into_string().map_err(CliError::NonUtf8Argument)?;
            image = Some(text);
        } else if dir.is_none() {
            dir = Some(PathBuf::from(argument));
        } else {
            let text = argument.into_string().map_err(CliError::NonUtf8Argument)?;
            return Err(CliError::UnexpectedArgument(text));
        }
    }

    let Some(image) = image else {
        return Err(CliError::MissingImportOciImage);
    };
    let Some(dir) = dir else {
        return Err(CliError::MissingImportOciDir);
    };
    Ok(Command::Image(ImageCommand::ImportOci(
        ImageImportOciArgs { image, dir, store },
    )))
}

/// `image pull-oci`の引数をparseする。IMAGEとREFERENCEの二つを取り、
/// `--store`は任意である。
fn parse_image_pull_oci(
    arguments: impl IntoIterator<Item = OsString>,
) -> Result<Command, CliError> {
    let mut image: Option<String> = None;
    let mut reference: Option<String> = None;
    let mut store: Option<PathBuf> = None;

    let pending: Vec<OsString> = arguments.into_iter().collect();
    let mut rest = pending.into_iter().peekable();
    while let Some(argument) = rest.next() {
        if is_option(&argument) {
            let text = argument.into_string().map_err(CliError::NonUtf8Argument)?;
            let (name, inline_value) = match text.split_once('=') {
                Some((name, value)) => (name.to_owned(), Some(OsString::from(value))),
                None => (text, None),
            };
            match name.as_str() {
                "--store" => {
                    if store.is_some() {
                        return Err(CliError::DuplicateOption("--store"));
                    }
                    let value = match inline_value {
                        Some(value) => value,
                        None => rest.next().ok_or(CliError::MissingValue("--store"))?,
                    };
                    store = Some(PathBuf::from(value));
                }
                unknown => return Err(CliError::UnknownOption(unknown.to_owned())),
            }
            continue;
        }

        let text = argument.into_string().map_err(CliError::NonUtf8Argument)?;
        if image.is_none() {
            image = Some(text);
        } else if reference.is_none() {
            reference = Some(text);
        } else {
            return Err(CliError::UnexpectedArgument(text));
        }
    }

    let Some(image) = image else {
        return Err(CliError::MissingPullOciImage);
    };
    let Some(reference) = reference else {
        return Err(CliError::MissingPullOciReference);
    };
    Ok(Command::Image(ImageCommand::PullOci(ImagePullOciArgs {
        image,
        reference,
        store,
    })))
}

/// 引数を取らないcommandを確定する。後続のtokenは、optionの形でも
/// 受け付けず、打ち間違いとして型付きerrorにする。
fn parse_bare_command(
    arguments: impl Iterator<Item = OsString>,
    command: Command,
) -> Result<Command, CliError> {
    let mut arguments = arguments;
    if let Some(extra) = arguments.next() {
        let extra = extra.into_string().map_err(CliError::NonUtf8Argument)?;
        return Err(CliError::UnexpectedArgument(extra));
    }
    Ok(command)
}

fn is_option(argument: &OsString) -> bool {
    argument.as_encoded_bytes().starts_with(b"-") && argument.len() > 1
}

fn parse_timeout(value: &str) -> Result<Duration, CliError> {
    let millis: u64 = value
        .parse()
        .map_err(|_| CliError::InvalidTimeout(value.to_owned()))?;
    if millis == 0 {
        return Err(CliError::ZeroTimeout);
    }
    Ok(Duration::from_millis(millis))
}

fn parse_memory(value: &str) -> Result<u32, CliError> {
    let memory_mib: u32 = value
        .parse()
        .map_err(|_| CliError::InvalidMemory(value.to_owned()))?;
    if !(QemuResources::MIN_MEMORY_MIB..=QemuResources::MAX_MEMORY_MIB).contains(&memory_mib) {
        return Err(CliError::MemoryOutOfRange(memory_mib));
    }
    Ok(memory_mib)
}

fn parse_cpus(value: &str) -> Result<u32, CliError> {
    let cpus: u32 = value
        .parse()
        .map_err(|_| CliError::InvalidCpus(value.to_owned()))?;
    if !(QemuResources::MIN_CPUS..=QemuResources::MAX_CPUS).contains(&cpus) {
        return Err(CliError::CpusOutOfRange(cpus));
    }
    Ok(cpus)
}

/// 実行時環境から既定pathを読む境界。testでは偽装できる。
pub trait Environ {
    /// `MINICTR_STORE`の値。
    fn store_override(&self) -> Option<OsString>;
    /// `MINICTR_KERNEL`の値。
    fn kernel_override(&self) -> Option<OsString>;
    /// `HOME`の値。
    fn home(&self) -> Option<OsString>;
}

/// 実際のprocess環境。
pub struct RealEnv;

impl Environ for RealEnv {
    fn store_override(&self) -> Option<OsString> {
        std::env::var_os("MINICTR_STORE")
    }

    fn kernel_override(&self) -> Option<OsString> {
        std::env::var_os("MINICTR_KERNEL")
    }

    fn home(&self) -> Option<OsString> {
        std::env::var_os("HOME")
    }
}

/// parse済み引数と環境から実行時pathを解決する。
pub fn resolve(args: &RunArgs, env: &dyn Environ) -> Result<ResolvedRun, CliError> {
    let store = match &args.store {
        Some(path) => path.clone(),
        None => match env.store_override() {
            Some(path) => PathBuf::from(path),
            None => default_store_root(env)?,
        },
    };
    let kernel = match &args.kernel {
        Some(path) => path.clone(),
        None => match env.kernel_override() {
            Some(path) => PathBuf::from(path),
            None => default_kernel_path(env)?,
        },
    };
    Ok(ResolvedRun {
        image: args.image.clone(),
        store,
        kernel,
        timeout: args.timeout,
        memory_mib: args.memory_mib,
        cpus: args.cpus,
        detach: args.detach,
    })
}

/// parse済み`stop`引数と環境からstore pathを解決する。
pub fn resolve_stop(args: &StopArgs, env: &dyn Environ) -> Result<ResolvedStop, CliError> {
    let store = match &args.store {
        Some(path) => path.clone(),
        None => match env.store_override() {
            Some(path) => PathBuf::from(path),
            None => default_store_root(env)?,
        },
    };
    Ok(ResolvedStop {
        id: args.id.clone(),
        store,
        timeout: args.timeout,
    })
}

/// parse済み`logs`引数と環境からstore pathを解決する。
/// `run`と同じ優先順位で解決し、環境は変更しない。
pub fn resolve_logs(args: &LogsArgs, env: &dyn Environ) -> Result<ResolvedLogs, CliError> {
    let store = match &args.store {
        Some(path) => path.clone(),
        None => match env.store_override() {
            Some(path) => PathBuf::from(path),
            None => default_store_root(env)?,
        },
    };
    Ok(ResolvedLogs {
        id: args.id.clone(),
        follow: args.follow,
        tail: args.tail,
        store,
    })
}

/// parse済み`record list`引数と環境からstore pathを解決する。
/// `run`と同じ優先順位で解決し、環境は変更しない。
pub fn resolve_record_list(
    args: &RecordListArgs,
    env: &dyn Environ,
) -> Result<ResolvedRecordList, CliError> {
    let store = match &args.store {
        Some(path) => path.clone(),
        None => match env.store_override() {
            Some(path) => PathBuf::from(path),
            None => default_store_root(env)?,
        },
    };
    Ok(ResolvedRecordList { store })
}

/// parse済み`record remove`引数と環境からstore pathを解決する。
/// `run`と同じ優先順位で解決し、環境は変更しない。
pub fn resolve_record_remove(
    args: &RecordRemoveArgs,
    env: &dyn Environ,
) -> Result<ResolvedRecordRemove, CliError> {
    let store = match &args.store {
        Some(path) => path.clone(),
        None => match env.store_override() {
            Some(path) => PathBuf::from(path),
            None => default_store_root(env)?,
        },
    };
    Ok(ResolvedRecordRemove {
        id: args.id.clone(),
        store,
    })
}

/// parse済み`record prune`引数と環境からstore pathを解決する。
/// `run`と同じ優先順位で解決し、環境は変更しない。
pub fn resolve_record_prune(
    args: &RecordPruneArgs,
    env: &dyn Environ,
) -> Result<ResolvedRecordPrune, CliError> {
    let store = match &args.store {
        Some(path) => path.clone(),
        None => match env.store_override() {
            Some(path) => PathBuf::from(path),
            None => default_store_root(env)?,
        },
    };
    Ok(ResolvedRecordPrune {
        force: args.force,
        store,
    })
}

/// parse済み`doctor`引数と環境から診断対象pathを解決する。
/// `run`と同じ優先順位で解決し、環境は変更しない。
pub fn resolve_doctor(args: &DoctorArgs, env: &dyn Environ) -> Result<ResolvedDoctor, CliError> {
    let store = match &args.store {
        Some(path) => path.clone(),
        None => match env.store_override() {
            Some(path) => PathBuf::from(path),
            None => default_store_root(env)?,
        },
    };
    let kernel = match &args.kernel {
        Some(path) => path.clone(),
        None => match env.kernel_override() {
            Some(path) => PathBuf::from(path),
            None => default_kernel_path(env)?,
        },
    };
    Ok(ResolvedDoctor { store, kernel })
}

/// parse済み`image build`引数と環境からstore pathを解決する。
pub fn resolve_build(args: &ImageBuildArgs, env: &dyn Environ) -> Result<ResolvedBuild, CliError> {
    let store = match &args.store {
        Some(path) => path.clone(),
        None => match env.store_override() {
            Some(path) => PathBuf::from(path),
            None => default_store_root(env)?,
        },
    };
    Ok(ResolvedBuild {
        image: args.image.clone(),
        elf: args.elf.clone(),
        args: args.args.clone(),
        store,
    })
}

/// parse済みmulti-image buildのstore pathを環境から解決する。
pub fn resolve_build_multi(
    args: &ImageBuildMultiArgs,
    env: &dyn Environ,
) -> Result<ResolvedBuildMulti, CliError> {
    let store = match &args.store {
        Some(path) => path.clone(),
        None => match env.store_override() {
            Some(path) => PathBuf::from(path),
            None => default_store_root(env)?,
        },
    };
    Ok(ResolvedBuildMulti {
        image: args.image.clone(),
        images: args.images.clone(),
        store,
    })
}

/// parse済み`image import`引数と環境からstore pathを解決する。
pub fn resolve_import(
    args: &ImageImportArgs,
    env: &dyn Environ,
) -> Result<ResolvedImport, CliError> {
    let store = match &args.store {
        Some(path) => path.clone(),
        None => match env.store_override() {
            Some(path) => PathBuf::from(path),
            None => default_store_root(env)?,
        },
    };
    Ok(ResolvedImport {
        image: args.image.clone(),
        file: args.file.clone(),
        store,
    })
}

/// parse済み`image export`引数と環境からstore pathを解決する。
pub fn resolve_export(
    args: &ImageExportArgs,
    env: &dyn Environ,
) -> Result<ResolvedExport, CliError> {
    let store = match &args.store {
        Some(path) => path.clone(),
        None => match env.store_override() {
            Some(path) => PathBuf::from(path),
            None => default_store_root(env)?,
        },
    };
    Ok(ResolvedExport {
        image: args.image.clone(),
        output: args.output.clone(),
        store,
    })
}

/// parse済み`image list`引数と環境からstore pathを解決する。
pub fn resolve_list(args: &ImageListArgs, env: &dyn Environ) -> Result<ResolvedList, CliError> {
    let store = match &args.store {
        Some(path) => path.clone(),
        None => match env.store_override() {
            Some(path) => PathBuf::from(path),
            None => default_store_root(env)?,
        },
    };
    Ok(ResolvedList { store })
}

/// parse済み`ps`引数と環境からstore pathを解決する。
pub fn resolve_ps(args: &PsArgs, env: &dyn Environ) -> Result<ResolvedPs, CliError> {
    let store = match &args.store {
        Some(path) => path.clone(),
        None => match env.store_override() {
            Some(path) => PathBuf::from(path),
            None => default_store_root(env)?,
        },
    };
    Ok(ResolvedPs { store })
}

/// parse済み`image inspect`引数と環境からstore pathを解決する。
pub fn resolve_inspect(
    args: &ImageInspectArgs,
    env: &dyn Environ,
) -> Result<ResolvedInspect, CliError> {
    let store = match &args.store {
        Some(path) => path.clone(),
        None => match env.store_override() {
            Some(path) => PathBuf::from(path),
            None => default_store_root(env)?,
        },
    };
    Ok(ResolvedInspect {
        image: args.image.clone(),
        store,
    })
}

/// parse済み`image tag`引数と環境からstore pathを解決する。
pub fn resolve_tag(args: &ImageTagArgs, env: &dyn Environ) -> Result<ResolvedTag, CliError> {
    let store = match &args.store {
        Some(path) => path.clone(),
        None => match env.store_override() {
            Some(path) => PathBuf::from(path),
            None => default_store_root(env)?,
        },
    };
    Ok(ResolvedTag {
        source: args.source.clone(),
        target: args.target.clone(),
        store,
    })
}

/// parse済み`image remove`引数と環境からstore pathを解決する。
pub fn resolve_remove(
    args: &ImageRemoveArgs,
    env: &dyn Environ,
) -> Result<ResolvedRemove, CliError> {
    let store = match &args.store {
        Some(path) => path.clone(),
        None => match env.store_override() {
            Some(path) => PathBuf::from(path),
            None => default_store_root(env)?,
        },
    };
    Ok(ResolvedRemove {
        image: args.image.clone(),
        store,
    })
}

/// parse済み`image prune`引数と環境からstore pathを解決する。
pub fn resolve_prune(args: &ImagePruneArgs, env: &dyn Environ) -> Result<ResolvedPrune, CliError> {
    let store = match &args.store {
        Some(path) => path.clone(),
        None => match env.store_override() {
            Some(path) => PathBuf::from(path),
            None => default_store_root(env)?,
        },
    };
    Ok(ResolvedPrune {
        force: args.force,
        store,
    })
}

/// parse済み`image export-oci`引数と環境からstore pathを解決する。
pub fn resolve_export_oci(
    args: &ImageExportOciArgs,
    env: &dyn Environ,
) -> Result<ResolvedExportOci, CliError> {
    let store = match &args.store {
        Some(path) => path.clone(),
        None => match env.store_override() {
            Some(path) => PathBuf::from(path),
            None => default_store_root(env)?,
        },
    };
    Ok(ResolvedExportOci {
        image: args.image.clone(),
        output: args.output.clone(),
        store,
    })
}

/// parse済み`image import-oci`引数と環境からstore pathを解決する。
pub fn resolve_import_oci(
    args: &ImageImportOciArgs,
    env: &dyn Environ,
) -> Result<ResolvedImportOci, CliError> {
    let store = match &args.store {
        Some(path) => path.clone(),
        None => match env.store_override() {
            Some(path) => PathBuf::from(path),
            None => default_store_root(env)?,
        },
    };
    Ok(ResolvedImportOci {
        image: args.image.clone(),
        dir: args.dir.clone(),
        store,
    })
}

/// parse済み`image pull-oci`引数と環境からstore pathを解決する。
pub fn resolve_pull_oci(
    args: &ImagePullOciArgs,
    env: &dyn Environ,
) -> Result<ResolvedPullOci, CliError> {
    let store = match &args.store {
        Some(path) => path.clone(),
        None => match env.store_override() {
            Some(path) => PathBuf::from(path),
            None => default_store_root(env)?,
        },
    };
    Ok(ResolvedPullOci {
        image: args.image.clone(),
        reference: args.reference.clone(),
        store,
    })
}

fn default_store_root(env: &dyn Environ) -> Result<PathBuf, CliError> {
    let home = env.home().ok_or(CliError::MissingHome)?;
    let mut root = PathBuf::from(home);
    root.push(".minicontainer");
    Ok(root)
}

fn default_kernel_path(env: &dyn Environ) -> Result<PathBuf, CliError> {
    let mut root = default_store_root(env)?;
    root.push("minios-kernel");
    Ok(root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    /// UTF-8引数からのparse。binary本体は`parse_os`を使うが、testの可読性の
    /// ため同じ呼び出し形を提供する。
    fn parse(arguments: impl IntoIterator<Item = impl AsRef<str>>) -> Result<Command, CliError> {
        parse_os(
            arguments
                .into_iter()
                .map(|argument| OsString::from(argument.as_ref())),
        )
    }

    #[test]
    fn recognizes_explicit_multi_image_build() {
        assert_eq!(
            parse([
                "image",
                "build-multi",
                "pair",
                "--image",
                "first",
                "./a.elf"
            ]),
            Ok(Command::Image(ImageCommand::BuildMulti(
                ImageBuildMultiArgs {
                    image: "pair".into(),
                    images: vec![ImageInput {
                        name: "first".into(),
                        elf: "./a.elf".into(),
                        args: vec![]
                    }],
                    store: None,
                }
            )))
        );
    }

    #[test]
    fn multi_build_preserves_order_grouping_and_literal_values() {
        let Command::Image(ImageCommand::BuildMulti(args)) = parse([
            "image",
            "build-multi",
            "--store=./store",
            "pair",
            "--image=first",
            "same.elf",
            "--arg",
            "--image",
            "--arg=one",
            "--image",
            "second",
            "same.elf",
            "--arg",
            "--store",
        ])
        .unwrap() else {
            panic!("expected multi-image build");
        };
        assert_eq!(args.image, "pair");
        assert_eq!(args.store, Some(PathBuf::from("./store")));
        assert_eq!(
            args.images,
            vec![
                ImageInput {
                    name: "first".into(),
                    elf: "same.elf".into(),
                    args: vec!["--image".into(), "one".into()]
                },
                ImageInput {
                    name: "second".into(),
                    elf: "same.elf".into(),
                    args: vec!["--store".into()]
                },
            ]
        );
    }

    #[test]
    fn multi_build_accepts_four_images_and_store_between_groups() {
        let Command::Image(ImageCommand::BuildMulti(args)) = parse([
            "image",
            "build-multi",
            "tag",
            "--image",
            "one",
            "--arg",
            "--store",
            "--image",
            "--image",
            "two",
            "a",
            "--image",
            "three",
            "a",
            "--image",
            "four",
            "a",
        ])
        .unwrap() else {
            panic!("expected multi-image build");
        };
        assert_eq!(args.images.len(), 4);
        assert_eq!(args.images[0].elf, PathBuf::from("--arg"));
        assert_eq!(args.store, Some(PathBuf::from("--image")));
        assert_eq!(
            args.images
                .iter()
                .map(|image| image.name.as_str())
                .collect::<Vec<_>>(),
            vec!["one", "two", "three", "four"]
        );
    }

    #[test]
    fn multi_build_rejects_incomplete_or_ambiguous_groups() {
        assert_eq!(
            parse(["image", "build-multi"]),
            Err(CliError::MissingBuildMultiImage)
        );
        assert_eq!(
            parse(["image", "build-multi", "tag"]),
            Err(CliError::InvalidImageCount(0))
        );
        assert_eq!(
            parse(["image", "build-multi", "tag", "--image"]),
            Err(CliError::MissingValue("--image"))
        );
        assert_eq!(
            parse(["image", "build-multi", "tag", "--image", "one"]),
            Err(CliError::MissingValue("--image ELF"))
        );
        assert_eq!(
            parse(["image", "build-multi", "tag", "--arg", "x"]),
            Err(CliError::ArgBeforeImage)
        );
        assert_eq!(
            parse([
                "image",
                "build-multi",
                "tag",
                "--image",
                "one",
                "a",
                "--image=one",
                "b"
            ]),
            Err(CliError::DuplicateImageName("one".into()))
        );
        assert_eq!(
            parse([
                "image",
                "build-multi",
                "tag",
                "--store=a",
                "--image",
                "one",
                "a",
                "--store",
                "b"
            ]),
            Err(CliError::DuplicateOption("--store"))
        );
        assert_eq!(
            parse([
                "image",
                "build-multi",
                "tag",
                "--image",
                "one",
                "a",
                "--arg"
            ]),
            Err(CliError::MissingValue("--arg"))
        );
        assert_eq!(
            parse([
                "image",
                "build-multi",
                "tag",
                "--image",
                "one",
                "a",
                "extra"
            ]),
            Err(CliError::UnexpectedArgument("extra".into()))
        );
        let mut tokens = vec!["image", "build-multi", "tag"];
        for name in ["one", "two", "three", "four", "five"] {
            tokens.extend(["--image", name, "same.elf"]);
        }
        assert_eq!(parse(tokens), Err(CliError::InvalidImageCount(5)));
    }

    #[test]
    fn multi_build_resolves_store_precedence() {
        let args = ImageBuildMultiArgs {
            image: "tag".into(),
            images: vec![ImageInput {
                name: "one".into(),
                elf: "a".into(),
                args: vec![],
            }],
            store: None,
        };
        assert_eq!(
            resolve_build_multi(&args, &home_env()).unwrap().store,
            PathBuf::from("/home/test/.minicontainer")
        );
        let env = FakeEnv {
            store: Some("override".into()),
            kernel: None,
            home: None,
        };
        assert_eq!(
            resolve_build_multi(&args, &env).unwrap().store,
            PathBuf::from("override")
        );
        let explicit = ImageBuildMultiArgs {
            store: Some("explicit".into()),
            ..args.clone()
        };
        assert_eq!(
            resolve_build_multi(&explicit, &env).unwrap().store,
            PathBuf::from("explicit")
        );
        assert_eq!(
            resolve_build_multi(
                &args,
                &FakeEnv {
                    store: None,
                    kernel: None,
                    home: None
                }
            ),
            Err(CliError::MissingHome)
        );
    }

    #[cfg(unix)]
    #[test]
    fn multi_build_preserves_non_utf8_paths_and_rejects_non_utf8_text() {
        use std::os::unix::ffi::OsStringExt;
        let raw = OsString::from_vec(vec![b'p', 0xff]);
        let Command::Image(ImageCommand::BuildMulti(args)) = parse_os([
            "image".into(),
            "build-multi".into(),
            "tag".into(),
            "--image".into(),
            "one".into(),
            raw.clone(),
            "--store".into(),
            raw.clone(),
        ])
        .unwrap() else {
            panic!("expected multi-image build");
        };
        assert_eq!(args.images[0].elf, PathBuf::from(raw.clone()));
        assert_eq!(args.store, Some(PathBuf::from(raw.clone())));
        for tail in [
            vec!["--image".into(), raw.clone(), "a".into()],
            vec![
                "--image".into(),
                "one".into(),
                "a".into(),
                "--arg".into(),
                raw.clone(),
            ],
        ] {
            let mut tokens = vec!["image".into(), "build-multi".into(), "tag".into()];
            tokens.extend(tail);
            assert_eq!(
                parse_os(tokens),
                Err(CliError::NonUtf8Argument(raw.clone()))
            );
        }
    }

    struct FakeEnv {
        store: Option<OsString>,
        kernel: Option<OsString>,
        home: Option<OsString>,
    }

    impl Environ for FakeEnv {
        fn store_override(&self) -> Option<OsString> {
            self.store.clone()
        }

        fn kernel_override(&self) -> Option<OsString> {
            self.kernel.clone()
        }

        fn home(&self) -> Option<OsString> {
            self.home.clone()
        }
    }

    // Catches `RealEnv` reading the wrong variables: the store, kernel and
    // home come from `MINICTR_STORE`, `MINICTR_KERNEL` and `HOME`, as the
    // README documents. Only a child run of this test binary sets them, so
    // no other test sees the change.
    #[test]
    fn real_env_reads_the_documented_variables() {
        const CHILD: &str = "MINICTR_TEST_REAL_ENV_CHILD";
        if std::env::var_os(CHILD).is_some() {
            assert_eq!(RealEnv.store_override(), Some("/probe/store".into()));
            assert_eq!(RealEnv.kernel_override(), Some("/probe/kernel".into()));
            assert_eq!(RealEnv.home(), Some("/probe/home".into()));
            return;
        }
        // test名は`module_path!`から先頭のcrate名を除いたpathで始まる。
        let module = module_path!().split_once("::").unwrap().1;
        let name = format!("{module}::real_env_reads_the_documented_variables");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name])
            .env(CHILD, "1")
            .env("MINICTR_STORE", "/probe/store")
            .env("MINICTR_KERNEL", "/probe/kernel")
            .env("HOME", "/probe/home")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        // filterが外れると0件のまま成功するため、1件を走らせたことも見る。
        assert!(
            output.status.success() && stdout.contains("running 1 test"),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn home_env() -> FakeEnv {
        FakeEnv {
            store: None,
            kernel: None,
            home: Some(OsString::from("/home/test")),
        }
    }

    // Catches drifting from the M1 acceptance syntax: only `run IMAGE`
    // with documented options and a 5 second default timeout.
    #[test]
    fn parses_run_with_defaults() {
        assert_eq!(
            parse(["run", "hello"]),
            Ok(Command::Run(RunArgs {
                image: "hello".into(),
                store: None,
                kernel: None,
                timeout: Duration::from_secs(5),
                memory_mib: 128,
                cpus: 1,
                detach: false,
            }))
        );
    }

    // Catches accepting a full option set with reordered options.
    #[test]
    fn parses_run_with_every_option() {
        assert_eq!(
            parse([
                "run",
                "--timeout-ms",
                "250",
                "--store",
                "/data/store",
                "--kernel",
                "/data/kernel",
                "hello",
            ]),
            Ok(Command::Run(RunArgs {
                image: "hello".into(),
                store: Some(PathBuf::from("/data/store")),
                kernel: Some(PathBuf::from("/data/kernel")),
                timeout: Duration::from_millis(250),
                memory_mib: 128,
                cpus: 1,
                detach: false,
            }))
        );
    }

    // Catches accepting `--opt=value` on one path and rejecting it on another.
    #[test]
    fn parses_equals_form_options() {
        assert_eq!(
            parse(["run", "--store=/data/store", "--timeout-ms=750", "hello"]),
            Ok(Command::Run(RunArgs {
                image: "hello".into(),
                store: Some(PathBuf::from("/data/store")),
                kernel: None,
                timeout: Duration::from_millis(750),
                memory_mib: 128,
                cpus: 1,
                detach: false,
            }))
        );
    }

    // Catches running without an image, with an unknown command or option,
    // or with a second positional argument.
    #[test]
    fn rejects_missing_image_unknown_command_option_and_extra_positional() {
        assert_eq!(parse(["run"]), Err(CliError::MissingImage));
        assert_eq!(parse([] as [&str; 0]), Err(CliError::MissingCommand));
        assert_eq!(
            parse(["unavailable"]),
            Err(CliError::UnknownCommand("unavailable".to_owned()))
        );
        assert_eq!(
            parse(["run", "--volume", "data", "hello"]),
            Err(CliError::UnknownOption("--volume".to_owned()))
        );
        assert_eq!(
            parse(["run", "hello", "extra"]),
            Err(CliError::UnexpectedArgument("extra".to_owned()))
        );
    }

    // Catches misrouting the bare help and version commands to run or
    // to an error.
    #[test]
    fn parses_help_and_version_commands() {
        assert_eq!(parse(["help"]), Ok(Command::Help));
        assert_eq!(parse(["--help"]), Ok(Command::Help));
        assert_eq!(parse(["--version"]), Ok(Command::Version));
    }

    // Catches silently accepting trailing tokens after a bare command,
    // which would hide a mistyped invocation.
    #[test]
    fn rejects_trailing_arguments_after_help_and_version() {
        assert_eq!(
            parse(["help", "extra"]),
            Err(CliError::UnexpectedArgument("extra".to_owned()))
        );
        assert_eq!(
            parse(["--help", "extra"]),
            Err(CliError::UnexpectedArgument("extra".to_owned()))
        );
        assert_eq!(
            parse(["--version", "extra"]),
            Err(CliError::UnexpectedArgument("extra".to_owned()))
        );
    }

    // Catches silently preferring one of two repeated options.
    #[test]
    fn rejects_duplicate_options() {
        assert_eq!(
            parse(["run", "--store", "/a", "--store", "/b", "hello"]),
            Err(CliError::DuplicateOption("--store"))
        );
        assert_eq!(
            parse(["run", "--kernel", "/a", "--kernel", "/b", "hello"]),
            Err(CliError::DuplicateOption("--kernel"))
        );
    }

    // Catches silently preferring the last of two timeouts, which can
    // replace a short timeout with a much longer one.
    #[test]
    fn rejects_duplicate_timeout_options_in_every_spelling() {
        assert_eq!(
            parse(["run", "--timeout-ms", "1", "--timeout-ms", "200", "hello"]),
            Err(CliError::DuplicateOption("--timeout-ms"))
        );
        assert_eq!(
            parse(["run", "--timeout-ms=1", "--timeout-ms=200", "hello"]),
            Err(CliError::DuplicateOption("--timeout-ms"))
        );
        assert_eq!(
            parse(["run", "--timeout-ms", "1", "--timeout-ms=200", "hello"]),
            Err(CliError::DuplicateOption("--timeout-ms"))
        );
        assert_eq!(
            parse(["run", "--timeout-ms=1", "--timeout-ms", "200", "hello"]),
            Err(CliError::DuplicateOption("--timeout-ms"))
        );
    }

    // Catches expanding equals syntax inside a consumed path value: a
    // kernel path beginning with `--` and containing `=` is opaque.
    #[test]
    fn keeps_equals_in_a_consumed_path_value_opaque() {
        assert_eq!(
            parse(["run", "--kernel", "--foo=bar", "hello"]),
            Ok(Command::Run(RunArgs {
                image: "hello".into(),
                store: None,
                kernel: Some(PathBuf::from("--foo=bar")),
                timeout: Duration::from_secs(5),
                memory_mib: 128,
                cpus: 1,
                detach: false,
            }))
        );
        assert_eq!(
            parse(["run", "--store", "--foo=bar", "hello"]),
            Ok(Command::Run(RunArgs {
                image: "hello".into(),
                store: Some(PathBuf::from("--foo=bar")),
                kernel: None,
                timeout: Duration::from_secs(5),
                memory_mib: 128,
                cpus: 1,
                detach: false,
            }))
        );
        assert_eq!(
            parse(["run", "--kernel", "--foo=bar"]),
            Err(CliError::MissingImage)
        );
    }

    // Catches waiting forever on a zero timeout or misreading a
    // non-numeric timeout as a valid deadline.
    #[test]
    fn rejects_zero_and_non_numeric_timeouts() {
        assert_eq!(
            parse(["run", "--timeout-ms", "0", "hello"]),
            Err(CliError::ZeroTimeout)
        );
        assert_eq!(
            parse(["run", "--timeout-ms", "fast", "hello"]),
            Err(CliError::InvalidTimeout("fast".to_owned()))
        );
        assert_eq!(
            parse(["run", "--timeout-ms"]),
            Err(CliError::MissingValue("--timeout-ms"))
        );
    }

    // Catches drifting the documented resource defaults: omitting both
    // options keeps 128 MiB and 1 vCPU.
    #[test]
    fn run_resource_defaults_keep_128mib_and_one_cpu() {
        assert_eq!(
            parse(["run", "hello"]),
            Ok(Command::Run(RunArgs {
                image: "hello".into(),
                store: None,
                kernel: None,
                timeout: Duration::from_secs(5),
                memory_mib: 128,
                cpus: 1,
                detach: false,
            }))
        );
    }

    // Catches misreading configured resource values or their spellings.
    #[test]
    fn parses_run_memory_and_cpus_in_every_spelling() {
        for arguments in [
            vec!["run", "--memory", "256", "--cpus", "2", "hello"],
            vec!["run", "--memory=256", "--cpus=2", "hello"],
            vec!["run", "hello", "--cpus", "2", "--memory", "256"],
        ] {
            assert_eq!(
                parse(arguments),
                Ok(Command::Run(RunArgs {
                    image: "hello".into(),
                    store: None,
                    kernel: None,
                    timeout: Duration::from_secs(5),
                    memory_mib: 256,
                    cpus: 2,
                    detach: false,
                }))
            );
        }
    }

    // Catches accepting a memory size below the reserved-window floor or
    // above the public cap, while the exact boundaries stay valid.
    #[test]
    fn rejects_memory_outside_128_to_8192_mib() {
        assert!(matches!(
            parse(["run", "--memory", "128", "hello"]),
            Ok(Command::Run(_))
        ));
        assert!(matches!(
            parse(["run", "--memory", "8192", "hello"]),
            Ok(Command::Run(_))
        ));
        assert_eq!(
            parse(["run", "--memory", "127", "hello"]),
            Err(CliError::MemoryOutOfRange(127))
        );
        assert_eq!(
            parse(["run", "--memory", "8193", "hello"]),
            Err(CliError::MemoryOutOfRange(8193))
        );
        assert_eq!(
            parse(["run", "--memory", "0", "hello"]),
            Err(CliError::MemoryOutOfRange(0))
        );
    }

    // Catches accepting a vCPU count outside 1-8 while the exact boundaries
    // stay valid.
    #[test]
    fn rejects_cpus_outside_1_to_8() {
        assert!(matches!(
            parse(["run", "--cpus", "1", "hello"]),
            Ok(Command::Run(_))
        ));
        assert!(matches!(
            parse(["run", "--cpus", "8", "hello"]),
            Ok(Command::Run(_))
        ));
        assert_eq!(
            parse(["run", "--cpus", "0", "hello"]),
            Err(CliError::CpusOutOfRange(0))
        );
        assert_eq!(
            parse(["run", "--cpus", "9", "hello"]),
            Err(CliError::CpusOutOfRange(9))
        );
    }

    // Catches misreading a non-numeric, suffixed, or overflowing resource
    // value as valid: only bare integers reach the range check.
    #[test]
    fn rejects_non_numeric_and_overflowing_resource_values() {
        assert_eq!(
            parse(["run", "--memory", "fast", "hello"]),
            Err(CliError::InvalidMemory("fast".to_owned()))
        );
        assert_eq!(
            parse(["run", "--memory", "256M", "hello"]),
            Err(CliError::InvalidMemory("256M".to_owned()))
        );
        assert_eq!(
            parse(["run", "--memory", "99999999999999999999999", "hello"]),
            Err(CliError::InvalidMemory(
                "99999999999999999999999".to_owned()
            ))
        );
        assert_eq!(
            parse(["run", "--cpus", "many", "hello"]),
            Err(CliError::InvalidCpus("many".to_owned()))
        );
        assert_eq!(
            parse(["run", "--cpus", "99999999999999999999999", "hello"]),
            Err(CliError::InvalidCpus("99999999999999999999999".to_owned()))
        );
    }

    // Catches silently preferring the last of two resource options, which can
    // replace a small limit with a much larger one.
    #[test]
    fn rejects_duplicate_resource_options_in_every_spelling() {
        for arguments in [
            vec!["run", "--memory", "128", "--memory", "256", "hello"],
            vec!["run", "--memory=128", "--memory=256", "hello"],
            vec!["run", "--memory", "128", "--memory=256", "hello"],
            vec!["run", "--memory=128", "--memory", "256", "hello"],
        ] {
            assert_eq!(parse(arguments), Err(CliError::DuplicateOption("--memory")));
        }
        for arguments in [
            vec!["run", "--cpus", "1", "--cpus", "2", "hello"],
            vec!["run", "--cpus=1", "--cpus=2", "hello"],
            vec!["run", "--cpus", "1", "--cpus=2", "hello"],
            vec!["run", "--cpus=1", "--cpus", "2", "hello"],
        ] {
            assert_eq!(parse(arguments), Err(CliError::DuplicateOption("--cpus")));
        }
    }

    // Catches dropping a value-taking option at the end of argv.
    #[test]
    fn rejects_a_missing_option_value() {
        assert_eq!(
            parse(["run", "hello", "--store"]),
            Err(CliError::MissingValue("--store"))
        );
    }

    // Catches interpreting undecodable OS bytes as a command or image name.
    #[cfg(unix)]
    #[test]
    fn rejects_non_utf8_command_option_and_image() {
        use std::os::unix::ffi::OsStringExt;

        let invalid = OsString::from_vec(vec![0xff]);
        assert_eq!(
            parse_os([invalid.clone()]),
            Err(CliError::NonUtf8Argument(invalid.clone()))
        );
        assert_eq!(
            parse_os([OsString::from("run"), invalid.clone()]),
            Err(CliError::NonUtf8Argument(invalid))
        );
    }

    // Catches interpreting undecodable trailing bytes after a bare
    // command as an accepted invocation.
    #[cfg(unix)]
    #[test]
    fn rejects_non_utf8_trailing_arguments_after_bare_commands() {
        use std::os::unix::ffi::OsStringExt;

        for command in ["help", "--help", "--version"] {
            let invalid = OsString::from_vec(vec![0xff]);
            assert_eq!(
                parse_os([OsString::from(command), invalid.clone()]),
                Err(CliError::NonUtf8Argument(invalid)),
                "{command} must reject undecodable trailing bytes"
            );
        }
    }

    // Catches keeping non-UTF-8 store paths from reaching QEMU.
    #[cfg(unix)]
    #[test]
    fn keeps_non_utf8_store_paths_as_paths() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};

        let raw = OsString::from_vec(vec![0x2f, 0x74, 0x6d, 0x70, 0xff]);
        let parsed = parse_os([OsString::from("run"), raw.clone(), OsString::from("hello")]);
        // A non-UTF-8 positional is an image name, not a path, so it is rejected.
        assert_eq!(parsed, Err(CliError::NonUtf8Argument(raw.clone())));

        let parsed = parse_os([
            OsString::from("run"),
            OsString::from("--store"),
            raw.clone(),
            OsString::from("hello"),
        ])
        .unwrap();
        let Command::Run(args) = parsed else {
            panic!("expected a Run command");
        };
        assert_eq!(args.store.unwrap().as_os_str().as_bytes(), raw.as_bytes());
    }

    // Catches resolving defaults from the wrong environment variable or
    // falling back to the current directory instead of HOME.
    #[test]
    fn resolves_defaults_from_the_documented_environment() {
        let args = RunArgs {
            image: "hello".into(),
            store: None,
            kernel: None,
            timeout: Duration::from_secs(5),
            memory_mib: 128,
            cpus: 1,
            detach: false,
        };
        let resolved = resolve(&args, &home_env()).unwrap();
        assert_eq!(resolved.store, PathBuf::from("/home/test/.minicontainer"));
        assert_eq!(
            resolved.kernel,
            PathBuf::from("/home/test/.minicontainer/minios-kernel")
        );

        let env = FakeEnv {
            store: Some(OsString::from("/env/store")),
            kernel: Some(OsString::from("/env/kernel")),
            home: Some(OsString::from("/home/test")),
        };
        let resolved = resolve(&args, &env).unwrap();
        assert_eq!(resolved.store, PathBuf::from("/env/store"));
        assert_eq!(resolved.kernel, PathBuf::from("/env/kernel"));
    }

    // Catches inventing a current-directory fallback when HOME is absent.
    #[test]
    fn rejects_default_resolution_without_home() {
        let args = RunArgs {
            image: "hello".into(),
            store: None,
            kernel: None,
            timeout: Duration::from_secs(5),
            memory_mib: 128,
            cpus: 1,
            detach: false,
        };
        let env = FakeEnv {
            store: None,
            kernel: None,
            home: None,
        };
        assert_eq!(resolve(&args, &env), Err(CliError::MissingHome));
    }

    // Catches losing an explicit CLI path to an environment override.
    #[test]
    fn explicit_paths_win_over_the_environment() {
        let args = RunArgs {
            image: "hello".into(),
            store: Some(PathBuf::from("/cli/store")),
            kernel: Some(PathBuf::from("/cli/kernel")),
            timeout: Duration::from_secs(5),
            memory_mib: 128,
            cpus: 1,
            detach: false,
        };
        let env = FakeEnv {
            store: Some(OsString::from("/env/store")),
            kernel: Some(OsString::from("/env/kernel")),
            home: Some(OsString::from("/home/test")),
        };
        let resolved = resolve(&args, &env).unwrap();
        assert_eq!(resolved.store, PathBuf::from("/cli/store"));
        assert_eq!(resolved.kernel, PathBuf::from("/cli/kernel"));
    }

    // Catches drifting usage text between the parser and the binary.
    #[test]
    fn help_names_the_public_run_syntax() {
        assert_eq!(
            help(),
            "usage: minictr run [--detach] [--store PATH] [--kernel PATH] [--timeout-ms N] [--memory MIB] [--cpus N] IMAGE\nusage: minictr start [--store PATH] [--kernel PATH] [--timeout-ms N] [--memory MIB] [--cpus N] IMAGE\nusage: minictr status [--store PATH] [--wait] [--timeout-ms N] ID\nusage: minictr logs [--store PATH] [--follow] [--tail N] r-<pid>-<token>-<seq>\nusage: minictr record list [--store PATH]\nusage: minictr record remove [--store PATH] r-<pid>-<token>-<seq>\nusage: minictr record prune [--store PATH] [--dry-run] [--force]\nusage: minictr ps [--store PATH]\nusage: minictr stop [--store PATH] [--timeout-ms N] ID\nusage: minictr doctor [--store PATH] [--kernel PATH]\nusage: minictr image build [--store PATH] [--arg VALUE]... IMAGE ELF\nusage: minictr image build-multi TAG --image NAME ELF [--arg VALUE]... [--image NAME ELF [--arg VALUE]...]... [--store PATH]\nusage: minictr image import [--store PATH] IMAGE FILE\nusage: minictr image export [--store PATH] IMAGE --output PATH\nusage: minictr image list [--store PATH]\nusage: minictr image inspect [--store PATH] IMAGE\nusage: minictr image tag [--store PATH] SOURCE TARGET\nusage: minictr image remove [--store PATH] IMAGE\nusage: minictr image prune [--store PATH] [--dry-run] [--force]\nusage: minictr image export-oci [--store PATH] IMAGE --output DIR\nusage: minictr image import-oci [--store PATH] IMAGE DIR\nusage: minictr image pull-oci [--store PATH] IMAGE REFERENCE"
        );
    }

    // Catches drift between the public commands in `help()` and the commands
    // named in the tracked Markdown documentation.
    #[test]
    fn documented_commands_match_the_public_help_surface() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let expected = public_command_paths();
        let documented = documented_command_paths(&root);
        for path in &expected {
            assert!(
                documented.contains(path),
                "command `{path}` is not documented"
            );
        }
        for path in &documented {
            assert!(
                expected.contains(path),
                "docs name unknown command `{path}`"
            );
        }
    }

    // Catches a usage block in the README or chapter 9 drifting from
    // `help()`: both copy the whole usage text for readers to compare with
    // the binary, so a new flag or command must reach both copies.
    #[test]
    fn documented_usage_blocks_match_help() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        for relative in ["README.md", "docs/guide/09-minictr-run.md"] {
            let contents = std::fs::read_to_string(root.join(relative)).unwrap();
            let blocks = usage_blocks(&contents);
            assert_eq!(blocks.len(), 1, "{relative} should hold one usage block");
            assert_eq!(
                blocks[0],
                help(),
                "the usage block in {relative} differs from help()"
            );
        }
    }

    /// 先頭行が`usage: minictr `で始まる` ```text `blockの本文を集める。
    fn usage_blocks(contents: &str) -> Vec<String> {
        let mut blocks = Vec::new();
        let mut current: Option<Vec<&str>> = None;
        for line in contents.lines() {
            match current.as_mut() {
                None => {
                    if line.trim_end() == "```text" {
                        current = Some(Vec::new());
                    }
                }
                Some(lines) if line.trim_end() == "```" => {
                    if lines
                        .first()
                        .is_some_and(|first| first.starts_with("usage: minictr "))
                    {
                        blocks.push(lines.join("\n"));
                    }
                    current = None;
                }
                Some(lines) => lines.push(line),
            }
        }
        blocks
    }

    /// `help()`のusage行から公開commandのpathを抽出する。`help`と
    /// `--version`はusage行に出ないので明示的に加える。
    fn public_command_paths() -> std::collections::BTreeSet<String> {
        let mut paths = std::collections::BTreeSet::from(["help".to_owned(), "version".to_owned()]);
        for line in help().lines() {
            let Some(usage) = line.strip_prefix("usage: minictr ") else {
                continue;
            };
            let verbs: Vec<&str> = usage
                .split_whitespace()
                .take_while(|token| is_verb_token(token))
                .collect();
            assert!(!verbs.is_empty(), "usage line has no verb: {line}");
            paths.insert(verbs.join(" "));
        }
        paths
    }

    /// tracked Markdown中の`minictr`呼び出しからcommandのpathを抽出する。
    /// flagと`--`を読み飛ばした後の最初の裸tokenが既知のtop verbならcommand
    /// 記述とみなす。`minictr not found`のような診断文はtop verbが一致
    /// しないのでproseとして捨てる。
    fn documented_command_paths(root: &std::path::Path) -> std::collections::BTreeSet<String> {
        const TOP_VERBS: [&str; 10] = [
            "run", "start", "status", "logs", "record", "doctor", "ps", "stop", "image", "help",
        ];
        let mut paths = std::collections::BTreeSet::new();
        for file in markdown_files(root) {
            let Ok(contents) = std::fs::read_to_string(&file) else {
                continue;
            };
            for line in contents.lines() {
                for (offset, _) in line.match_indices("minictr") {
                    let tokens: Vec<&str> = line[offset + "minictr".len()..]
                        .split_whitespace()
                        .collect();
                    let mut index = 0;
                    while index < tokens.len() && tokens[index].starts_with('-') {
                        match tokens[index] {
                            "--help" => {
                                paths.insert("help".to_owned());
                            }
                            "--version" => {
                                paths.insert("version".to_owned());
                            }
                            _ => {}
                        }
                        index += 1;
                    }
                    if index >= tokens.len() {
                        continue;
                    }
                    let first = verb_prefix(tokens[index]);
                    if first.is_empty() {
                        continue;
                    }
                    if first == "image" || first == "record" {
                        let subverb = tokens
                            .get(index + 1)
                            .map(|token| verb_prefix(token))
                            .filter(|token| !token.is_empty())
                            .unwrap_or(first);
                        paths.insert(format!("{first} {subverb}"));
                    } else if TOP_VERBS.contains(&first) {
                        paths.insert(first.to_owned());
                    }
                }
            }
        }
        paths
    }

    /// tokenの先頭にあるverb部分。backtickや句読点が末尾に付いたtokenを
    /// そのままverbへ写す。
    fn verb_prefix(token: &str) -> &str {
        let end = token
            .find(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'))
            .unwrap_or(token.len());
        &token[..end]
    }

    /// command位置に来る小文字verbか。`[--flag]`や`IMAGE`のような
    /// positional placeholderはverbではない。
    fn is_verb_token(token: &str) -> bool {
        !token.is_empty()
            && token
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    }

    /// repo root配下のtracked Markdown file。hidden dirとbuild产物は除く。
    fn markdown_files(dir: &std::path::Path) -> Vec<PathBuf> {
        const SKIP_DIRS: [&str; 4] = [".git", ".worktrees", "target", "node_modules"];
        let mut files = Vec::new();
        let mut pending = vec![dir.to_path_buf()];
        while let Some(dir) = pending.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if path.is_dir() {
                    if !name.starts_with('.') && !SKIP_DIRS.contains(&name.as_ref()) {
                        pending.push(path);
                    }
                } else if name.ends_with(".md") {
                    files.push(path);
                }
            }
        }
        files.sort();
        files
    }

    // Catches rejecting a bare `doctor`: both paths resolve later from
    // options, environment, or HOME.
    #[test]
    fn parses_doctor_with_defaults() {
        assert_eq!(
            parse(["doctor"]),
            Ok(Command::Doctor(DoctorArgs {
                store: None,
                kernel: None,
            }))
        );
    }

    // Catches rejecting a valid doctor option order or `--opt=value` form.
    #[test]
    fn parses_doctor_options_in_any_order() {
        let expected = Command::Doctor(DoctorArgs {
            store: Some(PathBuf::from("/cli/store")),
            kernel: Some(PathBuf::from("/cli/kernel")),
        });

        assert_eq!(
            parse(["doctor", "--store", "/cli/store", "--kernel", "/cli/kernel"]),
            Ok(expected.clone())
        );
        assert_eq!(
            parse(["doctor", "--kernel=/cli/kernel", "--store=/cli/store"]),
            Ok(expected)
        );
    }

    // Catches accepting malformed doctor options or positionals.
    #[test]
    fn rejects_invalid_doctor_arguments() {
        assert_eq!(
            parse(["doctor", "--store", "/a", "--store", "/b"]),
            Err(CliError::DuplicateOption("--store"))
        );
        assert_eq!(
            parse(["doctor", "--kernel", "/a", "--kernel", "/b"]),
            Err(CliError::DuplicateOption("--kernel"))
        );
        assert_eq!(
            parse(["doctor", "--store"]),
            Err(CliError::MissingValue("--store"))
        );
        assert_eq!(
            parse(["doctor", "--kernel"]),
            Err(CliError::MissingValue("--kernel"))
        );
        assert_eq!(
            parse(["doctor", "--timeout-ms", "5"]),
            Err(CliError::UnknownOption("--timeout-ms".to_owned()))
        );
        assert_eq!(
            parse(["doctor", "hello"]),
            Err(CliError::UnexpectedArgument("hello".to_owned()))
        );
    }

    // Catches decoding doctor path values: option values stay opaque OS
    // paths while option names must remain UTF-8.
    #[test]
    fn keeps_non_utf8_doctor_paths_as_paths() {
        use std::os::unix::ffi::OsStringExt;

        let raw = OsString::from_vec(vec![0x2f, 0x74, 0x6d, 0x70, 0xff]);
        assert_eq!(
            parse_os([
                OsString::from("doctor"),
                OsString::from("--store"),
                raw.clone(),
                OsString::from("--kernel"),
                raw.clone(),
            ]),
            Ok(Command::Doctor(DoctorArgs {
                store: Some(PathBuf::from(raw.clone())),
                kernel: Some(PathBuf::from(raw)),
            }))
        );
    }

    // Catches resolving doctor paths out of order: explicit options win
    // over the environment, which wins over the HOME defaults.
    #[test]
    fn resolves_doctor_paths_like_run() {
        let explicit = DoctorArgs {
            store: Some(PathBuf::from("/cli/store")),
            kernel: Some(PathBuf::from("/cli/kernel")),
        };
        let env = FakeEnv {
            store: Some(OsString::from("/env/store")),
            kernel: Some(OsString::from("/env/kernel")),
            home: Some(OsString::from("/home/test")),
        };
        let resolved = resolve_doctor(&explicit, &env).unwrap();
        assert_eq!(resolved.store, PathBuf::from("/cli/store"));
        assert_eq!(resolved.kernel, PathBuf::from("/cli/kernel"));

        let implied = DoctorArgs {
            store: None,
            kernel: None,
        };
        let resolved = resolve_doctor(&implied, &env).unwrap();
        assert_eq!(resolved.store, PathBuf::from("/env/store"));
        assert_eq!(resolved.kernel, PathBuf::from("/env/kernel"));

        let home_only = FakeEnv {
            store: None,
            kernel: None,
            home: Some(OsString::from("/home/test")),
        };
        let resolved = resolve_doctor(&implied, &home_only).unwrap();
        assert_eq!(resolved.store, PathBuf::from("/home/test/.minicontainer"));
        assert_eq!(
            resolved.kernel,
            PathBuf::from("/home/test/.minicontainer/minios-kernel")
        );

        let homeless = FakeEnv {
            store: None,
            kernel: None,
            home: None,
        };
        assert_eq!(
            resolve_doctor(&implied, &homeless),
            Err(CliError::MissingHome)
        );
    }

    // Catches drifting from the Task 18 acceptance syntax: `image build`
    // takes an image tag and an ELF path with no options by default.
    #[test]
    fn parses_image_build_with_defaults() {
        assert_eq!(
            parse(["image", "build", "hello", "./hello.elf"]),
            Ok(Command::Image(ImageCommand::Build(ImageBuildArgs {
                image: "hello".into(),
                elf: PathBuf::from("./hello.elf"),
                args: Vec::new(),
                store: None,
            })))
        );
    }

    // Catches rejecting a valid option order: options may precede, split,
    // or follow the IMAGE and ELF positionals.
    #[test]
    fn parses_image_build_options_in_any_order() {
        let expected = Command::Image(ImageCommand::Build(ImageBuildArgs {
            image: "hello".into(),
            elf: PathBuf::from("./hello.elf"),
            args: vec!["fast".to_owned()],
            store: Some(PathBuf::from("/data/store")),
        }));
        assert_eq!(
            parse([
                "image",
                "build",
                "--store",
                "/data/store",
                "--arg",
                "fast",
                "hello",
                "./hello.elf",
            ]),
            Ok(expected.clone())
        );
        assert_eq!(
            parse([
                "image",
                "build",
                "--arg=fast",
                "hello",
                "--store=/data/store",
                "./hello.elf",
            ]),
            Ok(expected.clone())
        );
        assert_eq!(
            parse([
                "image",
                "build",
                "hello",
                "./hello.elf",
                "--store",
                "/data/store",
                "--arg",
                "fast",
            ]),
            Ok(expected)
        );
    }

    // Catches keeping only the last `--arg`: every occurrence appends in order.
    #[test]
    fn accumulates_repeated_arg_options_in_order() {
        assert_eq!(
            parse([
                "image",
                "build",
                "--arg",
                "first",
                "--arg=second",
                "--arg",
                "third",
                "hello",
                "./hello.elf",
            ]),
            Ok(Command::Image(ImageCommand::Build(ImageBuildArgs {
                image: "hello".into(),
                elf: PathBuf::from("./hello.elf"),
                args: vec!["first".to_owned(), "second".to_owned(), "third".to_owned(),],
                store: None,
            })))
        );
    }

    // Catches silently preferring one of two `--store` values for `image build`.
    #[test]
    fn rejects_duplicate_store_for_image_build() {
        assert_eq!(
            parse([
                "image",
                "build",
                "--store",
                "/a",
                "--store",
                "/b",
                "hello",
                "./hello.elf",
            ]),
            Err(CliError::DuplicateOption("--store"))
        );
        assert_eq!(
            parse([
                "image",
                "build",
                "--store=/a",
                "--store=/b",
                "hello",
                "./hello.elf",
            ]),
            Err(CliError::DuplicateOption("--store"))
        );
    }

    // Catches running `image build` without an image tag or an ELF path,
    // or with a second unexpected positional.
    #[test]
    fn rejects_missing_image_elf_and_extra_positional_for_image_build() {
        assert_eq!(parse(["image", "build"]), Err(CliError::MissingBuildImage));
        assert_eq!(
            parse(["image", "build", "hello"]),
            Err(CliError::MissingElf)
        );
        assert_eq!(
            parse(["image", "build", "hello", "./hello.elf", "--arg"]),
            Err(CliError::MissingValue("--arg"))
        );
        assert_eq!(
            parse(["image", "build", "hello", "./a.elf", "./b.elf"]),
            Err(CliError::UnexpectedArgument("./b.elf".to_owned()))
        );
    }

    // Catches reading a lone `-` as an unknown option: as in POSIX utility
    // syntax it is an operand, so `image build` takes it as the ELF path.
    #[test]
    fn takes_a_lone_dash_as_an_operand() {
        assert_eq!(
            parse(["image", "build", "hello", "-"]),
            Ok(Command::Image(ImageCommand::Build(ImageBuildArgs {
                image: "hello".into(),
                elf: PathBuf::from("-"),
                args: Vec::new(),
                store: None,
            })))
        );
    }

    // Catches misrouting a bare `image` or an unknown subcommand to build.
    #[test]
    fn rejects_missing_and_unknown_image_subcommands() {
        assert_eq!(parse(["image"]), Err(CliError::MissingCommand));
        assert_eq!(
            parse(["image", "squash"]),
            Err(CliError::UnknownCommand("squash".to_owned()))
        );
        assert_eq!(
            parse(["image", "build", "--volume", "data", "hello", "./hello.elf"]),
            Err(CliError::UnknownOption("--volume".to_owned()))
        );
    }

    // Catches rejecting undecodable ELF and store paths while accepting an
    // undecodable image tag: only the tag must be UTF-8.
    #[cfg(unix)]
    #[test]
    fn keeps_non_utf8_build_paths_as_paths() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};

        let raw = OsString::from_vec(vec![0x2f, 0x74, 0x6d, 0x70, 0xff]);
        let parsed = parse_os([
            OsString::from("image"),
            OsString::from("build"),
            OsString::from("hello"),
            raw.clone(),
        ])
        .unwrap();
        let Command::Image(ImageCommand::Build(args)) = parsed else {
            panic!("expected an image build command");
        };
        assert_eq!(args.elf.as_os_str().as_bytes(), raw.as_bytes());

        let parsed = parse_os([
            OsString::from("image"),
            OsString::from("build"),
            OsString::from("--store"),
            raw.clone(),
            OsString::from("hello"),
            OsString::from("./hello.elf"),
        ])
        .unwrap();
        let Command::Image(ImageCommand::Build(args)) = parsed else {
            panic!("expected an image build command");
        };
        assert_eq!(args.store.unwrap().as_os_str().as_bytes(), raw.as_bytes());

        assert_eq!(
            parse_os([
                OsString::from("image"),
                OsString::from("build"),
                raw.clone(),
                OsString::from("./hello.elf"),
            ]),
            Err(CliError::NonUtf8Argument(raw.clone()))
        );
        assert_eq!(
            parse_os([
                OsString::from("image"),
                OsString::from("build"),
                OsString::from("hello"),
                OsString::from("./hello.elf"),
                OsString::from("--arg"),
                raw.clone(),
            ]),
            Err(CliError::NonUtf8Argument(raw))
        );
    }

    // Catches resolving the build store from the wrong environment variable
    // or losing an explicit CLI path to an override.
    #[test]
    fn resolves_build_store_from_the_documented_environment() {
        let args = ImageBuildArgs {
            image: "hello".into(),
            elf: PathBuf::from("./hello.elf"),
            args: vec!["fast".to_owned()],
            store: None,
        };
        let resolved = resolve_build(&args, &home_env()).unwrap();
        assert_eq!(
            resolved,
            ResolvedBuild {
                image: "hello".into(),
                elf: PathBuf::from("./hello.elf"),
                args: vec!["fast".to_owned()],
                store: PathBuf::from("/home/test/.minicontainer"),
            }
        );

        let env = FakeEnv {
            store: Some(OsString::from("/env/store")),
            kernel: None,
            home: Some(OsString::from("/home/test")),
        };
        assert_eq!(
            resolve_build(&args, &env).unwrap().store,
            PathBuf::from("/env/store")
        );

        let explicit = ImageBuildArgs {
            store: Some(PathBuf::from("/cli/store")),
            ..args.clone()
        };
        assert_eq!(
            resolve_build(&explicit, &env).unwrap().store,
            PathBuf::from("/cli/store")
        );

        let env = FakeEnv {
            store: None,
            kernel: None,
            home: None,
        };
        assert_eq!(resolve_build(&args, &env), Err(CliError::MissingHome));
    }

    // Catches drifting from the import acceptance syntax: `image import`
    // takes an image tag and a bundle file path with no options by default.
    #[test]
    fn parses_image_import_with_defaults() {
        assert_eq!(
            parse(["image", "import", "hello", "./hello.mcb"]),
            Ok(Command::Image(ImageCommand::Import(ImageImportArgs {
                image: "hello".into(),
                file: PathBuf::from("./hello.mcb"),
                store: None,
            })))
        );
    }

    // Catches rejecting a valid option order: `--store` may precede,
    // split, or follow the IMAGE and FILE positionals.
    #[test]
    fn parses_image_import_options_in_any_order() {
        let expected = Command::Image(ImageCommand::Import(ImageImportArgs {
            image: "hello".into(),
            file: PathBuf::from("./hello.mcb"),
            store: Some(PathBuf::from("/data/store")),
        }));

        assert_eq!(
            parse([
                "image",
                "import",
                "--store",
                "/data/store",
                "hello",
                "./hello.mcb"
            ]),
            Ok(expected.clone())
        );
        assert_eq!(
            parse([
                "image",
                "import",
                "hello",
                "--store=/data/store",
                "./hello.mcb"
            ]),
            Ok(expected)
        );
    }

    // Catches accepting malformed import options or positionals.
    #[test]
    fn rejects_invalid_image_import_arguments() {
        assert_eq!(
            parse(["image", "import"]),
            Err(CliError::MissingImportImage)
        );
        assert_eq!(
            parse(["image", "import", "hello"]),
            Err(CliError::MissingFile)
        );
        assert_eq!(
            parse(["image", "import", "hello", "./a.mcb", "./b.mcb"]),
            Err(CliError::UnexpectedArgument("./b.mcb".to_owned()))
        );
        assert_eq!(
            parse([
                "image", "import", "--store", "/a", "--store", "/b", "hello", "./a.mcb"
            ]),
            Err(CliError::DuplicateOption("--store"))
        );
        assert_eq!(
            parse(["image", "import", "--store"]),
            Err(CliError::MissingValue("--store"))
        );
        assert_eq!(
            parse(["image", "import", "--arg", "x", "hello", "./a.mcb"]),
            Err(CliError::UnknownOption("--arg".to_owned()))
        );
    }

    // Catches decoding the FILE positional: it stays an opaque OS path
    // while the IMAGE tag must remain UTF-8.
    #[test]
    fn keeps_non_utf8_import_paths_as_paths() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};

        let raw = OsString::from_vec(vec![0x2f, 0x74, 0x6d, 0x70, 0xff]);
        let parsed = parse_os([
            OsString::from("image"),
            OsString::from("import"),
            OsString::from("hello"),
            raw.clone(),
        ])
        .unwrap();
        let Command::Image(ImageCommand::Import(args)) = parsed else {
            panic!("expected an image import command");
        };
        assert_eq!(args.file.as_os_str().as_bytes(), raw.as_bytes());

        assert_eq!(
            parse_os([
                OsString::from("image"),
                OsString::from("import"),
                raw.clone(),
                OsString::from("./hello.mcb"),
            ]),
            Err(CliError::NonUtf8Argument(raw))
        );
    }

    // Catches resolving the import store out of order: an explicit CLI
    // path wins over the environment, which wins over HOME.
    #[test]
    fn resolves_import_store_from_the_documented_environment() {
        let args = ImageImportArgs {
            image: "hello".into(),
            file: PathBuf::from("./hello.mcb"),
            store: None,
        };
        let resolved = resolve_import(&args, &home_env()).unwrap();
        assert_eq!(
            resolved,
            ResolvedImport {
                image: "hello".into(),
                file: PathBuf::from("./hello.mcb"),
                store: PathBuf::from("/home/test/.minicontainer"),
            }
        );

        let env = FakeEnv {
            store: Some(OsString::from("/env/store")),
            kernel: None,
            home: Some(OsString::from("/home/test")),
        };
        assert_eq!(
            resolve_import(&args, &env).unwrap().store,
            PathBuf::from("/env/store")
        );

        let explicit = ImageImportArgs {
            store: Some(PathBuf::from("/cli/store")),
            ..args.clone()
        };
        assert_eq!(
            resolve_import(&explicit, &env).unwrap().store,
            PathBuf::from("/cli/store")
        );

        let env = FakeEnv {
            store: None,
            kernel: None,
            home: None,
        };
        assert_eq!(resolve_import(&args, &env), Err(CliError::MissingHome));
    }

    // Catches drifting from the export acceptance syntax: `image export`
    // takes an image tag and a required `--output` path.
    #[test]
    fn parses_image_export_with_required_output() {
        assert_eq!(
            parse(["image", "export", "hello", "--output", "./hello.mcb"]),
            Ok(Command::Image(ImageCommand::Export(ImageExportArgs {
                image: "hello".into(),
                output: PathBuf::from("./hello.mcb"),
                store: None,
            })))
        );
    }

    // Catches rejecting a valid option order: `--store` and `--output`
    // may precede, split, or follow the IMAGE positional.
    #[test]
    fn parses_image_export_options_in_any_order() {
        let expected = Command::Image(ImageCommand::Export(ImageExportArgs {
            image: "hello".into(),
            output: PathBuf::from("./hello.mcb"),
            store: Some(PathBuf::from("/data/store")),
        }));

        assert_eq!(
            parse([
                "image",
                "export",
                "--store",
                "/data/store",
                "--output",
                "./hello.mcb",
                "hello",
            ]),
            Ok(expected.clone())
        );
        assert_eq!(
            parse([
                "image",
                "export",
                "hello",
                "--store=/data/store",
                "--output=./hello.mcb",
            ]),
            Ok(expected)
        );
    }

    // Catches accepting malformed export options or positionals.
    #[test]
    fn rejects_invalid_image_export_arguments() {
        assert_eq!(
            parse(["image", "export"]),
            Err(CliError::MissingExportImage)
        );
        assert_eq!(
            parse(["image", "export", "--output", "./a.mcb"]),
            Err(CliError::MissingExportImage)
        );
        assert_eq!(
            parse(["image", "export", "hello"]),
            Err(CliError::MissingOutput)
        );
        assert_eq!(
            parse(["image", "export", "hello", "extra", "--output", "./a.mcb"]),
            Err(CliError::UnexpectedArgument("extra".to_owned()))
        );
        assert_eq!(
            parse([
                "image", "export", "--output", "./a.mcb", "--output", "./b.mcb", "hello",
            ]),
            Err(CliError::DuplicateOption("--output"))
        );
        assert_eq!(
            parse(["image", "export", "--output"]),
            Err(CliError::MissingValue("--output"))
        );
        assert_eq!(
            parse(["image", "export", "hello", "--arg", "x"]),
            Err(CliError::UnknownOption("--arg".to_owned()))
        );
    }

    // Catches decoding the `--output` value: it stays an opaque OS path
    // while the IMAGE tag must remain UTF-8.
    #[test]
    fn keeps_non_utf8_export_paths_as_paths() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};

        let raw = OsString::from_vec(vec![0x2f, 0x74, 0x6d, 0x70, 0xff]);
        let parsed = parse_os([
            OsString::from("image"),
            OsString::from("export"),
            OsString::from("hello"),
            OsString::from("--output"),
            raw.clone(),
        ])
        .unwrap();
        let Command::Image(ImageCommand::Export(args)) = parsed else {
            panic!("expected an image export command");
        };
        assert_eq!(args.output.as_os_str().as_bytes(), raw.as_bytes());

        assert_eq!(
            parse_os([
                OsString::from("image"),
                OsString::from("export"),
                raw.clone(),
                OsString::from("--output"),
                OsString::from("./hello.mcb"),
            ]),
            Err(CliError::NonUtf8Argument(raw))
        );
    }

    // Catches resolving the export store out of order: an explicit CLI
    // path wins over the environment, which wins over HOME.
    #[test]
    fn resolves_export_store_from_the_documented_environment() {
        let args = ImageExportArgs {
            image: "hello".into(),
            output: PathBuf::from("./hello.mcb"),
            store: None,
        };
        let resolved = resolve_export(&args, &home_env()).unwrap();
        assert_eq!(
            resolved,
            ResolvedExport {
                image: "hello".into(),
                output: PathBuf::from("./hello.mcb"),
                store: PathBuf::from("/home/test/.minicontainer"),
            }
        );

        let env = FakeEnv {
            store: Some(OsString::from("/env/store")),
            kernel: None,
            home: Some(OsString::from("/home/test")),
        };
        assert_eq!(
            resolve_export(&args, &env).unwrap().store,
            PathBuf::from("/env/store")
        );

        let explicit = ImageExportArgs {
            store: Some(PathBuf::from("/cli/store")),
            ..args.clone()
        };
        assert_eq!(
            resolve_export(&explicit, &env).unwrap().store,
            PathBuf::from("/cli/store")
        );

        let env = FakeEnv {
            store: None,
            kernel: None,
            home: None,
        };
        assert_eq!(resolve_export(&args, &env), Err(CliError::MissingHome));
    }

    // Catches drifting from the Task 19 acceptance syntax: `image list`
    // takes no image and an optional store.
    #[test]
    fn parses_image_list_with_defaults() {
        assert_eq!(
            parse(["image", "list"]),
            Ok(Command::Image(ImageCommand::List(ImageListArgs {
                store: None
            })))
        );
        assert_eq!(
            parse(["image", "list", "--store", "/data/store"]),
            Ok(Command::Image(ImageCommand::List(ImageListArgs {
                store: Some(PathBuf::from("/data/store")),
            })))
        );
        assert_eq!(
            parse(["image", "list", "--store=/data/store"]),
            Ok(Command::Image(ImageCommand::List(ImageListArgs {
                store: Some(PathBuf::from("/data/store")),
            })))
        );
    }

    // Catches silently accepting positionals or repeated stores for `image list`.
    #[test]
    fn rejects_image_list_extras() {
        assert_eq!(
            parse(["image", "list", "hello"]),
            Err(CliError::UnexpectedArgument("hello".to_owned()))
        );
        assert_eq!(
            parse(["image", "list", "--store", "/a", "--store", "/b"]),
            Err(CliError::DuplicateOption("--store"))
        );
        assert_eq!(
            parse(["image", "list", "--volume", "data"]),
            Err(CliError::UnknownOption("--volume".to_owned()))
        );
        assert_eq!(
            parse(["image", "list", "--store"]),
            Err(CliError::MissingValue("--store"))
        );
    }

    // Catches drifting from the Task 19 acceptance syntax: `image inspect`
    // takes an image tag with an optional store in any order.
    #[test]
    fn parses_image_inspect_with_defaults() {
        assert_eq!(
            parse(["image", "inspect", "hello"]),
            Ok(Command::Image(ImageCommand::Inspect(ImageInspectArgs {
                image: "hello".into(),
                store: None,
            })))
        );
        assert_eq!(
            parse(["image", "inspect", "--store", "/data/store", "hello"]),
            Ok(Command::Image(ImageCommand::Inspect(ImageInspectArgs {
                image: "hello".into(),
                store: Some(PathBuf::from("/data/store")),
            })))
        );
        assert_eq!(
            parse(["image", "inspect", "hello", "--store=/data/store"]),
            Ok(Command::Image(ImageCommand::Inspect(ImageInspectArgs {
                image: "hello".into(),
                store: Some(PathBuf::from("/data/store")),
            })))
        );
    }

    // Catches running `image inspect` without an image tag or with extras.
    #[test]
    fn rejects_missing_image_and_extras_for_image_inspect() {
        assert_eq!(
            parse(["image", "inspect"]),
            Err(CliError::MissingInspectImage)
        );
        assert_eq!(
            parse(["image", "inspect", "hello", "extra"]),
            Err(CliError::UnexpectedArgument("extra".to_owned()))
        );
        assert_eq!(
            parse([
                "image", "inspect", "--store", "/a", "--store", "/b", "hello"
            ]),
            Err(CliError::DuplicateOption("--store"))
        );
        assert_eq!(
            parse(["image", "inspect", "--volume", "data", "hello"]),
            Err(CliError::UnknownOption("--volume".to_owned()))
        );
        assert_eq!(
            parse(["image", "inspect", "hello", "--store"]),
            Err(CliError::MissingValue("--store"))
        );
    }

    // Catches resolving the list and inspect stores from anything but the
    // documented explicit option, environment, and HOME order.
    #[test]
    fn resolves_list_and_inspect_stores_from_the_documented_environment() {
        let list = ImageListArgs { store: None };
        assert_eq!(
            resolve_list(&list, &home_env()).unwrap(),
            ResolvedList {
                store: PathBuf::from("/home/test/.minicontainer"),
            }
        );
        let inspect = ImageInspectArgs {
            image: "hello".into(),
            store: None,
        };
        assert_eq!(
            resolve_inspect(&inspect, &home_env()).unwrap(),
            ResolvedInspect {
                image: "hello".into(),
                store: PathBuf::from("/home/test/.minicontainer"),
            }
        );

        let env = FakeEnv {
            store: Some(OsString::from("/env/store")),
            kernel: None,
            home: Some(OsString::from("/home/test")),
        };
        assert_eq!(
            resolve_list(&list, &env).unwrap().store,
            PathBuf::from("/env/store")
        );
        assert_eq!(
            resolve_inspect(&inspect, &env).unwrap().store,
            PathBuf::from("/env/store")
        );

        let explicit_list = ImageListArgs {
            store: Some(PathBuf::from("/cli/store")),
        };
        assert_eq!(
            resolve_list(&explicit_list, &env).unwrap().store,
            PathBuf::from("/cli/store")
        );
        let explicit_inspect = ImageInspectArgs {
            image: "hello".into(),
            store: Some(PathBuf::from("/cli/store")),
        };
        assert_eq!(
            resolve_inspect(&explicit_inspect, &env).unwrap(),
            ResolvedInspect {
                image: "hello".into(),
                store: PathBuf::from("/cli/store"),
            }
        );

        let env = FakeEnv {
            store: None,
            kernel: None,
            home: None,
        };
        assert_eq!(resolve_list(&list, &env), Err(CliError::MissingHome));
        assert_eq!(resolve_inspect(&inspect, &env), Err(CliError::MissingHome));
    }

    // Catches drifting from the ps acceptance syntax: `ps` takes only an
    // optional store and no positional argument.
    #[test]
    fn parses_ps_with_defaults() {
        assert_eq!(parse(["ps"]), Ok(Command::Ps(PsArgs { store: None })));
        assert_eq!(
            parse(["ps", "--store", "/data/store"]),
            Ok(Command::Ps(PsArgs {
                store: Some(PathBuf::from("/data/store")),
            }))
        );
        assert_eq!(
            parse(["ps", "--store=/data/store"]),
            Ok(Command::Ps(PsArgs {
                store: Some(PathBuf::from("/data/store")),
            }))
        );
    }

    // Catches accepting malformed ps options or a positional argument.
    #[test]
    fn rejects_invalid_ps_arguments() {
        assert_eq!(
            parse(["ps", "extra"]),
            Err(CliError::UnexpectedArgument("extra".to_owned()))
        );
        assert_eq!(
            parse(["ps", "--volume", "data"]),
            Err(CliError::UnknownOption("--volume".to_owned()))
        );
        assert_eq!(
            parse(["ps", "--store", "/a", "--store", "/b"]),
            Err(CliError::DuplicateOption("--store"))
        );
        assert_eq!(
            parse(["ps", "--store"]),
            Err(CliError::MissingValue("--store"))
        );
    }

    // Catches losing the detach flag in the option soup: it must be set and
    // survive option reordering.
    #[test]
    fn parses_run_detach() {
        for arguments in [
            vec!["run", "--detach", "hello"],
            vec!["run", "hello", "--detach"],
        ] {
            assert_eq!(
                parse(arguments),
                Ok(Command::Run(RunArgs {
                    image: "hello".into(),
                    store: None,
                    kernel: None,
                    timeout: Duration::from_secs(5),
                    memory_mib: 128,
                    cpus: 1,
                    detach: true,
                }))
            );
        }
    }

    // Catches detach silently swallowing a value or being applied twice.
    #[test]
    fn rejects_detach_value_and_duplicates() {
        assert_eq!(
            parse(["run", "--detach=yes", "hello"]),
            Err(CliError::UnexpectedValue("--detach"))
        );
        assert_eq!(
            parse(["run", "--detach", "--detach", "hello"]),
            Err(CliError::DuplicateOption("--detach"))
        );
    }

    // Catches `stop` accepting only the canonical instance id or record id
    // and the documented options, in any position.
    #[test]
    fn parses_stop_with_defaults_and_options() {
        for id in ["i-42", "r-42-7-0"] {
            assert_eq!(
                parse(["stop", id]),
                Ok(Command::Stop(StopArgs {
                    id: id.into(),
                    store: None,
                    timeout: Duration::from_secs(2),
                }))
            );
        }
        assert_eq!(
            parse([
                "stop",
                "--store",
                "/data/store",
                "--timeout-ms",
                "500",
                "i-42"
            ]),
            Ok(Command::Stop(StopArgs {
                id: "i-42".into(),
                store: Some(PathBuf::from("/data/store")),
                timeout: Duration::from_millis(500),
            }))
        );
    }

    // Catches a stop without an id, with a non-canonical id, or with an
    // unexpected argument reaching the runtime: the CLI must reject them
    // before any state file is touched.
    #[test]
    fn rejects_invalid_stop_arguments() {
        assert_eq!(parse(["stop"]), Err(CliError::MissingStopId));
        for id in [
            "x-1",
            "i-",
            "i-abc",
            "i-042",
            "i-99999999999999999",
            "r-01-2-3",
            "r-1-0-3",
            "r-1-2",
            "../snapshot",
        ] {
            assert_eq!(
                parse(["stop", id]),
                Err(CliError::InvalidInstanceId(id.to_owned())),
                "{id:?} must be rejected"
            );
        }
        assert_eq!(
            parse(["stop", "i-1", "i-2"]),
            Err(CliError::UnexpectedArgument("i-2".to_owned()))
        );
        assert_eq!(
            parse(["stop", "--volume", "i-1"]),
            Err(CliError::UnknownOption("--volume".to_owned()))
        );
    }

    // Catches resolving the stop store from anything but the documented
    // explicit option, environment, and HOME order.
    #[test]
    fn resolves_stop_store_from_the_documented_environment() {
        let stop = StopArgs {
            id: "i-42".into(),
            store: None,
            timeout: Duration::from_secs(2),
        };
        assert_eq!(
            resolve_stop(&stop, &home_env()).unwrap(),
            ResolvedStop {
                id: "i-42".into(),
                store: PathBuf::from("/home/test/.minicontainer"),
                timeout: Duration::from_secs(2),
            }
        );

        let env = FakeEnv {
            store: Some(OsString::from("/env/store")),
            kernel: None,
            home: Some(OsString::from("/home/test")),
        };
        assert_eq!(
            resolve_stop(&stop, &env).unwrap().store,
            PathBuf::from("/env/store")
        );
    }

    // Catches resolving the ps store from anything but the documented
    // explicit option, environment, and HOME order.
    #[test]
    fn resolves_ps_store_from_the_documented_environment() {
        let ps = PsArgs { store: None };
        assert_eq!(
            resolve_ps(&ps, &home_env()).unwrap(),
            ResolvedPs {
                store: PathBuf::from("/home/test/.minicontainer"),
            }
        );

        let env = FakeEnv {
            store: Some(OsString::from("/env/store")),
            kernel: None,
            home: Some(OsString::from("/home/test")),
        };
        assert_eq!(
            resolve_ps(&ps, &env).unwrap().store,
            PathBuf::from("/env/store")
        );

        let explicit = PsArgs {
            store: Some(PathBuf::from("/cli/store")),
        };
        assert_eq!(
            resolve_ps(&explicit, &env).unwrap().store,
            PathBuf::from("/cli/store")
        );

        let env = FakeEnv {
            store: None,
            kernel: None,
            home: None,
        };
        assert_eq!(resolve_ps(&ps, &env), Err(CliError::MissingHome));
    }

    // Catches drifting from the remove acceptance syntax: `image remove`
    // takes an image tag and an optional store.
    #[test]
    fn parses_image_remove_with_defaults() {
        assert_eq!(
            parse(["image", "remove", "hello"]),
            Ok(Command::Image(ImageCommand::Remove(ImageRemoveArgs {
                image: "hello".into(),
                store: None,
            })))
        );
        assert_eq!(
            parse(["image", "remove", "--store", "/data/store", "hello"]),
            Ok(Command::Image(ImageCommand::Remove(ImageRemoveArgs {
                image: "hello".into(),
                store: Some(PathBuf::from("/data/store")),
            })))
        );
    }

    // Catches accepting malformed remove options or positionals.
    #[test]
    fn rejects_invalid_image_remove_arguments() {
        assert_eq!(
            parse(["image", "remove"]),
            Err(CliError::MissingRemoveImage)
        );
        assert_eq!(
            parse(["image", "remove", "hello", "extra"]),
            Err(CliError::UnexpectedArgument("extra".to_owned()))
        );
        assert_eq!(
            parse(["image", "remove", "--store", "/a", "--store", "/b", "hello"]),
            Err(CliError::DuplicateOption("--store"))
        );
        assert_eq!(
            parse(["image", "remove", "--store"]),
            Err(CliError::MissingValue("--store"))
        );
        assert_eq!(
            parse(["image", "remove", "hello", "--output", "./a.mcb"]),
            Err(CliError::UnknownOption("--output".to_owned()))
        );
    }

    // Catches decoding the IMAGE tag: it must remain UTF-8 like every
    // other tag positional.
    #[test]
    fn rejects_non_utf8_remove_images() {
        use std::os::unix::ffi::OsStringExt;

        let raw = OsString::from_vec(vec![0x2f, 0x74, 0x6d, 0x70, 0xff]);
        assert_eq!(
            parse_os([
                OsString::from("image"),
                OsString::from("remove"),
                raw.clone()
            ]),
            Err(CliError::NonUtf8Argument(raw))
        );
    }

    // Catches resolving the remove store out of order: an explicit CLI
    // path wins over the environment, which wins over HOME.
    #[test]
    fn resolves_remove_store_from_the_documented_environment() {
        let args = ImageRemoveArgs {
            image: "hello".into(),
            store: None,
        };
        let resolved = resolve_remove(&args, &home_env()).unwrap();
        assert_eq!(
            resolved,
            ResolvedRemove {
                image: "hello".into(),
                store: PathBuf::from("/home/test/.minicontainer"),
            }
        );

        let env = FakeEnv {
            store: Some(OsString::from("/env/store")),
            kernel: None,
            home: Some(OsString::from("/home/test")),
        };
        assert_eq!(
            resolve_remove(&args, &env).unwrap().store,
            PathBuf::from("/env/store")
        );

        let explicit = ImageRemoveArgs {
            image: "hello".into(),
            store: Some(PathBuf::from("/cli/store")),
        };
        assert_eq!(
            resolve_remove(&explicit, &env).unwrap().store,
            PathBuf::from("/cli/store")
        );

        let env = FakeEnv {
            store: None,
            kernel: None,
            home: None,
        };
        assert_eq!(resolve_remove(&args, &env), Err(CliError::MissingHome));
    }

    // Catches swapping SOURCE and TARGET, or rejecting a `--store` placed
    // before, between, or after them.
    #[test]
    fn parses_image_tag_arguments() {
        let expected = Command::Image(ImageCommand::Tag(ImageTagArgs {
            source: "hello".into(),
            target: "copy".into(),
            store: Some(PathBuf::from("/data/store")),
        }));
        assert_eq!(
            parse(["image", "tag", "--store", "/data/store", "hello", "copy"]),
            Ok(expected.clone())
        );
        assert_eq!(
            parse(["image", "tag", "hello", "--store=/data/store", "copy"]),
            Ok(expected.clone())
        );
        assert_eq!(
            parse(["image", "tag", "hello", "copy", "--store", "/data/store"]),
            Ok(expected)
        );
        let digest = format!("sha256:{}", "ab".repeat(32));
        assert_eq!(
            parse(["image", "tag", digest.as_str(), "restored"]),
            Ok(Command::Image(ImageCommand::Tag(ImageTagArgs {
                source: digest.clone(),
                target: "restored".into(),
                store: None,
            })))
        );
    }

    // Catches accepting a missing SOURCE or TARGET, a third positional, or
    // options other than `--store`.
    #[test]
    fn rejects_invalid_image_tag_arguments() {
        assert_eq!(parse(["image", "tag"]), Err(CliError::MissingTagSource));
        assert_eq!(
            parse(["image", "tag", "hello"]),
            Err(CliError::MissingTagTarget)
        );
        assert_eq!(
            parse(["image", "tag", "hello", "copy", "extra"]),
            Err(CliError::UnexpectedArgument("extra".to_owned()))
        );
        assert_eq!(
            parse([
                "image", "tag", "--store", "/a", "--store", "/b", "hello", "copy"
            ]),
            Err(CliError::DuplicateOption("--store"))
        );
        assert_eq!(
            parse(["image", "tag", "hello", "copy", "--store"]),
            Err(CliError::MissingValue("--store"))
        );
        assert_eq!(
            parse(["image", "tag", "hello", "copy", "--force"]),
            Err(CliError::UnknownOption("--force".to_owned()))
        );
        assert_eq!(
            CliError::MissingTagSource.to_string(),
            "missing source image for `minictr image tag`"
        );
        assert_eq!(
            CliError::MissingTagTarget.to_string(),
            "missing target tag for `minictr image tag`"
        );
    }

    // Catches decoding SOURCE or TARGET lossily: both stay UTF-8 like every
    // other tag positional.
    #[test]
    fn rejects_non_utf8_tag_images() {
        use std::os::unix::ffi::OsStringExt;

        let raw = OsString::from_vec(vec![0x63, 0x6f, 0x70, 0x79, 0xff]);
        assert_eq!(
            parse_os([
                OsString::from("image"),
                OsString::from("tag"),
                raw.clone(),
                OsString::from("copy"),
            ]),
            Err(CliError::NonUtf8Argument(raw.clone()))
        );
        assert_eq!(
            parse_os([
                OsString::from("image"),
                OsString::from("tag"),
                OsString::from("hello"),
                raw.clone(),
            ]),
            Err(CliError::NonUtf8Argument(raw))
        );
    }

    // Catches resolving the tag store out of order: an explicit CLI path
    // wins over the environment, which wins over HOME.
    #[test]
    fn resolves_tag_store_from_the_documented_environment() {
        let args = ImageTagArgs {
            source: "hello".into(),
            target: "copy".into(),
            store: None,
        };
        assert_eq!(
            resolve_tag(&args, &home_env()).unwrap(),
            ResolvedTag {
                source: "hello".into(),
                target: "copy".into(),
                store: PathBuf::from("/home/test/.minicontainer"),
            }
        );

        let env = FakeEnv {
            store: Some(OsString::from("/env/store")),
            kernel: None,
            home: Some(OsString::from("/home/test")),
        };
        assert_eq!(
            resolve_tag(&args, &env).unwrap().store,
            PathBuf::from("/env/store")
        );

        let explicit = ImageTagArgs {
            store: Some(PathBuf::from("/cli/store")),
            ..args.clone()
        };
        assert_eq!(
            resolve_tag(&explicit, &env).unwrap().store,
            PathBuf::from("/cli/store")
        );

        let env = FakeEnv {
            store: None,
            kernel: None,
            home: None,
        };
        assert_eq!(resolve_tag(&args, &env), Err(CliError::MissingHome));
    }

    // Catches drifting from the prune acceptance syntax: bare `image
    // prune` is a dry run, and each flag stands alone.
    #[test]
    fn parses_image_prune_modes() {
        assert_eq!(
            parse(["image", "prune"]),
            Ok(Command::Image(ImageCommand::Prune(ImagePruneArgs {
                dry_run: false,
                force: false,
                store: None,
            })))
        );
        assert_eq!(
            parse(["image", "prune", "--dry-run", "--store", "/data/store"]),
            Ok(Command::Image(ImageCommand::Prune(ImagePruneArgs {
                dry_run: true,
                force: false,
                store: Some(PathBuf::from("/data/store")),
            })))
        );
        assert_eq!(
            parse(["image", "prune", "--force"]),
            Ok(Command::Image(ImageCommand::Prune(ImagePruneArgs {
                dry_run: false,
                force: true,
                store: None,
            })))
        );
    }

    // Catches accepting malformed prune options: flags take no value,
    // never repeat, and never combine.
    #[test]
    fn rejects_invalid_image_prune_arguments() {
        assert_eq!(
            parse(["image", "prune", "--dry-run", "--force"]),
            Err(CliError::ConflictingOptions("--dry-run", "--force"))
        );
        assert_eq!(
            parse(["image", "prune", "--force", "--dry-run"]),
            Err(CliError::ConflictingOptions("--dry-run", "--force"))
        );
        assert_eq!(
            parse(["image", "prune", "--force=false"]),
            Err(CliError::UnexpectedValue("--force"))
        );
        assert_eq!(
            parse(["image", "prune", "--dry-run=yes"]),
            Err(CliError::UnexpectedValue("--dry-run"))
        );
        assert_eq!(
            parse(["image", "prune", "--force", "--force"]),
            Err(CliError::DuplicateOption("--force"))
        );
        assert_eq!(
            parse(["image", "prune", "--store", "/a", "--store", "/b"]),
            Err(CliError::DuplicateOption("--store"))
        );
        assert_eq!(
            parse(["image", "prune", "--store"]),
            Err(CliError::MissingValue("--store"))
        );
        assert_eq!(
            parse(["image", "prune", "--output", "./a.mcb"]),
            Err(CliError::UnknownOption("--output".to_owned()))
        );
        assert_eq!(
            parse(["image", "prune", "hello"]),
            Err(CliError::UnexpectedArgument("hello".to_owned()))
        );
    }

    // Catches decoding a prune positional: prune takes none, so even an
    // undecodable token reports its own kind.
    #[test]
    fn rejects_non_utf8_prune_positionals() {
        use std::os::unix::ffi::OsStringExt;

        let raw = OsString::from_vec(vec![0x2f, 0x74, 0x6d, 0x70, 0xff]);
        assert_eq!(
            parse_os([
                OsString::from("image"),
                OsString::from("prune"),
                raw.clone()
            ]),
            Err(CliError::NonUtf8Argument(raw))
        );
    }

    // Catches resolving the prune store out of order or losing the force
    // flag: an explicit CLI path wins over the environment, which wins
    // over HOME.
    #[test]
    fn resolves_prune_store_from_the_documented_environment() {
        let args = ImagePruneArgs {
            dry_run: false,
            force: true,
            store: None,
        };
        let resolved = resolve_prune(&args, &home_env()).unwrap();
        assert_eq!(
            resolved,
            ResolvedPrune {
                force: true,
                store: PathBuf::from("/home/test/.minicontainer"),
            }
        );

        let env = FakeEnv {
            store: Some(OsString::from("/env/store")),
            kernel: None,
            home: Some(OsString::from("/home/test")),
        };
        assert_eq!(
            resolve_prune(&args, &env).unwrap().store,
            PathBuf::from("/env/store")
        );

        let explicit = ImagePruneArgs {
            store: Some(PathBuf::from("/cli/store")),
            ..args.clone()
        };
        assert_eq!(
            resolve_prune(&explicit, &env).unwrap().store,
            PathBuf::from("/cli/store")
        );

        let idle = ImagePruneArgs {
            dry_run: true,
            force: false,
            store: None,
        };
        assert!(!resolve_prune(&idle, &env).unwrap().force);

        let env = FakeEnv {
            store: None,
            kernel: None,
            home: None,
        };
        assert_eq!(resolve_prune(&args, &env), Err(CliError::MissingHome));
    }

    // Catches drifting from the export-oci syntax: one image tag with a
    // required `--output` directory and an optional `--store`.
    #[test]
    fn parses_image_export_oci_with_required_output() {
        assert_eq!(
            parse(["image", "export-oci", "hello", "--output", "out"]),
            Ok(Command::Image(ImageCommand::ExportOci(
                ImageExportOciArgs {
                    image: "hello".into(),
                    output: PathBuf::from("out"),
                    store: None,
                }
            )))
        );
        assert_eq!(
            parse([
                "image",
                "export-oci",
                "--store",
                "/data/store",
                "hello",
                "--output=out",
            ]),
            Ok(Command::Image(ImageCommand::ExportOci(
                ImageExportOciArgs {
                    image: "hello".into(),
                    output: PathBuf::from("out"),
                    store: Some(PathBuf::from("/data/store")),
                }
            )))
        );
    }

    // Catches running `image export-oci` without an image tag, without an
    // output directory, or with extras.
    #[test]
    fn rejects_missing_image_output_and_extras_for_export_oci() {
        assert_eq!(
            parse(["image", "export-oci", "--output", "out"]),
            Err(CliError::MissingExportOciImage)
        );
        assert_eq!(
            parse(["image", "export-oci", "hello"]),
            Err(CliError::MissingExportOciOutput)
        );
        assert_eq!(
            parse(["image", "export-oci", "hello", "extra", "--output", "out"]),
            Err(CliError::UnexpectedArgument("extra".to_owned()))
        );
        assert_eq!(
            parse([
                "image",
                "export-oci",
                "hello",
                "--output",
                "a",
                "--output",
                "b"
            ]),
            Err(CliError::DuplicateOption("--output"))
        );
        assert_eq!(
            parse(["image", "export-oci", "hello", "--output"]),
            Err(CliError::MissingValue("--output"))
        );
        assert_eq!(
            parse([
                "image",
                "export-oci",
                "hello",
                "--output",
                "out",
                "--tag",
                "v1"
            ]),
            Err(CliError::UnknownOption("--tag".to_owned()))
        );
    }

    #[test]
    fn resolves_export_oci_store_from_cli_env_and_home() {
        let args = ImageExportOciArgs {
            image: "hello".into(),
            output: PathBuf::from("out"),
            store: None,
        };
        let env = FakeEnv {
            store: Some(OsString::from("/env/store")),
            kernel: None,
            home: Some(OsString::from("/home/test")),
        };
        assert_eq!(
            resolve_export_oci(&args, &env).unwrap(),
            ResolvedExportOci {
                image: "hello".into(),
                output: PathBuf::from("out"),
                store: PathBuf::from("/env/store"),
            }
        );
        let explicit = ImageExportOciArgs {
            image: "hello".into(),
            output: PathBuf::from("out"),
            store: Some(PathBuf::from("/cli/store")),
        };
        assert_eq!(
            resolve_export_oci(&explicit, &env).unwrap().store,
            PathBuf::from("/cli/store")
        );
    }

    // Catches drifting from the import-oci syntax: an image tag and a layout
    // directory with an optional `--store`.
    #[test]
    fn parses_image_import_oci_with_positionals() {
        assert_eq!(
            parse(["image", "import-oci", "hello", "layout"]),
            Ok(Command::Image(ImageCommand::ImportOci(
                ImageImportOciArgs {
                    image: "hello".into(),
                    dir: PathBuf::from("layout"),
                    store: None,
                }
            )))
        );
        assert_eq!(
            parse([
                "image",
                "import-oci",
                "--store=/data/store",
                "hello",
                "layout",
            ]),
            Ok(Command::Image(ImageCommand::ImportOci(
                ImageImportOciArgs {
                    image: "hello".into(),
                    dir: PathBuf::from("layout"),
                    store: Some(PathBuf::from("/data/store")),
                }
            )))
        );
    }

    // Catches running `image import-oci` without an image tag, without a
    // layout directory, or with extras.
    #[test]
    fn rejects_missing_image_dir_and_extras_for_import_oci() {
        assert_eq!(
            parse(["image", "import-oci"]),
            Err(CliError::MissingImportOciImage)
        );
        assert_eq!(
            parse(["image", "import-oci", "hello"]),
            Err(CliError::MissingImportOciDir)
        );
        assert_eq!(
            parse(["image", "import-oci", "hello", "layout", "extra"]),
            Err(CliError::UnexpectedArgument("extra".to_owned()))
        );
        assert_eq!(
            parse(["image", "import-oci", "hello", "layout", "--output", "out"]),
            Err(CliError::UnknownOption("--output".to_owned()))
        );
    }

    #[test]
    fn resolves_import_oci_store_from_cli_env_and_home() {
        let args = ImageImportOciArgs {
            image: "hello".into(),
            dir: PathBuf::from("layout"),
            store: None,
        };
        let env = FakeEnv {
            store: Some(OsString::from("/env/store")),
            kernel: None,
            home: Some(OsString::from("/home/test")),
        };
        assert_eq!(
            resolve_import_oci(&args, &env).unwrap(),
            ResolvedImportOci {
                image: "hello".into(),
                dir: PathBuf::from("layout"),
                store: PathBuf::from("/env/store"),
            }
        );
    }

    // Catches drifting from the pull-oci syntax: an image tag and a digest
    // reference with an optional `--store`.
    #[test]
    fn parses_image_pull_oci_with_positionals() {
        assert_eq!(
            parse(["image", "pull-oci", "hello", "host/repo@sha256:ab"]),
            Ok(Command::Image(ImageCommand::PullOci(ImagePullOciArgs {
                image: "hello".into(),
                reference: "host/repo@sha256:ab".into(),
                store: None,
            })))
        );
        assert_eq!(
            parse([
                "image",
                "pull-oci",
                "--store",
                "/data/store",
                "hello",
                "host/repo@sha256:ab",
            ]),
            Ok(Command::Image(ImageCommand::PullOci(ImagePullOciArgs {
                image: "hello".into(),
                reference: "host/repo@sha256:ab".into(),
                store: Some(PathBuf::from("/data/store")),
            })))
        );
    }

    // Catches running `image pull-oci` without an image tag, without a
    // reference, or with extras.
    #[test]
    fn rejects_missing_image_reference_and_extras_for_pull_oci() {
        assert_eq!(
            parse(["image", "pull-oci"]),
            Err(CliError::MissingPullOciImage)
        );
        assert_eq!(
            parse(["image", "pull-oci", "hello"]),
            Err(CliError::MissingPullOciReference)
        );
        assert_eq!(
            parse(["image", "pull-oci", "hello", "ref", "extra"]),
            Err(CliError::UnexpectedArgument("extra".to_owned()))
        );
    }

    #[test]
    fn resolves_pull_oci_store_from_cli_env_and_home() {
        let args = ImagePullOciArgs {
            image: "hello".into(),
            reference: "host/repo@sha256:ab".into(),
            store: None,
        };
        let env = FakeEnv {
            store: Some(OsString::from("/env/store")),
            kernel: None,
            home: Some(OsString::from("/home/test")),
        };
        assert_eq!(
            resolve_pull_oci(&args, &env).unwrap(),
            ResolvedPullOci {
                image: "hello".into(),
                reference: "host/repo@sha256:ab".into(),
                store: PathBuf::from("/env/store"),
            }
        );
    }
}

#[cfg(test)]
mod supervision_tests {
    use super::*;
    fn parse(args: &[&str]) -> Result<Command, CliError> {
        parse_os(args.iter().map(OsString::from))
    }
    #[test]
    fn start_is_additive_and_refuses_detach() {
        assert!(matches!(parse(&["start", "hello"]), Ok(Command::Start(_))));
        assert!(parse(&["start", "--detach", "hello"]).is_err());
        assert!(matches!(
            parse(&["run", "--detach", "hello"]),
            Ok(Command::Run(_))
        ));
    }
    #[test]
    fn status_accepts_record_and_legacy_ids_only() {
        assert!(matches!(
            parse(&["status", "--wait", "r-12-34-0"]),
            Ok(Command::Status(StatusArgs { wait: true, .. }))
        ));
        assert!(parse(&["status", "i-12"]).is_ok());
        for id in [
            "r-01-2-3",
            "r-0-2-3",
            "r-1-0-3",
            "r-1-2-03",
            "../snapshot",
            "r-4294967296-2-3",
        ] {
            assert!(parse(&["status", id]).is_err(), "{id}");
        }
        assert!(parse(&["status", "--wait", "--wait", "r-1-2-3"]).is_err());
        assert!(parse(&["stop", "--wait", "r-1-2-3"]).is_err());
    }

    // Catches the `--wait` scan losing track of option values: `--wait` may
    // follow the ID, and the value after `--store` or `--timeout-ms` is taken
    // verbatim even when it reads `--wait`, the same way `stop` takes it.
    #[test]
    fn status_finds_wait_anywhere_but_in_an_option_value() {
        let status = |store: Option<&str>, wait: bool| {
            Ok(Command::Status(StatusArgs {
                query: StopArgs {
                    id: "r-1-2-3".into(),
                    store: store.map(PathBuf::from),
                    timeout: DEFAULT_STOP_TIMEOUT,
                },
                wait,
            }))
        };
        // IDの後ろに置いた`--wait`も拾う。
        assert_eq!(parse(&["status", "r-1-2-3", "--wait"]), status(None, true));
        // option値の位置にある`--wait`は値として渡し、待機の指定にはしない。
        assert_eq!(
            parse(&["status", "--store", "--wait", "r-1-2-3"]),
            status(Some("--wait"), false)
        );
        assert_eq!(
            parse(&["status", "--timeout-ms", "--wait", "r-1-2-3"]),
            Err(CliError::InvalidTimeout("--wait".into()))
        );
    }

    #[test]
    fn logs_takes_one_record_id_and_an_optional_store() {
        let expected = |store: Option<&str>, follow: bool, tail: Option<usize>| {
            Ok(Command::Logs(LogsArgs {
                id: "r-12-34-0".into(),
                follow,
                tail,
                store: store.map(PathBuf::from),
            }))
        };
        assert_eq!(parse(&["logs", "r-12-34-0"]), expected(None, false, None));
        assert_eq!(
            parse(&["logs", "--store", "/data/store", "r-12-34-0"]),
            expected(Some("/data/store"), false, None)
        );
        assert_eq!(
            parse(&["logs", "r-12-34-0", "--store=/data/store"]),
            expected(Some("/data/store"), false, None)
        );
        assert_eq!(
            parse(&["logs", "--follow", "r-12-34-0"]),
            expected(None, true, None)
        );
        assert_eq!(
            parse(&["logs", "r-12-34-0", "--store", "/data/store", "--follow"]),
            expected(Some("/data/store"), true, None)
        );
        assert_eq!(
            parse(&["logs", "--tail", "20", "r-12-34-0"]),
            expected(None, false, Some(20))
        );
        assert_eq!(
            parse(&["logs", "r-12-34-0", "--tail=0", "--follow"]),
            expected(None, true, Some(0))
        );
    }

    #[test]
    fn logs_rejects_other_ids_and_options_before_touching_the_store() {
        assert_eq!(parse(&["logs"]), Err(CliError::MissingLogsId));
        for id in [
            "i-12",
            "r-01-2-3",
            "r-0-2-3",
            "r-1-2-03",
            "../snapshot",
            "r-4294967296-2-3",
        ] {
            assert_eq!(
                parse(&["logs", id]),
                Err(CliError::InvalidRecordId(id.into())),
                "{id}"
            );
        }
        assert_eq!(
            parse(&["logs", "r-1-2-3", "r-1-2-4"]),
            Err(CliError::UnexpectedArgument("r-1-2-4".into()))
        );
        assert_eq!(
            parse(&["logs", "--store", "a", "--store", "b", "r-1-2-3"]),
            Err(CliError::DuplicateOption("--store"))
        );
        assert_eq!(
            parse(&["logs", "r-1-2-3", "--store"]),
            Err(CliError::MissingValue("--store"))
        );
        for option in ["--timeout-ms", "--wait", "-f", "-n"] {
            assert_eq!(
                parse(&["logs", option, "r-1-2-3"]),
                Err(CliError::UnknownOption(option.into())),
                "{option}"
            );
        }
        // 行数はASCIIの数字だけ。`tail -n +N`と取り違えないよう符号も拒否する。
        for value in ["", "x", "-1", "+5", "1.5", " 3", "99999999999999999999999"] {
            assert_eq!(
                parse(&["logs", "--tail", value, "r-1-2-3"]),
                Err(CliError::InvalidTail(value.into())),
                "{value:?}"
            );
        }
        assert_eq!(
            parse(&["logs", "r-1-2-3", "--tail"]),
            Err(CliError::MissingValue("--tail"))
        );
        assert_eq!(
            parse(&["logs", "--tail=1", "r-1-2-3", "--tail", "2"]),
            Err(CliError::DuplicateOption("--tail"))
        );
        assert_eq!(
            parse(&["logs", "--follow", "r-1-2-3", "--follow"]),
            Err(CliError::DuplicateOption("--follow"))
        );
        assert_eq!(
            parse(&["logs", "--follow=yes", "r-1-2-3"]),
            Err(CliError::UnexpectedValue("--follow"))
        );
    }

    #[test]
    fn logs_resolves_the_store_like_status() {
        struct Env;
        impl Environ for Env {
            fn store_override(&self) -> Option<OsString> {
                Some(OsString::from("/env/store"))
            }
            fn kernel_override(&self) -> Option<OsString> {
                None
            }
            fn home(&self) -> Option<OsString> {
                None
            }
        }
        let args = |store: Option<&str>| LogsArgs {
            id: "r-1-2-3".into(),
            follow: true,
            tail: Some(5),
            store: store.map(PathBuf::from),
        };
        assert_eq!(
            resolve_logs(&args(Some("/flag/store")), &Env),
            Ok(ResolvedLogs {
                id: "r-1-2-3".into(),
                follow: true,
                tail: Some(5),
                store: PathBuf::from("/flag/store"),
            })
        );
        assert_eq!(
            resolve_logs(&args(None), &Env).map(|resolved| resolved.store),
            Ok(PathBuf::from("/env/store"))
        );
    }

    #[test]
    fn record_list_takes_only_a_store() {
        assert_eq!(
            parse(&["record", "list"]),
            Ok(Command::Record(RecordCommand::List(RecordListArgs {
                store: None
            })))
        );
        assert_eq!(
            parse(&["record", "list", "--store=/data/store"]),
            Ok(Command::Record(RecordCommand::List(RecordListArgs {
                store: Some(PathBuf::from("/data/store")),
            })))
        );
        assert_eq!(
            parse(&["record", "list", "r-1-2-3"]),
            Err(CliError::UnexpectedArgument("r-1-2-3".into()))
        );
        assert_eq!(parse(&["record"]), Err(CliError::MissingCommand));
        assert_eq!(
            parse(&["record", "clean"]),
            Err(CliError::UnknownCommand("clean".into()))
        );
    }

    // Catches the record prune syntax drifting from image prune: the same
    // flags, the same dry-run default, and the same rejections.
    #[test]
    fn record_prune_takes_the_image_prune_flags() {
        assert_eq!(
            parse(&["record", "prune"]),
            Ok(Command::Record(RecordCommand::Prune(RecordPruneArgs {
                dry_run: false,
                force: false,
                store: None,
            })))
        );
        assert_eq!(
            parse(&["record", "prune", "--dry-run", "--store=/data/store"]),
            Ok(Command::Record(RecordCommand::Prune(RecordPruneArgs {
                dry_run: true,
                force: false,
                store: Some(PathBuf::from("/data/store")),
            })))
        );
        assert_eq!(
            parse(&["record", "prune", "--force"]),
            Ok(Command::Record(RecordCommand::Prune(RecordPruneArgs {
                dry_run: false,
                force: true,
                store: None,
            })))
        );
        for (arguments, expected) in [
            (
                &["--dry-run", "--force"][..],
                CliError::ConflictingOptions("--dry-run", "--force"),
            ),
            (&["--force=yes"], CliError::UnexpectedValue("--force")),
            (
                &["--force", "--force"],
                CliError::DuplicateOption("--force"),
            ),
            (&["--store"], CliError::MissingValue("--store")),
            (&["--all"], CliError::UnknownOption("--all".into())),
            (&["r-1-2-3"], CliError::UnexpectedArgument("r-1-2-3".into())),
        ] {
            let mut full = vec!["record", "prune"];
            full.extend_from_slice(arguments);
            assert_eq!(parse(&full), Err(expected), "{arguments:?}");
        }
    }

    #[test]
    fn record_remove_takes_one_canonical_record_id() {
        assert_eq!(
            parse(&["record", "remove", "r-12-34-0", "--store", "/data/store"]),
            Ok(Command::Record(RecordCommand::Remove(RecordRemoveArgs {
                id: "r-12-34-0".into(),
                store: Some(PathBuf::from("/data/store")),
            })))
        );
        assert_eq!(parse(&["record", "remove"]), Err(CliError::MissingRemoveId));
        for id in ["i-12", "r-01-2-3", "../snapshot", ".removing-r-1-2-3"] {
            assert_eq!(
                parse(&["record", "remove", id]),
                Err(CliError::InvalidRecordId(id.into())),
                "{id}"
            );
        }
        assert_eq!(
            parse(&["record", "remove", "r-1-2-3", "r-1-2-4"]),
            Err(CliError::UnexpectedArgument("r-1-2-4".into()))
        );
        for option in ["--force", "--follow", "--tail"] {
            assert_eq!(
                parse(&["record", "remove", option, "r-1-2-3"]),
                Err(CliError::UnknownOption(option.into())),
                "{option}"
            );
        }
    }

    #[test]
    fn record_commands_resolve_the_store_like_logs() {
        struct Env;
        impl Environ for Env {
            fn store_override(&self) -> Option<OsString> {
                Some(OsString::from("/env/store"))
            }
            fn kernel_override(&self) -> Option<OsString> {
                None
            }
            fn home(&self) -> Option<OsString> {
                None
            }
        }
        assert_eq!(
            resolve_record_list(&RecordListArgs { store: None }, &Env),
            Ok(ResolvedRecordList {
                store: PathBuf::from("/env/store"),
            })
        );
        assert_eq!(
            resolve_record_remove(
                &RecordRemoveArgs {
                    id: "r-1-2-3".into(),
                    store: Some(PathBuf::from("/flag/store")),
                },
                &Env
            ),
            Ok(ResolvedRecordRemove {
                id: "r-1-2-3".into(),
                store: PathBuf::from("/flag/store"),
            })
        );
        assert_eq!(
            resolve_record_prune(
                &RecordPruneArgs {
                    dry_run: false,
                    force: true,
                    store: None,
                },
                &Env
            ),
            Ok(ResolvedRecordPrune {
                force: true,
                store: PathBuf::from("/env/store"),
            })
        );
    }
}
