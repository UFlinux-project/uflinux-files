//! What one thing is made of.
//!
//! The properties dialog is the one place the interface shows everything the
//! reader already collected and the listing has no room for: the mode bits, the
//! owner, the MIME type, the moment the file was last written. It is also the
//! only place that answers "how big is this folder", which nothing else in a
//! listing says — a folder's size column holds its item count, because a real
//! size costs a walk and a listing should not pay for one it was not asked for.
//!
//! So the dialog does pay for it, and pays the way the rest of the interface
//! does: on a worker, with the answer arriving through the window's queue (see
//! [`super::job`]) and the walk itself bounded by the caps in [`ufm_vfs::du`].
//! A folder that takes a second to count holds up nothing but its own row, which
//! reads `Counting…` until the answer lands, and closing the dialog stops the
//! walk rather than letting it run for an answer nobody will read.
//!
//! The dialog is an [`adw::Dialog`] presented over the window rather than a
//! hand-built [`gtk::Window`]: the toolkit owns the Escape handling, the split
//! between a wide sheet on a desktop and a full-height page on a narrow screen,
//! and the scrolling of a form that does not fit, none of which this file used
//! to have. One behaviour does change, because an `AdwDialog` presented over a
//! widget has no non-modal form: the folder behind is blocked until the sheet is
//! dismissed, where it used to stay clickable. Being a widget rather than a
//! window is also what keeps it off the bus entirely, which leaves the object
//! paths a test asserts against stable across whatever else opens.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use adw::prelude::*;

use ufm_core::Location;
use ufm_core::config::{format_full, format_modified};
use ufm_core::entry::{Entry, human_size};
use ufm_vfs::Cancel;
use ufm_vfs::du::{self, Tally};

use super::job::{Event, Handle};
use super::row::format_items;

/// The dialog's own state, kept off the window: the answer to a walk needs the
/// label it belongs in, and the only thing that outlives the call which built
/// the dialog is the label itself.
struct Dialog {
    id: usize,
    /// The folder the walk was started for, matched against the answer.
    path: PathBuf,
    /// The row the total belongs in.
    size: gtk::Label,
    /// Set when the dialog goes away, so the walk stops early.
    cancel: Cancel,
}

thread_local! {
    /// The dialogs currently open. A `Vec` rather than one slot: two windows
    /// can each have a dialog, and one window can have two for different files.
    static OPEN: RefCell<Vec<Dialog>> = const { RefCell::new(Vec::new()) };
    static NEXT_ID: Cell<usize> = const { Cell::new(1) };
}

/// Show the properties of `entry`.
pub fn show(
    parent: &gtk::ApplicationWindow,
    handle: &Handle,
    entry: &Entry,
    thumbs: &super::thumb::Pipeline,
    navigate: impl Fn(Location) + 'static,
) {
    let (dialog, size) = properties(entry, Some(thumbs), navigate);
    // Presenting over the window is what makes it a transient: the dialog
    // follows the window's position, hides with it, and never appears in the
    // taskbar on its own.
    dialog.present(Some(parent));

    // `build` hands back the size row only for a folder the kernel can see,
    // which is exactly the set worth walking: a file's size is already exact, an
    // archive member's is what the container says it is, and a virtual folder
    // has no path to walk.
    let Some(size) = size else { return };
    // `as_path` rather than the entry's location: inside an archive the row is a
    // position in a file, and only a `File` location has a folder to count.
    let Some(path) = entry.location.as_path().map(Path::to_path_buf) else {
        return;
    };
    let cancel = Cancel::new();
    if !start(handle, &path, &cancel) {
        size.set_label(SIZE_UNKNOWN);
        return;
    }
    let id = NEXT_ID.with(|next| {
        let id = next.get();
        next.set(id + 1);
        id
    });
    OPEN.with(|open| {
        open.borrow_mut().push(Dialog {
            id,
            path,
            size,
            cancel: cancel.clone(),
        });
    });
    // `closed` rather than a `destroy` handler: an `AdwDialog` is not destroyed
    // when it goes away, it is hidden and kept alive by whoever holds it, and a
    // dialog closed with its parent is closed without being asked first. Either
    // way the walk must stop rather than run for a label that is no longer on
    // screen, which is memory the window paid for and never used.
    dialog.connect_closed(move |_| {
        cancel.cancel();
        OPEN.with(|open| open.borrow_mut().retain(|dialog| dialog.id != id));
    });
}

/// Put a folder's total in the dialog that asked for it, if it is still open.
///
/// Called from the window's event handling. An answer with no dialog waiting is
/// the ordinary outcome of closing one quickly and is dropped, not reported.
pub fn deliver(path: &Path, tally: &Tally) {
    OPEN.with(|open| {
        for dialog in open.borrow().iter() {
            if dialog.path != path {
                continue;
            }
            dialog.size.set_label(&folder_words(tally));
            return;
        }
    });
}

/// What the size row says while the walk is running.
const COUNTING: &str = "Counting\u{2026}";

/// What it says when the walk could not be started at all.
const SIZE_UNKNOWN: &str = super::window::mark("Size unknown");

/// Start a walk. `false` means no thread could be started, which the caller
/// reports in the row rather than leaving as `Counting…` forever.
fn start(handle: &Handle, path: &Path, cancel: &Cancel) -> bool {
    let worker = handle.clone();
    let folder = path.to_path_buf();
    let flag = cancel.clone();
    // The same small stack every worker in this program gets: the walk holds a
    // `Vec` of paths and a `DirEntry` at a time, and a deep folder is bounded by
    // the depth cap in `ufm_vfs::du` rather than by the stack.
    std::thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(move || {
            let tally = du::total(&folder, &flag);
            worker.send(Event::Sized {
                path: folder,
                tally,
            });
        })
        .is_ok()
}

/// Build the dialog without presenting it, so the widget tests can read a form
/// without an application to attach it to.
///
/// The second value is the size row when it is one that a walk will rewrite —
/// that is, when `entry` is a folder the kernel can see — and `None` otherwise.
#[cfg(test)]
fn build(entry: &Entry) -> (adw::Dialog, Option<gtk::Label>) {
    properties(entry, None, |_| {})
}

fn group(page: &adw::PreferencesPage) -> Form {
    let group = adw::PreferencesGroup::new();
    page.add(&group);
    Form::new(&group)
}

fn page(nav: &adw::NavigationView, title: &str) -> (adw::NavigationPage, adw::PreferencesPage) {
    let page = adw::PreferencesPage::new();
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&adw::HeaderBar::new());
    toolbar.set_content(Some(&page));
    let child = adw::NavigationPage::new(&toolbar, title);
    nav.add(&child);
    (child, page)
}

fn properties(
    entry: &Entry,
    thumbs: Option<&super::thumb::Pipeline>,
    navigate: impl Fn(Location) + 'static,
) -> (adw::Dialog, Option<gtk::Label>) {
    let nav = adw::NavigationView::new();
    let dialog = adw::Dialog::builder()
        .title(crate::tr("Properties"))
        .content_width(460)
        .content_height(600)
        .child(&nav)
        .build();
    dialog.set_widget_name("ufm-props");
    let (_, main) = page(&nav, "Properties");
    let summary = gtk::Box::new(gtk::Orientation::Vertical, 5);
    let icon = if entry.kind.is_dir() {
        gtk::Image::from_icon_name("folder")
    } else if let Some(mime) = &entry.mime {
        gtk::Image::from_gicon(&gio::content_type_get_icon(mime))
    } else {
        gtk::Image::from_icon_name(entry.kind.icon_name())
    };
    icon.set_pixel_size(88);
    icon.set_widget_name("ufm-props-icon");
    if let Some(thumbs) = thumbs {
        thumbs.request(&icon, &super::row::Row::new(entry.clone()), 88);
    }
    summary.append(&icon);
    let text = |name: &str, value: &str, class: &str| {
        let label = gtk::Label::builder()
            .label(value)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .selectable(name != "title")
            .justify(gtk::Justification::Center)
            .build();
        label.set_widget_name(&format!("ufm-props-{name}"));
        label.add_css_class(class);
        summary.append(&label);
        label
    };
    text("title", &entry.name, "title-2");
    let kind = entry
        .mime
        .as_ref()
        .map(|mime| gio::content_type_get_description(mime).to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| entry.kind_label().to_string());
    text("kind", &kind, "dim-label");
    let live = if entry.kind.is_dir() && entry.location.is_real() {
        Some(text("size", COUNTING, "heading"))
    } else {
        text("size", &human_size(entry.size), "heading");
        None
    };
    let hero = adw::PreferencesGroup::new();
    hero.add(&summary);
    main.add(&hero);
    let mut form = group(&main);
    if let Some(path) = entry.location.as_path() {
        let target = if entry.flags.contains(ufm_core::entry::EntryFlags::SYMLINK) {
            path.read_link().ok().map(|path| path.display().to_string())
        } else {
            ufm_links::read(path)
                .ok()
                .flatten()
                .map(|link| link.target.uri())
        };
        if let Some(target) = target {
            form.add("target", &crate::tr("Link Target"), &target);
        }
    }
    if let Some(folder) = container_of(entry) {
        let row = adw::ActionRow::builder()
            .title(if entry.location.is_real() {
                crate::tr("Parent Folder")
            } else {
                crate::tr("Archive")
            })
            .build();
        let label = gtk::Label::new(Some(&folder));
        label.set_widget_name("ufm-props-location");
        label.set_selectable(true);
        label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        label.set_max_width_chars(22);
        label.set_tooltip_text(Some(&folder));
        row.add_suffix(&label);
        let copy = gtk::Button::from_icon_name("edit-copy-symbolic");
        copy.add_css_class("flat");
        copy.set_valign(gtk::Align::Center);
        copy.set_tooltip_text(Some(&crate::tr("Copy Location")));
        copy.connect_clicked(move |b| b.clipboard().set_text(&folder));
        row.add_suffix(&copy);
        if let Some(parent) = entry.location.parent() {
            let open = gtk::Button::from_icon_name("folder-open-symbolic");
            open.set_tooltip_text(Some(&crate::tr("Open Parent Folder")));
            open.set_valign(gtk::Align::Center);
            open.add_css_class("flat");
            let weak = dialog.downgrade();
            open.connect_clicked(move |_| {
                if let Some(dialog) = weak.upgrade() {
                    dialog.close();
                }
                navigate(parent.clone());
            });
            row.add_suffix(&open);
            row.set_activatable_widget(Some(&open));
        }
        form.group.add(&row);
    }
    if let Some(inner) = entry
        .location
        .archive_inner()
        .filter(|inner| !inner.is_empty())
    {
        form.add("inside", "Inside archive", inner);
    }
    if let Some(allocated) = entry
        .allocated
        .filter(|on| !entry.kind.is_dir() && *on != entry.size)
    {
        form.add("allocated", "On disk", &human_size(allocated));
    }
    if entry.kind.is_dir()
        && let Some(n) = entry.child_count
    {
        form.add("contents", "Contents", &format_items(u64::from(n)));
    }
    if let Some(mime) = entry.mime.as_deref().filter(|mime| !mime.is_empty()) {
        form.add("mime", "MIME type", mime);
    }
    let mut form = group(&main);
    for (name, key, when) in [
        ("modified", "Modified", entry.modified),
        ("accessed", "Accessed", entry.accessed),
        ("created", "Created", entry.created),
    ] {
        if let Some(when) = when {
            form.add(name, key, &moment(when));
        }
    }
    if entry.permissions().is_some() || entry.owner().is_some() || entry.group().is_some() {
        let (permissions, details) = page(&nav, "Permissions");
        let mut access = group(&details);
        let row = adw::ActionRow::builder()
            .title(crate::tr("Permissions"))
            .activatable(true)
            .build();
        if let Some(mode) = entry.permissions() {
            let label = gtk::Label::new(Some(&mode));
            label.set_widget_name("ufm-props-permissions");
            label.add_css_class("ufm-mono");
            row.add_suffix(&label);
            for (i, key) in ["Owner access", "Group access", "Others"]
                .into_iter()
                .enumerate()
            {
                if let Some(bits) = mode.get(1 + i * 3..4 + i * 3) {
                    let rights = [
                        "Read",
                        "Write",
                        if entry.kind.is_dir() {
                            "Enter"
                        } else {
                            "Execute"
                        },
                    ]
                    .into_iter()
                    .zip(bits.chars())
                    .filter_map(|(name, bit)| {
                        matches!(bit, 'r' | 'w' | 'x' | 's' | 't').then_some(name)
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                    access.add(
                        &format!("access-{i}"),
                        key,
                        if rights.is_empty() { "None" } else { &rights },
                    );
                }
            }
        }
        let mut who = group(&details);
        if let Some(owner) = entry.owner() {
            who.add("owner", "Owner", &owner);
        }
        if let Some(group) = entry.group() {
            who.add("group", "Group", &group);
        }
        row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
        let weak = nav.downgrade();
        row.connect_activated(move |_| {
            if let Some(nav) = weak.upgrade() {
                nav.push(&permissions);
            }
        });
        group(&main).group.add(&row);
    }
    (dialog, live)
}

/// The folder that holds `entry`, spelled out. A virtual location has none, and
/// an archive member is shown inside the file that holds it rather than inside
/// the archive, because the file is what a user would go looking for.
fn container_of(entry: &Entry) -> Option<String> {
    match &entry.location {
        Location::File { path } => path.parent().map(|p| p.display().to_string()),
        Location::Archive { archive, .. } => Some(archive.display().to_string()),
        Location::Virtual(_) | Location::Search(_) => None,
    }
}

/// An absolute date and a clock time, with the relative wording the listing
/// uses beside it: the first says when, the second says how long ago, and a
/// properties dialog is where both are worth the space.
fn moment(when: SystemTime) -> String {
    format!("{}  ({})", format_full(when), format_modified(when))
}

/// The size row for a folder, once the walk has answered.
///
/// The item counts come along because a total on its own invites the question
/// the walk already paid to answer, and `partial` becomes the honest words
/// rather than a number that is quietly a lower bound.
fn folder_words(tally: &Tally) -> String {
    if tally.is_empty() {
        return if tally.partial {
            crate::tr("Nothing could be read")
        } else {
            "Empty".to_string()
        };
    }
    let at_least = if tally.partial { "at least " } else { "" };
    let mut text = format!(
        "{at_least}{} in {}",
        human_size(tally.bytes),
        plural(tally.files, "file")
    );
    if tally.folders > 0 {
        text.push_str(", ");
        text.push_str(&plural(tally.folders, "folder"));
    }
    if tally.unreadable > 0 {
        text.push_str("; ");
        text.push_str(&plural(tally.unreadable, "entry"));
        text.push_str(" unreadable");
    }
    text
}

/// `3 files` / `1 file`, the same shape [`format_items`] uses.
fn plural(count: u64, noun: &str) -> String {
    if count == 1 {
        format!("1 {noun}")
    } else {
        format!("{} {noun}s", ufm_core::regional::number(count as f64, 0))
    }
}

/// The rows written so far, so each one can be added without the caller
/// counting.
struct Form {
    group: adw::PreferencesGroup,
}

impl Form {
    fn new(group: &adw::PreferencesGroup) -> Self {
        Self {
            group: group.clone(),
        }
    }

    /// One row, its value selectable so a path can be copied out of it.
    fn add(&mut self, name: &str, key: &str, text: &str) -> gtk::Label {
        self.field(name, key, text)
    }

    fn field(&mut self, name: &str, key: &str, text: &str) -> gtk::Label {
        // The key is the row's own title rather than a label of ours: an
        // `AdwActionRow` draws it, ellipsizes it and pairs it with the value
        // the way the rest of libadwaita does, which is one less widget here
        // that would need its own wrapping and alignment.
        let row = adw::ActionRow::builder().title(key).build();

        let value = gtk::Label::new(Some(text));
        value.set_widget_name(&format!("ufm-props-{name}"));
        value.set_xalign(1.0);
        value.set_hexpand(true);
        value.set_valign(gtk::Align::Center);
        value.set_selectable(true);
        value.set_wrap(text.chars().count() > 20);
        value.set_justify(gtk::Justification::Right);
        value.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        value.set_max_width_chars(28);
        row.add_suffix(&value);
        self.group.add(&row);
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ufm_core::entry::{EntryFlags, EntryKind};

    fn metadata(kind: EntryKind, name: &str) -> Entry {
        Entry {
            location: ufm_core::Location::file(PathBuf::from("/srv/data").join(name)),
            name: name.to_string(),
            kind,
            flags: EntryFlags::empty(),
            size: 2_048,
            allocated: None,
            modified: None,
            accessed: None,
            created: None,
            mode: None,
            uid: None,
            gid: None,
            mime: None,
            child_count: None,
            icon_key: "text-x-generic".to_string(),
        }
    }

    fn file() -> Entry {
        let mut entry = metadata(EntryKind::File, "notes.txt");
        entry.mime = Some("text/plain".to_string());
        entry.mode = Some(0o100_644);
        entry.uid = Some(0);
        entry.allocated = Some(4_096);
        entry
    }

    fn folder() -> Entry {
        let mut entry = metadata(EntryKind::Directory, "data");
        entry.child_count = Some(7);
        entry.mode = Some(0o040_755);
        entry
    }

    fn tally(bytes: u64, files: u64, folders: u64) -> Tally {
        Tally {
            bytes,
            files,
            folders,
            unreadable: 0,
            partial: false,
        }
    }

    #[test]
    fn a_folder_total_names_the_files_behind_it() {
        assert_eq!(
            folder_words(&tally(1024, 3, 2)),
            "1.0 kB in 3 files, 2 folders"
        );
        assert_eq!(folder_words(&tally(10, 1, 0)), "10 B in 1 file");
    }

    #[test]
    fn a_stopped_walk_says_at_least() {
        let mut walked = tally(1_024, 4, 1);
        walked.partial = true;
        assert_eq!(
            folder_words(&walked),
            "at least 1.0 kB in 4 files, 1 folder"
        );
    }

    #[test]
    fn a_walk_that_could_not_read_anything_says_that() {
        let none = Tally {
            bytes: 0,
            files: 0,
            folders: 0,
            unreadable: 3,
            partial: true,
        };
        assert_eq!(folder_words(&none), "Nothing could be read");
        assert_eq!(folder_words(&Tally::default()), "Empty");
    }

    #[test]
    fn unreadable_corners_are_reported_alongside_a_total() {
        let mut walked = tally(1_024, 2, 0);
        walked.unreadable = 1;
        assert_eq!(
            folder_words(&walked),
            "1.0 kB in 2 files; 1 entry unreadable"
        );
    }

    #[test]
    fn one_is_spelled_out_and_the_rest_take_an_s() {
        assert_eq!(plural(1, "file"), "1 file");
        assert_eq!(plural(2, "file"), "2 files");
        assert_eq!(plural(0, "folder"), "0 folders");
    }

    #[test]
    fn an_archive_member_is_located_in_the_file_that_holds_it() {
        let mut entry = metadata(EntryKind::File, "inner.txt");
        entry.location = Location::archive(PathBuf::from("/srv/pack.zip"), &["dir", "inner.txt"])
            .expect("a member inside an archive");
        assert_eq!(container_of(&entry).as_deref(), Some("/srv/pack.zip"));
        assert_eq!(
            entry.location.archive_inner().filter(|i| !i.is_empty()),
            Some("dir/inner.txt")
        );
    }

    #[test]
    fn a_virtual_location_has_no_folder_to_show() {
        let mut entry = metadata(EntryKind::Directory, "Computer");
        entry.location = Location::computer();
        assert_eq!(container_of(&entry), None);
    }

    #[test]
    fn a_moment_gives_both_the_clock_and_the_calendar() {
        let text = moment(SystemTime::UNIX_EPOCH);
        assert!(text.starts_with("1970-01-01 00:00"), "{text}");
        // The relative half is the listing's own wording, which becomes a plain
        // date once a moment is far enough back that "45 days ago" stops being
        // useful — so the recent one is what proves the second half is there.
        let recent = moment(SystemTime::now() - std::time::Duration::from_secs(7_200));
        assert!(recent.contains("2 hours ago"), "{recent}");
    }

    #[test]
    fn a_dialog_for_a_file_reports_its_size_without_a_walk() {
        crate::ui::tk::ui(|| {
            let (dialog, live) = build(&file());
            let window = dialog.child().expect("the dialog's body");
            assert!(live.is_none(), "a file's size is already exact");
            let size = find(&window, "ufm-props-size").expect("a size row");
            assert_eq!(size.downcast_ref::<gtk::Label>().unwrap().text(), "2.0 kB");
            let allocated = find(&window, "ufm-props-allocated").expect("an on-disk row");
            assert_eq!(
                allocated.downcast_ref::<gtk::Label>().unwrap().text(),
                "4.1 kB"
            );
            let permissions = find(&window, "ufm-props-permissions").expect("a mode row");
            let permissions = permissions.downcast_ref::<gtk::Label>().unwrap();
            assert_eq!(permissions.text(), "-rw-r--r--");
            assert!(
                permissions.has_css_class("ufm-mono"),
                "a mode string is only readable in a fixed-width font"
            );
            assert!(
                find(&window, "ufm-props-contents").is_none(),
                "a file has no contents row"
            );
        });
    }

    #[test]
    fn a_dialog_for_a_folder_counts_until_the_answer_arrives() {
        crate::ui::tk::ui(|| {
            let (dialog, live) = build(&folder());
            let window = dialog.child().expect("the dialog's body");
            let live = live.expect("a folder needs a walk");
            assert_eq!(live.text(), COUNTING);
            let contents = find(&window, "ufm-props-contents").expect("a contents row");
            assert_eq!(
                contents.downcast_ref::<gtk::Label>().unwrap().text(),
                "7 items",
                "the count the listing already had is shown at once"
            );
        });
    }

    #[test]
    fn an_answer_rewrites_the_row_of_the_dialog_that_asked() {
        crate::ui::tk::ui(|| {
            let (_, live) = build(&folder());
            let live = live.expect("a folder needs a walk");
            let path = PathBuf::from("/srv/data");
            OPEN.with(|open| {
                open.borrow_mut().push(Dialog {
                    id: NEXT_ID.with(|n| {
                        let id = n.get();
                        n.set(id + 1);
                        id
                    }),
                    path: path.clone(),
                    size: live.clone(),
                    cancel: Cancel::new(),
                });
            });
            deliver(&path, &tally(3_072, 5, 1));
            assert_eq!(live.text(), "3.1 kB in 5 files, 1 folder");
            // An answer for a folder nobody asked about leaves the row alone —
            // this is what dropping the reply to a closed dialog looks like.
            deliver(Path::new("/elsewhere"), &tally(1, 1, 0));
            assert_eq!(live.text(), "3.1 kB in 5 files, 1 folder");
            OPEN.with(|open| open.borrow_mut().clear());
        });
    }

    #[test]
    fn a_dialog_says_what_a_thing_is_and_where_it_lives() {
        crate::ui::tk::ui(|| {
            let (dialog, _) = build(&file());
            let window = dialog.child().expect("the dialog's body");
            for (name, expected) in [
                ("ufm-props-title", "notes.txt"),
                ("ufm-props-location", "/srv/data"),
                ("ufm-props-mime", "text/plain"),
            ] {
                let label = find(&window, name).unwrap_or_else(|| panic!("a {name} row"));
                assert_eq!(
                    label.downcast_ref::<gtk::Label>().unwrap().text(),
                    expected,
                    "{name}"
                );
            }
        });
    }

    #[test]
    fn a_form_without_mode_bits_omits_the_rows_it_cannot_fill() {
        crate::ui::tk::ui(|| {
            let (dialog, _) = build(&metadata(EntryKind::File, "bare"));
            let window = dialog.child().expect("the dialog's body");
            for name in [
                "ufm-props-permissions",
                "ufm-props-owner",
                "ufm-props-group",
                "ufm-props-modified",
                "ufm-props-mime",
            ] {
                assert!(find(&window, name).is_none(), "{name} has nothing to say");
            }
        });
    }

    /// Pull one named widget out of a dialog body, the way the other widget
    /// tests do. The body rather than the dialog itself: an `AdwDialog` keeps
    /// its child behind its own layout until it is presented, and a test has no
    /// window to present it in.
    fn find<W: IsA<gtk::Widget>>(root: &W, name: &str) -> Option<gtk::Widget> {
        let root: &gtk::Widget = root.as_ref();
        for child in root.observe_children().snapshot() {
            let Ok(widget) = child.downcast::<gtk::Widget>() else {
                continue;
            };
            if widget.widget_name() == name {
                return Some(widget);
            }
            if let Some(deeper) = find(&widget, name) {
                return Some(deeper);
            }
        }
        None
    }
}
