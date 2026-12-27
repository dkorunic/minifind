// SPDX-FileCopyrightText: 2022 Dinko Korunic <dinko.korunic@gmail.com>
// SPDX-License-Identifier: MIT

use anyhow::{Context, Error};
use signal_hook::consts::signal;
use signal_hook::flag;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

#[cfg(unix)]
const STOP_SIGNALS: &[i32] = &[
    signal::SIGINT,
    signal::SIGTERM,
    signal::SIGQUIT,
    signal::SIGHUP,
    signal::SIGUSR1,
    signal::SIGUSR2,
];

#[cfg(not(unix))]
const STOP_SIGNALS: &[i32] = &[signal::SIGTERM, signal::SIGINT];

/// Tells which termination signal arrived, if any.
pub struct Received(Arc<AtomicUsize>);

impl Received {
    /// The number of the last termination signal received.
    #[must_use]
    pub fn received(&self) -> Option<u8> {
        u8::try_from(self.0.load(Ordering::Relaxed)).ok().filter(|&n| n > 0)
    }
}

/// Points every termination signal at `shutdown`, so the walker can stop
/// gracefully (it polls the flag) instead of being killed mid-traversal. A
/// second signal exits at once with 128+N, as the first can't interrupt an
/// output thread blocked on a reader that stopped reading.
///
/// # Errors
///
/// If a handler cannot be registered for one of the termination signals.
///
/// # Examples
///
/// ```
/// use std::sync::Arc;
/// use std::sync::atomic::AtomicBool;
/// use minifind::interrupt::setup_interrupt_handler;
///
/// let shutdown = Arc::new(AtomicBool::new(false));
/// assert!(setup_interrupt_handler(&shutdown).is_ok());
/// ```
pub fn setup_interrupt_handler(
    shutdown: &Arc<AtomicBool>,
) -> Result<Received, Error> {
    // separate from `shutdown`, which the caller may also set by itself
    let signalled = Arc::new(AtomicBool::new(false));
    let number = Arc::new(AtomicUsize::new(0));

    for sig in STOP_SIGNALS {
        let name =
            signal_hook::low_level::signal_name(*sig).unwrap_or_default();
        // handlers run in registration order, so the first signal passes the
        // conditional shutdown before arming it
        flag::register_conditional_shutdown(
            *sig,
            128 + *sig,
            Arc::clone(&signalled),
        )
        .and_then(|_| flag::register(*sig, Arc::clone(&signalled)))
        .and_then(|_| {
            flag::register_usize(
                *sig,
                Arc::clone(&number),
                sig.unsigned_abs() as usize,
            )
        })
        .and_then(|_| flag::register(*sig, Arc::clone(shutdown)))
        .with_context(|| {
            format!("Unable to register signal handler for {name}/{sig}")
        })?;
    }

    Ok(Received(number))
}

/// Restores default `SIGPIPE` disposition so a closed output pipe (e.g. piping
/// to `head`) terminates the process instead of surfacing as a write error.
#[cfg(unix)]
pub fn reset_sigpipe() {
    // SAFETY: async-signal-safe, and called once before any thread is spawned,
    // so there is no race on the process signal table.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

#[cfg(not(unix))]
pub fn reset_sigpipe() {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    #[test]
    fn test_setup_interrupt_handler_returns_ok() {
        let shutdown = Arc::new(AtomicBool::new(false));
        assert!(setup_interrupt_handler(&shutdown).is_ok());
    }

    #[test]
    fn test_setup_interrupt_handler_multiple_calls() {
        // signal_hook allows repeated registration; each call must succeed
        let s1 = Arc::new(AtomicBool::new(false));
        let s2 = Arc::new(AtomicBool::new(false));
        assert!(setup_interrupt_handler(&s1).is_ok());
        assert!(setup_interrupt_handler(&s2).is_ok());
    }

    #[test]
    fn test_reset_sigpipe_no_panic() {
        // Must not panic on any platform
        reset_sigpipe();
    }
}
