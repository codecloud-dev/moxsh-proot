//! `mox-proot doctor` —— 环境自检与修复建议（对标 distrobox init）。
//!
//! 纯只读：不改动系统状态，只读 /proc 与环境变量。输出可直接贴进 issue。
//! 平台无关：在 Android/Termux 上某些 /proc 项不可读，按「未知」处理而非报错。

use std::env;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckStatus {
    Ok,
    Warn,
    Fail,
    Unknown,
}

impl CheckStatus {
    pub fn label(self) -> &'static str {
        match self {
            CheckStatus::Ok => "✓",
            CheckStatus::Warn => "!",
            CheckStatus::Fail => "✗",
            CheckStatus::Unknown => "?",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Check {
    pub name: &'static str,
    pub status: CheckStatus,
    pub detail: String,
    pub fix: Option<&'static str>,
}

fn read_first_line(path: &str) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| s.lines().next().map(|l| l.trim().to_string()))
}

/// 内核版本：解析 major.minor，user namespace 需要 >= 3.8。
fn check_kernel() -> Check {
    match read_first_line("/proc/version") {
        Some(v) => {
            let nums: Vec<u32> = v
                .split_whitespace()
                .flat_map(|w| {
                    w.chars()
                        .take_while(|c| c.is_ascii_digit())
                        .collect::<String>()
                        .parse::<u32>()
                        .ok()
                })
                .collect();
            // /proc/version 形如 "Linux version 6.6.117-..."，第一个数字通常是 major。
            let major = nums.first().copied().unwrap_or(0);
            if major >= 4 {
                Check {
                    name: "内核版本",
                    status: CheckStatus::Ok,
                    detail: v,
                    fix: None,
                }
            } else if major >= 3 {
                Check {
                    name: "内核版本",
                    status: CheckStatus::Warn,
                    detail: v,
                    fix: Some("user namespace 需 Linux >= 3.8；建议升级内核"),
                }
            } else {
                Check {
                    name: "内核版本",
                    status: CheckStatus::Fail,
                    detail: v,
                    fix: Some("内核过旧，mox-proot 依赖 user namespace（Linux >= 3.8）"),
                }
            }
        }
        None => Check {
            name: "内核版本",
            status: CheckStatus::Unknown,
            detail: "无法读取 /proc/version".into(),
            fix: None,
        },
    }
}

/// user namespace：Android 需 kernel 开启 CONFIG_USER_NS；读 /proc/self/ns/user 存在性近似判断。
fn check_user_ns() -> Check {
    let present = Path::new("/proc/self/ns/user").exists();
    let enabled = read_first_line("/proc/sys/kernel/unprivileged_userns_clone")
        .and_then(|s| s.parse::<u8>().ok())
        .map(|v| v == 1);
    match (present, enabled) {
        (false, _) => Check {
            name: "user namespace",
            status: CheckStatus::Warn,
            detail: "/proc/self/ns/user 不可见".into(),
            fix: Some("内核可能未开启 CONFIG_USER_NS；需 root 设备或换支持的内核"),
        },
        (true, Some(false)) => Check {
            name: "user namespace",
            status: CheckStatus::Warn,
            detail: "unprivileged_userns_clone=0".into(),
            fix: Some("sysctl kernel.unprivileged_userns_clone=1（需 root）"),
        },
        _ => Check {
            name: "user namespace",
            status: CheckStatus::Ok,
            detail: "可用".into(),
            fix: None,
        },
    }
}

/// seccomp：加速器需内核 seccomp；诊断模式下自动让位（见 ptrace.rs）。
fn check_seccomp() -> Check {
    let supported = fs::read_to_string("/proc/self/status").ok().and_then(|s| {
        s.lines()
            .find(|l| l.starts_with("Seccomp:"))
            .map(str::to_string)
    });
    match supported {
        Some(line) => {
            let val = line.split_whitespace().nth(1).unwrap_or("0");
            if val == "0" {
                Check {
                    name: "seccomp",
                    status: CheckStatus::Warn,
                    detail: "进程未处于 seccomp 模式（加速器仍可用）".into(),
                    fix: None,
                }
            } else {
                Check {
                    name: "seccomp",
                    status: CheckStatus::Ok,
                    detail: format!("Seccomp 模式 {}", val),
                    fix: None,
                }
            }
        }
        None => Check {
            name: "seccomp",
            status: CheckStatus::Unknown,
            detail: "无法读取 Seccomp 状态".into(),
            fix: None,
        },
    }
}

/// binfmt_misc：非必需，但影响直接执行异构 arch 二进制。
fn check_binfmt() -> Check {
    let mounted = Path::new("/proc/sys/fs/binfmt_misc").exists();
    if mounted {
        Check {
            name: "binfmt_misc",
            status: CheckStatus::Ok,
            detail: "已挂载（可直跑异构 arch）".into(),
            fix: None,
        }
    } else {
        Check {
            name: "binfmt_misc",
            status: CheckStatus::Warn,
            detail: "未挂载（非必需）".into(),
            fix: Some("仅异架构 rootfs 需要；常规用法可忽略"),
        }
    }
}

/// rootfs 完整性：给定根目录，检查容器目录与关键 /bin/sh 是否存在。
fn check_rootfs(root: &Path) -> Check {
    let containers = root.join("containers");
    if !containers.exists() {
        return Check {
            name: "rootfs 目录",
            status: CheckStatus::Warn,
            detail: format!("{} 不存在（尚未安装任何发行版）", containers.display()),
            fix: Some("先运行 mox-proot-distro install <id>"),
        };
    }
    // 至少有一个容器
    let any = fs::read_dir(&containers)
        .ok()
        .map(|mut d| d.next().is_some())
        .unwrap_or(false);
    if !any {
        Check {
            name: "rootfs 目录",
            status: CheckStatus::Warn,
            detail: "containers/ 为空".into(),
            fix: Some("mox-proot-distro install <id>"),
        }
    } else {
        Check {
            name: "rootfs 目录",
            status: CheckStatus::Ok,
            detail: format!("{} 存在且有容器", containers.display()),
            fix: None,
        }
    }
}

/// SHELL 环境变量：ptrace 默认命令读它（极简 rootfs 无 /bin/sh 时更要用）。
fn check_shell() -> Check {
    match env::var("SHELL") {
        Ok(s) if !s.is_empty() => Check {
            name: "SHELL",
            status: CheckStatus::Ok,
            detail: s,
            fix: None,
        },
        _ => Check {
            name: "SHELL",
            status: CheckStatus::Warn,
            detail: "未设置 SHELL".into(),
            fix: Some("export SHELL=/bin/sh（否则默认命令可能落到不存在的 shell）"),
        },
    }
}

/// MFP 插槽模型自检：唯一信任锚必须保留，官方默认能力必须可替换。
/// 这防止某次改动又把 `kernel.*` 变成保留命名空间，导致 dsh 式替换失效。
fn check_plugin_trust() -> Check {
    use crate::proot::plugin_slots;
    let anchor = plugin_slots::is_reserved_slot(plugin_slots::OFFICIAL_MARKET_SLOT);
    let official_replaceable = !plugin_slots::is_reserved_slot("session-backend:x11");
    let kernel_replaceable = !plugin_slots::is_reserved_slot("kernel.renderer");
    let ok = anchor && official_replaceable && kernel_replaceable;
    Check {
        name: "MFP 插槽信任模型",
        status: if ok { CheckStatus::Ok } else { CheckStatus::Fail },
        detail: format!(
            "market.official 保留={} · 官方默认能力可替换={} · kernel.* 可替换={}",
            anchor, official_replaceable, kernel_replaceable
        ),
        fix: if ok {
            None
        } else {
            Some("只允许 market.official 作为信任锚；kernel.* 与官方 bundle 插槽必须可替换")
        },
    }
}

/// 运行环境 bootstrap 来源自检：确认宿主 $PREFIX 使用 moxsh 自研包，
/// 而非体积大、国内下载易失败、Android 10+ 私有目录 noexec 下易残留的 Termux 官方包。
/// 自研包在 $PREFIX/etc/moxsh-release 写入 MOXSH_BOOTSTRAP=1 标记（见终端 1.3.0）。
fn check_bootstrap_source() -> Check {
    let prefix = env::var("PREFIX").unwrap_or_default();
    if prefix.is_empty() {
        return Check {
            name: "运行环境来源",
            status: CheckStatus::Unknown,
            detail: "未设置 PREFIX（非 shell 内运行），跳过".into(),
            fix: None,
        };
    }
    let release = Path::new(&prefix).join("etc/moxsh-release");
    match fs::read_to_string(&release) {
        Ok(text) if text.contains("MOXSH_BOOTSTRAP=1") => {
            let ver = text.lines()
                .find_map(|l| l.strip_prefix("MOXSH_VERSION="))
                .unwrap_or("未知");
            let src = text.lines()
                .find_map(|l| l.strip_prefix("BUILD_SOURCE="))
                .unwrap_or("未知");
            Check {
                name: "运行环境来源",
                status: CheckStatus::Ok,
                detail: format!("自研 bootstrap v{}（来源 {}，非 Termux 官方包）", ver, src),
                fix: None,
            }
        }
        Ok(_) => Check {
            name: "运行环境来源",
            status: CheckStatus::Warn,
            detail: "检测到 $PREFIX 但无自研标记，可能是旧 Termux 官方包".into(),
            fix: Some("升级 moxsh-terminal 到 1.3.0+ 以使用纯自研 bootstrap（体积小、国内源、noexec 根治）"),
        },
        Err(_) => Check {
            name: "运行环境来源",
            status: CheckStatus::Warn,
            detail: format!("未找到自研标记 {}", release.display()).into(),
            fix: Some("确认运行环境已由 moxsh-terminal 1.3.0+ 初始化"),
        },
    }
}

/// GPU 设备节点自检：探测 /dev/dri 下的 DRM render 节点（card*/renderD*），
/// 判断容器/X11 画面能否拿到硬件加速。纯只读、不引入依赖。
/// Android/Termux 默认不暴露 /dev/dri，按 Unknown 处理而非 Fail——纯终端用法
/// 根本用不到 GPU，不把它误报为致命错误。
fn check_gpu_dri() -> Check {
    let dri = Path::new("/dev/dri");
    match fs::read_dir(dri) {
        Ok(entries) => {
            let mut cards = Vec::new();
            let mut renders = Vec::new();
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.starts_with("renderD") {
                    renders.push(name.to_string());
                } else if name.starts_with("card") {
                    cards.push(name.to_string());
                }
            }
            if !renders.is_empty() {
                Check {
                    name: "GPU /dev/dri",
                    status: CheckStatus::Ok,
                    detail: format!("DRM render 节点可用：{}（可硬件加速）", renders.join(", ")),
                    fix: None,
                }
            } else if !cards.is_empty() {
                Check {
                    name: "GPU /dev/dri",
                    status: CheckStatus::Warn,
                    detail: format!(
                        "仅有 card 节点 {}，无 renderD 节点（硬件加速可能受限）",
                        cards.join(", ")
                    ),
                    fix: Some("确认 DRM 驱动已加载；容器内用 GPU 需把 /dev/dri bind 进容器"),
                }
            } else {
                Check {
                    name: "GPU /dev/dri",
                    status: CheckStatus::Warn,
                    detail: "/dev/dri 存在但无 card/renderD 节点".into(),
                    fix: Some("加载 DRM 内核驱动（i915/amdgpu/panfrost 等）后重试"),
                }
            }
        }
        Err(_) => Check {
            name: "GPU /dev/dri",
            status: CheckStatus::Unknown,
            detail: "/dev/dri 不存在（常见：Termux/Android 不向容器暴露 GPU 设备节点）".into(),
            fix: Some("需要硬件加速时，确保宿主暴露 /dev/dri 并 bind 进容器（见 docs/x11-display.md）；纯软件渲染可忽略"),
        },
    }
}

/// X11 DISPLAY 自检：容器画面经 Termux:X11 / Xvfb 回传宿主时依赖 DISPLAY。
/// 只读环境变量，不误报 Fail——未设置对纯终端用法是正常的，只在跑图形界面
/// 时才需要，修复建议指向 docs/x11-display.md。
fn check_x11_display() -> Check {
    match env::var("DISPLAY") {
        Ok(d) if !d.is_empty() => Check {
            name: "X11 DISPLAY",
            status: CheckStatus::Ok,
            detail: format!("DISPLAY={}（容器 X11 画面可回传宿主）", d),
            fix: None,
        },
        _ => Check {
            name: "X11 DISPLAY",
            status: CheckStatus::Warn,
            detail: "未设置 DISPLAY（纯终端用法正常；跑图形界面才需要）".into(),
            fix: Some("用 Termux:X11 时 export DISPLAY=:0；或用 Xvfb :99 后 export DISPLAY=:99，详见 docs/x11-display.md"),
        },
    }
}

/// 执行全部检查，返回报告文本（可直接贴 issue）。
pub fn run(root: &Path) -> String {
    let checks = [
        check_kernel(),
        check_user_ns(),
        check_seccomp(),
        check_binfmt(),
        check_rootfs(root),
        check_shell(),
        check_plugin_trust(),
        check_bootstrap_source(),
        check_gpu_dri(),
        check_x11_display(),
    ];
    let mut out = String::from("# mox-proot doctor 体检报告\n\n");
    for c in &checks {
        out.push_str(&format!(
            "- [{}] **{}**: {}",
            c.status.label(),
            c.name,
            c.detail
        ));
        if let Some(fix) = c.fix {
            out.push_str(&format!("\n  - 修复建议: {}", fix));
        }
        out.push('\n');
    }
    let fails = checks
        .iter()
        .filter(|c| c.status == CheckStatus::Fail)
        .count();
    let warns = checks
        .iter()
        .filter(|c| c.status == CheckStatus::Warn)
        .count();
    out.push_str(&format!(
        "\n小结: {} 项失败 / {} 项警告 / {} 项通过。\n",
        fails,
        warns,
        checks.len() - fails - warns
    ));
    if fails > 0 {
        out.push_str("有失败项，mox-proot 可能无法启动容器；请按上面的修复建议处理后重试。\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_labels() {
        assert_eq!(CheckStatus::Ok.label(), "✓");
        assert_eq!(CheckStatus::Fail.label(), "✗");
    }

    #[test]
    fn doctor_runs_without_panic() {
        let out = run(Path::new("/nonexistent-mox-proot-root"));
        assert!(out.contains("mox-proot doctor"));
        assert!(out.contains("rootfs"));
        assert!(out.contains("小结"));
    }

    #[test]
    fn check_shell_handles_empty_env() {
        // 不假设运行环境一定有 SHELL；只验证返回结构完整。
        let c = check_shell();
        assert!(!c.name.is_empty());
        assert!(!c.detail.is_empty());
    }

    #[test]
    fn doctor_reports_trust_anchor_and_replaceable_official_slots() {
        let c = check_plugin_trust();
        assert_eq!(c.status, CheckStatus::Ok);
        assert!(c.detail.contains("kernel.* 可替换=true"));
        let report = run(Path::new("/nonexistent-mox-proot-root"));
        assert!(report.contains("MFP 插槽信任模型"));
    }

    #[test]
    fn doctor_reports_bootstrap_source_check() {
        // 运行环境来源检查必须出现在报告中（未设 PREFIX 时为 Unknown，不误报 Fail）。
        let report = run(Path::new("/nonexistent-mox-proot-root"));
        assert!(report.contains("运行环境来源"));
        let c = check_bootstrap_source();
        assert!(!c.name.is_empty());
        assert!(!c.detail.is_empty());
        // 无论环境如何，都不能把它标成 Fail（这是提示性检查，不是致命错误）。
        assert_ne!(c.status, CheckStatus::Fail);
    }

    #[test]
    fn doctor_reports_gpu_and_x11_checks() {
        // GPU / DISPLAY 两项都必须出现在报告中；不假设运行环境一定有 /dev/dri
        // 或 DISPLAY，只验证结构完整、且都不误报为致命错误。
        let report = run(Path::new("/nonexistent-mox-proot-root"));
        assert!(report.contains("GPU /dev/dri"));
        assert!(report.contains("X11 DISPLAY"));
        let gpu = check_gpu_dri();
        assert!(!gpu.name.is_empty());
        assert!(!gpu.detail.is_empty());
        assert_ne!(gpu.status, CheckStatus::Fail);
        let x11 = check_x11_display();
        assert!(!x11.name.is_empty());
        assert!(!x11.detail.is_empty());
        assert_ne!(x11.status, CheckStatus::Fail);
    }
}
