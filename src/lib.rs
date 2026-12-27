// SPDX-FileCopyrightText: 2022 Dinko Korunic <dinko.korunic@gmail.com>
// SPDX-License-Identifier: MIT

//! `minifind` is a minimal, parallel `find(1)` reimplementation.
//!
//! The crate is split into a thin binary (`main.rs`) and this library so the
//! traversal pipeline can be driven through a public API and exercised by
//! integration tests. [`run`] spawns a dedicated output thread, walks every
//! requested path in parallel via [`walk::walk_parallel`], filters entries by
//! file type / glob / regex, and writes matched paths to a caller-supplied sink.
//!
//! # Examples
//!
//! ```no_run
//! use minifind::args::Args;
//! use std::io;
//!
//! let args = Args::default();
//! minifind::run(&args, || io::stdout().lock()).unwrap();
//! ```

use anyhow::{Context, Error};
use crossbeam_channel::{bounded, Receiver, RecvTimeoutError, Sender};
use crossbeam_utils::CachePadded;
use itertools::Itertools;
use std::io::{self, BufWriter, Write};
use std::num::NonZeroU32;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub mod args;
pub mod filetype;
pub mod glob;
pub mod interrupt;
pub mod meta;
pub mod ratelimit;
pub mod regex;
pub mod sched;
pub mod walk;

use args::Args;
use ratelimit::Limiter;
use walk::{Entry, WalkOpts, WalkState};

/// Entries per channel message; batching amortizes the per-send atomic
/// synchronization. Tuned against a warm Linux-kernel tree: gains flatten by
/// 256, and larger batches only add RSS and latency-to-first-line.
const BATCH_SIZE: usize = 256;

/// Channel capacity in batches is `CHAN_MULT * (threads - 1)`; throughput is
/// insensitive to it across ~2..16.
const CHAN_MULT: usize = 4;

/// How long a match may sit in a buffer before it is written out.
const FLUSH_INTERVAL: Duration = Duration::from_millis(50);

/// One partial batch per walker. Shared so that the output thread can collect
/// overdue entries even while a walker is busy or blocked; otherwise each lock
/// is only ever taken by its own walker.
type Slots = [CachePadded<Mutex<Vec<Entry>>>];

/// Per-walker-thread accumulator; sends [`Entry`] items in batches and
/// flushes the partial tail on `Drop` (when the visitor closure ends).
struct BatchSender<'a> {
    slot: &'a Mutex<Vec<Entry>>,
    size: usize,
    tx: Sender<Vec<Entry>>,
}

impl BatchSender<'_> {
    /// Queues `entry`, sending the batch when full. Returns `false` once the
    /// channel has closed, signalling the caller to stop walking.
    fn push(&self, entry: Entry) -> bool {
        // release the lock before a send that may block: the output thread
        // takes it too, and would never get to drain the channel
        let batch = {
            let mut buf = self.slot.lock().unwrap();
            buf.push(entry);
            if buf.len() < self.size {
                return true;
            }
            std::mem::replace(&mut *buf, Vec::with_capacity(self.size))
        };
        self.tx.send(batch).is_ok()
    }
}

impl Drop for BatchSender<'_> {
    fn drop(&mut self) {
        let batch = std::mem::take(&mut *self.slot.lock().unwrap());
        if !batch.is_empty() {
            // an error means the output thread already stopped
            let _ = self.tx.send(batch);
        }
    }
}

/// The output thread's side: formats entries onto the sink.
struct Output<W: Write> {
    out: BufWriter<W>,
    separator: u8,
    /// Results still allowed by `--max-results`.
    remaining: usize,
}

impl<W: Write> Output<W> {
    /// Writes `batch`; `false` once `--max-results` is reached.
    fn write(&mut self, batch: Vec<Entry>) -> io::Result<bool> {
        for entry in batch {
            // the BufWriter coalesces, so write paths in directly
            #[cfg(unix)]
            self.out.write_all(entry.path.as_os_str().as_bytes())?;
            #[cfg(not(unix))]
            self.out.write_all(entry.path.to_string_lossy().as_bytes())?;
            self.out.write_all(&[self.separator])?;

            self.remaining -= 1;
            if self.remaining == 0 {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Writes batches until the walkers finish or the result cap is reached,
    /// sweeping `slots` and flushing every [`FLUSH_INTERVAL`].
    fn drain(
        &mut self,
        rx: &Receiver<Vec<Entry>>,
        slots: &Slots,
    ) -> io::Result<()> {
        let mut next = Instant::now() + FLUSH_INTERVAL;
        loop {
            match rx.recv_deadline(next) {
                Ok(batch) => {
                    if !self.write(batch)? {
                        return Ok(());
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            }
            if Instant::now() >= next {
                for slot in slots {
                    let batch = std::mem::take(&mut *slot.lock().unwrap());
                    if !self.write(batch)? {
                        return Ok(());
                    }
                }
                self.out.flush()?;
                next = Instant::now() + FLUSH_INTERVAL;
            }
        }
    }
}

/// How a completed [`run`] went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Summary {
    /// Files and directories that could not be examined; each was already
    /// reported on stderr.
    pub errors: usize,
    /// The signal that cut the walk short, if any.
    pub signal: Option<u8>,
}

impl Summary {
    /// The process exit status: 128+N after signal N (the shell convention),
    /// 1 after any error, else 0.
    #[must_use]
    pub fn exit_code(self) -> u8 {
        match self.signal {
            Some(n) => 128 + n,
            None => u8::from(self.errors > 0),
        }
    }
}

/// Runs the pipeline: parallel walk → filter by type/glob/regex → write
/// matched paths.
///
/// `make_out` builds the sink *on the output thread*, so callers can hand over
/// a non-`Send` handle like [`std::io::StdoutLock`] without crossing threads.
///
/// # Errors
///
/// Signal registration failure, an invalid glob/regex pattern, or a failed
/// write to the sink. Traversal errors don't stop the walk; they are counted in
/// the returned [`Summary`].
///
/// # Panics
///
/// If the output thread panicked — its panic is propagated here on join.
// One long wiring function on purpose: the per-thread visitor closure captures
// ~20 filter locals, and splitting it would mean threading them all through a
// struct for no behavioural gain. `glob_name`/`glob_lname` mirror the
// `--name`/`-lname` flags they hold, so the near-collision is intended.
#[allow(clippy::too_many_lines, clippy::similar_names)]
pub fn run<W, F>(args: &Args, make_out: F) -> Result<Summary, Error>
where
    W: Write,
    F: FnOnce() -> W + Send + 'static,
{
    // set by a signal or by the output thread when it stops reading
    let quit = Arc::new(AtomicBool::new(false));
    let signal = interrupt::setup_interrupt_handler(&quit)?;

    let glob_name = glob::build_mixed_glob_set(
        args.name.as_deref(),
        &args.iname,
        args.case_insensitive,
    )?;

    let regex_name =
        regex::build_regex_set(args.regex.as_deref(), args.case_insensitive)?;
    let regex_enabled = args.regex.is_some();

    // -path/-wholename: glob over the full path. globset's default lets `*`
    // cross `/`, matching find's -path semantics (file_name() glob never sees
    // a separator, so --name is unaffected).
    let glob_path = glob::build_mixed_glob_set(
        args.path_glob.as_deref(),
        &args.ipath_glob,
        args.case_insensitive,
    )?;
    let path_glob_enabled =
        args.path_glob.is_some() || !args.ipath_glob.is_empty();

    // -lname: glob over a symlink's target (matched after a readlink).
    let glob_lname = glob::build_mixed_glob_set(
        args.lname.as_deref(),
        &args.ilname,
        args.case_insensitive,
    )?;
    let lname_enabled = args.lname.is_some() || !args.ilname.is_empty();
    let access = args.access;

    // built here so a bad glob errors before the walk; applied in the walker
    // (where a matched dir can be pruned)
    let exclude_set =
        glob::build_glob_set(args.exclude.as_deref(), args.case_insensitive)?;
    let exclude = args.exclude.is_some().then_some(&exclude_set);

    let predicates = &args.meta;
    let meta_active = predicates.is_active();
    let meta_mask = predicates.mask();
    let now = meta::now_secs();

    let workers = args.threads - 1;
    let (tx, rx) = bounded::<Vec<Entry>>(CHAN_MULT * workers);

    // result cap (None/0 = unlimited); the sole writer enforces it
    let max_results = args.max_results.filter(|&n| n > 0);

    // with a cap, keep the walkers from hoarding enough matches to reach it
    let batch_size =
        max_results.map_or(BATCH_SIZE, |n| (n / workers).clamp(1, BATCH_SIZE));
    let slots: Arc<Slots> = (0..workers)
        .map(|_| CachePadded::new(Mutex::new(Vec::with_capacity(batch_size))))
        .collect();

    // NUL for --null (xargs -0 / find -print0), else newline
    let separator: u8 = if args.null { b'\0' } else { b'\n' };

    let print_thread = {
        let quit = Arc::clone(&quit);
        let slots = Arc::clone(&slots);
        thread::spawn(move || {
            let mut output = Output {
                out: BufWriter::with_capacity(256 * 1024, make_out()),
                separator,
                remaining: max_results.unwrap_or(usize::MAX),
            };
            let res = output.drain(&rx, &slots);
            // the closed channel alone would only stop walkers that find
            // another match
            quit.store(true, Ordering::Relaxed);
            res.and_then(|()| output.out.flush())
        })
    };

    // dedup roots
    let unique_paths: Vec<&Path> =
        args.path.iter().map(PathBuf::as_path).unique().collect();
    let filetype_proto = filetype::FileType::new(&args.file_type);

    // root = depth 0; gated in the visitor so shallower levels still descend
    let min_depth = args.min_depth.unwrap_or(0);

    // None/0 → unlimited (no limiter built, hot path unchanged)
    let limiter =
        args.max_scan_rate.and_then(NonZeroU32::new).map(Limiter::new);

    #[cfg(target_os = "linux")]
    let idle = args.idle;

    let opts = WalkOpts {
        limiter: limiter.as_ref(),
        exclude,
        name: (args.name.is_some() || !args.iname.is_empty())
            .then_some(&glob_name),
        types: Some(filetype_proto),
        quit: Arc::clone(&quit),
        errors: walk::Errors::default(),
    };
    let errors = &opts.errors;
    let next_slot = AtomicUsize::new(0);

    // Every per-entry filter runs in the walker threads, cheapest first: the
    // walker applies type/name before building a path, the visitor the rest,
    // so statx is reached only after type/name/regex have kept the entry.
    walk::walk_parallel(args, &unique_paths, &opts, || {
        // per worker, best-effort; failures leave it at normal priority
        #[cfg(target_os = "linux")]
        if idle {
            let _ = sched::set_idle_cpu();
            let _ = sched::set_idle_io();
        }
        let filetype = filetype_proto;
        // reborrow so the move-visitor captures `&GlobSet`, not copies
        let regex_name = &regex_name;
        let glob_path = &glob_path;
        let glob_lname = &glob_lname;
        // per-thread memo for -nouser/-nogroup reverse lookups
        #[cfg(unix)]
        let mut nss = meta::NssCache::default();
        let batch = BatchSender {
            slot: &slots[next_slot.fetch_add(1, Ordering::Relaxed)],
            size: batch_size,
            tx: tx.clone(),
        };
        move |entry: Entry, stat: &walk::StatAt| {
            // --min-depth: suppress shallow entries (descent continues).
            if entry.depth < min_depth {
                return WalkState::Continue;
            }
            if filetype.ignore_filetype(entry.file_type, &entry.path) {
                return WalkState::Continue;
            }
            // regex matches the full path
            if regex_enabled
                && !regex_name.is_match(&regex::path_to_bytes(&entry.path))
            {
                return WalkState::Continue;
            }
            // -path/-wholename
            if path_glob_enabled && !glob_path.is_match(&entry.path) {
                return WalkState::Continue;
            }
            // -lname: a symlink's target (non-symlinks never match)
            if lname_enabled {
                if entry.file_type != filetype::EntryType::Symlink {
                    return WalkState::Continue;
                }
                match stat.readlink() {
                    Some(t) if glob_lname.is_match(Path::new(&t)) => {}
                    _ => return WalkState::Continue,
                }
            }
            // stat-based predicates (lazy); unstattable → skipped, and
            // reported unless it merely vanished
            if meta_active {
                let m = match stat.fetch(meta_mask) {
                    Ok(m) => m,
                    Err(e) => {
                        if e.kind() != io::ErrorKind::NotFound {
                            errors.report(&entry.path, &e);
                        }
                        return WalkState::Continue;
                    }
                };
                if !predicates.matches(&m, now) {
                    return WalkState::Continue;
                }
                // -nouser/-nogroup: reject when the id *does* resolve
                #[cfg(unix)]
                {
                    if predicates.nouser && nss.user_exists(m.uid) {
                        return WalkState::Continue;
                    }
                    if predicates.nogroup && nss.group_exists(m.gid) {
                        return WalkState::Continue;
                    }
                }
            }
            // -readable/-writable/-executable (faccessat, real uid/gid)
            if access != 0 && !stat.access(access) {
                return WalkState::Continue;
            }
            // stop walking once the output channel closes
            if !batch.push(entry) {
                return WalkState::Quit;
            }
            WalkState::Continue
        }
    });

    drop(tx);
    print_thread.join().unwrap().context("write error")?;

    Ok(Summary { errors: errors.count(), signal: signal.received() })
}

/// Raises the soft `RLIMIT_NOFILE` to the hard limit, giving the walker
/// headroom for its pinned-parent-fd frontier (≈ O(workers × depth)), as
/// `find`/`fd` do. Best-effort; returns the resulting soft limit (`None` =
/// unlimited).
#[cfg(unix)]
#[must_use]
pub fn raise_nofile_limit() -> Option<u64> {
    use rustix::process::{getrlimit, setrlimit, Resource};
    let mut lim = getrlimit(Resource::Nofile);
    if lim.current != lim.maximum {
        lim.current = lim.maximum;
        let _ = setrlimit(Resource::Nofile, lim);
    }
    getrlimit(Resource::Nofile).current
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn raise_nofile_limit_never_lowers_soft() {
        use rustix::process::{getrlimit, Resource};
        let before = getrlimit(Resource::Nofile).current;
        let after = super::raise_nofile_limit();
        // soft limit must never decrease; None means unlimited (either it was
        // already, or we raised it there) — both acceptable.
        if let (Some(b), Some(a)) = (before, after) {
            assert!(a >= b, "soft limit dropped: {a} < {b}");
        }
    }
}
