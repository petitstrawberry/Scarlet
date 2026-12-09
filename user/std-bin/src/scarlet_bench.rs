//! Small native micro-benchmarks: raw system calls, file I/O and pure computation.
//! Prints one `name: elapsed_ms` line per test and `BENCH-DONE` at the end.

use std::fs::{self, File};
use std::hint::black_box;
use std::io::{Read, Seek, SeekFrom, Write};
use std::time::Instant;

fn report(name: &str, start: Instant) {
    println!("{name}: {:.3}", start.elapsed().as_secs_f64() * 1000.0);
}

fn main() -> std::io::Result<()> {
    // 1. Null system call: Getpid, issued directly.
    const SYSCALLS: usize = 100_000;
    let start = Instant::now();
    for _ in 0..SYSCALLS {
        black_box(unsafe { scarlet_sys::syscall0(scarlet_sys::Syscall::Getpid) });
    }
    report("getpid_x100k_ms", start);

    // 2. File I/O: small writes, then small reads, on one file.
    const IO_OPS: usize = 20_000;
    const CHUNK: usize = 64;
    let path = "/tmp/scarlet-bench.dat";
    let buf = [0x5au8; CHUNK];
    let start = Instant::now();
    {
        let mut f = File::create(path)?;
        for _ in 0..IO_OPS {
            f.write_all(&buf)?;
        }
    }
    report("write_64b_x20k_ms", start);

    let mut rbuf = [0u8; CHUNK];
    let start = Instant::now();
    {
        let mut f = File::open(path)?;
        f.seek(SeekFrom::Start(0))?;
        for _ in 0..IO_OPS {
            f.read_exact(&mut rbuf)?;
        }
    }
    report("read_64b_x20k_ms", start);
    fs::remove_file(path)?;

    // 3. Pure computation: no system calls inside the loop.
    let start = Instant::now();
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut acc: u64 = 0;
    for i in 0..200_000_000u64 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        acc = acc.wrapping_add(x ^ i);
    }
    black_box(acc);
    report("xorshift_x200m_ms", start);

    println!("BENCH-DONE");
    Ok(())
}
