//! GIO menu models shared by the GTK browser and the headless desktop provider.
//! The provider only returns menu descriptions. Files owns command dispatch.
pub mod create;
pub mod desktop;
pub mod links;
pub mod popup;

pub fn init_locale() {
    gettextrs::setlocale(gettextrs::LocaleCategory::LcAll, "");
    let _ = gettextrs::bindtextdomain(
        "uflinux-files",
        option_env!("LOCALEDIR").unwrap_or("/usr/share/locale"),
    );
    let _ = gettextrs::bind_textdomain_codeset("uflinux-files", "UTF-8");
}

const fn mark(label: &str) -> &str {
    label
}

pub fn tr(message: &str) -> String {
    if message.is_empty() {
        return String::new();
    }
    gettextrs::dgettext("uflinux-files", message)
}
