/* Trusted, deliberately non-agent bootstrap fixture. Linux static build only.
 * This process never executes a guest-supplied command or launches an agent.
 * It proves that the pinned guest init booted and answers on a privileged vsock
 * port. Confinement/agent admission is a separate, still-closed host barrier.
 */
#define _GNU_SOURCE
#include <ctype.h>
#include <errno.h>
#include <linux/vm_sockets.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <sys/utsname.h>
#include <unistd.h>

static void idle(void) {
    for (;;) pause();
}

static void fail(const char *operation) {
    perror(operation);
    idle();
}

int main(void) {
    if (getpid() != 1 || getuid() != 0) return 1;
    if (mount("proc", "/proc", "proc", MS_NOSUID | MS_NOEXEC | MS_NODEV, NULL)) fail("mount proc");
    if (mount("sysfs", "/sys", "sysfs", MS_NOSUID | MS_NOEXEC | MS_NODEV, NULL)) fail("mount sysfs");
    if (mount("devtmpfs", "/dev", "devtmpfs", MS_NOSUID, NULL)) {
        /* CONFIG_DEVTMPFS_MOUNT kernels mount /dev before starting PID 1. */
        if (errno != EBUSY || mount(NULL, "/dev", NULL, MS_REMOUNT | MS_NOSUID, NULL))
            fail("mount devtmpfs");
    }
    struct utsname kernel;
    if (uname(&kernel)) idle();
    /* Never interpolate unbounded/escaped hostnames into the JSON reply. */
    for (const char *p = kernel.release; *p; p++) {
        if (!isalnum((unsigned char)*p) && *p != '.' && *p != '-' && *p != '_') idle();
    }
    int listener = socket(AF_VSOCK, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (listener < 0) fail("socket vsock");
    struct sockaddr_vm addr = { .svm_family = AF_VSOCK, .svm_port = 1023,
                               .svm_cid = VMADDR_CID_ANY };
    if (bind(listener, (struct sockaddr *)&addr, sizeof(addr)) || listen(listener, 4)) fail("listen vsock");
    signal(SIGPIPE, SIG_IGN);
    for (;;) {
        int client = accept4(listener, NULL, NULL, SOCK_CLOEXEC);
        if (client < 0) { if (errno == EINTR) continue; idle(); }
        struct timeval timeout = { .tv_sec = 3, .tv_usec = 0 };
        if (setsockopt(client, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof(timeout)) ||
            setsockopt(client, SOL_SOCKET, SO_SNDTIMEO, &timeout, sizeof(timeout))) {
            close(client); continue;
        }
        char nonce[66] = {0};
        size_t used = 0;
        while (used < 65) {
            ssize_t n = read(client, nonce + used, 65 - used);
            if (n <= 0) break;
            used += (size_t)n;
        }
        int valid = used == 65 && nonce[64] == '\n';
        nonce[64] = 0;
        for (int i = 0; valid && i < 64; i++)
            valid = (nonce[i] >= '0' && nonce[i] <= '9') || (nonce[i] >= 'a' && nonce[i] <= 'f');
        if (valid) {
            char response[512];
            int length = snprintf(response, sizeof(response),
                "{\"kind\":\"bootstrap-only\",\"nonce\":\"%s\",\"pid\":%ld,\"uid\":%ld,"
                "\"kernel\":\"%s\",\"agents_started\":0}\n",
                nonce, (long)getpid(), (long)getuid(), kernel.release);
            if (length > 0 && (size_t)length < sizeof(response)) {
                size_t sent = 0;
                while (sent < (size_t)length) {
                    ssize_t n = write(client, response + sent, (size_t)length - sent);
                    if (n <= 0) break;
                    sent += (size_t)n;
                }
            }
        }
        close(client);
    }
}
