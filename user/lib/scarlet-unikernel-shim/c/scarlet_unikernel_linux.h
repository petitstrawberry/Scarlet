#ifndef SCARLET_UNIKERNEL_LINUX_H
#define SCARLET_UNIKERNEL_LINUX_H

/*
 * C declarations for the macro-generated direct Linux ABI symbols in
 * kernel/src/abi/linux/generic/direct_generated.rs.  All register-sized
 * arguments and the return value follow the Linux LP64 syscall ABI
 * (long/unsigned long); errors are negative errno values.
 *
 * These symbols are generated from the same syscall definition table as the
 * trap dispatcher.  A patched musl (or another static libc) can call them
 * directly instead of issuing ecall/svc.  The declarations are intentionally
 * limited to the synthetic/fast entry points needed by this tree.
 */

typedef unsigned long scarlet_usize;

/* Fast-path entries (trapframe-free cores). */
long scarlet_unikernel_linux_read(scarlet_usize fd, scarlet_usize buf, scarlet_usize count);
long scarlet_unikernel_linux_write(scarlet_usize fd, scarlet_usize buf, scarlet_usize count);
long scarlet_unikernel_linux_clock_gettime(int clock_id, scarlet_usize timespec);
void scarlet_unikernel_linux_exit_group(int status) __attribute__((noreturn));

/* Synthetic-trapframe entries used by the minimal startup/hello example. */
long scarlet_unikernel_linux_brk(scarlet_usize addr);
long scarlet_unikernel_linux_mmap(scarlet_usize addr, scarlet_usize len,
                                 scarlet_usize prot, scarlet_usize flags,
                                 scarlet_usize fd, scarlet_usize offset);
long scarlet_unikernel_linux_set_tid_address(scarlet_usize tidptr);
long scarlet_unikernel_linux_set_robust_list(scarlet_usize head, scarlet_usize len);
long scarlet_unikernel_linux_rt_sigaction(scarlet_usize sig, scarlet_usize act,
                                         scarlet_usize oldact, scarlet_usize size);
long scarlet_unikernel_linux_rt_sigprocmask(scarlet_usize how, scarlet_usize set,
                                           scarlet_usize oldset, scarlet_usize size);
long scarlet_unikernel_linux_ioctl(scarlet_usize fd, scarlet_usize request,
                                   scarlet_usize arg);
long scarlet_unikernel_linux_writev(scarlet_usize fd, scarlet_usize iov,
                                    scarlet_usize iovcnt);
long scarlet_unikernel_linux_getrandom(scarlet_usize buf, scarlet_usize len,
                                       scarlet_usize flags);

#endif
