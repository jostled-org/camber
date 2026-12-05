//! The tokens a generated test fails with.
//!
//! A Rust test fails by panicking: the harness refuses `#[should_panic]` on a
//! test that returns `Result`, and `#[camber::test]` passes that attribute
//! through. So this file emits a panic into the caller's test, never into this
//! crate's own code. `.pedant.toml` exempts this file alone from the panic ban,
//! so nothing else may live here.

use proc_macro2::TokenStream;
use quote::quote;

/// The statement a generated test runs when its runtime returned `error`.
pub(crate) fn runtime_failure() -> TokenStream {
    quote! {
        ::core::panic!("camber test runtime failed: {:?}", error);
    }
}
