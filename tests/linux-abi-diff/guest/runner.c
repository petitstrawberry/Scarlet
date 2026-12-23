/* PID 1 of both guests: runs every case and reports over the console.
 *
 * Each record is one line, "@A <kind> <case> ... *<checksum>". The host drops
 * lines that kernel messages have cut, and runs those cases again. Programs
 * report after every call, so a crash or a hang keeps what came before it. */
#include "runner.h"

#define REPORT_FD 1000
#define LINE_BYTES 512

static int case_index;
static volatile int signal_counts[65];

void *memset(void *d, int v, u64 n)
{
    volatile u8 *p = d;
    while (n--)
        *p++ = (u8)v;
    return d;
}
void *memcpy(void *d, const void *s, u64 n)
{
    volatile u8 *p = d;
    const u8 *q = s;
    while (n--)
        *p++ = *q++;
    return d;
}

/* ---- records ---- */
struct line {
    char text[LINE_BYTES * 2 + 128];
    int length;
};
static void add_char(struct line *l, char c)
{
    l->text[l->length++] = c;
}
static void add_text(struct line *l, const char *s)
{
    while (*s)
        add_char(l, *s++);
}
static void add_number(struct line *l, long value)
{
    char digits[24];
    int n = 0;
    u64 v = value < 0 ? -(u64)value : (u64)value;
    add_char(l, ' ');
    if (value < 0)
        add_char(l, '-');
    do
        digits[n++] = (char)('0' + v % 10);
    while (v /= 10);
    while (n)
        add_char(l, digits[--n]);
}
static void add_hex(struct line *l, const u8 *data, u64 n)
{
    add_char(l, ' ');
    if (!n)
        add_char(l, '-');
    while (n--) {
        add_char(l, "0123456789abcdef"[*data >> 4]);
        add_char(l, "0123456789abcdef"[*data++ & 15]);
    }
}
static void begin(struct line *l, const char *kind)
{
    l->length = 0;
    add_text(l, "\n@A ");
    add_text(l, kind);
}
static void send(struct line *l)
{
    u32 sum = 0;
    int at = 0;
    for (int i = 4; i < l->length; i++)
        sum = (sum * 31 + (u8)l->text[i]) & 0xffffff;
    add_text(l, " *");
    add_number(l, sum);
    add_char(l, '\n');
    while (at < l->length) {
        long n = SYS(__NR_write, REPORT_FD, l->text + at, l->length - at, 0, 0, 0);
        if (n <= 0)
            break;
        at += (int)n;
    }
}
static void report(const char *kind, int count, long a, long b, long c)
{
    struct line l;
    begin(&l, kind);
    if (count > 0)
        add_number(&l, a);
    if (count > 1)
        add_number(&l, b);
    if (count > 2)
        add_number(&l, c);
    send(&l);
}
static void report_data(const char *kind, long a, long b, const u8 *data, u64 length)
{
    u64 at = 0;
    do {
        struct line l;
        u64 n = length - at > LINE_BYTES ? LINE_BYTES : length - at;
        begin(&l, kind);
        add_number(&l, case_index);
        add_number(&l, a);
        add_number(&l, b);
        add_number(&l, (long)at);
        add_hex(&l, data + at, n);
        send(&l);
        at += n;
    } while (at < length);
}

/* ---- calls made by generated programs ---- */
long note(int index, long value)
{
    report("R", 3, case_index, index, value);
    return value;
}
long step(int index, long nr, long a, long b, long c, long d, long e, long f)
{
    return note(index, raw6(nr, a, b, c, d, e, f));
}
void dump(int index, int buffer, const void *data, u64 length)
{
    report_data("D", index, buffer, data, length);
}
void put(u8 *at, u64 value, int size)
{
    for (int i = 0; i < size; i++)
        at[i] = (u8)(value >> (8 * i));
}
u64 get(const u8 *at, int size)
{
    u64 value = 0;
    for (int i = 0; i < size; i++)
        value |= (u64)at[i] << (8 * i);
    return value;
}

static long do_fork(void)
{
    return SYS(__NR_clone, SIGCHLD, 0, 0, 0, 0, 0);
}
__attribute__((noreturn)) static void leave(long code)
{
    for (;;)
        SYS(__NR_exit_group, code, 0, 0, 0, 0, 0);
}
static void sleep_ms(long ms)
{
    long ts[2] = { ms / 1000, ms % 1000 * 1000000 };
    SYS(__NR_nanosleep, ts, 0, 0, 0, 0, 0);
}
long x_sleep_ms(long ms)
{
    sleep_ms(ms);
    return 0;
}
long x_fork_exit(long code)
{
    long pid = do_fork();
    if (pid == 0)
        leave(code);
    return pid;
}
long x_fork_pause(void)
{
    long pid = do_fork();
    if (pid == 0) {
        for (int i = 0; i < 100; i++)
            sleep_ms(100);
        leave(99);
    }
    return pid;
}
long x_fork_kill(long signal)
{
    long pid = do_fork();
    if (pid == 0) {
        SYS(__NR_kill, SYS(__NR_getpid, 0, 0, 0, 0, 0, 0), signal, 0, 0, 0, 0);
        leave(98);
    }
    return pid;
}
static void count_signal(int signal)
{
    if (signal > 0 && signal < 65)
        signal_counts[signal]++;
}
#ifdef __aarch64__
__asm__(".globl restore_rt\nrestore_rt:\n mov x8, #139\n svc #0\n");
extern void restore_rt(void);
#endif
struct action {
    void *handler;
    u64 flags;
#ifdef __aarch64__
    void *restorer;
#endif
    u64 mask;
};
long x_handler(long signal, long flags)
{
    struct action act = { 0 };
    act.handler = (void *)count_signal;
    act.flags = (u64)flags;
#ifdef __aarch64__
    act.flags |= SA_RESTORER;
    act.restorer = (void *)restore_rt;
#endif
    return SYS(__NR_rt_sigaction, signal, &act, 0, 8, 0, 0);
}
long x_sigcount(long signal)
{
    return signal_counts[signal];
}
long x_load(long address)
{
    return *(volatile int *)address;
}
long x_store(long address, long value)
{
    *(volatile int *)address = (int)value;
    return 0;
}

/* ---- running cases ---- */
static char *put_number(char *p, int value)
{
    char digits[12];
    int n = 0;
    do
        digits[n++] = (char)('0' + value % 10);
    while (value /= 10);
    while (n)
        *p++ = digits[--n];
    *p = 0;
    return p;
}
/* An empty directory of the case's own, a session of its own, umask 022. */
static void enter_sandbox(void)
{
    char path[32] = "/tmp/w";
    put_number(path + 6, case_index);
    SYS(__NR_setsid, 0, 0, 0, 0, 0, 0);
    SYS(__NR_umask, 0, 0, 0, 0, 0, 0);
    SYS(__NR_mkdirat, AT_FDCWD, path, 0755, 0, 0, 0);
    SYS(__NR_chdir, path, 0, 0, 0, 0, 0);
    SYS(__NR_umask, 022, 0, 0, 0, 0, 0);
}
static void drain(long pipe, u64 *total)
{
    u8 data[LINE_BYTES];
    while (pipe >= 0 && *total < 262144) {
        long n = SYS(__NR_read, pipe, data, sizeof(data), 0, 0, 0);
        if (n <= 0)
            break;
        report_data("S", (long)*total, 0, data, (u64)n);
        *total += (u64)n;
    }
}
/* Wait status, or -1 on timeout, -2 when the child cannot even be reaped. */
static long wait_case(long pid, int timeout_ms, long pipe)
{
    u64 total = 0;
    int waited = 0;
    int pause = 1;
    for (;;) {
        int status = 0;
        long got = SYS(__NR_wait4, pid, &status, WNOHANG, 0, 0, 0);
        drain(pipe, &total);
        if (got == pid)
            return (long)(status & 0xffff);
        if (got < 0 && got != ERR(EINTR))
            return -2;
        if (waited >= timeout_ms)
            break;
        sleep_ms(pause);
        waited += pause;
        if (pause < 10)
            pause++;
    }
    SYS(__NR_kill, -pid, SIGKILL, 0, 0, 0, 0);
    SYS(__NR_kill, pid, SIGKILL, 0, 0, 0, 0);
    for (int i = 0; i < 50; i++) {
        int status = 0;
        if (SYS(__NR_wait4, pid, &status, WNOHANG, 0, 0, 0) == pid)
            return -1;
        sleep_ms(10);
    }
    return -2;
}
/* ---- recording a program's calls (on Linux; Scarlet has no ptrace) ---- */
#if defined(__aarch64__)
#define REG_COUNT 34
#define REG_NUMBER 8
#define REG_ARG0 0
#else
#define REG_COUNT 32
#define REG_NUMBER 17
#define REG_ARG0 10
#endif
#define TRACE_LIMIT 600
#define TRACE_BYTES 256

static int read_registers(long pid, u64 *regs)
{
    u64 iov[2] = { (u64)regs, REG_COUNT * 8 };
    return SYS(__NR_ptrace, PTRACE_GETREGSET, pid, 1, iov, 0, 0) == 0;
}
static void record_entry(long pid, int sequence, const u64 *regs)
{
    struct line l;
    begin(&l, "T");
    add_number(&l, case_index);
    add_number(&l, sequence);
    add_number(&l, (long)regs[REG_NUMBER]);
    for (int i = 0; i < 6; i++)
        add_number(&l, (long)regs[REG_ARG0 + i]);
    send(&l);
    for (int i = 0; i < 6; i++) {
        u8 data[TRACE_BYTES];
        u64 address = regs[REG_ARG0 + i];
        /* No further than the page, which is all that is known to be mapped. */
        u64 length = 4096 - (address & 4095);
        if (length > TRACE_BYTES)
            length = TRACE_BYTES;
        u64 local[2] = { (u64)data, length }, remote[2] = { address, length };
        long n = SYS(__NR_process_vm_readv, pid, local, 1, remote, 1, 0);
        if (n > 0)
            report_data("M", sequence, i, data, (u64)n);
    }
}
static long trace_case(long pid, int timeout_ms, long pipe)
{
    u64 total = 0;
    int waited = 0, idle = 0, sequence = 0, inside = 0, started = 0;
    while (waited < timeout_ms) {
        int status = 0;
        long got = SYS(__NR_wait4, pid, &status, WNOHANG, 0, 0, 0);
        drain(pipe, &total);
        if (got == 0) {
            if (++idle > 200) {
                sleep_ms(1);
                waited++;
            }
            continue;
        }
        idle = 0;
        if (got < 0)
            return -2;
        if ((status & 0xff) != 0x7f)
            return status & 0xffff;
        int signal = (status >> 8) & 0xff;
        long deliver = 0;
        if (!started) {
            SYS(__NR_ptrace, PTRACE_SETOPTIONS, pid, 0, PTRACE_O_TRACESYSGOOD | PTRACE_O_TRACEEXEC,
                0, 0);
            started = 1;
        } else if (signal == (SIGTRAP | 0x80)) {
            u64 regs[REG_COUNT];
            if (sequence < TRACE_LIMIT && read_registers(pid, regs)) {
                if (!inside)
                    record_entry(pid, sequence, regs);
                else
                    report("U", 3, case_index, sequence++, (long)regs[REG_ARG0]);
            }
            inside = !inside;
        } else if (signal != SIGTRAP) {
            deliver = signal;
        }
        SYS(__NR_ptrace, PTRACE_SYSCALL, pid, 0, deliver, 0, 0);
    }
    SYS(__NR_kill, pid, SIGKILL, 0, 0, 0, 0);
    return wait_case(pid, 100, pipe) == -2 ? -2 : -1;
}
static void reap(void)
{
    int status;
    for (int i = 0; i < 64; i++)
        if (SYS(__NR_wait4, -1, &status, WNOHANG, 0, 0, 0) <= 0)
            break;
}
static void finish(long status, long pid)
{
    if (pid > 0)
        SYS(__NR_kill, -pid, SIGKILL, 0, 0, 0, 0);
    reap();
    report("E", 2, case_index, status, 0);
}
static void run_program(const struct program *program)
{
    report("B", 1, case_index, 0, 0);
    long pid = do_fork();
    if (pid == 0) {
        enter_sandbox();
        for (int fd = 0; fd < 3; fd++) {
            SYS(__NR_close, fd, 0, 0, 0, 0, 0);
            SYS(__NR_openat, AT_FDCWD, "/tmp/empty", O_RDWR | O_CREAT | O_TRUNC, 0600, 0, 0);
        }
        program->run();
        leave(0);
    }
    finish(pid < 0 ? -3 : wait_case(pid, program->timeout_ms, -1), pid);
}

static void run_command(const struct command *command)
{
    static const char *const env[] = {
        "PATH=/bin:/usr/bin:/ltp", "HOME=/tmp", "LANG=C", "TZ=UTC", "TMPDIR=/tmp",
        "LTP_TIMEOUT_MUL=1", "LTP_COLORIZE_OUTPUT=0", 0
    };
    int fds[2] = { -1, -1 };
    report("B", 1, case_index, 0, 0);
    if (SYS(__NR_pipe2, fds, 0, 0, 0, 0, 0) < 0) {
        finish(-3, 0);
        return;
    }
    SYS(__NR_fcntl, fds[0], F_SETFL, O_NONBLOCK, 0, 0, 0);
    long pid = do_fork();
    if (pid == 0) {
        enter_sandbox();
        SYS(__NR_close, 0, 0, 0, 0, 0, 0);
        SYS(__NR_openat, AT_FDCWD, "/tmp/empty", O_RDWR | O_CREAT, 0600, 0, 0);
        SYS(__NR_dup3, fds[1], 1, 0, 0, 0, 0);
        SYS(__NR_dup3, fds[1], 2, 0, 0, 0, 0);
        SYS(__NR_close, fds[0], 0, 0, 0, 0, 0);
        SYS(__NR_close, fds[1], 0, 0, 0, 0, 0);
        SYS(__NR_fcntl, REPORT_FD, F_SETFD, FD_CLOEXEC, 0, 0, 0);
        if (command->trace) {
            SYS(__NR_ptrace, PTRACE_TRACEME, 0, 0, 0, 0, 0);
            SYS(__NR_kill, SYS(__NR_getpid, 0, 0, 0, 0, 0, 0), SIGSTOP, 0, 0, 0, 0);
        }
        leave(200 - SYS(__NR_execve, command->argv[0], command->argv, env, 0, 0, 0));
    }
    SYS(__NR_close, fds[1], 0, 0, 0, 0, 0);
    finish(pid < 0           ? -3
           : command->trace ? trace_case(pid, command->timeout_ms, fds[0])
                            : wait_case(pid, command->timeout_ms, fds[0]),
           pid);
    SYS(__NR_close, fds[0], 0, 0, 0, 0, 0);
}

/* ---- start-up ---- */
static long open_console(void)
{
    /* tty0 is the serial terminal on Scarlet and the video one on Linux. */
    static const char *const names[] = { "/dev/ttyAMA0", "/dev/ttyS0", "/dev/tty0" };
    SYS(__NR_mount, "devtmpfs", "/dev", "devtmpfs", 0, 0, 0);
    for (u32 i = 0; i < sizeof(names) / sizeof(names[0]); i++) {
        long fd = SYS(__NR_openat, AT_FDCWD, names[i], O_RDWR | O_NOCTTY, 0, 0, 0);
        if (fd >= 0)
            return fd;
    }
    return -1;
}
static int read_start(void)
{
    char text[16] = { 0 };
    int value = 0;
    long fd = SYS(__NR_openat, AT_FDCWD, "/start", O_RDONLY, 0, 0, 0);
    if (fd >= 0) {
        SYS(__NR_read, fd, text, sizeof(text) - 1, 0, 0, 0);
        SYS(__NR_close, fd, 0, 0, 0, 0, 0);
    }
    for (char *p = text; *p >= '0' && *p <= '9'; p++)
        value = value * 10 + *p - '0';
    return value;
}
__attribute__((used, noreturn)) static void guest_main(void)
{
    SYS(__NR_mount, "tmpfs", "/tmp", "tmpfs", 0, "mode=1777", 0);
    long console = open_console();
    if (console >= 0)
        SYS(__NR_dup3, console, REPORT_FD, 0, 0, 0, 0);
    /* Linux starts init with a console on 0 to 2, Scarlet with nothing. */
    for (int fd = 0; fd < 64; fd++)
        SYS(__NR_close, fd, 0, 0, 0, 0, 0);
    for (int fd = 0; fd < 3; fd++)
        SYS(__NR_openat, AT_FDCWD, "/tmp/empty", O_RDWR | O_CREAT, 0600, 0, 0);
    SYS(__NR_mount, "proc", "/proc", "proc", 0, 0, 0);
    SYS(__NR_mount, "sysfs", "/sys", "sysfs", 0, 0, 0);
    SYS(__NR_mkdirat, AT_FDCWD, "/dev/shm", 01777, 0, 0, 0);
    SYS(__NR_mount, "tmpfs", "/dev/shm", "tmpfs", 0, "mode=1777", 0);
    report("H", 2, program_count, command_count, 0);
    for (case_index = read_start(); case_index < program_count + command_count; case_index++) {
        if (case_index < program_count)
            run_program(&programs[case_index]);
        else
            run_command(&commands[case_index - program_count]);
    }
    report("Z", 1, case_index, 0, 0);
    for (;;)
        sleep_ms(1000);
}
#if defined(__aarch64__)
__asm__(".globl _start\n_start:\n mov x29, xzr\n mov x0, sp\n and sp, x0, #-16\n b guest_entry\n");
#else
__asm__(".globl _start\n_start:\n andi sp, sp, -16\n j guest_entry\n");
#endif
__attribute__((used, noreturn)) void guest_entry(void)
{
    guest_main();
}
