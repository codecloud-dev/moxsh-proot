//! 路径语义补全：inotify watch 路径翻译 + 事件名回翻、mmap/O_PATH 可行性判定。
//!
//! 这两项决定「能不能真用」：开发工具（watchman、cargo watch、热重载）依赖
//! inotify 事件里看到 guest 路径；sqlite WAL / 共享内存依赖翻译出的 fd 能被
//! mmap。两者都做成纯数据结构与函数，便于在无真机 rootfs 的环境单测。
//!
//! 边界：本模块只处理「路径与 fd 的语义映射」，不持有 ptrace 状态、不做内存
//! 读写。真正的 enter/exit 寄存器改写仍在 [`crate::proot::ptrace`]，这样把
//! 高风险的内存操作与可穷举的纯逻辑隔开。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::translate::TranslateRules;

/// 一个 inotify watch 的绑定记录：内核返回的 wd → 创建时的 guest 路径。
///
/// enter 阶段把 guest 路径翻译成 host 路径去 `inotify_add_watch`；exit 拿到
/// wd 后记录 guest 路径。读事件时内核给的是 host 路径，用 [`WatchTable::event_to_guest`]
/// 回翻成 guest 路径——这就是「容器内 inotifywait 打印 guest 路径」的关键。
#[derive(Debug, Clone, Default)]
pub struct WatchTable {
    /// wd → guest 路径（创建时记下）。
    by_wd: HashMap<i32, String>,
    /// guest 路径 → wd（同一路径重复 add 时内核复用 wd，这里保持一致）。
    by_guest: HashMap<String, i32>,
    /// host 路径 → guest 路径（事件回翻用，可能多条绑定命中，取最长前缀）。
    host_to_guest: Vec<(PathBuf, String)>,
}

impl WatchTable {
    pub fn new() -> Self {
        Self::default()
    }

    /// 登记一条 host→guest 绑定，供事件回翻使用。重复登记时按最长前缀匹配。
    pub fn add_reverse_binding(&mut self, host: &Path, guest: &str) {
        let host = normalize_key(host);
        if !self
            .host_to_guest
            .iter()
            .any(|(h, g)| h == &host && g == guest)
        {
            self.host_to_guest.push((host, guest.to_string()));
        }
    }

    /// exit 阶段登记 wd → guest 路径。同一 guest 路径再次 add 时覆盖回同一 wd，
    /// 与新 wd 绑定时清掉旧 wd，避免悬空映射。
    pub fn bind_wd(&mut self, wd: i32, guest_path: &str) {
        if let Some(old_wd) = self.by_guest.get(guest_path).copied() {
            if old_wd != wd {
                self.by_wd.remove(&old_wd);
            }
        }
        if let Some(old_path) = self.by_wd.get(&wd).cloned() {
            if old_path != guest_path {
                self.by_guest.remove(&old_path);
            }
        }
        self.by_wd.insert(wd, guest_path.to_string());
        self.by_guest.insert(guest_path.to_string(), wd);
    }

    /// `inotify_rm_watch` 时移除映射。
    pub fn remove_wd(&mut self, wd: i32) -> Option<String> {
        let guest = self.by_wd.remove(&wd);
        if let Some(ref g) = guest {
            self.by_guest.remove(g);
        }
        guest
    }

    /// 按 wd 取回 guest 路径。
    pub fn guest_for_wd(&self, wd: i32) -> Option<&str> {
        self.by_wd.get(&wd).map(|s| s.as_str())
    }

    /// 把一个 host 事件路径回翻成 guest 路径。
    ///
    /// 规则：先走 TranslateRules::host_to_guest（rootfs 剥离 / 绑定逆向）；
    /// 若没命中，再用本表登记过的 watch 绑定按最长前缀回翻。这样即便事件
    /// 发生在 watch 目录的子文件，也能得到正确的 guest 前缀。
    pub fn event_to_guest(&self, rules: &TranslateRules, host_path: &Path) -> Option<String> {
        if let Some(g) = rules.host_to_guest(host_path) {
            return Some(g);
        }
        let key = normalize_key(host_path);
        // 记录命中的最长 host 前缀及其 guest 映射，供相对路径拼接。
        let mut best: Option<(usize, &Path, &str)> = None;
        for (h, g) in &self.host_to_guest {
            if key.starts_with(h.as_path()) && h.components().count() > 0 {
                let len = h.components().count();
                if best.is_none_or(|(bl, _, _)| len > bl) {
                    best = Some((len, h.as_path(), g.as_str()));
                }
            }
        }
        best.map(|(_, h, g)| {
            let rel = key.strip_prefix(h).unwrap_or(Path::new(""));
            if rel.as_os_str().is_empty() {
                g.to_string()
            } else {
                join_guest(g, &rel.to_string_lossy())
            }
        })
    }

    /// 活跃 watch 数。
    pub fn len(&self) -> usize {
        self.by_wd.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_wd.is_empty()
    }
}

fn normalize_key(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        use std::path::Component::*;
        match c {
            RootDir => out.push("/"),
            CurDir => {}
            ParentDir => {
                out.pop();
            }
            Normal(s) => out.push(s),
            Prefix(_) => {}
        }
    }
    out
}

fn join_guest(prefix: &str, rel: &str) -> String {
    if prefix == "/" {
        format!("/{}", rel.trim_start_matches('/'))
    } else {
        format!(
            "{}/{}",
            prefix.trim_end_matches('/'),
            rel.trim_start_matches('/')
        )
    }
}

/// `O_PATH` 位（Linux fcntl.h）。O_PATH fd 只能用于 fd 基准操作，直接 mmap
/// 会 `EBADF`——这是 sqlite WAL / 共享内存崩溃的根因。
pub const O_PATH: i32 = 0o10000000;
pub const O_CLOEXEC: i32 = 0o2000000;
pub const MAP_SHARED: i32 = 0x01;
pub const MAP_PRIVATE: i32 = 0x02;
pub const PROT_READ: i32 = 0x1;
pub const PROT_WRITE: i32 = 0x2;

/// mmap 的可行性判定结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MmapVerdict {
    /// flags 同时含 MAP_SHARED 与 MAP_PRIVATE，内核会回 EINVAL。
    BothMapModes,
    /// flags 既无 MAP_SHARED 也无 MAP_PRIVATE。
    NoMapMode,
    /// fd 来自 O_PATH，必须先用 /proc/self/fd/<n> 以 O_RDONLY 重开再 mmap。
    NeedReopenOPath,
    /// 可直接 mmap。
    Ok,
}

/// 判定一次 mmap 调用是否需要修正。
///
/// `fd_flags` 是 `fcntl(fd, F_GETFL)` 的返回值；`-1` 表示取不到（此时不猜，
/// 按直通处理，由内核给出真实错误）。
pub fn mmap_verdict(fd_flags: i32, flags: i32) -> MmapVerdict {
    let shared = flags & MAP_SHARED != 0;
    let private = flags & MAP_PRIVATE != 0;
    if shared && private {
        return MmapVerdict::BothMapModes;
    }
    if !shared && !private {
        return MmapVerdict::NoMapMode;
    }
    if fd_flags >= 0 && fd_flags & O_PATH != 0 {
        return MmapVerdict::NeedReopenOPath;
    }
    MmapVerdict::Ok
}

/// 重开 O_PATH fd 时使用的标志：去掉 O_PATH 与 O_CLOEXEC，保留访问模式位。
/// 调用方通过 `/proc/self/fd/<n>` 打开，因此不会受 guest 路径翻译影响。
pub fn reopen_flags_for_mmap(fd_flags: i32) -> i32 {
    let mut f = fd_flags & !O_PATH;
    // O_RDONLY(0) / O_WRONLY(1) / O_RDWR(2) 占低两位，O_PATH 时这些位无意义，
    // mmap 只需读，统一收敛为 O_RDONLY；其余标志（如 O_NOATIME）保留。
    f &= !0o3;
    f
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn rules() -> TranslateRules {
        let mut r = TranslateRules::new(Path::new("/rootfs"));
        r.add_binding("/host/src", "/src");
        r
    }

    #[test]
    fn bind_and_lookup_wd() {
        let mut w = WatchTable::new();
        w.bind_wd(3, "/src/app");
        assert_eq!(w.guest_for_wd(3), Some("/src/app"));
        assert_eq!(w.guest_for_wd(9), None);
        assert_eq!(w.len(), 1);
    }

    #[test]
    fn rebind_same_guest_reuses_wd_and_drops_old() {
        let mut w = WatchTable::new();
        w.bind_wd(3, "/src/app");
        w.bind_wd(7, "/src/app");
        assert_eq!(w.guest_for_wd(3), None);
        assert_eq!(w.guest_for_wd(7), Some("/src/app"));
        assert_eq!(w.len(), 1);
    }

    #[test]
    fn remove_wd_clears_both_directions() {
        let mut w = WatchTable::new();
        w.bind_wd(3, "/src/app");
        assert_eq!(w.remove_wd(3), Some("/src/app".to_string()));
        assert!(w.is_empty());
        assert_eq!(w.guest_for_wd(3), None);
    }

    #[test]
    fn event_to_guest_via_rootfs_strip() {
        let w = WatchTable::new();
        assert_eq!(
            w.event_to_guest(&rules(), Path::new("/rootfs/etc/hosts")),
            Some("/etc/hosts".to_string())
        );
    }

    #[test]
    fn event_to_guest_via_reverse_binding() {
        let mut w = WatchTable::new();
        // 用一个 rules 不认识的前缀，确保走 reverse binding 分支。
        w.add_reverse_binding(Path::new("/watchroot"), "/watched");
        assert_eq!(
            w.event_to_guest(&rules(), Path::new("/watchroot/a/b.txt")),
            Some("/watched/a/b.txt".to_string())
        );
    }

    #[test]
    fn event_to_guest_prefers_longest_binding() {
        let mut w = WatchTable::new();
        w.add_reverse_binding(Path::new("/watchroot"), "/short");
        w.add_reverse_binding(Path::new("/watchroot/sub"), "/src");
        assert_eq!(
            w.event_to_guest(&rules(), Path::new("/watchroot/sub/x")),
            Some("/src/x".to_string())
        );
    }

    #[test]
    fn mmap_both_modes_rejected() {
        assert_eq!(
            mmap_verdict(0, MAP_SHARED | MAP_PRIVATE),
            MmapVerdict::BothMapModes
        );
    }

    #[test]
    fn mmap_no_mode_rejected() {
        assert_eq!(mmap_verdict(0, 0), MmapVerdict::NoMapMode);
        // 只给一个既非 shared 也非 private 的高位标志（如 MAP_ANONYMOUS=0x20），
        // 仍属「未指定映射模式」——内核会回 EINVAL。
        const MAP_ANONYMOUS: i32 = 0x20;
        assert_eq!(mmap_verdict(0, MAP_ANONYMOUS), MmapVerdict::NoMapMode);
    }

    #[test]
    fn mmap_opath_needs_reopen() {
        assert_eq!(
            mmap_verdict(O_PATH, MAP_SHARED),
            MmapVerdict::NeedReopenOPath
        );
        assert_eq!(
            mmap_verdict(O_PATH | O_CLOEXEC, MAP_PRIVATE),
            MmapVerdict::NeedReopenOPath
        );
    }

    #[test]
    fn mmap_plain_fd_ok() {
        assert_eq!(mmap_verdict(0, MAP_SHARED), MmapVerdict::Ok);
        assert_eq!(mmap_verdict(0o0, MAP_PRIVATE), MmapVerdict::Ok);
        // fd_flags 取不到时不猜，直通。
        assert_eq!(mmap_verdict(-1, MAP_SHARED), MmapVerdict::Ok);
    }

    #[test]
    fn reopen_strips_opath_and_access_bits() {
        let f = O_PATH | O_CLOEXEC | 0o2;
        let r = reopen_flags_for_mmap(f);
        assert_eq!(r & O_PATH, 0, "O_PATH 必须被去掉");
        assert_eq!(r & 0o3, 0, "访问位收敛为 O_RDONLY");
        assert_eq!(r & O_CLOEXEC, O_CLOEXEC, "其余标志保留");
    }

    #[test]
    fn map_constants_stable() {
        assert_eq!(MAP_SHARED, 0x01);
        assert_eq!(MAP_PRIVATE, 0x02);
        assert_eq!(O_PATH, 0o10000000);
    }
}
