//! Shared view preferences. Only the tab owning the shortcut chooses the mode.
use super::*;

fn steps(mode: ViewMode) -> (usize, &'static [i32], u8) {
    match mode {
        ViewMode::Grid => (0, &[32, 48, 64, 80, 96, 128, 160, 192, 256], 2),
        ViewMode::List => (1, &[16, 20, 24, 32, 40, 48, 64, 96], 0),
        ViewMode::Columns => (2, &[16, 20, 24, 32, 40, 48, 64, 96], 1),
    }
}

fn index(prefs: &Preferences, mode: ViewMode) -> u8 {
    let (slot, sizes, default) = steps(mode);
    let step = prefs.zoom_steps[slot];
    if usize::from(step) < sizes.len() {
        step
    } else {
        default
    }
}

pub(super) fn pixels(prefs: &Preferences, mode: ViewMode) -> i32 {
    steps(mode).1[usize::from(index(prefs, mode))]
}

fn mode(ctx: &Ctx) -> ViewMode {
    if columns_on(ctx) {
        ViewMode::Columns
    } else {
        ctx.view.upgrade().map_or(ctx.mode.get(), |v| v.mode())
    }
}

pub(super) fn sync(ctx: &Ctx) {
    let current = mode(ctx);
    let (_, sizes, _) = steps(current);
    let step = index(&ctx.shared.prefs.borrow(), current);
    ctx.zoom
        .configure(f64::from(step), 0., (sizes.len() - 1) as f64, 1., 1., 0.);
}

fn change(ctx: &Ctx, step: u8) {
    let current = mode(ctx);
    let (slot, sizes, _) = steps(current);
    if ctx.admin.borrow().is_some()
        || usize::from(step) >= sizes.len()
        || index(&ctx.shared.prefs.borrow(), current) == step
    {
        return;
    }
    edit_prefs(&ctx.shared, |p| p.zoom_steps[slot] = step);
    for tab in living() {
        tab.shared.prefs.borrow_mut().zoom_steps[slot] = step;
        let size = sizes[usize::from(step)];
        if current == ViewMode::Columns {
            tab.columns.set_icon_size(size);
        } else if let Some(view) = tab.view.upgrade().filter(|v| v.mode() == current) {
            view.set_icon_size(size);
        }
        if mode(&tab) == current {
            sync(&tab);
        }
    }
}

fn adjust(ctx: &Ctx, delta: i8) {
    let current = mode(ctx);
    let step = index(&ctx.shared.prefs.borrow(), current);
    change(
        ctx,
        if delta == 0 {
            steps(current).2
        } else {
            step.saturating_add_signed(delta)
        },
    );
}

pub(super) fn controls(ctx: &Ctx, button: &gtk::MenuButton) {
    let Some(popover) = button.popover().and_downcast::<gtk::PopoverMenu>() else {
        return;
    };
    let bar = gtk::Box::new(gtk::Orientation::Horizontal, 3);
    bar.set_margin_start(6);
    bar.set_margin_end(6);
    let scale = gtk::Scale::new(gtk::Orientation::Horizontal, Some(&ctx.zoom));
    scale.set_round_digits(0);
    scale.set_hexpand(true);
    scale.set_width_request(104);
    scale.update_property(&[gtk::accessible::Property::Label(&crate::tr("Icon size"))]);
    let slot = ctx.slot.downgrade();
    scale.connect_value_changed(move |scale| {
        if let Some(ctx) = by_slot(&slot) {
            change(&ctx, scale.value() as u8);
        }
    });
    let slot = ctx.slot.downgrade();
    popover.connect_show(move |_| {
        if let Some(ctx) = by_slot(&slot) {
            sync(&ctx);
        }
    });
    for (name, icon, tip) in [
        ("zoom-out", "zoom-out-symbolic", mark("Zoom out")),
        ("zoom-in", "zoom-in-symbolic", mark("Zoom in")),
        ("zoom-reset", "zoom-original-symbolic", mark("Reset zoom")),
    ] {
        let control = gtk::Button::from_icon_name(icon);
        control.add_css_class("flat");
        control.set_tooltip_text(Some(&crate::tr(tip)));
        control.update_property(&[gtk::accessible::Property::Label(&crate::tr(tip))]);
        control.set_action_name(Some(&format!("win.{name}")));
        bar.append(&control);
        if name == "zoom-out" {
            bar.append(&scale);
        }
    }
    popover.add_child(&bar, "zoom");
    let scroll = gtk::EventControllerScroll::new(
        gtk::EventControllerScrollFlags::VERTICAL | gtk::EventControllerScrollFlags::DISCRETE,
    );
    scroll.set_propagation_phase(gtk::PropagationPhase::Capture);
    let slot = ctx.slot.downgrade();
    scroll.connect_scroll(move |controller, _, dy| {
        if controller
            .current_event_state()
            .contains(gtk::gdk::ModifierType::CONTROL_MASK)
            && dy != 0.
            && let Some(ctx) = by_slot(&slot)
        {
            adjust(&ctx, if dy < 0. { 1 } else { -1 });
            return Propagation::Stop;
        }
        Propagation::Proceed
    });
    ctx.slot.add_controller(scroll);
}

pub(super) fn actions(ctx: &Ctx) -> Vec<Rc<gio::SimpleAction>> {
    let extensions = gio::SimpleAction::new_stateful(
        "extensions",
        None,
        &ctx.shared.prefs.borrow().show_extensions.to_variant(),
    );
    let owner = ctx.clone();
    extensions.connect_change_state(move |action, value| {
        let Some(show) = value.and_then(glib::Variant::get::<bool>) else {
            return;
        };
        edit_prefs(&owner.shared, |p| p.show_extensions = show);
        super::super::filetypes::SHOW_EXTENSIONS.set(show);
        action.set_state(&show.to_variant());
        for tab in living() {
            tab.shared.prefs.borrow_mut().show_extensions = show;
            if let Some(window) = tab.window.upgrade() {
                state(&window, "extensions", show);
            }
            if let Some(view) = tab.view.upgrade() {
                view.rebind();
            }
            tab.columns.rebind();
        }
    });
    let mut actions = vec![Rc::new(extensions)];
    for (name, delta) in [("zoom-in", 1), ("zoom-out", -1), ("zoom-reset", 0)] {
        let action = gio::SimpleAction::new(name, None);
        let owner = ctx.clone();
        action.connect_activate(move |_, _| adjust(&owner, delta));
        actions.push(Rc::new(action));
    }
    actions
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn modes_have_independent_bounded_steps() {
        let mut prefs = Preferences::default();
        assert_eq!(pixels(&prefs, ViewMode::Grid), 64);
        assert_eq!(pixels(&prefs, ViewMode::Columns), 20);
        prefs.zoom_steps = [8, 255, 4];
        assert_eq!(pixels(&prefs, ViewMode::Grid), 256);
        assert_eq!(pixels(&prefs, ViewMode::List), 16);
        assert_eq!(pixels(&prefs, ViewMode::Columns), 40);
    }
}
