//! Getting the installer: over HTTP, from stdin, or from a local file.
use crate::util::{self, Progress, clean, human};
use anyhow::{Context, Result, bail};
use std::fs::File;
use std::io::{self, Read, Seek, Write};
use std::path::Path;
use std::sync::mpsc::{Receiver, RecvTimeoutError, sync_channel};
use std::time::{Duration, Instant};
use ureq::ResponseExt;

const ATTEMPTS: u32 = 4;
const STALL: Duration = Duration::from_secs(60);

pub fn is_url(s: &str) -> bool {
    let l = s.to_ascii_lowercase();
    l.starts_with("https://") || l.starts_with("http://")
}

struct Head {
    status: u16,
    length: Option<u64>,
    range_start: Option<u64>,
    /// Lets a resume prove it is still the same file.
    validator: Option<String>,
    name: Option<String>,
    url: String,
}

enum Msg {
    Head(Box<Head>),
    Data(Vec<u8>),
    End,
    Fail(anyhow::Error, bool),
}

/// Download `url` to `out`. Returns the best file name for it.
pub fn download(url: &str, out: &mut File) -> Result<String> {
    if url.to_ascii_lowercase().starts_with("http://") {
        eprintln!("warning: this is a plain http:// link, so the download could be tampered with");
    }
    let mut done = 0u64;
    let mut validator: Option<String> = None;
    let mut attempt = 1;
    loop {
        let rx = request(url.to_string(), done, validator.clone());
        match receive(&rx, out, &mut done, &mut validator) {
            Ok(name) => {
                out.flush()?;
                return Ok(name);
            }
            Err((e, retry)) if !retry || attempt == ATTEMPTS => return Err(e),
            Err((e, _)) => {
                eprintln!("Download interrupted ({e:#}); retrying...");
                if validator.is_none() {
                    done = 0; // can't prove a resume would match: start again
                }
                let until = Instant::now() + Duration::from_secs(1 << (attempt - 1));
                while Instant::now() < until {
                    util::check_interrupt()?;
                    std::thread::sleep(Duration::from_millis(50));
                }
                attempt += 1;
            }
        }
    }
}

/// The request runs on its own thread, so a stalled server or Ctrl-C is
/// noticed at any point, including while connecting.
fn request(url: String, from: u64, validator: Option<String>) -> Receiver<Msg> {
    let (tx, rx) = sync_channel(16);
    std::thread::spawn(move || {
        let run = || -> std::result::Result<(), (anyhow::Error, bool)> {
            let https = url.to_ascii_lowercase().starts_with("https://");
            let tls = ureq::tls::TlsConfig::builder()
                .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                .build();
            let agent: ureq::Agent = ureq::Agent::config_builder()
                .https_only(https) // also refuses a redirect down to http
                .max_redirects(10)
                .http_status_as_error(false)
                .timeout_connect(Some(Duration::from_secs(30)))
                .user_agent(concat!("tuck/", env!("CARGO_PKG_VERSION")))
                .tls_config(tls)
                .build()
                .into();
            let mut req = agent.get(&url);
            if let (true, Some(v)) = (from > 0, &validator) {
                req = req
                    .header("Range", format!("bytes={from}-"))
                    .header("If-Range", v);
            }
            let resp = req.call().map_err(|e| {
                let retry = match &e {
                    // rustls reports a bad certificate this way; it won't improve.
                    ureq::Error::Io(io) => io.kind() != io::ErrorKind::InvalidData,
                    ureq::Error::Timeout(_) | ureq::Error::ConnectionFailed => true,
                    _ => false,
                };
                (anyhow::Error::new(e).context("cannot download"), retry)
            })?;
            let h = |n: &str| {
                resp.headers()
                    .get(n)
                    .and_then(|v| v.to_str().ok())
                    .map(String::from)
            };
            let final_url = resp.get_uri().to_string();
            let head = Head {
                status: resp.status().as_u16(),
                length: h("content-length").and_then(|v| v.parse().ok()),
                range_start: h("content-range")
                    .and_then(|v| v.strip_prefix("bytes ")?.split('-').next()?.parse().ok()),
                // Weak ETags don't promise identical bytes.
                validator: h("etag")
                    .filter(|e| !e.starts_with("W/"))
                    .or_else(|| h("last-modified")),
                name: h("content-disposition")
                    .as_deref()
                    .and_then(disposition_name),
                url: final_url,
            };
            if tx.send(Msg::Head(Box::new(head))).is_err() {
                return Ok(());
            }
            let mut body = resp.into_body().into_reader();
            let mut buf = vec![0; 1 << 16];
            loop {
                let n = body.read(&mut buf).map_err(|e| (e.into(), true))?;
                let msg = if n == 0 {
                    Msg::End
                } else {
                    Msg::Data(buf[..n].to_vec())
                };
                if tx.send(msg).is_err() || n == 0 {
                    return Ok(());
                }
            }
        };
        if let Err((e, retry)) = run() {
            let _ = tx.send(Msg::Fail(e, retry));
        }
    });
    rx
}

fn receive(
    rx: &Receiver<Msg>,
    out: &mut File,
    done: &mut u64,
    validator: &mut Option<String>,
) -> std::result::Result<String, (anyhow::Error, bool)> {
    let fatal = |e: anyhow::Error| (e, false);
    let head = match next(rx)? {
        Msg::Head(h) => h,
        Msg::Fail(e, retry) => return Err((e, retry)),
        _ => return Err(fatal(anyhow::anyhow!("unexpected reply"))),
    };
    match head.status {
        206 if head.range_start == Some(*done) => {}
        200 => *done = 0, // a fresh copy, whatever we asked for
        s => {
            let retry = matches!(s, 408 | 429 | 500 | 502 | 503 | 504);
            return Err((
                anyhow::anyhow!("the server answered {s} for {}", clean(&head.url)),
                retry,
            ));
        }
    }
    *validator = head.validator.clone();
    let io = |e: io::Error| {
        (
            anyhow::Error::new(e).context("cannot save the download"),
            false,
        )
    };
    out.set_len(*done).map_err(io)?;
    out.seek(io::SeekFrom::Start(*done)).map_err(io)?;
    let total = head.length.map(|l| l.saturating_add(*done));
    if let Some(t) = total {
        let s = rustix::fs::fstatvfs(&*out).map_err(|e| io(e.into()))?;
        let free = s.f_bavail.saturating_mul(s.f_frsize);
        if t - *done > free {
            return Err(fatal(anyhow::anyhow!(
                "not enough disk space: the download is {}, {} free",
                human(t),
                human(free)
            )));
        }
    }
    let mut bar = Progress::new(total);
    loop {
        match next(rx)? {
            Msg::Data(d) => {
                out.write_all(&d).map_err(io)?;
                *done += d.len() as u64;
                bar.update(*done);
            }
            Msg::End => break,
            Msg::Fail(e, retry) => return Err((e, retry)),
            Msg::Head(_) => return Err(fatal(anyhow::anyhow!("unexpected reply"))),
        }
    }
    if let Some(t) = total.filter(|t| t != done) {
        return Err((
            anyhow::anyhow!("got {} of {}", human(*done), human(t)),
            true,
        ));
    }
    Ok(head.name.unwrap_or_else(|| url_name(&head.url)))
}

fn next(rx: &Receiver<Msg>) -> std::result::Result<Msg, (anyhow::Error, bool)> {
    let start = Instant::now();
    loop {
        util::check_interrupt().map_err(|e| (e, false))?;
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(m) => return Ok(m),
            Err(RecvTimeoutError::Timeout) if start.elapsed() < STALL => {}
            Err(_) => return Err((anyhow::anyhow!("the server stopped responding"), true)),
        }
    }
}

fn url_name(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let path = path.split_once("://").map_or(path, |(_, p)| p);
    let last = path
        .split_once('/')
        .map_or("", |(_, p)| p)
        .rsplit('/')
        .next()
        .unwrap_or("");
    percent_decode(last)
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let hex = (b[i] == b'%')
            .then(|| b.get(i + 1..i + 3))
            .flatten()
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        out.push(hex.unwrap_or(b[i]));
        i += if hex.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The name only feeds a guess and is validated later, never used as a path.
fn disposition_name(v: &str) -> Option<String> {
    let mut plain = None;
    for part in v.split(';').skip(1) {
        let Some((k, val)) = part.trim().split_once('=') else {
            continue;
        };
        let val = val.trim().trim_matches('"');
        match k.trim().to_ascii_lowercase().as_str() {
            "filename*" => {
                return val
                    .rsplit('\'')
                    .next()
                    .map(percent_decode)
                    .filter(|n| !n.is_empty());
            }
            "filename" => plain = Some(val.to_string()),
            _ => {}
        }
    }
    plain.filter(|n| !n.is_empty())
}

/// Run the user's curl command, saving its output to `out`. Unlike a pipe, this
/// sees whether curl succeeded. Returns a file name and the URL.
pub fn curl(args: &[String], out: &Path) -> Result<(String, String)> {
    let headers = out.with_extension("headers");
    let mut c = std::process::Command::new("curl");
    c.args(["--fail", "--location", "--output"]).arg(out);
    if !args
        .iter()
        .any(|a| a.to_ascii_lowercase().starts_with("http://"))
    {
        c.args(["--proto-redir", "=https"]);
    }
    // The user's options come next; ours that must win come last.
    let run = c
        .args(args)
        .arg("--dump-header")
        .arg(&headers)
        .args(["--write-out", "%{url_effective}"])
        .stderr(std::process::Stdio::inherit())
        .output()
        .context("cannot run curl")?;
    util::check_interrupt()?;
    if !run.status.success() {
        bail!("curl failed, so nothing was installed");
    }
    if !out.exists() {
        bail!("curl saved nothing; leave out options that choose the output file");
    }
    let url = String::from_utf8_lossy(&run.stdout).trim().to_string();
    let headers = std::fs::read(&headers).unwrap_or_default();
    let name = String::from_utf8_lossy(&headers)
        .lines()
        .filter_map(|l| l.split_once(':'))
        .filter(|(k, _)| k.trim().eq_ignore_ascii_case("content-disposition"))
        .filter_map(|(_, v)| disposition_name(v))
        .next_back();
    let name = name.unwrap_or_else(|| url_name(&url));
    // Remember the address the user knows, not where it redirected to.
    let typed = args
        .iter()
        .rev()
        .find(|a| a.starts_with("https://") || a.starts_with("http://"));
    Ok((name, typed.cloned().unwrap_or(url)))
}

pub fn from_stdin(out: &mut File) -> Result<()> {
    let stdin = io::stdin();
    if rustix::termios::isatty(&stdin) {
        bail!("'-' reads a download from a pipe, for example: curl -fL URL | tuck -");
    }
    let mut lock = stdin.lock();
    let mut buf = vec![0; 1 << 16];
    loop {
        util::wait_readable(&rustix::stdio::stdin())?;
        let n = lock.read(&mut buf).context("cannot read stdin")?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n])
            .context("cannot save the download")?;
    }
    if out.metadata()?.len() == 0 {
        bail!("nothing arrived on stdin; did the download fail?");
    }
    Ok(())
}

pub fn sha256(f: &mut File) -> Result<String> {
    use sha2::{Digest, Sha256};
    f.rewind()?;
    let mut h = Sha256::new();
    let mut buf = vec![0; 1 << 16];
    loop {
        util::check_interrupt()?;
        match f.read(&mut buf)? {
            0 => break,
            n => h.update(&buf[..n]),
        }
    }
    f.rewind()?;
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

pub fn local_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names() {
        assert_eq!(
            url_name("https://x.org/a/b%2Bc.tar.gz?token=1#f"),
            "b+c.tar.gz"
        );
        assert_eq!(url_name("https://x.org"), "");
        assert_eq!(url_name("https://x.org/%zz%4"), "%zz%4");
        assert_eq!(
            disposition_name("attachment; filename=\"a b.zip\"").as_deref(),
            Some("a b.zip")
        );
        assert_eq!(
            disposition_name("attachment; filename=x; filename*=UTF-8''n%C3%A9.zip").as_deref(),
            Some("né.zip")
        );
        assert_eq!(disposition_name("inline"), None);
    }
}
