/*
 * Start a musl program from a Scarlet unikernel BSP.
 *
 * musl's own _start reads the arguments, environment and auxiliary vector that
 * an ELF loader leaves on the stack. Here there is no loader, so this builds
 * the same block and enters __libc_start_main, which sets up the thread
 * pointer, runs constructors, calls main and exits with its result.
 */
#include <elf.h>
#include <limits.h>
#include <stddef.h>

#include "scarlet_unikernel_linux.h"

extern int main();
extern int __libc_start_main(int (*)(), int, char **, void (*)(void),
                             void (*)(void), void (*)(void));

/* The TLS template, from the BSP's linker script. */
extern char __TLS_START[], __TLS_DATA_END[], __TLS_END[];
#define TLS_ALIGN 16 /* asserted by the linker script */

_Noreturn void scarlet_unikernel_start_musl(void) {
    static unsigned char random[16];
    static Elf64_Phdr tls;
    static char name[] = "app";

    scarlet_unikernel_linux_getrandom((usize)random, sizeof(random), 0);
    tls = (Elf64_Phdr){
        .p_type = PT_TLS,
        .p_vaddr = (Elf64_Addr)__TLS_START,
        .p_filesz = (size_t)(__TLS_DATA_END - __TLS_START),
        .p_memsz = (size_t)(__TLS_END - __TLS_START),
        .p_align = TLS_ALIGN,
    };

    /* musl keeps pointers into this block for the life of the program. */
    static size_t block[16];
    size_t i = 0;
    block[i++] = (size_t)name; /* argv */
    block[i++] = 0;
    block[i++] = 0; /* empty environment */
    block[i++] = AT_PAGESZ;
    block[i++] = 4096;
    block[i++] = AT_RANDOM;
    block[i++] = (size_t)random;
    block[i++] = AT_PHDR;
    block[i++] = (size_t)&tls;
    block[i++] = AT_PHENT;
    block[i++] = sizeof(tls);
    block[i++] = AT_PHNUM;
    block[i++] = 1;
    block[i++] = AT_NULL;
    block[i++] = 0;

    __libc_start_main(main, 1, (char **)block, 0, 0, 0);
    __builtin_unreachable();
}
