/* Trusted root-init network setup. No shell, DHCP, DNS, or external tools.
 * The host assigns eth0's MAC through Firecracker and supplies one /30 pair.
 * Configure before agent privilege/capability drop; failure closes admission.
 */
#ifndef OPENSWARM_GUEST_NETWORK_H
#define OPENSWARM_GUEST_NETWORK_H

#include <arpa/inet.h>
#include <errno.h>
#include <net/if.h>
#include <net/if_arp.h>
#include <net/route.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <unistd.h>

static void swarm_ifreq(struct ifreq *request) {
    memset(request, 0, sizeof(*request));
    memcpy(request->ifr_name, "eth0", 5);
}

static int configure_guest_network(const char *guest_ip, const char *host_ip,
                                   const char *guest_mac, unsigned int edge_port) {
    struct in_addr guest, host;
    unsigned int mac[6];
    char trailing;
    struct ifreq request;
    struct sockaddr_in *address;
    struct rtentry route;
    int descriptor = -1;
    FILE *routes = NULL;
    int saved_error;
    if (geteuid() != 0 || guest_ip == NULL || host_ip == NULL || guest_mac == NULL ||
        edge_port < 1024 || edge_port > 65535 ||
        inet_pton(AF_INET, guest_ip, &guest) != 1 ||
        inet_pton(AF_INET, host_ip, &host) != 1 ||
        (ntohl(guest.s_addr) & 0xffff0000U) != 0xac1e0000U ||
        (ntohl(guest.s_addr) & 3U) != 2U ||
        ntohl(host.s_addr) + 1U != ntohl(guest.s_addr) ||
        strlen(guest_mac) != 17 ||
        sscanf(guest_mac, "%2x:%2x:%2x:%2x:%2x:%2x%c",
               &mac[0], &mac[1], &mac[2], &mac[3], &mac[4], &mac[5], &trailing) != 6 ||
        (mac[0] & 3U) != 2U) {
        errno = EINVAL;
        return -1;
    }
    descriptor = socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC, 0);
    if (descriptor < 0) return -1;
    swarm_ifreq(&request);
    if (ioctl(descriptor, SIOCGIFHWADDR, &request) < 0) goto fail;
    if (request.ifr_hwaddr.sa_family != ARPHRD_ETHER) {
        errno = EPROTO;
        goto fail;
    }
    for (size_t i = 0; i < 6; i++) {
        if ((unsigned char)request.ifr_hwaddr.sa_data[i] != mac[i]) {
            errno = EPROTO;
            goto fail;
        }
    }
    swarm_ifreq(&request);
    address = (struct sockaddr_in *)&request.ifr_addr;
    address->sin_family = AF_INET;
    address->sin_addr = guest;
    if (ioctl(descriptor, SIOCSIFADDR, &request) < 0) goto fail;
    swarm_ifreq(&request);
    address = (struct sockaddr_in *)&request.ifr_netmask;
    address->sin_family = AF_INET;
    address->sin_addr.s_addr = htonl(0xfffffffcU);
    if (ioctl(descriptor, SIOCSIFNETMASK, &request) < 0) goto fail;
    swarm_ifreq(&request);
    if (ioctl(descriptor, SIOCGIFFLAGS, &request) < 0) goto fail;
    request.ifr_flags |= IFF_UP;
    if (ioctl(descriptor, SIOCSIFFLAGS, &request) < 0) goto fail;
    memset(&route, 0, sizeof(route));
    ((struct sockaddr_in *)&route.rt_dst)->sin_family = AF_INET;
    ((struct sockaddr_in *)&route.rt_genmask)->sin_family = AF_INET;
    address = (struct sockaddr_in *)&route.rt_gateway;
    address->sin_family = AF_INET;
    address->sin_addr = host;
    route.rt_flags = RTF_UP | RTF_GATEWAY;
    route.rt_dev = "eth0";
    if (ioctl(descriptor, SIOCADDRT, &route) < 0) goto fail;

    /* Read kernel state back rather than reporting successful assignments. */
    swarm_ifreq(&request);
    if (ioctl(descriptor, SIOCGIFADDR, &request) < 0) goto fail;
    if (((struct sockaddr_in *)&request.ifr_addr)->sin_addr.s_addr != guest.s_addr) {
        errno = EPROTO;
        goto fail;
    }
    swarm_ifreq(&request);
    if (ioctl(descriptor, SIOCGIFNETMASK, &request) < 0) goto fail;
    if (((struct sockaddr_in *)&request.ifr_netmask)->sin_addr.s_addr != htonl(0xfffffffcU)) {
        errno = EPROTO;
        goto fail;
    }
    swarm_ifreq(&request);
    if (ioctl(descriptor, SIOCGIFFLAGS, &request) < 0) goto fail;
    if (!(request.ifr_flags & IFF_UP)) {
        errno = EPROTO;
        goto fail;
    }
    routes = fopen("/proc/net/route", "re");
    if (routes == NULL) goto fail;
    char line[512], device[16];
    unsigned long destination, gateway, flags, references, uses, metric, mask;
    unsigned int defaults = 0;
    while (fgets(line, sizeof(line), routes) != NULL) {
        if (sscanf(line, "%15s %lx %lx %lx %lu %lu %lu %lx", device, &destination,
                   &gateway, &flags, &references, &uses, &metric, &mask) != 8) continue;
        if (destination == 0 && mask == 0 && (flags & RTF_UP)) {
            if (strcmp(device, "eth0") != 0 || gateway != (unsigned long)host.s_addr ||
                !(flags & RTF_GATEWAY)) {
                errno = EPROTO;
                goto fail;
            }
            defaults++;
        }
    }
    if (ferror(routes) || defaults != 1) {
        errno = EPROTO;
        goto fail;
    }
    fclose(routes);
    close(descriptor);
    return 0;

fail:
    saved_error = errno;
    if (routes != NULL) fclose(routes);
    if (descriptor >= 0) {
        /* A partial configuration never leaves an admitted live interface. */
        swarm_ifreq(&request);
        if (ioctl(descriptor, SIOCGIFFLAGS, &request) == 0) {
            request.ifr_flags &= (short)~IFF_UP;
            (void)ioctl(descriptor, SIOCSIFFLAGS, &request);
        }
        close(descriptor);
    }
    errno = saved_error;
    return -1;
}

#endif
