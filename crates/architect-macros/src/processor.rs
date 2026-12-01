//! `#[processor]`.

use proc_macro2::TokenStream;
use quote::{format_ident, quote, quote_spanned};
use syn::{Attribute, Expr, Fields, Ident, ItemStruct, LitInt, LitStr, Type, Visibility, parse::Parser, spanned::Spanned};

/// How a field crosses between the two halves.
enum Crossing {
    /// control → real-time, each one once, in order.
    Command { capacity: Expr },
    /// control → real-time, only the newest matters.
    Value,
    /// real-time → control, only the newest matters, subscribers woken.
    State,
    /// real-time → control, one number.
    Measure,
    /// The controller's own, shared by its clones.
    Control,
    /// The processor's own.
    Local,
}

struct Field {
    name: Ident,
    ty: Type,
    vis: Visibility,
    docs: Vec<Attribute>,
    crossing: Crossing,
    /// `#[init(expr)]`: start from this, not from a constructor argument.
    init: Option<Expr>,
}

const KINDS: &str = "`#[command]`, `#[value]`, `#[state]`, `#[measure]` or `#[control]`";

pub fn expand(attr: TokenStream, input: ItemStruct) -> syn::Result<TokenStream> {
    let name = &input.ident;
    if !input.generics.params.is_empty() || input.generics.where_clause.is_some() {
        return Err(syn::Error::new(input.generics.span(), "a processor struct can't be generic: put what varies in a field"));
    }
    let Fields::Named(named) = &input.fields else {
        return Err(syn::Error::new(input.fields.span(), "a processor is a struct with named fields, one per thing it holds or exchanges"));
    };

    // ── `#[processor(name = "…", latency = <expr>)]` ──
    let mut display_name = LitStr::new(&name.to_string(), name.span());
    let mut latency: Expr = syn::parse_quote!(0);
    syn::meta::parser(|meta| {
        if meta.path.is_ident("name") {
            display_name = meta.value()?.parse()?;
            Ok(())
        } else if meta.path.is_ident("latency") {
            latency = meta.value()?.parse()?;
            Ok(())
        } else {
            Err(meta.error("unknown option; the options are `name = \"…\"` and `latency = <frames>` (an expression that may use `self`)"))
        }
    })
    .parse2(attr)?;

    let fields = named.named.iter().map(field).collect::<syn::Result<Vec<_>>>()?;
    let docs: Vec<&Attribute> = input.attrs.iter().filter(|attr| attr.path().is_ident("doc")).collect();
    let vis = &input.vis;
    let processor = format_ident!("{}Processor", name);
    let controller = format_ident!("{}Controller", name);
    let rt = quote!(::architect::rt);

    let (mut processor_fields, mut controller_fields, mut arguments, mut build, mut processor_init, mut controller_init, mut methods) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut processor_methods = Vec::new();

    for f in &fields {
        let (n, ty, field_vis, field_docs) = (&f.name, &f.ty, &f.vis, &f.docs);
        let (control, real_time) = (format_ident!("__control_{}", n), format_ident!("__rt_{}", n));

        // Whatever holds a value starts from a constructor argument, in
        // declaration order, unless it says `#[init(…)]`.
        let holds_a_value = !matches!(f.crossing, Crossing::Command { .. } | Crossing::Measure);
        match (&f.init, holds_a_value) {
            (Some(init), true) => build.push(quote!(let #n: #ty = #init;)),
            (Some(init), false) => return Err(syn::Error::new(init.span(), "this field has no starting value to give: a command queue starts empty and a measurement starts at zero")),
            (None, true) => arguments.push(quote!(#n: #ty)),
            (None, false) => {}
        }

        // The spans point at the field's type, so a type that can't cross
        // this way is reported on the field.
        match &f.crossing {
            Crossing::Command { capacity } => {
                build.push(quote_spanned!(ty.span()=> let (#control, #real_time) = #rt::commands::<#ty>(#capacity);));
                controller_fields.push(quote!(#n: #rt::CommandSender<#ty>));
                processor_fields.push(quote!(#n: #rt::CommandReceiver<#ty>));
                let send = format_ident!("send_{}", n);
                methods.push(quote! {
                    #(#field_docs)*
                    ///
                    /// Queues one for the processor's next block. `Err` hands it back: the queue was full.
                    #field_vis fn #send(&self, command: #ty) -> ::core::result::Result<(), #rt::Full<#ty>> {
                        self.#n.send(command)
                    }
                });
            }
            Crossing::Value => {
                build.push(quote_spanned!(ty.span()=> let (#control, #real_time) = #rt::latest::<#ty>(#n);));
                controller_fields.push(quote!(#n: #rt::LatestWriter<#ty>));
                processor_fields.push(quote!(#n: #rt::LatestReader<#ty>));
                let (set, set_with) = (format_ident!("set_{}", n), format_ident!("set_{}_with", n));
                methods.push(quote! {
                    #(#field_docs)*
                    ///
                    /// Publishes a new value: the processor uses it from its next block. Can't fail, never waits.
                    #field_vis fn #set(&self, value: #ty) {
                        self.#n.write(value)
                    }

                    #(#field_docs)*
                    ///
                    /// Builds the new value in a reused buffer, then publishes it. The buffer holds an older
                    /// value, not the last one: replace everything in it.
                    #field_vis fn #set_with(&self, fill: impl ::core::ops::FnOnce(&mut #ty)) {
                        self.#n.write_with(fill)
                    }
                });
            }
            Crossing::State => {
                build.push(quote_spanned!(ty.span()=> let (#control, #real_time) = #rt::state::<#ty>(#n);));
                controller_fields.push(quote!(#n: #rt::StateReader<#ty>));
                processor_fields.push(quote!(#n: #rt::StateWriter<#ty>));
                let (subscribe, wait_for) = (format_ident!("subscribe_{}", n), format_ident!("wait_for_{}", n));
                processor_methods.push(quote! {
                    #(#field_docs)*
                    ///
                    /// As this processor last set it. The controller's method of the same name reads
                    /// it as soon as this block returns; subscribers are woken a moment later.
                    #field_vis fn #n(&self) -> #ty {
                        self.#n.get()
                    }
                });
                methods.push(quote! {
                    #(#field_docs)*
                    ///
                    /// The latest, as the processor last set it: what a block that has returned set,
                    /// without waiting for subscribers to be woken.
                    #field_vis fn #n(&self) -> #ty {
                        self.#n.get()
                    }

                    #(#field_docs)*
                    ///
                    /// As a channel: `changed().await` returns when the processor changes it. Nobody polls.
                    #field_vis fn #subscribe(&self) -> ::architect::__private::watch::Receiver<#ty> {
                        self.#n.subscribe()
                    }

                    #(#field_docs)*
                    ///
                    /// Blocks until it's `value`, for at most `within`; `false` if it wasn't by then. For a
                    /// test driving the processor by hand: pass what the processor's method of the same
                    /// name returns, and this returns the moment subscribers have it. No sleep.
                    #field_vis fn #wait_for(&self, value: #ty, within: ::std::time::Duration) -> bool {
                        self.#n.wait_for(value, within)
                    }
                });
            }
            Crossing::Measure => {
                build.push(quote_spanned!(ty.span()=> let (#control, #real_time) = #rt::measure::<#ty>();));
                let read = quote_spanned!(ty.span()=> #rt::__read_measure(&self.#n));
                controller_fields.push(quote!(#n: #rt::MeasureReader<#ty>));
                processor_fields.push(quote!(#n: #rt::MeasureWriter<#ty>));
                methods.push(quote! {
                    #(#field_docs)*
                    ///
                    /// A measurement: what the processor last wrote.
                    #field_vis fn #n(&self) -> #ty {
                        #read
                    }
                });
            }
            Crossing::Control => {
                controller_fields.push(quote!(#n: #rt::Shared<#ty>));
                controller_init.push(quote!(#n: #rt::Shared::new(#n)));
                continue;
            }
            Crossing::Local => {
                processor_fields.push(quote!(#(#field_docs)* #n: #ty));
                processor_init.push(quote!(#n));
                continue;
            }
        }
        controller_init.push(quote!(#n: #control));
        processor_init.push(quote!(#n: #real_time));
    }

    let processor_doc = format!(
        "The real-time half of [`{name}`]. One thread owns it and calls it once per block. \
         Nothing it does to its crossing fields allocates, frees, locks or waits."
    );
    let controller_doc = format!("The control half of [`{name}`]: the handle everything else holds. Clone it anywhere.");
    let pair_doc = "Make the pair. The processor goes to the real-time thread; clone the controller wherever it's needed.\n\n\
                    The arguments are the starting values, in the order the fields are declared.";

    Ok(quote! {
        #(#docs)*
        #vis struct #name;

        #[doc = #processor_doc]
        #vis struct #processor {
            #(#processor_fields,)*
            __meter: #rt::BlockRecorder,
        }

        #[doc = #controller_doc]
        #[derive(Clone)]
        #vis struct #controller {
            #(#controller_fields,)*
            __meter: #rt::Meter,
        }

        impl #name {
            #[doc = #pair_doc]
            #[allow(clippy::too_many_arguments)]
            #vis fn pair(#(#arguments),*) -> (#controller, #processor) {
                #(#build)*
                let (__meter, __recorder) = #rt::block_meter(<#processor as #rt::Processor>::NAME);
                (#controller { #(#controller_init,)* __meter }, #processor { #(#processor_init,)* __meter: __recorder })
            }
        }

        impl #rt::Processor for #processor {
            const NAME: &'static str = #display_name;

            fn latency_frames(&self) -> u32 {
                #latency
            }
        }

        impl #processor {
            /// Do one block's work and record how long it took, against
            /// `budget_nanos` (the block's own length in time). The host
            /// calls every processor through this, so a slow block names
            /// its cause. Real-time safe: two clock reads and a few atomic adds.
            #[inline]
            pub fn timed<R>(&mut self, budget_nanos: u64, work: impl ::core::ops::FnOnce(&mut Self) -> R) -> R {
                let __began = ::std::time::Instant::now();
                let __result = work(self);
                self.__meter.record(__began.elapsed().as_nanos() as u64, budget_nanos);
                self.__meter.set_latency(#rt::Processor::latency_frames(self));
                __result
            }

            #(#processor_methods)*
        }

        impl #rt::Metered for #processor {
            fn meter(&self) -> #rt::Meter {
                self.__meter.meter(<Self as #rt::Processor>::NAME)
            }
        }

        impl #controller {
            /// This processor's name, declared delay and block times, for whoever reports them.
            pub fn meter(&self) -> #rt::Meter {
                self.__meter.clone()
            }

            #(#methods)*
        }
    })
}

fn field(f: &syn::Field) -> syn::Result<Field> {
    let name = f.ident.clone().expect("named");
    let (mut crossing, mut init) = (None, None);
    for attr in &f.attrs {
        let path = attr.path();
        let found = if path.is_ident("command") {
            let mut capacity: Expr = syn::parse_quote!(64);
            if !matches!(attr.meta, syn::Meta::Path(_)) {
                attr.parse_nested_meta(|meta| {
                    if meta.path.is_ident("capacity") {
                        let literal: LitInt = meta.value()?.parse()?;
                        capacity = syn::parse_quote!(#literal);
                        Ok(())
                    } else {
                        Err(meta.error("unknown option; the only option is `capacity = <how many commands can wait between two blocks>`"))
                    }
                })?;
            }
            Crossing::Command { capacity }
        } else if path.is_ident("value") {
            Crossing::Value
        } else if path.is_ident("state") {
            Crossing::State
        } else if path.is_ident("measure") {
            Crossing::Measure
        } else if path.is_ident("control") {
            Crossing::Control
        } else if path.is_ident("init") {
            if init.is_some() {
                return Err(syn::Error::new(attr.span(), "a field starts from one value: remove one `#[init(…)]`"));
            }
            init = Some(attr.parse_args::<Expr>().map_err(|_| syn::Error::new(attr.span(), "write the starting value: `#[init(Vec::new())]`"))?);
            continue;
        } else {
            continue; // docs, cfg, lints
        };
        if !matches!(found, Crossing::Command { .. }) && !matches!(attr.meta, syn::Meta::Path(_)) {
            return Err(syn::Error::new(attr.span(), "this attribute takes no options"));
        }
        if crossing.is_some() {
            return Err(syn::Error::new(attr.span(), format!("a field crosses one way: keep one of {KINDS}")));
        }
        crossing = Some(found);
    }
    let docs = f.attrs.iter().filter(|attr| attr.path().is_ident("doc")).cloned().collect();
    Ok(Field { name, ty: f.ty.clone(), vis: f.vis.clone(), docs, crossing: crossing.unwrap_or(Crossing::Local), init })
}
