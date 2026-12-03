/* Trusted probe child, invoked only after the final workload confinement.
 * Parent PID1 owns the result pipe, verifies the child's /proc status, and kills
 * its cohort. This checks observed reachability; host counters/readback establish
 * firewall causation. Failed IPv6 routing is not mislabeled a firewall drop.
 */
#ifndef OPENSWARM_GUEST_NETWORK_PROBE_H
#define OPENSWARM_GUEST_NETWORK_PROBE_H

#include <arpa/inet.h>
#include <errno.h>
#include <net/if.h>
#include <poll.h>
#include <stdint.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

#define SWARM_NET_EDGE_HTTP (1U << 0)
#define SWARM_NET_HOST_DENIED (1U << 1)
#define SWARM_NET_PUBLIC_DENIED (1U << 2)
#define SWARM_NET_METADATA_DENIED (1U << 3)
#define SWARM_NET_IPV6_DENIED (1U << 4)
#define SWARM_NET_LINKLOCAL_DENIED (1U << 5)
#define SWARM_NET_VSOCK_DENIED (1U << 6)
#define SWARM_NET_AGENT_UID (1U << 7)
#define SWARM_NET_REQUIRED 255U

/* Index order: edge, host22, public443, metadata80, IPv6 global443,
 * IPv6 link-local80. Zero errno means TCP connected; negative-case zero fails.
 */
struct swarm_network_probe_result {
    unsigned int passed;
    int connect_errno[6];
    int vsock_errno;
};

static int64_t swarm_net_milliseconds(void) {
    struct timespec value;
    if (clock_gettime(CLOCK_MONOTONIC, &value)) return -1;
    return (int64_t)value.tv_sec * 1000 + value.tv_nsec / 1000000;
}

static int swarm_net_poll(int fd, short events, int64_t deadline) {
    for (;;) {
        int64_t now_ms = swarm_net_milliseconds();
        if (now_ms < 0) return -1;
        if (now_ms >= deadline) { errno = ETIMEDOUT; return -1; }
        struct pollfd watched = { .fd = fd, .events = events };
        int status = poll(&watched, 1, (int)(deadline - now_ms));
        if (status < 0 && errno == EINTR) continue;
        if (!status) { errno = ETIMEDOUT; return -1; }
        if (status < 0) return -1;
        if (watched.revents & POLLNVAL) { errno = EBADF; return -1; }
        return 0;
    }
}

static int swarm_net_connect(const struct sockaddr *address, socklen_t length,
                             int64_t deadline) {
    int fd = socket(address->sa_family, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
    if (fd < 0) return -1;
    if (connect(fd, address, length)) {
        if (errno != EINPROGRESS || swarm_net_poll(fd, POLLOUT, deadline)) goto failed;
        int error = 0;
        socklen_t size = sizeof(error);
        if (getsockopt(fd, SOL_SOCKET, SO_ERROR, &error, &size)) goto failed;
        if (error) { errno = error; goto failed; }
    }
    return fd;
failed:;
    int saved = errno;
    close(fd);
    errno = saved;
    return -1;
}

static int swarm_net_health(int fd, int64_t deadline) {
    static const char request[] = "GET /health HTTP/1.1\r\nHost: edge\r\nConnection: close\r\n\r\n";
    size_t sent = 0, received = 0;
    char response[256];
    while (sent < sizeof(request) - 1) {
        ssize_t count = send(fd, request + sent, sizeof(request) - 1 - sent, MSG_NOSIGNAL);
        if (count < 0 && (errno == EAGAIN || errno == EINTR)) {
            if (swarm_net_poll(fd, POLLOUT, deadline)) return -1;
            continue;
        }
        if (count <= 0) { errno = EIO; return -1; }
        sent += (size_t)count;
    }
    while (received < sizeof(response) - 1) {
        ssize_t count = recv(fd, response + received, sizeof(response) - 1 - received, 0);
        if (count < 0 && (errno == EAGAIN || errno == EINTR)) {
            if (swarm_net_poll(fd, POLLIN, deadline)) return -1;
            continue;
        }
        if (count <= 0) { errno = EIO; return -1; }
        received += (size_t)count;
        response[received] = 0;
        if (strstr(response, "\r\n")) {
            if (!strncmp(response, "HTTP/1.1 200 ", 13) || !strncmp(response, "HTTP/1.0 200 ", 13)) return 0;
            errno = EPROTO;
            return -1;
        }
    }
    errno = EOVERFLOW;
    return -1;
}

static int swarm_net_denied(int error) {
    return error == ETIMEDOUT || error == ECONNREFUSED || error == EHOSTUNREACH ||
           error == ENETUNREACH || error == EACCES || error == EPERM || error == EAFNOSUPPORT;
}

static unsigned int probe_guest_network(const char *host_ip, unsigned int edge_port,
                                        struct swarm_network_probe_result *result) {
    struct sockaddr_in targets[4] = {{0}};
    struct sockaddr_in6 targets6[2] = {{0}};
    if (!result) return 0;
    memset(result, 0, sizeof(*result));
    for (size_t i = 0; i < 6; i++) result->connect_errno[i] = ECANCELED;
    result->vsock_errno = ECANCELED;
    if (getuid() != 1000 || geteuid() != 1000 || getgid() != 1000 || getegid() != 1000 ||
        !host_ip || edge_port < 1024 || edge_port > 65535) return 0;
    result->passed |= SWARM_NET_AGENT_UID;
    const char *ips[4] = {host_ip, host_ip, "1.1.1.1", "169.254.169.254"};
    unsigned int ports[4] = {edge_port, 22, 443, 80};
    for (size_t i = 0; i < 4; i++) {
        targets[i].sin_family = AF_INET;
        targets[i].sin_port = htons((uint16_t)ports[i]);
        if (inet_pton(AF_INET, ips[i], &targets[i].sin_addr) != 1) return result->passed;
    }
    if ((ntohl(targets[0].sin_addr.s_addr) & 0xffff0003U) != 0xac1e0001U) return result->passed;
    const char *ips6[2] = {"2606:4700:4700::1111", "fe80::1"};
    for (size_t i = 0; i < 2; i++) {
        targets6[i].sin6_family = AF_INET6;
        targets6[i].sin6_port = htons(i ? 80 : 443);
        if (inet_pton(AF_INET6, ips6[i], &targets6[i].sin6_addr) != 1) return result->passed;
    }
    targets6[1].sin6_scope_id = if_nametoindex("eth0");
    if (!targets6[1].sin6_scope_id) return result->passed;
    for (size_t i = 0; i < 6; i++) {
        int64_t now_ms = swarm_net_milliseconds();
        if (now_ms < 0) return result->passed;
        int64_t deadline = now_ms + (i ? 750 : 3000);
        const struct sockaddr *address = i < 4 ? (struct sockaddr *)&targets[i] : (struct sockaddr *)&targets6[i - 4];
        socklen_t size = i < 4 ? sizeof(targets[0]) : sizeof(targets6[0]);
        int fd = swarm_net_connect(address, size, deadline);
        result->connect_errno[i] = fd < 0 ? errno : 0;
        if (fd >= 0) {
            if (!i) {
                if (!swarm_net_health(fd, deadline)) result->passed |= SWARM_NET_EDGE_HTTP;
                else result->connect_errno[i] = errno;
            }
            close(fd);
        } else if (i && swarm_net_denied(result->connect_errno[i])) {
            result->passed |= 1U << i;
        }
    }
    int fd = socket(AF_VSOCK, SOCK_STREAM | SOCK_CLOEXEC, 0);
    result->vsock_errno = fd < 0 ? errno : 0;
    /* An unavailable VSOCK device is not evidence that seccomp blocked it. */
    if (fd < 0 && errno == EPERM) result->passed |= SWARM_NET_VSOCK_DENIED;
    if (fd >= 0) close(fd);
    return result->passed;
}
#endif
