# Memory budget

The reference target is an **installed x86_64 system with 512 MiB, one display and
no swap** — the same machine the distro's own numbers are quoted against. Live
images load an APK-based root into RAM and need more. High resolutions, physical GPU
drivers and other architectures need separate measurements.

These are native reference targets, not emulated timing guarantees.

## Where the numbers come from

The file manager shares a session with the panel, the start menu, a terminal and
whatever the user opened. Every MiB here is a MiB taken from that. So each number
below is a consequence of a decision already made elsewhere, not a wish:

| Process | Budget | Why it is that size |
| --- | --- | --- |
| `uflinux-files`, one window, 2k-entry folder | **≤90 MiB PSS** | GTK4 + a widget per *visible* row. `GtkGridView`/`GtkColumnView` build widgets lazily, so the cost is the viewport, not the directory. |
| Two panes of the 2k-entry folder | ≤120 MiB | Both listings are interactive and share the window’s preview and thumbnail worker. |
| Ten tabs of the 2k-entry folder | ≤130 MiB | Background tabs keep their models and release GTK cell widgets. |
| same, column view + thumbnails, peak | ≤120 MiB | up to 6 columns of widgets plus at most 64 previews in flight, each one encoded `PNG` of the cell's own size. |
| same, with one transfer dialog open | +≤2 MiB, not yet measured | one `AdwWindow` and its widgets, a 120-sample ring per running job (about 1 kB), and one render-node tree for the throughput curve, rebuilt per repaint at four a second with the previous one freed as the new one is built. Nothing is kept for a job that has finished, and nothing at all is spent while the dialog is closed — which is the state it is in for every copy under 256 MiB that the user does not ask to watch. |
| `uflinux-files-provider` | **≤10 MiB PSS** | GLib and GIO only, in a binary of its own. No window, no widget tree, no CSS provider, no GTK. This is the process that makes desktop icons cost something, so it is the one worth keeping small — and the reason it is a separate program rather than a mode of the file manager. See [Why the provider is its own binary](#why-the-provider-is-its-own-binary). |
| `uflinux-searchd`, idle | **≤24 MiB PSS** | an index and a searcher, and no writer: the writer holds the directory's write lock, so it exists only during a run. |
| `uflinux-searchd`, indexing | ≤64 MiB | 15 MB of that is tantivy's own writer floor, allocated eagerly; one worker, one merge thread. |
| Desktop icons added inside `uflinux-desktop` | **≤12 MiB for 200 icons** | the model is tens of items; thumbnails off by default at ≤512 MiB. |

Measured on the reference machine, release build, three sessions, full fixtures, cairo
renderer (see [The renderer is most of a window](#the-renderer-is-most-of-a-window)):
provider 3.4, cold window 52.8, warm window 55.9, 5k columns 57.6, `uflinux-searchd`
idle 5.0 and 5.0 answering a query, desktop model 3.3 MiB. Every row is inside its
budget with room for the thumbnail cache and the widgets a real desktop has that the
bench does not build. The window rows are the ones to read against the directory
cache: the bench walks a five-thousand-entry folder and then revisits folders on the
way back, so those listings are resident in the numbers above, and the spread between
the three sessions is wider than the cache's own ceiling. The provider reads
directories but never shows one, so it holds no listings at all and its figure moves
with how the container was started rather than with anything in this crate.

That last sentence now applies to the window rows too, and the honest way to read this
table is as a distance from a budget rather than as a measurement. The same build with
the same fixtures measured cold 28.0 and 5k columns 32.5 in one run and 52.8 and 57.6
in the run quoted above, on the same machine, the same renderer and the same budget — a
swing of 25 MiB that no change to this crate explains. What a window costs is dominated
by mapped shared libraries, and shared pages are divided by PSS among every process
standing next to it, so a bench that starts a compositor, a bus, an AT-SPI registry and
a second copy of itself gets a different answer each time. The two things worth reading
from these numbers are therefore the gap to the budget, which is wide enough that no
plausible measurement noise closes it, and the difference between scenarios within one
session — 5k columns costs about 2 MiB more than a warm window here, and that figure is
ours rather than the loader's. A regression is caught by the gate's ceiling, not by
comparing one session's total against another day's.

One row is worth naming as unmeasured rather than merely low. The bench fixture is a
folder of `.txt` files, so no preview is ever requested and the window figures above
are the figures of a folder with no pictures in it. The 120 MiB ceiling is the column
view with previews on, and what holds it down is not a number anyone has to measure but
a bound the code enforces: previews cost the viewport, one worker, at most 64 requests
in flight, each one encoded at the cell's own size. A folder of ten thousand photos
therefore costs no more to scroll than a folder of ten thousand text files, which is
the property the design was arranged for.

Latency, same machine:

- cold usable frame **≤1.5 s**, warm **≤500 ms**;
- opening a column of 5k entries, p95 **≤80 ms**;
- no frame over **33 ms** while scrolling 200 rows.

The last one is why sorting and filtering never happen on the main thread, and why a
directory is published in ~8 ms slices: a 20k-entry folder read in one block is a
freeze, and a freeze on open is what makes a file manager feel slow on a low-end
machine even when the total time is the same.

## What the design buys

**No tokio.** A GLib main context plus a bounded worker pool. A tokio runtime is
threads and heap in every process that uses it, and here every use is either an
external process (mounts), a synchronous reader (archives), or GIO's own D-Bus
transport.

**libadwaita, and only libadwaita.** The window shell is Adwaita's own — split view,
sidebar rows, empty states, dialogs — so the application stylesheet is a handful of
rules using `@theme_*` tokens and nothing else. The cost is one shared library,
`libadwaita-1.so.0`, which is 1.7 MB of already-mapped, already-shared text on any
desktop that draws a GTK window, and which the file manager's own widget code used to
be paid in source lines instead. The floor it brings with it is GNOME 50, since that
is the release libadwaita 1.9 ships with. Nothing about the software-rendering
fallback changes: `pick_renderer` and the `ufm-fake-dri` path in the bench never reach
Adwaita's GL renderer any more than they reach GTK's.

**Thumbnails decoded at display size.** `gdk_pixbuf_new_from_file_at_scale` rather
than decode-then-scale: a 12 MP phone photo decoded whole is 48 MB of pixel buffer for
a 128 px square. The disk cache follows the freedesktop thumbnail spec, so thumbnails
written by other software are reused and vice versa, and both binaries share one
implementation of the key and the freshness rule so a picture is decoded once per
machine rather than once per program. In flight there are at most 64 requests, one
worker, and a policy of dropping the oldest when a fast scroll outruns the decoder, so
the cost of previews is the viewport's and not the folder's. Video previews are left
to the freedesktop thumbnailer spec for the reason given in
[What is deliberately not budgeted](#what-is-deliberately-not-budgeted).

**The index is mmap'd with `Advice::Random`.** The pages of an index that is read once
per query are the pages the kernel should reclaim first. `MmapDirectory` also reports
its own cache statistics, which is what `Status` answers with — a daemon that cannot
say how much it is holding is a daemon you have to restart to find out.

**The directory cache is capped at 64 directories / 20 000 entries / 30 s.** A cache
with no eviction policy is a memory leak with a good reputation. An entry is a name, a
location and a dozen fixed fields, roughly 300 bytes, so the ceiling is about 6 MB of
heap — the file manager and the desktop provider can both be resident on a 2 GB machine
without either noticing. Freshness comes from invalidation rather than from the TTL: a
watch event, a finished file operation, a mount or a reload each drop what they
invalidate, so the 30 s is only the worst case for a folder whose watch was lost.

**A folder total walks with a cap, not a stack.** The Properties dialog counts a folder
on a worker, and the walk keeps its own list of directories rather than recursing, so
the thread's stack is the only thing that could grow with the tree — 256 KiB, which a
tree 32 levels deep cannot spend. The list itself is bounded by a depth cap of 32 and an
entry cap of a million, and cancellation is polled once per directory, so closing the
dialog stops the walk at the next directory rather than at the end of the folder. What
the walk holds is four numbers, not a set of paths: a total that reports itself as
`partial` when a cap stopped it costs the same as one that finished, and says so.

**The archive TOC cache holds 8 containers.** A TOC is the one structure worth keeping
— rebuilding it means re-reading the whole archive — and eight is more than anyone has
open at once.

**The watcher holds 16 inotify watches** with a 300 ms debounce. Past the cap,
directories are marked for a bounded partial rescan instead of watched. This is the
case that breaks an unbounded watcher: a home directory with hundreds of thousands of
directories, where one watch per directory is a file-descriptor limit and a kernel
slab the size of the rest of the process.

## Why the provider is its own binary

The desktop-icons provider used to be `uflinux-files --provider`: a mode of the file
manager that never called `gtk::init`. It was GLib and GIO only in every way that shows
up in the source, and it measured **28.6 MiB** against a 10 MiB budget.

The reason is that the dynamic linker resolves a binary's whole import table at `exec`,
before the first instruction. `libgtk-4` needs `libgstgl`, which needs `libGL` and
`libEGL`, which need Mesa's driver, which needs `libLLVM` — 29.6 MiB on the machine this
was measured on. All of it mapped into a process that was going to spend its life
reading one directory and answering D-Bus calls. Of the 28.6 MiB, all but ~7 MiB was
shared library text: the provider's own heap was never the problem.

So it is a separate crate, `crates/uflinux-files-provider`, whose dependency list stops
at GLib, GIO and `gdk-pixbuf`. It maps **25 shared objects instead of 122** and measures
**3.1 MiB**. The split is enforced twice: the crate does not list `gtk` as a dependency,
and a test in `main.rs` reads the manifest and refuses the dependency, because a `use
gtk` that compiles is a regression even when no code path reaches it. The file manager's
side is 122 rather than the 111 quoted when this was first measured, because libadwaita
is one more library in that binary's import table. The provider's 25 did not move: the
refusal in `main.rs` covers `libadwaita` by name as well as `gtk`, so Adwaita stays a
dependency of the UI crate.

The same reasoning is why the mount helper has no GLib at all: a small dependency graph
is a security property there, and a memory property here.

The fallback renderer is the counter-example, and it is why that fallback is a build
flag. `uflinux-files --desktop-icons` is a GTK4 process whose only job is the icon grid,
and a release build with 200 icons on one headless screen measures **57 MiB** on the cairo
renderer — the same wall the provider was moved out of, reached from the other side, and
156 MiB on the GL renderer for the same reason the window is. The widget tree itself is a
small part of it. On a UFlinux session the number is paid by nobody: `uflinux-desktop` is
the renderer, the fallback asks `Status` once, sees a renderer, and exits without mapping
a surface.

## The renderer is most of a window

GTK picks its renderer at startup, and the choice is worth more than every widget
decision in the program. On a machine with no render node — a VM, a board with no GPU
driver, a container — the GL renderer falls back to Mesa's llvmpipe, which is a whole
software rasteriser plus an LLVM JIT sitting in the process. One window on an empty
folder, measured on the same machine:

| Renderer | PSS | Anonymous | Regions |
| --- | --- | --- | --- |
| `gl` (llvmpipe, no GPU) | 222 MiB | 137 MiB | 382 |
| `gl` (GLES path) | 160 MiB | 81 MiB | — |
| `cairo` | 54 MiB | 12.5 MiB | 69 |

So `ui::pick_renderer` sets `GSK_RENDERER=cairo` when `/dev/dri` holds no `card*` or
`renderD*` and the variable is not already set. A machine with a GPU is left alone and
gets GTK's own choice; a person who sets the variable themselves is never overridden.
The window scenarios in the table above are cairo numbers, and they went from 158 MiB to
46 MiB on the change.

This is also why the report has to say which renderer ran: `environment.gsk_renderer`
and `environment.dri` are required fields, and the gate prints a note when the window
was rendered without a GPU, so a number measured on one kind of machine is never read as
a number from another.

## Measuring

`/proc/<pid>/smaps_rollup`, the `Pss:` line — the same accounting the distro uses, and
the only one that is fair when several desktop processes map the same GTK and Mesa
libraries. `smem` is fine for looking at it by hand; the gate reads `smaps_rollup`
because it needs no dependencies in the test image. The bench records `Pss_Anon` and
`Pss_File` alongside, because PSS alone cannot tell you whether a process is large or
merely standing next to a large library — the distinction that turned the provider row
above from a mystery into a one-crate fix.

Two rules about reading a number:

- **Measure a release build.** The budgets describe a shipped binary. A debug build of
  the same program measures two to three times larger and says nothing about either.
- **`--quick` is not a measurement.** It shrinks the fixtures to check the plumbing; a
  budget number from it is a plumbing check wearing a budget's clothes.

`scripts/files-memory-gate.py` reads a JSON report and fails over the numbers above.
It evaluates measurements and does not manufacture them, so a report must carry:

- `environment`: renderer, compositor, scale, machine, available memory, whether a
  render node exists, and which renderer GTK was given;
- at least three independent `sessions`, so a median means something;
- per session: `settled_pss_bytes` (after start, before interaction),
  `exercised_pss_bytes` (after the scenario), `warmed_pss_bytes` and
  `cycled_pss_bytes` (after 100 repetitions of it), plus the file-descriptor count
  before and after the cycles.

The gate fails on PSS over budget, on PSS retained across 100 cycles growing by more
than 5 MiB, and on a file-descriptor count that grew. The last two catch the failures
that a single sample cannot: a leak that only shows up after the user has done the
same thing a hundred times, and a watch or handle that is opened per folder and never
closed. A desktop-icons provider that gains a descriptor per directory viewed is
exactly the bug that check exists for.

A scenario the bench could not run is reported as skipped and the gate prints
`not measured — no budget evaluated` rather than treating it as a pass. The four window
scenarios need a compositor: run the bench inside a Wayland session, or let it start a
private bus and a headless `labwc` the way `files-ui-smoke.sh` does.

```sh
cargo build --release -p uflinux-files -p uflinux-files-provider -p uflinux-searchd
tests/files-memory-bench.py \
    --binary target/release/uflinux-files \
    --provider-binary target/release/uflinux-files-provider \
    --searchd target/release/uflinux-searchd \
    --output /tmp/report.json
scripts/files-memory-gate.py --report /tmp/report.json
```

`tests/files-memory-bench.py` produces the report for the six scenarios: provider only,
cold window, warm window, 5k-entry column view, search against a 200k-document index,
and the desktop-icons model at 200 items.


## What is deliberately not budgeted

The external programs — `7z`, `bsdtar`, `pdftotext`, `rclone`, `mount.davfs`,
`sshfs`, the codecs — are not counted here. They run as children, they are what makes
a 24 MiB daemon able to read a PDF, and their cost is paid by whoever asked. A
thumbnailer for video is left to the freedesktop thumbnailer spec for the same reason:
`ffmpegthumbnailer` is 30 MB of shared libraries that a machine without video files
should not pay, and a spec-compliant thumbnailer is one the whole desktop can use.
