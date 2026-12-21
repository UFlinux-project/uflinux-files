//! Private one-shot protocol. The service remains the only owner of the bus.
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use ufm_index::CrawlStats;
use ufm_search::{Engine, Error, IndexConfig, Progress, Result, Root};

const VERSION: u8 = 1;
const LIMIT: usize = 1024 * 1024;

#[derive(Serialize, Deserialize)]
struct Job {
    version: u8,
    parent: u32,
    config: IndexConfig,
    task: Work,
}
#[derive(Serialize, Deserialize)]
enum Work {
    Files(Vec<Root>),
    Apps,
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Progress(Progress),
    Complete(CrawlStats),
    Failed(String),
}

fn send(reply: Reply) -> Result<()> {
    let mut pipe = std::io::stdout().lock();
    serde_json::to_writer(&mut pipe, &reply)?;
    pipe.write_all(b"\n")?;
    pipe.flush()?;
    Ok(())
}

pub fn child() -> Result<()> {
    // SAFETY: scalar prctl arguments. Check parent identity after installing
    // the death signal to cover a crash between spawn and worker startup.
    if unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let mut input = Vec::new();
    std::io::stdin()
        .take(LIMIT as u64 + 1)
        .read_to_end(&mut input)?;
    if input.len() > LIMIT {
        return Err(Error::Protocol("indexing job too large".into()));
    }
    let job: Job = serde_json::from_slice(&input)?;
    drop(input);
    // SAFETY: getppid has no arguments.
    if job.version != VERSION || unsafe { libc::getppid() } as u32 != job.parent {
        return Err(Error::Protocol("invalid indexing job".into()));
    }
    let result = Engine::open(job.config).and_then(|engine| {
        let Work::Files(roots) = job.task else {
            return engine.write_apps();
        };
        engine.write_bulk(&roots, &mut |p| {
            let _ = send(Reply::Progress(p.clone()));
        })
    });
    send(match result {
        Ok(stats) => Reply::Complete(stats),
        Err(error) => Reply::Failed(error.to_string()),
    })
}

struct Running(Child);
impl Drop for Running {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            // SAFETY: a dedicated process group, still owned and unreaped,
            // includes any outstanding document extractor.
            unsafe {
                libc::kill(-(self.0.id() as i32), libc::SIGKILL);
            }
            let _ = self.0.wait();
        }
    }
}

pub fn run(
    config: &IndexConfig,
    roots: Option<&[Root]>,
    progress: &mut dyn FnMut(&Progress),
    checkpoint: &dyn Fn() -> Result<()>,
) -> Result<Option<CrawlStats>> {
    checkpoint()?;
    let input = serde_json::to_vec(&Job {
        version: VERSION,
        parent: std::process::id(),
        config: config.clone(),
        task: roots.map_or(Work::Apps, |list| Work::Files(list.to_owned())),
    })?;
    if input.len() > LIMIT {
        return Ok(None);
    }
    // The daemon may have been replaced by a package update. Run the
    // exact same binary so the protocol and indexing policy stay in sync.
    let child = Command::new("/proc/self/exe")
        // Match only the bulk worker in the desktop scheduling rules.
        .arg0("uflinux-search-index-worker")
        .arg("--index-worker")
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn();
    let Ok(child) = child else { return Ok(None) };
    let mut running = Running(child);
    running
        .0
        .stdin
        .take()
        .ok_or(Error::Cancelled)?
        .write_all(&input)?;
    let mut pipe = running.0.stdout.take().ok_or(Error::Cancelled)?;
    let mut poll = libc::pollfd {
        fd: pipe.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let mut buf = [0u8; 8192];
    let mut line = Vec::new();
    let mut result = None;
    loop {
        checkpoint()?;
        // SAFETY: poll references one live descriptor for this call.
        match unsafe { libc::poll(&mut poll, 1, 25) } {
            0 => continue,
            -1 => {
                let e = std::io::Error::last_os_error();
                if e.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e.into());
            }
            _ => {}
        }
        let count = pipe.read(&mut buf)?;
        if count == 0 {
            break;
        }
        for &byte in &buf[..count] {
            if result.is_some() || line.len() >= LIMIT {
                return Err(Error::Protocol("invalid indexing response".into()));
            }
            if byte != b'\n' {
                line.push(byte);
                continue;
            }
            match serde_json::from_slice::<Reply>(&line)? {
                Reply::Progress(p) => progress(&p),
                Reply::Complete(stats) => result = Some(stats),
                Reply::Failed(message) => return Err(Error::Search(message)),
            }
            line.clear();
        }
    }
    if !running.0.wait()?.success() || !line.is_empty() || result.is_none() {
        return Err(Error::Search(
            "index worker exited before completing the scan".into(),
        ));
    }
    Ok(result)
}
