//! Zircon ABI: the system call interface of Fuchsia programs.
//!
//! Zircon's system call numbers are private to its kernel and vDSO; programs
//! only know the vDSO's symbols. This module therefore ships a vDSO of its own
//! with numbers of its own, both made from one table
//! ([`generic::syscall::SYSCALLS`]), and accepts a call only from that vDSO's
//! code, as Zircon does.
//!
//! [`generic`] is all of it but what depends on the architecture. That is in a
//! module for each architecture, which [`generic`] knows as `arch`.
//!
//! So far a process can write to the debug console and exit. There are no
//! handles, and programs that need `ld.so.1` are identified but not started.
//!
//! A hosted kernel leaves this module out. It takes over the system calls in
//! code that it loads from files, not the ones in a vDSO that it generates.

#[cfg(target_arch = "aarch64")]
mod aarch64;
mod generic;

#[cfg(target_arch = "aarch64")]
use aarch64 as arch;
