/*
 * mox-proot 内核能力探针（单文件，make 即跑）。
 *
 * 目的：不假设内核支持什么——Landlock ABI、seccomp user notification、
 * SUD、user namespace、ptrace 逐条实测，人话 + JSON 双输出。决定 N/L 档
 * 是否成立，报告可作为 issue 附件。零外部依赖，只用 libc + syscall。
 *
 * 有副作用的探测（装 seccomp 过滤器、unshare、ptrace）都在 fork 出的
 * 子进程里做，主进程状态不受影响；子进程 _exit 时用退出码回报结果。
 */

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ptrace.h>
#include <sys/prctl.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

/* 本地常量：不依赖可能缺失的新内核头。 */
#ifndef SYS_landlock_create_ruleset
#define SYS_landlock_create_ruleset 444
#endif
#ifndef SYS_seccomp
#define SYS_seccomp 317
#endif
#ifndef SYS_unshare
#define SYS_unshare 272
#endif
#define LANDLOCK_CREATE_RULESET_VERSION (1U << 0)
#define SECCOMP_SET_MODE_FILTER 1
#define SECCOMP_FILTER_FLAG_NEW_LISTENER (1UL << 3)
#define PR_SET_SYSCALL_USER_DISPATCH 59
#define CLONE_NEWUSER 0x10000000

/* 探测结果：abi 用 -1 表示 ENOSYS/不可用，fd 用 -1 表示不可用。 */
typedef struct {
    int landlock_abi;   /* Landlock 最高 ABI；-1 = 不支持 */
    int seccomp_notify; /* NEW_LISTENER 能否装；1 = 能，0 = 否 */
    int sud;            /* PR_SET_SYSCALL_USER_DISPATCH；1 = 能 */
    int userns;         /* unshare(CLONE_NEWUSER)；1 = 能 */
    int ptrace;         /* PTRACE_TRACEME；1 = 能 */
    int ipv6;           /* socket(AF_INET6)；1 = 能 */
    int clat;           /* /proc/net/if_inet6 含 clat 或 NAT64 前缀 */
} ProbeResult;

/* 在子进程里跑 fn，父进程按退出码判定。fn 里 _exit(0/1)。 */
static int probe_child(void (*fn)(void)) {
    pid_t pid = fork();
    if (pid < 0) return 0;
    if (pid == 0) {
        fn();
        _exit(0);
    }
    int status = 0;
    waitpid(pid, &status, 0);
    if (!WIFEXITED(status)) return 0;
    return WEXITSTATUS(status) == 0 ? 1 : 0;
}

/* 子进程：Landlock ABI 通过 syscall 返回值拿到，不能只靠退出码，
   故单独在父进程直调（无副作用，仅查询版本）。 */
static int probe_landlock(void) {
    long r = syscall(SYS_landlock_create_ruleset, NULL, 0,
                     (unsigned int)LANDLOCK_CREATE_RULESET_VERSION);
    if (r < 0) return -1; /* ENOSYS 或 EINVAL 都按不支持处理 */
    return (int)r;
}

/* 子进程：尝试装 NEW_LISTENER 过滤器。空 BPF 程序即可（len=0 需有效指针，
   用一个最小动作指令）。成功拿到 listener fd 即算支持。 */
static void child_seccomp_notify(void) {
    /* struct sock_filter { u16 code; u8 jt; u8 jf; u32 k; }；BPF_RET|BPF_K = 0x06 */
    struct sock_filter {
        unsigned short code;
        unsigned char jt;
        unsigned char jf;
        unsigned int k;
    };
    struct sock_fprog {
        unsigned short len;
        struct sock_filter *filter;
    };
    struct sock_filter f = {0x06, 0, 0, 0x7fff0000}; /* RET ALLOW */
    struct sock_fprog p = {1, &f};
    prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0);
    long r = syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER,
                     (unsigned long)SECCOMP_FILTER_FLAG_NEW_LISTENER, &p);
    if (r < 0) _exit(1);
    close((int)r);
    _exit(0);
}

static void child_sud(void) {
    /* prctl(PR_SET_SYSCALL_USER_DISPATCH, 1, 0, 0, 0)：无有效 dispatch 区会
       返回 -1，但 ENOSYS/EINVAL 之外若能达到此处即视为调用存在。改动最小：
       用非法 op 探测 syscall 存在性——ENOSYS 表示内核不支持该 prctl 号。 */
    errno = 0;
    long r = prctl(PR_SET_SYSCALL_USER_DISPATCH, 0, 0, 0, 0);
    if (errno == ENOSYS) _exit(1);
    (void)r;
    _exit(0);
}

static void child_userns(void) {
    if (syscall(SYS_unshare, CLONE_NEWUSER) != 0) _exit(1);
    _exit(0);
}

static void child_ptrace(void) {
    if (ptrace(PTRACE_TRACEME, 0, NULL, NULL) != 0) _exit(1);
    _exit(0);
}

static int probe_ipv6(void) {
    int fd = socket(AF_INET6, SOCK_DGRAM, 0);
    if (fd < 0) return 0;
    close(fd);
    return 1;
}

static int probe_clat(void) {
    FILE *f = fopen("/proc/net/if_inet6", "r");
    if (!f) return 0;
    char line[256];
    int found = 0;
    while (fgets(line, sizeof(line), f)) {
        char iface[64] = {0};
        /* 接口名是每行最后一个空白分隔字段。 */
        char *save = NULL;
        char *tok = strtok_r(line, " \t\r\n", &save);
        char *last = tok;
        while ((tok = strtok_r(NULL, " \t\r\n", &save)) != NULL) last = tok;
        if (last) {
            snprintf(iface, sizeof(iface), "%s", last);
            if (strncmp(iface, "clat", 4) == 0) { found = 1; break; }
        }
        /* NAT64 熟知前缀 64:ff9b 的十六进制写法。 */
        if (strncmp(line, "0064ff9b", 8) == 0) { found = 1; break; }
    }
    fclose(f);
    return found;
}

int main(int argc, char **argv) {
    (void)argc;
    (void)argv;
    ProbeResult r;
    memset(&r, 0, sizeof(r));
    r.landlock_abi = probe_landlock();
    r.seccomp_notify = probe_child(child_seccomp_notify);
    r.sud = probe_child(child_sud);
    r.userns = probe_child(child_userns);
    r.ptrace = probe_child(child_ptrace);
    r.ipv6 = probe_ipv6();
    r.clat = probe_clat();

    /* machinereadable JSON 先输出，脚本按首行解析。 */
    printf("{\"landlock_abi\":%d,\"seccomp_notify\":%d,\"sud\":%d,"
           "\"userns\":%d,\"ptrace\":%d,\"ipv6\":%d,\"clat\":%d}\n",
           r.landlock_abi, r.seccomp_notify, r.sud, r.userns,
           r.ptrace, r.ipv6, r.clat);

    /* 人话报告到 stderr，与 JSON 分离，便于 `2>/dev/null` 取纯 JSON。 */
    fprintf(stderr, "\n== mox-proot 内核能力探针 ==\n");
    fprintf(stderr, "Landlock ABI : %s\n",
            r.landlock_abi < 0 ? "不支持 (ENOSYS)" : "支持 (abi >= 1)");
    if (r.landlock_abi > 0) fprintf(stderr, "               最高 ABI = %d\n", r.landlock_abi);
    fprintf(stderr, "seccomp notif: %s\n", r.seccomp_notify ? "可用" : "不可用");
    fprintf(stderr, "SUD          : %s\n", r.sud ? "可用 (x86)" : "不可用");
    fprintf(stderr, "user namespace: %s\n", r.userns ? "可用" : "不可用");
    fprintf(stderr, "ptrace       : %s\n", r.ptrace ? "可用" : "不可用");
    fprintf(stderr, "IPv6         : %s\n", r.ipv6 ? "可用" : "不可用");
    fprintf(stderr, "464XLAT/NAT64: %s\n", r.clat ? "检测到" : "未检测到");
    fprintf(stderr, "\n档位建议：L 层 %s；N 层 %s。\n",
            r.landlock_abi >= 1 ? "成立" : "内核未启用",
            r.seccomp_notify ? "成立" : "不可用");
    return 0;
}
