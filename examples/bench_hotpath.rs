//! 三条可复现热路径负载，供 hyperfine 跑基准表（docs/benchmark.md）。
//!
//! 用法：`cargo run --release --example bench_hotpath -- <workload>`
//! - `translate`：路径翻译（guest→host + host→guest）循环
//! - `watch`：inotify watch 表事件回翻循环
//! - `report`：安全报告 JSON 生成循环
//!
//! 固定迭代次数（由环境变量 MOX_BENCH_N 控制，默认 2000），使结果跨机型可比。
//! 不引入 criterion/benches 依赖——examples 走标准 cargo，CI 无需额外工具链。

use mox_proot::proot::net::ProbeResult;
use mox_proot::proot::path_semantics::WatchTable;
use mox_proot::proot::security_report;
use mox_proot::proot::translate::TranslateRules;
use std::env;
use std::path::Path;

fn main() {
    let workload = env::args().nth(1).unwrap_or_else(|| "translate".into());
    let n: usize = env::var("MOX_BENCH_N")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(2000);

    let mut rules = TranslateRules::new(Path::new("/sandbox/rootfs"));
    rules.add_binding("/host/src", "/src");

    match workload.as_str() {
        "translate" => bench_translate(&rules, n),
        "watch" => bench_watch(&rules, n),
        "report" => bench_report(n),
        other => {
            eprintln!("未知负载: {}（可选 translate/watch/report）", other);
            std::process::exit(2);
        }
    }
}

fn bench_translate(rules: &TranslateRules, n: usize) {
    let paths = [
        "/etc/hosts",
        "/src/app/main.rs",
        "/usr/bin/ls",
        "/a/b/c/d/e",
    ];
    let mut sink = 0usize;
    for i in 0..n {
        let g = paths[i % paths.len()];
        let h = rules.guest_to_host(g);
        if rules.host_to_guest(&h).is_some() {
            sink += 1;
        }
    }
    println!("translate n={} sink={}", n, sink);
}

fn bench_watch(rules: &TranslateRules, n: usize) {
    let mut w = WatchTable::new();
    w.add_reverse_binding(Path::new("/host/src"), "/src");
    for i in 0..n {
        w.bind_wd((i % 64) as i32, "/src/app");
        let _ = w.event_to_guest(rules, Path::new("/host/src/app/main.rs"));
    }
    println!("watch n={} active={}", n, w.len());
}

fn bench_report(n: usize) {
    let probe = ProbeResult {
        v4_ok: true,
        kernel_release: "bench".into(),
        fingerprint: "bench".into(),
        ..Default::default()
    };
    let mut sink = 0usize;
    for _ in 0..n {
        sink += security_report::render(&probe, 6).len();
    }
    println!("report n={} sink={}", n, sink);
}
