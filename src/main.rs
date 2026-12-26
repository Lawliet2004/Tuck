//! tuck: install an app from a URL or file, then delete the installer.
mod appimage;
mod archive;
mod deb;
mod elf;
mod fetch;
mod menu;
mod registry;
mod select;
mod txn;
mod util;

use anyhow::{Context, Result, bail};
use clap::{Args, CommandFactory, Parser, Subcommand};
use registry::{Dirs, Record};
use std::fs::{self, File};
use std::io::{IsTerminal, Read, Write};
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
    after_help = "Examples:\n  tuck https://example.com/app.tar.gz\n  tuck ./app.AppImage\n  tuck curl -H \"Authorization: Bearer $TOKEN\" https://example.com/app.deb"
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
    /// Download with curl, then install. tuck's options go first, then curl's
    Curl {
        #[command(flatten)]
        opts: InstallOpts,
        #[arg(
            required = true,
            trailing_var_arg = true,
            allow_hyphen_values = true,
            value_name = "CURL ARGS"
        )]
        args: Vec<String>,
    },
    /// Check installed apps and repair what can safely be repaired
    Doctor,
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
    #[command(flatten)]
    opts: InstallOpts,
}

#[derive(Args)]
struct InstallOpts {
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
    /// Add a menu entry even if this doesn't look like a graphical app
    #[arg(long, conflicts_with = "no_menu")]
    menu: bool,
    /// Don't add a menu entry
    #[arg(long)]
    no_menu: bool,
    /// Unpack an AppImage: starts faster and needs no FUSE, but uses more space
    #[arg(long)]
    unpack: bool,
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
        Some(Cmd::Install(a)) => {
            let target = a
                .target
                .context("nothing to install: give a URL or a file")?;
            install(&dirs, Target::Named(target), a.opts)
        }
        Some(Cmd::Curl { opts, args }) => install(&dirs, Target::Curl(args), opts),
        Some(Cmd::Doctor) => doctor(&dirs),
        None => match cli.install.target {
            Some(t) => install(&dirs, Target::Named(t), cli.install.opts),
            None => Ok(Cli::command().print_help()?),
        },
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
    if r.menu {
        out(&format!(
            "  Menu      {}",
            dirs.menu.join(format!("tuck-{}.desktop", r.id)).display()
        ))?;
    }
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
        let (id, had_menu) = (r.id.clone(), r.menu);
        txn::remove(dirs, r)?;
        if had_menu {
            menu::refresh(dirs);
        }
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

enum Target {
    Named(String),
    Curl(Vec<String>),
}

fn install(dirs: &Dirs, target: Target, a: InstallOpts) -> Result<()> {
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
    let target = match target {
        Target::Named(t) => t,
        Target::Curl(args) => {
            let (name, url) = fetch::curl(&args, &part)?;
            let file = File::open(&part).context("cannot read the download")?;
            let shown = public_url(&url);
            return install_file(
                dirs,
                &a,
                &staging,
                txid,
                file,
                name,
                shown.clone(),
                None,
                &shown,
            );
        }
    };
    let target = target.as_str();
    let (file, file_name, source) = if target == "-" {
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
    install_file(
        dirs, &a, &staging, txid, file, file_name, source, local, target,
    )
}

#[allow(clippy::too_many_arguments)]
fn install_file(
    dirs: &Dirs,
    a: &InstallOpts,
    staging: &Staging,
    txid: String,
    mut file: File,
    file_name: String,
    source: String,
    local: Option<(SourceFile, bool)>,
    target: &str,
) -> Result<()> {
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
            a,
            staging,
            Fetched {
                txid,
                source,
                sha256,
                packed,
                local,
            },
        );
    }
    let (guessed, mut version) = select::guess(&file_name);
    let named = a.name.as_ref().map(|n| n.to_ascii_lowercase()).or(guessed);
    let tree = staging.0.join("tree");
    fs::create_dir(&tree)?;
    let mut warnings = Vec::new();
    let mut entry = None; // the app's own menu entry
    let mut icon = None;
    let mut sandboxed = false;
    let (root, choice, id) = if format == archive::Format::AppImage {
        if !a.bin.is_empty() {
            bail!("--bin doesn't apply to an AppImage; it has one program");
        }
        let image = appimage::open(&file)?;
        let (desktop, found) = image.menu(named.as_deref().unwrap_or_default());
        let own = |k: &str| desktop.as_deref().and_then(|d| menu::field(d, k));
        version = version.or_else(|| {
            own("X-AppImage-Version")
                .map(|v| match v.strip_prefix('v') {
                    Some(n) if n.starts_with(|c: char| c.is_ascii_digit()) => n.to_string(),
                    _ => v,
                })
                .filter(|v| registry::validate_name(v).is_ok())
        });
        let id = named
            .or_else(|| own("Name").map(|n| n.to_ascii_lowercase().replace(' ', "-")))
            .context("can't tell what this app is called; pass --name <name>")?;
        registry::validate_name(&id)?;
        let fuse = image.fuse_problem();
        let program = if a.unpack || (fuse.is_some() && image.readable()) {
            image.unpack(&tree)?;
            if let (Some(why), false) = (&fuse, a.unpack) {
                warnings.push(format!(
                    "can't run as a single file here ({why}), so it is unpacked instead"
                ));
            }
            appimage::write_launcher(&tree)?
        } else if let Some(why) = fuse {
            bail!("this AppImage can't run here: {why}, and tuck can't unpack this kind");
        } else {
            let name = format!("{id}.AppImage");
            archive::unpack(&mut file, archive::Format::Elf, &tree, &name)?;
            name
        };
        if let Some(i) = found {
            let name = format!(".tuck-icon.{}", i.ext);
            File::options()
                .write(true)
                .create_new(true)
                .open(tree.join(&name))?
                .write_all(&i.data)?;
            icon = Some(name);
        }
        sandboxed = image
            .files()
            .iter()
            .any(|f| f.file_name().is_some_and(|n| n == "chrome-sandbox"));
        entry = desktop;
        let choice = select::Choice {
            commands: [(id.clone(), program)].into(),
            primary: id.clone(),
            unused: vec![],
        };
        (tree, choice, id)
    } else {
        if a.unpack {
            bail!("--unpack is only for AppImages");
        }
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
        let ask = !a.yes && std::io::stderr().is_terminal();
        let choice = select::choose(&root, named.as_deref(), &a.bin, ask)?;
        let id = named.unwrap_or_else(|| choice.primary.to_ascii_lowercase());
        registry::validate_name(&id)?;
        (root, choice, id)
    };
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

    // Menu entry
    if format != archive::Format::AppImage {
        (entry, icon) = find_entry(&root, &files, &id, &choice);
        sandboxed = files
            .iter()
            .any(|f| f.file_name().is_some_and(|n| n == "chrome-sandbox"));
    }
    let graphical = entry.is_some()
        || format == archive::Format::AppImage
        || is_graphical(&root, &files, &choice);
    let mut has_menu = false;
    if a.menu || (graphical && !a.no_menu) {
        let program = choice
            .commands
            .get(&choice.primary)
            .map_or("", String::as_str);
        let icon = icon.map(|i| dirs.link_target(&id, &i));
        match menu::build(
            entry.as_deref(),
            &id,
            &dirs.link_target(&id, program),
            icon.as_deref(),
        ) {
            Some(text) => {
                menu::write(&root, &text)?;
                has_menu = true;
            }
            None => warnings
                .push("no menu entry: the path to your home folder can't be used in one".into()),
        }
    }
    if sandboxed && appimage::sandbox_blocked() {
        warnings.push(SANDBOX_HELP.into());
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
    if has_menu {
        eprintln!("  Menu       adds an entry for your desktop");
    }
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
        schema: registry::schema_for(false, has_menu),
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
        menu: has_menu,
    };
    let fate = txn::install(dirs, &root, rec, old, delete.clone())?;
    out(&format!("Installed {id}. Run: {}", choice.primary))?;
    report_source(fate, delete)?;
    if has_menu {
        menu::refresh(dirs);
    }
    path_hint(dirs, &choice.primary);
    Ok(())
}

const SANDBOX_HELP: &str = "this system blocks the browser sandbox this app uses, so it may not start. \
    To allow it: https://github.com/Lawliet2004/Tuck#apps-that-use-chromes-sandbox";

/// The menu entry and icon that came with an archive.
fn find_entry(
    root: &Path,
    files: &[PathBuf],
    id: &str,
    choice: &select::Choice,
) -> (Option<String>, Option<String>) {
    let program = choice
        .commands
        .get(&choice.primary)
        .and_then(|r| r.rsplit('/').next())
        .unwrap_or(id);
    let entry = files
        .iter()
        .filter(|f| f.extension().is_some_and(|e| e == "desktop"))
        .filter_map(|f| {
            let meta = fs::metadata(root.join(f))
                .ok()
                .filter(|m| m.len() < 1 << 18)?;
            let text = meta
                .is_file()
                .then(|| fs::read_to_string(root.join(f)).ok())??;
            let exec = menu::field(&text, "Exec")?;
            let runs = exec
                .split_whitespace()
                .next()?
                .trim_matches('"')
                .rsplit('/')
                .next()?
                == program;
            // An entry for some other program would be wrong, not just useless.
            let named = f
                .file_stem()
                .is_some_and(|s| s.to_string_lossy().to_ascii_lowercase().contains(id));
            (runs || named).then_some((runs, text))
        })
        .max_by_key(|(runs, _)| *runs)
        .map(|(_, t)| t);
    let wanted = entry.as_deref().and_then(|e| menu::field(e, "Icon"));
    let read = |p: &Path, max: u64| {
        let mut out = Vec::new();
        File::open(root.join(p))
            .ok()?
            .take(max)
            .read_to_end(&mut out)
            .ok()?;
        Some(out)
    };
    let icon = menu::pick_icon(files, wanted.as_deref(), id, read);
    (entry, icon.and_then(|p| p.to_str().map(String::from)))
}

/// Without a menu entry of its own, does this look like a desktop app?
fn is_graphical(root: &Path, files: &[PathBuf], choice: &select::Choice) -> bool {
    let toolkit = |l: &String| {
        [
            "libgtk-",
            "libX11.",
            "libxcb.",
            "libwayland-client",
            "libQt5Gui",
            "libQt6Gui",
            "libSDL",
        ]
        .iter()
        .any(|p| l.starts_with(p))
    };
    let linked = choice
        .commands
        .get(&choice.primary)
        .is_some_and(|r| elf::needed(&root.join(r)).iter().any(toolkit));
    // Browsers and Electron apps start through a small launcher.
    linked
        || files
            .iter()
            .filter_map(|f| f.file_name())
            .any(|n| n == "chrome-sandbox" || n == "libxul.so")
}

fn doctor(dirs: &Dirs) -> Result<()> {
    dirs.create()?;
    let _lock = registry::lock(dirs)?;
    txn::recover(dirs, true)?;
    let (apps, bad) = registry::load_all(dirs)?;
    let mut problems = 0;
    let mut report = |app: &str, text: &str| -> Result<()> {
        problems += 1;
        out(&format!("PROBLEM  {app}: {text}"))
    };
    for b in &bad {
        report("records", b)?;
    }
    let sys = apps
        .iter()
        .any(|a| a.deb.is_some())
        .then(deb::System::read)
        .transpose()?;
    let fixed = |app: &str, what: &str| out(&format!("Fixed    {app}: {what}"));
    for r in &apps {
        if let (Some(d), Some(s)) = (&r.deb, &sys) {
            if s.absent(&d.package) {
                report(
                    &r.id,
                    &format!("removed outside tuck; to forget it: tuck remove {}", r.id),
                )?;
            } else if s.healthy(&d.package).is_none() {
                report(
                    &r.id,
                    "half installed; to repair: sudo dpkg --configure -a && sudo apt-get -f install",
                )?;
            }
            continue;
        }
        let (done, wrong) = txn::repair(dirs, r);
        for d in &done {
            fixed(&r.id, d)?;
        }
        for w in &wrong {
            report(&r.id, &clean(w))?;
        }
        let root = dirs.app(&r.id).join(&r.release);
        let mut inside: Vec<_> = archive::walk(&root)
            .unwrap_or_default()
            .into_iter()
            .map(|(p, _)| p)
            .collect();
        for (cmd, rel) in r.commands.iter().filter(|_| wrong.is_empty()) {
            let path = root.join(rel);
            let Ok(archive::Program::AppImage) = archive::is_program(&path) else {
                for l in elf::check_libs(&path, &root).unwrap_or_default().fatal {
                    report(&r.id, &format!("'{cmd}' can't start: {}", clean(&l)))?;
                }
                continue;
            };
            match File::open(&path)
                .map_err(Into::into)
                .and_then(|f| appimage::open(&f))
            {
                Ok(image) => {
                    if let Some(why) = image.fuse_problem() {
                        report(&r.id, &format!("can't start: {why}"))?;
                    }
                    inside.extend(image.files());
                }
                Err(e) => report(&r.id, &format!("{e:#}"))?,
            }
        }
        let electron = inside.iter().any(|p| p.ends_with("chrome-sandbox"));
        if electron && appimage::sandbox_blocked() {
            report(&r.id, SANDBOX_HELP)?;
        }
    }
    // With an unreadable record, what looks stray may belong to that app.
    if bad.is_empty() {
        for l in txn::stray_links(dirs, &apps) {
            util::remove_file_if_present(&l)?;
            fixed("links", &format!("removed the leftover {}", l.display()))?;
        }
        for e in fs::read_dir(&dirs.apps)?.flatten() {
            let name = e.file_name();
            if !apps.iter().any(|a| a.deb.is_none() && *a.id == *name) {
                report(
                    "files",
                    &format!(
                        "{} belongs to no installed app; delete it if you don't need it",
                        e.path().display()
                    ),
                )?;
            }
        }
    }
    menu::refresh(dirs);
    if problems > 0 {
        bail!("{problems} found that need your attention");
    }
    out(&format!(
        "{} checked, no problems left.",
        if apps.len() == 1 {
            "1 app".into()
        } else {
            format!("{} apps", apps.len())
        }
    ))
}

struct Fetched {
    txid: String,
    source: String,
    sha256: String,
    packed: u64,
    local: Option<(SourceFile, bool)>,
}

fn install_deb(dirs: &Dirs, a: &InstallOpts, staging: &Staging, f: Fetched) -> Result<()> {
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
        menu: false,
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
