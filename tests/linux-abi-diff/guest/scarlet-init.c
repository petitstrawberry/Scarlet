/* PID 1 of the Scarlet guest: a native program that gives the runner what an
 * ordinary Linux process has, an execution environment with a Linux view, and
 * becomes it. Only an environment may start other programs; see
 * docs/abi/execution-environments.md, "In-tree boot policy".
 *
 * The runner's view is the archive under a writable layer, as Linux's root. */

typedef unsigned long u64;
typedef unsigned int u32;

enum {
    VIEW_CREATE = 520,
    VIEW_CURRENT = 521,
    VIEW_OPEN = 523,
    VIEW_MOUNT = 524,
    VIEW_OVERLAY = 526,
    ENVIRONMENT_CREATE = 1300,
    ENVIRONMENT_SET_ROOT = 1301,
    ENVIRONMENT_SEAL = 1303,
    ENVIRONMENT_EXEC = 1307,
};

#if defined(__aarch64__)
#define ABI_NAME "linux-aarch64"
static long call(long number, long a, long b, long c, long d)
{
    register long x8 __asm__("x8") = number;
    register long x0 __asm__("x0") = a;
    register long x1 __asm__("x1") = b;
    register long x2 __asm__("x2") = c;
    register long x3 __asm__("x3") = d;
    __asm__ volatile("svc #0" : "+r"(x0) : "r"(x8), "r"(x1), "r"(x2), "r"(x3) : "memory", "cc");
    return x0;
}
__asm__(".globl _start\n_start:\n mov x29, xzr\n b start\n");
#else
#error "no native call sequence for this architecture"
#endif

/* EnvironmentExec, docs/abi/execution-environments.md "Syscall records". */
struct launch {
    u32 size, flags;
    const char *const *argv;
    const char *const *envp;
    const char *cwd;
    const void *handles;
    u64 handle_count;
};

/* Without a console the only report of a failure is where init stops. */
static long check(long result)
{
    if (result == -1)
        __builtin_trap();
    return result;
}

__attribute__((used, noreturn)) void start(void)
{
    static const char *const argv[] = { "/runner", 0 };
    static const char *const envp[] = { 0 };
    struct launch launch = { sizeof(launch), 0, argv, envp, "/", 0, 0 };

    long archive = check(call(VIEW_CURRENT, 1, 0, 0, 0));
    long layer = check(call(VIEW_CREATE, (long)"tmpfs", 0, 0, 0));
    long view = check(call(VIEW_OVERLAY, archive, (long)"/", layer, (long)"/"));
    check(call(VIEW_MOUNT, view, (long)"/dev", (long)"devfs", 0));
    long environment = check(call(ENVIRONMENT_CREATE, 0, 0, 0, 0));
    check(call(ENVIRONMENT_SET_ROOT, environment, (long)ABI_NAME, view, 0));
    check(call(ENVIRONMENT_SEAL, environment, 0, 0, 0));
    long runner = check(call(VIEW_OPEN, view, (long)"/runner", 0, 0));
    check(call(ENVIRONMENT_EXEC, environment, runner, (long)&launch, (long)ABI_NAME));
    __builtin_trap();
}
