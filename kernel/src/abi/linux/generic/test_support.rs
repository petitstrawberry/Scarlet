//! User instruction memory for tests that enter syscall handlers directly.
//!
//! Kept as a Linux-module path for existing Linux ABI tests; the shared
//! implementation lives in the test harness so ABI-independent tests do not
//! depend on the optional Linux ABI.
pub(crate) use crate::test::syscall_frame;
