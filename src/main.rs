// SPDX-FileCopyrightText: 2022 Dinko Korunic <dinko.korunic@gmail.com>
// SPDX-License-Identifier: MIT

use anyhow::Error;
use mimalloc::MiMalloc;
use std::io;
use std::process::ExitCode;
use std::thread;

use minifind::args::Args;

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

/// Binary entry point: wires parsed CLI args into the library pipeline.
fn main() -> Result<ExitCode, Error> {
    let args = Args::parse();

    // honor the requested thread count, but warn past the core count
    let available =
        thread::available_parallelism().map_or(2, std::num::NonZero::get);
    if let Some(w) =
        minifind::args::oversubscription_warning(args.threads, available)
    {
        eprintln!("minifind: {w}");
    }

    minifind::interrupt::reset_sigpipe();

    // give the fd-anchored walker headroom for its pinned-parent-fd frontier
    #[cfg(unix)]
    let _ = minifind::raise_nofile_limit();

    // process-wide nice +19; SCHED_IDLE is applied per worker in run()
    #[cfg(target_os = "linux")]
    if args.idle {
        if let Err(e) = minifind::sched::lower_nice() {
            eprintln!("minifind: could not lower process priority: {e}");
        }
    }

    // defer locking stdout to the output thread (StdoutLock is not Send)
    let summary = minifind::run(&args, || io::stdout().lock())?;
    Ok(ExitCode::from(summary.exit_code()))
}
