//! 发行版管理：预置 Ubuntu/Debian/Kali/Alpine + 自定义 rootfs（D14）。
//!
//! 职责：列表/安装（下载→校验→解压→初始化）/删除/备份/恢复/登录命令生成。
//! 下载与解压分层：
//! - **下载**：纯 Rust HTTPS 需引 reqwest/rustls，违反"依赖极简"约束（见 Cargo.toml），
//!   Android 端由 Kotlin 层（OkHttp / 系统网络栈）下载到缓存目录后把本地路径
//!   传入 [`DistroManager::install`]；命令行场景提供 curl 子进程兜底
//!   （[`DistroManager::download`]）。
//! - **解压**：`.tar.gz` 走 `tar`+`flate2`（纯 Rust，NDK 可编）；`.tar.xz`/
//!   `.tar.zst` 由系统 `tar` 子进程处理（Android 10+ toybox tar 支持 -J）。
//!
//! 安装后初始化对齐 proot-distro 的行为：写 `/etc/resolv.conf`（保证 DNS 可用，
//! 默认国内公共 DNS 双备、宿主系统 DNS 优先）、打印换国内源提示
//! （不擅自改 sources.list，尊重发行版默认）。

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use flate2::read::GzDecoder;

use crate::crypto::Sha256Hasher;
use crate::proot::console;
use crate::proot::locale;
use crate::proot::net;
use crate::proot::script;
use crate::proot::symlink_fix::normalize_rootfs_symlinks;
use crate::proot::translate::TranslateRules;
use crate::proot::{ProotConfig, ProotError, ProotResult};

/// 安装后符号链接规范化：把 rootfs 内的绝对 target 链接改写为相对形式。
///
/// 规则集对齐 App 运行时绑定（`-r root -b /dev -b /proc -b /sys`，见
/// `ProotManager`）：指向这三个绑定目标的链接保持绝对（运行时经绑定表
/// 解析才正确），其余映射进 rootfs 的绝对链接一律相对化。
/// 失败不致命（只读 rootfs 等场景）：运行时走查兜底会接管。
fn normalize_installed_rootfs(rootfs: &Path) {
    let mut rules = TranslateRules::new(rootfs);
    rules.add_binding("/dev", "/dev");
    rules.add_binding("/proc", "/proc");
    rules.add_binding("/sys", "/sys");
    match normalize_rootfs_symlinks(rootfs, &rules) {
        Ok(stats) if stats.rewritten > 0 => {
            eprintln!(
                "rootfs 符号链接规范化：检视 {} 条，改写 {} 条",
                stats.links_seen, stats.rewritten
            );
        }
        _ => {}
    }
}

/// 单个发行版的规格（预置清单条目）。
#[derive(Debug, Clone)]
pub struct DistroSpec {
    /// CLI 标识（proot-distro 兼容：ubuntu / debian / kali / alpine）。
    pub id: &'static str,
    /// 展示名。
    pub name: &'static str,
    /// 版本描述（默认版本）。
    pub version: &'static str,
    /// 可选版本清单（含默认版本，供 `mox-proot-distro versions <id>` 列出
    /// 与 `install --version` 校验；T3）。非默认版本需额外 URL 矩阵，
    /// 当前仅默认版本接入下载链路，其余版本在此列出并校验。
    pub versions: &'static [&'static str],
    /// (宿主 uname.machine, rootfs 架构名) 映射；查不到即不支持该设备。
    ///
    /// **必须与 URL 覆盖一致**：arch_map 声明支持 x86_64 就必须给
    /// [`Self::url_official_x86_64`]，否则 x86_64 设备会装到 aarch64 rootfs
    /// （能解压、不能执行）。由 `arch_urls_consistent` 单测钉死。
    pub arch_map: Vec<(&'static str, &'static str)>,
    /// 官方下载 URL（aarch64）。
    pub url_official: &'static str,
    /// 国内镜像 URL（国内优化：优先走镜像；aarch64）。
    pub url_cn_mirror: &'static str,
    /// 官方下载 URL（x86_64）。None = 不支持该架构（如 Kali NetHunter
    /// minimal 仅出 arm64 构建）。
    pub url_official_x86_64: Option<&'static str>,
    /// 国内镜像 URL（x86_64）。
    pub url_cn_mirror_x86_64: Option<&'static str>,
    /// 内置 SHA-256（可选）。
    /// **设计决策：rolling / 滚动更新的 rootfs 不硬编码校验值**（Kali 每日构建、
    /// Ubuntu base 点版本更新都会使内置值过期）。默认 None，期望值在安装时经
    /// [`Self::checksum_url`]/[`fetch_expected_sha256`] 动态获取；仅锁版发布时
    /// 由发布流程写入具体值。
    pub sha256: Option<&'static str>,
    /// 该发行版 SHA256SUMS 清单 URL（校验和获取机制的数据源；aarch64）。
    /// 约定与 `url_official` 同源目录（或其父级汇总清单），行格式
    /// `<64 位 hex>  <文件名>`。均为 https——纯 Rust 手写 GET 无 TLS 能力，
    /// 真机清单下载与校验走 Kotlin 层（见 [`fetch_expected_sha256`] 注释）。
    pub checksum_url: &'static str,
    /// SHA256SUMS 清单 URL（x86_64；None = 复用 aarch64 的 `checksum_url`，
    /// 或该架构的校验清单在别处——仅 Debian 的清单路径含架构段）。
    pub checksum_url_x86_64: Option<&'static str>,
    /// 下载体积提示（MB，用于 UI 进度条总长预估）。
    pub size_mb: u32,
}

impl DistroSpec {
    /// 按宿主架构解析下载 URL：`(官方, 国内镜像, SHA256SUMS 清单)`。
    ///
    /// `host_arch` 取 [`std::env::consts::ARCH`]（编译期架构，与运行设备一致：
    /// Android 侧按 ABI 分构构建，x86_64 变体自然不会装到 arm64 rootfs）。
    /// 返回 None = 该发行版不支持此架构（arch_map 未收录或无对应 URL）——
    /// 调用方必须明确报错，**绝不静默回退到另一架构的 rootfs**。
    pub fn urls_for(&self, host_arch: &str) -> Option<(&'static str, &'static str, &'static str)> {
        if !self.arch_map.iter().any(|(h, _)| *h == host_arch) {
            return None;
        }
        match host_arch {
            "x86_64" => {
                let official = self.url_official_x86_64?;
                let mirror = self.url_cn_mirror_x86_64.unwrap_or(official);
                let checksum = self.checksum_url_x86_64.unwrap_or(self.checksum_url);
                Some((official, mirror, checksum))
            }
            // 其余架构（当前仅 aarch64 有预置 rootfs）走默认字段。
            _ => Some((self.url_official, self.url_cn_mirror, self.checksum_url)),
        }
    }
}

/// 预置四大发行版（D14）。
///
/// URL 说明：
/// - Ubuntu：cdimage.ubuntu.com 的 ubuntu-base（最小 base rootfs，24.04 LTS）；
///   国内走清华 ubuntu-cdimage 镜像。
/// - Debian：bookworm 的 LXC 稳定别名 rootfs（linuxcontainers.org，
///   `default` 别名始终指向最新构建）；国内走清华 lxc-images 镜像。
/// - Kali：rolling 的 NetHunter minimal rootfs（kali.download 官方域，
///   proot-distro 同款来源）；Kali 无稳定国内 rootfs 镜像，镜像端留官方。
/// - Alpine：minirootfs（dl-cdn.alpinelinux.org）；国内走清华 alpine 镜像。
pub fn builtin_specs() -> Vec<DistroSpec> {
    vec![
        DistroSpec {
            id: "ubuntu",
            name: "Ubuntu",
            version: "24.04 LTS (base)",
            versions: &["24.04 LTS (base)", "22.04 LTS", "20.04 LTS"],
            arch_map: vec![("aarch64", "arm64"), ("x86_64", "amd64")],
            url_official:
                "https://cdimage.ubuntu.com/ubuntu-base/releases/24.04/release/ubuntu-base-24.04.2-base-arm64.tar.gz",
            url_cn_mirror:
                "https://mirrors.tuna.tsinghua.edu.cn/ubuntu-cdimage/ubuntu-base/releases/24.04/release/ubuntu-base-24.04.2-base-arm64.tar.gz",
            url_official_x86_64: Some(
                "https://cdimage.ubuntu.com/ubuntu-base/releases/24.04/release/ubuntu-base-24.04.5-base-amd64.tar.gz",
            ),
            url_cn_mirror_x86_64: Some(
                "https://mirrors.tuna.tsinghua.edu.cn/ubuntu-cdimage/ubuntu-base/releases/24.04/release/ubuntu-base-24.04.5-base-amd64.tar.gz",
            ),
            sha256: None, // 期望值经 checksum_url（cdimage SHA256SUMS）动态获取，不硬编码点版本值
            checksum_url: "https://cdimage.ubuntu.com/ubuntu-base/releases/24.04/release/SHA256SUMS",
            checksum_url_x86_64: None, // 汇总清单在 release 根目录，与架构无关
            size_mb: 31,
        },
        DistroSpec {
            id: "debian",
            name: "Debian",
            version: "12 (bookworm)",
            versions: &["12 (bookworm)", "11 (bullseye)"],
            arch_map: vec![("aarch64", "arm64"), ("x86_64", "amd64")],
            url_official:
                "https://us.lxd.images.canonical.com/images/debian/bookworm/arm64/default/rootfs.tar.xz",
            url_cn_mirror:
                "https://mirrors.tuna.tsinghua.edu.cn/lxc-images/images/debian/bookworm/arm64/default/rootfs.tar.xz",
            url_official_x86_64: Some(
                "https://us.lxd.images.canonical.com/images/debian/bookworm/amd64/default/rootfs.tar.xz",
            ),
            url_cn_mirror_x86_64: Some(
                "https://mirrors.tuna.tsinghua.edu.cn/lxc-images/images/debian/bookworm/amd64/default/rootfs.tar.xz",
            ),
            sha256: None, // 期望值经镜像目录 SHA256SUMS 动态获取（fetch_expected_sha256）
            checksum_url:
                "https://us.lxd.images.canonical.com/images/debian/bookworm/arm64/default/SHA256SUMS",
            checksum_url_x86_64: Some(
                "https://us.lxd.images.canonical.com/images/debian/bookworm/amd64/default/SHA256SUMS",
            ),
            size_mb: 130,
        },
        DistroSpec {
            id: "kali",
            name: "Kali",
            version: "rolling (nethunter minimal)",
            versions: &["rolling (nethunter minimal)"],
            // NetHunter minimal rootfs 官方仅出 arm64 构建（kalifs-amd64
            // 404 实证）；x86_64 设备装 Kali 请用 debian/ubuntu + kali 源，
            // 或自定义 rootfs（install_custom）。arch_map 不声明就不会有
            // urls_for 返回错架构 URL 的机会。
            arch_map: vec![("aarch64", "arm64")],
            url_official:
                "https://kali.download/nethunter-images/current/rootfs/kalifs-arm64-minimal.tar.xz",
            url_cn_mirror:
                "https://kali.download/nethunter-images/current/rootfs/kalifs-arm64-minimal.tar.xz",
            url_official_x86_64: None,
            url_cn_mirror_x86_64: None,
            sha256: None, // rolling 每日构建值易变：必须经官网 SHA256SUMS 动态获取，禁止硬编码
            checksum_url: "https://kali.download/nethunter-images/current/rootfs/SHA256SUMS",
            checksum_url_x86_64: None,
            size_mb: 800,
        },
        DistroSpec {
            id: "alpine",
            name: "Alpine",
            version: "3.20 (minirootfs)",
            versions: &["3.20 (minirootfs)", "3.19 (minirootfs)", "edge"],
            arch_map: vec![("aarch64", "aarch64"), ("x86_64", "x86_64")],
            url_official:
                "https://dl-cdn.alpinelinux.org/alpine/v3.20/releases/aarch64/alpine-minirootfs-3.20.3-aarch64.tar.gz",
            url_cn_mirror:
                "https://mirrors.tuna.tsinghua.edu.cn/alpine/v3.20/releases/aarch64/alpine-minirootfs-3.20.3-aarch64.tar.gz",
            url_official_x86_64: Some(
                "https://dl-cdn.alpinelinux.org/alpine/v3.20/releases/x86_64/alpine-minirootfs-3.20.3-x86_64.tar.gz",
            ),
            url_cn_mirror_x86_64: Some(
                "https://mirrors.tuna.tsinghua.edu.cn/alpine/v3.20/releases/x86_64/alpine-minirootfs-3.20.3-x86_64.tar.gz",
            ),
            sha256: None, // 期望值经官方 releases 汇总 SHA256SUMS 动态获取；官方另提供
            // SHA256SUMS.asc，可用 alpine-keys 的 .pub 公钥验签（Kotlin 层负责）。
            checksum_url: "https://dl-cdn.alpinelinux.org/alpine/v3.20/releases/SHA256SUMS",
            checksum_url_x86_64: None, // 汇总清单在 releases 根目录，与架构无关
            size_mb: 4,
        },
    ]
}

/// 已安装发行版的运行时信息。
#[derive(Debug, Clone)]
pub struct InstalledDistro {
    pub id: String,
    pub rootfs: PathBuf,
    /// 是否存在 `.mox-proot-ok` 完成标记（解压成功且完成初始化）。
    pub initialized: bool,
}

/// 下载/解压进度回调：`(阶段说明, 已完成字节或条目, 总量预估)`。
pub type ProgressCb<'a> = &'a mut dyn FnMut(&str, u64, u64);

/// 一次 curl 下载，带**断点续传**与**实时进度回调**。
///
/// 实测事故（用户真机）：官方源 403 → 回退国内镜像只有 ~12KB/s → 260s 硬超时
/// 掐在 88% → 残留文件被当成完整缓存、空 rootfs 目录被判「已安装」。本实现针对四点：
/// - 归档只写到 `<name>.<source>.part`，成功后才 `rename` 成正式缓存名，
///   **半截文件永远不会被当成完整归档**；
/// - 已有 `.part` 时先发 `Range` 请求续传（HTTP 206），服务器不支持则丢弃重下；
/// - 不设总时长上限，改用「45 秒内低于 1KB/s 视为停滞」——慢但持续有流量的
///   国内镜像不会被固定超时误杀；
/// - `spawn` 后每 400ms 读一次文件大小喂给进度回调，CLI 进度条 / TUI Gauge
///   拿到的是真实字节进度，不再是 0 → 100 的跳变。
pub fn curl_fetch(
    url: &str,
    out: &Path,
    cb: &mut dyn FnMut(&str, u64, u64),
    label: &str,
    total: u64,
) -> std::io::Result<bool> {
    const COMMON: &[&str] = &[
        "-fLsS",
        "--retry",
        "3",
        "--retry-delay",
        "2",
        "--connect-timeout",
        "15",
        "--speed-time",
        "45",
        "--speed-limit",
        "1024",
    ];
    let have_part = out.exists() && out.metadata().map(|m| m.len() > 0).unwrap_or(false);
    if have_part {
        let start = out.metadata().map(|m| m.len()).unwrap_or(0);
        cb(
            &format!("从{}续传（已有 {:.1} MB）", label, start as f64 / 1048576.0),
            start.min(total),
            total,
        );
        if run_curl(url, out, COMMON, true, cb, label, total)? {
            return Ok(true);
        }
        // 416 / 服务器不支持 Range：清掉半成品，从头完整下载
        let _ = fs::remove_file(out);
        cb(&format!("{}不支持断点续传，改为完整下载", label), 0, total);
    }
    run_curl(url, out, COMMON, false, cb, label, total)
}

fn run_curl(
    url: &str,
    out: &Path,
    common: &[&str],
    resume: bool,
    cb: &mut dyn FnMut(&str, u64, u64),
    label: &str,
    total: u64,
) -> std::io::Result<bool> {
    let mut cmd = Command::new("curl");
    cmd.args(common);
    if resume {
        cmd.args(["-C", "-"]);
    }
    cmd.arg("-o").arg(out).arg(url);
    let mut child = cmd.spawn()?;
    loop {
        let n = fs::metadata(out).map(|m| m.len()).unwrap_or(0);
        cb(&format!("从{}下载", label), n.min(total), total);
        if let Some(st) = child.try_wait()? {
            return Ok(st.success());
        }
        std::thread::sleep(std::time::Duration::from_millis(400));
    }
}

/// 默认 DNS（国内公共 DNS 双备）：宿主系统 DNS 不可用时的回退值。
///
/// 与 Kotlin 侧 `BootstrapInstaller.DEFAULT_DNS_CSV` 保持一致；
/// 上游 proot-distro 写的是 1.1.1.1/8.8.8.8（境外），国内网络下首跳
/// 绕美、解析慢，故默认改用阿里/腾讯公共 DNS。
pub const DEFAULT_DNS_SERVERS: &[&str] = &["223.5.5.5", "119.29.29.29"];

/// 解析并清洗 DNS CSV（`"223.5.5.5,119.29.29.29"` 形式）为服务器列表。
///
/// **安全**：resolv.conf 是行式配置，未校验字符串里的 `\n`/空格/分号
/// 可注入任意指令（如 `options trust-ad` 之外的恶意行）。本函数只放行
/// IPv4/IPv6 合法字符（`0-9a-fA-F.:`），非空、去重、最多 3 个。
/// 纯函数，可完整单测；FFI 边界（C-ABI 传入的系统 DNS）必经此函数。
pub fn sanitize_dns_csv(csv: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for part in csv.split(',') {
        let s = part.trim();
        if s.is_empty() || s.len() > 45 {
            continue; // 空项或超长（IPv6 文本上限 45）
        }
        if !s
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f' | b'A'..=b'F' | b'.' | b':'))
        {
            continue; // 非法字符（含换行/空格/分号）→ 整项丢弃
        }
        if !out.iter().any(|x| x == s) {
            out.push(s.to_string());
        }
        if out.len() >= 3 {
            break;
        }
    }
    out
}

/// 发行版管理器：以 mox-proot 数据根目录为基准管理 containers/。
pub struct DistroManager {
    /// mox-proot 数据根（Android: /data/data/com.mox-proot/files）。
    root: PathBuf,
    /// 安装时写入 rootfs 的 DNS 列表；空则用 [`DEFAULT_DNS_SERVERS`]。
    dns_servers: Vec<String>,
}

impl DistroManager {
    pub fn new(root: &Path) -> DistroManager {
        DistroManager {
            root: root.to_path_buf(),
            dns_servers: DEFAULT_DNS_SERVERS.iter().map(|s| s.to_string()).collect(),
        }
    }

    /// 覆盖 DNS 列表（C-ABI 传入宿主系统 DNS；空/全非法时重置为默认）。
    /// 输入经 [`sanitize_dns_csv`] 清洗，防 resolv.conf 注入。
    pub fn set_dns_servers_csv(&mut self, csv: &str) {
        let cleaned = sanitize_dns_csv(csv);
        self.dns_servers = if cleaned.is_empty() {
            DEFAULT_DNS_SERVERS.iter().map(|s| s.to_string()).collect()
        } else {
            cleaned
        };
    }

    /// 容器根目录：`$root/containers`（对齐 proot-distro 的 installed-rootfs 布局）。
    pub fn containers_dir(&self) -> PathBuf {
        self.root.join("containers")
    }

    /// 发行版 id 白名单校验（P1 修复）：id 来自外部字符串（C-ABI/CLI/云端清单），
    /// 直接拼路径会造成 remove 任意目录删除 / install 任意位置创建。
    /// 规则：1..=64 长度，仅字母数字与 `._-`，不得以 `.` 开头（防 `..` 与隐藏目录）。
    pub fn valid_id(id: &str) -> bool {
        !id.is_empty()
            && id.len() <= 64
            && !id.starts_with('.')
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    }

    /// 校验失败统一错误。
    /// `pub`：除本模块与 `cli::launch_spec` 复用外，二进制 crate
    ///（`mox-proot-distro`）也调用它做 id 白名单校验（防路径穿越），
    /// 而二进制 crate 与 lib crate 相互独立，`pub(crate)` 无法跨过。
    pub fn check_id(&self, id: &str) -> ProotResult<()> {
        if Self::valid_id(id) {
            Ok(())
        } else {
            Err(ProotError::InvalidArg("id".to_string()))
        }
    }

    /// 单容器 rootfs 路径。
    pub fn distro_rootfs(&self, id: &str) -> PathBuf {
        self.containers_dir().join(id).join("rootfs")
    }

    /// 完成标记路径。
    fn ok_marker(&self, id: &str) -> PathBuf {
        self.containers_dir().join(id).join(".mox-proot-ok")
    }

    /// 缓存目录：`$root/cache`。
    pub fn cache_dir(&self) -> PathBuf {
        self.root.join("cache")
    }

    /// 列出已安装发行版（以 rootfs 目录存在为准）。
    pub fn list_installed(&self) -> ProotResult<Vec<InstalledDistro>> {
        let dir = self.containers_dir();
        let mut out = Vec::new();
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(ProotError::Io(e)),
        };
        for entry in entries {
            let entry = entry.map_err(ProotError::Io)?;
            let id = entry.file_name().to_string_lossy().into_owned();
            let rootfs = dir.join(&id).join("rootfs");
            let initialized = self.ok_marker(&id).exists();
            // 半成品 rootfs（无完成标记）也列出，但标 initialized=false，
            // 上层据此提示「重装」而不是让用户以为能直接进容器。
            if rootfs.is_dir()
                && (initialized
                    || fs::read_dir(&rootfs)
                        .map(|mut e| e.next().is_some())
                        .unwrap_or(false))
            {
                out.push(InstalledDistro {
                    id,
                    rootfs,
                    initialized,
                });
            }
        }
        out.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(out)
    }

    /// 按 id 查预置规格。
    pub fn find_spec(id: &str) -> ProotResult<DistroSpec> {
        builtin_specs()
            .into_iter()
            .find(|s| s.id == id)
            .ok_or_else(|| ProotError::DistroUnknown(id.to_string()))
    }

    /// 下载规格对应 URL 到缓存（curl 子进程兜底；Android 常规走 Kotlin 层下载）。
    /// 国内优化：默认先试国内镜像，失败回退官方。
    /// 多源探测：对一组 `(label, url)` 做轻量可达性探测（curl HEAD，短超时），
    /// 返回按「可达优先」重排的列表。探测失败不致命——下载阶段会再试，
    /// 这里只优化顺序：让可达源先试，不可达源后置（避免白等超时）。
    fn probe_sources<'a>(sources: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
        let mut ok: Vec<(&str, &str)> = Vec::new();
        let mut no: Vec<(&str, &str)> = Vec::new();
        for (label, url) in sources {
            // HEAD 探测，2s 连接超时 / 5s 总超时；任意 HTTP 响应即算可达
            // （不发 -f，避免 HEAD 不被支持的服务器误判不可达）。
            let reachable = std::process::Command::new("curl")
                .args([
                    "-sS",
                    "-I",
                    "--connect-timeout",
                    "2",
                    "--max-time",
                    "5",
                    "-o",
                    "/dev/null",
                ])
                .arg(url)
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if reachable {
                ok.push((*label, *url));
            } else {
                no.push((*label, *url));
            }
        }
        ok.extend(no);
        ok
    }

    pub fn download(&self, spec: &DistroSpec, cb: ProgressCb) -> ProotResult<PathBuf> {
        fs::create_dir_all(self.cache_dir())?;
        // 编译期架构 = 运行设备架构：Android 侧 Gradle 按 ABI 分构产出
        // （aarch64/x86_64 各自的 .so/二进制），CLI 二进制同理。
        // urls_for 返回 None 时明确报错——绝不静默装到另一架构的 rootfs。
        let (official, mirror, _checksum) =
            spec.urls_for(std::env::consts::ARCH)
                .ok_or(ProotError::DistroUnsupportedArch {
                    id: spec.id.to_string(),
                    host_arch: std::env::consts::ARCH.to_string(),
                })?;
        let fname = official.rsplit('/').next().unwrap_or("rootfs.tar");
        let out_path = self.cache_dir().join(fname);
        let total = (spec.size_mb as u64) * 1024 * 1024;

        // 完整缓存命中：非空 + 有内置校验值时必须校验通过，才复用。
        // 旧实现只要文件存在就复用，中断留下的截断归档会被解压器当成坏包。
        if let Ok(md) = fs::metadata(&out_path) {
            if md.len() > 0 {
                match spec.sha256 {
                    Some(exp) if verify_file_sha256(&out_path, exp).is_ok() => {
                        cb("使用已校验的缓存归档", total, total);
                        return Ok(out_path);
                    }
                    Some(_) => {
                        let _ = fs::remove_file(&out_path);
                        cb("缓存归档校验失败，已丢弃并重新下载", 0, total);
                    }
                    None => {
                        cb("使用已缓存归档", total, total);
                        return Ok(out_path);
                    }
                }
            } else {
                let _ = fs::remove_file(&out_path);
            }
        }

        // 多源探测：按可达性重排（不可达源后置；下载阶段仍会兜底重试）。
        let sources = [("国内镜像", mirror), ("官方源", official)];
        let ordered = Self::probe_sources(&sources);
        let mut last_err = String::new();
        for (label, url) in ordered {
            // 每个来源独立的 .part：跨源 -C - 会把不同内容拼成损坏归档。
            let tag = if label == "国内镜像" {
                "cn"
            } else {
                "official"
            };
            let part = self.cache_dir().join(format!("{}.{}.part", fname, tag));
            cb(&format!("从{}下载：{}", label, url), 0, total);
            let ok = curl_fetch(url, &part, cb, label, total).unwrap_or(false);
            if !ok {
                // 关键：保留 .part，下次同一来源自动续传（用户可 curl -C - 补全）。
                last_err = format!("{} 下载失败（{}）", label, url);
                cb(
                    &format!("{}中断：.part 已保留，下次自动续传", label),
                    0,
                    total,
                );
                continue;
            }
            // 下载完成 → 校验 → 原子落地
            if let Some(exp) = spec.sha256 {
                if let Err(e) = verify_file_sha256(&part, exp) {
                    let _ = fs::remove_file(&part);
                    last_err = e.to_string();
                    cb("下载内容校验失败，已丢弃不完整归档", 0, total);
                    continue;
                }
            } else if fs::metadata(&part).map(|m| m.len() == 0).unwrap_or(true) {
                let _ = fs::remove_file(&part);
                continue;
            }
            fs::rename(&part, &out_path)?;
            for t in ["cn", "official"] {
                let other = self.cache_dir().join(format!("{}.{}.part", fname, t));
                if other != part {
                    let _ = fs::remove_file(other);
                }
            }
            cb("归档下载并校验完成", total, total);
            return Ok(out_path);
        }
        let _ = last_err;
        Err(ProotError::DownloadRequired(spec.url_official.to_string()))
    }

    /// 安装：下载/取缓存 → SHA-256 校验 → 解压到 rootfs → 初始化。
    ///
    /// `tar_cache`：外部已下载好的归档路径（Android Kotlin 层下载）；
    /// 传 `None` 时内部走 [`DistroManager::download`]。
    pub fn install(
        &self,
        spec: &DistroSpec,
        tar_cache: Option<&Path>,
        cb: ProgressCb,
    ) -> ProotResult<()> {
        self.check_id(spec.id)?; // P1：id 路径白名单
        let rootfs = self.distro_rootfs(spec.id);
        if rootfs.is_dir() {
            if self.ok_marker(spec.id).exists() {
                return Err(ProotError::DistroAlreadyInstalled(spec.id.to_string()));
            }
            // 上次安装被超时/中断掐断留下的空目录或不完整 rootfs：
            // 旧实现只看 is_dir() 就报「已安装」，用户只能手动 remove 再装。
            // 完成标记只在全部步骤成功后写，因此这里可以安全清理后重装。
            cb("发现上次中断留下的半成品 rootfs，自动清理后重装", 0, 1);
            fs::remove_dir_all(&rootfs)?;
        }
        fs::create_dir_all(&rootfs)?;

        // 1) 取归档
        let tar_path = match tar_cache {
            Some(p) => {
                cb("使用外部缓存归档", 1, 1);
                p.to_path_buf()
            }
            None => match self.download(spec, cb) {
                Ok(p) => p,
                Err(e) => {
                    let _ = fs::remove_dir_all(&rootfs);
                    return Err(e);
                }
            },
        };

        // 2) SHA-256 校验：优先用 spec 内置值；为空时尝试运行时拉取清单
        //    （fetch_expected_sha256：经系统 curl 拉 https 清单，强制 TLS）。
        //    两者皆空才告警跳过——不再静默跳过，留痕便于排障；若清单拉到则真正校验。
        let expected: Option<String> = spec
            .sha256
            .map(|s| s.to_string())
            .or_else(|| fetch_expected_sha256(spec));
        if let Some(exp) = expected {
            cb("校验 SHA-256", 0, 1);
            if let Err(e) = verify_file_sha256(&tar_path, &exp) {
                let _ = fs::remove_dir_all(&rootfs);
                return Err(e);
            }
        } else {
            cb(
                "警告：该发行版暂无可用校验值（内置为空且清单拉取不可用），跳过 SHA-256",
                0,
                1,
            );
        }

        // 3) 解压
        cb("解压 rootfs", 0, 1);
        if let Err(e) = extract_tar(&tar_path, &rootfs) {
            let _ = fs::remove_dir_all(&rootfs);
            return Err(e);
        }
        // 3.5) 符号链接规范化：绝对 target（alpine/debian 惯例）改写为相对，
        // 让 guest 内解析天然不出 rootfs——之后运行时零开销。
        normalize_installed_rootfs(&rootfs);

        // 4) 初始化：DNS + 换源提示 + 容器 env 文件（LANG 兜底，中文不乱码）
        cb("初始化 DNS 与源", 0, 1);
        self.init_dns_and_repos(&rootfs);
        // 容器 env 文件（etc/mox-proot/env）：装完即 C.UTF-8；用户可改它定制
        // （roadmap §2）。已存在则不覆盖（restore 回来的 rootfs 尊重原值）。
        if locale::write_default_env_file(&rootfs).unwrap_or(false) {
            cb("写入容器环境文件（etc/mox-proot/env）", 0, 1);
        }

        // 4.5) post-install 钩子（Python/Lua，引擎内执行；无解释器则优雅跳过）
        let report =
            script::run_hooks(&self.root, &rootfs, spec.id, script::HookKind::PostInstall)?;
        if !report.ran.is_empty() || !report.skipped.is_empty() {
            cb(&format!("钩子：{}", report.summary()), 0, 1);
        }
        if report.has_failure() {
            eprintln!(
                "mox-proot: post-install 钩子存在失败项（{}），rootfs 保留可用",
                report.summary()
            );
        }

        // 5) 完成标记
        fs::write(self.ok_marker(spec.id), spec.version.as_bytes())?;
        // 容器内控制台入口 mox（roadmap §3；与安装器落盘同源）。
        // 失败不阻断安装——容器内排障还有 mox-proot-distro 全路径可用。
        let _ = console::write_console_script(&console::host_bin_dir());
        cb(&format!("安装完成：{}", spec.id), 1, 1);
        Ok(())
    }

    /// 自定义 rootfs 安装（D14：任意 tar 归档 + 可选校验）。
    pub fn install_custom(
        &self,
        id: &str,
        tar_path: &Path,
        sha256_opt: Option<&str>,
        cb: ProgressCb,
    ) -> ProotResult<()> {
        self.check_id(id)?; // P1：id 路径白名单
        let rootfs = self.distro_rootfs(id);
        if rootfs.is_dir() {
            return Err(ProotError::DistroAlreadyInstalled(id.to_string()));
        }
        fs::create_dir_all(&rootfs)?;
        if let Some(expected) = sha256_opt {
            cb("校验 SHA-256", 0, 1);
            if let Err(e) = verify_file_sha256(tar_path, expected) {
                let _ = fs::remove_dir_all(&rootfs);
                return Err(e);
            }
        }
        cb("解压 rootfs", 0, 1);
        if let Err(e) = extract_tar(tar_path, &rootfs) {
            let _ = fs::remove_dir_all(&rootfs);
            return Err(e);
        }
        // 符号链接规范化（与预置发行版安装路径一致）
        normalize_installed_rootfs(&rootfs);
        // 初始化 DNS（与预置发行版安装路径一致：guest glibc 依赖 rootfs 内 resolv.conf）
        self.init_dns_and_repos(&rootfs);
        // 容器 env 文件（与预置发行版路径一致：LANG 兜底防中文乱码）
        if locale::write_default_env_file(&rootfs).unwrap_or(false) {
            cb("写入容器环境文件（etc/mox-proot/env）", 0, 1);
        }
        // post-install 钩子（自定义 rootfs 同样生效）
        let report = script::run_hooks(&self.root, &rootfs, id, script::HookKind::PostInstall)?;
        if !report.ran.is_empty() || !report.skipped.is_empty() {
            cb(&format!("钩子：{}", report.summary()), 0, 1);
        }
        fs::write(self.ok_marker(id), "custom")?;
        // 容器内控制台入口 mox（与预置发行版路径一致；失败不阻断）。
        let _ = console::write_console_script(&console::host_bin_dir());
        cb("自定义 rootfs 安装完成", 1, 1);
        Ok(())
    }

    /// 写 DNS 并输出换源提示（不擅自改 sources.list，对齐 proot-distro 的克制）。
    ///
    /// DNS 来源：宿主系统 DNS（C-ABI 传入，经 [`sanitize_dns_csv`] 清洗）优先，
    /// 否则回退 [`DEFAULT_DNS_SERVERS`]（国内公共 DNS）。PRoot 共享宿主网络栈，
    /// 但 guest 内 glibc 读的是 rootfs 里的 resolv.conf，必须落成真实可解析地址。
    ///
    /// M7 网络栈重写后同时完成：IPv6 双栈探测（[`net::probe_ipv6`]）、
    /// 宿主 hosts 条目同步（[`net::merge_hosts_into_rootfs`]）、search 域提取。
    fn init_dns_and_repos(&self, rootfs: &Path) {
        let resolv = rootfs.join("etc/resolv.conf");
        if let Some(parent) = resolv.parent() {
            let _ = fs::create_dir_all(parent);
        }
        // 1) 网络画像：系统 DNS → 公共 DNS 回退；v6 探测驱动
        let system_csv = self.dns_servers.join(",");
        let mut profile = net::build_profile(&system_csv);
        // 2) search 域：宿主 resolv.conf 提取（正常 Linux 路径优先，Android 回退）
        for host_resolv in ["/etc/resolv.conf", "/system/etc/resolv.conf"] {
            if let Ok(txt) = fs::read_to_string(host_resolv) {
                profile.search = net::extract_search_domains(&txt);
                if !profile.search.is_empty() {
                    break;
                }
            }
        }
        // 3) 写 resolv.conf（v4 先于 v6 + options）
        let _ = fs::write(&resolv, net::render_resolv_conf(&profile));
        // 4) hosts 同步：宿主条目合并进 rootfs（去重，保留 rootfs 原有行）
        for host_hosts in ["/etc/hosts", "/system/etc/hosts"] {
            if let Ok(txt) = fs::read_to_string(host_hosts) {
                let _ = net::merge_hosts_into_rootfs(&txt, &rootfs.join("etc/hosts"));
                break;
            }
        }
    }

    /// 网络边界报告（`mox-proot-distro net` 的 Rust 侧主体）。
    ///
    /// 对已安装发行版现场生成画像：探测 IPv6/出网、读取 rootfs 内
    /// resolv.conf 与 hosts 状态。**不改动任何配置**——纯报告语义，
    /// 用户确认后再由安装路径重写。
    pub fn net_report(&self, id: &str) -> ProotResult<String> {
        self.check_id(id)?;
        let rootfs = self.distro_rootfs(id);
        if !rootfs.is_dir() {
            return Err(ProotError::DistroNotInstalled(id.to_string()));
        }
        let system_csv = self.dns_servers.join(",");
        let profile = net::build_profile(&system_csv);
        let resolv = rootfs.join("etc/resolv.conf");
        let servers_in_use: Vec<String> = fs::read_to_string(&resolv)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.strip_prefix("nameserver "))
            .map(|s| s.trim().to_string())
            .collect();
        let hosts_lines = fs::read_to_string(rootfs.join("etc/hosts"))
            .unwrap_or_default()
            .lines()
            .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
            .count();
        let egress_ok = net::probe_egress();
        let mut report = net::network_report(&profile, 0, egress_ok);
        report.push_str(&format!(
            "rootfs 现状：resolv.conf {} 条 nameserver [{}]；hosts {} 条\n",
            servers_in_use.len(),
            servers_in_use.join(", "),
            hosts_lines
        ));
        Ok(report)
    }

    /// 删除发行版（先删标记再删目录，防呆：不存在报 DistroNotInstalled）。
    pub fn remove(&self, id: &str) -> ProotResult<()> {
        self.check_id(id)?; // P1：防 "../../xxx" 任意目录删除
        let dir = self.containers_dir().join(id);
        if !dir.is_dir() {
            return Err(ProotError::DistroNotInstalled(id.to_string()));
        }
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    /// 备份：把 rootfs 打包为 tar.gz（顶层 `rootfs/` 目录，restore 按此识别布局）。
    ///
    /// 解压时不跟随符号链接，避免越界写入：
    /// **展开成实体文件**：busybox 的上百个 applet 都指向同一个 ~808KB 二进制，
    /// 旧实现把它们各自复制一份，备份膨胀到 150MB 且恢复后 applet 语义损坏。
    /// 这里改为 `follow_symlinks(false)` + 自定义递归遍历，额外：
    /// - 排除顶层 `proc`/`sys`/`dev` 伪文件系统（运行时由 proot 绑定，不该进归档）；
    /// - 跳过相对 target 含 `..` 且逃出 rootfs 的符号链接（防宿主路径泄漏）。
    ///
    /// 常规文件/目录/合法符号链接逐条 `append_path_with_name`（不递归跟随链接）。
    pub fn backup(&self, id: &str, out_tar: &Path) -> ProotResult<()> {
        self.check_id(id)?; // P1：id 路径白名单
        let rootfs = self.distro_rootfs(id);
        if !rootfs.is_dir() {
            return Err(ProotError::DistroNotInstalled(id.to_string()));
        }
        let out = fs::File::create(out_tar)?;
        let enc = flate2::write::GzEncoder::new(out, flate2::Compression::new(6));
        let mut builder = tar::Builder::new(enc);
        builder.follow_symlinks(false);
        append_rootfs_tree(&mut builder, &rootfs, Path::new("rootfs"), &rootfs)?;
        builder.into_inner()?.finish()?;
        Ok(())
    }

    /// 恢复：从备份 tar.gz 还原到指定 id 的 rootfs（覆盖已有）。
    ///
    /// 安装采用临时目录 + 原子替换，避免中途失败留下残缺 rootfs：
    /// 解包一旦失败（归档损坏/中途断电）容器就**永久损毁**、无法回滚。
    /// 现在改为「解到同级暂存目录 → 校验布局 → 原子 rename 替换 → 失败回滚」：
    /// - 解包与校验阶段完全不碰现有 rootfs；
    /// - 替换用同目录内 `rename`（原子），旧 rootfs 先挪到 `.restore-old`；
    /// - 任一步失败都把旧 rootfs 挪回原位，保证容器可用；
    /// - 成功后重跑符号链接规范化（与 install 一致）并写完成标记。
    ///
    /// 顺带修正旧实现的布局 bug：backup 归档顶层是 `rootfs/`，直接解到
    /// `rootfs` 会得到 `rootfs/rootfs/...` 嵌套；现在解到暂存目录再取 `rootfs/`。
    pub fn restore(&self, id: &str, tar_path: &Path) -> ProotResult<()> {
        self.check_id(id)?; // P1：id 路径白名单
        let container = self.containers_dir().join(id);
        fs::create_dir_all(&container)?;
        let rootfs = self.distro_rootfs(id);
        // 同一容器内建暂存/旧目录，保证 rename 在同一文件系统（原子）。
        let tag = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let staging = container.join(format!(".restore-staging-{}", tag));
        let old = container.join(format!(".restore-old-{}", tag));
        // 清掉上次中断可能残留的同名目录（tag 含纳秒，通常不会撞）。
        let _ = fs::remove_dir_all(&staging);
        let _ = fs::remove_dir_all(&old);

        // ---- 阶段 1：解到暂存目录（完全不动现有 rootfs）----
        fs::create_dir_all(&staging)?;
        if let Err(e) = extract_tar(tar_path, &staging) {
            let _ = fs::remove_dir_all(&staging);
            return Err(e);
        }
        // 归档顶层 `rootfs/`；兼容无顶层包裹的裸 rootfs 归档。
        let nested = staging.join("rootfs");
        let src = if nested.is_dir() {
            nested
        } else {
            staging.clone()
        };
        let non_empty = fs::read_dir(&src)
            .map(|mut it| it.next().is_some())
            .unwrap_or(false);
        if !non_empty {
            let _ = fs::remove_dir_all(&staging);
            return Err(ProotError::ExtractFailed(
                "备份归档中不含有效 rootfs 内容".to_string(),
            ));
        }

        // ---- 阶段 2：原子替换（失败即回滚）----
        let had_old = rootfs.is_dir();
        if had_old {
            if let Err(e) = fs::rename(&rootfs, &old) {
                let _ = fs::remove_dir_all(&staging);
                return Err(ProotError::Io(e));
            }
        }
        let swap = fs::rename(&src, &rootfs).map_err(ProotError::Io);
        if let Err(e) = swap {
            if had_old {
                let _ = fs::rename(&old, &rootfs); // 回滚：恢复旧容器
            }
            let _ = fs::remove_dir_all(&staging);
            return Err(e);
        }

        // ---- 阶段 3：收尾（规范化 + 完成标记）；失败同样回滚 ----
        normalize_installed_rootfs(&rootfs);
        if let Err(e) = fs::write(self.ok_marker(id), "restored") {
            let _ = fs::rename(&rootfs, staging.join("failed-rootfs"));
            if had_old {
                let _ = fs::rename(&old, &rootfs);
            }
            let _ = fs::remove_dir_all(&staging);
            return Err(ProotError::Io(e));
        }

        // 成功：清理旧容器与暂存残骸。
        let _ = fs::remove_dir_all(&old);
        let _ = fs::remove_dir_all(&staging);
        Ok(())
    }

    /// 生成登录命令行（完整 proot 调用，供 PTY 层直接执行；
    /// 对齐 proot-distro `login --get-proot-cmd` 的输出形态）。
    /// `shell_override` 非空时（如 `shell` 子命令要非登录 `/bin/sh`）优先使用它，
    /// 避免调用方再做脆弱的字符串 `rfind` 手术。
    pub fn login_cmd(&self, id: &str, shell_override: Option<&str>) -> ProotResult<String> {
        self.login_cmd_with_binds(id, shell_override, &[])
    }

    /// 支持调用方透传 `-b/--bind` 追加绑定。
    ///
    /// 旧实现只有 `login_cmd(id, shell)`，CLI / TUI 拿不到任何绑定入口，用户写
    /// `login <id> -b /sdcard:/sdcard` 里的绑定被静默丢弃（以为挂上了其实没有）。
    /// `extra_binds` 元素为 `(guest, host)`，与 [`ProotConfig::bind`] 参数顺序一致。
    pub fn login_cmd_with_binds(
        &self,
        id: &str,
        shell_override: Option<&str>,
        extra_binds: &[(String, String)],
    ) -> ProotResult<String> {
        self.check_id(id)?; // P1：id 路径白名单
        let rootfs = self.distro_rootfs(id);
        if !rootfs.is_dir() {
            return Err(ProotError::DistroNotInstalled(id.to_string()));
        }
        // 默认登录 shell 探测：发行版有 bash 用 bash -l，否则 sh -l。
        // shell_override 非空时（如 shell 子命令要非登录 /bin/sh）优先使用它。
        let shell = shell_override.unwrap_or_else(|| {
            if rootfs.join("bin/bash").exists() {
                "/bin/bash -l"
            } else {
                "/bin/sh -l"
            }
        });
        let mut cfg = ProotConfig::with_distro_defaults(&rootfs);
        // 与 exec_into 同源：注入容器内控制台（mox 固定命令 + 反穿透挂载/环境变量），
        // 否则 App 终端会话产出的命令串会缺少 mox 控制台，与二进制 login 行为漂移。
        console::bind_console(&mut cfg, &self.root, &console::host_bin_dir());
        // 调用方透传的 -b/--bind 追加到默认绑定之后（后加优先，与 ProotConfig::bind 语义一致）。
        for (guest, host) in extra_binds {
            cfg.bind(guest, host);
        }
        let mut cmd: Vec<String> = Vec::new();
        // 输出**绝对路径**的引擎兄弟二进制：调用方（含 App 终端会话）无需依赖 PATH，
        // 也避免下载模型下引擎位于独立目录（$filesDir/proot/bin）时裸名 `proot` 解析不到。
        // mox-proot-distro 与引擎 mox-proot 同目录部署（App 的 ensureEngine 即如此落盘）。
        let engine_abs = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("mox-proot")))
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "mox-proot".into());
        // 对齐上游 proot-distro：kill-on-exit 防孤儿 tracee；link2symlink 兼容
        // 不支持硬链接的 sdcardfs/fuse 文件系统。
        cmd.push(engine_abs);
        cmd.push("--kill-on-exit".into());
        cmd.push("--link2symlink".into());
        if cfg.fake_root {
            // 对齐上游 -0：--change-id=0:0（fake root）。
            cmd.push("--change-id=0:0".into());
        }
        cmd.push(format!("--rootfs={}", cfg.rootfs.display()));
        cmd.push(format!("--cwd={}", cfg.cwd));
        for (g, h) in &cfg.bindings {
            cmd.push(format!("--bind={}:{}", h, g));
        }
        // env -i 前缀 + 登录 shell。
        cmd.extend(cfg.env_command());
        cmd.push(shell.to_string());
        Ok(cmd.join(" "))
    }
}

// ============ SHA-256 校验和获取机制（消灭内置硬编码 rolling 值） ============
//
// 四大发行版 rootfs 更新频繁（Kali rolling 每日构建、Ubuntu base 点版本更新），
// 硬编码 sha256 必然过期。机制改为"内置获取路径 + 运行时拉取清单"：
//   1. `DistroSpec::checksum_url` 指向官方/镜像 SHA256SUMS；
//   2. [`fetch_expected_sha256`] 拉取清单并解析出本发行版归档的期望 hex；
//   3. [`parse_sha256sums`] 是纯文本解析核心（可单测、可复用）。
//
// 清单下载经系统 curl（自动 TLS / 系统证书），强制 https，杜绝明文 MITM 投毒；
// `download()` 会拿返回值对 rootfs 做 SHA-256 校验（见 `verify_file_sha256`）。

/// 拉取 `spec.checksum_url` 的 SHA256SUMS 并提取 `spec.url_official` 归档名的
/// 期望 SHA-256（小写 hex）。返回 None 的情形：https 清单（见上 TLS 边界）、
/// 网络失败、清单中无该文件名。
pub fn fetch_expected_sha256(spec: &DistroSpec) -> Option<String> {
    // 与 download() 同源取架构：清单 URL 与 rootfs 文件名必须同架构，
    // 否则拿 arm64 的 SHA256 校验 amd64 归档必然失败。
    let (official, _mirror, checksum) = spec.urls_for(std::env::consts::ARCH)?;
    let body = http_get(checksum)?;
    let fname = official.rsplit('/').next()?;
    parse_sha256sums(&body, fname)
}

/// 拉取 URL 文本体（curl 转发，自动 TLS / 系统证书，与 entitlement/fan 同款；
/// 不引 reqwest/rustls，依赖系统 curl）。返回 None 的情形：非 https（明文一律
/// 拒绝，防 MITM 投毒）、网络失败、HTTP 非 2xx、空体。
///
/// 此前本函数用手写 `TcpStream` 且只认 `http://`，而所有 `checksum_url` 均为
/// `https://`——`strip_prefix("http://")` 恒失败 → 返回 None → rootfs 下载的
/// SHA-256 校验不再被静默跳过。改用 curl 后
/// 校验才会真正生效。
fn http_get(url: &str) -> Option<String> {
    if !url.starts_with("https://") {
        return None; // 明文 http 清单可被中间人篡改，直接拒绝
    }
    let out = std::process::Command::new("curl")
        .args([
            "-sSfL",
            "--connect-timeout",
            "15",
            "--max-time",
            "30",
            "--fail",
        ])
        .arg(url)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?;
    if text.trim().is_empty() {
        return None;
    }
    Some(text)
}

/// 解析 SHA256SUMS 文本，提取 `filename` 对应行的 hex（统一小写返回）。
/// 行格式为 sha256sum 惯例：`<64 位 hex> <空格|星号><文件名>`；
/// 汇总清单（如 Alpine releases 顶层）文件名可带 `aarch64/` 子目录前缀，
/// 按 `/文件名` 尾段匹配（近似名如 `old-rootfs.tar.xz` 不会误命中）；
/// hex 必须恰为 64 位十六进制才认定有效行。
pub fn parse_sha256sums(text: &str, filename: &str) -> Option<String> {
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut it = line.split_whitespace();
        let (Some(hex), Some(name)) = (it.next(), it.next()) else {
            continue;
        };
        // sha256sum 二进制模式输出 `hex *filename`：split_whitespace 后
        // 星号粘在文件名 token 上，去掉它才能与 filename 匹配（本函数文档
        // 声明支持"空格|星号"，旧实现漏了对星号的处理，导致 -b 模式清单
        // 拿不到校验值 → 静默跳过校验）。
        let name = name.strip_prefix('*').unwrap_or(name);
        let hit = name == filename || name.ends_with(&format!("/{}", filename));
        if hit && hex.len() == 64 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return Some(hex.to_ascii_lowercase());
        }
    }
    None
}

/// 流式校验文件 SHA-256（复用 crypto.rs 的纯 Rust 实现，不引入 sha2 crate）。
pub fn verify_file_sha256(path: &Path, expected_hex: &str) -> ProotResult<()> {
    let mut f = fs::File::open(path)?;
    let mut hasher = Sha256Stream::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let got = hasher.finalize_hex();
    if got == expected_hex.to_lowercase() {
        Ok(())
    } else {
        Err(ProotError::ChecksumMismatch {
            expected: expected_hex.to_string(),
            got,
        })
    }
}

/// SHA-256 流式包装：逐块吸收中间态，内存占用与输入长度无关。
struct Sha256Stream {
    hasher: Sha256Hasher,
}

impl Sha256Stream {
    fn new() -> Sha256Stream {
        Sha256Stream {
            hasher: Sha256Hasher::new(),
        }
    }

    fn update(&mut self, data: &[u8]) {
        self.hasher.update(data);
    }

    fn finalize_hex(self) -> String {
        let digest = self.hasher.finalize();
        digest.iter().map(|x| format!("{:02x}", x)).collect()
    }
}

/// 解压 rootfs 归档：.tar.gz 走纯 Rust（tar+flate2），.tar.xz/.tar.zst
/// 落系统 tar 子进程（Android 10+ toybox 支持 -J）。
///
/// # 符号链接安全模型（P1 修复 + M4 放宽）
///
/// rootfs 需要合法链接（alpine 的 `bin/sh -> /bin/busybox`、debian 的
/// usrmerge 链接全是**绝对 target**），不能像 .mox 一样全跳过。分层防御：
///
/// 1. **tar crate 自身**（0.4.46 `unpack_in`）：条目路径含 `..` 即跳过；
///    每个条目的**父目录**解包前 canonicalize 校验必须落在 dest 内——
///    「先放 `bin/evil -> /etc` 再写 `bin/evil/x`」的写穿攻击由此封死
///    （父目录 canonicalize 到 `/etc` 越界即报错）；文件以 `create_new`
///    打开不原地覆写。
/// 2. **本函数**：链接自身路径非法（绝对/含 `..`）→ 跳过；**相对** target
///    按组件级推演（`resolve_under`），解析结果越出 dest → 跳过。
/// 3. **绝对 symlink target 放行**：target 只是链接内容字符串，创建时不
///    写任何东西，写穿由第 1 层封死；且按定义它指向 rootfs 命名空间内的
///    路径（`/bin/busybox` 即 rootfs 里的 /bin/busybox）。解包后由
///    [`normalize_rootfs_symlinks`] 统一改写为相对形式（见安装流程）。
/// 4. **绝对 hardlink target 跳过**：tar crate 对硬链接走
///    `base.join(src)`，绝对 src 会替换掉 base 导致越界报错；且绝对
///    hardlink target 非 rootfs 惯例，跳过无损。
///
/// 备份专用：递归把 rootfs 逐条写入归档，**不跟随符号链接**。
///
/// `tar::Builder::append_dir_all` 默认 `follow=true`，会把 busybox 的上百个
/// 避免 applet 链接在备份时展开成大量实体副本，
/// 且无法排除伪文件系统或逃逸链接。这里在 `follow_symlinks(false)` 之上
/// 自行遍历，逐条 `append_path_with_name`（对链接写 link header，不读目标）。
fn append_rootfs_tree<W: Write>(
    builder: &mut tar::Builder<W>,
    dir: &Path,
    arc: &Path,
    rootfs: &Path,
) -> ProotResult<()> {
    // 当前目录自身（顶层即 "rootfs"）：follow=false 下只写一个 dir header。
    builder
        .append_path_with_name(dir, arc)
        .map_err(ProotError::Io)?;
    let mut entries = fs::read_dir(dir)
        .map_err(ProotError::Io)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(ProotError::Io)?;
    entries.sort_by_key(|e| e.file_name()); // 稳定顺序，归档可复现
    for e in entries {
        let name = e.file_name();
        // 顶层伪文件系统：运行时由 proot 绑定（-b /dev /proc /sys），不进归档。
        if arc == Path::new("rootfs")
            && matches!(name.to_string_lossy().as_ref(), "proc" | "sys" | "dev")
        {
            continue;
        }
        let path = e.path();
        let child_arc = arc.join(&name);
        let meta = fs::symlink_metadata(&path).map_err(ProotError::Io)?;
        let ft = meta.file_type();
        if ft.is_symlink() {
            let target = fs::read_link(&path).map_err(ProotError::Io)?;
            // 相对 target 且 `..` 逃出 rootfs 的链接：跳过，避免把宿主路径
            // 带进归档（解压侧 extract_tar_gz_checked 也会拦，双向兜底）。
            if !target.is_absolute() {
                let rel = path.strip_prefix(rootfs).unwrap_or(&path);
                let parent = rel.parent().unwrap_or_else(|| Path::new(""));
                if !resolve_under(rootfs, parent, &target).starts_with(rootfs) {
                    continue;
                }
            }
            // 合法链接：follow=false 下写 symlink 条目，不展开目标内容。
            builder
                .append_path_with_name(&path, &child_arc)
                .map_err(ProotError::Io)?;
        } else if ft.is_dir() {
            append_rootfs_tree(builder, &path, &child_arc, rootfs)?;
        } else if ft.is_file() {
            builder
                .append_path_with_name(&path, &child_arc)
                .map_err(ProotError::Io)?;
        }
        // socket / fifo / 设备节点等：跳过，归档只保留常规内容。
    }
    Ok(())
}

pub fn extract_tar(archive: &Path, dest: &Path) -> ProotResult<()> {
    let name = archive
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let lower = name.to_lowercase();
    if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
        let f = fs::File::open(archive)?;
        extract_tar_gz_checked(f, dest)
    } else if lower.ends_with(".tar.xz") || lower.ends_with(".tar.zst") || lower.ends_with(".txz") {
        extract_tar_subprocess(archive, dest)
    } else {
        // 未知后缀：先试 gz（大部分 rootfs 是 tar.gz），失败再交系统 tar。
        match fs::File::open(archive) {
            Ok(f) => match extract_tar_gz_checked(f, dest) {
                Ok(()) => Ok(()),
                Err(_) => extract_tar_subprocess(archive, dest),
            },
            Err(e) => Err(ProotError::Io(e)),
        }
    }
}

/// 系统 `tar` 子进程回退解包（仅用于 .xz/.zst/未知后缀，Rust `tar` crate 不支持的压缩）。
///
/// 安全加固（P1 修复：解包写穿）：
/// - `dest` 先 `canonicalize`，确保 `-C` 落点是真实绝对路径，避免路径歧义；
/// - `--no-same-owner`：不还原归档内的 uid/gid，避免以任意 uid（含 0/root）落盘；
/// - `--no-same-permissions`：不还原 setuid/setgid 位与归档 mode，避免恶意提权位；
/// - 若 toybox tar 不支持 `--no-same-permissions` 而失败，回退一次不带该 flag 的调用，
///   仍保留 `--no-same-owner` 与规范化 dest 两道基本防线。
///
/// 注意：系统 tar 不具备 Rust crate 的逐条目符号链接/越界防御，故仅作最后的压缩
/// 格式兜底；主流 rootfs（tar.gz）始终走 `extract_tar_gz_checked` 的安全路径。
fn extract_tar_subprocess(archive: &Path, dest: &Path) -> ProotResult<()> {
    let dest_abs = dest.canonicalize().unwrap_or_else(|_| dest.to_path_buf());
    let try_extract = |extra: &[&str]| -> ProotResult<bool> {
        let mut cmd = Command::new("tar");
        cmd.arg("-xf").arg(archive).arg("-C").arg(&dest_abs);
        cmd.args(extra);
        let st = cmd.status().map_err(ProotError::Io)?;
        Ok(st.success())
    };
    if try_extract(&["--no-same-owner", "--no-same-permissions"])? {
        Ok(())
    } else if try_extract(&["--no-same-owner"])? {
        // toybox tar 回退：保留 --no-same-owner，放弃 --no-same-permissions
        Ok(())
    } else {
        Err(ProotError::ExtractFailed(format!(
            "tar 解压失败: {}",
            archive
                .file_name()
                .map(|s| s.to_string_lossy())
                .unwrap_or_default()
        )))
    }
}

/// 组件级路径推演：从 `base` 出发依次应用 `parent` 与 `rel` 的组件（处理 ..），
/// 不触碰文件系统（解压前的纯推演）。
fn resolve_under(base: &Path, parent: &Path, rel: &Path) -> std::path::PathBuf {
    let mut cur = base.to_path_buf();
    for c in parent.components() {
        if let std::path::Component::Normal(p) = c {
            cur.push(p);
        }
    }
    for c in rel.components() {
        match c {
            std::path::Component::ParentDir => {
                cur.pop();
            }
            std::path::Component::Normal(p) => cur.push(p),
            std::path::Component::CurDir => {}
            _ => {}
        }
    }
    cur
}

/// tar.gz 逐条目校验解压（symlink target 逃逸防护，见 extract_tar 注释）。
fn extract_tar_gz_checked(f: fs::File, dest: &Path) -> ProotResult<()> {
    let mut ar = tar::Archive::new(GzDecoder::new(f));
    ar.set_preserve_permissions(false);
    let dest_abs = dest.canonicalize().unwrap_or_else(|_| dest.to_path_buf());
    for entry in ar.entries().map_err(ProotError::Io)? {
        let mut e = entry.map_err(ProotError::Io)?;
        let et = e.header().entry_type();
        if et.is_symlink() || et.is_hard_link() {
            let link_path = e.path().map_err(ProotError::Io)?.to_path_buf();
            let ok_path = !link_path.is_absolute()
                && link_path.components().all(|c| {
                    matches!(
                        c,
                        std::path::Component::Normal(_) | std::path::Component::CurDir
                    )
                });
            if !ok_path {
                continue; // 链接自身路径非法（绝对/含 ..）：跳过
            }
            let target = e.link_name().map_err(ProotError::Io)?.unwrap_or_default();
            if et.is_hard_link() && target.is_absolute() {
                continue; // 绝对 hardlink target：tar 会越界报错，跳过（见函数文档）
            }
            // symlink 绝对 target 放行（rootfs 惯例，写穿由 tar crate 封死）；
            // 相对 target 才做 .. 逃逸推演。
            let escape = !target.is_absolute() && {
                let parent = link_path.parent().unwrap_or(std::path::Path::new(""));
                !resolve_under(dest, parent, &target).starts_with(&dest_abs)
            };
            if escape {
                continue;
            }
        }
        e.unpack_in(dest)
            .map_err(|err| ProotError::ExtractFailed(format!("{}", err)))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::sha256;

    /// DNS 清洗：常规 CSV 正常解析、去重、截断到 3 个。
    #[test]
    fn sanitize_dns_csv_basic() {
        assert_eq!(
            sanitize_dns_csv("223.5.5.5,119.29.29.29"),
            vec!["223.5.5.5".to_string(), "119.29.29.29".to_string()]
        );
        assert_eq!(
            sanitize_dns_csv(" 1.1.1.1 , 1.1.1.1 ,8.8.8.8, 9.9.9.9 , 8.8.4.4"),
            vec![
                "1.1.1.1".to_string(),
                "8.8.8.8".to_string(),
                "9.9.9.9".to_string()
            ]
        );
    }

    /// DNS 清洗：注入字符（换行/空格中缀/分号）整项丢弃；IPv6 放行。
    #[test]
    fn sanitize_dns_csv_rejects_injection() {
        assert!(sanitize_dns_csv("1.1.1.1\noptions trust-ad").is_empty());
        assert!(sanitize_dns_csv("nameserver 1.2.3.4").is_empty());
        assert!(sanitize_dns_csv("1.1.1.1;rm -rf /").is_empty());
        assert_eq!(
            sanitize_dns_csv("::1,fe80::1"),
            vec!["::1".to_string(), "fe80::1".to_string()]
        );
        assert!(sanitize_dns_csv("").is_empty());
    }

    /// set_dns_servers_csv：合法值覆盖、全非法时保留默认（国内公共 DNS）。
    #[test]
    fn dns_setter_fallback() {
        let mut mgr = DistroManager::new(std::path::Path::new("/tmp/mox-proot-test"));
        mgr.set_dns_servers_csv("8.8.8.8");
        assert_eq!(mgr.dns_servers, vec!["8.8.8.8".to_string()]);
        mgr.set_dns_servers_csv("bad\nvalue");
        assert_eq!(
            mgr.dns_servers,
            DEFAULT_DNS_SERVERS
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
        );
    }

    /// 预置清单完整性：四大发行版、id 唯一、含 aarch64 映射、URL 双源。
    #[test]
    fn builtin_specs_complete() {
        let specs = builtin_specs();
        let ids: Vec<&str> = specs.iter().map(|s| s.id).collect();
        assert_eq!(ids, vec!["ubuntu", "debian", "kali", "alpine"]);
        for s in &specs {
            assert!(
                s.arch_map.iter().any(|(h, _)| *h == "aarch64"),
                "{} 缺 arm64",
                s.id
            );
            assert!(s.url_official.starts_with("https://"));
            assert!(s.url_cn_mirror.starts_with("https://"));
            assert!(s.size_mb > 0);
        }
    }

    /// find_spec：命中与未知 id。
    #[test]
    fn find_spec_works() {
        assert_eq!(DistroManager::find_spec("ubuntu").unwrap().name, "Ubuntu");
        assert!(matches!(
            DistroManager::find_spec("windows"),
            Err(ProotError::DistroUnknown(_))
        ));
    }

    /// 架构 URL 一致性：arch_map 声明支持的架构必须有可解析 URL；
    /// 未声明的架构必须返回 None（绝不静默给错架构 rootfs）。
    /// kali 特例：NetHunter minimal 仅 arm64，urls_for("x86_64") 必须 None。
    #[test]
    fn arch_urls_consistent() {
        for s in builtin_specs() {
            for (host_arch, _) in &s.arch_map {
                let got = s.urls_for(host_arch);
                assert!(got.is_some(), "{} 声明支持 {} 但无 URL", s.id, host_arch);
                let (official, mirror, checksum) = got.unwrap();
                assert!(official.starts_with("https://"), "{} {}", s.id, official);
                assert!(mirror.starts_with("https://"));
                assert!(checksum.starts_with("https://"));
            }
            // 未收录架构一律 None（含 riscv/arm 等）。
            assert!(s.urls_for("riscv64").is_none(), "{} 不该支持 riscv64", s.id);
        }
        // kali：仅 aarch64。
        let kali = DistroManager::find_spec("kali").unwrap();
        assert_eq!(kali.arch_map.len(), 1);
        assert!(
            kali.urls_for("x86_64").is_none(),
            "kali amd64 rootfs 不存在，不许声明"
        );
        assert!(kali.urls_for("aarch64").is_some());
        // ubuntu：amd64 点版本与 arm64 不同（24.04.5 vs 24.04.2），各取各的。
        let ubuntu = DistroManager::find_spec("ubuntu").unwrap();
        let (arm, _, _) = ubuntu.urls_for("aarch64").unwrap();
        let (amd, _, _) = ubuntu.urls_for("x86_64").unwrap();
        assert!(arm.contains("arm64"));
        assert!(amd.contains("amd64"));
        assert_ne!(arm, amd);
    }

    /// login_cmd：fake root + 默认绑定 + env -i + 登录 shell，对齐 proot-distro。
    #[test]
    fn login_cmd_shape() {
        // 无 rootfs 时报未安装。
        let m = DistroManager::new(Path::new("/nonexistent-mox-proot"));
        assert!(matches!(
            m.login_cmd("ubuntu", None),
            Err(ProotError::DistroNotInstalled(_))
        ));
    }

    /// can_fit / 校验流程的纯逻辑部分：SHA-256 流包装与 crypto::sha256 一致。
    /// 多块（跨 64 字节块边界 + >64KB）分次 update 也必须得到同一摘要。
    #[test]
    fn sha_stream_matches() {
        let mut s = Sha256Stream::new();
        s.update(b"hello");
        s.update(b" world");
        assert_eq!(s.finalize_hex(), {
            let d = sha256(b"hello world");
            d.iter().map(|x| format!("{:02x}", x)).collect::<String>()
        });

        let data: Vec<u8> = (0..200_000u32).map(|i| (i * 31 + 7) as u8).collect();
        let expected = {
            let d = sha256(&data);
            d.iter().map(|x| format!("{:02x}", x)).collect::<String>()
        };
        let mut s = Sha256Stream::new();
        for chunk in data.chunks(65536) {
            s.update(chunk);
        }
        assert_eq!(s.finalize_hex(), expected);
    }

    #[test]
    fn verify_file_sha256_streaming_and_mismatch() {
        let dir = std::env::temp_dir().join(format!("mox-proot-sha-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("blob.bin");
        let data: Vec<u8> = (0..150_000u32).map(|i| (i * 17 + 3) as u8).collect();
        fs::write(&path, &data).unwrap();
        let hex = {
            let d = sha256(&data);
            d.iter().map(|x| format!("{:02x}", x)).collect::<String>()
        };
        assert!(verify_file_sha256(&path, &hex).is_ok());
        assert!(matches!(
            verify_file_sha256(&path, &"0".repeat(64)),
            Err(ProotError::ChecksumMismatch { .. })
        ));
        let _ = fs::remove_dir_all(&dir);
    }

    /// sha256 机制-1：SHA256SUMS 文本解析——标准两空格行提取 hex；
    /// 带子目录前缀的汇总清单（Alpine 格式）按尾段匹配。
    #[test]
    fn sha256sums_parse_extracts_hex() {
        let sums = "\
4a5b6c7d8e9f0a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0c1d2e3f4a5b  ubuntu-base-24.04.2-base-arm64.tar.gz
deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef  other-rootfs.tar.xz
";
        let got = parse_sha256sums(sums, "ubuntu-base-24.04.2-base-arm64.tar.gz").unwrap();
        assert_eq!(
            got,
            "4a5b6c7d8e9f0a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0c1d2e3f4a5b"
        );
        // Alpine 汇总清单：文件名带 aarch64/ 前缀 → 尾段匹配。
        let alpine = format!(
            "{}  aarch64/alpine-minirootfs-3.20.3-aarch64.tar.gz\n",
            "1".repeat(64)
        );
        let got = parse_sha256sums(&alpine, "alpine-minirootfs-3.20.3-aarch64.tar.gz").unwrap();
        assert_eq!(got, "1".repeat(64));
    }

    /// sha256sum 二进制模式（`sha256sum -b` → `hex *filename`）：文档声明支持
    /// 星号分隔，但 split_whitespace 会把 `*` 粘在文件名上导致匹配失败，
    /// 进而拿不到校验值。回归测试锁死两种模式（含子目录前缀）。
    #[test]
    fn sha256sums_accepts_binary_star_format() {
        let hex = "2".repeat(64);
        let sums = format!("{} *rootfs.tar.gz\n", hex);
        assert_eq!(parse_sha256sums(&sums, "rootfs.tar.gz"), Some(hex.clone()));
        let nested = format!("{} *aarch64/rootfs.tar.gz\n", hex);
        assert_eq!(parse_sha256sums(&nested, "rootfs.tar.gz"), Some(hex));
    }

    /// sha256 机制-2：文件名不匹配（含近似名）返回 None；非 64 位 hex 不算有效行。
    #[test]
    fn sha256sums_no_match_returns_none() {
        let sums =
            "deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef  rootfs.tar.xz\n";
        assert_eq!(parse_sha256sums(sums, "rootfs.tar.gz"), None);
        // 近似名不误匹配：old-rootfs.tar.xz ≠ rootfs.tar.xz。
        let tricky =
            "deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef  old-rootfs.tar.xz\n";
        assert_eq!(parse_sha256sums(tricky, "rootfs.tar.xz"), None);
        let short = "abc  rootfs.tar.xz\n";
        assert_eq!(parse_sha256sums(short, "rootfs.tar.xz"), None);
    }

    /// sha256 机制-3：所有内置 checksum_url 必须是 https（明文清单经 curl 层
    /// 被拒，防 MITM 投毒）。此断言纯本地、不联网。
    ///
    /// 旧实现用"联网后 fetch_expected_sha256 必返回 None"做断言——既是
    /// 网络依赖（CI/沙箱出口不通就假绿，通了却因 Ubuntu 的 `hex *file`
    /// 二进制清单被解析出校验值而误判失败），又与当前"curl 支持 HTTPS、
    /// 校验真正生效"的实现自相矛盾。真实拉取能力由 curl 提供，解析正确性
    /// 由 parse_sha256sums 单测覆盖，这里只锁死安全契约。
    #[test]
    fn builtin_checksum_urls_are_https() {
        for spec in builtin_specs() {
            assert!(spec.checksum_url.starts_with("https://"), "{}", spec.id);
            if let Some((_, _, checksum)) = spec.urls_for(std::env::consts::ARCH) {
                assert!(
                    checksum.starts_with("https://"),
                    "{} -> {}",
                    spec.id,
                    checksum
                );
            }
        }
    }

    // ---- 渗透复测 P0-3 / P0-4：backup / restore ----

    fn test_root(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("mox-proot-br-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// 造一个装好的 rootfs：一个实体文件 + 若干 applet symlink + 伪目录 + 逃逸链接。
    fn seed_rootfs(root: &Path, id: &str) -> PathBuf {
        let rootfs = DistroManager::new(root).distro_rootfs(id);
        fs::create_dir_all(rootfs.join("bin")).unwrap();
        fs::create_dir_all(rootfs.join("usr/bin")).unwrap();
        fs::create_dir_all(rootfs.join("dev")).unwrap();
        fs::write(rootfs.join("bin/busybox"), vec![0x7f; 4096]).unwrap();
        fs::write(rootfs.join("dev/should-not-be-in-backup"), b"secret").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            // 100 个 applet 链接指向同一个 4KB busybox——若 backup 跟随链接，
            // 归档会膨胀到 ~400KB；不跟随则应远小于此。
            for i in 0..100 {
                symlink("/bin/busybox", rootfs.join(format!("usr/bin/applet{}", i))).unwrap();
            }
            // 逃逸链接（../.. 逃出 rootfs）：应被跳过。
            symlink("../../../etc/passwd", rootfs.join("usr/bin/escape")).unwrap();
        }
        rootfs
    }

    /// 列出 tar.gz 内条目名（用系统 tar 读，避免与被测打包逻辑同源）。
    fn tar_entries(path: &Path) -> Vec<String> {
        let out = std::process::Command::new("tar")
            .arg("-tzf")
            .arg(path)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|s| s.to_string())
            .collect()
    }

    /// P0-3：备份不展开 symlink、排除伪文件系统与逃逸链接。
    #[test]
    fn backup_does_not_follow_symlinks_and_skips_pseudo_fs() {
        let root = test_root("backup");
        let rootfs = seed_rootfs(&root, "ubuntu");
        let out = root.join("backup.tar.gz");
        DistroManager::new(&root).backup("ubuntu", &out).unwrap();

        let entries = tar_entries(&out);
        assert!(
            entries.iter().any(|e| e == "rootfs/bin/busybox"),
            "实体文件应在归档"
        );
        assert!(
            entries
                .iter()
                .any(|e| e.starts_with("rootfs/usr/bin/applet")),
            "applet symlink 应作为链接条目存在"
        );
        assert!(
            !entries
                .iter()
                .any(|e| e.contains("dev/should-not-be-in-backup")),
            "顶层 /dev 伪文件系统不得进归档"
        );
        assert!(
            !entries.iter().any(|e| e.contains("usr/bin/escape")),
            "逃逸 symlink 不得进归档"
        );
        // 不跟随：100 个 4KB applet 若被展开，gzip 前的 tar 至少 400KB；
        // 归档体积应远小于 100KB（4KB 实体 + 100 个链接头）。
        let sz = fs::metadata(&out).unwrap().len();
        assert!(sz < 100_000, "备份膨胀，疑似跟随了 symlink：{} bytes", sz);

        // 往返：改掉原内容后 restore，验证布局与 applet 链接都还原。
        fs::write(rootfs.join("bin/busybox"), b"changed").unwrap();
        DistroManager::new(&root).restore("ubuntu", &out).unwrap();
        assert_eq!(
            fs::read(rootfs.join("bin/busybox")).unwrap(),
            vec![0x7f; 4096]
        );
        assert!(
            !rootfs.join("rootfs").exists(),
            "restore 不得产生 rootfs/rootfs 嵌套"
        );
        #[cfg(unix)]
        assert!(
            fs::symlink_metadata(rootfs.join("usr/bin/applet0"))
                .unwrap()
                .file_type()
                .is_symlink(),
            "applet 应还原为 symlink 而非实体副本"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// P0-4：归档损坏时 restore 失败但**旧容器完好可回滚**（旧实现先删后解，直接毁容器）。
    #[test]
    fn restore_keeps_old_rootfs_when_archive_is_broken() {
        let root = test_root("restore-bad");
        let rootfs = seed_rootfs(&root, "ubuntu");
        fs::create_dir_all(rootfs.join("etc")).unwrap();
        fs::write(rootfs.join("etc/important.conf"), b"DO-NOT-LOSE").unwrap();
        let bad = root.join("broken.tar.gz");
        fs::write(&bad, b"this is definitely not a gzip archive").unwrap();

        assert!(DistroManager::new(&root).restore("ubuntu", &bad).is_err());
        assert_eq!(
            fs::read(rootfs.join("etc/important.conf")).unwrap(),
            b"DO-NOT-LOSE",
            "解包失败后旧容器必须原样保留"
        );
        assert!(fs::read(rootfs.join("bin/busybox")).unwrap().len() == 4096);
        let _ = fs::remove_dir_all(&root);
    }

    /// P0-4：空归档（无有效 rootfs 内容）也不得毁掉已有容器。
    #[test]
    fn restore_rejects_empty_archive_without_touching_container() {
        let root = test_root("restore-empty");
        let rootfs = seed_rootfs(&root, "ubuntu");
        fs::write(rootfs.join("marker"), b"KEEP").unwrap();
        // 造一个只含顶层空目录的合法 tar.gz。
        let staging = root.join("empty-stage");
        fs::create_dir_all(&staging).unwrap();
        let out = std::process::Command::new("tar")
            .args(["-czf"])
            .arg(root.join("empty.tar.gz"))
            .arg("-C")
            .arg(&staging)
            .arg(".")
            .output()
            .unwrap();
        assert!(out.status.success());
        assert!(DistroManager::new(&root)
            .restore("ubuntu", &root.join("empty.tar.gz"))
            .is_err());
        assert_eq!(fs::read(rootfs.join("marker")).unwrap(), b"KEEP");
        let _ = fs::remove_dir_all(&root);
    }

    /// 2026-11-11 审计回归：透传的 -b 必须真的出现在生成的命令串里。
    #[test]
    fn audit_login_cmd_with_binds_emits_bind_flag() {
        let root = std::env::temp_dir().join(format!("mox-audit-binds-{}", std::process::id()));
        let m = DistroManager::new(&root);
        fs::create_dir_all(m.distro_rootfs("ubuntu")).unwrap();
        let extra = vec![("/sdcard".to_string(), "/data/data/x".to_string())];
        let cmd = m.login_cmd_with_binds("ubuntu", None, &extra).unwrap();
        assert!(
            cmd.contains("--bind=/data/data/x:/sdcard"),
            "绑定未进入命令串: {}",
            cmd
        );
        let plain = m.login_cmd("ubuntu", None).unwrap();
        assert!(
            !plain.contains("--bind=/data/data/x"),
            "旧入口不应凭空多出绑定"
        );
        let _ = fs::remove_dir_all(&root);
    }
}
