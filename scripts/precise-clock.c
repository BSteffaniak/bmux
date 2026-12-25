// A monotonic clock whose every reading is later than the one before it, as a precise hardware
// clock (a TSC) gives. See with-precise-clock.sh.
#define _GNU_SOURCE
#include <stdatomic.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

#define SECOND 1000000000LL

static _Atomic long long last;

int clock_gettime(clockid_t clock, struct timespec *time) {
    long result = syscall(SYS_clock_gettime, clock, time);
    if (result != 0 || clock != CLOCK_MONOTONIC)
        return (int)result;
    long long now = time->tv_sec * SECOND + time->tv_nsec;
    long long previous = atomic_load(&last);
    long long reading;
    do {
        reading = now > previous ? now : previous + 1;
    } while (!atomic_compare_exchange_weak(&last, &previous, reading));
    time->tv_sec = reading / SECOND;
    time->tv_nsec = reading % SECOND;
    return 0;
}
