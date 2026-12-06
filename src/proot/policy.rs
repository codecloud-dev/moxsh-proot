//! 平台策略判定：把「默认拒绝/默认禁用」的 syscall 与设备决策收敛为纯函数。
//!
//! 覆盖总纲机制清单中可脱离真机验证的部分：
//! - L7 `io_uring`：无法做路径翻译且可绕过路径检查，默认禁用（ENOSYS）；
//! - L8 `pidfd_getfd`/`process_vm_readv`/`process_vm_writev`：可跨进程取 fd 或读写内存，
//!   默认拒绝（EPERM），可用 `MOX_PIDFD=allow` 显式放行；
//! - A13 `/dev` 投影：白名单只读投影，其余如实标「不可用」；
//! - L15 静态二进制：无 `PT_INTERP` 即静态，关闭 preload；
//! - L5 `openat2` 推荐的 resolve flags（供将来接入 how 结构体，本模块只产出数值）。
//!
//! 边界：本模块只产出「判定结果/推荐常量」，不执行 syscall 改写。运行时拦截
//! 需要真实 tracee 环境端到端验证（见 security_report 的 not_guaranteed），
//! 故此处不制造「已拦截」的假象。

use std::path::Path;

/// 一个 syscall 的策略判定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyVerdict {
    /// 放行，走内核默认语义。
    Allow,
    /// 拒绝，返回给定 errno（正数，如 1=EPERM、38=ENOSYS）。
    DenyErrno(i32),
}

/// `io_uring_setup` 相关的内部 syscall 号（aarch64/asm-generic 通用表）。
/// 这些号在当前引擎中一律不做路径翻译。
pub const IO_URING_SETUP: u64 = 425;
pub const IO_URING_ENTER: u64 = 426;
pub const IO_URING_REGISTER: u64 = 427;
/// Linux 标准 errno。
pub const ENOSYS: i32 = 38;
pub const EPERM: i32 = 1;

/// L7：io_uring 默认禁用。
///
/// 理由：io_uring 的 `OPENAT2` 等离线提交的命令绕过常规 syscall 拦截，
/// 无法保证路径翻译，因此一律回 `ENOSYS`，让程序走同步回退路径。
/// 没有任何放行开关——这是安全边界，不是性能开关。
pub fn io_uring_verdict() -> PolicyVerdict {
    PolicyVerdict::DenyErrno(ENOSYS)
}

/// L8：跨进程 fd / 内存访问默认拒绝。
///
/// `allow=true` 对应 `MOX_PIDFD=allow`。默认拒绝，显式放行才允许。
pub fn cross_process_verdict(allow: bool) -> PolicyVerdict {
    if allow {
        PolicyVerdict::Allow
    } else {
        PolicyVerdict::DenyErrno(EPERM)
    }
}

/// 判断一个 syscall 是否属于 L8 的跨进程族（用内部号）。
pub fn is_cross_process_syscall(internal_nr: u64) -> bool {
    // pidfd_getfd=438, process_vm_readv=310, process_vm_writev=311
    // （aarch64/asm-generic；x86_64 原生号由 to_internal_nr 归一）。
    matches!(internal_nr, 438 | 310 | 311)
}

/// 判断一个 syscall 是否属于 L7 的 io_uring 族（用内部号）。
pub fn is_io_uring_syscall(internal_nr: u64) -> bool {
    matches!(
        internal_nr,
        IO_URING_SETUP | IO_URING_ENTER | IO_URING_REGISTER
    )
}

// ---- A13: /dev 白名单投影 ----

/// 允许只读投影的 `/dev` 节点白名单。其余节点一律不投影，并在报告中标
/// 「不可用」——不假装可用，避免误导。
pub const DEV_ALLOWLIST: &[&str] = &[
    "/dev/null",
    "/dev/zero",
    "/dev/full",
    "/dev/random",
    "/dev/urandom",
    "/dev/tty",
    "/dev/ptmx",
];

/// 判断一个 guest 路径是否属于可投影的 `/dev` 白名单。
pub fn dev_projectable(guest_path: &str) -> bool {
    let p = normalize_dev(guest_path);
    DEV_ALLOWLIST.contains(&p.as_str())
}

fn normalize_dev(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for c in Path::new(path).components() {
        use std::path::Component::*;
        match c {
            RootDir => parts.clear(),
            CurDir => {}
            ParentDir => {
                parts.pop();
            }
            Normal(s) => parts.push(s.to_str().unwrap_or("")),
            Prefix(_) => {}
        }
    }
    if parts.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", parts.join("/"))
    }
}

// ---- L5: openat2 resolve flags ----

/// `RESOLVE_IN_ROOT`：把路径按其 dirfd 为根解析（等价 chroot 语义）。
pub const RESOLVE_IN_ROOT: u64 = 0x10;
/// `RESOLVE_NO_MAGICLINKS`：拒绝 magic link（如 /proc/self/fd 的跨界跳转）。
pub const RESOLVE_NO_MAGICLINKS: u64 = 0x04;
/// `RESOLVE_NO_XDEV`：禁止跨挂载点；远端 rootfs（NFS/9p，L14）须去掉。
pub const RESOLVE_NO_XDEV: u64 = 0x02;
/// `RESOLVE_BENEATH`：路径不得逃出 dirfd。
pub const RESOLVE_BENEATH: u64 = 0x08;

/// 为 rootfs 隔离推荐的 openat2 resolve flags 组合。
///
/// - `remote_rootfs=true`（L14，NFS/9p）时去掉 `RESOLVE_NO_XDEV`，
///   否则远端挂载会被判跨设备而失败；
/// - 始终带 `RESOLVE_IN_ROOT | RESOLVE_NO_MAGICLINKS | RESOLVE_BENEATH`。
pub fn recommended_resolve_flags(remote_rootfs: bool) -> u64 {
    let mut f = RESOLVE_IN_ROOT | RESOLVE_NO_MAGICLINKS | RESOLVE_BENEATH;
    if !remote_rootfs {
        f |= RESOLVE_NO_XDEV;
    }
    f
}

// ---- L15: 静态二进制 preload 决策 ----

/// 是否启用 preload 注入。
///
/// 静态二进制（`interp == None`）没有动态链接器，preload 对其无效；若仍
/// 注入会造成语义断裂。动态二进制才启用。
pub fn preload_enabled(interp: Option<&str>) -> bool {
    interp.is_some_and(|s| !s.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn io_uring_always_denied() {
        assert_eq!(io_uring_verdict(), PolicyVerdict::DenyErrno(38));
        assert!(is_io_uring_syscall(IO_URING_SETUP));
        assert!(is_io_uring_syscall(IO_URING_ENTER));
        assert!(is_io_uring_syscall(IO_URING_REGISTER));
        assert!(!is_io_uring_syscall(OPENAT2_LIKE));
    }

    const OPENAT2_LIKE: u64 = 437;

    #[test]
    fn cross_process_denied_by_default_allowed_by_switch() {
        assert_eq!(cross_process_verdict(false), PolicyVerdict::DenyErrno(1));
        assert_eq!(cross_process_verdict(true), PolicyVerdict::Allow);
        assert!(is_cross_process_syscall(438)); // pidfd_getfd
        assert!(is_cross_process_syscall(310)); // process_vm_readv
        assert!(is_cross_process_syscall(311)); // process_vm_writev
        assert!(!is_cross_process_syscall(9)); // mmap
    }

    #[test]
    fn dev_allowlist_basic() {
        assert!(dev_projectable("/dev/null"));
        assert!(dev_projectable("/dev/urandom"));
        assert!(dev_projectable("/dev/./null"));
        assert!(!dev_projectable("/dev/binder"));
        assert!(!dev_projectable("/dev/kgsl-3d0"));
        assert!(!dev_projectable("/dev/input/event0"));
    }

    #[test]
    fn dev_normalization_blocks_traversal() {
        assert!(dev_projectable("/dev/x/../null"));
        assert!(!dev_projectable("/dev/null/../../etc/passwd"));
    }

    #[test]
    fn resolve_flags_local_vs_remote() {
        let local = recommended_resolve_flags(false);
        let remote = recommended_resolve_flags(true);
        assert_eq!(local & RESOLVE_NO_XDEV, RESOLVE_NO_XDEV);
        assert_eq!(remote & RESOLVE_NO_XDEV, 0, "远端 rootfs 必须去掉 NO_XDEV");
        assert_eq!(local & RESOLVE_IN_ROOT, RESOLVE_IN_ROOT);
        assert_eq!(remote & RESOLVE_NO_MAGICLINKS, RESOLVE_NO_MAGICLINKS);
        assert_eq!(remote & RESOLVE_BENEATH, RESOLVE_BENEATH);
    }

    #[test]
    fn preload_only_for_dynamic() {
        assert!(!preload_enabled(None), "静态二进制不注入 preload");
        assert!(preload_enabled(Some("/lib/ld-musl-x86_64.so.1")));
    }

    #[test]
    fn preload_rejects_empty_interp() {
        // 空 interpreter 路径等同没有动态链接器；此前 Some("") 被误判为动态，
        // 会对静态/损坏二进制注入无效 preload，造成语义断裂。
        assert!(!preload_enabled(Some("")));
        assert!(!preload_enabled(Some("   ")));
    }
}
