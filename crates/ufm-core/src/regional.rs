//! Only GUI processes install the desktop formatter. Headless workers and
//! machine output keep stable representations.
type Format = fn(i32, f64) -> Option<String>;
static FORMAT: std::sync::OnceLock<Format> = std::sync::OnceLock::new();

pub fn install(format: Format) {
    let _ = FORMAT.set(format);
}

pub fn render(style: i32, value: f64) -> Option<String> {
    FORMAT.get()?(style, value)
}

pub fn number(value: f64, digits: usize) -> String {
    render(3 + digits as i32, value).unwrap_or_else(|| format!("{value:.digits$}"))
}
