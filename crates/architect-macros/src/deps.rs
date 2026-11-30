//! `#[derive(Deps)]`.

use proc_macro2::TokenStream;
use quote::{ToTokens, format_ident, quote};
use syn::{Data, DeriveInput, Fields, spanned::Spanned};

pub fn expand(input: DeriveInput) -> syn::Result<TokenStream> {
    let Data::Struct(data) = &input.data else {
        return Err(syn::Error::new(input.span(), "`Deps` is derived on a struct with one named field per service handle"));
    };
    let Fields::Named(fields) = &data.fields else {
        return Err(syn::Error::new(data.fields.span(), "`Deps` needs named fields: `library: LibraryRef`"));
    };
    if !input.generics.params.is_empty() {
        return Err(syn::Error::new(input.generics.span(), "a `Deps` struct can't be generic: its fields are service handles, which have no type parameters"));
    }

    let name = &input.ident;
    let vis = &input.vis;
    let mut seen: Vec<(String, &syn::Ident)> = Vec::new();
    let (mut generics, mut args, mut bounds, mut inits, mut has) = (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (n, field) in fields.named.iter().enumerate() {
        let (ident, ty) = (field.ident.as_ref().expect("named"), &field.ty);
        let key = ty.to_token_stream().to_string();
        if let Some((_, first)) = seen.iter().find(|(seen, _)| *seen == key) {
            return Err(syn::Error::new(
                ty.span(),
                format!("`{ident}` and `{first}` hold the same service. `Has<{key}>` could only return one of them: keep one field, or give the second its own service trait"),
            ));
        }
        seen.push((key, ident));

        let generic = format_ident!("__Service{}", n);
        args.push(quote!(#ident: #generic));
        bounds.push(quote!(#ty: ::architect::FromService<#generic>));
        inits.push(quote!(#ident: <#ty as ::architect::FromService<#generic>>::from_service(#ident)));
        generics.push(generic);
        has.push(quote! {
            impl ::architect::Has<#ty> for #name {
                fn get(&self) -> &#ty {
                    &self.#ident
                }
            }
        });
    }

    let doc = format!("Build `{name}` from the implementations themselves. Each is wrapped in its service's handle.");
    Ok(quote! {
        impl #name {
            #[doc = #doc]
            #vis fn new<#(#generics),*>(#(#args),*) -> Self
            where
                #(#bounds),*
            {
                Self { #(#inits),* }
            }
        }

        #(#has)*
    })
}
