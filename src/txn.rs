//! The transaction core.
//!
//! The journal says what is changing (old record, new record). Writing or
//! deleting the registry record is the single commit point. Recovery compares
//! the two: if the registry holds the journal's outcome, finish the job,
//! otherwise undo it. Both are the same operation, `converge`, with the records
//! swapped, and it is safe to repeat.
use crate::deb;
use crate::menu;
use crate::registry::{self, Dirs, Record};
use crate::util::{self, step};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};

/// Identifies the exact installer file that was inspected.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SourceFile {
    pub path: PathBuf,
    dev: u64,
    ino: u64,
    size: u64,
    mtime: i64,
    mtime_nsec: i64,
}

impl SourceFile {
    pub fn new(path: PathBuf, m: &fs::Metadata) -> Self {
        Self {
            path,
            dev: m.dev(),
            ino: m.ino(),
            size: m.size(),
            mtime: m.mtime(),
            mtime_nsec: m.mtime_nsec(),
        }
    }
    pub fn unchanged(&self) -> bool {
        fs::symlink_metadata(&self.path)
            .is_ok_and(|m| m.is_file() && Self::new(self.path.clone(), &m) == *self)
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Journal {
    schema: u32,
    pub txid: String,
    id: String,
    old: Option<Record>,
    new: Option<Record>,
    delete_source: Option<SourceFile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    deb: Option<deb::Plan>,
}

/// Readable by an older tuck only if it understands both records.
fn journal_schema(old: Option<&Record>, new: Option<&Record>) -> u32 {
    [old, new]
        .into_iter()
        .flatten()
        .map(|r| r.schema)
        .max()
        .unwrap_or(registry::SCHEMA)
}

impl Journal {
    pub fn for_deb(
        new: Record,
        old: Option<Record>,
        plan: deb::Plan,
        delete_source: Option<SourceFile>,
    ) -> Self {
        Self {
            schema: registry::SCHEMA_DEB,
            txid: new.txid.clone(),
            id: new.id.clone(),
            old,
            new: Some(new),
            delete_source,
            deb: Some(plan),
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum SourceFate {
    NotRequested,
    Deleted,
    Kept(String),
}

/// Install `tree` as `new`, replacing `old` if there is one.
pub fn install(
    dirs: &Dirs,
    tree: &Path,
    new: Record,
    old: Option<Record>,
    delete_source: Option<SourceFile>,
) -> Result<SourceFate> {
    new.validate()?;
    let j = Journal {
        schema: journal_schema(old.as_ref(), Some(&new)),
        txid: new.txid.clone(),
        id: new.id.clone(),
        old,
        new: Some(new.clone()),
        delete_source,
        deb: None,
    };
    write_journal(dirs, &j)?;
    let applied = apply(dirs, tree, &new, j.old.as_ref());
    if let Err(e) = applied {
        return Err(match settle(dirs, &j) {
            Ok(_) => e.context("install failed and was rolled back"),
            Err(r) => e.context(format!("install failed, and so did the rollback ({r:#}); tuck will retry it on the next run")),
        });
    }
    // Committed. Problems from here on are cleanup problems, not failures.
    match settle(dirs, &j) {
        Ok(fate) => Ok(fate),
        Err(e) => {
            eprintln!(
                "warning: installed, but cleanup is unfinished: {e:#}. The next tuck command will retry."
            );
            Ok(SourceFate::Kept("cleanup is unfinished".into()))
        }
    }
}

fn apply(dirs: &Dirs, tree: &Path, new: &Record, old: Option<&Record>) -> Result<()> {
    let app = dirs.app(&new.id);
    step()?;
    fs::create_dir_all(&app).with_context(|| format!("cannot create {}", app.display()))?;
    step()?;
    fs::rename(tree, app.join(&new.release)).context("cannot move the app into place")?;
    point_current(dirs, new, &new.txid)?;
    if new.menu {
        fs::create_dir_all(&dirs.menu)
            .with_context(|| format!("cannot create {}", dirs.menu.display()))?;
    }
    for l in links(dirs, new) {
        ensure_link(&l, old.and_then(|o| same(dirs, o, &l)).as_ref(), &new.txid)?;
    }
    verify(dirs, new)?;
    // Data must be on disk before the record that vouches for it.
    step()?;
    let menu = new.menu.then_some(&dirs.menu);
    for d in [&app, &dirs.bin].into_iter().chain(menu) {
        let f = fs::File::open(d).with_context(|| format!("cannot open {}", d.display()))?;
        rustix::fs::syncfs(&f)
            .map_err(std::io::Error::from)
            .context("cannot flush to disk")?;
    }
    step()?;
    util::write_atomic(&dirs.record(&new.id), &serde_json::to_vec_pretty(new)?)
}

pub fn remove(dirs: &Dirs, old: Record) -> Result<()> {
    let j = Journal {
        schema: old.schema,
        txid: new_txid(),
        id: old.id.clone(),
        old: Some(old),
        new: None,
        delete_source: None,
        deb: None,
    };
    write_journal(dirs, &j)?;
    let commit = || -> Result<()> {
        step()?;
        util::remove_file_if_present(&dirs.record(&j.id))?;
        util::fsync_dir(&dirs.registry)
    };
    let committed = commit();
    settle(dirs, &j).context("removal is unfinished; run any tuck command to retry")?;
    committed
}

/// dpkg has the package installed and checked: make it official.
pub fn commit_deb(dirs: &Dirs, j: &Journal) -> Result<SourceFate> {
    let new = j.new.as_ref().context("journal has no new record")?;
    step()?;
    util::write_atomic(&dirs.record(&j.id), &serde_json::to_vec_pretty(new)?)?;
    // Committed. Problems from here on are cleanup problems, not failures.
    step().and_then(|()| finish_deb(dirs, j)).or_else(|e| {
        eprintln!(
            "warning: installed, but cleanup is unfinished: {e:#}. The next tuck command will retry."
        );
        Ok(SourceFate::Kept("cleanup is unfinished".into()))
    })
}

fn finish_deb(dirs: &Dirs, j: &Journal) -> Result<SourceFate> {
    let fate = j
        .delete_source
        .as_ref()
        .map_or(SourceFate::NotRequested, delete_source);
    drop_journal(dirs, j)?;
    Ok(fate)
}

/// Forget a package's record. dpkg has already removed it.
pub fn forget(dirs: &Dirs, id: &str) -> Result<()> {
    util::remove_file_if_present(&dirs.record(id))?;
    util::fsync_dir(&dirs.registry)
}

/// Finish or undo whatever an earlier run left behind. Requires the lock.
/// `may_change_system` is false for commands that only read: undoing a .deb
/// needs root, and `tuck list` should never ask for a password.
pub fn recover(dirs: &Dirs, may_change_system: bool) -> Result<()> {
    let path = dirs.journal();
    util::remove_file_if_present(&path.with_extension("tmp"))?;
    match fs::read(&path) {
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
        Ok(text) => {
            let j: Journal = serde_json::from_slice(&text)
                .with_context(|| format!("{} is damaged; not changing anything", path.display()))?;
            if j.schema != journal_schema(j.old.as_ref(), j.new.as_ref()) {
                bail!("{} was written by a different tuck version", path.display());
            }
            registry::validate_name(&j.id)?;
            registry::validate_name(&j.txid)?;
            for r in [&j.old, &j.new].into_iter().flatten() {
                r.validate()?;
                if r.id != j.id {
                    bail!("{} is inconsistent; not changing anything", path.display());
                }
            }
            if let Some(p) = &j.deb {
                p.validate()?;
                if !may_change_system {
                    eprintln!(
                        "note: an install of '{}' was interrupted; the next install or removal will sort it out",
                        j.id
                    );
                    return Ok(());
                }
            }
            let mut done = committed(dirs, &j)?;
            match &j.deb {
                None => settle(dirs, &j).map(|_| ()),
                Some(_) if done => finish_deb(dirs, &j).map(|_| ()),
                Some(p) => deb::recover(dirs, &j, p).map(|stands| done = stands),
            }
            .with_context(|| format!("cannot recover the interrupted change to '{}'", j.id))?;
            let what = if j.new.is_some() {
                "install"
            } else {
                "removal"
            };
            let how = if done { "finished" } else { "rolled back" };
            eprintln!("Recovered: an interrupted {what} of '{}' was {how}.", j.id);
        }
    }
    // The lock is ours, so anything still in staging is an orphan.
    for e in fs::read_dir(&dirs.staging).context("cannot read staging")? {
        let p = e?.path();
        if p.is_dir() && !p.is_symlink() {
            remove_tree(&p)?;
        } else {
            util::remove_file_if_present(&p)?;
        }
    }
    Ok(())
}

pub fn write_journal(dirs: &Dirs, j: &Journal) -> Result<()> {
    util::write_atomic(&dirs.journal(), &serde_json::to_vec_pretty(j)?)
}

fn committed(dirs: &Dirs, j: &Journal) -> Result<bool> {
    let now = registry::load(dirs, &j.id)?;
    Ok(match (&j.new, now) {
        (Some(_), Some(r)) => r.txid == j.txid,
        (None, None) => true,
        _ => false,
    })
}

/// Bring the disk in line with the registry, then drop the journal.
fn settle(dirs: &Dirs, j: &Journal) -> Result<SourceFate> {
    let done = committed(dirs, j)?;
    let (keep, discard) = if done {
        (&j.new, &j.old)
    } else {
        (&j.old, &j.new)
    };
    converge(dirs, j, keep.as_ref(), discard.as_ref())?;
    let fate = match &j.delete_source {
        Some(src) if done => delete_source(src),
        _ => SourceFate::NotRequested,
    };
    drop_journal(dirs, j)?;
    Ok(fate)
}

pub fn drop_journal(dirs: &Dirs, j: &Journal) -> Result<()> {
    util::remove_file_if_present(&dirs.record(&j.id).with_extension("tmp"))?;
    step()?;
    util::remove_file_if_present(&dirs.journal())?;
    util::fsync_dir(&dirs.state)
}

fn converge(
    dirs: &Dirs,
    j: &Journal,
    keep: Option<&Record>,
    discard: Option<&Record>,
) -> Result<()> {
    let app = dirs.app(&j.id);
    for tmp in [&dirs.bin, &app, &dirs.menu].map(|d| temp_link(d, &j.txid)) {
        util::remove_file_if_present(&tmp)?;
    }
    if let Some(k) = keep {
        point_current(dirs, k, &j.txid)?;
        for l in links(dirs, k) {
            let other = discard.and_then(|d| same(dirs, d, &l));
            // Someone may have replaced a command since; theirs wins.
            if let Err(e) = ensure_link(&l, other.as_ref(), &j.txid) {
                eprintln!("warning: {e:#}");
            }
        }
    }
    let Some(d) = discard else { return Ok(()) };
    for l in links(dirs, d) {
        if keep.is_some_and(|k| same(dirs, k, &l).is_some()) {
            continue;
        }
        if read_link(&l.path())?.is_some_and(|t| t == l.target) {
            step()?;
            util::remove_file_if_present(&l.path())?;
        }
    }
    if keep.is_none_or(|k| k.release != d.release) {
        step()?;
        remove_tree(&app.join(&d.release))?;
    }
    if keep.is_none() {
        step()?;
        if read_link(&app.join("current"))?.is_some() {
            util::remove_file_if_present(&app.join("current"))?;
        }
        step()?;
        match fs::remove_dir(&app) {
            Err(e) if e.kind() == ErrorKind::DirectoryNotEmpty => {
                eprintln!(
                    "note: left {} in place; it holds files tuck did not create",
                    app.display()
                );
            }
            Err(e) if e.kind() != ErrorKind::NotFound => {
                return Err(e).context("cannot remove the app folder");
            }
            _ => {}
        }
    }
    Ok(())
}

fn delete_source(src: &SourceFile) -> SourceFate {
    match fs::symlink_metadata(&src.path) {
        // An earlier, interrupted run already got this far.
        Err(e) if e.kind() == ErrorKind::NotFound => return SourceFate::Deleted,
        _ if !src.unchanged() => {
            return SourceFate::Kept("it changed since it was checked".into());
        }
        _ => {}
    }
    let del = || -> Result<()> {
        step()?;
        fs::remove_file(&src.path)?;
        Ok(())
    };
    match del() {
        Ok(()) => SourceFate::Deleted,
        Err(e) => SourceFate::Kept(format!("{e:#}")),
    }
}

fn temp_link(dir: &Path, txid: &str) -> PathBuf {
    dir.join(format!(".tuck-{txid}.tmp"))
}

/// The target if `p` is a symlink; `None` if it is absent or something else.
fn read_link(p: &Path) -> Result<Option<PathBuf>> {
    match fs::read_link(p) {
        Ok(t) => Ok(Some(t)),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::InvalidInput) => Ok(None),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", p.display())),
    }
}

fn swap_link(dir: &Path, name: &str, target: &Path, txid: &str) -> Result<()> {
    let tmp = temp_link(dir, txid);
    step()?;
    symlink(target, &tmp).with_context(|| format!("cannot create a link in {}", dir.display()))?;
    step()?;
    fs::rename(&tmp, dir.join(name)).with_context(|| format!("cannot update {name}"))
}

fn point_current(dirs: &Dirs, r: &Record, txid: &str) -> Result<()> {
    let app = dirs.app(&r.id);
    if read_link(&app.join("current"))?.is_some_and(|t| t == Path::new(&r.release)) {
        return Ok(());
    }
    swap_link(&app, "current", Path::new(&r.release), txid)
}

/// A symlink tuck keeps outside the app's own folder.
struct Link {
    dir: PathBuf,
    name: String,
    target: PathBuf,
}
impl Link {
    fn path(&self) -> PathBuf {
        self.dir.join(&self.name)
    }
}

fn links(dirs: &Dirs, r: &Record) -> Vec<Link> {
    let mut v: Vec<_> = r
        .commands
        .iter()
        .map(|(cmd, rel)| Link {
            dir: dirs.bin.clone(),
            name: cmd.clone(),
            target: dirs.link_target(&r.id, rel),
        })
        .collect();
    if r.menu {
        v.push(Link {
            dir: dirs.menu.clone(),
            name: format!("tuck-{}.desktop", r.id),
            target: dirs.link_target(&r.id, menu::FILE),
        });
    }
    v
}

/// The link `r` keeps at the same place as `l`.
fn same(dirs: &Dirs, r: &Record, l: &Link) -> Option<Link> {
    links(dirs, r).into_iter().find(|o| o.path() == l.path())
}

fn ensure_link(l: &Link, other: Option<&Link>, txid: &str) -> Result<()> {
    match read_link(&l.path())? {
        Some(t) if t == l.target => return Ok(()),
        // Ours, from the other version of this app: swap it atomically.
        Some(t) if other.is_some_and(|o| t == o.target) => {
            return swap_link(&l.dir, &l.name, &l.target, txid);
        }
        _ => {}
    }
    step()?;
    // Fails if anything exists, so a file tuck doesn't own is never replaced.
    symlink(&l.target, l.path()).with_context(|| {
        format!(
            "{} is not managed by tuck, or cannot be created",
            l.path().display()
        )
    })
}

/// Check an installed app and put back what can safely be put back.
/// Returns what was fixed and what still needs attention.
pub fn repair(dirs: &Dirs, r: &Record) -> (Vec<String>, Vec<String>) {
    let (mut fixed, mut wrong) = (Vec::new(), Vec::new());
    let app = dirs.app(&r.id);
    if !app.join(&r.release).is_dir() {
        wrong.push(format!(
            "its files are gone; reinstall it, or run: tuck remove {}",
            r.id
        ));
        return (fixed, wrong);
    }
    let txid = new_txid();
    let mut attempt = |ok: bool, what: String, fix: &dyn Fn() -> Result<()>| {
        if !ok {
            match fix() {
                Ok(()) => fixed.push(what),
                Err(e) => wrong.push(format!("{e:#}")),
            }
        }
    };
    let current =
        matches!(read_link(&app.join("current")), Ok(Some(t)) if t == Path::new(&r.release));
    attempt(current, "its version link".into(), &|| {
        point_current(dirs, r, &txid)
    });
    for l in links(dirs, r) {
        let ok = matches!(read_link(&l.path()), Ok(Some(t)) if t == l.target);
        attempt(ok, format!("the link {}", l.path().display()), &|| {
            fs::create_dir_all(&l.dir)?;
            ensure_link(&l, None, &txid)
        });
    }
    if wrong.is_empty()
        && let Err(e) = verify(dirs, r)
    {
        wrong.push(format!("{e:#}"));
    }
    (fixed, wrong)
}

/// Links into tuck's folder that no installed app accounts for.
pub fn stray_links(dirs: &Dirs, apps: &[Record]) -> Vec<PathBuf> {
    let known: Vec<_> = apps
        .iter()
        .flat_map(|r| links(dirs, r))
        .map(|l| l.path())
        .collect();
    [&dirs.bin, &dirs.menu]
        .into_iter()
        .filter_map(|d| fs::read_dir(d).ok())
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| !known.contains(p))
        .filter(|p| fs::read_link(p).is_ok_and(|t| t.starts_with(&dirs.apps)))
        .collect()
}

/// Would installing `cmd` overwrite something tuck doesn't own?
pub fn link_conflict(dirs: &Dirs, id: &str, cmd: &str, old: Option<&Record>) -> Result<bool> {
    let link = dirs.bin.join(cmd);
    if fs::symlink_metadata(&link).is_err_and(|e| e.kind() == ErrorKind::NotFound) {
        return Ok(false);
    }
    let owned = old
        .and_then(|o| o.commands.get(cmd))
        .map(|rel| dirs.link_target(id, rel));
    Ok(owned.is_none() || read_link(&link)? != owned)
}

fn verify(dirs: &Dirs, r: &Record) -> Result<()> {
    let root = dirs.app(&r.id).join(&r.release);
    let root = fs::canonicalize(&root).context("installed files are missing")?;
    if r.menu && !root.join(menu::FILE).is_file() {
        bail!("the menu entry is missing");
    }
    for cmd in r.commands.keys() {
        let link = dirs.bin.join(cmd);
        let real =
            fs::canonicalize(&link).with_context(|| format!("command '{cmd}' does not resolve"))?;
        let mode = fs::metadata(&real)?.permissions().mode();
        if !real.starts_with(&root) || mode & 0o100 == 0 {
            bail!("command '{cmd}' does not lead to an executable in the app");
        }
    }
    Ok(())
}

/// Delete a tree tuck owns, even if the app made some folders read-only.
pub fn remove_tree(p: &Path) -> Result<()> {
    fn unlock(p: &Path) {
        let _ = fs::set_permissions(p, fs::Permissions::from_mode(0o700));
        for e in fs::read_dir(p).into_iter().flatten().flatten() {
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                unlock(&e.path());
            }
        }
    }
    let gone = |r: std::io::Result<()>| match r {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        r => r,
    };
    if gone(fs::remove_dir_all(p)).is_err() {
        unlock(p);
        gone(fs::remove_dir_all(p)).with_context(|| format!("cannot remove {}", p.display()))?;
    }
    Ok(())
}

pub fn new_txid() -> String {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    format!("{:x}-{:x}", t.as_nanos(), std::process::id())
}
