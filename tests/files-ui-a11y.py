#!/usr/bin/env python3
"""Read the accessibility tree of a running `uflinux-files`.

Used by `files-ui-smoke.sh`, which needs to know what a window actually exposes
rather than what the widget code appears to build. The tree is the interface a
screen reader sees, so it is the closest thing this program has to a public
contract for the interface, and it is what a test can assert on without
comparing pixels.

Two things about this are not obvious and are worth stating before the code:

The probe runs in its own process. Calling `Atspi.init()` and walking the tree
from inside the GTK process being inspected deadlocks — the walk asks the
process for its own tree over a bus that the process is itself blocked serving —
and `get_child_count` comes back as -1. A separate process is the only shape
that works.

Every accessor here is wrapped. AT-SPI answers with an error rather than an
exception-free result whenever a node went away between two calls, which happens
constantly while the file manager is repainting, and a test that dies because a
label was replaced mid-walk reports the wrong thing. A node that cannot be read
is reported as unreadable and the walk continues; the assertions in the shell
script are about what is present, so a missing line is a failure there rather
than a crash here.

Run directly to see the tree:

    tests/files-ui-a11y.py dump
"""

import sys
import subprocess
import time

import gi

gi.require_version("Atspi", "2.0")
from gi.repository import Atspi  # noqa: E402

# The states the smoke test distinguishes between. A header button that is
# insensitive is how the program says "there is nowhere further to go back to",
# which is a fact worth asserting; `selected` is how a test confirms a row it
# asked to select actually took; the rest of the state set is noise here.
STATES = ("visible", "showing", "sensitive", "focusable", "selected")

# Stop rather than hang if the tree is deeper or wider than expected. A window
# with a folder of ten thousand entries would otherwise walk for minutes.
LIMIT = 20000


def name(acc):
    try:
        return (Atspi.Accessible.get_name(acc) or "").replace("\t", " ").strip()
    except Exception:  # noqa: BLE001
        return "<unreadable>"


def role(acc):
    try:
        return Atspi.Accessible.get_role_name(acc)
    except Exception:  # noqa: BLE001
        return "<unreadable>"


def states(acc):
    try:
        set_ = Atspi.Accessible.get_state_set(acc)
    except Exception:  # noqa: BLE001
        return ""
    return ",".join(s for s in STATES if set_.contains(getattr(Atspi.StateType, s.upper())))


def children(acc):
    """The children of a node, or none when the node cannot answer.

    `get_child_count` returns a negative number on error rather than failing, and
    passing that to a range would silently produce nothing.
    """
    try:
        count = Atspi.Accessible.get_child_count(acc)
    except Exception:  # noqa: BLE001
        return []
    if count < 0:
        return []
    out = []
    for i in range(count):
        try:
            child = Atspi.Accessible.get_child_at_index(acc, i)
        except Exception:  # noqa: BLE001
            continue
        if child is not None:
            out.append(child)
    return out


def apps():
    desktop = Atspi.get_desktop(0)
    try:
        count = Atspi.Accessible.get_child_count(desktop)
    except Exception:  # noqa: BLE001
        return []
    return [] if count < 0 else children(desktop)


seen = 0


def walk(acc, out):
    global seen  # noqa: PLW0603
    seen += 1
    if seen > LIMIT:
        return
    out.append("%s\t%s\t%s" % (role(acc), name(acc), states(acc)))
    for child in children(acc):
        walk(child, out)


def dump():
    lines = []
    for app in apps():
        walk(app, lines)
    print("\n".join(lines))
    return 0


def dump_frame(wanted):
    """Print the subtree of one window, by title.

    The same tree `dump` prints, cut to one frame. A test that asks "does the
    Computer view show a system drive" has to ask it of the Computer window: an
    unscoped dump would answer yes because some other window happens to carry the
    same word, which is not what was asked.
    """
    root = frame_named(wanted)
    if root is None:
        print("no frame named %s" % wanted)
        return 2
    lines = []
    walk(root, lines)
    print("\n".join(lines))
    return 0


def first_entry(frame=None):
    """The first node that is a field one can type into.

    Depth-first, so the answer is the same one every run. A field that has focus
    wins over position, and a test that opens a field grabs focus into it first.

    Two roles, in that order. GTK reports a `GtkSearchEntry` as `entry` and a
    plain `GtkEntry` — which is what a name prompt builds and what the header's
    address field is — as `text`, so a walk that knew only the first would report
    the prompt has no field at all while a user was typing into one. Trying
    `entry` before `text` keeps the answer for a folder window its search field
    rather than the address field, which is always on screen.

    With FRAME, the search is limited to that window's subtree. A prompt is a
    window of its own and its field is the one a test means, so leaving the walk
    to start at the desktop would answer with whichever field the tree reaches
    first — usually the folder window's search bar, which is a different field
    holding different text.
    """
    root = frame_named(frame) if frame else None
    if frame and root is None:
        return None
    candidates = []
    for role_wanted in ("entry", "text"):
        stack = [root] if root else list(apps())
        while stack:
            acc = stack.pop(0)
            if role(acc) == role_wanted:
                try:
                    if Atspi.Accessible.get_editable_text_iface(acc) is not None:
                        candidates.append(acc)
                except Exception:
                    pass
            stack = children(acc) + stack
    for acc in candidates:
        try:
            if Atspi.Accessible.get_state_set(acc).contains(Atspi.StateType.FOCUSED):
                return acc
        except Exception:
            pass
    if candidates:
        return candidates[0]
    return None


def first_named(wanted):
    """The first node whose accessible name is WANTED, depth-first.

    Same order as `dump`, so a test that reads the tree and then presses
    something reaches the node it just saw.
    """
    stack = list(apps())
    while stack:
        acc = stack.pop(0)
        if name(acc) == wanted:
            return acc
        stack = children(acc) + stack
    return None


def type_into(text, frame=None):
    acc = first_entry(frame)
    if acc is None:
        print("no entry")
        return 2
    iface = Atspi.Accessible.get_editable_text_iface(acc)
    if iface is None:
        print("entry has no EditableText interface")
        return 3
    Atspi.EditableText.set_text_contents(iface, text)
    return 0


def read_entry(frame=None):
    acc = first_entry(frame)
    if acc is None:
        print("no entry")
        return 2
    iface = Atspi.Accessible.get_text_iface(acc)
    if iface is None:
        print("entry has no Text interface")
        return 3
    print(Atspi.Text.get_text(iface, 0, -1))
    return 0


def frame_named(wanted):
    """The first window-or-dialog node whose name is WANTED.

    Two roles, because a dialog can arrive two ways. A dialog that is a window of
    its own shows up as a `frame` the same way a folder window does. A dialog
    presented inside its parent window — which is how every form in this
    application is shown — is not a window at all and arrives as a `dialog` node
    instead, so a walk that knew only the first role would report an open prompt
    as missing while a user was typing into it.

    Reaching into that subtree rather than the whole desktop is what lets a test
    press a dialog's button when the main window has one with the same label: a
    folder window's titlebar carries a Close button too, and a depth-first walk
    from the desktop reaches that one first, so an unscoped press of `Close`
    closes the window rather than the dialog.
    """
    stack = list(apps())
    while stack:
        acc = stack.pop(0)
        if role(acc) in ("frame", "dialog") and name(acc) == wanted:
            return acc
        stack = children(acc) + stack
    return None


def press(wanted, frame=None):
    """Run the default action of the first node named WANTED.

    This is how a test clicks a dialog's button: the accessibility tree is what
    the script can see, and an activation through it goes through the same
    controller a mouse click would.

    When FRAME is given, the search is limited to that window's subtree, which is
    how a button whose label is not unique to the dialog still gets pressed.
    """
    root = frame_named(frame) if frame else None
    if frame and root is None:
        print("no frame named %s" % frame)
        return 2
    acc = first_named(wanted) if root is None else named_under(root, wanted)
    if acc is None:
        print("no node named %s" % wanted)
        return 2
    iface = Atspi.Accessible.get_action_iface(acc)
    if iface is None:
        print("%s has no Action interface" % wanted)
        return 3
    if iface.get_n_actions() < 1:
        print("%s offers no action" % wanted)
        return 4
    if not iface.do_action(0):
        print("%s refused its action" % wanted)
        return 5
    return 0


def press_role(wanted_role, wanted, frame=None):
    """Activate an exact role/name, avoiding labels that repeat a button's name."""
    root = frame_named(frame) if frame else None
    if frame and root is None:
        print("no frame named %s" % frame)
        return 2
    stack = [root] if root else list(apps())
    while stack:
        acc = stack.pop(0)
        if role(acc) == wanted_role and name(acc) == wanted:
            if wanted_role == "button":
                action = Atspi.Accessible.get_action_iface(acc)
                if action and action.get_n_actions() and action.do_action(0):
                    return 0
                print("button refused activation")
                return 3
            return submit_node(acc)
        stack = children(acc) + stack
    print("no %s named %s" % (wanted_role, wanted))
    return 2


def keyboard(keys):
    # Give GTK time to receive the virtual keyboard's keymap before its first key.
    return subprocess.run(["wtype", "-s", "100", *keys, "-s", "50"], check=False).returncode


def submit_node(acc):
    if acc is None:
        print("no entry")
        return 2
    if role(acc) != "list item":
        # win.location already focuses its editor. GtkText does not implement
        # AT-SPI grab_focus on every GTK version.
        return keyboard(["-k", "Return"])
    try:
        component = Atspi.Accessible.get_component_iface(acc)
        if component is not None and component.grab_focus():
            return keyboard(["-k", "Return"])
    except Exception:
        pass
    parent = Atspi.Accessible.get_parent(acc)
    rows = [row for row in children(parent)
            if Atspi.Accessible.get_state_set(row).contains(Atspi.StateType.FOCUSABLE)]
    target = next((i for i, row in enumerate(rows) if name(row) == name(acc)), None)
    if target is None:
        print("sidebar row is not focusable")
        return 3
    for _ in range(40):
        if any(Atspi.Accessible.get_state_set(row).contains(Atspi.StateType.FOCUSED)
               for row in rows):
            keys = ["-k", "Home"] + ["-k", "Down"] * target + ["-k", "Return"]
            return keyboard(keys)
        keyboard(["-k", "Tab"])
        time.sleep(0.02)
    print("sidebar could not receive keyboard focus")
    return 3


def named_under(root, wanted):
    """The first node inside ROOT whose name is WANTED, depth-first."""
    stack = list(children(root))
    while stack:
        acc = stack.pop(0)
        if name(acc) == wanted:
            return acc
        stack = children(acc) + stack
    return None


def select(wanted):
    """Select the first selectable node named WANTED.

    This is how a test picks a row before asking the window to copy it. The
    selection lives on the container — a grid cell or a tree-table row answers
    `Action` and `Component` but not `Selection` — so the walk keeps the path it
    took to reach a node and hands that to `select_at`, which finds the row and
    the container that holds it. Breadth-first, so the shallowest node with the
    name wins: the row itself rather than the label inside it.
    """
    queue = [(app, []) for app in apps()]
    while queue:
        acc, trail = queue.pop(0)
        for position, child in enumerate(children(acc)):
            step = trail + [(acc, position)]
            if name(child) == wanted:
                answer = select_at(step)
                if answer is not None:
                    return answer
            queue.append((child, step))
    print("no node named %s" % wanted)
    return 2


def select_at(trail):
    """Select the node at the end of TRAIL, a list of (parent, index) pairs.

    The trail is walked from the node upwards, and the first container that
    answers `Selection` gets the call — which is the grid or the tree table
    rather than the cell, and the index is the row's position inside it. Returns
    `None` when nothing on the way up holds a selection, so a label in a banner
    that merely repeats a folder's name is skipped and the search continues; a
    container that answers but refuses is a real failure and is reported.
    """
    for parent, index in reversed(trail):
        iface = Atspi.Accessible.get_selection_iface(parent)
        if iface is None:
            continue
        Atspi.Selection.clear_selection(iface)
        if not Atspi.Selection.select_child(iface, index):
            print("selection refused at index %d" % index)
            return 5
        return 0
    return None


def menu_rows():
    """Every `menu item` under an open `menu`, in the order drawn.

    `GTK` 4.22 rebuilt `GtkPopoverMenu` on a widget tree rather than on a
    `GtkMenu`, and the rows it produces answer `menu item` with an empty
    accessible name: the label is drawn by a child that is not itself exposed,
    so a test cannot reach a row by the text on it. What a row does carry is a
    `keyshortcuts` attribute, filled in from the accelerator installed for the
    action the row names, which makes the chord the handle a test has on a row —
    and a handle that ties the menu to the same table the keyboard reads from.
    """
    out = []
    queue = list(apps())
    while queue:
        acc = queue.pop(0)
        if role(acc) == "menu":
            collect_rows(acc, out)
        else:
            queue.extend(children(acc))
    return out


def collect_rows(acc, out):
    """Depth-first under ACC, stopping at the first `menu item` so a nested
    submenu's rows are not pulled up into the parent menu's list."""
    if role(acc) == "menu item":
        out.append(acc)
        return
    for child in children(acc):
        collect_rows(child, out)


def chord_of(acc):
    """The `keyshortcuts` attribute of a menu row, empty when it has none."""
    try:
        attrs = Atspi.Accessible.get_attributes(acc) or {}
    except Exception:  # noqa: BLE001
        return ""
    return attrs.get("keyshortcuts", "")


def menu():
    """Print one line per open menu row: its chord, or `-` for a row with none."""
    for acc in menu_rows():
        print(chord_of(acc) or "-")
    return 0


def menu_press(wanted):
    """Run the action of the open menu's row whose chord is WANTED.

    The same activation path `press` takes, reached by chord rather than by
    name, because a menu row has no name to reach it by.
    """
    for acc in menu_rows():
        if chord_of(acc) != wanted:
            continue
        iface = Atspi.Accessible.get_action_iface(acc)
        if iface is None or iface.get_n_actions() < 1:
            print("menu row %s offers no action" % wanted)
            return 3
        if not iface.do_action(0):
            print("menu row %s refused its action" % wanted)
            return 5
        return 0
    print("no open menu row with chord %s" % wanted)
    return 2


def main(argv):
    Atspi.init()
    command = argv[0] if argv else "dump"
    if command == "geometry":
        frame = frame_named(argv[1])
        if frame is None:
            return 3
        rect = Atspi.Component.get_extents(frame, Atspi.CoordType.SCREEN)
        print(rect.width, rect.height)
        return 0
    if command == "dump":
        return dump()
    if command == "dump-frame":
        return dump_frame(argv[1])
    if command == "type":
        return type_into(argv[1], argv[2] if len(argv) > 2 else None)
    if command == "entry":
        return read_entry(argv[1] if len(argv) > 1 else None)
    if command == "press":
        return press(argv[1], argv[2] if len(argv) > 2 else None)
    if command == "press-role":
        return press_role(argv[1], argv[2], argv[3] if len(argv) > 3 else None)
    if command == "submit":
        return submit_node(first_entry(argv[1] if len(argv) > 1 else None))
    if command == "select":
        return select(argv[1])
    if command == "menu":
        return menu()
    if command == "menu-press":
        return menu_press(argv[1])
    print(
        "usage: files-ui-a11y.py [dump | dump-frame NAME | type TEXT [FRAME] | "
        "entry [FRAME] | submit [FRAME] | press NAME [FRAME] | "
        "press-role ROLE NAME [FRAME] | select NAME | menu | "
        "menu-press CHORD]",
        file=sys.stderr,
    )
    return 64


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
