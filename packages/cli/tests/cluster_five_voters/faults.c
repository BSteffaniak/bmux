// Faults for one real bmux server (Linux, LD_PRELOAD): datagrams that are lost or late on their
// way to a peer, a full disk and a slow one. The test switches them while the server runs, in a
// file both map (`struct faults`; faults.rs writes it). Nothing here needs root.
//
// Peers are the hosts 127.0.77.N: a node drops what it sends, so a link can fail in one
// direction. Only files under BMUX_TEST_FAULTS_ROOT see disk faults.
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdarg.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/uio.h>
#include <time.h>
#include <unistd.h>

#define PEERS 16
#define PEER_NETWORK 0x7f004d00u // 127.0.77.0

struct faults {
    _Atomic uint32_t disk_full;
    _Atomic uint32_t sync_delay_ms;
    _Atomic uint32_t send_delay_us;
    _Atomic uint32_t loss_per_million;
    _Atomic uint32_t cut[PEERS]; // by the last part of the peer's address
    // What the faults did, for the test to see that they happened.
    _Atomic uint32_t dropped;
    _Atomic uint32_t refused;
    _Atomic uint32_t slowed;
    _Atomic uint32_t delayed;
    // Traffic to peers, dropped datagrams not counted.
    _Atomic uint64_t sent_bytes;
    _Atomic uint64_t sent_datagrams;
};

static struct faults *faults;
static char root[4096];
static size_t root_length;

#define REAL(name) ((__typeof__(&name))real(&real_##name, #name))
#define DECLARE(name) static _Atomic(void *) real_##name

static void *real(_Atomic(void *) *slot, const char *name) {
    void *found = atomic_load_explicit(slot, memory_order_acquire);
    if (!found) {
        found = dlsym(RTLD_NEXT, name);
        if (!found) {
            abort();
        }
        atomic_store_explicit(slot, found, memory_order_release);
    }
    return found;
}

DECLARE(sendmsg);
DECLARE(write);
DECLARE(writev);
DECLARE(pwrite64);
DECLARE(pwritev64);
DECLARE(ftruncate64);
DECLARE(fallocate64);
DECLARE(open64);
DECLARE(openat64);
DECLARE(mkdir);
DECLARE(fsync);
DECLARE(fdatasync);

__attribute__((constructor)) static void load(void) {
    const char *control = getenv("BMUX_TEST_FAULTS");
    const char *under = getenv("BMUX_TEST_FAULTS_ROOT");
    if (!control || !under || strlen(under) >= sizeof root) {
        return;
    }
    root_length = strlen(under);
    memcpy(root, under, root_length + 1);
    int fd = open(control, O_RDWR | O_CLOEXEC);
    if (fd < 0) {
        return;
    }
    void *map = mmap(NULL, sizeof(struct faults), PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    close(fd);
    if (map != MAP_FAILED) {
        faults = map;
    }
}

// ---- disk ----

static int under_root(const char *path) {
    return strncmp(path, root, root_length) == 0 && path[root_length] == '/';
}

static int disk_file(int fd) {
    char link[64], path[4096];
    struct stat status;
    if (fstat(fd, &status) != 0 || !S_ISREG(status.st_mode)) {
        return 0;
    }
    snprintf(link, sizeof link, "/proc/self/fd/%d", fd);
    ssize_t length = readlink(link, path, sizeof path - 1);
    if (length < 0) {
        return 0;
    }
    path[length] = 0;
    return under_root(path);
}

static int is_full(void) { return faults && atomic_load(&faults->disk_full); }

static int refuse(void) {
    atomic_fetch_add(&faults->refused, 1);
    errno = ENOSPC;
    return -1;
}

ssize_t write(int fd, const void *data, size_t length) {
    return is_full() && disk_file(fd) ? refuse() : REAL(write)(fd, data, length);
}

ssize_t writev(int fd, const struct iovec *parts, int count) {
    return is_full() && disk_file(fd) ? refuse() : REAL(writev)(fd, parts, count);
}

ssize_t pwrite64(int fd, const void *data, size_t length, off64_t at) {
    return is_full() && disk_file(fd) ? refuse() : REAL(pwrite64)(fd, data, length, at);
}

ssize_t pwrite(int fd, const void *data, size_t length, off_t at) {
    return pwrite64(fd, data, length, at);
}

ssize_t pwritev64(int fd, const struct iovec *parts, int count, off64_t at) {
    return is_full() && disk_file(fd) ? refuse() : REAL(pwritev64)(fd, parts, count, at);
}

ssize_t pwritev(int fd, const struct iovec *parts, int count, off_t at) {
    return pwritev64(fd, parts, count, at);
}

// Giving space back works on a full disk.
int ftruncate64(int fd, off64_t length) {
    struct stat status;
    if (is_full() && disk_file(fd) && fstat(fd, &status) == 0 && length > status.st_size) {
        return refuse();
    }
    return REAL(ftruncate64)(fd, length);
}

int ftruncate(int fd, off_t length) { return ftruncate64(fd, length); }

int fallocate64(int fd, int mode, off64_t at, off64_t length) {
    return is_full() && disk_file(fd) ? refuse() : REAL(fallocate64)(fd, mode, at, length);
}

int fallocate(int fd, int mode, off_t at, off_t length) {
    return fallocate64(fd, mode, at, length);
}

static int creates(const char *path, int flags) {
    return is_full() && (flags & O_CREAT) && under_root(path) && access(path, F_OK) != 0;
}

int open64(const char *path, int flags, ...) {
    va_list rest;
    va_start(rest, flags);
    mode_t mode = flags & (O_CREAT | __O_TMPFILE) ? va_arg(rest, mode_t) : 0;
    va_end(rest);
    return creates(path, flags) ? refuse() : REAL(open64)(path, flags, mode);
}

int open(const char *path, int flags, ...) {
    va_list rest;
    va_start(rest, flags);
    mode_t mode = flags & (O_CREAT | __O_TMPFILE) ? va_arg(rest, mode_t) : 0;
    va_end(rest);
    return open64(path, flags, mode);
}

int openat64(int directory, const char *path, int flags, ...) {
    va_list rest;
    va_start(rest, flags);
    mode_t mode = flags & (O_CREAT | __O_TMPFILE) ? va_arg(rest, mode_t) : 0;
    va_end(rest);
    return creates(path, flags) ? refuse() : REAL(openat64)(directory, path, flags, mode);
}

int openat(int directory, const char *path, int flags, ...) {
    va_list rest;
    va_start(rest, flags);
    mode_t mode = flags & (O_CREAT | __O_TMPFILE) ? va_arg(rest, mode_t) : 0;
    va_end(rest);
    return openat64(directory, path, flags, mode);
}

int mkdir(const char *path, mode_t mode) {
    return is_full() && under_root(path) && access(path, F_OK) != 0 ? refuse()
                                                                    : REAL(mkdir)(path, mode);
}

static void slow_down(void) {
    uint32_t delay = faults ? atomic_load(&faults->sync_delay_ms) : 0;
    if (delay) {
        atomic_fetch_add(&faults->slowed, 1);
        struct timespec wait = {delay / 1000, (long)(delay % 1000) * 1000000};
        while (nanosleep(&wait, &wait) != 0 && errno == EINTR) {
        }
    }
}

int fsync(int fd) {
    slow_down();
    return REAL(fsync)(fd);
}

int fdatasync(int fd) {
    slow_down();
    return REAL(fdatasync)(fd);
}

// ---- network ----

// A datagram on its way: its address, control data (segment size, ECN) and payload follow.
struct late {
    struct late *next;
    struct timespec due;
    int fd, flags;
    struct sockaddr_in to;
    struct iovec payload;
    size_t control_length;
    _Alignas(struct cmsghdr) char data[];
};

static pthread_mutex_t late_lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t late_more = PTHREAD_COND_INITIALIZER;
static struct late *late_first, **late_end = &late_first;
static pthread_once_t late_once = PTHREAD_ONCE_INIT;

static void *send_late(void *unused) {
    (void)unused;
    for (;;) {
        pthread_mutex_lock(&late_lock);
        while (!late_first) {
            pthread_cond_wait(&late_more, &late_lock);
        }
        struct late *next = late_first;
        late_first = next->next;
        if (!late_first) {
            late_end = &late_first;
        }
        pthread_mutex_unlock(&late_lock);
        while (clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &next->due, NULL) == EINTR) {
        }
        struct msghdr message = {
            .msg_name = &next->to,
            .msg_namelen = sizeof next->to,
            .msg_iov = &next->payload,
            .msg_iovlen = 1,
            .msg_control = next->control_length ? next->data : NULL,
            .msg_controllen = next->control_length,
        };
        REAL(sendmsg)(next->fd, &message, next->flags);
        free(next);
    }
    return NULL;
}

static void start_late(void) {
    pthread_t thread;
    if (pthread_create(&thread, NULL, send_late, NULL) != 0) {
        abort();
    }
    pthread_detach(thread);
}

static uint32_t draw(void) {
    static __thread uint64_t state;
    if (!state) {
        struct timespec now;
        clock_gettime(CLOCK_MONOTONIC, &now);
        state = ((uint64_t)now.tv_nsec << 20 ^ (uintptr_t)&state) | 1;
    }
    state ^= state << 13;
    state ^= state >> 7;
    state ^= state << 17;
    return (uint32_t)(state >> 16);
}

ssize_t sendmsg(int fd, const struct msghdr *message, int flags) {
    const struct sockaddr_in *to = message->msg_name;
    if (!faults || !to || message->msg_namelen < sizeof *to || to->sin_family != AF_INET ||
        (ntohl(to->sin_addr.s_addr) & 0xffffff00u) != PEER_NETWORK) {
        return REAL(sendmsg)(fd, message, flags);
    }
    size_t length = 0;
    for (size_t part = 0; part < message->msg_iovlen; part++) {
        length += message->msg_iov[part].iov_len;
    }
    uint32_t peer = ntohl(to->sin_addr.s_addr) & 0xff;
    uint32_t loss = atomic_load(&faults->loss_per_million);
    if ((peer < PEERS && atomic_load(&faults->cut[peer])) || (loss && draw() % 1000000 < loss)) {
        atomic_fetch_add(&faults->dropped, 1);
        return (ssize_t)length;
    }
    atomic_fetch_add(&faults->sent_bytes, length);
    atomic_fetch_add(&faults->sent_datagrams, 1);
    uint32_t delay = atomic_load(&faults->send_delay_us);
    if (!delay) {
        return REAL(sendmsg)(fd, message, flags);
    }
    struct late *late = malloc(sizeof *late + message->msg_controllen + length);
    if (!late) {
        errno = ENOBUFS;
        return -1;
    }
    late->next = NULL;
    late->fd = fd;
    late->flags = flags;
    late->to = *to;
    late->control_length = message->msg_controllen;
    if (message->msg_controllen) {
        memcpy(late->data, message->msg_control, message->msg_controllen);
    }
    late->payload.iov_base = late->data + message->msg_controllen;
    late->payload.iov_len = length;
    char *end = late->payload.iov_base;
    for (size_t part = 0; part < message->msg_iovlen; part++) {
        memcpy(end, message->msg_iov[part].iov_base, message->msg_iov[part].iov_len);
        end += message->msg_iov[part].iov_len;
    }
    clock_gettime(CLOCK_MONOTONIC, &late->due);
    late->due.tv_nsec += (long)(delay % 1000000) * 1000;
    late->due.tv_sec += delay / 1000000 + late->due.tv_nsec / 1000000000;
    late->due.tv_nsec %= 1000000000;
    atomic_fetch_add(&faults->delayed, 1);
    pthread_once(&late_once, start_late);
    pthread_mutex_lock(&late_lock);
    *late_end = late;
    late_end = &late->next;
    pthread_cond_signal(&late_more);
    pthread_mutex_unlock(&late_lock);
    return (ssize_t)length;
}
