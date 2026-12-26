//! AppImages: read the embedded filesystem without running the file, decide
//! whether it can run as it is, and unpack it when it can't.
use crate::archive::{self, clean_path};
use crate::elf;
use crate::menu;
use anyhow::{Context, Result, anyhow, bail};
use backhand::{FilesystemReader, InnerNode};
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, Read, Write};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Component, Path, PathBuf};

pub struct Image {
    /// `None` if the filesystem isn't SquashFS (DwarFS, or the old ISO type).
    fs: Option<FilesystemReader<'static>>,
    needs_libfuse2: bool,
    packed: u64,
}

pub struct Icon {
    pub data: Vec<u8>,
    pub ext: &'static str,
}

/// The SquashFS reader is built for well-formed images. Turn a panic on a
/// damaged one into an error.
fn guard<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let r = catch_unwind(AssertUnwindSafe(f));
    std::panic::set_hook(hook);
    r.unwrap_or_else(|_| Err(anyhow!("the AppImage is damaged")))
}

pub fn open(f: &File) -> Result<Image> {
    let e = elf::parse(f)?;
    if let Some(why) = e.cpu_problem() {
        bail!("this AppImage is {why}");
    }
    let len = f.metadata()?.len();
    if e.truncated || e.end >= len {
        bail!("the AppImage is incomplete; download it again");
    }
    let mut runtime = vec![0; e.end.min(4 << 20) as usize];
    f.read_exact_at(&mut runtime, 0)?;
    let needs_libfuse2 = runtime.windows(12).any(|w| w == b"libfuse.so.2");

    let mut sb = [0; 48];
    let mut fs = None;
    if len - e.end < sb.len() as u64 {
        bail!("the AppImage is incomplete; download it again");
    }
    f.read_exact_at(&mut sb, e.end)?;
    if sb.starts_with(b"hsqs") {
        let mut used = [0; 8];
        used.copy_from_slice(&sb[40..48]);
        if e.end.saturating_add(u64::from_le_bytes(used)) > len {
            bail!("the AppImage is incomplete; download it again");
        }
        let r = BufReader::new(f.try_clone()?);
        fs = Some(guard(|| {
            FilesystemReader::from_reader_with_offset(r, e.end).context("the AppImage is damaged")
        })?);
    }
    Ok(Image {
        fs,
        needs_libfuse2,
        packed: len,
    })
}

impl Image {
    pub fn readable(&self) -> bool {
        self.fs.is_some()
    }

    /// Why this system can't mount the AppImage when it starts, if it can't.
    pub fn fuse_problem(&self) -> Option<String> {
        if !Path::new("/dev/fuse").exists() {
            return Some("FUSE is not available".into());
        }
        if self.needs_libfuse2 && !elf::has_lib("libfuse.so.2") {
            return Some("it needs libfuse.so.2, from the package libfuse2t64 or libfuse2".into());
        }
        let path = std::env::var_os("PATH").unwrap_or_default();
        let found = std::env::split_paths(&path).any(|d| {
            ["fusermount3", "fusermount"]
                .iter()
                .any(|n| d.join(n).is_file())
        });
        (!found).then(|| "fusermount is missing; it is in the package fuse3".into())
    }

    fn index(&self) -> HashMap<&Path, &InnerNode<backhand::SquashfsFileReader>> {
        self.fs
            .iter()
            .flat_map(|fs| fs.files())
            .map(|n| {
                (
                    n.fullpath.strip_prefix("/").unwrap_or(&n.fullpath),
                    &n.inner,
                )
            })
            .collect()
    }

    pub fn files(&self) -> Vec<PathBuf> {
        let mut v: Vec<_> = self
            .index()
            .into_iter()
            .filter(|(_, n)| matches!(n, InnerNode::File(_) | InnerNode::Symlink(_)))
            .map(|(p, _)| p.to_path_buf())
            .collect();
        v.sort();
        v
    }

    fn read(
        &self,
        index: &HashMap<&Path, &InnerNode<backhand::SquashfsFileReader>>,
        path: &Path,
        max: u64,
    ) -> Option<Vec<u8>> {
        let fs = self.fs.as_ref()?;
        let mut at = path.to_path_buf();
        for _ in 0..8 {
            match index.get(at.as_path())? {
                InnerNode::File(f) => {
                    let mut out = Vec::new();
                    fs.file(f).reader().take(max).read_to_end(&mut out).ok()?;
                    return Some(out);
                }
                InnerNode::Symlink(l) => at = join(at.parent()?, &l.link)?,
                _ => return None,
            }
        }
        None
    }

    /// The app's own menu entry and icon.
    pub fn menu(&self, id: &str) -> (Option<String>, Option<Icon>) {
        let look = || -> Result<_> {
            let index = self.index();
            let files = self.files();
            let desktop = files
                .iter()
                .filter(|p| p.extension().is_some_and(|e| e == "desktop"))
                .min_by_key(|p| p.components().count())
                .filter(|p| p.components().count() == 1)
                .and_then(|p| self.read(&index, p, 1 << 18))
                .map(|b| String::from_utf8_lossy(&b).into_owned());
            let wanted = desktop.as_deref().and_then(|d| menu::field(d, "Icon"));
            let read = |p: &Path, max| self.read(&index, p, max);
            let icon = menu::pick_icon(&files, wanted.as_deref(), id, read)
                .into_iter()
                .chain([PathBuf::from(".DirIcon")])
                .find_map(|p| {
                    let data = self.read(&index, &p, menu::MAX_ICON)?;
                    let ext = menu::image_kind(&data)?;
                    Some(Icon { data, ext })
                });
            Ok((desktop, icon))
        };
        // A missing icon is no reason to refuse an app.
        guard(look).unwrap_or((None, None))
    }

    /// Unpack into the empty folder `dest`, for systems that can't mount it.
    pub fn unpack(&self, dest: &Path) -> Result<()> {
        let fs = self
            .fs
            .as_ref()
            .context("tuck can't unpack this kind of AppImage")?;
        guard(|| {
            archive::unpack_squashfs(fs, self.packed, dest)?;
            if !dest.join("AppRun").is_file() {
                bail!("the AppImage has no AppRun, so it can't be started");
            }
            Ok(())
        })
        .with_context(|| format!("cannot unpack into {}", clean_path(dest)))
    }
}

/// Start `AppRun` the way the AppImage runtime does: by its real path, with
/// `APPDIR` set. Many look for their files next to `$0`, which would be the
/// link in the commands folder.
pub fn write_launcher(root: &Path) -> Result<String> {
    const NAME: &str = ".tuck-run";
    const SCRIPT: &str = "#!/bin/sh\nAPPDIR=$(dirname \"$(readlink -f \"$0\")\") || exit\nexport APPDIR\nexec \"$APPDIR/AppRun\" \"$@\"\n";
    File::options()
        .write(true)
        .create_new(true)
        .mode(0o755)
        .open(root.join(NAME))
        .and_then(|mut f| f.write_all(SCRIPT.as_bytes()))
        .context("cannot write the launcher")?;
    Ok(NAME.into())
}

/// Resolve a link's target against its folder, staying inside the image.
fn join(dir: &Path, link: &Path) -> Option<PathBuf> {
    let mut at = dir.to_path_buf();
    for c in link.components() {
        match c {
            Component::Normal(n) => at.push(n),
            Component::ParentDir => {
                at.pop().then_some(())?;
            }
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some(at)
}

/// Does this system stop ordinary programs from using Chrome's sandbox?
/// Ubuntu 24.04 and later do, for apps that don't come from its packages.
pub fn sandbox_blocked() -> bool {
    #[cfg(feature = "failpoints")]
    if std::env::var_os("TUCK_TEST_SANDBOX_BLOCKED").is_some() {
        return true;
    }
    let is = |name: &str, v: &str| {
        std::fs::read_to_string(format!("/proc/sys/kernel/{name}")).is_ok_and(|s| s.trim() == v)
    };
    is("apparmor_restrict_unprivileged_userns", "1") || is("unprivileged_userns_clone", "0")
}
