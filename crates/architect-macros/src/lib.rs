//! The macros behind `architect`. See that crate for what each generates.

use proc_macro::TokenStream;
use syn::parse_macro_input;

mod deps;
mod processor;
mod service;
mod surface;

/// Turn a trait into a service. See the `architect` crate docs.
#[proc_macro_attribute]
pub fn service(attr: TokenStream, item: TokenStream) -> TokenStream {
    let options = match service::parse_options(attr.into()) {
        Ok(options) => options,
        Err(e) => return e.to_compile_error().into(),
    };
    let input = parse_macro_input!(item as syn::ItemTrait);
    service::expand(input, options).unwrap_or_else(|e| e.to_compile_error()).into()
}

/// Turn a struct into a Controller/Processor pair. See `architect::rt`.
#[proc_macro_attribute]
pub fn processor(attr: TokenStream, item: TokenStream) -> TokenStream {
    let input = parse_macro_input!(item as syn::ItemStruct);
    processor::expand(attr.into(), input).unwrap_or_else(|e| e.to_compile_error()).into()
}

/// A struct of service handles: a constructor that takes the
/// implementations, and `Has<Field>` for each field.
#[proc_macro_derive(Deps)]
pub fn deps(item: TokenStream) -> TokenStream {
    let input = parse_macro_input!(item as syn::DeriveInput);
    deps::expand(input).unwrap_or_else(|e| e.to_compile_error()).into()
}
