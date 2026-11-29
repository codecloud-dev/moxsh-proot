//! 稳定错误码契约：每个错误一个 `MOX_E0xx` id 加一个稳定 errno。
//!
//! 上游 proot 系几乎一律回 `EACCES`，调用方脚本无法区分「参数错」与
//! 「越界」。本模块把错误按契约固定下来，stderr 与结构化 trace 共用同一
//! 份 id，便于 `jq`/脚本稳定判定。
//!
//! 与 C-ABI 负数码 [`ProotError::to_code`] 并存：C-ABI 面向 Kotlin 侧，
//! 本契约面向文本 CLI 与审计。两者由 [`code_for`] 单点映射，不各自维护。

use crate::proot::ProotError;

/// 错误类别，供报告分组。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorCategory {
    /// 参数或用法错误。
    Arg,
    /// 文件系统 / 路径问题。
    Fs,
    /// 策略拒绝（明确禁止的操作）。
    Policy,
    /// 越界（路径逃出 rootfs）。
    Escape,
    /// 运行时故障（ptrace / 校验 / 解压）。
    Runtime,
}

/// 一条稳定错误码：id 与 errno 都冻结，改 id 即破坏契约。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MoxErrorCode {
    pub id: &'static str,
    pub errno: i32,
    pub category: ErrorCategory,
}

impl MoxErrorCode {
    pub const fn new(id: &'static str, errno: i32, category: ErrorCategory) -> Self {
        Self {
            id,
            errno,
            category,
        }
    }

    /// errno 的符号名（用于人话输出，与数值同源）。
    pub fn errno_name(self) -> &'static str {
        match self.errno {
            1 => "EPERM",
            2 => "ENOENT",
            5 => "EIO",
            13 => "EACCES",
            17 => "EEXIST",
            18 => "EXDEV",
            22 => "EINVAL",
            34 => "ERANGE",
            38 => "ENOSYS",
            74 => "EBADMSG",
            95 => "EOPNOTSUPP",
            _ => "EUNKNOWN",
        }
    }
}

// 参数与用法
pub const E_ARG: MoxErrorCode = MoxErrorCode::new("MOX_E001", 22, ErrorCategory::Arg);
pub const E_BUFFER: MoxErrorCode = MoxErrorCode::new("MOX_E002", 34, ErrorCategory::Arg);
// 文件系统 / 路径
pub const E_ROOTFS_MISSING: MoxErrorCode = MoxErrorCode::new("MOX_E010", 2, ErrorCategory::Fs);
pub const E_DISTRO_UNKNOWN: MoxErrorCode = MoxErrorCode::new("MOX_E011", 2, ErrorCategory::Fs);
pub const E_DISTRO_MISSING: MoxErrorCode = MoxErrorCode::new("MOX_E012", 2, ErrorCategory::Fs);
pub const E_DISTRO_EXISTS: MoxErrorCode = MoxErrorCode::new("MOX_E013", 17, ErrorCategory::Fs);
pub const E_UNSUPPORTED_ARCH: MoxErrorCode =
    MoxErrorCode::new("MOX_E014", 95, ErrorCategory::Fs);
pub const E_DOWNLOAD_REQUIRED: MoxErrorCode =
    MoxErrorCode::new("MOX_E015", 2, ErrorCategory::Fs);
// 策略拒绝与越界：分开的 id，脚本可区分
pub const E_POLICY_DENIED: MoxErrorCode = MoxErrorCode::new("MOX_E020", 1, ErrorCategory::Policy);
pub const E_PATH_ESCAPE: MoxErrorCode = MoxErrorCode::new("MOX_E021", 18, ErrorCategory::Escape);
// 运行时故障
pub const E_CHECKSUM: MoxErrorCode = MoxErrorCode::new("MOX_E030", 74, ErrorCategory::Runtime);
pub const E_EXTRACT: MoxErrorCode = MoxErrorCode::new("MOX_E031", 5, ErrorCategory::Runtime);
pub const E_IO: MoxErrorCode = MoxErrorCode::new("MOX_E032", 5, ErrorCategory::Runtime);
pub const E_PTRACE: MoxErrorCode = MoxErrorCode::new("MOX_E033", 1, ErrorCategory::Runtime);
/// mmap 标志非法（MAP_SHARED 与 MAP_PRIVATE 同时给出，或两者皆无）。
pub const E_MMAP: MoxErrorCode = MoxErrorCode::new("MOX_E034", 22, ErrorCategory::Runtime);

/// 全部契约码，供 `--security-report` 与文档生成列举。顺序即 id 顺序。
pub const ALL: &[MoxErrorCode] = &[
    E_ARG,
    E_BUFFER,
    E_ROOTFS_MISSING,
    E_DISTRO_UNKNOWN,
    E_DISTRO_MISSING,
    E_DISTRO_EXISTS,
    E_UNSUPPORTED_ARCH,
    E_DOWNLOAD_REQUIRED,
    E_POLICY_DENIED,
    E_PATH_ESCAPE,
    E_CHECKSUM,
    E_EXTRACT,
    E_IO,
    E_PTRACE,
    E_MMAP,
];

/// 把引擎错误映射到契约码。单点映射，`to_code()` 的负数与之一一对应。
pub fn code_for(e: &ProotError) -> MoxErrorCode {
    match e {
        ProotError::InvalidArg(_) => E_ARG,
        ProotError::BufferTooSmall { .. } => E_BUFFER,
        ProotError::RootfsMissing(_) => E_ROOTFS_MISSING,
        ProotError::DistroUnknown(_) => E_DISTRO_UNKNOWN,
        ProotError::DistroNotInstalled(_) => E_DISTRO_MISSING,
        ProotError::DistroAlreadyInstalled(_) => E_DISTRO_EXISTS,
        ProotError::DistroUnsupportedArch { .. } => E_UNSUPPORTED_ARCH,
        ProotError::DownloadRequired(_) => E_DOWNLOAD_REQUIRED,
        ProotError::ChecksumMismatch { .. } => E_CHECKSUM,
        ProotError::ExtractFailed(_) => E_EXTRACT,
        ProotError::Io(_) => E_IO,
        ProotError::Ptrace(_) => E_PTRACE,
    }
}

/// stderr 一行：`MOX_E011 ENOENT: 未知发行版: xxx`。脚本取首字段即稳定 id。
pub fn format_stderr(e: &ProotError) -> String {
    let c = code_for(e);
    format!("{} {}: {}", c.id, c.errno_name(), e)
}

/// 结构化 trace 里记录的精简错误对象。
pub fn error_json(e: &ProotError) -> String {
    let c = code_for(e);
    format!(
        "{{\"error_code\":\"{}\",\"errno\":{},\"category\":\"{}\"}}",
        c.id,
        c.errno,
        category_name(c.category)
    )
}

fn category_name(c: ErrorCategory) -> &'static str {
    match c {
        ErrorCategory::Arg => "arg",
        ErrorCategory::Fs => "fs",
        ErrorCategory::Policy => "policy",
        ErrorCategory::Escape => "escape",
        ErrorCategory::Runtime => "runtime",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_unique_and_sorted() {
        let mut ids: Vec<&str> = ALL.iter().map(|c| c.id).collect();
        let n = ids.len();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), n, "错误码 id 不得重复");
        for w in ALL.windows(2) {
            assert!(w[0].id < w[1].id, "契约表须按 id 升序");
        }
    }

    #[test]
    fn errno_names_match_values() {
        assert_eq!(E_ARG.errno_name(), "EINVAL");
        assert_eq!(E_POLICY_DENIED.errno_name(), "EPERM");
        assert_eq!(E_PATH_ESCAPE.errno_name(), "EXDEV");
        assert_eq!(E_CHECKSUM.errno_name(), "EBADMSG");
    }

    #[test]
    fn policy_and_escape_are_distinct_categories() {
        assert_eq!(E_POLICY_DENIED.category, ErrorCategory::Policy);
        assert_eq!(E_PATH_ESCAPE.category, ErrorCategory::Escape);
        assert_ne!(E_POLICY_DENIED.id, E_PATH_ESCAPE.id);
    }

    #[test]
    fn code_for_maps_every_variant() {
        let cases: Vec<(ProotError, MoxErrorCode)> = vec![
            (ProotError::InvalidArg("x".into()), E_ARG),
            (
                ProotError::BufferTooSmall {
                    need: 10,
                    cap: 2,
                },
                E_BUFFER,
            ),
            (ProotError::RootfsMissing("p".into()), E_ROOTFS_MISSING),
            (ProotError::DistroUnknown("d".into()), E_DISTRO_UNKNOWN),
            (
                ProotError::DistroNotInstalled("d".into()),
                E_DISTRO_MISSING,
            ),
            (
                ProotError::DistroAlreadyInstalled("d".into()),
                E_DISTRO_EXISTS,
            ),
            (
                ProotError::DistroUnsupportedArch {
                    id: "d".into(),
                    host_arch: "a".into(),
                },
                E_UNSUPPORTED_ARCH,
            ),
            (
                ProotError::DownloadRequired("u".into()),
                E_DOWNLOAD_REQUIRED,
            ),
            (
                ProotError::ChecksumMismatch {
                    expected: "a".into(),
                    got: "b".into(),
                },
                E_CHECKSUM,
            ),
            (ProotError::ExtractFailed("p".into()), E_EXTRACT),
            (ProotError::Io(std::io::Error::other("x")), E_IO),
            (ProotError::Ptrace("x".into()), E_PTRACE),
        ];
        for (e, want) in cases {
            assert_eq!(code_for(&e), want, "{} 映射错误", e);
        }
    }

    #[test]
    fn stderr_starts_with_stable_id() {
        let e = ProotError::DistroUnknown("foo".into());
        let s = format_stderr(&e);
        assert!(s.starts_with("MOX_E011 ENOENT:"), "实际: {}", s);
        assert!(error_json(&e).contains("\"error_code\":\"MOX_E011\""));
    }
}
