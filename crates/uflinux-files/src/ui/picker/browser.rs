//! Picker-local navigation. Only absolute filesystem locations can become results.
use super::super::{devices, preview, props, recent};
use super::*;
use crate::runner::{Layout, Runner};

pub(super) fn allowed(location: &Location) -> bool {
    matches!(
        location,
        Location::Virtual(VirtualDir::Computer | VirtualDir::Recent | VirtualDir::Starred)
    ) || (location.is_real() && location.as_path().is_some_and(Path::is_absolute))
}

impl Picker {
    pub(super) fn discover(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        let subscription = devices::subscribe(move |mut cards| {
            let weak = weak.clone();
            glib::spawn_future_local(async move {
                let result = gio::spawn_blocking(move || {
                    cards.retain(|card| {
                        card.can_open
                            && matches!(
                                &card.id,
                                CardId::Device { mountpoint: Some(path), .. } if path.is_absolute()
                            )
                    });
                    let runner = Runner::open(Layout::system());
                    for record in runner
                        .table()
                        .iter()
                        .filter(|r| runner.state(&r.id).alive())
                    {
                        let path = record.mountpoint.clone();
                        if !path.is_absolute() {
                            continue;
                        }
                        cards.push(computer::Card {
                            id: CardId::Device {
                                path: path.clone(),
                                mountpoint: Some(path.clone()),
                            },
                            label: record.share.label(),
                            detail: path.display().to_string(),
                            icon: "network-server".into(),
                            fraction: None,
                            usage: "Connected".into(),
                            state: None,
                            can_open: true,
                            volume: None,
                            can_disconnect: false,
                        });
                    }
                    let fs = ufm_vfs::fsinfo::FsInfo::new();
                    let base = computer::cards(
                        Vec::<&ufm_mount::MountRecord>::new(),
                        |_| unreachable!(),
                        |path| fs.hints(path),
                    );
                    (base, cards)
                })
                .await;
                let (Some(p), Ok((base, mut cards))) = (weak.upgrade(), result) else {
                    return;
                };
                cards.sort_by_key(|c| c.icon.starts_with("network"));
                let mut places = p.places.borrow_mut();
                places.retain(|p| !matches!(p, Place::Device { .. }));
                places.extend(
                    cards
                        .iter()
                        .filter_map(|card| devices::sidebar_place(card, false)),
                );
                p.sidebar.set_places(places.clone());
                drop(places);
                p.highlight();
                p.computer.set_cards(&base);
                p.computer.set_devices(cards);
            });
        });
        self.devices.replace(Some(subscription));
    }

    fn highlight(&self) {
        let loc = self.location.borrow();
        if let Some(place) = self.places.borrow().iter().find(|p| p.location() == *loc) {
            self.sidebar.select(place);
        } else {
            self.sidebar.clear_selection();
        }
    }

    pub(super) fn navigate(self: &Rc<Self>, path: PathBuf) {
        self.visit(Location::file(path), true);
    }

    pub(super) fn visit(self: &Rc<Self>, location: Location, push: bool) {
        if !allowed(&location) {
            self.error
                .set_label(&crate::tr("Choose a local folder or a connected drive"));
            self.error.set_visible(true);
            return;
        }
        self.cancel_read.borrow().cancel();
        self.stop_filter();
        self.generation.set(self.generation.get().wrapping_add(1));
        self.revision.set(self.revision.get().wrapping_add(1));
        if self.generation.get() > 1 {
            self.initial_file.take();
        }
        self.location.replace(location.clone());
        self.manual.set(None);
        self.preview.set_show_sidebar(false);
        if let Some(nav) = self.location_bar.parent() {
            nav.remove_css_class("ufm-remote-navigation");
        }
        if push {
            self.history.borrow_mut().push(location.clone());
        }
        self.enable("back", self.history.borrow().can_back());
        self.enable("forward", self.history.borrow().can_forward());
        self.enable("up", location.is_real() && location.parent().is_some());
        self.popup.hide();
        self.highlight();
        if self.split.is_collapsed() {
            self.split.set_show_sidebar(false)
        }
        self.address.set_text(&window::address_text(&location));
        self.address.remove_css_class("error");
        self.location_bar.set_visible_child_name("crumbs");
        self.search.set_text("");
        let weak = Rc::downgrade(self);
        window::breadcrumbs(&self.crumbs, &location, move |loc| {
            if let Some(p) = weak.upgrade() {
                p.visit(loc, true)
            }
        });
        self.valid_dir.set(false);
        self.loading.set(true);
        self.error.set_visible(false);
        self.entries.borrow_mut().clear();
        self.view.set_entries(Vec::new());
        self.view.set_status(Some(&crate::tr("Loading…")));
        self.update_accept();
        self.read.set(None);
        let computer = location == Location::computer();
        for action in [
            "search",
            "preview",
            "grid",
            "list",
            "hidden",
            "sort-name",
            "sort-size",
            "sort-kind",
            "sort-date",
        ] {
            self.enable(action, !computer);
        }
        if computer {
            self.preview.set_show_sidebar(false);
            self.stage.set_visible_child_name("computer");
            self.loading.set(false);
            return;
        }
        self.stage.set_visible_child_name("files");
        let Some(readers) = self.readers.borrow().clone() else {
            return;
        };
        let cancel = Cancel::new();
        self.cancel_read.replace(cancel.clone());
        let read = ReadId::new();
        self.read.set(Some(read));
        let handle = self.queue.handle();
        let key = self.view.sort_key();
        self.read_sort.set(key);
        if let Some(path) = location.as_path() {
            self.path.replace(path.to_owned());
        }
        gio::spawn_blocking(move || {
            let stars = Starred::load(&Starred::path()).unwrap_or_default();
            let mut entries = if location.is_real() {
                let mut sink = window::Sink {
                    handle: handle.clone(),
                    read,
                    cancel: cancel.clone(),
                    location: location.clone(),
                    final_entries: Vec::new(),
                    initial_limit: 256,
                };
                if let Err(error) =
                    readers.read_streaming(&location, key, true, None, &cancel, &mut sink)
                {
                    if !cancel.is_cancelled() {
                        handle.send(Event::Failed {
                            read,
                            location,
                            message: error.to_string(),
                        });
                    }
                    return;
                }
                sink.final_entries
            } else {
                let targets: Vec<_> = if location == Location::Virtual(VirtualDir::Recent) {
                    recent::load()
                        .into_iter()
                        .map(|r| Location::file(r.path))
                        .collect()
                } else {
                    stars.stars().iter().map(|s| s.location.clone()).collect()
                };
                let mut found: Vec<_> = targets
                    .into_iter()
                    .take_while(|_| !cancel.is_cancelled())
                    .filter(|l| l.is_real() && allowed(l))
                    .filter_map(|l| readers.metadata(&l).ok())
                    .collect();
                ufm_core::sort::sort_entries(&mut found, key);
                found
            };
            if !cancel.is_cancelled() {
                stars.stamp(&mut entries);
                let hints = location.as_path().map(|path| ufm_vfs::FsHints {
                    remote: ufm_vfs::fsinfo::is_remote_mount(path),
                    ..Default::default()
                });
                handle.send(Event::Finished {
                    read,
                    location,
                    entries,
                    hints,
                });
            }
        });
    }

    pub(super) fn event(self: &Rc<Self>, event: Event) {
        match event {
            Event::Thumb { token, png } => self.thumbs.deliver(token, png),
            Event::Preview { token, text } => preview::arrived(token, text.as_deref()),
            Event::Sized { path, tally } => props::deliver(&path, &tally),
            Event::Batch { read, entries, .. }
                if self.read.get() == Some(read) && self.view.len() < 256 =>
            {
                let query = self.search.text().to_lowercase();
                let batch: Vec<_> = entries
                    .into_iter()
                    .filter(|e| self.matches(e, &query))
                    .take(256 - self.view.len())
                    .collect();
                self.view.push_batch(&batch);
            }
            Event::Finished {
                read,
                entries,
                hints,
                ..
            } if self.read.get() == Some(read) => {
                if hints.is_some_and(|h| h.remote)
                    && let Some(nav) = self.location_bar.parent()
                {
                    nav.add_css_class("ufm-remote-navigation");
                }
                self.read.set(None);
                self.valid_dir.set(true);
                self.entries.replace(entries);
                if self.view.sort_key() != self.read_sort.get() {
                    self.sort(self.view.sort_key());
                } else {
                    self.render();
                }
            }
            Event::Failed { read, message, .. } if self.read.get() == Some(read) => {
                self.read.set(None);
                self.loading.set(false);
                self.view.set_entries(Vec::new());
                self.view.set_status(Some(&crate::tr("Folder unavailable")));
                self.error.set_label(&message);
                self.error.set_visible(true);
                self.update_accept();
            }
            _ => {}
        }
    }

    fn matches(&self, e: &Entry, query: &str) -> bool {
        if !e.location.is_real()
            || (e.hidden() && !self.hidden.get())
            || (!query.is_empty() && !e.name.to_lowercase().contains(query))
        {
            return false;
        }
        if e.kind.is_dir() {
            return true;
        }
        if matches!(self.mode, Mode::Folder | Mode::SaveMany) {
            return false;
        }
        self.patterns
            .get(self.filter.selected() as usize)
            .is_none_or(|(_, f)| {
                let info = gio::FileInfo::new();
                info.set_display_name(&e.name);
                if let Some(mime) = &e.mime {
                    info.set_content_type(mime);
                }
                f.match_(&info)
            })
    }

    pub(super) fn stop_filter(&self) {
        if let Some(task) = self.filter_task.take() {
            task.remove();
        }
    }

    // GTK file filters stay on the main thread. Yield between slices even
    // when an application supplies many patterns for a very large directory.
    pub(super) fn render(self: &Rc<Self>) {
        self.stop_filter();
        self.revision.set(self.revision.get().wrapping_add(1));
        if !self.valid_dir.get() {
            if self.read.get().is_some() {
                self.view.set_entries(Vec::new());
            }
            return;
        }
        let query = self.search.text().to_lowercase();
        let mut selected = self.view.selected();
        let initial = self.initial_file.take();
        self.loading.set(true);
        self.update_accept();
        self.view.set_entries(Vec::new());
        self.view.set_status(Some(&crate::tr("Loading…")));
        let mut offset = 0;
        let weak = Rc::downgrade(self);
        let id = glib::idle_add_local(move || {
            let Some(p) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let entries = p.entries.borrow();
            let end = (offset + 512).min(entries.len());
            let batch: Vec<_> = entries[offset..end]
                .iter()
                .filter(|e| p.matches(e, &query))
                .cloned()
                .collect();
            let done = end == entries.len();
            drop(entries);
            if let Some(path) = initial.as_deref()
                && let Some(e) = batch.iter().find(|e| e.location.as_path() == Some(path))
            {
                selected.clear();
                selected.push(e.clone());
            }
            p.view.push_batch(&batch);
            offset = end;
            if !done {
                return glib::ControlFlow::Continue;
            }
            p.filter_task.take();
            p.loading.set(false);
            if p.view.selected_count() == 0 && !selected.is_empty() {
                p.view.restore_selection(&selected);
            }
            let (matching, unavailable, empty) = (
                crate::tr("No matching files"),
                crate::tr("No available items"),
                crate::tr("No files here"),
            );
            p.view.set_status(if !p.view.is_empty() {
                None
            } else if !query.is_empty() || !p.entries.borrow().is_empty() {
                Some(matching.as_str())
            } else if !p.location.borrow().is_real() {
                Some(unavailable.as_str())
            } else if p.mode == Mode::Open {
                Some(empty.as_str())
            } else {
                None
            });
            p.update_accept();
            glib::ControlFlow::Break
        });
        self.filter_task.replace(Some(id));
    }
}
