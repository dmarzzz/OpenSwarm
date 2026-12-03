/* Root-owned bounded pipe transport. World bytes are UNTRUSTED data, never
 * runtime facts. The workload uses the existing exclusive cgroup and deadline.
 * No guest-selected host paths, executable, environment, sockets, or archive.
 */
#include <dirent.h>
#define WORLD_BUNDLE_LIMIT 524288U
#define WORLD_REPLY_LIMIT 1048576U
static int world_upload = -1, world_in = -1, world_out = -1, world_started, world_bad;
static size_t world_uploaded, world_reply_size;
static unsigned char *world_reply;

static void world_close_fd(int *fd) { if (*fd >= 0) close(*fd); *fd = -1; }
static int world_number(const char *text, unsigned long maximum, unsigned long *value) {
    if (!text || !*text || strlen(text) > 10) return -1;
    for (const char *p = text; *p; p++) if (*p < '0' || *p > '9') return -1;
    errno = 0; char *end; *value = strtoul(text, &end, 10);
    return errno || *end || *value > maximum ? -1 : 0;
}
static int world_no_nic(void) {
    DIR *directory = opendir("/sys/class/net");
    if (!directory) return 0;
    int ok = 1; struct dirent *entry;
    while ((entry = readdir(directory)))
        if (strcmp(entry->d_name, ".") && strcmp(entry->d_name, "..") && strcmp(entry->d_name, "lo")) ok = 0;
    closedir(directory); return ok;
}
static int world_io(int fd, void *buffer, size_t size, int writing, double deadline) {
    unsigned char *bytes = buffer; size_t offset = 0;
    while (offset < size && !deadline_hit) {
        double left = deadline - now();
        if (left <= 0) return -1;
        struct pollfd pending = { .fd = fd, .events = writing ? POLLOUT : POLLIN };
        int ready = poll(&pending, 1, (int)(left * 1000) + 1);
        if (ready < 0 && errno == EINTR) continue;
        if (ready <= 0 || (pending.revents & (POLLERR | POLLNVAL))) return -1;
        ssize_t n = writing ? write(fd, bytes + offset, size - offset) : read(fd, bytes + offset, size - offset);
        if (n < 0 && (errno == EAGAIN || errno == EINTR)) continue;
        if (n <= 0) return -1;
        offset += (size_t)n;
    }
    return offset == size ? 0 : -1;
}
static void world_fail(void) {
    world_bad = 1; world_reply_size = 0;
    world_close_fd(&world_in); world_close_fd(&world_out);
    if (world_started && !cohort_clean) { unsigned int reaped = 0; (void)finish_workload(&reaped); }
}
static int world_launch(int listener, int client, const char *id, unsigned int seconds) {
    if (world_started || world_bad || world_upload < 0 || !world_uploaded || !cohort_clean ||
        !runtime_verified || network_port || !world_no_nic()) return -1;
    if (fsync(world_upload) || fchmod(world_upload, 0444)) return -1;
    world_close_fd(&world_upload);
    int source = open(LOG_ROOT "/world.bundle", O_RDONLY | O_CLOEXEC | O_NOFOLLOW);
    int input[2] = {-1, -1}, response[2] = {-1, -1};
    if (source < 0 || pipe2(input, O_CLOEXEC) || pipe2(response, O_CLOEXEC)) goto failure;
    /* Reserve high descriptors before dup2(3,4), avoiding collisions with pipes. */
    world_child_input = fcntl(input[0], F_DUPFD_CLOEXEC, 64);
    world_child_reply = fcntl(response[1], F_DUPFD_CLOEXEC, 64);
    world_child_bundle = fcntl(source, F_DUPFD_CLOEXEC, 64);
    if (world_child_input < 0 || world_child_reply < 0 || world_child_bundle < 0) goto failure;
    world_in = input[1]; input[1] = -1; world_out = response[0]; response[0] = -1;
    if (fcntl(world_in, F_SETFL, O_NONBLOCK) || fcntl(world_out, F_SETFL, O_NONBLOCK)) goto failure;
    char *argv[] = {"/usr/bin/python3", "-I", "/opt/openswarm/world_worker.py", NULL};
    char *env[] = {"PATH=/usr/local/bin:/usr/bin:/bin", "HOME=/work", "LANG=C.UTF-8", "TMPDIR=/work/tmp", NULL};
    world_starting = 1;
    int result = start_workload(listener, client, id, seconds, 262144, argv, env);
    world_starting = 0;
    world_started = 1; /* Failed/lost admission still requires the same teardown. */
    world_close_fd(&world_child_input); world_close_fd(&world_child_reply); world_close_fd(&world_child_bundle);
    close(source); world_close_fd(&input[0]); world_close_fd(&input[1]);
    world_close_fd(&response[0]); world_close_fd(&response[1]);
    if (result) { world_fail(); return -1; }
    return 0;
failure:
    if (source >= 0) close(source);
    world_close_fd(&input[0]); world_close_fd(&input[1]); world_close_fd(&response[0]); world_close_fd(&response[1]);
    world_close_fd(&world_child_input); world_close_fd(&world_child_reply); world_close_fd(&world_child_bundle);
    world_fail(); return -1;
}
static int world_dispatch(int listener, int client, const char *nonce, const char *op, char **tokens, size_t count) {
    if (!strcmp(op, "WORLDPUT") && count == 6 && !world_started && !world_bad && cohort_clean && runtime_verified) {
        unsigned long offset; char *data = NULL;
        if (world_number(tokens[4], WORLD_BUNDLE_LIMIT, &offset) || offset != world_uploaded ||
            !(data = unhex(tokens[5], 8192))) return 0;
        size_t size = strlen(data);
        if (world_uploaded + size > WORLD_BUNDLE_LIMIT) { free(data); return 0; }
        if (world_upload < 0 && offset == 0)
            world_upload = open(LOG_ROOT "/world.bundle", O_RDWR | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC, 0600);
        int ok = world_upload >= 0 && !exact_write(world_upload, data, size);
        free(data);
        if (!ok) { world_fail(); return 0; }
        world_uploaded += size;
        char fields[128]; snprintf(fields, sizeof(fields), "\"ok\":true,\"bytes\":%zu", world_uploaded);
        send_reply(client, nonce, "world-ingress", fields); return 1;
    }
    if (!strcmp(op, "WORLDSTART") && count == 6) {
        unsigned long seconds;
        if (world_number(tokens[5], 900, &seconds) || !seconds || !valid_id(tokens[4]) ||
            world_launch(listener, client, tokens[4], (unsigned int)seconds)) return 0;
        send_reply(client, nonce, "world-started", "\"ok\":true,\"uid\":1000,\"no_nic\":true,\"bundle_readonly\":true,\"proc_status_verified\":true");
        return 1;
    }
    if (!strcmp(op, "WORLDSTEP") && count == 6 && world_started && !world_bad && !cohort_clean &&
        !strcmp(tokens[4], episode_id)) {
        char *data = unhex(tokens[5], 32768);
        if (!data) return 0;
        double deadline = now() + 5; size_t size = strlen(data); unsigned char header[4];
        int ok = !world_io(world_in, data, size, 1, deadline) && !world_io(world_in, "\n", 1, 1, deadline) &&
                 !world_io(world_out, header, 4, 0, deadline);
        free(data);
        unsigned int bytes = ok ? ((unsigned int)header[0] << 24) | ((unsigned int)header[1] << 16) |
                                 ((unsigned int)header[2] << 8) | (unsigned int)header[3] : 0;
        if (!world_reply) world_reply = malloc(WORLD_REPLY_LIMIT);
        if (!ok || !bytes || bytes > WORLD_REPLY_LIMIT || !world_reply ||
            world_io(world_out, world_reply, bytes, 0, deadline)) { world_fail(); return 0; }
        world_reply_size = bytes;
        char fields[128]; snprintf(fields, sizeof(fields), "\"ok\":true,\"untrusted_bytes\":%u", bytes);
        send_reply(client, nonce, "world-response", fields); return 1;
    }
    if (!strcmp(op, "WORLDREAD") && count == 7 && world_started && !world_bad && !strcmp(tokens[4], episode_id)) {
        unsigned long offset, size;
        if (world_number(tokens[5], WORLD_REPLY_LIMIT, &offset) || world_number(tokens[6], 4096, &size) ||
            offset > world_reply_size || size > world_reply_size - offset) return 0;
        char hex[8193], fields[8500];
        for (unsigned long i = 0; i < size; i++) snprintf(hex + i * 2, 3, "%02x", world_reply[offset + i]);
        hex[size * 2] = 0;
        snprintf(fields, sizeof(fields), "\"ok\":true,\"offset\":%lu,\"data_hex\":\"%s\"", offset, hex);
        send_reply(client, nonce, "untrusted-world-chunk", fields); return 1;
    }
    return 0;
}
