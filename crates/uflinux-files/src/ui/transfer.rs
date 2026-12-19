//! Process-wide transfer progress and on-demand details.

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
use super::jobs::{Brake, Jobs, Kind, Unit};
use super::ops;
use super::undo::Record;

/// What an operation tells the process about a transfer it has started: the words
/// for the dialog's heading and the token that says whether the window it came from
/// is still there. Built where the folders are known; handed to [`began`] once the
/// job has an id and a brake to go with them.
#[derive(Debug)]
pub(crate) struct Watch {
    pub(crate) source: Option<String>,
    pub(crate) destination: Option<String>,
    pub(crate) kind: Kind,
    /// Stable summary, independent of the current file name.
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
            source: None,
            destination: None,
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
            source: None,
            destination: Some(folder.to_string()),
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
    /// shared state for the popover, dialog and worker.
    pub(crate) brake: Brake,
    pub(crate) total: Option<u64>,
    pub(crate) unit: Unit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ResultState {
    Completed,
    Partial,
    Cancelled,
    Failed,
}

struct Ended {
    message: String,
    status: ResultState,
}

struct Mirror {
    id: u64,
    source: Option<String>,
    destination: Option<String>,
    kind: Kind,
    detail: String,
    current: String,
    from: String,
    to: String,
    done: u64,
    total: Option<u64>,
    unit: Unit,
    items: Option<(u64, u64)>,
    preparing: bool,
    brake: Brake,
    started: Instant,
    history: History,
    ended: Option<Ended>,
    keep: Weak<()>,
    hold: Option<gio::ApplicationHoldGuard>,
    dialog: Option<Rc<Dialog>>,
    paused: bool,
    last_sample: Duration,
}

impl Mirror {
    fn sample(&mut self) {
        if self.ended.is_some() || self.preparing || self.brake.pulled() {
            return;
        }
        let paused = self.brake.holding();
        if self.paused != paused {
            self.paused = paused;
            if !paused {
                self.reset_rate();
            }
        }
        let at = self.started.elapsed();
        if !paused && at.saturating_sub(self.last_sample) >= Duration::from_millis(90) {
            self.last_sample = at;
            self.history.add(at, self.done);
        }
    }

    fn reset_rate(&mut self) {
        self.history = History::default();
        self.started = Instant::now();
        self.last_sample = Duration::ZERO;
        self.history.add(Duration::ZERO, self.done);
    }

    fn rate(&self) -> Option<String> {
        if self.preparing || self.ended.is_some() || self.brake.holding() || self.brake.pulled() {
            return None;
        }
        let rate = self.history.rate()?;
        Some(match self.unit {
            Unit::Rows => format!("{} items/s", ufm_core::regional::number(rate as f64, 1)),
            Unit::Bytes => format!("{}/s", human_size(rate as u64)),
        })
    }

    fn eta(&self) -> Option<String> {
        if self.rate().is_none() || self.history.rate()? < 0.1 {
            return None;
        }
        let remaining = self.total?.checked_sub(self.done)?;
        if remaining == 0 {
            return None;
        }
        self.history.eta(remaining).map(human_left)
    }

    fn fraction(&self) -> Option<f64> {
        if self
            .ended
            .as_ref()
            .is_some_and(|e| e.status == ResultState::Completed)
        {
            return Some(1.0);
        }
        if self.preparing {
            return None;
        }
        Some((self.done as f64 / self.total.filter(|&n| n > 0)? as f64).min(0.999))
    }
}

#[derive(Default)]
struct Hub {
    runs: Vec<Mirror>,
    ticking: Option<glib::SourceId>,
    witnesses: Vec<Witness>,
    indicators: Vec<std::rc::Weak<Indicator>>,
}

pub(crate) enum Ask {
    Undo(Record),
    Refresh,
}
struct Witness {
    keep: Weak<()>,
    ask: Rc<dyn Fn(Ask)>,
}

thread_local! {
    static HUB: RefCell<Hub> = RefCell::default();
    static QUEUE: RefCell<Option<Queue>> = const { RefCell::new(None) };
}

const BIG: u64 = 256 << 20;
const REPAINT: Duration = Duration::from_millis(250);

pub(crate) fn install() {
    QUEUE.with_borrow_mut(|q| {
        if q.is_none() {
            *q = Queue::new(apply).ok();
        }
    });
}

pub(crate) fn began(began: Began) -> Option<Handle> {
    let handle = QUEUE.with_borrow(|q| q.as_ref().map(Queue::handle))?;
    // Acquire the application hold synchronously, before the worker starts.
    let Began {
        id,
        watch,
        brake,
        total,
        unit,
    } = began;
    HUB.with_borrow_mut(|hub| {
        hub.runs.push(Mirror {
            id,
            source: watch.source,
            destination: watch.destination,
            kind: watch.kind,
            current: watch.detail.clone(),
            detail: watch.detail,
            from: watch.from,
            to: watch.to,
            done: 0,
            total,
            unit,
            items: None,
            preparing: matches!(watch.kind, Kind::Copy | Kind::Move) && unit == Unit::Rows,
            brake,
            started: Instant::now(),
            history: History::default(),
            ended: None,
            keep: watch.keep,
            hold: gio::Application::default().map(|app| app.hold()),
            dialog: None,
            paused: false,
            last_sample: Duration::ZERO,
        });
        if hub.ticking.is_none() {
            hub.ticking = Some(glib::timeout_add_local(REPAINT, || {
                HUB.with_borrow_mut(|hub| {
                    for j in &mut hub.runs {
                        if j.ended.is_none() {
                            j.sample();
                            if let Some(dialog) = &j.dialog
                                && dialog.window.is_mapped()
                            {
                                dialog.paint(j);
                            }
                        }
                    }
                    hub.paint_indicators();
                });
                glib::ControlFlow::Continue
            }));
        }
    });
    Some(handle)
}

impl Hub {
    fn paint_indicators(&mut self) {
        let active: Vec<_> = self.runs.iter().filter(|j| j.ended.is_none()).collect();
        self.indicators.retain(|weak| {
            let Some(indicator) = weak.upgrade() else {
                return false;
            };
            indicator.paint(&active);
            true
        });
        if active.is_empty()
            && let Some(source) = self.ticking.take()
        {
            source.remove()
        }
    }

    fn recipient(&self, keep: &Weak<()>, fallback: bool) -> Option<Rc<dyn Fn(Ask)>> {
        let mut live = self.witnesses.iter().filter(|w| w.keep.strong_count() > 0);
        live.clone()
            .find(|w| Weak::ptr_eq(&w.keep, keep))
            .or_else(|| if fallback { live.next() } else { None })
            .map(|w| w.ask.clone())
    }
}

pub(crate) fn open(id: u64) {
    let window = HUB.with_borrow_mut(|hub| {
        let job = hub.runs.iter_mut().find(|j| j.id == id)?;
        if job.dialog.is_none() {
            job.dialog = Some(Rc::new(Dialog::new(job)));
        }
        let dialog = job.dialog.as_ref()?;
        dialog.paint(job);
        Some(dialog.window.clone())
    });
    if let Some(window) = window {
        window.present();
    }
}

pub(crate) fn witness(keep: Weak<()>, ask: impl Fn(Ask) + 'static) {
    HUB.with_borrow_mut(|hub| {
        hub.witnesses
            .retain(|w| w.keep.strong_count() > 0 && !Weak::ptr_eq(&w.keep, &keep));
        hub.witnesses.push(Witness {
            keep,
            ask: Rc::new(ask),
        });
    });
}

fn control(id: u64, cancel: bool) {
    let ask = HUB.with_borrow_mut(|hub| {
        let job = hub
            .runs
            .iter_mut()
            .find(|j| j.id == id && j.ended.is_none())?;
        if cancel {
            job.brake.pull()
        } else if job.brake.holding() {
            job.brake.resume()
        } else {
            job.brake.pause()
        }
        job.sample();
        let keep = job.keep.clone();
        if let Some(d) = &job.dialog {
            d.controls(job);
        }
        hub.paint_indicators();
        hub.recipient(&keep, false)
    });
    if let Some(ask) = ask {
        ask(Ask::Refresh)
    }
}

fn apply(event: Event) {
    match event {
        Event::Progress { report } => HUB.with_borrow_mut(|hub| {
            let Some(job) = hub
                .runs
                .iter_mut()
                .find(|j| j.id == report.id.raw() && j.ended.is_none())
            else {
                return;
            };
            let reset = job.preparing != report.preparing || job.unit != report.unit;
            job.done = report.done;
            job.total = report.total;
            job.unit = report.unit;
            job.current = report.detail;
            job.items = report.items.or(job.items);
            job.preparing = report.preparing;
            if reset {
                job.reset_rate();
            } else {
                job.sample();
            }
        }),
        Event::Ended {
            id,
            status,
            message,
            undo,
        } => {
            let recipient = HUB.with_borrow_mut(|hub| {
                let job = hub
                    .runs
                    .iter_mut()
                    .find(|j| j.id == id && j.ended.is_none())?;
                if status != ResultState::Cancelled
                    && let Some(app) =
                        gio::Application::default().and_downcast::<gtk::Application>()
                    && should_notify(
                        job,
                        app.windows()
                            .iter()
                            .any(gtk::prelude::GtkWindowExt::is_active),
                    )
                {
                    let notice = gio::Notification::new(&crate::tr("Files"));
                    notice.set_body(Some(&message));
                    if let Some(dest) = &job.destination {
                        notice.set_default_action_and_target_value(
                            "app.open-location",
                            Some(&dest.to_variant()),
                        );
                    }
                    app.send_notification(Some(&format!("transfer-{id}")), &notice);
                }
                let keep = job.keep.clone();
                job.preparing = false;
                job.ended = Some(Ended { message, status });
                job.hold.take();
                if let Some(dialog) = &job.dialog {
                    dialog.paint(job);
                }
                hub.runs
                    .retain(|job| job.ended.is_none() || job.dialog.is_some());
                hub.paint_indicators();
                hub.recipient(&keep, true)
            });
            if let Some(record) = undo {
                if let Some(ask) = recipient {
                    ask(Ask::Undo(record))
                } else {
                    record.sweep();
                }
            }
        }
        _ => {}
    }
}

fn should_notify(job: &Mirror, foreground: bool) -> bool {
    !foreground
        && job.ended.is_none()
        && !job.brake.pulled()
        && matches!(job.kind, Kind::Copy | Kind::Move)
        && job.unit == Unit::Bytes
        && job.total.is_some_and(|size| size >= BIG)
}

fn aggregate(jobs: &[&Mirror]) -> Option<f64> {
    let (mut done, mut total) = (0u128, 0u128);
    for j in jobs {
        if j.unit != Unit::Bytes || j.preparing {
            return None;
        }
        let n = j.total.filter(|&n| n > 0)?;
        total += u128::from(n);
        done += u128::from(j.done.min(n));
    }
    (total > 0).then(|| (done as f64 / total as f64).min(0.999))
}

mod indicator;
pub(crate) use indicator::Indicator;
struct Dialog {
    window: adw::Window,
    progress: gtk::Label,
    bar: gtk::ProgressBar,
    speed: gtk::Label,
    scale: gtk::Label,
    graph: gtk::Picture,
    pause: gtk::Button,
    cancel: gtk::Button,
    current: gtk::Label,
    items: gtk::Label,
    eta: gtk::Label,
    details: gtk::Revealer,
    result: gtk::Label,
}

impl Dialog {
    fn new(job: &Mirror) -> Self {
        let id = job.id;
        let heading = adw::WindowTitle::new(&title(job), "");
        let header = adw::HeaderBar::new();
        header.set_title_widget(Some(&heading));
        let progress = gtk::Label::builder()
            .halign(gtk::Align::Start)
            .hexpand(true)
            .build();
        progress.add_css_class("title-2");
        let bar = gtk::ProgressBar::new();
        bar.add_css_class("ufm-transfer-bar");
        let pause = gtk::Button::new();
        pause.connect_clicked(move |_| control(id, false));
        let cancel = gtk::Button::from_icon_name("process-stop-symbolic");
        cancel.set_tooltip_text(Some(&crate::tr("Cancel transfer")));
        cancel.connect_clicked(move |_| control(id, true));
        let top = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        for b in [&pause, &cancel] {
            b.add_css_class("flat");
            b.add_css_class("circular");
        }
        top.append(&progress);
        top.append(&pause);
        top.append(&cancel);

        let speed = gtk::Label::builder().hexpand(true).xalign(0.).build();
        speed.add_css_class("heading");
        speed.add_css_class("ufm-transfer-speed");
        let scale = gtk::Label::new(None);
        scale.add_css_class("caption");
        scale.add_css_class("dim-label");
        let stats = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        stats.append(&speed);
        stats.append(&scale);
        let graph = gtk::Picture::new();
        graph.set_alternative_text(Some(&crate::tr(
            "Transfer speed over time, newest on the right",
        )));
        graph.set_content_fit(gtk::ContentFit::Fill);
        graph.set_size_request(240, chart::HEIGHT);
        graph.add_css_class("ufm-transfer-graph");
        graph.set_visible(false);
        let rows = gtk::Grid::builder()
            .row_spacing(6)
            .column_spacing(16)
            .build();
        let current = detail_label("");
        let items = detail_label("");
        let eta = detail_label("");
        attach_row(&rows, &crate::tr("Name"), &current, 0);
        attach_row(&rows, &crate::tr("Items left"), &items, 1);
        attach_row(&rows, &crate::tr("Time left"), &eta, 2);
        for (i, key, folder, target) in [
            (3, &crate::tr("From"), &job.from, &job.source),
            (4, &crate::tr("To"), &job.to, &job.destination),
        ] {
            if let Some(target) = target {
                let button = gtk::Button::builder()
                    .child(&detail_label(folder))
                    .halign(gtk::Align::Start)
                    .tooltip_text(target)
                    .build();
                button.add_css_class("flat");
                button.set_action_target_value(Some(&target.to_variant()));
                button.set_action_name(Some("app.open-location"));
                attach_row(&rows, key, &button, i);
            }
        }
        let extra = gtk::Box::new(gtk::Orientation::Vertical, 8);
        extra.append(&stats);
        extra.append(&graph);
        extra.append(&rows);
        let details = gtk::Revealer::builder()
            .child(&extra)
            .reveal_child(true)
            .build();
        let more = gtk::ToggleButton::builder()
            .label(crate::tr("Fewer Details"))
            .active(true)
            .halign(gtk::Align::Start)
            .build();
        more.add_css_class("flat");
        more.connect_toggled({
            let details = details.clone();
            move |b| {
                details.set_reveal_child(b.is_active());
                b.set_label(&if b.is_active() {
                    crate::tr("Fewer Details")
                } else {
                    crate::tr("More Details")
                });
            }
        });
        let result = gtk::Label::builder()
            .wrap(true)
            .max_width_chars(50)
            .xalign(0.)
            .selectable(true)
            .build();
        let body = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .margin_start(20)
            .margin_end(20)
            .margin_top(12)
            .margin_bottom(12)
            .build();
        body.append(&top);
        body.append(&bar);
        body.append(&details);
        body.append(&result);
        body.append(&more);
        let view = adw::ToolbarView::new();
        view.add_top_bar(&header);
        let scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .child(&body)
            .build();
        view.set_content(Some(&scroll));
        let window = adw::Window::builder()
            .title(title(job))
            .default_width(480)
            .content(&view)
            .build();
        if let Some(app) = gio::Application::default().and_downcast::<gtk::Application>() {
            window.set_application(Some(&app));
        }
        window.add_css_class("ufm-transfer");
        window.connect_close_request(move |_| {
            HUB.with_borrow_mut(|hub| {
                if let Some(job) = hub.runs.iter_mut().find(|j| j.id == id) {
                    job.dialog = None;
                }
                hub.runs.retain(|j| j.id != id || j.ended.is_none());
            });
            glib::Propagation::Proceed
        });
        Self {
            window,
            progress,
            bar,
            speed,
            scale,
            graph,
            pause,
            cancel,
            current,
            items,
            eta,
            details,
            result,
        }
    }

    fn controls(&self, job: &Mirror) {
        let held = job.brake.holding();
        self.pause.set_icon_name(if held {
            "media-playback-start-symbolic"
        } else {
            "media-playback-pause-symbolic"
        });
        self.pause.set_tooltip_text(Some(&if held {
            crate::tr("Resume")
        } else {
            crate::tr("Pause")
        }));
        for b in [&self.pause, &self.cancel] {
            b.set_visible(job.ended.is_none());
            b.set_sensitive(!job.brake.pulled());
        }
        self.progress.set_text(&subtitle(job).unwrap_or_default());
    }

    fn paint(&self, job: &Mirror) {
        self.controls(job);
        if let Some(f) = job.fraction() {
            self.bar.set_fraction(f)
        } else if job.ended.is_none() && !job.brake.holding() {
            self.bar.pulse()
        }
        let count = tally(job);
        self.bar.set_text(count.as_deref());
        self.bar.set_show_text(count.is_some());
        self.result.set_visible(job.ended.is_some());
        if let Some(ended) = &job.ended {
            self.result.set_text(&ended.message);
        }
        self.current.set_text(&job.current);
        self.current.set_tooltip_text(Some(&job.current));
        self.items.set_text(
            &job.items
                .map(|(done, total)| ops::count(total.saturating_sub(done) as usize))
                .unwrap_or_else(|| "—".into()),
        );
        self.eta.set_text(&job.eta().unwrap_or_else(|| "—".into()));
        self.speed.set_text(&job.rate().unwrap_or_else(|| {
            if job.ended.is_some() || job.brake.holding() {
                crate::tr("Transfer speed")
            } else {
                crate::tr("Measuring speed…")
            }
        }));
        self.speed.set_visible(
            (job.ended.is_none() && !job.brake.holding()) || self.graph.paintable().is_some(),
        );
        if !self.details.reveals_child() || job.brake.holding() && self.graph.paintable().is_some()
        {
            return;
        }
        let unit = rate_unit(job);
        let frame = Frame {
            points: job.history.points(unit),
            ceiling: job.history.ceiling(unit),
        };
        if let Some(image) = chart::plot(&frame) {
            self.graph.set_paintable(Some(&image));
            self.graph.set_visible(true);
            self.speed.set_visible(true);
            self.scale.set_text(&format!(
                "{} {}/s",
                ufm_core::regional::number(frame.ceiling as f64, 1),
                if job.unit == Unit::Bytes {
                    "MB"
                } else {
                    "items"
                }
            ));
        }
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
    crate::tr("{verb} {detail} from {from} to {to}")
        .replace("{verb}", &job.kind.gerund())
        .replace("{detail}", &job.detail)
        .replace("{from}", &job.from)
        .replace("{to}", &job.to)
}

/// The dialog's subtitle, the one line that answers "how far along": a percentage
/// when there is a total to have one, and an honest substitute when there is not.
fn subtitle(job: &Mirror) -> Option<String> {
    if let Some(end) = &job.ended {
        return Some(match end.status {
            ResultState::Completed => crate::tr("100% complete"),
            ResultState::Cancelled => crate::tr("Cancelled"),
            ResultState::Partial => crate::tr("Partially completed"),
            ResultState::Failed => crate::tr("Transfer failed"),
        });
    }
    if job.brake.pulled() {
        return Some(crate::tr("Cancelling…"));
    }
    if job.preparing && job.brake.holding() {
        return Some(crate::tr("Paused"));
    }
    if job.preparing {
        return Some(crate::tr("Preparing…"));
    }
    let percent = job.total.filter(|total| *total > 0).map(|total| {
        ((job.done as f64 / total as f64) * 100.0)
            .clamp(0.0, 99.0)
            .floor() as u32
    });
    // A job that counts rows says so in rows: quoting bytes for a job whose whole
    // measure is files would be the one number on screen that is not true.
    let written = match job.unit {
        Unit::Bytes => human_size(job.done),
        Unit::Rows => ops::count(usize::try_from(job.done).unwrap_or(usize::MAX)),
    };
    Some(match (percent, job.brake.holding()) {
        (Some(percent), true) => {
            crate::tr("Paused · {percent}% complete").replace("{percent}", &percent.to_string())
        }
        (Some(percent), false) => {
            crate::tr("{percent}% complete").replace("{percent}", &percent.to_string())
        }
        (None, true) => {
            crate::tr("Paused · {written} written").replace("{written}", &written.to_string())
        }
        (None, false) => crate::tr("{written} so far").replace("{written}", &written.to_string()),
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
        crate::tr("about {count} seconds").replace("{count}", &seconds.to_string())
    } else if seconds < 3_600 {
        let minutes = seconds / 60;
        crate::trn(
            "about {count} minute",
            "about {count} minutes",
            minutes as usize,
        )
    } else if seconds < 86_400 {
        let hours = seconds / 3_600;
        crate::trn("about {count} hour", "about {count} hours", hours as usize)
    } else {
        let days = seconds / 86_400;
        crate::trn("about {count} day", "about {count} days", days as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(total: Option<u64>, unit: Unit, age: Duration) -> Mirror {
        Mirror {
            source: None,
            destination: None,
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
            history: History::default(),
            current: String::new(),
            dialog: None,
            hold: None,
            paused: false,
            last_sample: Duration::ZERO,
            ended: None,
            // No window: what the helpers below ask about is the job's own words and
            // numbers, not who is watching.
            keep: Weak::new(),
        }
    }

    #[test]
    fn concurrent_dialogs_route_controls_and_retire_independently() {
        crate::ui::tk::ui(|| {
            install();
            let start = |jobs: &Jobs| {
                let (id, brake) = jobs.begin(Kind::Copy, "large.bin", Some(BIG), Unit::Bytes);
                began(Began {
                    id: id.raw(),
                    brake: brake.clone(),
                    watch: Watch::bare(Kind::Copy, "large.bin", jobs),
                    total: Some(BIG),
                    unit: Unit::Bytes,
                })
                .unwrap();
                (id.raw(), brake)
            };
            let (a, first) = start(&Jobs::new());
            let (b, second) = start(&Jobs::new());
            assert_ne!(a, b);
            HUB.with_borrow(|h| assert!(h.runs.iter().all(|j| j.dialog.is_none())));
            open(a);
            open(b);
            let dialog = |id| {
                HUB.with_borrow(|h| {
                    h.runs
                        .iter()
                        .find(|j| j.id == id)
                        .unwrap()
                        .dialog
                        .clone()
                        .unwrap()
                })
            };
            let d = dialog(a);
            d.pause.emit_clicked();
            assert!(first.holding() && !second.holding());
            d.window.close();
            open(a);
            assert_ne!(dialog(a).window, d.window);
            dialog(a).cancel.emit_clicked();
            assert!(first.pulled() && !second.pulled());
            for (id, status) in [(a, ResultState::Cancelled), (b, ResultState::Completed)] {
                apply(Event::Ended {
                    id,
                    status,
                    message: "done".into(),
                    undo: None,
                });
                let d = dialog(id);
                assert!(!d.cancel.get_visible());
                d.window.close();
            }
            HUB.with_borrow(|h| assert!(h.ticking.is_none() && h.runs.is_empty()));
        });
    }

    #[test]
    fn only_large_background_transfers_notify_once() {
        let mut transfer = job(Some(BIG), Unit::Bytes, Duration::ZERO);
        assert!(should_notify(&transfer, false));
        assert!(!should_notify(&transfer, true));
        transfer.kind = Kind::Trash;
        assert!(!should_notify(&transfer, false));
        transfer.kind = Kind::Move;
        assert!(should_notify(&transfer, false));
        transfer.ended = Some(Ended {
            message: String::new(),
            status: ResultState::Completed,
        });
        assert!(!should_notify(&transfer, false));
        transfer.ended = None;
        transfer.brake.pull();
        assert!(!should_notify(&transfer, false));
        for (total, unit) in [
            (None, Unit::Bytes),
            (Some(BIG - 1), Unit::Bytes),
            (Some(BIG), Unit::Rows),
        ] {
            assert!(!should_notify(&job(total, unit, Duration::ZERO), false));
        }
    }

    #[test]
    fn pie_weights_by_bytes_and_waits_for_unknown_totals() {
        let mut a = job(Some(10), Unit::Bytes, Duration::ZERO);
        let mut b = job(Some(90), Unit::Bytes, Duration::ZERO);
        a.done = 10;
        assert_eq!(aggregate(&[&a, &b]), Some(0.1));
        assert_eq!(subtitle(&a).unwrap(), "99% complete");
        b.preparing = true;
        assert_eq!(aggregate(&[&a, &b]), None);
    }

    #[test]
    fn actual_dialog_and_header_can_render_progress() {
        crate::ui::tk::ui(|| {
            let mut j = job(Some(BIG), Unit::Bytes, Duration::ZERO);
            let d = Dialog::new(&j);
            let indicator = Indicator::new();
            for i in 0..15 {
                j.done = i * 10000;
                j.history.add(Duration::from_millis(i * 250), j.done);
            }
            indicator.paint(&[&j]);
            d.paint(&j);
            assert!(d.graph.paintable().is_some());
            assert!(d.speed.text().contains("/s"));
            j.brake.pause();
            d.paint(&j);
            assert!(d.progress.text().starts_with("Paused"));
            j.brake.pull();
            d.paint(&j);
            assert_eq!(d.progress.text(), "Cancelling…");
            d.window.destroy();
            indicator.paint(&[]);
        });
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
