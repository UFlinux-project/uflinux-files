//! Window-level services and tab presentation. A page keeps its slot even
//! while its browser is mounted in the shared horizontal paned widget.
use super::*;

type SavedTab = (Location, ViewMode, History);
type MovingTab = (gtk::Box, SavedTab, Option<Rc<admin::Session>>);
thread_local! {
    static MOVING:RefCell<Option<MovingTab>> = const{RefCell::new(None)};
}
pub(super) struct Deck {
    pub window: glib::WeakRef<gtk::ApplicationWindow>,
    pub tabs: adw::TabView,
    pub bar: adw::TabBar,
    pub drag: drops::Session,
    pub toolbar: adw::ToolbarView,
    pub overview: adw::TabOverview,
    pub headers: gtk::Stack,
    pub stage: gtk::Stack,
    pub sidebar: adw::OverlaySplitView,
    pub inspector: adw::OverlaySplitView,
    pub panel: Rc<Panel>,
    pub preview: Rc<Inspector>,
    pub templates: Rc<create::Templates>,
    pub popup: Rc<Popup>,
    pub jobs: Rc<Jobs>,
    transfers: Rc<transfer::Indicator>,
    pub queue: Queue,
    pub readers: Arc<Readers>,
    pub thumbs: Pipeline,
    pub devices: RefCell<Option<devices::Subscription>>,
    pub initial: Cell<Option<glib::SourceId>>,
    split: gtk::Paned,
    pair: RefCell<Option<(gtk::Box, gtk::Box)>>,
    recent: RefCell<Vec<gtk::Box>>,
    closed: RefCell<Vec<(Location, ViewMode, History)>>,
    context: glib::WeakRef<adw::TabPage>,
    width: Cell<i32>,
    changing: Cell<bool>,
}

pub(super) fn active(ctx: &Ctx) -> bool {
    ctx.deck.upgrade().is_some_and(|deck| {
        deck.tabs
            .selected_page()
            .is_some_and(|p| p.child() == ctx.slot)
    })
}
pub(super) fn title(ctx: &Ctx, location: &Location) {
    let label = if ctx.admin.borrow().is_some() {
        crate::tr("Administrator Mode")
    } else {
        location.display()
    };
    let home = crate::tr("Home");
    ctx.caption.set_label(if label == "~" {
        home.as_str()
    } else {
        label.as_str()
    });
    if let Some(deck) = ctx.deck.upgrade()
        && let Some(page) = deck.page(ctx)
    {
        let short = label.rsplit('/').find(|s| !s.is_empty()).unwrap_or(&label);
        page.set_title(if short == "~" { home.as_str() } else { short });
        page.set_tooltip(&glib::markup_escape_text(&label));
        page.set_keyword(&label);
    }
    if active(ctx)
        && let Some(w) = ctx.window.upgrade()
    {
        w.set_title(Some(&label));
    }
}
fn current(ctx: &Ctx) -> Location {
    ctx.shared
        .state
        .borrow()
        .current
        .clone()
        .unwrap_or_else(Location::computer)
}

impl Deck {
    pub fn new(window: &gtk::ApplicationWindow) -> Rc<Self> {
        let tabs = adw::TabView::new();
        let bar = adw::TabBar::new();
        bar.set_view(Some(&tabs));
        bar.set_autohide(true);
        let plus = gtk::Button::from_icon_name("tab-new-symbolic");
        plus.set_action_name(Some("win.new-tab"));
        plus.set_tooltip_text(Some(&crate::tr("New Tab (Ctrl+T)")));
        plus.add_css_class("flat");
        bar.set_end_action_widget(Some(&plus));
        let toolbar = adw::ToolbarView::new();
        toolbar.add_css_class("ufm-main-toolbar");
        toolbar.set_top_bar_style(adw::ToolbarStyle::Raised);
        let overview = adw::TabOverview::new();
        overview.set_view(Some(&tabs));
        overview.set_enable_new_tab(true);
        let stage = gtk::Stack::new();
        stage.set_hhomogeneous(false);
        stage.set_vhomogeneous(false);
        stage.set_vexpand(true);
        let split = gtk::Paned::new(gtk::Orientation::Horizontal);
        split.set_shrink_start_child(false);
        split.set_shrink_end_child(false);
        stage.add_child(&tabs);
        stage.add_child(&split);
        let weak = window.downgrade();
        let queue = Queue::new(move |event| {
            if let Some(ctx) = living().into_iter().find(|c| c.window == weak && active(c)) {
                apply(&ctx, event);
            }
        })
        .expect("window event queue");
        let prefs = Preferences::read();
        let thumbs = Pipeline::new();
        thumbs.set_handle(queue.handle());
        thumbs.set_enabled(prefs.thumbnails);
        let preview = Rc::new(Inspector::new());
        preview.widget().set_visible(false);
        let headers = gtk::Stack::new();
        headers.set_hhomogeneous(false);
        Rc::new(Self {
            window: window.downgrade(),
            tabs,
            bar,
            drag: Default::default(),
            toolbar,
            overview,
            stage,
            split,
            queue,
            thumbs,
            preview,
            templates: Rc::default(),
            headers,
            sidebar: adw::OverlaySplitView::new(),
            inspector: adw::OverlaySplitView::new(),
            panel: Rc::new(Panel::new()),
            popup: Popup::install(window),
            jobs: Rc::new(Jobs::new()),
            transfers: transfer::Indicator::new(),
            readers: Arc::new(Readers::with_archive(Box::new(
                ufm_archive::ArchiveReader::new(),
            ))),
            devices: Default::default(),
            initial: Default::default(),
            pair: Default::default(),
            recent: Default::default(),
            closed: Default::default(),
            context: glib::WeakRef::new(),
            width: Cell::new(1080),
            changing: Cell::new(false),
        })
    }
    fn all(&self) -> Vec<Ctx> {
        living()
            .into_iter()
            .filter(|c| c.window == self.window)
            .collect()
    }
    pub fn active(&self) -> Option<Ctx> {
        self.all().into_iter().find(active)
    }
    fn page(&self, ctx: &Ctx) -> Option<adw::TabPage> {
        (0..self.tabs.n_pages())
            .map(|i| self.tabs.nth_page(i))
            .find(|p| p.child() == ctx.slot)
    }
    pub fn other(&self, ctx: &Ctx) -> Option<Ctx> {
        let pair = self.pair.borrow();
        let (a, b) = pair.as_ref()?;
        let slot = if a == &ctx.slot {
            b
        } else if b == &ctx.slot {
            a
        } else {
            return None;
        };
        self.all().into_iter().find(|c| &c.slot == slot)
    }
    pub fn visible(&self, ctx: &Ctx) -> bool {
        active(ctx) || ctx.body.parent().as_ref() == Some(self.split.upcast_ref())
    }
    pub fn attach(self: &Rc<Self>, ctx: &Ctx) {
        let page = self
            .page(ctx)
            .unwrap_or_else(|| self.tabs.append(&ctx.slot));
        page.set_live_thumbnail(false);
        self.tabs.set_selected_page(&page);
        let focus = gtk::EventControllerFocus::new();
        let weak = Rc::downgrade(self);
        let target = page.downgrade();
        focus.connect_enter(move |_| {
            if let (Some(d), Some(p)) = (weak.upgrade(), target.upgrade())
                && !d.changing.get()
            {
                d.tabs.set_selected_page(&p)
            }
        });
        ctx.body.add_controller(focus);
        let click = gtk::GestureClick::new();
        click.set_button(0);
        click.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        let target = page.downgrade();
        click.connect_pressed(move |_, _, _, _| {
            if let (Some(d), Some(p)) = (weak.upgrade(), target.upgrade()) {
                d.tabs.set_selected_page(&p)
            }
        });
        ctx.body.add_controller(click);
    }
    fn unslot(&self) {
        for c in self.all() {
            if c.body.parent().as_ref() == Some(self.split.upcast_ref()) {
                if self.split.start_child().as_ref() == Some(c.body.upcast_ref()) {
                    self.split.set_start_child(gtk::Widget::NONE);
                } else {
                    self.split.set_end_child(gtk::Widget::NONE);
                }
                c.slot.append(&c.body);
                if let Some(p) = self.page(&c) {
                    p.invalidate_thumbnail();
                }
            }
        }
        self.stage.set_visible_child(&self.tabs);
    }
    pub fn layout(&self) {
        let (Some(ctx), Some(window)) = (self.active(), self.window.upgrade()) else {
            return;
        };
        if self.changing.replace(true) {
            return;
        }
        let width = self.width.get();
        let paired = self.other(&ctx).is_some() && width >= 700 && !self.overview.is_open();
        let all = self.all();
        if !paired || ctx.body.parent().as_ref() != Some(self.split.upcast_ref()) {
            self.unslot();
        }
        for c in &all {
            let pair = self.pair.borrow();
            let member = pair
                .as_ref()
                .is_some_and(|(a, b)| a == &c.slot || b == &c.slot);
            if let Some(page) = self.page(c) {
                let elevated = c.admin.borrow().is_some();
                let icon = gio::ThemedIcon::new(if elevated {
                    "security-high-symbolic"
                } else {
                    "view-dual-symbolic"
                });
                page.set_indicator_icon((member || elevated).then_some(&icon));
                page.set_indicator_tooltip(&if elevated {
                    crate::tr("Administrator Mode")
                } else {
                    crate::tr("Paired tab")
                });
            }
            c.caption.set_visible(paired && member);
            if active(c) {
                c.caption.add_css_class("accent")
            } else {
                c.caption.remove_css_class("accent")
            }
            if paired && member && c.body.parent().as_ref() == Some(c.slot.upcast_ref()) {
                c.slot.remove(&c.body);
                if pair.as_ref().unwrap().0 == c.slot {
                    self.split.set_start_child(Some(&c.body));
                } else {
                    self.split.set_end_child(Some(&c.body));
                }
            }
        }
        if paired {
            self.stage.set_visible_child(&self.split);
        }
        self.sidebar
            .set_collapsed(width < 700 || (paired && width < 1000));
        let collapsed = width < 960 || (paired && width < 1400);
        if self.inspector.is_collapsed() != collapsed
            || self.headers.visible_child().as_ref() != Some(ctx.header.upcast_ref())
        {
            self.preview.manual.set(None);
        }
        self.inspector.set_collapsed(collapsed);
        self.bar.set_visible(width >= 700);
        self.transfers.attach(&ctx.header);
        let elevated = ctx.admin.borrow().is_some();
        self.headers.set_visible_child(if elevated {
            &ctx.admin_header
        } else {
            &ctx.header
        });
        self.update_header_tint(&ctx);
        self.recent.borrow_mut().retain(|slot| slot != &ctx.slot);
        self.recent.borrow_mut().push(ctx.slot.clone());
        if let Some(app) = window.application() {
            wire_actions(&app, &window, &ctx);
        }
        let loc = current(&ctx);
        title(&ctx, &loc);
        select_place(&ctx, &loc);
        if elevated {
            self.inspector.set_show_sidebar(false);
        } else {
            sync_inspector_shown(&ctx);
            sync_inspector(&ctx);
        }
        for c in &all {
            sync_watches(c);
            if let Some(view) = c.view.upgrade() {
                let visible = self.visible(c);
                if visible {
                    view.restore_listing(|| {
                        let state = c.shared.state.borrow();
                        filter(state.base(), &state.query)
                    });
                }
                if view.set_presented(visible)
                    && let Some(path) = current(c).as_path()
                {
                    changed(&c.shared, c, &[path.to_owned()], false);
                }
                if !visible && !c.find.is_open() && c.shared.state.borrow().read.is_none() {
                    view.compact_hidden();
                }
                view.overview_thumbnail(self.overview.is_open());
            }
        }
        if !elevated
            && !self.overview.is_open()
            && ctx.modes.visible_child_name().as_deref() == Some("view")
            && let Some(view) = ctx.view.upgrade()
        {
            view.focus_listing();
        }
        self.changing.set(false);
    }

    pub fn update_header_tint(&self, ctx: &Ctx) {
        if !active(ctx) {
            return;
        }
        let tint = if ctx.admin.borrow().is_some() {
            self.toolbar.add_css_class("ufm-admin-header");
            None
        } else {
            self.toolbar.remove_css_class("ufm-admin-header");
            ctx.header_tint.get()
        };
        for (kind, class) in [
            (HeaderTint::Archive, "ufm-archive-header"),
            (HeaderTint::Remote, "ufm-remote-header"),
        ] {
            if tint == Some(kind) {
                self.toolbar.add_css_class(class);
            } else {
                self.toolbar.remove_css_class(class);
            }
        }
    }

    fn pair(&self, a: &Ctx, b: &Ctx) {
        self.unslot();
        *self.pair.borrow_mut() = Some((a.slot.clone(), b.slot.clone()));
        self.split.set_position(-1);
        if let Some(page) = self.page(a) {
            self.tabs.set_selected_page(&page);
        }
        self.layout();
    }
    fn run(self: &Rc<Self>, name: &str) {
        let (Some(c), Some(w)) = (self.active(), self.window.upgrade()) else {
            return;
        };
        let other = self.other(&c);
        let target = self.context.upgrade().or_else(|| self.tabs.selected_page());
        if let Some(session) = c.admin.borrow().as_ref() {
            match name {
                "location" => return session.focus(),
                "folder-tab" | "folder-split" | "copy-other" | "move-other" | "expand" => return,
                _ => {}
            }
        }
        match name {
            "admin" => admin::toggle(&c),
            "new-tab" => {
                add_tab(self, current(&c), c.mode.get());
            }
            "overview" => {
                if !self.overview.is_open() {
                    self.unslot();
                }
                self.overview.set_open(!self.overview.is_open());
            }
            "previous-tab" | "next-tab" => {
                if let Some(page) = self.tabs.selected_page() {
                    let step = if name == "previous-tab" { -1 } else { 1 };
                    let next =
                        (self.tabs.page_position(&page) + step).rem_euclid(self.tabs.n_pages());
                    self.tabs.set_selected_page(&self.tabs.nth_page(next));
                }
            }
            "location" => {
                c.find.clear();
                if let Some(f) = c.search.borrow().as_ref()
                    && f.get_visible()
                {
                    f.emit_by_name::<()>("stop-search", &[]);
                }
                c.title.set_visible_child_name("address");
                c.address.grab_focus();
                c.address.select_region(0, -1);
            }
            "close" => {
                if let Some(p) = target {
                    self.tabs.close_page(&p);
                }
            }
            "close-others" => {
                if let Some(p) = target {
                    self.tabs.close_other_pages(&p);
                }
            }
            "restore-tab" => {
                let prev = self.closed.borrow_mut().pop();
                if let Some((loc, mode, history)) = prev
                    && let Some(tab) = add_tab(self, loc, mode)
                {
                    tab.shared.state.borrow_mut().history = history;
                    sync_buttons(&tab);
                }
            }
            "pair-tab" => {
                if let Some(p) = target
                    && let Some(tab) = self
                        .all()
                        .into_iter()
                        .find(|t| t.slot == p.child() && t.slot != c.slot)
                {
                    self.pair(&c, &tab);
                }
            }
            "split" => {
                if other.is_some() {
                    self.pair.borrow_mut().take();
                    self.layout();
                } else {
                    let sibling = self
                        .recent
                        .borrow()
                        .iter()
                        .rev()
                        .filter(|s| **s != c.slot)
                        .find_map(|s| self.all().into_iter().find(|t| t.slot == *s));
                    if let Some(b) = sibling.or_else(|| add_tab(self, current(&c), c.mode.get())) {
                        self.pair(&c, &b);
                    }
                }
            }
            "focus-other" => {
                if let Some(b) = other
                    && let Some(p) = self.page(&b)
                {
                    self.tabs.set_selected_page(&p);
                    b.body.child_focus(gtk::DirectionType::TabForward);
                }
            }
            "folder-tab" | "folder-split" => {
                if let [entry] = targets(&c).as_slice()
                    && entry.navigable()
                {
                    let loc =
                        if entry.kind == ufm_core::EntryKind::Archive && entry.location.is_real() {
                            entry
                                .location
                                .as_path()
                                .and_then(|path| Location::archive(path, &[] as &[&str]).ok())
                        } else {
                            Some(entry.location.clone())
                        };
                    if let Some(loc) = loc {
                        if name == "folder-split"
                            && let Some(b) = other
                        {
                            navigate(&b, loc, true);
                        } else if let Some(tab) = add_tab(self, loc, c.mode.get())
                            && name == "folder-split"
                        {
                            self.pair(&c, &tab);
                        }
                    }
                }
            }
            "copy-other" | "move-other" => {
                if let Some(b) = other
                    && let Some(dest) = target_folder(&b)
                    && dest.is_real()
                    && !in_trash(&c)
                {
                    let transfer = if name == "copy-other" {
                        ops::Transfer::Copy
                    } else {
                        ops::Transfer::Move
                    };
                    let entries = targets(&c);
                    let handle = self.queue.handle();
                    let jobs = self.jobs.clone();
                    glib::spawn_future_local(async move {
                        if let Ok(plan) =
                            gio::spawn_blocking(move || ops::plan(&entries, &dest, transfer)).await
                        {
                            conflict::paste(&w, &handle, &jobs, plan, transfer);
                        }
                    });
                }
            }
            "detach" => {
                if let Some(page) = target
                    && let Some(view) = self.new_window()
                {
                    self.tabs.transfer_page(&page, &view, 0);
                }
            }
            "shortcuts" => {
                let dialog = adw::ShortcutsDialog::new();
                if let Some(app) = w.application() {
                    for (title, actions) in [
                        (
                            super::mark("Tabs and panes"),
                            "new-tab restore-tab close previous-tab next-tab overview split focus-other",
                        ),
                        (
                            super::mark("Navigation"),
                            "location back forward up refresh search find sidebar preview expand",
                        ),
                        (
                            "Files",
                            "new-folder rename copy cut paste star bookmark trash delete properties undo extract connect hidden new-window",
                        ),
                    ] {
                        let section = adw::ShortcutsSection::new(Some(&crate::tr(title)));
                        for name in actions.split_whitespace() {
                            if let Some(key) = app.accels_for_action(&format!("win.{name}")).first()
                            {
                                section.add(adw::ShortcutsItem::new(&name.replace('-', " "), key));
                            }
                        }
                        dialog.add(section);
                    }
                }
                let more = adw::ShortcutsSection::new(Some(&crate::tr("Switch views")));
                for (name, key) in [
                    (super::mark("Next tab"), "<Control>Tab"),
                    (super::mark("Previous tab"), "<Control><Shift>Tab"),
                    (super::mark("Grid"), "<Control>1"),
                    (super::mark("List"), "<Control>2"),
                    (super::mark("Columns"), "<Control>3"),
                ] {
                    more.add(adw::ShortcutsItem::new(&crate::tr(name), key));
                }
                dialog.add(more);
                dialog.present(Some(&w));
            }
            "expand" => super::expand_preview(&c),
            _ => {}
        }
    }
    fn new_window(&self) -> Option<adw::TabView> {
        let app = self.window.upgrade()?.application()?;
        open(&app, &[]);
        let dest = OPEN.with(|o| o.borrow().last().map(|t| t._deck.clone()))?;
        let tabs = dest.tabs.clone();
        let initial = tabs.selected_page()?;
        glib::idle_add_local_once(move || {
            if dest.tabs.n_pages() > 1 {
                dest.tabs.close_page(&initial);
                dest.closed.borrow_mut().clear();
            }
        });
        Some(tabs)
    }
    pub fn install(self: &Rc<Self>) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        drops::install_window(self, &window);
        let menu = gio::Menu::new();
        for (label, action) in [
            (super::mark("New Tab"), "new-tab"),
            ("Show Beside Current Tab", "pair-tab"),
            (super::mark("Restore Closed Tab"), "restore-tab"),
            (super::mark("Move Tab to New Window"), "detach"),
            (super::mark("Close Other Tabs"), "close-others"),
            (super::mark("Close Tab"), "close"),
        ] {
            menu.append(Some(&crate::tr(label)), Some(&format!("win.{action}")));
        }
        self.tabs.set_menu_model(Some(&menu));
        let weak = Rc::downgrade(self);
        self.tabs.connect_setup_menu(move |_, p| {
            if let Some(d) = weak.upgrade() {
                if let Some(window) = d.window.upgrade() {
                    enable(
                        &window,
                        "pair-tab",
                        p.is_some() && d.tabs.selected_page().as_ref() != p,
                    );
                    enable(&window, "close-others", d.tabs.n_pages() > 1);
                }
                d.context.set(p);
            }
        });
        for (name, key) in [
            ("admin", ""),
            ("location", "<Ctrl>L"),
            ("new-tab", "<Ctrl>t"),
            ("previous-tab", "<Ctrl>Page_Up"),
            ("next-tab", "<Ctrl>Page_Down"),
            ("overview", "<Ctrl><Shift>o"),
            ("restore-tab", "<Ctrl><Shift>t"),
            ("split", "F3"),
            ("focus-other", "F6"),
            ("expand", "<Ctrl>space"),
            ("close", "<Ctrl>w"),
            ("detach", ""),
            ("shortcuts", "<Ctrl>question"),
            ("close-others", ""),
            ("pair-tab", ""),
            ("folder-tab", ""),
            ("folder-split", ""),
            ("copy-other", ""),
            ("move-other", ""),
        ] {
            let weak = Rc::downgrade(self);
            let action = gio::SimpleAction::new(name, None);
            action.connect_activate(move |_, _| {
                if let Some(d) = weak.upgrade() {
                    d.run(name);
                }
            });
            window.add_action(&action);
            if !key.is_empty()
                && let Some(app) = window.application()
            {
                app.set_accels_for_action(&format!("win.{name}"), &[key]);
            }
        }
        for name in ["place-tab", "place-split"] {
            let weak = Rc::downgrade(self);
            let action = gio::SimpleAction::new(name, Some(glib::VariantTy::STRING));
            action.connect_activate(move |_, v| {
                if let Some(d) = weak.upgrade()
                    && let Some(c) = d.active()
                    && let Some(loc) = v
                        .and_then(glib::Variant::str)
                        .and_then(|s| Location::parse(s).ok())
                {
                    if name == "place-split"
                        && let Some(b) = d.other(&c)
                    {
                        navigate(&b, loc, true);
                    } else if let Some(b) = add_tab(&d, loc, c.mode.get())
                        && name == "place-split"
                    {
                        d.pair(&c, &b);
                    }
                }
            });
            window.add_action(&action);
        }
        let weak = Rc::downgrade(self);
        self.tabs.connect_selected_page_notify(move |_| {
            if let Some(d) = weak.upgrade() {
                d.layout();
            }
        });
        let weak = Rc::downgrade(self);
        self.overview.connect_open_notify(move |_| {
            if let Some(d) = weak.upgrade() {
                d.layout();
            }
        });
        let weak = Rc::downgrade(self);
        self.overview.connect_create_tab(move |overview| {
            if let Some(d) = weak.upgrade() {
                d.run("new-tab");
            }
            overview.view().unwrap().selected_page().unwrap()
        });
        let weak = Rc::downgrade(self);
        self.tabs
            .connect_create_window(move |_| weak.upgrade()?.new_window());
        let weak = Rc::downgrade(self);
        self.tabs.connect_page_attached(move |_, page, _| {
            let moved =
                MOVING.with(|m| m.borrow_mut().take_if(|(slot, _, _)| slot == &page.child()));
            if let Some((slot, (loc, mode, history), session)) = moved
                && let Some(deck) = weak.upgrade()
                && let Some(c) = build_tab(&deck, loc, mode, slot)
            {
                c.shared.state.borrow_mut().history = history;
                if let Some(s) = session {
                    admin::attach(&c, s);
                }
                deck.layout();
            }
        });
        let weak = Rc::downgrade(self);
        self.tabs.connect_page_detached(move |tabs, page, _| {
            if let Some(d) = weak.upgrade() {
                if let Some(c) = d.all().into_iter().find(|c| c.slot == page.child()) {
                    if d.other(&c).is_some() {
                        d.unslot();
                        d.pair.borrow_mut().take();
                    }
                    let mut closed = d.closed.borrow_mut();
                    let saved = (
                        current(&c),
                        c.mode.get(),
                        c.shared.state.borrow().history.clone(),
                    );
                    let session = admin::take(&c);
                    if tabs.is_transferring_page() {
                        c.slot.remove(&c.body);
                        MOVING.with(|m| *m.borrow_mut() = Some((c.slot.clone(), saved, session)));
                    } else {
                        closed.push(saved);
                    }
                    if closed.len() > 10 {
                        closed.remove(0);
                    }
                    drop(closed);
                    d.recent.borrow_mut().retain(|s| s != &c.slot);
                    if let Some(cancel) = c.shared.state.borrow_mut().cancel.take() {
                        cancel.cancel();
                    }
                    d.headers.remove(&c.header);
                    d.headers.remove(&c.admin_header);
                    OPEN.with(|o| o.borrow_mut().retain(|t| t.ctx.slot != c.slot));
                }
                if tabs.n_pages() == 0 {
                    if let Some(w) = d.window.upgrade() {
                        w.close();
                    }
                } else {
                    d.layout();
                }
            }
        });
        let weak = Rc::downgrade(self);
        if let Some(c) = self.active() {
            watch_width(&c, move |width| {
                if let Some(d) = weak.upgrade() {
                    let bucket = |n: i32| {
                        [700, 960, 1000, 1400]
                            .into_iter()
                            .filter(|b| n >= *b)
                            .count()
                    };
                    if bucket(d.width.replace(width)) != bucket(width) {
                        d.layout();
                    }
                }
            });
        }
        thread_local! {static LISTENING:Cell<bool>=const{Cell::new(false)};}
        if !LISTENING.with(|v| v.replace(true)) {
            window.clipboard().connect_changed(|cb| {
                clipboard::changed(cb);
                for ctx in living() {
                    if !active(&ctx) {
                        continue;
                    }
                    sync_paste(&ctx);
                    if let Some(view) = ctx.view.upgrade() {
                        view.rebind();
                    }
                    ctx.columns.rebind();
                }
            });
        }
    }
}
