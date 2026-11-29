# 热路径基准表

> 可复现基准：三条纯逻辑热路径，用 `hyperfine` 跑 10 次（warmup 3）。
> 目的不是绝对性能排名，而是给 CI 性能门槛（B3）一条可比对基线：
> 同机型、同工具链下超过基线 5% 即视为退化。

## 测试环境

| 项 | 值 |
|---|---|
| 架构 | x86_64 |
| 内核 | 6.6.117-45.14.1.tl4.x86_64 |
| CPU | AMD EPYC 9754 128-Core Processor |
| 逻辑核 | 32 |
| 工具链 | rustc 1.93.0 (2026-01-19) |
| 基准工具 | hyperfine 1.20.0 |
| 迭代量 | `MOX_BENCH_N=5000` |
| 构建 | `cargo build --release --example bench_hotpath` |

> 说明：CI runner 机型与此处不同，门槛以「同环境相对基线」为准，不跨机型比绝对值。
> 真机（Android/ARM64）端到端性能另测，见 `docs/design/0001-why-not-ptrace.md`。

## 负载定义

| 负载 | 覆盖路径 | 单次工作量 |
|---|---|---|
| `translate` | 路径翻译热路径（`guest_to_host` + `host_to_guest`） | 5000 次往返 |
| `watch` | inotify watch 表绑定与事件回翻 | 5000 次 bind+event |
| `report` | 安全报告 JSON 生成（`render`） | 5000 次序列化 |

## 基线结果（mean ± σ）

| 负载 | mean | σ | median | min |
|---|---|---|---|---|
| `translate` | 7.86 ms | 0.45 ms | 7.69 ms | 7.46 ms |
| `watch` | 5.93 ms | 0.25 ms | 5.83 ms | 5.56 ms |
| `report` | 19.53 ms | 0.65 ms | 19.29 ms | 18.91 ms |

折算单次（mean / 5000）：`translate` ≈ 1.57 µs、`watch` ≈ 1.19 µs、`report` ≈ 3.91 µs。

## 复现

```bash
cd moxsh-proot
cargo build --release --example bench_hotpath
export MOX_BENCH_N=5000
hyperfine --warmup 3 --runs 10 \
  --export-json /tmp/bench-translate.json \
  './target/release/examples/bench_hotpath translate'
# 换成 watch / report 重复即可
```

## 退化判定

在 CI 或本机重跑，若任一负载 mean 超过上表基线 5%（translate > 8.25 ms、
watch > 6.23 ms、report > 20.51 ms），视为性能退化，需定位后再合并。
基准 example 与 escape_suite 一起进 `cargo test --all-targets` 的编译检查。
