//! 安全能力报告：`--security-report` 的机读输出（D1）。
//!
//! 报告是产品，不是调试输出。它回答一个问题：这台机器上，容器引擎对
//! 「路径、fd、IPC、namespace」四道门分别能给出什么保证。字段稳定，
//! 第三方仅凭 JSON 即可复现结论，不依赖营销话术。
//!
//! 三块：
//! - `guaranteed`：内核或引擎强制保证的项；
//! - `not_guaranteed`：当前环境做不到、如实标注的项；
//! - `probes`：原始探测值（Landlock ABI、双栈、CLAT 等）。

use crate::proot::errors;
use crate::proot::net::ProbeResult;

/// 一个保证项：名称 + 是否成立 + 依据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Guarantee {
    pub name: &'static str,
    pub holds: bool,
    pub basis: String,
}

fn esc(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o
}

fn json_array(items: &[Guarantee]) -> String {
    let parts: Vec<String> = items
        .iter()
        .map(|g| {
            format!(
                "{{\"name\":\"{}\",\"holds\":{},\"basis\":\"{}\"}}",
                esc(g.name),
                g.holds,
                esc(&g.basis)
            )
        })
        .collect();
    format!("[{}]", parts.join(","))
}

/// 依据运行环境的探测结果构造保证列表。
///
/// 只用“明确成立”才进 guaranteed，其余进 not_guaranteed——宁可少承诺，
/// 不可把“可能”写成“保证”。
pub fn build(probe: &ProbeResult, landlock_abi: i32) -> (Vec<Guarantee>, Vec<Guarantee>) {
    let mut yes = Vec::new();
    let mut no = Vec::new();

    let has_ll = landlock_abi >= 1;
    let g_path = Guarantee {
        name: "path_translation",
        holds: true,
        basis: "所有路径参数经用户态翻译后落到 rootfs 前缀".into(),
    };
    yes.push(g_path);

    let g_fd = Guarantee {
        name: "fd_scope",
        holds: has_ll,
        basis: if has_ll {
            format!("Landlock ABI {} 可约束文件句柄访问", landlock_abi)
        } else {
            "内核未启用 Landlock，fd 作用域仅靠路径隔离".into()
        },
    };
    if has_ll {
        yes.push(g_fd)
    } else {
        no.push(g_fd)
    }

    let g_ipc = Guarantee {
        name: "ipc_scope",
        holds: landlock_abi >= 6,
        basis: if landlock_abi >= 6 {
            "Landlock ABI >= 6 支持信号与抽象 socket 作用域".into()
        } else {
            format!(
                "Landlock ABI {} < 6，无法限制跨域信号/抽象 socket",
                landlock_abi
            )
        },
    };
    if landlock_abi >= 6 {
        yes.push(g_ipc)
    } else {
        no.push(g_ipc)
    }

    let g_ns = Guarantee {
        name: "namespace_denied",
        holds: landlock_abi >= 12,
        basis: if landlock_abi >= 12 {
            "Landlock ABI >= 12 支持 namespace 规则".into()
        } else {
            "无 ABI12 命名空间规则，依赖路径隔离".into()
        },
    };
    if landlock_abi >= 12 {
        yes.push(g_ns)
    } else {
        no.push(g_ns)
    }

    let g_dns = Guarantee {
        name: "dns_dual_stack",
        holds: probe.v4_ok || probe.v6_ok || probe.clat,
        basis: format!("v4={} v6={} clat={}", probe.v4_ok, probe.v6_ok, probe.clat),
    };
    if g_dns.holds {
        yes.push(g_dns)
    } else {
        no.push(g_dns)
    }

    // io_uring 禁用与跨进程 fd/内存访问的默认拒绝，判定逻辑已在 policy 模块
    // 定义并单测，但运行时拦截需真实 tracee 端到端验证——如实放进 not_guaranteed，
    // 不把「策略已定义」冒充「已拦截」。
    no.push(Guarantee {
        name: "syscall_policy_runtime",
        holds: false,
        basis: "io_uring 禁用 / pidfd_getfd / process_vm_* 默认拒绝：策略判定已定义，运行时拦截待真实 tracee 验证".into(),
    });

    (yes, no)
}

/// 生成完整 JSON 报告。`probes` 段包含原始探测值，便于第三方复现。
pub fn render(probe: &ProbeResult, landlock_abi: i32) -> String {
    let (yes, no) = build(probe, landlock_abi);
    let codes: Vec<String> = errors::ALL
        .iter()
        .map(|c| format!("{{\"id\":\"{}\",\"errno\":{}}}", c.id, c.errno))
        .collect();
    format!(
        "{{\"schema\":1,\"guaranteed\":{},\"not_guaranteed\":{},\"probes\":{{\"landlock_abi\":{},\"v4_ok\":{},\"v6_ok\":{},\"clat\":{},\"kernel_release\":\"{}\",\"fingerprint\":\"{}\"}},\"error_codes\":[{}]}}",
        json_array(&yes),
        json_array(&no),
        landlock_abi,
        probe.v4_ok,
        probe.v6_ok,
        probe.clat,
        esc(&probe.kernel_release),
        esc(&probe.fingerprint),
        codes.join(","),
    )
}

/// 人话摘要，供 `--security-report` 不带 `--json` 时输出。
pub fn render_text(probe: &ProbeResult, landlock_abi: i32) -> String {
    let (yes, no) = build(probe, landlock_abi);
    let mut out = String::from("== mox-proot 安全能力报告 ==\n\n");
    out.push_str("保证项：\n");
    for g in &yes {
        out.push_str(&format!("  + {}: {}\n", g.name, g.basis));
    }
    if !no.is_empty() {
        out.push_str("不做保证：\n");
        for g in &no {
            out.push_str(&format!("  - {}: {}\n", g.name, g.basis));
        }
    }
    out.push_str(&format!(
        "\n机器可读：加 --json；错误码契约共 {} 条。\n",
        errors::ALL.len()
    ));
    out
}

/// Landlock ABI 探测：直接 syscall 查询版本，无副作用。
/// 返回 -1 表示不支持。Linux 上 SYS_landlock_create_ruleset = 444。
pub fn probe_landlock_abi() -> i32 {
    #[cfg(target_os = "linux")]
    {
        let r = unsafe { libc::syscall(444, std::ptr::null::<libc::c_void>(), 0usize, 1u32) };
        if r < 0 {
            -1
        } else {
            r as i32
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        -1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe() -> ProbeResult {
        ProbeResult {
            v4_ok: true,
            v6_ok: false,
            clat: false,
            kernel_release: "6.1".into(),
            fingerprint: "lo".into(),
            ..Default::default()
        }
    }

    #[test]
    fn no_landlock_moves_fd_ipc_ns_to_not_guaranteed() {
        let (yes, no) = build(&probe(), -1);
        assert!(yes.iter().any(|g| g.name == "path_translation"));
        assert!(no.iter().any(|g| g.name == "fd_scope"));
        assert!(no.iter().any(|g| g.name == "ipc_scope"));
        assert!(no.iter().any(|g| g.name == "namespace_denied"));
    }

    #[test]
    fn abi12_promises_all_four_gates() {
        let (yes, no) = build(&probe(), 12);
        for name in ["fd_scope", "ipc_scope", "namespace_denied"] {
            assert!(yes.iter().any(|g| g.name == name), "{} 应成立", name);
            assert!(
                !no.iter().any(|g| g.name == name),
                "{} 不应在不保证列表",
                name
            );
        }
        // 运行时 syscall 策略是独立维度，不随 Landlock ABI 变化，始终如实标注待验证。
        assert!(no.iter().any(|g| g.name == "syscall_policy_runtime"));
    }

    #[test]
    fn render_is_valid_shape_and_carries_error_codes() {
        let json = render(&probe(), 6);
        assert!(json.contains("\"guaranteed\":["));
        assert!(json.contains("\"not_guaranteed\":["));
        assert!(json.contains("\"landlock_abi\":6"));
        assert!(json.contains("\"error_codes\":["));
        assert!(json.contains("MOX_E021"));
        assert!(!render_text(&probe(), 6).is_empty());
    }
}
