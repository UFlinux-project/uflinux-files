//! The transfer dialog: the window a copy opens when it is worth a window.
//!
//! The strip at the top of a folder window says that something is running. That is
//! the right amount of information for a copy of two files and the wrong amount for
//! a copy of a directory tree: a user who starts a copy of 40 GB and gets a bar with
//! no number on it cannot tell a copy that is working from one that is waiting for a
//! disk, or either from one that finished four minutes ago. The dialog answers those:
//! how far along, how fast, how much is left, what is being written right now, and
//! two buttons that work while it runs.
//!
//! Two things about its lifetime are the point of the design.
//!
//! It is written to outlive the folder window it was started from. The table below
//! is per process rather than per window, and every transfer reports to both queues,
//! so closing the folder you copied out of — which is what people do — costs a strip
//! and not the operation, its Pause button, or its answer.
//!
//! And it opens by itself only for a transfer big enough to want it ([`should_open`]),
//! because a window that appears for a copy of one file is a window the user has to
//! close, and because the strip's Details button opens it for anything at all. The
//! strip stays the compact summary; the dialog is the same job with room to speak.
//!
//! Undo has one documented limit. A transfer's record normally goes to the window
//! that started it, which is where the Undo button lives; when that window is gone by
//! the time the job finishes, the record is handed to whichever folder window is
//! still open, and when none is, the bytes a replacement had been kept in are swept
//! and the copy simply stands. The operation itself is finished and correct in every
//! case; only the ability to put it back depends on a window still being there.
//!
//! The graph is in [`super::chart`], together with the history of measurements that
//! the speed readout and the estimate are computed from.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Weak;
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::glib;

use ufm_core::Location;
use ufm_core::entry::human_size;

use super::chart::{self, Frame, History};
use super::job::{Event, Handle, Queue};
use super::jobs::{Brake, Jobs, Kind, Progress, Unit};
use super::ops;
use super::undo::Record;

/// What an operation tells the process about a transfer it has started: the words
/// for the dialog's heading and the token that says whether the window it came from
/// is still there. Built where the folders are known; handed to [`began`] once the
/// job has an id and a brake to go with them.
#[derive(Debug)]
pub(crate) struct Watch {
    pub(crate) kind: Kind,
    /// `3 items` — the same words the strip uses, from [`ops::count`].
    pub(crate) detail: String,
    /// The folder the rows are read from, for "from Downloads".
    pub(crate) from: String,
    /// The folder they are written to.
    pub(crate) to: String,
    /// Whether the window that started this is alive: the job table's token, which
    /// dies with the window. See [`began`].
    pub(crate) keep: Weak<()>,
}

impl Watch {
    /// An operation with no folder to name in its heading — a trash, a delete, an
    /// undo. Its dialog says what is happening and how much of it is done, which is all
    /// an operation that writes nowhere has to say.
    #[must_use]
    pub(crate) fn bare(kind: Kind, detail: &str, jobs: &Jobs) -> Self {
        Self {
            kind,
            detail: detail.to_string(),
            from: String::new(),
            to: String::new(),
            keep: jobs.liveness(),
        }
    }

    /// An operation that writes into one folder, and so can say where its work will be
    /// found: `Extracting archive.zip to Documents`.
    #[must_use]
    pub(crate) fn into(kind: Kind, detail: &str, folder: &Location, jobs: &Jobs) -> Self {
        Self {
            kind,
            detail: detail.to_string(),
            from: String::new(),
            to: folder.display(),
            keep: jobs.liveness(),
        }
    }
}

/// A transfer that has started, on its way to the table.
#[derive(Debug)]
pub(crate) struct Began {
    pub(crate) id: u64,
    pub(crate) watch: Watch,
    /// The handle the worker's Pause and Cancel buttons drive. Cloned, because the
    /// dialog has to be able to hold a job whose window is gone, and the brake is the
    /// one object both the strip and the dialog and the worker agree on.
    pub(crate) brake: Brake,
    pub(crate) total: Option<u64>,
    pub(crate) unit: Unit,
}

/// What a running transfer looks like to anything that is not the worker doing it.
struct Mirror {
    id: u64,
    kind: Kind,
    detail: String,
    from: String,
    to: String,
    /// Where the job has got and what its whole is: the same pair the strip reads, in
    /// the same units, so that the two widgets cannot quote different numbers about
    /// one operation.
    done: u64,
    total: Option<u64>,
    unit: Unit,
    items: Option<(u64, u64)>,
    preparing: bool,
    /// The worker's brake, read for the hold state rather than remembered, so that
    /// pausing from the strip and pausing from here are the same act.
    brake: Brake,
    /// When the job started: the clock the history is measured against.
    started: Instant,
    history: Rc<RefCell<History>>,
    /// What the job ended with, once it has. `None` while it runs.
    ended: Option<Ended>,
    /// Whether the window that started this is alive: the job table's token, which
    /// dies with the window. It is what `Ask` is routed by, and what decides whether a
    /// finished transfer's record is worth keeping at all.
    keep: Weak<()>,
}

/// How a transfer finished. The words are the ones the originating window's banner
/// got, so the two cannot say different things about one operation.
struct Ended {
    message: String,
    /// Whether the record of what was done went to a different window than the one
    /// the copy started in, which is what makes the dialog say where Undo is. False
    /// when the originating window still has it, and when there was nothing to undo.
    elsewhere: bool,
}

/// Every transfer this process can show a window for, and the one window it has.
struct Hub {
    runs: Vec<Mirror>,
    dialog: Option<Rc<Dialog>>,
    /// Which job `dialog` describes. The dialog is reused rather than rebuilt: a
    /// second transfer joining the first should not move a window the user has
    /// already positioned.
    shown: Cell<Option<u64>>,
    /// The repaint clock, running only while the dialog is on screen and its job is
    /// still writing.
    ticking: RefCell<Option<glib::SourceId>>,
    /// Every folder window that is willing to receive a finished transfer's Undo
    /// record and to repaint its strip when the dialog changes a brake. Windows
    /// register themselves when they build a job table and drop out when their token
    /// dies, which is the only reason the table can tell a closed window from an
    /// open one.
    witnesses: RefCell<Vec<Witness>>,
}

/// What the table can ask of a folder window that is still open.
pub(crate) enum Ask {
    /// Take the record of a finished transfer so its own Undo button can offer it
    /// back. Sent when the window that started the operation is gone: see the
    /// module's note on Undo.
    Undo(Record),
    /// Read the brakes and repaint the strip. Sent when the dialog holds or releases
    /// a job, because a paused copy sends no reports and a strip that only repaints
    /// on reports would keep saying "Copying" over a copy that is standing still.
    Refresh,
}

/// One folder window's standing offer to answer [`Ask`], and the token that says
/// whether the window is still there to answer it.
struct Witness {
    keep: Weak<()>,
    ask: Rc<dyn Fn(Ask)>,
}

impl Hub {
    const fn new() -> Self {
        Self {
            runs: Vec::new(),
            dialog: None,
            shown: Cell::new(None),
            ticking: RefCell::new(None),
            witnesses: RefCell::new(Vec::new()),
        }
    }

    /// The window that started a job holding `keep`, if it is still open.
    fn ask_of(&self, keep: &Weak<()>) -> Option<Rc<dyn Fn(Ask)>> {
        self.witnesses
            .borrow()
            .iter()
            .find(|witness| Weak::ptr_eq(&witness.keep, keep) && witness.keep.upgrade().is_some())
            .map(|witness| Rc::clone(&witness.ask))
    }

    /// Any window that is open, for a record whose own window is not.
    fn any(&self) -> Option<Rc<dyn Fn(Ask)>> {
        self.witnesses
            .borrow()
            .iter()
            .find(|witness| witness.keep.upgrade().is_some())
            .map(|witness| Rc::clone(&witness.ask))
    }

    /// Forget the windows that have closed. Registration is rare — one per window —
    /// so pruning there rather than on every use keeps the reads above straight.
    fn prune(&self) {
        self.witnesses
            .borrow_mut()
            .retain(|witness| witness.keep.upgrade().is_some());
    }

    fn find(&self, id: u64) -> Option<&Mirror> {
        self.runs.iter().find(|job| job.id == id)
    }

    /// The job on screen, if the dialog is showing one.
    fn shown_job(&self) -> Option<&Mirror> {
        self.shown.get().and_then(|id| self.find(id))
    }

    /// Whether the clock has anything left to do: a dialog on screen, and the job it
    /// shows still writing.
    fn ticking(&self) -> bool {
        self.shown_job().is_some_and(|job| job.ended.is_none())
            && self
                .dialog
                .as_ref()
                .is_some_and(|dialog| dialog.window.is_mapped())
    }
}

thread_local! {
    static HUB: RefCell<Hub> = const { RefCell::new(Hub::new()) };
    /// The pipe workers report through, and the queue that owns its descriptor. Both
    /// live for the whole process: a worker that outlives every window still has
    /// somewhere to report, which is the case this module exists for.
    static PIPE: std::sync::OnceLock<Handle> = const { std::sync::OnceLock::new() };
    static QUEUE: RefCell<Option<Queue>> = const { RefCell::new(None) };
}

/// A transfer big enough, or slow enough, to be worth a window of its own.
///
/// A quarter of a gigabyte is more than a folder of documents and less than a folder
/// of video; two hundred rows is a folder nobody counted; a second and a half is how
/// long a bar in the strip can be watched before it stops answering the question the
/// user is actually asking. Any one of the three is enough, because each is a
/// different way of being worth a window.
const BIG: u64 = 256 << 20;

/// See [`BIG`].
const MANY: u64 = 200;

/// See [`BIG`].
const SLOW: Duration = Duration::from_millis(1_500);

/// How often the dialog is repainted while it is on screen. Reports arrive at ten to
/// the second and the numbers in them are smoothed over a second anyway; four repaints
/// a second is enough to watch a bar and a curve move, and a paused copy costs a
/// comparison rather than a walk of the disk.
const REPAINT: Duration = Duration::from_millis(250);

/// Start the table's queue: called once, from the application's startup, before any
/// window can start a transfer. Without it every operation behaves exactly as it did
/// before this module existed, which is what lets the tests and the desktop shell run
/// without one.
pub(crate) fn install() {
    QUEUE.with(|queue| {
        if queue.borrow().is_some() {
            return;
        }
        let Ok(built) = Queue::new(apply) else {
            return; // no pipe: the strip is there, and it is enough
        };
        PIPE.with(|pipe| pipe.set(built.handle()).ok());
        *queue.borrow_mut() = Some(built);
    });
}

/// The queue a transfer reports to in addition to the window that started it.
fn pipe() -> Option<Handle> {
    PIPE.with(|pipe| pipe.get().cloned())
}

/// Hand a started transfer to the table and return the queue its reports should also
/// go down, so that a dialog can follow a job whose window has been closed. `None`
/// when the table was never installed.
pub(crate) fn began(began: Began) -> Option<Handle> {
    let handle = pipe()?;
    handle.send(Event::Began {
        began: Box::new(began),
    });
    Some(handle)
}

/// The window that shows `id`, opened by the strip's Details button.
pub(crate) fn open(id: u64) {
    with(|hub| {
        if hub.find(id).is_none() {
            return;
        }
        hub.shown.set(Some(id));
        show(hub);
        paint(hub);
    });
}

/// Register a folder window as able to answer [`Ask`]. `keep` is the window's job
/// table token, which dies with the window; registering the same window again
/// replaces its offer, and a window that has closed is forgotten here rather than
/// asked and found missing.
pub(crate) fn witness(keep: Weak<()>, ask: impl Fn(Ask) + 'static) {
    let ask: Rc<dyn Fn(Ask)> = Rc::new(ask);
    with(|hub| {
        let mut witnesses = hub.witnesses.borrow_mut();
        witnesses.retain(|witness| {
            witness.keep.upgrade().is_some() && !Weak::ptr_eq(&witness.keep, &keep)
        });
        witnesses.push(Witness { keep, ask });
    });
}

/// Tell the window that started `id` to look at its brakes again. A held copy reports
/// nothing at all, so a strip that repainted only on reports would go on describing a
/// copy that has stopped; the dialog asks for one repaint instead of trusting a timer.
pub(crate) fn refresh(id: u64) {
    let ask = with_return(|hub| hub.find(id).and_then(|job| hub.ask_of(&job.keep)));
    if let Some(ask) = ask {
        ask(Ask::Refresh);
    }
}

/// Put the record of a finished transfer in the hands of a window that can offer it
/// back. See the module's note on Undo.
fn give(hub: &Hub, keep: &Weak<()>, record: Record) {
    hub.prune();
    match hub.ask_of(keep).or_else(|| hub.any()) {
        // A window is open, so the operation can still be put back and the record is
        // worth keeping: it goes to that window's job table, which is what lights its
        // Undo button up.
        Some(ask) => ask(Ask::Undo(record)),
        // Nobody could show the result of putting it back. The bytes a replacement had
        // been kept in are swept rather than left behind.
        None => record.sweep(),
    }
}

/// One call, one borrow of the table. Every entry point goes through here so that no
/// handler can be handed the table twice.
fn with(run: impl FnOnce(&mut Hub)) {
    HUB.with(|hub| run(&mut hub.borrow_mut()));
}

/// Fold one event into the table and repaint whatever is showing.
fn apply(event: Event) {
    with(|hub| match event {
        Event::Began { began } => {
            let Began {
                id,
                watch,
                brake,
                total,
                unit,
            } = *began;
            hub.runs.push(Mirror {
                id,
                kind: watch.kind,
                detail: watch.detail,
                from: watch.from,
                to: watch.to,
                done: 0,
                total,
                unit,
                items: None,
                preparing: false,
                brake,
                started: Instant::now(),
                history: Rc::default(),
                ended: None,
                keep: watch.keep,
            });
            paint(hub);
        }
        Event::Progress { report } => {
            fold(hub, &report);
            paint(hub);
        }
        Event::Ended {
            id,
            message,
            mut undo,
        } => {
            // The record of what was done arrives only when the window that started
            // the copy is gone; while that window lives, its own queue brings the
            // record and its own banner offers the undo.
            let mut hand = None;
            if let Some(job) = hub.runs.iter_mut().find(|job| job.id == id) {
                job.ended = Some(Ended {
                    message,
                    elsewhere: undo.is_some(),
                });
                job.preparing = false;
                hand = undo.take().map(|record| (job.keep.clone(), record));
            }
            // A transfer the user was never shown a window for leaves nothing behind;
            // one that has a dialog stays until the dialog is closed, because the
            // dialog's last line is the answer to the question it was opened to ask.
            if hub.shown.get() != Some(id) {
                hub.runs.retain(|job| job.id != id);
            }
            paint(hub);
            if let Some((keep, record)) = hand {
                give(hub, &keep, record);
            } else if let Some(record) = undo {
                // A record for a job this table no longer has — its window closed
                // before it finished and no dialog was ever opened for it — has
                // nowhere to be offered. Swept here rather than left behind, which is
                // the same answer `give` reaches when no window is open.
                record.sweep();
            }
        }
        // Everything else — listings, thumbnails, mounts — goes to the window that
        // asked for it and is not this queue's business.
        _ => {}
    });
}

/// Fold one progress report into the job it is about, and open the dialog if the job
/// has grown into wanting one.
fn fold(hub: &mut Hub, report: &Progress) {
    let Some(job) = hub.runs.iter_mut().find(|job| job.id == report.id.raw()) else {
        return; // a report for a job that is already over, which is the usual end
    };
    job.done = report.done;
    job.total = report.total;
    job.unit = report.unit;
    job.preparing = report.preparing;
    if report.items.is_some() {
        job.items = report.items;
    }
    if hub.shown.get().is_none() && should_open(job) {
        hub.shown.set(Some(job.id));
        show(hub);
    }
}

/// Whether `job` has become worth a window. See [`BIG`].
fn should_open(job: &Mirror) -> bool {
    if let Some(total) = job.total {
        let worth_it = match job.unit {
            Unit::Bytes => total >= BIG,
            Unit::Rows => total >= MANY,
        };
        if worth_it {
            return true;
        }
    }
    job.items.is_some_and(|(_, whole)| whole >= MANY) || job.started.elapsed() >= SLOW
}

/// The dialog for the job the table has decided to show, built on first use.
fn show(hub: &mut Hub) {
    if hub.dialog.is_none() {
        let dialog = Rc::new(Dialog::new());
        let weak = Rc::downgrade(&dialog);
        dialog.window.connect_close_request(move |_| {
            if let Some(dialog) = weak.upgrade() {
                dialog.retire();
            }
            glib::Propagation::Proceed
        });
        hub.dialog = Some(dialog);
    }
    if let Some(dialog) = &hub.dialog {
        dialog.window.present();
    }
}

/// Repaint the dialog from the job it is showing, and settle the repaint clock.
fn paint(hub: &mut Hub) {
    let dialog = hub.dialog.clone();
    match (dialog, hub.shown_job()) {
        (Some(dialog), Some(job)) => dialog.paint(job),
        (Some(dialog), None) => {
            dialog.retire();
            hub.dialog = None;
            hub.shown.set(None);
        }
        (None, _) => {}
    }
    settle(hub);
}

/// Start or stop the repaint clock.
fn settle(hub: &mut Hub) {
    let want = hub.ticking();
    let have = hub.ticking.borrow().is_some();
    if want == have {
        return;
    }
    if want {
        let id = glib::timeout_add_local(REPAINT, || {
            let keep = with_return(|hub| {
                sample(hub);
                paint(hub);
                hub.ticking()
            });
            if keep {
                glib::ControlFlow::Continue
            } else {
                HUB.with(|hub| hub.borrow_mut().ticking.borrow_mut().take());
                glib::ControlFlow::Break
            }
        });
        *hub.ticking.borrow_mut() = Some(id);
    } else if let Some(id) = hub.ticking.borrow_mut().take() {
        id.remove();
    }
}

/// [`with`] for a caller that has to answer a question as it goes.
fn with_return<T>(run: impl FnOnce(&mut Hub) -> T) -> T {
    HUB.with(|hub| run(&mut hub.borrow_mut()))
}

/// Take one measurement of the job on screen.
///
/// Sampling happens on the clock rather than on reports, which is what makes a stalled
/// or paused copy read as stalled: the bytes stop and the clock does not, and a rate
/// computed from that pair is zero rather than the average of the last good second.
fn sample(hub: &mut Hub) {
    let Some(job) = hub.shown_job() else { return };
    if job.ended.is_some() || job.preparing {
        return;
    }
    job.history
        .borrow_mut()
        .add(job.started.elapsed(), job.done);
}

/// The dialog itself.
struct Dialog {
    window: adw::Window,
    heading: adw::WindowTitle,
    bar: gtk::ProgressBar,
    speed: gtk::Label,
    graph: gtk::Picture,
    pause: gtk::ToggleButton,
    cancel: gtk::Button,
    current: gtk::Label,
    items: gtk::Label,
    eta: gtk::Label,
    details: gtk::Revealer,
    more: gtk::ToggleButton,
    /// The completion state: what happened, and where its Undo button ended up.
    over: gtk::Box,
    over_label: gtk::Label,
    /// The job whose numbers are on screen, shared with the graph's draw func so that
    /// the curve can be read at paint time rather than remembered.
    shown: Rc<Cell<Option<u64>>>,
    /// Set while the dialog is being painted. Syncing the pause switch to the brake
    /// fires the switch's own handler, and that handler asks the table for the thing
    /// the table is in the middle of doing — from inside the paint, the table is
    /// already borrowed, so the ask would be a second borrow of it.
    syncing: Rc<Cell<bool>>,
}

impl Dialog {
    fn new() -> Self {
        let heading = adw::WindowTitle::new("", "");
        let bar = gtk::ProgressBar::new();
        bar.add_css_class("ufm-transfer-bar");

        let speed = gtk::Label::new(Some(""));
        speed.add_css_class("ufm-transfer-speed");
        speed.add_css_class("title-2");
        speed.set_halign(gtk::Align::Start);

        let graph = gtk::Picture::new();
        graph.add_css_class("ufm-transfer-graph");
        // The curve is the only widget in the dialog with no words of its own, so it
        // is named once rather than read out as "image": the numbers it is a picture
        // of are the label above it, which a screen reader reaches on its own.
        graph.set_accessible_role(gtk::AccessibleRole::Img);
        graph.set_property("accessible-label", "Throughput of this transfer");
        graph.set_tooltip_text(Some(
            "How fast this transfer is writing, newest at the right edge.",
        ));
        graph.set_content_fit(gtk::ContentFit::Fill);
        graph.set_vexpand(true);
        graph.set_size_request(280, chart::HEIGHT);

        let current = detail_label("");
        let items = detail_label("");
        let eta = detail_label("");

        let rows = gtk::Grid::new();
        rows.set_row_spacing(4);
        rows.set_column_spacing(16);
        rows.set_margin_top(6);
        attach_row(&rows, "Writing:", &current, 0);
        attach_row(&rows, "Items left:", &items, 1);
        attach_row(&rows, "Time left:", &eta, 2);

        let details = gtk::Revealer::new();
        details.set_transition_type(gtk::RevealerTransitionType::SlideDown);
        details.set_reveal_child(true);
        details.set_child(Some(&rows));

        let more = gtk::ToggleButton::with_label("Fewer Details");
        more.set_active(true);
        more.set_valign(gtk::Align::Center);

        let pause = gtk::ToggleButton::with_label("Pause");
        pause.add_css_class("ufm-transfer-pause");
        let cancel = gtk::Button::with_label("Cancel");
        cancel.add_css_class("destructive-action");

        // The last line the dialog says, and the only one that is not a number. The
        // record of what was done is not kept here: Undo lives in a folder window,
        // where the folders it names are on screen. See the module's note on Undo.
        let over_label = gtk::Label::new(None);
        over_label.set_wrap(true);
        over_label.set_xalign(0.5);
        over_label.set_max_width_chars(52);
        over_label.add_css_class("caption");
        let over = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        over.set_margin_top(6);
        over.set_halign(gtk::Align::Center);
        over.append(&over_label);
        over.set_visible(false);

        let body = gtk::Box::new(gtk::Orientation::Vertical, 8);
        body.set_margin_top(12);
        body.set_margin_bottom(12);
        body.set_margin_start(18);
        body.set_margin_end(18);
        body.append(&bar);
        body.append(&speed);
        body.append(&graph);
        body.append(&over);

        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        buttons.set_halign(gtk::Align::Center);
        buttons.set_margin_bottom(12);
        buttons.append(&pause);
        buttons.append(&cancel);
        buttons.append(&more);

        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.append(&body);
        content.append(&details);
        content.append(&buttons);

        let header = adw::HeaderBar::new();
        header.set_title_widget(Some(&heading));
        let view = adw::ToolbarView::new();
        view.add_top_bar(&header);
        view.set_content(Some(&content));

        let window = adw::Window::builder()
            .default_width(420)
            .hide_on_close(true)
            .build();
        window.set_content(Some(&view));
        window.add_css_class("ufm-transfer");

        let shown: Rc<Cell<Option<u64>>> = Rc::default();
        let syncing: Rc<Cell<bool>> = Rc::default();
        let dialog = Self {
            window,
            heading,
            bar,
            speed,
            graph,
            pause,
            cancel,
            current,
            items,
            eta,
            details,
            more,
            over,
            over_label,
            shown: Rc::clone(&shown),
            syncing: Rc::clone(&syncing),
        };
        dialog.wire(&shown, &syncing);
        dialog
    }

    /// The buttons. Each acts on the job the dialog is showing, through the table:
    /// the brake it drives is the same object the worker is watching, which is what
    /// lets a dialog whose window has gone still hold and stop its transfer.
    fn wire(&self, shown: &Rc<Cell<Option<u64>>>, syncing: &Rc<Cell<bool>>) {
        self.pause.connect_toggled({
            let shown = Rc::clone(shown);
            let syncing = Rc::clone(syncing);
            move |button| {
                if syncing.get() {
                    return; // this is the paint telling us the state, not a click
                }
                let held = button.is_active();
                button.set_label(if held { "Resume" } else { "Pause" });
                let id = with_return(|hub| {
                    shown.get().and_then(|id| {
                        let job = hub.find(id)?;
                        if held {
                            job.brake.pause();
                        } else {
                            job.brake.resume();
                        }
                        Some(job.id)
                    })
                });
                // The strip reads its own pause state from the same brake, and a held
                // copy sends no report to make it repaint, so it is asked directly.
                if let Some(id) = id {
                    refresh(id);
                }
            }
        });
        self.cancel.connect_clicked({
            let shown = Rc::clone(shown);
            move |_| {
                with(|hub| {
                    if let Some(job) = shown.get().and_then(|id| hub.find(id)) {
                        job.brake.pull();
                    }
                });
            }
        });
        self.more.connect_toggled({
            let details = self.details.clone();
            let more = self.more.clone();
            move |button| {
                details.set_reveal_child(button.is_active());
                more.set_label(if button.is_active() {
                    "Fewer Details"
                } else {
                    "More Details"
                });
            }
        });
    }

    /// Repaint from one job.
    fn paint(&self, job: &Mirror) {
        self.shown.set(Some(job.id));
        self.heading.set_title(&title(job));
        self.heading
            .set_subtitle(subtitle(job).as_deref().unwrap_or("Finished"));
        let fraction = match job.total {
            Some(total) if total > 0 => (job.done as f64 / total as f64).clamp(0.0, 1.0),
            _ => 0.0,
        };
        self.bar.set_fraction(fraction);
        let tally = tally(job);
        self.bar.set_text(tally.as_deref());
        self.bar.set_show_text(tally.is_some());
        let history = job.history.borrow();
        let unit = rate_unit(job);
        let frame = Frame {
            points: history.points(unit),
            ceiling: history.ceiling(unit),
        };
        let eta = match (
            job.total,
            history.eta(job.total.unwrap_or(0).saturating_sub(job.done)),
        ) {
            (Some(total), Some(left)) if total > 0 && !job.preparing => human_left(left),
            _ => String::new(),
        };
        let rate = if job.ended.is_some() {
            None
        } else if job.preparing {
            Some("Preparing…".to_string())
        } else {
            history
                .rate()
                .map(|rate| format!("Speed: {}/s", human_size(rate.max(0.0) as u64)))
        };
        drop(history);
        self.speed.set_text(&rate.unwrap_or_else(|| {
            // A job that is writing but has not been measured long enough to have a
            // rate says so, rather than showing a number it has not earned.
            if job.ended.is_none() && !frame.points.is_empty() {
                "Measuring…".to_string()
            } else {
                String::new()
            }
        }));
        // The curve is rebuilt rather than updated: one node tree per repaint, four
        // to the second, which is cheaper than the bookkeeping it would take to keep
        // one alive and is why the graph can never disagree with the words beside it.
        match chart::plot(&frame) {
            Some(paintable) => {
                self.graph.set_paintable(Some(&paintable));
                self.graph.set_visible(true);
            }
            None => self.graph.set_visible(false),
        }
        self.current.set_text(&job.detail);
        self.items.set_text(&match job.items {
            Some((done, whole)) => {
                ops::count(usize::try_from(whole.saturating_sub(done)).unwrap_or(usize::MAX))
            }
            None => String::new(),
        });
        self.eta.set_text(&eta);
        let held = job.brake.holding();
        if self.pause.is_active() != held {
            self.syncing.set(true);
            self.pause.set_active(held);
            self.syncing.set(false);
        }
        // The switch says what pressing it would do, which over a held job is the
        // opposite of what it says over a running one.
        self.pause.set_label(if held { "Resume" } else { "Pause" });
        let over = job.ended.as_ref();
        self.pause.set_visible(over.is_none());
        self.cancel.set_visible(over.is_none());
        self.over.set_visible(over.is_some());
        if let Some(ended) = over {
            let message = if ended.elsewhere {
                format!("{} · Undo is in the folder window.", ended.message)
            } else {
                ended.message.clone()
            };
            self.over_label.set_text(&message);
        }
    }

    /// The window is closed. A finished transfer leaves with it — its record was
    /// already handed to a folder window when the job ended — and a running one stays
    /// in the table, still reporting, with the strip as its only witness until the user
    /// opens this window again.
    fn retire(&self) {
        let id = self.shown.get();
        with(|hub| {
            let running = hub
                .find(id.unwrap_or_default())
                .is_some_and(|job| job.ended.is_none());
            if running {
                return;
            }
            hub.runs
                .retain(|job| Some(job.id) != id && job.ended.is_none());
            hub.dialog = None;
            hub.shown.set(None);
            if let Some(source) = hub.ticking.borrow_mut().take() {
                source.remove();
            }
        });
    }
}

/// A row of the details grid: the word for what is being counted, and its value.
fn attach_row(grid: &gtk::Grid, word: &str, value: &impl IsA<gtk::Widget>, at: u32) {
    let label = gtk::Label::new(Some(word));
    label.set_halign(gtk::Align::Start);
    label.add_css_class("dim-label");
    let row = i32::try_from(at).unwrap_or(0);
    grid.attach(&label, 0, row, 1, 1);
    grid.attach(value, 1, row, 1, 1);
}

/// A label in the details grid: secondary text, left aligned, cut in the middle
/// rather than at the end, because a path whose beginning is missing still says what
/// folder it is in.
fn detail_label(text: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.add_css_class("dim-label");
    label.set_halign(gtk::Align::Start);
    label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    label.set_hexpand(true);
    label
}

/// The dialog's title: `Copying 3 items from Downloads to Documents`.
fn title(job: &Mirror) -> String {
    if job.from.is_empty() || job.to.is_empty() {
        return format!("{} {}", job.kind.gerund(), job.detail);
    }
    format!(
        "{} {} from {} to {}",
        job.kind.gerund(),
        job.detail,
        job.from,
        job.to
    )
}

/// The dialog's subtitle, the one line that answers "how far along": a percentage
/// when there is a total to have one, and an honest substitute when there is not.
fn subtitle(job: &Mirror) -> Option<String> {
    if job.ended.is_some() {
        return None;
    }
    if job.preparing {
        return Some("Preparing…".to_string());
    }
    let percent = job.total.filter(|total| *total > 0).map(|total| {
        ((job.done as f64 / total as f64) * 100.0)
            .clamp(0.0, 100.0)
            .round() as u32
    });
    // A job that counts rows says so in rows: quoting bytes for a job whose whole
    // measure is files would be the one number on screen that is not true.
    let written = match job.unit {
        Unit::Bytes => human_size(job.done),
        Unit::Rows => ops::count(usize::try_from(job.done).unwrap_or(usize::MAX)),
    };
    Some(match (percent, job.brake.holding()) {
        (Some(percent), true) => format!("Paused · {percent}% complete"),
        (Some(percent), false) => format!("{percent}% complete"),
        (None, true) => format!("Paused · {written} written"),
        (None, false) => format!("{written} so far"),
    })
}

/// The bar's own text, in the units the job measures itself in.
fn tally(job: &Mirror) -> Option<String> {
    let total = job.total?;
    Some(match job.unit {
        Unit::Bytes => format!("{} of {}", human_size(job.done), human_size(total)),
        Unit::Rows => format!("{} of {}", job.done, total),
    })
}

/// What one unit of the graph stands for: megabytes for a byte job, rows for a row
/// job, so that the curve and the words beside it are read on the same scale.
fn rate_unit(job: &Mirror) -> f64 {
    match job.unit {
        Unit::Bytes => 1_000_000.0,
        Unit::Rows => 1.0,
    }
}

/// How long a job has left, in the words a person uses for it. A number of seconds
/// invites arithmetic; "about 4 minutes" does not.
fn human_left(left: Duration) -> String {
    let seconds = left.as_secs();
    if seconds < 5 {
        "any moment".to_string()
    } else if seconds < 60 {
        format!("about {seconds} seconds")
    } else if seconds < 3_600 {
        let minutes = seconds / 60;
        format!(
            "about {minutes} minute{}",
            if minutes == 1 { "" } else { "s" }
        )
    } else if seconds < 86_400 {
        let hours = seconds / 3_600;
        format!("about {hours} hour{}", if hours == 1 { "" } else { "s" })
    } else {
        let days = seconds / 86_400;
        format!("about {days} day{}", if days == 1 { "" } else { "s" })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(total: Option<u64>, unit: Unit, age: Duration) -> Mirror {
        Mirror {
            id: 1,
            kind: Kind::Copy,
            detail: "3 items".to_string(),
            from: "Downloads".to_string(),
            to: "Documents".to_string(),
            done: 0,
            total,
            unit,
            items: None,
            preparing: false,
            brake: Brake::new(),
            started: Instant::now().checked_sub(age).unwrap(),
            history: Rc::default(),
            ended: None,
            // No window: what the helpers below ask about is the job's own words and
            // numbers, not who is watching.
            keep: Weak::new(),
        }
    }

    #[test]
    fn a_big_copy_opens_a_window_and_a_small_one_does_not() {
        assert!(should_open(&job(Some(BIG), Unit::Bytes, Duration::ZERO)));
        assert!(!should_open(&job(
            Some(BIG / 100),
            Unit::Bytes,
            Duration::ZERO
        )));
    }

    #[test]
    fn a_folder_of_many_rows_opens_one_too() {
        assert!(should_open(&job(Some(MANY), Unit::Rows, Duration::ZERO)));
        assert!(!should_open(&job(
            Some(MANY / 10),
            Unit::Rows,
            Duration::ZERO
        )));
    }

    #[test]
    fn anything_that_takes_long_enough_is_worth_explaining() {
        assert!(should_open(&job(Some(10), Unit::Rows, SLOW)));
        assert!(
            !should_open(&job(Some(10), Unit::Rows, Duration::from_millis(200))),
            "a copy that finishes inside a blink should not have opened a window"
        );
    }

    #[test]
    fn a_percentage_is_only_offered_when_there_is_a_total() {
        let mut running = job(Some(1_000), Unit::Bytes, Duration::ZERO);
        running.done = 250;
        assert_eq!(subtitle(&running).as_deref(), Some("25% complete"));
        let unknown = job(None, Unit::Rows, Duration::ZERO);
        assert_eq!(
            subtitle(&unknown).as_deref(),
            Some("0 items so far"),
            "a job that counts files says so in files"
        );
    }

    #[test]
    fn a_held_job_says_so_before_anything_else() {
        let mut running = job(Some(1_000), Unit::Bytes, Duration::ZERO);
        running.done = 500;
        running.brake.pause();
        assert_eq!(subtitle(&running).as_deref(), Some("Paused · 50% complete"));
        assert_eq!(tally(&running).as_deref(), Some("500 B of 1.0 kB"));
    }

    #[test]
    fn a_job_that_is_still_counting_promise_offers_no_percentage() {
        let mut preparing = job(Some(1_000), Unit::Bytes, Duration::ZERO);
        preparing.preparing = true;
        assert_eq!(subtitle(&preparing).as_deref(), Some("Preparing…"));
    }

    #[test]
    fn the_title_names_both_folders() {
        assert_eq!(
            title(&job(Some(3), Unit::Rows, Duration::ZERO)),
            "Copying 3 items from Downloads to Documents"
        );
    }

    #[test]
    fn time_left_is_said_in_the_units_a_person_would_use() {
        assert_eq!(human_left(Duration::from_secs(2)), "any moment");
        assert_eq!(human_left(Duration::from_secs(45)), "about 45 seconds");
        assert_eq!(human_left(Duration::from_secs(61)), "about 1 minute");
        assert_eq!(human_left(Duration::from_secs(240)), "about 4 minutes");
        assert_eq!(human_left(Duration::from_secs(7_200)), "about 2 hours");
        assert_eq!(human_left(Duration::from_secs(90_000)), "about 1 day");
    }
}
