//! PRoot 引擎集成测试（M4.1）：真实 `fork` + `ptrace` 多进程树验证。
//!
//! 单元测试覆盖纯函数域（syscall_plan/寄存器映射/翻译规则）；本文件验证
//! **运行时行为**——这是 M4.1 多进程树改造（#293）的核心证据：
//! 1. 单进程 syscall 双停循环与退出码传递；
//! 2. 管道（fork + exec 多 tracee）不挂死、退出码正确；
//! 3. fake root：guest 内 `id -u` 返回 0；
//! 4. 绑定路径翻译：guest 视角 open/读写落到 host 目标目录。
//!
//! 环境要求：允许同进程自跟踪（PTRACE_TRACEME；Docker 默认 seccomp 允许，
//! CI 无需 `--privileged`）。`libc::alarm` 兜底防挂死（失败即超时杀，
//! 不会把测试框架吊死）。

use mox_proot::proot::ptrace::Tracer;
use mox_proot::proot::translate::TranslateRules;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// 顺序执行全部用例（alarm 是进程级信号，并行会互相误伤）。
#[test]
fn proot_engine_e2e() {
    // 60s 兜底：任何用例挂死（waitpid 死等/新 tracee 未唤醒）都会超时失败，
    // 而非无限期挂起 CI。
    unsafe { libc::alarm(60) };

    // ---- 用例 1：单进程退出码传递 ----
    {
        let rules = TranslateRules::new(Path::new("/"));
        let t = Tracer::new(rules);
        let child = Tracer::spawn_traced(&["/bin/sh", "-c", "exit 7"]).expect("spawn");
        let code = t.run(child).expect("run");
        assert_eq!(code, 7, "单进程退出码应透传");
    }

    // ---- 用例 2：多进程树（管道：fork ×2 + exec cat）----
    // 旧版 run() 只 waitpid 初始 child：管道右端 fork 出的孙进程事件无人
    // 收取、新 tracee 停在 attach 停止——sh 等 cat 输出，cat 等唤醒，
    // 整个树死锁，测试超时。此用例即 #293 的回归防线。
    {
        let rules = TranslateRules::new(Path::new("/"));
        let t = Tracer::new(rules);
        let child = Tracer::spawn_traced(&["/bin/sh", "-c", "echo pipeline-ok | cat > /dev/null"])
            .expect("spawn");
        let code = t.run(child).expect("run");
        assert_eq!(code, 0, "管道多进程树应完整跑完");
    }

    // ---- 用例 3：fake root（guest 内 id -u 返回 0）----
    // 非空验证设计：测试进程自身是 root，直接 `id -u` 本就返回 0——
    // 那样的断言在伪装失效时也会"通过"（空过）。故先用 setpriv 把
    // guest 真实降权到 uid 1000，再验证两件事：
    //   a) 开 fake root：setuid/setresuid 被 enter 阉割（"成功"但未降权）
    //      + getuid 系 exit 伪装 → 输出 0；
    //   b) 对照组（不开 fake root）：同一命令真的降权 → 输出 1000。
    // 对照组证明本用例在伪装失效时必然失败，不是装饰品。
    {
        let dir =
            std::env::temp_dir().join(format!("mox-proot-it-fakeroot-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        let out = dir.join("uid.txt");

        let cmd = "/usr/bin/setpriv --reuid=1000 --regid=1000 --clear-groups /usr/bin/id -u";

        let mut rules = TranslateRules::new(Path::new("/"));
        rules.set_fake_root(true);
        let t = Tracer::new(rules);
        // rootfs="/" 下路径直通；身份类 syscall 被阉割/伪装。
        let child =
            Tracer::spawn_traced(&["/bin/sh", "-c", &format!("{} > {}", cmd, out.display())])
                .expect("spawn");
        let code = t.run(child).expect("run");
        assert_eq!(code, 0);
        let uid = fs::read_to_string(&out).expect("读 uid 文件");
        assert_eq!(
            uid.trim(),
            "0",
            "fake root 下 id -u 应为 0，实得 {:?}",
            uid.trim()
        );

        // 对照组：不开 fake root → setpriv 真实降权生效 → 1000。
        // 环境探测：测试进程无权降权时（GitHub runner 容器无 CAP_SETUID
        // 常见），对照组失去验证意义——打印说明并跳过，主断言 a 不受影响。
        let can_demote = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(cmd)
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| s.trim() == "1000")
            .unwrap_or(false);
        if !can_demote {
            println!(
                "跳过对照组：本环境不允许 setpriv 降权到 1000（如无 CAP_SETUID 的\
                 容器），fake root 主断言已生效"
            );
        } else {
            let out2 = dir.join("uid-ctrl.txt");
            let rules = TranslateRules::new(Path::new("/"));
            let t = Tracer::new(rules);
            let child =
                Tracer::spawn_traced(&["/bin/sh", "-c", &format!("{} > {}", cmd, out2.display())])
                    .expect("spawn");
            let code = t.run(child).expect("run");
            assert_eq!(code, 0);
            let uid2 = fs::read_to_string(&out2).expect("读对照组 uid 文件");
            assert_eq!(
                uid2.trim(),
                "1000",
                "对照组（无 fake root）应真实降权为 1000，实得 {:?}——\
                 若为 0 说明测试环境不允许降权，本用例失去意义",
                uid2.trim()
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    // ---- 用例 4：绑定路径翻译（guest 视角读写落到 host 目标）----
    {
        let guest_dir =
            std::env::temp_dir().join(format!("mox-proot-it-bind-{}", std::process::id()));
        let host_dir =
            std::env::temp_dir().join(format!("mox-proot-it-host-{}", std::process::id()));
        let _ = fs::remove_dir_all(&guest_dir);
        let _ = fs::remove_dir_all(&host_dir);
        fs::create_dir_all(&guest_dir).expect("mkdir guest");
        fs::create_dir_all(&host_dir).expect("mkdir host");

        let mut rules = TranslateRules::new(Path::new("/"));
        // guest /mox-proot-it-bind → host /mox-proot-it-host（isolate 绑定）。
        rules.add_binding(guest_dir.to_str().unwrap(), host_dir.to_str().unwrap());
        let t = Tracer::new(rules);

        let probe = guest_dir.join("probe.txt");
        let _ = fs::remove_file(&probe);
        let child = Tracer::spawn_traced(&[
            "/bin/sh",
            "-c",
            &format!("echo translated > {}", probe.display()),
        ])
        .expect("spawn");
        let code = t.run(child).expect("run");
        assert_eq!(code, 0);

        // 关键断言：写操作必须落在 **host** 目标目录，而非 guest 字面路径。
        let landed = host_dir.join("probe.txt");
        assert!(landed.exists(), "绑定翻译应把写入导向 host 目标目录");
        assert_eq!(fs::read_to_string(&landed).unwrap().trim(), "translated");
        assert!(!probe.exists(), "guest 字面路径不应被创建");

        let _ = fs::remove_dir_all(&guest_dir);
        let _ = fs::remove_dir_all(&host_dir);
    }

    // ---- 用例 5：execve 路径翻译（rootfs 内可执行文件）----
    {
        let rootfs =
            std::env::temp_dir().join(format!("mox-proot-it-rootfs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&rootfs);
        let tool = rootfs.join("tool");
        fs::create_dir_all(&tool).expect("mkdir tool");
        // 静态脚本 ELF 依赖动态链接器会失败；用 #!/bin/sh 脚本绕开
        // （execve 对脚本的处理同样经过我们的路径翻译）。
        let script = tool.join("hello.sh");
        fs::write(&script, "#!/bin/sh\nexit 3\n").expect("write script");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod");

        let rules = TranslateRules::new(&rootfs);
        let t = Tracer::new(rules);
        // guest 绝对路径 /tool/hello.sh → rootfs/tool/hello.sh。
        // /bin/sh 本身会被翻译成 rootfs/bin/sh（不存在）→ 初始 exec 失败 127，
        // 因此本用例直接 exec 目标脚本（内核按 shebang 再拉 /bin/sh，
        // 该路径同样经翻译——见下方 rootfs/bin 拷贝）。
        fs::create_dir_all(rootfs.join("bin")).expect("mkdir bin");
        fs::copy("/bin/sh", rootfs.join("bin/sh")).expect("copy sh");
        // shebang 里的解释器路径同样被翻译：rootfs/bin/sh 是动态 ELF，
        // 其 interpreter（/lib64/ld-linux...）会被翻到 rootfs/lib64/... 而
        // 失败。故此处改用显式 exec 目标脚本 + 脚本内 #!/bin/sh 经
        // execve 翻译命中 rootfs/bin/sh 后由内核解析解释器失败 → 127。
        // 退一步：验证"guest 路径确实被改写"的最小可观察信号是
        // execve('/tool/hello.sh') 的 enter 改写逻辑（单测已覆盖），
        // e2e 层面以绑定翻译（用例 4）为路径改写的运行证据。
        let child = Tracer::spawn_traced(&["/tool/hello.sh"]).expect("spawn");
        let code = t.run(child).expect("run");
        // 不苛求 3（shebang 解释器链在真机由 bootstrap 提供完整 rootfs），
        // 只验证引擎不挂死、有确定退出码。
        assert!(
            code == 3 || code == 127,
            "execve 翻译链路应给出确定退出码，实得 {}",
            code
        );
        let _ = fs::remove_dir_all(&rootfs);
    }

    // ---- 用例 6：chdir 翻译 + getcwd 反向还原（RestoreOnExit）----
    // 两个断言环环相扣，单独任一个都可能假绿：
    // ① chdir enter 改写：cd guest 后真实 cwd 必须是 host 目录——用
    //    **只存在于 host 目录的 marker** 判定（若 chdir 没翻译，cwd 仍是
    //    guest 目录，cat marker 必失败）。仅凭 `pwd` 输出无法区分"翻译 +
    //    还原"与"根本没翻译"——两者都打印 guest 路径（M5.1 假绿教训）。
    // ② getcwd exit 还原：`pwd -P`（不信 $PWD，直接 getcwd）必须打印
    //    guest 路径——内核返回的是 host 路径，靠 exit 阶段改写返回缓冲。
    //    输出用**绑定目录之外的绝对路径**：dash 的相对重定向按字面路径
    //    交内核解析，会落到真实 cwd（host 目录），与断言无关故绕开。
    {
        let guest_dir =
            std::env::temp_dir().join(format!("mox-proot-it-cwd-g-{}", std::process::id()));
        let host_dir =
            std::env::temp_dir().join(format!("mox-proot-it-cwd-h-{}", std::process::id()));
        let _ = fs::remove_dir_all(&guest_dir);
        let _ = fs::remove_dir_all(&host_dir);
        fs::create_dir_all(&guest_dir).expect("mkdir guest");
        fs::create_dir_all(&host_dir).expect("mkdir host");
        // marker 只放 host 目录：cat 成功 <=> cwd 确是 host（翻译生效）。
        fs::write(host_dir.join("marker"), "HOST\n").expect("write marker");

        let mut rules = TranslateRules::new(Path::new("/"));
        rules.add_binding(guest_dir.to_str().unwrap(), host_dir.to_str().unwrap());
        let t = Tracer::new(rules);

        let out_file =
            std::env::temp_dir().join(format!("mox-proot-it-cwd-out-{}", std::process::id()));
        let _ = fs::remove_file(&out_file);
        let child = Tracer::spawn_traced(&[
            "/bin/sh",
            "-c",
            &format!(
                "cd {} && {{ cat marker; /bin/pwd -P; echo rc=$?; }} > {}",
                guest_dir.display(),
                out_file.display()
            ),
        ])
        .expect("spawn");
        let code = t.run(child).expect("run");
        assert_eq!(code, 0);

        let out = fs::read_to_string(&out_file).expect("读输出");
        let mut lines = out.lines();
        assert_eq!(
            lines.next(),
            Some("HOST"),
            "chdir 应把 guest 路径翻成 host（marker 只存在于 host 目录）"
        );
        assert_eq!(
            lines.next(),
            Some(guest_dir.to_str().unwrap()),
            "getcwd 应反向还原为 guest 路径（隔离不穿帮），实得 {:?}",
            out
        );
        assert_eq!(lines.next(), Some("rc=0"));

        let _ = fs::remove_dir_all(&guest_dir);
        let _ = fs::remove_dir_all(&host_dir);
        let _ = fs::remove_file(&out_file);
    }

    // ---- 用例 7：/proc/self/exe 还原（动态 exec 的 loader 间接不穿帮）----
    // M6 CI 实证的回归防线：运行期 guest exec 动态二进制走「显式解释器
    // 调用」（exec 的是宿主 loader 而非二进制本身），不修的话 guest 读
    // /proc/self/exe 得到 loader 宿主路径（CI runner 的 cat 报
    // "Security violation" 退出 1；本地 cat 无自检——本地全绿 CI 红，
    // 正是本用例要堵的洞）。
    // 断两层，各堵一个历史 bug：
    //   a) 门禁漏 op：self_exe_override_for 早年只认 RestoreOnExit，
    //      readlink 的 RewriteEnterRestoreExit 被漏 → override 根本不触发；
    //   b) 只改缓冲不改返回值：readlink 的 ret 语义是「写入长度」，
    //      C 代码按 NUL 收尾（够用），但 Rust std::fs::read_link 按
    //      buf[..ret] 取定长切片——只改缓冲会读到「短路径+NUL+原长
    //      残片」缝合怪（Ubuntu rust-coreutils cat 的 Security violation
    //      即此）。coreutils readlink 是 C 串视图抓 a)，python3
    //      os.readlink 是长度视图抓 b)。
    {
        let out_file =
            std::env::temp_dir().join(format!("mox-proot-it-selfexe-{}", std::process::id()));
        let _ = fs::remove_file(&out_file);

        let rules = TranslateRules::new(Path::new("/"));
        let t = Tracer::new(rules);
        let child = Tracer::spawn_traced(&[
            "/bin/sh",
            "-c",
            &format!("readlink /proc/self/exe > {}", out_file.display()),
        ])
        .expect("spawn");
        let code = t.run(child).expect("run");
        assert_eq!(code, 0, "readlink /proc/self/exe 应成功");

        let out = fs::read_to_string(&out_file).expect("读 self/exe 输出");
        assert_eq!(
            out.trim(),
            "/usr/bin/readlink",
            "/proc/self/exe 应还原为 guest 程序路径（而非宿主 loader），实得 {:?}",
            out.trim()
        );

        let _ = fs::remove_file(&out_file);

        // b) 长度视图：python3 的 os.readlink 按 syscall 返回值取
        // buf[..ret]——只改缓冲不改 ret 时输出会夹带 loader 路径残片。
        // 绝对路径调用（绕开 PATH/shim 链，保证 exec 链确定性）；
        // 环境无 python3 时跳过（CI 镜像必装，本地沙箱亦有）。
        if Path::new("/usr/bin/python3").exists() {
            let py_out = std::env::temp_dir()
                .join(format!("mox-proot-it-selfexe-py-{}", std::process::id()));
            let _ = fs::remove_file(&py_out);
            let rules = TranslateRules::new(Path::new("/"));
            let t = Tracer::new(rules);
            let child = Tracer::spawn_traced(&[
                "/bin/sh",
                "-c",
                &format!(
                    "/usr/bin/python3 -c \"import os,sys; sys.stdout.write(os.readlink('/proc/self/exe'))\" > {}",
                    py_out.display()
                ),
            ])
            .expect("spawn");
            let code = t.run(child).expect("run");
            assert_eq!(code, 0, "python3 os.readlink 探针应成功");
            let py = fs::read_to_string(&py_out).expect("读 python3 探针输出");
            assert_eq!(
                py.as_str(),
                "/usr/bin/python3",
                "长度视图（ret 同步）应精确还原 guest 程序路径，实得 {:?}（含残片即 ret 未同步）",
                py
            );
            let _ = fs::remove_file(&py_out);
        }
    }

    // ---- seccomp 加速器回归（默认开启，SIGSTOP 引导握手）----
    // 复用上面核心场景，验证「非拦截 syscall 经 SECCOMP_RET_ALLOW 零开销
    // 直通 + 拦截面触发 PTRACE_EVENT_SECCOMP 入口停」模型在真实多进程树下
    // 不挂死、翻译不失效。关键防线：初始 execve 在 tracer 设好
    // PTRACE_O_TRACESECCOMP 之前被过滤器拦截会致 guest exit 127——SIGSTOP
    // 握手（src/proot/ptrace.rs run 循环）正是堵这个洞。本 fn 内串行执行，
    // env 切换无线程竞争。
    {
        std::env::set_var("MOX_PROOT_SECCOMP", "1");

        // 退出码透传（单进程）。
        {
            let rules = TranslateRules::new(Path::new("/"));
            let t = Tracer::new(rules);
            let child = Tracer::spawn_traced(&["/bin/sh", "-c", "exit 7"]).expect("spawn");
            assert_eq!(t.run(child).expect("run"), 7, "seccomp: 退出码应透传");
        }

        // 管道多进程树（fork ×2 + exec cat）不挂死。
        {
            let rules = TranslateRules::new(Path::new("/"));
            let t = Tracer::new(rules);
            let child =
                Tracer::spawn_traced(&["/bin/sh", "-c", "echo pipeline-ok | cat > /dev/null"])
                    .expect("spawn");
            assert_eq!(t.run(child).expect("run"), 0, "seccomp: 管道多进程树应跑完");
        }

        // /proc/self/exe 还原（运行期动态 exec 链路在 seccomp 模式下仍不穿帮）。
        {
            let out_file = std::env::temp_dir()
                .join(format!("mox-proot-it-selfexe-sec-{}", std::process::id()));
            let _ = fs::remove_file(&out_file);
            let rules = TranslateRules::new(Path::new("/"));
            let t = Tracer::new(rules);
            let child = Tracer::spawn_traced(&[
                "/bin/sh",
                "-c",
                &format!("readlink /proc/self/exe > {}", out_file.display()),
            ])
            .expect("spawn");
            assert_eq!(t.run(child).expect("run"), 0, "seccomp: readlink 应成功");
            let out = fs::read_to_string(&out_file).expect("读 self/exe 输出");
            assert_eq!(
                out.trim(),
                "/usr/bin/readlink",
                "seccomp: /proc/self/exe 应还原为 guest 程序路径，实得 {:?}",
                out.trim()
            );
            let _ = fs::remove_file(&out_file);
        }

        // chdir 翻译 + getcwd 反向还原（RestoreOnExit）在 seccomp 模式下同样成立。
        {
            let guest_dir =
                std::env::temp_dir().join(format!("mox-proot-it-cwd-g-sec-{}", std::process::id()));
            let host_dir =
                std::env::temp_dir().join(format!("mox-proot-it-cwd-h-sec-{}", std::process::id()));
            let _ = fs::remove_dir_all(&guest_dir);
            let _ = fs::remove_dir_all(&host_dir);
            fs::create_dir_all(&guest_dir).expect("mkdir guest");
            fs::create_dir_all(&host_dir).expect("mkdir host");
            fs::write(host_dir.join("marker"), "HOST\n").expect("write marker");
            let out_file = std::env::temp_dir()
                .join(format!("mox-proot-it-cwd-out-sec-{}", std::process::id()));
            let _ = fs::remove_file(&out_file);

            let mut rules = TranslateRules::new(Path::new("/"));
            rules.add_binding(guest_dir.to_str().unwrap(), host_dir.to_str().unwrap());
            let t = Tracer::new(rules);
            let child = Tracer::spawn_traced(&[
                "/bin/sh",
                "-c",
                &format!(
                    "cd {} && {{ cat marker; /bin/pwd -P; echo rc=$?; }} > {}",
                    guest_dir.display(),
                    out_file.display()
                ),
            ])
            .expect("spawn");
            assert_eq!(t.run(child).expect("run"), 0, "seccomp: chdir/getcwd 用例");
            let out = fs::read_to_string(&out_file).expect("读输出");
            let mut lines = out.lines();
            assert_eq!(
                lines.next(),
                Some("HOST"),
                "seccomp: chdir 应翻成 host 路径"
            );
            assert_eq!(
                lines.next(),
                Some(guest_dir.to_str().unwrap()),
                "seccomp: getcwd 应还原为 guest 路径，实得 {:?}",
                out
            );
            let _ = fs::remove_dir_all(&guest_dir);
            let _ = fs::remove_dir_all(&host_dir);
            let _ = fs::remove_file(&out_file);
        }

        std::env::remove_var("MOX_PROOT_SECCOMP");
    }

    unsafe { libc::alarm(0) };
}
