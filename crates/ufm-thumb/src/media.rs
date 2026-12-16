//! Single-frame extractors. Only the Files worker invokes these helpers.
//! Pass an opened local file, never a document-supplied URI or command line.
use super::{Job, MAX_SOURCE_BYTES, png_size, to_memfd};
use std::fs::File;
use std::io::{Read, Seek};
use std::os::unix::{fs::OpenOptionsExt, process::CommandExt};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Format {
    Video,
    Audio,
    Pdf,
    OpenDocument,
    Office,
}

fn format(path: &std::path::Path) -> Option<Format> {
    Some(
        match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
            "mp4" | "m4v" | "mov" | "mkv" | "webm" | "avi" | "oggvideo" | "ogv" | "flv" | "wmv"
            | "mpeg" | "mpg" | "m2ts" | "3gp" => Format::Video,
            "mp3" | "m4a" | "flac" | "opus" | "ogg" | "oga" | "wav" | "wma" | "mka" => {
                Format::Audio
            }
            "pdf" => Format::Pdf,
            "odt" | "ods" | "odp" | "odg" | "ott" | "ots" | "otp" => Format::OpenDocument,
            "docx" | "xlsx" | "pptx" | "docm" | "xlsm" | "pptm" => Format::Office,
            _ => return None,
        },
    )
}

#[must_use]
pub fn supported(path: &std::path::Path, length: u64) -> bool {
    match format(path) {
        Some(Format::Video | Format::Audio) => true,
        Some(_) => length <= 256 * 1024 * 1024,
        None => false,
    }
}

// Use a bounded anonymous file, so even a malformed helper response cannot fill
// a pipe while the parent waits. The child has no terminal or writable cache.
fn run(mut command: Command, input: File, cancel: &impl Fn() -> bool) -> Option<File> {
    if cancel() {
        return None;
    }
    let mut output = to_memfd(&[]).ok()?;
    command
        .stdin(input)
        .stdout(output.try_clone().ok()?)
        .stderr(Stdio::null())
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LC_ALL", "C")
        .current_dir("/");
    // SAFETY: only async-signal-safe setrlimit calls run between fork and exec.
    unsafe {
        command.pre_exec(|| {
            for (resource, bound) in [
                (libc::RLIMIT_CPU, 3),
                (libc::RLIMIT_FSIZE, 4 * 1024 * 1024),
                (libc::RLIMIT_AS, 768 * 1024 * 1024),
            ] {
                let limit = libc::rlimit {
                    rlim_cur: bound,
                    rlim_max: bound,
                };
                if libc::setrlimit(resource, &limit) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    let mut child = command.spawn().ok()?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                break;
            }
            Ok(None) if !cancel() && start.elapsed() < Duration::from_secs(5) => {
                std::thread::sleep(Duration::from_millis(12))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    output.rewind().ok()?;
    Some(output)
}

fn frame(input: File, kind: Format, size: u32, cancel: &impl Fn() -> bool) -> Option<File> {
    let mut cmd = Command::new("/usr/bin/ffmpeg");
    // Disallow playlists, network protocols and external reference tracks.
    cmd.args([
        "-nostdin",
        "-v",
        "error",
        "-threads",
        "1",
        "-filter_threads",
        "1",
        "-protocol_whitelist",
        "file",
        "-format_whitelist",
        "mov,matroska,webm,avi,ogg,flv,asf,mpeg,mpegts,mp3,flac,wav,png_pipe,jpeg_pipe",
        "-probesize",
        "4194304",
        "-analyzeduration",
        "2000000",
        "-i",
        "/proc/self/fd/0",
        "-map",
        if kind == Format::Video {
            "0:V:0"
        } else {
            "0:v:0"
        },
        "-an",
        "-sn",
        "-dn",
        "-frames:v",
        "1",
        "-vf",
    ]);
    let scale = format!("scale={size}:{size}:force_original_aspect_ratio=decrease");
    // Select a representative frame from a small downscaled batch, including
    // short clips where seeking to a fixed timestamp would miss every frame.
    cmd.arg(if kind == Format::Video {
        format!("{scale},thumbnail=12")
    } else {
        scale
    })
    .args(["-threads", "1", "-c:v", "png", "-f", "image2pipe", "pipe:1"]);
    run(cmd, input, cancel)
}

pub(super) fn extract(job: &Job, cancel: &impl Fn() -> bool) -> Option<Vec<u8>> {
    let kind = format(&job.path)?;
    let input = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&job.path)
        .ok()?;
    let meta = input.metadata().ok()?;
    if !meta.is_file() || !supported(&job.path, meta.len()) {
        return None;
    }
    let mut output = match kind {
        Format::Video | Format::Audio => frame(input, kind, job.size, cancel)?,
        Format::Pdf => {
            let mut cmd = Command::new("/usr/bin/pdftoppm");
            cmd.args(["-f", "1", "-l", "1", "-singlefile", "-png", "-scale-to"])
                .arg(job.size.to_string())
                .arg("/proc/self/fd/0");
            run(cmd, input, cancel)?
        }
        Format::Office | Format::OpenDocument => {
            let mut cmd = Command::new("/usr/bin/unzip");
            cmd.args([
                "-p",
                "/proc/self/fd/0",
                if kind == Format::OpenDocument {
                    "Thumbnails/thumbnail.png"
                } else {
                    "docProps/thumbnail.*"
                },
            ]);
            let picture = run(cmd, input, cancel)?;
            frame(picture, kind, job.size, cancel)?
        }
    };
    let mut bytes = Vec::new();
    output
        .by_ref()
        .take(MAX_SOURCE_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    let (w, h) = png_size(&bytes)?;
    (w > 0 && h > 0 && u32::from(w.max(h)) <= job.size).then_some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn large_movies_use_frame_limits_and_documents_have_an_input_limit() {
        assert!(supported(Path::new("demo.MP4"), 2_000_000_000));
        assert!(supported(Path::new("slides.pptx"), 20_000_000));
        assert!(!supported(Path::new("slides.pdf"), 300_000_000));
        assert!(!supported(Path::new("playlist.m3u8"), 12));
        assert!(!supported(Path::new("archive.zip"), 100));
    }

    #[test]
    fn cancelled_and_malformed_inputs_fall_back_to_icons() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("demo.mp4");
        std::fs::write(&path, "not a movie").unwrap();
        let job = Job::new(path, 64);
        assert!(extract(&job, &|| true).is_none());
        assert!(extract(&job, &|| false).is_none());
    }

    #[test]
    fn extract_real_media_when_fixtures_are_provided() {
        let Some(dir) = std::env::var_os("UFM_THUMB_FIXTURES") else {
            return;
        };
        for file in [
            "movie.mp4",
            "cover.mp3",
            "page.pdf",
            "sheet.ods",
            "document.docx",
        ] {
            let path = Path::new(&dir).join(file);
            for size in [32, 128] {
                let job = Job::new(&path, size);
                let png =
                    extract(&job, &|| false).unwrap_or_else(|| panic!("no preview for {file}"));
                let (w, h) = png_size(&png).unwrap();
                assert_eq!(u32::from(w.max(h)), size, "{file}");
                let cached = crate::preview(&job, || false).unwrap();
                let (w, h) = png_size(&cached).unwrap();
                assert!(u32::from(w.max(h)) >= size);
            }
        }
    }
}
