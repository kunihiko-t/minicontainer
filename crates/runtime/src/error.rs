use std::{error::Error, fmt, io, path::PathBuf};

use minicontainer_bundle::BundleError;

use crate::{HostSignal, InstanceError, ProcessError, ProcessStatus, SessionError};

/// runの後始末中に追加で起きた失敗。
#[derive(Debug)]
pub enum CleanupFailure {
    /// childの停止または終了回収に失敗した。
    Process(ProcessError),
    /// temporary payloadの削除に失敗した。
    Payload(io::Error),
    /// instance state fileの削除に失敗した。
    Instance(InstanceError),
}

impl fmt::Display for CleanupFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Process(error) => write!(formatter, "process cleanup failed: {error}"),
            Self::Payload(error) => write!(formatter, "payload cleanup failed: {error}"),
            Self::Instance(error) => write!(formatter, "instance cleanup failed: {error}"),
        }
    }
}

impl Error for CleanupFailure {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Process(error) => Some(error),
            Self::Payload(error) => Some(error),
            Self::Instance(error) => Some(error),
        }
    }
}

/// host runtimeの操作が失敗した理由。
#[derive(Debug)]
pub enum RuntimeError {
    /// MiniBundleを検証できなかった。
    Bundle(BundleError),
    /// 要求された待機期限が時刻として表現できない。
    InvalidDeadline,
    /// payload pathに、QEMU `-device` optionの構文を壊す文字 (`,`) が含まれる。
    UnsafePayloadPath(PathBuf),
    /// 一時fileやdirectoryの操作が失敗した。
    Io(io::Error),
    /// instance stateの登録に失敗した。QEMUは起動前に畳まれる。
    Instance(InstanceError),
    /// QEMU processの操作に失敗した。
    Process(ProcessError),
    /// QEMU UART sessionを復元できなかった。
    Session(SessionError),
    /// host stdinのreadまたはQEMU stdinへのwriteに失敗した。
    Input(io::Error),
    /// guest ABIが`STDIN` frameを持たないのに入力の転送が要求された。
    /// 値はguestが報告したABI minor version。
    InputAbiUnsupported(u16),
    /// 逐次転送先のconsumerがchunkの受け取りに失敗した。
    Consumer(io::Error),
    /// detached起動のhandshake中に、guest Readyを観測する前にQEMUが
    /// 終了した。instanceは成立せず、残骸は回収済みである。
    DetachedBoot {
        /// QEMUが報告した終了状態。
        status: ProcessStatus,
        /// `qemu.log`末尾の診断。空のこともある。
        diagnostics: String,
    },
    /// hostがSIGINTまたはSIGTERMを受け取り、runを中断した。
    Interrupted(HostSignal),
    /// 主操作の失敗を維持したまま、後始末でも失敗した。
    Cleanup {
        /// runが最初に失敗した理由。
        primary: Box<RuntimeError>,
        /// その後に起きた後始末の失敗。
        failures: Vec<CleanupFailure>,
    },
    /// 主操作は成功したが、後始末に失敗した。
    CleanupOnly(Vec<CleanupFailure>),
}

impl fmt::Display for RuntimeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bundle(error) => write!(formatter, "invalid MiniBundle: {error}"),
            Self::InvalidDeadline => {
                write!(
                    formatter,
                    "invalid deadline: the timeout cannot be represented"
                )
            }
            Self::UnsafePayloadPath(path) => write!(
                formatter,
                "payload path must not contain ',': {}",
                path.display()
            ),
            Self::Io(error) => write!(formatter, "runtime io failed: {error}"),
            Self::Instance(error) => write!(formatter, "instance state failed: {error}"),
            Self::Process(error) => write!(formatter, "runtime process failed: {error}"),
            Self::Session(error) => write!(formatter, "runtime session failed: {error}"),
            Self::Input(error) => write!(formatter, "guest stdin forwarding failed: {error}"),
            Self::InputAbiUnsupported(minor) => write!(
                formatter,
                "guest ABI v1.{minor} does not support stdin forwarding"
            ),
            Self::Consumer(error) => {
                write!(formatter, "guest output consumer failed: {error}")
            }
            Self::DetachedBoot {
                status,
                diagnostics,
            } => {
                write!(
                    formatter,
                    "QEMU exited before the guest was ready (code {:?})",
                    status.code
                )?;
                if !diagnostics.is_empty() {
                    write!(formatter, "; qemu: {diagnostics}")?;
                }
                Ok(())
            }
            Self::Interrupted(signal) => {
                write!(formatter, "run interrupted by {}", signal.name())
            }
            Self::Cleanup { primary, failures } => {
                write!(formatter, "{primary}; cleanup also failed")?;
                for failure in failures {
                    write!(formatter, ": {failure}")?;
                }
                Ok(())
            }
            Self::CleanupOnly(failures) => {
                write!(formatter, "runtime cleanup failed")?;
                for failure in failures {
                    write!(formatter, ": {failure}")?;
                }
                Ok(())
            }
        }
    }
}

impl Error for RuntimeError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Bundle(error) => Some(error),
            Self::InvalidDeadline => None,
            Self::UnsafePayloadPath(_) => None,
            Self::Io(error) | Self::Input(error) | Self::Consumer(error) => Some(error),
            Self::Instance(error) => Some(error),
            Self::DetachedBoot { .. } | Self::Interrupted(_) | Self::InputAbiUnsupported(_) => None,
            Self::Process(error) => Some(error),
            Self::Session(error) => Some(error),
            Self::Cleanup { primary, .. } => Some(primary),
            Self::CleanupOnly(failures) => failures.first().map(|failure| failure as _),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cleanup_failures() -> Vec<CleanupFailure> {
        vec![
            CleanupFailure::Payload(io::Error::other("busy")),
            CleanupFailure::Instance(InstanceError::UnsafePath),
        ]
    }

    const EXITED: ProcessStatus = ProcessStatus {
        code: Some(1),
        success: false,
    };

    // Catches a runtime failure printing the wrong diagnostic: each message
    // is what `minictr` writes after its `minictr: ` prefix, a failed cleanup
    // lists every failure after the primary one, and a detached boot adds the
    // `qemu:` tail only when `qemu.log` left one.
    #[test]
    fn runtime_errors_render_their_diagnostic() {
        let cases = [
            (
                RuntimeError::Bundle(BundleError::TooLarge),
                "invalid MiniBundle: MiniBundle exceeds the 6 MiB payload limit",
            ),
            (
                RuntimeError::InvalidDeadline,
                "invalid deadline: the timeout cannot be represented",
            ),
            (
                RuntimeError::UnsafePayloadPath(PathBuf::from("/tmp/a,b")),
                "payload path must not contain ',': /tmp/a,b",
            ),
            (
                RuntimeError::Io(io::Error::other("disk")),
                "runtime io failed: disk",
            ),
            (
                RuntimeError::Instance(InstanceError::UnsafePath),
                "instance state failed: instance state path is unsafe",
            ),
            (
                RuntimeError::Process(ProcessError::TimedOut),
                "runtime process failed: process deadline elapsed",
            ),
            (
                RuntimeError::Session(SessionError::MissingExit),
                "runtime session failed: QEMU exited without a guest Exit frame",
            ),
            (
                RuntimeError::Input(io::Error::other("closed")),
                "guest stdin forwarding failed: closed",
            ),
            (
                RuntimeError::InputAbiUnsupported(0),
                "guest ABI v1.0 does not support stdin forwarding",
            ),
            (
                RuntimeError::Consumer(io::Error::other("full")),
                "guest output consumer failed: full",
            ),
            (
                RuntimeError::DetachedBoot {
                    status: EXITED,
                    diagnostics: String::new(),
                },
                "QEMU exited before the guest was ready (code Some(1))",
            ),
            (
                RuntimeError::DetachedBoot {
                    status: EXITED,
                    diagnostics: "no bootable device".into(),
                },
                "QEMU exited before the guest was ready (code Some(1)); qemu: no bootable device",
            ),
            (
                RuntimeError::Interrupted(HostSignal::Terminate),
                "run interrupted by SIGTERM",
            ),
            (
                RuntimeError::Cleanup {
                    primary: Box::new(RuntimeError::InvalidDeadline),
                    failures: cleanup_failures(),
                },
                "invalid deadline: the timeout cannot be represented; cleanup also failed: \
                 payload cleanup failed: busy: instance cleanup failed: instance state path is unsafe",
            ),
            (
                RuntimeError::CleanupOnly(cleanup_failures()),
                "runtime cleanup failed: payload cleanup failed: busy: \
                 instance cleanup failed: instance state path is unsafe",
            ),
        ];
        for (error, expected) in cases {
            assert_eq!(error.to_string(), expected);
        }
    }

    // Catches the error chain stopping at a runtime failure: a caller walking
    // `Error::source` must reach the wrapped error, the primary failure of a
    // failed cleanup or the first cleanup failure, and nothing for errors
    // without a cause.
    #[test]
    fn runtime_errors_expose_their_cause_as_the_source() {
        let cases = [
            (
                RuntimeError::Bundle(BundleError::TooLarge),
                "MiniBundle exceeds the 6 MiB payload limit",
            ),
            (RuntimeError::Io(io::Error::other("disk")), "disk"),
            (RuntimeError::Input(io::Error::other("closed")), "closed"),
            (RuntimeError::Consumer(io::Error::other("full")), "full"),
            (
                RuntimeError::Instance(InstanceError::UnsafePath),
                "instance state path is unsafe",
            ),
            (
                RuntimeError::Process(ProcessError::TimedOut),
                "process deadline elapsed",
            ),
            (
                RuntimeError::Session(SessionError::MissingExit),
                "QEMU exited without a guest Exit frame",
            ),
            (
                RuntimeError::Cleanup {
                    primary: Box::new(RuntimeError::InvalidDeadline),
                    failures: cleanup_failures(),
                },
                "invalid deadline: the timeout cannot be represented",
            ),
            (
                RuntimeError::CleanupOnly(cleanup_failures()),
                "payload cleanup failed: busy",
            ),
        ];
        for (error, cause) in cases {
            assert_eq!(
                error.source().map(ToString::to_string).as_deref(),
                Some(cause),
                "{error}"
            );
        }
        for error in [
            RuntimeError::InvalidDeadline,
            RuntimeError::UnsafePayloadPath(PathBuf::from("/tmp/a,b")),
            RuntimeError::InputAbiUnsupported(0),
            RuntimeError::DetachedBoot {
                status: EXITED,
                diagnostics: String::new(),
            },
            RuntimeError::Interrupted(HostSignal::Interrupt),
            RuntimeError::CleanupOnly(Vec::new()),
        ] {
            assert!(error.source().is_none(), "{error}");
        }
    }

    // Catches a cleanup failure hiding what failed: each kind must name its
    // cleanup step in the message and expose the failed operation's error as
    // the source.
    #[test]
    fn cleanup_failures_name_the_step_and_expose_its_error() {
        let cases = [
            (
                CleanupFailure::Process(ProcessError::TimedOut),
                "process cleanup failed: process deadline elapsed",
                "process deadline elapsed",
            ),
            (
                CleanupFailure::Payload(io::Error::other("busy")),
                "payload cleanup failed: busy",
                "busy",
            ),
            (
                CleanupFailure::Instance(InstanceError::UnsafePath),
                "instance cleanup failed: instance state path is unsafe",
                "instance state path is unsafe",
            ),
        ];
        for (failure, message, cause) in cases {
            assert_eq!(failure.to_string(), message);
            assert_eq!(
                failure.source().map(ToString::to_string).as_deref(),
                Some(cause)
            );
        }
    }
}
