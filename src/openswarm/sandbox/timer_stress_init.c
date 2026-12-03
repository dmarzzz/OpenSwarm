/* Trusted, bounded guest-root PIT pressure fixture. Never an agent runtime. */
#define _GNU_SOURCE
#include <ctype.h>
#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/io.h>
#include <sys/mount.h>
#include <sys/socket.h>
#include <linux/vm_sockets.h>
#include <sys/time.h>
#include <time.h>
#include <unistd.h>

static double monotonic(void) {
    struct timespec t;
    if (clock_gettime(CLOCK_MONOTONIC, &t)) _exit(100);
    return (double)t.tv_sec + (double)t.tv_nsec / 1000000000.0;
}

static int pressure(void) {
    if (ioperm(0x40, 4, 1)) return errno;
    /* PIT channel0, lo/hi count, rate generator, divisor1. KVM's host-wide
       minimum period stays unchanged; this fixture changes only its guest. */
    outb(0x34, 0x43);
    outb(1, 0x40);
    outb(0, 0x40);
    double deadline = monotonic() + 10.0;
    while (monotonic() < deadline) __asm__ volatile("pause");
    /* Restore a one-shot maximum count so periodic pressure ends. */
    outb(0x30, 0x43);
    outb(0, 0x40);
    outb(0, 0x40);
    if (ioperm(0x40, 4, 0)) return errno;
    return 0;
}

int main(void) {
    if (getpid() != 1 || getuid() != 0) return 100;
    if (mount("proc", "/proc", "proc", MS_NOSUID|MS_NODEV|MS_NOEXEC, NULL)) return 101;
    if (mount("sysfs", "/sys", "sysfs", MS_NOSUID|MS_NODEV|MS_NOEXEC, NULL)) return 102;
    if (mount("devtmpfs", "/dev", "devtmpfs", MS_NOSUID, NULL) && errno != EBUSY) return 103;
    signal(SIGPIPE, SIG_IGN);
    int listener = socket(AF_VSOCK, SOCK_STREAM|SOCK_CLOEXEC, 0);
    struct sockaddr_vm address = {.svm_family=AF_VSOCK, .svm_port=1023, .svm_cid=VMADDR_CID_ANY};
    if (listener < 0 || bind(listener, (void *)&address, sizeof(address)) || listen(listener, 2)) return 104;
    for (;;) {
        int fd = accept4(listener, NULL, NULL, SOCK_CLOEXEC);
        if (fd < 0) continue;
        struct timeval timeout = {.tv_sec=3, .tv_usec=0};
        if (setsockopt(fd,SOL_SOCKET,SO_RCVTIMEO,&timeout,sizeof(timeout)) ||
            setsockopt(fd,SOL_SOCKET,SO_SNDTIMEO,&timeout,sizeof(timeout))) {close(fd);continue;}
        char request[80]={0}, operation[8]={0}, nonce[66]={0};
        size_t used=0;
        while (used < sizeof(request)-1) {
            ssize_t count=read(fd,request+used,1);
            if (count!=1) break;
            if (request[used++]=='\n') break;
        }
        int valid=sscanf(request,"%7s %65s",operation,nonce)==2 && strlen(nonce)==64;
        for (size_t i=0; valid && i<64; ++i) valid=(nonce[i]>='0' && nonce[i]<='9') || (nonce[i]>='a' && nonce[i]<='f');
        valid=valid && (!strcmp(operation,"READY") || !strcmp(operation,"STRESS"));
        if (valid) {
            int error=!strcmp(operation,"STRESS") ? pressure() : 0;
            char reply[512];
            int length=snprintf(reply,sizeof(reply),"{\"kind\":\"pit-%s\",\"nonce\":\"%s\",\"root_pid\":1,\"root_uid\":0,\"ok\":%s,\"errno\":%d}\n",operation,nonce,error?"false":"true",error);
            if (length>0 && (size_t)length<sizeof(reply)) {
                size_t sent=0;
                while (sent<(size_t)length) {ssize_t count=write(fd,reply+sent,(size_t)length-sent);if(count<=0)break;sent+=(size_t)count;}
            }
        }
        close(fd);
    }
}
