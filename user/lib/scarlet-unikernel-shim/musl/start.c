/*
 * Start a musl program from a Scarlet unikernel BSP.
 *
 * musl's own _start reads the arguments, environment and auxiliary vector that
 * an ELF loader leaves on the stack. Here there is no loader, so this builds
 * the same block and enters __libc_start_main, which sets up the thread
 * pointer, runs constructors, calls main and exits with its result.
 *
 * The arguments and environment come from the boot command line, read the way
 * Linux reads it for init: words after "--" are arguments, and words of the
 * form NAME=value before it are environment variables. Words are separated by
 * spaces; there is no quoting.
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

#define CMDLINE_MAX 1024
#define WORDS_MAX 32 /* arguments, and as many environment variables */

/* Split the command line in place. Returns the number of arguments, argv[0]
 * included; envp is terminated by a null pointer. */
static int split_cmdline(char *line, char **argv, char **envp) {
    int argc = 1, envc = 0, arguments = 0;
    char *p = line;
    while (*p) {
        while (*p == ' ')
            *p++ = 0;
        if (!*p)
            break;
        char *word = p;
        int assignment = 0;
        while (*p && *p != ' ') {
            if (*p == '=' && p != word)
                assignment = 1;
            p++;
        }
        /* The loop above ends the word when it clears the next space. */
        int last = !*p;
        *p = 0;
        if (arguments) {
            if (argc < WORDS_MAX)
                argv[argc++] = word;
        } else if (word[0] == '-' && word[1] == '-' && !word[2]) {
            arguments = 1;
        } else if (assignment && envc < WORDS_MAX) {
            envp[envc++] = word;
        }
        if (last)
            break;
        p++;
    }
    envp[envc] = 0;
    return argc;
}

_Noreturn void scarlet_unikernel_start_c(void) {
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

    static char cmdline[CMDLINE_MAX];
    static char *argv[WORDS_MAX], *envp[WORDS_MAX + 1];
    scarlet_unikernel_cmdline(cmdline, sizeof(cmdline));
    argv[0] = name;
    int argc = split_cmdline(cmdline, argv, envp);

    /* musl keeps pointers into this block for the life of the program. */
    static size_t block[2 * WORDS_MAX + 16];
    size_t i = 0;
    for (int k = 0; k < argc; k++)
        block[i++] = (size_t)argv[k];
    block[i++] = 0;
    for (int k = 0; envp[k]; k++)
        block[i++] = (size_t)envp[k];
    block[i++] = 0;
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

    __libc_start_main(main, argc, (char **)block, 0, 0, 0);
    __builtin_unreachable();
}
