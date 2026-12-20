//! Window-local cancellation and undo. The shared transfer hub owns progress UI.

use std::cell::{RefCell, RefMut};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use gio::prelude::*;

use ufm_core::entry::human_size;
use ufm_vfs::Cancel;

use super::job::{Event, Handle};
use super::undo::Record;

/// Bound main-loop wakeups during a transfer. Phase changes and completion
/// flush the latest report even inside the throttle interval.
const THROTTLE: Duration = Duration::from_millis(100);

/// The operation named in progress and completion messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Copying rows to a new folder.
    Copy,
    /// Moving rows, which is what a cut means.
    Move,
    /// Sending rows to the trash.
    Trash,
    /// Removing rows for good.
    Delete,
    /// Unpacking a container.
    Extract,
    Compress,
    /// Putting the last operation back.
    Undo,
}

impl Kind {
    /// The present-tense word for a running operation. The page looks this one up,
    /// so every arm carries the marker: a `match` arm is invisible to `xgettext`.
    #[must_use]
    pub fn gerund(self) -> String {
        crate::tr(match self {
            Self::Copy => super::window::mark("Copying"),
            Self::Move => super::window::mark("Moving"),
            Self::Trash => super::window::mark("Moving to trash"),
            Self::Delete => super::window::mark("Deleting"),
            Self::Extract => super::window::mark("Extracting"),
            Self::Compress => super::window::mark("Compressing"),
            Self::Undo => super::window::mark("Undoing"),
        })
    }

    /// The past participle for a dialog that has finished: `3 500 items copied`.
    /// Only the kinds that finish with rows somewhere need one; the others read
    /// as what they did rather than as what they left.
    #[must_use]
    pub fn past(self) -> &'static str {
        match self {
            Self::Copy => "copied",
            Self::Move => "moved",
            Self::Trash => "moved to trash",
            Self::Delete => "deleted",
            Self::Extract => "extracted",
            Self::Compress => "compressed",
            Self::Undo => "undone",
        }
    }
}

/// The unit of both counters. A folder transfer can switch to bytes when
/// the worker has counted the tree.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Unit {
    /// Rows, files, members: things that are counted whole.
    #[default]
    Rows,
    /// Bytes, displayed as a human-readable size.
    Bytes,
}

/// Which job a report belongs to. Opaque on purpose: the id is handed out by
/// [`Jobs::begin`] and only ever compared, never read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct JobId(u64);

impl JobId {
    /// Numeric target used by transfer controls and window actions.
    #[must_use]
    pub fn raw(self) -> u64 {
        self.0
    }
}

/// The cancel and pause handles for one running job, shared between the window
/// that shows the buttons and the worker that watches the flags.
///
/// Two flags behind one handle, because the two halves of the work watch
/// different ones: `GIO`'s copy and move calls take a [`gio::Cancellable`], and
/// everything this program loops over itself — the directory recursion, the
/// archive member walk — already watches a [`ufm_vfs::Cancel`]. Pulling the
/// handle fires both, so one button stops an operation whichever half it is
/// currently in. Both halves are cheap to share: `GIO`'s flag is reference
/// counted and thread safe, and the crate's is an `Arc<AtomicBool>`.
///
/// Pause is a third thing, and a gate rather than a flag: a worker that only
/// polled a boolean would notice it on its own schedule, which for a copy of one
/// enormous file means whenever `GIO` next feels like reporting. A `Mutex<bool>`
/// behind a `Condvar` lets the button wake the worker the moment it is pressed,
/// with the same lock protecting both the predicate and its wake-up.
#[derive(Debug, Clone)]
pub struct Brake {
    gio: gio::Cancellable,
    vfs: Cancel,
    held: Arc<(Mutex<bool>, Condvar)>,
}

impl Brake {
    /// A brake nobody has pulled. Normally handed out by [`Jobs::begin`]; crate
    /// public so an operation that has no job to show can still be cancellable
    /// from inside its own worker.
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            gio: gio::Cancellable::new(),
            vfs: Cancel::default(),
            held: Arc::new((Mutex::new(false), Condvar::new())),
        }
    }

    /// Stop the job. Safe to pull twice, and safe to pull after the work is
    /// over — a finished `GIO` call ignores the flag, and a worker that has
    /// already reported will not look at it again.
    pub fn pull(&self) {
        self.gio.cancel();
        self.vfs.cancel();
        self.resume();
    }

    /// Hold the worker at the next gate. Nothing is undone by this, and nothing
    /// is promised either: `GIO` is copying a buffer at a time and cannot be
    /// stopped between two bytes of one, so a pause takes effect at the next
    /// chunk and the bytes already in flight are written.
    pub fn pause(&self) {
        *self.held.0.lock().unwrap_or_else(PoisonError::into_inner) = true;
    }

    /// Let the worker go.
    pub fn resume(&self) {
        *self.held.0.lock().unwrap_or_else(PoisonError::into_inner) = false;
        self.held.1.notify_all();
    }

    /// Whether the button is holding the job.
    #[must_use]
    pub fn holding(&self) -> bool {
        *self.held.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Sit in the gate until the job is resumed or pulled.
    ///
    /// Called from the worker thread — from a `GIO` progress callback, which runs
    /// there, and from the loops this module writes itself. Blocking a copy at a
    /// chunk boundary is what makes Pause mean something in the middle of one
    /// four-gigabyte file, and it is safe because the callback is allowed to take
    /// as long as it likes: the only thing waiting on it is the copy itself.
    pub fn wait(&self) {
        let (held, wake) = &*self.held;
        let guard = held.lock().unwrap_or_else(PoisonError::into_inner);
        drop(
            wake.wait_while(guard, |paused| *paused && !self.pulled())
                .unwrap_or_else(PoisonError::into_inner),
        );
    }

    /// The flag for `GIO` calls. Callers wrap it in `Some` at the argument
    /// position, which takes an optional one because a call with no way to be
    /// cancelled is a legal call.
    #[must_use]
    pub fn gio(&self) -> &gio::Cancellable {
        &self.gio
    }

    /// The flag for this program's own loops.
    #[must_use]
    pub fn vfs(&self) -> &Cancel {
        &self.vfs
    }

    /// Whether the button has been pulled. The worker asks this after each step,
    /// both to stop early and to word its report: an operation the user stopped
    /// is not one that failed, and saying "failed" reads as though something
    /// broke.
    #[must_use]
    pub fn pulled(&self) -> bool {
        self.gio.is_cancelled()
    }
}

/// Progress counters and current item reported by a worker. For a transfer
/// measured in bytes, track the item count independently.
#[derive(Debug, Clone, Default)]
pub struct Progress {
    /// Which job this is about. A report for a job that has since finished is
    /// dropped, which is the ordinary end of a job that finished while its last
    /// report was still in the pipe.
    pub id: JobId,
    /// What the job is at right now — the row being written, the container being
    /// unpacked. Shown as-is, so it has to read well on its own.
    pub detail: String,
    /// How much has been written, or how many rows are done.
    pub done: u64,
    /// An unknown total selects indeterminate progress.
    pub total: Option<u64>,
    /// What `done` and `total` count.
    pub unit: Unit,
    /// Rows finished and rows intended, for the rows a byte total cannot describe.
    /// `None` for a job that never counted its rows, which is every job that is
    /// not a paste.
    pub items: Option<(u64, u64)>,
    /// Whether the worker is still counting what it is about to write rather than
    /// writing it. The difference is what the dialog says in its subtitle:
    /// "Preparing…" while it counts, and a percentage only once there is one to
    /// have.
    pub preparing: bool,
    /// How long the job has been running, stamped by the [`Reporter`] rather than
    /// by the caller so that every report of one job is measured against the same
    /// clock. What a dialog does with it is turn a pair of samples into a rate.
    pub elapsed: Duration,
}

/// The worker's pen. Reports go down the queue like everything else, and the
/// throttle lives here rather than in the callers so that no operation can
/// forget it and flood the pipe.
///
/// The first report goes out whatever the clock says: a job that takes two
/// seconds should say so within its first moment, and a job that takes two
/// hundred milliseconds only ever produces that first one anyway.
pub struct Reporter {
    sink: Handle,
    id: JobId,
    last: Option<Instant>,
    phase: Option<(Unit, Option<u64>, bool)>,
    pending: Option<Progress>,
    started: Instant,
}

impl Reporter {
    #[must_use]
    pub(crate) fn new(handle: &Handle, id: JobId) -> Self {
        Self {
            sink: handle.clone(),
            id,
            last: None,
            phase: None,
            pending: None,
            started: Instant::now(),
        }
    }

    /// Say where the job has got, unless it said so less than [`THROTTLE`] ago.
    pub fn update(&mut self, detail: &str, done: u64, total: Option<u64>, unit: Unit) {
        self.publish(
            detail,
            Progress {
                id: self.id,
                detail: String::new(),
                done,
                total,
                unit,
                ..Default::default()
            },
        );
    }

    /// Say where a paste has got, in the units the job measures itself in, with
    /// the row count that goes beside a byte total. `preparing` says the worker is
    /// still counting what it means to write rather than writing it, which is what
    /// a dialog shows in place of a percentage it does not have yet.
    pub fn measured(
        &mut self,
        detail: &str,
        done: u64,
        total: Option<u64>,
        unit: Unit,
        items: (u64, u64),
        preparing: bool,
    ) {
        self.publish(
            detail,
            Progress {
                id: self.id,
                detail: String::new(),
                done,
                total,
                unit,
                items: Some(items),
                preparing,
                elapsed: Duration::ZERO,
            },
        );
    }

    fn publish(&mut self, detail: &str, mut report: Progress) {
        let now = Instant::now();
        let phase = (report.unit, report.total, report.preparing);
        let immediate = self.phase != Some(phase)
            || self.last.is_none_or(|t| now.duration_since(t) >= THROTTLE);
        self.phase = Some(phase);
        if let Some(old) = self.pending.take() {
            report.detail = old.detail;
            report.detail.clear();
        }
        report.detail.push_str(detail);
        report.elapsed = now.duration_since(self.started);
        self.pending = Some(report);
        if immediate {
            self.flush();
        }
    }

    pub(crate) fn flush(&mut self) {
        let Some(report) = self.pending.take() else {
            return;
        };
        self.last = Some(Instant::now());
        self.sink.send(Event::Progress { report });
    }
}

/// One running operation, as the table knows it.
#[derive(Debug)]
struct Job {
    id: JobId,
    kind: Kind,
    detail: String,
    done: u64,
    total: Option<u64>,
    unit: Unit,
    items: Option<(u64, u64)>,
    brakes: Vec<Brake>,
}

impl Job {
    /// Summary of the current operation.
    fn label(&self) -> String {
        format!("{} {}", self.kind.gerund(), self.detail)
    }

    /// The bar's text: `4 of 9`, or `524 kB of 1.0 MB`. Nothing when the total
    /// is not knowable — a moving bar says that better than words would.
    fn tally(&self) -> Option<String> {
        let total = self.total?;
        let text = match self.unit {
            Unit::Bytes => format!("{} of {}", human_size(self.done), human_size(total)),
            Unit::Rows => format!("{} of {}", self.done, total),
        };
        Some(text)
    }

    fn fraction(&self) -> f64 {
        match self.total {
            Some(total) if total > 0 => (self.done as f64 / total as f64).clamp(0.0, 1.0),
            _ => 0.0,
        }
    }

    /// Whether every brake of this job is being held. A job with one brake is the
    /// ordinary case; a job that reports on several fronts is held only when all
    /// of them are, because a Pause button that reads as held while half the work
    /// runs would be describing the button rather than the job.
    fn held(&self) -> bool {
        !self.brakes.is_empty() && self.brakes.iter().all(Brake::holding)
    }
}

/// What the table can answer about itself at the moment something changed: is
/// anything running, is it being held, and is there an operation to put back. All
/// three go out together because all three are read by the same callback, which
/// sets two action sensitivities and a toggle and costs one call either way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Status {
    /// Whether pulling the cancel button would stop something.
    pub running: bool,
    /// Whether the Undo button has anything to undo.
    pub undoable: bool,
    /// True when at least one job is running and all are paused.
    pub paused: bool,
}

/// What the table calls when the answer to either of those changes.
///
/// Named rather than written out at the field, because the type as written is
/// long enough that clippy calls it complex, and the name says what the boxed
/// closure is for.
type OnChange = Box<dyn FnMut(Status)>;

/// Per-window job state backing window actions and one level of undo.
pub struct Jobs {
    /// The oldest running job is the default target for keyboard actions.
    runs: RefCell<Vec<Job>>,
    /// Each new record sweeps the previous operation’s displaced files.
    record: RefCell<Option<Record>>,
    /// Called whenever the answer to "is anything running?" or "is there anything
    /// to undo?" changes, which is how the window keeps the two actions sensitive
    /// exactly when pulling them would do something.
    on_change: RefCell<Option<OnChange>>,
    /// The window's own life, in a form the transfer table can hold on to without
    /// keeping the window alive. `Jobs` dies with the window's state, so a weak
    /// handle to this answers "is the folder window that started this copy still
    /// there?" — which is the question the dialog's Undo button and the hand-back of
    /// an orphaned record are decided by.
    alive: Arc<()>,
}

impl Jobs {
    /// An empty table. Nothing runs until [`Jobs::begin`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            runs: RefCell::new(Vec::new()),
            record: RefCell::new(None),
            on_change: RefCell::new(None),
            alive: Arc::new(()),
        }
    }

    /// A weak owner token for the transfer hub to route undo records.
    #[must_use]
    pub fn liveness(&self) -> std::sync::Weak<()> {
        Arc::downgrade(&self.alive)
    }

    /// Keep window actions synchronized with running jobs and undo state.
    pub fn on_change(&self, on_change: impl FnMut(Status) + 'static) {
        *self.on_change.borrow_mut() = Some(Box::new(on_change));
    }

    /// Register a job about to run and hand out its id and its brake.
    ///
    /// The caller must eventually report [`Event::JobFinished`] for the id.
    #[must_use]
    pub fn begin(
        &self,
        kind: Kind,
        detail: &str,
        total: Option<u64>,
        unit: Unit,
    ) -> (JobId, Brake) {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = JobId(NEXT.fetch_add(1, Ordering::Relaxed));
        self.runs.borrow_mut().push(Job {
            id,
            kind,
            detail: detail.to_string(),
            done: 0,
            total,
            unit,
            items: None,
            brakes: Vec::new(),
        });
        self.paint();
        (id, Brake::new())
    }

    /// Register the brake so the button can reach the job. A job with several
    /// brakes is stopped by pulling any of them, so cancel pulls them all.
    pub fn add_brake(&self, id: JobId, brake: &Brake) {
        if let Some(mut job) = self.find_mut(id) {
            job.brakes.push(brake.clone());
        }
    }

    /// Fold one report in. A report for a job that is no longer running is
    /// dropped rather than resurrected.
    pub fn apply(&self, report: &Progress) {
        {
            let Some(mut job) = self.find_mut(report.id) else {
                return;
            };
            job.detail.clone_from(&report.detail);
            job.done = report.done;
            job.total = report.total;
            job.unit = report.unit;
            if report.items.is_some() {
                job.items = report.items;
            }
        }
        self.paint();
    }

    /// Strike a job off. Called for every outcome, including the ones that
    /// failed and the ones the user stopped.
    pub fn finish(&self, id: JobId) {
        self.runs.borrow_mut().retain(|job| job.id != id);
        self.paint();
    }

    /// Cancel one job by its process-wide id.
    pub fn pull(&self, id: u64) {
        for job in self.runs.borrow().iter().filter(|job| job.id.0 == id) {
            for brake in &job.brakes {
                brake.pull();
            }
        }
    }

    pub fn pull_all(&self) {
        for job in self.runs.borrow().iter() {
            for brake in &job.brakes {
                brake.pull();
            }
        }
    }

    /// Pause or resume every job started by this window.
    pub fn set_paused(&self, paused: bool) {
        for job in self.runs.borrow().iter() {
            for brake in &job.brakes {
                if paused {
                    brake.pause();
                } else {
                    brake.resume();
                }
            }
        }
        self.paint();
    }

    /// Pause or resume one job by id.
    pub fn set_job_paused(&self, id: u64, paused: bool) {
        for job in self.runs.borrow().iter().filter(|job| job.id.0 == id) {
            for brake in &job.brakes {
                if paused {
                    brake.pause();
                } else {
                    brake.resume();
                }
            }
        }
        self.paint();
    }

    /// Whether every running job is being held.
    #[must_use]
    pub fn is_paused(&self) -> bool {
        let runs = self.runs.borrow();
        !runs.is_empty() && runs.iter().all(Job::held)
    }

    /// Recompute action state when the popover or details dialog changes a brake.
    pub fn refresh(&self) {
        self.paint();
    }

    /// Default target for a keyboard request for transfer details.
    #[must_use]
    pub fn reported(&self) -> Option<u64> {
        self.runs.borrow().first().map(|job| job.id.0)
    }

    /// Whether anything is running — the answer the cancel action mirrors.
    #[must_use]
    pub fn is_running(&self) -> bool {
        !self.runs.borrow().is_empty()
    }

    /// Take the record of the last operation, making the table offer it back. The
    /// bytes a replacement were kept in are swept from the previous record, which
    /// is what bounds what a session holds on disk.
    pub fn record(&self, record: Record) {
        if let Some(old) = self.record.borrow_mut().replace(record) {
            old.sweep();
        }
        self.paint();
    }

    /// Take the record out, which is what the Undo action does before running it:
    /// the operation is spent either way, so a second press must not repeat it and
    /// an undo that failed cannot be retried from a record that no longer describes
    /// the folder.
    pub fn take(&self) -> Option<Record> {
        let record = self.record.borrow_mut().take();
        if record.is_some() {
            self.paint();
        }
        record
    }

    /// Whether there is an operation to put back — the answer the undo action
    /// mirrors.
    #[must_use]
    pub fn is_undoable(&self) -> bool {
        self.record.borrow().is_some()
    }

    #[cfg(test)]
    fn label_text(&self) -> String {
        self.runs
            .borrow()
            .first()
            .map(Job::label)
            .unwrap_or_default()
    }

    #[cfg(test)]
    fn reading(&self) -> (Option<String>, f64) {
        self.runs
            .borrow()
            .first()
            .map(|j| (j.tally(), j.fraction()))
            .unwrap_or_default()
    }

    fn find_mut(&self, id: JobId) -> Option<RefMut<'_, Job>> {
        let Ok(runs) = self.runs.try_borrow_mut() else {
            return None;
        };
        let index = runs.iter().position(|job| job.id == id)?;
        Some(RefMut::map(runs, |jobs| &mut jobs[index]))
    }

    fn paint(&self) {
        let runs = self.runs.borrow();
        let status = Status {
            running: !runs.is_empty(),
            undoable: self.record.borrow().is_some(),
            paused: !runs.is_empty() && runs.iter().all(Job::held),
        };
        drop(runs);
        if let Some(on_change) = self.on_change.borrow_mut().as_mut() {
            on_change(status);
        }
    }
}

impl Default for Jobs {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Jobs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Jobs")
            .field("running", &self.runs.borrow().len())
            .field("undoable", &self.record.borrow().is_some())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::super::job::Queue;
    use super::*;
    use crate::ui::tk;
    use std::cell::RefCell;
    use std::rc::Rc;
    use ufm_core::Location;

    #[test]
    fn concurrent_windows_do_not_share_ids() {
        let begin = || Jobs::new().begin(Kind::Copy, "x", None, Unit::Bytes).0;
        assert_ne!(begin(), begin());
    }

    #[test]
    fn cancelling_one_job_leaves_the_other_running() {
        let jobs = Jobs::new();
        let (first, brake) = jobs.begin(Kind::Copy, "first", None, Unit::Rows);
        jobs.add_brake(first, &brake);
        let (second, other) = jobs.begin(Kind::Copy, "second", None, Unit::Rows);
        jobs.add_brake(second, &other);
        jobs.pull(first.0);
        assert!(brake.pulled());
        assert!(!other.pulled());
    }

    #[test]
    fn the_record_needs_no_display() {
        let jobs = Jobs::new();
        let (id, _) = jobs.begin(Kind::Copy, "report.pdf", Some(9), Unit::Rows);
        assert!(jobs.is_running(), "the job is on the books");
        assert!(jobs.is_running());
        jobs.finish(id);
        assert!(!jobs.is_running());
    }

    #[test]
    fn a_running_job_names_itself() {
        tk::ui(|| {
            let jobs = Jobs::new();
            let (id, brake) = jobs.begin(Kind::Copy, "report.pdf", Some(9), Unit::Rows);
            assert!(jobs.is_running(), "the job is registered");
            assert_eq!(jobs.label_text(), "Copying report.pdf");
            assert!(!brake.pulled());
            jobs.finish(id);
            assert!(!jobs.is_running(), "and it goes away when the job does");
        });
    }

    #[test]
    fn a_report_moves_the_bar_and_a_byte_total_is_spelled_as_size() {
        tk::ui(|| {
            let jobs = Jobs::new();
            let (id, _) = jobs.begin(Kind::Copy, "movie.mp4", Some(1_048_576), Unit::Bytes);
            jobs.apply(&Progress {
                id,
                detail: "movie.mp4".to_string(),
                done: 524_288,
                total: Some(1_048_576),
                unit: Unit::Bytes,
                ..Default::default()
            });
            let (tally, fraction) = jobs.reading();
            assert_eq!(tally.as_deref(), Some("524 kB of 1.0 MB"));
            assert!((fraction - 0.5).abs() < 0.01);
        });
    }

    #[test]
    fn a_job_with_no_known_total_shows_no_tally_and_stays_at_zero() {
        tk::ui(|| {
            let jobs = Jobs::new();
            let (id, _) = jobs.begin(Kind::Extract, "bundle.zip", None, Unit::Rows);
            jobs.apply(&Progress {
                id,
                detail: "bundle.zip".to_string(),
                done: 7,
                total: None,
                unit: Unit::Rows,
                ..Default::default()
            });
            let (tally, fraction) = jobs.reading();
            assert_eq!(tally, None, "an invented total would lie");
            assert!(fraction < f64::EPSILON, "a bar with no total is empty");
            assert!(jobs.is_running(), "the job is still running");
        });
    }

    #[test]
    fn pulling_all_stops_everything_and_the_brake_notices() {
        tk::ui(|| {
            let jobs = Jobs::new();
            let (id, brake) = jobs.begin(Kind::Trash, "3 items", Some(3), Unit::Rows);
            jobs.add_brake(id, &brake);
            jobs.pull_all();
            assert!(brake.pulled());
            assert!(
                brake.vfs().ensure_active().is_err(),
                "the flag the crate's own loops watch is set too"
            );
            jobs.finish(id);
        });
    }

    #[test]
    fn the_first_job_keeps_the_label_when_the_second_finishes() {
        tk::ui(|| {
            let jobs = Jobs::new();
            let (first, _) = jobs.begin(Kind::Copy, "a.txt", Some(1), Unit::Rows);
            let (second, _) = jobs.begin(Kind::Move, "b.txt", Some(1), Unit::Rows);
            jobs.finish(second);
            assert!(jobs.is_running(), "one is still running");
            assert_eq!(
                jobs.label_text(),
                "Copying a.txt",
                "the label names the oldest job, which is the one still owed an answer"
            );
            jobs.finish(first);
            assert!(!jobs.is_running());
        });
    }

    #[test]
    fn the_change_callback_hears_about_empty_and_non_empty() {
        tk::ui(|| {
            let jobs = Jobs::new();
            let heard = Rc::new(RefCell::new(String::new()));
            {
                let heard = Rc::clone(&heard);
                jobs.on_change(move |status: Status| {
                    heard
                        .borrow_mut()
                        .push_str(if status.running { "y" } else { "n" });
                });
            }
            let (id, _) = jobs.begin(Kind::Delete, "gone.txt", Some(1), Unit::Rows);
            jobs.finish(id);
            assert_eq!(heard.borrow().as_str(), "yn");
        });
    }

    #[test]
    fn the_same_callback_hears_about_a_record_arriving_and_being_spent() {
        tk::ui(|| {
            let jobs = Jobs::new();
            let heard = Rc::new(RefCell::new(String::new()));
            {
                let heard = Rc::clone(&heard);
                jobs.on_change(move |status: Status| {
                    heard
                        .borrow_mut()
                        .push_str(if status.undoable { "u" } else { "-" });
                });
            }
            jobs.record(record_at("/tmp/a"));
            assert!(jobs.take().is_some(), "the record is there to be spent");
            assert!(jobs.take().is_none(), "and spending it is not repeatable");
            assert_eq!(heard.borrow().as_str(), "u-");
        });
    }

    #[test]
    fn a_record_makes_the_undo_action_sensitive_and_a_taken_one_does_not() {
        let jobs = Jobs::new();
        assert!(!jobs.is_undoable(), "nothing to put back in a fresh window");
        jobs.record(record_at("/tmp/a"));
        assert!(jobs.is_undoable());
        let _taken = jobs.take();
        assert!(!jobs.is_undoable());
    }

    #[test]
    fn a_newer_record_sweeps_what_the_older_one_was_keeping() {
        let dir = std::env::temp_dir().join("ufm-jobs-sweep");
        std::fs::create_dir_all(&dir).expect("a stash to sweep");
        std::fs::write(dir.join("old"), b"bytes").expect("a kept file");
        let jobs = Jobs::new();
        let mut keeping = Record::created(Location::file("/tmp/new"));
        keeping.stash = Some(dir.clone());
        jobs.record(keeping);
        jobs.record(record_at("/tmp/b"));
        assert!(
            !dir.exists(),
            "the displaced bytes of the operation the window forgot are gone too"
        );
    }

    /// A record with no bytes behind it, for assertions about the slot rather
    /// than about what is in it.
    fn record_at(path: &str) -> Record {
        Record::moved(&Location::file(path), &Location::file("/tmp/elsewhere"))
    }

    #[test]
    fn a_report_for_a_finished_job_is_dropped() {
        tk::ui(|| {
            let jobs = Jobs::new();
            let (id, _) = jobs.begin(Kind::Copy, "late.txt", Some(1), Unit::Rows);
            jobs.finish(id);
            jobs.apply(&Progress {
                id,
                detail: "late.txt".to_string(),
                done: 1,
                total: Some(1),
                unit: Unit::Rows,
                ..Default::default()
            });
            assert!(!jobs.is_running(), "a stale report cannot restart the job");
        });
    }

    #[test]
    fn the_reporter_flushes_the_last_measurement_inside_the_throttle() {
        tk::ui(|| {
            let queue = Queue::without_source().expect("a pipe can be made");
            let jobs = Jobs::new();
            let (id, _) = jobs.begin(Kind::Copy, "slow.bin", Some(2), Unit::Bytes);
            let mut reporter = Reporter::new(&queue.handle(), id);
            reporter.update("slow.bin", 1, Some(2), Unit::Bytes);
            reporter.update("slow.bin", 2, Some(2), Unit::Bytes);
            reporter.flush();
            let reports: Vec<Progress> = queue
                .take()
                .into_iter()
                .filter_map(|event| match event {
                    Event::Progress { report } => Some(report),
                    _ => None,
                })
                .collect();
            assert_eq!(reports.len(), 2);
            assert_eq!(reports[1].done, 2);
            assert_eq!(reports[0].done, 1);
            assert_eq!(reports[0].id, id);
            assert_eq!(
                reports[0].unit,
                Unit::Bytes,
                "the worker said what it counts"
            );
        });
    }
}
