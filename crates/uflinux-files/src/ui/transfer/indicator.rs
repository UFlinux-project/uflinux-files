//! One header control per browser window. Popover rows are created lazily.
use super::*;
use std::collections::HashMap;
use std::f64::consts::{FRAC_PI_2, TAU};

pub(crate) struct Indicator {
    button: gtk::MenuButton,
    header: glib::WeakRef<adw::HeaderBar>,
    pie: gtk::DrawingArea,
    value: Rc<Cell<f64>>,
    stack: gtk::Stack,
    list: gtk::Box,
    rows: RefCell<HashMap<u64, Row>>,
    group: gtk::Box,
    pause_all: gtk::Button,
}

impl Indicator {
    pub(crate) fn new() -> Rc<Self> {
        let pie = gtk::DrawingArea::builder()
            .content_width(18)
            .content_height(18)
            .build();
        pie.add_css_class("accent");
        let value = Rc::new(Cell::new(0.0));
        pie.set_draw_func({
            let value = value.clone();
            move |area, cr, w, h| {
                let color = area.color();
                cr.set_source_rgba(
                    color.red().into(),
                    color.green().into(),
                    color.blue().into(),
                    1.,
                );
                let (x, y) = (f64::from(w) / 2., f64::from(h) / 2.);
                let r = x.min(y) - 1.;
                cr.set_line_width(1.6);
                cr.arc(x, y, r, 0., TAU);
                let _ = cr.stroke();
                cr.move_to(x, y);
                cr.arc(
                    x,
                    y,
                    (r - 1.6).max(0.),
                    -FRAC_PI_2,
                    TAU * value.get() - FRAC_PI_2,
                );
                cr.close_path();
                let _ = cr.fill();
            }
        });
        let stack = gtk::Stack::new();
        stack.add_named(&pie, Some("pie"));
        stack.add_named(&adw::Spinner::new(), Some("busy"));
        stack.add_named(
            &gtk::Image::from_icon_name("media-playback-pause-symbolic"),
            Some("paused"),
        );
        let list = gtk::Box::new(gtk::Orientation::Vertical, 8);
        let scroll = gtk::ScrolledWindow::builder()
            .child(&list)
            .min_content_width(300)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .max_content_height(420)
            .build();
        let body = gtk::Box::new(gtk::Orientation::Vertical, 8);
        body.set_width_request(356);
        let heading = gtk::Label::new(Some(&crate::tr("File Operations")));
        heading.add_css_class("heading");
        body.append(&heading);
        body.append(&scroll);
        let group = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        group.set_homogeneous(true);
        let pause_all = gtk::Button::with_label(&crate::tr("Pause All"));
        let cancel_all = gtk::Button::with_label(&crate::tr("Cancel All"));
        cancel_all.add_css_class("destructive-action");
        pause_all.connect_clicked(|_| control_all(false));
        cancel_all.connect_clicked(|_| control_all(true));
        group.append(&pause_all);
        group.append(&cancel_all);
        body.append(&group);
        let popover = gtk::Popover::builder().child(&body).build();
        let button = gtk::MenuButton::builder()
            .child(&stack)
            .popover(&popover)
            .visible(false)
            .build();
        let indicator = Rc::new(Self {
            button,
            header: glib::WeakRef::new(),
            pie,
            value,
            stack,
            list,
            rows: RefCell::default(),
            group,
            pause_all,
        });
        popover.connect_show(|_| HUB.with_borrow_mut(Hub::paint_indicators));
        HUB.with_borrow_mut(|hub| {
            hub.indicators.retain(|i| i.strong_count() > 0);
            hub.indicators.push(Rc::downgrade(&indicator));
            hub.paint_indicators();
        });
        indicator
    }

    pub(crate) fn attach(&self, header: &adw::HeaderBar) {
        if let Some(old) = self.header.upgrade() {
            if old == *header {
                return;
            }
            old.remove(&self.button);
        }
        header.pack_end(&self.button);
        self.header.set(Some(header));
    }

    pub(super) fn paint(&self, jobs: &[&Mirror]) {
        self.button.set_visible(!jobs.is_empty());
        if jobs.is_empty() {
            self.button.popdown();
            for (_, row) in self.rows.borrow_mut().drain() {
                self.list.remove(&row.root);
            }
            return;
        }
        let status = if jobs.iter().all(|j| j.brake.holding() && !j.brake.pulled()) {
            self.stack.set_visible_child_name("paused");
            crate::tr(crate::ui::window::mark("Paused")).to_string()
        } else if let Some(value) = aggregate(jobs) {
            self.stack.set_visible_child_name("pie");
            if (self.value.replace(value) - value).abs() > f64::EPSILON {
                self.pie.queue_draw()
            }
            crate::tr(crate::ui::window::mark("{percent}% complete"))
                .replace("{percent}", &((value * 100.) as u32).to_string())
        } else {
            self.stack.set_visible_child_name("busy");
            crate::tr(crate::ui::window::mark("In progress")).to_string()
        };
        let label = crate::tr("File operations ({count}) · {status}")
            .replace("{count}", &jobs.len().to_string())
            .replace("{status}", &status);
        self.button.set_tooltip_text(Some(&label));
        self.button
            .update_property(&[gtk::accessible::Property::Label(&label)]);
        if !self.button.popover().is_some_and(|p| p.get_visible()) {
            return;
        }
        self.group.set_visible(jobs.len() > 1);
        self.pause_all
            .set_label(&crate::tr(if jobs.iter().all(|j| j.brake.holding()) {
                super::super::window::mark("Resume All")
            } else {
                super::super::window::mark("Pause All")
            }));
        let mut rows = self.rows.borrow_mut();
        rows.retain(|id, row| {
            if jobs.iter().any(|j| j.id == *id) {
                true
            } else {
                self.list.remove(&row.root);
                false
            }
        });
        for j in jobs {
            let row = rows.entry(j.id).or_insert_with(|| {
                let row = Row::new(j.id, &self.button);
                self.list.append(&row.root);
                row
            });
            row.paint(j);
        }
    }
}

fn control_all(cancel: bool) {
    // Drop the hub borrow before signalling any window-local actions.
    let ids: Vec<_> = HUB.with_borrow(|hub| {
        let live = hub
            .runs
            .iter()
            .filter(|j| j.ended.is_none() && !j.brake.pulled());
        let resume = live.clone().all(|j| j.brake.holding());
        live.filter(|j| cancel || j.brake.holding() == resume)
            .map(|j| j.id)
            .collect()
    });
    for id in ids {
        control(id, cancel);
    }
}

struct Row {
    root: gtk::Box,
    name: gtk::Label,
    status: gtk::Label,
    speed: gtk::Label,
    bar: gtk::ProgressBar,
    pause: gtk::Button,
    cancel: gtk::Button,
}
impl Row {
    fn new(id: u64, menu: &gtk::MenuButton) -> Self {
        let root = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        let body = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let name = detail_label("");
        name.remove_css_class("dim-label");
        name.add_css_class("heading");
        let status = detail_label("");
        let speed = detail_label("");
        let bar = gtk::ProgressBar::new();
        status.add_css_class("caption");
        speed.add_css_class("caption");
        body.append(&name);
        body.append(&bar);
        body.append(&status);
        body.append(&speed);
        let details = gtk::Button::builder()
            .child(&body)
            .hexpand(true)
            .tooltip_text(crate::tr("Show transfer details"))
            .build();
        let weak = menu.downgrade();
        details.connect_clicked(move |_| {
            if let Some(menu) = weak.upgrade() {
                menu.popdown()
            }
            open(id);
        });
        let pause = gtk::Button::new();
        pause.connect_clicked(move |_| control(id, false));
        let cancel = gtk::Button::from_icon_name("process-stop-symbolic");
        cancel.set_tooltip_text(Some(&crate::tr("Cancel")));
        cancel.connect_clicked(move |_| control(id, true));
        for b in [&details, &pause, &cancel] {
            b.add_css_class("flat");
            b.set_valign(gtk::Align::Center);
            root.append(b);
        }
        Self {
            root,
            name,
            status,
            speed,
            bar,
            pause,
            cancel,
        }
    }
    fn paint(&self, j: &Mirror) {
        self.name
            .set_text(&format!("{} {}", j.kind.gerund(), j.current));
        self.name.set_tooltip_text(Some(&title(j)));
        self.status.set_text(
            &[subtitle(j), tally(j)]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · "),
        );
        let info = [j.rate(), j.eta().map(|eta| format!("{eta} left"))]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ");
        self.speed.set_visible(!info.is_empty());
        self.speed.set_text(&info);
        if let Some(f) = j.fraction() {
            self.bar.set_fraction(f)
        } else if !j.brake.holding() {
            self.bar.pulse()
        }
        let paused = j.brake.holding();
        self.pause.set_icon_name(if paused {
            "media-playback-start-symbolic"
        } else {
            "media-playback-pause-symbolic"
        });
        let tooltip = if paused {
            crate::tr("Resume")
        } else {
            crate::tr("Pause")
        };
        self.pause.set_tooltip_text(Some(tooltip.as_str()));
        self.pause.set_sensitive(!j.brake.pulled());
        self.cancel.set_sensitive(!j.brake.pulled());
    }
}
