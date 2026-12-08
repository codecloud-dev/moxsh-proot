//! 容器 X11 画面回传宿主 GUI（display forwarding）。
//!
//! # 定位：内核侧能力 + 明确协议，GUI 由宿主 App 消费
//!
//! 本模块**不**在 Rust CLI 里画窗口。Android proot 环境没有可依赖的 GUI
//! 工具链，宿主 GUI 是 moxsh-terminal 的 Kotlin App。这里只做两件事：
//! 1. 给定 rootfs + 后端类型，生成**真实可用**的启动配置：注入容器的环境变量、
//!    绑定、容器/宿主两侧的命令、宿主访问地址；
//! 2. 提供 `attach`/`plan`/`detach` 与截图 `capture_frame`，把「转发进程」
//!    的生命周期收敛在本模块，宿主按协议消费（见 docs/x11-display.md）。
//!
//! # 三种后端（对齐 cli.rs 的 VNC/noVNC 配方术语）
//!
//! - `HostDisplay`：复用宿主已运行的 X server，把 `/tmp/.X11-unix` socket
//!   bind 进容器，容器应用直接 `DISPLAY=:0`。**最快，但最危险**。
//! - `Vnc`：容器内 `Xvfb` + `x11vnc`，宿主 VNC client 连 `127.0.0.1:5900`
//!   （PRoot 共享网络栈，本机无需转发；远端用 ssh -L）。
//! - `Novnc`：在 VNC 之上加 `websockify` + noVNC 静态页，宿主浏览器打开
//!   `http://127.0.0.1:36080/vnc.html`。
//!
//! # 安全边界（必须读）
//!
//! **共享 X11 socket 等同于把宿主机 root 权限交给容器**：X server 传统上没有
//! 逐窗口授权，任何能连上 socket 的进程都能 keylogger 全局键盘、截屏、注入
//! 输入。本模块默认在生成的计划里写入醒目警告，并提供 `xauth` cookie 选项
//! （仅授权该 cookie 的客户端可连）；VNC 侧默认 `x11vnc -localhost` 只绑回环，
//! 远端访问必须走 SSH 隧道。任何后端都不替用户静默放开认证。
//!
//! # MFP（一切皆插件）对齐
//!
//! 本模块是 [`crate::proot`] 里的一个**独立、可替换**的 `session-backend`
//! 能力实现，MFP 插槽 id 为 `mox.display.<后端>`。第三方插件可在
//! `initialize` 的 `contributes` 里声明 `{"type":"session-backend",
//! "name":"mox.display.vnc","replace":true}` 替换默认实现；3rd-party 名字
//! 不得使用 `market.`/`kernel.` 保留前缀（[`validate_backend_name`]），
//! 替换目标为 `market.official` 一律拒绝（[`validate_replace_target`]）。
//! 本模块自身零外部依赖（只用 std + 已有 libc），NDK 可编。

use std::fmt::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command;

/// 显示后端错误。错误码字符串对齐 MFP §7（保留名 `ERR_RESERVED_SLOT`）。
#[derive(Debug)]
pub enum DisplayError {
    /// 试图使用 `market.` / `kernel.` 保留插槽名（MFP §0/§5）。
    ReservedName(String),
    /// 未知后端名。
    InvalidBackend(String),
    /// 参数非法（缺 --backend / --rootfs、端口越界等）。
    InvalidArg(String),
    /// 必需二进制不存在。`context` 标明在容器还是宿主侧需要。
    MissingBinary {
        binary: String,
        context: &'static str,
        hint: String,
    },
    /// rootfs 不是目录（attach 需要真实 rootfs）。
    RootfsMissing(String),
    /// 底层 IO。
    Io(std::io::Error),
    /// 截图命令执行失败。
    CaptureFailed(String),
    /// 没有可 detach 的会话。
    NoSession(String),
}

impl DisplayError {
    /// MFP 风格错误码（便于宿主/脚本稳定判定）。
    pub fn code(&self) -> &'static str {
        match self {
            DisplayError::ReservedName(_) => "ERR_RESERVED_SLOT",
            DisplayError::InvalidBackend(_)
            | DisplayError::InvalidArg(_)
            | DisplayError::RootfsMissing(_) => "ERR_INVALID_ARG",
            DisplayError::MissingBinary { .. } => "ERR_MISSING_BINARY",
            DisplayError::Io(_) => "ERR_IO",
            DisplayError::CaptureFailed(_) => "ERR_CAPTURE",
            DisplayError::NoSession(_) => "ERR_NO_SESSION",
        }
    }

    fn missing_binary(name: &str, context: &'static str) -> Self {
        DisplayError::MissingBinary {
            binary: name.to_string(),
            context,
            hint: install_hint(name),
        }
    }
}

impl fmt::Display for DisplayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DisplayError::ReservedName(n) => {
                write!(f, "{}: 保留插槽名不可使用: {}", self.code(), n)
            }
            DisplayError::InvalidBackend(b) => write!(
                f,
                "{}: 未知显示后端 {}（可选 host | vnc | novnc）",
                self.code(),
                b
            ),
            DisplayError::InvalidArg(m) => write!(f, "{}: {}", self.code(), m),
            DisplayError::MissingBinary {
                binary,
                context,
                hint,
            } => write!(
                f,
                "{}: {} 侧缺少二进制 {}；安装指引: {}",
                self.code(),
                context,
                binary,
                hint
            ),
            DisplayError::RootfsMissing(p) => {
                write!(f, "{}: rootfs 不是目录: {}", self.code(), p)
            }
            DisplayError::Io(e) => write!(f, "{}: {}", self.code(), e),
            DisplayError::CaptureFailed(m) => write!(f, "{}: {}", self.code(), m),
            DisplayError::NoSession(m) => write!(f, "{}: {}", self.code(), m),
        }
    }
}

impl std::error::Error for DisplayError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            DisplayError::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for DisplayError {
    fn from(e: std::io::Error) -> Self {
        DisplayError::Io(e)
    }
}

/// 各二进制的安装指引（明确可执行，不假装成功）。
fn install_hint(name: &str) -> String {
    let hint = match name {
        "Xvfb" => "apt install xvfb（容器内）/ pkg install xorg-server-xvfb",
        "x11vnc" => "apt install x11vnc（容器内）",
        "websockify" => "apt install websockify novnc（容器内）或 pip install websockify",
        "socat" => "apt install socat / pkg install socat",
        "xauth" => "apt install xauth / pkg install xauth",
        "ssh" => "apt install openssh-client / pkg install openssh",
        "import" => "apt install imagemagick / pkg install imagemagick",
        "xwd" => "apt install x11-apps / pkg install xorg-apps",
        _ => "请用容器/宿主的发行版包管理器安装该二进制",
    };
    hint.to_string()
}

/// 三种后端策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayBackend {
    /// 复用宿主 DISPLAY + 共享 `/tmp/.X11-unix`。
    HostDisplay,
    /// 容器内 Xvfb + VNC server，宿主 VNC client 连接。
    Vnc,
    /// VNC + websockify/noVNC，宿主浏览器打开。
    Novnc,
}

impl DisplayBackend {
    /// 解析 CLI `--backend` 值；接受 `host-display` 作为 `host` 的别名。
    pub fn parse(value: &str) -> Result<Self, DisplayError> {
        match value.trim() {
            "host" | "host-display" => Ok(DisplayBackend::HostDisplay),
            "vnc" => Ok(DisplayBackend::Vnc),
            "novnc" => Ok(DisplayBackend::Novnc),
            other => Err(DisplayError::InvalidBackend(other.to_string())),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            DisplayBackend::HostDisplay => "host",
            DisplayBackend::Vnc => "vnc",
            DisplayBackend::Novnc => "novnc",
        }
    }

    /// MFP `session-backend` 插槽 id（插件可用 `replace` 指向它）。
    pub fn slot_id(self) -> &'static str {
        match self {
            DisplayBackend::HostDisplay => "mox.display.host",
            DisplayBackend::Vnc => "mox.display.vnc",
            DisplayBackend::Novnc => "mox.display.novnc",
        }
    }

    fn title(self) -> &'static str {
        match self {
            DisplayBackend::HostDisplay => "宿主 X11 直连（共享 socket）",
            DisplayBackend::Vnc => "容器 Xvfb + VNC",
            DisplayBackend::Novnc => "容器 Xvfb + VNC + noVNC",
        }
    }

    /// MFP `initialize` 响应里 `contributes` 的一条 NDJSON 声明。
    ///
    /// 名字是本模块自身 id（非保留前缀），`replaceable:true` 表示允许第三方
    /// 插件替换它——符合 MFP §0「其余一切皆可替换」。
    pub fn contribution_json(self) -> String {
        format!(
            "{{\"type\":\"session-backend\",\"name\":\"{}\",\"title\":\"{}\",\"replaceable\":true}}",
            self.slot_id(),
            self.title()
        )
    }
}

/// 校验第三方 display 后端名（MFP §5：保留前缀 `market.` / `kernel.` 禁用）。
pub fn validate_backend_name(name: &str) -> Result<(), DisplayError> {
    if name.is_empty() {
        return Err(DisplayError::InvalidArg("后端名不能为空".to_string()));
    }
    if name.starts_with("market.") || name.starts_with("kernel.") {
        return Err(DisplayError::ReservedName(name.to_string()));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(DisplayError::InvalidArg(format!(
            "后端名只能含字母数字与 . _ -：{}",
            name
        )));
    }
    Ok(())
}

/// 校验插件 `replace` 目标（MFP §0/§3：替换 `market.official` 或任何保留
/// 前缀一律 `ERR_RESERVED_SLOT`）。
pub fn validate_replace_target(target: &str) -> Result<(), DisplayError> {
    if target == "market.official" || target.starts_with("market.") || target.starts_with("kernel.")
    {
        return Err(DisplayError::ReservedName(target.to_string()));
    }
    validate_backend_name(target)
}

/// 配置生成参数。默认值覆盖常见场景，CLI 可逐项覆盖。
#[derive(Debug, Clone)]
pub struct DisplayOptions {
    /// 宿主 X display（仅 HostDisplay 用），如 `:0`。
    pub display: String,
    /// 容器内 Xvfb display（Vnc/Novnc 用），如 `:99`。
    pub guest_display: String,
    /// VNC 端口（默认 5900）。
    pub vnc_port: u16,
    /// noVNC HTTP 端口（默认 36080）。
    pub http_port: u16,
    /// Xvfb 屏宽 / 高 / 色深。
    pub width: u16,
    pub height: u16,
    pub depth: u8,
    /// xauth cookie 宿主路径（给了则生成 cookie 命令并 bind 进容器）。
    pub xauth: Option<PathBuf>,
    /// 容器内 VNC 认证文件（给了则 `x11vnc -rfbauth`，否则 `-localhost`）。
    pub vnc_passwd: Option<PathBuf>,
    /// 是否生成 socat：把仅监听 Unix socket 的宿主 X 桥接到 TCP（可选）。
    pub forward_via_tcp: bool,
    /// 远端访问用的 ssh 目标（`user@host`）；给了才生成 ssh -L 命令。
    pub ssh_target: Option<String>,
}

impl Default for DisplayOptions {
    fn default() -> Self {
        DisplayOptions {
            display: ":0".to_string(),
            guest_display: ":99".to_string(),
            vnc_port: 5900,
            http_port: 36080,
            width: 1280,
            height: 720,
            depth: 24,
            xauth: None,
            vnc_passwd: None,
            forward_via_tcp: false,
            ssh_target: None,
        }
    }
}

/// 一条转发/准备命令，明确标注执行上下文，避免「宿主该跑的塞进容器」。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardCommand {
    pub label: String,
    /// argv[0] 为二进制名，其余为参数（不用 sh -c，避免注入）。
    pub argv: Vec<String>,
    pub context: CommandContext,
    /// 必需命令会由 `attach` 真实执行；可选命令只打印建议。
    pub required: bool,
    pub note: String,
}

/// 命令执行上下文。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandContext {
    /// 在容器里执行（由 recipe / `mox-proot ... -- sh -c` 落地）。
    Container,
    /// 在宿主上执行（socat / ssh -L / xauth）。
    Host,
}

impl CommandContext {
    pub fn as_str(self) -> &'static str {
        match self {
            CommandContext::Container => "容器",
            CommandContext::Host => "宿主",
        }
    }
}

/// 一次 display 配置的完整生成结果（纯数据，可序列化/渲染）。
#[derive(Debug, Clone)]
pub struct DisplayConfig {
    pub backend: DisplayBackend,
    pub rootfs: PathBuf,
    pub slot_id: String,
    /// 注入容器的 `KEY=VALUE`（交给 ProotConfig::env）。
    pub container_env: Vec<(String, String)>,
    /// 容器绑定表 `(guest, host)`。
    pub container_bindings: Vec<(String, String)>,
    pub commands: Vec<ForwardCommand>,
    /// 宿主如何看到画面。
    pub host_access: String,
    /// 必须的安全/限制提示。
    pub warnings: Vec<String>,
    /// 容器内需要存在的二进制（preflight 会查 rootfs）。
    pub container_binaries: Vec<String>,
    /// 宿主侧需要存在的二进制（preflight 会查 PATH）。
    pub host_binaries: Vec<String>,
}

/// 生成显示配置。**纯函数**：不执行、不写盘、不检查二进制（那些在
/// [`preflight_with_path`] / [`attach_with_path`] 里做，便于 plan 无副作用）。
pub fn plan_display(
    rootfs: &Path,
    backend: DisplayBackend,
    opts: &DisplayOptions,
) -> Result<DisplayConfig, DisplayError> {
    // 参数边界：端口/分辨率非法早失败，避免生成「看起来能用」的配置。
    if opts.vnc_port == 0 || opts.width == 0 || opts.height == 0 || opts.depth == 0 {
        return Err(DisplayError::InvalidArg(
            "端口与分辨率/色深必须 > 0".to_string(),
        ));
    }
    let mut cfg = DisplayConfig {
        backend,
        rootfs: rootfs.to_path_buf(),
        slot_id: backend.slot_id().to_string(),
        container_env: Vec::new(),
        container_bindings: Vec::new(),
        commands: Vec::new(),
        host_access: String::new(),
        warnings: Vec::new(),
        container_binaries: Vec::new(),
        host_binaries: Vec::new(),
    };

    match backend {
        DisplayBackend::HostDisplay => {
            cfg.container_env
                .push(("DISPLAY".into(), opts.display.clone()));
            cfg.container_bindings
                .push(("/tmp/.X11-unix".into(), "/tmp/.X11-unix".into()));
            cfg.host_access = format!("宿主 X server {}（容器应用同 DISPLAY）", opts.display);
            cfg.warnings.push(
                "共享 X11 socket 等同于把宿主 root 交给容器：任一容器进程可全局键盘记录/截屏/注入输入。仅用于可信容器。".into(),
            );
            cfg.warnings.push(
                "强烈建议用 --xauth 指向 0600 cookie 并仅授权该容器；否则 X server 无认证时风险不可控。".into(),
            );
            if let Some(cookie) = &opts.xauth {
                let guest_cookie = "/root/.Xauthority";
                cfg.container_env
                    .push(("XAUTHORITY".into(), guest_cookie.into()));
                cfg.container_bindings
                    .push((guest_cookie.into(), cookie.display().to_string()));
                cfg.host_binaries.push("xauth".into());
                cfg.commands.push(ForwardCommand {
                    label: "生成 xauth cookie（宿主，仅此容器持有）".into(),
                    argv: vec![
                        "xauth".into(),
                        "-f".into(),
                        cookie.display().to_string(),
                        "generate".into(),
                        opts.display.clone(),
                        ".".into(),
                        "timeout".into(),
                        "0".into(),
                    ],
                    context: CommandContext::Host,
                    required: true,
                    note: "生成后把 cookie 文件权限收紧为 0600（本引擎会写盘收紧）。".into(),
                });
            } else {
                cfg.warnings.push(
                    "未提供 --xauth：容器以无 cookie 方式连接宿主 X server（若 X server 本身无认证，等于完全敞开）。".into(),
                );
            }
            if opts.forward_via_tcp {
                let n = display_number(&opts.display);
                let sock = format!("/tmp/.X11-unix/X{}", n);
                let port = 6000 + n;
                cfg.host_binaries.push("socat".into());
                cfg.commands.push(ForwardCommand {
                    label: "X11 Unix socket → TCP 桥接（可选路径）".into(),
                    argv: vec![
                        "socat".into(),
                        format!("TCP-LISTEN:{},fork,reuseaddr", port),
                        format!("UNIX-CONNECT:{}", sock),
                    ],
                    context: CommandContext::Host,
                    required: true,
                    note: "仅当容器应用只能用 TCP DISPLAY（如 DISPLAY=127.0.0.1:0）时需要；Unix socket 已 bind 共享，通常无需执行。".into(),
                });
                cfg.warnings.push(
                    "socat 桥接把 X server 暴露到 TCP 回环端口；非本地网络访问必须再加 SSH 隧道。"
                        .into(),
                );
            }
        }
        DisplayBackend::Vnc | DisplayBackend::Novnc => {
            cfg.container_env
                .push(("DISPLAY".into(), opts.guest_display.clone()));
            cfg.container_env
                .push(("VNC_PORT".into(), opts.vnc_port.to_string()));
            cfg.container_binaries.push("Xvfb".into());
            cfg.container_binaries.push("x11vnc".into());
            cfg.warnings.push(
                "容器内 Xvfb 是独立虚拟屏，不接触宿主 X server；但 VNC 端口一旦对外可见，任何客户端都可操控该桌面。".into(),
            );
            let screen = format!("{}x{}x{}", opts.width, opts.height, opts.depth);
            cfg.commands.push(ForwardCommand {
                label: "启动容器 Xvfb 虚拟屏".into(),
                argv: vec![
                    "Xvfb".into(),
                    opts.guest_display.clone(),
                    "-screen".into(),
                    "0".into(),
                    screen,
                    "-nolisten".into(),
                    "tcp".into(),
                ],
                context: CommandContext::Container,
                required: true,
                note: "在容器内执行（配方或 `mox-proot ... -- sh -c`）。".into(),
            });
            let mut vnc_argv = vec![
                "x11vnc".into(),
                "-display".into(),
                opts.guest_display.clone(),
                "-rfbport".into(),
                opts.vnc_port.to_string(),
                "-forever".into(),
                "-shared".into(),
            ];
            if let Some(passwd) = &opts.vnc_passwd {
                let guest_auth_path = "/root/.vnc/passwd";
                vnc_argv.push("-rfbauth".into());
                vnc_argv.push(guest_auth_path.into());
                cfg.container_bindings
                    .push((guest_auth_path.into(), passwd.display().to_string()));
                cfg.warnings
                    .push("VNC 密码文件已绑定进容器；请确认其为 0600 且不含可猜测口令。".into());
            } else {
                vnc_argv.push("-localhost".into());
                cfg.warnings.push(
                    "未指定 --vnc-passwd：x11vnc 加 -localhost 只绑回环，远端访问必须走 SSH 隧道。"
                        .into(),
                );
            }
            cfg.commands.push(ForwardCommand {
                label: "启动 VNC server".into(),
                argv: vnc_argv,
                context: CommandContext::Container,
                required: true,
                note: "PRoot 共享宿主网络栈：127.0.0.1:<VNC_PORT> 本机即可直连。".into(),
            });
            cfg.host_access = format!("VNC viewer → 127.0.0.1:{}", opts.vnc_port);

            if backend == DisplayBackend::Novnc {
                cfg.container_binaries.push("websockify".into());
                cfg.container_env
                    .push(("NOVNC_PORT".into(), opts.http_port.to_string()));
                cfg.commands.push(ForwardCommand {
                    label: "启动 noVNC HTTP 网关".into(),
                    argv: vec![
                        "websockify".into(),
                        opts.http_port.to_string(),
                        format!("127.0.0.1:{}", opts.vnc_port),
                        "--web".into(),
                        "/usr/share/novnc".into(),
                    ],
                    context: CommandContext::Container,
                    required: true,
                    note: "容器内需安装 novnc 静态页（默认 /usr/share/novnc）。".into(),
                });
                cfg.host_access = format!("浏览器 → http://127.0.0.1:{}/vnc.html", opts.http_port);
                cfg.warnings.push(
                    "noVNC HTTP 端口默认无认证且走明文；只应在宿主本机访问，远端必须 SSH 隧道。"
                        .into(),
                );
            }

            if let Some(target) = &opts.ssh_target {
                if target.is_empty() {
                    return Err(DisplayError::InvalidArg(
                        "--ssh-target 不能为空".to_string(),
                    ));
                }
                let port = if backend == DisplayBackend::Novnc {
                    opts.http_port
                } else {
                    opts.vnc_port
                };
                cfg.host_binaries.push("ssh".into());
                cfg.commands.push(ForwardCommand {
                    label: "远端安全访问（SSH 本地端口转发）".into(),
                    argv: vec![
                        "ssh".into(),
                        "-N".into(),
                        "-L".into(),
                        format!("{}:127.0.0.1:{}", port, port),
                        target.clone(),
                    ],
                    context: CommandContext::Host,
                    required: false,
                    note: "可选：本地 App 直连 127.0.0.1 无需转发；远程机器才需要。".into(),
                });
            }
        }
    }
    Ok(cfg)
}

/// 从 `DISPLAY=:0.0` 取显示号（X TCP 端口 = 6000 + n）。
fn display_number(display: &str) -> u16 {
    let tail = display.rsplit(':').next().unwrap_or("0");
    let num = tail.split('.').next().unwrap_or("0");
    num.parse().unwrap_or(0)
}

/// 查二进制：PATH 扫描（std only）。`name` 含 `/` 时按路径直接判定。
fn find_binary_in(path_env: &str, name: &str) -> Option<PathBuf> {
    if name.contains('/') {
        let p = Path::new(name);
        return p.is_file().then(|| p.to_path_buf());
    }
    for dir in path_env.split(':') {
        let base = if dir.is_empty() { "." } else { dir };
        let candidate = Path::new(base).join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// 检查容器 rootfs 内是否装了必需二进制（查 `usr/bin` / `bin` / `usr/local/bin`）。
pub fn check_container_binaries(
    rootfs: &Path,
    names: &[String],
) -> Result<Vec<PathBuf>, DisplayError> {
    let mut found = Vec::with_capacity(names.len());
    for name in names {
        let mut hit = None;
        for rel in [
            format!("usr/bin/{}", name),
            format!("bin/{}", name),
            format!("usr/local/bin/{}", name),
        ] {
            let p = rootfs.join(rel);
            if p.is_file() {
                hit = Some(p);
                break;
            }
        }
        match hit {
            Some(p) => found.push(p),
            // 容器侧二进制缺失是明确的错误路径，附安装指引。
            None => return Err(DisplayError::missing_binary(name, "容器")),
        }
    }
    Ok(found)
}

/// 预检查：容器二进制（rootfs 内）+ 宿主二进制（PATH）。缺任一即明确报错。
pub fn preflight_with_path(cfg: &DisplayConfig, path_env: &str) -> Result<(), DisplayError> {
    check_container_binaries(&cfg.rootfs, &cfg.container_binaries)?;
    for name in &cfg.host_binaries {
        if find_binary_in(path_env, name).is_none() {
            return Err(DisplayError::missing_binary(name, "宿主"));
        }
    }
    Ok(())
}

/// 用真实进程 PATH 预检查。
pub fn preflight(cfg: &DisplayConfig) -> Result<(), DisplayError> {
    let path = std::env::var("PATH").unwrap_or_default();
    preflight_with_path(cfg, &path)
}

/// 把配置渲染成人类可读 plan（不执行）。
pub fn render_plan(cfg: &DisplayConfig) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "# mox-proot display 计划（backend={}，未执行）",
        cfg.backend.as_str()
    );
    let _ = writeln!(out, "- MFP 插槽: {} (session-backend, 可替换)", cfg.slot_id);
    let _ = writeln!(out, "- rootfs: {}", cfg.rootfs.display());
    let _ = writeln!(out, "- 宿主访问: {}", cfg.host_access);

    out.push_str("\n容器环境变量:\n");
    if cfg.container_env.is_empty() {
        out.push_str("  （无）\n");
    } else {
        for (k, v) in &cfg.container_env {
            let _ = writeln!(out, "  {}={}", k, v);
        }
    }

    out.push_str("\n容器绑定:\n");
    if cfg.container_bindings.is_empty() {
        out.push_str("  （无）\n");
    } else {
        for (guest, host) in &cfg.container_bindings {
            let _ = writeln!(out, "  {} <- {}", guest, host);
        }
    }

    for ctx in [CommandContext::Container, CommandContext::Host] {
        let list: Vec<&ForwardCommand> = cfg.commands.iter().filter(|c| c.context == ctx).collect();
        if list.is_empty() {
            continue;
        }
        let _ = writeln!(out, "\n需要在{}执行:", ctx.as_str());
        for c in list {
            let _ = writeln!(out, "  $ {}", shell_join(&c.argv));
            let _ = writeln!(
                out,
                "    [{}] {}{}",
                if c.required { "必需" } else { "可选" },
                c.note,
                if c.note.is_empty() { "" } else { " " }
            );
        }
    }

    out.push_str("\n安全与限制:\n");
    for w in &cfg.warnings {
        let _ = writeln!(out, "  ! {}", w);
    }
    if cfg.warnings.is_empty() {
        out.push_str("  （无）\n");
    }
    out
}

/// 机读 plan（NDJSON 风格单行 JSON，不含 ANSI）。
pub fn render_plan_json(cfg: &DisplayConfig) -> String {
    let mut out = String::new();
    let _ = write!(
        out,
        "{{\"backend\":\"{}\",\"slot\":\"{}\",\"rootfs\":\"{}\",\"env\":{{",
        cfg.backend.as_str(),
        cfg.slot_id,
        json_escape(&cfg.rootfs.display().to_string())
    );
    for (i, (k, v)) in cfg.container_env.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(out, "\"{}\":\"{}\"", json_escape(k), json_escape(v));
    }
    out.push_str("},\"commands\":[");
    for (i, c) in cfg.commands.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        // 每个 argv 元素都要带引号，否则整份 JSON 不可解析（曾漏此步）。
        let argv: Vec<String> = c
            .argv
            .iter()
            .map(|s| format!("\"{}\"", json_escape(s)))
            .collect();
        let _ = write!(
            out,
            "{{\"label\":\"{}\",\"context\":\"{}\",\"required\":{},\"argv\":[{}]}}",
            json_escape(&c.label),
            c.context.as_str(),
            c.required,
            argv.join(",")
        );
    }
    let _ = write!(
        out,
        "],\"host_access\":\"{}\",\"warnings\":[",
        json_escape(&cfg.host_access)
    );
    for (i, w) in cfg.warnings.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(out, "\"{}\"", json_escape(w));
    }
    out.push_str("]}");
    out
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c < ' ' => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn shell_join(args: &[String]) -> String {
    args.iter()
        .map(|a| {
            if a.chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_./:=,".contains(c))
            {
                a.clone()
            } else {
                format!("'{}'", a.replace('\'', "'\\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// attach 结果报告。
#[derive(Debug)]
pub struct AttachReport {
    pub config: DisplayConfig,
    /// 实际拉起的宿主转发进程 PID（vnc/novnc 本机直连时为空）。
    pub pids: Vec<u32>,
    pub session_file: Option<PathBuf>,
}

/// 执行 attach：先 preflight，再 spawn **必需且宿主上下文** 的转发命令，
/// 把 PID 写入会话文件供 detach 回收。容器命令只打印，不在此处执行
/// （真正执行需经 proot 引擎，交给配方/调用方，避免本模块误入引擎重入）。
pub fn attach_with_path(
    rootfs: &Path,
    backend: DisplayBackend,
    opts: &DisplayOptions,
    path_env: &str,
) -> Result<AttachReport, DisplayError> {
    if !rootfs.is_dir() {
        return Err(DisplayError::RootfsMissing(rootfs.display().to_string()));
    }
    let cfg = plan_display(rootfs, backend, opts)?;
    preflight_with_path(&cfg, path_env)?;

    let mut pids = Vec::new();
    for cmd in cfg
        .commands
        .iter()
        .filter(|c| c.required && c.context == CommandContext::Host)
    {
        // 二进制已在 preflight 校验过；这里再解析得到真实路径，避免 PATH 漂移。
        let bin = find_binary_in(path_env, &cmd.argv[0])
            .ok_or_else(|| DisplayError::missing_binary(&cmd.argv[0], "宿主"))?;
        let child = Command::new(bin).args(&cmd.argv[1..]).spawn()?;
        pids.push(child.id());
    }

    let session_file = if pids.is_empty() {
        None
    } else {
        let file = session_file(backend);
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut text = format!(
            "# backend={}\n# rootfs={}\n",
            backend.as_str(),
            rootfs.display()
        );
        for pid in &pids {
            let _ = writeln!(text, "{}", pid);
        }
        std::fs::write(&file, text)?;
        Some(file)
    };

    Ok(AttachReport {
        config: cfg,
        pids,
        session_file,
    })
}

/// 会话文件路径：`$MOX_ROOT/display/<backend>.session`。
fn session_file(backend: DisplayBackend) -> PathBuf {
    crate::proot::settings::default_root_dir()
        .join("display")
        .join(format!("{}.session", backend.as_str()))
}

/// detach：读取会话文件里的 PID 并 SIGTERM 回收，删除会话文件。
/// 返回被终止的进程数；无会话文件时明确 `NoSession`。
pub fn detach(backend: Option<DisplayBackend>) -> Result<usize, DisplayError> {
    let targets: Vec<DisplayBackend> = match backend {
        Some(b) => vec![b],
        None => vec![
            DisplayBackend::HostDisplay,
            DisplayBackend::Vnc,
            DisplayBackend::Novnc,
        ],
    };
    let mut killed = 0usize;
    let mut any_file = false;
    for b in targets {
        let file = session_file(b);
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        any_file = true;
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Ok(pid) = line.parse::<libc::pid_t>() {
                // 进程已退出时 ESRCH 属正常，忽略；其他失败也不阻断清理。
                let _ = unsafe { libc::kill(pid, libc::SIGTERM) };
                killed += 1;
            }
        }
        let _ = std::fs::remove_file(&file);
    }
    if !any_file {
        return Err(DisplayError::NoSession(
            "没有活动的 display 转发会话（先运行 display attach）".to_string(),
        ));
    }
    Ok(killed)
}

/// 截屏后端。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureMethod {
    /// ImageMagick `import -window root`（输出 PNG/JPG 取决于扩展名）。
    Import,
    /// X11 `xwd -root -out`（输出 XWD 位图）。
    Xwd,
}

impl CaptureMethod {
    pub fn parse(value: &str) -> Result<Self, DisplayError> {
        match value {
            "import" | "imagemagick" => Ok(CaptureMethod::Import),
            "xwd" => Ok(CaptureMethod::Xwd),
            other => Err(DisplayError::InvalidArg(format!(
                "未知截图方法 {}（可选 import | xwd）",
                other
            ))),
        }
    }

    pub fn binary(self) -> &'static str {
        match self {
            CaptureMethod::Import => "import",
            CaptureMethod::Xwd => "xwd",
        }
    }
}

/// 截图命令 argv（纯函数，便于单测与 plan 展示）。
pub fn capture_command(method: CaptureMethod, output: &Path) -> Vec<String> {
    let out = output.display().to_string();
    match method {
        CaptureMethod::Import => vec!["import".into(), "-window".into(), "root".into(), out],
        CaptureMethod::Xwd => vec![
            "xwd".into(),
            "-root".into(),
            "-silent".into(),
            "-out".into(),
            out,
        ],
    }
}

/// 真实截图：先在给定 PATH 查二进制，缺失则明确 Err（含安装指引），
/// 绝不假装成功。命令以 `DISPLAY=<display>` 执行，参数不含 shell。
pub fn capture_frame_with_path(
    method: CaptureMethod,
    display: &str,
    output: &Path,
    path_env: &str,
) -> Result<(), DisplayError> {
    let bin_name = method.binary();
    let bin = find_binary_in(path_env, bin_name)
        .ok_or_else(|| DisplayError::missing_binary(bin_name, "宿主"))?;
    let argv = capture_command(method, output);
    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let status = Command::new(bin)
        .args(&argv[1..])
        .env("DISPLAY", display)
        .status()?;
    if !status.success() {
        return Err(DisplayError::CaptureFailed(format!(
            "截图命令退出码 {:?}",
            status.code()
        )));
    }
    Ok(())
}

/// 用真实 PATH 截图。
pub fn capture_frame(
    method: CaptureMethod,
    display: &str,
    output: &Path,
) -> Result<(), DisplayError> {
    let path = std::env::var("PATH").unwrap_or_default();
    capture_frame_with_path(method, display, output, &path)
}

/// 解析 display 子命令的公共参数。
struct CliArgs {
    action: String,
    backend: Option<DisplayBackend>,
    rootfs: Option<PathBuf>,
    opts: DisplayOptions,
    json: bool,
}

fn next_value<'a>(args: &'a [String], i: &mut usize, flag: &str) -> Result<&'a str, DisplayError> {
    *i += 1;
    args.get(*i)
        .map(String::as_str)
        .ok_or_else(|| DisplayError::InvalidArg(format!("{} 缺少参数值", flag)))
}

fn parse_display_args(args: &[String]) -> Result<CliArgs, DisplayError> {
    let action = args
        .first()
        .ok_or_else(|| DisplayError::InvalidArg("缺少动作 attach|plan|detach".to_string()))?
        .clone();
    if !matches!(action.as_str(), "attach" | "plan" | "detach") {
        return Err(DisplayError::InvalidArg(format!(
            "未知动作 {}（可选 attach | plan | detach）",
            action
        )));
    }
    let mut out = CliArgs {
        action,
        backend: None,
        rootfs: None,
        opts: DisplayOptions::default(),
        json: false,
    };
    let mut i = 1usize;
    while i < args.len() {
        let flag = args[i].as_str();
        match flag {
            "--backend" | "-b" => {
                out.backend = Some(DisplayBackend::parse(next_value(args, &mut i, flag)?)?);
            }
            "--rootfs" | "-r" => {
                out.rootfs = Some(PathBuf::from(next_value(args, &mut i, flag)?));
            }
            "--display" => {
                out.opts.display = next_value(args, &mut i, flag)?.to_string();
            }
            "--guest-display" => {
                out.opts.guest_display = next_value(args, &mut i, flag)?.to_string();
            }
            "--vnc-port" => {
                out.opts.vnc_port = next_value(args, &mut i, flag)?
                    .parse()
                    .map_err(|_| DisplayError::InvalidArg("--vnc-port 必须是数字".into()))?;
            }
            "--http-port" => {
                out.opts.http_port = next_value(args, &mut i, flag)?
                    .parse()
                    .map_err(|_| DisplayError::InvalidArg("--http-port 必须是数字".into()))?;
            }
            "--width" => {
                out.opts.width = next_value(args, &mut i, flag)?
                    .parse()
                    .map_err(|_| DisplayError::InvalidArg("--width 必须是数字".into()))?;
            }
            "--height" => {
                out.opts.height = next_value(args, &mut i, flag)?
                    .parse()
                    .map_err(|_| DisplayError::InvalidArg("--height 必须是数字".into()))?;
            }
            "--depth" => {
                out.opts.depth = next_value(args, &mut i, flag)?
                    .parse()
                    .map_err(|_| DisplayError::InvalidArg("--depth 必须是数字".into()))?;
            }
            "--xauth" => {
                out.opts.xauth = Some(PathBuf::from(next_value(args, &mut i, flag)?));
            }
            "--vnc-passwd" => {
                out.opts.vnc_passwd = Some(PathBuf::from(next_value(args, &mut i, flag)?));
            }
            "--ssh-target" => {
                out.opts.ssh_target = Some(next_value(args, &mut i, flag)?.to_string());
            }
            "--tcp-forward" => out.opts.forward_via_tcp = true,
            "--json" => out.json = true,
            other => {
                return Err(DisplayError::InvalidArg(format!("未知参数 {}", other)));
            }
        }
        i += 1;
    }
    Ok(out)
}

/// `mox-proot display ...` 的 CLI 入口。返回进程退出码。
pub fn run_display_cli(args: &[String]) -> i32 {
    if args.is_empty() || args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{}", display_help());
        return 0;
    }
    let parsed = match parse_display_args(args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("mox-proot: {}", e);
            return 2;
        }
    };
    // detach 不需要 rootfs；不带 --backend 时回收全部会话。
    if parsed.action == "detach" {
        return match detach(parsed.backend) {
            Ok(n) => {
                println!("已终止 {} 个 display 转发进程", n);
                0
            }
            Err(e) => {
                eprintln!("mox-proot: {}", e);
                1
            }
        };
    }
    let backend = match parsed.backend {
        Some(b) => b,
        None => {
            eprintln!("mox-proot: attach/plan 必须指定 --backend host|vnc|novnc");
            return 2;
        }
    };

    let rootfs = match parsed.rootfs {
        Some(p) => p,
        None => {
            eprintln!("mox-proot: attach/plan 必须指定 --rootfs <目录>");
            return 2;
        }
    };

    let result = match parsed.action.as_str() {
        "plan" => plan_display(&rootfs, backend, &parsed.opts).map(|cfg| {
            if parsed.json {
                println!("{}", render_plan_json(&cfg));
            } else {
                print!("{}", render_plan(&cfg));
            }
        }),
        "attach" => {
            let path = std::env::var("PATH").unwrap_or_default();
            attach_with_path(&rootfs, backend, &parsed.opts, &path).map(|r| {
                println!(
                    "display attach 完成：backend={}，宿主转发 PID={:?}",
                    r.config.backend.as_str(),
                    r.pids
                );
                print!("{}", render_plan(&r.config));
                if r.pids.is_empty() {
                    println!(
                        "提示：本机直连无需宿主转发；按上方「需要在容器执行」的命令启动 Xvfb/VNC。"
                    );
                }
            })
        }
        _ => unreachable!("parse_display_args 已校验 action"),
    };

    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("mox-proot: {}", e);
            1
        }
    }
}

/// display 子命令帮助文本。
pub fn display_help() -> String {
    // 用 raw string 保留缩进（普通字符串的行尾 `\` 会吃掉下一行前导空白）。
    r#"mox-proot display — 容器 X11 画面回传宿主 GUI

用法:
  mox-proot display plan    --backend host|vnc|novnc --rootfs <目录> [选项]
  mox-proot display attach  --backend host|vnc|novnc --rootfs <目录> [选项]
  mox-proot display detach  [--backend host|vnc|novnc]

后端:
  host   复用宿主 DISPLAY，共享 /tmp/.X11-unix socket（最快，风险最高）
  vnc    容器内 Xvfb + x11vnc，宿主 VNC client 连 127.0.0.1:5900
  novnc  VNC + websockify，浏览器打开 http://127.0.0.1:36080/vnc.html

选项:
  --display :0          宿主 X display（host 后端）
  --guest-display :99   容器 Xvfb display（vnc/novnc）
  --vnc-port 5900       VNC 端口；--http-port 36080 noVNC 端口
  --width 1280 --height 720 --depth 24   Xvfb 屏幕参数
  --xauth <path>        生成并绑定 xauth cookie（强烈建议 host 后端使用）
  --vnc-passwd <path>   绑定 VNC 密码文件；缺省 x11vnc -localhost
  --ssh-target u@host   生成 ssh -L 远端访问命令（可选）
  --tcp-forward         生成 socat Unix socket→TCP 桥接（仅 host 后端）
  --json                plan 输出机读 JSON

安全：共享 X11 socket 等同交出宿主 root。详见 docs/x11-display.md。
"#
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rf(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("mox-x11-test-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn env_get<'a>(cfg: &'a DisplayConfig, key: &str) -> Option<&'a str> {
        cfg.container_env
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    #[test]
    fn backend_parse_and_slot_id() {
        assert_eq!(
            DisplayBackend::parse("host").unwrap(),
            DisplayBackend::HostDisplay
        );
        assert_eq!(
            DisplayBackend::parse("host-display").unwrap(),
            DisplayBackend::HostDisplay
        );
        assert_eq!(DisplayBackend::parse("vnc").unwrap(), DisplayBackend::Vnc);
        assert_eq!(
            DisplayBackend::parse("novnc").unwrap(),
            DisplayBackend::Novnc
        );
        assert!(DisplayBackend::parse("wayland").is_err());
        assert_eq!(DisplayBackend::Vnc.slot_id(), "mox.display.vnc");
    }

    #[test]
    fn mfp_contribution_is_session_backend_and_replaceable() {
        let json = DisplayBackend::Vnc.contribution_json();
        assert!(json.contains("\"type\":\"session-backend\""));
        assert!(json.contains("\"name\":\"mox.display.vnc\""));
        assert!(json.contains("\"replaceable\":true"));
        assert_eq!(json.matches('{').count(), json.matches('}').count());
    }

    #[test]
    fn host_display_plan_env_binding_and_socat() {
        let root = rf("host");
        let opts = DisplayOptions {
            forward_via_tcp: true,
            ..Default::default()
        };
        let cfg = plan_display(&root, DisplayBackend::HostDisplay, &opts).unwrap();
        assert_eq!(env_get(&cfg, "DISPLAY"), Some(":0"));
        assert!(cfg
            .container_bindings
            .contains(&("/tmp/.X11-unix".into(), "/tmp/.X11-unix".into())));
        let socat = cfg
            .commands
            .iter()
            .find(|c| c.argv[0] == "socat")
            .expect("tcp-forward 应生成 socat 命令");
        assert_eq!(socat.context, CommandContext::Host);
        assert!(socat
            .argv
            .iter()
            .any(|a| a == "TCP-LISTEN:6000,fork,reuseaddr"));
        assert!(socat
            .argv
            .iter()
            .any(|a| a == "UNIX-CONNECT:/tmp/.X11-unix/X0"));
        assert!(render_plan(&cfg).contains("等同于把宿主 root 交给容器"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn host_display_without_xauth_warns() {
        let root = rf("host-noxauth");
        let cfg = plan_display(
            &root,
            DisplayBackend::HostDisplay,
            &DisplayOptions::default(),
        )
        .unwrap();
        assert!(!cfg.container_env.iter().any(|(k, _)| k == "XAUTHORITY"));
        assert!(cfg.warnings.iter().any(|w| w.contains("未提供 --xauth")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn host_display_xauth_cookie_bound_and_env() {
        let root = rf("host-xauth");
        let opts = DisplayOptions {
            xauth: Some(PathBuf::from("/tmp/mox-xauth-cookie")),
            ..Default::default()
        };
        let cfg = plan_display(&root, DisplayBackend::HostDisplay, &opts).unwrap();
        assert_eq!(env_get(&cfg, "XAUTHORITY"), Some("/root/.Xauthority"));
        assert!(cfg
            .container_bindings
            .iter()
            .any(|(g, h)| { g == "/root/.Xauthority" && h == "/tmp/mox-xauth-cookie" }));
        assert!(cfg.commands.iter().any(|c| c.argv[0] == "xauth"));
        assert!(cfg.host_binaries.contains(&"xauth".to_string()));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn vnc_plan_env_commands_and_access() {
        let root = rf("vnc");
        let cfg = plan_display(&root, DisplayBackend::Vnc, &DisplayOptions::default()).unwrap();
        assert_eq!(env_get(&cfg, "DISPLAY"), Some(":99"));
        assert_eq!(env_get(&cfg, "VNC_PORT"), Some("5900"));
        assert!(cfg.host_access.contains("127.0.0.1:5900"));
        assert!(cfg.commands.iter().any(|c| c.argv[0] == "Xvfb"));
        assert!(cfg
            .commands
            .iter()
            .any(|c| c.argv[0] == "x11vnc" && c.argv.contains(&"-localhost".to_string())));
        assert!(!cfg.commands.iter().any(|c| c.argv[0] == "websockify"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn novnc_plan_has_http_gateway_and_url() {
        let root = rf("novnc");
        let opts = DisplayOptions {
            ssh_target: Some("user@phone".into()),
            ..Default::default()
        };
        let cfg = plan_display(&root, DisplayBackend::Novnc, &opts).unwrap();
        assert_eq!(env_get(&cfg, "NOVNC_PORT"), Some("36080"));
        assert!(cfg.host_access.contains("http://127.0.0.1:36080/vnc.html"));
        let web = cfg
            .commands
            .iter()
            .find(|c| c.argv[0] == "websockify")
            .unwrap();
        assert_eq!(web.context, CommandContext::Container);
        assert!(web.argv.contains(&"36080".to_string()));
        let ssh = cfg.commands.iter().find(|c| c.argv[0] == "ssh").unwrap();
        assert!(ssh.argv.contains(&"-L".to_string()));
        assert!(ssh.argv.iter().any(|a| a.contains("36080:127.0.0.1:36080")));
        assert!(!ssh.required, "ssh 转发是可选命令");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn vnc_passwd_binding_replaces_localhost() {
        let root = rf("vnc-passwd");
        let opts = DisplayOptions {
            vnc_passwd: Some(PathBuf::from("/tmp/vnc-passwd")),
            ..Default::default()
        };
        let cfg = plan_display(&root, DisplayBackend::Vnc, &opts).unwrap();
        let vnc = cfg.commands.iter().find(|c| c.argv[0] == "x11vnc").unwrap();
        assert!(vnc.argv.contains(&"-rfbauth".to_string()));
        assert!(!vnc.argv.iter().any(|a| a == "-localhost"));
        assert!(cfg
            .container_bindings
            .iter()
            .any(|(g, h)| { g == "/root/.vnc/passwd" && h == "/tmp/vnc-passwd" }));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn reserved_backend_names_rejected_with_mfp_code() {
        let e = validate_backend_name("market.official").unwrap_err();
        assert_eq!(e.code(), "ERR_RESERVED_SLOT");
        assert!(validate_backend_name("kernel.x11").is_err());
        assert!(validate_backend_name("host").is_ok());
        assert!(validate_backend_name("my.display.plugin").is_ok());
        assert!(validate_backend_name("bad name!").is_err());
    }

    #[test]
    fn reserved_replace_target_rejected() {
        assert_eq!(
            validate_replace_target("market.official")
                .unwrap_err()
                .code(),
            "ERR_RESERVED_SLOT"
        );
        assert!(validate_replace_target("kernel.session").is_err());
        assert!(validate_replace_target("mox.display.vnc").is_ok());
    }

    #[test]
    fn preflight_missing_xvfb_explicit_error() {
        // 空 rootfs + 空 PATH：先撞容器侧 Xvfb 缺失。
        let root = rf("preflight-xvfb");
        let cfg = plan_display(&root, DisplayBackend::Vnc, &DisplayOptions::default()).unwrap();
        let e = preflight_with_path(&cfg, "").unwrap_err();
        match e {
            DisplayError::MissingBinary {
                binary,
                context,
                hint,
            } => {
                assert_eq!(binary, "Xvfb");
                assert_eq!(context, "容器");
                assert!(hint.contains("xvfb"));
            }
            other => panic!("期望 MissingBinary，实得 {:?}", other),
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn preflight_missing_vnc_and_websockify_explicit_error() {
        let root = rf("preflight-vnc");
        // 只造 Xvfb，缺 x11vnc。
        std::fs::create_dir_all(root.join("usr/bin")).unwrap();
        std::fs::write(root.join("usr/bin/Xvfb"), b"").unwrap();
        let cfg = plan_display(&root, DisplayBackend::Vnc, &DisplayOptions::default()).unwrap();
        match preflight_with_path(&cfg, "").unwrap_err() {
            DisplayError::MissingBinary { binary, hint, .. } => {
                assert_eq!(binary, "x11vnc");
                assert!(hint.contains("x11vnc"));
            }
            other => panic!("期望 x11vnc 缺失，实得 {:?}", other),
        }
        // 再补 x11vnc，novnc 应撞 websockify 缺失。
        std::fs::write(root.join("usr/bin/x11vnc"), b"").unwrap();
        let cfg = plan_display(&root, DisplayBackend::Novnc, &DisplayOptions::default()).unwrap();
        match preflight_with_path(&cfg, "").unwrap_err() {
            DisplayError::MissingBinary { binary, hint, .. } => {
                assert_eq!(binary, "websockify");
                assert!(hint.contains("websockify"));
            }
            other => panic!("期望 websockify 缺失，实得 {:?}", other),
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn preflight_all_container_binaries_present_but_host_socat_missing() {
        let root = rf("preflight-host");
        std::fs::create_dir_all(root.join("usr/bin")).unwrap();
        std::fs::write(root.join("usr/bin/Xvfb"), b"").unwrap();
        std::fs::write(root.join("usr/bin/x11vnc"), b"").unwrap();
        let opts = DisplayOptions {
            ssh_target: Some("u@h".into()),
            ..Default::default()
        };
        let cfg = plan_display(&root, DisplayBackend::Vnc, &opts).unwrap();
        match preflight_with_path(&cfg, "").unwrap_err() {
            DisplayError::MissingBinary {
                binary, context, ..
            } => {
                assert_eq!(binary, "ssh");
                assert_eq!(context, "宿主");
            }
            other => panic!("期望宿主 ssh 缺失，实得 {:?}", other),
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn find_binary_in_absolute_and_empty_path() {
        let exe = std::env::current_exe().unwrap();
        assert_eq!(find_binary_in("", exe.to_str().unwrap()), Some(exe.clone()));
        assert_eq!(find_binary_in("", "Xvfb"), None);
    }

    #[test]
    fn capture_command_import_and_xwd() {
        let out = Path::new("/tmp/shot.png");
        let import = capture_command(CaptureMethod::Import, out);
        assert_eq!(import, vec!["import", "-window", "root", "/tmp/shot.png"]);
        let xwd = capture_command(CaptureMethod::Xwd, Path::new("/tmp/shot.xwd"));
        assert_eq!(
            xwd,
            vec!["xwd", "-root", "-silent", "-out", "/tmp/shot.xwd"]
        );
        assert_eq!(
            CaptureMethod::parse("import").unwrap(),
            CaptureMethod::Import
        );
        assert_eq!(CaptureMethod::parse("xwd").unwrap(), CaptureMethod::Xwd);
        assert!(CaptureMethod::parse("ffmpeg").is_err());
    }

    #[test]
    fn capture_missing_binary_explicit_error() {
        let out = std::env::temp_dir().join("mox-x11-never-written.png");
        let e = capture_frame_with_path(CaptureMethod::Import, ":0", &out, "").unwrap_err();
        match e {
            DisplayError::MissingBinary { binary, hint, .. } => {
                assert_eq!(binary, "import");
                assert!(hint.contains("imagemagick"));
            }
            other => panic!("期望缺 import 错误，实得 {:?}", other),
        }
        assert!(!out.exists(), "缺二进制时不得留下假截图文件");
    }

    #[test]
    fn render_plan_json_is_single_line_and_escaped() {
        let root = rf("json");
        let cfg = plan_display(
            &root,
            DisplayBackend::HostDisplay,
            &DisplayOptions::default(),
        )
        .unwrap();
        let json = render_plan_json(&cfg);
        assert!(json.starts_with("{\"backend\":\"host\""));
        assert!(!json.contains('\n'));
        assert_eq!(json.matches('{').count(), json.matches('}').count());
        assert!(json.contains("DISPLAY"));
        // argv 必须是带引号的字符串数组；否则整份 JSON 不可解析。
        let vnc = plan_display(&root, DisplayBackend::Vnc, &DisplayOptions::default()).unwrap();
        let vjson = render_plan_json(&vnc);
        assert!(vjson.contains("\"argv\":[\"Xvfb\",\":99\""), "{}", vjson);
        assert!(vjson.contains("\"argv\":[\"x11vnc\""), "{}", vjson);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn plan_display_rejects_zero_dimensions() {
        let root = rf("zero");
        let opts = DisplayOptions {
            width: 0,
            ..Default::default()
        };
        assert!(plan_display(&root, DisplayBackend::Vnc, &opts).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }
}
