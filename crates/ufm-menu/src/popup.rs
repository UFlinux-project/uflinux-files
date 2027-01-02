//! Build menu models without initializing GTK or opening a display.
use gio::prelude::*;
use std::path::Path;
use ufm_archive::Format;
use ufm_core::{Entry, Location};

/// A row of the context menu. Each one is a label and the window action it
/// activates, so the menu holds no opinion of its own about whether a command
/// applies or is even possible: the action answers that, and the menu item greys
/// out with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Open,
    OpenWith,
    NewFolder,
    Star,
    Unstar,
    Bookmark,
    Unbookmark,
    Rename,
    Trash,
    Delete,
    Copy,
    Cut,
    Paste,
    Extract,
    Properties,
}

impl Command {
    /// Every row, in the order the sections below lay them out.
    pub const ALL: [Self; 15] = [
        Self::Open,
        Self::OpenWith,
        Self::NewFolder,
        Self::Star,
        Self::Unstar,
        Self::Bookmark,
        Self::Unbookmark,
        Self::Rename,
        Self::Trash,
        Self::Delete,
        Self::Copy,
        Self::Cut,
        Self::Paste,
        Self::Extract,
        Self::Properties,
    ];

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Open => "Open",
            Self::OpenWith => "Open With\u{2026}",
            Self::NewFolder => "New Folder",
            Self::Star => crate::mark("Star"),
            Self::Unstar => crate::mark("Unstar"),
            Self::Bookmark => crate::mark("Bookmark This Folder"),
            Self::Unbookmark => crate::mark("Remove Bookmark"),
            Self::Rename => "Rename",
            Self::Trash => "Move to Trash",
            Self::Delete => "Delete Permanently",
            Self::Copy => "Copy",
            Self::Cut => crate::mark("Cut"),
            Self::Paste => crate::mark("Paste"),
            Self::Extract => crate::mark("Extract to Folder"),
            Self::Properties => "Properties",
        }
    }

    /// The window action this row activates.
    #[must_use]
    pub fn action(self) -> &'static str {
        match self {
            Self::Open => "win.open",
            Self::OpenWith => "win.open-with",
            Self::NewFolder => "win.new-folder",
            Self::Star | Self::Unstar => "win.star",
            Self::Bookmark | Self::Unbookmark => "win.bookmark",
            Self::Rename => "win.rename",
            Self::Trash => "win.trash",
            Self::Delete => "win.delete",
            Self::Copy => "win.copy",
            Self::Cut => "win.cut",
            Self::Paste => "win.paste",
            Self::Extract => "win.extract",
            Self::Properties => "win.properties",
        }
    }

    fn item(self) -> gio::MenuItem {
        let icon = match self {
            Self::Open => "document-open-symbolic",
            Self::OpenWith => "application-x-executable-symbolic",
            Self::NewFolder => "folder-new-symbolic",
            Self::Star => "non-starred-symbolic",
            Self::Unstar => "starred-symbolic",
            Self::Bookmark => "bookmark-new-symbolic",
            Self::Unbookmark => "list-remove-symbolic",
            Self::Rename => "document-edit-symbolic",
            Self::Trash => "user-trash-symbolic",
            Self::Delete => "edit-delete-symbolic",
            Self::Copy => "edit-copy-symbolic",
            Self::Cut => "edit-cut-symbolic",
            Self::Paste => "edit-paste-symbolic",
            Self::Extract => "folder-download-symbolic",
            Self::Properties => "document-properties-symbolic",
        };
        let row = menu_item(self.label(), self.action(), icon);
        if self == Self::Open {
            row.set_attribute_value("accel", Some(&"Return".to_variant()));
        }
        row
    }

    fn section(self) -> Section {
        match self {
            Self::Open | Self::OpenWith => Section::Open,
            Self::NewFolder | Self::Paste => Section::Add,
            Self::Star
            | Self::Unstar
            | Self::Bookmark
            | Self::Unbookmark
            | Self::Rename
            | Self::Trash
            | Self::Delete => Section::Change,
            Self::Copy | Self::Cut => Section::Take,
            Self::Extract | Self::Properties => Section::About,
        }
    }
}

/// The groups a menu is drawn in. GTK separates sections with a line, which is
/// how the menu says "these are different kinds of thing" without a wall of text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Section {
    Open,
    Add,
    Change,
    Take,
    About,
}

const SECTIONS: [Section; 5] = [
    Section::Open,
    Section::Add,
    Section::Change,
    Section::Take,
    Section::About,
];

/// What a menu is being opened over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    /// The folder itself, with nothing selected.
    Background,
    /// Exactly one entry.
    One,
    /// Two or more.
    Many,
}

impl Shape {
    /// The shape a menu opened over `entries` has. Empty means the background,
    /// which is a different menu rather than a one-row menu with the row missing.
    #[must_use]
    pub fn of(entries: &[Entry]) -> Self {
        match entries.len() {
            0 => Self::Background,
            1 => Self::One,
            _ => Self::Many,
        }
    }
}

/// What a menu may offer on top of what the selection allows. Both presentations
/// build one of these from the press and hand it to [`rows_for`], so the policy
/// lives in one place.
#[derive(Debug, Clone, Copy)]
pub struct Scope {
    /// The press happened in the folder the window is currently in. The
    /// folder-level rows — New Folder, Paste — act on that folder, so they are
    /// only offered when this is true; anywhere else they would name one folder
    /// and act on another.
    pub in_current: bool,
    /// The selection is something we can unpack: an archive, or the archive
    /// folder currently open.
    pub extracting: bool,
    /// Exactly one row is selected and it is something an external program could
    /// be handed. A folder is entered rather than opened, and a virtual location
    /// has no bytes to give a program, so the chooser has nothing to list. Asked
    /// of the window rather than worked out here, because the window is what knows
    /// whether the selection is one row or three.
    pub openable: bool,
    /// The clipboard has something to put into this folder. The same test the
    /// Paste action uses.
    pub pastable: bool,
    /// Every row the menu covers is already starred, so the row should say
    /// "Unstar" rather than "Star". One row rather than two is the point: a menu
    /// offering both would ask the user to guess which one takes effect. Asked of
    /// the window for the same reason as [`Scope::openable`] — the rows carry the
    /// flag, and only the window has them.
    pub starred: bool,
    /// The folder the menu is standing in is already in the sidebar, so the row
    /// should say "Remove Bookmark". Asked of the window rather than of the rows
    /// because a bookmark names a folder, not a row: the rows a menu covers live
    /// *in* the thing being bookmarked, and only the window knows what that is.
    /// Only meaningful together with [`Scope::in_current`] — anywhere else the
    /// row would name one folder and bookmark another.
    pub bookmarked: bool,
}

/// The bookmark row for a menu over a folder that is bookmarked when `bookmarked`
/// says so. The sibling of [`star_row`], and the same shape for the same reason:
/// one command that goes both ways, and the label is what says which way.
#[must_use]
fn bookmark_row(bookmarked: bool) -> Command {
    if bookmarked {
        Command::Unbookmark
    } else {
        Command::Bookmark
    }
}

/// The star row for a menu over rows that are starred when `starred` says so.
/// Always exactly one row: the command is one toggle, and the label is what says
/// which way it goes.
#[must_use]
fn star_row(starred: bool) -> Command {
    if starred {
        Command::Unstar
    } else {
        Command::Star
    }
}

/// The rows of the menu for a given selection.
///
/// A row is left out rather than greyed when the command cannot work here at all
/// — see [`Scope`].
///
/// The folder-level rows sit in the row menus too, not only over the background:
/// the folder a row lives in is implied by the row, and in a folder whose rows
/// fill the view there is no empty space left to click.
#[must_use]
pub fn rows_for(entries: &[Entry], scope: Scope) -> Vec<Command> {
    match Shape::of(entries) {
        Shape::Background => background_rows(scope),
        Shape::One => one_row(&entries[0], scope),
        Shape::Many => many_rows(scope),
    }
}

fn background_rows(scope: Scope) -> Vec<Command> {
    let mut rows = Vec::new();
    if scope.in_current {
        rows.push(Command::NewFolder);
        if scope.pastable {
            rows.push(Command::Paste);
        }
        // Over the folder itself the bookmark row is the only one here that acts
        // on what the menu is already pointing at, so it belongs. The two rows
        // above it add something to the folder; this one says something about it.
        rows.push(bookmark_row(scope.bookmarked));
    }
    rows
}

fn one_row(entry: &Entry, scope: Scope) -> Vec<Command> {
    let mut rows = Vec::new();
    if entry.navigable() {
        rows.push(Command::Open);
    }
    // The other half of the same question, and offered on the opposite condition:
    // `Open` needs something to enter, this needs bytes to hand over. A container
    // offers both — entering it and taking one program to the container itself —
    // and a plain file only this one, which is why the row above is not enough.
    if scope.openable {
        rows.push(Command::OpenWith);
    }
    if scope.in_current {
        rows.push(Command::NewFolder);
        if scope.pastable {
            rows.push(Command::Paste);
        }
    }
    // Before the destructive rows rather than after them: starring a row is the
    // lightest thing this group offers, and the row that undoes it is the same
    // row with a different label.
    rows.push(star_row(scope.starred));
    // Straight after the star, because it is the other reversible row here — and
    // because it acts on the folder the menu is standing in rather than on the
    // row, which is why it appears only when those are the same folder. A user
    // who right-clicks a row to bookmark the folder holding it is asking for the
    // same thing as one who right-clicks the empty space beside it.
    if scope.in_current {
        rows.push(bookmark_row(scope.bookmarked));
    }
    rows.extend([
        Command::Rename,
        Command::Trash,
        Command::Delete,
        Command::Copy,
        Command::Cut,
    ]);
    if scope.extracting {
        rows.push(Command::Extract);
    }
    rows.push(Command::Properties);
    rows
}

fn many_rows(scope: Scope) -> Vec<Command> {
    let mut rows = Vec::new();
    if scope.in_current {
        rows.push(Command::NewFolder);
        if scope.pastable {
            rows.push(Command::Paste);
        }
    }
    // Several rows star together and unstar together. `Scope::starred` is only
    // true when every one of them is starred, so the row cannot promise to undo
    // something it did not do to all of them.
    rows.push(star_row(scope.starred));
    // The folder is one thing however many rows are selected, so the bookmark row
    // needs no such agreement — and it stays where the single-row menu puts it,
    // because a menu whose rows move depending on how many rows are selected is a
    // menu you cannot learn.
    if scope.in_current {
        rows.push(bookmark_row(scope.bookmarked));
    }
    rows.extend([Command::Trash, Command::Delete, Command::Copy, Command::Cut]);
    if scope.extracting {
        rows.push(Command::Extract);
    }
    rows
}

/// The menu model for a set of rows: the rows grouped into their sections, with
/// empty groups left out.
#[must_use]
pub fn model(rows: &[Command]) -> gio::Menu {
    let menu = gio::Menu::new();
    for section in SECTIONS {
        let part = gio::Menu::new();
        let mut count = 0;
        for row in rows {
            if row.section() == section {
                part.append_item(&row.item());
                count += 1;
            }
        }
        if count > 0 {
            menu.append_section(None, &part);
        }
    }
    menu
}

/// One row of a menu whose commands act on a thing named at the moment the menu
/// was built rather than on whatever the selection turns out to be.
///
/// The [`Command`] enum cannot express that: it is a fixed set of labels, and the
/// whole point of the sidebar's menu is that the row says *which* bookmark to
/// rename. A target is also why the row is a struct rather than a pair — a menu
/// with no target is the common case and deserves to say so by name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuRow {
    /// What the row says.
    pub label: &'static str,
    /// The window action to activate, in GTK's `win.name` form.
    pub action: &'static str,
    /// The parameter to hand it, when it takes one.
    pub target: Option<String>,
}

impl MenuRow {
    pub fn item(&self) -> gio::MenuItem {
        let icon = match self.action {
            "win.rename-bookmark" => "document-edit-symbolic",
            "win.bookmark-up" => "go-up-symbolic",
            "win.bookmark-down" => "go-down-symbolic",
            "win.remove-bookmark" | "win.forget-share" => "list-remove-symbolic",
            "win.terminal" => "utilities-terminal-symbolic",
            "win.drive-properties" => "document-properties-symbolic",
            "win.format-volume" => "drive-harddisk-symbolic",
            "win.eject" | "win.unmount-volume" | "win.disconnect" => "media-eject-symbolic",
            "win.reconnect" => "view-refresh-symbolic",
            "win.autostart-share" => "system-run-symbolic",
            "win.place-tab" => "tab-new-symbolic",
            "win.place-split" => "view-dual-symbolic",
            _ => "document-open-symbolic",
        };
        let item = menu_item(self.label, self.action, icon);
        if let Some(target) = &self.target {
            item.set_action_and_target_value(Some(self.action), Some(&target.to_variant()));
        }
        item
    }
}

/// The menu model for rows that carry their own target: one section, in the order
/// handed over. No grouping, because these menus are four rows about one thing and
/// a separator between `Move Up` and `Move Down` would say they are different
/// kinds of command.
#[must_use]
pub fn model_for(rows: &[MenuRow]) -> gio::Menu {
    let menu = gio::Menu::new();
    let part = gio::Menu::new();
    for row in rows {
        let item = row.item();
        part.append_item(&item);
    }
    menu.append_section(None, &part);
    menu
}

pub fn terminal_row(location: &ufm_core::Location) -> Option<MenuRow> {
    let ufm_core::Location::File { path } = location else {
        return None;
    };
    path.is_absolute().then(|| MenuRow {
        label: crate::mark("Open in Terminal"),
        action: "win.terminal",
        target: Some(gio::File::for_path(path).uri().to_string()),
    })
}

pub fn menu_item(label: &str, action: &str, icon: &str) -> gio::MenuItem {
    let item = gio::MenuItem::new(Some(&crate::tr(label)), Some(action));
    item.set_icon(&gio::ThemedIcon::new(icon));
    item
}

pub fn submenu(label: &str, menu: &gio::Menu, icon: &str) -> gio::MenuItem {
    let item = gio::MenuItem::new_submenu(Some(&crate::tr(label)), menu);
    item.set_icon(&gio::ThemedIcon::new(icon));
    item
}

/// Keep the selection menu short by leaving folder commands on the background
/// and grouping less frequent operations in More Actions.
pub fn compact(entries: &[Entry], scope: Scope, trash: bool, compress: bool) -> gio::Menu {
    use Command::*;
    let menu = gio::Menu::new();
    if trash {
        if entries.is_empty() {
            menu.append_item(&menu_item(
                "Empty Trash…",
                "win.empty-trash",
                "user-trash-full-symbolic",
            ));
        } else {
            menu.append_item(&menu_item(
                "Restore",
                "win.restore-trash",
                "edit-undo-symbolic",
            ));
            menu.append_item(&Delete.item());
        }
        return menu;
    }
    let rows = rows_for(entries, scope);
    if entries.is_empty() {
        return model(&rows);
    }
    if entries.len() == 1 || rows.contains(&Extract) {
        let open = gio::Menu::new();
        if entries.len() == 1 {
            open.append_item(&Open.item());
            if rows.contains(&Open) {
                if entries[0].kind.is_dir()
                    && let Some(row) = terminal_row(&entries[0].location)
                {
                    open.append_item(&row.item());
                }
                open.append_item(&menu_item(
                    "Open in New Tab",
                    "win.folder-tab",
                    "tab-new-symbolic",
                ));
                open.append_item(&menu_item(
                    "Open in Other Pane",
                    "win.folder-split",
                    "view-dual-symbolic",
                ));
            }
        }
        for command in [OpenWith, Extract] {
            if rows.contains(&command) {
                open.append_item(&command.item());
            }
        }
        menu.append_section(None, &open);
    }

    let clipboard = gio::Menu::new();
    for command in [Cut, Copy, star_row(scope.starred)] {
        clipboard.append_item(&command.item());
    }
    menu.append_section(None, &clipboard);

    let changes = gio::Menu::new();
    for command in [Rename, Trash] {
        if rows.contains(&command) {
            changes.append_item(&command.item());
        }
    }
    let more = gio::Menu::new();
    if compress {
        more.append_item(&submenu(
            "Compress",
            &crate::create::formats(),
            "package-x-generic-symbolic",
        ));
    }
    for (label, action, icon) in [
        (
            crate::mark("Copy to Other Pane"),
            "win.copy-other",
            "edit-copy-symbolic",
        ),
        (
            crate::mark("Move to Other Pane"),
            "win.move-other",
            "go-jump-symbolic",
        ),
    ] {
        let item = menu_item(label, action, icon);
        item.set_attribute_value("hidden-when", Some(&"action-disabled".to_variant()));
        more.append_item(&item);
    }
    more.append_item(&Delete.item());
    changes.append_item(&submenu(
        "More Actions",
        &more,
        "view-more-horizontal-symbolic",
    ));
    menu.append_section(None, &changes);
    if rows.contains(&Properties) {
        let info = gio::Menu::new();
        info.append_item(&Properties.item());
        menu.append_section(None, &info);
    }
    menu
}

/// Whether `entry` is something an external program could be pointed at.
///
/// A folder is entered rather than opened, and a location that is neither a file
/// the kernel can see nor a member of an archive has no bytes to hand over. Both
/// presentations and the window's sensitivity rule ask this, so the menu row and
/// the action cannot disagree about what is on screen.
#[must_use]
pub fn openable(entry: &Entry) -> bool {
    !entry.kind.is_dir()
        && (entry.location.is_real()
            || entry
                .location
                .archive_inner()
                .is_some_and(|inner| !inner.is_empty()))
}

/// Whether `location` names a container this command can unpack, and where that
/// container is on disk.
///
/// Two shapes count. A file whose name says it is a container is the row the user
/// selected. The root of a container also counts, and names the file holding it: a
/// user who has browsed into an archive is looking straight at the thing they want
/// unpacked, and a command that refused there would be refusing at the one moment
/// it is most likely to be asked for.
///
/// Two do not. A position partway inside a container is left alone, because the
/// command unpacks a whole container and a user standing in `docs/` who asks for
/// that gets `docs/` back — the folder they are looking at is not what would
/// arrive, and a subfolder of an archive has no name the rule above could give it.
/// A container inside another container is left out for a related reason: the
/// nested one has to arrive before it can be opened, so the command would have to
/// unpack the outer file first and then say it had unpacked the inner one.
#[must_use]
pub fn container_of(location: &Location) -> Option<&Path> {
    let path = location.as_path()?;
    if location.is_archive()
        && location
            .archive_inner()
            .is_some_and(|inner| !inner.is_empty())
    {
        return None;
    }
    Format::from_name(path).is_some().then_some(path)
}
