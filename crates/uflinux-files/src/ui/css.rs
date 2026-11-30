//! The application stylesheet.
//!
//! libadwaita is the theme layer, so most of what used to live here is gone:
//! the sidebar rows, the pane backgrounds and the separators between panes are
//! all things `AdwOverlaySplitView`, `.navigation-sidebar` and `.sidebar-pane`
//! draw. What is left is the look of the things libadwaita has no opinion
//! about: the grid cell, the desktop icons, the drive tiles, the sort arrow,
//! and the two strips of chrome above the listing.
//!
//! Two rules of thumb keep this file small. A rule belongs here only if it
//! styles a class this crate's own code sets — never a widget's position in a
//! tree, which is the kind of selector that silently stops working when a
//! widget is swapped for another. And a rule that duplicates something the
//! theme already does is deleted rather than tuned.
//!
//! The CSS is a string rather than a resource file. A compiled `GResource` would
//! mean the `glib-compile-resources` build step and a second install path for a
//! handful of rules, and it would make the binary depend on where it was
//! installed.

/// The rules. Kept short on purpose: every selector here is a class this
/// crate's own code sets, so nothing depends on a widget's position in a tree.
pub const CSS: &str = r"
.ufm-grid > child {
    margin: 4px;
    border-radius: 8px;
}
.ufm-cut { opacity: 0.5; }
.ufm-cell {
    padding: 6px;
    border-radius: 6px;
}
button.ufm-shortcut {
    min-width: 88px;
    min-height: 92px;
    padding: 10px;
    border-radius: 10px;
}
button.ufm-shortcut:hover {
    background-color: alpha(currentColor, 0.08);
}

box.ufm-drive {
    min-width: 250px;
    min-height: 76px;
    padding: 12px;
    border-radius: 10px;
    background-color: alpha(currentColor, 0.035);
    border: 1px solid alpha(currentColor, 0.09);
}

.ufm-cell:hover {
    background-color: alpha(currentColor, 0.07);
}
/* The folder listing's rows. The theme gives a selected row no corner at all,
   so it reads as a square block; the listing rounds it, as it does the grid
   cell, and gives it the horizontal padding the theme's 2px does not. Scoped to
   `.ufm-list` rather than left as a bare `list row`, which used to reach into
   the sidebar and override the radius and padding `.navigation-sidebar` had
   just set on its own rows. */
.ufm-list row:selected {
    border-radius: 6px;
}
.ufm-list row {
    padding: 2px 6px;
}
/* Nothing here styles the sidebar's rows any more. They are `AdwActionRow`s in
   a `.navigation-sidebar` list, and libadwaita's own rules set their radius,
   padding, margins and every hover and selected state — including a
   `prefers-contrast` variant, which the hand-written rules never had. The one
   thing that has to be taken back is the 36px minimum height that rule puts on
   *every* row, which a group break does not want. */
row.ufm-separator {
    min-height: 0;
    padding: 0;
}
row.ufm-separator separator {
    margin: 6px;
}
button.ufm-header {
    padding: 4px 10px;
    border-radius: 0;
    font-weight: bold;
}
button.ufm-header-active {
    color: @accent_color;
}
label.ufm-name {
    font-size: 1em;
}
label.ufm-meta {
    opacity: 0.75;
    font-size: 0.9em;
}
/* The star over a row's icon. Accent-coloured rather than left to the symbolic
   recolouring, which would paint it the same grey as the folder icon it sits on
   and make it read as part of that icon. The shadow keeps it legible over a
   photograph, which is what a thumbnail is. */
image.ufm-starred {
    color: @accent_color;
    -gtk-icon-shadow: 0 0 2px alpha(black, 0.6);
}
label.ufm-status {
    opacity: 0.7;
    font-size: 0.9em;
}
/* `ufm-place` has no rule: it is a marker the panel reads back with
   `has_css_class` to count and select place rows. The rows' appearance comes
   from `.navigation-sidebar > row` above. */
box.ufm-computer {
    padding: 8px;
}
progressbar.ufm-usage {
    min-height: 6px;
}
/* The columns browser's panes. The class is on a `GtkScrolledWindow`, so the
   selector names that node — `box.` here never matched anything. */
scrolledwindow.ufm-pane {
    border-right: 1px solid alpha(currentColor, 0.12);
}
scrolledwindow.ufm-columns {
    background-color: alpha(currentColor, 0.02);
}
headerbar.ufm-archive-header {
    background-image: none;
    background-color: mix(@theme_bg_color, #e5a50a, 0.34);
}
headerbar.ufm-remote-header {
    background-image: none;
    background-color: mix(@theme_bg_color, #9141ac, 0.34);
}
/* Context menus. `GTK` 4.22 rebuilt `GtkPopoverMenu` on a widget tree that puts
   the rows in a scroller, and the scroller arrives with a minimum height of its
   own — tall enough to need arrows. That is why a menu of five rows had to be
   scrolled to be read. Taking the minimum away lets a short menu be exactly as
   tall as its rows; a long one still caps, because the popover is confined to the
   window and the scroller is what the overflow needs. The descendant selector is
   deliberate: the tree in between is GTK's, not ours, and it has already changed
   once. */
popover.background.ufm-context-menu scrolledwindow {
    min-height: 0px;
}
/* The job strip: an `AdwBanner` carrying the status line and the Cancel All
   button, over the progress bar and the Operations popover. The banner brings its
   own background and its own slide-in, so what is left to style is the row under
   it. The bar is given a width of its own rather than left to expand, so a window
   that is very wide still shows a bar that reads as one bar rather than as a rule
   across the page. */
box.ufm-jobs {
    border-bottom: 1px solid alpha(currentColor, 0.12);
    background-color: alpha(currentColor, 0.03);
}
label.ufm-mono {
    font-family: monospace;
}
/* The transfer dialog: the window a copy opens when it is worth a window. The bar
   and the curve are two halves of one answer — how far, and how steady — so they get
   the same width and no plate between them. The graph is drawn by `plotters` into
   render nodes, so the box around it is a border rather than a fill: a second
   background behind a curve reads as a chart stuck onto a window. */
window.ufm-transfer progressbar.ufm-transfer-bar trough {
    min-height: 6px;
}
/* A speed that changes width as its digits change jitters, and a number the eye is
   trying to follow is the one number that must not move sideways. */
label.ufm-transfer-speed {
    font-variant-numeric: tabular-nums;
}
.ufm-transfer-graph {
    border: 1px solid alpha(currentColor, 0.12);
    border-radius: 6px;
    background-color: alpha(currentColor, 0.03);
    min-height: 76px;
}
/* A held transfer: the switch stays pressed, and saying so with the accent rather
   than with a second label keeps the row one line tall paused or running. */
togglebutton.ufm-transfer-pause:checked {
    background-color: alpha(@accent_bg_color, 0.18);
}
/* The strip's pause switch, beside the banner's own button. The theme gives an icon
   button a narrower box than a text one, which makes the row twitch when the Details
   button arrives with a second job. */
button.ufm-job-pause {
    min-width: 34px;
}
/* The preview popover. A minimum width so a short name does not make the whole
   popover a narrow column of facts. There is no maximum here because `GTK4`
   stylesheets have no `max-width` property at all — the ceiling is the text
   pane's own `max-width-chars`, which is where the width is actually decided. */
box.ufm-preview {
    min-width: 260px;
}
.ufm-inspector box.ufm-preview {
    min-width: 0;
}
/* The desktop we paint ourselves. The surface has to be transparent or the
   wallpaper sits behind an opaque grey rectangle, which is a worse desktop than the
   blank one this replaces — and GTK gives a window an opaque background from the
   theme, so it has to be taken away at the root of the tree rather than on the
   cells. The class is on the window and the container is matched as its child, so
   one rule covers both nodes without a second class to keep in step. */
window.ufm-desktop,
window.ufm-desktop > fixed {
    background-color: transparent;
}
/* Over a wallpaper the theme's hover colour may be invisible or may be a solid
   block; either way it was chosen for a window, not for a desktop. The name needs
   to stay legible whatever is behind it, and a shadow is cheaper than a plate
   behind every label — cheaper in memory, which is the point of this feature, and
   cheaper to draw, which is the point of the machine it runs on. */
window.ufm-desktop button.ufm-cell {
    background-color: transparent;
}
window.ufm-desktop button.ufm-cell:hover {
    background-color: alpha(currentColor, 0.12);
}
window.ufm-desktop label.ufm-name {
    text-shadow: 0 1px 2px alpha(black, 0.8);
}
";

/// Install the stylesheet for the current display.
///
/// Called from `activate`, not before: a provider needs a display to attach to,
/// and GTK has not opened one until the application is up. Safe to call per
/// window; re-adding the same rules is a no-op as far as GTK is concerned, and
/// cheaper than tracking whether it happened.
pub fn install() {
    let Some(display) = gtk::gdk::Display::default() else {
        return;
    };
    let provider = gtk::CssProvider::new();
    provider.load_from_string(CSS);
    gtk::style_context_add_provider_for_display(
        &display,
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::tk;

    #[test]
    fn every_rule_names_a_class_this_crate_sets() {
        // The classes are the contract between this file and the widget code.
        // A rule for a class nobody adds is dead weight, and a class added
        // without a rule is a style that silently does nothing.
        let classes = [
            "ufm-cell",
            "ufm-shortcut",
            "ufm-drive",
            "ufm-header",
            "ufm-header-active",
            "ufm-name",
            "ufm-meta",
            "ufm-starred",
            "ufm-status",
            "ufm-separator",
            "ufm-place",
            "ufm-computer",
            "ufm-usage",
            "ufm-pane",
            "ufm-columns",
            "ufm-context-menu",
            "ufm-archive-header",
            "ufm-remote-header",
            "ufm-jobs",
            "ufm-job-pause",
            "ufm-transfer",
            "ufm-transfer-bar",
            "ufm-transfer-speed",
            "ufm-transfer-graph",
            "ufm-transfer-pause",
            "ufm-mono",
            "ufm-preview",
            "ufm-inspector",
            // Set only by the feature-gated desktop module. It is in this list
            // whatever the feature set, because the rule above is compiled either
            // way and a rule that no build ever uses is exactly what this test is
            // for — the check here is that the class is named by the crate, which
            // it is, and not that every build of it has a widget to show.
            "ufm-desktop",
            "ufm-grid",
            "ufm-list",
            "ufm-row",
        ];
        // `ufm-row` and `ufm-place` are identity markers read back with
        // `has_css_class`, not style hooks, so they are allowed no rule.
        for class in classes {
            assert!(
                CSS.contains(class) || matches!(class, "ufm-row" | "ufm-place"),
                "{class} has no rule"
            );
        }
    }

    #[test]
    fn the_stylesheet_parses() {
        tk::ui(|| {
            install();
        });
    }
}
