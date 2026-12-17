# UFLinux Files

When Bluetooth is enabled on UFLinux, select up to 64 local files and choose **Send via Bluetooth**. Settings opens a paired-device chooser and manages the transfer.

A file manager for [UFLinux](https://github.com/UFlinux-project/uflinux): GTK4 on
libadwaita, written in Rust, laid out like GNOME Nautilus and modelled on the
`nautilus-my-computer` view for everything that is not a folder.

It browses directories, archives and mounted network shares through one path
model, indexes filenames and application entries with Tantivy, and provides the
desktop icon model that `uflinux-desktop` draws.

    uflinux-files                        # open the Computer overview
    uflinux-files ~/Documents            # open a window at a folder
    uflinux-files computer://            # open the Computer overview explicitly
    uflinux-files --sweep-mounts         # clean up after an unclean shutdown
    uflinux-files --connect-at-login     # mount the shares marked connect at login

Desktop icons are served by a separate program, `uflinux-files-provider`, which holds
the model over D-Bus and never opens a window.

## Volumes and protected files

Open Computer to mount a local volume. Files asks UDisks to mount it and
shows the returned directory in the sidebar. Network keeps saved shares even
while they are disconnected. For legacy NFS locking, the mount helper starts
rpcbind and rpc.statd on demand.

Choose **Enter Administrator Mode** from the window menu and authenticate.
A red header marks the focused administrator tab. Its own file list lets you
browse local directories, create, copy, move, rename and permanently delete
files or folders. Open a UTF-8 text file up to 1 MiB to edit it in place.
Copy and move require the full destination path and never replace an existing
item. Symbolic links and special files are excluded from this view.

Each authenticated tab owns a separate helper process. Other tabs, external
applications and terminals keep your normal permissions. Choose **Exit** or
close the tab to end its access. Reopening a closed tab requires fresh
authentication.

## What it does

- **Three views** of the same folder: icon grid, list with columns, and macOS
  Miller columns. Each window keeps its view mode until it closes. Sort order is remembered per
  folder.
- **Computer** shows Preferred Folders and local volumes. The grid and folder
  views use bundled Papirus artwork for XDG folders, with symbolic icons in
  the sidebar. Right-click a folder or its background and choose **Open in
  Terminal** to start Ptyxis there. Device discovery runs off the UI thread.
- **Tabs and windows**. Files opens on Computer by default. Ctrl+T opens the
  current location in a new tab. Ctrl+W closes the active tab and closes the
  window when it was the last tab. Ctrl+Shift+T restores a closed tab with its
  navigation history. Ctrl+Shift+O opens the searchable tab overview.
- **Two panes**. Right-click a second tab and choose **Show Beside Current Tab**.
  F3 pairs the current tab with the most recently used alternative, creating
  a tab when needed. F6 changes focus. Selecting a third tab shows it alone.
  Selecting either paired tab brings the pair back. F3 separates the tabs.
  A narrow window temporarily shows just the focused pane.
- **Stars**. Ctrl+Shift+S puts a star on the selected rows and takes it off the ones
  that already have one. The list is a file, not an extended attribute — nothing
  on disk says a row was starred — so the badge on an icon is drawn from it and
  `starred://` is assembled from it, most recent first. A star whose folder is
  deleted goes with it; one whose share is simply unmounted is listed as
  unavailable rather than dropped.
- **Trash and Restore**: `trash://` shows deleted items from the home trash and
  supported trash folders on mounted volumes. Restore recreates missing parent
  folders and keeps an existing original by choosing a numbered name. Empty Trash
  and permanent deletion require confirmation. A failed Move to Trash leaves the
  source intact.
- **Desktop clipboard and drops**: file copy/cut uses the desktop clipboard, so it
  works across windows and compatible file applications. Cut items are marked and
  completed moves clear their pending clipboard entries. Drop onto folders, panes,
  breadcrumbs, sidebar locations, tabs or the desktop. Files move on the same
  filesystem and copy across filesystems. Hold Ctrl to copy, Shift to move or
  Ctrl+Shift to create symbolic links. Drop onto Trash to move items to Trash.
  Pause over a folder or tab to open it. Cancel to return to the original view.
  On the desktop, dropping onto empty space rearranges the selected icons.
- **Sidebar bookmarks**: `<Ctrl>D` puts the folder the window is standing in in the
  sidebar, and takes it out again if it is already there. Bookmarks are spliced into
  the Folders group rather than listed below the system rows, so the sidebar says
  `Folders` once. Right-clicking a bookmark renames it, moves it up or down the
  list, or takes it out — one of the two sidebar rows with a menu of its own, because
  it is one of the two that is not derived from something else.
- **Archives as folders**: zip, tar and its codecs, and 7z open like a directory
  and unpack with `<Ctrl>E` into a folder named after them. Read-only browsing
  plus extract; no write-back.
- **Network shares as folders**: SMB, NFS, SFTP, WebDAV and FTP are *mounted*
  rather than spoken, under `$XDG_RUNTIME_DIR/ufm`, so every view, thumbnail and
  file operation works on them. Right-click a share to disconnect, reconnect
  or forget it. Disconnect keeps the saved row and login for Reconnect. Forget
  removes both. Every manual NFS or SMB connection asks for your local account
  password through UFlinux Desktop. Saved SMB credentials are separate.
  Disconnecting your managed share needs no extra password. Login skips
  connections that need approval. Use Network to reconnect them.
- **Search** over filenames, metadata and application entries, served by a
  D-Bus-activated indexer that exits when it has been idle. The same interface
  is what a start menu will use instead of its own application catalog.
- **File operations**: copy, cut and paste, rename, new folder, trash and
  delete, on `<Ctrl>C`/`<Ctrl>X`/`<Ctrl>V`, `F2`, `<Ctrl><Shift>N`, `Delete`
  and `<Shift>Delete`. Each one runs on a worker and reports when it is done,
  so a large folder never freezes the window; a paste that cannot place one row
  skips that row with a reason instead of abandoning the rest. Pasting onto a
  name the folder already has asks rather than guessing, showing both rows and
  offering replace, rename or skip for the whole batch; replacing a folder merges
  into the one already there.
- **One undo, and an honest one**: `<Ctrl>Z` puts the last operation back — a row
  out of the trash and back where it came from, a rename back to the name it had, a
  new folder taken away again. The trash is read from the freedesktop layout rather
  than through `GVfs`, so it works on a minimal install; a file a paste replaced is
  kept in a stash until the window forgets it, and a folder a paste merged into is
  named in the banner rather than quietly lost. One operation deep rather than a
  stack, because a record that no longer matches the disk is worse than none.
- **Desktop icons**: this program owns the model — what is on the desktop, where
  each icon sits, what happens when one is double-clicked — and
  `uflinux-desktop` draws it, so there is no second full-screen GTK process. Where
  no shell is drawing one, `uflinux-files --desktop-icons` draws the grid itself,
  behind the `desktop-icons` feature; a build without it refuses the flag by name.
- **Live folders**: the folder on screen and the columns beside it are watched, so
  a file saved in an editor, a download that finished, or a folder deleted from a
  terminal appears without reloading. Watching is capped at what a window can see,
  and a window whose watches the kernel refused simply behaves the way it did
  before: it updates when asked to.
- **Back is instant**: the last 64 folders are kept in memory, so revisiting one
  repaints instead of walking the directory again — the same path a mounted share
  would otherwise pay a round trip for. Whatever changes a folder drops its entry,
  which is why watching and caching are the same feature seen from two sides.
- **File previews** in the main menu enables local image previews, video frames,
  PDF first pages, embedded audio covers and embedded OpenDocument and Microsoft
  Office previews. Files uses one bounded background queue per window and the
  thumbnail cache. FFmpeg, pdftoppm and unzip run only when needed. Missing
  previews fall back to file icons. Network and administrator locations skip
  automatic thumbnail generation.
- **View and sort** has a stepped icon size control. Use Ctrl+scroll or Ctrl++
  and Ctrl+− to zoom, and Ctrl+0 to reset the current view. Grid, list and
  columns remember sizes independently.
- **Show file extensions** in the main menu defaults to off. Executables,
  unknown types, dotfiles, suspicious double extensions and conflicting labels
  keep their full names. Rename and Properties always use the complete name.
- **Properties** on `<Alt>Return`: what a thing is, where it lives, when it
  changed, its mode bits, owner and group — every row drawn from what the listing
  already holds, so the dialog appears at once. A folder's total is the one fact
  that has to be counted, so it says it is counting and the number arrives when a
  bounded walk finishes on a worker; a walk that stopped early says *at least*
  rather than stating a total it did not finish computing.
- **A right-click menu that says what this folder allows**: the rows are built from
  the selection and from where the click landed, so `Extract` appears only over
  something unpackable and `Paste` only when the clipboard has something for this
  folder. Each row activates the window's own action, which is why it is sensitive
  exactly where the header menu and the keyboard are; `Menu` and `<Shift>F10` open
  the same menu over the focused row.
- **New documents and archives**: right-click a folder background to create a
  document from an XDG template. Select files or folders with the same parent
  and use Compress to create a ZIP, 7z, RAR or tar archive beside them. RAR
  creation requires the separately installed `rar` command.
- **Open With…**: the list of programs is the desktop database's, not a second list
  kept here, so the chooser cannot disagree with what the system believes about a
  file — and a type nothing is registered for is named out loud rather than answered
  with an empty dialog. It works on a member of an archive too: the one member is
  written out to a cache that forgets what is a week old, and the program is handed
  that.
- **Live preview**. Space toggles the inspector. Turn on **Automatic Preview**
  in the three-dot menu to show it on selection when there is room. Automatic
  preview starts off. You can also use Space to open an overlay
  in narrow windows. The picker shares this setting. Ctrl+Space expands a selection and the arrow keys move between
  files. Pictures and text load after selection settles. A folder shows a
  short sample of visible names. Selecting several items shows the count and
  total file size. Audio and video start on Play.
- **File operations** appear in the header as a pie showing combined byte progress.
  Open it to pause, resume or cancel individual jobs. Select an operation to see
  its speed graph, current file, folders and estimated time remaining. Closing
  the details window or the browser keeps the operation running. Reopen Files
  to manage it again.
- **The XDG file picker** shares the adaptive sidebar, Computer page, grid and
  list views, thumbnails and inspector. Use Ctrl+L for a location, Ctrl+F to
  filter names, Space to preview and Ctrl+Space to expand a preview. Recent
  and Starred link to real files. Mounted drives and connected shares are
  available through their filesystem paths. Each request has its own view
  and selection, with the requesting app’s filters and save options.

## Layout

| Path | What it is |
| --- | --- |
| `crates/ufm-core` | Location model, entry metadata, sorting, config, well-known paths |
| `crates/ufm-vfs` | `DirReader`, the local reader, directory cache, cancellation, inotify watcher |
| `crates/ufm-archive` | Archive table of contents, per-format readers, extraction |
| `crates/ufm-mount` | Mount table, per-protocol mount plans, credential store, stale-mount sweep |
| `crates/ufm-index` | Tantivy schema, writer, crawler, query builder, `.desktop` parser |
| `crates/ufm-search` | The `org.uflinux.Search1` wire format, index config, `Exec` expansion |
| `crates/ufm-desktop-ipc` | The `org.uflinux.FileManager.Desktop1` protocol and desktop model |
| `crates/uflinux-files-mount` | Polkit helper for mounts and authenticated file operations |
| `crates/ufm-thumb` | The thumbnail cache: key, freshness rule, decode. GLib and GdkPixbuf, no GTK |
| `crates/uflinux-files` | The GTK4 UI and the mount runner |
| `crates/uflinux-files-provider` | The desktop-icons provider: GLib and GIO, no GTK |
| `crates/uflinux-searchd` | The indexer daemon |
| `data/` | Desktop entry, icon, D-Bus activation, polkit policy and rules |
| `aports/uflinux-files/` | Alpine package recipe |
| `docs/` | Architecture, mounts, indexer, desktop integration, memory budget, validation |

Everything above `uflinux-files-mount` is pure Rust with no GLib in sight, which is
what lets it be built and tested anywhere; the three binaries and `ufm-thumb` are
where GLib enters, and only the file manager links GTK. The mount helper is a binary
and still pure Rust on purpose: it runs as root, so a small dependency graph is a
security property rather than a preference. The provider and `ufm-thumb` link GLib and
nothing above it, which is a memory property rather than a preference — see
[memory-budget.md](docs/memory-budget.md).

## Building

The workspace needs Rust 1.88 or newer. The library crates and the mount helper are
default members and build anywhere:

    cargo test
    cargo build --release

The two GLib binaries are not default members, so they need GTK 4.12 and GLib
development files (`gtk4.0-dev`, `gtk4-layer-shell-dev`, `glib-dev`, `gdk-pixbuf-dev`
on Alpine) and are built by the package recipe. The file manager additionally needs
libadwaita development files (`libadwaita-dev`), and its window is built against
libadwaita 1.9, which means a GNOME 50 desktop: 1.9 is the release that GNOME 50
ships, and it is the version whose split view, banner and view stack the window uses.
Alpine 3.25 supplies both.

    cargo build --release --workspace

Alpine packages on `x86_64` and `aarch64` build all four executables with PGO and
BOLT through `cargo-pgo` 0.3.0. Each architecture needs a native worker: the
build trains the instrumented GUI under a private D-Bus session and headless
pila, then checks the final rewritten executable before packaging it. The
provider and search daemon train through private D-Bus sessions. The mount
helper trains validation and safe no-op unmounts as an ordinary user, without
performing real mounts.
Other architectures also keep the ordinary release build.

Build and install `aports/llvm23-bolt` in the SDK repository first. It provides
LLVM BOLT and its instrumentation runtime, built against Alpine 3.25's LLVM
23.1.6. The main recipe installs its remaining build dependencies and installs
pinned `cargo-pgo` during `prepare()`. `llvm-profdata` must match rustc's LLVM
version; update the LLVM build-tool recipes together when upgrading the SDK.

To run the same pipeline manually on native x86_64 or aarch64 Linux, install the
GTK development dependencies, `cargo-auditable`, `pila`, D-Bus (`gdbus` and
`dbus-run-session`), `timeout`, Python 3, and LLVM BOLT with its runtime and `merge-fdata`:

```sh
cargo install cargo-pgo --version 0.3.0 --locked
rustup component add llvm-tools-preview # or the matching distro llvm-profdata
cargo fetch --locked
sh scripts/files-pgo-build.sh
```

The four optimized executables are written to `target/release/` (or under
`CARGO_TARGET_DIR`) after every final workload passes. Run training as a non-root user.
Intermediate binaries and fresh profiles live in `target/pgo-bolt/<target>/<executable>/`.
The pipeline follows [cargo-pgo's combined PGO+BOLT workflow](https://github.com/Kobzol/cargo-pgo#bolt--pgo),
keeps symbols until BOLT finishes, and preserves cargo-auditable metadata.
It uses [Rust's v0 symbol format](https://doc.rust-lang.org/rustc/symbol-mangling/v0.html)
so BOLT does not mistake module names such as
`warming` for split-function fragments. A small native Rust/BOLT profile test
runs before the workspace build to catch incompatible toolchains early.
It disables packed relative relocations throughout the pipeline to avoid
[LLVM 22 BOLT's RELR addend rewriting bug](https://github.com/llvm/llvm-project/pull/213000),
overriding Alpine's packaging default while retaining other Rust flags.
On aarch64 musl, it suppresses the unused legacy `DT_FINI` tag so BOLT flushes
profiles through `DT_FINI_ARRAY`; the linker setting is kept across all stages.
Training covers small and large directory listings, all three view modes,
hidden files, navigation, thumbnails, archive browsing, Computer and Trash.
Missing training tools, empty profiles and failed final executable checks fail the
build. Plain `cargo build --release` remains available for development.

Network mounts use `cifs-utils`, `nfs-utils`, `sshfs`, `fuse3` and `rclone`.
See [Network filesystems](docs/mounts.md) for authentication and permissions.

## License

GPL-3.0-only. See [Papirus credits](data/papirus/NOTICE), `LICENSE`, and `docs/architecture.md` for the reasoning behind
the structure above.

## Navigation and removable drives

Type a path or URI into the header address field and press Enter to navigate.
Ctrl+L selects the current address, Escape restores it, and Alt+Up goes to the
parent folder. The search button and Ctrl+Shift+F open indexed search, and Ctrl+F
filters the current folder; either one appears as a second row beneath the header
and takes nothing away from it, and Escape closes it again.

Miller columns use compact rows, support multiple selection, and have draggable
column dividers. Drag on empty space in any file view to select several items.
Truncated names show their complete text in a hover tooltip.

Physical volumes appear below ordinary sidebar places, with capacity and usage
when available. Supported unencrypted USB volumes mount automatically while Files
is running, including volumes present at startup, without replacing the current
folder. Click a volume to retry a cancelled or failed mount.

Click a writable blank volume to open the GNOME Disks format dialog.
**Format…** is also available on eligible writable removable volumes. Files
excludes system disks and leaves confirmation and formatting to GNOME Disks.
**Eject** unmounts the drive’s volumes before ejecting or powering down the
drive. A busy volume stops the operation. **Unmount** detaches an individual
volume mounted by Files.
Mount support requires the `uflinux-files-mount-helper` package, installed with
Files. Routine operations finish quietly. Ctrl+Z remains available for undo.
Errors appear in the window. A copy or move of at least 256 MiB sends a single
desktop notification when it completes or fails while Files is in the background.
Cancelled transfers stay quiet.
Progress, individual cancellation, and Cancel All stay in the window. Indexed
search offers Load More for further results in the status bar.
