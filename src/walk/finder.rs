use crate::{
    DirEntryError, SearchConfig, SearchConfigError, TraversalError,
    fs::{DirEntry, DirEntryLike, DirStream as _, FileType, RawDirEntry},
    util::PrinterBuilder,
    walk::finder_builder::FinderBuilder,
};
use core::{
    ffi::CStr,
    mem,
    mem::MaybeUninit,
    num::{NonZeroU32, NonZeroUsize},
    ops::Deref,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};
use crossbeam_channel::{Receiver, SendError, Sender, bounded};
use crossbeam_deque::{Injector, Steal, Stealer, Worker};
use dashmap::DashSet;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use std::fs::File;
use std::io::{BufRead as _, BufReader, ErrorKind};
use std::os::fd::{AsRawFd as _, BorrowedFd};
use std::{
    ffi::OsStr,
    path::Path,
    sync::{Arc, Mutex},
    thread,
};

/**
The `Finder` struct is the main entry point for the file search.
Its methods are exposed for building the search configuration

The main entry point for file system search operations.

`Finder` provides a high-performance, parallel file system traversal API
with configurable filtering and search criteria. It uses a worker pool for
parallel execution and provides both synchronous and asynchronous result handling.
*/
#[derive(Debug)]
pub struct Finder {
    /// Root directory path for the search operation
    pub(crate) root: Box<OsStr>,
    /// Configuration for search criteria and filtering options
    pub(crate) search_config: SearchConfig,
    /// Filesystem device ID for same-filesystem constraint (optional)
    pub(crate) starting_filesystem: Option<u64>,
    /// Cache for (device, inode) pairs to prevent duplicate traversal with symlinks
    /// Uses `DashSet` for lock-free concurrent access
    pub(crate) inode_cache: Option<DashSet<(u64, u64)>>,
    /// Optionally Collected errors encountered during traversal
    pub(crate) errors: Option<Arc<Mutex<Vec<TraversalError>>>>,
    /// Maximum worker threads used for traversal
    pub(crate) thread_count: NonZeroUsize,
    /// Custom ignore-file matchers added via CLI (`--ignore-file`).
    pub(crate) custom_ignore_matchers: Vec<Arc<Gitignore>>,
    /// Optional custom filter function applied to candidate entries
    pub(crate) filter: Option<fn(&RawDirEntry<'_>) -> bool>,
}

/// Maximum size of a result batch before flushing to the receiver.
const RESULT_BATCH_LIMIT: usize = 256; //TODO TEST DIFFERENT VALUES FOR THIS (256 seems to perform best?)
/// Channel capacity multiplier for result buffering.
const RESULT_CHANNEL_FACTOR: usize = 2;

/// Wrapper that sends batches of items at once over a channel.
struct BatchSender {
    items: Vec<DirEntry>,
    tx: Sender<Vec<DirEntry>>,
    limit: usize,
}

impl BatchSender {
    fn new(tx: Sender<Vec<DirEntry>>, limit: usize) -> Self {
        Self {
            items: Vec::with_capacity(limit),
            tx,
            limit,
        }
    }

    fn send(&mut self, item: DirEntry) -> Result<(), SendError<Vec<DirEntry>>> {
        self.items.push(item);
        if self.items.len() >= self.limit {
            let batch = mem::take(&mut self.items);
            self.tx.send(batch)?;
            self.items = Vec::with_capacity(self.limit);
        }

        Ok(())
    }

    fn flush(&mut self) -> Result<(), SendError<Vec<DirEntry>>> {
        if self.items.is_empty() {
            return Ok(());
        }

        let batch = mem::take(&mut self.items);
        self.tx.send(batch)?;
        self.items = Vec::with_capacity(self.limit);
        Ok(())
    }
}
// on drop, we need to flush the buffers.
impl Drop for BatchSender {
    fn drop(&mut self) {
        if self.flush().is_err() {}
    }
}

struct PendingGuard<'guard> {
    pending: &'guard AtomicUsize,
    shutdown_flag: &'guard AtomicBool,
}

impl<'guard> PendingGuard<'guard> {
    const fn new(pending: &'guard AtomicUsize, shutdown_flag: &'guard AtomicBool) -> Self {
        Self {
            pending,
            shutdown_flag,
        }
    }
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        //the thread that performs the final decrement will see the up‑to‑date value
        // (thanks to the acquire half) and can then safely signal shutdown.
        let remaining = self.pending.fetch_sub(1, Ordering::AcqRel) - 1;
        if remaining == 0 {
            self.shutdown_flag.store(true, Ordering::Relaxed)
        }
    }
}

struct WorkItem {
    pub dir: DirEntry,
    pub ignore_ctx: Option<Arc<IgnoreContext>>,
}

impl WorkItem {
    #[inline]
    pub fn get_context(self) -> (DirEntry, Option<Arc<IgnoreContext>>) {
        (self.dir, self.ignore_ctx)
    }
}

struct IgnoreContext {
    parent: Option<Arc<Self>>,
    matcher: Option<Arc<Gitignore>>,
    repo_active: bool,
}

impl IgnoreContext {
    fn empty() -> Arc<Self> {
        Arc::new(Self {
            parent: None,
            matcher: None,
            repo_active: false,
        })
    }

    fn child(parent: Arc<Self>, matcher: Option<Arc<Gitignore>>, repo_active: bool) -> Arc<Self> {
        Arc::new(Self {
            parent: Some(parent),
            matcher,
            repo_active,
        })
    }
}

impl Deref for IgnoreContext {
    type Target = Self;

    fn deref(&self) -> &Self::Target {
        self
    }
}

#[inline]
fn find_task(
    local: &Worker<WorkItem>,
    injector: &Injector<WorkItem>,
    stealers: &[Stealer<WorkItem>],
) -> Option<WorkItem> {
    // Fast path: our own queue.
    local.pop().or_else(|| {
        // Slow path: keep trying until we get a definitive answer
        // (a task, or "nothing anywhere available"), retrying only on contention.
        core::iter::repeat_with(|| {
            injector
                .steal_batch_and_pop(local)
                .or_else(|| stealers.iter().map(Stealer::steal).collect())
        })
        .find(|steal| !steal.is_retry())
        .and_then(Steal::success)
    })
}
struct WorkerContext<'ctx> {
    local: &'ctx Worker<WorkItem>,
    pending: &'ctx AtomicUsize,
    shutdown_flag: &'ctx AtomicBool,
}

impl WorkerContext<'_> {
    #[inline]
    fn signal_shutdown(&self) {
        self.shutdown_flag.store(true, Ordering::Relaxed);
    }

    #[inline]
    fn is_shutting_down(&self) -> bool {
        self.shutdown_flag.load(Ordering::Relaxed)
    }

    /// Queues a directory for processing. Returns `false` if shutdown was requested
    #[inline]
    fn enqueue_dir(&self, dir: DirEntry, ignore_ctx: Option<&Arc<IgnoreContext>>) -> bool {
        if self.is_shutting_down() {
            return false;
        }

        // Increment *before* pushing, so the count can never reach zero while
        // this work item is still outstanding.
        self.pending.fetch_add(1, Ordering::Relaxed);
        self.local.push(WorkItem {
            dir,
            ignore_ctx: ignore_ctx.cloned(),
        }); //specifically we want to clone this part of the linkedlist(inherited ignorecontexts for the subsequent directory opening context)
        true
    }
}
/// The Finder struct is used to find files in your filesystem
impl Finder {
    /// Create a new Finder instance.
    #[must_use]
    #[inline]
    pub fn init<A>(root: A) -> FinderBuilder
    where
        A: AsRef<OsStr>,
    {
        FinderBuilder::new(root)
    }

    /// Returns a reference to the underlying root
    #[inline]
    #[must_use]
    pub const fn root_dir(&self) -> &OsStr {
        &self.root
    }

    /**
    Returns an iterator over the collected errors from the traversal

    Returns an iterator if error collection is enabled,
    or an empty iterator if error collection is disabled or the lock failed
    */
    #[allow(clippy::missing_inline_in_public_items)]
    #[cold]
    pub fn errors(&self) -> impl Iterator<Item = TraversalError> + '_ {
        self.errors
            .as_ref()
            .and_then(|arc| arc.lock().ok())
            .map(|guard| guard.clone())
            .unwrap_or_default()
            .into_iter()
    }

    /// Returns the shared traversal error storage when error collection is enabled.
    #[must_use]
    #[allow(clippy::missing_inline_in_public_items)]
    pub fn error_store(&self) -> Option<Arc<Mutex<Vec<TraversalError>>>> {
        self.errors.clone()
    }

    /**
    Records an error from directory traversal if error collection is enabled.

    This method safely attempts to lock and push the error to the collection.
    If error collection is disabled or the lock fails, the error is silently dropped.
    */
    #[inline(never)]
    #[cold]
    fn record_error(&self, dir: DirEntry, error: DirEntryError) {
        if let Some(mut errors) = self.errors.as_ref().and_then(|arc| arc.lock().ok()) {
            errors.push(TraversalError { dir, error })
        }
    }

    /**
    Checks if an entry should be ignored based on path matching and gitignore rules.
    */
    #[inline]
    fn should_ignore_entry<T: DirEntryLike>(
        &self,
        entry: &T,
        ignore_ctx: Option<&IgnoreContext>,
        traverse: bool,
    ) -> bool {
        self.matches_ignore_path(entry) || self.is_gitignored(entry, ignore_ctx, traverse)
    }

    /**
    Traverse the directory tree starting from the root and return an iterator for the found entries.

    This method initiates a parallel directory traversal using a worker pool. The traversal runs
    in background threads and sends batches of directory entries through a bounded channel.

    # Returns
    Returns an iterator that yields directory entries as they are discovered by the background
    worker threads.

    # Errors
    Returns `Err(SearchConfigError)` if:
    - The root path cannot be converted to a `DirEntry` (`TraversalError`)
    - The root directory is not traversable (`NotADirectory`)
    - The root directory is inaccessible due to permissions (`TraversalError`)


    # Performance Notes
    - Uses a bounded channel to provide backpressure when the consumer slows down
    - Entries are sent in batches to minimise channel contention
    - Traversal runs in parallel using fixed worker threads
    */ //TODO! more accurate error stuff
    #[inline]
    pub fn traverse(
        self,
    ) -> core::result::Result<impl Iterator<Item = DirEntry>, SearchConfigError> {
        let thread_count = self.thread_count.get();
        let result_buffer = thread_count.saturating_mul(RESULT_CHANNEL_FACTOR).max(1);
        let (sender, receiver): (_, Receiver<Vec<DirEntry>>) = bounded(result_buffer);
        let injector = Arc::new(Injector::new());
        let pending = Arc::new(AtomicUsize::new(1));
        let shutdown_flag = Arc::new(AtomicBool::new(false));

        let mut workers = Vec::with_capacity(thread_count);
        let mut stealers = Vec::with_capacity(thread_count);
        for _ in 0..thread_count {
            let worker = Worker::new_lifo();
            stealers.push(worker.stealer());
            workers.push(worker);
        }
        let stealers_shared = Arc::new(stealers);

        let entry = DirEntry::new(self.root_dir()).map_err(SearchConfigError::TraversalError)?;

        if !entry.is_traversable() {
            return Err(SearchConfigError::NotADirectory);
        }

        let is_git_ignore_enabled = self.is_gitignore_enabled();
        let finder = Arc::new(self);

        injector.push(WorkItem {
            dir: entry,
            ignore_ctx: is_git_ignore_enabled.then(|| finder.initial_ignore_context()),
        });

        for (index, worker) in workers.into_iter().enumerate() {
            let finder_shared = Arc::clone(&finder);
            let sender_shared = sender.clone();
            let pending_shared = Arc::clone(&pending);
            let shutdown_flag_shared = Arc::clone(&shutdown_flag);
            let injector_shared = Arc::clone(&injector);
            let stealers_pool = Arc::clone(&stealers_shared);

            thread::spawn(move || {
                let mut batch_sender = BatchSender::new(sender_shared, RESULT_BATCH_LIMIT);
                // Per-worker path-buffer slot: reclaimed from one directory via
                // `DirIter::to_raw_storage` and reused for the next, so the allocation is
                // amortised across every directory this thread visits.
                let mut dir_storage: Option<Vec<MaybeUninit<u8>>> = None;

                let local_stealers: Vec<_> = stealers_pool
                    .iter()
                    .enumerate()
                    .filter(|&(idx, _)| idx != index)
                    .map(|(_, stealer)| stealer.clone())
                    .collect();

                loop {
                    let shutting_down = shutdown_flag_shared.load(Ordering::Relaxed);

                    if shutting_down && worker.is_empty() && injector_shared.is_empty() {
                        break;
                    }

                    let Some(work_item) = find_task(&worker, &injector_shared, &local_stealers)
                    else {
                        if shutting_down {
                            break;
                        }
                        thread::yield_now();
                        continue;
                    };

                    let _pending_guard = PendingGuard::new(&pending_shared, &shutdown_flag_shared);

                    let ctx = WorkerContext {
                        local: &worker,
                        pending: &pending_shared,
                        shutdown_flag: &shutdown_flag_shared,
                    };

                    finder_shared.process_directory(
                        work_item,
                        &mut batch_sender,
                        &ctx,
                        &mut dir_storage,
                    );
                }
            });
        }

        Ok(receiver.into_iter().flatten())
    }

    /**
    Build a [`PrinterBuilder`] from this finder.

    This is a convenience method that starts traversal and returns a configured printer
    builder containing:
    - the traversal result iterator
    - collected error storage (when enabled in the finder configuration)

    Use the returned builder to configure output behaviour (limit, sorting, colour,
    null-terminated output, and error printing) and then call `.print()`.

    # Errors
    Returns a [`SearchConfigError`] if traversal setup fails.
    */
    #[allow(clippy::missing_inline_in_public_items)] // Don't bloat code gen.
    pub fn build_printer(
        self,
    ) -> core::result::Result<PrinterBuilder<impl Iterator<Item = DirEntry>>, SearchConfigError>
    {
        let er = self.errors.clone();
        self.traverse().map(|it| PrinterBuilder::new(it).errors(er))
    }

    /// Determines if a directory should be sent through the channel
    #[inline]
    fn should_send_dir<T: DirEntryLike>(&self, dir: &T) -> bool {
        // use a placeholder type since it doesnt matter
        dir.depth() != 0 && self.file_filter(dir, None)
        // Don't send root
    }

    /// Determines if a directory should be traversed and caches the result
    #[inline]
    fn should_traverse<T: DirEntryLike>(&self, dir: &T, opt_fd: Option<BorrowedFd>) -> bool {
        match (dir.file_type(), self.is_following_symlinks()) {
            // Regular directory - always traversable
            (FileType::Directory, _) => true,

            // Symlink - follow only if enabled and it points to a directory (result is cached)
            (FileType::Symlink, true) => dir.check_symlink_traversibility_at(opt_fd),

            // Everything else, including symlinks we don't follow
            _ => false,
        }
    }
    /// Filters out hidden files if configured to do so
    #[inline]
    fn keep_hidden<T: DirEntryLike>(&self, dir: &T) -> bool {
        !self.search_config.hide_hidden || !dir.is_hidden()
        // Some efficient boolean short circuits here to avoid checking
    }

    /// Applies the configured search-criteria filters (extension, path, type, size, time) to
    /// an entry. Generic over [`DirEntryLike`] so it can run on borrowed entries before any
    /// allocation of an owned [`DirEntry`] takes place.
    #[inline]
    fn matches_filters<T: DirEntryLike>(&self, dir: &T, opt_fd: Option<BorrowedFd>) -> bool {
        // arrange the filters by order of costliness
        self.search_config.matches_extension(&dir.file_name())
            && self
                .search_config
                .matches_path(dir, !self.search_config.file_name_only)
            && self.search_config.matches_type_at(dir, opt_fd.as_ref())
            && self.search_config.matches_size_at(dir, opt_fd.as_ref())
            && self.search_config.matches_time_at(dir, opt_fd.as_ref())
            && self.search_config.matches_owner_at(dir, opt_fd.as_ref())
    }

    /// Applies custom file filtering logic, running the user-supplied predicate (if any) last
    /// on a borrowed [`RawDirEntry`], so no owned [`DirEntry`] is allocated.
    #[inline]
    fn file_filter<T: DirEntryLike>(&self, dir: &T, opt_fd: Option<BorrowedFd<'_>>) -> bool {
        self.matches_filters(dir, opt_fd)
            && self
                .filter
                .is_none_or(|predicate| predicate(&RawDirEntry::from(dir)))
    }

    ///Parses `<dir>/.gitignore`, opened relative to the directory's own fd.
    #[inline]
    fn parse_gitignore_file(base_dir: &Path, filedes: BorrowedFd) -> Option<Arc<Gitignore>> {
        let file = File::from(crate::fs::unix::open_file_at(&filedes, c".gitignore").ok()?);

        let mut builder = GitignoreBuilder::new(base_dir);
        // Avoid using a full path look up in the internals of ignore
        // Just read from the file and manually filter.
        for (index, line_result) in BufReader::new(file).lines().enumerate() {
            let raw_line = match line_result {
                Ok(line) => line,
                Err(err) if err.kind() == ErrorKind::InvalidData => continue, // not UTF-8, skip like `add`
                Err(_) => break,
            };
            // Match Git's handling of .gitignore files
            let line = if index == 0 {
                raw_line.trim_start_matches('\u{feff}')
            } else {
                &raw_line
            };
            #[allow(clippy::let_underscore_must_use)]
            // Invalid globs are skipped
            let _ = builder.add_line(None, line);
        }

        builder.build().ok().map(Arc::new)
    }

    #[inline]
    fn initial_ignore_context(&self) -> Arc<IgnoreContext> {
        self.custom_ignore_matchers
            .iter()
            .fold(IgnoreContext::empty(), |ctx, matcher| {
                IgnoreContext::child(ctx, Some(Arc::clone(matcher)), false)
            })
    }

    #[inline]
    fn has_git_dir(fdes: BorrowedFd) -> bool {
        use libc::{AT_SYMLINK_NOFOLLOW, fstatat, stat};
        const GITFILE: &CStr = c".git";

        let result: Result<stat, DirEntryError> =
            stat_syscall!(fstatat, fdes, GITFILE.as_ptr(), AT_SYMLINK_NOFOLLOW);

        // A `.git` file (worktrees/submodules) also marks a repo, so accept any existing entry
        // except a symlink; directories are the common case.
        result.is_ok_and(|st| {
            let ft = FileType::from(&st);
            ft.is_dir() || ft.is_regular_file()
        })
    }
    #[inline]
    const fn is_gitignore_enabled(&self) -> bool {
        self.search_config.respect_gitignore
    }

    #[inline]
    const fn is_following_symlinks(&self) -> bool {
        self.search_config.follow_symlinks
    }

    #[inline]
    fn build_ignore_context<T: DirEntryLike>(
        dir: &T,
        filedes: BorrowedFd,
        mparent: Option<Arc<IgnoreContext>>,
    ) -> Option<Arc<IgnoreContext>> {
        debug_assert!(dir.is_dir() || dir.is_symlink(), "");
        let parent = mparent?;
        let repo_active = parent.repo_active || Self::has_git_dir(filedes);

        let local_matcher = repo_active
            .then(|| Self::parse_gitignore_file(dir.as_path(), filedes))
            .flatten();

        // Nothing new at this level: reuse the parent instead of allocating another node.
        if local_matcher.is_none() && repo_active == parent.repo_active {
            return Some(parent);
        }

        Some(IgnoreContext::child(parent, local_matcher, repo_active))
    }

    #[inline]
    #[must_use]
    /// Returns the maximal depth this will traverse to, if set.
    pub const fn depth(&self) -> Option<NonZeroU32> {
        self.search_config.depth
    }
    #[inline]
    fn is_gitignored<T: DirEntryLike>(
        &self,
        dir: &T,
        mctx: Option<&IgnoreContext>,
        is_dir: bool,
    ) -> bool {
        // If ctx is Some, gitignore is enabled.
        let Some(ctx) = mctx else {
            return false;
        };
        debug_assert!(
            self.is_gitignore_enabled(),
            "ctx present but gitignore disabled"
        );

        // Nothing to match against: no active repo and no custom --ignore-file matchers.
        if !ctx.repo_active && self.custom_ignore_matchers.is_empty() {
            return false;
        }

        let mut node: Option<&IgnoreContext> = Some(ctx);

        // Walk child -> root by reference. The closest matcher with a decisive
        // (ignore or whitelist) result wins, like git's precedence rules.
        while let Some(n) = node {
            if let Some(matcher) = n.matcher.as_deref() {
                let matched = matcher.matched(dir.as_path(), is_dir);
                if matched.is_whitelist() {
                    return false;
                }
                if matched.is_ignore() {
                    return true;
                }
            }
            node = n.parent.as_deref();
        }

        false
    }

    /**
    Advanced filtering for directories and symlinks with filesystem constraints.

    Handles same-filesystem constraints, inode caching, and symlink resolution
    to prevent infinite loops and duplicate traversal.
    */
    #[inline]
    #[allow(clippy::cast_sign_loss)]
    #[allow(unfulfilled_lint_expectations)] // for systems with 32bit `st_dev`
    #[allow(unused)] // fix a bug in rust-analyzer TODO check if this can be removed. (buggy on only THIS system ffs)
    fn directory_or_symlink_filter<T: DirEntryLike>(&self, dir: &T) -> bool {
        let inode_cache = self.inode_cache.as_ref();
        let start_fs = self.starting_filesystem;

        debug_assert_eq!(
            inode_cache.is_some(),
            self.is_following_symlinks(),
            "inode cache must be present iff following symlinks"
        );

        // Stat the entry, check it is a directory (unless already known), check
        // the filesystem boundary, then (if following symlinks) record the inode.
        let passes = |is_already_known_dir: bool| {
            dir.get_stat().is_ok_and(|stat| {
                (is_already_known_dir || FileType::from(&stat).is_dir())
                    && start_fs.is_none_or(|start_dev| start_dev == access_stat!(stat, st_dev))
                    && inode_cache.is_none_or(|cache| {
                        cache.insert((access_stat!(stat, st_dev), access_stat!(stat, st_ino)))
                    })
            })
        };

        match dir.file_type() {
            // Fast path: no stat at all when there's nothing to check
            FileType::Directory => (inode_cache.is_none() && start_fs.is_none()) || passes(true),
            // Symlinks only matter when following; they must resolve to a directory
            FileType::Symlink if inode_cache.is_some() => passes(false),

            _ => false,
        }
    }
    #[inline]
    fn matches_ignore_path<T: DirEntryLike>(&self, dir: &T) -> bool {
        self.search_config.matches_ignore_path(dir.as_bytes())
    }

    #[inline]
    fn handle_depth_limit<T: DirEntryLike>(
        &self,
        dir: &T,
        should_send: bool,
        sender: &mut BatchSender,
        ctx: &WorkerContext<'_>,
    ) -> bool {
        if self
            .depth()
            .is_some_and(|depth| dir.depth() >= depth.get() as _)
        {
            if should_send && sender.send(dir.into()).is_err() {
                ctx.signal_shutdown()
            } // Cloning costs very little here.
            return false; // Depth limit reached, stop processing
        }
        true // Continue processing
    }
    /**
    Recursively processes a directory, sending found files to a channel.

    This method uses a work-queue traversal with worker threads to process
    directories in parallel.

    `storage` is a per-worker-thread slot holding the path buffer reclaimed (via
    [`DirIter::to_raw_storage`](crate::fs::DirIter::to_raw_storage)) from the directory this
    thread processed previously. When present it is handed to `read_direntries_with_storage!`
    for this directory instead of letting a fresh buffer be allocated, and is refilled with
    this call's own buffer before returning, so the allocation is amortised across every
    directory a given worker thread visits rather than repeated per directory.
    */
    #[inline]
    fn process_directory(
        &self,
        work_item: WorkItem,
        sender: &mut BatchSender,
        ctx: &WorkerContext<'_>,
        storage: &mut Option<Vec<MaybeUninit<u8>>>,
    ) {
        let (dir, parent_ignore_ctx): (DirEntry, _) = work_item.get_context(); // ensure types stay in right order.
        debug_assert!(dir.is_traversable(), "dev test");

        if self.should_ignore_entry(&dir, parent_ignore_ctx.as_deref(), true)
            || !self.directory_or_symlink_filter(&dir)
        // Check for same filesystem/recursive symlinks etc, if so, return to avoid a loop/unnecessary info
        {
            return;
        }
        let should_send_dir_or_symlink = self.should_send_dir(&dir); // If we've gotten here, the dir must be a directory!
        if !self.handle_depth_limit(&dir, should_send_dir_or_symlink, sender, ctx) {
            return;
        }
        // a macro to select the best implementation for your device (simplifying the code here)
        // On Linux/Android/Solaris/Illumos/etc, use getdents
        // on MacOS/FreeBSD, use getdirentries(64)
        // Otherwise use readdir
        //
        // Reuse the buffer reclaimed from the last directory this worker processed when one is
        // available, instead of always allocating a fresh one.
        let mut entries = match storage.take().map_or_else(
            || read_direntries!(dir),
            |buf| read_direntries_with_storage!(dir, buf),
        ) {
            Ok(iter) => iter,
            Err(err) => {
                // indicated with a cold annotation
                self.record_error(dir, err);
                return;
            }
        };

        // SAFETY: `fd` stays valid for the loop body since `entries` (and its owned fd) outlives it;
        // constructing the `BorrowedFd` this way (instead of borrowing `entries.fd` directly) avoids
        // holding a borrow of `entries` across the raw-pointer loop below.
        let fd = unsafe { BorrowedFd::borrow_raw(entries.as_raw_fd()) };
        let opt_fd = Some(fd); //dirty hack, need to revisit my approach

        // I need to figure out how to use 'openat' style on opening queued file descriptors
        // Unfortunately queueing file descriptors will fail once file descriptors go past ulimit
        let current_ignore_ctx = Self::build_ignore_context(&dir, fd, parent_ignore_ctx);

        // Drive the raw stream directly (`DirStream::next_pointer` + `Metadata::construct_raw_direntry`)
        // instead of the `Iterator` impl (which always allocates an owned `DirEntry`). This builds a
        // borrowed `RawDirEntry` per entry, so entries dropped by `keep_hidden`/`should_ignore_entry`
        // cost no allocation; only entries we actually enqueue or send pay for `.into()`.

        // Set when the loop below needs to abort processing early (shutdown requested), so the
        // early `return` can happen *after* the buffer is reclaimed into `storage` below.
        let mut should_abort = false;

        while let Some(drnt) = entries.fd.next_pointer() {
            skip_dot_or_dot_dot_entries!(drnt, continue);
            let entry = entries.meta.construct_raw_direntry(drnt);

            let traversable = self.should_traverse(&entry, opt_fd);

            if !self.keep_hidden(&entry)
                || self.should_ignore_entry(&entry, current_ignore_ctx.as_deref(), traversable)
                || (!traversable && !self.file_filter(&entry, opt_fd))
            {
                continue;
            }

            // Single conversion/allocation site, shared by both the traverse and send paths.
            let owned: DirEntry = entry.into();
            if traversable {
                if !ctx.enqueue_dir(owned, current_ignore_ctx.as_ref()) {
                    should_abort = true;
                    break;
                }
                continue;
            }

            if sender.send(owned).is_err() {
                ctx.signal_shutdown();
                should_abort = true;
                break;
            }
        }

        // Reclaim this directory's buffer for the next one this worker thread processes,
        // regardless of how the loop above ended (`fd`/`opt_fd` are raw-fd copies, not borrows
        // of `entries`, so this is the last use of `entries` either way).
        *storage = Some(entries.to_raw_storage());

        if should_abort {
            return;
        }

        // Checking if we should send directories
        if should_send_dir_or_symlink && sender.send(dir).is_err() {
            ctx.signal_shutdown();
        }
    }
}
