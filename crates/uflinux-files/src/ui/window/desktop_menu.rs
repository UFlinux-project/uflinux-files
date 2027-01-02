//! Build the renderer's menus from the same models as Files. Accept commands
//! only from the active renderer, and re-evaluate the exact action and target
//! against fresh metadata before dispatch (the service may exit between calls).
use super::*;
use ufm_menu::desktop::{MENU_PATH, Selection, XML, allowed, is_renderer};

pub(in crate::ui) fn register(
    app: &adw::Application,
    connection: &gio::DBusConnection,
) -> Result<gio::RegistrationId, glib::Error> {
    let info = gio::DBusNodeInfo::for_xml(XML)?;
    let weak = app.downgrade();
    connection
        .register_object(MENU_PATH, &info.interfaces()[0])
        .method_call(move |connection, sender, _, _, _, parameters, invocation| {
            let Some(app) = weak.upgrade() else { return };
            let hold = app.hold();
            let sender = sender.map(str::to_owned);
            glib::spawn_future_local(async move {
                let _hold = hold;
                if !is_renderer(&connection, sender).await {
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
                    drop_files(&data, app.upcast_ref());
                    invocation.return_value(Some(&("[]",).to_variant()));
                    return;
                }
                let rows = data.rows();
                let reply = if let Some(action) = data.request["action"].as_str() {
                    if allowed(&rows, action, &data.request["target"]) {
                        activate(&data, app.upcast_ref(), action);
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

fn drop_files(data: &Selection, app: &gtk::Application) {
    // An existing browser can own progress and undo without changing
    // its folder, selection or focus. Never borrow an elevated session.
    let host = app
        .active_window()
        .and_then(|w| drops::deck(w.upcast_ref()))
        .and_then(|d| d.active())
        .filter(|ctx| ctx.admin.borrow().is_none());
    let Some(ctx) = host.or_else(|| open_at(app, data.folder.clone(), ViewMode::Grid)) else {
        return;
    };
    if !data.writable {
        show_banner(&ctx, &crate::tr("This folder is read-only."));
        return;
    }
    if let Some(id) = data.request["drop_app"].as_str() {
        if super::super::app_drag::valid(id)
            && let Some(window) = ctx.window.upgrade()
        {
            gio::prelude::ActionGroupExt::activate_action(
                &window,
                "drop-app",
                Some(&(data.folder.to_string(), id).to_variant()),
            );
        }
    } else if let Some(mode @ ("auto" | "move" | "copy" | "link")) = data.request["mode"].as_str()
        && let Some(uris) = data.request["uris"]
            .as_array()
            .and_then(|v| v.iter().map(|s| s.as_str().map(str::to_owned)).collect())
    {
        drops::submit(&ctx, &data.folder.to_string(), uris, mode);
    }
}

fn activate(data: &Selection, app: &gtk::Application, key: &str) {
    let target = data.request["target"].as_str();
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
            for entry in &data.picked {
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
            if list.find(&data.folder).is_some() {
                list.remove(&data.folder);
            } else {
                list.add(data.folder.clone(), None);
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
    let Some(ctx) = open_at(app, data.folder.clone(), ViewMode::Grid) else {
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
    if target_folder(&ctx).as_ref() != Some(&data.folder) {
        return;
    }
    ctx.writable.set(data.writable);
    if !data.picked.is_empty() {
        view.set_listing(data.picked.clone());
        view.restore_selection(&data.picked);
        if targets(&ctx).len() != data.picked.len() {
            return;
        }
    }
    sync_ops(&ctx);
    present_initial(&deck);
    if matches!(key, "paste" | "paste-link") {
        // A Wayland client only receives the clipboard after keyboard focus.
        let name = key.to_owned();
        let slot = ctx.slot.downgrade();
        let folder = data.folder.clone();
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
