// Error reporting for the proc macros in this crate, replacing the unmaintained
// `proc-macro-error` crate (RUSTSEC-2024-0370). Modelled on proc-macro-error 1.0.4
// (Copyright (c) 2019-2020 CreepySkeleton, MIT OR Apache-2.0): `abort_span!` and
// `abort_call_site!` stop the macro and turn the message into a `compile_error!`
// that points at the offending span; `entry` wraps each macro entry point.
//
// An abort stores the finished `compile_error!` tokens in a thread-local slot and
// unwinds with a private marker payload (a `Span` is `!Send`, so it cannot travel
// in a panic payload). `catch` turns the marker back into the stored tokens and
// re-raises any other panic untouched.

use proc_macro2::{Span, TokenStream};
use std::cell::RefCell;
use std::panic::{catch_unwind, panic_any, resume_unwind, AssertUnwindSafe};

struct AbortNow;

thread_local! {
    static PENDING: RefCell<Option<TokenStream>> = const { RefCell::new(None) };
}

fn raise(error: syn::Error) -> ! {
    PENDING.with(|pending| *pending.borrow_mut() = Some(error.into_compile_error()));
    panic_any(AbortNow)
}

/// Aborts with `message` at a single span.
pub(crate) fn abort_at(span: Span, message: String) -> ! {
    raise(syn::Error::new(span, message))
}

pub(crate) fn call_site() -> Span {
    Span::call_site()
}

/// Runs `body`; if it aborts, returns `on_abort` applied to the stored error tokens.
pub(crate) fn catch<T>(body: impl FnOnce() -> T, on_abort: impl FnOnce(TokenStream) -> T) -> T {
    PENDING.with(|pending| pending.borrow_mut().take());
    match catch_unwind(AssertUnwindSafe(body)) {
        Ok(value) => value,
        Err(payload) => match payload.downcast::<AbortNow>() {
            Ok(_) => on_abort(
                PENDING
                    .with(|pending| pending.borrow_mut().take())
                    .unwrap_or_default(),
            ),
            Err(payload) => resume_unwind(payload),
        },
    }
}

/// Wraps a macro entry point: an abort inside `body` becomes a `compile_error!`.
pub(crate) fn entry(body: impl FnOnce() -> proc_macro::TokenStream) -> proc_macro::TokenStream {
    catch(body, Into::into)
}

/// `abort_span!(span, "message {}", arg)`: `span` is a `Span`.
macro_rules! abort_span {
    ($span:expr, $msg:expr $(,)?) => {
        $crate::diag::abort_at($span, ($msg).to_string())
    };
    ($span:expr, $fmt:expr, $($arg:expr),+ $(,)?) => {
        $crate::diag::abort_at($span, format!($fmt, $($arg),+))
    };
}

/// `abort_call_site!("message {}", arg)`.
macro_rules! abort_call_site {
    ($msg:expr $(,)?) => {
        $crate::diag::abort_at($crate::diag::call_site(), ($msg).to_string())
    };
    ($fmt:expr, $($arg:expr),+ $(,)?) => {
        $crate::diag::abort_at($crate::diag::call_site(), format!($fmt, $($arg),+))
    };
}

pub(crate) use {abort_call_site, abort_span};

#[cfg(test)]
mod tests {
    use super::*;
    use proc_macro2::TokenTree;

    fn aborted(body: impl FnOnce() -> TokenStream) -> TokenStream {
        catch(body, |errors| errors)
    }

    /// The text inside the `compile_error!` of an abort, unescaped.
    fn message(errors: TokenStream) -> String {
        let mut messages = Vec::new();
        for tree in errors {
            if let TokenTree::Group(group) = tree {
                for inner in group.stream() {
                    if let TokenTree::Literal(lit) = inner {
                        let text = lit.to_string();
                        let lit: syn::LitStr = syn::parse_str(&text).unwrap();
                        messages.push(lit.value());
                    }
                }
            }
        }
        assert_eq!(messages.len(), 1, "one compile_error! expected");
        messages.remove(0)
    }

    fn is_compile_error(errors: &TokenStream) -> bool {
        errors.to_string().contains("compile_error")
    }

    #[test]
    fn no_abort_returns_the_value() {
        assert_eq!(catch(|| 7, |_| 0), 7);
    }

    #[test]
    fn abort_with_span() {
        let errors = aborted(|| abort_span!(Span::call_site(), "`{}`: no fields", "a.b"));
        assert!(is_compile_error(&errors));
        assert_eq!(message(errors), "`a.b`: no fields");
    }

    #[test]
    fn abort_call_site_with_and_without_arguments() {
        let errors = aborted(|| abort_call_site!("only supports enums"));
        assert_eq!(message(errors), "only supports enums");
        let errors = aborted(|| abort_call_site!("{}: needs #[template(...)]", "oops"));
        assert_eq!(message(errors), "oops: needs #[template(...)]");
    }

    #[test]
    fn abort_stops_the_body() {
        let mut reached = false;
        let _ = aborted(|| {
            abort_call_site!("stop");
            #[allow(unreachable_code)]
            {
                reached = true;
                TokenStream::new()
            }
        });
        assert!(!reached);
    }

    #[test]
    fn other_panics_propagate_unchanged() {
        let outcome = catch_unwind(|| aborted(|| panic!("boom")));
        let payload = outcome.expect_err("the panic must propagate");
        assert_eq!(payload.downcast_ref::<&str>(), Some(&"boom"));
    }

    #[test]
    fn a_stale_error_does_not_leak_into_the_next_call() {
        // An abort that nothing caught leaves its tokens in the slot.
        let _ = catch_unwind(|| abort_call_site!("stale"));
        assert!(PENDING.with(|pending| pending.borrow().is_some()));
        let _ = catch(TokenStream::new, |errors| errors);
        assert!(PENDING.with(|pending| pending.borrow().is_none()));
        let errors = aborted(|| abort_call_site!("fresh"));
        assert_eq!(message(errors), "fresh");
    }
}
