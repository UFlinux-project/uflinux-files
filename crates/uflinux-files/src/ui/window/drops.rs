//! File drops share the clipboard's operation queue, prompts, progress and undo.
use super::*;
use crate::ui::{dnd, file_drag};
use gtk::gdk::{self, DragAction as Action};
use std::os::unix::fs::MetadataExt;

enum Work {
    Trash(Vec<Entry>),
    Links(Vec<Entry>),
    Paste(Vec<(ops::Plan, ops::Transfer)>),
}

pub(super) fn local(uri: &str) -> Result<PathBuf, String> {
    if let Ok((path, host)) = glib::filename_from_uri(uri)
        && host.is_none_or(|h| h.is_empty() || h.eq_ignore_ascii_case("localhost"))
        && path.is_absolute()
        && path.file_name().is_some()
        && !path
            .components()
            .any(|c| c == std::path::Component::ParentDir)
    {
        return Ok(path);
    }
    Err(crate::tr(
        "Only local files and mounted shares can be dropped.",
    ))
}

fn plan(
    readers: &Readers,
    folder: &Location,
    uris: Vec<String>,
    mode: &str,
) -> Result<Work, String> {
    let mut seen = std::collections::HashSet::new();
    let mut entries = Vec::with_capacity(uris.len());
    for uri in uris {
        let path = local(&uri)?;
        if !seen.insert(path.clone()) {
            continue;
        }
        let source = Location::file(path);
        if trash::is_stored(&source) {
            return Err(crate::tr("Could not read the dropped files."));
        }
        entries.push(readers.metadata(&source).map_err(|e| e.to_string())?);
    }
    if entries.is_empty() {
        return Err(crate::tr("Could not read the dropped files."));
    }
    if folder.virtual_dir() == Some(VirtualDir::Trash) && mode == "trash" {
        return Ok(Work::Trash(entries));
    }
    let Some(dir) = folder.as_path().filter(|_| folder.is_real()) else {
        return Err(crate::tr("This folder is read-only."));
    };
    let info = gio::File::for_path(dir)
        .query_info(
            "standard::type,access::can-write",
            gio::FileQueryInfoFlags::NONE,
            gio::Cancellable::NONE,
        )
        .map_err(|e| e.to_string())?;
    if info.file_type() != gio::FileType::Directory || !info.boolean("access::can-write") {
        return Err(crate::tr("This folder is read-only."));
    }
    // A symlink in the destination path can put it inside the source even
    // when the lexical descendant check in ops::plan passes.
    let real = dir.canonicalize().map_err(|e| e.to_string())?;
    let device = (mode == "auto")
        .then(|| std::fs::metadata(dir).ok().map(|m| m.dev()))
        .flatten();
    let mut copies = Vec::new();
    let mut moves = Vec::new();
    for entry in entries {
        let path = entry.location.as_path().unwrap();
        if entry.kind.is_dir()
            && !entry.flags.contains(EntryFlags::SYMLINK)
            && real.starts_with(path.canonicalize().map_err(|e| e.to_string())?)
        {
            return Err(crate::tr("A folder cannot be dropped into itself."));
        }
        let moving = match mode {
            "move" => true,
            "copy" => false,
            "link" => {
                copies.push(entry);
                continue;
            }
            "auto" => device.is_some_and(|d| path.symlink_metadata().is_ok_and(|m| m.dev() == d)),
            _ => return Err(crate::tr("Could not read the dropped files.")),
        };
        if moving {
            moves.push(entry)
        } else {
            copies.push(entry)
        }
    }
    if mode == "link" {
        return Ok(Work::Links(copies));
    }
    let mut plans = Vec::new();
    for (batch, action) in [(copies, ops::Transfer::Copy), (moves, ops::Transfer::Move)] {
        if !batch.is_empty() {
            plans.push((ops::plan(&batch, folder, action), action))
        }
    }
    Ok(Work::Paste(plans))
}

pub(super) fn submit(ctx: &Ctx, destination: &str, uris: Vec<String>, mode: &str) {
    if ctx.admin.borrow().is_some() || uris.is_empty() {
        return;
    }
    let Some(folder) = (if destination.is_empty() {
        target_folder(ctx)
    } else {
        Location::parse(destination).ok()
    }) else {
        return;
    };
    let Some((window, handle)) = sink_for(ctx) else {
        return;
    };
    let readers = ctx.shared.readers.clone();
    let ctx = ctx.clone();
    let mode = mode.to_owned();
    glib::spawn_future_local(async move {
        let dest = folder.clone();
        let result = gio::spawn_blocking(move || plan(&readers, &dest, uris, &mode)).await;
        match result {
            Ok(Ok(Work::Trash(entries))) => ops::discard(&handle, &ctx.jobs, &entries, false),
            Ok(Ok(Work::Links(entries))) => links::selected(&handle, folder, &entries, true),
            Ok(Ok(Work::Paste(plans))) => {
                glib::idle_add_local_once(move || {
                    for (plan, transfer) in plans {
                        conflict::paste(&window, &handle, &ctx.jobs, plan, transfer)
                    }
                });
            }
            Ok(Err(message)) => show_banner(&ctx, &message),
            Err(_) => show_banner(&ctx, &crate::tr("Could not read the dropped files.")),
        }
    });
}

pub(super) fn deck(widget: &gtk::Widget) -> Option<Rc<Deck>> {
    let root = widget.root()?.downcast::<gtk::ApplicationWindow>().ok()?;
    OPEN.with_borrow(|windows| {
        windows
            .iter()
            .find(|win| win.top == root)
            .map(|win| win._deck.clone())
    })
}

pub(super) struct Origin {
    column_offsets: Vec<f64>,
    slot: glib::WeakRef<gtk::Box>,
    location: Location,
    offset: f64,
    selection: Vec<Entry>,
}

#[derive(Default)]
pub(super) struct Session {
    drop: RefCell<Option<gdk::Drop>>,
    tab: glib::WeakRef<adw::TabPage>,
    origins: RefCell<Vec<Origin>>,
    leave: Cell<Option<glib::SourceId>>,
    keys: Cell<Option<gdk::ModifierType>>,
    offered: Cell<Option<gdk::DragAction>>,
    sources: RefCell<Option<Arc<Vec<PathBuf>>>>,
    preview: RefCell<Option<(Location, Hint)>>,
}

pub(super) fn package_copy(widget: &impl IsA<gtk::Widget>) -> Action {
    let Some(deck) = deck(widget.as_ref()) else {
        return Action::empty();
    };
    let drop = deck.drag.drop.borrow();
    let Some(drop) = drop.as_ref() else {
        return Action::empty();
    };
    let formats = drop.formats();
    if formats.contains_type(gdk::FileList::static_type())
        || formats.contain_mime_type("text/uri-list")
    {
        return deck.drag.offered.get().unwrap_or_else(Action::empty) & Action::COPY;
    }
    Action::empty()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Hint {
    Checking,
    Blocked,
    Copy,
    Move,
}

impl Session {
    fn remember(&self, value: &glib::Value) {
        if let Ok(files) = value.get::<gdk::FileList>() {
            let paths = files
                .files()
                .iter()
                .filter_map(|file| file.path())
                .collect();
            self.sources.replace(Some(Arc::new(paths)));
        }
    }
    fn can_move(&self) -> bool {
        self.offered
            .get()
            .is_some_and(|a| a.contains(gdk::DragAction::MOVE))
    }
    fn mode(&self) -> Option<&'static str> {
        let d = self.drop.borrow();
        let d = d.as_ref()?;
        let keys = file_drag::keys(d, self.keys.get()?);
        file_drag::mode(keys, self.offered.get()?)
    }
    fn feedback(&self, loc: &Location) -> gdk::DragAction {
        let Some(offered) = self.offered.get() else {
            return gdk::DragAction::empty();
        };
        if loc.virtual_dir() == Some(VirtualDir::Trash) {
            return offered & gdk::DragAction::MOVE;
        }
        let hint = self
            .preview
            .borrow()
            .as_ref()
            .filter(|(at, _)| at == loc)
            .map(|(_, hint)| *hint);
        if hint == Some(Hint::Blocked) {
            return Action::empty();
        }
        file_drag::cursor(self.mode(), offered, hint == Some(Hint::Move))
    }
    fn commit(&self) {
        self.tab.set(None);
        for saved in self.origins.take() {
            if let Some(ctx) = by_slot(&saved.slot)
                && let Some(location) = target_folder(&ctx)
            {
                ctx.shared.state.borrow_mut().history.push(location);
                sync_buttons(&ctx);
            }
        }
    }
    fn restore(&self, deck: &Deck) {
        self.drop.take();
        self.offered.take();
        self.preview.take();
        self.sources.take();
        if let Some(page) = self.tab.upgrade()
            && (0..deck.tabs.n_pages()).any(|i| deck.tabs.nth_page(i) == page)
        {
            deck.tabs.set_selected_page(&page);
        }
        self.tab.set(None);
        for saved in self.origins.take() {
            let Some(ctx) = by_slot(&saved.slot) else {
                continue;
            };
            navigate(&ctx, saved.location.clone(), false);
            ctx.shared.restore_drop.replace(Some(Box::new(saved)));
            if !ctx.shared.reading.get() {
                restore_view(&ctx)
            }
        }
    }
}

// Restore only after the listing arrives, without polling during network I/O.
// Wait one allocation for the new model to set the scroll ranges.
pub(super) fn restore_view(ctx: &Ctx) {
    let Some(saved) = ctx.shared.restore_drop.take() else {
        return;
    };
    let mut offsets = Vec::new();
    if columns_on(ctx) {
        offsets.push((ctx.columns.widget().hadjustment(), saved.offset));
        offsets.extend(
            ctx.columns
                .pane_widgets()
                .into_iter()
                .zip(saved.column_offsets)
                .map(|(pane, y)| (pane.vadjustment(), y)),
        );
    } else if let Some(view) = ctx.view.upgrade() {
        view.restore_selection(&saved.selection);
        if let Some(adj) = view.scroll_adjustment() {
            offsets.push((adj, saved.offset))
        }
    }
    let Origin { slot, location, .. } = *saved;
    ctx.modes.add_tick_callback(move |_, _| {
        if let Some(ctx) = by_slot(&slot)
            && target_folder(&ctx).as_ref() == Some(&location)
        {
            for (adj, offset) in &offsets {
                adj.set_value(*offset)
            }
        }
        glib::ControlFlow::Break
    });
}

fn here(ctx: &Ctx) -> Option<Location> {
    if ctx.admin.borrow().is_some() {
        return None;
    }
    ctx.shared
        .state
        .borrow()
        .current
        .clone()
        .filter(dnd::allowed)
}

pub(super) fn install_page(ctx: &Ctx, view: &View) {
    for widget in [
        view.widget().upcast_ref::<gtk::Widget>(),
        ctx.columns.widget().upcast_ref::<gtk::Widget>(),
    ] {
        let slot = ctx.slot.downgrade();
        dnd::source(widget, move || {
            let ctx = by_slot(&slot)?;
            (!in_trash(&ctx) && ctx.admin.borrow().is_none()).then(|| targets(&ctx))
        });
        let slot = ctx.slot.downgrade();
        let shared = Rc::downgrade(&ctx.shared);
        let admin = ctx.admin.clone();
        dnd::target(
            widget,
            move || {
                if admin.borrow().is_some() {
                    return None;
                }
                shared
                    .upgrade()?
                    .state
                    .borrow()
                    .current
                    .clone()
                    .filter(dnd::allowed)
            },
            move |dest| {
                let Some(ctx) = by_slot(&slot) else { return };
                let (Some(deck), Some(location), Some(view)) =
                    (ctx.deck.upgrade(), here(&ctx), ctx.view.upgrade())
                else {
                    return;
                };
                if deck.drag.feedback(&dest).is_empty()
                    || deck.drag.drop.borrow().is_none()
                    || dest == location
                    || !location.is_real()
                    || ctx.shared.state.borrow().results.is_some()
                {
                    return;
                }
                if !deck.drag.origins.borrow().iter().any(|o| o.slot == slot) {
                    deck.drag.origins.borrow_mut().push(Origin {
                        slot: slot.clone(),
                        location,
                        offset: if columns_on(&ctx) {
                            ctx.columns.widget().hadjustment().value()
                        } else {
                            view.scroll_adjustment().map_or(0., |a| a.value())
                        },
                        column_offsets: ctx
                            .columns
                            .pane_widgets()
                            .iter()
                            .map(|pane| pane.vadjustment().value())
                            .collect(),
                        selection: view.selected(),
                    });
                }
                navigate(&ctx, dest, false);
            },
        );
    }
}

pub(super) fn install_window(deck: &Rc<Deck>, window: &gtk::ApplicationWindow) {
    // Track the whole window, so crossing a pane or the gap below the tab
    // strip doesn't undo a spring-loaded folder.
    let motion = gtk::DropControllerMotion::new();
    motion.set_propagation_phase(gtk::PropagationPhase::Capture);
    let weak = Rc::downgrade(deck);
    motion.connect_enter(move |m, _, _| {
        let (Some(deck), Some(drop)) = (weak.upgrade(), m.drop()) else {
            return;
        };
        let formats = drop.formats();
        if !dnd::types().iter().any(|t| formats.contains_type(*t))
            && !formats.contain_mime_type("text/uri-list")
            && !formats.contain_mime_type(crate::ui::app_drag::MIME)
        {
            return;
        }
        let drag = &deck.drag;
        if let Some(id) = drag.leave.take() {
            id.remove()
        }
        if drag.drop.borrow().as_ref() != Some(&drop) {
            drag.restore(&deck);
            drag.tab.set(deck.tabs.selected_page().as_ref());
            drag.offered.set(Some(file_drag::offered(&drop)));
            if let Some(value) = drop
                .drag()
                .and_then(|d| d.content().value(gdk::FileList::static_type()).ok())
            {
                drag.remember(&value);
            }
            drag.drop.replace(Some(drop));
        }
        drag.keys.set(Some(m.current_event_state()));
    });
    let weak = Rc::downgrade(deck);
    motion.connect_motion(move |m, _, _| {
        if let Some(deck) = weak.upgrade() {
            deck.drag.keys.set(Some(m.current_event_state()))
        }
    });
    let weak = Rc::downgrade(deck);
    motion.connect_leave(move |_| {
        let Some(deck) = weak.upgrade() else { return };
        let weak = weak.clone();
        if let Some(id) = deck.drag.leave.take() {
            id.remove()
        }
        deck.drag.leave.set(Some(glib::timeout_add_local_once(
            Duration::from_millis(100),
            move || {
                if let Some(deck) = weak.upgrade() {
                    deck.drag.leave.take();
                    deck.drag.restore(&deck);
                }
            },
        )));
    });
    window.add_controller(motion);
    // Not all Wayland compositors consume Escape during a drag.
    let escape = gtk::EventControllerKey::new();
    escape.set_propagation_phase(gtk::PropagationPhase::Capture);
    escape.connect_key_pressed(|_, key, _, _| {
        if key != gdk::Key::Escape {
            return Propagation::Proceed;
        }
        let mut cancelled = dnd::cancel();
        for ctx in living() {
            if let Some(deck) = ctx.deck.upgrade()
                && deck.drag.drop.borrow().is_some()
            {
                deck.drag.restore(&deck);
                cancelled = true;
            }
        }
        cancelled.into()
    });
    window.add_controller(escape);
    // Adwaita handles hover switching and tab-strip scrolling.
    deck.bar
        .setup_extra_drop_target(file_drag::actions(), &dnd::types());
    deck.bar.set_extra_drag_preload(true);
    let page_location = |page: &adw::TabPage| {
        let slot = page.child().downcast::<gtk::Box>().ok()?;
        here(&by_slot(&slot.downgrade())?)
    };
    deck.bar.connect_extra_drag_value(move |bar, page, _| {
        page_location(page).map_or_else(gdk::DragAction::empty, |loc| dnd::feedback(bar, &loc))
    });
    deck.bar.connect_extra_drag_drop(move |bar, page, v| {
        page_location(page).is_some_and(|loc| dnd::receive(bar, &loc, v))
    });
}

pub fn feedback(w: &impl IsA<gtk::Widget>, loc: &Location) -> Action {
    let Some(deck) = deck(w.as_ref()) else {
        return Action::empty();
    };
    probe(&deck, loc);
    deck.drag.feedback(loc)
}

pub(in crate::ui) fn loaded(target: &gtk::DropTarget) {
    let Some(deck) = target.widget().and_then(|w| deck(&w)) else {
        return;
    };
    if deck.drag.sources.borrow().is_none()
        && let Some(value) = target.value()
    {
        deck.drag.remember(&value);
        deck.drag.preview.take();
    }
}

fn probe(deck: &Rc<Deck>, loc: &Location) {
    let session = &deck.drag;
    if session
        .preview
        .borrow()
        .as_ref()
        .is_some_and(|(at, _)| at == loc)
    {
        return;
    }
    let Some(dir) = loc.as_path().map(Path::to_owned) else {
        session.preview.take();
        return;
    };
    let paths = session.sources.borrow().clone();
    if paths
        .as_ref()
        .is_some_and(|items| items.iter().any(|p| dir.starts_with(p)))
    {
        session.preview.replace(Some((loc.clone(), Hint::Blocked)));
        return;
    }
    session.preview.replace(Some((loc.clone(), Hint::Checking)));
    // Skip folders crossed on the way to another target. No filesystem
    // queries in motion callbacks and no worker retained between drags.
    let weak = Rc::downgrade(deck);
    let at = loc.clone();
    let pending = move || {
        weak.upgrade().filter(|deck| {
            deck.drag
                .preview
                .borrow()
                .as_ref()
                .is_some_and(|(loc, h)| loc == &at && *h == Hint::Checking)
        })
    };
    let location = loc.clone();
    glib::timeout_add_local_once(Duration::from_millis(70), move || {
        if pending().is_none() {
            return;
        }
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || {
                let writable = gio::File::for_path(&dir)
                    .query_info(
                        "access::can-write",
                        gio::FileQueryInfoFlags::NONE,
                        gio::Cancellable::NONE,
                    )
                    .is_ok_and(|info| info.boolean("access::can-write"));
                if !writable {
                    return Hint::Blocked;
                }
                if let Some(first) = paths.as_ref().and_then(|p| p.first())
                    && let (Ok(src), Ok(dst)) = (first.symlink_metadata(), dir.metadata())
                    && src.dev() == dst.dev()
                {
                    return Hint::Move;
                }
                Hint::Copy
            })
            .await;
            if let (Ok(hint), Some(deck)) = (result, pending()) {
                deck.drag.preview.replace(Some((location.clone(), hint)));
                if let Some(drop) = deck.drag.drop.borrow().as_ref() {
                    let action = deck.drag.feedback(&location);
                    drop.status(action, action);
                }
            }
        });
    });
}

pub fn receive(widget: &impl IsA<gtk::Widget>, loc: &Location, value: &glib::Value) -> bool {
    let Some(deck) = deck(widget.as_ref()) else {
        return false;
    };
    if !dnd::allowed(loc) || deck.drag.feedback(loc).is_empty() {
        return false;
    }
    let trash = loc.virtual_dir() == Some(VirtualDir::Trash);
    let (action, params) = if let Ok(app) = value.get::<crate::ui::app_drag::AppId>() {
        if trash {
            return false;
        }
        ("drop-app", (loc.to_string(), app.0).to_variant())
    } else if let Ok(files) = value.get::<gdk::FileList>() {
        let Some(mut mode) = deck.drag.mode() else {
            return false;
        };
        if trash {
            if !deck.drag.can_move() {
                return false;
            }
            mode = "trash";
        }
        let uris: Vec<_> = files.files().iter().map(|f| f.uri().to_string()).collect();
        if uris.is_empty() {
            return false;
        }
        ("transfer-files", (loc.to_string(), uris, mode).to_variant())
    } else {
        return false;
    };
    let Some(window) = deck.window.upgrade() else {
        return false;
    };
    if !window.is_action_enabled(action) {
        return false;
    }
    gio::prelude::ActionGroupExt::activate_action(&window, action, Some(&params));
    deck.drag.commit();
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    fn uri(path: &Path) -> String {
        gio::File::for_path(path).uri().to_string()
    }

    #[test]
    fn only_accept_local_file_uris() {
        assert_eq!(
            local("file:///tmp/one%20two").unwrap(),
            Path::new("/tmp/one two")
        );
        for bad in [
            "file://otherhost/tmp/a",
            "file:///tmp/a/../b",
            "https://example.org/a",
            "file:///",
        ] {
            assert!(local(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn transfer_plan_respects_mode_deduplication_and_virtual_destinations() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("two words");
        fs::write(&file, b"bytes").unwrap();
        let to = root.path().join("target");
        fs::create_dir(&to).unwrap();
        let folder = Location::file(&to);
        let readers = Readers::local_only();
        let prepare =
            |dest: &Location, mode| plan(&readers, dest, vec![uri(&file), uri(&file)], mode);
        for (mode, action) in [
            ("auto", ops::Transfer::Move),
            ("move", ops::Transfer::Move),
            ("copy", ops::Transfer::Copy),
        ] {
            let Work::Paste(plans) = prepare(&folder, mode).unwrap() else {
                panic!()
            };
            assert_eq!(plans.len(), 1);
            assert_eq!(plans[0].1, action);
            assert_eq!(plans[0].0.steps.len(), 1);
        }
        assert!(matches!(prepare(&folder,"link"),Ok(Work::Links(v)) if v.len()==1));
        assert!(
            matches!(prepare(&Location::Virtual(VirtualDir::Trash),"trash"),Ok(Work::Trash(v)) if v.len()==1)
        );
        assert!(prepare(&Location::Virtual(VirtualDir::Applications), "copy").is_err());
        assert!(prepare(&folder, "delete").is_err());
        assert!(file.exists());
    }

    #[test]
    fn mixed_filesystems_and_links_use_the_device_of_the_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let Ok(other) = tempfile::tempdir_in("/dev/shm") else {
            return;
        };
        if tmp.path().metadata().unwrap().dev() == other.path().metadata().unwrap().dev() {
            return;
        }
        let remote = other.path().join("remote");
        fs::write(&remote, b"bytes").unwrap();
        let link = tmp.path().join("link");
        symlink(&remote, &link).unwrap();
        let dir = tmp.path().join("target");
        fs::create_dir(&dir).unwrap();
        let readers = Readers::local_only();
        let Work::Paste(plans) = plan(
            &readers,
            &Location::file(&dir),
            vec![uri(&remote), uri(&link)],
            "auto",
        )
        .unwrap() else {
            panic!()
        };
        assert_eq!(plans.len(), 2);
        assert_eq!(plans[0].1, ops::Transfer::Copy);
        assert_eq!(plans[0].0.steps[0].from, Location::file(remote));
        assert_eq!(plans[1].1, ops::Transfer::Move);
        assert_eq!(plans[1].0.steps[0].from, Location::file(link));
        let alias = other.path().join("back");
        symlink(&dir, &alias).unwrap();
        assert!(
            plan(
                &readers,
                &Location::file(alias),
                vec![uri(tmp.path())],
                "copy"
            )
            .is_err()
        );
    }
}
