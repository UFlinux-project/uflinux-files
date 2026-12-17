//! Shared by both desktop renderers and Files. Only the receiver performs
//! filesystem changes. In particular a MOVE never deletes at drag-end.
use gtk::{
    gdk::{self, DragAction as Action, ModifierType as Keys},
    gio,
    prelude::*,
};

pub fn actions() -> Action {
    Action::COPY | Action::MOVE | Action::LINK
}

// On Wayland a different client may receive no keyboard events while
// dragging. Carry the starting modifier with the standard URI list. This
// is just a hint and never authorizes an action the source didn't offer.
const COPY: &str = "application/x-uflinux-copy";
const MOVE: &str = "application/x-uflinux-move";
const LINK: &str = "application/x-uflinux-link";

pub fn provider(files: &[gio::File], keys: Keys) -> gdk::ContentProvider {
    // GDK also serializes FileList as text/uri-list for other processes.
    let list = gdk::ContentProvider::for_value(&gdk::FileList::from_array(files).to_value());
    let mime = match mode(keys, actions()) {
        Some("copy") => COPY,
        Some("move") => MOVE,
        Some("link") => LINK,
        _ => return list,
    };
    gdk::ContentProvider::new_union(&[
        list,
        gdk::ContentProvider::for_bytes(mime, &glib::Bytes::from_static(b"1")),
    ])
}

pub fn mode(keys: Keys, offered: Action) -> Option<&'static str> {
    let ctrl = keys.contains(Keys::CONTROL_MASK);
    let shift = keys.contains(Keys::SHIFT_MASK);
    match (ctrl, shift) {
        (true, true) => Some("link"), // Wayland has no native LINK cursor.
        (true, false) => offered.contains(Action::COPY).then_some("copy"),
        (false, true) => offered.contains(Action::MOVE).then_some("move"),
        _ if offered.contains(Action::COPY | Action::MOVE) => Some("auto"),
        _ if offered.contains(Action::COPY) => Some("copy"),
        _ if offered.contains(Action::MOVE) => Some("move"),
        _ if offered.contains(Action::LINK) => Some("link"),
        _ => None,
    }
}

pub fn cursor(mode: Option<&str>, offered: Action, same: bool) -> Action {
    match mode {
        Some("link") if offered.contains(Action::LINK) => Action::LINK,
        Some("copy" | "link") => offered & Action::COPY,
        Some("auto") if !same => Action::COPY,
        Some("move" | "auto") => Action::MOVE,
        _ => Action::empty(),
    }
}

// Wayland narrows Drop::actions to the negotiated cursor during motion.
// Snapshot the source capabilities on enter, before sending our first status.
pub fn offered(drop: &gdk::Drop) -> Action {
    drop.drag().map_or_else(|| drop.actions(), |d| d.actions())
}

pub fn keys(drop: &gdk::Drop, event: Keys) -> Keys {
    let keyboard = drop.device().seat().keyboard();
    let state = event | keyboard.map_or_else(Keys::empty, |k| k.modifier_state());
    if drop.drag().is_some() || state.intersects(Keys::CONTROL_MASK | Keys::SHIFT_MASK) {
        return state;
    }
    let formats = drop.formats();
    if formats.contain_mime_type(COPY) {
        Keys::CONTROL_MASK
    } else if formats.contain_mime_type(MOVE) {
        Keys::SHIFT_MASK
    } else if formats.contain_mime_type(LINK) {
        Keys::SHIFT_MASK | Keys::CONTROL_MASK
    } else {
        state
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn respect_source_and_modifiers() {
        assert_eq!(mode(Keys::empty(), actions()), Some("auto"));
        assert_eq!(mode(Keys::empty(), Action::COPY), Some("copy"));
        assert_eq!(mode(Keys::SHIFT_MASK, Action::COPY), None);
        assert_eq!(mode(Keys::SHIFT_MASK, actions()), Some("move"));
        assert_eq!(mode(Keys::CONTROL_MASK, actions()), Some("copy"));
        assert_eq!(
            mode(Keys::SHIFT_MASK | Keys::CONTROL_MASK, actions()),
            Some("link")
        );
    }
}
