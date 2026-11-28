//! 端口转发助手（容器服务 → 手机本地访问地址）。
//!
//! # 为什么不是真的"转发进程"
//! PRoot **不做 network namespace 隔离**（见 `net.rs` 模块文档）：容器内进程
//! bind 的端口在宿主网络栈上直接可见。因此本助手不启动 SOCAT/SSH 隧道（那
//! 反而多此一举），而是做三件真正有用的事：
//! 1. **探测**端口是否真在监听（TCP connect 到 127.0.0.1:port）；
//! 2. **生成**容器外可访问的 `127.0.0.1:port` / 局域网地址，配常见服务预设
//!    （VNC=5900 / noVNC=6080 / SSH=8022 / HTTP=8080）；
//! 3. **提示**Termux/Android 上 bind 1024 以下特权端口需要 root 或 proot -0，
//!    给出改用高位端口的安全建议。
//!
//! 对标 distrobox/portmapper 的"一键映射"体验，但尊重 PRoot 共享网络栈的
//! 真实语义——不为缺少 netns 而假装做转发。零新依赖（只用 std::net），NDK 可编。

use std::fmt::Write as _;
use std::net::{IpAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;

/// 常见容器内服务预设（端口 + 用途 + 访问提示）。
pub const PRESETS: &[(&str, u16, &str)] = &[
    ("vnc", 5900, "TigerVNC 桌面"),
    ("novnc", 6080, "noVNC 网页桌面（浏览器打开）"),
    ("ssh", 8022, "SSH（Termux 默认 8022，非特权端口）"),
    ("http", 8080, "Web 服务 / 开发服务器"),
    ("jupyter", 8888, "Jupyter Notebook"),
];

/// 探测本机某 TCP 端口是否在监听（connect 成功即监听）。
pub fn probe(port: u16, timeout: Duration) -> bool {
    let addr = format!("127.0.0.1:{}", port);
    match addr.to_socket_addrs() {
        Ok(mut it) => match it.next() {
            Some(sa) => TcpStream::connect_timeout(&sa, timeout).is_ok(),
            None => false,
        },
        Err(_) => false,
    }
}

/// 按名字查预设端口；未命中时若 name 是纯数字则当作端口。
pub fn resolve_port(name: &str) -> Option<u16> {
    if let Some((_, p, _)) = PRESETS.iter().find(|(n, _, _)| *n == name) {
        return Some(*p);
    }
    name.parse::<u16>().ok()
}

/// 生成某个端口的访问报告（探测 + 地址 + 预设说明）。
pub fn report(port: u16, probe_live: bool) -> String {
    let listening = if probe_live {
        probe(port, Duration::from_millis(400))
    } else {
        false
    };
    let preset = PRESETS
        .iter()
        .find(|(_, p, _)| *p == port)
        .map(|(_, _, d)| *d)
        .unwrap_or("自定义服务");
    let mut out = format!("# 端口 {}（{}）\n\n", port, preset);
    out.push_str(&format!(
        "- 状态：{}\n",
        if probe_live {
            if listening {
                "✓ 正在监听"
            } else {
                "✗ 未监听（容器内服务可能没启动）"
            }
        } else {
            "（未探测，仅生成地址）"
        }
    ));
    out.push_str(&format!("- 手机本地：http://127.0.0.1:{}\n", port));
    // 局域网地址提示（Android 常见 wlan0，具体 IP 由宿主决定，不硬编码）。
    out.push_str(&format!(
        "- 局域网：同 WiFi 设备访问 `http://<手机IP>:{}`（IP 用 `ip addr` / `ifconfig` 查）\n",
        port
    ));
    out.push_str(&format!(
        "- 容器内 bind：{}\n",
        if port < 1024 {
            "⚠ 1024 以下为特权端口，无 root 会失败；改用 ≥1024 的高位端口（如 8080 代替 80）"
        } else {
            "✓ 高位端口，普通用户可直接 bind"
        }
    ));
    out
}

/// 列出全部预设。
pub fn list_presets() -> String {
    let mut out =
        String::from("# 常见服务端口预设（PRoot 共享宿主网络，容器内 bind 即可在手机访问）\n\n");
    for (name, port, desc) in PRESETS {
        let _ = writeln!(out, "  {:<10} {:<6} {}", name, port, desc);
    }
    out.push_str("\n用法: net forward <服务名|端口>，如 `net forward vnc` / `net forward 8080`\n");
    out.push_str("提示：PRoot 不隔离网络，无需额外转发进程；端口在宿主网络栈直接可见。\n");
    out
}

/// 解析一张"端口映射表"文本（每行 `宿主端口:容器端口` 或 `服务名`），
/// 输出规划报告（不真 bind，仅规划；对标 portmapper 的 --dry-run）。
pub fn plan_mappings(lines: &[String]) -> String {
    let mut out = String::from("# 端口映射规划（PRoot 共享网络栈，仅提示可达性，无转发进程）\n\n");
    if lines.is_empty() {
        out.push_str("（无映射）\n");
        return out;
    }
    for line in lines {
        let spec = line.trim();
        if spec.is_empty() || spec.starts_with('#') {
            continue;
        }
        if let Some((host, guest)) = spec.split_once(':') {
            let hp = host.trim().parse::<u16>().ok();
            let gp = resolve_port(guest.trim());
            match (hp, gp) {
                (Some(h), Some(g)) => {
                    let equal = if h == g {
                        "（同端口，直连）"
                    } else {
                        ""
                    };
                    let _ = writeln!(
                        out,
                        "  {} <- 容器 {} {}{}",
                        h,
                        g,
                        PRESETS
                            .iter()
                            .find(|(_, p, _)| *p == g)
                            .map(|(_, _, d)| *d)
                            .unwrap_or(""),
                        equal
                    );
                }
                _ => {
                    let _ = writeln!(out, "  ✗ 无法解析映射：{}（期望 宿主端口:容器端口）", spec);
                }
            }
        } else if let Some(p) = resolve_port(spec) {
            let _ = writeln!(out, "  {} <- 容器 {}（服务 {}）", p, p, spec);
        } else {
            let _ = writeln!(
                out,
                "  ✗ 未知服务：{}（用 `net forward --list` 看预设）",
                spec
            );
        }
    }
    out.push_str("\n说明：容器服务 bind 后，宿主 127.0.0.1:<端口> 即直接可达，无需转发。\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_port_by_preset_and_number() {
        assert_eq!(resolve_port("vnc"), Some(5900));
        assert_eq!(resolve_port("novnc"), Some(6080));
        assert_eq!(resolve_port("ssh"), Some(8022));
        assert_eq!(resolve_port("8080"), Some(8080));
        assert_eq!(resolve_port("not-a-port"), None);
        assert_eq!(resolve_port("70000"), None); // 超出 u16
    }

    #[test]
    fn report_warns_privileged_port() {
        let r = report(80, false);
        assert!(r.contains("特权端口"));
        assert!(r.contains("127.0.0.1:80"));
        let r2 = report(8080, false);
        assert!(r2.contains("高位端口"));
    }

    #[test]
    fn plan_mappings_parses_both_forms() {
        let lines = vec![
            "6080:6080".to_string(),
            "ssh".to_string(),
            "# 注释".to_string(),
            "bad:spec".to_string(),
            "unknownsvc".to_string(),
        ];
        let out = plan_mappings(&lines);
        assert!(out.contains("6080 <- 容器 6080"));
        assert!(out.contains("8022 <- 容器 8022"));
        assert!(out.contains("无法解析映射"));
        assert!(out.contains("未知服务"));
        assert!(!out.contains("注释"));
    }

    #[test]
    fn probe_closed_port_returns_false() {
        // 选一个极可能无人监听的高位端口；即便碰巧被占也只是断言方向验证。
        let r = probe(1, Duration::from_millis(50));
        assert_eq!(r, false); // 特权端口，普通环境不会监听
    }
}
