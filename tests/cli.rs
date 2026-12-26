//! End-to-end tests against the real binary, each in its own fake home.
//! Run with `cargo test --features failpoints` to include the crash tests.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

struct Home(TempDir);

impl Home {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }
    fn p(&self, rel: &str) -> PathBuf {
        self.0.path().join(rel)
    }
    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_tuck"));
        c.args(args)
            .current_dir(self.0.path())
            .stdin(Stdio::null())
            .env_clear();
        c.env("HOME", self.0.path());
        c.env(
            "PATH",
            format!("{}:/usr/bin:/bin", self.p(".local/bin").display()),
        );
        c
    }
    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }
    fn ok(&self, args: &[&str]) -> String {
        let o = self.run(args);
        assert!(o.status.success(), "{args:?}: {}", err(&o));
        String::from_utf8_lossy(&o.stdout).into_owned() + &err(&o)
    }
    fn fails(&self, args: &[&str], want: &str) {
        let o = self.run(args);
        assert_eq!(o.status.code(), Some(1), "{args:?}: {}", err(&o));
        assert!(
            err(&o).contains(want),
            "{args:?}: wanted {want:?}, got {}",
            err(&o)
        );
    }
    fn write(&self, name: &str, data: &[u8]) -> PathBuf {
        fs::write(self.p(name), data).unwrap();
        self.p(name)
    }
    /// What running an installed command prints, if it exists.
    fn exec(&self, cmd: &str) -> Option<String> {
        let o = Command::new(self.p(".local/bin").join(cmd)).output().ok()?;
        Some(String::from_utf8(o.stdout).unwrap().trim().into())
    }
    /// Every path tuck left on disk.
    fn leftovers(&self) -> Vec<String> {
        fn go(p: &Path, out: &mut Vec<String>) {
            for e in fs::read_dir(p).into_iter().flatten().flatten() {
                if e.file_type().unwrap().is_dir() {
                    go(&e.path(), out);
                }
                out.push(e.path().display().to_string());
            }
        }
        let mut v = Vec::new();
        for d in [
            ".local/share/tuck/apps",
            ".local/share/tuck/staging",
            ".local/state/tuck",
            ".local/bin",
            ".local/share/applications",
        ] {
            go(&self.p(d), &mut v);
        }
        let home = self.0.path().display().to_string();
        let mut v: Vec<String> = v.iter().map(|s| s.replacen(&home, "", 1)).collect();
        v.retain(|s| !s.ends_with("/mimeinfo.cache"));
        v.retain(|s| !s.ends_with("/lock") && !s.ends_with("/registry"));
        v
    }
}

fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

enum E<'a> {
    Exe(&'a str, &'a str),
    File(&'a str, &'a str),
    Sym(&'a str, &'a str),
    Hard(&'a str, &'a str),
    Fifo(&'a str),
}

fn tar(entries: &[E]) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    for e in entries {
        let mut h = tar::Header::new_gnu();
        h.set_size(0);
        h.set_mode(0o755);
        let (name, body) = match e {
            E::Exe(n, says) => (n, format!("#!/bin/sh\necho {says}\n")),
            E::File(n, body) => {
                h.set_mode(0o644);
                (n, body.to_string())
            }
            E::Sym(n, t) | E::Hard(n, t) => {
                h.set_entry_type(if matches!(e, E::Sym(..)) {
                    tar::EntryType::Symlink
                } else {
                    tar::EntryType::Link
                });
                h.as_old_mut().linkname[..t.len()].copy_from_slice(t.as_bytes());
                (n, String::new())
            }
            E::Fifo(n) => {
                h.set_entry_type(tar::EntryType::Fifo);
                (n, String::new())
            }
        };
        h.set_size(body.len() as u64);
        // Written raw: the builder would refuse the hostile names we want.
        h.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
        h.set_cksum();
        b.append(&h, body.as_bytes()).unwrap();
    }
    b.into_inner().unwrap()
}

fn gz(d: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    e.write_all(d).unwrap();
    e.finish().unwrap()
}

fn app(v: &str) -> Vec<u8> {
    gz(&tar(&[
        E::Exe("demo-1/demo", v),
        E::File("demo-1/data/readme", "hello"),
    ]))
}

// ---------- everyday use ----------

#[test]
fn local_install_list_info_remove() {
    let h = Home::new();
    let src = h.write("demo-1.2.3-linux-x64.tar.gz", &app("one"));
    let said = h.ok(&["-y", "./demo-1.2.3-linux-x64.tar.gz"]);
    assert!(
        said.contains("Installed demo") && said.contains("Deleted"),
        "{said}"
    );
    assert!(!src.exists());
    assert_eq!(h.exec("demo").as_deref(), Some("one"));
    assert!(h.ok(&["list"]).contains("1.2.3"));
    assert!(
        h.ok(&["info", "demo", "--json"])
            .contains("\"version\": \"1.2.3\"")
    );
    h.ok(&["remove", "-y", "demo"]);
    assert_eq!(h.leftovers(), Vec::<String>::new());
    h.fails(&["remove", "-y", "demo"], "not installed");
}

#[test]
fn every_compression_works_whatever_the_extension() {
    let t = tar(&[E::Exe("demo", "hi")]);
    let mut xz = liblzma::write::XzEncoder::new(Vec::new(), 1);
    xz.write_all(&t).unwrap();
    let mut bz = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
    bz.write_all(&t).unwrap();
    let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    z.start_file(
        "demo",
        zip::write::SimpleFileOptions::default().unix_permissions(0o755),
    )
    .unwrap();
    z.write_all(b"#!/bin/sh\necho hi\n").unwrap();
    for data in [
        t.clone(),
        gz(&t),
        xz.finish().unwrap(),
        bz.finish().unwrap(),
        zstd::encode_all(&t[..], 1).unwrap(),
        z.finish().unwrap().into_inner(),
    ] {
        let h = Home::new();
        h.write("demo.png", &data);
        h.ok(&["-y", "--name", "demo", "demo.png"]);
        assert_eq!(h.exec("demo").as_deref(), Some("hi"));
    }
}

#[test]
fn bare_and_compressed_executables() {
    let real = fs::read("/bin/ls").unwrap();
    for (name, data) in [
        ("tool-linux-amd64", real.clone()),
        ("tool-linux-amd64.gz", gz(&real)),
    ] {
        let h = Home::new();
        h.write(name, &data);
        h.ok(&["-y", name]);
        assert_eq!(fs::read(h.p(".local/bin/tool")).unwrap(), real);
    }
    let h = Home::new();
    h.write("tool", &real[..real.len() / 2]);
    h.fails(&["-y", "tool"], "incomplete");
    assert!(h.p("tool").exists());
}

#[test]
fn keep_dry_run_and_links_preserve_the_source() {
    let h = Home::new();
    let src = h.write("demo.tgz", &app("one"));
    h.ok(&["--dry-run", "demo.tgz"]);
    assert_eq!(h.leftovers(), Vec::<String>::new());
    h.ok(&["-y", "--keep", "demo.tgz"]);
    symlink(&src, h.p("link.tgz")).unwrap();
    h.ok(&["-y", "--name", "demo", "link.tgz"]);
    assert!(src.exists() && h.p("link.tgz").exists());
}

#[test]
fn no_terminal_means_no_guessing() {
    let h = Home::new();
    let src = h.write("demo.tgz", &app("one"));
    // setsid: detach from any terminal the test runner has.
    let o = Command::new("setsid")
        .args(["-w", env!("CARGO_BIN_EXE_tuck"), "demo.tgz"])
        .current_dir(h.0.path())
        .env("HOME", h.0.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(err(&o).contains("pass -y"), "{}", err(&o));
    assert!(src.exists());
    assert_eq!(h.leftovers(), Vec::<String>::new());
}

#[test]
fn several_programs() {
    let h = Home::new();
    let two = tar(&[E::Exe("x/alpha", "a"), E::Exe("x/beta", "b")]);
    h.write("pair.tar", &two);
    h.fails(&["-y", "pair.tar"], "several programs");
    h.ok(&["-y", "--bin", "alpha", "--bin", "beta=bee", "pair.tar"]);
    assert_eq!(
        (h.exec("alpha"), h.exec("bee")),
        (Some("a".into()), Some("b".into()))
    );
    // A bin/ folder is the author's list of commands.
    h.write(
        "kit.tar",
        &tar(&[
            E::Exe("k/bin/kit", "k"),
            E::Exe("k/bin/kit-extra", "e"),
            E::Exe("k/lib/inner", "i"),
        ]),
    );
    h.ok(&["-y", "kit.tar"]);
    assert_eq!(
        (h.exec("kit"), h.exec("kit-extra"), h.exec("inner")),
        (Some("k".into()), Some("e".into()), None)
    );
}

#[test]
fn never_replaces_files_it_does_not_own() {
    let h = Home::new();
    fs::create_dir_all(h.p(".local/bin")).unwrap();
    h.write(".local/bin/demo", b"mine");
    let src = h.write("demo.tgz", &app("one"));
    h.fails(&["-y", "demo.tgz"], "won't replace");
    assert!(src.exists());
    h.ok(&["-y", "--bin", "demo=demo2", "demo.tgz"]);
    assert_eq!(fs::read(h.p(".local/bin/demo")).unwrap(), b"mine");
    // The user swaps our command for their own; removal leaves theirs alone.
    fs::remove_file(h.p(".local/bin/demo2")).unwrap();
    h.write(".local/bin/demo2", b"mine too");
    h.ok(&["rm", "-y", "demo"]);
    assert_eq!(fs::read(h.p(".local/bin/demo2")).unwrap(), b"mine too");
}

#[test]
fn checksum_and_missing_libraries() {
    let h = Home::new();
    let src = h.write("demo.tgz", &app("one"));
    h.fails(&["-y", "--sha256", "00", "demo.tgz"], "does not match");
    assert!(src.exists());
    // A real binary asking for a library that can't exist.
    let mut b = fs::read("/bin/ls").unwrap();
    let at = b.windows(10).position(|w| w == b"libc.so.6\0").unwrap();
    b[at..at + 9].copy_from_slice(b"libq.so.9");
    let src = h.write("broken", &b);
    h.fails(&["-y", "broken"], "libq.so.9 is not installed");
    assert!(src.exists());
    h.ok(&["-y", "--allow-missing-libs", "broken"]);
    // One asking for a glibc newer than any that exists.
    let mut b = fs::read("/bin/ls").unwrap();
    let at = b.windows(8).position(|w| w == b"GLIBC_2.").unwrap();
    let end = at + b[at..].iter().position(|&c| c == 0).unwrap();
    b[at + 8..end].fill(b'9');
    h.write("newer", &b);
    h.fails(&["-y", "newer"], "is too old: needs GLIBC_2.9");
}

#[test]
fn sudo_is_refused_only_for_root() {
    // Not root here, so a stray SUDO_UID must not matter.
    let h = Home::new();
    assert!(
        h.cmd(&["list"])
            .env("SUDO_UID", "1000")
            .output()
            .unwrap()
            .status
            .success()
    );
}

#[test]
fn bundled_parts_with_missing_needs_are_a_warning() {
    // A plugin library, then the real program behind a launcher script.
    for part in ["lib/libplugin.so", "lib/real-program"] {
        let h = Home::new();
        let mut lib = fs::read("/bin/ls").unwrap();
        let at = lib.windows(10).position(|w| w == b"libc.so.6\0").unwrap();
        lib[at..at + 9].copy_from_slice(b"libq.so.9");
        let mut b = tar::Builder::new(Vec::new());
        for (name, mode, data) in [
            ("demo", 0o755, &b"#!/bin/sh\necho hi\n"[..]),
            (part, 0o644, &lib),
        ] {
            let mut hd = tar::Header::new_gnu();
            hd.set_size(data.len() as u64);
            hd.set_mode(mode);
            b.append_data(&mut hd, name, data).unwrap();
        }
        h.write("demo.tar", &b.into_inner().unwrap());
        let said = h.ok(&["-y", "demo.tar"]);
        assert!(said.contains("may not work: libq.so.9"), "{said}");
        assert_eq!(h.exec("demo").as_deref(), Some("hi"));
    }
}

// ---------- AppImages, menu entries, curl, doctor ----------

const ENTRY: &str = "[Desktop Entry]\nType=Application\nName=Demo App\nExec=AppRun %U\nIcon=demo\nCategories=Utility;\nX-AppImage-Version=9.1\n";

/// A real SquashFS behind a real ELF that is marked as an AppImage.
fn appimage(h: &Home, extra: &[(&str, &str)]) -> Vec<u8> {
    let dir = h.p("AppDir");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("usr/share")).unwrap();
    fs::write(
        dir.join("AppRun"),
        "#!/bin/sh\n. \"$(readlink -f \"$(dirname \"$0\")\")/usr/share/say\"\n",
    )
    .unwrap();
    fs::set_permissions(dir.join("AppRun"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(dir.join("usr/share/say"), "echo running").unwrap();
    fs::write(dir.join("demo.desktop"), ENTRY).unwrap();
    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    png.extend([0, 0, 0, 64, 0, 0, 0, 64]);
    fs::write(dir.join("usr/share/demo.png"), &png).unwrap();
    symlink("usr/share/demo.png", dir.join("demo.png")).unwrap();
    for (link, target) in extra {
        symlink(target, dir.join(link)).unwrap();
    }
    let sq = h.p("fs.sqsh");
    let _ = fs::remove_file(&sq);
    let o = Command::new("mksquashfs")
        .arg(&dir)
        .arg(&sq)
        .args(["-quiet", "-no-progress", "-processors", "1"])
        .output();
    assert!(o.expect("these tests need squashfs-tools").status.success());
    let mut elf = fs::read("/bin/ls").unwrap();
    elf[8..11].copy_from_slice(b"AI\x02");
    elf.extend(fs::read(&sq).unwrap());
    elf
}

#[test]
fn appimage_gets_a_command_an_icon_and_a_menu_entry() {
    let h = Home::new();
    let img = appimage(&h, &[("bad-link", "/etc/passwd")]);
    for unpack in [false, true] {
        let src = h.write("Demo_App-x86_64.AppImage", &img);
        let mut args = vec!["-y", "--name", "demo", "./Demo_App-x86_64.AppImage"];
        if unpack {
            args.push("--unpack");
        }
        h.ok(&args);
        assert!(!src.exists());
        let entry = fs::read_to_string(h.p(MENU)).unwrap();
        assert!(
            entry.contains("Name=Demo App") && entry.contains("\" %U\n"),
            "{entry}"
        );
        let icon = entry.lines().find_map(|l| l.strip_prefix("Icon=")).unwrap();
        assert!(fs::read(icon).unwrap().starts_with(b"\x89PNG"));
        if let Ok(o) = Command::new("desktop-file-validate")
            .arg(h.p(MENU))
            .output()
        {
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stdout));
        }
        let info = h.ok(&["info", "demo", "--json"]);
        assert!(
            info.contains("\"version\": \"9.1\"") && info.contains("\"schema\": 3"),
            "{info}"
        );
        if unpack {
            assert_eq!(h.exec("demo").as_deref(), Some("running"));
            let release = fs::canonicalize(h.p(".local/share/tuck/apps/demo/current")).unwrap();
            assert!(release.join("AppRun").exists());
            assert!(fs::symlink_metadata(release.join("bad-link")).is_err());
        }
    }
    h.ok(&["rm", "-y", "demo"]);
    assert_eq!(h.leftovers(), Vec::<String>::new());
    h.write("Demo.AppImage", &img);
    h.ok(&["-y", "--no-menu", "Demo.AppImage"]);
    assert!(!h.p(MENU).exists());
    assert!(h.ok(&["info", "demo", "--json"]).contains("\"schema\": 1"));
}

/// Install images with random damage, half of it in the header.
fn damage(good: &[u8], elf: usize, part: u64) {
    let h = Home::new();
    let mut seed = 0x2545_f491_4f6c_dd1d_u64 + part;
    let mut rnd = |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % n as u64) as usize
    };
    for i in 0..40 {
        let mut b = good.to_vec();
        let span = if i % 2 == 0 { 96 } else { good.len() - elf };
        for _ in 0..4 {
            b[elf + rnd(span)] = rnd(256) as u8;
        }
        h.write("demo.AppImage", &b);
        let o = h.run(&["--dry-run", "--unpack", "demo.AppImage"]);
        assert!(
            matches!(o.status.code(), Some(0 | 1)),
            "case {i}: {:?} {}",
            o.status,
            err(&o)
        );
        assert!(!err(&o).contains("panicked"), "case {i}: {}", err(&o));
    }
    assert_eq!(h.leftovers(), Vec::<String>::new());
}

#[test]
fn damaged_appimages_never_install_or_crash() {
    let h = Home::new();
    let good = appimage(&h, &[]);
    let elf = fs::metadata("/bin/ls").unwrap().len() as usize;
    for cut in [elf / 2, elf, elf + 40, elf + 200, good.len() - 4096] {
        let src = h.write("demo.AppImage", &good[..cut]);
        let o = h.run(&["-y", "demo.AppImage"]);
        assert_eq!(o.status.code(), Some(1), "cut at {cut}: {}", err(&o));
        assert!(src.exists());
    }
    std::thread::scope(|s| {
        for part in 0..4 {
            let good = &good;
            s.spawn(move || damage(good, elf, part));
        }
    });
    assert_eq!(h.leftovers(), Vec::<String>::new());
}

#[test]
fn menu_entries_for_archives() {
    let h = Home::new();
    let mine = "[Desktop Entry]\nType=Application\nName=Nice Name\nExec=/opt/demo/demo --x %f\n";
    let other = "[Desktop Entry]\nType=Application\nName=Other\nExec=helper\n";
    h.write(
        "demo.tar",
        &tar(&[
            E::Exe("d/demo", "hi"),
            E::File("d/demo.desktop", mine),
            E::File("d/a.desktop", other),
        ]),
    );
    h.ok(&["-y", "demo.tar"]);
    let e = fs::read_to_string(h.p(MENU)).unwrap();
    assert!(
        e.contains("Name=Nice Name") && e.contains("current/demo\" --x %f"),
        "{e}"
    );
    h.ok(&["rm", "-y", "demo"]);
    // Plain command-line tools stay out of the menu, unless asked.
    h.write("demo.tar", &app("cli"));
    h.ok(&["-y", "--keep", "demo.tar"]);
    assert!(!h.p(MENU).exists());
    h.ok(&["-y", "--menu", "demo.tar"]);
    assert!(
        fs::read_to_string(h.p(MENU))
            .unwrap()
            .contains("Name=Demo\n")
    );
    h.ok(&["rm", "-y", "demo"]);
    // An archive can't use the entry's name to write somewhere else.
    let victim = h.write("victim", b"safe");
    h.write(
        "demo.tar",
        &tar(&[
            E::Exe("d/demo", "hi"),
            E::File("d/x", ""),
            E::Sym("d/.tuck.desktop", "x"),
        ]),
    );
    h.ok(&["-y", "--menu", "demo.tar"]);
    assert_eq!(fs::read(victim).unwrap(), b"safe");
    assert!(
        !fs::symlink_metadata(h.p(".local/share/tuck/apps/demo/current/.tuck.desktop"))
            .unwrap()
            .is_symlink()
    );
}

#[test]
fn curl_wrapper_passes_options_and_notices_failure() {
    let h = Home::new();
    let (base, log) = serve(|_, r| {
        if !r.to_lowercase().contains("authorization: bearer s3cret") {
            reply("401 Unauthorized", "Content-Length: 2\r\n", b"no")
        } else if r.starts_with("GET /go") {
            reply(
                "302 Found",
                "Location: /file?token=s3cret\r\nContent-Length: 0\r\n",
                b"",
            )
        } else {
            full(
                "Content-Disposition: attachment; filename=demo-4.2.tgz\r\n",
                &app("curled"),
            )
        }
    });
    let url = format!("{base}/go");
    h.fails(&["curl", "-y", "-sS", &url], "curl failed");
    assert_eq!(h.leftovers(), Vec::<String>::new());
    h.ok(&[
        "curl",
        "-y",
        "-sS",
        "-H",
        "Authorization: Bearer s3cret",
        &url,
    ]);
    assert_eq!(h.exec("demo").as_deref(), Some("curled"));
    let info = h.ok(&["info", "demo"]);
    assert!(
        info.contains("4.2") && info.contains("/go") && !info.contains("s3cret"),
        "{info}"
    );
    assert_eq!(log.lock().unwrap().len(), 3);
}

#[test]
fn doctor_repairs_links_and_reports_the_rest() {
    let h = Home::new();
    h.write("demo.tar", &new_app());
    h.ok(&install_args(true, "demo.tar"));
    assert!(h.ok(&["doctor"]).contains("no problems left"));
    fs::remove_file(h.p(".local/bin/added")).unwrap();
    fs::remove_file(h.p(MENU)).unwrap();
    fs::remove_file(h.p(".local/share/tuck/apps/demo/current")).unwrap();
    let stray = h.p(".local/bin/stray");
    symlink(h.p(".local/share/tuck/apps/ghost/current/x"), &stray).unwrap();
    symlink("/nowhere", h.p(".local/bin/mine")).unwrap();
    let said = h.ok(&["doctor"]);
    assert_eq!(said.matches("Fixed").count(), 4, "{said}");
    assert_eq!(state(&h), expect(&NEW, "new"));
    assert!(fs::symlink_metadata(stray).is_err());
    assert!(
        fs::symlink_metadata(h.p(".local/bin/mine")).is_ok(),
        "not tuck's to touch"
    );
    // Things it must not guess about.
    fs::remove_file(h.p(".local/bin/demo")).unwrap();
    h.write(".local/bin/demo", b"mine");
    fs::create_dir(h.p(".local/share/tuck/apps/unknown")).unwrap();
    let o = h.run(&["doctor"]);
    let said = String::from_utf8_lossy(&o.stdout).into_owned();
    assert_eq!(o.status.code(), Some(1));
    assert!(
        said.contains("not managed by tuck") && said.contains("belongs to no installed app"),
        "{said}"
    );
    assert_eq!(fs::read(h.p(".local/bin/demo")).unwrap(), b"mine");
}

#[cfg(feature = "failpoints")]
#[test]
fn a_blocked_browser_sandbox_is_explained() {
    let h = Home::new();
    h.write(
        "demo.tar",
        &tar(&[E::Exe("d/demo", "hi"), E::Exe("d/chrome-sandbox", "x")]),
    );
    let run = |args: &[&str]| {
        h.cmd(args)
            .env("TUCK_TEST_SANDBOX_BLOCKED", "1")
            .output()
            .unwrap()
    };
    assert!(err(&run(&["-y", "demo.tar"])).contains("blocks the browser sandbox"));
    assert!(h.p(MENU).exists(), "an Electron app is graphical");
    let o = run(&["doctor"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(h.ok(&["doctor"]).contains("no problems left"));
}

// ---------- hostile and broken input ----------

#[test]
fn hostile_archives_change_nothing() {
    let h = Home::new();
    let outside = h.p("outside");
    fs::create_dir(&outside).unwrap();
    let abs = outside.display().to_string();
    let abs_file = format!("{abs}/x");
    let cases: Vec<(&str, Vec<u8>)> = vec![
        (
            "unsafe path",
            tar(&[E::Exe("../../../../../outside/x", "p")]),
        ),
        ("unsafe path", tar(&[E::Exe(&abs_file, "p")])),
        (
            "points outside",
            tar(&[E::Exe("demo", "p"), E::Sym("d", &abs)]),
        ),
        ("conflicting", tar(&[E::Sym("d", &abs), E::Exe("d/x", "p")])),
        (
            "points outside",
            tar(&[E::Exe("demo", "p"), E::Sym("a", "../../../..")]),
        ),
        (
            "unsafe path",
            tar(&[E::Exe("demo", "p"), E::Hard("h", "../../../../../outside")]),
        ),
        // A hard link to a symlink, then an entry written "through" it.
        (
            "",
            tar(&[
                E::Exe("demo", "p"),
                E::Sym("s", &abs),
                E::Hard("t", "s"),
                E::Hard("t/x", "demo"),
            ]),
        ),
        ("special file", tar(&[E::Exe("demo", "p"), E::Fifo("pipe")])),
    ];
    for (i, (want, data)) in cases.iter().enumerate() {
        let src = h.write("demo.tar", data);
        let o = h.run(&["-y", "demo.tar"]);
        assert_eq!(o.status.code(), Some(1), "case {i}");
        assert!(err(&o).contains(want), "case {i}: {}", err(&o));
        assert!(src.exists(), "case {i}");
        assert_eq!(
            fs::read_dir(&outside).unwrap().count(),
            0,
            "case {i} escaped"
        );
        assert_eq!(h.leftovers(), Vec::<String>::new(), "case {i}");
    }
}

#[test]
fn setuid_is_dropped_and_bombs_are_stopped() {
    let h = Home::new();
    let mut b = tar::Builder::new(Vec::new());
    let mut hd = tar::Header::new_gnu();
    let body = b"#!/bin/sh\n";
    hd.set_size(body.len() as u64);
    hd.set_mode(0o6755);
    b.append_data(&mut hd, "demo", &body[..]).unwrap();
    h.write("demo.tar", &b.into_inner().unwrap());
    h.ok(&["-y", "demo.tar"]);
    assert_eq!(
        fs::metadata(h.p(".local/bin/demo"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o755
    );

    let mut e = zstd::Encoder::new(Vec::new(), 1).unwrap();
    let mut hd = tar::Header::new_gnu();
    hd.set_path("zeros").unwrap();
    hd.set_size(3 << 30);
    hd.set_cksum();
    e.write_all(hd.as_bytes()).unwrap();
    std::io::copy(&mut std::io::repeat(0).take(3 << 30), &mut e).unwrap();
    h.write("bomb.tar.zst", &e.finish().unwrap());
    h.fails(&["-y", "bomb.tar.zst"], "more data than allowed");
    assert_eq!(
        fs::read_dir(h.p(".local/share/tuck/staging"))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn damaged_archives_never_install() {
    let h = Home::new();
    let good = app("one");
    for cut in [30, good.len() / 2, good.len() - 9, good.len() - 1] {
        let src = h.write("demo.tgz", &good[..cut]);
        assert_eq!(
            h.run(&["-y", "demo.tgz"]).status.code(),
            Some(1),
            "cut at {cut}"
        );
        assert!(src.exists());
    }
    // Damage confined to the trailing checksum, which tar itself never reads.
    let mut bad = good.clone();
    let n = bad.len();
    bad[n - 6] ^= 0xff;
    h.write("demo.tgz", &bad);
    h.fails(&["-y", "demo.tgz"], "damaged");
    for (data, want) in [
        (&b""[..], "empty"),
        (
            b"!<arch>\ndebian-binary   1 0 0 100644 4 `\n2.0\n",
            "damaged",
        ),
        (b"\x7fELF\x02\x01\x01\0AI\x02\0\0\0\0\0", "not an ELF"),
        (b"#!/bin/sh\nrm -rf /\n", "script"),
    ] {
        h.write("thing", data);
        h.fails(&["-y", "thing"], want);
    }
    h.write(
        "src.tar",
        &tar(&[
            E::File("p/Cargo.toml", "[package]"),
            E::File("p/main.rs", ""),
        ]),
    );
    h.fails(&["-y", "src.tar"], "source code");
    assert_eq!(h.leftovers(), Vec::<String>::new());
}

#[test]
fn damaged_state_is_reported_not_acted_on() {
    let h = Home::new();
    h.write("demo.tgz", &app("one"));
    h.ok(&["-y", "demo.tgz"]);
    let reg = h.p(".local/state/tuck/registry");
    let text = fs::read_to_string(reg.join("demo.json")).unwrap();
    fs::write(
        reg.join("evil.json"),
        text.replace("\"id\": \"demo\"", "\"id\": \"../../x\""),
    )
    .unwrap();
    fs::write(reg.join("junk.json"), "{").unwrap();
    let said = h.ok(&["list"]);
    assert!(said.contains("demo") && said.contains("damaged"), "{said}");
    h.fails(&["rm", "-y", "evil"], "not a usable name");
    h.fails(&["rm", "-y", "../demo"], "not a usable name");
    fs::write(h.p(".local/state/tuck/journal.json"), "{").unwrap();
    h.fails(&["rm", "-y", "demo"], "damaged");
    assert_eq!(h.exec("demo").as_deref(), Some("one"));
}

// ---------- downloads ----------

type Handler = Arc<dyn Fn(usize, &str) -> Vec<u8> + Send + Sync>;

/// A tiny HTTP server: the handler gets (request number, request text).
fn serve(
    h: impl Fn(usize, &str) -> Vec<u8> + Send + Sync + 'static,
) -> (String, Arc<Mutex<Vec<String>>>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let log = Arc::new(Mutex::new(Vec::new()));
    let (seen, h): (_, Handler) = (Arc::clone(&log), Arc::new(h));
    std::thread::spawn(move || {
        for (n, s) in l.incoming().enumerate() {
            let mut s = s.unwrap();
            let mut req = Vec::new();
            let mut b = [0; 1];
            while !req.ends_with(b"\r\n\r\n") && s.read(&mut b).unwrap_or(0) == 1 {
                req.push(b[0]);
            }
            let req = String::from_utf8_lossy(&req).into_owned();
            seen.lock().unwrap().push(req.clone());
            let _ = s.write_all(&h(n, &req));
        }
    });
    (base, log)
}

fn reply(status: &str, headers: &str, body: &[u8]) -> Vec<u8> {
    let mut v = format!("HTTP/1.1 {status}\r\nConnection: close\r\n{headers}\r\n").into_bytes();
    v.extend_from_slice(body);
    v
}
fn full(headers: &str, body: &[u8]) -> Vec<u8> {
    reply(
        "200 OK",
        &format!("Content-Length: {}\r\n{headers}", body.len()),
        body,
    )
}

#[test]
fn url_install_follows_redirects_and_server_names() {
    let h = Home::new();
    let (base, _) = serve(|_, r| {
        if r.starts_with("GET /get ") {
            reply(
                "302 Found",
                "Location: /blob/abc123\r\nContent-Length: 0\r\n",
                b"",
            )
        } else {
            full(
                "Content-Disposition: attachment; filename=\"demo-2.0-linux.tar.gz\"\r\n",
                &app("web"),
            )
        }
    });
    h.ok(&["-y", &format!("{base}/get")]);
    assert_eq!(h.exec("demo").as_deref(), Some("web"));
    let info = h.ok(&["info", "demo"]);
    assert!(info.contains("2.0"), "{info}");
    assert!(
        !h.leftovers()
            .iter()
            .any(|p| p.contains("staging/") || p.contains("download"))
    );
}

#[test]
fn error_pages_and_error_codes_are_not_apps() {
    let h = Home::new();
    let (base, _) = serve(|_, r| {
        if r.contains("/login") {
            full(
                "Content-Type: application/gzip\r\n",
                b"<!DOCTYPE html><title>Please log in</title>",
            )
        } else {
            reply("404 Not Found", "Content-Length: 2\r\n", b"no")
        }
    });
    h.fails(
        &["-y", &format!("{base}/login/app.tar.gz")],
        "web page (\"Please log in\")",
    );
    h.fails(&["-y", &format!("{base}/app.tar.gz")], "404");
    assert_eq!(h.leftovers(), Vec::<String>::new());
}

#[test]
fn a_cut_download_resumes_when_the_server_can_prove_it_is_the_same_file() {
    let body = app("resumed");
    let b = body.clone();
    let (base, log) = serve(move |n, r| {
        let head = "ETag: \"v1\"\r\n";
        let half = b.len() / 2;
        if n == 0 {
            reply(
                "200 OK",
                &format!("Content-Length: {}\r\n{head}", b.len()),
                &b[..half],
            )
        } else {
            assert!(
                r.to_lowercase().contains(&format!("range: bytes={half}-")),
                "{r}"
            );
            assert!(r.to_lowercase().contains("if-range: \"v1\""), "{r}");
            let rest = &b[half..];
            let cr = format!(
                "Content-Range: bytes {half}-{}/{}\r\nContent-Length: {}\r\n{head}",
                b.len() - 1,
                b.len(),
                rest.len()
            );
            reply("206 Partial Content", &cr, rest)
        }
    });
    let h = Home::new();
    h.ok(&["-y", &format!("{base}/demo.tgz")]);
    assert_eq!(h.exec("demo").as_deref(), Some("resumed"));
    assert_eq!(log.lock().unwrap().len(), 2);
}

#[test]
fn a_cut_download_restarts_when_the_file_changed() {
    let (new, old) = (app("new"), app("an older and longer build"));
    let (base, _) = serve(move |n, _| {
        if n == 0 {
            reply(
                "200 OK",
                &format!("Content-Length: {}\r\nETag: \"a\"\r\n", old.len()),
                &old[..old.len() / 2],
            )
        } else {
            full("ETag: \"b\"\r\n", &new) // If-Range did not match
        }
    });
    let h = Home::new();
    h.ok(&["-y", &format!("{base}/demo.tgz")]);
    assert_eq!(h.exec("demo").as_deref(), Some("new"));
}

#[test]
fn stdin_install() {
    let h = Home::new();
    let mut c = h
        .cmd(&["-y", "--name", "demo", "-"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    c.stdin.take().unwrap().write_all(&app("piped")).unwrap();
    assert!(c.wait().unwrap().success());
    assert_eq!(h.exec("demo").as_deref(), Some("piped"));
    let o = h.run(&["-y", "-"]);
    assert!(err(&o).contains("nothing arrived"), "{}", err(&o));
}

#[test]
fn ctrl_c_while_downloading_cleans_up() {
    let (base, _) = serve(|_, _| {
        std::thread::sleep(std::time::Duration::from_secs(30));
        vec![]
    });
    let h = Home::new();
    let c = h
        .cmd(&["-y", &format!("{base}/demo.tgz")])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(
        fs::read_dir(h.p(".local/share/tuck/staging"))
            .unwrap()
            .count()
            == 1
    );
    Command::new("kill")
        .args(["-INT", &c.id().to_string()])
        .status()
        .unwrap();
    let start = std::time::Instant::now();
    let o = c.wait_with_output().unwrap();
    assert!(start.elapsed().as_secs() < 5);
    assert_eq!(o.status.code(), Some(130), "{}", err(&o));
    assert_eq!(h.leftovers(), Vec::<String>::new());
}

#[test]
fn parallel_installs_do_not_corrupt_state() {
    let h = Home::new();
    let kids: Vec<_> = (0..8)
        .map(|i| {
            let n = format!("app{i}x.tar");
            h.write(&n, &tar(&[E::Exe(&format!("app{i}x"), &i.to_string())]));
            h.cmd(&["-y", &n])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect();
    for mut k in kids {
        assert!(k.wait().unwrap().success());
    }
    for i in 0..8 {
        assert_eq!(h.exec(&format!("app{i}x")), Some(i.to_string()));
    }
    assert!(!h.p(".local/state/tuck/journal.json").exists());
}

// ---------- crash safety ----------

/// Old: commands `demo`, `moved`, `gone`. New: `demo`, `moved` (new path),
/// `added`, and a menu entry.
fn old_app() -> Vec<u8> {
    tar(&[
        E::Exe("d/bin/demo", "old"),
        E::Exe("d/bin/moved", "old"),
        E::Exe("d/bin/gone", "old"),
    ])
}
const NEW_BINS: [&str; 6] = ["--bin", "demo", "--bin", "sub/moved", "--bin", "added"];
fn new_app() -> Vec<u8> {
    tar(&[
        E::Exe("d/demo", "new"),
        E::Exe("d/sub/moved", "new"),
        E::Exe("d/added", "new"),
        E::File(
            "d/demo.desktop",
            "[Desktop Entry]\nType=Application\nName=new\nExec=demo\n",
        ),
    ])
}
const OLD: [&str; 3] = ["demo", "moved", "gone"];
const NEW: [&str; 4] = ["demo", "moved", "added", "menu"];
const MENU: &str = ".local/share/applications/tuck-demo.desktop";

type State = BTreeMap<String, Option<String>>;
fn state(h: &Home) -> State {
    let mut s: State = ["demo", "moved", "gone", "added"]
        .iter()
        .map(|c| (c.to_string(), h.exec(c)))
        .collect();
    let entry = fs::read_to_string(h.p(MENU)).ok();
    let name = entry.and_then(|e| Some(e.split("Name=").nth(1)?.lines().next()?.to_string()));
    s.insert("menu".into(), name);
    s
}
fn expect(on: &[&str], says: &str) -> State {
    ["demo", "moved", "gone", "added", "menu"]
        .iter()
        .map(|c| (c.to_string(), on.contains(c).then(|| says.to_string())))
        .collect()
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Op {
    Fresh,
    /// Old to new: gains a menu entry.
    Upgrade,
    /// New to old: loses it.
    Back,
    Remove,
}
impl Op {
    fn before(self) -> State {
        match self {
            Op::Fresh => expect(&[], ""),
            Op::Upgrade => expect(&OLD, "old"),
            Op::Back | Op::Remove => expect(&NEW, "new"),
        }
    }
    fn after(self) -> State {
        match self {
            Op::Fresh | Op::Upgrade => expect(&NEW, "new"),
            Op::Back => expect(&OLD, "old"),
            Op::Remove => expect(&[], ""),
        }
    }
}

fn install_args(new: bool, file: &str) -> Vec<&str> {
    let mut a = vec!["install", "-y", "--name", "demo"];
    if new {
        a.extend(NEW_BINS);
    }
    a.push(file);
    a
}

fn prepare(op: Op) -> Home {
    let h = Home::new();
    if op != Op::Fresh {
        let new = op != Op::Upgrade;
        h.write("first.tar", &if new { new_app() } else { old_app() });
        h.ok(&install_args(new, "first.tar"));
    }
    h.write(
        "next.tar",
        &if op == Op::Back { old_app() } else { new_app() },
    );
    assert_eq!(state(&h), op.before());
    h
}

fn start(h: &Home, op: Op, var: &str, n: u32) -> Output {
    let args = match op {
        Op::Remove => vec!["rm", "-y", "demo"],
        _ => install_args(op != Op::Back, "next.tar"),
    };
    h.cmd(&args).env(var, n.to_string()).output().unwrap()
}

/// The heart of the promise: exactly the old state or exactly the new one, and
/// the installer is gone only if the app is there.
fn check(h: &Home, op: Op, at: &str) -> bool {
    let now = state(h);
    assert!(
        now == op.before() || now == op.after(),
        "{op:?} {at}: mixed state {now:?}"
    );
    let changed = now == op.after();
    if op != Op::Remove {
        assert_eq!(h.p("next.tar").exists(), !changed, "{op:?} {at}: installer");
    }
    let empty = now.values().all(Option::is_none);
    let left = h.leftovers();
    let count = |s: &str| left.iter().filter(|p| p.contains(s)).count();
    assert_eq!(count("journal"), 0, "{op:?} {at}: {left:?}");
    assert_eq!(count(".tmp"), 0, "{op:?} {at}: {left:?}");
    assert_eq!(count("staging/"), 0, "{op:?} {at}: {left:?}");
    if empty {
        assert!(left.is_empty(), "{op:?} {at}: {left:?}");
    } else {
        let releases = fs::read_dir(h.p(".local/share/tuck/apps/demo"))
            .unwrap()
            .count();
        assert_eq!(releases, 2, "{op:?} {at}: one release plus `current`");
    }
    changed
}

/// A command that recovers fully but changes nothing itself.
const SWEEP: [&str; 3] = ["rm", "-y", "no-such-app"];

fn kill_everywhere(op: Op) {
    let (mut undone, mut finished) = (0, 0);
    for n in 1.. {
        assert!(n < 100);
        let h = prepare(op);
        let o = start(&h, op, "TUCK_KILL_AT", n);
        if o.status.success() {
            assert!(check(&h, op, "uninterrupted"));
            assert!(n > 4, "failpoints did not fire");
            break;
        }
        assert_eq!(o.status.code(), None, "expected a kill: {}", err(&o));
        // Also kill every recovery attempt, one step later each time.
        for m in 1.. {
            assert!(m < 100);
            let r = h
                .cmd(&SWEEP)
                .env("TUCK_KILL_AT", m.to_string())
                .output()
                .unwrap();
            if r.status.code().is_some() {
                break;
            }
        }
        if check(&h, op, &format!("killed at {n}")) {
            finished += 1
        } else {
            undone += 1
        }
        // And the tool still works afterwards.
        if op != Op::Remove && h.p("next.tar").exists() {
            assert!(start(&h, op, "UNUSED", 0).status.success());
            assert!(check(&h, op, "retry"));
        }
    }
    assert!(
        undone > 0 && finished > 0,
        "{op:?}: both sides of the commit were tested"
    );
    println!("{op:?}: {undone} kills rolled back, {finished} rolled forward");
}

fn fail_everywhere(op: Op) {
    for n in 1.. {
        assert!(n < 100);
        let h = prepare(op);
        let o = start(&h, op, "TUCK_FAIL_AT", n);
        let clean = o.status.success() && !err(&o).contains("injected");
        h.run(&SWEEP);
        if h.p("next.tar").exists() && err(&o).contains("kept") {
            fs::remove_file(h.p("next.tar")).unwrap(); // told the user, by design
        }
        let changed = check(&h, op, &format!("failed at {n}"));
        if op != Op::Remove {
            assert_eq!(
                changed,
                o.status.success(),
                "{op:?} {n}: exit status must tell the truth: {}",
                err(&o)
            );
        }
        if clean {
            assert!(n > 4, "failpoints did not fire");
            break;
        }
    }
}

macro_rules! crash_tests {
    ($($name:ident: $f:ident($op:expr);)*) => {$(
        #[test]
        #[cfg_attr(not(feature = "failpoints"), ignore = "needs --features failpoints")]
        fn $name() { $f($op); }
    )*};
}
crash_tests! {
    kill_fresh_install: kill_everywhere(Op::Fresh);
    kill_upgrade: kill_everywhere(Op::Upgrade);
    kill_upgrade_dropping_menu: kill_everywhere(Op::Back);
    fail_upgrade_dropping_menu: fail_everywhere(Op::Back);
    kill_remove: kill_everywhere(Op::Remove);
    fail_fresh_install: fail_everywhere(Op::Fresh);
    fail_upgrade: fail_everywhere(Op::Upgrade);
    fail_remove: fail_everywhere(Op::Remove);
}
