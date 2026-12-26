//! Where things live, and the record kept for each installed app.
use crate::deb::{self, DebInfo};
use crate::util;
use anyhow::{Context, Result, bail};
use rustix::fs::{FlockOperation, flock};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, DirBuilder, File};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Component, Path, PathBuf};

pub const SCHEMA: u32 = 1;
/// Used for .deb records, so that tuck 0.1 refuses them instead of mishandling them.
pub const SCHEMA_DEB: u32 = 2;
/// Has a menu entry, which tuck 0.2 and older would leave behind.
pub const SCHEMA_MENU: u32 = 3;

#[derive(Debug, Clone)]
pub struct Dirs {
    pub apps: PathBuf,
    pub staging: PathBuf,
    pub registry: PathBuf,
    pub state: PathBuf,
    pub bin: PathBuf,
    /// Where desktops look for menu entries.
    pub menu: PathBuf,
}

impl Dirs {
    pub fn from_env() -> Result<Self> {
        // The XDG spec says relative values must be ignored.
        let var = |k: &str| {
            std::env::var_os(k)
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
        };
        let home = var("HOME").context("HOME is not set to an absolute path")?;
        let share = var("XDG_DATA_HOME").unwrap_or_else(|| home.join(".local/share"));
        let data = share.join("tuck");
        let state = var("XDG_STATE_HOME")
            .unwrap_or_else(|| home.join(".local/state"))
            .join("tuck");
        let bin = var("XDG_BIN_HOME").unwrap_or_else(|| home.join(".local/bin"));
        Ok(Self {
            apps: data.join("apps"),
            // Same filesystem as `apps`, so committing is always a plain rename.
            staging: data.join("staging"),
            registry: state.join("registry"),
            state,
            bin,
            menu: share.join("applications"),
        })
    }
    pub fn create(&self) -> Result<()> {
        for d in [&self.apps, &self.staging, &self.registry, &self.state] {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(d)
                .with_context(|| format!("cannot create {}", d.display()))?;
        }
        fs::create_dir_all(&self.bin)
            .with_context(|| format!("cannot create {}", self.bin.display()))
    }
    pub fn app(&self, id: &str) -> PathBuf {
        self.apps.join(id)
    }
    pub fn record(&self, id: &str) -> PathBuf {
        self.registry.join(format!("{id}.json"))
    }
    pub fn journal(&self) -> PathBuf {
        self.state.join("journal.json")
    }
    /// What `~/.local/bin/<cmd>` points at. It goes through `current`, so an
    /// upgrade switches every command with one rename.
    pub fn link_target(&self, id: &str, rel: &str) -> PathBuf {
        self.app(id).join("current").join(rel)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Record {
    pub schema: u32,
    pub id: String,
    pub version: Option<String>,
    /// Transaction that wrote this record; tells recovery whether it committed.
    pub txid: String,
    /// Directory name under `apps/<id>/`.
    pub release: String,
    pub source: String,
    pub sha256: String,
    pub installed_at: u64,
    pub size: u64,
    /// Command name -> path inside the release.
    pub commands: BTreeMap<String, String>,
    /// Set when dpkg owns the files; `commands` are then relative to `/`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deb: Option<DebInfo>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub menu: bool,
}

/// The oldest format that can express a record, so older versions of tuck keep
/// working with the ones they understand and refuse the rest.
pub fn schema_for(deb: bool, menu: bool) -> u32 {
    match (deb, menu) {
        (true, _) => SCHEMA_DEB,
        (_, true) => SCHEMA_MENU,
        _ => SCHEMA,
    }
}

impl Record {
    /// Records steer deletions, so never trust one that points elsewhere.
    pub fn validate(&self) -> Result<()> {
        if self.schema != schema_for(self.deb.is_some(), self.menu) {
            bail!(
                "record for '{}' was written by a different tuck version (schema {})",
                self.id,
                self.schema
            );
        }
        validate_name(&self.id)?;
        validate_name(&self.release)?;
        if let Some(d) = &self.deb {
            deb::check_package(&d.package)?;
        }
        for (cmd, rel) in &self.commands {
            validate_name(cmd)?;
            if rel.is_empty()
                || !Path::new(rel)
                    .components()
                    .all(|c| matches!(c, Component::Normal(_)))
            {
                bail!("record for '{}' has an unsafe path: {rel}", self.id);
            }
        }
        Ok(())
    }
}

/// App ids, release names and command names are always one safe path component.
pub fn validate_name(s: &str) -> Result<()> {
    let ok = s
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
        && s.len() <= 128
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "._+-".contains(c));
    if !ok {
        bail!(
            "'{}' is not a usable name (letters, digits, . _ + -)",
            util::clean(s)
        );
    }
    Ok(())
}

pub fn load(dirs: &Dirs, id: &str) -> Result<Option<Record>> {
    validate_name(id)?;
    let path = dirs.record(id);
    let text = match fs::read(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        r => r.with_context(|| format!("cannot read {}", path.display()))?,
    };
    let rec: Record =
        serde_json::from_slice(&text).with_context(|| format!("{} is damaged", path.display()))?;
    rec.validate()?;
    if rec.id != id {
        bail!(
            "{} describes a different app ('{}')",
            path.display(),
            rec.id
        );
    }
    Ok(Some(rec))
}

/// Every readable record, plus a message for each unreadable one.
pub fn load_all(dirs: &Dirs) -> Result<(Vec<Record>, Vec<String>)> {
    let (mut good, mut bad) = (Vec::new(), Vec::new());
    let entries = match fs::read_dir(&dirs.registry) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((good, bad)),
        r => r.with_context(|| format!("cannot read {}", dirs.registry.display()))?,
    };
    for entry in entries {
        let name = entry?.file_name();
        let Some(id) = name.to_str().and_then(|n| n.strip_suffix(".json")) else {
            continue;
        };
        match load(dirs, id) {
            Ok(Some(r)) => good.push(r),
            Ok(None) => {}
            Err(e) => bad.push(format!("{e:#}")),
        }
    }
    good.sort_by(|a, b| a.id.cmp(&b.id));
    Ok((good, bad))
}

/// Held for the whole of any command that changes something.
pub struct Lock(#[allow(dead_code)] File);

pub fn lock(dirs: &Dirs) -> Result<Lock> {
    let mut told = false;
    loop {
        if let Some(l) = try_lock(dirs)? {
            return Ok(l);
        }
        if !told {
            eprintln!("Waiting for another tuck to finish...");
            told = true;
        }
        util::check_interrupt()?;
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

pub fn try_lock(dirs: &Dirs) -> Result<Option<Lock>> {
    let path = dirs.state.join("lock");
    let f = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    match flock(&f, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(Some(Lock(f))),
        Err(rustix::io::Errno::WOULDBLOCK | rustix::io::Errno::INTR) => Ok(None),
        Err(e) => Err(std::io::Error::from(e)).context("cannot lock tuck's state"),
    }
}
