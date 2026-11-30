# UI/UX implementation progress

This implements the safety and everyday-workflow portions of the audit, plus
navigation, search, accessibility and progress improvements. The remaining work
below is required before calling the full redesign complete.

## Implemented

- Trash failures leave sources intact. Permanent deletion and Empty Trash require
  confirmation with Cancel as the default.
- `trash://` displays deleted files, preserving separate versions with the same
  original name. It reads the home trash and supported trash directories on
  mounted filesystems on a cancellable worker. Sidecars are bounded, validated,
  and paired with their stored filenames. Original location and deletion date
  appear in preview.
- Restore recreates missing parents, preserves existing originals with numbered
  names, and removes the restored item's sidecar. Restore and Empty Trash have
  visible collection controls. Other open Trash windows refresh after operations.
- Copy/cut publishes desktop file lists, URI lists and the conventional
  copied-files format. Paste reads the current desktop clipboard, including
  across windows and other compatible applications, with bounded input and
  off-thread metadata loading. Cut items are marked; completed moves prune only
  clipboard data still owned by the application.
- Native drag sources and drop targets support file views, folder cells and
  sidebar folders, using the existing operation/conflict pipeline. The default
  is Copy; Shift requests Move. Archives and Trash reject mutations.
- Connect reads the entered password into a Secret, prevents duplicate attempts,
  retains non-secret fields on failure and reports pending and failed attempts.
  Protocol-specific password labels and persistence controls follow visibility.
- Errors and operation results appear inside the originating window, with an Undo
  button when available. Desktop notifications remain available too.
- Selection follows file identity through refresh, sort and clipboard repaint in
  grid, list and column views. Unchanged sidebar rows are retained during device
  polling rather than rebuilt, preserving focus.
- Recent, Starred and Trash metadata is loaded off the UI thread. Navigation
  cancels collection work and discards obsolete replies.
- Ctrl+F filters current-folder names; Ctrl+Shift+F searches the index. Scope and
  status are visible, breadcrumbs remain available, and Load More retrieves and
  accumulates additional indexed pages. Hidden filter callbacks cannot replace
  collection content or status; Ctrl+L dismisses filtering before editing a path.
- The header carries the address, the search trigger, the view switcher and the
  view/sort and main menus. Sidebar, preview and New Folder are main-menu rows;
  below 700px the sidebar toggle also appears in the status bar, and below 900px
  the view switcher gives its width to the address and relies on the view menu.
  Compact overlays close with Escape and return focus to the listing.
- One header slot is shared by the address, the current-folder filter and the
  indexed find bar: a search replaces the address rather than adding a row, and
  the header keeps the width it had. The view mode is per window, not per folder.
- View > Sort By works in every mode; sort controls accept keyboard focus and
  view buttons expose selection. Main-menu Star/Unstar and Bookmark/Remove labels
  follow current state when opened.
- Operations exposes each job and individual cancellation, alongside Cancel All and
  a pause switch that holds every running job. Unknown totals pulse instead of
  showing a fake percentage.
- A transfer big enough to watch gets a window: `Copying 3 items from Downloads to
  Documents`, a percentage, a live throughput readout and area graph, what is being
  written now, items and time left, and Pause and Cancel that work while it runs. It
  opens by itself past 256 MiB, 200 rows or 1.5 seconds, and the strip's Details
  button opens it for anything smaller; it follows the job rather than the folder
  window, so closing the folder you copied out of costs neither the operation nor its
  buttons. Fewer Details collapses the three extra rows.
- A collision over a file that is already there, unchanged, says so and recommends
  Skip instead of offering to throw away an identical copy; a collision where the
  arriving file is the newer of the two offers "Overwrite if newer", which cannot lose
  work in either direction.
- Loading, empty-folder, no-matches and failure presentations include contextual
  New Folder, Clear Search or Retry actions. Listings have scroll containers.
  Form labels expose field relationships, status labels have a status role and
  text sizes follow the theme.

## Remaining acceptance work and limits

1. Restore currently preserves both versions automatically on collision. A
   restore-specific conflict chooser with Skip/Replace is still needed.
2. Drag-and-drop deliberately defaults to Copy on every filesystem. Automatic
   same-filesystem Move/cross-filesystem Copy policy remains to be implemented;
   Shift explicitly requests Move today. Pointer gestures need manual review.
3. Local filtering and indexed search remain separate implementations, though
   mutually exclusive and sharing the address bar's slot. Full unification
   into one scope selector remains.
4. Foreground operations still send desktop notifications as well as inline
   feedback. Background-only notification policy remains.
5. Finish the full theme, high-contrast, large-text, scale, compact-window and
   screen-reader review. Further action sensitivity for filesystem permissions
   needs validation against read-only volumes and unavailable shares.
6. A transfer whose folder window was closed before it finished hands its Undo record
   to another open window, and is left standing when no window is open: the copy is
   complete and correct, but there is nobody left to offer putting it back. The dialog
   says where the Undo went rather than pretending otherwise.
7. The throughput graph and the dialog's layout have not been reviewed on a compositor:
   the smoke suite runs headless, so nothing measures the dialog's pixels or its PSS
   yet. `tests/files-memory-bench.py` has no scenario that opens a window, so the
   transfer-dialog row in `docs/memory-budget.md` is the budget the design was built
   to rather than a figure from a run.

## Verification

- Core location/model suite: 82 tests passed, including trash:// round-tripping.
- Required-display GTK suite: 433 tests with desktop-icons and 422 with the default
  feature set. The three `runner::` share-password tests are timing-sensitive under a
  loaded machine and pass in isolation; they are unrelated to the file operations.
- Regression coverage includes native clipboard repeat reads, cut state and
  escaped names, selection identity, individual job cancellation, pagination,
  hidden-filter navigation, duplicate trash origins, and restore collisions and
  missing parents.
- The complete headless UI smoke suite passes, including context menus, repeated
  copy/paste, multi-window navigation, Trash/Restore bytes, dropped-file copying,
  thumbnails, previews, network rows and desktop icons. GTK's seven known teardown
  warnings are ignored by the existing smoke policy.
- The smoke harness owns a private D-Bus session and cache so accessibility-bus
  sockets cannot collide with other test sessions. Copy is exercised through real
  Ctrl+C input to establish Wayland clipboard ownership.
- Formatting, whitespace, Python syntax and shell syntax checks pass.
- The Computer tests now explicitly select a nonexistent Desktop fixture rather
  than depending on the real home directory's contents.
- The earlier unrelated default-workspace mount-helper device-validation failure
  in the SDK's root environment has not been changed or certified by this work.
