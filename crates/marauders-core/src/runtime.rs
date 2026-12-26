//! The one process-wide Tokio runtime (PLAN 4.21), created on first use.

use std::future::Future;
use std::num::NonZeroUsize;
use std::sync::OnceLock;

use tokio::runtime::{Handle, Runtime};

use crate::error::Error;

/// The runtime and the process that built it. A forked child inherits the
/// memory but not the worker threads, so it must not use this runtime.
static RUNTIME: OnceLock<Result<(u32, Runtime), String>> = OnceLock::new();

/// Returns the shared runtime, creating it on the first call. Worker threads
/// equal the CPU count, capped at 8 (4.21).
///
/// # Errors
/// [`Error::Internal`] if the runtime cannot be built.
///
/// A process forked after the runtime was built gets [`Error::Internal`]
/// instead of a runtime with no worker threads (which panics).
///
/// # Errors
/// [`Error::Internal`] if the runtime cannot be built, or if this process was
/// forked from the one that built it.
pub fn runtime() -> Result<&'static Runtime, Error> {
    let pid = std::process::id();
    match RUNTIME.get_or_init(|| build(pid).map_err(|e| e.to_string())) {
        Ok((owner, rt)) if *owner == pid => Ok(rt),
        Ok(_) => Err(Error::Internal(
            "tokio runtime cannot be used in a process forked from its parent; start a new process"
                .to_owned(),
        )),
        Err(msg) => Err(Error::Internal(format!("tokio runtime unavailable: {msg}"))),
    }
}

fn build(pid: u32) -> std::io::Result<(u32, Runtime)> {
    let threads = std::thread::available_parallelism()
        .map_or(1, NonZeroUsize::get)
        .min(8);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(threads)
        .enable_all()
        .build()?;
    Ok((pid, runtime))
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
