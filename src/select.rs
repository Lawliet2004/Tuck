//! Guessing names from file names, and choosing which programs to expose.
use crate::archive::{Program, is_program, walk};
use crate::registry::validate_name;
use crate::util::{self, clean};
use anyhow::{Result, bail};
use std::collections::BTreeMap;
use std::path::Path;

/// `ripgrep-14.1.1-x86_64-unknown-linux-musl.tar.gz` -> (`ripgrep`, `14.1.1`)
pub fn guess(file: &str) -> (Option<String>, Option<String>) {
    let mut s = file.to_ascii_lowercase();
    loop {
        let known = [
            ".tar",
            ".tgz",
            ".txz",
            ".tbz2",
            ".tbz",
            ".tzst",
            ".gz",
            ".xz",
            ".zst",
            ".bz2",
            ".zip",
            ".bin",
            ".appimage",
        ];
        match known.iter().find_map(|e| s.strip_suffix(e)) {
            Some(rest) => s = rest.to_string(),
            None => break,
        }
    }
    let mut name = String::new();
    let mut version = None;
    let mut ended = false;
    let mut sep = "";
    let mut rest = s.as_str();
    while !rest.is_empty() {
        let end = rest.find(['-', '_', ' ']).unwrap_or(rest.len());
        let (tok, tail) = rest.split_at(end);
        rest = tail.get(1..).unwrap_or("");
        if let Some(v) = as_version(tok) {
            ended = true;
            // "86" and "64" are pieces of x86_64, not versions.
            if version.is_none() && !name.is_empty() && !matches!(v, "64" | "32" | "86") {
                version = Some(v.to_string());
            }
        } else if is_platform(tok) {
            ended = true;
        } else if !ended && !tok.is_empty() {
            // `go1.25.5.linux`: name and version run together
            let digit = tok
                .find(|c: char| c.is_ascii_digit())
                .filter(|&i| i > 0 && tok[i..].contains('.'));
            let (n, v) = tok.split_at(digit.unwrap_or(tok.len()));
            name = format!("{name}{sep}{n}");
            if !v.is_empty() {
                let v: Vec<_> = v
                    .split('.')
                    .take_while(|p| p.starts_with(|c: char| c.is_ascii_digit()))
                    .collect();
                version = Some(v.join("."));
                ended = true;
            }
        }
        sep = if tail.starts_with('_') { "_" } else { "-" };
    }
    let vague = ["download", "latest", "release", "file", "app", "index"].contains(&name.as_str());
    (
        Some(name).filter(|n| !vague && validate_name(n).is_ok()),
        version,
    )
}

fn as_version(t: &str) -> Option<&str> {
    let v = t.strip_prefix('v').unwrap_or(t);
    (v.starts_with(|c: char| c.is_ascii_digit())
        && v.split('.')
            .all(|p| p.starts_with(|c: char| c.is_ascii_digit()))
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || ".+".contains(c))
        && v.chars().filter(char::is_ascii_alphabetic).count() <= 5
        && validate_name(v).is_ok())
    .then_some(v)
}

fn is_platform(t: &str) -> bool {
    let t = t.split('.').next().unwrap_or(t);
    [
        "linux", "linux64", "linux32", "x86", "x64", "amd64", "i686", "i386", "aarch64", "arm64",
        "armv7", "unknown", "gnu", "musl", "static", "portable", "stable", "latest", "release",
        "ubuntu", "debian", "pc",
    ]
    .contains(&t)
}

/// The command name for a program file: `jq-linux-amd64` -> `jq`.
fn command_name(rel: &Path) -> Option<String> {
    let base = rel.file_name()?.to_str()?;
    let base = base.strip_suffix(".sh").unwrap_or(base);
    let platform = base
        .to_ascii_lowercase()
        .split(['-', '_'])
        .skip(1)
        .any(is_platform);
    let name = if platform {
        guess(base).0?
    } else {
        base.to_string()
    };
    validate_name(&name).ok().map(|()| name)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub rel: String,
    pub cmd: String,
    pub score: i32,
}

/// Everything in the tree that could be the app's command, best first.
fn candidates(root: &Path, app: Option<&str>) -> Result<(Vec<Candidate>, Option<String>)> {
    let mut out = Vec::new();
    let mut problem = None;
    let files = walk(root)?;
    let mut desktop_exec = Vec::new();
    for (rel, _) in files
        .iter()
        .filter(|(r, _)| r.extension().is_some_and(|e| e == "desktop"))
    {
        if let Ok(text) = std::fs::read_to_string(root.join(rel)) {
            let exec = text.lines().find_map(|l| l.strip_prefix("Exec="));
            if let Some(cmd) = exec.and_then(|e| e.split_whitespace().next()) {
                desktop_exec.push(
                    cmd.trim_matches('"')
                        .rsplit('/')
                        .next()
                        .unwrap_or(cmd)
                        .to_string(),
                );
            }
        }
    }
    for (rel, _) in &files {
        let path = root.join(rel);
        if !std::fs::metadata(&path).is_ok_and(|m| m.is_file()) {
            continue; // dangling link, or a link to a folder
        }
        let Some(rel_s) = rel.to_str() else { continue };
        match is_program(&path)? {
            Program::No => continue,
            Program::AppImage => {
                problem.get_or_insert(
                    "it contains an AppImage; unpack the archive and run tuck on that file".into(),
                );
                continue;
            }
            Program::Elf(e) => {
                if let Some(p) = e.cpu_problem() {
                    problem = Some(format!("it is {p}"));
                    continue;
                }
            }
            Program::Script => {}
        }
        let Some(cmd) = command_name(rel) else {
            continue;
        };
        let lower = cmd.to_ascii_lowercase();
        if lower.ends_with(".so") || lower.contains(".so.") {
            continue;
        }
        let depth = rel.components().count() as i32 - 1;
        let mut score = -5 * depth;
        if desktop_exec.contains(&cmd) {
            score += 50;
        }
        if app == Some(lower.as_str()) {
            score += 40;
        }
        if depth == 0 || (depth == 1 && rel.starts_with("bin")) {
            score += 20;
        }
        if [
            "crashpad",
            "chrome-sandbox",
            "chrome_",
            "uninstall",
            "install",
            "update",
            "helper",
            "autorun",
        ]
        .iter()
        .any(|h| lower.contains(h))
        {
            score -= 50;
        }
        let inner = |n: &str| {
            rel.parent()
                .is_some_and(|p| p.components().any(|c| c.as_os_str() == n))
        };
        if [
            "lib",
            "libexec",
            "resources",
            "test",
            "tests",
            "examples",
            "node_modules",
        ]
        .iter()
        .any(|n| inner(n))
        {
            score -= 30;
        }
        if rel
            .extension()
            .is_some_and(|e| ["sh", "py", "pl", "js", "rb"].iter().any(|x| e == *x))
        {
            score -= 10;
        }
        out.push(Candidate {
            rel: rel_s.to_string(),
            cmd,
            score,
        });
    }
    if files
        .iter()
        .any(|(r, _)| r.extension().is_some_and(|e| e == "deb"))
    {
        problem.get_or_insert(
            "it contains a .deb; unpack the archive and run tuck on that file".into(),
        );
    }
    out.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.rel.cmp(&b.rel)));
    Ok((out, problem))
}

pub struct Choice {
    /// Command -> path in the app.
    pub commands: BTreeMap<String, String>,
    /// The command whose libraries must check out.
    pub primary: String,
    pub unused: Vec<String>,
}

/// Pick what to put on PATH. `bins` holds `path` or `path=command` requests.
pub fn choose(
    root: &Path,
    app: Option<&str>,
    bins: &[String],
    interactive: bool,
) -> Result<Choice> {
    let (all, problem) = candidates(root, app)?;
    if !bins.is_empty() {
        let mut commands = BTreeMap::new();
        let mut primary = None;
        for b in bins {
            let (rel, cmd) = match b.split_once('=') {
                Some((r, c)) => (r, Some(c.to_string())),
                None => (b.as_str(), None),
            };
            let rel = rel.trim_start_matches("./");
            let Some(c) = all.iter().find(|c| c.rel == rel) else {
                bail!(
                    "--bin: '{}' is not a program in this archive.{}",
                    clean(rel),
                    listing(&all)
                );
            };
            let cmd = cmd.unwrap_or_else(|| c.cmd.clone());
            validate_name(&cmd)?;
            primary.get_or_insert(cmd.clone());
            if commands.insert(cmd.clone(), c.rel.clone()).is_some() {
                bail!("--bin: two programs would both be called '{cmd}'");
            }
        }
        return Ok(Choice {
            commands,
            primary: primary.unwrap_or_default(),
            unused: vec![],
        });
    }
    let Some(best) = all.first() else {
        if let Some(p) = problem {
            bail!("nothing to install: {p}");
        }
        let source = [
            "configure",
            "Makefile",
            "CMakeLists.txt",
            "Cargo.toml",
            "go.mod",
            "package.json",
            "setup.py",
            "meson.build",
        ];
        if source.iter().any(|f| root.join(f).exists()) {
            bail!("this looks like source code, not a ready-to-run app");
        }
        bail!("there is no program in this archive");
    };
    // A top-level bin/ is the author's own list of commands.
    let public: Vec<_> = all
        .iter()
        .filter(|c| {
            c.score > -20
                && Path::new(&c.rel).parent() == Some(Path::new("bin"))
                && !c.rel.ends_with(".sh")
        })
        .collect();
    if !public.is_empty() {
        let mut commands = BTreeMap::new();
        for c in &public {
            commands
                .entry(c.cmd.clone())
                .or_insert_with(|| c.rel.clone());
        }
        return Ok(Choice {
            commands,
            primary: public[0].cmd.clone(),
            unused: vec![],
        });
    }
    let mut pick = best;
    let close: Vec<_> = all.iter().filter(|c| best.score - c.score < 15).collect();
    if close.len() > 1 {
        if !interactive {
            bail!(
                "several programs could be the app; choose with --bin <path>.{}",
                listing(&all)
            );
        }
        let shown = &close[..close.len().min(20)];
        let mut q = String::from("Which program is the app?\n");
        for (i, c) in shown.iter().enumerate() {
            q += &format!("  {}) {}\n", i + 1, clean(&c.rel));
        }
        let n: usize = util::ask(&format!("{q}Number: "))?.parse().unwrap_or(0);
        match n.checked_sub(1).and_then(|i| shown.get(i)) {
            Some(c) => pick = c,
            None => bail!("no program chosen"),
        }
    }
    Ok(Choice {
        commands: BTreeMap::from([(pick.cmd.clone(), pick.rel.clone())]),
        primary: pick.cmd.clone(),
        unused: all
            .iter()
            .filter(|c| c.rel != pick.rel && c.score >= 0)
            .map(|c| c.rel.clone())
            .collect(),
    })
}

fn listing(all: &[Candidate]) -> String {
    let mut s = String::from(" Programs found:");
    for c in all.iter().take(20) {
        s += &format!("\n  {}", clean(&c.rel));
    }
    if all.len() > 20 {
        s += &format!("\n  ... and {} more", all.len() - 20);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_versions_from_real_release_files() {
        for (file, name, version) in [
            (
                "ripgrep-14.1.1-x86_64-unknown-linux-musl.tar.gz",
                "ripgrep",
                Some("14.1.1"),
            ),
            (
                "bat-v0.25.0-x86_64-unknown-linux-gnu.tar.gz",
                "bat",
                Some("0.25.0"),
            ),
            ("node-v24.0.0-linux-x64.tar.xz", "node", Some("24.0.0")),
            ("gh_2.80.0_linux_amd64.tar.gz", "gh", Some("2.80.0")),
            ("nvim-linux-x86_64.tar.gz", "nvim", None),
            ("jq-linux-amd64", "jq", None),
            ("yt-dlp_linux", "yt-dlp", None),
            ("go1.25.5.linux-amd64.tar.gz", "go", Some("1.25.5")),
            ("eza_x86_64-unknown-linux-gnu.tar.gz", "eza", None),
            (
                "lazygit_0.44.1_Linux_x86_64.tar.gz",
                "lazygit",
                Some("0.44.1"),
            ),
            ("firefox-146.0.tar.xz", "firefox", Some("146.0")),
            ("ffmpeg-release-amd64-static.tar.xz", "ffmpeg", None),
            (
                "helix-25.07.1-x86_64-linux.tar.xz",
                "helix",
                Some("25.07.1"),
            ),
            ("docker-compose-linux-x86_64", "docker-compose", None),
            ("firefox-latest.tar.xz", "firefox", None),
            ("btop-x86_64-linux-musl.tbz", "btop", None),
        ] {
            assert_eq!(
                guess(file),
                (Some(name.into()), version.map(Into::into)),
                "{file}"
            );
        }
        assert_eq!(guess("download"), (None, None));
        assert_eq!(guess("linux-x64.zip").0, None);
        assert_eq!(guess("../../etc").0, None);
    }
}
