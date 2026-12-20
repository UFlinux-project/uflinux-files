//! The thing that answers a request, and the job that keeps the answer current.
//!
//! [`Engine`] sits between the bus and [`ufm_index`]: it validates a
//! [`Request`], reads the right index, and returns a [`Reply`] that is known to fit
//! one D-Bus message. It also owns the two indexes, so exactly one component in the
//! daemon holds tantivy's directory lock, and it owns the busy flag, so a re-index
//! cannot be started twice by two clients.
//!
//! Two decisions in here are worth stating because they shape everything else.
//!
//! Indexing is not something the engine does while answering. [`Engine::dispatch`]
//! returns a [`Dispatch::Index`] describing work to do, and the caller — the
//! daemon's worker pool — runs it. Answering a `Reindex` call by crawling the home
//! directory synchronously would hold a D-Bus reply open for minutes, and every
//! other client would time out behind it. The engine therefore reports what should
//! happen rather than making it happen, and [`Engine::run`] is the executor the
//! worker calls.
//!
//! A crawl clears before it re-reads. The alternative — adding what is new and
//! hoping — means a deleted file stays searchable forever, and the only fix is a
//! full rebuild. [`ufm_index::Scanner::resync_dir`] does the clear per root, which
//! is also what lets a re-index of one folder leave the rest of the index alone.
//!
//! [`Engine::run`] takes a progress callback rather than emitting signals itself:
//! this crate does not know what a signal is, and the daemon is the process that
//! owns the bus connection.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use ufm_core::{Error, Result};
use ufm_index::{
    AppCrawler, CrawlStats, IndexHandle, IndexKind, MAX_CONTENT_BYTES, ScanPolicy, Scanner,
    SearchRequest, WritePolicy, search,
};

use crate::config::{ContentMode, IndexConfig, Root};
use crate::extract::{Chain, Limit};
use crate::inventory::Inventory;
use crate::wire::{
    self, Changed, Hit, MAX_REPLY, Progress, Reply, Request, SearchReply, StatusReply, WireError,
};

/// A supervisor may delegate a bulk write. The second argument is the
/// requested file roots, or None for applications. Returning Ok(None)
/// means no child started and the engine can use its local writer.
pub type BulkWriter<'a> = dyn Fn(
        &IndexConfig,
        Option<&[Root]>,
        &mut dyn FnMut(&Progress),
        &dyn Fn() -> Result<()>,
    ) -> Result<Option<CrawlStats>>
    + 'a;

/// The two open indexes, the configuration, and the flags that keep them coherent.
pub struct Engine {
    files: IndexHandle,
    apps: IndexHandle,
    config: Mutex<IndexConfig>,
    /// A problem worth showing in the settings page: a root that could not be read,
    /// or a configuration file that had to be replaced with the defaults.
    note: Mutex<Option<String>>,
    busy: AtomicBool,
    files_ready: AtomicBool,
    apps_ready: AtomicBool,
    stamp: PathBuf,
    persist: bool,
    files_requested: AtomicBool,
    checking: AtomicBool,
    incomplete_until: Mutex<Option<std::time::Instant>>,
    apps_requested: AtomicBool,
    generation: AtomicU64,
    /// Where to look for `.desktop` files, and which session to filter them by.
    /// Both are constructor arguments rather than ambient state so that a test can
    /// point an engine at a fixture directory and a known session.
    apps_dirs: Vec<PathBuf>,
    session: Option<String>,
}

/// Holds the busy flag for the length of a crawl.
///
/// A guard rather than a pair of calls, because the interesting failure of a manual
/// flag is the error path that forgets to clear it: the daemon would then report
/// itself busy forever and refuse every later re-index until it was restarted.
pub struct Busy<'e> {
    engine: &'e Engine,
}

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.engine.busy.store(false, Ordering::Release);
    }
}

/// What to do with a request.
#[derive(Debug, Clone, PartialEq)]
pub enum Dispatch {
    /// The answer, ready to encode.
    Reply(Reply),
    /// Work the caller has to run before the answer means anything. The reply to
    /// send is `Ack`; the [`Changed`] signal is what tells clients the answer
    /// changed.
    Index { task: Task },
}

/// One unit of indexing work, self-contained enough to hand to a worker thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Task {
    /// Replace what is indexed under these roots with what is on disk now. The roots
    /// travel with the task, resolved, so a queued crawl indexes what was configured
    /// when it was queued rather than whatever the configuration says by the time a
    /// thread gets to it.
    Crawl { roots: Vec<Root> },
    /// Validate a warm, names-only snapshot on demand.
    Reconcile,
    /// Re-read one directory subtree, leaving the rest of the index alone. Driven by
    /// the file watcher, where a whole re-crawl for one saved file would be absurd.
    Resync { path: PathBuf, content: ContentMode },
    /// Re-read the desktop entries.
    Apps,
}

impl Task {
    /// A crawl of every configured root.
    #[must_use]
    pub fn all(config: &IndexConfig) -> Self {
        Self::Crawl {
            roots: config.roots.clone(),
        }
    }

    /// The task for a `Reindex` call: one root if named, all of them otherwise.
    fn reindex(config: &IndexConfig, root: Option<&str>) -> std::result::Result<Self, WireError> {
        let Some(root) = root else {
            return Ok(Self::all(config));
        };
        let path = Path::new(root);
        config
            .roots
            .iter()
            .find(|configured| configured.path == path)
            .cloned()
            .map(|root| Self::Crawl { roots: vec![root] })
            .ok_or(WireError::Invalid)
    }

    /// Which index a task writes, so the caller can report progress under the right
    /// name and so the engine can open one writer.
    #[must_use]
    pub const fn kind(&self) -> IndexKind {
        match self {
            Self::Reconcile | Self::Crawl { .. } | Self::Resync { .. } => IndexKind::Files,
            Self::Apps => IndexKind::Apps,
        }
    }
}

impl Engine {
    /// Open both indexes where the distro puts them.
    pub fn open(config: IndexConfig) -> Result<Self> {
        let mut engine = Self::at(
            config,
            &ufm_core::paths::index_dir(),
            ufm_index::data_dirs(),
            ufm_index::default_session(),
        )?;
        engine.persist = true;
        Ok(engine)
    }

    /// Open both indexes under `index_root`, reading applications from `apps_dirs`.
    ///
    /// Everything the daemon needs is a path and a configuration file, so this is
    /// also how a test builds an engine over a fixture tree.
    pub fn at(
        config: IndexConfig,
        index_root: &Path,
        apps_dirs: Vec<PathBuf>,
        session: Option<String>,
    ) -> Result<Self> {
        let mut config = config;
        config.normalize();
        let files = IndexHandle::open(IndexKind::Files, &IndexKind::Files.path(index_root))?;
        let apps = IndexHandle::open(IndexKind::Apps, &IndexKind::Apps.path(index_root))?;
        let stamp = index_root.join("files-v2.json");
        let valid = stamp.is_file()
            && (files.num_records() > 0 || config.roots.is_empty())
            && ufm_core::atomic::read_json::<IndexConfig>(&stamp)
                .as_ref()
                .is_ok_and(|c| c == &config);
        Ok(Self {
            files_ready: AtomicBool::new(valid),
            apps_ready: AtomicBool::new(false),
            stamp,
            persist: false,
            files,
            apps,
            config: Mutex::new(config),
            note: Mutex::new(None),
            busy: AtomicBool::new(false),
            files_requested: AtomicBool::new(false),
            checking: AtomicBool::new(false),
            incomplete_until: Mutex::default(),
            apps_requested: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            apps_dirs,
            session,
        })
    }

    /// The configuration in use.
    #[must_use]
    pub fn config(&self) -> IndexConfig {
        self.config
            .lock()
            .map(|config| config.clone())
            .unwrap_or_default()
    }

    /// Whether a crawl is running right now.
    #[must_use]
    pub fn is_busy(&self) -> bool {
        self.busy.load(Ordering::Acquire)
    }

    /// Take the busy flag, or `None` when a crawl already holds it.
    #[must_use]
    pub fn acquire(&self) -> Option<Busy<'_>> {
        self.busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Busy { engine: self })
    }

    /// The last problem worth telling the user about.
    #[must_use]
    pub fn note(&self) -> Option<String> {
        self.note.lock().map_or_else(|_| None, |note| note.clone())
    }

    /// Say what went wrong, for whoever reads `Status` next.
    ///
    /// The daemon uses this for a task that failed on the worker: the engine
    /// cannot see that failure itself, and a crawl that died quietly is worse
    /// than one whose absence is visible somewhere the settings page already
    /// looks. A crawl that finished with unreadable directories overwrites this,
    /// which is the right order — the newer observation wins.
    pub fn report(&self, note: Option<String>) {
        self.set_note(note);
    }

    /// Whether neither index holds a record yet, which is how the daemon decides
    /// to index before any client has asked it to.
    ///
    /// Both indexes have to be empty for this to say yes. An index that holds
    /// applications but no files is a half-built index rather than a fresh one,
    /// and the client that notices is the one showing an empty result list.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.files.num_records() == 0 && self.apps.num_records() == 0
    }

    pub fn searching(&self, kind: IndexKind) -> bool {
        self.requested(kind).load(Ordering::Acquire)
    }

    pub fn request_search(&self, kind: IndexKind) -> Option<Task> {
        let requested = self.requested(kind).swap(true, Ordering::AcqRel);
        if kind == IndexKind::Apps {
            return (!requested && !self.ready(kind)).then_some(Task::Apps);
        }
        if !self.ready(kind) {
            return (!requested).then(|| Task::all(&self.config()));
        }
        if !self.persist
            || self.checking.load(Ordering::Acquire)
            || self.incomplete_until.lock().is_ok_and(|deadline| {
                deadline.is_some_and(|until| until > std::time::Instant::now())
            })
        {
            return None;
        }
        let config = self.config();
        let names = config.roots.iter().all(|r| r.content == ContentMode::Off);
        let interval = if names { 15 * 60 } else { 120 };
        if self
            .stamp
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age.as_secs() < interval)
            || self.checking.swap(true, Ordering::AcqRel)
        {
            return None;
        }
        Some(if names {
            Task::Reconcile
        } else {
            Task::all(&config)
        })
    }

    pub fn ready(&self, kind: IndexKind) -> bool {
        match kind {
            IndexKind::Files => &self.files_ready,
            IndexKind::Apps => &self.apps_ready,
        }
        .load(Ordering::Acquire)
    }
    pub fn retry(&self, kind: IndexKind) {
        if kind == IndexKind::Files {
            self.checking.store(false, Ordering::Release);
        }
        self.requested(kind).store(false, Ordering::Release);
    }

    fn requested(&self, kind: IndexKind) -> &AtomicBool {
        match kind {
            IndexKind::Files => &self.files_requested,
            IndexKind::Apps => &self.apps_requested,
        }
    }

    /// Where desktop entries are read from, for whoever watches those directories.
    #[must_use]
    pub fn apps_dirs(&self) -> &[PathBuf] {
        &self.apps_dirs
    }

    fn set_note(&self, note: Option<String>) {
        if let Ok(mut slot) = self.note.lock() {
            *slot = note;
        }
    }

    /// Decide what a request needs. Never touches the writer, so it cannot block
    /// behind a crawl — it reports that a crawl is running instead.
    pub fn dispatch(&self, request: &Request) -> std::result::Result<Dispatch, WireError> {
        match request {
            Request::SearchFiles { query } => {
                query.validate()?;
                if self.persist && !self.ready(IndexKind::Files) {
                    return Ok(Dispatch::Reply(Reply::Search(SearchReply::default())));
                }
                let reply = Self::page(&self.files, query.clone().into())?;
                Ok(Dispatch::Reply(Reply::Search(reply)))
            }
            Request::SearchApps {
                text,
                labels,
                order,
                page,
                page_size,
            } => {
                let query = wire::Query {
                    text: text.clone(),
                    labels: labels.clone(),
                    order: *order,
                    page: *page,
                    page_size: *page_size,
                    // Body text is the point of an application search: "disk usage"
                    // has to find an entry whose comment mentions it, and the name
                    // alone rarely does.
                    content: true,
                    // Application entries live under `/usr/share/applications` and
                    // are never dotfiles, so excluding hidden ones is a filter clause
                    // bought for nothing.
                    include_hidden: true,
                    ..Default::default()
                };
                query.validate()?;
                if self.persist && !self.ready(IndexKind::Apps) {
                    return Ok(Dispatch::Reply(Reply::Search(SearchReply::default())));
                }
                let reply = Self::page(&self.apps, query.into())?;
                Ok(Dispatch::Reply(Reply::Search(reply)))
            }
            Request::Status => Ok(Dispatch::Reply(Reply::Status(self.status()))),
            Request::Reindex { root } => {
                let config = self.config();
                let task = Task::reindex(&config, root.as_deref())?;
                self.idle(task)
            }
            Request::SetRoots { roots } => {
                let task = self.set_roots(roots)?;
                Ok(Dispatch::Index { task })
            }
        }
    }

    /// Refuse `task` when a crawl holds the writer, since a second crawl would fail
    /// on tantivy's directory lock and report that instead of the truth.
    fn idle(&self, task: Task) -> std::result::Result<Dispatch, WireError> {
        if self.is_busy() {
            return Err(WireError::Unavailable);
        }
        Ok(Dispatch::Index { task })
    }

    /// Replace the configured roots and say what to index as a result.
    ///
    /// The whole set is replaced rather than added to, because the caller is a
    /// settings page that shows the list and lets the user edit it: an add/remove
    /// pair would need the list to carry identities, and a stale row would then
    /// silently survive.
    pub fn set_roots(&self, roots: &[String]) -> std::result::Result<Task, WireError> {
        let mut config = self.config();
        config.roots = roots
            .iter()
            .map(|root| {
                config
                    .roots
                    .iter()
                    .find(|r| r.path == Path::new(root))
                    .cloned()
                    .unwrap_or_else(|| Root {
                        path: PathBuf::from(root),
                        content: ContentMode::Off,
                        label: None,
                    })
            })
            .collect();
        config.normalize();
        if config.roots.len() != roots.len() {
            // Something was dropped: a relative path, or a duplicate. Refusing is
            // kinder than saving a list the settings page no longer shows.
            return Err(WireError::Invalid);
        }
        self.replace_config(config)?;
        Ok(Task::all(&self.config()))
    }

    /// Change the content mode of one root, leaving the list alone.
    pub fn set_content_mode(
        &self,
        path: &Path,
        mode: ContentMode,
    ) -> std::result::Result<(), WireError> {
        let mut config = self.config();
        let root = config
            .roots
            .iter_mut()
            .find(|root| root.path == path)
            .ok_or(WireError::Invalid)?;
        root.content = mode;
        self.replace_config(config)?;
        Ok(())
    }

    fn replace_config(&self, config: IndexConfig) -> std::result::Result<(), WireError> {
        let mut slot = self.config.lock().map_err(|_| WireError::Unavailable)?;
        if self.persist {
            config
                .save(&crate::config::path())
                .map_err(|_| WireError::Unavailable)?;
        }
        let _ = std::fs::remove_file(&self.stamp);
        self.discard_inventory();
        self.files_ready.store(false, Ordering::Release);
        self.retry(IndexKind::Files);
        *slot = config;
        Ok(())
    }

    /// The answer to `Status`, without going through [`dispatch`](Self::dispatch).
    #[must_use]
    pub fn status(&self) -> StatusReply {
        StatusReply {
            version: wire::PROTOCOL_VERSION,
            indexes: vec![self.files.status(), self.apps.status()],
            roots: self.config().root_paths(),
            busy: self.is_busy(),
            note: self.note(),
        }
    }

    /// Run one task, reporting progress as it goes.
    ///
    /// Returns the [`Changed`] signal body to emit. The caller owns the thread; this
    /// takes the busy flag itself, so a caller that already holds it via
    /// [`acquire`](Self::acquire) will be told the index is busy rather than
    /// deadlocking on the lock.
    pub fn run(&self, task: &Task, progress: &mut dyn FnMut(&Progress)) -> Result<Changed> {
        self.run_with_cleanup(task, progress, || {})
    }

    /// Keep the engine busy until the caller has released the crawl's scratch memory.
    pub fn run_with_cleanup(
        &self,
        task: &Task,
        progress: &mut dyn FnMut(&Progress),
        cleanup: impl FnOnce(),
    ) -> Result<Changed> {
        self.run_interruptible(task, progress, cleanup, &|| {})
    }
    pub fn run_interruptible(
        &self,
        task: &Task,
        progress: &mut dyn FnMut(&Progress),
        cleanup: impl FnOnce(),
        priority: &dyn Fn(),
    ) -> Result<Changed> {
        self.run_supervised(task, progress, cleanup, priority, None)
    }

    pub fn run_supervised(
        &self,
        task: &Task,
        progress: &mut dyn FnMut(&Progress),
        cleanup: impl FnOnce(),
        priority: &dyn Fn(),
        bulk: Option<&BulkWriter<'_>>,
    ) -> Result<Changed> {
        let guard = self
            .acquire()
            .ok_or_else(|| Error::Search("a crawl is already running".to_string()))?;
        let config = self.config();
        let checkpoint = || {
            priority();
            if self.config.lock().is_ok_and(|current| *current != config) {
                return Err(Error::Search("index roots changed".into()));
            }
            Ok(())
        };
        let outcome = match task {
            Task::Crawl { roots } => self.crawl(&config, roots, progress, &checkpoint, bulk),
            Task::Resync { path, content } => self.resync(path, *content, progress, &checkpoint),
            Task::Apps => self.supervised_apps(progress, bulk),
            Task::Reconcile => self.reconcile(&config, progress, &checkpoint, bulk),
        };
        if matches!(task, Task::Reconcile | Task::Crawl { .. }) {
            self.checking.store(false, Ordering::Release);
        }
        cleanup();
        drop(guard);
        outcome
    }

    fn discard_inventory(&self) {
        for name in ["names-v1.state", "names-v1.rows"] {
            let _ = std::fs::remove_file(self.stamp.with_file_name(name));
        }
    }

    fn reconcile(
        &self,
        config: &IndexConfig,
        progress: &mut dyn FnMut(&Progress),
        checkpoint: &dyn Fn() -> Result<()>,
        bulk: Option<&BulkWriter<'_>>,
    ) -> Result<Changed> {
        let compare = || -> Result<Option<Inventory>> {
            if !self.ready(IndexKind::Files)
                || config.roots.iter().any(|r| r.content != ContentMode::Off)
            {
                return Ok(None);
            }
            let mut inventory = Inventory::start(&self.stamp, config, Some(&self.files))?;
            let policy = config.scan_policy(ContentMode::Off);
            let scanner = Scanner::<Chain>::new(&policy, None).checkpoint(checkpoint);
            for root in &config.roots {
                let stats =
                    scanner.visit_names(&root.path, &mut |record, _| inventory.push(record))?;
                if stats.unreadable > 0 {
                    return Ok(None);
                }
            }
            Ok(inventory.finish_comparison(config)?.then_some(inventory))
        };
        let compared = compare();
        checkpoint()?;
        let Ok(Some(mut inventory)) = compared else {
            return self.crawl(config, &config.roots, progress, checkpoint, bulk);
        };
        let changed = !inventory.updates.is_empty() || !inventory.removals.is_empty();
        if changed {
            let mut writer = self.files.writer(WritePolicy::default())?;
            for path in inventory.removals.drain(..) {
                writer.remove(&path)?;
            }
            for record in inventory.updates.values() {
                writer.upsert(record)?;
            }
            checkpoint()?;
            writer.finish()?;
        }
        checkpoint()?;
        if let Ok(current) = self.config.lock()
            && *current == *config
        {
            inventory.publish(config, &self.files)?;
            ufm_core::atomic::write_json(&self.stamp, config)?;
        }
        if !changed {
            // Reserve zero for a completed verification without a mutation.
            return Ok(Changed {
                kind: "files".into(),
                generation: 0,
                records: self.files.num_records(),
            });
        }
        Ok(self.changed_after(CrawlStats::default(), IndexKind::Files))
    }

    fn crawl(
        &self,
        config: &IndexConfig,
        roots: &[Root],
        progress: &mut dyn FnMut(&Progress),
        checkpoint: &dyn Fn() -> Result<()>,
        bulk: Option<&BulkWriter<'_>>,
    ) -> Result<Changed> {
        checkpoint()?;
        let full = roots == config.roots;
        if self.persist && !roots.iter().all(|r| config.roots.contains(r)) {
            return Err(Error::Search("obsolete roots".into()));
        }
        // Only the supervisor can authorize a freshness stamp. A worker
        // killed after an intermediate content commit must leave it absent.
        if self.persist
            && full
            && let Err(e) = std::fs::remove_file(&self.stamp)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            return Err(e.into());
        }
        let delegated = if self.persist
            && let Some(run) = bulk
        {
            run(config, Some(roots), progress, checkpoint)?
        } else {
            None
        };
        let total = if let Some(stats) = delegated {
            checkpoint()?;
            self.files.refresh()?;
            stats
        } else {
            self.write_crawl(config, roots, progress, checkpoint)?
        };
        checkpoint()?;
        if full {
            let current = self.config.lock().map_err(|_| Error::Cancelled)?;
            if *current != *config {
                return Err(Error::Cancelled);
            }
            if let Ok(mut deadline) = self.incomplete_until.lock() {
                *deadline = (total.unreadable > 0)
                    .then(|| std::time::Instant::now() + std::time::Duration::from_secs(120));
            }
            if total.unreadable == 0 {
                ufm_core::atomic::write_json(&self.stamp, config)?;
            } else {
                let _ = std::fs::remove_file(&self.stamp);
            }
            self.files_ready.store(true, Ordering::Release);
        }
        Ok(self.changed_after(total, IndexKind::Files))
    }

    /// The child owns all writer allocations, including the snapshot builder.
    /// The parent reloads the committed reader and publishes freshness.
    pub fn write_bulk(
        &self,
        roots: &[Root],
        progress: &mut dyn FnMut(&Progress),
    ) -> Result<CrawlStats> {
        let config = self.config();
        if !roots.iter().all(|r| config.roots.contains(r)) {
            return Err(Error::Cancelled);
        }
        self.write_crawl(&config, roots, progress, &|| Ok(()))
    }

    fn write_crawl(
        &self,
        config: &IndexConfig,
        roots: &[Root],
        progress: &mut dyn FnMut(&Progress),
        checkpoint: &dyn Fn() -> Result<()>,
    ) -> Result<CrawlStats> {
        let mut writer = self.files.writer(WritePolicy::default())?;
        let full = roots == config.roots;
        let names = full && self.persist && roots.iter().all(|r| r.content == ContentMode::Off);
        let mut inventory = if names {
            Inventory::start(&self.stamp, config, None).ok()
        } else {
            None
        };
        if full && (names || !self.ready(IndexKind::Files)) {
            writer.clear()?;
        }
        let mut total = CrawlStats::default();
        for root in roots {
            let policy = config.scan_policy(root.content);
            let chain = chain_for(root.content);
            let scanner = scanner_for(&policy, &chain).checkpoint(checkpoint);
            // Clear first, then read: see `Scanner::resync_dir`. A root that cannot
            // be read ends up with no records, which is the truth about it.
            let stats = if names {
                scanner.visit_names(&root.path, &mut |record, _| {
                    writer.insert_after_clear(&record)?;
                    if let Some(snapshot) = &mut inventory
                        && snapshot.push(record).is_err()
                    {
                        inventory = None;
                    }
                    Ok(())
                })?
            } else {
                scanner.resync_dir(&root.path, &mut writer)?
            };
            total.indexed += stats.indexed;
            total.directories += stats.directories;
            total.skipped_encoding += stats.skipped_encoding;
            total.pruned += stats.pruned;
            total.unreadable += stats.unreadable;
            total.extracted += stats.extracted;
            progress(&progress_after(&self.files, &root.display(), &total));
        }
        checkpoint()?;
        writer.finish()?;
        if total.unreadable > 0
            || !inventory.is_some_and(|snapshot| snapshot.publish(config, &self.files).is_ok())
        {
            self.discard_inventory();
        }
        Ok(total)
    }

    fn resync(
        &self,
        path: &Path,
        content: ContentMode,
        progress: &mut dyn FnMut(&Progress),
        checkpoint: &dyn Fn() -> Result<()>,
    ) -> Result<Changed> {
        let config = self.config();
        let base = config
            .roots
            .iter()
            .find(|r| path.starts_with(&r.path) && r.content == content);
        if self.persist && base.is_none() {
            return Err(Error::Search("obsolete root".into()));
        }
        let policy = config.scan_policy(content);
        let chain = chain_for(content);
        let scanner = scanner_for(&policy, &chain).checkpoint(checkpoint);
        let mut writer = self.files.writer(WritePolicy::default())?;
        let scanner = scanner.within(base.map_or(path, |r| r.path.as_path()));
        let stats = scanner.resync_dir(path, &mut writer)?;
        writer.finish()?;
        self.discard_inventory();
        progress(&progress_after(
            &self.files,
            &path.display().to_string(),
            &stats,
        ));
        Ok(self.changed_after(stats, IndexKind::Files))
    }

    // Called only by the single writer thread, also between file batches.
    pub fn crawl_apps(&self, progress: &mut dyn FnMut(&Progress)) -> Result<Changed> {
        self.supervised_apps(progress, None)
    }

    pub fn supervised_apps(
        &self,
        progress: &mut dyn FnMut(&Progress),
        bulk: Option<&BulkWriter<'_>>,
    ) -> Result<Changed> {
        let stats = if self.persist
            && let Some(run) = bulk
            && let Some(stats) = run(&self.config(), None, progress, &|| Ok(()))?
        {
            self.apps.refresh()?;
            stats
        } else {
            self.write_apps()?
        };
        self.apps_ready.store(true, Ordering::Release);
        progress(&progress_after(&self.apps, "applications", &stats));
        Ok(self.changed_after(stats, IndexKind::Apps))
    }

    pub fn write_apps(&self) -> Result<CrawlStats> {
        let mut writer = self.apps.writer(WritePolicy::default())?;
        let mut crawler = AppCrawler::with_session(self.apps_dirs.clone(), self.session.clone());
        // Publish replacements and removals in a single commit.
        let entries = crawler.crawl();
        writer.clear()?;
        let mut indexed = 0u64;
        for entry in &entries {
            if writer.application(entry)? {
                indexed += 1;
            }
        }
        writer.finish()?;
        let stats = CrawlStats {
            indexed,
            unreadable: u64::try_from(crawler.stats().unreadable).unwrap_or(u64::MAX),
            ..CrawlStats::default()
        };
        Ok(stats)
    }

    /// Fold a crawl's numbers into what the settings page will be shown, and build
    /// the signal that tells clients to re-run their searches.
    fn changed_after(&self, stats: CrawlStats, kind: IndexKind) -> Changed {
        let note = if stats.unreadable > 0 {
            Some(format!(
                "{} director{} could not be read",
                stats.unreadable,
                if stats.unreadable == 1 { "y" } else { "ies" }
            ))
        } else {
            None
        };
        self.set_note(note);
        let handle = match kind {
            IndexKind::Files => &self.files,
            IndexKind::Apps => &self.apps,
        };
        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        Changed {
            kind: kind.as_str().to_string(),
            generation,
            records: handle.num_records(),
        }
    }

    /// Run a search and shape the answer into a reply that fits one message.
    fn page(
        handle: &IndexHandle,
        request: SearchRequest,
    ) -> std::result::Result<SearchReply, WireError> {
        let hits = search(handle, &request).map_err(|_| WireError::Unavailable)?;
        let mut reply = SearchReply {
            total: hits.total,
            page: hits.page,
            page_size: hits.page_size,
            hits: hits.hits.iter().map(wire_hit).collect(),
            truncated: None,
        };
        if handle.kind() == IndexKind::Apps {
            for hit in &mut reply.hits {
                hit.kind = "app".to_owned();
            }
        }
        fit(&mut reply)?;
        Ok(reply)
    }
}

/// One search phase, for a progress signal.
fn progress_after(handle: &IndexHandle, phase: &str, stats: &CrawlStats) -> Progress {
    Progress {
        kind: handle.kind().as_str().to_string(),
        phase: phase.to_string(),
        done: stats.indexed,
        total: handle.num_records(),
    }
}

/// The extractors a root's mode asks for.
fn chain_for(mode: ContentMode) -> Chain {
    let limit = Limit {
        max_output: MAX_CONTENT_BYTES,
        ..Limit::default()
    };
    match mode {
        ContentMode::Off => Chain::none(),
        ContentMode::Text => Chain::text(limit),
        ContentMode::Rich => Chain::rich(limit),
    }
}

/// A scanner over a chain, with no extractor at all when the mode reads nothing —
/// passing an empty chain would still make the crawler visit every file.
fn scanner_for<'p>(policy: &'p ScanPolicy, chain: &'p Chain) -> Scanner<'p, Chain> {
    if chain.is_empty() {
        Scanner::new(policy, None)
    } else {
        Scanner::new(policy, Some(chain))
    }
}

/// One index hit as it crosses the bus.
fn wire_hit(hit: &ufm_index::Hit) -> Hit {
    Hit {
        path: hit.path.clone(),
        name: hit.name.clone(),
        kind: hit.kind.facet_component().to_string(),
        mime: hit.mime.clone(),
        size: hit.size,
        modified: hit.modified,
        hidden: hit.hidden,
        labels: hit.labels.clone(),
        score: hit.score,
        snippet: hit.snippet.as_ref().map(|snippet| wire::Snippet {
            text: snippet.text.clone(),
            marks: snippet
                .marks
                .iter()
                .map(|(from, to)| [*from, *to])
                .collect(),
        }),
    }
}

/// Shrink a reply until it fits, or say that it cannot.
///
/// Looping here rather than at the call site keeps the "we never send an oversized
/// message" guarantee in one place; every `Reply::Search` leaves this function
/// inside the budget.
fn fit(reply: &mut SearchReply) -> std::result::Result<(), WireError> {
    while reply.encoded_len() > MAX_REPLY {
        if reply.shrink().is_none() {
            return Err(WireError::TooLarge);
        }
    }
    Ok(())
}

/// The order a wire request asks for, exposed so a caller can log what it sent.
#[must_use]
pub const fn order_of(order: wire::Order) -> wire::Order {
    order
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// A fixture: a tree to index, an empty place to put the index, an engine.
    struct Fixture {
        dir: tempfile::TempDir,
        root: PathBuf,
        engine: Engine,
    }

    fn fixture(roots: Vec<Root>) -> Fixture {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let root = dir.path().join("home");
        fs::create_dir_all(root.join("Documents")).expect("mkdir");
        fs::write(root.join("Documents/notes.txt"), "the annual report\n").expect("write");
        fs::write(root.join("todo.md"), "report the annual figures\n").expect("write");
        let config = IndexConfig {
            roots,
            ..Default::default()
        };
        let engine = Engine::at(
            config,
            &dir.path().join("index"),
            vec![dir.path().join("apps")],
            None,
        )
        .expect("an engine over a fixture tree");
        Fixture { dir, root, engine }
    }

    fn reply(engine: &Engine, request: &Request) -> Reply {
        match engine.dispatch(request).expect("a dispatchable request") {
            Dispatch::Reply(reply) => reply,
            Dispatch::Index { .. } => panic!("this request does not index anything"),
        }
    }

    fn search_files(engine: &Engine, query: wire::Query) -> SearchReply {
        match reply(engine, &Request::SearchFiles { query }) {
            Reply::Search(reply) => reply,
            other => panic!("expected a search reply, got {other:?}"),
        }
    }

    fn paths_of(reply: &SearchReply) -> Vec<String> {
        reply.hits.iter().map(|hit| hit.name.clone()).collect()
    }

    /// A crawl task over the fixture tree that reads file bodies, for the tests
    /// whose search words appear only inside them. `ContentMode::Off` would index
    /// the names and find nothing, which is the right behaviour and the wrong test.
    fn read(root: &Path) -> Task {
        Task::Crawl {
            roots: vec![Root {
                path: root.to_path_buf(),
                content: ContentMode::Text,
                label: None,
            }],
        }
    }

    #[test]
    fn supervised_writer_reloads_and_only_certifies_success() {
        let f = fixture(vec![]);
        let dir = f.dir.path().join("supervised");
        let config = IndexConfig {
            roots: vec![Root::names(&f.root)],
            ..Default::default()
        };
        let mut engine = Engine::at(config.clone(), &dir, vec![], None).unwrap();
        engine.persist = true;
        let task = Task::all(&config);
        std::fs::write(f.root.join("first.txt"), "a").unwrap();
        let change = engine
            .run_supervised(
                &task,
                &mut |_| {},
                || {},
                &|| {},
                Some(&|config, roots, progress, _| {
                    assert!(!engine.stamp.exists());
                    let mut child = Engine::at(config.clone(), &dir, vec![], None)?;
                    child.persist = true;
                    child.write_bulk(roots.unwrap(), progress).map(Some)
                }),
            )
            .unwrap();
        assert!(change.records > 0 && engine.stamp.exists());
        let op = engine.files.status().opstamp;
        engine
            .run_supervised(
                &Task::Reconcile,
                &mut |_| {},
                || {},
                &|| {},
                Some(&|_, _, _, _| panic!("unchanged inventory")),
            )
            .unwrap();
        assert_eq!(op, engine.files.status().opstamp);
        assert!(
            engine
                .run_supervised(
                    &task,
                    &mut |_| {},
                    || {},
                    &|| {},
                    Some(&|_, _, _, _| Err(Error::Cancelled))
                )
                .is_err()
        );
        assert!(!engine.stamp.exists());
        assert_eq!(op, engine.files.status().opstamp);
        engine
            .run_supervised(
                &task,
                &mut |_| {},
                || {},
                &|| {},
                Some(&|_, _, _, _| Ok(None)),
            )
            .unwrap();
        assert!(engine.stamp.exists());
    }

    #[test]
    fn warm_checks_expire_on_subsequent_requests_and_only_commit_deltas() {
        let f = fixture(vec![]);
        let config = IndexConfig {
            roots: vec![Root::names(&f.root)],
            idle_exit_secs: 1,
            ..Default::default()
        };
        let mut engine = Engine::at(
            config.clone(),
            &f.dir.path().join("persistent"),
            vec![],
            None,
        )
        .unwrap();
        engine.persist = true;
        engine.run(&Task::all(&config), &mut |_| {}).unwrap();
        let initial = engine.files.status().opstamp;
        let age = |seconds| {
            std::fs::File::open(&engine.stamp)
                .unwrap()
                .set_modified(
                    std::time::SystemTime::now() - std::time::Duration::from_secs(seconds),
                )
                .unwrap()
        };
        age(600);
        assert!(engine.request_search(IndexKind::Files).is_none());
        age(901);
        assert_eq!(
            engine.request_search(IndexKind::Files),
            Some(Task::Reconcile)
        );
        assert!(engine.request_search(IndexKind::Files).is_none());
        assert_eq!(
            engine
                .run(&Task::Reconcile, &mut |_| {})
                .unwrap()
                .generation,
            0
        );
        assert_eq!(engine.files.status().opstamp, initial);
        fs::rename(
            f.root.join("Documents/notes.txt"),
            f.root.join("Documents/renamed.txt"),
        )
        .unwrap();
        fs::remove_file(f.root.join("todo.md")).unwrap();
        let changed = engine.run(&Task::Reconcile, &mut |_| {}).unwrap();
        assert_eq!(changed.records, 3);
        let query = |text: &str| {
            search_files(
                &engine,
                wire::Query {
                    text: text.to_owned(),
                    ..Default::default()
                },
            )
            .total
        };
        assert_eq!(query("notes"), 0);
        assert_eq!(query("renamed"), 1);
        assert_eq!(query("todo"), 0);
        let updated = engine.files.status().opstamp;
        engine.run(&Task::Reconcile, &mut |_| {}).unwrap();
        assert_eq!(engine.files.status().opstamp, updated);
        fs::write(engine.stamp.with_file_name("names-v1.rows"), b"broken").unwrap();
        assert_ne!(
            engine
                .run(&Task::Reconcile, &mut |_| {})
                .unwrap()
                .generation,
            0
        );
        assert_eq!(query("renamed"), 1);

        // A large new subtree exceeds the bounded comparison and requires
        // a complete rebuild. Its next verification should again be quiet.
        let bulk = f.root.join("batch");
        fs::create_dir(&bulk).unwrap();
        for n in 0..600 {
            fs::write(bulk.join(format!("vacation{n}.txt")), b"").unwrap();
        }
        let check = || engine.run(&Task::Reconcile, &mut |_| {}).unwrap();
        assert_eq!(check().records, 604);
        assert_eq!(query("vacation599"), 1);
        assert_eq!(check().generation, 0);
        fs::remove_dir_all(&bulk).unwrap();
        assert_eq!(check().records, 3);
        assert_eq!(query("vacation"), 0);
        assert_eq!(check().generation, 0);
    }

    #[test]
    fn a_fresh_engine_answers_status_without_being_crawled() {
        let fixture = fixture(vec![Root::names("/nowhere")]);
        let Reply::Status(status) = reply(&fixture.engine, &Request::Status) else {
            panic!("status asks for status");
        };
        assert_eq!(status.version, wire::PROTOCOL_VERSION);
        assert_eq!(
            status.indexes.len(),
            2,
            "both indexes are reported, even the empty one"
        );
        assert_eq!(status.indexes[0].records, 0);
        assert!(!status.busy);
        assert_eq!(status.roots, vec!["/nowhere"]);
    }

    #[test]
    fn a_crawl_makes_files_findable_and_reports_the_signal() {
        let fixture = fixture(vec![Root::names("/nowhere")]);
        let task = read(&fixture.root);
        let changed = fixture
            .engine
            .run_with_cleanup(&task, &mut |_| {}, || assert!(fixture.engine.is_busy()))
            .expect("a crawl of the fixture tree");
        assert_eq!(changed.kind, "files");
        assert_eq!(changed.generation, 1);
        assert_eq!(
            changed.records, 4,
            "the root, Documents, notes.txt and todo.md"
        );
        let reply = search_files(
            &fixture.engine,
            wire::Query {
                text: "report".to_string(),
                content: true,
                ..Default::default()
            },
        );
        assert_eq!(reply.total, 2, "{:?}", paths_of(&reply));
        assert!(
            !fixture.engine.is_busy(),
            "the busy flag is released even though the crawl succeeded"
        );
    }

    #[test]
    fn a_second_crawl_while_one_runs_is_refused_as_busy() {
        let fixture = fixture(vec![Root::names("/nowhere")]);
        let task = Task::all(&fixture.engine.config());
        let guard = fixture.engine.acquire().expect("the flag is free");
        let err = fixture
            .engine
            .dispatch(&Request::Reindex { root: None })
            .expect_err("a re-index cannot queue behind another");
        assert_eq!(err, WireError::Unavailable);
        let err = fixture
            .engine
            .run(&task, &mut |_| {})
            .expect_err("and the executor says so too, rather than deadlocking");
        assert!(err.to_string().contains("already running"), "{err}");
        drop(guard);
        assert!(
            matches!(
                fixture.engine.dispatch(&Request::Reindex { root: None }),
                Ok(Dispatch::Index { .. })
            ),
            "and once the flag is released the request is accepted again"
        );
    }

    #[test]
    fn a_recrawl_forgets_a_file_that_was_deleted() {
        let root = Root::names("/nowhere");
        let fixture = fixture(vec![root]);
        let task = Task::Crawl {
            roots: vec![Root::names(fixture.root.display().to_string())],
        };
        fixture
            .engine
            .run(&task, &mut |_| {})
            .expect("the first crawl");
        fs::remove_file(fixture.root.join("todo.md")).expect("rm");
        let changed = fixture
            .engine
            .run(&task, &mut |_| {})
            .expect("the second crawl");
        assert_eq!(
            changed.records, 3,
            "the stale record is gone, not merely unranked"
        );
    }

    #[test]
    fn a_resync_touches_only_the_directory_it_was_asked_about() {
        let fixture = fixture(vec![Root::names("/nowhere")]);
        let task = read(&fixture.root);
        fixture.engine.run(&task, &mut |_| {}).expect("crawl");
        fs::write(fixture.root.join("todo.md"), "changed\n").expect("write");
        fs::write(fixture.root.join("Documents/new.txt"), "changed\n").expect("write");
        let task = Task::Resync {
            path: fixture.root.join("Documents"),
            content: ContentMode::Text,
        };
        fixture.engine.run(&task, &mut |_| {}).expect("resync");
        let reply = search_files(
            &fixture.engine,
            wire::Query {
                text: "changed".to_string(),
                content: true,
                ..Default::default()
            },
        );
        assert_eq!(
            paths_of(&reply),
            vec!["new.txt"],
            "the file outside the resynced folder keeps its old record"
        );
    }

    #[test]
    fn an_unreadable_root_is_a_note_and_not_a_failure() {
        let fixture = fixture(vec![Root::names("/nowhere")]);
        let task = Task::Crawl {
            roots: vec![Root::names("/definitely/not/here")],
        };
        fixture.engine.run(&task, &mut |_| {}).expect("crawl");
        let note = fixture
            .engine
            .note()
            .expect("an unreadable root is worth showing");
        assert!(
            note.contains("1 directory"),
            "the wording has to be usable in a settings page: {note}"
        );
    }

    #[test]
    fn an_app_crawl_finds_an_entry_by_its_description() {
        let fixture = fixture(vec![Root::names("/nowhere")]);
        let apps = fixture.dir.path().join("apps");
        fs::create_dir_all(&apps).expect("mkdir");
        fs::write(
            apps.join("baob.desktop"),
            "[Desktop Entry]\nType=Application\nName=Disk Usage Analyzer\n\
             GenericName=Storage tool\nComment=Scan folders and draw pie charts\n\
             Categories=System;\nExec=baob\n",
        )
        .expect("a fixture entry");
        fixture
            .engine
            .run(&Task::Apps, &mut |_| {})
            .expect("an application crawl");
        let Reply::Search(reply) = reply(
            &fixture.engine,
            &Request::SearchApps {
                text: "pie".to_string(),
                labels: Vec::new(),
                order: wire::Order::default(),
                page: 0,
                page_size: 20,
            },
        ) else {
            panic!("an application search asks for a search reply");
        };
        assert_eq!(reply.total, 1, "{:?}", paths_of(&reply));
        assert_eq!(reply.hits[0].labels, vec!["System"]);
    }

    #[test]
    fn a_reply_is_shrunk_rather_than_refused() {
        let mut reply = SearchReply {
            total: 2,
            page: 0,
            page_size: 200,
            hits: vec![
                Hit {
                    path: "/a".to_string(),
                    name: "a".to_string(),
                    kind: "file".to_string(),
                    mime: None,
                    size: 1,
                    modified: 0,
                    hidden: false,
                    labels: Vec::new(),
                    score: 1.0,
                    snippet: Some(wire::Snippet {
                        text: "s".repeat(MAX_REPLY),
                        marks: Vec::new(),
                    }),
                },
                Hit {
                    path: "/b".to_string(),
                    name: "b".to_string(),
                    kind: "file".to_string(),
                    mime: None,
                    size: 1,
                    modified: 0,
                    hidden: false,
                    labels: Vec::new(),
                    score: 1.0,
                    snippet: None,
                },
            ],
            truncated: None,
        };
        fit(&mut reply).expect("giving up the snippet is enough");
        assert!(reply.hits[0].snippet.is_none());
        assert_eq!(reply.hits.len(), 2, "both results survive");
        assert_eq!(
            reply.truncated.as_deref(),
            Some("snippets"),
            "and the client is told what was given up"
        );
    }

    #[test]
    fn a_small_reply_does_not_claim_to_be_truncated() {
        let mut reply = SearchReply {
            total: 0,
            page: 0,
            page_size: 200,
            hits: Vec::new(),
            truncated: None,
        };
        fit(&mut reply).expect("a small reply fits");
        assert_eq!(reply.truncated, None);
    }

    #[test]
    fn setting_roots_rejects_a_relative_path_and_replaces_the_list() {
        let fixture = fixture(vec![Root::names("/nowhere")]);
        let err = fixture
            .engine
            .set_roots(&["relative".to_string()])
            .expect_err("a relative root names nothing the daemon can read");
        assert_eq!(err, WireError::Invalid);
        assert_eq!(fixture.engine.config().root_paths(), vec!["/nowhere"]);

        fixture
            .engine
            .set_roots(&["/home/u".to_string(), "/srv".to_string()])
            .expect("two absolute roots");
        assert_eq!(
            fixture.engine.config().root_paths(),
            vec!["/home/u", "/srv"]
        );
    }

    #[test]
    fn reindexing_a_root_that_is_not_configured_is_refused() {
        let fixture = fixture(vec![Root::names("/nowhere")]);
        let err = fixture
            .engine
            .dispatch(&Request::Reindex {
                root: Some("/somewhere/else".to_string()),
            })
            .expect_err("the daemon will not crawl a directory nobody asked it to watch");
        assert_eq!(err, WireError::Invalid);
    }

    #[test]
    fn a_reindex_returns_the_work_rather_than_doing_it() {
        let fixture = fixture(vec![Root::names("/nowhere")]);
        let dispatch = fixture
            .engine
            .dispatch(&Request::Reindex { root: None })
            .expect("a re-index of a configured set");
        let Dispatch::Index { task } = dispatch else {
            panic!("a re-index has to hand back work, or the reply would block on it");
        };
        assert_eq!(task, Task::all(&fixture.engine.config()));
        assert_eq!(task.kind(), IndexKind::Files);
        assert!(
            fixture.engine.note().is_none(),
            "deciding to crawl does not change any state"
        );
    }

    #[test]
    fn a_hit_reports_its_kind_in_the_words_the_view_expects() {
        let fixture = fixture(vec![Root::names("/nowhere")]);
        let root = fixture.root.clone();
        fixture
            .engine
            .run(
                &Task::Crawl {
                    roots: vec![Root::names(root.display().to_string())],
                },
                &mut |_| {},
            )
            .expect("crawl");
        let reply = search_files(
            &fixture.engine,
            wire::Query {
                text: "Documents".to_string(),
                ..Default::default()
            },
        );
        let folder = &reply.hits[0];
        assert_eq!(folder.kind, "dir");
        assert_eq!(folder.size, 0, "a folder's size is not its contents");
        assert!(!folder.hidden);
        assert_eq!(folder.path, root.join("Documents").display().to_string());
    }

    #[test]
    fn launcher_links_rank_names_and_forget_removed_targets() {
        let f = fixture(vec![]);
        let dir = f.dir.path().join("apps");
        fs::create_dir_all(dir.join("sub")).unwrap();
        let target = f.dir.path().join("export");
        fs::write(&target, "[Desktop Entry]\nName=Straße\nKeywords=avenue;\n").unwrap();
        std::os::unix::fs::symlink(&target, dir.join("sub/test.desktop")).unwrap();
        fs::write(
            dir.join("prefix.desktop"),
            "[Desktop Entry]\nName=Strasse editor\n",
        )
        .unwrap();
        fs::write(
            dir.join("other.desktop"),
            "[Desktop Entry]\nName=Notes\nComment=Strasse\n",
        )
        .unwrap();
        let lookup = |q: &str| {
            let Reply::Search(page) = reply(
                &f.engine,
                &Request::SearchApps {
                    text: q.into(),
                    labels: vec![],
                    order: Default::default(),
                    page: 0,
                    page_size: 20,
                },
            ) else {
                panic!("missing search reply")
            };
            page.hits.into_iter().map(|h| h.name).collect::<Vec<_>>()
        };
        f.engine.run(&Task::Apps, &mut |_| {}).unwrap();
        assert_eq!(lookup("STRASSE"), ["Straße", "Strasse editor", "Notes"]);
        assert_eq!(lookup("avenue"), ["Straße"]);
        assert_eq!(lookup("strasse aven"), ["Straße"]);
        assert!(lookup("strasse missing").is_empty());
        fs::remove_file(target).unwrap();
        f.engine.run(&Task::Apps, &mut |_| {}).unwrap();
        assert_eq!(lookup("strasse"), ["Strasse editor", "Notes"]);
    }

    #[test]
    fn full_replacement_drops_old_roots_and_marks_hidden_parents_on_resync() {
        let f = fixture(vec![]);
        let dir = f.dir.path().join("new");
        let sub = dir.join(".hidden/sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("report.txt"), "abc").unwrap();
        fs::write(dir.join("report.txt"), "abc").unwrap();
        let task = f.engine.set_roots(&[dir.display().to_string()]).unwrap();
        f.engine.run(&task, &mut |_| {}).unwrap();
        f.engine
            .run(
                &Task::Resync {
                    path: sub,
                    content: ContentMode::Off,
                },
                &mut |_| {},
            )
            .unwrap();
        let count = |hidden| {
            search_files(
                &f.engine,
                wire::Query {
                    text: "report".into(),
                    include_hidden: hidden,
                    ..Default::default()
                },
            )
            .total
        };
        assert_eq!((count(false), count(true)), (1, 2));
        let task = f.engine.set_roots(&[]).unwrap();
        f.engine.run(&task, &mut |_| {}).unwrap();
        assert_eq!(count(true), 0);
    }
    #[test]
    fn retained_root_keeps_content_and_normalization_is_order_independent() {
        let mut root = Root::names("/data");
        root.content = ContentMode::Text;
        root.label = Some("work".into());
        let f = fixture(vec![root.clone()]);
        f.engine
            .set_roots(&["/data".into(), "/more".into()])
            .unwrap();
        assert_eq!(f.engine.config().roots[0], root);
        let mut c = f.engine.config();
        c.roots.insert(0, Root::names("/data/sub"));
        c.normalize();
        assert_eq!(c, f.engine.config());
    }
}
