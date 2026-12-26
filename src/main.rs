//! tuck: install an app from a URL or file, then delete the installer.
mod archive;
mod deb;
mod elf;
mod fetch;
mod registry;
mod select;
mod txn;
mod util;

use anyhow::{Context, Result, bail};
use clap::{Args, CommandFactory, Parser, Subcommand};
use registry::{Dirs, Record};
use std::fs::{self, File};
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use txn::{SourceFate, SourceFile};
use util::{clean, human};

#[derive(Parser)]
#[command(
    name = "tuck",
    version,
    about = "Install apps from a URL or file, then delete the installer",
    args_conflicts_with_subcommands = true,
    after_help = "Examples:\n  tuck https://example.com/app.tar.gz\n  tuck ./app.zip\n  curl -fL https://example.com/app.tar.gz | tuck -"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
    #[command(flatten)]
    install: InstallArgs,
}

#[derive(Subcommand)]
enum Cmd {
    /// Install from a URL, a file, or '-' for stdin
    Install(InstallArgs),
    /// List installed apps
    #[command(alias = "ls")]
    List {
        #[arg(long)]
        json: bool,
    },
    /// Show details of one app
    Info {
        app: String,
        #[arg(long)]
        json: bool,
    },
    /// Uninstall apps
    #[command(alias = "rm")]
    Remove {
        #[arg(required = true)]
        apps: Vec<String>,
        /// Also delete a .deb package's system-wide settings
        #[arg(long)]
        purge: bool,
        /// Don't ask
        #[arg(short, long)]
        yes: bool,
    },
}

#[derive(Args)]
struct InstallArgs {
    /// URL, file, or '-' for stdin
    target: Option<String>,
    /// Accept the plan without asking
    #[arg(short, long)]
    yes: bool,
    /// Keep the local installer file
    #[arg(long)]
    keep: bool,
    /// Show the plan and change nothing
    #[arg(long)]
    dry_run: bool,
    /// App name (default: guessed from the file name)
    #[arg(long)]
    name: Option<String>,
    /// Program to expose, as PATH or PATH=COMMAND; repeatable
    #[arg(long, value_name = "PATH[=CMD]")]
    bin: Vec<String>,
    /// Refuse the file unless it has this SHA-256
    #[arg(long, value_name = "HEX")]
    sha256: Option<String>,
    /// Install even if shared libraries look missing
    #[arg(long)]
    allow_missing_libs: bool,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            // This one matters even after Ctrl-C.
            if e.downcast_ref::<util::NeedsAttention>().is_some() {
                eprintln!("tuck: {e:#}");
                return ExitCode::from(3);
            }
            // An interruption can surface wrapped inside an I/O error.
            if util::interrupted() {
                eprintln!("tuck: {}", util::Interrupted);
                return ExitCode::from(130);
            }
            eprintln!("tuck: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<()> {
    let dirs = Dirs::from_env()?;
    // `sudo tuck` would leave root-owned files in somebody's home.
    if rustix::process::geteuid().is_root() && std::env::var_os("SUDO_UID").is_some() {
        bail!(
            "don't use sudo: tuck keeps its records in your home folder, and asks for root itself when a .deb needs it"
        );
    }
    util::install_signal_handlers()?;
    match cli.cmd {
        Some(Cmd::Install(a)) => install(&dirs, a),
        None if cli.install.target.is_none() => {
            Cli::command().print_help()?;
            Ok(())
        }
        None => install(&dirs, cli.install),
        Some(Cmd::List { json }) => list(&dirs, json),
        Some(Cmd::Info { app, json }) => info(&dirs, &app, json),
        Some(Cmd::Remove { apps, purge, yes }) => remove(&dirs, &apps, purge, yes),
    }
}

/// Recover first if we can; when another tuck is busy, just read.
fn recover_if_idle(dirs: &Dirs) {
    if dirs.journal().exists()
        && let Err(e) =
            registry::try_lock(dirs).and_then(|l| l.map_or(Ok(()), |_l| txn::recover(dirs, false)))
    {
        eprintln!("warning: {e:#}");
    }
}

fn out(s: &str) -> Result<()> {
    match writeln!(std::io::stdout(), "{s}") {
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()), // e.g. `| head`
        r => Ok(r?),
    }
}

fn list(dirs: &Dirs, json: bool) -> Result<()> {
    recover_if_idle(dirs);
    let (apps, bad) = registry::load_all(dirs)?;
    for b in &bad {
        eprintln!("warning: {b}");
    }
    if json {
        return out(&serde_json::to_string_pretty(&apps)?);
    }
    if apps.is_empty() {
        return out("No apps installed with tuck.");
    }
    // apt may have upgraded or removed a package since; dpkg knows best.
    let sys = apps
        .iter()
        .any(|a| a.deb.is_some())
        .then(deb::System::read)
        .transpose()?;
    let w = apps.iter().map(|a| a.id.len()).max().unwrap_or(0);
    for a in &apps {
        let cmds: Vec<_> = a.commands.keys().map(String::as_str).collect();
        let more = if cmds.len() > 5 {
            format!(" +{} more", cmds.len() - 5)
        } else {
            String::new()
        };
        out(&format!(
            "{:w$}  {:12}  {:>9}  {}{more}",
            a.id,
            live_version(a, sys.as_ref()),
            human(a.size),
            cmds[..cmds.len().min(5)].join(", "),
        ))?;
    }
    Ok(())
}

fn live_version(r: &Record, sys: Option<&deb::System>) -> String {
    match (&r.deb, sys) {
        (Some(d), Some(s)) => match s.healthy(&d.package) {
            Some(v) => v.to_string(),
            None if s.absent(&d.package) => "(removed)".into(),
            None => "(broken)".into(),
        },
        _ => r.version.clone().unwrap_or_else(|| "-".into()),
    }
}

fn info(dirs: &Dirs, app: &str, json: bool) -> Result<()> {
    recover_if_idle(dirs);
    let r = registry::load(dirs, app)?
        .with_context(|| format!("'{app}' is not installed with tuck"))?;
    if json {
        return out(&serde_json::to_string_pretty(&r)?);
    }
    out(&format!(
        "{} {}",
        r.id,
        r.version.as_deref().unwrap_or("(version unknown)")
    ))?;
    out(&format!("  From      {}", clean(&r.source)))?;
    out(&format!("  SHA-256   {}", r.sha256))?;
    if let Some(d) = &r.deb {
        let now = live_version(&r, Some(&deb::System::read()?));
        out(&format!("  Package   {} {now}, managed by dpkg", d.package))?;
        if !d.dependencies.is_empty() {
            out(&format!("  Brought   {}", d.dependencies.join(", ")))?;
        }
    } else {
        out(&format!(
            "  Folder    {}",
            dirs.app(&r.id).join(&r.release).display()
        ))?;
    }
    out(&format!("  Size      {}", human(r.size)))?;
    for (cmd, rel) in &r.commands {
        out(&format!("  Command   {cmd} -> {rel}"))?;
    }
    Ok(())
}

fn remove(dirs: &Dirs, apps: &[String], purge: bool, yes: bool) -> Result<()> {
    dirs.create()?;
    let _lock = registry::lock(dirs)?;
    txn::recover(dirs, true)?;
    let mut recs: Vec<Record> = Vec::new();
    for a in apps {
        let r = registry::load(dirs, a)?
            .with_context(|| format!("'{a}' is not installed with tuck"))?;
        if !recs.contains(&r) {
            recs.push(r);
        }
    }
    let (debs, recs): (Vec<_>, Vec<_>) = recs.into_iter().partition(|r| r.deb.is_some());
    let mut packages = Vec::new();
    if !debs.is_empty() {
        let sys = deb::System::read()?;
        packages.extend(
            debs.iter()
                .filter_map(|r| r.deb.as_ref())
                .map(|d| d.package.clone()),
        );
        packages.retain(|p| purge || !sys.absent(p));
        if !packages.is_empty() {
            deb::check_removal(&packages)?;
        }
    }
    if !yes {
        for r in &recs {
            eprintln!(
                "  Remove  {} ({}), its files and its commands",
                r.id,
                human(r.size)
            );
        }
        for r in &debs {
            eprintln!(
                "  Remove  {} ({}), via apt, needs sudo",
                r.id,
                human(r.size)
            );
        }
        confirm()?;
    }
    if !debs.is_empty() {
        if !packages.is_empty() {
            deb::authenticate()?;
            deb::remove(&packages, purge, !yes && std::io::stdin().is_terminal())?;
        }
        let mut brought = Vec::new();
        for r in debs {
            txn::forget(dirs, &r.id)?;
            out(&format!("Removed {}.", r.id))?;
            brought.extend(r.deb.into_iter().flat_map(|d| d.dependencies));
        }
        let unused = deb::unused(&brought);
        if !unused.is_empty() {
            eprintln!(
                "note: no longer needed: {}. To remove unused packages: sudo apt autoremove",
                unused.join(", ")
            );
        }
    }
    for r in recs {
        util::check_interrupt()?;
        let id = r.id.clone();
        txn::remove(dirs, r)?;
        out(&format!(
            "Removed {id}. Its settings in your home folder, if any, were left alone."
        ))?;
    }
    Ok(())
}

fn confirm() -> Result<()> {
    match util::ask("Proceed? [Y/n] ")?.to_ascii_lowercase().as_str() {
        "" | "y" | "yes" => Ok(()),
        _ => bail!("cancelled; nothing was changed"),
    }
}

/// Removes the staging folder however the install ends.
struct Staging(PathBuf);
impl Drop for Staging {
    fn drop(&mut self) {
        if let Err(e) = txn::remove_tree(&self.0) {
            eprintln!("warning: {e:#}");
        }
    }
}

fn install(dirs: &Dirs, a: InstallArgs) -> Result<()> {
    let Some(target) = a.target.as_deref() else {
        bail!("nothing to install: give a URL or a file")
    };
    if let Some(n) = &a.name {
        registry::validate_name(n)?;
    }
    dirs.create()?;
    let _lock = registry::lock(dirs)?;
    txn::recover(dirs, true)?;

    let txid = txn::new_txid();
    let staging = Staging(dirs.staging.join(&txid));
    fs::create_dir(&staging.0).context("cannot create a staging folder")?;

    // Fetch
    let part = staging.0.join("download.part");
    let new_part = || {
        File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&part)
            .context("cannot create a temporary file")
    };
    let mut local = None;
    let (mut file, file_name, source) = if target == "-" {
        let mut f = new_part()?;
        fetch::from_stdin(&mut f)?;
        (f, String::new(), "stdin".to_string())
    } else if fetch::is_url(target) {
        let mut f = new_part()?;
        eprintln!("Downloading {}", clean(target));
        let name = fetch::download(target, &mut f)?;
        (f, name, public_url(target))
    } else {
        let path = std::path::absolute(target)?;
        let meta =
            fs::metadata(&path).with_context(|| format!("cannot read {}", path.display()))?;
        if !meta.is_file() {
            bail!("{} is not a file", path.display());
        }
        let f = File::open(&path).with_context(|| format!("cannot read {}", path.display()))?;
        local = Some((
            SourceFile::new(path.clone(), &f.metadata()?),
            fs::symlink_metadata(&path)?.is_symlink(),
        ));
        (
            f,
            fetch::local_name(&path),
            path.to_string_lossy().into_owned(),
        )
    };
    let packed = file.metadata()?.len();
    let sha256 = fetch::sha256(&mut file)?;
    if let Some(want) = &a.sha256
        && !want.trim().eq_ignore_ascii_case(&sha256)
    {
        bail!(
            "SHA-256 does not match\n  expected {}\n  got      {sha256}",
            clean(want.trim())
        );
    }

    // Detect and unpack
    let format =
        archive::detect(&mut file).with_context(|| format!("cannot install {}", clean(target)))?;
    if format == archive::Format::Deb {
        drop(file);
        return install_deb(
            dirs,
            &a,
            &staging,
            Fetched {
                txid,
                source,
                sha256,
                packed,
                local,
            },
        );
    }
    let (guessed, version) = select::guess(&file_name);
    let named = a.name.as_ref().map(|n| n.to_ascii_lowercase()).or(guessed);
    let tree = staging.0.join("tree");
    fs::create_dir(&tree)?;
    let single = matches!(format, archive::Format::Elf | archive::Format::PackedElf(_));
    let single_name = if single {
        a.name
            .clone()
            .or(named.clone())
            .context("can't tell what this app is called; pass --name <name>")?
    } else {
        String::new()
    };
    let root = archive::unpack(&mut file, format, &tree, &single_name)?;
    if single {
        check_single(&root.join(&single_name))?;
    }

    // Choose what goes on PATH
    let choice = select::choose(
        &root,
        named.as_deref(),
        &a.bin,
        !a.yes && std::io::stderr().is_terminal(),
    )?;
    let id = named.unwrap_or_else(|| choice.primary.to_ascii_lowercase());
    registry::validate_name(&id)?;
    let mut warnings = Vec::new();
    for (cmd, rel) in &choice.commands {
        mark_executable(&root.join(rel))?;
        let path = root.join(rel);
        if !matches!(archive::is_program(&path)?, archive::Program::Elf(_)) {
            continue;
        }
        let rep = elf::check_libs(&path, &root)?;
        if !rep.fatal.is_empty() && *cmd == choice.primary && !a.allow_missing_libs {
            bail!(
                "'{cmd}' can't start on this system:\n  {}\nInstall what's missing, or pass --allow-missing-libs to install anyway",
                clean_lines(&rep.fatal)
            );
        }
        warnings.extend(
            rep.fatal
                .iter()
                .chain(&rep.warnings)
                .map(|w| format!("{cmd}: {}", clean(w))),
        );
    }

    let files: Vec<_> = archive::walk(&root)?
        .into_iter()
        .filter(|(_, t)| t.is_file())
        .map(|(p, _)| p)
        .collect();
    let absent = elf::missing_for_bundled(&root, &files);
    if !absent.is_empty() {
        let names: Vec<_> = absent.iter().take(40).map(|n| clean(n)).collect();
        let more = if absent.len() > 40 {
            format!(" and {} more", absent.len() - 40)
        } else {
            String::new()
        };
        warnings.push(format!(
            "parts of this app need libraries that aren't installed, so it may not work: {}{more}",
            names.join(", ")
        ));
    }

    // Plan
    let old = registry::load(dirs, &id)?;
    if old.as_ref().is_some_and(|o| o.deb.is_some()) {
        bail!(
            "'{id}' is already installed from a .deb. Remove it first, or pass --name to have both"
        );
    }
    let mut taken = Vec::new();
    for cmd in choice.commands.keys() {
        if txn::link_conflict(dirs, &id, cmd, old.as_ref())? {
            taken.push(cmd.as_str());
        }
    }
    if !taken.is_empty() {
        bail!(
            "{} already has: {}. tuck didn't create {}, so it won't replace {}.\nPick another name with --bin <path>=<command>. Programs here:\n  {}",
            dirs.bin.display(),
            taken.join(", "),
            if taken.len() == 1 { "it" } else { "them" },
            if taken.len() == 1 { "it" } else { "them" },
            choice
                .commands
                .values()
                .map(|r| clean(r))
                .collect::<Vec<_>>()
                .join("\n  ")
        );
    }
    let size = tree_size(&root)?;
    let delete = local
        .as_ref()
        .filter(|(_, is_link)| !a.keep && !is_link)
        .map(|(s, _)| s.clone());
    eprintln!(
        "  {id} {} · {}",
        version.as_deref().unwrap_or("(version unknown)"),
        format.describe()
    );
    eprintln!(
        "  Installs   {} into {}",
        human(size),
        dirs.app(&id).display()
    );
    eprintln!(
        "  Commands   {}",
        choice
            .commands
            .keys()
            .cloned()
            .collect::<Vec<_>>()
            .join(", ")
    );
    if let Some(o) = &old {
        eprintln!(
            "  Replaces   {} {} from {}",
            o.id,
            o.version.as_deref().unwrap_or("(version unknown)"),
            clean(&o.source)
        );
    }
    if !choice.unused.is_empty() {
        let shown: Vec<_> = choice.unused.iter().take(5).map(|s| clean(s)).collect();
        eprintln!("  Also has   {} (expose with --bin)", shown.join(", "));
    }
    for w in &warnings {
        eprintln!("  Warning    {w}");
    }
    match (&delete, &local) {
        (Some(s), _) => eprintln!(
            "  Then       deletes {} ({})",
            s.path.display(),
            human(packed)
        ),
        (None, Some((s, true))) if !a.keep => {
            eprintln!("  Keeps      {} (it is a link)", s.path.display())
        }
        _ => {}
    }
    if a.dry_run {
        eprintln!("Dry run: nothing was changed.");
        return Ok(());
    }
    if !a.yes {
        confirm()?;
    }

    // Commit. The source must still be the file that was unpacked.
    if let Some((s, false)) = &local
        && !s.unchanged()
    {
        bail!(
            "{} changed while it was being installed; nothing was installed",
            s.path.display()
        );
    }
    util::check_interrupt()?;
    let rec = Record {
        schema: registry::SCHEMA,
        release: format!("{}-{txid}", version.as_deref().unwrap_or("0")),
        txid,
        id: id.clone(),
        version,
        source,
        sha256,
        installed_at: now(),
        size,
        commands: choice.commands.clone(),
        deb: None,
    };
    let fate = txn::install(dirs, &root, rec, old, delete.clone())?;
    out(&format!("Installed {id}. Run: {}", choice.primary))?;
    report_source(fate, delete)?;
    path_hint(dirs, &choice.primary);
    Ok(())
}

struct Fetched {
    txid: String,
    source: String,
    sha256: String,
    packed: u64,
    local: Option<(SourceFile, bool)>,
}

fn install_deb(dirs: &Dirs, a: &InstallArgs, staging: &Staging, f: Fetched) -> Result<()> {
    if a.name.is_some() || !a.bin.is_empty() {
        bail!("--name and --bin don't apply to a .deb; the package decides");
    }
    // Install a private copy, so what was checked is what root installs.
    let deb = staging.0.join("package.deb");
    match &f.local {
        Some((s, _)) => {
            fs::copy(&s.path, &deb).context("cannot copy the package")?;
            if fetch::sha256(&mut File::open(&deb)?)? != f.sha256 {
                bail!("{} changed while it was being read", s.path.display());
            }
        }
        None => fs::rename(staging.0.join("download.part"), &deb)?,
    }
    let p = deb::inspect(&deb)?;
    let old = registry::load(dirs, &p.name)?;
    if old.as_ref().is_some_and(|o| o.deb.is_none()) {
        bail!(
            "'{0}' is already installed from an archive. Remove it first: tuck remove {0}",
            p.name
        );
    }
    let plan = deb::plan(&deb, &p)?;

    let delete = f
        .local
        .as_ref()
        .filter(|(_, link)| !a.keep && !link)
        .map(|(s, _)| s.clone());
    let deps: Vec<_> = plan
        .added
        .iter()
        .map(|x| x.name.clone())
        .filter(|n| *n != plan.package)
        .collect();
    eprintln!("  {} {} · Debian package · {}", p.name, p.version, p.arch);
    eprintln!("  Installs   {} with apt, needs sudo", human(p.size));
    if !deps.is_empty() {
        eprintln!(
            "  Adds       {} it depends on: {}",
            deps.len(),
            deps.join(", ")
        );
    }
    for (n, old, new) in &plan.upgraded {
        eprintln!("  Upgrades   {n} {old} to {new}");
    }
    match &plan.previous {
        Some(_) if plan.reinstall() => eprintln!("  Reinstalls the same version"),
        Some(v) => eprintln!("  Replaces   {v}"),
        None => {}
    }
    if !plan.restorable && !plan.reinstall() {
        eprintln!(
            "  Warning    apt can't download the old version, so a failed upgrade could not be undone"
        );
    }
    if p.has_scripts {
        let repo = if p.adds_repo {
            ", and may add an apt repository"
        } else {
            ""
        };
        eprintln!("  Note       runs its own setup scripts as root{repo}");
    }
    match (&delete, &f.local) {
        (Some(s), _) => eprintln!(
            "  Then       deletes {} ({})",
            s.path.display(),
            human(f.packed)
        ),
        (None, Some((s, true))) if !a.keep => {
            eprintln!("  Keeps      {} (it is a link)", s.path.display())
        }
        _ => {}
    }
    if a.dry_run {
        eprintln!("Dry run: nothing was changed.");
        return Ok(());
    }
    if !a.yes {
        confirm()?;
    }
    util::check_interrupt()?;

    let mut dependencies = old
        .as_ref()
        .and_then(|o| o.deb.clone())
        .map_or(vec![], |d| d.dependencies);
    dependencies.extend(deps);
    dependencies.sort();
    dependencies.dedup();
    let rec = Record {
        schema: registry::SCHEMA_DEB,
        id: p.name.clone(),
        version: Some(p.version),
        release: "dpkg".into(),
        txid: f.txid,
        source: f.source,
        sha256: f.sha256,
        installed_at: now(),
        size: p.size,
        commands: p.commands.clone(),
        deb: Some(deb::DebInfo {
            package: plan.package.clone(),
            dependencies,
        }),
    };
    let interactive = !a.yes && std::io::stdin().is_terminal();
    let fate = deb::install(dirs, &deb, rec, old, plan, delete.clone(), interactive)?;
    match p
        .commands
        .keys()
        .find(|c| **c == p.name)
        .or(p.commands.keys().next())
    {
        Some(c) => out(&format!("Installed {}. Run: {c}", p.name))?,
        None => out(&format!("Installed {}.", p.name))?,
    }
    report_source(fate, delete)
}

fn report_source(fate: SourceFate, delete: Option<SourceFile>) -> Result<()> {
    match (fate, delete) {
        (SourceFate::Deleted, Some(s)) => out(&format!("Deleted {}", s.path.display())),
        (SourceFate::Kept(why), Some(s)) => {
            eprintln!("warning: kept {}: {why}", s.path.display());
            Ok(())
        }
        _ => Ok(()),
    }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn clean_lines(v: &[String]) -> String {
    v.iter().map(|s| clean(s)).collect::<Vec<_>>().join("\n  ")
}

/// The record is readable and shown by `info`; don't store passwords or
/// signed-URL tokens in it.
fn public_url(url: &str) -> String {
    let base = url.split(['?', '#']).next().unwrap_or(url);
    match base.split_once("://") {
        Some((scheme, rest)) => {
            let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
            let host = host.rsplit('@').next().unwrap_or(host);
            format!("{scheme}://{host}{path}")
        }
        None => base.to_string(),
    }
}

fn check_single(p: &Path) -> Result<()> {
    let e = elf::parse(&File::open(p)?)?;
    if let Some(why) = e.cpu_problem() {
        bail!("this program is {why}");
    }
    if e.truncated {
        bail!("the file is incomplete; download it again");
    }
    if !e.executable {
        bail!("this is a library or object file, not a program");
    }
    Ok(())
}

fn mark_executable(p: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    // Zips made on Windows lose the executable bit. Links were already checked
    // to stay inside the app, so following one here is safe.
    fs::set_permissions(p, fs::Permissions::from_mode(0o755))
        .context("cannot mark the program executable")
}

fn tree_size(root: &Path) -> Result<u64> {
    let mut n = 0;
    for (rel, _) in archive::walk(root)? {
        n += fs::symlink_metadata(root.join(rel))?.len();
    }
    Ok(n)
}

fn path_hint(dirs: &Dirs, cmd: &str) {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let all: Vec<_> = std::env::split_paths(&path).collect();
    match all.iter().position(|p| *p == dirs.bin) {
        None => eprintln!(
            "note: {0} is not on your PATH. Add this to your shell's startup file:\n  export PATH=\"{0}:$PATH\"",
            dirs.bin.display()
        ),
        Some(i) => {
            if let Some(p) = all[..i].iter().map(|d| d.join(cmd)).find(|p| p.is_file()) {
                eprintln!(
                    "note: {} comes first on your PATH, so '{cmd}' will still run that one",
                    p.display()
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_is_well_formed() {
        Cli::command().debug_assert();
    }

    #[test]
    fn secrets_are_not_recorded() {
        assert_eq!(
            public_url("https://u:p@x.org/a.zip?sig=1#z"),
            "https://x.org/a.zip"
        );
        assert_eq!(
            public_url("https://x.org/a@2/b.zip"),
            "https://x.org/a@2/b.zip"
        );
    }
}
