//! A launcher drag never exports a file list, path or executable command.
//! The shell and Files use different GTK bindings, with this shared MIME contract.
use gtk::{gdk, prelude::*};

pub const MIME: &str = "application/x-uflinux-application-id";

#[derive(Clone, glib::Boxed)]
#[boxed_type(name = "UflinuxApplicationDrag")]
pub struct AppId(pub String);

pub fn app_type() -> glib::Type {
    let ty = AppId::static_type();
    static REGISTER: std::sync::Once = std::sync::Once::new();
    REGISTER.call_once(|| {
        gdk::content_register_deserializer::<(), _>(MIME, ty, |reader, _| {
            // gdk4-rs 0.10/0.11 wraps the borrowed callback argument with
            // from_glib_full. Balance that extra unref so GDK still owns the
            // deserializer when its completion idle runs.
            std::mem::forget(reader.clone());
            let task = reader.clone();
            reader.input_stream().read_all_async(
                [0u8; 256],
                reader.priority(),
                reader.cancellable().as_ref(),
                move |result| {
                    if let Ok((bytes, len, None)) = result
                        && len < bytes.len()
                        && let Ok(id) = std::str::from_utf8(&bytes[..len])
                        && valid(id)
                    {
                        task.set_value(AppId(id.into()).to_value());
                        task.return_success();
                    } else {
                        task.return_error(glib::Error::new(
                            gio::IOErrorEnum::InvalidData,
                            "Invalid application ID",
                        ));
                    }
                },
            );
        });
    });
    ty
}

pub fn valid(id: &str) -> bool {
    id.ends_with(".desktop")
        && id.len() <= 255
        && !id.starts_with('.')
        && !id.contains('/')
        && !id.chars().any(char::is_control)
}

pub fn content(id: &str) -> Option<gdk::ContentProvider> {
    valid(id).then(|| {
        gdk::ContentProvider::new_union(&[
            gdk::ContentProvider::for_value(&AppId(id.into()).to_value()),
            gdk::ContentProvider::for_bytes(MIME, &glib::Bytes::from(id.as_bytes())),
        ])
    })
}
