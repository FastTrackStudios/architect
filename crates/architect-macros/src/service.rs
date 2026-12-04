//! `#[service]`.

use proc_macro2::{Span, TokenStream};
use quote::{format_ident, quote};
use syn::{
    Attribute, FnArg, GenericArgument, Ident, ItemTrait, Lifetime, Pat, PathArguments, ReturnType, Signature, TraitItem, TraitItemFn, Type, TypeParamBound,
    TypeReference, parse::Parser, punctuated::Punctuated, spanned::Spanned, visit::Visit, visit_mut::VisitMut,
};

pub struct Options {
    /// No `Send`/`Sync` bounds: single-threaded code and wasm.
    local: bool,
    /// Also generate `Fake<Trait>`.
    fake: bool,
    /// Also generate `<Trait>Surface<T>` (an `architect::surface::Surface`).
    surface: bool,
}

pub fn parse_options(attr: TokenStream) -> syn::Result<Options> {
    let idents = Punctuated::<Ident, syn::Token![,]>::parse_terminated.parse2(attr)?;
    let mut options = Options { local: false, fake: false, surface: false };
    for ident in idents {
        if ident == "local" {
            options.local = true;
        } else if ident == "fake" {
            options.fake = true;
        } else if ident == "surface" {
            options.surface = true;
        } else {
            return Err(syn::Error::new(ident.span(), "unknown option; the options are `local`, `fake` and `surface`"));
        }
    }
    if options.local && options.surface {
        return Err(syn::Error::new(Span::call_site(), "a surface is called from any thread: `surface` can't be `local`"));
    }
    Ok(options)
}

pub(crate) enum Kind {
    Sync,
    Async,
    /// A subscription: returns `impl Stream<Item = item>`.
    Stream { item: Box<Type> },
}

pub(crate) struct Method {
    pub(crate) name: Ident,
    pub(crate) kind: Kind,
    /// The argument names used in generated bodies: `__a0`, `__a1`, …
    args: Vec<Ident>,
    /// The names as written, for the fake's record of calls.
    pub(crate) arg_names: Vec<Ident>,
    pub(crate) arg_types: Vec<Type>,
    /// The signature with arguments renamed, `async` kept.
    sig: Signature,
    /// What the method returns (for a subscription, the `impl Stream` as written).
    pub(crate) output: Type,
    /// `#[fake(skip)]`: the fake panics if this is called.
    fake_skip: bool,
    traced: Traced,
    pub(crate) docs: Vec<Attribute>,
    /// `#[read]` / `#[destroys]`: the op's effect on a surface (else it changes).
    pub(crate) effect: crate::surface::Effect,
    /// `#[surface(skip)]`: not an op.
    pub(crate) surface_skip: bool,
}

/// `#[traced(..)]` on a method: how `Traced<T>` treats it.
#[derive(Default)]
struct Traced {
    /// No span: for getters called many times a second.
    skip: bool,
    /// The span's name, in place of `Trait::method`.
    name: Option<syn::LitStr>,
    /// Arguments to record on the span (with `Debug`), by the name they were written with.
    record: Vec<Ident>,
}

pub fn expand(mut tr: ItemTrait, options: Options) -> syn::Result<TokenStream> {
    if !tr.generics.params.is_empty() || tr.generics.where_clause.is_some() {
        return Err(syn::Error::new(tr.generics.span(), "a service trait can't be generic"));
    }
    let local = options.local;

    let mut methods = Vec::new();
    for item in &mut tr.items {
        let TraitItem::Fn(f) = item else {
            return Err(syn::Error::new(item.span(), "a service trait holds only methods (no associated types or constants)"));
        };
        if f.default.is_some() {
            return Err(syn::Error::new(f.span(), "service methods can't have default bodies; put shared logic in a free function"));
        }
        methods.push(method(f, local)?);
    }

    let vis = &tr.vis;
    let name = &tr.ident;
    let dyn_name = format_ident!("Dyn{}", name);
    let ref_name = format_ident!("{}Ref", name);
    let send = if local { quote!() } else { quote!(+ ::core::marker::Send) };
    let send_sync = if local { quote!() } else { quote!(: ::core::marker::Send + ::core::marker::Sync) };
    let sync = if local { quote!() } else { quote!(+ ::core::marker::Sync) };
    let box_future = if local { quote!(::architect::LocalBoxFuture) } else { quote!(::architect::BoxFuture) };
    let box_stream = if local { quote!(::architect::LocalBoxStream) } else { quote!(::architect::BoxStream) };
    let p = quote!(::architect::__private);

    // ── the native trait: `async fn` becomes `fn -> impl Future + Send` ──
    for item in &mut tr.items {
        let TraitItem::Fn(f) = item else { unreachable!() };
        if f.sig.asyncness.take().is_some() {
            let output = output_type(&f.sig.output);
            f.sig.output = syn::parse_quote!(-> impl ::core::future::Future<Output = #output> #send);
        }
    }

    // ── signatures ──
    let native_sig = |m: &Method| {
        let mut sig = m.sig.clone();
        if sig.asyncness.take().is_some() {
            let output = &m.output;
            sig.output = syn::parse_quote!(-> impl ::core::future::Future<Output = #output> #send);
        }
        sig
    };
    let dyn_sig = |m: &Method| {
        let mut sig = m.sig.clone();
        sig.ident = dyn_ident(&m.name);
        sig.asyncness = None;
        if matches!(m.kind, Kind::Sync) {
            return sig;
        }
        // The boxed future or stream borrows from `self` (and, for a
        // future, from the arguments): one lifetime ties them together.
        let lt = Lifetime::new("'__service", Span::call_site());
        sig.generics.params.insert(0, syn::parse_quote!(#lt));
        if let Some(FnArg::Receiver(r)) = sig.inputs.first_mut() {
            r.reference = Some((Default::default(), Some(lt.clone())));
            *r.ty = syn::parse_quote!(&#lt Self);
        }
        match &m.kind {
            Kind::Async => {
                let mut elided = FillElided(lt.clone());
                for arg in sig.inputs.iter_mut().skip(1) {
                    if let FnArg::Typed(t) = arg {
                        elided.visit_type_mut(&mut t.ty);
                    }
                }
                let output = &m.output;
                sig.output = syn::parse_quote!(-> #box_future<#lt, #output>);
            }
            Kind::Stream { item } => sig.output = syn::parse_quote!(-> #box_stream<#lt, #item>),
            Kind::Sync => unreachable!(),
        }
        sig
    };

    let dyn_methods = methods.iter().map(|m| {
        let sig = dyn_sig(m);
        quote!(#[doc(hidden)] #sig;)
    });

    // Every `T: Trait` is a `DynTrait`.
    let blanket = methods.iter().map(|m| {
        let sig = dyn_sig(m);
        let (n, args) = (&m.name, &m.args);
        let call = quote!(<Self as #name>::#n(self, #(#args),*));
        let body = if matches!(m.kind, Kind::Sync) { call } else { quote!(#p::Box::pin(#call)) };
        quote!(#sig { #body })
    });

    // `dyn DynTrait` is a `Trait`.
    let from_dyn = methods.iter().map(|m| {
        let sig = native_sig(m);
        let (n, args) = (dyn_ident(&m.name), &m.args);
        let call = quote!(<Self as #dyn_name>::#n(self, #(#args),*));
        // The twin ties every borrow to one lifetime; an async block captures
        // each borrow separately, which the native signature requires. It
        // wraps the boxed future in place (no extra allocation).
        let body = if matches!(m.kind, Kind::Async) { quote!(async move { #call.await }) } else { call };
        quote!(#sig { #body })
    });

    // `Arc<T>`, `Box<T>` and `&T` are a `Trait` when `T` is.
    let forward = |target: TokenStream| {
        let methods = methods.iter().map(|m| {
            let sig = native_sig(m);
            let (n, args) = (&m.name, &m.args);
            quote!(#sig { <T as #name>::#n(&**self, #(#args),*) })
        });
        quote! {
            impl<T: #name + ?::core::marker::Sized> #name for #target {
                #(#methods)*
            }
        }
    };
    let for_arc = forward(quote!(#p::Arc<T>));
    let for_box = forward(quote!(#p::Box<T>));
    let for_ref = forward(quote!(&T));

    let traced = if cfg!(feature = "tracing") { traced(name, &methods, &native_sig) } else { quote!() };
    let fake = if options.fake { fake(vis, name, &methods, &native_sig, local)? } else { quote!() };
    let surface = if options.surface { crate::surface::expand(vis, name, &methods)? } else { quote!() };

    let dyn_doc = format!("The `dyn`-compatible twin of [`{name}`], implemented for every `{name}`. Async methods return a boxed future; sync methods are plain vtable calls.");
    let ref_doc = format!("The handle to hold a [`{name}`] by: `Arc<dyn {dyn_name}>`. It implements `{name}` itself.");

    Ok(quote! {
        #tr

        #[doc = #dyn_doc]
        #vis trait #dyn_name #send_sync {
            #(#dyn_methods)*
        }

        impl<T: #name #send #sync> #dyn_name for T {
            #(#blanket)*
        }

        impl #name for dyn #dyn_name {
            #(#from_dyn)*
        }

        #for_arc
        #for_box
        #for_ref

        // Any implementation can be turned into the handle (`Deps::new` uses this).
        impl<T: #name #send #sync + 'static> ::architect::Wrap<T> for dyn #dyn_name {
            fn wrap(implementation: T) -> #p::Arc<Self> {
                #p::Arc::new(implementation)
            }
        }

        #[doc = #ref_doc]
        #vis type #ref_name = #p::Arc<dyn #dyn_name>;

        #traced
        #fake
        #surface
    })
}

fn method(f: &mut TraitItemFn, local: bool) -> syn::Result<Method> {
    // `#[fake(skip)]` is ours: take it off before the trait is emitted.
    let mut fake_skip = false;
    let mut attr_error = None;
    f.attrs.retain(|attr| {
        if !attr.path().is_ident("fake") {
            return true;
        }
        match attr.parse_args::<Ident>() {
            Ok(ident) if ident == "skip" => fake_skip = true,
            _ => attr_error = Some(syn::Error::new(attr.span(), "the only option is `#[fake(skip)]`")),
        }
        false
    });
    if let Some(error) = attr_error {
        return Err(error);
    }
    // `#[traced(..)]` is ours too.
    let mut traced = Traced::default();
    let mut traced_error = None;
    f.attrs.retain(|attr| {
        if !attr.path().is_ident("traced") {
            return true;
        }
        let parsed = attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("skip") {
                traced.skip = true;
                Ok(())
            } else if meta.path.is_ident("name") {
                traced.name = Some(meta.value()?.parse()?);
                Ok(())
            } else if meta.path.is_ident("record") {
                meta.parse_nested_meta(|argument| {
                    traced.record.push(argument.path.require_ident()?.clone());
                    Ok(())
                })
            } else {
                Err(meta.error("unknown option; the options are `skip`, `name = \"…\"` and `record(argument, …)`"))
            }
        });
        traced_error = traced_error.take().or(parsed.err());
        false
    });
    if let Some(error) = traced_error {
        return Err(error);
    }
    let (effect, surface_skip) = crate::surface::take_attributes(&mut f.attrs)?;
    let docs = f.attrs.iter().filter(|attr| attr.path().is_ident("doc")).cloned().collect();

    let sig = &f.sig;
    if !sig.generics.params.is_empty() || sig.generics.where_clause.is_some() {
        return Err(syn::Error::new(sig.generics.span(), "service methods can't be generic: a generic method can't be called through `dyn`"));
    }
    match sig.inputs.first() {
        Some(FnArg::Receiver(r)) if r.reference.is_some() && r.mutability.is_none() => {}
        _ => return Err(syn::Error::new(sig.span(), "service methods take `&self`")),
    }
    if sig.variadic.is_some() || sig.constness.is_some() || sig.unsafety.is_some() || sig.abi.is_some() {
        return Err(syn::Error::new(sig.span(), "service methods are plain `fn` or `async fn`"));
    }

    let output = output_type(&sig.output);
    let kind = match (&output, sig.asyncness.is_some()) {
        (Type::ImplTrait(it), is_async) => {
            let item = stream_item(it).ok_or_else(|| {
                syn::Error::new(it.span(), "a service method returns a value, or `impl Stream<Item = T> + Send` for a subscription. Other `impl Trait` returns can't be called through `dyn`")
            })?;
            if is_async {
                return Err(syn::Error::new(sig.span(), "a subscription is a plain `fn` that returns the stream; it isn't `async`"));
            }
            let sends = it.bounds.iter().any(|bound| matches!(bound, TypeParamBound::Trait(t) if t.path.segments.last().is_some_and(|s| s.ident == "Send")));
            if !local && !sends {
                return Err(syn::Error::new(it.span(), "a subscription returns `impl Stream<Item = T> + Send`. Add `+ Send`, or use `#[service(local)]` for single-threaded code"));
            }
            Kind::Stream { item: Box::new(item) }
        }
        (_, true) => Kind::Async,
        (_, false) => Kind::Sync,
    };

    let mut sig = sig.clone();
    let (mut args, mut arg_names, mut arg_types) = (Vec::new(), Vec::new(), Vec::new());
    for (i, arg) in sig.inputs.iter_mut().skip(1).enumerate() {
        let FnArg::Typed(t) = arg else { unreachable!() };
        let ident = format_ident!("__a{}", i);
        match &*t.pat {
            Pat::Ident(named) => arg_names.push(named.ident.clone()),
            Pat::Wild(_) => arg_names.push(format_ident!("arg{}", i)),
            other => return Err(syn::Error::new(other.span(), "service method arguments are plain names")),
        }
        if matches!(kind, Kind::Stream { .. }) && borrows(&t.ty) {
            return Err(syn::Error::new(t.ty.span(), "a subscription's arguments are owned: the stream lives on after the call returns, so it can't borrow them"));
        }
        *t.pat = syn::parse_quote!(#ident);
        arg_types.push((*t.ty).clone());
        args.push(ident);
    }
    if let Some(unknown) = traced.record.iter().find(|recorded| !arg_names.contains(recorded)) {
        return Err(syn::Error::new(unknown.span(), format!("`{unknown}` isn't an argument of `{}`", sig.ident)));
    }
    Ok(Method { name: sig.ident.clone(), kind, args, arg_names, arg_types, output, sig, fake_skip, traced, docs, effect, surface_skip })
}

/// `X` in `impl Stream<Item = X> + …`.
fn stream_item(it: &syn::TypeImplTrait) -> Option<Type> {
    it.bounds.iter().find_map(|bound| {
        let TypeParamBound::Trait(bound) = bound else { return None };
        let last = bound.path.segments.last()?;
        let PathArguments::AngleBracketed(generics) = &last.arguments else { return None };
        if last.ident != "Stream" {
            return None;
        }
        generics.args.iter().find_map(|arg| match arg {
            GenericArgument::AssocType(assoc) if assoc.ident == "Item" => Some(assoc.ty.clone()),
            _ => None,
        })
    })
}

/// Whether a type mentions a reference or a lifetime anywhere.
fn borrows(ty: &Type) -> bool {
    struct Find(bool);
    impl<'ast> Visit<'ast> for Find {
        fn visit_type_reference(&mut self, _: &'ast TypeReference) {
            self.0 = true;
        }
        fn visit_lifetime(&mut self, _: &'ast Lifetime) {
            self.0 = true;
        }
    }
    let mut find = Find(false);
    find.visit_type(ty);
    find.0
}

/// `T` in `Subscription<T>` or `LocalSubscription<T>`.
fn subscription_item(ty: &Type) -> Option<Type> {
    let Type::Path(path) = ty else { return None };
    let last = path.path.segments.last()?;
    if last.ident != "Subscription" && last.ident != "LocalSubscription" {
        return None;
    }
    let PathArguments::AngleBracketed(generics) = &last.arguments else { return None };
    generics.args.iter().find_map(|argument| match argument {
        GenericArgument::Type(item) => Some(item.clone()),
        _ => None,
    })
}

fn is_unit(ty: &Type) -> bool {
    matches!(ty, Type::Tuple(tuple) if tuple.elems.is_empty())
}

/// The twin's name for a method: hidden, so it never clashes with the native one.
fn dyn_ident(name: &Ident) -> Ident {
    format_ident!("__dyn_{}", name)
}

fn output_type(output: &ReturnType) -> Type {
    match output {
        ReturnType::Default => syn::parse_quote!(()),
        ReturnType::Type(_, ty) => (**ty).clone(),
    }
}

/// `set_tempo` as `SetTempo`.
pub(crate) fn upper_camel(name: &Ident) -> Ident {
    let text: String = name
        .to_string()
        .split('_')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut letters = part.chars();
            letters.next().map(|first| first.to_uppercase().chain(letters).collect::<String>()).unwrap_or_default()
        })
        .collect();
    Ident::new(&text, name.span())
}

/// Give every elided or `'_` lifetime in an argument type the future's
/// lifetime, so the boxed future may borrow from the arguments.
struct FillElided(Lifetime);

impl VisitMut for FillElided {
    fn visit_type_reference_mut(&mut self, r: &mut TypeReference) {
        if r.lifetime.is_none() {
            r.lifetime = Some(self.0.clone());
        }
        syn::visit_mut::visit_type_reference_mut(self, r);
    }

    fn visit_lifetime_mut(&mut self, lt: &mut Lifetime) {
        if lt.ident == "_" {
            *lt = self.0.clone();
        }
    }
}

// ── `Traced<T>`: a span round every call ────────────────────────────────

fn traced(name: &Ident, methods: &[Method], native_sig: &dyn Fn(&Method) -> Signature) -> TokenStream {
    let t = quote!(::architect::__private::trace);
    let methods = methods.iter().map(|m| {
        let sig = native_sig(m);
        let (n, args) = (&m.name, &m.args);
        let call = quote!(<T as #name>::#n(&self.0, #(#args),*));
        if m.traced.skip {
            return quote!(#sig { #call });
        }
        let span_name = m.traced.name.as_ref().map(syn::LitStr::value).unwrap_or_else(|| format!("{name}::{n}"));
        // Recorded arguments become fields, under the names they were written with.
        let fields = m.traced.record.iter().map(|recorded| {
            let at = m.arg_names.iter().position(|argument| argument == recorded).expect("checked when parsed");
            let argument = &args[at];
            quote!(#recorded = ?#argument)
        });
        let span = quote!(#t::tracing::info_span!(#span_name #(, #fields)*));
        // A method that returns `Result` records its error in the span.
        let returns_result = matches!(&m.output, Type::Path(path) if path.path.segments.last().is_some_and(|s| s.ident == "Result"));
        let record = if returns_result {
            quote! {
                if let ::core::result::Result::Err(__error) = &__out {
                    #[allow(unused_imports)]
                    use #t::{WithText as _, WithoutText as _};
                    (&&#t::Failed(__error)).record();
                }
            }
        } else {
            quote!()
        };
        let body = match m.kind {
            Kind::Sync => quote! {
                let __span = #span;
                let __entered = __span.enter();
                let __out = #call;
                #record
                __out
            },
            // The inner future is made first, so the wrapper holds it and
            // not a borrow of `self`: it stays `Send` whenever the inner one is.
            Kind::Async => quote! {
                let __span = #span;
                let __future = #call;
                #t::tracing::Instrument::instrument(
                    async move {
                        let __out = __future.await;
                        #record
                        __out
                    },
                    __span,
                )
            },
            // The span covers subscribing. What the stream does later is its own.
            Kind::Stream { .. } => quote! {
                let __span = #span;
                let __entered = __span.enter();
                #call
            },
        };
        quote!(#sig { #body })
    });
    quote! {
        impl<T: #name> #name for ::architect::Traced<T> {
            #(#methods)*
        }
    }
}

// ── `Fake<Trait>`: records calls, answers what the test says ─────────────

fn fake(vis: &syn::Visibility, name: &Ident, methods: &[Method], native_sig: &dyn Fn(&Method) -> Signature, local: bool) -> syn::Result<TokenStream> {
    let f = quote!(::architect::__private::fake);
    let fake_name = format_ident!("Fake{}", name);
    let call_name = format_ident!("{}Call", name);
    let cfg = quote!(#[cfg(any(test, feature = "fake"))]);
    let send = if local { quote!() } else { quote!(+ ::core::marker::Send) };

    let (mut variants, mut fields, mut field_inits, mut setters, mut impls) = (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for m in methods {
        let (n, args, arg_names, arg_types, docs) = (&m.name, &m.args, &m.arg_names, &m.arg_types, &m.docs);
        let variant = upper_camel(n);
        let slot = format_ident!("__on_{}", n);
        let setter = format_ident!("on_{}", n);
        let sig = native_sig(m);
        let not_faked = format!("{fake_name}::{n} was called, but it's marked #[fake(skip)]: this fake can't stand in for it");

        if m.fake_skip {
            variants.push(quote!(#(#docs)* #variant));
            let body = match m.kind {
                Kind::Stream { .. } => quote! {
                    #[allow(unreachable_code)]
                    {
                        ::core::panic!(#not_faked);
                        #f::replay(#f::Vec::new())
                    }
                },
                Kind::Async => quote!(async move { ::core::panic!(#not_faked) }),
                Kind::Sync => quote!(::core::panic!(#not_faked)),
            };
            impls.push(quote! {
                #[allow(unused_variables)]
                #sig {
                    #f::lock(&self.__calls).push(#call_name::#variant);
                    #body
                }
            });
            continue;
        }

        // What the record of a call keeps: an owned copy of each argument.
        let can_not = |span: Span, what: &str| {
            syn::Error::new(span, format!("`{fake_name}` can't be generated for `{n}`: {what}. Mark the method `#[fake(skip)]` and the fake will panic if it's called"))
        };
        let (mut kept_types, mut kept) = (Vec::new(), Vec::new());
        for (arg, ty) in args.iter().zip(arg_types) {
            match ty {
                Type::Reference(r) if r.mutability.is_none() && !borrows(&r.elem) => {
                    let inner = &r.elem;
                    kept_types.push(quote!(<#inner as #f::ToOwned>::Owned));
                    kept.push(quote!(#f::ToOwned::to_owned(#arg)));
                }
                ty if borrows(ty) => return Err(can_not(ty.span(), "the fake keeps a copy of each argument, and this one borrows in a way it can't copy (it handles a plain `&T`)")),
                ty => {
                    kept_types.push(quote!(#ty));
                    kept.push(quote!(::core::clone::Clone::clone(&#arg)));
                }
            }
        }
        let answer_type = match &m.kind {
            Kind::Stream { item } => {
                if borrows(item) {
                    return Err(can_not(item.span(), "its items borrow"));
                }
                quote!(#f::Vec<#item>)
            }
            _ if subscription_item(&m.output).is_some() => {
                let item = subscription_item(&m.output).expect("just checked");
                quote!(#f::Vec<#item>)
            }
            _ => {
                if borrows(&m.output) {
                    return Err(can_not(m.output.span(), "it returns something borrowed, which an answer set in advance can't be"));
                }
                let output = &m.output;
                quote!(#output)
            }
        };

        variants.push(if arg_names.is_empty() { quote!(#(#docs)* #variant) } else { quote!(#(#docs)* #variant { #(#arg_names: #kept_types),* }) });
        let record = if arg_names.is_empty() { quote!(#call_name::#variant) } else { quote!(#call_name::#variant { #(#arg_names: #kept),* }) };

        let answer_fn = quote!(dyn ::core::ops::FnMut(#(#arg_types),*) -> #answer_type #send);
        fields.push(quote!(#slot: #f::Mutex<::core::option::Option<#f::Box<#answer_fn>>>));
        field_inits.push(quote!(#slot: #f::Mutex::new(::core::option::Option::None)));

        let replays = matches!(m.kind, Kind::Stream { .. }) || subscription_item(&m.output).is_some();
        let setter_doc = match replays {
            true => format!("Say what `{n}` yields: the answer's items are replayed as the stream. It's given the arguments of each call."),
            false => format!("Say what `{n}` returns. The answer is given the arguments of each call."),
        };
        setters.push(quote! {
            #[doc = #setter_doc]
            pub fn #setter(&self, answer: impl ::core::ops::FnMut(#(#arg_types),*) -> #answer_type #send + 'static) -> &Self {
                *#f::lock(&self.#slot) = ::core::option::Option::Some(#f::Box::new(answer));
                self
            }
        });

        let no_answer = format!("{fake_name}::{n} was called, but the test never said what it returns. Call `fake.{setter}(|..| ...)` first");
        // A method that returns nothing needs no answer.
        let unanswered = if is_unit(&m.output) { quote!(()) } else { quote!(::core::panic!(#no_answer)) };
        let answer = quote! {
            #f::lock(&self.__calls).push(#record);
            let __answer = match #f::lock(&self.#slot).as_mut() {
                ::core::option::Option::Some(__answer) => __answer(#(#args),*),
                ::core::option::Option::None => #unanswered,
            };
        };
        let body = match m.kind {
            Kind::Stream { .. } => quote!(#answer #f::replay(__answer)),
            // Answered before the future is made: the future holds only the answer.
            Kind::Async => quote!(#answer async move { __answer }),
            Kind::Sync if subscription_item(&m.output).is_some() => quote!(#answer ::architect::__private::Box::pin(#f::replay(__answer))),
            Kind::Sync => quote!(#answer __answer),
        };
        impls.push(quote!(#sig { #body }));
    }

    let call_doc = format!("One call made to a [`{fake_name}`], with a copy of its arguments.");
    let fake_doc = format!(
        "A [`{name}`] for tests. It records every call ([`calls`](Self::calls)) and answers with what the test set (`on_<method>`). \
         A method with no answer panics, saying which one; a method that returns nothing needs none."
    );
    Ok(quote! {
        #cfg
        #[doc = #call_doc]
        #[derive(Debug, Clone, PartialEq)]
        #vis enum #call_name {
            #(#variants),*
        }

        #cfg
        #[doc = #fake_doc]
        #vis struct #fake_name {
            __calls: #f::Mutex<#f::Vec<#call_name>>,
            #(#fields),*
        }

        #cfg
        impl ::core::default::Default for #fake_name {
            fn default() -> Self {
                Self { __calls: #f::Mutex::new(#f::Vec::new()), #(#field_inits),* }
            }
        }

        #cfg
        impl #fake_name {
            /// A fake with no answers set and no calls recorded.
            pub fn new() -> Self {
                Self::default()
            }

            /// Every call so far, in order.
            pub fn calls(&self) -> #f::Vec<#call_name> {
                #f::lock(&self.__calls).clone()
            }

            #(#setters)*
        }

        #cfg
        impl #name for #fake_name {
            #(#impls)*
        }
    })
}
