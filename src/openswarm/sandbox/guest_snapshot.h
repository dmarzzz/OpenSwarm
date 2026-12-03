/* Trusted PID1 snapshot boundary. No workload or userspace RNG survives it.
 * Linux 6.1's VMGenID notifier logs the exact reseed message below. We wait
 * for that observed notification and additionally force reseeding with fresh
 * host entropy before admitting any restored guest workload.
 */
#ifndef OPENSWARM_GUEST_SNAPSHOT_H
#define OPENSWARM_GUEST_SNAPSHOT_H
#include <dirent.h>
#include <linux/random.h>
#include <sys/klog.h>
#include <sys/random.h>

static int snapshot_armed, snapshot_rebound, snapshot_forks;
static int vmfork_notifications(void) {
    char log[131073];
    int n = klogctl(3, log, sizeof(log) - 1), count = 0;
    if (n < 0) return -1;
    log[n] = 0;
    const char *needle = "crng reseeded due to virtual machine fork";
    for (char *p = log; (p = strstr(p, needle)); p += strlen(needle)) count++;
    return count;
}
static int vmgenid_bound(void) {
    const char *paths[] = {"/sys/bus/acpi/drivers/vmgenid", "/sys/bus/platform/drivers/vmgenid"};
    int found = 0;
    for (size_t i = 0; i < 2; i++) {
        DIR *driver = opendir(paths[i]);
        if (!driver) continue;
        struct dirent *entry;
        while ((entry = readdir(driver)))
            if (!strncmp(entry->d_name, "VMGENCTR:", 9) || !strncmp(entry->d_name, "VM_GEN_COUNTER:", 15)) found = 1;
        closedir(driver);
    }
    return found;
}
static int restore_reseed(const char *seed, char sample[65], char boot_id[37]) {
    if (strlen(seed) != 64 || !valid_nonce(seed) || !vmgenid_bound()) return -1;
    double end = now() + 2;
    while (vmfork_notifications() <= snapshot_forks && now() < end) usleep(10000);
    if (vmfork_notifications() <= snapshot_forks) return -1;
    struct { int entropy_count, buf_size; unsigned char bytes[32]; } entropy = {256, 32, {0}};
    for (size_t i = 0; i < 32; i++) {
        unsigned int value;
        if (sscanf(seed + 2 * i, "%2x", &value) != 1) return -1;
        entropy.bytes[i] = (unsigned char)value;
    }
    int fd = open("/dev/urandom", O_RDWR | O_CLOEXEC);
    int ok = fd >= 0 && !ioctl(fd, RNDADDENTROPY, &entropy) && !ioctl(fd, RNDRESEEDCRNG, 0);
    explicit_bzero(&entropy, sizeof(entropy));
    if (fd >= 0) close(fd);
    if (!ok) return -1;
    unsigned char random[48];
    if (getrandom(random, sizeof(random), 0) != sizeof(random)) return -1;
    for (size_t i = 0; i < 32; i++) snprintf(sample + 2 * i, 3, "%02x", random[i]);
    random[38] = (random[38] & 15) | 64;
    random[40] = (random[40] & 63) | 128;
    snprintf(boot_id, 37, "%02x%02x%02x%02x-%02x%02x-%02x%02x-%02x%02x-%02x%02x%02x%02x%02x%02x",
        random[32], random[33], random[34], random[35], random[36], random[37], random[38], random[39],
        random[40], random[41], random[42], random[43], random[44], random[45], random[46], random[47]);
    explicit_bzero(random, sizeof(random));
    fd = open(LOG_ROOT "/boot-id", O_CREAT | O_EXCL | O_WRONLY | O_CLOEXEC, 0444);
    if (fd < 0) return -1;
    ok = !exact_write(fd, boot_id, 36) && !exact_write(fd, "\n", 1);
    close(fd);
    if (!ok || mount(LOG_ROOT "/boot-id", "/proc/sys/kernel/random/boot_id", NULL, MS_BIND, NULL) ||
        mount(NULL, "/proc/sys/kernel/random/boot_id", NULL, MS_BIND | MS_REMOUNT | MS_RDONLY, NULL)) return -1;
    char observed[64] = {0};
    fd = open("/proc/sys/kernel/random/boot_id", O_RDONLY | O_CLOEXEC);
    ssize_t n = fd < 0 ? -1 : read(fd, observed, sizeof(observed));
    if (fd >= 0) close(fd);
    return n == 37 && !memcmp(observed, boot_id, 36) ? 0 : -1;
}
/* Firecracker snapshots retain the device MAC. Change the downed guest NIC
 * before applying a new lease, then existing NET performs full live readback. */
static int restore_mac(const char *mac_text) {
    unsigned int mac[6]; char extra; struct ifreq request;
    if (strlen(mac_text) != 17 || sscanf(mac_text, "%2x:%2x:%2x:%2x:%2x:%2x%c",
        &mac[0], &mac[1], &mac[2], &mac[3], &mac[4], &mac[5], &extra) != 6 || (mac[0] & 3) != 2) return -1;
    int fd = socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC, 0);
    if (fd < 0) return -1;
    swarm_ifreq(&request);
    int ok = !ioctl(fd, SIOCGIFFLAGS, &request) && !(request.ifr_flags & IFF_UP);
    swarm_ifreq(&request); request.ifr_hwaddr.sa_family = ARPHRD_ETHER;
    for (size_t i = 0; i < 6; i++) request.ifr_hwaddr.sa_data[i] = (char)mac[i];
    ok = ok && !ioctl(fd, SIOCSIFHWADDR, &request);
    close(fd); return ok ? 0 : -1;
}
#endif
