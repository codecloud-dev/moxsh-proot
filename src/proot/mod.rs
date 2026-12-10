//! PRoot 容器引擎（Rust 自研，clean-room，D12）。
//!
//! 目标：在无 root 的安卓上，通过 ptrace 用户态 syscall 拦截 + 路径翻译，
//! 让完整 Linux 发行版（Ubuntu/Debian/Kali/Alpine + 自定义 rootfs）直接运行。
//!
//! 对齐上游 proot-me v5.5.0（2026-10）的行为，不抄其代码，仅对齐行为：
//! - `-r`/`-R`：rootfs 隔离 + 推荐绑定集（见 [`translate::TranslateRules::with_recommended_bindings`]）
//! - `-S`：`-0` + 最小绑定集（见 [`translate::TranslateRules::with_minimal_bindings`]）
//! - `-0` fake root：伪装 uid/gid=0、伪造 chown/chroot 类 syscall 成功
//! - `-b host:guest`：绑定挂载，后绑定优先；`!` 前缀 = "不隔离"
//! - 未被拦截的 syscall 一律直通（上游 "未拦截即直通" 语义）
//!
//! 模块结构：
//! - [`translate`]：路径翻译规则引擎（纯函数，单测覆盖）
//! - [`elf`]：ELF/shebang 解析 + execve 链解析（guest 解释器问题）
//! - [`symlink_fix`]：绝对符号链接规范化 + 运行时走查（link2symlink 升级解法）
//! - [`ptrace`]：ptrace 拦截器（enter/exit 双停 + 寄存器改写）
//! - [`distro`]：发行版管理（安装/删除/备份/恢复/登录命令）
//! - [`net`]：网络栈（DNS 双栈/hosts 同步/IPv6 探测/边界报告，M7 重写）
//! - [`path_semantics`]：路径语义补全（inotify watch 路径翻译/事件回翻、mmap/O_PATH 判定）
//! - [`policy`]：平台策略判定（io_uring 禁用、跨进程访问拒绝、/dev 白名单、resolve flags、静态探测）
//! - [`script`]：内嵌脚本运行时（Python/Lua 钩子：探测→发现→组装 guest 命令）
//! - [`cli`]：`proot` / `proot-distro` 等价 CLI（脚本兼容层）
//! - [`x11`]：容器 X11 画面回传宿主 GUI（host/vnc/novnc 三后端，MFP session-backend 可替换）
//!
//! 本模块错误类型按 `thiserror` 的展开风格**手写** `Display`/`Error` 实现——
//! 约束见 Cargo.toml：本阶段仅允许新增 `tar`/`flate2` 两个依赖，不引入 thiserror。

pub mod access;
/// 后端基址单一来源。设备码、粉丝、商品授权等客户端共用，避免各自硬编码地址。
pub mod backend;
pub mod brand;
pub mod cli;
pub mod console;
/// 终端「惊喜体验」三件套：时间上下文感知 / 古诗 / 彩蛋（#450）。
/// 供 TUI 欢迎屏与 `mox-proot-distro time` 子命令复用，单一来源。
pub mod delight;
pub mod device_claim;
/// 设备码授权（RFC 8628）：**无 feature 门禁**。
/// 只依赖系统 curl + 手写 JSON 提取，默认发布的 `mox-proot` / `mox-proot-distro`
/// 因此也带 `login` 子命令；此前被 `tui` 门禁挡住，等于后端从未对正式产物开放。
/// 二维码渲染在无 tui 时降级为「URL + 验证码」纯文本，功能不受影响。
pub mod device_code;
pub mod distro;
pub mod doctor;
pub mod elf;
/// 稳定错误码契约：文本 CLI 与 trace 共用的 `MOX_E0xx` + errno。
pub mod errors;
pub mod fan;
pub mod launcher;
pub mod links;
pub mod locale;
pub mod net;
/// 语义色板 / Design Tokens：CLI ANSI 与 TUI ratatui 共用一份色值定义。
pub mod palette;
/// 路径语义补全：inotify watch 路径翻译/事件回翻、mmap/O_PATH 可行性判定。
pub mod path_semantics;
/// MFP v1 可替换插槽：官方 session-backend 与第三方插件共用同一张可逆表；
/// 唯一不可替换的是官方市场信任锚 `market.official`。
pub mod plugin_slots;
/// 平台策略判定：io_uring 禁用、跨进程访问拒绝、/dev 白名单、resolve flags、静态探测。
pub mod policy;
/// 端口转发助手：探测容器服务端口 + 生成手机本地访问地址（PRoot 共享网络栈，
/// 无需真转发进程）。对标 portmapper 的可达性体验。
pub mod port_forward;
pub mod ptrace;
/// 终端半块二维码：依赖 `qrcode` crate，仍由 `tui` feature 门控，不污染 NDK 构建。
#[cfg(feature = "tui")]
pub mod qrcode_term;
pub mod recipe;
/// 付费配方脚本的内嵌混淆存储，磁盘不留明文。
/// 仅在门禁通过后由 [`recipe`] 在内存解码使用。
pub mod recipe_paid;
/// 配方 dry-run / 差异预览：静态分析脚本意图 + SHA-256 摘要，不执行。
pub mod recipe_plan;
/// 配方分享：生成可复制的 mx: 启动 + apply 命令（复用已有短链与官网导航页）。
pub mod recipe_share;
pub mod redeem;
pub mod script;
pub mod seccomp;
/// 安全能力报告：`--security-report` 的机读契约输出。
pub mod security_report;
pub mod settings;
/// 容器秒级快照 / 克隆：hardlink 复制 + 原子回滚（复用 restore 的暂存切换原语）。
pub mod snapshot;
pub mod symlink_fix;
/// 结构化 trace：路径翻译决策写入 `mox-trace.jsonl`，供审计统计。
pub mod trace;
pub mod translate;
/// TUI 控制台（0.4.0，roadmap §6）：ratatui 第三二进制 `mox-proot-tui` 与
/// `mox-proot tui` / `mox-proot-distro tui` 子命令共用。复用本模块全部
/// 管理能力（DistroManager / RecipeIndex / links / Settings / net / cli）。
/// 仅 `tui` feature 启用，不污染 Android NDK 构建。
#[cfg(feature = "tui")]
pub mod tui;
/// 容器 X11 画面回传宿主 GUI：host/vnc/novnc 三种后端策略，生成环境变量/
/// 绑定/转发命令，MFP `session-backend` 可替换插槽（见 docs/x11-display.md）。
pub mod x11;

use std::fmt;
use std::path::{Path, PathBuf};

pub use translate::TranslateRules;

/// 凭据与用户配置文件落盘后统一收紧为仅拥有者可读写（0o600）。
///
/// 非 Unix 平台无 POSIX 权限语义，跳过。写失败不改主流程结果——文件已
/// 成功落盘，权限收紧属于纵深防御，调用方不应因权限位失败而回滚数据。
pub fn restrict_to_owner(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

#[cfg(all(test, unix))]
mod owner_perm_tests {
    use super::*;

    #[test]
    fn restrict_to_owner_sets_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("mox-proot-perm-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("credential.toml");
        std::fs::write(&file, "token = \"x\"\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        restrict_to_owner(&file);
        let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "凭据文件权限必须收紧到 0600");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// PRoot 引擎统一错误类型（thiserror 展开风格手写）。
#[derive(Debug)]
pub enum ProotError {
    /// 底层 I/O 错误（文件/网络/进程）。
    Io(std::io::Error),
    /// 指定 rootfs 路径不存在或不是目录。
    RootfsMissing(String),
    /// 未知发行版 id。
    DistroUnknown(String),
    /// 发行版已安装（防误覆盖；强制重装走 remove + install）。
    DistroAlreadyInstalled(String),
    /// 发行版未安装。
    DistroNotInstalled(String),
    /// 发行版不支持当前宿主架构（arch_map 未收录，或无对应架构的 rootfs URL）。
    DistroUnsupportedArch { id: String, host_arch: String },
    /// 需要外部下载缓存：纯 Rust HTTP(S) 会引入 reqwest/rustls，违反依赖极简
    /// 约束，Android 端由 Kotlin 层下载到缓存后传入 `install`。
    DownloadRequired(String),
    /// SHA-256 校验失败。
    ChecksumMismatch { expected: String, got: String },
    /// rootfs 归档解压失败。
    ExtractFailed(String),
    /// ptrace 跟踪失败（attach/waitpid/寄存器读写）。
    Ptrace(String),
    /// CLI 参数非法。
    InvalidArg(String),
    /// C-ABI 调用方缓冲区不足。
    BufferTooSmall { need: usize, cap: usize },
}

impl fmt::Display for ProotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProotError::Io(e) => write!(f, "IO 错误: {}", e),
            ProotError::RootfsMissing(p) => write!(f, "rootfs 不存在: {}", p),
            ProotError::DistroUnknown(id) => write!(f, "未知发行版: {}", id),
            ProotError::DistroAlreadyInstalled(id) => write!(f, "发行版已安装: {}", id),
            // 用户直接 login 一个没装的发行版时，给出可直接复制的下一步命令，
            // 而不是只丢一句「发行版未安装」让人不知道该敲什么。
            ProotError::DistroNotInstalled(id) => write!(
                f,
                "发行版未安装: {}\n  下一步（整行复制）：mox-proot-distro install {}",
                id, id
            ),
            ProotError::DistroUnsupportedArch { id, host_arch } => write!(
                f,
                "发行版 {} 不支持当前架构 {}（可换 ubuntu/debian/alpine，或用自定义 rootfs）",
                id, host_arch
            ),
            ProotError::DownloadRequired(u) => write!(f, "需要先下载缓存: {}", u),
            ProotError::ChecksumMismatch { expected, got } => {
                write!(f, "SHA-256 校验失败: 期望 {} 实得 {}", expected, got)
            }
            ProotError::ExtractFailed(p) => write!(f, "解压失败: {}", p),
            ProotError::Ptrace(m) => write!(f, "ptrace 失败: {}", m),
            ProotError::InvalidArg(m) => write!(f, "参数非法: {}", m),
            ProotError::BufferTooSmall { need, cap } => {
                write!(f, "缓冲区不足: 需要 {} 实际 {}", need, cap)
            }
        }
    }
}

impl std::error::Error for ProotError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ProotError::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for ProotError {
    fn from(e: std::io::Error) -> Self {
        ProotError::Io(e)
    }
}

/// PRoot 模块统一 Result 别名。
pub type ProotResult<T> = Result<T, ProotError>;

impl ProotError {
    /// 映射为 C-ABI 负数错误码（mox_proot_* 统一约定，见 lib.rs 注释表）。
    pub fn to_code(&self) -> i32 {
        match self {
            ProotError::InvalidArg(_) => -1,
            ProotError::RootfsMissing(_) => -2,
            ProotError::DistroUnknown(_) => -3,
            ProotError::DistroAlreadyInstalled(_) => -4,
            ProotError::DistroNotInstalled(_) => -5,
            ProotError::DownloadRequired(_) => -6,
            ProotError::ChecksumMismatch { .. } => -7,
            ProotError::ExtractFailed(_) => -8,
            ProotError::Io(_) => -9,
            ProotError::BufferTooSmall { .. } => -10,
            ProotError::Ptrace(_) => -11,
            ProotError::DistroUnsupportedArch { .. } => -12,
        }
    }
}

/// 运行时翻译自检（C-ABI `mox_proot_translate_selftest` 的实现）。
///
/// 与 translate.rs 的 `#[cfg(test)]` 单测互相独立：后者仅在 `cargo test` 可用，
/// 本函数随 so 打包，供 Kotlin 首次启动自检（返回通过用例数，等于
/// [`TRANSLATE_SELFTEST_TOTAL`] 即全通过）。
pub const TRANSLATE_SELFTEST_TOTAL: usize = 14;

pub fn translate_selftest() -> usize {
    use translate::{FakeRootAction, TranslateRules};
    let rf = Path::new("/data/local/tmp/mox-proot-selftest/rootfs");
    let mut pass = 0usize;

    // 1) 根路径 → rootfs 本身。
    let r = TranslateRules::new(rf);
    pass += (r.guest_to_host("/") == rf.to_path_buf()) as usize;

    // 2) 普通路径落 rootfs。
    pass += (r.guest_to_host("/usr/bin/ls") == rf.join("usr/bin/ls")) as usize;

    // 3) 默认绑定：/dev 命中。
    let r = TranslateRules::with_distro_defaults(rf);
    pass += (r.guest_to_host("/dev") == Path::new("/dev")) as usize;

    // 4) 绑定子路径。
    pass += (r.guest_to_host("/dev/null") == Path::new("/dev/null")) as usize;

    // 5) /proc 绑定直通（loader 依赖 /proc/self/exe 的真实 procfs 路径）。
    pass += (r.guest_to_host("/proc/self/exe") == Path::new("/proc/self/exe")) as usize;

    // 6) 嵌套绑定最长前缀。
    let mut r = TranslateRules::with_distro_defaults(rf);
    r.add_binding("/dev/urandom", "/data/local/tmp/urandom");
    pass += (r.guest_to_host("/dev/urandom") == Path::new("/data/local/tmp/urandom")) as usize;

    // 7) 后绑定覆盖先绑定。
    let mut r = TranslateRules::new(rf);
    r.add_binding("/etc/hosts", "/a");
    r.add_binding("/etc/hosts", "/b");
    pass += (r.guest_to_host("/etc/hosts") == Path::new("/b")) as usize;

    // 8) 幂等（host 路径回环翻译不变）。
    let once = r.guest_to_host("/usr/lib");
    pass += (r.guest_to_host(once.to_str().unwrap_or("")) == once) as usize;

    // 9) 相对路径原样直通（M5.2：内核按已翻译的 cwd/dirfd 解析，
    //    tracer 自行绝对化必然用错 cwd 快照）。
    let r = TranslateRules::new(rf);
    pass += (r.guest_to_host("notes") == Path::new("notes")) as usize;

    // 10) fake root /proc 身份文件标记。
    let r = TranslateRules::with_distro_defaults(rf);
    pass += (r.apply_fake_root("/proc/self/status") == FakeRootAction::FakeProcId) as usize;

    // 11) fake root 非 /proc 路径透传。
    pass += (r.apply_fake_root("/etc/passwd") == FakeRootAction::PassThrough) as usize;

    // 12) host → guest：rootfs 反解。
    let r = TranslateRules::with_distro_defaults(rf);
    pass += (r.host_to_guest(&rf.join("etc/os-release")).as_deref() == Some("/etc/os-release"))
        as usize;

    // 13) host → guest：绑定反向。
    pass += (r.host_to_guest(Path::new("/dev/null")).as_deref() == Some("/dev/null")) as usize;

    // 14) `!` 不隔离：正向生效、反向不还原。
    let mut r = TranslateRules::new(rf);
    r.add_binding_no_isolate("/sdcard", "/storage/emulated/0");
    let fwd = r.guest_to_host("/sdcard/x") == Path::new("/storage/emulated/0/x");
    let back = r
        .host_to_guest(Path::new("/storage/emulated/0/x"))
        .is_none();
    pass += (fwd && back) as usize;

    pass
}

/// 容器内默认 PATH（对齐上游 proot-distro；[`console`] 会前置挂载点）。
pub const DEFAULT_CONTAINER_PATH: &str =
    "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// 一次 PRoot 会话的完整配置（`proot` 原生参数的结构化等价物）。
///
/// 字段与上游 CLI 一一对应：
/// - `rootfs`   ↔ `-r <path>`
/// - `bindings` ↔ 多个 `-b <host>:<guest>`
/// - `fake_root`/`fake_uid`/`fake_gid` ↔ `-0` / `-i uid[:gid]`（对齐上游
///   fake_id0：uid/gid 显示为给定值，伪造特权操作成功；`-0` 即 0:0）
/// - `cwd`      ↔ `-w <dir>`
/// - `env`      ↔ `/usr/bin/env -i KEY=VALUE ...`（进入发行版时注入）
/// - `verbose`  ↔ `-v`（诊断日志级别，0=关）
/// - `hidden`   ↔ `--hide <path>`（隐藏指定 guest 路径，访问即 ENOENT）
#[derive(Debug, Clone)]
pub struct ProotConfig {
    /// 宿主侧 rootfs 根目录（发行版解压位置）。
    pub rootfs: PathBuf,
    /// 绑定挂载表，元素为 `(guest, host)`；**顺序即优先级**：同前缀冲突时后绑定优先
    /// （对齐上游 proot-me（v5.5.0 / master）：绑定栈后入先匹配）。
    pub bindings: Vec<(String, String)>,
    /// 是否启用 fake root（`-0`）。
    pub fake_root: bool,
    /// fake root 伪装的身份 uid（由 `-i uid[:gid]` 设置，`-0` 时为 0）。
    /// 与 `fake_gid` 一道替代「固定 0:0」，getuid 系与 getgroups 返回此值。
    pub fake_uid: u32,
    /// fake root 伪装的身份 gid（`-i uid:gid` 的 gid；省略则等于 uid）。
    pub fake_gid: u32,
    /// 诊断日志级别（`-v` 累加；≥1 即开启引擎内部诊断输出，等同 `MOX_DBG=1`）。
    pub verbose: u8,
    /// 需隐藏的 guest 路径列表（`--hide` 可重复）。命中路径在路径类 syscall 被
    /// 重定向到不存在的哨兵路径，使访问读为 ENOENT——各解决一个真实痛点。
    pub hidden: Vec<String>,
    /// 进入发行版后的初始工作目录（guest 视角）。
    pub cwd: String,
    /// 注入发行版进程的环境变量（`KEY=VALUE` 键值对）。
    pub env: Vec<(String, String)>,
}

impl ProotConfig {
    /// 以给定 rootfs 构造最小配置（仅 rootfs，无绑定、无 fake root）。
    pub fn new(rootfs: &Path) -> ProotConfig {
        ProotConfig {
            rootfs: rootfs.to_path_buf(),
            bindings: Vec::new(),
            fake_root: false,
            fake_uid: 0,
            fake_gid: 0,
            verbose: 0,
            hidden: Vec::new(),
            cwd: "/".to_string(),
            env: Vec::new(),
        }
    }

    /// proot-distro 登录默认配置（对齐上游 proot-distro login）：
    ///
    /// ```text
    /// proot --kill-on-exit --link2symlink --change-id=0:0 \
    ///       --rootfs=<rootfs> --cwd=/root \
    ///       --bind=/dev --bind=/proc --bind=/sys \
    ///       --bind=/storage --bind=/system --bind=/apex
    /// ```
    ///
    /// 即 fake root + 设备/procfs/sysfs/安卓存储绑定集。
    pub fn with_distro_defaults(rootfs: &Path) -> ProotConfig {
        let mut cfg = ProotConfig::new(rootfs);
        cfg.fake_root = true;
        cfg.cwd = "/root".to_string();
        // 对齐上游 proot-distro 默认绑定集。sdcard 说明：Android 11+ 的
        // /sdcard 是指向 /storage/emulated/0 的 FUSE 视图，统一绑 /storage 即可。
        for g in ["/dev", "/proc", "/sys", "/storage", "/system", "/apex"] {
            cfg.bindings.push((g.to_string(), g.to_string()));
        }
        cfg
    }

    /// 上游 `-R` 等价：rootfs + 推荐绑定集（含宿主 etc 元文件与 $HOME）。
    pub fn with_recommended_bindings(rootfs: &Path) -> ProotConfig {
        let mut cfg = ProotConfig::with_distro_defaults(rootfs);
        // 对齐上游 proot-me（v5.5.0 / master） -R 手册绑定清单（etc 元文件使 guest 能读到宿主用户/网络配置）。
        for f in [
            "/etc/host.conf",
            "/etc/hosts",
            "/etc/nsswitch.conf",
            "/etc/resolv.conf",
            "/etc/localtime",
            "/tmp",
            "/run",
        ] {
            cfg.bindings.push((f.to_string(), f.to_string()));
        }
        cfg
    }

    /// 上游 `-S` 等价：fake root + 最小绑定集（装包场景，避免包管理器改到宿主文件）。
    pub fn with_minimal_bindings(rootfs: &Path) -> ProotConfig {
        let mut cfg = ProotConfig::new(rootfs);
        cfg.fake_root = true;
        cfg.cwd = "/".to_string();
        for f in [
            "/etc/host.conf",
            "/etc/hosts",
            "/etc/nsswitch.conf",
            "/etc/resolv.conf",
            "/dev",
            "/proc",
            "/sys",
            "/tmp",
            "/run/shm",
        ] {
            cfg.bindings.push((f.to_string(), f.to_string()));
        }
        cfg
    }

    /// 追加一条绑定（后加的优先）。
    pub fn bind(&mut self, guest: &str, host: &str) -> &mut Self {
        self.bindings.push((guest.to_string(), host.to_string()));
        self
    }

    /// 转为路径翻译规则（供 ptrace 层与自检使用）。
    pub fn to_rules(&self) -> TranslateRules {
        let mut rules = TranslateRules::new(&self.rootfs);
        for (guest, host) in &self.bindings {
            // `!` 前缀 = 上游"不隔离"绑定：guest 端以 `!` 开头时映射生效但反向不还原。
            if let Some(g) = guest.strip_prefix('!') {
                rules.add_binding_no_isolate(g, host);
            } else {
                rules.add_binding(guest, host);
            }
        }
        // cwd 不再进规则集：相对路径一律直通（M5.2，见 translate::guest_to_host）。
        // 初始 cwd 的落地由 spawn 时的 chdir 完成（cli::run_native 计算翻译后
        // 的 host 路径传入 spawn_traced_with_cwd）。
        rules.set_fake_root(self.fake_root);
        rules.set_fake_id(self.fake_uid, self.fake_gid);
        for h in &self.hidden {
            rules.add_hidden(h);
        }
        rules
    }

    /// 生成进入发行版的 `/usr/bin/env -i ...` 前缀（对齐 proot-distro login）。
    ///
    /// 环境优先级（低 → 高，同 key 后者覆盖前者，见 [`locale::upsert`]）：
    /// 引擎默认（HOME/PATH/LANG/TERM） < 宿主透传（LANG/LC_ALL/LC_CTYPE/TERM）
    /// < 容器 env 文件（`<rootfs>/etc/mox-proot/env`，见 [`locale`]） < 用户显式 `-e`。
    ///
    /// 0.2.0 起补 LANG/TERM：`env -i` 清空继承后早年只给 HOME/PATH，
    /// 容器内中文必乱码、TUI 必降级——roadmap §2 的根治点。
    pub fn env_command(&self) -> Vec<String> {
        let mut env: Vec<(String, String)> = Vec::new();
        // 1) 引擎默认垫底（宿主与文件都没说时兜底）。
        locale::upsert(&mut env, "HOME", "/root");
        locale::upsert(
            &mut env,
            "PATH",
            // 对齐上游 proot-distro 的默认 PATH
            DEFAULT_CONTAINER_PATH,
        );
        locale::upsert(&mut env, "LANG", "C.UTF-8");
        locale::upsert(&mut env, "TERM", "xterm-256color");
        // 2) 宿主透传：用户机器上的 locale/终端选择优先于引擎默认。
        for key in ["LANG", "LC_ALL", "LC_CTYPE", "TERM"] {
            if let Ok(v) = std::env::var(key) {
                if !v.is_empty() {
                    locale::upsert(&mut env, key, v);
                }
            }
        }
        // 3) 容器 env 文件：随 rootfs 走的定制点（覆盖宿主透传）。
        for (k, v) in locale::load_container_env(&self.rootfs) {
            locale::upsert(&mut env, &k, v);
        }
        // 4) 用户显式 -e 最高。
        for (k, v) in &self.env {
            locale::upsert(&mut env, k, v.clone());
        }

        let mut cmd = vec!["/usr/bin/env".to_string(), "-i".to_string()];
        for (k, v) in &env {
            cmd.push(format!("{}={}", k, v));
        }
        cmd
    }
}

#[cfg(test)]
mod env_command_tests {
    use super::ProotConfig;

    /// 把 env_command() 输出还原成 KEY=VALUE 键值表（跳过前两个前缀词）。
    fn kv(cfg: &ProotConfig) -> Vec<(String, String)> {
        cfg.env_command()
            .into_iter()
            .skip(2)
            .filter_map(|s| {
                s.split_once('=')
                    .map(|(k, v)| (k.to_string(), v.to_string()))
            })
            .collect()
    }

    fn get<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
        env.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    fn tmp_rootfs(tag: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("mox-proot-envtest-{}", tag));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    /// 默认四项齐全（清掉宿主 LANG/TERM 家族后断言引擎默认值本身）。
    #[test]
    fn env_command_defaults_present() {
        let saved: Vec<(String, Option<std::ffi::OsString>)> =
            ["LANG", "LC_ALL", "LC_CTYPE", "TERM"]
                .iter()
                .map(|k| (k.to_string(), std::env::var_os(k)))
                .collect();
        for (k, _) in &saved {
            std::env::remove_var(k);
        }

        let rf = tmp_rootfs("defaults");
        let env = kv(&ProotConfig::with_distro_defaults(&rf));
        for key in ["HOME", "PATH", "LANG", "TERM"] {
            assert!(get(&env, key).is_some(), "默认 env 缺 {}：{:?}", key, env);
        }
        assert_eq!(get(&env, "HOME"), Some("/root"));
        assert_eq!(
            get(&env, "PATH"),
            Some("/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin")
        );
        assert_eq!(get(&env, "LANG"), Some("C.UTF-8"));
        assert_eq!(get(&env, "TERM"), Some("xterm-256color"));

        for (k, v) in &saved {
            match v {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
        let _ = std::fs::remove_dir_all(&rf);
    }

    /// 宿主透传优先于引擎默认；容器 env 文件再覆盖宿主；用户 -e 最高。
    ///
    /// 本测试是进程内唯一读写 LANG/TERM 的地方（其余测试不碰这两个变量），
    /// 用保存/恢复包裹；CI runner 上这两个变量设什么都不影响断言。
    #[test]
    fn env_command_passthrough_then_file_then_user() {
        let saved_lang = std::env::var_os("LANG");
        let saved_term = std::env::var_os("TERM");
        let saved_lc_all = std::env::var_os("LC_ALL");

        let rf = tmp_rootfs("layers");

        // 宿主透传：宿主设了 LANG/TERM，引擎默认让位。
        std::env::set_var("LANG", "zh_CN.UTF-8");
        std::env::set_var("TERM", "screen-256color");
        std::env::remove_var("LC_ALL");
        let env = kv(&ProotConfig::with_distro_defaults(&rf));
        assert_eq!(get(&env, "LANG"), Some("zh_CN.UTF-8"));
        assert_eq!(get(&env, "TERM"), Some("screen-256color"));

        // 容器 env 文件覆盖宿主透传（rootfs 内定制点说话）。
        std::fs::create_dir_all(rf.join("etc/mox-proot")).unwrap();
        std::fs::write(rf.join("etc/mox-proot/env"), "LANG=ja_JP.UTF-8\n").unwrap();
        let env = kv(&ProotConfig::with_distro_defaults(&rf));
        assert_eq!(get(&env, "LANG"), Some("ja_JP.UTF-8"));
        // 文件没提 TERM，宿主透传值仍在。
        assert_eq!(get(&env, "TERM"), Some("screen-256color"));

        // 用户显式 -e 最高（覆盖文件）。
        let mut cfg = ProotConfig::with_distro_defaults(&rf);
        cfg.env = vec![("LANG".to_string(), "C".to_string())];
        let env = kv(&cfg);
        assert_eq!(get(&env, "LANG"), Some("C"));

        // 恢复宿主环境。
        match saved_lang {
            Some(v) => std::env::set_var("LANG", v),
            None => std::env::remove_var("LANG"),
        }
        match saved_term {
            Some(v) => std::env::set_var("TERM", v),
            None => std::env::remove_var("TERM"),
        }
        match saved_lc_all {
            Some(v) => std::env::set_var("LC_ALL", v),
            None => std::env::remove_var("LC_ALL"),
        }
    }

    /// 用户 -e 给 HOME/PATH 时同样覆盖引擎默认（回归旧语义）。
    #[test]
    fn env_command_user_overrides_home_path() {
        let rf = tmp_rootfs("userhp");
        let mut cfg = ProotConfig::with_distro_defaults(&rf);
        cfg.env = vec![
            ("HOME".to_string(), "/home/u".to_string()),
            ("PATH".to_string(), "/bin".to_string()),
        ];
        let env = kv(&cfg);
        assert_eq!(get(&env, "HOME"), Some("/home/u"));
        assert_eq!(get(&env, "PATH"), Some("/bin"));
        // 同名 key 只出现一次（upsert 不产生重复项）。
        assert_eq!(env.iter().filter(|(k, _)| k == "HOME").count(), 1);
        let _ = std::fs::remove_dir_all(&rf);
    }

    /// env 文件缺失（老 rootfs）不炸：回落宿主/引擎默认。
    #[test]
    fn env_command_missing_file_falls_back() {
        let rf = tmp_rootfs("nofile");
        let cfg = ProotConfig::with_distro_defaults(&rf);
        let env = kv(&cfg);
        assert!(env.iter().all(|(k, _)| !k.is_empty()));
        let _ = std::fs::remove_dir_all(&rf);
    }
}
