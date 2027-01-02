use std::fs::{File, Metadata, OpenOptions, Permissions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::process::Command;

use super::{Ctx, by_slot, drops, show_banner};
use adw::prelude::*;
use gio::prelude::FileExt as _;
use gtk::gdk::{self, DragAction};
use std::path::{Path, PathBuf};

pub(super) fn is_windows_program(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe") || ext.eq_ignore_ascii_case("msi"))
}

/// Forward the local GFile intact. Store prompts for Bridge and retains the
/// selected file only in memory until the installation has succeeded.
pub(super) fn open_windows_program(ctx: &Ctx, path: &Path) {
    if ctx.admin.borrow().is_some() || !path.is_absolute() {
        return;
    }
    let Some(handler) = gio::DesktopAppInfo::new("org.uflinux.Bridge.Advisor.desktop")
        .or_else(|| gio::DesktopAppInfo::new("org.uflinux.Bridge.desktop"))
    else {
        launch_store(ctx, &[path.to_owned()]);
        return;
    };
    let Some(window) = ctx.window.upgrade() else {
        return;
    };
    let context = WidgetExt::display(&window).app_launch_context();
    if let Err(error) =
        ufm_links::preferred(handler).launch(&[gio::File::for_path(path)], Some(&context))
    {
        show_banner(ctx, &error.to_string());
    }
}

pub(super) fn is_appimage(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("appimage"))
}

fn package_paths(value: &glib::Value) -> Option<Vec<PathBuf>> {
    let files = value.get::<gdk::FileList>().ok()?.files();
    if files.is_empty() {
        return None;
    }
    files
        .iter()
        .map(|file| {
            let path = drops::local(&file.uri()).ok()?;
            let ext = path.extension()?;
            ["apk", "flatpak", "flatpakref", "appimage"]
                .iter()
                .any(|suffix| ext.eq_ignore_ascii_case(suffix))
                .then_some(path)
        })
        .collect()
}

fn launch_store(ctx: &Ctx, paths: &[PathBuf]) {
    let Some(window) = ctx.window.upgrade() else {
        return;
    };
    let result = gio::DesktopAppInfo::new("org.uflinux.Software.desktop")
        .ok_or_else(|| crate::tr("UFlinux Store is unavailable"))
        .and_then(|store| {
            let files: Vec<_> = paths.iter().map(gio::File::for_path).collect();
            ufm_links::preferred(store)
                .launch(
                    &files,
                    Some(&WidgetExt::display(&window).app_launch_context()),
                )
                .map_err(|error| error.to_string())
        });
    if let Err(message) = result {
        show_banner(ctx, &message);
    }
}

fn receive(ctx: &Ctx, value: &glib::Value) -> bool {
    let Some(paths) = package_paths(value).filter(|_| ctx.admin.borrow().is_none()) else {
        return false;
    };
    let slot = ctx.slot.downgrade();
    glib::spawn_future_local(async move {
        let paths =
            gio::spawn_blocking(move || paths.iter().all(|path| path.is_file()).then_some(paths))
                .await;
        let Some(ctx) = by_slot(&slot) else { return };
        match paths {
            Ok(Some(paths)) => launch_store(&ctx, &paths),
            _ => show_banner(&ctx, &crate::tr("Choose regular installation files.")),
        }
    });
    true
}

pub(in crate::ui) fn sidebar_feedback(
    widget: &impl IsA<gtk::Widget>,
    value: Option<&glib::Value>,
) -> DragAction {
    if value.is_some_and(|value| package_paths(value).is_none()) {
        return DragAction::empty();
    }
    drops::package_copy(widget)
}

pub(in crate::ui) fn sidebar_receive(widget: &impl IsA<gtk::Widget>, value: &glib::Value) -> bool {
    !sidebar_feedback(widget, Some(value)).is_empty()
        && drops::deck(widget.as_ref())
            .and_then(|deck| deck.active())
            .is_some_and(|ctx| receive(&ctx, value))
}

pub(super) fn attach(widget: &impl IsA<gtk::Widget>, slot: &gtk::Box) {
    let target = gtk::DropTarget::new(gdk::FileList::static_type(), DragAction::COPY);
    target.set_preload(true);
    let action = |target: &gtk::DropTarget, _, _| {
        if target
            .value()
            .is_none_or(|value| package_paths(&value).is_some())
        {
            DragAction::COPY
        } else {
            DragAction::empty()
        }
    };
    target.connect_enter(action);
    target.connect_motion(action);
    let slot = slot.downgrade();
    target
        .connect_drop(move |_, value, _, _| by_slot(&slot).is_some_and(|ctx| receive(&ctx, value)));
    widget.add_controller(target);
}

struct AppImage {
    file: File,
    metadata: Metadata,
    path: PathBuf,
}

impl AppImage {
    fn inspect(path: PathBuf) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)?;
        let metadata = file.metadata()?;
        let mut header = [0; 64];
        if !metadata.is_file()
            || metadata.mode() & 0o6000 != 0
            || file.read_exact_at(&mut header, 0).is_err()
            || &header[..6] != b"\x7fELF\x02\x01"
            || &header[8..11] != b"AI\x02"
        {
            return Err(io::Error::other(crate::tr("Choose a Type 2 AppImage.")));
        }
        let machine = u16::from_le_bytes([header[18], header[19]]);
        if !matches!(
            (std::env::consts::ARCH, machine),
            ("x86_64", 62) | ("aarch64", 183) | ("powerpc64", 21) | ("riscv64", 243)
        ) {
            return Err(io::Error::other(crate::tr(
                "This AppImage is built for a different architecture.",
            )));
        }
        Ok(Self {
            file,
            metadata,
            path,
        })
    }

    fn check(&self) -> io::Result<Metadata> {
        let metadata = self.path.symlink_metadata()?;
        let original = &self.metadata;
        if !metadata.is_file()
            || (metadata.dev(), metadata.ino()) != (original.dev(), original.ino())
            || metadata.len() != original.len()
            || metadata.modified()? != original.modified()?
            || (metadata.ctime(), metadata.ctime_nsec())
                != (original.ctime(), original.ctime_nsec())
            || metadata.mode() & 0o6000 != 0
        {
            return Err(io::Error::other(crate::tr(
                "The AppImage changed. Open it again.",
            )));
        }
        Ok(metadata)
    }

    fn run(self, add_execute: bool) -> io::Result<std::process::Child> {
        let metadata = self.check()?;
        if add_execute && metadata.mode() & 0o100 == 0 {
            self.file
                .set_permissions(Permissions::from_mode(metadata.mode() | 0o100))?;
        }
        // Keep the opened ELF pinned until exec; the original path remains argv[0].
        Command::new(format!("/proc/self/fd/{}", self.file.as_raw_fd()))
            .arg0(&self.path)
            .current_dir(self.path.parent().unwrap_or(Path::new("/")))
            .spawn()
    }
}

fn open_error(ctx: &Ctx, name: &str, error: impl std::fmt::Display) {
    show_banner(
        ctx,
        &crate::tr("Cannot open {name}: {error}")
            .replace("{name}", name)
            .replace("{error}", &error.to_string()),
    );
}

pub(super) fn open_appimage(ctx: &Ctx, path: &Path, name: &str) {
    let slot = ctx.slot.downgrade();
    let path = path.to_owned();
    let name = name.to_owned();
    glib::spawn_future_local(async move {
        let result = gio::spawn_blocking(move || AppImage::inspect(path)).await;
        let Some(ctx) = by_slot(&slot) else { return };
        let image = match result {
            Ok(Ok(image)) => image,
            Ok(Err(error)) => return open_error(&ctx, &name, error),
            Err(_) => return open_error(&ctx, &name, crate::tr("Could not read the AppImage.")),
        };
        if image.metadata.mode() & 0o111 != 0 {
            run(slot, image, name, false);
            return;
        }
        let Some(window) = ctx.window.upgrade() else {
            return;
        };
        let dialog = adw::AlertDialog::new(
            Some(&crate::tr("Open {name}?").replace("{name}", &name)),
            Some(&crate::tr(
                "Run this AppImage from its current location, or review it in UFlinux Store.",
            )),
        );
        dialog.add_response("run", &crate::tr("Run"));
        dialog.add_response("install", &crate::tr("Install"));
        dialog.set_close_response("cancel");
        let image = std::cell::RefCell::new(Some(image));
        dialog.connect_response(None, move |_, response| {
            let (Some(ctx), Some(image)) = (by_slot(&slot), image.take()) else {
                return;
            };
            if ctx.admin.borrow().is_some() {
                return;
            }
            match response {
                "run" => run(slot.clone(), image, name.clone(), true),
                "install" => {
                    if let Err(error) = image.check() {
                        open_error(&ctx, &name, error);
                    } else {
                        launch_store(&ctx, &[image.path]);
                    }
                }
                _ => {}
            }
        });
        dialog.present(Some(&window));
    });
}

fn run(slot: glib::WeakRef<gtk::Box>, image: AppImage, name: String, add_execute: bool) {
    glib::spawn_future_local(async move {
        match gio::spawn_blocking(move || image.run(add_execute)).await {
            Ok(Ok(child)) => {
                glib::child_watch_add_local(glib::Pid(child.id() as i32), move |_, status| {
                    if status != 0
                        && let Some(ctx) = by_slot(&slot)
                    {
                        open_error(&ctx, &name, crate::tr("The AppImage exited with an error."));
                    }
                });
            }
            Ok(Err(error)) => {
                if let Some(ctx) = by_slot(&slot) {
                    open_error(&ctx, &name, error);
                }
            }
            Err(_) => {
                if let Some(ctx) = by_slot(&slot) {
                    open_error(&ctx, &name, crate::tr("Could not start the AppImage."));
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bridge_opens_only_windows_programs() {
        for name in [
            "setup.exe",
            "-install me.ExE",
            "файл.EXE",
            "file.msi",
            "nový soubor.MsI",
        ] {
            assert!(is_windows_program(Path::new(name)));
        }
        for name in [
            "app.exe.zip",
            "README",
            "dir.exe/file",
            "file.msi.zip",
            "file.msix",
        ] {
            assert!(!is_windows_program(Path::new(name)));
        }
    }
    use std::fs;

    #[test]
    fn package_batches_require_supported_local_files() {
        let paths = [
            "/tmp/a APK.APK",
            "/tmp/b.flatpakref",
            "/tmp/c.FLATPAK",
            "/tmp/d.AppImage",
        ];
        let mut files: Vec<_> = paths.iter().map(gio::File::for_path).collect();
        let payload = |files: &[gio::File]| gdk::FileList::from_array(files).to_value();
        assert_eq!(
            package_paths(&payload(&files)).unwrap(),
            paths.map(PathBuf::from)
        );
        files.push(gio::File::for_path("/tmp/notes.txt"));
        assert!(package_paths(&payload(&files)).is_none());
        assert!(
            package_paths(&payload(&[gio::File::for_uri("smb://nas/share/app.apk")])).is_none()
        );
    }

    #[test]
    fn run_adds_owner_execute_and_rejects_replaced_images() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Test image.AppImage");
        let mut header = [0; 64];
        header[..6].copy_from_slice(b"\x7fELF\x02\x01");
        header[8..11].copy_from_slice(b"AI\x02");
        let machine: u16 = match std::env::consts::ARCH {
            "x86_64" => 62,
            "aarch64" => 183,
            "powerpc64" => 21,
            "riscv64" => 243,
            _ => return,
        };
        header[18..20].copy_from_slice(&machine.to_le_bytes());
        fs::write(&path, header).unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();
        let image = AppImage::inspect(path.clone()).unwrap();
        assert_eq!(image.metadata.mode() & 0o777, 0o644);
        fs::rename(&path, dir.path().join("original")).unwrap();
        fs::write(&path, header).unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();
        assert!(image.run(true).is_err());
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o644);
        // The header-only fixture cannot be executed. The permission change
        // still needs to preserve the original read/write bits.
        assert!(AppImage::inspect(path.clone()).unwrap().run(true).is_err());
        assert_eq!(fs::metadata(path).unwrap().mode() & 0o777, 0o744);
    }
}
