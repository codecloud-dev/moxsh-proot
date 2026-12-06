# ADR 0001: Path translation via ptrace, and why we did not replace it

- Status: Accepted
- Scope: the syscall interception core of the container engine
- Related: ADR 0002 (platform capability matrix), `docs/roadmap.md`

## Context

A rootless container engine has to present a guest filesystem view to an
unmodified Linux userland. The guest issues `openat("/etc/hosts", ...)`; the
engine must turn that into a path under the rootfs (or a bind mount) before the
kernel sees it, and turn results that contain paths back into guest form
(`getcwd`, `readlink`). Two families of mechanism can do this on Linux:

1. **ptrace syscall interception** — stop the tracee on every syscall entry and
   exit, read and rewrite its registers and memory. This is what classic
   userland container tools do.
2. **seccomp user notification** — install a filter with `SECCOMP_FILTER_FLAG_NEW_LISTENER`;
   the kernel notifies a supervisor only for filtered syscalls, and the
   supervisor answers on behalf of the tracee. A related Linux-specific
   facility, `PR_SET_SYSCALL_USER_DISPATCH` (SUD, Linux 5.11+), lets a process
   dispatch a range of syscalls to a user-space handler without a ptrace stop.

We evaluated both against the actual deployment target: Linux hosts and
Android/Termux on ARM64, without root.

## Decision

We keep ptrace as the correctness path, and add seccomp `RET_TRACE` as an
**optional accelerator** for the common case. We do not build the engine on
seccomp user notification or SUD.

The design has three layers:

- **Correctness layer (ptrace).** Every syscall whose semantics we change is
  stopped on entry (and, where results contain paths, on exit). Path arguments
  are translated, identity syscalls are faked, and result buffers are restored.
  This layer is the source of truth and still works on every kernel we support.
  It is selected when the accelerator is disabled (`MOX_PROOT_SECCOMP=0`).
- **Acceleration layer (seccomp `RET_TRACE`).** A small cBPF filter tags only
  the intercepted syscall numbers with `RET_TRACE` and allows everything else.
  Typical workloads issue far more allowed syscalls than intercepted ones, so
  the two ptrace stops per syscall collapse to one stop for the small set that
  matters. It is on by default and fails loud: if the filter cannot be
  installed, the child exits with a distinct code and the tracer reports an
  error rather than silently running with no translation. Set
  `MOX_PROOT_SECCOMP=0` to opt out.
- **Capability layer (probes, not assumptions).** Landlock ABI level, seccomp
  notification support, SUD availability, user namespaces and IPv6/CLAT are
  probed at runtime. The engine reports what is guaranteed versus what is not
  in a machine-readable security report, so a consumer can decide for itself.

## Why not seccomp user notification as the base

- **Android/ARM64 is the primary target, and the alternatives have a narrower
  reach there.** `PR_SET_SYSCALL_USER_DISPATCH` is documented as Linux/x86 only;
  it does not exist on ARM64 Android. A design whose core depends on SUD would
  leave our main platform without its central mechanism.
- **Notification still needs ptrace for several operations.** Upstream
  implementations of notification-based translation keep ptrace for a subset
  of syscalls (`execve`, `chdir`, `chroot`, unix-socket `bind`/`connect`,
  `inotify_add_watch`, `O_PATH` handling). The mechanism is therefore not a
  clean replacement; it is a different split of the same work.
- **The supervisor answer path has its own cost and edge cases.** Notification
  requires the supervisor to synthesize a result for every filtered syscall,
  including correct errno semantics and re-issuing the real syscall on the
  tracee's behalf. That is a larger correctness surface than rewriting a path
  in registers at a stop.

We built a seccomp-based accelerator because it is a strict improvement on the
common path, not because it replaces the correctness layer.

## Why not ARM64 SVC rewriting (yet)

Rewriting `svc #0` in a loaded ELF to jump to a local trampoline avoids ptrace
stops and is measurably faster on syscall-dense loops. We did not adopt it as
the primary mechanism because it depends on three conditions that do not hold
reliably on Android:

- the AArch64 `b` instruction has a ±128 MB range, so the trampoline needs a
  near-address `mmap`, which is not guaranteed;
- making the text page writable can be rejected by SELinux `execmod`;
- libraries loaded later via `dlopen` need `_dl_open` hooking to be covered.

The ELF parser already exists in the codebase, so this remains a viable
experiment track. It is not the correctness path until those conditions can be
verified on target devices.

## Consequences

**Positive**

- One correctness mechanism across Linux and Android; no platform-specific
  core to maintain.
- The accelerated path is optional and fails loud, so an isolation failure is
  never silent.
- Capability claims are probe-derived and published as data, not marketing.

**Negative / accepted cost**

- The ptrace path pays two stops per intercepted syscall when the accelerator
  is off. We accept this as the safe default.
- Some semantics need explicit work to be correct: inotify watch paths and
  event names (`path_semantics::WatchTable`), `mmap` of a translated fd —
  an `O_PATH` fd must be reopened before it can be mapped — and fake-root
  identity syscalls. These are tracked as separate items rather than
  assumed away.
- Nested containers are not supported: ptrace cannot nest a tracer inside a
  traced tree.

## Alternatives considered, not adopted

- **Namespace-based isolation (`unshare`/`setns`) as the base.** Requires
  privileges unavailable in Termux, and would change the threat model.
- **Hard-coding kernel support.** Landlock and SUD availability vary by GKI
  build; we probe instead of assuming, and mark unsupported capabilities as
  not guaranteed.
