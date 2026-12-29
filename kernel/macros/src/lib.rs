//! Procedural macros of the Scarlet kernel.
//!
//! They name kernel items through `crate::`, so they work only inside the kernel
//! crate.

use proc_macro::{Delimiter, TokenStream, TokenTree};

/// Implements `CpuBound` for a struct and makes it neither `Send` nor `Sync`,
/// so that no borrow of it can reach another CPU.
///
/// Every field must be `Send`, which is checked at compile time. The struct
/// cannot be generic.
#[proc_macro_derive(CpuBound)]
pub fn derive_cpu_bound(input: TokenStream) -> TokenStream {
    expand_cpu_bound(input).unwrap_or_else(|message| {
        format!("::core::compile_error!({message:?});")
            .parse()
            .unwrap()
    })
}

fn expand_cpu_bound(input: TokenStream) -> Result<TokenStream, &'static str> {
    let mut tokens = input.into_iter();
    // Attributes and the visibility come before the keyword.
    let is_struct = tokens.any(|token| match &token {
        TokenTree::Ident(ident) => ident.to_string() == "struct",
        _ => false,
    });
    if !is_struct {
        return Err("CpuBound can be derived only for a struct");
    }
    let Some(TokenTree::Ident(name)) = tokens.next() else {
        return Err("expected the name of the struct");
    };
    let fields = match tokens.next() {
        Some(TokenTree::Group(group)) if group.delimiter() == Delimiter::Brace => group.to_string(),
        Some(TokenTree::Group(group)) if group.delimiter() == Delimiter::Parenthesis => {
            format!("{group};")
        }
        Some(TokenTree::Punct(punct)) if punct.as_char() == ';' => ";".into(),
        _ => return Err("CpuBound cannot be derived for a generic struct"),
    };

    // `Fields` has the same fields without the negative implementations, so it
    // is `Send` exactly when all of them are.
    format!(
        "impl !::core::marker::Send for {name} {{}}
        impl !::core::marker::Sync for {name} {{}}
        // SAFETY: every field is `Send`, as checked below.
        unsafe impl crate::sync::CpuBound for {name} {{}}
        const _: () = {{
            #[allow(dead_code)]
            struct Fields {fields}
            const fn all_fields_are_send<T: ::core::marker::Send>() {{}}
            all_fields_are_send::<Fields>();
        }};"
    )
    .parse()
    .map_err(|_| "failed to generate the CpuBound implementation")
}
