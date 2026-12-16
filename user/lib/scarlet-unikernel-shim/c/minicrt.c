/*
 * Minimal freestanding C runtime used for the offline alternative validation
 * of the musl seam replacement.  This is NOT musl: it provides only the
 * startup syscall sequence, a bump allocator backed by mmap, and a small
 * printf format subset that writes through writev.
 */
#include <stdarg.h>
#include <stddef.h>

typedef unsigned long usize;

extern long scarlet_unikernel_linux_mmap(usize addr, usize len, usize prot,
                                         usize flags, usize fd, usize offset);
extern long scarlet_unikernel_linux_brk(usize addr);
extern long scarlet_unikernel_linux_set_tid_address(usize tidptr);
extern long scarlet_unikernel_linux_set_robust_list(usize head, usize len);
extern long scarlet_unikernel_linux_rt_sigaction(usize sig, usize act,
                                                 usize oldact, usize size);
extern long scarlet_unikernel_linux_rt_sigprocmask(usize how, usize set,
                                                   usize oldset, usize size);
extern long scarlet_unikernel_linux_ioctl(usize fd, usize request, usize arg);
extern long scarlet_unikernel_linux_writev(usize fd, usize iov, usize iovcnt);
extern long scarlet_unikernel_linux_getrandom(usize buf, usize len, usize flags);
extern void scarlet_unikernel_linux_exit_group(int status)
    __attribute__((noreturn));

struct scarlet_iovec {
    const void *iov_base;
    usize iov_len;
};

static void write_all(int fd, const char *data, usize len) {
    while (len != 0) {
        struct scarlet_iovec iov = { data, len };
        long written = scarlet_unikernel_linux_writev((usize)fd, (usize)&iov, 1);
        if (written <= 0) {
            return;
        }
        data += (usize)written;
        len -= (usize)written;
    }
}

static usize append_str(char *out, usize pos, usize cap, const char *text) {
    if (text == 0) {
        text = "(null)";
    }
    while (*text != 0 && pos < cap) {
        out[pos++] = *text++;
    }
    return pos;
}

static usize append_unsigned(char *out, usize pos, usize cap, usize value,
                             unsigned base, int uppercase) {
    char digits[32];
    usize count = 0;
    const char *table = uppercase ? "0123456789ABCDEF" : "0123456789abcdef";
    if (value == 0) {
        digits[count++] = '0';
    }
    while (value != 0) {
        digits[count++] = table[value % base];
        value /= base;
    }
    while (count != 0 && pos < cap) {
        out[pos++] = digits[--count];
    }
    return pos;
}

static usize append_signed(char *out, usize pos, usize cap, long value) {
    if (value < 0) {
        if (pos < cap) {
            out[pos++] = '-';
        }
        return append_unsigned(out, pos, cap, (usize)(-(value + 1)) + 1, 10, 0);
    }
    return append_unsigned(out, pos, cap, (usize)value, 10, 0);
}

int printf(const char *format, ...) {
    char buffer[512];
    usize pos = 0;
    va_list args;
    va_start(args, format);
    while (*format != 0 && pos < sizeof(buffer)) {
        if (*format != '%') {
            buffer[pos++] = *format++;
            continue;
        }
        format++;
        if (*format == 's') {
            pos = append_str(buffer, pos, sizeof(buffer), va_arg(args, const char *));
        } else if (*format == 'd' || *format == 'i') {
            pos = append_signed(buffer, pos, sizeof(buffer), va_arg(args, long));
        } else if (*format == 'u') {
            pos = append_unsigned(buffer, pos, sizeof(buffer), va_arg(args, usize), 10, 0);
        } else if (*format == 'x') {
            pos = append_unsigned(buffer, pos, sizeof(buffer), va_arg(args, usize), 16, 0);
        } else if (*format == 'p') {
            pos = append_str(buffer, pos, sizeof(buffer), "0x");
            pos = append_unsigned(buffer, pos, sizeof(buffer), va_arg(args, usize), 16, 0);
        } else if (*format == 'c') {
            buffer[pos++] = (char)va_arg(args, int);
        } else if (*format == '%') {
            buffer[pos++] = '%';
        } else if (*format != 0) {
            buffer[pos++] = '%';
            buffer[pos++] = *format;
        }
        if (*format != 0) {
            format++;
        }
    }
    va_end(args);
    write_all(1, buffer, pos);
    return (int)pos;
}

static usize heap_cursor;
static usize heap_end;

void *malloc(usize size) {
    size = (size + 15UL) & ~15UL;
    if (size == 0) {
        size = 16;
    }
    if (heap_cursor == 0 || size > heap_end - heap_cursor) {
        const usize chunk = 64 * 1024;
        /* SWI64: PROT_READ|PROT_WRITE, MAP_PRIVATE|MAP_ANONYMOUS */
        long base = scarlet_unikernel_linux_mmap(0, chunk, 3, 0x22, (usize)-1, 0);
        if (base <= 0) {
            return 0;
        }
        heap_cursor = (usize)base;
        heap_end = heap_cursor + chunk;
    }
    void *result = (void *)heap_cursor;
    heap_cursor += size;
    return result;
}

void free(void *pointer) { (void)pointer; }

extern int hello_main(void);

__attribute__((noreturn)) void mini_crt_start(void) {
    static volatile int tid_slot;
    static unsigned long old_mask;
    static unsigned char random_bytes[8];
    static unsigned long winsize[4];

    scarlet_unikernel_linux_set_tid_address((usize)&tid_slot);
    scarlet_unikernel_linux_set_robust_list(0, 24);
    scarlet_unikernel_linux_rt_sigaction(6, 0, 0, 8);
    scarlet_unikernel_linux_rt_sigprocmask(0, 0, (usize)&old_mask, 8);
    scarlet_unikernel_linux_ioctl(1, 0x5413, (usize)winsize);
    scarlet_unikernel_linux_getrandom((usize)random_bytes, sizeof(random_bytes), 0);
    (void)scarlet_unikernel_linux_brk(0);

    int status = hello_main();
    scarlet_unikernel_linux_exit_group(status);
    __builtin_unreachable();
}
