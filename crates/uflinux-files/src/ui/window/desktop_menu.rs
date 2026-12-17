//! Build the renderer's menus from the same models as Files. Accept commands
//! only from the active renderer, and re-evaluate the exact action and target
//! against fresh metadata before dispatch (the service may exit between calls).
use super::*;
use serde_json::{Value, json};
use ufm_desktop_ipc::{RENDERER_NAME, valid_id};

const XML: &str = r#"<node><interface name="org.uflinux.Files.DesktopMenu1">
<method name="Request"><arg type="s" direction="in"/><arg type="s" direction="out"/></method>
</interface></node>"#;

pub(in crate::ui) fn register(
    app: &adw::Application,
    connection: &gio::DBusConnection,
) -> Result<gio::RegistrationId, glib::Error> {
    let info = gio::DBusNodeInfo::for_xml(XML)?;
    let weak = app.downgrade();
    connection
        .register_object("/org/uflinux/Files/DesktopMenu", &info.interfaces()[0])
        .method_call(move |connection, sender, _, _, _, parameters, invocation| {
            let Some(app) = weak.upgrade() else { return };
            let hold = app.hold();
            let sender = sender.map(str::to_owned);
            glib::spawn_future_local(async move {
                let _hold = hold;
                let owner = connection
                    .call_future(
                        Some("org.freedesktop.DBus"),
                        "/org/freedesktop/DBus",
                        "org.freedesktop.DBus",
                        "GetNameOwner",
                        Some(&(RENDERER_NAME,).to_variant()),
                        None,
                        gio::DBusCallFlags::NO_AUTO_START,
                        1000,
                    )
                    .await
                    .ok()
                    .map(|v| v.child_get::<String>(0));
                if owner.is_none() || owner != sender {
                    invocation.return_dbus_error(
                        "org.freedesktop.DBus.Error.AccessDenied",
                        "Only the desktop renderer can request this menu",
                    );
                    return;
                }
                let request = parameters.child_get::<String>(0);
                let Some(data) = gio::spawn_blocking(move || Selection::load(&request))
                    .await
                    .ok()
                    .flatten()
                else {
                    invocation.return_value(Some(&("[]",).to_variant()));
                    return;
                };
                if data.request.get("mode").is_some() || data.request.get("drop_app").is_some() {
                    data.drop_files(app.upcast_ref());
                    invocation.return_value(Some(&("[]",).to_variant()));
                    return;
                }
                let rows = data.rows();
                let reply = if let Some(action) = data.request["action"].as_str() {
                    if allowed(&rows, action, &data.request["target"]) {
                        data.activate(app.upcast_ref(), action);
                    }
                    "[]".into()
                } else {
                    rows.to_string()
                };
                invocation.return_value(Some(&(reply,).to_variant()));
            });
        })
        .build()
}

struct Selection {
    request: Value,
    folder: Location,
    picked: Vec<Entry>,
    templates: Vec<create::Template>,
    bookmarked: bool,
    writable: bool,
}

impl Selection {
    fn load(request: &str) -> Option<Self> {
        let request: Value = serde_json::from_str(request).ok()?;
        let dir = paths::desktop_dir();
        if !dir.is_absolute()
            || dir == paths::home()
            || dir != Path::new(request["desktop"].as_str()?)
            || !dir.is_dir()
        {
            return None;
        }
        let dropping = request.get("mode").is_some() || request.get("drop_app").is_some();
        let dir = if dropping && !request["folder"].is_null() {
            let id = request["folder"].as_str()?;
            if !valid_id(id) || !dir.join(id).is_dir() {
                return None;
            }
            dir.join(id)
        } else {
            dir
        };
        let ids = request["ids"].as_array()?;
        let mut picked = Vec::with_capacity(ids.len());
        let readers = Readers::local_only();
        for id in ids {
            let id = id.as_str()?;
            if !valid_id(id) {
                return None;
            }
            let mut entry = readers.metadata(&Location::file(dir.join(id))).ok()?;
            links::describe(&mut entry);
            picked.push(entry);
        }
        let writable = request["writable"] == true
            && gio::File::for_path(&dir)
                .query_info(
                    "access::can-write",
                    gio::FileQueryInfoFlags::NONE,
                    gio::Cancellable::NONE,
                )
                .is_ok_and(|i| i.boolean("access::can-write"));
        let templates = if !dropping && writable && picked.is_empty() {
            create::templates_root()
                .map(|root| create::templates(&root, Preferences::read().show_hidden, 0))
                .unwrap_or_default()
        } else {
            vec![]
        };
        let folder = Location::file(dir);
        let bookmarked =
            !dropping && picked.is_empty() && Bookmarks::read().find(&folder).is_some();
        if !picked.is_empty() {
            Starred::read().stamp(&mut picked)
        }
        Some(Self {
            request,
            folder,
            picked,
            templates,
            bookmarked,
            writable,
        })
    }

    fn drop_files(&self, app: &gtk::Application) {
        // An existing browser can own progress and undo without changing
        // its folder, selection or focus. Never borrow an elevated session.
        let host = app
            .active_window()
            .and_then(|w| drops::deck(w.upcast_ref()))
            .and_then(|d| d.active())
            .filter(|ctx| ctx.admin.borrow().is_none());
        let Some(ctx) = host.or_else(|| open_at(app, self.folder.clone(), ViewMode::Grid)) else {
            return;
        };
        if !self.writable {
            show_banner(&ctx, &crate::tr("This folder is read-only."));
            return;
        }
        if let Some(id) = self.request["drop_app"].as_str() {
            if super::super::app_drag::valid(id)
                && let Some(window) = ctx.window.upgrade()
            {
                gio::prelude::ActionGroupExt::activate_action(
                    &window,
                    "drop-app",
                    Some(&(self.folder.to_string(), id).to_variant()),
                );
            }
        } else if let Some(mode @ ("auto" | "move" | "copy" | "link")) =
            self.request["mode"].as_str()
            && let Some(uris) = self.request["uris"]
                .as_array()
                .and_then(|v| v.iter().map(|s| s.as_str().map(str::to_owned)).collect())
        {
            drops::submit(&ctx, &self.folder.to_string(), uris, mode);
        }
    }

    fn rows(&self) -> Value {
        let picked = &self.picked;
        let single = if let [entry] = picked.as_slice() {
            Some(entry)
        } else {
            None
        };
        let paste = self.writable && self.request["paste"] == true;
        let scope = popup::Scope {
            in_current: true,
            pastable: paste,
            bookmarked: self.bookmarked,
            starred: all_starred(picked),
            openable: single.is_some_and(openwith::openable),
            extracting: single
                .is_some_and(|e| !e.kind.is_dir() && extract::container_of(&e.location).is_some()),
        };
        let model = popup::compact(
            picked,
            scope,
            false,
            self.writable && create::source_folder(picked).is_some(),
        );
        links::menu(&model, picked, self.writable, paste);
        bluetooth_menu(&model, picked);
        let extra = gio::Menu::new();
        if picked.is_empty() {
            if !self.templates.is_empty() {
                let section = gio::Menu::new();
                section.append_item(&popup::submenu(
                    "New Document",
                    &create::template_menu(&self.templates),
                    "document-new-symbolic",
                ));
                model.append_section(None, &section);
            }
            if let Some(row) = popup::terminal_row(&self.folder) {
                extra.append_item(&row.item())
            }
            extra.append_item(&popup::menu_item(
                mark("Open Desktop in Files"),
                "win.desktop",
                "folder-open-symbolic",
            ));
            model.append_section(None, &extra);
            let settings = gio::Menu::new();
            settings.append_item(&popup::menu_item(
                mark("Change Wallpaper"),
                "win.appearance",
                "preferences-desktop-wallpaper-symbolic",
            ));
            settings.append_item(&popup::menu_item(
                mark("Display Settings"),
                "win.displays",
                "video-display-symbolic",
            ));
            model.append_section(None, &settings);
        } else if single.is_some() {
            extra.append_item(&popup::menu_item(
                mark("Show in Files"),
                "win.reveal",
                "folder-open-symbolic",
            ));
            model.append_section(None, &extra);
        }
        encode(model.upcast_ref(), self.writable)
    }

    fn activate(&self, app: &gtk::Application, key: &str) {
        let target = self.request["target"].as_str();
        match key {
            "terminal" => {
                if let Some(path) = target.and_then(|uri| gio::File::for_uri(uri).path()) {
                    let hold = app.hold();
                    glib::spawn_future_local(async move {
                        let _hold = hold;
                        if let Ok(Err(message)) =
                            gio::spawn_blocking(move || launch_terminal(&path)).await
                        {
                            eprintln!("{message}")
                        }
                    });
                }
                return;
            }
            "star" => {
                let mut list = Starred::read();
                for entry in &self.picked {
                    list.toggle(entry.location.clone(), SystemTime::now());
                }
                list.write();
                for ctx in living() {
                    *ctx.shared.starred.borrow_mut() = list.clone();
                    refresh_badges(&ctx)
                }
                return;
            }
            "bookmark" => {
                let mut list = Bookmarks::read();
                if list.find(&self.folder).is_some() {
                    list.remove(&self.folder);
                } else {
                    list.add(self.folder.clone(), None);
                }
                list.write();
                for ctx in living() {
                    *ctx.shared.bookmarks.borrow_mut() = list.clone();
                    repaint_places(&ctx)
                }
                return;
            }
            _ => {}
        }
        // Give dialogs, confirmations, progress and undo a real host. Never
        // change the selection under an existing Files window.
        let Some(ctx) = open_at(app, self.folder.clone(), ViewMode::Grid) else {
            return;
        };
        if key == "desktop" {
            return;
        }
        let (Some(deck), Some(view), Some(window)) =
            (ctx.deck.upgrade(), ctx.view.upgrade(), ctx.window.upgrade())
        else {
            return;
        };
        if target_folder(&ctx).as_ref() != Some(&self.folder) {
            return;
        }
        ctx.writable.set(self.writable);
        if !self.picked.is_empty() {
            view.set_listing(self.picked.clone());
            view.restore_selection(&self.picked);
            if targets(&ctx).len() != self.picked.len() {
                return;
            }
        }
        sync_ops(&ctx);
        present_initial(&deck);
        if matches!(key, "paste" | "paste-link") {
            // A Wayland client only receives the clipboard after keyboard focus.
            let name = key.to_owned();
            let slot = ctx.slot.downgrade();
            let folder = self.folder.clone();
            let run = move |window: &gtk::ApplicationWindow| {
                if let Some(ctx) = by_slot(&slot)
                    && target_folder(&ctx) == Some(folder)
                    && ctx.writable.get()
                {
                    sync_paste(&ctx);
                    gio::prelude::ActionGroupExt::activate_action(window, &name, None);
                }
            };
            if window.is_active() {
                run(&window)
            } else {
                let once = RefCell::new(Some(run));
                window.connect_is_active_notify(move |window| {
                    if window.is_active()
                        && let Some(f) = once.take()
                    {
                        f(window)
                    }
                });
            }
        } else {
            gio::prelude::ActionGroupExt::activate_action(
                &window,
                key,
                target.map(|s| s.to_variant()).as_ref(),
            );
        }
    }
}

fn encode(model: &gio::MenuModel, writable: bool) -> Value {
    let mut result = Vec::new();
    for i in 0..model.n_items() {
        let attr = |name| model.item_attribute_value(i, name, None);
        let string = |name| attr(name).and_then(|v| v.str().map(str::to_owned));
        let icon = attr("icon")
            .and_then(|v| gio::Icon::deserialize(&v))
            .and_then(|i| i.to_string())
            .map(|s| s.to_string());
        let mut row = json!({"label":string("label"),"icon":icon});
        if let Some(action) = string("action") {
            let Some(key) = action.strip_prefix("win.") else {
                continue;
            };
            if matches!(
                key,
                "move-other" | "copy-other" | "folder-split" | "desktop-shortcut"
            ) || !writable
                && matches!(
                    key,
                    "new-folder" | "rename" | "delete" | "trash" | "cut" | "extract"
                )
            {
                continue;
            }
            row["action"] = json!(key);
            row["target"] = json!(string("target"));
        } else {
            let Some((kind, child)) = ["section", "submenu"]
                .into_iter()
                .find_map(|k| model.item_link(i, k).map(|child| (k, child)))
            else {
                continue;
            };
            let items = encode(&child, writable);
            if items.as_array().is_none_or(Vec::is_empty) {
                continue;
            }
            row[kind] = items;
        }
        result.push(row);
    }
    Value::Array(result)
}

fn allowed(rows: &Value, key: &str, target: &Value) -> bool {
    rows.as_array().is_some_and(|items| {
        items.iter().any(|r| {
            r["action"] == key && &r["target"] == target
                || allowed(&r["section"], key, target)
                || allowed(&r["submenu"], key, target)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_listed_actions_with_exact_targets_are_accepted() {
        let menu = gio::Menu::new();
        let section = gio::Menu::new();
        section.append_item(&popup::menu_item(
            "Delete",
            "win.delete",
            "edit-delete-symbolic",
        ));
        section.append_item(&popup::menu_item("Copy", "win.copy", "edit-copy-symbolic"));
        section.append_item(&popup::submenu(
            "Compress",
            &create::formats(),
            "package-x-generic-symbolic",
        ));
        menu.append_section(None, &section);
        let rows = encode(menu.upcast_ref(), true);
        assert!(allowed(&rows, "compress", &json!(".zip")));
        assert!(!allowed(&rows, "compress", &json!("not-a-format")));
        assert!(allowed(&rows, "delete", &Value::Null));
        assert!(!allowed(&rows, "paste", &Value::Null));
        let readonly = encode(menu.upcast_ref(), false);
        assert!(allowed(&readonly, "copy", &Value::Null));
        assert!(!allowed(&readonly, "delete", &Value::Null));
    }
}
