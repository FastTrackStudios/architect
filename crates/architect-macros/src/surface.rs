//! `#[service(surface)]`: a service as an `architect::surface::Surface`.
//!
//! For `trait Library`, `LibrarySurface<T: Library>` lists one op per method
//! (`library.<method>`): its arguments are one object (a struct derived
//! here, borrowed arguments held owned), its answer is the method's (a
//! `Result`'s `Ok`), its error a refusal (`Fault::refused`), its effect
//! `#[read]`, `#[destroys]` or changes. A subscription is an op answered by
//! `subscribe`.

use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::{Attribute, GenericArgument, Ident, PathArguments, Type, spanned::Spanned};

use crate::service::{Kind, Method};

#[derive(Clone, Copy)]
pub enum Effect {
    Reads,
    Changes,
    Destroys,
}

/// Take `#[read]`, `#[destroys]` and `#[surface(skip)]` off a method.
pub fn take_attributes(attrs: &mut Vec<Attribute>) -> syn::Result<(Effect, bool)> {
    let mut effect = Effect::Changes;
    let mut skip = false;
    let mut error = None;
    attrs.retain(|attr| {
        if attr.path().is_ident("read") {
            effect = Effect::Reads;
            false
        } else if attr.path().is_ident("destroys") {
            effect = Effect::Destroys;
            false
        } else if attr.path().is_ident("surface") {
            match attr.parse_args::<Ident>() {
                Ok(ident) if ident == "skip" => skip = true,
                _ => error = Some(syn::Error::new(attr.span(), "the only option is `#[surface(skip)]`")),
            }
            false
        } else {
            true
        }
    });
    match error {
        Some(error) => Err(error),
        None => Ok((effect, skip)),
    }
}

fn snake(name: &Ident) -> String {
    let mut out = String::new();
    for (i, c) in name.to_string().chars().enumerate() {
        if c.is_uppercase() {
            if i > 0 {
                out.push('_');
            }
            out.extend(c.to_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// The owned type an argument is held as, and whether it was borrowed.
fn owned(ty: &Type) -> (Type, bool) {
    match ty {
        Type::Reference(reference) => {
            let inner = &*reference.elem;
            let held: Type = match inner {
                Type::Path(path) if path.path.is_ident("str") => syn::parse_quote!(::std::string::String),
                Type::Slice(slice) => {
                    let item = &slice.elem;
                    syn::parse_quote!(::std::vec::Vec<#item>)
                }
                other => other.clone(),
            };
            (held, true)
        }
        other => (other.clone(), false),
    }
}

/// `Result<A, B>` as `(A, B)`, by its last path segment's name.
fn result_parts(ty: &Type) -> Option<(Type, Type)> {
    let Type::Path(path) = ty else { return None };
    let last = path.path.segments.last()?;
    if last.ident != "Result" {
        return None;
    }
    let PathArguments::AngleBracketed(args) = &last.arguments else { return None };
    let mut types = args.args.iter().filter_map(|arg| match arg {
        GenericArgument::Type(ty) => Some(ty.clone()),
        _ => None,
    });
    Some((types.next()?, types.next()?))
}

fn description(docs: &[Attribute]) -> String {
    docs.iter()
        .filter_map(|attr| match &attr.meta {
            syn::Meta::NameValue(nv) => match &nv.value {
                syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::Str(text), .. }) => Some(text.value().trim().to_owned()),
                _ => None,
            },
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn expand(vis: &syn::Visibility, name: &Ident, methods: &[Method]) -> syn::Result<TokenStream> {
    let s = quote!(::architect::__private::surface);
    let surface_name = format_ident!("{}Surface", name);
    let module = snake(name);
    let mut structs = Vec::new();
    let mut ops = Vec::new();
    let mut calls = Vec::new();
    let mut subscriptions = Vec::new();
    for m in methods.iter().filter(|m| !m.surface_skip) {
        let op_name = format!("{module}.{}", m.name);
        let args_struct = format_ident!("__{}{}Args", name, crate::service::upper_camel(&m.name));
        let fields: Vec<_> = m.arg_names.iter().zip(&m.arg_types).map(|(arg, ty)| (arg, owned(ty))).collect();
        let decls = fields.iter().map(|(arg, (held, _))| quote!(#arg: #held));
        let passes: Vec<_> = fields
            .iter()
            .map(|(arg, (_, borrowed))| if *borrowed { quote!(&__args.#arg) } else { quote!(__args.#arg) })
            .collect();
        structs.push(quote! {
            #[derive(#s::__private::serde::Deserialize, #s::__private::schemars::JsonSchema)]
            #[serde(crate = "::architect::__private::surface::__private::serde", deny_unknown_fields)]
            #[schemars(crate = "::architect::__private::surface::__private::schemars")]
            #[allow(non_camel_case_types, dead_code)]
            struct #args_struct { #(#decls),* }
        });
        let mut doc = description(&m.docs);
        let effect = match (&m.kind, m.effect) {
            (Kind::Stream { .. }, _) | (_, Effect::Reads) => quote!(#s::Effect::Reads),
            (_, Effect::Changes) => quote!(#s::Effect::Changes),
            (_, Effect::Destroys) => quote!(#s::Effect::Destroys),
        };
        let method = &m.name;
        let invoke = quote!(self.inner.#method(#(#passes),*));
        let (output_schema, body) = match &m.kind {
            Kind::Stream { item } => {
                doc.push_str("\n(A subscription: read it with `watch`.)");
                // The stream borrows the service: it's made and read on a
                // thread of its own that holds the service.
                let inner_invoke = quote!(__inner.#method(#(#passes),*));
                subscriptions.push(quote! {
                    #op_name => {
                        let __args: #args_struct = #s::__private::arguments(#op_name, args)?;
                        let __inner = ::std::sync::Arc::clone(&self.inner);
                        ::core::result::Result::Ok(#s::__private::on_thread(move |__send| {
                            #s::__private::drain(#inner_invoke, __send)
                        }))
                    }
                });
                (quote!(::core::option::Option::Some(#s::__private::input::<#item>())), None)
            }
            kind => {
                let run = if matches!(kind, Kind::Async) { quote!(#s::block_on(#invoke)) } else { invoke };
                match result_parts(&m.output) {
                    Some((ok, _)) => (
                        quote!(::core::option::Option::Some(#s::__private::input::<#ok>())),
                        Some(quote! {
                            match #run {
                                ::core::result::Result::Ok(__answer) => #s::__private::answer(&__answer),
                                ::core::result::Result::Err(__error) => ::core::result::Result::Err(#s::Fault::refused(&__error)),
                            }
                        }),
                    ),
                    None => {
                        let output = &m.output;
                        (
                            quote!(::core::option::Option::Some(#s::__private::input::<#output>())),
                            Some(quote!(#s::__private::answer(&#run))),
                        )
                    }
                }
            }
        };
        if let Some(body) = body {
            calls.push(quote! {
                #op_name => {
                    let __args: #args_struct = #s::__private::arguments(#op_name, args)?;
                    #body
                }
            });
        } else {
            calls.push(quote! {
                #op_name => ::core::result::Result::Err(#s::Fault::new(#s::Class::NotServed, ::std::format!("{} is a subscription: read it with watch", #op_name))),
            });
        }
        ops.push(quote! {{
            let mut op = #s::Op::new(#op_name, #effect, #doc, #s::__private::input::<#args_struct>());
            op.output = #output_schema;
            op
        }});
    }
    let doc = format!("[`{name}`] as a surface: one op per method (`{module}.<method>`), for MCP and scripts.");
    Ok(quote! {
        #(#structs)*

        #[doc = #doc]
        #vis struct #surface_name<T> {
            inner: ::std::sync::Arc<T>,
            ops: ::std::vec::Vec<#s::Op>,
        }

        impl<T: #name + ::core::marker::Send + ::core::marker::Sync + 'static> #surface_name<T> {
            pub fn new(inner: T) -> Self {
                #surface_name { inner: ::std::sync::Arc::new(inner), ops: ::std::vec![#(#ops),*] }
            }

            /// The service it calls.
            pub fn inner(&self) -> &T {
                &self.inner
            }
        }

        impl<T: #name + ::core::marker::Send + ::core::marker::Sync + 'static> #s::Surface for #surface_name<T> {
            fn ops(&self) -> &[#s::Op] {
                &self.ops
            }

            fn call(&self, op: &str, args: #s::Value) -> ::core::result::Result<#s::Value, #s::Fault> {
                let __name = #s::Surface::op(self, op)?.name.clone();
                match __name.as_str() {
                    #(#calls)*
                    _ => ::core::result::Result::Err(#s::Fault::unknown_op(op, &self.ops)),
                }
            }

            fn subscribe(&self, op: &str, args: #s::Value) -> ::core::result::Result<#s::Subscription, #s::Fault> {
                let __name = #s::Surface::op(self, op)?.name.clone();
                match __name.as_str() {
                    #(#subscriptions)*
                    _ => {
                        let _ = args; // not a subscription: refused
                        ::core::result::Result::Err(#s::Fault::new(#s::Class::NotServed, ::std::format!("{} isn't a subscription", __name)))
                    }
                }
            }
        }
    })
}
