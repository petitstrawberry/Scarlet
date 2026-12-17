/*
 * Runtime check of the kernel's Linux entries, called directly. Returns the
 * number of failed checks.
 */
#include "scarlet_unikernel_linux.h"

extern int printf(const char *format, ...);

#define PAGE 4096UL
#define PROT_NONE 0
#define PROT_RW 3
#define MAP_PRIVATE_ANON 0x22
#define MAP_FIXED 0x10
#define EAGAIN 11
#define EINVAL 22
#define ENOSYS 38
#define ENOTTY 25
#define TIOCGWINSZ 0x5413
#define ETIMEDOUT 110
#define CLOCK_MONOTONIC 1

struct timespec { long sec; long nsec; };
struct pollfd { int fd; short events; short revents; };

static int failures;

static void check(const char *name, int ok, long value) {
    if (!ok) {
        failures++;
    }
    printf("%s %s (%d)\n", ok ? "ok  " : "FAIL", name, value);
}

static int failed(long result) { return (usize)result >= (usize)-4095; }

static void check_memory(void) {
    long map = scarlet_unikernel_linux_mmap(0, 4 * PAGE, PROT_RW,
                                            MAP_PRIVATE_ANON, (usize)-1, 0);
    check("mmap", !failed(map), map);
    if (failed(map)) {
        return;
    }
    volatile unsigned char *bytes = (volatile unsigned char *)map;
    int zero = 1;
    for (usize i = 0; i < 4 * PAGE; i += 512) {
        zero &= bytes[i] == 0;
        bytes[i] = (unsigned char)(i / 512 + 1);
    }
    int kept = 1;
    for (usize i = 0; i < 4 * PAGE; i += 512) {
        kept &= bytes[i] == (unsigned char)(i / 512 + 1);
    }
    check("mmap is zeroed", zero, zero);
    check("mmap keeps stores", kept, kept);

    long r = scarlet_unikernel_linux_mprotect((usize)map + PAGE, PAGE, PROT_NONE);
    check("mprotect none", r == 0, r);
    r = scarlet_unikernel_linux_mprotect((usize)map + PAGE, PAGE, PROT_RW);
    check("mprotect rw", r == 0 && bytes[PAGE] == 9, r);

    r = scarlet_unikernel_linux_munmap((usize)map + PAGE, PAGE);
    check("munmap middle page", r == 0 && bytes[2 * PAGE] == 17, r);
    r = scarlet_unikernel_linux_mmap((usize)map + PAGE, PAGE, PROT_RW,
                                     MAP_PRIVATE_ANON | MAP_FIXED, (usize)-1, 0);
    check("mmap fixed into hole", r == map + (long)PAGE && bytes[PAGE] == 0, r);

    /* The kernel image shares this page table and must not be replaceable. */
    usize image = (usize)&check_memory & ~(PAGE - 1);
    r = scarlet_unikernel_linux_munmap(image, PAGE);
    check("munmap of the image is refused", r == -EINVAL, r);
    r = scarlet_unikernel_linux_mmap(image, PAGE, PROT_RW,
                                     MAP_PRIVATE_ANON | MAP_FIXED, (usize)-1, 0);
    check("mmap over the image is refused", failed(r), r);

    usize start = (usize)scarlet_unikernel_linux_brk(0);
    usize end = (usize)scarlet_unikernel_linux_brk(start + 3 * PAGE);
    check("brk grows", start != 0 && end == start + 3 * PAGE, (long)(end - start));
    if (end == start + 3 * PAGE) {
        volatile unsigned long *word = (volatile unsigned long *)(end - 8);
        *word = 0x5ca1;
        check("brk memory", *word == 0x5ca1, (long)*word);
    }
    end = (usize)scarlet_unikernel_linux_brk(PAGE);
    check("brk below its start is refused", end == start + 3 * PAGE, (long)(end - start));
}

static long now_ns(void) {
    struct timespec now = { 0, 0 };
    scarlet_unikernel_linux_clock_gettime(CLOCK_MONOTONIC, (usize)&now);
    return now.sec * 1000000000L + now.nsec;
}

static void check_waiting(void) {
    struct timespec delay = { 0, 20 * 1000 * 1000 };
    long before = now_ns();
    long r = scarlet_unikernel_linux_nanosleep((usize)&delay, 0);
    long slept = now_ns() - before;
    check("nanosleep waits", r == 0 && slept >= 20000000 && slept < 500000000, slept);

    static int word = 1;
    before = now_ns();
    r = scarlet_unikernel_linux_futex((usize)&word, 128, 1, (usize)&delay, 0, 0);
    slept = now_ns() - before;
    check("futex wait times out", r == -ETIMEDOUT && slept >= 20000000, r);
    r = scarlet_unikernel_linux_futex((usize)&word, 128, 2, 0, 0, 0);
    check("futex value mismatch", r == -EAGAIN, r);
    r = scarlet_unikernel_linux_futex((usize)&word, 129, 1, 0, 0, 0);
    check("futex wake", r == 0, r);
    r = scarlet_unikernel_linux_sched_yield();
    check("sched_yield", r == 0, r);

    int fds[2] = { -1, -1 };
    r = scarlet_unikernel_linux_pipe2((usize)fds, 0);
    check("pipe2", r == 0, r);
    if (r != 0) {
        return;
    }
    struct pollfd poll = { fds[0], 1, 0 };
    before = now_ns();
    r = scarlet_unikernel_linux_ppoll((usize)&poll, 1, (usize)&delay, 0, 8);
    slept = now_ns() - before;
    check("ppoll times out", r == 0 && slept >= 20000000, r);
    r = scarlet_unikernel_linux_write((usize)fds[1], (usize)"pipe", 4);
    check("pipe write", r == 4, r);
    r = scarlet_unikernel_linux_ppoll((usize)&poll, 1, (usize)&delay, 0, 8);
    check("ppoll reports data", r == 1 && (poll.revents & 1), r);
    char data[4] = { 0 };
    r = scarlet_unikernel_linux_read((usize)fds[0], (usize)data, 4);
    check("pipe read", r == 4 && data[0] == 'p' && data[3] == 'e', r);

    /* A blocking read that only a timer can complete. */
    r = scarlet_unikernel_linux_timerfd_create(CLOCK_MONOTONIC, 0);
    check("timerfd_create", !failed(r), r);
    if (!failed(r)) {
        struct timespec setting[2] = { { 0, 0 }, { 0, 20 * 1000 * 1000 } };
        usize timer = (usize)r;
        unsigned long expirations = 0;
        before = now_ns();
        scarlet_unikernel_linux_timerfd_settime(timer, 0, (usize)setting, 0);
        r = scarlet_unikernel_linux_read(timer, (usize)&expirations, 8);
        slept = now_ns() - before;
        check("blocking timerfd read", r == 8 && expirations == 1 && slept >= 19000000, slept);
        check("close", scarlet_unikernel_linux_close(timer) == 0, 0);
    }
}

/* Pages nothing has touched, as a C library passes for a fresh buffer. */
static usize untouched(void) {
    long map = scarlet_unikernel_linux_mmap(0, 2 * PAGE, PROT_RW,
                                            MAP_PRIVATE_ANON, (usize)-1, 0);
    return failed(map) ? 0 : (usize)map;
}

/* Syscall buffers in pages nothing has touched yet. */
/* fd 0 is the console. The runner types an empty line, which firmware that
 * resets the UART while it starts may swallow part of, and then "scarlet". A
 * read waits for input and returns one line. */
static void check_stdin(void) {
    char line[16] = { 0 };
    long r;
    do {
        r = scarlet_unikernel_linux_read(0, (usize)line, sizeof(line));
    } while (r == 1 && line[0] == '\n');
    check("read a line from stdin",
          r == 8 && line[0] == 's' && line[6] == 't' && line[7] == '\n', r);
    /* The console is a plain stream, so isatty() is false. */
    unsigned short winsize[4];
    r = scarlet_unikernel_linux_ioctl(1, TIOCGWINSZ, (usize)winsize);
    check("stdout is not a terminal", r == -ENOTTY, r);
}

static void check_untouched_output(void) {
    long r = scarlet_unikernel_linux_getrandom(untouched() + PAGE - 8, 16, 0);
    check("getrandom into untouched pages", r == 16, r);
    usize name = untouched() + PAGE - 100;
    r = scarlet_unikernel_linux_uname(name);
    check("uname into untouched pages", r == 0 && *(char *)name == 'L', r);
    r = scarlet_unikernel_linux_clock_gettime(CLOCK_MONOTONIC, untouched());
    check("clock_gettime into untouched pages", r == 0, r);
}

static void check_untouched_waiting(void) {
    usize fds = untouched() + PAGE - 4; /* Straddles two pages. */
    long r = scarlet_unikernel_linux_pipe2(fds, 0);
    int *pipe = (int *)fds;
    check("pipe2 into untouched pages", r == 0 && pipe[0] > 2 && pipe[1] > 2, r);
    if (r != 0) {
        return;
    }
    r = scarlet_unikernel_linux_write((usize)pipe[1], untouched() + PAGE - 8, 16);
    check("write from untouched pages", r == 16, r);
    usize buffer = untouched() + PAGE - 8;
    r = scarlet_unikernel_linux_read((usize)pipe[0], buffer, 16);
    check("read into untouched pages", r == 16 && *(char *)buffer == 0, r);

    struct iovec { usize base; usize len; } out = { (usize)"vector", 6 };
    r = scarlet_unikernel_linux_writev((usize)pipe[1], (usize)&out, 1);
    struct iovec in = { untouched() + PAGE - 3, 6 };
    r = scarlet_unikernel_linux_readv((usize)pipe[0], (usize)&in, 1);
    check("readv into untouched pages",
          r == 6 && ((char *)in.base)[0] == 'v' && ((char *)in.base)[5] == 'r', r);

    struct timespec delay = { 0, 5 * 1000 * 1000 };
    r = scarlet_unikernel_linux_futex(untouched(), 128, 0, (usize)&delay, 0, 0);
    check("futex wait on an untouched word", r == -ETIMEDOUT, r);
    /* A zeroed pollfd asks nothing of fd 0, so only the timeout ends it. */
    r = scarlet_unikernel_linux_ppoll(untouched(), 1, (usize)&delay, 0, 8);
    check("ppoll on untouched pages", r == 0, r);
    scarlet_unikernel_linux_close((usize)pipe[0]);
    scarlet_unikernel_linux_close((usize)pipe[1]);
}

static void check_events(void) {
    struct timespec delay = { 0, 20 * 1000 * 1000 };
    long before = now_ns();
    long r = scarlet_unikernel_linux_clock_nanosleep(CLOCK_MONOTONIC, 0, (usize)&delay, 0);
    long slept = now_ns() - before;
    check("clock_nanosleep waits", r == 0 && slept >= 20000000, slept);
    struct timespec until = { 0, 0 };
    scarlet_unikernel_linux_clock_gettime(CLOCK_MONOTONIC, (usize)&until);
    before = now_ns();
    until.nsec += 20 * 1000 * 1000;
    if (until.nsec >= 1000000000) {
        until.nsec -= 1000000000;
        until.sec++;
    }
    r = scarlet_unikernel_linux_clock_nanosleep(CLOCK_MONOTONIC, 1, (usize)&until, 0);
    slept = now_ns() - before;
    check("clock_nanosleep absolute", r == 0 && slept >= 19000000 && slept < 500000000, slept);

    long event = scarlet_unikernel_linux_eventfd2(0, 0);
    check("eventfd2", !failed(event), event);
    long epoll = scarlet_unikernel_linux_epoll_create1(0);
    check("epoll_create1", !failed(epoll), epoll);
    if (failed(event) || failed(epoll)) {
        return;
    }
    struct epoll_event { unsigned events; unsigned pad; unsigned long data; };
    struct epoll_event interest = { 1, 0, 0x5ca1 };
    r = scarlet_unikernel_linux_epoll_ctl((usize)epoll, 1, (usize)event, (usize)&interest);
    check("epoll_ctl add", r == 0, r);
    struct epoll_event *ready = (struct epoll_event *)untouched();
    before = now_ns();
    r = scarlet_unikernel_linux_epoll_pwait((usize)epoll, (usize)ready, 4, 20, 0, 8);
    slept = now_ns() - before;
    check("epoll_pwait times out", r == 0 && slept >= 19000000, r);

    unsigned long set[16] = { 0 };
    set[event / 64] = 1UL << (event % 64);
    before = now_ns();
    r = scarlet_unikernel_linux_pselect6((usize)event + 1, (usize)set, 0, 0, (usize)&delay, 0);
    slept = now_ns() - before;
    check("pselect6 times out", r == 0 && slept >= 19000000, r);

    unsigned long one = 1;
    r = scarlet_unikernel_linux_write((usize)event, (usize)&one, 8);
    check("eventfd write", r == 8, r);
    r = scarlet_unikernel_linux_epoll_pwait((usize)epoll, (usize)ready, 4, 20, 0, 8);
    check("epoll_pwait reports data", r == 1 && ready->data == 0x5ca1, r);
    set[event / 64] = 1UL << (event % 64);
    r = scarlet_unikernel_linux_pselect6((usize)event + 1, (usize)set, 0, 0, (usize)&delay, 0);
    check("pselect6 reports data", r == 1 && set[event / 64] != 0, r);

    long timer = scarlet_unikernel_linux_timerfd_create(CLOCK_MONOTONIC, 0);
    struct timespec setting[2] = { { 0, 0 }, { 10, 0 } };
    struct timespec current[2] = { { 0, 0 }, { 0, 0 } };
    scarlet_unikernel_linux_timerfd_settime((usize)timer, 0, (usize)setting, 0);
    r = scarlet_unikernel_linux_timerfd_gettime((usize)timer, (usize)current);
    check("timerfd_gettime", r == 0 && current[1].sec == 9, current[1].sec);
}

/* Full and empty pipes must report EAGAIN, not sleep, when asked not to. */
static void check_nonblocking(void) {
    static char block[PAGE];
    int fds[2] = { -1, -1 };
    long r = scarlet_unikernel_linux_pipe2((usize)fds, 04000);
    check("pipe2 nonblocking", r == 0, r);
    r = scarlet_unikernel_linux_read((usize)fds[0], (usize)block, 1);
    check("empty pipe read", r == -EAGAIN, r);
    for (int i = 0; i < 1024; i++) {
        r = scarlet_unikernel_linux_write((usize)fds[1], (usize)block, PAGE);
        if (failed(r)) {
            break;
        }
    }
    check("full pipe write", r == -EAGAIN, r);
    scarlet_unikernel_linux_close((usize)fds[0]);
    scarlet_unikernel_linux_close((usize)fds[1]);

    /* A program that polls and never waits must still see a timer expire. */
    long timer = scarlet_unikernel_linux_timerfd_create(CLOCK_MONOTONIC, 04000);
    struct timespec setting[2] = { { 0, 0 }, { 0, 20 * 1000 * 1000 } };
    unsigned long expirations = 0;
    scarlet_unikernel_linux_timerfd_settime((usize)timer, 0, (usize)setting, 0);
    r = scarlet_unikernel_linux_read((usize)timer, (usize)&expirations, 8);
    check("timerfd not yet expired", r == -EAGAIN, r);
    long deadline = now_ns() + 500 * 1000 * 1000;
    while (r == -EAGAIN && now_ns() < deadline) {
        r = scarlet_unikernel_linux_read((usize)timer, (usize)&expirations, 8);
    }
    check("polled timerfd expires", r == 8 && expirations == 1, r);
    scarlet_unikernel_linux_close((usize)timer);
}

static void check_identity(void) {
    long r = scarlet_unikernel_linux_getpid();
    check("getpid", r == 1, r);
    char name[6 * 65] = { 0 };
    r = scarlet_unikernel_linux_uname((usize)name);
    check("uname", r == 0 && name[0] == 'L', r);
    unsigned char random[16] = { 0 };
    int any = 0;
    r = scarlet_unikernel_linux_getrandom((usize)random, sizeof random, 0);
    for (usize i = 0; i < sizeof random; i++) {
        any |= random[i];
    }
    check("getrandom", r == 16 && any != 0, r);
    /* pid 0 names the application itself; it may run on the boot CPU. */
    unsigned long mask = 0;
    r = scarlet_unikernel_linux_sched_getaffinity(0, sizeof mask, (usize)&mask);
    check("sched_getaffinity", r > 0 && (mask & 1) != 0, r);
}

int check_entries(void) {
    check_memory();
    check_untouched_output();
    check_stdin();
    check_waiting();
    check_untouched_waiting();
    check_events();
    check_nonblocking();
    check_identity();
    return failures;
}
