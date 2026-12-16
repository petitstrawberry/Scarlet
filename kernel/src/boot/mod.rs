/// RAM and reservations from a boot FDT, for the Linux boot protocol entries.
#[cfg(any(feature = "linux-boot", test))]
pub(crate) mod fdt_memory;

#[cfg(feature = "limine")]
pub mod limine;
