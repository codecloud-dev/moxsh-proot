# 更新日志 · moxsh-proot

> 格式基于 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/)，版本号遵循[语义化版本](https://semver.org/lang/zh-CN/)。

本文件记录**显著的**用户可见变更。琐碎的排版、内部重构、CI 微调不单独列条目；完整逐笔记录请看 [提交历史](../../commits/main) 与 [Releases](../../releases)。

> 版本约定更正：小更新此前写作 `+0.001`（如 `0.10.001`），但 Cargo/npm 拒绝前导零
> （`cargo metadata` 报 `invalid leading zero in patch version number`）。自 0.10.1 起
> 小更新走合法 semver 的 patch +1。

## [0.10.4.0100] - 2026-12-20

> 第四段 `0100` 表示本轮为**大改**升级（在 0.10.4 后追加，历史版本不回退）。
> Cargo 的 semver 仅接受三段版本号（`cargo check` 报 `unexpected character '.' after
> patch version number`），故 `Cargo.toml` / `Cargo.lock` 仍声明 `0.10.4`；四段
> `0.10.4.0100` 用于 CHANGELOG、README 与发布 tag `v0.10.4.0100`。

### 新增

- **X11 容器内画面实操配置**：[docs/x11-display.md](docs/x11-display.md) 补充在 PROOT 容器内跑 XFCE / LXQt 并经 Termux:X11（`host` 后端）或 Xvfb + VNC / noVNC（`vnc`/`novnc` 后端）回传宿主显示的完整可复制命令链，含 `plan` 核对、`recipe apply` 装桌面、`-b` 绑定 X11 socket 等真实步骤；新增「故障排查」表（黑屏 / 无信号 / VNC 不动 / GPU 软件渲染 / 认证失败 / 中文乱码 / 无法打开 display / noVNC 403）。
- **`doctor` 自检增强**：新增 `/dev/dri` DRM render 节点探测（GPU 硬件加速可用性）与 `DISPLAY` 环境变量检查（X11 画面回传前置条件），均为只读、不引入依赖、不误报致命错误；纯终端用法不受影响，并补对应单测。

## [0.10.4] - 2026-12-18

### 新增

- `doctor` 增加 **运行环境来源** 自检：读取 `$PREFIX/etc/moxsh-release` 的 `MOXSH_BOOTSTRAP=1` 标记，确认宿主用的是 moxsh 自研 bootstrap（体积小、国内源、noexec 根治），而非体积大/国内下载易失败/Android 10+ 私有目录残留的 Termux 官方包。旧包给出升级建议，不误报为致命错误。与 moxsh-terminal 1.3.0 纯自研 bootstrap 升级同步。
- 新增对应单测，报告可直接贴 issue。

## [0.10.3] - 2026-12-12

### 新增

- `doctor` 增加 **MFP 插槽信任模型** 自检：确认 `market.official` 仍是唯一不可替换信任锚，同时确认官方 `session-backend:x11` 与 `kernel.*` 都能被第三方替换。避免后续改动又把官方默认能力变成特权内核。
- 新增对应单测，报告可直接贴 issue。

## [0.10.2] - 2026-12-10

### 新增

- **MFP 可替换插槽表 `proot::plugin_slots`**：官方 `session-backend:x11` 等内置能力作为 `bundle.official` 默认实现进入同一张可逆表；第三方用 `provide()` 覆盖，`revoke(owner)` 后入先出恢复。`kernel.*` 不保留，唯一不可替换的是 `market.official` 市场信任锚。与 moxsh-terminal FabricRuntime 和 moxsh-plugins 目录策略同源。
- 新增 4 条 Rust 单测：信任锚判定、官方实现替换/恢复、多重覆盖 LIFO、市场插槽拒绝覆盖。

## [0.10.1] - 2026-12-08

### 安全 / 构建修复

- **修复 RUSTSEC-2026-0620**：`curve25519-dalek 4.1.3` 升级到 `5.1.0`（经 `ed25519-dalek 3.0`），消除 AVX-512 后端标量乘法算术错误；移除 CI 里对该 advisory 的 `--ignore` 豁免，改为真修复。
- **工具链 1.86→1.93**：补丁依赖 sha2 0.11 需 ≥1.88；同步修复 cargo-deny 工作流的非法 `--all-features` 参数（钉版本 0.16.5），补 Gitee 镜像工作流的 `push` 触发（此前只定时，主分支推送不自动镜像）。
- **secret-scan 误报修复**：`guest_passwd` 变量重命名为 `guest_auth_path`（VNC 密码文件路径，非密钥），消除宽规则假阳性。
- 全量测试 400+ / clippy -D warnings / secret-scan 全绿。

## [0.10.0] - 2026-12-06

> 破坏性变更集中在此版本：版本号从 0.9.4 跳到 0.10.0。此后小更新每次 +0.001。

### 变更

- **seccomp 加速器默认开启**：默认走 `SECCOMP_RET_TRACE` 单停加速路径；
  `MOX_PROOT_SECCOMP=0`（或 `--no-seccomp`）为逃生开关，回落到既有
  `PTRACE_SYSCALL` 双停路径。旧变量 `MOX_SECCOMP` 仅兼容 `=1`，已弃用。
  `-v` / `MOX_DBG` 诊断模式仍自动让位并打印提示；安装失败依旧 fail-loud。
- **keyId 轮换机制**：`crypto` 新增 `VerifyKeyRing`（`add` → `activate` →
  `retire` 三步轮换），授权签名支持 `sig <keyId> <base64>`；未知或已撤下的
  keyId 直接拒绝，不回落当前键。未带 keyId 的历史签名按当前键验签。

### 新增

- **/proc/self/fd 目标脱敏**：readlink `/proc/<pid>/fd/<n>` 返回的宿主真实
  dentry 若无法反推为 guest 路径，不再原样回显，改给中性的 `/dev/fd/<n>`；
  `binding_hit` 与正向翻译统一为最长前缀判定，结构化 trace 不再记错命中项。
- **依赖策略门**：新增 `deny.toml`（许可证 / 来源 / yank 策略）与 CI 的
  `cargo deny check --all-features --locked`，与精确钉死的 `Cargo.lock` 配套。

### 修复

- **凭据与配置文件权限统一 0o600**：设备身份、授权缓存、设备码/令牌、用户
  `config.toml`、网络探测缓存与容器 env 文件落盘后统一收紧为仅拥有者可读写，
  走同一入口；新增权限位回归测试。
- **发布矩阵并行度显式化**：引擎发布矩阵六个架构全部并行（`max-parallel: 6`），
  单个失败不取消其它构建，缩短发布窗口。

### 核验

- 密钥扫描脚本 `.github/scripts/check_secrets.py` 已在仓库并接入 `secret-scan`
  CI，本次实跑自检（13 条规则）与全仓扫描均通过。
- `docs/roadmap.md` 版本表中 0.3.0 配方系统状态与实现一致（引擎已实现、TUI
  入口已接通、含四个一键服务模板），无需改动。
- 私有漏洞报告已通过仓库专用 API 确认处于开启状态。

## [0.9.4] - 2026-12-03

### 修复

- **静态二进制 preload 边界**：`preload_enabled(Some(""))` 此前被误判为动态二进制并对空/纯空白 interpreter 注入无效 preload；现拒绝空路径。
- **依赖安全**：TUI 可选依赖 `ratatui` 0.29 → 0.30.2，其间接依赖 `lru` 0.12.5 → 0.18.5，修复 RUSTSEC-2026-0253（use-after-free）导致的 CI `cargo audit` 失败；全特性测试 373 通过、clippy 全绿。

## [0.9.3] - 2026-11-21

### 修复

- **`--help` 补齐用户真正会找的入口**：帮助文本现在列出 `help`、`--version`、`login`、`tui`、`mx:<名字>` 及可直接复制的示例；新增守门测试防止后续改动又把入口藏起来。
## [Unreleased]

> 尚未发布的改动合并后写在这里，发布时归入对应版本段落。

### 新增

- **容器秒级快照 / 克隆**：`snapshot create|list|restore|rm|clone` 子命令。用 hardlink
  在瞬间分支已装好的发行版（几乎不占空间），装桌面/跑配方前留回滚点，试坏秒回滚；
  复用 `restore` 的「暂存 → 校验 → 原子 rename → 失败回滚」原语。文档如实声明隔离边界：
  hardlink 共享 inode，原地写会穿透，强隔离请用 `backup` 真拷贝。
- **配方 dry-run / 差异预览**：`recipe plan <id>`（别名 `dry-run`）静态分析脚本，列出
  「将装哪些包 / 写哪些文件 / 动哪些配置」并给出脚本 SHA-256 摘要；零副作用、不执行，
  装前先看清楚。
- **配方分享**：`recipe share <id> <distro>` 生成可复制的 `mx:` 启动 + apply 命令。
  核实官网 `/go` 是仓库导航页而非内容短链，故不伪造链接，改用已有短链/文档入口。
- **端口转发助手**：`net forward <服务名|端口>`、`--list`、`--plan`。PRoot 共享宿主网络
  栈、容器端口直接可见，故助手做端口探测 + 手机本地访问地址 + 常见服务预设
  （VNC/noVNC/SSH/HTTP/Jupyter），并提示特权端口风险。
- **seccomp 显式开关**：`--seccomp` / `--no-seccomp` 等价于设置环境变量；默认仍关闭
  的历史行为已在 0.10.0 改为默认开启，逃生开关为 `--no-seccomp`。

### 修复

- **`--dry-run` 被 rootfs 存在性校验挡下**：规划模式下 rootfs 可尚未安装，改为只做
  词法绝对化、跳过存在性校验；真实执行仍保持 fail-fast 语义不变。
- **默认 shell 统一读 `SHELL`**：CLI 与 ptrace 引擎兜底共用 `default_shell()`（读 SHELL、
  校验绝对路径、回退 `/bin/sh`），极简 rootfs 只有 `/bin/bash` 时不再 127 退出；同时修复
  argv 为空时 `execve` 的 `argv[0]` 为 NULL 的隐患（补上选中的 shell 作为 argv[0]）。
- **源码注释版本号**：「对齐上游 6.x」统一改为「proot-me（v5.5.0 / master）」，
  与实际发布线一致。
- **/proc/self/fd 脱敏测试固化**：readlink 返回缓冲本就经 `handle_exit_restore` 的
  host→guest 反推脱敏；反推失败时的宿主路径泄漏已在 0.10.0 补中性占位兜底。

## [0.9.2] - 2026-11-19

> 本轮为自研仓库深度升级：真跑+读代码挖出 5 个真实问题（含 1 个 CI 长期红、
> 3 个静默失效/错误处理的真 bug、1 个网络依赖假绿测试），全部带回归测试。
> 发版/推送由主流程统一执行，本版本号为源码声明版本。

### 修复

- **docs-check CI 长期红：README 内嵌安装短命令与 bootstrap 失同步**。上一笔提交把
  `scripts/bootstrap.sh` 的 Gitee 路径从作废的 `thousand-code-crafts` 改成 `codecloud-dev`，
  却没重生成 README 里的 base64 短命令——`scripts/gen-shortcmd.sh --check` 解码后逐字节
  比对失败，CI 的 docs-check job 一直红，用户从 README 复制的短命令仍走旧路径。
  已重新生成并替换 `README.md`/`README.en.md` 两处短命令，解码结果与 bootstrap 完全一致。
- **Go 安装器断点续传永久卡在 HTTP 416**（可靠性）。`.part` 已是完整文件（或同长度
  陈旧文件）时服务器对 `Range` 回 416，旧实现在打开目标文件前就直接返回错误重试，
  所有通道永久失败——与代码注释「含 200 覆盖 416 场景」自相矛盾。现 416 时去掉
  `Range` 重新完整 GET 并做全量 SHA-256 校验。新增 `TestDownloadRecoversFrom416`
  （修复前 FAIL：HTTP 416；修复后 PASS）。
- **Go 安装器校验 fail-open**（供应链安全）。主通道 `<asset>.sha256` 暂时 404/不可达时，
  旧实现把期望值置空，对后续任意通道「零校验」放行——被污染镜像可静默装进系统。
  现改为逐通道获取本通道校验值，拿不到的通道直接跳过（fail-closed）。新增
  `TestDownloadFailsClosedWithoutChecksum`（修复前 FAIL：静默接受污染内容；修复后 PASS）。
- **Rust `parse_sha256sums` 不支持 sha256sum 二进制模式**（rootfs 校验静默跳过）。
  文档声明支持 `<hex> *filename`，但 `split_whitespace` 把 `*` 粘在文件名 token 上导致
  匹配失败；Ubuntu 官方 `SHA256SUMS` 正是 `hex *file` 格式，其校验值长期取不到。
  现剥离文件名前导 `*`。新增 `sha256sums_accepts_binary_star_format`（修复前 FAIL，修复后 PASS）。
- **网络依赖假绿测试**：`fetch_expected_sha256_https_returns_none` 用「联网后必返回 None」
  做断言，既依赖外网（出口可达时 Ubuntu 二进制清单被正确解析出校验值，测试反而误判失败），
  又与「curl 支持 HTTPS、校验真正生效」的实现矛盾。改为纯本地断言所有内置 checksum URL
  均为 https，不联网、不假绿。
- **当前 stable Rust（1.93）`clippy -D warnings` 新增 17 条错误会让 CI 红**：手写位循环、取模判倍
  数、`iter().any` 代替 `contains`、`1usize as *mut c_void` 造悬垂指针、`PathBuf::from()` 临时对象
  比较。全部按语义等价且兼容项目 MSRV 的方式改写（位旋转用 `rotate_right`、64 的倍数用位掩码、
  `NonNull::dangling()`、`Path::new()` 比较），不用 `#[allow]` 遮羞。

### 新增（基准）

- 新增 `go/internal/fetch/fetch_bench_test.go` 真实基准（本机环回，非公网，仅看量级）：
  - `BenchmarkParseChecksumText`：**136.1 ns/op（683.56 MB/s）**；
  - `BenchmarkDownloadLocal`（4 MiB 端到端，含流式 SHA-256）：**3.62 ms/op（1160.02 MB/s）**。
  - 数值随机器负载波动（`AMD EPYC 9K65`），仅用于回归性能量级，`go test ./...` 不执行基准。

> 验证（CI 钉死的 Rust 1.86.0 + Go 1.21.4）：`cargo test` 303 passed / 0 failed（含 lib 295 +
> 集成 2+1+5），`cargo clippy --all-targets -- -D warnings` RC=0；`go vet ./...` RC=0、
> `gofmt -l` 空、`go test ./...` RC=0；`gen-shortcmd.sh --check` / `test-source-pick.sh` /
> `test-console-sync.sh` / 两个 `sh -n` 全部 RC=0。主流程另用当前 stable Rust 1.93 复跑：
> `cargo test` RC=0、`cargo clippy --all-targets -- -D warnings` RC=0（修清 17 条新 lint 后）。

## [0.9.1] - 2026-11-14

### 变更

- **依赖升级（兼容最新）**：构建依赖 `cc` 1.11.1 → 1.11.2；传递依赖升级到兼容最新——
  `crc32fast` 1.5.5 / `errno` 0.3.15 / `itoa` 1.0.19 / `mio` 1.2.5 / `rustix` 1.1.6 /
  `smallvec` 1.16.5 / `syn` 3.0.10 / `xattr` 1.7.0（均经 `cargo update` 解析，受 `Cargo.lock` 钉死）。
- **修复 `mox-proot-tui` 在钉死工具链 1.86.0 下无法编译**：启用 `tui` feature 时依赖树
  解析到要求 rustc 1.88.0 的 `image` 0.25.10 / `instability` 0.3.14（→ `darling` 0.24.1），
  与项目钉死的 1.86.0 冲突。已在 `Cargo.lock` 中将二者钉到 1.86 兼容版本
  （`image` 0.25.9 / `instability` 0.3.10，darling 随降 0.20.11），使 TUI 二进制可在 1.86.0 构建。
- **TUI 模块 clippy 严格模式（-D warnings）清零**：移除 `tui.rs` / `qrcode_term.rs` 内与
  `mod.rs` 模块门控重复的 `#![cfg(feature = "tui")]` 属性；`App::new` 形参 `&PathBuf` → `&Path`
  （调用点自动协变，无需改动）；消除冗余闭包、无用 `format!`、恒真常量断言、`needless_borrow`
  等告警。

### 修复

- 随本版发布此前已在 `main` 合入的安装脚本 `tar`/`xz` 解压依赖自检（手册 §6.3），确保无解压
  工具时给出明确报错而非静默失败。

## 历史版本

历史变更请看 [Releases 页面](../../releases)；本文件自 2026-11-11 起统一维护，此前条目不再补录，避免与发布记录产生两个互相矛盾的版本来源。

---

**条目写法**：`### 新增` / `### 修复` / `### 变更` / `### 移除` / `### 安全`，每条一句话说清「用户能感知到什么变化」，涉及破坏性变更必须以 **`BREAKING`** 开头标出。
