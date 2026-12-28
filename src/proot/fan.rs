//! 激活码解锁客户端：通过本地回环接收激活码，联网校验后落盘解锁。
//!
//! 激活码由服务端签发与校验，客户端只负责转发，不内置任何密钥。

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::proot::backend;
use crate::proot::{ProotError, ProotResult};

/// 令牌文件相对 `$MOX_ROOT` 的位置（账号级，删容器不删它；删了需重新领取）。
pub const FAN_FILE_REL: &str = "fan.toml";

/// 灰度总开关：`MOX_FAN_ENABLE=1` 才启用登录/兑换（默认关）。
pub const FAN_ENABLE_ENV: &str = "MOX_FAN_ENABLE";
/// 激活页面 URL（可由环境变量覆盖）。
pub const FAN_PAGE_ENV: &str = "MOX_FAN_PAGE";
/// 后端验签端点（`MOX_REDEEM_API` 覆盖；默认占位）。
pub const REDEEM_API_ENV: &str = "MOX_REDEEM_API";

/// 回环等待浏览器回跳的超时（粉丝要登录+点领取，给宽点）。
const LOOPBACK_TIMEOUT: Duration = Duration::from_secs(240);

/// 已落盘的粉丝状态。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FanState {
    pub code: String,
    pub tier: String,
    /// 过期 unix 秒；0 = 永久。
    pub exp: u64,
}

/// 唤起浏览器的结果。
#[derive(Debug, Clone, PartialEq)]
pub enum Opened {
    Via(String),
    Failed,
}

/// 灰度是否开启（`MOX_FAN_ENABLE=1`）。
pub fn fan_enabled() -> bool {
    std::env::var(FAN_ENABLE_ENV).as_deref() == Ok("1")
}

/// 当前验签模式（诊断用）——在线为唯一模式。
pub fn verify_mode() -> &'static str {
    "online"
}

/// 激活页面 URL（`MOX_FAN_PAGE` 覆盖，基址由 [`backend`] 统一提供）。
pub fn fan_page_url() -> String {
    std::env::var(FAN_PAGE_ENV)
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| backend::site_page("/fan.html"))
        .trim_end_matches('/')
        .to_string()
}

/// 验签端点（`MOX_REDEEM_API` 覆盖）。
/// 安全：覆盖值仅接受 https 或本机 http，其余回退官方地址，防止中间人劫持。
fn redeem_api() -> String {
    let env_val = std::env::var(REDEEM_API_ENV).unwrap_or_default();
    if env_val.is_empty() {
        return backend::endpoint("/fan/verify");
    }
    if env_val.starts_with("https://") {
        return env_val;
    }
    if let Some(rest) = env_val.strip_prefix("http://") {
        let host = rest.split('/').next().unwrap_or("");
        let is_local = host == "localhost" || host == "127.0.0.1" || host.starts_with("127.0.0.1:");
        if is_local {
            return env_val;
        }
    }
    backend::endpoint("/fan/verify")
}

/// 当前 unix 秒（时钟异常回落 0）。
fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 一次性回环 state：32 字节 CSPRNG（64 位 hex），校验通过后立即消费失效。
/// 只保存在本次进程内存中，不落盘；消费后重复回调一律拒绝，防止重放。
#[derive(Debug, Clone)]
pub struct StateGuard {
    state: String,
    spent: bool,
}

impl StateGuard {
    /// 生成强随机 state；系统随机数不可用时直接失败，绝不退化为时间/pid 弱随机。
    pub fn new() -> ProotResult<Self> {
        let mut bytes = [0u8; 32];
        if !crate::crypto::random_bytes(&mut bytes) {
            return Err(ProotError::InvalidArg(
                "无法获取系统随机数，已取消本次回环".to_string(),
            ));
        }
        let mut state = String::with_capacity(64);
        for b in bytes {
            state.push_str(&format!("{:02x}", b));
        }
        Ok(Self {
            state,
            spent: false,
        })
    }

    /// 兼容既有 `await_code` / `await_bind` 签名：把调用方给定的 state 纳入一次性校验。
    pub(crate) fn from_expected(state: &str) -> Self {
        Self {
            state: state.to_string(),
            spent: false,
        }
    }

    /// 当前待校验的 state。
    pub fn state(&self) -> &str {
        &self.state
    }

    /// 严格比较并消费：无论匹配与否，调用一次后 guard 即失效。
    pub fn consume(&mut self, candidate: &str) -> bool {
        if self.spent {
            return false;
        }
        self.spent = true;
        fixed_time_eq(&self.state, candidate)
    }
}

/// 定长无关的常量时间字符串比较，避免回调校验泄漏逐字节信息。
fn fixed_time_eq(a: &str, b: &str) -> bool {
    let (x, y) = (a.as_bytes(), b.as_bytes());
    let mut diff = x.len() ^ y.len();
    for i in 0..x.len().max(y.len()) {
        diff |= (x.get(i).copied().unwrap_or(0) ^ y.get(i).copied().unwrap_or(0)) as usize;
    }
    diff == 0
}

// ============================ 令牌落盘（$MOX_ROOT/fan.toml） ============================

/// 令牌文件绝对路径。
pub fn fan_file_path(root: &Path) -> PathBuf {
    root.join(FAN_FILE_REL)
}

/// 读已落盘粉丝状态（无文件/过期 = None）。
pub fn load_state(root: &Path) -> Option<FanState> {
    let text = std::fs::read_to_string(fan_file_path(root)).ok()?;
    let mut st = FanState::default();
    let mut in_fan = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        if line == "[fan]" {
            in_fan = true;
            continue;
        }
        if line.starts_with('[') {
            in_fan = false;
            continue;
        }
        if !in_fan {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let v = v.trim().trim_matches('"');
            match k.trim() {
                "code" => st.code = v.to_string(),
                "tier" => st.tier = v.to_string(),
                "exp" => st.exp = v.parse().unwrap_or(0),
                _ => {}
            }
        }
    }
    if st.code.is_empty() {
        return None;
    }
    if st.exp != 0 && now_unix() >= st.exp {
        return None; // 过期文件等同未解锁
    }
    Some(st)
}

/// 写粉丝状态（先写临时再改名，尽量原子）。
pub fn save_state(root: &Path, state: &FanState) -> ProotResult<()> {
    std::fs::create_dir_all(root).map_err(ProotError::Io)?;
    let text = format!(
        "# mox-proot 粉丝令牌（由 `mox fan` 写入，请勿手改）。删除本文件 = 解除，需重新登录领取。\n\
         [fan]\n\
         code = \"{}\"\n\
         tier = \"{}\"\n\
         exp = {}\n",
        state.code, state.tier, state.exp
    );
    let path = fan_file_path(root);
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, text).map_err(ProotError::Io)?;
    std::fs::rename(&tmp, &path).map_err(ProotError::Io)?;
    crate::proot::restrict_to_owner(&path);
    Ok(())
}

/// 是否已解锁（有未过期令牌）。
pub fn is_fan(root: &Path) -> bool {
    load_state(root).is_some()
}

// ============================ 在线校验（curl 转发，零 Rust 加密） ============================

/// 激活码格式校验（防注入 + 长度边界）。charset 与后端签发一致：base64url + '.'。
fn valid_activation_code(code: &str) -> bool {
    let n = code.len();
    (8..=256).contains(&n)
        && code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
}

/// 联网校验激活码：`POST <API> {"code":..}` → 解析 `ok <tier> <exp>`。
/// 契约见模块文档；失败返回可读原因。
pub fn verify_online(code: &str) -> ProotResult<(String, u64)> {
    let code = code.trim();
    if !valid_activation_code(code) {
        return Err(ProotError::InvalidArg(
            "激活码格式非法（仅允许 [A-Za-z0-9._-]，长度 8–256）".to_string(),
        ));
    }
    let api = redeem_api();
    // 极简 JSON：code 已校验 charset，剥掉引号防注入即可。
    let payload = format!("{{\"code\":\"{}\"}}", code.replace('"', ""));
    let out = Command::new("curl")
        .args([
            "-sS",
            "--connect-timeout",
            "10",
            "--max-time",
            "20",
            "-X",
            "POST",
        ])
        .arg(&api)
        .args(["-H", "Content-Type: application/json", "--data", &payload])
        .arg("-w")
        .arg("\n%{http_code}")
        .output()
        .map_err(ProotError::Io)?;
    if !out.status.success() {
        return Err(ProotError::InvalidArg(
            "联网校验失败：无法执行 curl（网络或环境问题）".to_string(),
        ));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let (body, http) = text.rsplit_once('\n').unwrap_or((text.as_ref(), ""));
    if http.trim() != "200" {
        return Err(ProotError::InvalidArg(format!(
            "官方校验未通过（HTTP {}）：{}",
            http.trim(),
            body.trim()
        )));
    }
    let mut it = body.split_whitespace();
    if it.next() != Some("ok") {
        return Err(ProotError::InvalidArg(format!(
            "官方校验未通过：{}",
            body.trim()
        )));
    }
    let tier = it.next().unwrap_or("fan").to_string();
    let exp = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    Ok((tier, exp))
}

/// 兑换（手动路径，桌面 Linux 也用这个）：联网验 → 落盘。
pub fn redeem(root: &Path, code: &str) -> ProotResult<String> {
    let (tier, exp) = verify_online(code)?;
    save_state(
        root,
        &FanState {
            code: code.trim().to_string(),
            tier: tier.clone(),
            exp,
        },
    )?;
    Ok(tier)
}

// ============================ localhost 回环（自动收码） ============================

/// 由专属页面 URL 拼出带回环 redirect + state 的 URL。
/// `page` 形如 `https://site/fan`；拼成 `https://site/fan?redirect=..&state=..`
/// （page 已带 query 则用 `&` 续）。
pub fn build_fan_url(page: &str, loopback: &str, state: &str) -> String {
    let sep = if page.contains('?') { '&' } else { '?' };
    format!(
        "{}{}redirect={}&state={}",
        page,
        sep,
        url_encode(loopback),
        url_encode(state)
    )
}

/// 极简 URL 百分号编码（只编码回环/state 用到的少量字符；激活码走 query 亦安全）。
fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

/// 从回环收到的 HTTP 请求里解析 `code` 与 `state`（取请求行的 query）。
/// 请求行形如：`GET /done?code=<码>&state=<态> HTTP/1.1`。
pub fn parse_callback(request: &str) -> Option<(String, String)> {
    let line = request.lines().next()?;
    let target = line.split_whitespace().nth(1)?; // 跳过 method
    let (_, query) = target.split_once('?')?;
    let mut code = None;
    let mut state = None;
    for kv in query.split('&') {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        match k {
            "code" => code = Some(v.to_string()),
            "state" => state = Some(v.to_string()),
            _ => {}
        }
    }
    match (code, state) {
        (Some(c), Some(s)) if !c.is_empty() => Some((c, s)),
        _ => None,
    }
}

/// 回给浏览器的成功页（提示可关闭）。
fn success_html() -> String {
    "<!DOCTYPE html><meta charset=utf-8><title>mox-proot</title>\
     <body style=\"font-family:sans-serif;text-align:center;padding:60px\">\
     <h2>✅ 已领取，返回终端查看</h2><p>可以关闭这个页面了。</p>"
        .to_string()
}

/// 在已绑定的 listener 上等待一次回环回调，校验并消费 [`StateGuard`]，返回激活码。
/// `listener` 须已 `bind`（调用方先用它拿 port 拼 redirect）。
pub fn await_code_with_guard(
    listener: &TcpListener,
    guard: &mut StateGuard,
) -> ProotResult<String> {
    listener.set_nonblocking(true).map_err(ProotError::Io)?;
    let deadline = Instant::now() + LOOPBACK_TIMEOUT;
    let mut stream = loop {
        match listener.accept() {
            Ok((s, _)) => break s,
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return Err(ProotError::InvalidArg(
                        "等待浏览器领取超时（请重试 mox fan login）".to_string(),
                    ));
                }
                std::thread::sleep(Duration::from_millis(150));
            }
            Err(e) => return Err(ProotError::Io(e)),
        }
    };
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
    let mut buf = [0u8; 4096];
    let n = stream.read(&mut buf).unwrap_or(0);
    let req = String::from_utf8_lossy(&buf[..n]);
    let mut stream = stream;
    let _ = stream.write_all(success_html().as_bytes());
    let _ = stream.flush();

    match parse_callback(&req) {
        Some((code, state)) if guard.consume(&state) => Ok(code),
        Some(_) => Err(ProotError::InvalidArg(
            "回环 state 不匹配，已取消".to_string(),
        )),
        None => Err(ProotError::InvalidArg(
            "回环请求里没有有效 code".to_string(),
        )),
    }
}

/// [`await_code_with_guard`] 的兼容包装：按调用方提供的期望 state 构造一次性 guard。
pub fn await_code(listener: &TcpListener, expect_state: &str) -> ProotResult<String> {
    await_code_with_guard(listener, &mut StateGuard::from_expected(expect_state))
}

/// [`login`] 的结果：档位 + 实际打开的专属页面 URL（浏览器唤起失败时 CLI 需
/// 提示用户手动打开该 URL）。
#[derive(Debug, Clone, PartialEq)]
pub struct LoginOutcome {
    pub tier: String,
    pub url: String,
    pub opened: Opened,
}

/// 完整登录流程：起回环 → 开浏览器 → 收码 → 联网验 → 落盘。返回档位与 URL。
pub fn login(root: &Path) -> ProotResult<LoginOutcome> {
    let listener = TcpListener::bind("127.0.0.1:0").map_err(ProotError::Io)?;
    let port = listener.local_addr().map_err(ProotError::Io)?.port();
    let mut guard = StateGuard::new()?;
    let loopback = format!("http://127.0.0.1:{}/done", port);
    let url = build_fan_url(&fan_page_url(), &loopback, guard.state());
    let opened = open_browser(&url); // 开浏览器（失败也继续等，用户可手动开 URL）
    let code = await_code_with_guard(&listener, &mut guard)?;
    let tier = redeem(root, &code)?;
    Ok(LoginOutcome { tier, url, opened })
}

// ============================ 唤起手机浏览器 ============================

fn try_launch(cmd: &str, args: &[&str]) -> bool {
    Command::new(cmd)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// 唤起浏览器：`termux-open-url` → `am start -a android.intent.action.VIEW`（含
/// `/system/bin/am` 兜底）→ `xdg-open`。全失败返回 [`Opened::Failed`]。
pub fn open_browser(url: &str) -> Opened {
    if try_launch("termux-open-url", &[url]) {
        return Opened::Via("termux-open-url".into());
    }
    if try_launch(
        "am",
        &["start", "-a", "android.intent.action.VIEW", "-d", url],
    ) {
        return Opened::Via("am".into());
    }
    for am in ["/system/bin/am", "/system/xbin/am"] {
        if std::path::Path::new(am).exists()
            && try_launch(
                am,
                &["start", "-a", "android.intent.action.VIEW", "-d", url],
            )
        {
            return Opened::Via(am.into());
        }
    }
    if try_launch("xdg-open", &[url]) {
        return Opened::Via("xdg-open".into());
    }
    Opened::Failed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "mox-proot-fan2-test-{}-{}",
            tag,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    // ---- URL 拼装 ----
    #[test]
    fn build_fan_url_appends_query() {
        let u = build_fan_url("https://site/fan", "http://127.0.0.1:5000/done", "abc123");
        assert!(u.starts_with("https://site/fan?redirect="));
        assert!(u.contains("&state=abc123"));
        assert!(u.contains("127.0.0.1%3A5000")); // ':' 被编码
    }

    #[test]
    fn build_fan_url_amp_when_page_has_query() {
        let u = build_fan_url("https://site/fan?x=1", "http://127.0.0.1:1/done", "s");
        assert!(u.contains("fan?x=1&redirect="));
    }

    #[test]
    fn url_encode_spec() {
        assert_eq!(url_encode("a-b_c.d~e"), "a-b_c.d~e");
        assert_eq!(url_encode("http://x:1/"), "http%3A%2F%2Fx%3A1%2F");
    }

    // ---- 回环请求解析 ----
    #[test]
    fn parse_callback_ok() {
        let req = "GET /done?code=dm9vMQ.abc&state=deadbeef HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";
        let (code, state) = parse_callback(req).unwrap();
        assert_eq!(code, "dm9vMQ.abc");
        assert_eq!(state, "deadbeef");
    }

    #[test]
    fn parse_callback_rejects_bad() {
        assert!(parse_callback("").is_none());
        assert!(parse_callback("GET /done HTTP/1.1").is_none()); // 无 query
        assert!(parse_callback("GET /done?state=x HTTP/1.1").is_none()); // 无 code
        assert!(parse_callback("GET /done?code= HTTP/1.1").is_none()); // 空 code
    }

    #[test]
    fn parse_callback_ignores_extra_params() {
        let req = "GET /done?foo=1&code=C.S&state=ST&bar=2 HTTP/1.1";
        let (c, s) = parse_callback(req).unwrap();
        assert_eq!(c, "C.S");
        assert_eq!(s, "ST");
    }

    // ---- 落盘 / 状态 ----
    #[test]
    fn save_load_roundtrip_and_is_fan() {
        let root = tmp("store");
        std::fs::create_dir_all(&root).unwrap();
        assert!(!is_fan(&root));
        save_state(
            &root,
            &FanState {
                code: "c.s".into(),
                tier: "fan".into(),
                exp: 0,
            },
        )
        .unwrap();
        assert!(is_fan(&root));
        let st = load_state(&root).unwrap();
        assert_eq!(st.code, "c.s");
        assert_eq!(st.tier, "fan");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn load_state_ignores_expired_file() {
        let root = tmp("expfile");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            fan_file_path(&root),
            "[fan]\ncode=\"x\"\ntier=\"fan\"\nexp=1\n",
        )
        .unwrap();
        assert!(!is_fan(&root));
        let _ = std::fs::remove_dir_all(&root);
    }

    // ---- 在线校验 / 灰度：只验纯逻辑，不打真实网络 ----
    #[test]
    fn online_defaults_shape() {
        assert!(fan_page_url().starts_with("http"));
        assert_eq!(verify_mode(), "online");
    }

    #[test]
    fn fan_enabled_matches_env() {
        assert_eq!(
            fan_enabled(),
            std::env::var(FAN_ENABLE_ENV).as_deref() == Ok("1")
        );
    }

    // ---- 回环：真实 localhost 收一次包，端到端验证 await_code ----
    #[test]
    fn await_code_end_to_end_on_localhost() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let mut s = std::net::TcpStream::connect(addr).unwrap();
            let req = "GET /done?code=THECODE.SIG&state=st-xyz HTTP/1.1\r\n\r\n";
            s.write_all(req.as_bytes()).unwrap();
            let mut buf = [0u8; 256];
            let _ = s.read(&mut buf); // 读成功页
        });
        let code = await_code(&listener, "st-xyz").expect("应收到 code");
        assert_eq!(code, "THECODE.SIG");
        handle.join().unwrap();
    }

    #[test]
    fn await_code_rejects_state_mismatch() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let mut s = std::net::TcpStream::connect(addr).unwrap();
            s.write_all(b"GET /done?code=X.S&state=WRONG HTTP/1.1\r\n\r\n")
                .unwrap();
            let mut buf = [0u8; 256];
            let _ = s.read(&mut buf);
        });
        let err = await_code(&listener, "RIGHT").unwrap_err();
        assert!(matches!(err, ProotError::InvalidArg(_)));
        handle.join().unwrap();
    }

    // ---- CSPRNG state + 一次性消费 ----
    #[test]
    fn state_guard_is_64_hex_csprng() {
        let a = StateGuard::new().unwrap();
        let b = StateGuard::new().unwrap();
        assert_eq!(a.state().len(), 64);
        assert!(a.state().bytes().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(a.state(), a.state().to_ascii_lowercase());
        assert_ne!(a.state(), b.state(), "两次生成不得重复");
    }

    #[test]
    fn state_guard_consumes_once_and_rejects_replay() {
        let mut g = StateGuard::new().unwrap();
        let expected = g.state().to_string();
        assert!(!g.consume("wrong"));
        assert!(!g.consume(&expected), "错误校验后 guard 即失效");
        let mut g2 = StateGuard::new().unwrap();
        let s2 = g2.state().to_string();
        assert_eq!(s2.len(), 64);
        assert!(g2.consume(&s2), "严格相等首次通过");
        assert!(!g2.consume(&s2), "重放必须拒绝");
        assert!(!g2.consume(""), "空串不得通过");
    }

    #[test]
    fn await_code_with_guard_rejects_second_callback() {
        let mut guard = StateGuard::new().unwrap();
        let state = guard.state().to_string();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let req = format!("GET /done?code=C.S&state={} HTTP/1.1\r\n\r\n", state);
        let req2 = req.clone();
        let h1 = std::thread::spawn(move || {
            let mut s = std::net::TcpStream::connect(addr).unwrap();
            s.write_all(req.as_bytes()).unwrap();
            let mut buf = [0u8; 256];
            let _ = s.read(&mut buf);
        });
        assert_eq!(await_code_with_guard(&listener, &mut guard).unwrap(), "C.S");
        h1.join().unwrap();
        let h2 = std::thread::spawn(move || {
            let mut s = std::net::TcpStream::connect(addr).unwrap();
            s.write_all(req2.as_bytes()).unwrap();
            let mut buf = [0u8; 256];
            let _ = s.read(&mut buf);
        });
        assert!(
            await_code_with_guard(&listener, &mut guard).is_err(),
            "消费后的 state 不得再接受回调"
        );
        h2.join().unwrap();
    }
}
