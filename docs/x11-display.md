# 容器 X11 画面回传宿主 GUI（mox-proot display）

> 实现：`src/proot/x11.rs`；CLI：`mox-proot display <attach|plan|detach>`。
> 本文是**引擎侧能力边界与对接协议**的说明，不宣称本仓已实现宿主 GUI——
> 宿主窗口/VNC 客户端由 moxsh-terminal（Kotlin App）提供，本仓只生成可执行
> 配置、管理转发进程、提供截图能力。

## 0. 为什么这样设计

Android/proot 环境里：

- PRoot **不做 network namespace 隔离**（见 `net.rs`）：容器内进程 bind 的
  端口在宿主网络栈上直接可见，本机 `127.0.0.1:<port>` 即可连接，**多数场景
  不需要真正的端口转发进程**；
- 宿主没有可依赖的 X server/Wayland compositor，也没有桌面 GUI 工具链；
- 宿主 GUI 是另一个进程（Kotlin App），它应当**消费配置与画面**，而不是被
  Rust CLI 反向驱动。

因此本模块拆成两面：

| 面 | 谁负责 | 产物 |
| --- | --- | --- |
| 控制面 | mox-proot（本仓） | 环境变量、绑定、容器/宿主命令、访问地址、安全警告的 JSON/文本 plan |
| 数据面 | 宿主 App（terminal 仓） | VNC client / WebView(noVNC) 读像素，或读 `capture` 写出的图片文件 |

## 1. 三种后端取舍

| 后端 | 机制 | 优点 | 代价/限制 |
| --- | --- | --- | --- |
| `host` | 复用宿主 `DISPLAY`，把 `/tmp/.X11-unix` bind 进容器 | 零额外进程、延迟最低、GPU 由宿主 X server 处理 | **风险最高**：X11 socket 共享等同交出宿主 root；宿主须已运行 X server（Termux 原生没有） |
| `vnc` | 容器内 `Xvfb :99` + `x11vnc :5900`，宿主 VNC client 连接 | 不接触宿主 X server，隔离好；PRoot 共享网络，本机直连 | 软件渲染、有延迟；容器需装 `xvfb`/`x11vnc`；App 需内置 VNC 客户端 |
| `novnc` | 在 vnc 之上加 `websockify` + noVNC 静态页，浏览器打开 `http://127.0.0.1:36080/vnc.html` | App 内嵌 WebView 即可，无需原生 VNC 协议栈 | 多一层 HTTP/WebSocket，延迟更高；明文无认证，仅限本机或 SSH 隧道 |

对齐 `cli.rs` 已有的 VNC/noVNC 配方术语：`recipes/index.toml` 的桌面/VNC 配方
负责在**容器内装包**，本模块负责**生成并编排转发配置**，两者正交。

### 生成的配置长什么样

- `host`：`DISPLAY=:0`、绑定 `/tmp/.X11-unix`；`--xauth` 时追加
  `XAUTHORITY=/root/.Xauthority`、cookie 绑定与 `xauth generate` 命令；
  `--tcp-forward` 时追加 `socat TCP-LISTEN:6000,fork,reuseaddr UNIX-CONNECT:/tmp/.X11-unix/X0`
  （仅当应用只能用 TCP DISPLAY 时需要）。
- `vnc`：`DISPLAY=:99`、`VNC_PORT=5900`；容器内命令
  `Xvfb :99 -screen 0 1280x720x24 -nolisten tcp` 与
  `x11vnc -display :99 -rfbport 5900 -forever -shared [-localhost|-rfbauth ...]`；
  未给 `--vnc-passwd` 时强制 `-localhost`。
- `novnc`：在 vnc 之上追加 `NOVNC_PORT=36080` 与
  `websockify 36080 127.0.0.1:5900 --web /usr/share/novnc`。

每条命令都标注执行上下文（`容器` / `宿主`）与是否必需。`attach` **只**拉起
宿主侧必需进程（socat 等）；Xvfb/VNC 属于容器内命令，由配方或调用方经 proot
引擎执行——本模块不重入引擎，避免假实现。

## 2. 安全边界（必读）

**X server 传统上没有逐窗口授权：任何能连上 X11 socket 的进程都可以全局
键盘记录、截屏、注入输入。共享 `/tmp/.X11-unix` 等同于把宿主机 root 权限
交给容器。** 这不是比喻，是 X11 协议设计事实。

- `host` 后端默认在 plan 里写入醒目警告；**强烈建议** `--xauth <path>`，
  生成仅授权该容器的 cookie（文件收紧为 0600），不要靠「X server 应该配了
  认证」的假设；
- `--tcp-forward` 会把 X server 暴露到 TCP 回环端口，远端访问必须再叠 SSH
  隧道，不可直接绑 `0.0.0.0`；
- `vnc/novnc` 默认 `x11vnc -localhost` 只绑回环；给 `--vnc-passwd` 才改用
  `-rfbauth`（密码文件同样需 0600）；noVNC HTTP 为明文无认证，**只应本机
  访问**；
- 远端访问命令 `ssh -N -L <port>:127.0.0.1:<port> <user>@<host>` 仅作为**可选**
  建议生成，不自动执行。

`validate_backend_name` / `validate_replace_target` 落实 MFP 保留名约束：
`market.` / `kernel.` 前缀（含 `market.official`）一律 `ERR_RESERVED_SLOT`。

## 3. CLI

```sh
# 只生成配置，不执行、不检查二进制（可离线看）
mox-proot display plan --backend vnc --rootfs ~/.mox-proot/containers/ubuntu/rootfs
mox-proot display plan --backend host --rootfs <rootfs> --xauth ~/.Xauthority.mox --json

# 真执行：preflight 缺二进制时明确报错 + 安装指引，绝不假装成功
mox-proot display attach --backend host --rootfs <rootfs> --tcp-forward
mox-proot display attach --backend novnc --rootfs <rootfs> --vnc-passwd <passwd>

# 回收 attach 拉起的宿主转发进程（SIGTERM + 删除会话文件）
mox-proot display detach --backend host
mox-proot display detach            # 回收全部
```

`plan --json` 输出单行 JSON：`{backend, slot, rootfs, env, commands[], host_access,
warnings[]}`，无 ANSI、可直接被脚本解析。

**二进制缺失是错误，不是静默降级**：`preflight` 检查容器 rootfs 的
`usr/bin|bin|usr/local/bin` 是否有 `Xvfb`/`x11vnc`/`websockify`，检查宿主 PATH
是否有 `ssh`/`socat`/`xauth`，缺失即返回 `ERR_MISSING_BINARY` 并给出
`apt install xvfb` / `pkg install xorg-server-xvfb` 等安装指引。

**截图**（可选能力）：`capture_frame(CaptureMethod::Import|Xwd, display, output)`
先查二进制，缺失返回 `ERR_MISSING_BINARY`；命令以 `DISPLAY=<display>` 执行，
不经 shell。ImageMagick 缺失提示 `apt install imagemagick`，`xwd` 缺失提示
`apt install x11-apps`。当前 CLI 未暴露 `capture` 子命令，App 直接调 Rust 函数。

## 4. 与 moxsh-terminal GUI 的对接点

两条控制面通路，都是**明确协议**，App 任选其一：

1. **C-ABI（进程内，推荐）**：`libmox_proot.so` 导出
   `mox_proot_display_plan(rootfs, backend, display, vnc_port, http_port, out_buf, cap)`
   → 返回 JSON 字符串（沿用 `write_cstr_buf` 约定：正数=长度含 NUL，`0`=缓冲不足，
   `-1` 参数非法，`-13` 配置错误，`-14` ERR_RESERVED_SLOT）。Kotlin 经 JNI 绑定该
   符号即可拿到完整 plan；`c/proot_bridge.c` 如需 Java 方法可后续加薄包装。
2. **IPC（子进程，符合 MFP §1 传输层）**：App 以子进程启动
   `mox-proot display plan --json`，从 stdout 读 NDJSON。`stderr` 仅日志。

数据面：App 按 `host_access` 连接——`host` 用已有 X 客户端；`vnc` 用 VNC client
连 `127.0.0.1:5900`；`novnc` 用 WebView 打开 `http://127.0.0.1:36080/vnc.html`。
若只需快照而非实时画面，调 `capture_frame` 读输出文件。

**本仓不做**：窗口渲染、输入事件回注、VNC 协议实现、WebSocket 服务托管——
这些属于 terminal 仓的 GUI 层。

## 5. MFP：作为可替换的 session-backend

三种后端各自注册为 `session-backend` 插槽：`mox.display.host` /
`mox.display.vnc` / `mox.display.novnc`。`DisplayBackend::contribution_json()`
产出 MFP `initialize` 响应中的一条 `contributes`：

```json
{"type":"session-backend","name":"mox.display.vnc","title":"容器 Xvfb + VNC","replaceable":true}
```

第三方插件（任何能读写 stdin/stdout 的进程，见 MFP §0/§3）可这样替换：

```json
{"type":"session-backend","name":"my.vnc.backend","replace":"mox.display.vnc"}
```

宿主按 MFP 的「撤销栈」逆序恢复被替换实现。插件**不得**用 `market.`/`kernel.`
前缀作自身 id，`replace` 目标为 `market.official` 一律 `ERR_RESERVED_SLOT`；
`validate_backend_name` / `validate_replace_target` 已实现并单测。

## 6. 验证状态与遗留风险

- **已验证（本机单测）**：三后端配置生成（env/绑定/命令/访问地址）、xauth 与
  VNC 密码分支、保留名校验与 MFP 错误码、容器/宿主缺二进制的明确错误路径、
  capture 命令生成与缺二进制不落盘、JSON plan 转义、C-ABI 返回与错误码；
  `cargo test` / `clippy --all-targets -D warnings` / `fmt --check` 全绿。
- **未在本环境验证（由真机/CI 验证，不编造通过）**：真实 X server 的 socket
  共享与 xauth 握手、Xvfb/x11vnc/websockify 实际启动与帧传输、socat/ssh 隧道
  连通性、`import`/`xwd` 在真实 X display 上出图、Kotlin App 侧 JNI/WebView
  消费。本环境无 X server 也无这些二进制，单测只覆盖配置与错误路径。
- **遗留风险**：
  - Android 上多数 X server 需要额外安装；`host` 后端无 xauth 时安全边界
    完全依赖用户对 X server 的配置；
  - VNC/noVNC 认证默认关闭（仅回环），需用户自行开启密码或隧道；
  - `detach` 按会话文件里的 PID 发 SIGTERM，长时间后若 PID 被系统复用存在
    误杀风险（未记录进程启动时间）；建议 attach 后尽快 detach；
  - `capture` 不经引擎翻译路径，输出路径是**宿主**路径，App 需按宿主文件系统读写。

## 7. 实操：在 PROOT 容器里跑 XFCE / LXQt 并显示到宿主

> 本节给出**可直接复制**的命令链。所有 `mox-proot display plan` 都能离线看，
> 真正执行前先 `plan` 一遍核对 env / 绑定 / 命令，再 `attach`。
> `<rootfs>` 统一指 `~/.mox-proot/containers/ubuntu/rootfs`（换成你自己的容器）。

### 7.1 方案 A：Termux:X11（host 后端，延迟最低、GPU 由宿主 X server 处理）

**宿主侧（Termux）**——先装 companion App 与包，再起 X server：

```sh
pkg install termux-x11 x11-xkb-utils        # 另需从 GitHub/F-Droid 安装 Termux:X11 App
termux-x11 :0 &                             # 启动 X server（也可在 App 里点启动）
export DISPLAY=:0
xdpyinfo -display :0 >/dev/null && echo "X server 已就绪"   # 验证，失败看第 8 节
```

**生成 plan（核对绑定/命令）**：

```sh
mox-proot display plan --backend host --rootfs <rootfs> --xauth ~/.Xauthority.mox
# 要看机器可解析的完整字段：
mox-proot display plan --backend host --rootfs <rootfs> --xauth ~/.Xauthority.mox --json
```

**进容器跑桌面**（等价于 plan 里的 `env` + `commands`；`-b` 把 X11 socket 绑进容器）：

```sh
mox-proot -R <rootfs> -0 \
  -b /tmp/.X11-unix:/tmp/.X11-unix \
  -w /root -- env DISPLAY=:0 XAUTHORITY=/root/.Xauthority.mox startxfce4
# LXQt 换成：startlxqt
```

首次进容器前先装桌面（任选其一，二选一即可）：

```sh
# 走配方（推荐，自动装中文字体/输入法）
mox-proot-distro recipe apply xfce ubuntu        # LXQt: recipe apply lxqt ubuntu
# 或容器内手动 apt：
mox-proot -R <rootfs> -0 -- apt install -y xfce4 dbus-x11 xauth
```

> **安全提醒**：`host` 后端共享 `/tmp/.X11-unix` 等同交出宿主 X server 的全局
> 输入监听能力。务必带 `--xauth` 用独立 cookie，且不要在不信任的容器里用。
> 用完 `mox-proot display detach --backend host` 回收宿主进程。

### 7.2 方案 B：Xvfb + VNC（隔离好，不碰宿主 X server）

**容器内**起 Xvfb 与桌面（PRoot 共享宿主网络，端口直接可见）：

```sh
# 容器内执行（经 proot）：
Xvfb :99 -screen 0 1280x720x24 -nolisten tcp &
export DISPLAY=:99
dbus-launch startxfce4 &        # LXQt: startlxqt
```

**生成 plan 并 attach**（plan 给出容器内 `Xvfb`/`x11vnc` 命令与访问地址）：

```sh
mox-proot display plan --backend vnc --rootfs <rootfs>
mox-proot display attach --backend vnc --rootfs <rootfs> --vnc-passwd <你的密码>
# 容器内的 x11vnc（由 plan 给出）：
#   x11vnc -display :99 -rfbport 5900 -forever -shared -rfbauth <passwd>
# 宿主用 VNC Viewer 连 127.0.0.1:5900
```

**noVNC（浏览器打开）**：在 vnc 之上多一层 websockify：

```sh
mox-proot display plan --backend novnc --rootfs <rootfs> --vnc-passwd <你的密码>
mox-proot display attach --backend novnc --rootfs <rootfs> --vnc-passwd <你的密码>
# 浏览器打开 http://127.0.0.1:36080/vnc.html
```

缺二进制时 `attach` 会报 `ERR_MISSING_BINARY` 并给安装指引（不要假装成功）：
容器缺 `Xvfb`/`x11vnc` → `apt install xvfb x11vnc` 或 Termux
`pkg install xorg-server-xvfb x11vnc`；缺 `websockify` → `pkg install websockify`。

## 8. 故障排查

| 现象 | 常见原因 | 处理 |
| :--- | :--- | :--- |
| **全黑 / 无信号**（宿主 X server 已起） | 容器没拿到 `DISPLAY` 或 socket 没绑进容器 | 确认 `DISPLAY=:0` 已传入；`-b /tmp/.X11-unix:/tmp/.X11-unix` 必须加；`xdpyinfo -display :0` 在宿主先验证 |
| **黑屏但 VNC 能连上** | Xvfb 起了但桌面会话没起，或没等 Xvfb 就绪 | 先 `xdpyinfo -display :99` 确认；再 `dbus-launch startxfce4`；把 Xvfb 启动与桌面启动分开，等 Xvfb 就绪再起桌面 |
| **x11vnc 连上后画面不动 / 鼠标无响应** | `-localhost` 只绑回环却从别的设备连；或没加 `-shared` | 本机连 `127.0.0.1:5900`；远端必须叠 SSH 隧道 `ssh -N -L 5900:127.0.0.1:5900 user@host`；多客户端加 `-shared` |
| **GPU 加速失效 / 画面卡顿（软件渲染）** | 容器没暴露 `/dev/dri`，或只有 card 节点无 renderD | `mox-proot-distro doctor` 看「GPU /dev/dri」项；宿主暴露 `/dev/dri` 并 `-b /dev/dri:/dev/dri` 进容器；确认 DRM 驱动（i915/amdgpu/panfrost）已加载；Termux/Android 通常无 GPU 节点，属正常限制 |
| **认证失败 / `XAUTHORITY` 报错** | 未生成 cookie，或 cookie 文件权限过宽 | 用 `--xauth` 让 plan 生成 `xauth generate` 命令，cookie 文件收紧 `chmod 600`；临时排错可（不推荐）`xhost +local:` 后立即恢复 |
| **中文乱码 / 方块字** | 容器缺 locale 或缺中文字体 | 容器内 `locale-gen zh_CN.UTF-8`；配方装 Noto CJK / 文泉驿；`export LANG=zh_CN.UTF-8 DISPLAY=:0`；`mox-proot-distro env <id>` 预览注入的环境 |
| **容器里跑不了桌面：报 `cannot open display`** | `DISPLAY` 指向的 server 在宿主而非容器内可见 | host 后端必须绑 X11 socket；vnc 后端用 `:99`（Xvfb 在容器内）；两者不要混用 display 号 |
| **noVNC 页面 403 / 空白** | websockify 未启动或 `--web` 路径不对；明文仅限本机 | 确认 `websockify 36080 127.0.0.1:5900 --web /usr/share/novnc` 已跑；只本机/SSH 隧道访问，勿绑 `0.0.0.0` |

> 排错时先跑 `mox-proot-distro doctor`：新增的「GPU /dev/dri」与「X11 DISPLAY」两项
> 能快速区分是环境缺 GPU 节点、还是单纯没设 `DISPLAY`。两项均为提示性检查，
> 不会把纯终端用法误报为致命错误。
