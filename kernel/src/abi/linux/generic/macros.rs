/// Define the Linux syscall table, its trap dispatcher, and (when a `direct`
/// section is supplied) the unikernel direct-link entries from one definition
/// table.
///
/// The first section is the existing trap table: it declares the `Syscall`
/// enum and the runtime-number trap dispatcher returning `Option<usize>`.
/// Returns `Some(result)` on match, `None` otherwise, enabling two-phase
/// dispatch: common table first, then arch-specific fallback.
///
/// A `; direct { ... }` section adds fast-path entries with trapframe-free
/// handler cores, while `; synthetic { ... }` adds entries that synthesize a
/// `Trapframe` on the stack and call the concrete trap handler directly.
/// Under `feature = "unikernel"` the macro expands each entry into a typed
/// Rust function, an `extern "C"` `scarlet_unikernel_linux_<name>` symbol, and
/// the const-generic and runtime-number dispatch match arms. Using the enum
/// variant as the number source keeps the trap and direct paths from diverging
/// on syscall numbers.
///
/// A `#[cfg(...)]` before a synthetic entry names the component that provides
/// it. Without that component the entry returns `-ENOSYS` and links none of the
/// handler.
///
/// Handlers with a trapframe-free core stay in `direct`; handlers whose only
/// frame use is argument/return passing live in `synthetic`, including ones
/// that block, because the scheduler saves the caller on its kernel stack.
/// Handlers that create or rewrite a register context (clone, execve,
/// sigreturn) are intentionally absent. An entry can only name a variant that
/// exists in the trap table.
macro_rules! syscall_table {
    (
        $handler_name:ident,
        $( $name:ident = $num:expr => $func:expr ),* $(,)?
    ) => {
        #[allow(dead_code)]
        #[derive(Debug)]
        pub enum Syscall {
            $(
                $name = $num,
            )*
        }

        pub fn $handler_name(abi: &mut crate::abi::linux::generic::LinuxAbi, trapframe: &mut crate::arch::Trapframe, syscall_number: usize) -> Option<usize> {
            match syscall_number {
                $(
                    $num => Some($func(abi, trapframe)),
                )*
                _ => None,
            }
        }
    };
    (
        $handler_name:ident,
        $( $name:ident = $num:expr => $func:expr ),* $(,)?
        ;
        direct {
            $(
                $variant:ident => $rust_name:ident = $c_name:ident {
                    $(
                        $arg_name:ident : $arg_ty:ty = $arg_index:tt
                    ),* $(,)?
                } -> $ret:ty = $body:expr;
            )*
        }
        ;
        synthetic {
            $(
                $(#[cfg($s_cfg:meta)])?
                $s_variant:ident => $s_rust_name:ident = $s_c_name:ident {
                    $(
                        $s_arg_name:ident : $s_arg_ty:ty = $s_arg_index:tt
                    ),* $(,)?
                } -> $s_ret:ty = $s_handler:path;
            )*
        }
    ) => {
        #[allow(dead_code)]
        #[derive(Debug)]
        pub enum Syscall {
            $(
                $name = $num,
            )*
        }

        pub fn $handler_name(abi: &mut crate::abi::linux::generic::LinuxAbi, trapframe: &mut crate::arch::Trapframe, syscall_number: usize) -> Option<usize> {
            match syscall_number {
                $(
                    $num => Some($func(abi, trapframe)),
                )*
                _ => None,
            }
        }

        #[cfg(feature = "unikernel")]
        pub(crate) mod direct_generated {
            $(
                #[allow(non_upper_case_globals)]
                const $variant: usize = crate::abi::linux::generic::Syscall::$variant as usize;
            )*

            $(
                /// Typed direct-link entry generated from the Linux syscall
                /// definition table in `generic/mod.rs`.
                #[inline]
                pub fn $rust_name($($arg_name: $arg_ty),*) -> $ret {
                    $body
                }

                /// C-ABI direct-link symbol generated from the same entry.
                #[unsafe(no_mangle)]
                pub unsafe extern "C" fn $c_name($($arg_name: $arg_ty),*) -> $ret {
                    $rust_name($($arg_name),*)
                }
            )*

            $(
                #[allow(non_upper_case_globals)]
                const $s_variant: usize = crate::abi::linux::generic::Syscall::$s_variant as usize;

                /// Typed synthetic-trapframe entry generated from a concrete
                /// trap handler. The handler receives a stack-local frame
                /// containing the syscall arguments; the return value is the
                /// handler result.
                #[cfg(all($($s_cfg)?))]
                #[inline]
                pub fn $s_rust_name($($s_arg_name: $s_arg_ty),*) -> $s_ret {
                    let mut args = [0usize; 6];
                    $( args[$s_arg_index] = $s_arg_name as usize; )*
                    crate::abi::linux::generic::direct::invoke_synthetic(
                        |abi, trapframe| $s_handler(abi, trapframe),
                        $s_variant,
                        args,
                    )
                }

                /// The entry of a component this image leaves out. Linking
                /// it keeps none of the handler's code.
                #[cfg(not(all($($s_cfg)?)))]
                #[inline]
                pub fn $s_rust_name($($s_arg_name: $s_arg_ty),*) -> $s_ret {
                    $( let _ = $s_arg_name; )*
                    crate::abi::linux::generic::direct::missing_component($s_variant)
                }

                /// C-ABI direct-link symbol generated from the same handler.
                #[unsafe(no_mangle)]
                pub unsafe extern "C" fn $s_c_name($($s_arg_name: $s_arg_ty),*) -> $s_ret {
                    $s_rust_name($($s_arg_name),*)
                }
            )*

            /// Compile-time syscall entry. The const number is folded at
            /// monomorphization to a direct typed handler call.
            #[inline]
            pub fn syscall_const<const NUMBER: usize>(args: [usize; 6]) -> isize {
                match NUMBER {
                    $(
                        $variant => {
                            $rust_name($(args[$arg_index] as $arg_ty),*)
                        }
                    )*
                    $(
                        $s_variant => {
                            $s_rust_name($(args[$s_arg_index] as $s_arg_ty),*)
                        }
                    )*
                    _ => crate::abi::linux::generic::direct::enosys(),
                }
            }
        }
    };
}
