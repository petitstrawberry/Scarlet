#[macro_export]
macro_rules! late_initcall {
    ($func:ident) => {
        // Unikernel mode does not run initcall sections; explicit init code
        // (such as `direct::init`) is called from `unikernel_entry` instead.
        // Omitting the `#[used]` root keeps driver/ABI registrations from
        // pulling their call graphs into a linked unikernel image.
        #[cfg(not(feature = "unikernel"))]
        #[cfg_attr(
            target_vendor = "apple",
            unsafe(link_section = "__DATA,__sc_init_late")
        )]
        #[cfg_attr(
            any(target_os = "linux", target_os = "scarlet"),
            unsafe(link_section = "sc_init_late")
        )]
        #[cfg_attr(
            not(any(target_os = "linux", target_os = "scarlet", target_vendor = "apple")),
            unsafe(link_section = ".initcall.late")
        )]
        #[used]
        static __LATE_INITCALL__: fn() = $func;
    };
}
