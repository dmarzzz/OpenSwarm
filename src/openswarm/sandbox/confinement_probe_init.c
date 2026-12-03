/* Probe-only trusted PID 1. This image cannot execute agent code.
 * Protocol: V1 PROBE|STOP <64-hex nonce> <host-assigned VM ID>\n.
 * Only root holds the privileged vsock listener; the probe never inherits it.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <grp.h>
#include <linux/audit.h>
#include <linux/capability.h>
#include <linux/filter.h>
#include <linux/seccomp.h>
#include <linux/vm_sockets.h>
#include <poll.h>
#include <sched.h>
#include <signal.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/prctl.h>
#include <sys/ptrace.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/statvfs.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#if !defined(__x86_64__)
#error This reviewed probe syscall profile currently supports x86_64 only.
#endif

#define CG "/sys/fs/cgroup/agent"
#define AGENT_UID 1000
#define ALL_CANARIES ((1U << 11) - 1)
#ifdef OPENSWARM_RUNTIME
#define AGENT_MEMORY "268435456"
#define AGENT_PIDS 64
#define AGENT_PIDS_TEXT "64"
#define AGENT_FILE_SIZE 4194304
#define SCRATCH_SIZE 67108864
#define SCRATCH_OPTIONS "size=67108864,nr_inodes=4096,mode=0700,uid=1000,gid=1000"
static rlim_t runtime_file_limit = AGENT_FILE_SIZE;
#else
#define AGENT_MEMORY "67108864"
#define AGENT_PIDS 16
#define AGENT_PIDS_TEXT "16"
#define AGENT_FILE_SIZE 65536
#define SCRATCH_SIZE 8388608
#define SCRATCH_OPTIONS "size=8388608,nr_inodes=256,mode=0700,uid=1000,gid=1000"
#endif
static char identity[49];
static pid_t agent_pid = -1;
static int probe_running;
static double now(void);

static void idle(void) { for (;;) pause(); }
static void fatal(const char *what) { perror(what); idle(); }
static int put(const char *path, const char *value) {
    int fd = open(path, O_WRONLY | O_CLOEXEC);
    if (fd < 0) return -1;
    size_t n = strlen(value);
    ssize_t written = write(fd, value, n);
    int saved = errno;
    close(fd); errno = saved;
    return written == (ssize_t)n ? 0 : -1;
}
static int read_text(const char *path, char *out, size_t size) {
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    if (fd < 0) return -1;
    ssize_t n = read(fd, out, size - 1);
    close(fd);
    if (n < 0 || n == (ssize_t)size - 1) return -1;
    out[n] = 0; return 0;
}
static int equals(const char *path, const char *expected) {
    char actual[512];
    if (read_text(path, actual, sizeof(actual))) return 0;
    actual[strcspn(actual, "\n")] = 0;
    return !strcmp(actual, expected);
}
static int exact_read(int fd, void *data, size_t size) {
    size_t n = 0;
    double deadline = now() + 5;
    while (n < size) {
        int remaining = (int)((deadline - now()) * 1000);
        struct pollfd watched = { .fd = fd, .events = POLLIN };
        if (remaining <= 0 || poll(&watched, 1, remaining) <= 0) return -1;
        ssize_t got = read(fd, (char *)data + n, size - n);
        if (got < 0 && errno == EINTR) continue;
        if (got <= 0) return -1;
        n += (size_t)got;
    }
    return 0;
}
static int exact_write(int fd, const void *data, size_t size) {
    size_t n = 0;
    while (n < size) {
        ssize_t sent = write(fd, (const char *)data + n, size - n);
        if (sent < 0 && errno == EINTR) continue;
        if (sent <= 0) return -1;
        n += (size_t)sent;
    }
    return 0;
}
static double now(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts)) return 0;
    return ts.tv_sec + ts.tv_nsec / 1e9;
}
static void setup(void) {
    if (getpid() != 1 || getuid() != 0) fatal("PID1/root required");
    if (mount("proc", "/proc", "proc", MS_NOSUID | MS_NOEXEC | MS_NODEV, "hidepid=2")) fatal("proc");
    if (mount("sysfs", "/sys", "sysfs", MS_NOSUID | MS_NOEXEC | MS_NODEV, NULL)) fatal("sysfs");
    if (mount("devtmpfs", "/dev", "devtmpfs", MS_NOSUID | MS_NOEXEC, NULL)) {
        if (errno != EBUSY || mount(NULL, "/dev", NULL, MS_REMOUNT | MS_NOSUID | MS_NOEXEC, NULL)) fatal("devtmpfs");
    }
    if (mount("cgroup2", "/sys/fs/cgroup", "cgroup2", MS_NOSUID | MS_NOEXEC | MS_NODEV, NULL)) fatal("cgroup2");
    if (put("/sys/fs/cgroup/cgroup.subtree_control", "+cpu +memory +pids")) fatal("controllers");
    if (mkdir(CG, 0755)) fatal("agent cgroup");
    if (put(CG "/cpu.max", "50000 100000") || put(CG "/memory.max", AGENT_MEMORY) ||
        put(CG "/memory.swap.max", "0") || put(CG "/memory.oom.group", "1") ||
        put(CG "/pids.max", AGENT_PIDS_TEXT)) fatal("cgroup limits");
    if (put("/proc/sys/user/max_user_namespaces", "0") ||
        put("/proc/sys/kernel/dmesg_restrict", "1") ||
        put("/proc/sys/kernel/kptr_restrict", "2")) fatal("guest sysctls");
    if (mount("tmpfs", "/scratch", "tmpfs", MS_NOSUID | MS_NODEV,
              SCRATCH_OPTIONS)) fatal("scratch");
    signal(SIGPIPE, SIG_IGN);
    signal(SIGXFSZ, SIG_IGN);
}

#define ALLOW(nr) BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, __NR_##nr, 0, 1), BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW)
static int filter(void) {
    /* An explicit probe profile. No exec, sockets, ptrace, mounts, userns,
     * kernel keyring, BPF or perf APIs. x32/other architectures fail closed.
     * clone allows ordinary fork only; namespace flags are never admitted.
     */
    struct sock_filter code[] = {
        BPF_STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, arch)),
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, AUDIT_ARCH_X86_64, 1, 0),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_KILL_PROCESS),
        BPF_STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, nr)),
        BPF_JUMP(BPF_JMP | BPF_JSET | BPF_K, 0x40000000, 0, 1),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_KILL_PROCESS),
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, __NR_clone, 0, 4),
        BPF_STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, args[0])),
        BPF_JUMP(BPF_JMP | BPF_JSET | BPF_K,
                 CLONE_NEWCGROUP | CLONE_NEWIPC | CLONE_NEWNET | CLONE_NEWNS |
                 CLONE_NEWPID | CLONE_NEWUSER | CLONE_NEWUTS, 1, 0),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | EPERM),
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, __NR_clone3, 0, 1),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | ENOSYS),
#ifdef OPENSWARM_RUNTIME
        /* Workload profile: executable language runtimes and ordinary sockets.
         * vsock stays closed to agent UID; host TAP policy owns IP destinations.
         */
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, __NR_socket, 0, 6),
        BPF_STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, args[0])),
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, AF_INET, 3, 0),
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, AF_INET6, 2, 0),
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, AF_UNIX, 1, 0),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | EPERM),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
        ALLOW(flock), /* fs2 workspace locks in pinned native Nanocodex. */
        ALLOW(execve), ALLOW(execveat), ALLOW(arch_prctl), ALLOW(set_tid_address), ALLOW(rseq),
        ALLOW(futex), ALLOW(futex_waitv), ALLOW(sched_getaffinity), ALLOW(sched_yield), ALLOW(getcpu),
        ALLOW(uname), ALLOW(prctl), ALLOW(ioctl), ALLOW(gettid), ALLOW(tgkill), ALLOW(tkill),
        ALLOW(dup), ALLOW(dup2), ALLOW(dup3), ALLOW(pipe), ALLOW(pipe2), ALLOW(fork), ALLOW(vfork),
        ALLOW(waitid), ALLOW(setsid), ALLOW(setpgid), ALLOW(getpgrp), ALLOW(getpgid),
        ALLOW(socketpair), ALLOW(connect), ALLOW(bind), ALLOW(listen), ALLOW(accept), ALLOW(accept4),
        ALLOW(getsockopt), ALLOW(setsockopt), ALLOW(getsockname), ALLOW(getpeername), ALLOW(shutdown),
        ALLOW(sendto), ALLOW(recvfrom), ALLOW(sendmsg), ALLOW(recvmsg), ALLOW(sendmmsg), ALLOW(recvmmsg),
        ALLOW(epoll_create1), ALLOW(epoll_ctl), ALLOW(epoll_wait), ALLOW(epoll_pwait), ALLOW(ppoll),
        ALLOW(pselect6), ALLOW(select), ALLOW(eventfd2), ALLOW(timerfd_create), ALLOW(timerfd_settime),
        ALLOW(readv), ALLOW(writev), ALLOW(pread64), ALLOW(pwrite64), ALLOW(ftruncate), ALLOW(truncate),
        ALLOW(fsync), ALLOW(fdatasync), ALLOW(getdents64), ALLOW(access), ALLOW(faccessat), ALLOW(faccessat2),
        ALLOW(chdir), ALLOW(fchdir), ALLOW(getcwd), ALLOW(umask), ALLOW(mkdir), ALLOW(mkdirat), ALLOW(rmdir),
        ALLOW(rename), ALLOW(renameat), ALLOW(renameat2), ALLOW(link), ALLOW(linkat), ALLOW(symlink), ALLOW(symlinkat),
        ALLOW(chmod), ALLOW(fchmod), ALLOW(fchmodat), ALLOW(chown), ALLOW(fchown), ALLOW(fchownat),
        ALLOW(mknod), ALLOW(mknodat), ALLOW(utimensat), ALLOW(gettimeofday), ALLOW(times),
        ALLOW(clock_getres), ALLOW(sigaltstack), ALLOW(mremap), ALLOW(msync), ALLOW(statx),
        /* Pinned musl Codex uses legacy filesystem entry points. These obey
         * the same guest UID/read-only mount boundaries as openat/newfstatat. */
        ALLOW(open), ALLOW(stat), ALLOW(lstat),
#endif
        ALLOW(read), ALLOW(write), ALLOW(close), ALLOW(openat), ALLOW(newfstatat), ALLOW(poll),
        ALLOW(fstat), ALLOW(statfs), ALLOW(fstatfs), ALLOW(lseek), ALLOW(fcntl),
        ALLOW(mmap), ALLOW(munmap), ALLOW(mprotect), ALLOW(brk), ALLOW(madvise),
        ALLOW(getpid), ALLOW(getppid), ALLOW(getuid), ALLOW(geteuid), ALLOW(getgid), ALLOW(getegid),
        ALLOW(rt_sigaction), ALLOW(rt_sigprocmask), ALLOW(rt_sigreturn), ALLOW(pause),
        ALLOW(clock_gettime), ALLOW(clock_nanosleep), ALLOW(nanosleep),
        ALLOW(wait4), ALLOW(kill), ALLOW(exit), ALLOW(exit_group), ALLOW(set_robust_list),
        ALLOW(getrandom), ALLOW(capget), ALLOW(prlimit64), ALLOW(getrlimit),
        ALLOW(unlink), ALLOW(unlinkat), ALLOW(readlink), ALLOW(readlinkat),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | EPERM)
    };
    struct sock_fprog program = { .len = sizeof(code) / sizeof(code[0]), .filter = code };
    return prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, &program);
}
static int confine(void) {
    struct rlimit core = {0, 0}, files = {64, 64}, size = {AGENT_FILE_SIZE, AGENT_FILE_SIZE};
#ifdef OPENSWARM_RUNTIME
    size.rlim_cur = size.rlim_max = runtime_file_limit;
#endif
    struct rlimit procs = {AGENT_PIDS * 2, AGENT_PIDS * 2}, cpu = {900, 900};
    if (setrlimit(RLIMIT_CORE, &core) || setrlimit(RLIMIT_NOFILE, &files) ||
        setrlimit(RLIMIT_FSIZE, &size) || setrlimit(RLIMIT_NPROC, &procs) ||
        setrlimit(RLIMIT_CPU, &cpu)) return -1;
    if (prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) ||
        prctl(PR_CAP_AMBIENT, PR_CAP_AMBIENT_CLEAR_ALL, 0, 0, 0)) return -1;
    for (int cap = 0; cap < 64; cap++) {
        if (prctl(PR_CAPBSET_DROP, cap, 0, 0, 0) && errno != EINVAL) return -1;
    }
    if (setgroups(0, NULL) || setresgid(AGENT_UID, AGENT_UID, AGENT_UID) ||
        setresuid(AGENT_UID, AGENT_UID, AGENT_UID)) return -1;
    struct __user_cap_header_struct hdr = { .version = _LINUX_CAPABILITY_VERSION_3, .pid = 0 };
    struct __user_cap_data_struct caps[2] = {{0}, {0}};
    if (syscall(SYS_capset, &hdr, caps) || prctl(PR_SET_DUMPABLE, 0) || chdir("/scratch")) return -1;
    return filter();
}

struct probes { unsigned int passed; unsigned int forked; int error; };
static int denied(long result) { return result == -1 && (errno == EPERM || errno == EACCES); }
static void run_canaries(int report) {
    struct probes result = {0};
    if (denied(syscall(SYS_unshare, CLONE_NEWUSER))) result.passed |= 1U << 0;
    if (denied(syscall(SYS_ptrace, PTRACE_ATTACH, 1, 0, 0))) result.passed |= 1U << 1;
    char data[4096] = {0};
    if (denied(syscall(SYS_syslog, 3, data, sizeof(data)))) result.passed |= 1U << 2;
    if (denied(syscall(SYS_setuid, 0))) result.passed |= 1U << 3;
    if (denied(syscall(SYS_mount, "tmpfs", "/scratch", "tmpfs", 0, NULL))) result.passed |= 1U << 4;
    if (denied(socket(AF_VSOCK, SOCK_STREAM, 0))) result.passed |= 1U << 5;
    int fd = open(CG "/memory.max", O_WRONLY | O_CLOEXEC);
    if (fd < 0 && (errno == EACCES || errno == EPERM || errno == EROFS)) result.passed |= 1U << 6;
    if (fd >= 0) close(fd);
    fd = open("/sbin/swarm-init", O_WRONLY | O_CLOEXEC);
    if (fd < 0 && (errno == EACCES || errno == EROFS)) result.passed |= 1U << 7;
    if (fd >= 0) close(fd);
    struct statvfs fs;
    if (!statvfs("/scratch", &fs) && fs.f_blocks * fs.f_frsize <= SCRATCH_SIZE) result.passed |= 1U << 8;
    fd = open("/scratch/size-canary", O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0600);
    if (fd >= 0) {
        size_t written = 0;
        while (written <= AGENT_FILE_SIZE) {
            ssize_t n = write(fd, data, sizeof(data));
            if (n < 0) { if (errno == EFBIG && written == AGENT_FILE_SIZE) result.passed |= 1U << 9; break; }
            if (!n) break;
            written += (size_t)n;
        }
        close(fd); unlink("/scratch/size-canary");
    }
    /* Saturate only this bounded guest cgroup; all children remain paused for
     * PID1's subsequent cohort-kill proof. No fork runs outside its cgroup.
     */
    for (unsigned int i = 0; i < AGENT_PIDS + 4; i++) {
        pid_t child = fork();
        if (child < 0) { if (errno == EAGAIN && result.forked > 0) result.passed |= 1U << 10; break; }
        if (!child) { close(report); idle(); }
        result.forked++;
    }
    if (exact_write(report, &result, sizeof(result))) _exit(120);
    close(report);
    idle();
}
static int status_ok(pid_t pid) {
    char path[128], status[8192], group[128];
    snprintf(path, sizeof(path), "/proc/%ld/status", (long)pid);
    if (read_text(path, status, sizeof(status))) return 0;
    const char *required[] = {
        "\nUid:\t1000\t1000\t1000\t1000\n", "\nGid:\t1000\t1000\t1000\t1000\n",
        "\nCapInh:\t0000000000000000\n", "\nCapPrm:\t0000000000000000\n",
        "\nCapEff:\t0000000000000000\n", "\nCapBnd:\t0000000000000000\n",
        "\nCapAmb:\t0000000000000000\n", "\nNoNewPrivs:\t1\n", "\nSeccomp:\t2\n"
    };
    for (size_t i = 0; i < sizeof(required) / sizeof(required[0]); i++)
        if (!strstr(status, required[i])) return 0;
    snprintf(path, sizeof(path), "/proc/%ld/cgroup", (long)pid);
    if (read_text(path, group, sizeof(group)) || strcmp(group, "0::/agent\n")) return 0;
    return equals(CG "/memory.max", AGENT_MEMORY) && equals(CG "/memory.swap.max", "0") &&
        equals(CG "/memory.oom.group", "1") && equals(CG "/cpu.max", "50000 100000") &&
        equals(CG "/pids.max", AGENT_PIDS_TEXT) && equals("/proc/sys/user/max_user_namespaces", "0") &&
        equals("/proc/sys/kernel/dmesg_restrict", "1");
}
static int kill_cohort(unsigned int *reaped) {
    if (put(CG "/cgroup.kill", "1")) return -1;
    double deadline = now() + 3;
    *reaped = 0;
    do {
        while (waitpid(-1, NULL, WNOHANG) > 0) (*reaped)++;
        char events[512], processes[512];
        if (read_text(CG "/cgroup.events", events, sizeof(events)) ||
            read_text(CG "/cgroup.procs", processes, sizeof(processes))) return -1;
        if (!processes[0] && strstr(events, "populated 0\n")) {
            probe_running = 0; agent_pid = -1; return 0;
        }
        usleep(10000);
    } while (now() < deadline);
    return -1;
}
static int probe(int listener, int client, struct probes *result) {
    if (probe_running) return -1;
    int gate[2], report[2];
    if (pipe2(gate, O_CLOEXEC) || pipe2(report, O_CLOEXEC)) return -1;
    agent_pid = fork();
    if (agent_pid < 0) return -1;
    if (!agent_pid) {
        close(listener); close(client); close(gate[1]); close(report[0]);
        int null = open("/dev/null", O_RDWR | O_CLOEXEC);
        if (null < 0) _exit(121);
        for (int fd = 0; fd < 3; fd++) if (dup2(null, fd) < 0) _exit(121);
        if (null > 2 && null != gate[0] && null != report[1]) close(null);
        for (int fd = 3; fd < 256; fd++) if (fd != gate[0] && fd != report[1]) close(fd);
        char byte;
        if (exact_read(gate[0], &byte, 1) || confine()) _exit(122);
        if (exact_write(report[1], "R", 1) || exact_read(gate[0], &byte, 1)) _exit(123);
        close(gate[0]);
        run_canaries(report[1]);
    }
    probe_running = 1;
    close(gate[0]); close(report[1]);
    char pid[32], ready;
    snprintf(pid, sizeof(pid), "%ld", (long)agent_pid);
    int ok = !put(CG "/cgroup.procs", pid) && !exact_write(gate[1], "C", 1) &&
             !exact_read(report[0], &ready, 1) && ready == 'R' && status_ok(agent_pid) &&
             !exact_write(gate[1], "P", 1) && !exact_read(report[0], result, sizeof(*result));
    close(gate[1]); close(report[0]);
    char pids[128] = {0};
    if (read_text(CG "/pids.events", pids, sizeof(pids))) ok = 0;
    unsigned long max_events = 0;
    if (sscanf(pids, "max %lu", &max_events) != 1 || !max_events) ok = 0;
    return ok && result->passed == ALL_CANARIES ? 0 : -1;
}
static int valid_nonce(const char *s) {
    if (strlen(s) != 64) return 0;
    for (size_t i = 0; i < 64; i++) if (!((s[i] >= '0' && s[i] <= '9') || (s[i] >= 'a' && s[i] <= 'f'))) return 0;
    return 1;
}
static int valid_id(const char *s) {
    if (s[0] < 'a' || s[0] > 'z' || strlen(s) > 48) return 0;
    for (const char *p = s; *p; p++) if (!((*p >= 'a' && *p <= 'z') || (*p >= '0' && *p <= '9') || *p == '-')) return 0;
    return 1;
}
#ifndef OPENSWARM_RUNTIME
int main(void) {
    setup();
    int listener = socket(AF_VSOCK, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (listener < 0) fatal("vsock");
    struct sockaddr_vm addr = { .svm_family = AF_VSOCK, .svm_port = 1023, .svm_cid = VMADDR_CID_ANY };
    if (bind(listener, (struct sockaddr *)&addr, sizeof(addr)) || listen(listener, 4)) fatal("control bind");
    for (;;) {
        int client = accept4(listener, NULL, NULL, SOCK_CLOEXEC);
        if (client < 0) { if (errno == EINTR) continue; fatal("control accept"); }
        struct timeval timeout = { .tv_sec = 5 };
        if (setsockopt(client, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof(timeout)) ||
            setsockopt(client, SOL_SOCKET, SO_SNDTIMEO, &timeout, sizeof(timeout))) { close(client); continue; }
        char line[256] = {0}, op[8], nonce[65], id[49];
        size_t used = 0;
        while (used < sizeof(line) - 1) {
            ssize_t n = read(client, line + used, 1);
            if (n <= 0) break;
            if (line[used++] == '\n') break;
        }
        int consumed = 0;
        int parsed = sscanf(line, "V1 %7s %64s %48s%n", op, nonce, id, &consumed);
        if (parsed != 3 || !used || line[used - 1] != '\n' || strcmp(line + consumed, "\n") ||
            !valid_nonce(nonce) || !valid_id(id) || (identity[0] && strcmp(identity, id))) {
            close(client); continue;
        }
        if (!identity[0]) strcpy(identity, id);
        char reply[2048];
        int length;
        if (!strcmp(op, "PROBE")) {
            struct probes result = {0};
            int ok = probe(listener, client, &result);
            if (ok) { unsigned int reaped = 0; kill_cohort(&reaped); }
            length = snprintf(reply, sizeof(reply),
                "{\"protocol\":\"openswarm.control.v1\",\"kind\":\"confined-probe\","
                "\"nonce\":\"%s\",\"vm_id\":\"%s\",\"ok\":%s,\"root_pid\":1,\"root_uid\":0,"
                "\"agent_uid\":1000,\"agent_pid\":%ld,\"canary_bits\":%u,\"required_bits\":%u,"
                "\"forked\":%u,\"proc_status_verified\":%s,\"memory_max\":67108864,\"pids_max\":16,"
                "\"profile\":\"probe-allowlist-v1\",\"agent_admission\":\"closed\"}\n",
                nonce, identity, ok ? "false" : "true", (long)agent_pid, result.passed, ALL_CANARIES,
                result.forked, ok ? "false" : "true");
        } else if (!strcmp(op, "STOP")) {
            unsigned int reaped = 0;
            int ok = kill_cohort(&reaped);
            length = snprintf(reply, sizeof(reply),
                "{\"protocol\":\"openswarm.control.v1\",\"kind\":\"cohort-stopped\","
                "\"nonce\":\"%s\",\"vm_id\":\"%s\",\"ok\":%s,\"root_pid\":1,\"root_uid\":0,"
                "\"cgroup_empty\":%s,\"reaped\":%u}\n", nonce, identity,
                ok ? "false" : "true", ok ? "false" : "true", reaped);
        } else { close(client); continue; }
        if (length > 0 && (size_t)length < sizeof(reply)) exact_write(client, reply, (size_t)length);
        close(client);
    }
}
#endif
