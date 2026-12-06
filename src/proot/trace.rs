//! 结构化 trace：把路径翻译决策写成 `mox-trace.jsonl`，每行一条事件。
//!
//! 「可审计」要能被 `jq` 统计——翻译 top10、绑定命中率、平均耗时都从
//! 这个文件或内存事件表直接算得出，而不是一句形容词。
//!
//! 开关：`MOX_TRACE=1` 时才记录。默认关闭，ptrace 热路径只做一次布尔判断，
//! 不打开文件、不做格式化。事件先入内存缓冲，引擎退出前 [`flush`] 一次落盘，
//! 避免每条 syscall 一次 write。

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// 一条翻译事件。字段稳定，供 `jq` 直接消费。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceEvent {
    pub pid: i32,
    /// syscall 名（如 openat/stat），由调用方传入。
    pub syscall: String,
    /// guest 视角路径。
    pub guest: String,
    /// 翻译后的 host 路径。
    pub host: String,
    /// 命中的 binding guest 前缀；未命中（落 rootfs）为 None。
    pub binding: Option<String>,
    /// 改写结果（written / relocated / unchanged / skipped）。
    pub outcome: String,
    /// 本次翻译耗时（纳秒）。
    pub cost_ns: u128,
}

impl TraceEvent {
    /// 单行 JSON（字段序固定，便于 diff 与 grep）。
    pub fn to_json(&self) -> String {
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
        let binding = match &self.binding {
            Some(b) => format!("\"{}\"", esc(b)),
            None => "null".to_string(),
        };
        format!(
            "{{\"pid\":{},\"syscall\":\"{}\",\"guest\":\"{}\",\"host\":\"{}\",\"binding\":{},\"outcome\":\"{}\",\"cost_ns\":{}}}",
            self.pid,
            esc(&self.syscall),
            esc(&self.guest),
            esc(&self.host),
            binding,
            esc(&self.outcome),
            self.cost_ns,
        )
    }
}

/// trace 缓冲。RefCell 让 `&self` 的 tracer 也能记录（热路径无锁）。
pub struct TraceLog {
    enabled: bool,
    events: RefCell<Vec<TraceEvent>>,
}

impl Default for TraceLog {
    fn default() -> Self {
        Self::new()
    }
}

impl TraceLog {
    /// 依据 `MOX_TRACE` 决定是否启用；非 "1" 一律关闭。
    pub fn new() -> Self {
        let enabled = std::env::var("MOX_TRACE")
            .map(|v| v == "1")
            .unwrap_or(false);
        Self {
            enabled,
            events: RefCell::new(Vec::new()),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// 记录一条事件。关闭时直接返回，不构造任何数据。
    pub fn record(&self, ev: TraceEvent) {
        if self.enabled {
            self.events.borrow_mut().push(ev);
        }
    }

    pub fn len(&self) -> usize {
        self.events.borrow().len()
    }

    pub fn is_empty(&self) -> bool {
        self.events.borrow().is_empty()
    }

    /// 落盘为 JSONL。关闭或空表不产生文件。
    pub fn flush(&self, path: &Path) -> std::io::Result<()> {
        if !self.enabled || self.is_empty() {
            return Ok(());
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut out = String::new();
        for ev in self.events.borrow().iter() {
            out.push_str(&ev.to_json());
            out.push('\n');
        }
        let tmp = path.with_extension("jsonl.tmp");
        std::fs::write(&tmp, out)?;
        std::fs::rename(&tmp, path)
    }
}

/// 默认 trace 路径：`$PREFIX/var/mox/mox-trace.jsonl`。
pub fn trace_path(prefix: &Path) -> PathBuf {
    prefix.join("var/mox/mox-trace.jsonl")
}

/// 翻译 top N：按 syscall 名计数降序。供 CLI 内建统计与测试结果核对。
pub fn top_syscalls(events: &[TraceEvent], n: usize) -> Vec<(String, usize)> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for e in events {
        *counts.entry(e.syscall.as_str()).or_insert(0) += 1;
    }
    let mut v: Vec<(String, usize)> = counts
        .into_iter()
        .map(|(k, n)| (k.to_string(), n))
        .collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    v.truncate(n);
    v
}

/// 绑定命中率：命中 binding 的事件数 / 总事件数。无事件返回 0.0。
pub fn binding_hit_rate(events: &[TraceEvent]) -> f64 {
    if events.is_empty() {
        return 0.0;
    }
    let hits = events.iter().filter(|e| e.binding.is_some()).count();
    hits as f64 / events.len() as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(syscall: &str, binding: Option<&str>, cost: u128) -> TraceEvent {
        TraceEvent {
            pid: 42,
            syscall: syscall.into(),
            guest: "/usr/bin/ls".into(),
            host: "/rootfs/usr/bin/ls".into(),
            binding: binding.map(str::to_string),
            outcome: "written".into(),
            cost_ns: cost,
        }
    }

    #[test]
    fn event_json_has_null_binding_and_escaped_path() {
        let mut e = ev("openat", None, 123);
        assert_eq!(
            e.to_json(),
            "{\"pid\":42,\"syscall\":\"openat\",\"guest\":\"/usr/bin/ls\",\"host\":\"/rootfs/usr/bin/ls\",\"binding\":null,\"outcome\":\"written\",\"cost_ns\":123}"
        );
        e.binding = Some("/usr".into());
        e.guest = "/a\"b".into();
        let j = e.to_json();
        assert!(j.contains("\"binding\":\"/usr\""));
        assert!(j.contains("guest\":\"/a\\\"b\""));
    }

    #[test]
    fn top_syscalls_sorted_then_name() {
        let events = vec![
            ev("openat", None, 1),
            ev("stat", None, 1),
            ev("openat", None, 1),
            ev("stat", None, 1),
            ev("readlink", None, 1),
        ];
        assert_eq!(
            top_syscalls(&events, 2),
            vec![("openat".to_string(), 2), ("stat".to_string(), 2)]
        );
    }

    #[test]
    fn binding_hit_rate_counts_only_binding_events() {
        let events = vec![
            ev("openat", Some("/usr"), 1),
            ev("stat", None, 1),
            ev("openat", Some("/etc"), 1),
            ev("stat", None, 1),
        ];
        assert!((binding_hit_rate(&events) - 0.5).abs() < 1e-9);
        assert_eq!(binding_hit_rate(&[]), 0.0);
    }

    #[test]
    fn disabled_log_records_nothing() {
        // 测试进程通常未设 MOX_TRACE；显式构造关闭态验证语义。
        let log = TraceLog {
            enabled: false,
            events: RefCell::new(Vec::new()),
        };
        log.record(ev("openat", None, 1));
        assert!(log.is_empty());
    }

    #[test]
    fn enabled_log_flush_writes_jsonl() {
        let log = TraceLog {
            enabled: true,
            events: RefCell::new(vec![ev("openat", None, 1), ev("stat", None, 2)]),
        };
        let dir = std::env::temp_dir().join(format!("mox-trace-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = trace_path(&dir);
        log.flush(&path).unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        assert_eq!(content.lines().count(), 2);
        assert!(content.lines().all(|l| l.starts_with("{\"pid\":42")));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
