/* Exec-capable trusted guest PID1. The independent probe-only binary is built
 * from confinement_probe_init.c without OPENSWARM_RUNTIME. Shared controls are
 * exercised again here under the actual workload syscall profile.
 * V2 line frames contain fixed tokens and hex-encoded argv/environment bytes.
 * No caller-provided shell is evaluated by root. execve happens after confinement.
 */
#define OPENSWARM_RUNTIME
#include "confinement_probe_init.c"
#include "guest_network.h"
#include "guest_network_probe.h"

#define CONTROL_FRAME 131072
#define MAX_ARGS 64
#define LOG_ROOT "/run/control"
static char episode_id[49];
static pid_t episode_pid = -1;
static int episode_status, episode_done, runtime_verified, cohort_clean = 1;
static unsigned int output_cap;
static volatile sig_atomic_t deadline_hit;
static int group_kill_fd;
static timer_t episode_timer;
static char network_host[16];
static unsigned int network_port;
/* Set only by the dedicated world dispatcher; ordinary episodes keep /dev/null. */
static int world_starting, world_child_input = -1, world_child_reply = -1, world_child_bundle = -1;

static void expire(int signal_number) {
    (void)signal_number;
    int saved = errno;
    deadline_hit = 1;
    ssize_t written = write(group_kill_fd, "1", 1);
    (void)written;
    errno = saved;
}
static void disarm(void) {
    sigset_t blocked, previous;
    sigemptyset(&blocked); sigaddset(&blocked, SIGALRM);
    sigprocmask(SIG_BLOCK, &blocked, &previous);
    struct itimerspec timer = {0};
    timer_settime(episode_timer, 0, &timer, NULL);
    struct timespec zero = {0};
    while (sigtimedwait(&blocked, NULL, &zero) >= 0) {}
    sigprocmask(SIG_SETMASK, &previous, NULL);
}
static void runtime_setup(void) {
    setup();
    if (mount("/scratch", "/work", NULL, MS_BIND, NULL)) fatal("work bind");
    if (mkdir("/work/tmp", 0700) || chown("/work/tmp", AGENT_UID, AGENT_UID)) fatal("work tmp");
    if (mount("tmpfs", "/run", "tmpfs", MS_NOSUID | MS_NODEV | MS_NOEXEC,
              "size=16777216,nr_inodes=32,mode=0700")) fatal("root control scratch");
    if (mkdir(LOG_ROOT, 0700)) fatal("control logs");
    group_kill_fd = open(CG "/cgroup.kill", O_WRONLY | O_CLOEXEC);
    if (group_kill_fd < 0) fatal("cohort kill handle");
    struct sigaction handler = { .sa_handler = expire };
    sigemptyset(&handler.sa_mask);
    if (sigaction(SIGALRM, &handler, NULL)) fatal("deadline handler");
    struct sigevent event = { .sigev_notify = SIGEV_SIGNAL, .sigev_signo = SIGALRM };
    if (timer_create(CLOCK_MONOTONIC, &event, &episode_timer)) fatal("deadline timer");
}
static int network_probe(int listener, int client, struct swarm_network_probe_result *result) {
    if (!runtime_verified || !cohort_clean || !network_port) return -1;
    int gate[2], report[2];
    if (pipe2(gate, O_CLOEXEC) || pipe2(report, O_CLOEXEC)) return -1;
    pid_t child = fork();
    if (child < 0) return -1;
    if (!child) {
        close(listener); close(client); close(gate[1]); close(report[0]);
        for (int fd = 0; fd < 1024; fd++) if (fd != gate[0] && fd != report[1]) close(fd);
        char byte;
        if (exact_read(gate[0], &byte, 1) || confine()) _exit(122);
        if (exact_write(report[1], "R", 1) || exact_read(gate[0], &byte, 1)) _exit(123);
        close(gate[0]);
        struct swarm_network_probe_result observed;
        probe_guest_network(network_host, network_port, &observed);
        if (exact_write(report[1], &observed, sizeof(observed))) _exit(124);
        _exit(0);
    }
    close(gate[0]); close(report[1]); cohort_clean = 0;
    char pid[32], ready;
    snprintf(pid, sizeof(pid), "%ld", (long)child);
    int ok = !put(CG "/cgroup.procs", pid) && !exact_write(gate[1], "C", 1) &&
        !exact_read(report[0], &ready, 1) && ready == 'R' && status_ok(child) &&
        !exact_write(gate[1], "P", 1);
    if (ok) {
        struct pollfd pending = { .fd = report[0], .events = POLLIN };
        ok = poll(&pending, 1, 10000) > 0 && !exact_read(report[0], result, sizeof(*result));
    }
    close(gate[1]); close(report[0]);
    unsigned int reaped = 0;
    cohort_clean = !kill_cohort(&reaped);
    return ok && cohort_clean && result->passed == SWARM_NET_REQUIRED ? 0 : -1;
}
static char *unhex(const char *text, size_t maximum) {
    size_t n = strlen(text);
    if (!n || n % 2 || n > maximum * 2) return NULL;
    char *decoded = malloc(n / 2 + 1);
    if (!decoded) return NULL;
    for (size_t i = 0; i < n; i += 2) {
        unsigned int value = 0;
        for (int j = 0; j < 2; j++) {
            char c = text[i + j];
            int digit = c >= '0' && c <= '9' ? c - '0' : c >= 'a' && c <= 'f' ? c - 'a' + 10 : -1;
            if (digit < 0) { free(decoded); return NULL; }
            value = value * 16 + (unsigned int)digit;
        }
        if (!value) { free(decoded); return NULL; }
        decoded[i / 2] = (char)value;
    }
    decoded[n / 2] = 0;
    return decoded;
}
static int decode_list(char *encoded, char **out, size_t max_items, size_t max_item) {
    char *save = NULL;
    size_t count = 0;
    if (!strcmp(encoded, "-")) { out[0] = NULL; return 0; }
    for (char *item = strtok_r(encoded, ",", &save); item; item = strtok_r(NULL, ",", &save)) {
        if (count == max_items) return -1;
        out[count] = unhex(item, max_item);
        if (!out[count]) return -1;
        out[++count] = NULL;
    }
    return (int)count;
}
static void free_list(char **items) { for (size_t i = 0; items[i]; i++) free(items[i]); }
static int environment_ok(char **env) {
    const char *allowed[] = {"PATH=/usr/local/bin:/usr/bin:/bin", "HOME=/work", "CODEX_HOME=/work/.codex",
                            "LANG=C.UTF-8", "TERM=dumb", "TMPDIR=/work/tmp"};
    for (size_t i = 0; env[i]; i++) {
        int matched = 0;
        for (size_t j = 0; j < sizeof(allowed) / sizeof(allowed[0]); j++) matched |= !strcmp(env[i], allowed[j]);
        if (!matched) return 0;
    }
    return 1;
}
static void update_outcome(void) {
    if (episode_pid > 0 && !episode_done) {
        pid_t got = waitpid(episode_pid, &episode_status, WNOHANG);
        if (got == episode_pid) episode_done = 1;
    }
}
static int log_saturated(void) {
    struct stat info;
    return output_cap && ((!stat(LOG_ROOT "/stdout", &info) && info.st_size >= output_cap / 2) ||
                          (!stat(LOG_ROOT "/stderr", &info) && info.st_size >= output_cap / 2));
}
static const char *state(void) {
    update_outcome();
    if (deadline_hit) return "deadline";
    if (log_saturated() || (episode_done && WIFSIGNALED(episode_status) && WTERMSIG(episode_status) == SIGXFSZ)) return "output-limit";
    if (!episode_done) return "running";
    return WIFEXITED(episode_status) ? "exited" : "signaled";
}
static int start_workload(int listener, int client, const char *id, unsigned int seconds,
                          unsigned int bytes, char **argv, char **env) {
    if (!runtime_verified || !cohort_clean || !valid_id(id) || seconds < 1 || seconds > 900 ||
        bytes < 1024 || bytes > 1048576 || !argv[0] || !environment_ok(env)) return -1;
    if (strcmp(argv[0], "/usr/local/bin/nanocodex") && strcmp(argv[0], "/usr/bin/python3") &&
        strcmp(argv[0], "/bin/sh")) return -1;
    int gate[2], ready[2];
    if (pipe2(gate, O_CLOEXEC) || pipe2(ready, O_CLOEXEC)) return -1;
    unlink(LOG_ROOT "/stdout"); unlink(LOG_ROOT "/stderr");
    int out = open(LOG_ROOT "/stdout", O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC | O_NOFOLLOW, 0600);
    int err = open(LOG_ROOT "/stderr", O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC | O_NOFOLLOW, 0600);
    if (out < 0 || err < 0) return -1;
    runtime_file_limit = bytes / 2;
    episode_pid = fork();
    if (episode_pid < 0) return -1;
    if (!episode_pid) {
        close(listener); close(client); close(gate[1]); close(ready[0]);
        int input = world_starting ? world_child_input : open("/dev/null", O_RDONLY | O_CLOEXEC);
        if (input < 0 || dup2(input, 0) < 0 || dup2(out, 1) < 0 || dup2(err, 2) < 0) _exit(124);
        if (world_starting && (dup2(world_child_reply, 3) < 0 || dup2(world_child_bundle, 4) < 0)) _exit(124);
        for (int fd = 3; fd < 1024; fd++) if (fd != gate[0] && fd != ready[1] &&
            !(world_starting && (fd == 3 || fd == 4))) close(fd);
        signal(SIGXFSZ, SIG_DFL);
        char byte;
        if (exact_read(gate[0], &byte, 1) || confine() || chdir("/work")) _exit(125);
        if (exact_write(ready[1], "R", 1) || exact_read(gate[0], &byte, 1)) _exit(126);
        close(gate[0]); close(ready[1]);
        execve(argv[0], argv, env);
        perror("execve"); _exit(127);
    }
    close(gate[0]); close(ready[1]); close(out); close(err);
    cohort_clean = 0; episode_done = 0; deadline_hit = 0; output_cap = bytes;
    strcpy(episode_id, id);
    char pid[32], byte;
    snprintf(pid, sizeof(pid), "%ld", (long)episode_pid);
    int ok = !put(CG "/cgroup.procs", pid) && !exact_write(gate[1], "C", 1) &&
             !exact_read(ready[0], &byte, 1) && byte == 'R' && status_ok(episode_pid);
    if (ok) {
        struct itimerspec timer = { .it_value = { .tv_sec = seconds } };
        ok = !timer_settime(episode_timer, 0, &timer, NULL) && !exact_write(gate[1], "E", 1);
    }
    close(gate[1]); close(ready[0]);
    if (!ok) { unsigned int reaped = 0; disarm(); kill_cohort(&reaped); return -1; }
    return 0;
}
static int finish_workload(unsigned int *reaped) {
    update_outcome();
    disarm();
    if (kill_cohort(reaped)) return -1;
    /* If the main process was still alive, cgroup.kill generated SIGKILL.
     * kill_cohort already reaped it, so record only that host-requested stop.
     */
    if (!episode_done) { episode_done = 1; episode_status = SIGKILL; }
    cohort_clean = 1;
    return 0;
}
static int safe_file(const char *path) {
    if (!path || !*path || strlen(path) > 256 || path[0] == '/') return -1;
    int directory = open("/work", O_RDONLY | O_DIRECTORY | O_CLOEXEC | O_NOFOLLOW);
    if (directory < 0) return -1;
    char copy[257]; strcpy(copy, path);
    char *save = NULL, *part = strtok_r(copy, "/", &save);
    while (part) {
        if (!strcmp(part, ".") || !strcmp(part, "..") || !*part) { close(directory); return -1; }
        char *next = strtok_r(NULL, "/", &save);
        int fd = openat(directory, part, O_RDONLY | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK | (next ? O_DIRECTORY : 0));
        close(directory);
        if (fd < 0) return -1;
        directory = fd; part = next;
    }
    struct stat info;
    if (fstat(directory, &info) || !S_ISREG(info.st_mode) || info.st_nlink != 1 ||
        info.st_size < 0 || info.st_size > 1048576) { close(directory); return -1; }
    return directory;
}
static int send_reply(int client, const char *nonce, const char *kind, const char *fields) {
    char *reply = malloc(20000);
    if (!reply) return -1;
    int length = snprintf(reply, 20000,
        "{\"protocol\":\"openswarm.control.v2\",\"nonce\":\"%s\",\"vm_id\":\"%s\","
        "\"root_pid\":1,\"root_uid\":0,\"kind\":\"%s\",%s}\n", nonce, identity, kind, fields);
    int result = length > 0 && length < 20000 ? exact_write(client, reply, (size_t)length) : -1;
    free(reply); return result;
}
static void send_state(int client, const char *nonce, const char *kind, int clean) {
    char fields[512];
    const char *current = state();
    snprintf(fields, sizeof(fields),
        "\"ok\":true,\"episode_id\":\"%s\",\"state\":\"%s\",\"exit_code\":%d,\"signal\":%d,"
        "\"cohort_empty\":%s,\"output_truncated\":%s", episode_id, current,
        episode_done && WIFEXITED(episode_status) ? WEXITSTATUS(episode_status) : -1,
        episode_done && WIFSIGNALED(episode_status) ? WTERMSIG(episode_status) : 0,
        clean ? "true" : "false", !strcmp(current, "output-limit") ? "true" : "false");
    send_reply(client, nonce, kind, fields);
}
#include "guest_snapshot.h"
#include "world_control.h"

int main(void) {
    runtime_setup();
    int listener = socket(AF_VSOCK, SOCK_STREAM | SOCK_CLOEXEC, 0);
    struct sockaddr_vm addr = { .svm_family = AF_VSOCK, .svm_port = 1023, .svm_cid = VMADDR_CID_ANY };
    if (listener < 0 || bind(listener, (struct sockaddr *)&addr, sizeof(addr)) || listen(listener, 4)) fatal("runtime control");
    for (;;) {
        int client = accept4(listener, NULL, NULL, SOCK_CLOEXEC);
        if (client < 0) { if (errno == EINTR) continue; fatal("runtime accept"); }
        struct timeval timeout = { .tv_sec = 5 };
        if (setsockopt(client, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof(timeout)) ||
            setsockopt(client, SOL_SOCKET, SO_SNDTIMEO, &timeout, sizeof(timeout))) { close(client); continue; }
        char *line = calloc(1, CONTROL_FRAME);
        if (!line) { close(client); continue; }
        size_t used = 0; double deadline = now() + 5;
        while (used < CONTROL_FRAME - 1 && now() < deadline) {
            ssize_t n = read(client, line + used, 1);
            if (n < 0 && errno == EINTR) continue;
            if (n <= 0 || line[used] == 0) break;
            if (line[used++] == '\n') break;
        }
        if (!used || line[used - 1] != '\n') { free(line); close(client); continue; }
        char *save = NULL, *tokens[12] = {0}; size_t count = 0;
        for (char *word = strtok_r(line, " \n", &save); word && count < 12; word = strtok_r(NULL, " \n", &save)) tokens[count++] = word;
        if (count < 4 || count == 12 || strcmp(tokens[0], "V2") || !valid_nonce(tokens[2]) || !valid_id(tokens[3]) ||
            (identity[0] && strcmp(identity, tokens[3]) && !(snapshot_armed && !strcmp(tokens[1], "REBIND")))) { free(line); close(client); continue; }
        if (!identity[0]) strcpy(identity, tokens[3]);
        char *op = tokens[1], *nonce = tokens[2];
        int handled = 0;
        if (snapshot_armed && strcmp(op, "REBIND") && strcmp(op, "STOP")) {
            send_reply(client, nonce, "template-sealed", "\"ok\":false");
            free(line); close(client); continue;
        }
        if (!strncmp(op, "WORLD", 5)) {
            handled = world_dispatch(listener, client, nonce, op, tokens, count);
        } else if (!strcmp(op, "READY") && count == 4 && cohort_clean) {
            send_reply(client, nonce, "runtime-ready", "\"ok\":true,\"cohort_empty\":true"); handled = 1;
        } else if (!strcmp(op, "TEMPLATE") && count == 4 && runtime_verified && cohort_clean && !episode_id[0] && !network_port && !snapshot_rebound && vmgenid_bound()) {
            snapshot_forks = vmfork_notifications();
            if (snapshot_forks >= 0) {
                snapshot_armed = 1; runtime_verified = 0;
                send_reply(client, nonce, "template-sealed", "\"ok\":true,\"cohort_empty\":true,\"no_workload_started\":true,\"vmgenid_bound\":true"); handled = 1;
            }
        } else if (!strcmp(op, "REBIND") && count == 8 && snapshot_armed && strcmp(identity, tokens[3])) {
            char sample[65], boot_id[37], *end1, *end2;
            unsigned long seconds = strtoul(tokens[6], &end1, 10), nanos = strtoul(tokens[7], &end2, 10);
            struct timespec clock = { .tv_sec = (time_t)seconds, .tv_nsec = (long)nanos }, observed;
            if (!*end1 && !*end2 && seconds >= 1000000000UL && seconds <= 4000000000UL && nanos < 1000000000UL &&
                !restore_reseed(tokens[4], sample, boot_id) && !restore_mac(tokens[5]) &&
                !clock_settime(CLOCK_REALTIME, &clock) && !clock_gettime(CLOCK_REALTIME, &observed) &&
                observed.tv_sec >= clock.tv_sec && observed.tv_sec <= clock.tv_sec + 1) {
                strcpy(identity, tokens[3]); snapshot_armed = 0; snapshot_rebound = 1;
                char fields[512];
                snprintf(fields, sizeof(fields), "\"ok\":true,\"vmgenid_notification\":true,\"explicit_reseed\":true,\"cohort_empty\":true,\"random_sample\":\"%s\",\"boot_id\":\"%s\",\"realtime_seconds\":%ld", sample, boot_id, (long)observed.tv_sec);
                send_reply(client, nonce, "restore-rebound", fields); handled = 1;
            }
            explicit_bzero(tokens[4], strlen(tokens[4]));
        } else if (!strcmp(op, "PROBE") && count == 4 && cohort_clean) {
            struct probes result = {0}; runtime_file_limit = AGENT_FILE_SIZE;
            int ok = probe(listener, client, &result);
            unsigned int reaped = 0; int killed = kill_cohort(&reaped);
            runtime_verified = !ok && !killed;
            cohort_clean = !killed;
            char fields[512];
            snprintf(fields, sizeof(fields),
                "\"ok\":%s,\"profile\":\"runtime-allowlist-v1\",\"agent_uid\":1000,\"canary_bits\":%u,"
                "\"required_bits\":%u,\"forked\":%u,\"proc_status_verified\":%s,\"cohort_empty\":%s,"
                "\"memory_max\":268435456,\"pids_max\":64,\"reaped\":%u",
                runtime_verified ? "true" : "false", result.passed, ALL_CANARIES, result.forked,
                !ok ? "true" : "false", !killed ? "true" : "false", reaped);
            send_reply(client, nonce, "runtime-probe", fields); handled = 1;
        } else if (!strcmp(op, "NET") && count == 8 && cohort_clean) {
            char *end; unsigned long port = strtoul(tokens[7], &end, 10);
            if (!*end && port <= 65535 && !configure_guest_network(tokens[4], tokens[5], tokens[6], (unsigned int)port)) {
                strcpy(network_host, tokens[5]); network_port = (unsigned int)port;
                send_reply(client, nonce, "network-configured", "\"ok\":true,\"readback\":true"); handled = 1;
            }
        } else if (!strcmp(op, "NETPROBE") && count == 4) {
            struct swarm_network_probe_result result = {0};
            int ok = !network_probe(listener, client, &result);
            char fields[512];
            snprintf(fields, sizeof(fields), "\"ok\":%s,\"canary_bits\":%u,\"required_bits\":%u,"
                "\"agent_uid\":1000,\"proc_status_verified\":%s,\"cohort_empty\":%s,\"connect_errno\":[%d,%d,%d,%d,%d,%d],\"vsock_errno\":%d",
                ok ? "true" : "false", result.passed, SWARM_NET_REQUIRED, ok ? "true" : "false", cohort_clean ? "true" : "false",
                result.connect_errno[0], result.connect_errno[1], result.connect_errno[2], result.connect_errno[3], result.connect_errno[4], result.connect_errno[5], result.vsock_errno);
            send_reply(client, nonce, "network-probe", fields); handled = 1;
        } else if (!strcmp(op, "START") && count == 9) {
            char *argv[MAX_ARGS + 1] = {0}, *env[9] = {0};
            int argc = decode_list(tokens[7], argv, MAX_ARGS, 32768);
            int envc = decode_list(tokens[8], env, 8, 1024);
            char *end1, *end2;
            unsigned long seconds = strtoul(tokens[5], &end1, 10), bytes = strtoul(tokens[6], &end2, 10);
            if (argc > 0 && envc >= 0 && !*end1 && !*end2 && seconds <= 900 && bytes <= 1048576 &&
                !start_workload(listener, client, tokens[4], (unsigned int)seconds, (unsigned int)bytes, argv, env)) {
                send_state(client, nonce, "episode-started", 0); handled = 1;
            }
            free_list(argv); free_list(env);
        } else if (!strcmp(op, "POLL") && count == 5 && !strcmp(tokens[4], episode_id)) {
            send_state(client, nonce, "episode-state", cohort_clean); handled = 1;
        } else if ((!strcmp(op, "FINISH") && count == 5 && !strcmp(tokens[4], episode_id)) ||
                   (!strcmp(op, "STOP") && count == 4)) {
            unsigned int reaped = 0;
            if (!finish_workload(&reaped)) { send_state(client, nonce, "episode-finished", 1); handled = 1; }
        } else if (!strcmp(op, "READ") && count == 8 && cohort_clean && !strcmp(tokens[4], episode_id)) {
            char *end1, *end2;
            unsigned long offset = strtoul(tokens[6], &end1, 10), size = strtoul(tokens[7], &end2, 10);
            const char *path = !strcmp(tokens[5], "stdout") ? LOG_ROOT "/stdout" :
                               !strcmp(tokens[5], "stderr") ? LOG_ROOT "/stderr" : NULL;
            if (path && !*end1 && !*end2 && offset <= 1048576 && size <= 4096) {
                int fd = open(path, O_RDONLY | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK);
                char data[4096], hex[8193], fields[8500];
                ssize_t got = fd < 0 ? -1 : pread(fd, data, size, (off_t)offset);
                if (fd >= 0) close(fd);
                if (got >= 0) {
                    for (ssize_t i = 0; i < got; i++) snprintf(hex + i * 2, 3, "%02x", (unsigned char)data[i]);
                    hex[got * 2] = 0;
                    snprintf(fields, sizeof(fields), "\"ok\":true,\"episode_id\":\"%s\",\"offset\":%lu,\"data_hex\":\"%s\"", episode_id, offset, hex);
                    send_reply(client, nonce, "output-chunk", fields); handled = 1;
                }
            }
        } else if (!strcmp(op, "COLLECT") && count == 7 && cohort_clean) {
            char *path = unhex(tokens[4], 256), *end1, *end2;
            unsigned long offset = strtoul(tokens[5], &end1, 10), size = strtoul(tokens[6], &end2, 10);
            int fd = path && !*end1 && !*end2 && offset <= 1048576 && size <= 4096 ? safe_file(path) : -1;
            free(path);
            if (fd >= 0) {
                struct stat info; char data[4096], hex[8193], fields[8500];
                ssize_t got = fstat(fd, &info) ? -1 : pread(fd, data, size, (off_t)offset);
                close(fd);
                if (got >= 0) {
                    for (ssize_t i = 0; i < got; i++) snprintf(hex + i * 2, 3, "%02x", (unsigned char)data[i]);
                    hex[got * 2] = 0;
                    snprintf(fields, sizeof(fields), "\"ok\":true,\"regular_nofollow\":true,\"size\":%ld,\"offset\":%lu,\"data_hex\":\"%s\"", (long)info.st_size, offset, hex);
                    send_reply(client, nonce, "collection-file", fields); handled = 1;
                }
            }
        } else if (!strcmp(op, "WIPE") && count == 4 && cohort_clean) {
            if (!umount("/work") && !umount("/scratch") &&
                !mount("tmpfs", "/scratch", "tmpfs", MS_NOSUID | MS_NODEV, SCRATCH_OPTIONS) &&
                !mount("/scratch", "/work", NULL, MS_BIND, NULL) && !mkdir("/work/tmp", 0700) &&
                !chown("/work/tmp", AGENT_UID, AGENT_UID)) {
                send_reply(client, nonce, "scratch-wiped", "\"ok\":true,\"cohort_empty\":true,\"fresh_tmpfs\":true"); handled = 1;
            }
        }
        if (!handled) send_reply(client, nonce, "rejected", "\"ok\":false");
        free(line); close(client);
    }
}
