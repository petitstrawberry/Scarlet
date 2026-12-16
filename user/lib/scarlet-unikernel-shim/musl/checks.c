/*
 * A C program on musl, linked into a Scarlet unikernel in place of hello.c
 * when the build sets HELLO_CHECKS. It checks the libc API
 * and then the kernel's entries (../c/entries.c), and exits with the number of
 * failed checks.
 */
#include <errno.h>
#include <math.h>
#include <pthread.h>
#include <setjmp.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

int check_entries(void);
#ifdef HELLO_THREADS
int check_threads(void);
#endif
#ifdef HELLO_FILES
int check_files(void);
#endif
#ifdef HELLO_SOCKETS
int check_sockets(void);
#endif

static int failures;
static int constructed;
/* volatile, so that the checks read the thread-local block at run time. */
static _Thread_local volatile int tls_data = 42;
static _Thread_local volatile int tls_zero;

__attribute__((constructor)) static void construct(void) { constructed = 1; }

static void check(const char *name, int ok) {
    failures += !ok;
    printf("%s %s\n", ok ? "ok  " : "FAIL", name);
}

static int by_value(const void *a, const void *b) {
    int x = *(const int *)a, y = *(const int *)b;
    return (x > y) - (x < y);
}

static void at_exit(void) { printf("ok   atexit handler ran\n"); }

static void check_memory(void) {
    char *small = malloc(100);
    char *large = malloc(1 << 20);
    check("malloc", small && large);
    if (!small || !large) {
        return;
    }
    memset(small, 1, 100);
    memset(large, 2, 1 << 20);
    large = realloc(large, 4 << 20);
    check("realloc keeps contents", large && large[0] == 2 && large[(1 << 20) - 1] == 2);
    check("small block untouched", small[0] == 1 && small[99] == 1);
    free(large);
    free(small);

    int ok = 1;
    for (int round = 0; round < 1000; round++) {
        char *p = malloc(16 + round * 7);
        ok &= p != 0;
        free(p);
    }
    check("malloc and free repeated", ok);
}

static void check_format(void) {
    char text[64];
    snprintf(text, sizeof(text), "%d %s %05.2f %Lg", -7, "x", 3.14159, 2.5L);
    check("snprintf", strcmp(text, "-7 x 03.14 2.5") == 0);
    check("strtod", strtod("1.5e3", 0) == 1500.0);
    volatile double two = 2.0;
    check("sqrt", fabs(sqrt(two) - 1.4142135623730951) < 1e-15);
}

static void check_library(void) {
    int values[] = {5, 3, 9, 1};
    qsort(values, 4, sizeof(values[0]), by_value);
    check("qsort", values[0] == 1 && values[1] == 3 && values[2] == 5 && values[3] == 9);

    static jmp_buf target;
    volatile int seen = 0;
    int jumped = setjmp(target);
    if (!jumped) {
        seen = 1;
        longjmp(target, 7);
    }
    check("setjmp and longjmp", jumped == 7 && seen);

    time_t day = 86400;
    struct tm tm;
    check("gmtime_r", gmtime_r(&day, &tm) && tm.tm_year == 70 && tm.tm_mday == 2);
}

static volatile sig_atomic_t signals_seen;
static volatile sig_atomic_t signal_was_blocked;
static sigjmp_buf abort_return;

static void count_signal(int signal) {
    sigset_t blocked;
    sigprocmask(SIG_BLOCK, 0, &blocked);
    signal_was_blocked = sigismember(&blocked, signal);
    signals_seen++;
}

static void describe_signal(int signal, siginfo_t *info, void *context) {
    (void)context;
    if (info && info->si_signo == signal)
        signals_seen += 10;
}

static void leave_abort(int signal) {
    (void)signal;
    siglongjmp(abort_return, 1);
}

/* A signal the program sends itself runs its handler before the call returns. */
static void check_signals(void) {
    signal(SIGUSR1, count_signal);
    signals_seen = 0;
    check("raise calls the handler", raise(SIGUSR1) == 0 && signals_seen == 1);
    check("the signal is blocked in its handler", signal_was_blocked);
    check("kill of the own process", kill(getpid(), SIGUSR1) == 0 && signals_seen == 2);
    check("kill of another process fails", kill(getpid() + 1, SIGUSR1) == -1 && errno == ESRCH);

    sigset_t one, old;
    sigemptyset(&one);
    sigaddset(&one, SIGUSR1);
    sigprocmask(SIG_BLOCK, &one, &old);
    raise(SIGUSR1);
    check("a blocked signal waits", signals_seen == 2);
    sigprocmask(SIG_SETMASK, &old, 0);
    check("unblocking delivers it", signals_seen == 3);

    struct sigaction action = {.sa_sigaction = describe_signal, .sa_flags = SA_SIGINFO};
    sigaction(SIGUSR2, &action, 0);
    signals_seen = 0;
    raise(SIGUSR2);
    check("a handler with signal information", signals_seen == 10);

    signal(SIGUSR2, SIG_IGN);
    check("an ignored signal", raise(SIGUSR2) == 0 && signals_seen == 10);
    signal(SIGUSR1, SIG_DFL);
    signal(SIGUSR2, SIG_DFL);
    check("a signal ignored by default", raise(SIGCHLD) == 0);

    signal(SIGABRT, leave_abort);
    if (!sigsetjmp(abort_return, 1))
        abort();
    check("abort reaches its handler", 1);
    signal(SIGABRT, SIG_DFL);
}

static void check_system(void) {
    errno = 0;
    check("a failed call sets errno", close(99) == -1 && errno == EBADF);

    struct timespec before, after, wait = {0, 20000000};
    check("clock_gettime", clock_gettime(CLOCK_MONOTONIC, &before) == 0);
    tls_zero = 5;
    errno = EDOM;
    int slept = nanosleep(&wait, 0);
    check("nanosleep", slept == 0);
    check("errno survives a wait", errno == EDOM);
    clock_gettime(CLOCK_MONOTONIC, &after);
    long ns = (after.tv_sec - before.tv_sec) * 1000000000L + after.tv_nsec - before.tv_nsec;
    check("nanosleep waited", ns >= wait.tv_nsec);
    check("thread-local data", tls_data == 42 && tls_zero == 5);
}

#ifdef HELLO_THREADS
static pthread_t initial;

/* The rest of the program, after main's thread has ended. */
static void *finish(void *argument) {
    (void)argument;
    check("the initial thread ends first", pthread_join(initial, 0) == 0);
    exit(failures + check_entries());
}
#endif

int main(int argc, char **argv) {
    printf("Hello from musl on Scarlet (%s)\n", argv[0]);
    /* The boot command line "HELLO_ARGUMENTS=2 -- a b" checks itself. */
    const char *expected = getenv("HELLO_ARGUMENTS");
    check("arguments", argc == (expected ? atoi(expected) + 1 : 1) && argv[argc] == 0);
    check("constructor ran", constructed);
    check("thread-local template", tls_data == 42 && tls_zero == 0);
    check_memory();
    check_format();
    check_library();
    check_system();
    check_signals();
    /* The boot command line "HELLO_ABORT=1" ends the checks with SIGABRT's
     * default action: exit status 134. */
    if (getenv("HELLO_ABORT"))
        abort();
#ifdef HELLO_THREADS
    failures += check_threads();
#endif
#ifdef HELLO_FILES
    failures += check_files();
#endif
#ifdef HELLO_SOCKETS
    failures += check_sockets();
#endif
    atexit(at_exit);
#ifdef HELLO_THREADS
    pthread_t last;
    initial = pthread_self();
    if (pthread_create(&last, 0, finish, 0) == 0) {
        pthread_exit(0);
    }
#endif
    return failures + check_entries();
}
