//! The record of what the window has running, and the strip that says so.
//!
//! A copy that takes four seconds used to report once, at the end, which made a
//! working program and a hung one look identical from the outside. This module is
//! the answer to that: an operation that can take a while registers a [`Job`]
//! here before it starts, reports into it as it goes, and is struck off when it
//! reports its outcome. The strip is the visible half. The table underneath is
//! also what a later undo will read, which is the other reason the record lives
//! here rather than inside whichever widget started the work.
//!
//! The table is main-thread state, and that is a decision rather than an
//! accident. The conflict prompt can block a paste inside a nested main loop
//! (see [`super::conflict`]), so a record kept on the worker would be written
//! from two places at once; instead a worker only ever sends [`Progress`]
//! reports down the queue, and the main thread folds them in. The one thing that
//! does cross threads is the [`Brake`], because a button has to be able to stop
//! a worker that is listening to nothing else — `GIO`'s cancellable and the
//! crate's own [`ufm_vfs::Cancel`] flag are both cheap to share, and a worker
//! already knows how to watch the second.
//!
//! The widgets are built by [`Jobs::install`] rather than by [`Jobs::new`], so
//! that the record exists on its own: an operation started before a window has
//! drawn anything still gets a row in the table, and a test of the bookkeeping
//! needs no display.

use std::cell::{Cell, RefCell, RefMut};
use std::fmt;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use gio::prelude::*;
use gtk::prelude::*;
use ufm_core::entry::human_size;
use ufm_vfs::Cancel;

use super::job::{Event, Handle};
use super::undo::Record;

/// How often a worker may report. The queue behind a report is a self-pipe — one
/// event costs a write and a main-loop wake-up — so a copy of a hundred thousand
/// files would spend more on announcements than on copying if every chunk of
/// every file produced one. A report dropped for timing is not lost: the strip
/// keeps showing the last one that arrived, and the finish report always gets
/// through.
const THROTTLE: Duration = Duration::from_millis(100);

/// What a running job is doing, in the one word the strip needs. The record
/// keeps the word rather than the kind, so the strip can paint without knowing
/// what an operation was — only what it should be called.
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
    /// Putting the last operation back. Its own kind rather than a reuse of
    /// `Move`, because restoring from the trash moves rows that were not moved
    /// out in the first place and the strip's word has to match what the bar is
    /// counting.
    Undo,
}

impl Kind {
    /// The present-tense word for the strip.
    #[must_use]
    pub fn gerund(self) -> &'static str {
        match self {
            Self::Copy => "Copying",
            Self::Move => "Moving",
            Self::Trash => "Moving to trash",
            Self::Delete => "Deleting",
            Self::Extract => "Extracting",
            Self::Compress => "Compressing",
            Self::Undo => "Undoing",
        }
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

/// What a job's `done` and `total` count. The worker knows which one it is before
/// it writes anything — a paste of plain files has a size for every row already,
/// a paste containing a folder does not — and the strip cannot guess it, because
/// `7 of 9` and `7.0 MB of 9.0 MB` are the same two numbers read two ways.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Unit {
    /// Rows, files, members: things that are counted whole.
    #[default]
    Rows,
    /// Bytes, spelled as a size on the strip.
    Bytes,
}

/// Which job a report belongs to. Opaque on purpose: the id is handed out by
/// [`Jobs::begin`] and only ever compared, never read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct JobId(u64);

impl JobId {
    /// The number the strip's rows and the transfer dialog's buttons use to name this
    /// job. An id is compared rather than read everywhere else; this is only for
    /// crossing the boundary where a `u64` is the parameter type, which is what an
    /// action's target and the table's keys are.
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
/// and the timed wait is the backstop for a wake-up that arrives before the
/// worker sat down.
#[derive(Debug, Clone)]
pub struct Brake {
    gio: gio::Cancellable,
    vfs: Cancel,
    held: Arc<(Mutex<bool>, Condvar)>,
}

/// How long [`Brake::wait`] sleeps between looks at the cancel flag. Long enough
/// that a paused worker costs nothing measurable, short enough that Cancel still
/// answers promptly if the wake-up from [`Brake::resume`] is the one that was
/// lost.
const HOLD_POLL: Duration = Duration::from_millis(100);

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
        // A worker sitting in the pause gate has to be woken to be told it is
        // cancelled; without this, Cancel during a pause waits for Resume.
        self.held.1.notify_all();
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
        while self.holding() && !self.pulled() {
            let Ok(guard) = held.lock() else {
                break; // a poisoned flag says nothing about whether to move
            };
            let _ = wake.wait_timeout(guard, HOLD_POLL);
        }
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

/// One word from a worker about a job it is running: what it is touching now,
/// how far along it is, and how far along it expects to be.
///
/// `done` and `total` count bytes for a byte job and rows for a row job, and
/// which one this is is the worker's business — the strip prints them the way
/// the worker said. A paste of plain files counts bytes, because the listing
/// already knew every size; a paste containing a folder counts rows, because
/// the size of a tree is not known until it has been walked and inventing one
/// would make the bar lie.
///
/// A job that counts bytes still knows how many rows that is, and a dialog that
/// showed only the bytes could not answer "how many files are left", so
/// [`Progress::items`] travels beside them rather than instead of them. The two
/// are still never mixed into one bar.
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
    /// The whole, when it is knowable ahead of time. `None` is the honest answer
    /// for a folder whose contents have not been listed, and for a helper
    /// command doing the work out of sight; the strip shows a moving bar for
    /// those rather than a percentage that would be invented.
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
    /// Every queue that wants this job's reports. One for an operation whose only
    /// reader is the window that started it; two once a transfer dialog is in the
    /// picture, because the dialog is written to outlive that window and the
    /// queue it reports through dies with it.
    sinks: Vec<Handle>,
    id: JobId,
    last: Option<Instant>,
    started: Instant,
}

impl Reporter {
    #[must_use]
    pub(crate) fn new(handle: &Handle, id: JobId) -> Self {
        Self {
            sinks: vec![handle.clone()],
            id,
            last: None,
            started: Instant::now(),
        }
    }

    /// Report to `handle` as well as to the queue already being written to.
    pub(crate) fn also(&mut self, handle: &Handle) {
        self.sinks.push(handle.clone());
    }

    /// Say where the job has got, unless it said so less than [`THROTTLE`] ago.
    pub fn update(&mut self, detail: &str, done: u64, total: Option<u64>, unit: Unit) {
        self.publish(Progress {
            id: self.id,
            detail: detail.to_string(),
            done,
            total,
            unit,
            ..Default::default()
        });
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
        self.publish(Progress {
            id: self.id,
            detail: detail.to_string(),
            done,
            total,
            unit,
            items: Some(items),
            preparing,
            elapsed: Duration::ZERO,
        });
    }

    fn publish(&mut self, mut report: Progress) {
        let now = Instant::now();
        if self
            .last
            .is_some_and(|then| now.duration_since(then) < THROTTLE)
        {
            return;
        }
        self.last = Some(now);
        report.elapsed = now.duration_since(self.started);
        for sink in &self.sinks {
            sink.send(Event::Progress {
                report: report.clone(),
            });
        }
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
    /// The strip's label: what is happening, to what.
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

/// The widgets, once the window has asked for them.
#[derive(Debug)]
struct Strip {
    root: gtk::Box,
    banner: adw::Banner,
    bar: gtk::ProgressBar,
    /// The hold switch. A [`gtk::ToggleButton`] behind a stateful action, which
    /// is what lets the button read the job's state as well as set it: the strip
    /// has to be able to say "held" for a pause the dialog started.
    pause: gtk::ToggleButton,
    /// Opens the dialog for the job whose words are in the banner.
    more: gtk::Button,
    /// The row under the bar, which is where both live while something runs.
    under: gtk::Box,
    /// Which job `more` names, so that a repaint of the banner's job moves the
    /// button's target with it.
    more_for: Cell<Option<u64>>,
    details: gtk::Box,
    rows: RefCell<std::collections::HashMap<u64, (gtk::Box, gtk::Label, gtk::ProgressBar)>>,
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
    /// Whether every running job is being held, which is what the pause switch
    /// shows. `false` while nothing runs, so the switch is never left reading as
    /// held over an empty strip.
    pub paused: bool,
}

/// What the table calls when the answer to either of those changes.
///
/// Named rather than written out at the field, because the type as written is
/// long enough that clippy calls it complex, and the name says what the boxed
/// closure is for.
type OnChange = Box<dyn FnMut(Status)>;

/// The table of running jobs and the strip that shows them. One per window,
/// owned by the window's handlers the way the popup and the preview are.
pub struct Jobs {
    next: Cell<u64>,
    /// In the order they started, which is the order the strip prefers: the
    /// oldest job is the one the user is still waiting for. A handful of entries
    /// at most — only the operations that spawn a worker register here — so a
    /// `Vec` beats a map and keeps the choice deterministic.
    runs: RefCell<Vec<Job>>,
    /// The last operation that can be put back, one deep. Kept here rather than
    /// on the window because the table is already the thing that hears about
    /// operations finishing, and already the thing the strip's sensitivity is
    /// read from.
    ///
    /// One rather than a stack: each new record sweeps the previous one's stash,
    /// so what a session holds is bounded by the last operation's displaced files
    /// rather than by everything the window has done since it opened.
    record: RefCell<Option<Record>>,
    /// `None` until [`Jobs::install`], which is what lets the record exist in a
    /// program with no window, and in a test with no display.
    strip: RefCell<Option<Strip>>,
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
    /// An empty table with no strip. Nothing runs until [`Jobs::begin`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            next: Cell::new(1),
            runs: RefCell::new(Vec::new()),
            record: RefCell::new(None),
            strip: RefCell::new(None),
            on_change: RefCell::new(None),
            alive: Arc::new(()),
        }
    }

    /// A weak handle to this table's life, which is the window's life. Handed to
    /// [`super::transfer::set_undo_sink`] and to every [`super::transfer::Watch`],
    /// both of which have to be able to ask the question after the window may be
    /// gone.
    #[must_use]
    pub fn liveness(&self) -> std::sync::Weak<()> {
        Arc::downgrade(&self.alive)
    }

    /// Build the strip, wire its button to `win.cancel`, and put it under
    /// `parent`. Where in the window it goes is the window's decision; the strip
    /// only knows it is hidden while nothing is running.
    ///
    /// The button names the action rather than carrying a handler, so that the
    /// keyboard, the menu and the mouse all reach the cancellation by the same
    /// door and the button's sensitivity is `GTK`'s to maintain.
    pub fn install(&self, parent: &gtk::Box) {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.add_css_class("ufm-jobs");
        root.set_visible(false);
        // The status line is an `AdwBanner`: the ellipsised single line, the
        // button at its end, and the way it slides in and out are all things this
        // widget already gets right, and the title is a plain string, so a job
        // that renames itself mid-flight cannot leave the layout behind.
        let banner = adw::Banner::new("");
        banner.set_button_label(Some("Cancel All"));
        banner.set_action_name(Some("win.cancel"));
        root.append(&banner);
        let bar = gtk::ProgressBar::new();
        bar.add_css_class("ufm-usage");
        bar.set_size_request(120, -1);
        bar.set_halign(gtk::Align::Start);
        bar.set_valign(gtk::Align::Center);
        glib::timeout_add_local(Duration::from_millis(100), {
            let bar = bar.downgrade();
            move || {
                let Some(bar) = bar.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                if bar.is_mapped() && !bar.shows_text() {
                    bar.pulse();
                }
                glib::ControlFlow::Continue
            }
        });
        let details = gtk::Box::new(gtk::Orientation::Vertical, 8);
        details.set_margin_top(8);
        details.set_margin_bottom(8);
        details.set_margin_start(8);
        details.set_margin_end(8);
        let scroll = gtk::ScrolledWindow::new();
        scroll.set_max_content_height(320);
        scroll.set_propagate_natural_height(true);
        scroll.set_child(Some(&details));
        let popover = gtk::Popover::new();
        popover.set_child(Some(&scroll));
        let button = gtk::MenuButton::builder()
            .label("Operations")
            .popover(&popover)
            .build();
        // Pause is a stateful action's toggle rather than a button with a handler:
        // the widget then reads its own state from the action, which is the only
        // way the strip can show a pause the transfer dialog started, and the only
        // way `Escape`-style keyboard focus reaches it without a second binding.
        let pause = gtk::ToggleButton::new();
        pause.set_icon_name("media-playback-pause-symbolic");
        pause.set_tooltip_text(Some("Pause the running operations"));
        pause.set_action_name(Some("win.pause"));
        pause.add_css_class("ufm-job-pause");
        let more = gtk::Button::with_label("Details");
        more.set_action_name(Some("win.transfer"));
        more.add_css_class("ufm-job-details");
        let under = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        under.set_margin_start(6);
        under.set_margin_end(6);
        under.set_margin_bottom(6);
        under.append(&bar);
        under.append(&pause);
        under.append(&more);
        under.append(&button);
        root.append(&under);
        parent.append(&root);
        *self.strip.borrow_mut() = Some(Strip {
            root,
            banner,
            bar,
            pause,
            more,
            under,
            more_for: Cell::new(None),
            details,
            rows: RefCell::new(std::collections::HashMap::new()),
        });
        self.paint();
    }

    /// Hear about the strip going empty and non-empty and about the last
    /// operation becoming available to undo, which is how the window keeps
    /// `win.cancel` and `win.undo` sensitive exactly when pulling them would do
    /// something.
    pub fn on_change(&self, on_change: impl FnMut(Status) + 'static) {
        *self.on_change.borrow_mut() = Some(Box::new(on_change));
    }

    /// Register a job about to run and hand out its id and its brake.
    ///
    /// The caller must eventually report [`Event::JobFinished`] for the id — the
    /// table has no other way to learn that a job is over, and a strip left on
    /// screen after its job died is worse than no strip at all.
    #[must_use]
    pub fn begin(
        &self,
        kind: Kind,
        detail: &str,
        total: Option<u64>,
        unit: Unit,
    ) -> (JobId, Brake) {
        let id = JobId(self.next.get());
        self.next.set(self.next.get() + 1);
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
    /// brakes is stopped by pulling any of them, so the strip pulls them all.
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

    /// Pull every brake of every running job. The action behind the button, and
    /// honest about its name: one button stops everything this window started,
    /// because a strip that shows one job while another runs behind it would
    /// have to say which one the button means.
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

    /// Hold, or let go of, every job this window has running. The switch's
    /// handler, and the same words the strip's own button uses: one control
    /// speaks for everything the strip speaks for.
    ///
    /// Holding is not a state the table stores. The brakes hold it, which is the
    /// only way a pause started from the transfer dialog and one started from
    /// here cannot disagree, and the only way a job that finishes while held
    /// cannot leave a stale flag behind.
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

    /// Hold one job, by the number the strip's own row carries.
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

    /// Read the brakes again and repaint the strip. Called when something the table
    /// does not hear about changes them — a transfer dialog holding a job — because a
    /// held copy reports nothing and a strip that repaints only on reports would go on
    /// describing a copy that is standing still.
    pub fn refresh(&self) {
        self.paint();
    }

    /// The id of the job the strip is reporting, which is the one the Details
    /// button names and the one a keyboard user means by "this operation".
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

    /// What the strip's status line says right now. Empty when there is no strip
    /// or no job. For tests, and for nothing that has to be fast.
    #[must_use]
    pub fn label_text(&self) -> String {
        self.strip
            .borrow()
            .as_ref()
            .map_or_else(String::new, |strip| strip.banner.title().to_string())
    }

    /// The bar's text and fraction, for a test that wants to check what a report
    /// did without reaching into the table. The text is only reported while the bar
    /// is showing one, which is the same rule the widget is under.
    #[must_use]
    pub fn reading(&self) -> (Option<String>, f64) {
        let strip = self.strip.borrow();
        match strip.as_ref() {
            Some(strip) => {
                let text = if strip.bar.shows_text() {
                    strip.bar.text().map(|text| text.to_string())
                } else {
                    None
                };
                (text, strip.bar.fraction())
            }
            None => (None, 0.0),
        }
    }

    /// Whether the strip is on screen.
    #[must_use]
    pub fn shown(&self) -> bool {
        self.strip
            .borrow()
            .as_ref()
            .is_some_and(|strip| strip.root.get_visible())
    }

    fn find_mut(&self, id: JobId) -> Option<RefMut<'_, Job>> {
        let Ok(runs) = self.runs.try_borrow_mut() else {
            return None;
        };
        let index = runs.iter().position(|job| job.id == id)?;
        Some(RefMut::map(runs, |jobs| &mut jobs[index]))
    }

    /// Repaint the strip from the table and announce any change in what the two
    /// actions can do. The oldest job wins the label: it is the one the user asked
    /// for first, and the one most likely to be why the window feels slow.
    fn paint(&self) {
        let runs = self.runs.borrow();
        if let (Some(strip), Some(job)) = (self.strip.borrow().as_ref(), runs.first()) {
            strip.banner.set_title(&if runs.len() > 1 {
                format!("{} · {} operations running", job.label(), runs.len())
            } else {
                job.label()
            });
            strip.bar.set_fraction(job.fraction());
            let tally = job.tally();
            strip.bar.set_text(tally.as_deref());
            strip.bar.set_show_text(tally.is_some());
            // The Details button names the job the banner describes, so that the
            // button and the words beside it can never point at two operations.
            let id = job.id.0;
            if strip.more_for.get() != Some(id) {
                strip.more_for.set(Some(id));
                strip.more.set_action_target_value(Some(&id.to_variant()));
            }
        }
        if let Some(strip) = self.strip.borrow().as_ref() {
            let mut rows = strip.rows.borrow_mut();
            rows.retain(|id, (row, _, _)| {
                let keep = runs.iter().any(|job| job.id.0 == *id);
                if !keep {
                    strip.details.remove(row);
                }
                keep
            });
            for job in runs.iter() {
                let (_, label, bar) = rows.entry(job.id.0).or_insert_with(|| {
                    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
                    let label = gtk::Label::new(None);
                    label.set_max_width_chars(40);
                    label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
                    label.set_hexpand(true);
                    let bar = gtk::ProgressBar::new();
                    bar.set_width_request(100);
                    let cancel = gtk::Button::with_label("Cancel");
                    cancel.set_action_name(Some("win.cancel-job"));
                    cancel.set_action_target_value(Some(&job.id.0.to_variant()));
                    row.append(&label);
                    row.append(&bar);
                    row.append(&cancel);
                    strip.details.append(&row);
                    (row, label, bar)
                });
                label.set_text(&job.label());
                if job.total.is_some() {
                    bar.set_fraction(job.fraction());
                } else {
                    bar.pulse();
                }
                bar.set_text(job.tally().as_deref());
                bar.set_show_text(job.total.is_some());
            }
        }
        let status = Status {
            running: !runs.is_empty(),
            undoable: self.record.borrow().is_some(),
            paused: !runs.is_empty() && runs.iter().all(Job::held),
        };
        if let Some(strip) = self.strip.borrow().as_ref() {
            // The banner is revealed by the same rule that shows the strip, so
            // that the widget's own slide-in is what the user sees rather than a
            // box appearing with its contents already in place.
            strip.banner.set_revealed(status.running);
            strip.root.set_visible(status.running);
            // The switch reads the brakes rather than a flag of its own, which is
            // what lets a pause started in the transfer dialog show up here and
            // one started here show up there.
            if strip.pause.is_active() != status.paused {
                strip.pause.set_active(status.paused);
            }
            // With no job there is no target to name, and a button that would
            // activate its action with a missing parameter is worse than one GTK
            // holds insensitive.
            if runs.is_empty() && strip.more_for.get().is_some() {
                strip.more_for.set(None);
                strip.more.set_action_target_value(None);
            }
        }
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

    /// A table with its strip built, which is what a window has and what most of
    /// these assertions are about.
    fn installed() -> (Jobs, gtk::Box) {
        let jobs = Jobs::new();
        let parent = gtk::Box::new(gtk::Orientation::Vertical, 0);
        jobs.install(&parent);
        (jobs, parent)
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
    fn the_record_needs_no_display_and_says_nothing_until_installed() {
        let jobs = Jobs::new();
        let (id, _) = jobs.begin(Kind::Copy, "report.pdf", Some(9), Unit::Rows);
        assert!(jobs.is_running(), "the job is on the books");
        assert!(!jobs.shown(), "and there is no strip to show");
        jobs.finish(id);
        assert!(!jobs.is_running());
    }

    #[test]
    fn a_running_job_shows_the_strip_and_names_itself() {
        tk::ui(|| {
            let (jobs, _parent) = installed();
            let (id, brake) = jobs.begin(Kind::Copy, "report.pdf", Some(9), Unit::Rows);
            assert!(jobs.shown(), "the strip says so");
            assert_eq!(jobs.label_text(), "Copying report.pdf");
            assert!(!brake.pulled());
            jobs.finish(id);
            assert!(!jobs.shown(), "and it goes away when the job does");
        });
    }

    #[test]
    fn a_report_moves_the_bar_and_a_byte_total_is_spelled_as_size() {
        tk::ui(|| {
            let (jobs, _parent) = installed();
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
            let (jobs, _parent) = installed();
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
            assert!(jobs.shown(), "and the strip still says the job is running");
        });
    }

    #[test]
    fn pulling_the_strip_stops_everything_and_the_brake_notices() {
        tk::ui(|| {
            let (jobs, _parent) = installed();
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
    fn the_second_job_keeps_the_strip_and_the_first_job_keeps_the_label() {
        tk::ui(|| {
            let (jobs, _parent) = installed();
            let (first, _) = jobs.begin(Kind::Copy, "a.txt", Some(1), Unit::Rows);
            let (second, _) = jobs.begin(Kind::Move, "b.txt", Some(1), Unit::Rows);
            jobs.finish(second);
            assert!(jobs.shown(), "one is still running");
            assert_eq!(
                jobs.label_text(),
                "Copying a.txt",
                "the label names the oldest job, which is the one still owed an answer"
            );
            jobs.finish(first);
            assert!(!jobs.shown());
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
            let (jobs, _parent) = installed();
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
            assert!(!jobs.shown(), "a stale report does not reopen the strip");
        });
    }

    #[test]
    fn the_reporter_speaks_once_and_then_waits() {
        tk::ui(|| {
            let queue = Queue::without_source().expect("a pipe can be made");
            let jobs = Jobs::new();
            let (id, _) = jobs.begin(Kind::Copy, "slow.bin", Some(2), Unit::Bytes);
            let mut reporter = Reporter::new(&queue.handle(), id);
            reporter.update("slow.bin", 1, Some(2), Unit::Bytes);
            reporter.update("slow.bin", 2, Some(2), Unit::Bytes);
            let reports: Vec<Progress> = queue
                .take()
                .into_iter()
                .filter_map(|event| match event {
                    Event::Progress { report } => Some(report),
                    _ => None,
                })
                .collect();
            assert_eq!(reports.len(), 1, "the second report was inside the pause");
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
