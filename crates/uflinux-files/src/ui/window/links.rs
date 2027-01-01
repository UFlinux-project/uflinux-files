//! Link creation uses normal user credentials, even when another pane is elevated.
use super::{
    Ctx, Entry, EntryFlags, Handle, Location, VirtualDir, by_slot, clipboard, in_trash, mark,
    navigate, ops, paths, popup, show_banner, sink_for, target_folder, targets, undo,
};
use adw::prelude::*;
use std::io::{self, Write};
use std::{path::Path, rc::Rc};
use ufm_links::Target;

pub(super) fn describe(entry: &mut Entry) {
    if !entry.name.ends_with(".desktop") && !entry.flags.contains(EntryFlags::SYMLINK) {
        return;
    }
    let Some(path) = entry.location.as_path() else {
        return;
    };
    if !entry.location.is_real() {
        return;
    }
    let linked = entry.flags.contains(EntryFlags::SYMLINK);
    let app = if linked {
        ufm_links::application_link(path)
    } else if entry.kind == ufm_core::EntryKind::File
        && entry.size <= 65536
        && path.symlink_metadata().is_ok_and(|m| m.is_file())
    {
        gio::DesktopAppInfo::from_filename(path)
    } else {
        None
    };
    if let Some(app) = app {
        entry.flags.insert(EntryFlags::APPLICATION);
        entry.icon_key = app
            .icon()
            .and_then(|icon| icon.to_string())
            .map_or_else(|| "application-x-executable".into(), |s| s.to_string());
        return;
    }
    if linked {
        return;
    }
    if let Ok(Some(shortcut)) = ufm_links::read(path) {
        entry.flags.insert(EntryFlags::SHORTCUT);
        entry.icon_key = shortcut.target.icon().into();
        if let Target::Local(target) = shortcut.target {
            entry.flags.set(EntryFlags::BROKEN, !target.exists());
        }
    }
}

pub(super) fn open(ctx: &Ctx, path: &Path, reveal: bool) {
    let path = path.to_owned();
    let slot = ctx.slot.downgrade();
    glib::spawn_future_local(async move {
        let result = gio::spawn_blocking(move || {
            let app_id = if reveal {
                None
            } else {
                ufm_links::application_link(&path)
                    .and_then(|app| app.id())
                    .map(|id| id.to_string())
            };
            if app_id.is_some() {
                return Ok((Target::Local(path), false, app_id));
            }
            let target = ufm_links::resolve(&path)?;
            let dir = matches!(&target, Target::Local(path) if path.is_dir());
            Ok::<_, io::Error>((target, dir, app_id))
        })
        .await;
        let Some(ctx) = by_slot(&slot) else { return };
        if ctx.admin.borrow().is_some() {
            return;
        }
        let Ok(Ok((target, dir, app_id))) = result else {
            show_banner(
                &ctx,
                &crate::tr("The link target is unavailable or invalid."),
            );
            return;
        };
        if let Some(app_id) = app_id {
            if let Some(app) = ufm_links::installed(&app_id) {
                if let Err(e) = ufm_links::preferred(app)
                    .launch_uris_future(&[], gio::AppLaunchContext::NONE)
                    .await
                {
                    show_banner(&ctx, &e.to_string());
                }
            } else {
                show_banner(&ctx, &crate::tr("Application unavailable"));
            }
            return;
        }
        let location = match &target {
            Target::Computer => Some(Location::computer()),
            Target::Trash => Some(Location::Virtual(VirtualDir::Trash)),
            Target::Local(path) if reveal => path.parent().map(Location::file),
            Target::Local(path) if dir => Some(Location::file(path)),
            _ => None,
        };
        if let Some(location) = location {
            navigate(&ctx, location, true);
        } else if !reveal
            && let Target::Local(path) = &target
            && super::packages::is_windows_program(path)
        {
            super::packages::open_windows_program(&ctx, path);
        } else if !reveal {
            let result = if matches!(&target, Target::Local(path) if path == Path::new(ufm_links::INSTALLER))
                && Path::new("/run/uflinux-live").is_file()
            {
                gio::Subprocess::newv(&["uflinux-installer".as_ref()], gio::SubprocessFlags::NONE)
                    .map(|_| ())
                    .map_err(|e| e.message().to_string())
            } else {
                target.launch()
            };
            if let Err(message) = result {
                show_banner(&ctx, &message);
            }
        }
    });
}

fn create(folder: &Location, name: &str, target: &Target, symbolic: bool) -> io::Result<Location> {
    if !valid_name(name) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let file = if symbolic {
        name.to_owned()
    } else {
        format!("{name}.desktop")
    };
    let base = folder
        .join(&file)
        .map_err(|_| io::ErrorKind::InvalidInput)?;
    let to = ops::accept(&base, ops::exists);
    let path = to.as_path().ok_or(io::ErrorKind::InvalidInput)?;
    if symbolic {
        let Target::Local(source) = target else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        std::os::unix::fs::symlink(source, path)?;
    } else {
        let label = path.file_stem().and_then(|s| s.to_str()).unwrap_or(name);
        let mut output = std::fs::File::create_new(path)?;
        if let Err(e) = output.write_all(target.desktop_entry(label).as_bytes()) {
            let _ = std::fs::remove_file(path);
            return Err(e);
        }
    }
    Ok(to)
}

fn valid_name(name: &str) -> bool {
    !matches!(name.trim(), "" | "." | "..")
        && !name.contains('/')
        && !name.chars().any(char::is_control)
}

fn submit(handle: &Handle, folder: Location, requests: Vec<(String, Target)>, symbolic: bool) {
    let failure = crate::tr("Could not create link.");
    ops::spawn(handle, move || {
        let mut result = ops::Outcome::done("");
        let mut made = Vec::new();
        for (name, target) in requests {
            match create(&folder, &name, &target, symbolic) {
                Ok(location) => made.push(location),
                Err(e) => {
                    result = ops::Outcome::failed(format!("{failure} {name}: {e}"));
                    break;
                }
            }
        }
        if !made.is_empty() {
            result.note(&folder);
            result.undo = Some(undo::Record {
                effect: undo::Effect::Created(made),
                replaced: Vec::new(),
                stash: None,
            });
        }
        result
    });
}

pub(super) fn selected(handle: &Handle, folder: Location, entries: &[Entry], symbolic: bool) {
    let requests = entries
        .iter()
        .filter_map(|entry| {
            let source = entry.location.as_path()?;
            Some((entry.name.clone(), Target::Local(source.to_path_buf())))
        })
        .collect();
    submit(handle, folder, requests, symbolic);
}

fn dialog(window: &gtk::ApplicationWindow, handle: Handle, folder: &Path) {
    let dialog = adw::AlertDialog::new(Some(&crate::tr("New Shortcut")), None);
    let form = adw::PreferencesGroup::new();
    let field = |key| {
        let row = adw::EntryRow::builder().title(crate::tr(key)).build();
        form.add(&row);
        row
    };
    let name = field(mark("Name"));
    let target = field(mark("File, folder or web address"));
    let destination = field(mark("Destination folder"));
    destination.set_text(&folder.to_string_lossy());
    dialog.set_extra_child(Some(&form));
    dialog.add_response("cancel", &crate::tr("Cancel"));
    dialog.add_response("create", &crate::tr("Create"));
    dialog.set_response_appearance("create", adw::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("create"));
    dialog.set_close_response("cancel");
    dialog.set_response_enabled("create", false);
    for row in [&name, &target, &destination] {
        let weak = dialog.downgrade();
        let fields = [
            name.downgrade(),
            target.downgrade(),
            destination.downgrade(),
        ];
        row.connect_changed(move |_| {
            if let (Some(dialog), [Some(name), Some(target), Some(dest)]) = (
                weak.upgrade(),
                fields.each_ref().map(glib::WeakRef::upgrade),
            ) {
                dialog.set_response_enabled(
                    "create",
                    valid_name(&name.text())
                        && Target::parse(target.text().trim()).is_some()
                        && Path::new(dest.text().as_str()).is_absolute(),
                );
            }
        });
    }
    dialog.connect_response(Some("create"), move |_, _| {
        if let Some(address) = Target::parse(target.text().trim()) {
            submit(
                &handle,
                Location::file(destination.text().as_str()),
                vec![(name.text().trim().to_owned(), address)],
                false,
            );
        }
    });
    dialog.present(Some(window));
}

pub(super) fn actions(ctx: &Ctx) -> Vec<Rc<gio::SimpleAction>> {
    [
        "new-shortcut",
        "desktop-shortcut",
        "symlink",
        "paste-link",
        "link-location",
    ]
    .into_iter()
    .map(|name| {
        let action = gio::SimpleAction::new(name, None);
        let slot = ctx.slot.downgrade();
        action.connect_activate(move |_, _| {
            let Some(ctx) = by_slot(&slot) else { return };
            if in_trash(&ctx) || ctx.admin.borrow().is_some() {
                return;
            }
            let Some((window, handle)) = sink_for(&ctx) else {
                return;
            };
            let picked = targets(&ctx);
            if name == "link-location" {
                if let [entry] = picked.as_slice()
                    && let Some(path) = entry.location.as_path()
                {
                    open(&ctx, path, true);
                }
                return;
            }
            if name == "desktop-shortcut" {
                let dir = paths::desktop_dir();
                if !dir.is_absolute() || dir == paths::home() || !dir.is_dir() {
                    show_banner(&ctx, &crate::tr("The Desktop folder is unavailable."));
                    return;
                }
                selected(&handle, Location::file(dir), &picked, false);
                return;
            }
            let Some(folder) = target_folder(&ctx) else {
                return;
            };
            if !ctx.writable.get() {
                return;
            }
            match name {
                "new-shortcut" => {
                    if let Some(path) = folder.as_path() {
                        dialog(&window, handle, path);
                    }
                }
                "symlink" => selected(&handle, folder, &picked, true),
                "paste-link" => {
                    let readers = ctx.shared.readers.clone();
                    glib::spawn_future_local(async move {
                        match clipboard::read(window.clipboard(), readers).await {
                            Ok((entries, _)) => selected(&handle, folder, &entries, true),
                            Err(message) => show_banner(&ctx, &message),
                        }
                    });
                }
                _ => (),
            }
        });
        Rc::new(action)
    })
    .collect()
}

pub(super) fn menu(model: &gio::Menu, picked: &[Entry], writable: bool, paste: bool) {
    let section = gio::Menu::new();
    let add = |title, action, icon| section.append_item(&popup::menu_item(title, action, icon));
    if picked.is_empty() {
        if writable {
            add(
                mark("New Shortcut…"),
                "win.new-shortcut",
                "list-add-symbolic",
            );
        }
        if paste {
            add(
                mark("Paste as Link"),
                "win.paste-link",
                "edit-paste-symbolic",
            );
        }
    } else if picked.iter().all(|e| e.location.is_real()) {
        if let [entry] = picked
            && entry
                .flags
                .intersects(EntryFlags::SYMLINK | EntryFlags::SHORTCUT)
            && entry.icon_key != "web-browser"
        {
            add(
                mark("Open Target Location"),
                "win.link-location",
                "folder-open-symbolic",
            );
        }
        if writable {
            add(
                mark("Create Symbolic Link"),
                "win.symlink",
                "insert-link-symbolic",
            );
        }
        add(
            mark("Create Desktop Shortcut"),
            "win.desktop-shortcut",
            "user-desktop-symbolic",
        );
    }
    if section.n_items() > 0 {
        model.append_section(None, &section);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn collisions_preserve_broken_symlinks_and_shortcut_targets() {
        let dir = tempfile::tempdir().unwrap();
        let folder = Location::file(dir.path());
        let target = Target::Local(dir.path().join("missing"));
        let first = create(&folder, "a", &target, true).unwrap();
        let second = create(&folder, "a", &target, true).unwrap();
        assert_ne!(first, second);
        assert!(first.as_path().unwrap().is_symlink());
        let shortcut = create(&folder, "a", &target, false).unwrap();
        assert_eq!(
            ufm_links::read(shortcut.as_path().unwrap())
                .unwrap()
                .unwrap()
                .target,
            target
        );
        assert!(create(&folder, "../outside", &target, false).is_err());
    }
}
