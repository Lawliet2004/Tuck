//! Desktop menu entries.
//!
//! The entry is a file inside the app's own release folder; the applications
//! folder only gets a link to it, so it is installed, upgraded and rolled back
//! exactly like a command.
use crate::registry::Dirs;
use anyhow::{Context, Result};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const FILE: &str = ".tuck.desktop";
pub const MAX_ICON: u64 = 8 << 20;

/// Write an entry for `id` that starts `exec`, based on the app's own if it has one.
pub fn build(source: Option<&str>, id: &str, exec: &Path, icon: Option<&Path>) -> Option<String> {
    let exec = quote(exec)?;
    let icon = match icon {
        Some(i) => i
            .to_str()
            .filter(|s| !s.contains(char::is_control))?
            .replace('\\', "\\\\"),
        None => "application-x-executable".into(),
    };
    source.and_then(|s| adapt(s, &exec, &icon)).or_else(|| {
        let mut name = id.to_string();
        if let Some(c) = name.get_mut(..1) {
            c.make_ascii_uppercase();
        }
        Some(format!(
            "[Desktop Entry]\nType=Application\nName={name}\nExec={exec}\nIcon={icon}\nTerminal=false\n"
        ))
    })
}

/// Keep the author's names, categories and file types; replace what must point
/// at the installed copy.
fn adapt(source: &str, exec: &str, icon: &str) -> Option<String> {
    let mut out = String::new();
    let (mut main, mut keep) = (false, false);
    let (mut app, mut named, mut runs) = (false, false, false);
    for line in source.lines().map(str::trim) {
        if line.starts_with('[') {
            main = line == "[Desktop Entry]";
            keep = main || line.starts_with("[Desktop Action ");
            if keep {
                out += &format!("{line}\n");
            }
            if main {
                out += &format!("Icon={icon}\n");
            }
            continue;
        }
        let Some((key, value)) = line.split_once('=').filter(|_| keep) else {
            continue;
        };
        let (key, value) = (key.trim_end(), value.trim_start());
        if line.contains(char::is_control) {
            continue;
        }
        match key {
            // These would bypass, hide or misplace the installed copy.
            "TryExec" | "DBusActivatable" | "Path" | "Hidden" | "Icon" => continue,
            "Exec" => {
                runs |= main;
                out += &format!("Exec={}\n", replace_program(value, exec));
                continue;
            }
            "Type" if main => app = value == "Application",
            "Name" if main => named = !value.is_empty(),
            _ => {}
        }
        out += &format!("{key}={value}\n");
    }
    (app && named && runs).then_some(out)
}

/// `AppRun --flag %U` -> `"/path/to/app" --flag %U`
fn replace_program(value: &str, exec: &str) -> String {
    let split = |s: &str| -> (String, String) {
        let s = s.trim_start();
        let mut quoted = false;
        let mut escaped = false;
        let end = s
            .char_indices()
            .find(|&(_, c)| {
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == '"' {
                    quoted = !quoted;
                } else {
                    return c.is_whitespace() && !quoted;
                }
                false
            })
            .map_or(s.len(), |(i, _)| i);
        (s[..end].to_string(), s[end..].trim().to_string())
    };
    let (mut program, mut rest) = split(value);
    let mut prefix = String::new();
    if program.rsplit('/').next() == Some("env") {
        prefix = "env ".into();
        loop {
            (program, rest) = split(&rest);
            if !program.contains('=') {
                break;
            }
            prefix += &format!("{program} ");
        }
    }
    // `sh -c '...'` wraps a command that no longer applies.
    if ["sh", "bash"].contains(&program.trim_matches('"').rsplit('/').next().unwrap_or("")) {
        rest.clear();
    }
    format!("{prefix}{exec} {rest}").trim_end().to_string()
}

/// Quote a path for `Exec`: once for the command line, once for the file format.
fn quote(p: &Path) -> Option<String> {
    let s = p.to_str().filter(|s| !s.contains(char::is_control))?;
    let mut q = String::from("\"");
    for c in s.chars() {
        match c {
            '\\' => q += "\\\\\\\\",
            '"' | '`' | '$' => q += &format!("\\\\{c}"),
            '%' => q += "%%",
            c => q.push(c),
        }
    }
    Some(q + "\"")
}

pub fn field(source: &str, key: &str) -> Option<String> {
    let body = source.split("[Desktop Entry]").nth(1)?;
    body.lines()
        .map(str::trim)
        .take_while(|l| !l.starts_with('['))
        .find_map(|l| l.strip_prefix(key)?.trim_start().strip_prefix('='))
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Choose the best icon among `files`. `wanted` is the entry's own `Icon=`.
pub fn pick_icon(
    files: &[PathBuf],
    wanted: Option<&str>,
    id: &str,
    read: impl Fn(&Path, u64) -> Option<Vec<u8>>,
) -> Option<PathBuf> {
    let wanted = wanted.map(|w| {
        let base = w.rsplit('/').next().unwrap_or(w);
        base.trim_end_matches(".png")
            .trim_end_matches(".svg")
            .to_ascii_lowercase()
    });
    let rank = |p: &Path| -> Option<u8> {
        let ext = p.extension()?.to_str()?.to_ascii_lowercase();
        if ext != "png" && ext != "svg" {
            return None;
        }
        let stem = p.file_stem()?.to_str()?.to_ascii_lowercase();
        match stem.as_str() {
            s if wanted.as_deref() == Some(s) => Some(3),
            s if s == id => Some(2),
            "icon" | "logo" | "default128" | "default256" => Some(1),
            s if s.starts_with("product_logo_") => Some(1),
            _ => None,
        }
    };
    let best = files.iter().filter_map(|f| rank(f)).max()?;
    files
        .iter()
        .filter(|f| rank(f) == Some(best))
        .filter_map(|f| {
            let head = read(f, 1024)?;
            let size = match image_kind(&head)? {
                "svg" => 1025, // scales to any size
                _ => png_width(&head).filter(|w| *w <= 1024)?,
            };
            Some((size, f))
        })
        .max_by_key(|(s, f)| (*s, std::cmp::Reverse(f.components().count())))
        .map(|(_, f)| f.clone())
}

pub fn image_kind(b: &[u8]) -> Option<&'static str> {
    if b.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("png");
    }
    let head = String::from_utf8_lossy(&b[..b.len().min(1024)]).to_ascii_lowercase();
    let t = head.trim_start_matches('\u{feff}').trim_start();
    (t.starts_with("<svg")
        || (t.starts_with("<?xml") || t.starts_with("<!--")) && t.contains("<svg"))
    .then_some("svg")
}

fn png_width(b: &[u8]) -> Option<u32> {
    b.get(16..20)?.try_into().ok().map(u32::from_be_bytes)
}

/// Put the entry into the release folder. Never follows a link an archive planted.
pub fn write(root: &Path, text: &str) -> Result<()> {
    let p = root.join(FILE);
    crate::util::remove_file_if_present(&p)?;
    File::options()
        .write(true)
        .create_new(true)
        .open(&p)
        .and_then(|mut f| f.write_all(text.as_bytes()))
        .context("cannot write the menu entry")
}

/// Let the desktop notice new file types. Purely a convenience.
pub fn refresh(dirs: &Dirs) {
    if fs::metadata(&dirs.menu).is_ok() {
        let _ = Command::new("update-desktop-database")
            .args(["-q".as_ref(), dirs.menu.as_os_str()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn programs_are_replaced_and_arguments_kept() {
        for (from, to) in [
            ("AppRun --no-sandbox %U", "X --no-sandbox %U"),
            ("\"/opt/My App/run\" %f", "X %f"),
            ("env A=1 B=\"x y\" app --go", "env A=1 B=\"x y\" X --go"),
            ("sh -c 'cd /x && ./y'", "X"),
            ("app", "X"),
            ("", "X"),
            ("\"unclosed %U", "X"),
        ] {
            assert_eq!(replace_program(from, "X"), to, "{from}");
        }
    }

    #[test]
    fn the_authors_entry_is_adapted() {
        let src = "[Desktop Entry]\nType=Application\nName=Demo\nName[de]=Beispiel\nExec=AppRun %U\n\
            TryExec=/usr/bin/demo\nIcon=demo\nDBusActivatable=true\nMimeType=text/x-demo;\nActions=new;\n\
            [Desktop Action new]\nName=New\nExec=/usr/bin/demo --new\nIcon=x\n[X-Other]\nExec=evil\n";
        let e = build(
            Some(src),
            "demo",
            Path::new("/h/a b/$x/demo"),
            Some(Path::new("/h/i.png")),
        )
        .unwrap();
        assert!(e.contains("Exec=\"/h/a b/\\\\$x/demo\" %U\n"), "{e}");
        assert!(e.contains("Exec=\"/h/a b/\\\\$x/demo\" --new\n"), "{e}");
        assert!(
            e.contains("Icon=/h/i.png\n")
                && e.contains("Name[de]=Beispiel")
                && e.contains("MimeType=")
        );
        for gone in [
            "TryExec",
            "DBusActivatable",
            "evil",
            "X-Other",
            "Icon=x",
            "Icon=demo",
        ] {
            assert!(!e.contains(gone), "{gone}: {e}");
        }
        assert_eq!(field(src, "Name").as_deref(), Some("Demo"));
    }

    #[test]
    fn a_useless_entry_is_replaced_by_a_basic_one() {
        for src in [
            "",
            "[Desktop Entry]\nType=Link\nName=x\nExec=y",
            "junk",
            "[Desktop Entry]\nName=x",
        ] {
            let e = build(Some(src), "demo", Path::new("/d"), None).unwrap();
            assert!(e.contains("Name=Demo\nExec=\"/d\"\n"), "{e}");
        }
        assert!(build(None, "demo", Path::new("/a\nExec=evil"), None).is_none());
    }
}
