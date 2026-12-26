//! Debian packages. apt and dpkg do the installing and stay the owners; tuck
//! plans the change, checks dpkg's own answer afterwards, and undoes failures.
//!
//! dpkg runs package scripts as root and has no transactions, so the promise is
//! weaker than for archives: verified, or restored, or told exactly what's wrong.
use crate::registry::{Dirs, Record};
use crate::txn::{self, Journal, SourceFate, SourceFile};
use crate::util::{self, NeedsAttention, clean, step};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::io::{self, Read};
use std::os::fd::AsFd;
use std::path::{Component, Path};
use std::process::{Command, Stdio};
use std::time::Duration;

/// Kept in the registry for an app that came from a .deb.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DebInfo {
    /// As apt names it, with `:arch` when it isn't this computer's own.
    pub package: String,
    /// Packages that were installed only because this one needed them.
    pub dependencies: Vec<String>,
}

/// What an install will change, and what is needed to undo it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Plan {
    pub package: String,
    pub version: String,
    /// The version being replaced, if any.
    pub previous: Option<String>,
    /// apt can still download `previous`.
    pub restorable: bool,
    pub added: Vec<Added>,
    /// Other packages apt will upgrade: name, old version, new version.
    pub upgraded: Vec<(String, String, String)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Added {
    pub name: String,
    /// Its settings were on the system already, so undoing must keep them.
    had_config: bool,
}

impl Plan {
    pub fn reinstall(&self) -> bool {
        self.previous.as_ref() == Some(&self.version)
    }
    /// These end up as arguments to root commands, so re-check what was stored.
    pub fn validate(&self) -> Result<()> {
        let names = self
            .added
            .iter()
            .map(|a| &a.name)
            .chain(self.upgraded.iter().map(|u| &u.0));
        for n in names.chain([&self.package]) {
            check_package(n)?;
        }
        check_version(&self.version)?;
        self.previous.as_deref().map_or(Ok(()), check_version)
    }
}

pub fn check_package(s: &str) -> Result<()> {
    let (name, arch) = s.split_once(':').unwrap_or((s, "any"));
    let ok = |s: &str, extra: &str| {
        s.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
            && s.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || extra.contains(c))
    };
    if !ok(name, "+-.") || !ok(arch, "-") {
        bail!("'{}' is not a valid package name", clean(s));
    }
    Ok(())
}

fn check_version(s: &str) -> Result<()> {
    if !s.starts_with(|c: char| c.is_ascii_alphanumeric())
        || !s
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ".+-:~".contains(c))
    {
        bail!("'{}' is not a valid package version", clean(s));
    }
    Ok(())
}

// ---------- reading a .deb ----------

#[derive(Debug)]
pub struct Package {
    pub name: String,
    pub version: String,
    pub arch: String,
    pub size: u64,
    /// Command -> path, for programs shipped in the usual folders.
    pub commands: BTreeMap<String, String>,
    pub has_scripts: bool,
    pub adds_repo: bool,
}

/// Run a read-only tool in the C locale, so its output can be parsed.
fn query(cmd: &str, args: &[&str]) -> Result<std::process::Output> {
    Command::new(cmd)
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("cannot run {cmd}; .deb packages need a Debian or Ubuntu system"))
}

fn text(o: &std::process::Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

pub fn inspect(deb: &Path) -> Result<Package> {
    let path = deb.to_str().context("unusual path")?;
    let field = |f: &str| -> Result<String> {
        let o = query("dpkg-deb", &["-f", path, f])?;
        if !o.status.success() {
            bail!("the .deb is damaged or incomplete");
        }
        Ok(text(&o).trim().to_string())
    };
    let mut p = Package {
        name: field("Package")?,
        version: field("Version")?,
        arch: field("Architecture")?,
        size: field("Installed-Size")?
            .parse::<u64>()
            .unwrap_or(0)
            .saturating_mul(1024),
        commands: BTreeMap::new(),
        has_scripts: false,
        adds_repo: false,
    };
    check_package(&p.name)?;
    check_package(&format!("{}:{}", p.name, p.arch))?;
    check_version(&p.version)?;
    let mentions_repo = |s: &str| s.contains("sources.list") || s.contains("apt/keyrings");
    // Reading both parts to the end also proves the file is complete.
    each_entry(path, "--ctrl-tarfile", |rel, _, body| {
        if ["preinst", "postinst", "prerm", "postrm", "config"].contains(&rel) {
            p.has_scripts = true;
            let mut s = Vec::new();
            body.take(1 << 20).read_to_end(&mut s)?;
            p.adds_repo |= mentions_repo(&String::from_utf8_lossy(&s));
        }
        Ok(())
    })?;
    let mut unpacked = 0;
    each_entry(path, "--fsys-tarfile", |rel, runnable, body| {
        unpacked += io::copy(body, &mut io::sink())?;
        p.adds_repo |= rel.starts_with("etc/apt/") && mentions_repo(rel);
        let cmd = ["usr/bin/", "bin/", "usr/games/"]
            .iter()
            .find_map(|d| rel.strip_prefix(d));
        if let Some(cmd) = cmd.filter(|c| runnable && crate::registry::validate_name(c).is_ok()) {
            p.commands.insert(cmd.to_string(), rel.to_string());
        }
        Ok(())
    })?;
    if p.size == 0 {
        p.size = unpacked; // the declared size is optional
    }
    Ok(p)
}

/// Visit one of the two tar files inside a .deb: (path, runnable, content).
fn each_entry(
    deb: &str,
    part: &str,
    mut visit: impl FnMut(&str, bool, &mut dyn Read) -> Result<()>,
) -> Result<()> {
    let damaged = "the .deb is damaged or incomplete";
    let mut child = Command::new("dpkg-deb")
        .args([part, deb])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("cannot run dpkg-deb")?;
    let out = child.stdout.take().context("cannot read dpkg-deb")?;
    let read = || -> Result<()> {
        let mut tar = tar::Archive::new(util::Guarded::new(out, u64::MAX));
        for e in tar.entries()? {
            let mut e = e.context(damaged)?;
            let kind = e.header().entry_type();
            let runnable = kind.is_symlink()
                || kind.is_hard_link()
                || (kind.is_file() && e.header().mode().unwrap_or(0) & 0o111 != 0);
            let path = e.path_bytes().into_owned();
            let Ok(path) = std::str::from_utf8(&path) else {
                continue;
            };
            let rel = path.trim_start_matches("./").to_string();
            if Path::new(&rel)
                .components()
                .all(|c| matches!(c, Component::Normal(_)))
            {
                visit(&rel, runnable, &mut e)?;
            }
        }
        io::copy(&mut tar.into_inner(), &mut io::sink()).context(damaged)?;
        Ok(())
    };
    let done = read();
    if done.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    done?;
    if !status.success() {
        bail!(damaged);
    }
    Ok(())
}

// ---------- asking dpkg and apt ----------

#[derive(Debug, Clone)]
struct Status {
    state: String,
    error: String,
    version: String,
}

pub struct System {
    native: String,
    packages: HashMap<(String, String), Status>,
}

impl System {
    pub fn read() -> Result<Self> {
        let native = text(&query("dpkg", &["--print-architecture"])?)
            .trim()
            .to_string();
        let f =
            "${Package}\t${Architecture}\t${db:Status-Status}\t${db:Status-Eflag}\t${Version}\n";
        let o = query("dpkg-query", &["-W", "-f", f])?;
        // An empty database is reported as a failure with nothing printed.
        if native.is_empty() || (!o.status.success() && !o.stdout.is_empty()) {
            bail!("cannot read dpkg's package list");
        }
        let packages = text(&o)
            .lines()
            .filter_map(|l| {
                let mut f = l.split('\t').map(String::from);
                let key = (f.next()?, f.next()?);
                Some((
                    key,
                    Status {
                        state: f.next()?,
                        error: f.next()?,
                        version: f.next()?,
                    },
                ))
            })
            .collect();
        Ok(Self { native, packages })
    }
    fn get(&self, pkg: &str) -> Option<&Status> {
        let (name, arch) = pkg.split_once(':').unwrap_or((pkg, &self.native));
        let at = |a: &str| self.packages.get(&(name.to_string(), a.to_string()));
        at(arch)
            .or_else(|| at("all"))
            .filter(|s| s.state != "not-installed")
    }
    /// The version, if it is completely installed.
    pub fn healthy(&self, pkg: &str) -> Option<&str> {
        self.get(pkg)
            .filter(|s| s.state == "installed" && s.error == "ok")
            .map(|s| s.version.as_str())
    }
    /// Gone, apart from any leftover settings.
    pub fn absent(&self, pkg: &str) -> bool {
        self.get(pkg).is_none_or(|s| s.state == "config-files")
    }
    fn describe(&self, pkg: &str) -> String {
        self.get(pkg)
            .map_or("not installed".into(), |s| s.state.clone())
    }
}

#[derive(Debug, PartialEq)]
struct Change {
    name: String,
    old: Option<String>,
    new: String,
}

/// Read `Inst` and `Remv` lines from a simulated run.
fn parse_simulation(out: &str) -> (Vec<Change>, Vec<String>) {
    let (mut inst, mut remv) = (Vec::new(), Vec::new());
    for l in out.lines() {
        let mut w = l.split_whitespace();
        match (w.next(), w.next()) {
            (Some("Inst"), Some(name)) => {
                let rest: Vec<_> = w.collect();
                let old = rest
                    .first()
                    .and_then(|o| o.strip_prefix('[')?.strip_suffix(']'));
                let new = rest.iter().find_map(|t| t.strip_prefix('('));
                inst.push(Change {
                    name: name.into(),
                    old: old.map(Into::into),
                    new: new.unwrap_or_default().trim_end_matches(')').into(),
                });
            }
            (Some("Remv"), Some(name)) => remv.push(name.into()),
            _ => {}
        }
    }
    (inst, remv)
}

fn simulate(args: &[&str]) -> Result<(Vec<Change>, Vec<String>)> {
    let mut all = vec!["-s", "-o", "APT::Get::Show-User-Simulation-Note=false"];
    all.extend(args);
    let o = query("apt-get", &all)?;
    if o.status.success() {
        return Ok(parse_simulation(&text(&o)));
    }
    let out = text(&o);
    let details = out.split_once("unmet dependencies:").map_or("", |(_, d)| d);
    let errors = String::from_utf8_lossy(&o.stderr).into_owned();
    let lines: Vec<_> = details
        .lines()
        .chain(
            errors
                .lines()
                .filter(|l| details.is_empty() && !l.starts_with("W:")),
        )
        .map(|l| clean(l.trim().trim_start_matches("E: ")))
        .filter(|l| !l.is_empty())
        .take(12)
        .collect();
    bail!("apt can't do this:\n  {}", lines.join("\n  "));
}

/// Work out what installing `deb` would do. Changes nothing, needs no root.
pub fn plan(deb: &Path, p: &Package) -> Result<Plan> {
    let sys = System::read()?;
    let foreign = text(&query("dpkg", &["--print-foreign-architectures"])?);
    if p.arch != "all" && p.arch != sys.native && !foreign.lines().any(|a| a == p.arch) {
        bail!(
            "this package is for {}, but this system is {}",
            p.arch,
            sys.native
        );
    }
    let package = if p.arch == "all" || p.arch == sys.native {
        p.name.clone()
    } else {
        format!("{}:{}", p.name, p.arch)
    };
    let previous = match sys.get(&package) {
        Some(s) if s.state != "config-files" && sys.healthy(&package).is_none() => bail!(
            "'{package}' is already on this system in a broken state ({}). Repair it first: sudo apt-get -f install",
            s.state
        ),
        _ => sys.healthy(&package).map(String::from),
    };
    if let Some(old) = &previous
        && query("dpkg", &["--compare-versions", &p.version, "lt", old])?
            .status
            .success()
    {
        bail!(
            "{package} {old} is installed, which is newer than this file ({})",
            p.version
        );
    }
    let path = deb.to_str().context("unusual path")?;
    let mut args = vec!["install"];
    if previous.as_ref() == Some(&p.version) {
        args.push("--reinstall");
    }
    args.push(path);
    let (inst, remv) = simulate(&args)
        .context("nothing was installed. If packages look outdated, run: sudo apt update")?;
    if !remv.is_empty() {
        bail!(
            "installing this would remove other packages, so tuck won't: {}",
            remv.join(", ")
        );
    }
    if !inst.iter().any(|c| c.name == package) {
        bail!("apt would not install this package; it may be on hold");
    }
    let (mut added, mut upgraded) = (Vec::new(), Vec::new());
    for c in inst {
        match c.old {
            Some(old) if c.name != package => upgraded.push((c.name, old, c.new)),
            Some(_) => {}
            None => added.push(Added {
                had_config: sys.get(&c.name).is_some(),
                name: c.name,
            }),
        }
    }
    let restorable = match &previous {
        Some(v) => {
            let o = query(
                "apt-get",
                &["download", "--print-uris", &format!("{package}={v}")],
            )?;
            o.status.success() && !text(&o).trim().is_empty()
        }
        None => true,
    };
    let plan = Plan {
        package,
        version: p.version.clone(),
        previous,
        restorable,
        added,
        upgraded,
    };
    plan.validate()?;
    Ok(plan)
}

// ---------- changing the system ----------

fn is_root() -> bool {
    rustix::process::geteuid().is_root()
}

/// Get sudo's password prompt out of the way before anything changes.
pub fn authenticate() -> Result<()> {
    if is_root() {
        return Ok(());
    }
    let ok = Command::new("sudo")
        .args(["--", "true"])
        .status()
        .context("this needs root, and sudo is not available")?
        .success();
    if !ok {
        bail!("sudo did not give permission");
    }
    Ok(())
}

/// Run a command as root, showing its output on stderr.
fn as_root(args: &[&str], interactive: bool) -> Result<bool> {
    let mut c = Command::new(if is_root() { "env" } else { "sudo" });
    if !is_root() {
        c.args(["--", "env"]);
    }
    if !interactive {
        c.arg("DEBIAN_FRONTEND=noninteractive").stdin(Stdio::null());
    }
    let status = c
        .args(args)
        .stdout(Stdio::from(io::stderr().as_fd().try_clone_to_owned()?))
        .status()
        .with_context(|| format!("cannot run {}", args.first().unwrap_or(&"")))?;
    Ok(status.success())
}

fn apt(args: &[&str], interactive: bool) -> Result<bool> {
    let wait = format!("DPkg::Lock::Timeout={}", lock_timeout());
    let mut all = vec!["apt-get", "-y", "-qq", "-o", &wait];
    // Keep settings the user has edited, rather than stopping to ask.
    for o in [
        "Dpkg::Use-Pty=0",
        "Dpkg::Options::=--force-confdef",
        "Dpkg::Options::=--force-confold",
    ] {
        all.extend(["-o", o]);
    }
    all.extend(args);
    as_root(&all, interactive)
}

fn lock_timeout() -> u32 {
    #[cfg(feature = "failpoints")]
    if let Some(n) = std::env::var("TUCK_LOCK_TIMEOUT")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        return n;
    }
    120
}

/// What dpkg says is still wrong after an install.
fn problems(plan: &Plan) -> Result<Vec<String>> {
    let sys = System::read()?;
    let others = plan
        .added
        .iter()
        .map(|a| &a.name)
        .chain(plan.upgraded.iter().map(|u| &u.0));
    let mut bad: Vec<_> = others
        .filter(|n| sys.healthy(n).is_none())
        .map(|n| format!("{n} is {}", sys.describe(n)))
        .collect();
    if sys
        .healthy(&plan.package)
        .is_some_and(|v| v != plan.version)
    {
        bad.push(format!("{} is still the old version", plan.package));
    } else if sys.healthy(&plan.package).is_none()
        && !plan.added.iter().any(|a| a.name == plan.package)
    {
        bad.push(format!(
            "{} is {}",
            plan.package,
            sys.describe(&plan.package)
        ));
    }
    Ok(bad)
}

pub fn install(
    dirs: &Dirs,
    deb: &Path,
    new: Record,
    old: Option<Record>,
    plan: Plan,
    delete_source: Option<SourceFile>,
    interactive: bool,
) -> Result<SourceFate> {
    new.validate()?;
    authenticate()?;
    let j = Journal::for_deb(new, old, plan.clone(), delete_source);
    txn::write_journal(dirs, &j)?;
    let run = || -> Result<bool> {
        step()?;
        let path = deb.to_str().context("unusual path")?;
        let mut args = vec!["--no-remove", "install"];
        if plan.reinstall() {
            args.push("--reinstall");
        }
        args.push(path);
        let ok = apt(&args, interactive)?;
        step()?;
        Ok(ok)
    };
    let ran = run();
    let bad = problems(&plan)?;
    let failed = !matches!(ran, Ok(true));
    // dpkg's answer decides. A reinstall looks healthy either way, so there
    // apt's word is needed too.
    if !bad.is_empty() || (failed && plan.reinstall()) {
        let why = match ran {
            Err(e) => e,
            Ok(_) if bad.is_empty() => anyhow::anyhow!("apt reported an error"),
            Ok(_) => anyhow::anyhow!("{}", bad.join("; ")),
        };
        let undone = undo(dirs, &j, &plan);
        return Err(match undone {
            Ok(()) => why.context("install failed and was undone"),
            Err(e) => e.context(format!("install failed ({why:#})")),
        });
    }
    if failed {
        let why = ran
            .err()
            .map_or("apt reported an error".into(), |e| format!("{e:#}"));
        eprintln!(
            "warning: {why}, but {} is installed and complete",
            plan.package
        );
    }
    txn::commit_deb(dirs, &j).with_context(|| {
        format!(
            "{} is installed, but tuck could not record that; the next tuck command will retry",
            plan.package
        )
    })
}

/// Put the system back, then drop the journal. If that proves impossible the
/// journal goes anyway: dpkg remembers the broken state, and retrying forever
/// would only lock the user out of tuck.
fn undo(dirs: &Dirs, j: &Journal, plan: &Plan) -> Result<()> {
    match roll_back(plan) {
        Err(e) if e.downcast_ref::<NeedsAttention>().is_none() => Err(e),
        r => {
            txn::drop_journal(dirs, j)?;
            r
        }
    }
}

fn roll_back(plan: &Plan) -> Result<()> {
    let sys = System::read()?;
    let restored = |s: &System| {
        plan.previous.is_none() || s.healthy(&plan.package) == plan.previous.as_deref()
    };
    let leftover = |s: &System| -> Vec<&Added> {
        plan.added
            .iter()
            .filter(|a| {
                s.get(&a.name)
                    .is_some_and(|p| !(a.had_config && p.state == "config-files"))
            })
            .collect()
    };
    if restored(&sys) && leftover(&sys).is_empty() {
        return Ok(());
    }
    eprintln!("Undoing...");
    authenticate()?;
    if let Some(v) = plan
        .previous
        .as_ref()
        .filter(|_| !restored(&sys) && plan.restorable)
    {
        step()?;
        let want = format!("{}={v}", plan.package);
        apt(
            &["--no-remove", "--allow-downgrades", "install", &want],
            false,
        )?;
    }
    for had_config in [false, true] {
        let sys = System::read()?;
        let names: Vec<_> = leftover(&sys)
            .iter()
            .filter(|a| a.had_config == had_config)
            .map(|a| a.name.as_str())
            .collect();
        if names.is_empty() {
            continue;
        }
        step()?;
        let verb = if had_config { "remove" } else { "purge" };
        apt(&[&[verb], &names[..]].concat(), false)?;
        // apt declines some half-installed states that dpkg can clear.
        let sys = System::read()?;
        let stuck: Vec<_> = leftover(&sys)
            .iter()
            .filter(|a| a.had_config == had_config)
            .map(|a| a.name.as_str())
            .collect();
        if !stuck.is_empty() {
            step()?;
            let verb = if had_config { "--remove" } else { "--purge" };
            as_root(
                &[&["dpkg", "--force-remove-reinstreq", verb], &stuck[..]].concat(),
                false,
            )?;
        }
    }
    let sys = System::read()?;
    let stuck = leftover(&sys);
    if restored(&sys) && stuck.is_empty() {
        return Ok(());
    }
    let mut msg = String::from("the system could not be put back completely:");
    if !restored(&sys) {
        msg += &format!("\n  {} is {}", plan.package, sys.describe(&plan.package));
    }
    for a in &stuck {
        msg += &format!("\n  {} is {}", a.name, sys.describe(&a.name));
    }
    msg += "\nTo repair: sudo dpkg --configure -a && sudo apt-get -f install";
    if !stuck.is_empty() {
        let names: Vec<_> = stuck.iter().map(|a| a.name.as_str()).collect();
        msg += &format!(
            "\nOr to remove what was added: sudo dpkg --purge --force-remove-reinstreq {}",
            names.join(" ")
        );
    }
    Err(NeedsAttention(msg).into())
}

/// Settle an install that a crash interrupted. Returns whether it stands.
pub fn recover(dirs: &Dirs, j: &Journal, plan: &Plan) -> Result<bool> {
    wait_for_orphan(&j.txid)?;
    // After a reinstall "healthy" proves nothing, so leave the installer be.
    if !plan.reinstall() && problems(plan)?.is_empty() {
        txn::commit_deb(dirs, j)?;
        return Ok(true);
    }
    undo(dirs, j, plan)?;
    Ok(false)
}

/// Killing tuck doesn't stop apt. Its command line names our staging folder.
fn wait_for_orphan(txid: &str) -> Result<()> {
    let mut told = false;
    loop {
        let alive = std::fs::read_dir("/proc")?.flatten().any(|e| {
            std::fs::read(e.path().join("cmdline"))
                .is_ok_and(|c| c.windows(txid.len()).any(|w| w == txid.as_bytes()))
        });
        if !alive {
            return Ok(());
        }
        if !told {
            eprintln!("Waiting for an earlier apt run to finish...");
            told = true;
        }
        util::check_interrupt()?;
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Refuse a removal that would take other packages along.
pub fn check_removal(packages: &[String]) -> Result<()> {
    let names: Vec<_> = packages.iter().map(String::as_str).collect();
    let (_, remv) = simulate(&[&["remove"], &names[..]].concat())?;
    let extra: Vec<_> = remv.into_iter().filter(|r| !packages.contains(r)).collect();
    if !extra.is_empty() {
        bail!(
            "other packages need this, so tuck won't remove it: {}",
            extra.join(", ")
        );
    }
    Ok(())
}

pub fn remove(packages: &[String], purge: bool, interactive: bool) -> Result<()> {
    let names: Vec<_> = packages.iter().map(String::as_str).collect();
    apt(
        &[&[if purge { "purge" } else { "remove" }], &names[..]].concat(),
        interactive,
    )?;
    let sys = System::read()?;
    let left: Vec<_> = packages.iter().filter(|p| !sys.absent(p)).collect();
    if left.is_empty() {
        return Ok(());
    }
    if left.iter().all(|p| sys.healthy(p).is_some()) {
        bail!("apt could not remove the package; it is still installed");
    }
    let lines: Vec<_> = left
        .iter()
        .map(|p| format!("{p} is {}", sys.describe(p)))
        .collect();
    Err(NeedsAttention(format!(
        "the removal did not finish: {}\nTo repair: sudo dpkg --configure -a && sudo apt-get -f install",
        lines.join("; ")
    ))
    .into())
}

/// Dependencies tuck brought in that nothing needs any more.
pub fn unused(dependencies: &[String]) -> Vec<String> {
    simulate(&["autoremove"]).map_or(vec![], |(_, remv)| {
        remv.into_iter()
            .filter(|r| dependencies.contains(r))
            .collect()
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn simulation_output() {
        let (i, r) = parse_simulation(
            "Reading package lists...\n\
             Remv old [1.0]\n\
             Inst libfoo:i386 [1:2.0-1] (1:2.1-1 Ubuntu:26.04/resolute [i386]) []\n\
             Inst app (3.0 local-deb [amd64])\n\
             Conf app (3.0 local-deb [amd64])\n",
        );
        assert_eq!(r, ["old"]);
        assert_eq!(
            i[0],
            Change {
                name: "libfoo:i386".into(),
                old: Some("1:2.0-1".into()),
                new: "1:2.1-1".into()
            }
        );
        assert_eq!(
            i[1],
            Change {
                name: "app".into(),
                old: None,
                new: "3.0".into()
            }
        );
    }

    #[test]
    fn nothing_odd_reaches_a_root_command() {
        for bad in [
            "-oFoo=1", "", "a b", "a;b", "Up", "a:", "../x", "a/b", "a=1",
        ] {
            assert!(check_package(bad).is_err(), "{bad}");
        }
        for good in ["libstdc++6", "libfoo:i386", "0ad", "a.b-c"] {
            check_package(good).unwrap();
        }
        assert!(check_version("-1").is_err() && check_version("1 2").is_err());
        check_version("1:2.0~rc1+dfsg-1ubuntu2").unwrap();
    }
}
