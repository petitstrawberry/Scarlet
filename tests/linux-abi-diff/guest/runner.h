/* Freestanding support for the generated differential-test guest.
 *
 * Only kernel UAPI headers are used, so the guest needs neither a static libc
 * nor any syscall that a libc start-up would add. */
#ifndef ABIDIFF_RUNNER_H
#define ABIDIFF_RUNNER_H

#include <asm/ioctls.h>
#include <asm/signal.h>
#include <asm/socket.h>
#include <asm/unistd.h>
#include <linux/capability.h>
#include <linux/close_range.h>
#include <linux/errno.h>
#include <linux/eventfd.h>
#include <linux/eventpoll.h>
#include <linux/falloc.h>
#include <linux/fcntl.h>
#include <linux/fs.h>
#include <linux/futex.h>
#include <linux/in.h>
#include <linux/inotify.h>
#include <linux/limits.h>
#include <linux/membarrier.h>
#include <linux/memfd.h>
#include <linux/mman.h>
#include <linux/openat2.h>
#include <linux/poll.h>
#include <linux/prctl.h>
#include <linux/ptrace.h>
#include <linux/random.h>
#include <linux/resource.h>
#include <linux/sched.h>
#include <linux/signalfd.h>
#include <linux/stat.h>
#include <linux/time.h>
#include <linux/timerfd.h>
#include <linux/un.h>
#include <linux/wait.h>
#include <linux/xattr.h>

/* Values the kernel does not export through UAPI headers. */
#define AF_UNSPEC 0
#define AF_UNIX 1
#define AF_INET 2
#define AF_INET6 10
#define AF_NETLINK 16
#define SOCK_STREAM 1
#define SOCK_DGRAM 2
#define SOCK_RAW 3
#define SOCK_SEQPACKET 5
#define SOCK_CLOEXEC O_CLOEXEC
#define SOCK_NONBLOCK O_NONBLOCK
#define SHUT_RD 0
#define SHUT_WR 1
#define SHUT_RDWR 2
#define MSG_OOB 1
#define MSG_PEEK 2
#define MSG_TRUNC 0x20
#define MSG_DONTWAIT 0x40
#define MSG_WAITALL 0x100
#define MSG_NOSIGNAL 0x4000
#define GRND_ALL (GRND_NONBLOCK | GRND_RANDOM)
#define P_ALL 0
#define P_PID 1
#define P_PGID 2
#define P_PIDFD 3
#define DT_DIR 4
#define DT_REG 8

#define UTIME_NOW ((1l << 30) - 1l)
#define UTIME_OMIT ((1l << 30) - 2l)
#define F_OK 0
#define X_OK 1
#define W_OK 2
#define R_OK 4

typedef unsigned char u8;
typedef unsigned short u16;
typedef unsigned int u32;
typedef unsigned long u64;
typedef long s64;

#if defined(__aarch64__)
static inline long raw6(long nr, long a, long b, long c, long d, long e, long f)
{
    register long x8 __asm__("x8") = nr;
    register long x0 __asm__("x0") = a;
    register long x1 __asm__("x1") = b;
    register long x2 __asm__("x2") = c;
    register long x3 __asm__("x3") = d;
    register long x4 __asm__("x4") = e;
    register long x5 __asm__("x5") = f;
    __asm__ volatile("svc #0" : "+r"(x0)
                     : "r"(x8), "r"(x1), "r"(x2), "r"(x3), "r"(x4), "r"(x5)
                     : "memory", "cc");
    return x0;
}
#elif defined(__riscv) && __riscv_xlen == 64
static inline long raw6(long nr, long a, long b, long c, long d, long e, long f)
{
    register long a7 __asm__("a7") = nr;
    register long a0 __asm__("a0") = a;
    register long a1 __asm__("a1") = b;
    register long a2 __asm__("a2") = c;
    register long a3 __asm__("a3") = d;
    register long a4 __asm__("a4") = e;
    register long a5 __asm__("a5") = f;
    __asm__ volatile("ecall" : "+r"(a0)
                     : "r"(a7), "r"(a1), "r"(a2), "r"(a3), "r"(a4), "r"(a5)
                     : "memory");
    return a0;
}
#else
#error "unsupported guest architecture"
#endif

#define SYS(nr, a, b, c, d, e, f) \
    raw6((nr), (long)(a), (long)(b), (long)(c), (long)(d), (long)(e), (long)(f))
#define ERR(e) ((long)-(e))

void *memset(void *d, int v, u64 n);
void *memcpy(void *d, const void *s, u64 n);

/* Called by the generated programs. */
long step(int index, long nr, long a, long b, long c, long d, long e, long f);
long note(int index, long value);
void dump(int index, int buffer, const void *data, u64 length);
void put(u8 *at, u64 value, int size);
u64 get(const u8 *at, int size);
/* Pseudo calls (`x_*` in a program). */
long x_fork_exit(long code);
long x_fork_pause(void);
long x_fork_kill(long signal);
long x_handler(long signal, long flags);
long x_sigcount(long signal);
long x_load(long address);
long x_store(long address, long value);
long x_sleep_ms(long milliseconds);

struct program {
    const char *name;
    void (*run)(void);
    int timeout_ms;
};
struct command {
    const char *name;
    const char *const *argv;
    int timeout_ms;
    int trace;
};
extern const struct program programs[];
extern const int program_count;
extern const struct command commands[];
extern const int command_count;

#endif
