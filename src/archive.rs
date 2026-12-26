//! Format detection by content, and extraction that assumes a hostile archive.
use crate::elf;
use crate::util::{self, Guarded, clean, human};
use anyhow::{Context, Result, anyhow, bail};
use backhand::{FilesystemReader, InnerNode};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Component, Path, PathBuf};

const MAX_ENTRIES: usize = 1_000_000;
/// Always leave this much disk space free.
const HEADROOM: u64 = 256 << 20;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Comp {
    None,
    Gz,
    Xz,
    Zst,
    Bz2,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Format {
    Elf,
    /// One compressed executable, such as `tool.gz`.
    PackedElf(Comp),
    Tar(Comp),
    Zip,
    Deb,
    AppImage,
}

impl Format {
    pub fn describe(self) -> &'static str {
        match self {
            Self::Elf | Self::PackedElf(_) => "standalone executable",
            Self::Tar(_) => "tar archive",
            Self::Zip => "zip archive",
            Self::Deb => "Debian package",
            Self::AppImage => "AppImage",
        }
    }
}

fn read_head(r: &mut impl Read, n: u64) -> io::Result<Vec<u8>> {
    let mut b = Vec::new();
    r.take(n).read_to_end(&mut b)?;
    Ok(b)
}

pub fn detect(f: &mut File) -> Result<Format> {
    f.rewind()?;
    let head = read_head(f, 4096)?;
    f.rewind()?;
    if head.is_empty() {
        bail!("the file is empty");
    }
    let comp = match &head[..] {
        h if is_appimage(h) => return Ok(Format::AppImage),
        h if h.starts_with(b"\x7fELF") => return Ok(Format::Elf),
        h if h.starts_with(b"PK\x03\x04") => return Ok(Format::Zip),
        h if h.starts_with(b"!<arch>\n") && h.get(8..21) == Some(b"debian-binary") => {
            return Ok(Format::Deb);
        }
        [0x1f, 0x8b, ..] => Comp::Gz,
        [0xfd, b'7', b'z', b'X', b'Z', 0, ..] => Comp::Xz,
        [0x28, 0xb5, 0x2f, 0xfd, ..] => Comp::Zst,
        h if h.starts_with(b"BZh") => Comp::Bz2,
        h if is_tar(h) => return Ok(Format::Tar(Comp::None)),
        h => return Err(reject(h)),
    };
    let inner = read_head(&mut decoder(comp, f.try_clone()?)?, 4096)
        .context("the file is damaged or incomplete")?;
    f.rewind()?;
    if inner.starts_with(b"\x7fELF") {
        check_elf_head(&inner)?;
        Ok(Format::PackedElf(comp))
    } else if is_tar(&inner) {
        Ok(Format::Tar(comp))
    } else {
        Err(anyhow!(
            "this is a compressed file, but it holds neither an archive nor a program"
        ))
    }
}

pub fn is_appimage(head: &[u8]) -> bool {
    head.starts_with(b"\x7fELF") && matches!(head.get(8..11), Some(b"AI\x01" | b"AI\x02"))
}

fn check_elf_head(h: &[u8]) -> Result<()> {
    if is_appimage(h) {
        bail!("this is a compressed AppImage; decompress it first");
    }
    Ok(())
}

/// Explain what the file is, since "unknown format" helps nobody.
fn reject(h: &[u8]) -> anyhow::Error {
    let text = String::from_utf8_lossy(h);
    let start = text.trim_start_matches('\u{feff}').trim_start();
    let lower = start.to_ascii_lowercase();
    if ["<!doctype", "<html", "<head", "<body", "<!--"]
        .iter()
        .any(|p| lower.starts_with(p))
    {
        // ASCII lowercasing keeps byte offsets, so they index `start` too.
        let title = lower.find("<title").and_then(|a| {
            let from = a + lower[a..].find('>')? + 1;
            Some(clean(
                start
                    .get(from..from + lower[from..].find("</title")?)?
                    .trim(),
            ))
        });
        return match title {
            Some(t) if !t.is_empty() => anyhow!("this is a web page (\"{t}\"), not an app"),
            _ => anyhow!("this is a web page, not an app"),
        };
    }
    if h.starts_with(b"!<arch>\n") {
        return anyhow!("this is a static library, not an app");
    }
    if h.starts_with(&[0xed, 0xab, 0xee, 0xdb]) {
        return anyhow!("this is an .rpm package, which tuck doesn't support");
    }
    if h.starts_with(b"flatpak\0") || h.starts_with(b"xdg-app\0") {
        return anyhow!("this is a Flatpak bundle; tuck doesn't support those yet");
    }
    if h.starts_with(b"7z\xbc\xaf\x27\x1c") {
        return anyhow!("this is a 7z archive, which tuck doesn't support");
    }
    if h.starts_with(b"MZ") {
        return anyhow!("this is a Windows program");
    }
    if h.starts_with(b"#!") {
        return anyhow!(
            "this is a script. tuck can't track or undo what an install script does, so it won't run one"
        );
    }
    if start.starts_with(['{', '[']) || start.starts_with("<?xml") {
        return anyhow!("this is a data response from a server, not an app");
    }
    anyhow!("this isn't a format tuck recognises")
}

fn is_tar(h: &[u8]) -> bool {
    let Some(b) = h.get(..512) else { return false };
    let Ok(field) = std::str::from_utf8(&b[148..156]) else {
        return false;
    };
    let Ok(want) = u64::from_str_radix(field.trim_matches(['\0', ' ']), 8) else {
        return false;
    };
    let sum: u64 = b
        .iter()
        .enumerate()
        .map(|(i, &c)| {
            if (148..156).contains(&i) {
                32
            } else {
                u64::from(c)
            }
        })
        .sum();
    want == sum && b[0] != 0
}

fn decoder(c: Comp, f: File) -> Result<Box<dyn Read>> {
    let r = BufReader::with_capacity(1 << 16, f);
    Ok(match c {
        Comp::None => Box::new(r),
        Comp::Gz => Box::new(flate2::bufread::MultiGzDecoder::new(r)),
        Comp::Xz => Box::new(liblzma::bufread::XzDecoder::new_multi_decoder(r)),
        Comp::Zst => Box::new(zstd::stream::read::Decoder::with_buffer(r)?),
        Comp::Bz2 => Box::new(bzip2::bufread::MultiBzDecoder::new(r)),
    })
}

/// Unpack into the empty folder `dest`. Returns the folder that holds the app.
pub fn unpack(f: &mut File, format: Format, dest: &Path, single: &str) -> Result<PathBuf> {
    let packed = f.metadata()?.len();
    let limit = size_limit(dest, packed)?;
    f.rewind()?;
    let mut x = Extractor {
        dest,
        links: BTreeMap::new(),
        hard: Vec::new(),
        count: 0,
    };
    match format {
        Format::Elf | Format::PackedElf(_) => {
            let c = if let Format::PackedElf(c) = format {
                c
            } else {
                Comp::None
            };
            let mut r = Guarded::new(decoder(c, f.try_clone()?)?, limit);
            x.file(Path::new(single), &mut r, true)
                .context("cannot unpack")?;
            return Ok(dest.to_path_buf());
        }
        Format::Tar(c) => x.tar(Guarded::new(decoder(c, f.try_clone()?)?, limit))?,
        Format::Zip => x.zip(f, limit)?,
        Format::Deb | Format::AppImage => bail!("this kind of file isn't unpacked here"),
    }
    x.finish()?;
    let root = strip_root(dest)?;
    check_links(&root)?;
    Ok(root)
}

/// Unpack an AppImage's filesystem into the empty folder `dest`.
pub fn unpack_squashfs(fs: &FilesystemReader<'_>, packed: u64, dest: &Path) -> Result<()> {
    let limit = size_limit(dest, packed)?;
    let mut x = Extractor {
        dest,
        links: BTreeMap::new(),
        hard: Vec::new(),
        count: 0,
    };
    let mut left = limit;
    for n in fs.files() {
        x.tick()?;
        let rel = safe_path(
            n.fullpath
                .strip_prefix("/")
                .unwrap_or(&n.fullpath)
                .as_os_str()
                .as_bytes(),
        )?;
        match &n.inner {
            InnerNode::Dir(_) => x.dir(&rel)?,
            InnerNode::Symlink(l) => x.link(rel, l.link.as_os_str().as_bytes())?,
            InnerNode::File(f) => {
                let mut r = Guarded::new(fs.file(f).reader(), left);
                x.file(&rel, &mut r, n.header.permissions & 0o111 != 0)?;
                left = left.saturating_sub(f.file_len() as u64);
            }
            _ => bail!(
                "the AppImage contains a device or other special file: {}",
                show(&rel)
            ),
        }
    }
    x.finish()?;
    // Packaging tools often leave links to the build machine's files. They
    // mean nothing here, so drop them rather than refuse the app.
    for (rel, t) in walk(dest)? {
        if t.is_symlink() && !stays_inside(dest, &rel) {
            util::remove_file_if_present(&dest.join(rel))?;
        }
    }
    Ok(())
}

pub fn clean_path(p: &Path) -> String {
    show(p)
}

fn size_limit(dest: &Path, packed: u64) -> Result<u64> {
    let s = rustix::fs::statvfs(dest)
        .map_err(io::Error::from)
        .context("cannot read free space")?;
    let free = s.f_bavail.saturating_mul(s.f_frsize);
    if free < HEADROOM.saturating_add(packed) {
        bail!("not enough disk space: {} free", human(free));
    }
    // Real apps compress a few times over, never hundreds.
    Ok((free - HEADROOM).min(packed.saturating_mul(200).max(1 << 30)))
}

struct Extractor<'a> {
    dest: &'a Path,
    /// Created last: while files are written the tree has no symlinks, so no
    /// entry can be redirected out of it.
    links: BTreeMap<PathBuf, PathBuf>,
    hard: Vec<(PathBuf, PathBuf)>,
    count: usize,
}

fn safe_path(raw: &[u8]) -> Result<PathBuf> {
    let p = Path::new(OsStr::from_bytes(raw));
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::Normal(n) => out.push(n),
            Component::CurDir => {}
            _ => bail!("unsafe path in archive: {}", clean(&p.to_string_lossy())),
        }
    }
    Ok(out)
}

impl Extractor<'_> {
    fn tick(&mut self) -> Result<()> {
        self.count += 1;
        if self.count > MAX_ENTRIES {
            bail!("the archive has too many files");
        }
        util::check_interrupt()
    }

    fn dir(&self, rel: &Path) -> Result<()> {
        fs::create_dir_all(self.dest.join(rel))
            .with_context(|| format!("cannot create {}", show(rel)))
    }

    fn file(&mut self, rel: &Path, r: &mut impl Read, exec: bool) -> Result<()> {
        if let Some(p) = rel.parent() {
            self.dir(p)?;
        }
        self.links.remove(rel);
        let path = self.dest.join(rel);
        util::remove_file_if_present(&path)?; // a later entry replaces an earlier one
        let mut out = File::options()
            .write(true)
            .create_new(true)
            .open(&path)
            .with_context(|| format!("cannot create {}", show(rel)))?;
        io::copy(r, &mut out).with_context(|| format!("cannot unpack {}", show(rel)))?;
        // Fixed modes: no setuid, and nothing the owner can't delete.
        out.set_permissions(fs::Permissions::from_mode(if exec { 0o755 } else { 0o644 }))?;
        Ok(())
    }

    fn link(&mut self, rel: PathBuf, target: &[u8]) -> Result<()> {
        if rel.as_os_str().is_empty() || target.is_empty() {
            bail!("damaged link in archive");
        }
        util::remove_file_if_present(&self.dest.join(&rel))?;
        self.links
            .insert(rel, PathBuf::from(OsStr::from_bytes(target)));
        Ok(())
    }

    fn tar(&mut self, r: impl Read) -> Result<()> {
        let damaged = "the archive is damaged or incomplete";
        let mut a = tar::Archive::new(r);
        for e in a.entries()? {
            self.tick()?;
            let mut e = e.context(damaged)?;
            let kind = e.header().entry_type();
            if kind.is_pax_global_extensions() {
                continue;
            }
            let rel = safe_path(&e.path_bytes())?;
            if kind.is_dir() {
                self.dir(&rel)?;
            } else if kind.is_symlink() {
                let t = e.link_name_bytes().context(damaged)?.into_owned();
                self.link(rel, &t)?;
            } else if kind.is_hard_link() {
                let t = safe_path(&e.link_name_bytes().context(damaged)?)?;
                self.hard.push((rel, t));
            } else if kind.is_file() || kind.is_contiguous() || kind.is_gnu_sparse() {
                let exec = e.header().mode().unwrap_or(0) & 0o111 != 0;
                self.file(&rel, &mut e, exec)?;
            } else {
                bail!(
                    "the archive contains a device or other special file: {}",
                    show(&rel)
                );
            }
        }
        // Read past tar's end marker so the compressor's checksum is verified.
        io::copy(&mut a.into_inner(), &mut io::sink()).context(damaged)?;
        Ok(())
    }

    fn zip(&mut self, f: &mut File, limit: u64) -> Result<()> {
        f.seek(SeekFrom::Start(0))?;
        let damaged = "the zip file is damaged or incomplete";
        let mut z = zip::ZipArchive::new(BufReader::new(f.try_clone()?)).context(damaged)?;
        let mut left = limit;
        for i in 0..z.len() {
            self.tick()?;
            let mut e = z.by_index(i).context(
                "cannot read the zip file (damaged, encrypted or an unsupported method)",
            )?;
            let rel = safe_path(e.name_raw())?;
            let mode = e.unix_mode().unwrap_or(0);
            match mode & 0o170_000 {
                0o120_000 => {
                    let t = read_head(&mut e, 4096).context(damaged)?;
                    self.link(rel, &t)?;
                }
                _ if e.is_dir() => self.dir(&rel)?,
                0 | 0o100_000 => {
                    let mut g = Guarded::new(&mut e, left);
                    self.file(&rel, &mut g, mode & 0o111 != 0)?;
                    left = left.saturating_sub(fs::metadata(self.dest.join(&rel))?.len());
                }
                _ => bail!("the zip contains a special file: {}", show(&rel)),
            }
        }
        Ok(())
    }

    fn finish(mut self) -> Result<()> {
        for (rel, target) in &std::mem::take(&mut self.hard) {
            let (from, to) = (self.dest.join(target), self.dest.join(rel));
            if from == to {
                continue;
            }
            if let Some(t) = self.links.get(target).cloned() {
                // A hard link to a symlink only means the same thing beside it.
                if rel.parent() != target.parent() {
                    bail!("unsupported hard link in archive: {}", show(rel));
                }
                // Queued, not created: a later entry must not be written through it.
                self.links.insert(rel.clone(), t);
                continue;
            }
            if let Some(p) = to.parent() {
                fs::create_dir_all(p)?;
            }
            util::remove_file_if_present(&to)?;
            fs::hard_link(&from, &to)
                .with_context(|| format!("broken hard link in archive: {}", show(rel)))?;
        }
        for (rel, target) in &self.links {
            let at = self.dest.join(rel);
            if let Some(p) = at.parent() {
                fs::create_dir_all(p)?;
            }
            symlink(target, &at)
                .with_context(|| format!("conflicting entries for {}", show(rel)))?;
        }
        Ok(())
    }
}

fn show(p: &Path) -> String {
    clean(&p.to_string_lossy())
}

/// `app-1.2/…` becomes the app itself; a lone `bin/` stays as it is.
fn strip_root(dest: &Path) -> Result<PathBuf> {
    let mut it = fs::read_dir(dest)?;
    let Some(first) = it.next().transpose()? else {
        bail!("the archive is empty")
    };
    let layout = ["bin", "lib", "share"]
        .iter()
        .any(|n| first.file_name() == *n);
    if it.next().is_none() && first.file_type()?.is_dir() && !layout {
        return Ok(first.path());
    }
    Ok(dest.to_path_buf())
}

/// Files and symlinks below `root`, as relative paths, in a stable order.
pub fn walk(root: &Path) -> Result<Vec<(PathBuf, fs::FileType)>> {
    let mut out = Vec::new();
    let mut todo = vec![PathBuf::new()];
    while let Some(d) = todo.pop() {
        for e in fs::read_dir(root.join(&d))? {
            let e = e?;
            let rel = d.join(e.file_name());
            let t = e.file_type()?;
            if t.is_dir() {
                todo.push(rel);
            } else {
                out.push((rel, t));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

fn check_links(root: &Path) -> Result<()> {
    for (rel, t) in walk(root)? {
        if t.is_symlink() && !stays_inside(root, &rel) {
            bail!(
                "the archive has a link that points outside it: {}",
                show(&rel)
            );
        }
    }
    Ok(())
}

/// Follow `rel` one component at a time, as the kernel would, and report
/// whether it ever leaves `root`. Dangling links are fine if they stay inside.
fn stays_inside(root: &Path, rel: &Path) -> bool {
    let mut todo: Vec<PathBuf> = rel
        .components()
        .rev()
        .map(|c| PathBuf::from(c.as_os_str()))
        .collect();
    let mut at = PathBuf::new();
    let mut hops = 0;
    while let Some(c) = todo.pop() {
        match c.components().next() {
            Some(Component::Normal(n)) => at.push(n),
            Some(Component::ParentDir) => {
                if !at.pop() {
                    return false;
                }
                continue;
            }
            Some(Component::CurDir) | None => continue,
            Some(_) => return false,
        }
        if let Ok(t) = fs::read_link(root.join(&at)) {
            hops += 1;
            if hops > 40 {
                return true; // a loop: it leads nowhere
            }
            at.pop();
            todo.extend(t.components().rev().map(|c| PathBuf::from(c.as_os_str())));
        }
    }
    true
}

pub fn is_program(path: &Path) -> Result<Program> {
    let mut f = File::open(path)?;
    let head = read_head(&mut f, 64)?;
    if is_appimage(&head) {
        return Ok(Program::AppImage);
    }
    if head.starts_with(b"\x7fELF") {
        return Ok(match elf::parse(&f) {
            Ok(e) if e.executable => Program::Elf(Box::new(e)),
            _ => Program::No,
        });
    }
    let exec = f.metadata()?.permissions().mode() & 0o111 != 0;
    Ok(if head.starts_with(b"#!") && exec {
        Program::Script
    } else {
        Program::No
    })
}

pub enum Program {
    No,
    Script,
    AppImage,
    Elf(Box<elf::Elf>),
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn chained_links_cannot_escape() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        fs::create_dir_all(r.join("a/b")).unwrap();
        symlink("../..", r.join("a/b/top")).unwrap(); // the root itself: fine
        symlink("b/top/..", r.join("a/out")).unwrap(); // looks inside, isn't
        symlink("missing/file", r.join("a/dangling")).unwrap();
        symlink("/etc", r.join("abs")).unwrap();
        symlink("loop", r.join("loop")).unwrap();
        assert!(stays_inside(r, Path::new("a/b/top")));
        assert!(!stays_inside(r, Path::new("a/out")));
        assert!(stays_inside(r, Path::new("a/dangling")));
        assert!(!stays_inside(r, Path::new("abs")));
        assert!(stays_inside(r, Path::new("loop")));
    }

    #[test]
    fn unsafe_paths_are_refused() {
        assert!(safe_path(b"../x").is_err());
        assert!(safe_path(b"/etc/passwd").is_err());
        assert!(safe_path(b"a/../../x").is_err());
        assert_eq!(safe_path(b"./a/b").unwrap(), Path::new("a/b"));
    }

    #[test]
    fn rejections_say_what_the_file_is() {
        let msg = |b: &[u8]| reject(b).to_string();
        assert!(
            msg(b"\n<!DOCTYPE html><html><title>404 Not\x1b Found</title>")
                .contains("\"404 Not? Found\"")
        );
        assert!(msg(b"!<arch>\nfoo.o/   ").contains("static library"));
        assert!(msg(b"#!/bin/sh\n").contains("script"));
        assert!(msg(b"{\"message\":\"Not Found\"}").contains("data response"));
        assert!(msg(b"MZ\x90").contains("Windows"));
    }
}
