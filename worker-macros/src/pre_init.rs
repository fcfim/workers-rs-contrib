use proc_macro2::TokenStream;
use quote::quote;
use syn::{spanned::Spanned, Error, ItemFn, ReturnType};

pub fn expand_macro(attr: TokenStream, item: TokenStream) -> syn::Result<TokenStream> {
    if !attr.is_empty() {
        return Err(Error::new(attr.span(), "#[pre_init] takes no arguments"));
    }
    let input_fn: ItemFn = syn::parse2(item)?;
    let sig = &input_fn.sig;
    if sig.asyncness.is_some() {
        return Err(Error::new(
            sig.span(),
            "#[pre_init] functions can't be async",
        ));
    }
    if !sig.inputs.is_empty() || !sig.generics.params.is_empty() {
        return Err(Error::new(
            sig.span(),
            "#[pre_init] functions take no arguments",
        ));
    }
    if !matches!(sig.output, ReturnType::Default) {
        return Err(Error::new(
            sig.output.span(),
            "#[pre_init] functions return nothing",
        ));
    }
    let ident = &sig.ident;
    Ok(quote! {
        #input_fn

        #[doc(hidden)]
        #[unsafe(export_name = "__worker_pre_init")]
        pub extern "C" fn __worker_pre_init() {
            #ident()
        }
    })
}
