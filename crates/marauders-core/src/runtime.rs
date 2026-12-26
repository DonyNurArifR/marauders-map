//! The one process-wide Tokio runtime (PLAN 4.21), created on first use.

use std::future::Future;
use std::num::NonZeroUsize;
use std::sync::OnceLock;

use tokio::runtime::{Handle, Runtime};

use crate::error::Error;

static RUNTIME: OnceLock<Result<Runtime, String>> = OnceLock::new();

/// Returns the shared runtime, creating it on the first call. Worker threads
/// equal the CPU count, capped at 8 (4.21).
///
/// # Errors
/// [`Error::Internal`] if the runtime cannot be built.
pub fn runtime() -> Result<&'static Runtime, Error> {
    match RUNTIME.get_or_init(|| build().map_err(|e| e.to_string())) {
        Ok(rt) => Ok(rt),
        Err(msg) => Err(Error::Internal(format!("tokio runtime unavailable: {msg}"))),
    }
}

fn build() -> std::io::Result<Runtime> {
    let threads = std::thread::available_parallelism()
        .map_or(1, NonZeroUsize::get)
        .min(8);
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(threads)
        .enable_all()
        .build()
}

/// Runs `fut` to completion on the shared runtime for a synchronous caller.
///
/// Never panics. If the calling thread is already inside a Tokio runtime,
/// blocking would panic, so this returns [`Error::Internal`] instead.
///
/// # Errors
/// [`Error::Internal`] when called from inside an async context or when the
/// runtime cannot be built.
pub fn block_on<F: Future>(fut: F) -> Result<F::Output, Error> {
    if Handle::try_current().is_ok() {
        return Err(Error::Internal(
            "block_on called inside an async context".to_owned(),
        ));
    }
    Ok(runtime()?.block_on(fut))
}

#[cfg(test)]
mod tests {
    use super::block_on;
    use crate::error::Error;

    #[test]
    fn block_on_runs_future_from_sync_thread() {
        assert_eq!(block_on(async { 21 * 2 }).unwrap(), 42);
    }

    #[test]
    fn block_on_inside_async_context_returns_error() {
        let outer = block_on(async { block_on(async { 1 }) });
        match outer {
            Ok(Err(Error::Internal(_))) => {}
            other => panic!("expected Internal error, got {other:?}"),
        }
    }
}
