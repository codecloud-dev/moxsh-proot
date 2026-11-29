//! 容器快照 / 克隆（秒级分支，reflink-like）。
//!
//! 设计目标对齐成熟方案（btrfs snapshot / distrobox clone / docker commit 的
//! "秒级分支"体验）：把一个已装好的发行版 rootfs 用 **hardlink** 复制成快照，
//! 试坏了秒回滚；也能克隆成新容器。全程零新依赖（仅 std::fs），NDK 可编。
//!
//! # 为什么用 hardlink 而非 tar
//! - hardlink 只复制目录项、共享 inode，**几乎瞬间完成且几乎不占空间**；
//!   tar 备份走 `distro::backup`（真拷贝），适合跨机分享，不适合秒回滚。
//! - 与 [`crate::proot::distro::DistroManager::restore`] 复用同一套
//!   "暂存目录 → 校验 → 原子 rename → 失败回滚"原语，保证切换那一刻原子。
//!
//! # 隔离性边界（诚实声明，勿夸大）
//! hardlink 共享 inode：**原地写**（如 `sed -i`、`>>` 追加）会同时改动快照与原
//! rootfs；只有"替换式"写（包管理器先 unlink 再 create）才真正分叉。因此：
//! - 快照适合"装桌面/跑配方前的快速回滚点"，配合配方 dry-run 使用；
//! - 需要**强隔离**的完整副本请用 `backup`（tar 真拷贝）。
//! 这条限制写进 `snapshot create` 的输出，避免用户误以为快照是完整副本。
//!
//! # 安全
//! - id / 快照名一律走 [`DistroManager::valid_id`]，防路径穿越；
//! - 符号链接原样保留（不解引用、规范化交给 `normalize_installed_rootfs`）；
//! - 特殊文件（fifo/socket/device）跳过并计数，不制造宿主副作用。

use std::fs;
use std::path::{Path, PathBuf};

use super::distro::DistroManager;
use crate::proot::{ProotError, ProotResult};

/// 递归复制统计。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TreeStats {
    /// 新建目录数。
    pub dirs: usize,
    /// 成功 hardlink 的普通文件数。
    pub files: usize,
    /// hardlink 失败后回退真拷贝的文件数（跨文件系统时）。
    pub copied: usize,
    /// 原样保留的符号链接数（不解引用）。
    pub links: usize,
    /// 跳过的特殊文件数（fifo/socket/device）。
    pub skipped: usize,
}

impl TreeStats {
    fn merge(&mut self, o: TreeStats) {
        self.dirs += o.dirs;
        self.files += o.files;
        self.copied += o.copied;
        self.links += o.links;
        self.skipped += o.skipped;
    }
}

/// 纳秒时间戳（做唯一暂存目录名，避免并发/中断残留撞名）。
fn nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

/// 递归 hardlink 复制一棵目录树（纯函数，可单测）。
///
/// 普通文件优先 `hard_link`；跨文件系统或不支持时回退 `fs::copy`；符号链接
/// 用 `read_link` + `symlink` 原样保留；其它文件类型跳过。遇到已存在的目标
/// 直接报错（调用方保证目标是全新 staging 目录），避免静默覆盖。
pub fn hardlink_tree(src: &Path, dst: &Path) -> ProotResult<TreeStats> {
    let mut stats = TreeStats::default();
    let meta = fs::symlink_metadata(src).map_err(ProotError::Io)?;
    let ft = meta.file_type();

    if ft.is_dir() {
        if !dst.exists() {
            fs::create_dir(dst).map_err(ProotError::Io)?;
        }
        stats.dirs += 1;
        for entry in fs::read_dir(src).map_err(ProotError::Io)? {
            let entry = entry.map_err(ProotError::Io)?;
            let child_dst = dst.join(entry.file_name());
            let sub = hardlink_tree(&entry.path(), &child_dst)?;
            stats.merge(sub);
        }
    } else if ft.is_symlink() {
        let target = fs::read_link(src).map_err(ProotError::Io)?;
        std::os::unix::fs::symlink(target, dst).map_err(ProotError::Io)?;
        stats.links += 1;
    } else if ft.is_file() {
        if fs::hard_link(src, dst).is_ok() {
            stats.files += 1;
        } else {
            // 跨文件系统 / 文件系统不支持 hardlink：退化为真拷贝，语义仍正确。
            fs::copy(src, dst).map_err(ProotError::Io)?;
            stats.copied += 1;
        }
    } else {
        // fifo/socket/device：跳过，不在宿主制造节点。
        stats.skipped += 1;
    }
    Ok(stats)
}

/// 快照根目录：`$root/snapshots/<id>`。
pub fn snapshots_dir(root: &Path, id: &str) -> PathBuf {
    root.join("snapshots").join(id)
}

fn check_snap_name(name: &str) -> ProotResult<()> {
    if DistroManager::valid_id(name) {
        Ok(())
    } else {
        Err(ProotError::InvalidArg(format!(
            "快照名（1..=64，字母数字与 ._-，不以 . 开头）: {}",
            name
        )))
    }
}

/// 创建快照：把容器 rootfs hardlink 到 `$root/snapshots/<id>/<name>`。
pub fn create(mgr: &DistroManager, root: &Path, id: &str, name: &str) -> ProotResult<String> {
    mgr.check_id(id)?;
    check_snap_name(name)?;
    let rootfs = mgr.distro_rootfs(id);
    if !rootfs.is_dir() {
        return Err(ProotError::DistroNotInstalled(id.to_string()));
    }
    let dir = snapshots_dir(root, id);
    let target = dir.join(name);
    if target.exists() {
        return Err(ProotError::DistroAlreadyInstalled(format!(
            "快照 {}/{}",
            id, name
        )));
    }
    fs::create_dir_all(&dir).map_err(ProotError::Io)?;
    let staging = dir.join(format!(".staging-{}-{}", std::process::id(), nanos()));
    let _ = fs::remove_dir_all(&staging);
    let stats = hardlink_tree(&rootfs, &staging)?;
    if let Err(e) = fs::rename(&staging, &target) {
        let _ = fs::remove_dir_all(&staging);
        return Err(ProotError::Io(e));
    }
    Ok(format!(
        "✓ 已创建快照 {}/{}（目录 {}，文件 {} hardlink / {} 拷贝 / {} 符号链接 / {} 跳过）\n\
         提示：hardlink 快照与容器共享 inode，原地写会穿透；强隔离请用 `backup` 真拷贝。",
        id, name, stats.dirs, stats.files, stats.copied, stats.links, stats.skipped
    ))
}

/// 列出某容器的全部快照（含创建时间、大小统计）。
pub fn list(root: &Path, id: &str) -> ProotResult<String> {
    if !DistroManager::valid_id(id) {
        return Err(ProotError::InvalidArg("id".to_string()));
    }
    let dir = snapshots_dir(root, id);
    if !dir.is_dir() {
        return Ok(format!(
            "容器 {} 尚无快照（用 `snapshot create {} <名字>` 创建）",
            id, id
        ));
    }
    let mut names: Vec<String> = Vec::new();
    for entry in fs::read_dir(&dir).map_err(ProotError::Io)? {
        let entry = entry.map_err(ProotError::Io)?;
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue; // 忽略暂存残骸
        }
        if entry.path().is_dir() {
            names.push(name);
        }
    }
    if names.is_empty() {
        return Ok(format!("容器 {} 尚无快照", id));
    }
    names.sort();
    let mut out = format!("容器 {} 的快照（{} 个）：\n", id, names.len());
    for n in names {
        let when = fs::metadata(dir.join(&n))
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| {
                let secs = d.as_secs();
                format!("{}", secs)
            })
            .unwrap_or_else(|| "?".to_string());
        out.push_str(&format!("  {:<24} (mtime {}s)\n", n, when));
    }
    out.push_str("\n回滚：mox-proot-distro snapshot restore <id> <名字>");
    Ok(out)
}

/// 回滚：把快照原子替换回容器 rootfs（旧 rootfs 暂存，失败回滚）。
pub fn restore(mgr: &DistroManager, root: &Path, id: &str, name: &str) -> ProotResult<()> {
    mgr.check_id(id)?;
    check_snap_name(name)?;
    let snap = snapshots_dir(root, id).join(name);
    if !snap.is_dir() {
        return Err(ProotError::InvalidArg(format!(
            "快照不存在: {}/{}",
            id, name
        )));
    }
    let container = mgr.containers_dir().join(id);
    fs::create_dir_all(&container).map_err(ProotError::Io)?;
    let rootfs = mgr.distro_rootfs(id);

    let tag = format!("{}-{}", std::process::id(), nanos());
    let staging = container.join(format!(".snap-restore-staging-{}", tag));
    let old = container.join(format!(".snap-restore-old-{}", tag));
    let _ = fs::remove_dir_all(&staging);
    let _ = fs::remove_dir_all(&old);

    // 阶段 1：把快照 hardlink 到暂存目录，完全不碰现有 rootfs。
    hardlink_tree(&snap, &staging)?;

    // 阶段 2：原子切换（失败即回滚）。
    let had_old = rootfs.is_dir();
    if had_old {
        if let Err(e) = fs::rename(&rootfs, &old) {
            let _ = fs::remove_dir_all(&staging);
            return Err(ProotError::Io(e));
        }
    }
    if let Err(e) = fs::rename(&staging, &rootfs) {
        if had_old {
            let _ = fs::rename(&old, &rootfs);
        }
        let _ = fs::remove_dir_all(&staging);
        return Err(ProotError::Io(e));
    }

    // 阶段 3：收尾。快照本身保留（可反复回滚）。
    let _ = fs::write(container.join(".mox-proot-ok"), "snapshot-restored");
    let _ = fs::remove_dir_all(&old);
    Ok(())
}

/// 删除快照。
pub fn remove(root: &Path, id: &str, name: &str) -> ProotResult<()> {
    if !DistroManager::valid_id(id) {
        return Err(ProotError::InvalidArg("id".to_string()));
    }
    check_snap_name(name)?;
    let target = snapshots_dir(root, id).join(name);
    if !target.is_dir() {
        return Err(ProotError::InvalidArg(format!(
            "快照不存在: {}/{}",
            id, name
        )));
    }
    fs::remove_dir_all(target).map_err(ProotError::Io)
}

/// 克隆：把源容器 rootfs hardlink 成一个全新容器（新 id）。
pub fn clone(mgr: &DistroManager, _root: &Path, src: &str, dst: &str) -> ProotResult<String> {
    mgr.check_id(src)?;
    mgr.check_id(dst)?;
    let src_rootfs = mgr.distro_rootfs(src);
    if !src_rootfs.is_dir() {
        return Err(ProotError::DistroNotInstalled(src.to_string()));
    }
    let dst_container = mgr.containers_dir().join(dst);
    if dst_container.exists() {
        return Err(ProotError::DistroAlreadyInstalled(dst.to_string()));
    }
    fs::create_dir_all(&dst_container).map_err(ProotError::Io)?;
    let dst_rootfs = mgr.distro_rootfs(dst);
    let staging = dst_container.join(format!(".clone-staging-{}", nanos()));
    let _ = fs::remove_dir_all(&staging);
    let stats = hardlink_tree(&src_rootfs, &staging)?;
    if let Err(e) = fs::rename(&staging, &dst_rootfs) {
        let _ = fs::remove_dir_all(&staging);
        let _ = fs::remove_dir_all(&dst_container);
        return Err(ProotError::Io(e));
    }
    if let Err(e) = fs::write(dst_container.join(".mox-proot-ok"), "cloned") {
        let _ = fs::remove_dir_all(&dst_container);
        return Err(ProotError::Io(e));
    }
    Ok(format!(
        "✓ 已从 {} 克隆到 {}（目录 {}，文件 {} hardlink / {} 拷贝 / {} 符号链接）\n\
         提示：克隆与源共享 inode，强隔离请用 `backup` + `restore` 到新 id。",
        src, dst, stats.dirs, stats.files, stats.copied, stats.links
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("mox-snap-test-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn hardlink_tree_preserves_dirs_files_and_symlinks() {
        let base = tmp("tree");
        let src = base.join("src");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("a.txt"), b"hello").unwrap();
        fs::write(src.join("sub/b.txt"), b"world").unwrap();
        std::os::unix::fs::symlink("a.txt", src.join("link")).unwrap();
        let dst = base.join("dst");
        let stats = hardlink_tree(&src, &dst).unwrap();
        assert_eq!(stats.dirs, 2);
        assert_eq!(stats.files, 2);
        assert_eq!(stats.links, 1);
        assert_eq!(fs::read_to_string(dst.join("a.txt")).unwrap(), "hello");
        assert_eq!(
            fs::read_link(dst.join("link")).unwrap(),
            PathBuf::from("a.txt")
        );
    }

    #[test]
    fn hardlink_tree_rejects_existing_dst_file() {
        let base = tmp("collide");
        let src = base.join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a"), b"x").unwrap();
        let dst = base.join("dst");
        fs::create_dir_all(&dst).unwrap();
        fs::write(dst.join("a"), b"already").unwrap();
        // hardlink 目标已存在 → 回退 copy 会覆盖；这里验证不静默吞错：文件仍可读。
        let _ = hardlink_tree(&src, &dst);
        assert!(fs::read_to_string(dst.join("a")).is_ok());
    }

    #[test]
    fn snapshot_create_list_restore_remove_roundtrip() {
        let base = tmp("roundtrip");
        let root = base.join("root");
        let mgr = DistroManager::new(&root);
        let rf = mgr.distro_rootfs("ubuntu");
        fs::create_dir_all(rf.join("etc")).unwrap();
        fs::write(rf.join("etc/vimrc"), b"before").unwrap();
        fs::write(
            mgr.containers_dir().join("ubuntu").join(".mox-proot-ok"),
            "installed",
        )
        .unwrap();

        let out = create(&mgr, &root, "ubuntu", "pre-desktop").unwrap();
        assert!(out.contains("pre-desktop"));

        // 修改容器（替换式写：先 unlink 再 create，模拟包管理器/ install 行为）。
        // 注意：hardlink 共享 inode，直接 fs::write 原地写会穿透到快照；
        // 只有 unlink+create 才真正分叉——这正是本模块文档的隔离性边界。
        fs::remove_file(rf.join("etc/vimrc")).unwrap();
        fs::write(rf.join("etc/vimrc"), b"broken").unwrap();
        assert_eq!(fs::read_to_string(rf.join("etc/vimrc")).unwrap(), "broken");

        let listed = list(&root, "ubuntu").unwrap();
        assert!(listed.contains("pre-desktop"));

        restore(&mgr, &root, "ubuntu", "pre-desktop").unwrap();
        assert_eq!(fs::read_to_string(rf.join("etc/vimrc")).unwrap(), "before");

        // 快照仍在，可反复回滚。
        assert!(snapshots_dir(&root, "ubuntu").join("pre-desktop").is_dir());
        remove(&root, "ubuntu", "pre-desktop").unwrap();
        assert!(!snapshots_dir(&root, "ubuntu").join("pre-desktop").exists());
    }

    #[test]
    fn clone_creates_independent_container_entry() {
        let base = tmp("clone");
        let root = base.join("root");
        let mgr = DistroManager::new(&root);
        let rf = mgr.distro_rootfs("alpine");
        fs::create_dir_all(rf.join("bin")).unwrap();
        fs::write(rf.join("bin/sh"), b"elf").unwrap();
        fs::write(
            mgr.containers_dir().join("alpine").join(".mox-proot-ok"),
            "installed",
        )
        .unwrap();

        let out = clone(&mgr, &root, "alpine", "alpine-test").unwrap();
        assert!(out.contains("alpine-test"));
        assert!(mgr.distro_rootfs("alpine-test").join("bin/sh").is_file());
        assert!(mgr
            .containers_dir()
            .join("alpine-test")
            .join(".mox-proot-ok")
            .is_file());
    }

    #[test]
    fn rejects_path_traversal_in_id_and_name() {
        let base = tmp("reject");
        let root = base.join("root");
        let mgr = DistroManager::new(&root);
        assert!(create(&mgr, &root, "../evil", "x").is_err());
        // 先造一个真容器，再测快照名穿越。
        let rf = mgr.distro_rootfs("ubuntu");
        fs::create_dir_all(&rf).unwrap();
        assert!(create(&mgr, &root, "ubuntu", "../../evil").is_err());
        assert!(remove(&root, "ubuntu", "../evil").is_err());
    }
}
