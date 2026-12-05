//! Procedural macros for Camber.
//!
//! Currently this crate exposes the `#[camber::test]` attribute for async tests
//! that need a Tokio runtime with Camber context installed.

mod expand;
mod test_failure;

use proc_macro::TokenStream;
use syn::{ItemFn, parse_macro_input};

/// Marks an async function as a Camber test.
///
/// Sets up a multi-thread Tokio runtime with Camber context installed.
/// The test body runs as an async block inside `camber::runtime::__test_async`.
/// Declare the runtime dependency as `camber`; dependency aliases are unsupported.
///
/// ```ignore
/// #[camber::test]
/// async fn my_test() {
///     let handle = camber::spawn_async(async { 42 });
///     assert!(matches!(handle.await, Ok(42)));
/// }
/// ```
#[proc_macro_attribute]
pub fn test(attr: TokenStream, item: TokenStream) -> TokenStream {
    let attr = proc_macro2::TokenStream::from(attr);
    let input = parse_macro_input!(item as ItemFn);
    expand::expand_test(attr, input).into()
}
