//! Native-primary platform watching and an explicitly selected polling fallback.
//!
//! The native adapter uses notify's recommended OS backend. Polling remains deliberately bounded
//! and is sufficient as a fallback because overflow always requests a complete refresh.

use super::{
    PlatformWatcherPort, RepositoryWatchPlan, RepositoryWatcherPort, TemporaryPathRules,
    WatchBatch, WatchChange, WatchChangeKind, WatchError, WatchErrorKind, WatchScope, WatchTarget,
};
use notify::event::ModifyKind;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher, WatcherKind};
use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

const NATIVE_CHANNEL_CAPACITY: usize = 4096;
const NATIVE_BATCH_LIMIT: usize = 4096;
const NATIVE_MAX_WATCH_ROOTS: usize = 50_000;
const FALLBACK_POLL_INTERVAL: Duration = Duration::from_millis(500);
const FALLBACK_MAX_EVENTS: usize = 4096;
const FALLBACK_MAX_ENTRIES: usize = 50_000;
/// A polling scan may take at most this share of the time between scans (1/n): a tree that
/// takes 100 ms to scan is scanned at most every two seconds.
const POLLING_COST_FACTOR: u32 = 20;
/// How often a tree too large to poll completely asks for a full refresh, which covers the
/// part the bounded scan cannot see.
const TRUNCATED_REFRESH_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug)]
pub struct NativeWatcherFactory {
    channel_capacity: usize,
    batch_limit: usize,
}

impl Default for NativeWatcherFactory {
    fn default() -> Self {
        Self::native_primary()
    }
}

impl NativeWatcherFactory {
    pub const fn native_primary() -> Self {
        Self {
            channel_capacity: NATIVE_CHANNEL_CAPACITY,
            batch_limit: NATIVE_BATCH_LIMIT,
        }
    }

    /// Configures bounded callback and publication capacities.
    ///
    /// # Errors
    ///
    /// Both capacities must be nonzero.
    pub fn with_bounds(channel_capacity: usize, batch_limit: usize) -> Result<Self, WatchError> {
        if channel_capacity == 0 || batch_limit == 0 {
            return Err(WatchError::new(
                WatchErrorKind::Capacity,
                "native watcher capacities must be nonzero",
            ));
        }
        Ok(Self {
            channel_capacity,
            batch_limit,
        })
    }

    fn backend_kind() -> WatcherKind {
        <RecommendedWatcher as Watcher>::kind()
    }

    pub fn native_backend_available() -> bool {
        validate_native_backend(Self::backend_kind()).is_ok()
    }
}

impl PlatformWatcherPort for NativeWatcherFactory {
    fn covers_recursively(&self) -> bool {
        native_recursive()
    }

    fn watch(
        &self,
        plan: &RepositoryWatchPlan,
    ) -> Result<Box<dyn RepositoryWatcherPort>, WatchError> {
        validate_native_backend(Self::backend_kind())?;
        Ok(Box::new(NativeRepositoryWatcher::new(
            plan.targets.clone(),
            plan.excluded_worktree_roots.clone(),
            plan.temporary_paths.clone(),
            self.channel_capacity,
            self.batch_limit,
        )?))
    }
}

fn validate_native_backend(kind: WatcherKind) -> Result<(), WatchError> {
    match kind {
        WatcherKind::PollWatcher | WatcherKind::NullWatcher => Err(WatchError::new(
            WatchErrorKind::Unsupported,
            "notify recommended a polling or null watcher where a native backend is required",
        )),
        WatcherKind::Inotify
        | WatcherKind::Fsevent
        | WatcherKind::Kqueue
        | WatcherKind::ReadDirectoryChangesWatcher => Ok(()),
        _ => Err(WatchError::new(
            WatchErrorKind::Unsupported,
            "notify recommended an unknown watcher backend",
        )),
    }
}

type NativeMessage = notify::Result<Event>;

fn native_recursive() -> bool {
    matches!(
        <RecommendedWatcher as Watcher>::kind(),
        WatcherKind::Fsevent | WatcherKind::ReadDirectoryChangesWatcher
    )
}

type NativeWakeup = Arc<dyn Fn() + Send + Sync>;

pub struct NativeRepositoryWatcher {
    watcher: Option<RecommendedWatcher>,
    receiver: Receiver<NativeMessage>,
    overflow: Arc<AtomicBool>,
    wakeup: Arc<Mutex<Option<NativeWakeup>>>,
    targets: Vec<WatchTarget>,
    // Shared with the backend callback so exclusions can change without a registration gap.
    excluded_worktree_roots: Arc<RwLock<Vec<PathBuf>>>,
    watched: BTreeMap<PathBuf, RecursiveMode>,
    batch_limit: usize,
    temporary_paths: TemporaryPathRules,
}

impl NativeRepositoryWatcher {
    fn new(
        targets: Vec<WatchTarget>,
        excluded_worktree_roots: Vec<PathBuf>,
        temporary_paths: TemporaryPathRules,
        channel_capacity: usize,
        batch_limit: usize,
    ) -> Result<Self, WatchError> {
        let (sender, receiver) = mpsc::sync_channel(channel_capacity);
        let overflow = Arc::new(AtomicBool::new(false));
        let callback_overflow = Arc::clone(&overflow);
        let wakeup: Arc<Mutex<Option<NativeWakeup>>> = Arc::new(Mutex::new(None));
        let callback_wakeup = Arc::clone(&wakeup);
        let callback_targets = targets.clone();
        let excluded_worktree_roots = Arc::new(RwLock::new(excluded_worktree_roots));
        let callback_exclusions = Arc::clone(&excluded_worktree_roots);
        let callback_temporary = temporary_paths.clone();
        let watcher = notify::recommended_watcher(move |message| {
            send_native_message(
                &sender,
                &callback_overflow,
                &callback_wakeup,
                &callback_targets,
                &callback_exclusions
                    .read()
                    .unwrap_or_else(PoisonError::into_inner),
                &callback_temporary,
                message,
            );
        })
        .map_err(|error| native_initialization_error("create native watcher", &error))?;
        let mut native = Self {
            watcher: Some(watcher),
            receiver,
            overflow,
            wakeup,
            targets,
            excluded_worktree_roots,
            watched: BTreeMap::new(),
            batch_limit,
            temporary_paths,
        };
        native.ensure_watches()?;
        Ok(native)
    }

    fn ensure_watches(&mut self) -> Result<(), WatchError> {
        let desired = desired_watch_roots(
            &self.targets,
            &self
                .excluded_worktree_roots
                .read()
                .unwrap_or_else(PoisonError::into_inner),
            native_recursive(),
        )?;
        let watcher = self
            .watcher
            .as_mut()
            .ok_or_else(|| WatchError::new(WatchErrorKind::Closed, "native watcher is closed"))?;
        let vanished: Vec<_> = self
            .watched
            .iter()
            .filter(|(path, _)| !path.is_dir())
            .map(|(path, _)| path.clone())
            .collect();
        for path in vanished {
            let _ = watcher.unwatch(&path);
            self.watched.remove(&path);
        }
        for (path, mode) in desired {
            if self.watched.get(&path) == Some(&mode) {
                continue;
            }
            if self.watched.contains_key(&path) {
                let _ = watcher.unwatch(&path);
            }
            watcher
                .watch(&path, mode)
                .map_err(|error| native_initialization_error("register native watch", &error))?;
            self.watched.insert(path, mode);
        }
        Ok(())
    }

    fn absorb(&self, message: NativeMessage, batch: &mut WatchBatch) {
        match message {
            Ok(event) => {
                batch.overflow |= event.need_rescan();
                if event.kind.is_access() {
                    return;
                }
                let kind = map_event_kind(event.kind);
                for path in event.paths {
                    if !self.path_is_relevant(&path) {
                        continue;
                    }
                    if batch.changes.len() < self.batch_limit {
                        batch.changes.push(WatchChange { path, kind });
                    } else {
                        batch.overflow = true;
                    }
                }
            }
            Err(error) => {
                batch.overflow = true;
                for path in error.paths {
                    if self.path_is_relevant(&path) && batch.changes.len() < self.batch_limit {
                        batch.changes.push(WatchChange {
                            path,
                            kind: WatchChangeKind::Modified,
                        });
                    }
                }
            }
        }
    }

    fn path_is_relevant(&self, path: &Path) -> bool {
        path_is_relevant_to_targets(
            path,
            &self.targets,
            &self
                .excluded_worktree_roots
                .read()
                .unwrap_or_else(PoisonError::into_inner),
            &self.temporary_paths,
        )
    }
}

impl RepositoryWatcherPort for NativeRepositoryWatcher {
    fn set_wakeup(&mut self, wakeup: NativeWakeup) -> bool {
        *self.wakeup.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(&wakeup));
        // Notify once in case events arrived between watch creation and wakeup registration.
        wakeup();
        true
    }

    fn update_exclusions(&mut self, excluded_worktree_roots: &[PathBuf]) -> bool {
        // Explicit-watch backends skip ignored directories while registering, so only a
        // recursive registration is independent of the exclusions.
        if !native_recursive() {
            return false;
        }
        excluded_worktree_roots.clone_into(
            &mut self
                .excluded_worktree_roots
                .write()
                .unwrap_or_else(PoisonError::into_inner),
        );
        true
    }

    fn wait(&mut self, timeout: Duration) -> Result<WatchBatch, WatchError> {
        let mut batch = WatchBatch {
            changes: Vec::new(),
            overflow: self.overflow.swap(false, Ordering::AcqRel),
        };
        if !batch.overflow {
            match self.receiver.recv_timeout(timeout) {
                Ok(message) => self.absorb(message, &mut batch),
                Err(mpsc::RecvTimeoutError::Timeout) => return Ok(batch),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(WatchError::new(
                        WatchErrorKind::Closed,
                        "native watcher callback channel closed",
                    ));
                }
            }
        }
        loop {
            match self.receiver.try_recv() {
                Ok(message) => self.absorb(message, &mut batch),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    batch.overflow = true;
                    break;
                }
            }
        }
        batch.overflow |= self.overflow.swap(false, Ordering::AcqRel);
        let watch_tree_changed = batch.changes.iter().any(|change| {
            (matches!(
                change.kind,
                WatchChangeKind::Created | WatchChangeKind::Renamed
            ) && change.path.is_dir())
                || (matches!(
                    change.kind,
                    WatchChangeKind::Removed | WatchChangeKind::Renamed
                ) && self.watched.contains_key(&change.path))
        });
        if watch_tree_changed {
            self.ensure_watches()?;
        }
        Ok(batch)
    }
}

impl Drop for NativeRepositoryWatcher {
    fn drop(&mut self) {
        // Dropping the backend first stops its callback thread and disconnects its sender before
        // the receiver and filter state are released.
        drop(self.watcher.take());
    }
}

fn send_native_message(
    sender: &SyncSender<NativeMessage>,
    overflow: &AtomicBool,
    wakeup: &Mutex<Option<NativeWakeup>>,
    targets: &[WatchTarget],
    excluded_worktree_roots: &[PathBuf],
    temporary_paths: &TemporaryPathRules,
    message: NativeMessage,
) {
    match &message {
        Ok(event) if event.kind.is_access() => return,
        Ok(event)
            if !event.paths.is_empty()
                && !event.paths.iter().any(|path| {
                    path_is_relevant_to_targets(
                        path,
                        targets,
                        excluded_worktree_roots,
                        temporary_paths,
                    )
                }) =>
        {
            return;
        }
        Err(error)
            if !error.paths.is_empty()
                && !error.paths.iter().any(|path| {
                    path_is_relevant_to_targets(
                        path,
                        targets,
                        excluded_worktree_roots,
                        temporary_paths,
                    )
                }) =>
        {
            return;
        }
        Ok(_) | Err(_) => {}
    }
    let notify_caller = match sender.try_send(message) {
        Ok(()) => true,
        Err(mpsc::TrySendError::Full(_)) => {
            overflow.store(true, Ordering::Release);
            true
        }
        Err(mpsc::TrySendError::Disconnected(_)) => false,
    };
    if notify_caller {
        let callback = wakeup
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(callback) = callback {
            callback();
        }
    }
}

fn path_is_relevant_to_targets(
    path: &Path,
    targets: &[WatchTarget],
    excluded_worktree_roots: &[PathBuf],
    temporary_paths: &TemporaryPathRules,
) -> bool {
    if temporary_paths.matches(path) {
        return false;
    }
    let inside_common_metadata = targets.iter().any(|target| {
        target.scope == WatchScope::CommonGitDirectory
            && !target.recursive
            && path.starts_with(&target.path)
    });
    targets.iter().any(|target| {
        if target.scope == WatchScope::Worktree && inside_common_metadata {
            return false;
        }
        if target.scope != WatchScope::Worktree
            && path
                .strip_prefix(&target.path)
                .is_ok_and(is_fsmonitor_daemon_state)
        {
            return false;
        }
        if target.scope == WatchScope::Worktree
            && excluded_worktree_roots
                .iter()
                .any(|excluded| path == excluded || path.starts_with(excluded))
        {
            return false;
        }
        if target.recursive {
            path == target.path || path.starts_with(&target.path)
        } else {
            path == target.path
        }
    })
}

/// Whether a path below a Git metadata target belongs to Git's built-in file system monitor: its
/// IPC socket (`fsmonitor--daemon.ipc`) or its sync cookies (`fsmonitor--daemon/cookies/*`). Every
/// status query creates and deletes a cookie in the worktree's Git directory. For a linked worktree
/// that directory lies below `<common>/worktrees`, which every worktree of the repository watches,
/// so reporting cookies would refresh the repository after each of its own status scans.
fn is_fsmonitor_daemon_state(relative: &Path) -> bool {
    relative.components().any(|component| {
        component
            .as_os_str()
            .as_encoded_bytes()
            .starts_with(b"fsmonitor--daemon")
    })
}

fn desired_watch_roots(
    targets: &[WatchTarget],
    excluded_worktree_roots: &[PathBuf],
    native_recursive: bool,
) -> Result<BTreeMap<PathBuf, RecursiveMode>, WatchError> {
    let mut roots = BTreeMap::new();
    let metadata_roots = targets
        .iter()
        .filter_map(|target| match target.scope {
            WatchScope::CommonGitDirectory => Some(target.path.clone()),
            WatchScope::Index => target.path.parent().map(Path::to_path_buf),
            _ => None,
        })
        .collect::<Vec<_>>();
    for target in targets {
        if target.recursive && target.path.is_dir() {
            if native_recursive {
                insert_watch_mode(&mut roots, target.path.clone(), RecursiveMode::Recursive);
            } else {
                add_directory_watch_roots(
                    &target.path,
                    target.scope == WatchScope::Worktree,
                    excluded_worktree_roots,
                    &metadata_roots,
                    &mut roots,
                )?;
            }
            if let Some(parent) = target.path.parent() {
                insert_watch_mode(
                    &mut roots,
                    parent.to_path_buf(),
                    RecursiveMode::NonRecursive,
                );
            }
        } else {
            let root = nearest_existing_directory(&target.path)?;
            insert_watch_mode(&mut roots, root, RecursiveMode::NonRecursive);
        }
    }
    if native_recursive {
        // A recursive registration already covers every descendant target. Keeping nested roots
        // needlessly restarts the FSEvents stream once per registration on macOS.
        let recursive = roots
            .iter()
            .filter_map(|(path, mode)| (*mode == RecursiveMode::Recursive).then_some(path.clone()))
            .collect::<Vec<_>>();
        roots.retain(|path, _| {
            !recursive
                .iter()
                .any(|parent| path != parent && path.starts_with(parent))
        });
    }
    Ok(roots)
}

fn add_directory_watch_roots(
    root: &Path,
    worktree_scope: bool,
    excluded_worktree_roots: &[PathBuf],
    metadata_roots: &[PathBuf],
    roots: &mut BTreeMap<PathBuf, RecursiveMode>,
) -> Result<(), WatchError> {
    let mut pending = vec![root.to_path_buf()];
    while let Some(path) = pending.pop() {
        if worktree_scope
            && (excluded_worktree_roots
                .iter()
                .any(|excluded| path == excluded.as_path() || path.starts_with(excluded))
                || metadata_roots
                    .iter()
                    .any(|metadata| path == metadata.as_path() || path.starts_with(metadata)))
        {
            continue;
        }
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(io_error(&path, &error)),
        };
        if !metadata.file_type().is_dir() {
            continue;
        }
        if roots.len() == NATIVE_MAX_WATCH_ROOTS && !roots.contains_key(&path) {
            return Err(WatchError::new(
                WatchErrorKind::Capacity,
                "repository contains too many non-ignored directories to watch",
            ));
        }
        insert_watch_mode(roots, path.clone(), RecursiveMode::NonRecursive);
        let children = fs::read_dir(&path).map_err(|error| io_error(&path, &error))?;
        for child in children {
            let child = child.map_err(|error| io_error(&path, &error))?;
            if child
                .file_type()
                .map_err(|error| io_error(&child.path(), &error))?
                .is_dir()
            {
                pending.push(child.path());
            }
        }
    }
    Ok(())
}

fn insert_watch_mode(
    roots: &mut BTreeMap<PathBuf, RecursiveMode>,
    path: PathBuf,
    mode: RecursiveMode,
) {
    roots
        .entry(path)
        .and_modify(|existing| {
            if mode == RecursiveMode::Recursive {
                *existing = RecursiveMode::Recursive;
            }
        })
        .or_insert(mode);
}

fn nearest_existing_directory(path: &Path) -> Result<PathBuf, WatchError> {
    let mut candidate = if path.is_dir() {
        Some(path)
    } else {
        path.parent()
    };
    while let Some(current) = candidate {
        if current.is_dir() {
            return Ok(current.to_path_buf());
        }
        candidate = current.parent();
    }
    Err(WatchError::new(
        WatchErrorKind::Io,
        format!("no existing parent directory for {}", path.display()),
    ))
}

fn map_event_kind(kind: EventKind) -> WatchChangeKind {
    match kind {
        EventKind::Create(_) => WatchChangeKind::Created,
        EventKind::Remove(_) => WatchChangeKind::Removed,
        EventKind::Modify(ModifyKind::Name(_)) => WatchChangeKind::Renamed,
        EventKind::Modify(_) | EventKind::Any | EventKind::Other | EventKind::Access(_) => {
            WatchChangeKind::Modified
        }
    }
}

fn native_initialization_error(context: &str, error: &notify::Error) -> WatchError {
    let kind = match error.kind {
        notify::ErrorKind::MaxFilesWatch => WatchErrorKind::Capacity,
        _ => WatchErrorKind::Io,
    };
    WatchError::new(kind, format!("{context}: {error}"))
}

#[derive(Clone, Copy, Debug)]
pub struct PollingWatcherFactory {
    poll_interval: Duration,
    max_events: usize,
    max_entries: usize,
}

impl PollingWatcherFactory {
    /// Constructs the conservative, explicitly selected fallback. Production composition must not
    /// silently treat this as the native-primary backend.
    pub const fn bounded_fallback() -> Self {
        Self {
            poll_interval: FALLBACK_POLL_INTERVAL,
            max_events: FALLBACK_MAX_EVENTS,
            max_entries: FALLBACK_MAX_ENTRIES,
        }
    }

    /// Configures deterministic bounds, primarily for tests and constrained platforms.
    ///
    /// # Errors
    ///
    /// All bounds must be nonzero.
    pub fn with_bounds(
        poll_interval: Duration,
        max_events: usize,
        max_entries: usize,
    ) -> Result<Self, WatchError> {
        if poll_interval.is_zero() || max_events == 0 || max_entries == 0 {
            return Err(WatchError::new(
                WatchErrorKind::Capacity,
                "watcher bounds must be nonzero",
            ));
        }
        Ok(Self {
            poll_interval,
            max_events,
            max_entries,
        })
    }

    pub const fn policy(&self) -> PollingPolicy {
        PollingPolicy {
            poll_interval: self.poll_interval,
            max_events: self.max_events,
            max_entries: self.max_entries,
        }
    }

    /// Measures one bounded snapshot without starting a watcher.
    ///
    /// # Errors
    ///
    /// Returns a typed filesystem error if a watched path cannot be inspected.
    pub fn measure_snapshot(
        &self,
        plan: &RepositoryWatchPlan,
    ) -> Result<PollingScanMeasurement, WatchError> {
        let started = Instant::now();
        let snapshot = snapshot(
            &plan.targets,
            &plan.excluded_worktree_roots,
            &plan.temporary_paths,
            self.max_entries,
        )?;
        Ok(PollingScanMeasurement {
            entries: snapshot.entries.len(),
            elapsed: started.elapsed(),
            overflow: snapshot.overflow,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PollingPolicy {
    pub poll_interval: Duration,
    pub max_events: usize,
    pub max_entries: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PollingScanMeasurement {
    pub entries: usize,
    pub elapsed: Duration,
    pub overflow: bool,
}

impl PlatformWatcherPort for PollingWatcherFactory {
    fn watch(
        &self,
        plan: &RepositoryWatchPlan,
    ) -> Result<Box<dyn RepositoryWatcherPort>, WatchError> {
        Ok(Box::new(PollingRepositoryWatcher::with_temporary_paths(
            plan.targets.clone(),
            plan.excluded_worktree_roots.clone(),
            plan.temporary_paths.clone(),
            PollingPolicy {
                poll_interval: self.poll_interval,
                max_events: self.max_events,
                max_entries: self.max_entries,
            },
        )?))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum EntryKind {
    File,
    Directory,
    Symlink,
    Other,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Fingerprint {
    kind: EntryKind,
    len: u64,
    modified: Option<SystemTime>,
}

struct Snapshot {
    entries: HashMap<OsString, Fingerprint>,
    overflow: bool,
}

pub struct PollingRepositoryWatcher {
    targets: Vec<WatchTarget>,
    excluded_worktree_roots: Vec<PathBuf>,
    baseline: HashMap<OsString, Fingerprint>,
    poll_interval: Duration,
    max_events: usize,
    max_entries: usize,
    temporary_paths: TemporaryPathRules,
    /// When the next scan may start: `poll_interval` after the last one, or longer when
    /// scanning is expensive (see [`POLLING_COST_FACTOR`]).
    next_scan: Instant,
    /// Whether the last snapshot stopped at `max_entries`.
    truncated: bool,
    /// When a truncated tree last asked for a full refresh.
    truncated_refresh: Option<Instant>,
}

impl PollingRepositoryWatcher {
    /// Uses the default [`TemporaryPathRules`].
    ///
    /// # Errors
    ///
    /// Returns filesystem and capacity errors encountered while establishing the baseline.
    pub fn new(
        targets: Vec<WatchTarget>,
        excluded_worktree_roots: Vec<PathBuf>,
        poll_interval: Duration,
        max_events: usize,
        max_entries: usize,
    ) -> Result<Self, WatchError> {
        Self::with_temporary_paths(
            targets,
            excluded_worktree_roots,
            TemporaryPathRules::default(),
            PollingPolicy {
                poll_interval,
                max_events,
                max_entries,
            },
        )
    }

    /// # Errors
    ///
    /// Returns filesystem and capacity errors encountered while establishing the baseline.
    pub fn with_temporary_paths(
        targets: Vec<WatchTarget>,
        excluded_worktree_roots: Vec<PathBuf>,
        temporary_paths: TemporaryPathRules,
        policy: PollingPolicy,
    ) -> Result<Self, WatchError> {
        let PollingPolicy {
            poll_interval,
            max_events,
            max_entries,
        } = policy;
        if poll_interval.is_zero() || max_events == 0 || max_entries == 0 {
            return Err(WatchError::new(
                WatchErrorKind::Capacity,
                "watcher bounds must be nonzero",
            ));
        }
        let started = Instant::now();
        let initial = snapshot(
            &targets,
            &excluded_worktree_roots,
            &temporary_paths,
            max_entries,
        )?;
        let next_scan = next_scan_after(started, poll_interval);
        Ok(Self {
            targets,
            excluded_worktree_roots,
            baseline: initial.entries,
            poll_interval,
            max_events,
            max_entries,
            temporary_paths,
            next_scan,
            // The registration's own rescan covers the part a truncated baseline misses.
            truncated: initial.overflow,
            truncated_refresh: initial.overflow.then(Instant::now),
        })
    }

    fn scan(&mut self) -> Result<WatchBatch, WatchError> {
        let started = Instant::now();
        let current = snapshot(
            &self.targets,
            &self.excluded_worktree_roots,
            &self.temporary_paths,
            self.max_entries,
        )?;
        self.next_scan = next_scan_after(started, self.poll_interval);
        let mut differences: Vec<(&OsString, WatchChangeKind)> = Vec::new();
        for (path, before) in &self.baseline {
            match current.entries.get(path) {
                None => differences.push((path, WatchChangeKind::Removed)),
                Some(after) if after != before => {
                    differences.push((path, WatchChangeKind::Modified));
                }
                Some(_) => {}
            }
        }
        for path in current.entries.keys() {
            if !self.baseline.contains_key(path) {
                differences.push((path, WatchChangeKind::Created));
            }
        }
        differences.sort_unstable_by(|left, right| left.0.cmp(right.0));
        let mut overflow = differences.len() > self.max_events;
        let changes = differences
            .into_iter()
            .take(self.max_events)
            .map(|(path, kind)| WatchChange {
                path: PathBuf::from(path),
                kind,
            })
            .collect();
        // A tree larger than the bound hides changes beyond it: ask for a full refresh when the
        // scan first stops short and then only now and then, not after every scan (each one would
        // run a complete status).
        if current.overflow {
            let now = Instant::now();
            let due = !self.truncated
                || self.truncated_refresh.is_none_or(|last| {
                    now.saturating_duration_since(last) >= TRUNCATED_REFRESH_INTERVAL
                });
            if due {
                overflow = true;
                self.truncated_refresh = Some(now);
            }
        } else {
            self.truncated_refresh = None;
        }
        self.truncated = current.overflow;
        self.baseline = current.entries;
        Ok(WatchBatch { changes, overflow })
    }
}

/// When the scan that started at `started` (and ends now) lets the next one begin.
fn next_scan_after(started: Instant, poll_interval: Duration) -> Instant {
    let finished = Instant::now();
    let cost = finished.saturating_duration_since(started);
    finished + poll_interval.max(cost.saturating_mul(POLLING_COST_FACTOR))
}

impl RepositoryWatcherPort for PollingRepositoryWatcher {
    /// Scans when the next scan is due, so callers that wait without a timeout in a loop do not
    /// rescan the tree on every call.
    fn wait(&mut self, timeout: Duration) -> Result<WatchBatch, WatchError> {
        let deadline = Instant::now() + timeout;
        loop {
            let now = Instant::now();
            if now >= self.next_scan {
                let batch = self.scan()?;
                if batch.overflow || !batch.changes.is_empty() {
                    return Ok(batch);
                }
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(WatchBatch {
                    changes: Vec::new(),
                    overflow: false,
                });
            }
            thread::sleep(self.next_scan.min(deadline).saturating_duration_since(now));
        }
    }
}

fn snapshot(
    targets: &[WatchTarget],
    excluded_worktree_roots: &[PathBuf],
    temporary_paths: &TemporaryPathRules,
    max_entries: usize,
) -> Result<Snapshot, WatchError> {
    let mut entries = HashMap::new();
    let mut overflow = false;
    // The worktree root contains the main worktree's Git directory, so judge every scanned path
    // against all metadata targets rather than only the one being scanned.
    let metadata_roots = targets
        .iter()
        .filter(|target| target.scope != WatchScope::Worktree)
        .map(|target| target.path.as_path())
        .collect::<Vec<_>>();
    for target in targets {
        scan_path(
            &target.path,
            target.recursive,
            &metadata_roots,
            target.scope == WatchScope::Worktree,
            excluded_worktree_roots,
            temporary_paths,
            &mut entries,
            max_entries,
            &mut overflow,
        )?;
    }
    Ok(Snapshot { entries, overflow })
}

#[allow(clippy::too_many_arguments)]
fn scan_path(
    path: &Path,
    recursive: bool,
    metadata_roots: &[&Path],
    worktree_scope: bool,
    excluded_worktree_roots: &[PathBuf],
    temporary_paths: &TemporaryPathRules,
    entries: &mut HashMap<OsString, Fingerprint>,
    max_entries: usize,
    overflow: &mut bool,
) -> Result<(), WatchError> {
    if temporary_paths.matches(path)
        || metadata_roots
            .iter()
            .any(|root| path.strip_prefix(root).is_ok_and(is_fsmonitor_daemon_state))
        || (worktree_scope
            && excluded_worktree_roots
                .iter()
                .any(|excluded| path == excluded || path.starts_with(excluded)))
    {
        return Ok(());
    }
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(io_error(path, &error)),
    };
    if entries.len() >= max_entries && !entries.contains_key(path.as_os_str()) {
        *overflow = true;
        return Ok(());
    }
    let file_type = metadata.file_type();
    let kind = if file_type.is_file() {
        EntryKind::File
    } else if file_type.is_dir() {
        EntryKind::Directory
    } else if file_type.is_symlink() {
        EntryKind::Symlink
    } else {
        EntryKind::Other
    };
    entries.insert(
        path.as_os_str().to_owned(),
        Fingerprint {
            kind,
            len: if file_type.is_dir() {
                0
            } else {
                metadata.len()
            },
            modified: if file_type.is_dir() {
                None
            } else {
                metadata.modified().ok()
            },
        },
    );
    if recursive && file_type.is_dir() && !*overflow {
        let children = fs::read_dir(path).map_err(|error| io_error(path, &error))?;
        for child in children {
            let child = child.map_err(|error| io_error(path, &error))?;
            scan_path(
                &child.path(),
                true,
                metadata_roots,
                worktree_scope,
                excluded_worktree_roots,
                temporary_paths,
                entries,
                max_entries,
                overflow,
            )?;
            if *overflow {
                break;
            }
        }
    }
    Ok(())
}

fn io_error(path: &Path, error: &io::Error) -> WatchError {
    WatchError::new(
        WatchErrorKind::Io,
        format!("could not watch {}: {error}", path.display()),
    )
}

#[cfg(test)]
mod p02_native_watch_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

    static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(1);

    #[test]
    fn polling_and_null_backends_are_rejected_as_native_primary() {
        assert_eq!(
            validate_native_backend(WatcherKind::PollWatcher)
                .unwrap_err()
                .kind,
            WatchErrorKind::Unsupported
        );
        assert_eq!(
            validate_native_backend(WatcherKind::NullWatcher)
                .unwrap_err()
                .kind,
            WatchErrorKind::Unsupported
        );
    }

    #[test]
    fn disconnected_native_callback_drops_messages_without_panicking() {
        let (sender, receiver) = mpsc::sync_channel(1);
        drop(receiver);
        let overflow = AtomicBool::new(false);
        let wakeup = Mutex::new(None);
        send_native_message(
            &sender,
            &overflow,
            &wakeup,
            &[],
            &[],
            &TemporaryPathRules::default(),
            Ok(Event::new(EventKind::Other)),
        );
        assert!(!overflow.load(Ordering::Acquire));
    }

    #[test]
    fn callback_discards_access_and_git_object_events_before_the_bounded_queue() {
        let targets = vec![
            WatchTarget {
                path: PathBuf::from("/repo"),
                recursive: true,
                scope: WatchScope::Worktree,
            },
            WatchTarget {
                path: PathBuf::from("/repo/.git"),
                recursive: false,
                scope: WatchScope::CommonGitDirectory,
            },
            WatchTarget {
                path: PathBuf::from("/repo/.git/refs"),
                recursive: true,
                scope: WatchScope::Refs,
            },
        ];
        assert!(path_is_relevant_to_targets(
            Path::new("/repo/src/main.rs"),
            &targets,
            &[],
            &TemporaryPathRules::default(),
        ));
        assert!(path_is_relevant_to_targets(
            Path::new("/repo/.git/refs/heads/main"),
            &targets,
            &[],
            &TemporaryPathRules::default(),
        ));
        assert!(!path_is_relevant_to_targets(
            Path::new("/repo/.git/objects/aa/object"),
            &targets,
            &[],
            &TemporaryPathRules::default(),
        ));
        assert!(!path_is_relevant_to_targets(
            Path::new("/repo/target/debug/binary"),
            &targets,
            &[PathBuf::from("/repo/target")],
            &TemporaryPathRules::default(),
        ));
        assert!(path_is_relevant_to_targets(
            Path::new("/repo/.git/refs/heads/main"),
            &targets,
            &[PathBuf::from("/repo/target")],
            &TemporaryPathRules::default(),
        ));

        let (sender, receiver) = mpsc::sync_channel(1);
        let overflow = AtomicBool::new(false);
        let wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        let wakeup: Mutex<Option<NativeWakeup>> = Mutex::new(Some(Arc::new(move || {
            wakes_cb.fetch_add(1, AtomicOrdering::Relaxed);
        })));
        let access = Event::new(EventKind::Access(notify::event::AccessKind::Any))
            .add_path(PathBuf::from("/repo/src/main.rs"));
        send_native_message(
            &sender,
            &overflow,
            &wakeup,
            &targets,
            &[],
            &TemporaryPathRules::default(),
            Ok(access),
        );
        let object = Event::new(EventKind::Create(notify::event::CreateKind::File))
            .add_path(PathBuf::from("/repo/.git/objects/aa/object"));
        send_native_message(
            &sender,
            &overflow,
            &wakeup,
            &targets,
            &[],
            &TemporaryPathRules::default(),
            Ok(object),
        );
        assert_eq!(wakes.load(AtomicOrdering::Relaxed), 0);
        let source = Event::new(EventKind::Modify(ModifyKind::Any))
            .add_path(PathBuf::from("/repo/src/main.rs"));
        send_native_message(
            &sender,
            &overflow,
            &wakeup,
            &targets,
            &[],
            &TemporaryPathRules::default(),
            Ok(source),
        );

        assert_eq!(wakes.load(AtomicOrdering::Relaxed), 1);
        assert!(receiver.try_recv().is_ok());
        assert!(!overflow.load(Ordering::Acquire));
    }

    #[test]
    fn callback_discards_ignored_burst_before_the_bounded_queue() {
        let targets = vec![WatchTarget {
            path: PathBuf::from("/repo"),
            recursive: true,
            scope: WatchScope::Worktree,
        }];
        let excluded_worktree_roots = vec![PathBuf::from("/repo/target")];
        let (sender, receiver) = mpsc::sync_channel(1);
        let overflow = AtomicBool::new(false);
        let wakeup = Mutex::new(None);

        for number in 0..500 {
            let ignored = Event::new(EventKind::Create(notify::event::CreateKind::File))
                .add_path(PathBuf::from(format!("/repo/target/ignored-{number}")));
            send_native_message(
                &sender,
                &overflow,
                &wakeup,
                &targets,
                &excluded_worktree_roots,
                &TemporaryPathRules::default(),
                Ok(ignored),
            );
        }
        let source = Event::new(EventKind::Modify(ModifyKind::Any))
            .add_path(PathBuf::from("/repo/src/main.rs"));
        send_native_message(
            &sender,
            &overflow,
            &wakeup,
            &targets,
            &excluded_worktree_roots,
            &TemporaryPathRules::default(),
            Ok(source),
        );

        let queued = receiver.try_recv().unwrap().unwrap();
        assert_eq!(queued.paths, vec![PathBuf::from("/repo/src/main.rs")]);
        assert!(receiver.try_recv().is_err());
        assert!(!overflow.load(Ordering::Acquire));
    }

    #[test]
    fn watch_roots_use_native_recursion_or_explicit_filtered_directories() {
        let root = std::env::temp_dir().join(format!(
            "devmil-git-native-watch-roots-{}-{}",
            std::process::id(),
            NEXT_DIRECTORY.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        fs::create_dir_all(root.join("src/nested")).unwrap();
        fs::create_dir_all(root.join("target/debug/deps")).unwrap();
        fs::create_dir_all(root.join(".git/objects/aa")).unwrap();
        fs::create_dir_all(root.join(".git/refs/heads")).unwrap();
        let targets = vec![
            WatchTarget {
                path: root.clone(),
                recursive: true,
                scope: WatchScope::Worktree,
            },
            WatchTarget {
                path: root.join(".git/index"),
                recursive: false,
                scope: WatchScope::Index,
            },
            WatchTarget {
                path: root.join(".git"),
                recursive: false,
                scope: WatchScope::CommonGitDirectory,
            },
            WatchTarget {
                path: root.join(".git/refs"),
                recursive: true,
                scope: WatchScope::Refs,
            },
        ];

        let roots = desired_watch_roots(&targets, &[root.join("target")], false).unwrap();
        assert!(roots.contains_key(&root));
        assert!(roots.contains_key(&root.join("src/nested")));
        assert!(roots.contains_key(&root.join(".git/refs/heads")));
        assert!(!roots.contains_key(&root.join("target")));
        assert!(!roots.contains_key(&root.join("target/debug/deps")));
        assert!(!roots.contains_key(&root.join(".git/objects")));
        assert!(roots
            .values()
            .all(|mode| *mode == RecursiveMode::NonRecursive));

        let native_roots = desired_watch_roots(&targets, &[root.join("target")], true).unwrap();
        assert_eq!(native_roots.get(&root), Some(&RecursiveMode::Recursive));
        assert_eq!(
            native_roots.len(),
            2,
            "only the recursive worktree and its replacement-detection parent need registration"
        );
        assert!(!native_roots.contains_key(&root.join(".git/refs")));
        assert!(!native_roots.contains_key(&root.join("src")));
        assert!(!native_roots.contains_key(&root.join("target")));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn native_recursive_coverage_preserves_external_metadata_roots() {
        let root = std::env::temp_dir().join(format!(
            "devmil-watch-linked-{}-{}",
            std::process::id(),
            NEXT_DIRECTORY.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        fs::create_dir_all(root.join("worktree/src")).unwrap();
        fs::create_dir_all(root.join("external/refs/heads")).unwrap();
        let targets = vec![
            WatchTarget {
                path: root.join("worktree"),
                recursive: true,
                scope: WatchScope::Worktree,
            },
            WatchTarget {
                path: root.join("worktree/src"),
                recursive: true,
                scope: WatchScope::Worktree,
            },
            WatchTarget {
                path: root.join("external/refs"),
                recursive: true,
                scope: WatchScope::Refs,
            },
            WatchTarget {
                path: root.join("external/index"),
                recursive: false,
                scope: WatchScope::Index,
            },
        ];
        let roots = desired_watch_roots(&targets, &[], true).unwrap();
        assert_eq!(roots.len(), 4);
        assert_eq!(
            roots.get(&root.join("worktree")),
            Some(&RecursiveMode::Recursive)
        );
        assert!(!roots.contains_key(&root.join("worktree/src")));
        assert_eq!(
            roots.get(&root.join("external/refs")),
            Some(&RecursiveMode::Recursive)
        );
        assert_eq!(
            roots.get(&root.join("external")),
            Some(&RecursiveMode::NonRecursive)
        );
        assert_eq!(roots.get(&root), Some(&RecursiveMode::NonRecursive));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn pruned_native_registration_still_observes_index_and_reference_changes() {
        let directory = std::env::temp_dir().join(format!(
            "devmil-watch-metadata-{}-{}",
            std::process::id(),
            NEXT_DIRECTORY.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        fs::create_dir_all(directory.join(".git/refs/heads")).unwrap();
        let root = fs::canonicalize(&directory).unwrap();
        let index = root.join(".git/index");
        let reference = root.join(".git/refs/heads/main");
        let targets = vec![
            WatchTarget {
                path: root.clone(),
                recursive: true,
                scope: WatchScope::Worktree,
            },
            WatchTarget {
                path: index.clone(),
                recursive: false,
                scope: WatchScope::Index,
            },
            WatchTarget {
                path: root.join(".git/refs"),
                recursive: true,
                scope: WatchScope::Refs,
            },
        ];
        let mut watcher = NativeRepositoryWatcher::new(
            targets,
            Vec::new(),
            TemporaryPathRules::default(),
            64,
            64,
        )
        .unwrap();
        fs::write(&index, b"index").unwrap();
        fs::write(&reference, b"ref").unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut observed = std::collections::BTreeSet::new();
        while std::time::Instant::now() < deadline
            && !(observed.contains(&index) && observed.contains(&reference))
        {
            observed.extend(
                watcher
                    .wait(Duration::from_millis(100))
                    .unwrap()
                    .changes
                    .into_iter()
                    .map(|change| change.path),
            );
        }
        assert!(
            observed.contains(&index),
            "index event was lost after recursive root pruning"
        );
        assert!(
            observed.contains(&reference),
            "reference event was lost after recursive root pruning"
        );
        drop(watcher);
        fs::remove_dir_all(directory).unwrap();
    }

    fn worktree_plans(root: &Path) -> [RepositoryWatchPlan; 2] {
        use crate::types::{RepositoryId, RepositoryPath, WorktreeId};
        let common = root.join("main/.git");
        let repository = RepositoryId::new(RepositoryPath::new(&common).unwrap());
        [
            RepositoryWatchPlan::for_worktree(WorktreeId::new(
                repository.clone(),
                RepositoryPath::new(root.join("main")).unwrap(),
                RepositoryPath::new(&common).unwrap(),
            )),
            RepositoryWatchPlan::for_worktree(WorktreeId::new(
                repository,
                RepositoryPath::new(root.join("linked")).unwrap(),
                RepositoryPath::new(common.join("worktrees/linked")).unwrap(),
            )),
        ]
    }

    #[test]
    fn fsmonitor_cookies_of_any_worktree_do_not_refresh_the_repository() {
        // Git's built-in monitor creates and deletes a cookie in the worktree's Git directory on
        // every status query. Reporting them made each linked-worktree scan refresh the linked
        // and the main worktree again, forever.
        let relevant = |plan: &RepositoryWatchPlan, path: &str| {
            path_is_relevant_to_targets(
                Path::new(path),
                &plan.targets,
                &[],
                &TemporaryPathRules::default(),
            )
        };
        for plan in worktree_plans(Path::new("/r")) {
            for noise in [
                "/r/main/.git/worktrees/linked/fsmonitor--daemon/cookies/123-4",
                "/r/main/.git/worktrees/linked/fsmonitor--daemon/cookies",
                "/r/main/.git/worktrees/linked/fsmonitor--daemon.ipc",
                "/r/main/.git/fsmonitor--daemon/cookies/123-4",
                "/r/main/.git/fsmonitor--daemon.ipc",
            ] {
                assert!(
                    !relevant(&plan, noise),
                    "{noise} refreshed {:?}",
                    plan.worktree
                );
            }
            for change in [
                "/r/main/.git/worktrees/linked/HEAD",
                "/r/main/.git/refs/heads/feature",
                "/r/main/.git/HEAD",
            ] {
                assert!(relevant(&plan, change), "{change} was dropped");
            }
        }
        let [main, linked] = worktree_plans(Path::new("/r"));
        assert!(relevant(&main, "/r/main/.git/index"));
        assert!(relevant(&linked, "/r/main/.git/worktrees/linked/index"));
        // A worktree file that merely shares the name is still user content.
        assert!(relevant(&linked, "/r/linked/fsmonitor--daemon/notes.txt"));
    }

    #[test]
    fn polling_snapshots_skip_fsmonitor_cookies_in_linked_worktree_metadata() {
        let root = polling_directory("fsmonitor", 0);
        let cookies = root.join("main/.git/worktrees/linked/fsmonitor--daemon/cookies");
        fs::create_dir_all(&cookies).unwrap();
        fs::create_dir_all(root.join("linked")).unwrap();
        let [main, _] = worktree_plans(&root);
        let mut watcher = PollingRepositoryWatcher::new(
            main.targets,
            Vec::new(),
            Duration::from_millis(1),
            64,
            1_000,
        )
        .unwrap();
        fs::write(cookies.join("123-4"), b"").unwrap();
        let quiet = watcher.scan().unwrap();
        assert!(quiet.changes.is_empty(), "{:?}", quiet.changes);
        let head = root.join("main/.git/worktrees/linked/HEAD");
        fs::write(&head, b"ref: refs/heads/feature\n").unwrap();
        let batch = watcher.scan().unwrap();
        assert!(batch.changes.iter().any(|change| change.path == head));
        fs::remove_dir_all(root).unwrap();
    }

    fn polling_directory(name: &str, files: usize) -> PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "devmil-watch-{name}-{}-{}",
            std::process::id(),
            NEXT_DIRECTORY.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        fs::create_dir_all(&directory).unwrap();
        for file in 0..files {
            fs::write(directory.join(format!("file-{file}")), b"x").unwrap();
        }
        fs::canonicalize(&directory).unwrap()
    }

    fn polling_watcher(
        root: &Path,
        poll_interval: Duration,
        max_entries: usize,
    ) -> PollingRepositoryWatcher {
        PollingRepositoryWatcher::new(
            vec![WatchTarget {
                path: root.to_path_buf(),
                recursive: true,
                scope: WatchScope::Worktree,
            }],
            Vec::new(),
            poll_interval,
            64,
            max_entries,
        )
        .unwrap()
    }

    #[test]
    fn polling_waits_without_timeout_do_not_rescan_before_the_interval() {
        let root = polling_directory("cadence", 2);
        let mut watcher = polling_watcher(&root, Duration::from_millis(300), 100);
        fs::write(root.join("created"), b"new").unwrap();
        // Callers poll with a zero timeout in a tight loop; none of these may scan yet.
        for _ in 0..20 {
            let batch = watcher.wait(Duration::ZERO).unwrap();
            assert!(batch.changes.is_empty() && !batch.overflow);
        }
        let batch = watcher.wait(Duration::from_secs(2)).unwrap();
        assert_eq!(
            batch.changes,
            vec![WatchChange {
                path: root.join("created"),
                kind: WatchChangeKind::Created,
            }]
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn polling_a_truncated_tree_does_not_request_a_refresh_after_every_scan() {
        let root = polling_directory("truncated", 12);
        // The root and four files fit; the rest of the tree is beyond the bound.
        let mut watcher = polling_watcher(&root, Duration::from_millis(10), 5);
        for _ in 0..5 {
            std::thread::sleep(Duration::from_millis(15));
            let batch = watcher.wait(Duration::ZERO).unwrap();
            assert!(
                !batch.overflow,
                "a steadily truncated tree requested a full refresh"
            );
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn polling_requests_one_refresh_when_a_tree_outgrows_the_bound() {
        let root = polling_directory("outgrown", 2);
        let mut watcher = polling_watcher(&root, Duration::from_millis(10), 5);
        for file in 0..10 {
            fs::write(root.join(format!("added-{file}")), b"x").unwrap();
        }
        std::thread::sleep(Duration::from_millis(15));
        assert!(watcher.wait(Duration::ZERO).unwrap().overflow);
        for _ in 0..3 {
            std::thread::sleep(Duration::from_millis(15));
            assert!(!watcher.wait(Duration::ZERO).unwrap().overflow);
        }
        fs::remove_dir_all(root).unwrap();
    }
}
