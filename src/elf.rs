//! A bounds-checked reader for the few ELF facts tuck needs. It never runs the
//! file (unlike `ldd`) and never loads it whole.
use anyhow::{Context, Result, bail};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

#[cfg(target_arch = "x86_64")]
const HOST: (u16, &str) = (62, "x86_64-linux-gnu");
#[cfg(target_arch = "aarch64")]
const HOST: (u16, &str) = (183, "aarch64-linux-gnu");
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
compile_error!("tuck supports x86_64 and aarch64");

const MAX_TABLE: u64 = 1 << 20;

#[derive(Debug, Default)]
pub struct Elf {
    pub machine: u16,
    pub wide: bool,
    /// Something you can run, as opposed to a shared library or object file.
    pub executable: bool,
    /// The file ends before the data its headers describe.
    pub truncated: bool,
    /// Where the ELF part stops. An AppImage keeps its filesystem after it.
    pub end: u64,
    pub interp: Option<String>,
    needed: Vec<String>,
    rpath: Vec<String>,
    runpath: Vec<String>,
    /// Library -> symbol versions this file requires from it.
    requires: BTreeMap<String, Vec<String>>,
    provides: BTreeSet<String>,
}

struct Rd<'a>(&'a File, u64);
impl Rd<'_> {
    fn bytes(&self, off: u64, len: u64) -> Result<Vec<u8>> {
        if len > MAX_TABLE || off.checked_add(len).is_none_or(|end| end > self.1) {
            bail!("damaged ELF file");
        }
        let mut b = vec![0; len as usize];
        self.0.read_exact_at(&mut b, off)?;
        Ok(b)
    }
    fn cstr(&self, off: u64) -> Result<String> {
        let len = self.1.saturating_sub(off).min(4096);
        let b = self.bytes(off, len)?;
        let end = b
            .iter()
            .position(|&c| c == 0)
            .context("damaged ELF string")?;
        Ok(String::from_utf8_lossy(&b[..end]).into_owned())
    }
}

fn le(b: &[u8], off: usize, n: usize) -> u64 {
    b.get(off..off + n).map_or(0, |s| {
        s.iter().rev().fold(0, |a, &x| (a << 8) | u64::from(x))
    })
}

pub fn parse(f: &File) -> Result<Elf> {
    let r = Rd(f, f.metadata()?.len());
    let h = r.bytes(0, 64.min(r.1))?;
    if h.len() < 52 || &h[..4] != b"\x7fELF" {
        bail!("not an ELF file");
    }
    let mut e = Elf {
        machine: le(&h, 18, 2) as u16,
        wide: h[4] == 2,
        ..Default::default()
    };
    let etype = le(&h, 16, 2);
    // Other CPUs are rejected on `machine` alone; their layout doesn't matter.
    if !e.wide || h[5] != 1 || h.len() < 64 {
        e.executable = matches!(etype, 2 | 3);
        return Ok(e);
    }
    let (phoff, shoff) = (le(&h, 32, 8), le(&h, 40, 8));
    let (phentsize, phnum) = (le(&h, 54, 2), le(&h, 56, 2));
    let (shentsize, shnum) = (le(&h, 58, 2), le(&h, 60, 2));
    if phnum > 0 && phentsize < 56 {
        bail!("damaged ELF header");
    }
    e.end = shoff.saturating_add(shentsize * shnum);
    e.truncated = e.end > r.1;
    let ph = match r.bytes(phoff, phentsize * phnum) {
        Ok(p) => p,
        Err(_) => {
            e.truncated = true;
            return Ok(e);
        }
    };
    let mut loads = Vec::new();
    let mut dynamic = None;
    for p in ph.chunks_exact(phentsize.max(1) as usize) {
        let (off, vaddr, size) = (le(p, 8, 8), le(p, 16, 8), le(p, 32, 8));
        if off.saturating_add(size) > r.1 {
            e.truncated = true;
        }
        match le(p, 0, 4) {
            1 => loads.push((vaddr, off, size)),
            2 => dynamic = Some((off, size)),
            3 => e.interp = r.cstr(off).ok(),
            _ => {}
        }
    }
    e.executable = etype == 2 || (etype == 3 && e.interp.is_some());
    if e.truncated {
        return Ok(e);
    }
    let Some((off, size)) = dynamic else {
        return Ok(e);
    };
    let at = |v: u64| {
        loads
            .iter()
            .find(|(a, _, s)| v >= *a && v - a < *s)
            .map(|(a, o, _)| v - a + o)
            .context("damaged ELF address")
    };
    let d = r.bytes(off, size)?;
    let mut tags: HashMap<u64, Vec<u64>> = HashMap::new();
    for t in d.as_chunks::<16>().0 {
        match le(t, 0, 8) {
            0 => break,
            tag => tags.entry(tag).or_default().push(le(t, 8, 8)),
        }
    }
    let one = |tag| tags.get(&tag).and_then(|v| v.first()).copied();
    // DF_1_PIE marks a static-pie program, which has no interpreter.
    e.executable |= etype == 3 && one(0x6fff_fffb).is_some_and(|f| f & 0x0800_0000 != 0);
    let Some(strtab) = one(5) else { return Ok(e) };
    let strtab = at(strtab)?;
    let string = |o: u64| r.cstr(strtab.saturating_add(o));
    let strings = |tag| -> Result<Vec<String>> {
        tags.get(&tag)
            .into_iter()
            .flatten()
            .map(|&o| string(o))
            .collect()
    };
    e.needed = strings(1)?;
    let split = |v: Vec<String>| -> Vec<String> {
        v.iter()
            .flat_map(|s| s.split(':'))
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect()
    };
    e.rpath = split(strings(15)?);
    e.runpath = split(strings(29)?);

    if let (Some(v), Some(n)) = (one(0x6fff_fffe), one(0x6fff_ffff)) {
        let mut pos = at(v)?;
        for _ in 0..n.min(4096) {
            let b = r.bytes(pos, 16)?;
            let lib = string(le(&b, 4, 4))?;
            let mut aux = pos.saturating_add(le(&b, 8, 4));
            for _ in 0..le(&b, 2, 2) {
                let a = r.bytes(aux, 16)?;
                if le(&a, 4, 2) & 2 == 0 {
                    e.requires
                        .entry(lib.clone())
                        .or_default()
                        .push(string(le(&a, 8, 4))?);
                }
                match le(&a, 12, 4) {
                    0 => break,
                    next => aux = aux.saturating_add(next),
                }
            }
            match le(&b, 12, 4) {
                0 => break,
                next => pos = pos.saturating_add(next),
            }
        }
    }
    if let (Some(v), Some(n)) = (one(0x6fff_fffc), one(0x6fff_fffd)) {
        let mut pos = at(v)?;
        for _ in 0..n.min(4096) {
            let b = r.bytes(pos, 20)?;
            let a = r.bytes(pos.saturating_add(le(&b, 12, 4)), 8)?;
            e.provides.insert(string(le(&a, 0, 4))?);
            match le(&b, 16, 4) {
                0 => break,
                next => pos = pos.saturating_add(next),
            }
        }
    }
    Ok(e)
}

pub fn machine_name(m: u16) -> String {
    match m {
        3 => "32-bit x86".into(),
        40 => "32-bit ARM".into(),
        62 => "x86_64".into(),
        183 => "arm64".into(),
        243 => "RISC-V".into(),
        n => format!("an unknown CPU (ELF machine {n})"),
    }
}

impl Elf {
    pub fn host_cpu(&self) -> bool {
        self.wide && self.machine == HOST.0
    }
    pub fn cpu_problem(&self) -> Option<String> {
        (!self.host_cpu()).then(|| {
            format!(
                "built for {}, but this computer is {}",
                machine_name(self.machine),
                machine_name(HOST.0)
            )
        })
    }
}

/// Names and paths from the dynamic linker's cache.
fn ld_cache() -> HashMap<String, Vec<PathBuf>> {
    std::fs::read("/etc/ld.so.cache")
        .map(|b| parse_ld_cache(&b))
        .unwrap_or_default()
}

fn parse_ld_cache(b: &[u8]) -> HashMap<String, Vec<PathBuf>> {
    const MAGIC: &[u8] = b"glibc-ld.so.cache1.1";
    let mut out: HashMap<String, Vec<PathBuf>> = HashMap::new();
    let Some(start) = b.windows(MAGIC.len()).position(|w| w == MAGIC) else {
        return out;
    };
    let b = &b[start..];
    let text = |off: u64| -> Option<String> {
        let s = b.get(off as usize..)?;
        let end = s.iter().position(|&c| c == 0)?;
        Some(String::from_utf8_lossy(&s[..end]).into_owned())
    };
    for e in b
        .get(48..)
        .unwrap_or_default()
        .as_chunks::<24>()
        .0
        .iter()
        .take(le(b, 20, 4) as usize)
    {
        if let (Some(k), Some(v)) = (text(le(e, 4, 4)), text(le(e, 8, 4))) {
            out.entry(k).or_default().push(v.into());
        }
    }
    out
}

#[derive(Debug, Default, PartialEq)]
pub struct LibReport {
    /// The program itself cannot start.
    pub fatal: Vec<String>,
    /// A bundled library has a problem; a launcher may still work around it.
    pub warnings: Vec<String>,
}

/// Would the dynamic linker find everything `exe` needs?
pub fn check_libs(exe: &Path, root: &Path) -> Result<LibReport> {
    let mut rep = LibReport::default();
    // $ORIGIN is the folder of the real file, not of a symlink to it.
    let exe = std::fs::canonicalize(exe)?;
    let root = std::fs::canonicalize(root)?;
    let main = parse(&File::open(&exe)?)?;
    let Some(interp) = main.interp.clone() else {
        return Ok(rep);
    };
    if !Path::new(&interp).exists() {
        let hint = if interp.contains("musl") {
            " (built for musl; look for a glibc or static build)"
        } else {
            ""
        };
        rep.fatal.push(format!(
            "the program loader {interp} does not exist here{hint}"
        ));
        return Ok(rep);
    }
    if interp.contains("musl") {
        return Ok(rep); // musl has its own search rules; the loader is present.
    }
    let cache = ld_cache();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let main_rpath = if main.runpath.is_empty() {
        main.rpath.clone()
    } else {
        vec![]
    };
    let origin = |p: &Path| p.parent().unwrap_or(Path::new("/")).to_path_buf();
    let main_origin = origin(&exe);
    let mut queue = VecDeque::from([(exe.clone(), main)]);
    while let Some((file, e)) = queue.pop_front() {
        let own = if e.runpath.is_empty() {
            &e.rpath
        } else {
            &e.runpath
        };
        let mut search: Vec<PathBuf> = own.iter().map(|p| expand(p, &origin(&file))).collect();
        if e.runpath.is_empty() {
            search.extend(main_rpath.iter().map(|p| expand(p, &main_origin)));
        }
        let is_main = file == exe;
        for lib in &e.needed {
            let first = seen.insert(lib.clone());
            let Some((path, found)) = find_lib(lib, &search, &cache) else {
                if first {
                    let list = if is_main {
                        &mut rep.fatal
                    } else {
                        &mut rep.warnings
                    };
                    list.push(format!("{lib} is not installed"));
                }
                continue;
            };
            let absent: Vec<_> = e
                .requires
                .get(lib)
                .into_iter()
                .flatten()
                .filter(|v| !found.provides.is_empty() && !found.provides.contains(*v))
                .cloned()
                .collect();
            if !absent.is_empty() {
                let list = if is_main {
                    &mut rep.fatal
                } else {
                    &mut rep.warnings
                };
                list.push(format!("{lib} is too old: needs {}", absent.join(", ")));
            }
            if first && path.starts_with(&root) {
                queue.push_back((path, found));
            }
        }
    }
    Ok(rep)
}

/// Libraries that parts of the app need but nobody provides. Apps such as
/// Firefox load their own libraries while running, which `check_libs` can't see.
/// Nor can it see the program behind a launcher script, as in VS Code.
/// These may be optional plugins, so this is only grounds for a warning.
pub fn missing_for_bundled(root: &Path, files: &[PathBuf]) -> BTreeSet<String> {
    let bundled: BTreeSet<_> = files
        .iter()
        .filter_map(|f| f.file_name()?.to_str())
        .collect();
    let cache = ld_cache();
    let mut checked = BTreeSet::new();
    let mut missing = BTreeSet::new();
    for f in files {
        let Some(e) = File::open(root.join(f)).ok().and_then(|f| parse(&f).ok()) else {
            continue;
        };
        for n in e.needed.iter().filter(|_| e.host_cpu()) {
            // Builds for musl systems are often shipped alongside; not used here.
            if !bundled.contains(n.as_str())
                && !n.contains("musl")
                && checked.insert(n.clone())
                && find_lib(n, &[], &cache).is_none()
            {
                missing.insert(n.clone());
            }
        }
    }
    missing
}

pub fn has_lib(name: &str) -> bool {
    find_lib(name, &[], &ld_cache()).is_some()
}

/// The libraries a program links directly; empty if it isn't a program.
pub fn needed(path: &Path) -> Vec<String> {
    File::open(path)
        .ok()
        .and_then(|f| parse(&f).ok())
        .map_or(vec![], |e| e.needed)
}

fn expand(p: &str, origin: &Path) -> PathBuf {
    let o = origin.to_string_lossy();
    let lib = format!("lib/{}", HOST.1);
    PathBuf::from(
        p.replace("${ORIGIN}", &o)
            .replace("$ORIGIN", &o)
            .replace("${LIB}", &lib)
            .replace("$LIB", &lib),
    )
}

fn find_lib(
    name: &str,
    search: &[PathBuf],
    cache: &HashMap<String, Vec<PathBuf>>,
) -> Option<(PathBuf, Elf)> {
    let open = |p: PathBuf| {
        let e = parse(&File::open(&p).ok()?).ok()?;
        e.host_cpu()
            .then(|| (std::fs::canonicalize(&p).unwrap_or(p), e))
    };
    if name.contains('/') {
        return open(name.into());
    }
    let defaults = [
        format!("/lib/{}", HOST.1),
        format!("/usr/lib/{}", HOST.1),
        "/lib64".into(),
        "/usr/lib64".into(),
        "/lib".into(),
        "/usr/lib".into(),
    ];
    let mut candidates = search
        .iter()
        .map(|d| d.join(name))
        .chain(cache.get(name).into_iter().flatten().cloned())
        .chain(defaults.iter().map(|d| Path::new(d).join(name)));
    candidates.find_map(open)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn reads_a_real_system_binary() {
        let e = parse(&File::open("/bin/ls").unwrap()).unwrap();
        assert!(e.host_cpu() && e.executable && !e.truncated);
        assert!(e.needed.iter().any(|l| l == "libc.so.6"), "{e:?}");
        assert!(
            e.requires["libc.so.6"]
                .iter()
                .any(|v| v.starts_with("GLIBC_"))
        );
        assert_eq!(
            check_libs(Path::new("/bin/ls"), Path::new("/bin")).unwrap(),
            LibReport::default()
        );
    }

    #[test]
    fn damaged_files_never_panic() {
        let good = std::fs::read("/bin/true").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x");
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut rnd = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        for i in 0..3000 {
            let mut b = good.clone();
            for _ in 0..8 {
                // Half the damage lands in the headers, where it matters most.
                let at = if i % 2 == 0 { rnd(1024) } else { rnd(b.len()) };
                b[at] = rnd(256) as u8;
            }
            if i % 3 == 0 {
                b.truncate(rnd(b.len()));
            }
            File::create(&p).unwrap().write_all(&b).unwrap();
            let _ = parse(&File::open(&p).unwrap());
            let _ = parse_ld_cache(&b);
        }
    }
}
