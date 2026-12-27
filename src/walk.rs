// SPDX-FileCopyrightText: 2022 Dinko Korunic <dinko.korunic@gmail.com>
// SPDX-License-Identifier: MIT

//! Custom parallel filesystem walker: a `crossbeam-deque` work-stealing
//! engine over a `cfg`-split leaf (`unix`/`fallback`).

use crate::args::Args;
use crate::filetype::{EntryType, FileType};
use crate::meta::Meta;
use crate::ratelimit::Limiter;
use crossbeam_deque::{Injector, Steal, Stealer, Worker};
use crossbeam_utils::Backoff;
use globset::GlobSet;
use std::ffi::OsStr;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

#[cfg(unix)]
#[path = "walk/unix.rs"]
mod platform;
#[cfg(not(unix))]
#[path = "walk/fallback.rs"]
mod platform;

/// Whether traversal should continue or stop entirely.
pub enum WalkState {
    Continue,
    Quit,
}

/// A matched filesystem entry handed to the visitor.
pub struct Entry {
    pub path: PathBuf,
    pub file_type: EntryType,
    /// Distance from the starting path: 0 for a command-line root, 1 for its
    /// children, and so on (used by the `--min-depth` gate in the visitor).
    pub depth: usize,
}

impl Entry {
    /// Final path component (used for `--name` glob matching); falls back to
    /// the whole path for roots like `/`.
    #[inline]
    #[must_use]
    pub fn file_name(&self) -> &OsStr {
        self.path.file_name().unwrap_or_else(|| self.path.as_os_str())
    }
}

/// One directory on the path from a root, for symlink-loop detection. Linked
/// upwards and shared by all descendants, so each directory costs one node
/// rather than a copy of its whole chain.
struct Ancestor {
    id: (u64, u64),
    parent: Option<Arc<Ancestor>>,
}

impl Ancestor {
    /// Whether `id` is this directory or any above it.
    fn contains(&self, id: (u64, u64)) -> bool {
        std::iter::successors(Some(self), |a| a.parent.as_deref())
            .any(|a| a.id == id)
    }
}

impl Drop for Ancestor {
    /// Unlinks iteratively: the default recursive drop could overflow a
    /// worker's stack on a very deep tree.
    fn drop(&mut self) {
        let mut next = self.parent.take();
        while let Some(mut a) = next.and_then(Arc::into_inner) {
            next = a.parent.take();
        }
    }
}

/// How a task's directory is opened.
enum Anchor {
    /// A command-line root: opened by absolute path, and emits itself.
    Root,
    /// Relative to the parent directory's fd (the normal case).
    Parent(Arc<platform::DirFd>),
    /// By absolute path, after fd exhaustion made it give up its parent fd.
    /// `id` is the directory seen through that fd (`None` for a root), so a
    /// path swapped in the meantime is detected.
    Path { id: Option<(u64, u64)> },
}

/// A directory-descent unit. The queue carries *only* directories (and
/// followed symlink-dirs); non-directories are emitted inline by their
/// parent's read loop and never become tasks.
struct Task {
    path: PathBuf,
    anchor: Anchor,
    // Whether to resolve a final symlink when opening (roots + followed
    // symlink-dirs); real subdirectories use `O_NOFOLLOW`.
    follow: bool,
    depth: usize,
    root_dev: u64,
    // The directories above this one; tracked only when following symlinks, so
    // the common path stays allocation-free.
    ancestors: Option<Arc<Ancestor>>,
    // fd-exhaustion retries since `WalkCtx::progress` last read `seen`
    retries: u32,
    seen: usize,
}

/// A lazy, leaf-relative metadata fetch handed to the visitor with each entry.
/// [`fetch`](StatAt::fetch) runs only when a predicate is active, so the
/// `statx` is paid after the cheaper filters cull — relative to the parent fd.
#[derive(Clone, Copy)]
pub struct StatAt<'a> {
    src: StatSrc<'a>,
    follow: bool,
}

#[derive(Clone, Copy)]
enum StatSrc<'a> {
    Child { dir: &'a Arc<platform::DirFd>, name: &'a OsStr },
    Root { path: &'a Path },
}

impl<'a> StatAt<'a> {
    fn child(
        dir: &'a Arc<platform::DirFd>,
        name: &'a OsStr,
        follow: bool,
    ) -> Self {
        StatAt { src: StatSrc::Child { dir, name }, follow }
    }

    fn root(path: &'a Path, follow: bool) -> Self {
        StatAt { src: StatSrc::Root { path }, follow }
    }

    /// Fetches the metadata fields selected by `mask` (see [`crate::meta`]).
    ///
    /// # Errors
    ///
    /// Propagates the `statx`/`statat` failure if the entry can't be stat'd
    /// (vanished, or a permission or I/O error).
    pub fn fetch(&self, mask: u32) -> io::Result<Meta> {
        match self.src {
            StatSrc::Child { dir, name } => {
                platform::stat_at(dir, name, self.follow, mask)
            }
            StatSrc::Root { path } => {
                platform::stat_root(path, self.follow, mask)
            }
        }
    }

    /// `faccessat` for the `meta::access` mode bits (`-readable`/…).
    #[must_use]
    pub fn access(&self, mode: u8) -> bool {
        match self.src {
            StatSrc::Child { dir, name } => {
                platform::access_at(dir, name, mode)
            }
            StatSrc::Root { path } => platform::access_root(path, mode),
        }
    }

    /// The symlink target (for `-lname`); `None` if not a symlink / unreadable.
    #[must_use]
    pub fn readlink(&self) -> Option<std::ffi::OsString> {
        match self.src {
            StatSrc::Child { dir, name } => platform::readlink_at(dir, name),
            StatSrc::Root { path } => platform::readlink_root(path),
        }
    }
}

impl Task {
    /// The name to open relative to the parent fd.
    fn leaf(&self) -> &OsStr {
        self.path.file_name().unwrap_or_else(|| self.path.as_os_str())
    }
}

/// Counts traversal errors, printing each to stderr as it happens.
#[derive(Default)]
pub struct Errors(AtomicUsize);

impl Errors {
    /// Prints `err` for `path` and counts it.
    pub fn report(&self, path: &Path, err: &io::Error) {
        self.0.fetch_add(1, Ordering::Relaxed);
        // Debug-quoted, so a hostile name can't smuggle terminal escapes or
        // fake lines; not eprintln!, which panics when stderr is closed
        #[allow(clippy::unnecessary_debug_formatting)]
        let _ = writeln!(io::stderr(), "minifind: {path:?}: {err}");
    }

    /// How many errors were reported.
    #[must_use]
    pub fn count(&self) -> usize {
        self.0.load(Ordering::Relaxed)
    }
}

/// Everything about a walk besides [`Args`] and its roots. The default is an
/// unthrottled walk that hands every entry to the visitor.
#[derive(Default)]
pub struct WalkOpts<'a> {
    /// Caps directories read per second.
    pub limiter: Option<&'a Limiter>,
    /// Drops entries by file name; a matched directory is pruned. Roots are
    /// always kept.
    pub exclude: Option<&'a GlobSet>,
    /// Only entries whose file name matches reach the visitor.
    pub name: Option<&'a GlobSet>,
    /// Only entries of these types reach the visitor.
    pub types: Option<FileType>,
    /// Stops the walk once set, by anyone.
    pub quit: Arc<AtomicBool>,
    pub errors: Errors,
}

impl WalkOpts<'_> {
    /// The name-only filters, cheapest first. Run before an entry's path is
    /// built, so that a rejected entry costs no allocation.
    fn wants(&self, name: &OsStr, ty: EntryType) -> bool {
        self.types.is_none_or(|t| t.selects(ty))
            && self.name.is_none_or(|g| g.is_match(name))
    }
}

/// Shared state for one `walk_parallel` run, bundled so the worker functions
/// keep small signatures.
struct WalkCtx<'a> {
    args: &'a Args,
    opts: &'a WalkOpts<'a>,
    injector: Injector<Task>,
    // tasks pushed but not yet fully processed; 0 is the termination signal
    pending: AtomicUsize,
    // directories currently open for reading: fds that will be released
    reading: AtomicUsize,
    // bumped whenever a task finishes or releases its parent fd
    progress: AtomicUsize,
}

/// Walks `roots` in parallel, invoking a fresh per-thread visitor (from
/// `make_visitor`) for every entry that passes `opts`. Unreadable directories
/// are reported through `opts.errors` and skipped.
pub fn walk_parallel<F, V>(
    args: &Args,
    roots: &[&Path],
    opts: &WalkOpts,
    make_visitor: F,
) where
    F: Fn() -> V + Sync,
    V: FnMut(Entry, &StatAt) -> WalkState + Send,
{
    let n_workers = (args.threads - 1).max(1);
    let ctx = WalkCtx {
        args,
        opts,
        injector: Injector::new(),
        pending: AtomicUsize::new(0),
        reading: AtomicUsize::new(0),
        progress: AtomicUsize::new(0),
    };

    for root in roots {
        let dev = match platform::path_id(root) {
            Ok((dev, _ino)) => dev,
            Err(e) => {
                opts.errors.report(root, &e);
                continue;
            }
        };
        ctx.pending.fetch_add(1, Ordering::SeqCst);
        ctx.injector.push(Task {
            path: root.to_path_buf(),
            anchor: Anchor::Root,
            // a root that is a symlink-to-dir is always followed
            follow: true,
            depth: 0,
            root_dev: dev,
            ancestors: None,
            retries: 0,
            seen: 0,
        });
    }

    let workers: Vec<Worker<Task>> =
        (0..n_workers).map(|_| Worker::new_lifo()).collect();
    let stealers: Vec<Stealer<Task>> =
        workers.iter().map(Worker::stealer).collect();

    thread::scope(|scope| {
        for worker in workers {
            let ctx = &ctx;
            let stealers = &stealers;
            let make_visitor = &make_visitor;
            scope.spawn(move || {
                let mut visitor = make_visitor();
                run_worker(ctx, &worker, stealers, &mut visitor);
            });
        }
    });
}

/// Idle sleep once spinning has not turned up work; doubles up to the maximum.
/// `Backoff` alone only ever yields, which burns a whole core per idle worker
/// while others are throttled or blocked.
const MIN_NAP: Duration = Duration::from_micros(50);
const MAX_NAP: Duration = Duration::from_millis(1);

fn run_worker<V: FnMut(Entry, &StatAt) -> WalkState>(
    ctx: &WalkCtx,
    local: &Worker<Task>,
    stealers: &[Stealer<Task>],
    visitor: &mut V,
) {
    let backoff = Backoff::new();
    let mut nap = MIN_NAP;
    loop {
        if ctx.opts.quit.load(Ordering::Relaxed) {
            return;
        }
        if let Some(task) = find_task(local, &ctx.injector, stealers) {
            backoff.reset();
            nap = MIN_NAP;
            process(ctx, task, local, visitor);
            ctx.pending.fetch_sub(1, Ordering::SeqCst);
        } else {
            if ctx.pending.load(Ordering::SeqCst) == 0 {
                return;
            }
            if backoff.is_completed() {
                thread::sleep(nap);
                nap = (nap * 2).min(MAX_NAP);
            } else {
                backoff.snooze();
            }
        }
    }
}

fn find_task(
    local: &Worker<Task>,
    injector: &Injector<Task>,
    stealers: &[Stealer<Task>],
) -> Option<Task> {
    local.pop().or_else(|| {
        std::iter::repeat_with(|| {
            injector
                .steal_batch_and_pop(local)
                .or_else(|| stealers.iter().map(Stealer::steal).collect())
        })
        .find(|s| !s.is_retry())
        .and_then(Steal::success)
    })
}

fn process<V: FnMut(Entry, &StatAt) -> WalkState>(
    ctx: &WalkCtx,
    task: Task,
    local: &Worker<Task>,
    visitor: &mut V,
) {
    // children are emitted by their parent's read loop; a root has none, so it
    // self-emits here (as Dir — a non-dir root just fails to open below)
    if matches!(task.anchor, Anchor::Root) {
        let entry = Entry {
            path: task.path.clone(),
            file_type: EntryType::Dir,
            depth: task.depth,
        };
        let stat = StatAt::root(&task.path, ctx.args.follow_symlinks);
        if ctx.opts.wants(entry.file_name(), entry.file_type) {
            if let WalkState::Quit = visitor(entry, &stat) {
                ctx.opts.quit.store(true, Ordering::Relaxed);
                return;
            }
        }
    }
    match descend(ctx, &task, local, visitor) {
        Err(e) if platform::fd_exhausted(&e) => return retry(ctx, task, &e),
        // gone or replaced since its parent was read: a race, not a failure
        Err(e)
            if !matches!(task.anchor, Anchor::Root)
                && matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) => {}
        Err(e) => ctx.opts.errors.report(&task.path, &e),
        Ok(()) => {}
    }
    ctx.progress.fetch_add(1, Ordering::Relaxed);
}

/// Fruitless retries (about 1 ms apart) before fd exhaustion counts as
/// permanent. Only reached when nothing in the walk holds or releases an fd.
const MAX_RETRIES: u32 = 2000;

/// Requeues a task that found no free fd. Queued tasks pin their parents' fds,
/// so just waiting could deadlock: the task first releases its own and is
/// reopened by absolute path, checked to still be the same directory.
fn retry(ctx: &WalkCtx, mut task: Task, err: &io::Error) {
    let id = match &task.anchor {
        Anchor::Path { .. } => None,
        Anchor::Root => Some(None),
        Anchor::Parent(parent) => {
            match platform::id_at(parent, task.leaf(), task.follow) {
                Ok(id) => Some(Some(id)),
                Err(e) => {
                    // vanished: a race, as in `process`
                    if e.kind() != io::ErrorKind::NotFound {
                        ctx.opts.errors.report(&task.path, &e);
                    }
                    return;
                }
            }
        }
    };
    let progress = if let Some(id) = id {
        task.anchor = Anchor::Path { id };
        ctx.progress.fetch_add(1, Ordering::Relaxed) + 1
    } else {
        thread::sleep(Duration::from_millis(1));
        ctx.progress.load(Ordering::Relaxed)
    };
    if progress != task.seen || ctx.reading.load(Ordering::Relaxed) > 0 {
        task.seen = progress;
        task.retries = 0;
    } else if task.retries >= MAX_RETRIES {
        ctx.opts.errors.report(&task.path, err);
        return;
    }
    task.retries += 1;
    ctx.pending.fetch_add(1, Ordering::SeqCst);
    ctx.injector.push(task);
}

/// Opens a task's directory and reads it.
fn descend<V: FnMut(Entry, &StatAt) -> WalkState>(
    ctx: &WalkCtx,
    task: &Task,
    local: &Worker<Task>,
    visitor: &mut V,
) -> io::Result<()> {
    // At depth == max we still emit (the parent did) but never read children.
    if ctx.args.max_depth.is_some_and(|max| task.depth >= max) {
        return Ok(());
    }

    // throttle one token per directory visited (a retry already paid); abort
    // on shutdown
    if let Some(limiter) = ctx.opts.limiter {
        if !matches!(task.anchor, Anchor::Path { .. })
            && !limiter.acquire(&ctx.opts.quit)
        {
            return Ok(());
        }
    }

    let fd = match &task.anchor {
        Anchor::Parent(parent) => {
            platform::open_child(parent, task.leaf(), task.follow)?
        }
        Anchor::Root | Anchor::Path { .. } => {
            platform::open_path(&task.path, task.follow)?
        }
    };
    ctx.reading.fetch_add(1, Ordering::Relaxed);
    let res = read_dir(ctx, task, fd, local, visitor);
    ctx.reading.fetch_sub(1, Ordering::Relaxed);
    res
}

/// Emits every entry of the open directory `fd` inline, enqueueing a descend
/// task only for dirs / followed symlink-dirs.
fn read_dir<V: FnMut(Entry, &StatAt) -> WalkState>(
    ctx: &WalkCtx,
    task: &Task,
    fd: platform::DirFd,
    local: &Worker<Task>,
    visitor: &mut V,
) -> io::Result<()> {
    // anchors this dir's children; refcounting frees the fd once its last
    // still-queued subdir is opened
    let dir = Arc::new(fd);
    let (dev, ino) = platform::dir_id(&dir)?;
    if let Anchor::Path { id: Some(id) } = task.anchor {
        if id != (dev, ino) {
            return Err(io::Error::other("replaced during the walk"));
        }
    }
    if ctx.args.one_filesystem && dev != task.root_dev {
        return Ok(());
    }
    if let Some(anc) = &task.ancestors {
        if anc.contains((dev, ino)) {
            return Ok(()); // symlink cycle
        }
    }
    let child_ancestors = ctx.args.follow_symlinks.then(|| {
        Arc::new(Ancestor { id: (dev, ino), parent: task.ancestors.clone() })
    });
    let child_depth = task.depth + 1;
    // skip subdir tasks that can't read (depth >= max); they'd only pin the fd
    let enqueue_children =
        ctx.args.max_depth.is_none_or(|max| child_depth < max);

    let follow = ctx.args.follow_symlinks;
    platform::for_each_entry(&dir, |leaf, mut ty| {
        // here rather than in the visitor, which filtered entries never reach
        if ctx.opts.quit.load(Ordering::Relaxed) {
            return false;
        }
        // --exclude: skip the entry; a matched dir prunes the subtree (no
        // task → no opendir). Roots never reach here, so are always kept.
        if ctx.opts.exclude.is_some_and(|ex| ex.is_match(leaf)) {
            return true;
        }
        // when following, a symlink counts as its target; a broken one stays
        // a symlink (both like find -L)
        let is_link = ty == EntryType::Symlink;
        if is_link && follow {
            ty = platform::type_at(&dir, leaf, true).unwrap_or(ty);
        }
        let wanted = ctx.opts.wants(leaf, ty);
        let descend = enqueue_children && ty == EntryType::Dir;
        if !wanted && !descend {
            return true;
        }
        let path = join(&task.path, leaf);
        // only a dir that is both emitted and descended needs its path twice
        let child_path = if wanted {
            let child_path = descend.then(|| path.clone());
            let entry = Entry { path, file_type: ty, depth: child_depth };
            // `leaf` anchors the lazy statx on the parent fd
            let stat = StatAt::child(&dir, leaf, follow);
            if let WalkState::Quit = visitor(entry, &stat) {
                ctx.opts.quit.store(true, Ordering::Relaxed);
                return false;
            }
            child_path
        } else {
            Some(path)
        };
        if let Some(path) = child_path {
            ctx.pending.fetch_add(1, Ordering::SeqCst);
            local.push(Task {
                path,
                anchor: Anchor::Parent(Arc::clone(&dir)),
                follow: is_link,
                depth: child_depth,
                root_dev: task.root_dev,
                ancestors: child_ancestors.clone(),
                retries: 0,
                seen: 0,
            });
        }
        true
    })
}

/// `parent.join(leaf)` in one exactly-sized allocation instead of two.
fn join(parent: &Path, leaf: &OsStr) -> PathBuf {
    let mut p =
        PathBuf::with_capacity(parent.as_os_str().len() + 1 + leaf.len());
    p.push(parent);
    p.push(leaf);
    p
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tempfile::TempDir;

    fn base_args(threads: usize) -> Args {
        Args {
            threads,
            idle: false,
            path: vec![],
            follow_symlinks: false,
            one_filesystem: true,
            max_depth: None,
            min_depth: None,
            max_scan_rate: None,
            max_results: None,
            name: None,
            regex: None,
            case_insensitive: false,
            file_type: vec![],
            meta: crate::meta::Predicates::default(),
            path_glob: None,
            iname: vec![],
            ipath_glob: vec![],
            ilname: vec![],
            lname: None,
            access: 0,
            exclude: None,
            null: false,
        }
    }

    fn collect(args: &Args, roots: &[&Path]) -> Vec<PathBuf> {
        let sink = Mutex::new(Vec::new());
        walk_parallel(args, roots, &WalkOpts::default(), || {
            |e: Entry, _: &StatAt| {
                sink.lock().unwrap().push(e.path);
                WalkState::Continue
            }
        });
        sink.into_inner().unwrap()
    }

    // Captures each emitted entry's path together with the depth the walker
    // stamped on it (0 = root, 1 = its children, …).
    fn collect_depths(args: &Args, roots: &[&Path]) -> Vec<(PathBuf, usize)> {
        let sink = Mutex::new(Vec::new());
        walk_parallel(args, roots, &WalkOpts::default(), || {
            |e: Entry, _: &StatAt| {
                sink.lock().unwrap().push((e.path, e.depth));
                WalkState::Continue
            }
        });
        sink.into_inner().unwrap()
    }

    #[test]
    fn entry_depth_reflects_distance_from_root() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("a/b")).unwrap();
        std::fs::write(tmp.path().join("a/b/deep.txt"), b"x").unwrap();
        std::fs::write(tmp.path().join("top.txt"), b"x").unwrap();
        let got = collect_depths(&base_args(4), &[tmp.path()]);
        let depth = |name: &str| {
            got.iter()
                .find(|(p, _)| p.ends_with(name))
                .unwrap_or_else(|| panic!("{name} missing"))
                .1
        };
        assert_eq!(got.iter().find(|(p, _)| p == tmp.path()).unwrap().1, 0);
        assert_eq!(depth("top.txt"), 1);
        assert_eq!(depth("a"), 1);
        assert_eq!(depth("b"), 2);
        assert_eq!(depth("deep.txt"), 3);
    }

    #[test]
    fn emits_root_and_all_descendants() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir(tmp.path().join("a")).unwrap();
        std::fs::write(tmp.path().join("a/f.txt"), b"x").unwrap();
        std::fs::write(tmp.path().join("g.txt"), b"x").unwrap();
        let root = tmp.path();
        let got = collect(&base_args(4), &[root]);
        assert!(got.iter().any(|p| p == root));
        assert!(got.iter().any(|p| p.ends_with("a")));
        assert!(got.iter().any(|p| p.ends_with("a/f.txt")));
        assert!(got.iter().any(|p| p.ends_with("g.txt")));
        assert_eq!(got.len(), 4);
    }

    #[test]
    fn terminates_on_empty_directory() {
        let tmp = TempDir::new().unwrap();
        let got = collect(&base_args(4), &[tmp.path()]);
        assert_eq!(got, vec![tmp.path().to_path_buf()]);
    }

    #[test]
    fn terminates_on_deep_chain() {
        let tmp = TempDir::new().unwrap();
        let mut p = tmp.path().to_path_buf();
        for i in 0..50 {
            p = p.join(format!("d{i}"));
            std::fs::create_dir(&p).unwrap();
        }
        let got = collect(&base_args(4), &[tmp.path()]);
        assert_eq!(got.len(), 51);
    }

    #[test]
    fn max_depth_limits_descent() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("l1/l2")).unwrap();
        std::fs::write(tmp.path().join("l1/l2/deep.txt"), b"x").unwrap();
        let mut args = base_args(4);
        args.max_depth = Some(1);
        let got = collect(&args, &[tmp.path()]);
        assert!(got.iter().any(|p| p.ends_with("l1")));
        assert!(!got.iter().any(|p| p.ends_with("deep.txt")));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_not_followed_by_default() {
        let tmp = TempDir::new().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("inside.txt"), b"x").unwrap();
        std::os::unix::fs::symlink(&real, tmp.path().join("link")).unwrap();
        let got = collect(&base_args(4), &[tmp.path()]);
        assert!(got.iter().any(|p| p.ends_with("link")));
        assert!(!got.iter().any(|p| p.starts_with(tmp.path().join("link"))
            && p.ends_with("inside.txt")));
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_root_is_traversed() {
        // A command-line root that is a symlink to a directory must be walked
        // (find(1) behavior), even with follow_symlinks=false.
        let tmp = TempDir::new().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("inside.txt"), b"x").unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let got = collect(&base_args(4), &[link.as_path()]);
        assert!(
            got.iter().any(|p| p.ends_with("inside.txt")),
            "symlinked root must be descended"
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlink_cycle_does_not_hang() {
        let tmp = TempDir::new().unwrap();
        let a = tmp.path().join("a");
        std::fs::create_dir(&a).unwrap();
        std::os::unix::fs::symlink(&a, a.join("loop")).unwrap();
        let mut args = base_args(4);
        args.follow_symlinks = true;
        let got = collect(&args, &[tmp.path()]);
        assert!(got.iter().any(|p| p.ends_with("a")));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_cycle_is_cut_at_any_distance() {
        // links back to the parent, a middle ancestor and the root, plus one
        // to a sibling, which is no cycle and must be descended
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("a/b/c")).unwrap();
        std::fs::create_dir(root.join("side")).unwrap();
        std::fs::write(root.join("side/f"), b"x").unwrap();
        for (to, link) in [("", "up"), ("a", "mid"), ("side", "sib")] {
            std::os::unix::fs::symlink(
                root.join(to),
                root.join("a/b/c").join(link),
            )
            .unwrap();
        }
        let mut args = base_args(4);
        args.follow_symlinks = true;
        let mut got = collect(&args, &[root]);
        got.sort();
        let mut want = vec![root.to_path_buf()];
        want.extend(
            [
                "a",
                "a/b",
                "a/b/c",
                "a/b/c/mid",
                "a/b/c/sib",
                "a/b/c/sib/f",
                "a/b/c/up",
                "side",
                "side/f",
            ]
            .map(|p| root.join(p)),
        );
        assert_eq!(got, want);
    }

    #[test]
    fn long_ancestor_chain_drops_without_overflow() {
        let mut chain = None;
        for i in 0..1_000_000 {
            chain = Some(Arc::new(Ancestor { id: (0, i), parent: chain }));
        }
        assert!(chain.as_ref().unwrap().contains((0, 0)));
        drop(chain);
    }

    // Like `collect`, but keeps each entry's classified type.
    fn collect_typed(
        args: &Args,
        roots: &[&Path],
    ) -> Vec<(PathBuf, EntryType)> {
        let sink = Mutex::new(Vec::new());
        walk_parallel(args, roots, &WalkOpts::default(), || {
            |e: Entry, _: &StatAt| {
                sink.lock().unwrap().push((e.path, e.file_type));
                WalkState::Continue
            }
        });
        sink.into_inner().unwrap()
    }

    #[test]
    fn multiple_roots_all_traversed() {
        let r1 = TempDir::new().unwrap();
        let r2 = TempDir::new().unwrap();
        std::fs::write(r1.path().join("one.txt"), b"x").unwrap();
        std::fs::write(r2.path().join("two.txt"), b"x").unwrap();
        let got = collect(&base_args(4), &[r1.path(), r2.path()]);
        assert!(got.iter().any(|p| p.ends_with("one.txt")));
        assert!(got.iter().any(|p| p.ends_with("two.txt")));
        // 2 roots + 2 files, each root emitted exactly once
        assert_eq!(got.len(), 4);
    }

    #[test]
    fn hidden_files_are_emitted() {
        // minifind shows dotfiles (unlike the ignore crate's default).
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join(".hidden"), b"x").unwrap();
        std::fs::create_dir(tmp.path().join(".dir")).unwrap();
        let got = collect(&base_args(4), &[tmp.path()]);
        assert!(got.iter().any(|p| p.ends_with(".hidden")));
        assert!(got.iter().any(|p| p.ends_with(".dir")));
    }

    #[test]
    fn no_duplicate_or_lost_entries() {
        // Exact set equality guards against the walker losing or duplicating
        // entries under work stealing.
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir(tmp.path().join("a")).unwrap();
        std::fs::create_dir(tmp.path().join("b")).unwrap();
        std::fs::write(tmp.path().join("a/x.txt"), b"x").unwrap();
        std::fs::write(tmp.path().join("b/y.txt"), b"x").unwrap();
        std::fs::write(tmp.path().join("c.txt"), b"x").unwrap();

        let got = collect(&base_args(8), &[tmp.path()]);
        let mut expected = vec![
            tmp.path().to_path_buf(),
            tmp.path().join("a"),
            tmp.path().join("b"),
            tmp.path().join("a/x.txt"),
            tmp.path().join("b/y.txt"),
            tmp.path().join("c.txt"),
        ];
        let mut sorted = got.clone();
        sorted.sort();
        expected.sort();
        assert_eq!(sorted, expected, "walk must emit each entry exactly once");
        assert_eq!(got.len(), 6, "no duplicates");
    }

    #[test]
    fn max_depth_zero_emits_only_root() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("child.txt"), b"x").unwrap();
        let mut args = base_args(4);
        args.max_depth = Some(0);
        let got = collect(&args, &[tmp.path()]);
        assert_eq!(got, vec![tmp.path().to_path_buf()]);
    }

    #[cfg(unix)]
    #[test]
    fn classifies_entry_types() {
        // A symlink must be reported as Symlink (its own type, not the
        // target's) so `--type` selectors behave like find's default lstat.
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("f.txt"), b"x").unwrap();
        std::fs::create_dir(tmp.path().join("d")).unwrap();
        std::os::unix::fs::symlink(
            tmp.path().join("f.txt"),
            tmp.path().join("l"),
        )
        .unwrap();

        let got = collect_typed(&base_args(4), &[tmp.path()]);
        let ty = |name: &str| {
            got.iter()
                .find(|(p, _)| p.ends_with(name))
                .unwrap_or_else(|| panic!("{name} missing"))
                .1
        };
        assert_eq!(ty("f.txt"), EntryType::File);
        assert_eq!(ty("d"), EntryType::Dir);
        assert_eq!(ty("l"), EntryType::Symlink);
    }

    #[cfg(unix)]
    #[test]
    fn follow_symlinks_descends_into_symlinked_dir() {
        let tmp = TempDir::new().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("inside.txt"), b"x").unwrap();
        std::os::unix::fs::symlink(&real, tmp.path().join("link")).unwrap();

        let mut args = base_args(4);
        args.follow_symlinks = true;
        let got = collect(&args, &[tmp.path()]);
        // reached through the symlink, not just the real path
        assert!(
            got.iter().any(|p| p.starts_with(tmp.path().join("link"))
                && p.ends_with("inside.txt")),
            "follow_symlinks must descend into a symlinked directory"
        );
    }

    #[cfg(unix)]
    #[test]
    fn broken_symlink_emitted_not_descended() {
        // A dangling symlink must be emitted (as a symlink) without error,
        // even when following is enabled (the open simply fails).
        let tmp = TempDir::new().unwrap();
        std::os::unix::fs::symlink(
            "/nonexistent/xyz/abc",
            tmp.path().join("broken"),
        )
        .unwrap();
        let mut args = base_args(4);
        args.follow_symlinks = true;
        let got = collect_typed(&args, &[tmp.path()]);
        let broken = got.iter().find(|(p, _)| p.ends_with("broken"));
        assert!(broken.is_some(), "broken symlink must still be emitted");
        assert_eq!(broken.unwrap().1, EntryType::Symlink);
    }

    // Like `collect`, but with an active `--exclude` glob set (matched against
    // each entry's file name).
    fn collect_excluding(
        args: &Args,
        roots: &[&Path],
        patterns: &[&str],
    ) -> Vec<PathBuf> {
        let pats: Vec<String> =
            patterns.iter().map(|s| (*s).to_string()).collect();
        let set =
            crate::glob::build_glob_set(Some(&pats), args.case_insensitive)
                .unwrap();
        let sink = Mutex::new(Vec::new());
        let opts = WalkOpts { exclude: Some(&set), ..Default::default() };
        walk_parallel(args, roots, &opts, || {
            |e: Entry, _: &StatAt| {
                sink.lock().unwrap().push(e.path);
                WalkState::Continue
            }
        });
        sink.into_inner().unwrap()
    }

    #[test]
    fn exclude_prunes_directory_subtree() {
        // A matched directory is neither emitted nor descended: its whole
        // subtree is pruned before the child's opendir.
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join(".git/objects")).unwrap();
        std::fs::write(tmp.path().join(".git/config"), b"x").unwrap();
        std::fs::write(tmp.path().join("keep.txt"), b"x").unwrap();
        let got = collect_excluding(&base_args(4), &[tmp.path()], &[".git"]);
        assert!(got.iter().any(|p| p.ends_with("keep.txt")));
        assert!(
            !got.iter().any(|p| p.ends_with(".git")),
            "excluded directory must not be emitted"
        );
        assert!(
            !got.iter().any(|p| p.to_string_lossy().contains(".git/")),
            "excluded subtree must be pruned (not descended)"
        );
    }

    #[test]
    fn exclude_hides_matching_file() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("a.tmp"), b"x").unwrap();
        std::fs::write(tmp.path().join("a.txt"), b"x").unwrap();
        let got = collect_excluding(&base_args(4), &[tmp.path()], &["*.tmp"]);
        assert!(got.iter().any(|p| p.ends_with("a.txt")));
        assert!(!got.iter().any(|p| p.ends_with("a.tmp")));
    }

    #[test]
    fn exclude_does_not_drop_the_root() {
        // The starting path is explicit and must survive even if its own name
        // matches an exclude glob.
        let tmp = TempDir::new().unwrap();
        let name =
            tmp.path().file_name().unwrap().to_string_lossy().to_string();
        let got = collect_excluding(&base_args(4), &[tmp.path()], &[&name]);
        assert!(got.iter().any(|p| p == tmp.path()));
    }

    #[cfg(unix)]
    #[test]
    fn followed_symlink_dir_emitted_exactly_once() {
        // A symlink-to-dir under --follow must be emitted once (by its
        // parent's read loop), not a second time by its own descend task.
        let tmp = TempDir::new().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("inside.txt"), b"x").unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let mut args = base_args(4);
        args.follow_symlinks = true;
        let got = collect(&args, &[tmp.path()]);
        let n = got.iter().filter(|p| p.ends_with("link")).count();
        assert_eq!(n, 1, "followed symlink-dir must be emitted exactly once");
    }

    #[cfg(unix)]
    #[test]
    fn fd_exhaustion_retry_is_complete() {
        // Every anchored open fails with EMFILE, so each task must release its
        // parent fd and be retried by path. The seam is process-global, but
        // tests running alongside only take the same (complete) retry path.
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("a/b")).unwrap();
        std::fs::create_dir(tmp.path().join("a/sib")).unwrap();
        std::fs::write(tmp.path().join("a/b/deep.txt"), b"x").unwrap();
        std::fs::write(tmp.path().join("a/sib/s.txt"), b"x").unwrap();

        platform::FORCE_FD_EXHAUSTION.store(true, Ordering::Relaxed);
        let mut got = collect(&base_args(4), &[tmp.path()]);
        platform::FORCE_FD_EXHAUSTION.store(false, Ordering::Relaxed);
        got.sort();

        let mut expected: Vec<PathBuf> =
            ["", "a", "a/b", "a/b/deep.txt", "a/sib", "a/sib/s.txt"]
                .iter()
                .map(|p| tmp.path().join(p))
                .collect();
        expected[0] = tmp.path().to_path_buf();
        assert_eq!(got, expected);
    }

    #[cfg(unix)]
    #[test]
    fn follow_reports_the_target_type() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("f"), b"x").unwrap();
        std::fs::create_dir(tmp.path().join("d")).unwrap();
        for (to, link) in [("f", "lf"), ("d", "ld"), ("gone", "lb")] {
            std::os::unix::fs::symlink(to, tmp.path().join(link)).unwrap();
        }
        let mut args = base_args(4);
        args.follow_symlinks = true;
        let got = collect_typed(&args, &[tmp.path()]);
        let ty = |n: &str| got.iter().find(|(p, _)| p.ends_with(n)).unwrap().1;
        assert_eq!(ty("lf"), EntryType::File);
        assert_eq!(ty("ld"), EntryType::Dir);
        assert_eq!(ty("lb"), EntryType::Symlink, "broken link stays a link");
    }

    #[test]
    fn name_and_type_filters_still_descend() {
        // "a" is rejected by both filters but must be walked regardless
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("a/x.rs")).unwrap();
        std::fs::write(tmp.path().join("a/x.rs/y.rs"), b"x").unwrap();
        std::fs::write(tmp.path().join("a/z.txt"), b"x").unwrap();
        let name = crate::glob::build_glob_set(Some(&["*.rs".into()]), false)
            .unwrap();
        let types = FileType::new(&[crate::args::FileType::File]);
        let opts = WalkOpts {
            name: Some(&name),
            types: Some(types),
            ..Default::default()
        };
        let sink = Mutex::new(Vec::new());
        walk_parallel(&base_args(4), &[tmp.path()], &opts, || {
            |e: Entry, _: &StatAt| {
                sink.lock().unwrap().push(e.path);
                WalkState::Continue
            }
        });
        let got = sink.into_inner().unwrap();
        assert_eq!(got, vec![tmp.path().join("a/x.rs/y.rs")]);
    }

    #[cfg(unix)]
    #[test]
    fn path_reopen_rejects_a_replaced_directory() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir(tmp.path().join("d")).unwrap();
        std::fs::write(tmp.path().join("d/f"), b"x").unwrap();
        let path = tmp.path().join("d");
        let real = platform::path_id(&path).unwrap();
        // (expected identity, entries seen, errors)
        for (id, seen, errors) in [(real, 1, 0), ((real.0, real.1 ^ 1), 0, 1)]
        {
            let args = base_args(2);
            let opts = WalkOpts::default();
            let ctx = WalkCtx {
                args: &args,
                opts: &opts,
                injector: Injector::new(),
                pending: AtomicUsize::new(1),
                reading: AtomicUsize::new(0),
                progress: AtomicUsize::new(0),
            };
            let task = Task {
                path: path.clone(),
                anchor: Anchor::Path { id: Some(id) },
                follow: false,
                depth: 1,
                root_dev: real.0,
                ancestors: None,
                retries: 0,
                seen: 0,
            };
            let mut n = 0;
            let mut visitor = |_: Entry, _: &StatAt| {
                n += 1;
                WalkState::Continue
            };
            process(&ctx, task, &Worker::new_lifo(), &mut visitor);
            assert_eq!((n, opts.errors.count()), (seen, errors));
        }
    }

    #[test]
    fn missing_root_is_reported() {
        let tmp = TempDir::new().unwrap();
        let gone = tmp.path().join("gone");
        let opts = WalkOpts::default();
        walk_parallel(&base_args(2), &[&gone], &opts, || {
            |_: Entry, _: &StatAt| WalkState::Continue
        });
        assert_eq!(opts.errors.count(), 1);
    }

    #[test]
    fn limiter_does_not_change_entry_set() {
        use crate::ratelimit::Limiter;
        use std::num::NonZeroU32;
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir(tmp.path().join("a")).unwrap();
        std::fs::write(tmp.path().join("a/f.txt"), b"x").unwrap();
        std::fs::write(tmp.path().join("g.txt"), b"x").unwrap();

        let mut expected = collect(&base_args(4), &[tmp.path()]);
        expected.sort();

        // high rate: burst covers the tree, so no real sleeping occurs
        let limiter = Limiter::new(NonZeroU32::new(100_000).unwrap());
        let sink = Mutex::new(Vec::new());
        walk_parallel(
            &base_args(4),
            &[tmp.path()],
            &WalkOpts { limiter: Some(&limiter), ..Default::default() },
            || {
                |e: Entry, _: &StatAt| {
                    sink.lock().unwrap().push(e.path);
                    WalkState::Continue
                }
            },
        );
        let mut got = sink.into_inner().unwrap();
        got.sort();

        assert_eq!(got, expected);
    }
}
