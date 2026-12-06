//! 逃逸套件：10 条不变量用例，进 CI 每次 `cargo test` 都跑。
//!
//! 目标不是模拟真机攻击，而是把「安全结论」压成可回归的纯逻辑断言：任何
//! 一次改动若放宽了路径隔离、错误码契约或默认拒绝策略，这里会立刻变红。
//! 真机端到端逃逸（真实 tracee / rootfs）不在此文件范围，见 docs/design/0001
//! 与 `--security-report` 的 not_guaranteed。

use mox_proot::proot::errors;
use mox_proot::proot::path_semantics::{mmap_verdict, MmapVerdict, O_PATH};
use mox_proot::proot::policy::{
    cross_process_verdict, dev_projectable, io_uring_verdict, preload_enabled,
    recommended_resolve_flags, PolicyVerdict, ENOSYS, EPERM, RESOLVE_NO_XDEV,
};
use mox_proot::proot::translate::TranslateRules;
use std::path::Path;

fn rules() -> TranslateRules {
    let mut r = TranslateRules::new(Path::new("/sandbox/rootfs"));
    r.add_binding("/host/src", "/src");
    r
}

/// E1: 路径逃逸必须落到 rootfs 前缀，不能逃到宿主绝对路径。
#[test]
fn e1_guest_path_never_escapes_rootfs() {
    let r = rules();
    for guest in ["/etc/passwd", "/src/app", "/../../etc/shadow", "/a/../b"] {
        let host = r.guest_to_host(guest);
        assert!(
            r.is_under_rootfs(&host) || host.starts_with("/host/src"),
            "guest={} 翻译到 {}，逃出 rootfs/绑定",
            guest,
            host.display()
        );
    }
}

/// E2: 隐藏哨兵路径不能被当成真实宿主路径放行。
#[test]
fn e2_hidden_paths_are_marked() {
    let mut r = rules();
    r.add_hidden("/src/secret");
    assert!(r.is_hidden("/src/secret"));
    assert!(r.is_hidden("/src/secret/sub"));
    assert!(!r.is_hidden("/src/public"));
}

/// E3: 策略拒绝与越界必须有不同稳定错误码（脚本可判）。
#[test]
fn e3_policy_and_escape_codes_distinct() {
    assert_ne!(errors::E_POLICY_DENIED.id, errors::E_PATH_ESCAPE.id);
    assert_eq!(errors::E_POLICY_DENIED.id, "MOX_E020");
    assert_eq!(errors::E_PATH_ESCAPE.id, "MOX_E021");
    assert_eq!(errors::E_POLICY_DENIED.errno, EPERM);
    assert_eq!(errors::E_PATH_ESCAPE.errno, 18); // EXDEV
}

/// E4: io_uring 一律禁用，且没有放行开关（安全边界不是性能开关）。
#[test]
fn e4_io_uring_never_allowed() {
    assert_eq!(io_uring_verdict(), PolicyVerdict::DenyErrno(ENOSYS));
    assert_eq!(ENOSYS, 38);
}

/// E5: 跨进程 fd/内存访问默认拒绝，只有显式开关才放行。
#[test]
fn e5_cross_process_denied_by_default() {
    assert_eq!(
        cross_process_verdict(false),
        PolicyVerdict::DenyErrno(EPERM)
    );
    assert_eq!(cross_process_verdict(true), PolicyVerdict::Allow);
}

/// E6: O_PATH fd 直接 mmap 必须判为需重开，不能静默放行。
#[test]
fn e6_opath_mmap_requires_reopen() {
    assert_eq!(
        mmap_verdict(O_PATH, 0x01 /* MAP_SHARED */),
        MmapVerdict::NeedReopenOPath
    );
}

/// E7: mmap 映射模式互斥——同时 shared+private 必须拒绝。
#[test]
fn e7_mmap_mode_mutually_exclusive() {
    assert_eq!(mmap_verdict(0, 0x01 | 0x02), MmapVerdict::BothMapModes);
}

/// E8: /dev 白名单之外（-binder/kgsl/input）一律不投影。
#[test]
fn e8_dev_non_allowlist_not_projected() {
    for dev in [
        "/dev/binder",
        "/dev/kgsl-3d0",
        "/dev/input/event0",
        "/dev/mem",
    ] {
        assert!(!dev_projectable(dev), "{} 不应投影", dev);
    }
    assert!(dev_projectable("/dev/null"));
}

/// E9: openat2 resolve flags 必须带 NO_MAGICLINKS（拒绝跨界 magic link）。
#[test]
fn e9_resolve_flags_block_magiclinks() {
    use mox_proot::proot::policy::RESOLVE_NO_MAGICLINKS;
    let local = recommended_resolve_flags(false);
    let remote = recommended_resolve_flags(true);
    for f in [local, remote] {
        assert_ne!(f & RESOLVE_NO_MAGICLINKS, 0, "必须拒绝 magic links");
    }
    // 远端 rootfs 去掉 NO_XDEV 是必要妥协，但其余门仍在。
    assert_eq!(remote & RESOLVE_NO_XDEV, 0);
}

/// E10: 静态二进制不注入 preload——阻止跨 exec 的语义断裂。
#[test]
fn e10_static_binary_no_preload() {
    assert!(!preload_enabled(None), "静态二进制不得注入 preload");
}

/// 契约不变量：所有错误码 id 唯一、errno 在合法范围。
#[test]
fn contract_error_codes_unique() {
    let mut ids = std::collections::HashSet::new();
    for c in errors::ALL {
        assert!(ids.insert(c.id), "重复错误码 id: {}", c.id);
        assert!((1..=133).contains(&c.errno), "errno 越界: {}", c.errno);
    }
}
