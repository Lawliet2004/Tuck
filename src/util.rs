//! Small helpers: interruption, durable writes, progress and failure injection.
use anyhow::{Context, Result, bail};
use std::fs::{self, File, OpenOptions};
use std::io::{self, IsTerminal, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

static INTERRUPTED: OnceLock<Arc<AtomicBool>> = OnceLock::new();

/// Turn Ctrl-C and SIGTERM into a flag, so an install cleans up after itself.
pub fn install_signal_handlers() -> Result<()> {
    let flag = INTERRUPTED.get_or_init(Default::default);
    for sig in [
        signal_hook::consts::SIGINT,
        signal_hook::consts::SIGTERM,
        signal_hook::consts::SIGHUP,
    ] {
        signal_hook::flag::register(sig, Arc::clone(flag))?;
    }
    Ok(())
}

pub fn interrupted() -> bool {
    INTERRUPTED.get().is_some_and(|f| f.load(Ordering::Relaxed))
}

#[derive(Debug)]
pub struct Interrupted;
impl std::fmt::Display for Interrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("interrupted; unfinished work was undone")
    }
}
impl std::error::Error for Interrupted {}

/// tuck could not finish or undo a system change; the text says how to repair it.
#[derive(Debug)]
pub struct NeedsAttention(pub String);
impl std::fmt::Display for NeedsAttention {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for NeedsAttention {}

pub fn check_interrupt() -> Result<()> {
    if interrupted() {
        return Err(Interrupted.into());
    }
    Ok(())
}

/// A reader that stops at a byte limit and notices Ctrl-C.
pub struct Guarded<R> {
    inner: R,
    left: u64,
}
impl<R> Guarded<R> {
    pub fn new(inner: R, limit: u64) -> Self {
        Self { inner, left: limit }
    }
}
impl<R: Read> Read for Guarded<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if interrupted() {
            return Err(io::Error::other(Interrupted));
        }
        let n = self.inner.read(buf)?;
        self.left = self.left.checked_sub(n as u64).ok_or_else(|| {
            io::Error::other("unpacks to more data than allowed (disk space or bomb limit)")
        })?;
        Ok(n)
    }
}

/// Every filesystem mutation in a transaction passes through here. In normal
/// builds it does nothing; with `failpoints`, step N can be made to die or fail.
#[cfg(not(feature = "failpoints"))]
#[inline(always)]
pub fn step() -> Result<()> {
    Ok(())
}
#[cfg(feature = "failpoints")]
pub fn step() -> Result<()> {
    use std::sync::atomic::AtomicU32;
    static N: AtomicU32 = AtomicU32::new(0);
    let n = N.fetch_add(1, Ordering::SeqCst) + 1;
    let at = |var: &str| std::env::var(var).ok().and_then(|v| v.parse::<u32>().ok());
    if at("TUCK_KILL_AT") == Some(n) {
        let _ =
            rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::KILL);
    }
    if at("TUCK_FAIL_AT") == Some(n) {
        bail!("injected failure at step {n}");
    }
    Ok(())
}

pub fn fsync_dir(dir: &Path) -> Result<()> {
    File::open(dir)
        .and_then(|d| d.sync_all())
        .with_context(|| format!("cannot sync {}", dir.display()))
}

/// Replace `path` so that a crash leaves either the old or the new content.
pub fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let dir = path.parent().context("path has no parent")?;
    let tmp = path.with_extension("tmp");
    let write = || -> io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()
    };
    write().with_context(|| format!("cannot write {}", tmp.display()))?;
    step()?;
    fs::rename(&tmp, path).with_context(|| format!("cannot write {}", path.display()))?;
    fsync_dir(dir)
}

/// Remove a file, treating "already gone" as success.
pub fn remove_file_if_present(p: &Path) -> Result<()> {
    match fs::remove_file(p) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("cannot remove {}", p.display()))
        }
        _ => Ok(()),
    }
}

pub fn human(bytes: u64) -> String {
    let mut v = bytes as f64;
    for unit in ["B", "KB", "MB", "GB"] {
        if v < 1000.0 {
            return if unit == "B" {
                format!("{bytes} B")
            } else {
                format!("{v:.1} {unit}")
            };
        }
        v /= 1000.0;
    }
    format!("{v:.1} TB")
}

/// Strip control characters from remote or archive-supplied text before it
/// reaches the terminal.
pub fn clean(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

pub struct Progress {
    total: Option<u64>,
    last: Instant,
    on: bool,
}
impl Progress {
    pub fn new(total: Option<u64>) -> Self {
        Self {
            total,
            last: Instant::now(),
            on: io::stderr().is_terminal(),
        }
    }
    pub fn update(&mut self, done: u64) {
        if self.on && self.last.elapsed() > Duration::from_millis(100) {
            self.last = Instant::now();
            match self.total {
                Some(t) if t > 0 => eprint!(
                    "\r\x1b[K  {} / {} ({}%)",
                    human(done),
                    human(t),
                    done.saturating_mul(100) / t
                ),
                _ => eprint!("\r\x1b[K  {}", human(done)),
            }
        }
    }
}
impl Drop for Progress {
    fn drop(&mut self) {
        if self.on {
            eprint!("\r\x1b[K");
        }
    }
}

/// Wait until `fd` is readable, noticing Ctrl-C (a plain read would restart).
pub fn wait_readable(fd: &impl std::os::fd::AsFd) -> Result<()> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    let tick = Timespec {
        tv_sec: 0,
        tv_nsec: 200_000_000,
    };
    loop {
        check_interrupt()?;
        match poll(&mut [PollFd::new(fd, PollFlags::IN)], Some(&tick)) {
            Ok(0) | Err(rustix::io::Errno::INTR) => {}
            Ok(_) => return Ok(()),
            Err(e) => return Err(io::Error::from(e).into()),
        }
    }
}

/// Ask on the terminal itself, so it works even when stdin is a download.
pub fn ask(question: &str) -> Result<String> {
    let Ok(mut tty) = OpenOptions::new().read(true).write(true).open("/dev/tty") else {
        bail!("no terminal to ask on; pass -y to accept the plan");
    };
    write!(tty, "{question}")?;
    tty.flush()?;
    wait_readable(&tty)?;
    let mut buf = [0u8; 256];
    let n = tty.read(&mut buf)?;
    if n == 0 {
        bail!("no answer given");
    }
    Ok(String::from_utf8_lossy(&buf[..n]).trim().to_string())
}
