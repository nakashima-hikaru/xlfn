//! Shared panic policy for every boundary that consumes a panic.
//!
//! The payload-containment rules live in [`quiescent::panic`]: arbitrary
//! payload destructors never run at a consuming boundary. This module adds the
//! UDF-specific variant that also retains a bounded standard panic message.
//!
//! Use ordinary `catch_unwind` only at audited boundaries that resume the
//! original payload. All consuming catches and worker joins use these helpers.
//! The exact exceptions are checked by `just panic-boundaries`.

use std::panic::UnwindSafe;

pub use quiescent::panic::{CaughtPanic, catch_no_unwind, contain_panic};

/// Retains a bounded standard panic message without dropping arbitrary payloads.
pub fn catch_udf_no_unwind<T>(operation: impl FnOnce() -> T + UnwindSafe) -> Result<T, String> {
    match std::panic::catch_unwind(operation) {
        Ok(value) => Ok(value),
        Err(payload) => {
            let text = payload
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| payload.downcast_ref::<&'static str>().copied())
                .unwrap_or("UDF panicked with a non-string payload");
            let mut end = text.len().min(16 * 1024);
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            let mut message = String::new();
            if message.try_reserve_exact(end).is_ok() {
                message.push_str(&text[..end]);
            }
            // Apply the same arbitrary-payload destructor policy as every other boundary.
            let _ = contain_panic::<()>(Err(payload));
            Err(message)
        }
    }
}
