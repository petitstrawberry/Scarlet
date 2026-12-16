/*
 * The smallest program in a Scarlet unikernel: no C library, only the two
 * kernel entries it calls. The QEMU virt hello-nolibc projects link it, which
 * shows what the kernel alone adds to an image.
 */
#include "scarlet_unikernel_linux.h"

_Noreturn void scarlet_unikernel_start_c(void) {
    static const char message[] = "Hello from C on Scarlet\n";
    scarlet_unikernel_linux_write(1, (usize)message, sizeof(message) - 1);
    scarlet_unikernel_linux_exit_group(0);
}
