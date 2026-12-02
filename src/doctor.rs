use crate::common::NonEmptySet;
use crate::conf::BuildConf;
use crate::toolchain::Toolchain;
use anyhow::{Context, Result, bail};
use std::ffi::CString;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Ok,
    Fail,
    Skip,
}

pub struct Entry {
    pub status: Status,
    pub name: String,
    pub detail: String,
}

#[derive(Default)]
pub struct Report {
    entries: Vec<Entry>,
}

impl Report {
    pub fn check<T>(
        &mut self,
        name: &str,
        result: Result<T>,
        detail: impl Fn(&T) -> String,
    ) -> Option<T> {
        let (status, detail, value) = match result {
            Ok(v) => (Status::Ok, detail(&v), Some(v)),
            Err(e) => (Status::Fail, format!("{e:#}"), None),
        };
        self.entries.push(Entry {
            status,
            name: name.into(),
            detail,
        });
        value
    }

    pub fn failed(&self) -> bool {
        self.entries.iter().any(|e| e.status == Status::Fail)
    }

    pub fn print(&self, only_failures: bool) {
        for e in &self.entries {
            if only_failures && e.status != Status::Fail {
                continue;
            }
            let tag = match e.status {
                Status::Ok => "ok",
                Status::Fail => "FAIL",
                Status::Skip => "skip",
            };
            println!("{tag:<5} {:<28} {}", e.name, e.detail);
        }
    }

    pub fn push(&mut self, e: Entry) {
        self.entries.push(e);
    }

    pub fn skip(&mut self, name: &str, reason: &str) {
        self.entries.push(Entry {
            status: Status::Skip,
            name: name.into(),
            detail: reason.into(),
        });
    }
}

pub fn run(tc: &Toolchain, builds: &NonEmptySet<BuildConf>, quick: bool) -> Result<()> {
    tc.check(builds)?;
    let report = checks(tc, builds, quick);
    report.print(false);
    if report.failed() {
        bail!("missing prerequisites");
    }
    Ok(())
}

pub fn require(tc: &Toolchain, builds: &NonEmptySet<BuildConf>) -> Result<()> {
    let report = checks(tc, builds, true);
    if report.failed() {
        report.print(true);
        bail!("missing prerequisites (run `doctor` for details)");
    }
    Ok(())
}

pub fn checks(tc: &Toolchain, builds: &NonEmptySet<BuildConf>, _quick: bool) -> Report {
    let mut report = Report::default();
    for tool in ["objdump", "nm", "readelf", "ldd"] {
        report.push(check_version(tool));
    }
    let clang = report.check("clang", version(&tc.clang), |v| {
        format!("{} ({v})", tc.clang.display())
    });
    match &tc.clangxx {
        Some(cxx) => {
            report.check("clang++", version(cxx), |v| {
                format!("{} ({v})", cxx.display())
            });
        }
        None => report.skip("clang++", "not configured and not found next to clang"),
    }
    // i pass delle protezioni usate dalle configurazioni richieste, senza ripetizioni; le
    // opzioni delle ottimizzazioni si controllano sempre, perché btp le passa sempre (=false
    // nelle configurazioni che non le nominano)
    let mut mir: Vec<&str> = Vec::new();
    let mut ir: Vec<&Path> = Vec::new();
    for conf in builds.iter().copied() {
        for p in tc.active_passes(conf) {
            mir.extend(p.mir.iter().map(String::as_str));
            mir.extend(p.opts.values().map(String::as_str));
            ir.extend(p.ir.iter().map(PathBuf::as_path));
        }
    }
    mir.sort();
    mir.dedup();
    ir.sort();
    ir.dedup();
    for name in mir {
        let label = format!("MIR pass {name}");
        if clang.is_some() {
            let opt = format!("-{name}");
            report.check(&label, accepts_backend_option(&tc.clang, &opt), |_| {
                String::new()
            });
        } else {
            report.skip(&label, "clang not available");
        }
    }
    for p in ir {
        report.check("IR pass", regular_file(p), |_| p.display().to_string());
    }
    if builds
        .iter()
        .any(|c| c.uses_runtime() || c.protects_stores())
    {
        report.check("4-level paging", four_level_paging(), |s| s.clone());
    }
    if builds.iter().any(|c| c.uses_runtime()) {
        let stckcpy = tc.runtime.join("stckcpy.o");
        let libruntime = tc.runtime.join("libruntime.so");
        let device = Path::new("/dev/shdwstck");
        report.check("runtime: stckcpy.o", regular_file(&stckcpy), |_| {
            stckcpy.display().to_string()
        });
        report.check("runtime: libruntime.so", regular_file(&libruntime), |_| {
            libruntime.display().to_string()
        });
        report.check("kernel module", shadow_device(device), |_| {
            device.display().to_string()
        });
        report.check("runtime: interpreter", interpreter(&tc.interp), |_| {
            tc.interp.display().to_string()
        });
    }
    report
}

fn check_version(tool: &'static str) -> Entry {
    let detail = match Command::new(tool).arg("--version").output() {
        Ok(out) if out.status.success() => {
            let text = if out.stdout.is_empty() {
                &out.stderr
            } else {
                &out.stdout
            };
            let first = String::from_utf8_lossy(text)
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            return Entry {
                status: Status::Ok,
                name: tool.into(),
                detail: first,
            };
        }
        Ok(out) => format!("{tool} --version failed ({})", out.status),
        Err(e) if e.kind() == ErrorKind::NotFound => format!("{tool} not found in PATH"),
        Err(e) => format!("cannot run {tool}: {e}"),
    };
    Entry {
        status: Status::Fail,
        name: tool.into(),
        detail,
    }
}

fn version(exe: &Path) -> Result<String> {
    let out = match Command::new(exe)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
    {
        Ok(out) => out,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            if exe.components().count() == 1 {
                bail!("{} not found in PATH", exe.display())
            }
            bail!("{} not found", exe.display())
        }
        Err(e) if e.kind() == ErrorKind::PermissionDenied => {
            bail!("{} is not executable", exe.display())
        }
        Err(e) => return Err(e).with_context(|| format!("cannot run {}", exe.display())),
    };
    if !out.status.success() {
        bail!("{} --version failed ({})", exe.display(), out.status);
    }
    let text = if out.stdout.is_empty() {
        &out.stderr
    } else {
        &out.stdout
    };
    Ok(String::from_utf8_lossy(text)
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_string())
}

fn accepts_backend_option(clang: &Path, option: &str) -> Result<()> {
    let out = Command::new(clang)
        .args(["-mllvm", option, "-x", "c", "-c", "-", "-o", "/dev/null"])
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("cannot run {}", clang.display()))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        if err.contains("Unknown command line argument") {
            bail!("{} doesn't know {option}", clang.display());
        }
        bail!("compilation test failed: {}", err.trim());
    }
    Ok(())
}

fn four_level_paging() -> Result<String> {
    let cpuinfo = fs::read_to_string("/proc/cpuinfo").context("cannot read /proc/cpuinfo")?;
    match virtual_address_bits(&cpuinfo) {
        Some(48) => Ok("4-level (48-bit virtual addresses)".to_string()),
        Some(57) => {
            let hint = (1usize << 50) as *mut libc::c_void;
            let len = 4096;
            let p = unsafe {
                libc::mmap(
                    hint,
                    len,
                    libc::PROT_NONE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                    -1,
                    0,
                )
            };
            if p == libc::MAP_FAILED {
                bail!("mmap failed: {}", std::io::Error::last_os_error());
            }
            unsafe { libc::munmap(p, len) };
            if p as usize >= 1 << 47 {
                bail!(
                    "5-level paging is active: bit-47 masking is not valid (boot the kernel with no5lvl)"
                );
            }
            Ok("4-level (LA57 supported but not active)".into())
        }
        _ => bail!("cannot determine paging level"),
    }
}

fn virtual_address_bits(cpuinfo: &str) -> Option<u32> {
    let line = cpuinfo.lines().find(|l| l.starts_with("address sizes"))?;
    let virt = line.split(',').find(|p| p.contains("virtual"))?;
    virt.split_whitespace().next()?.parse().ok()
}

/// L'interprete deve essere un ELF eseguibile autonomo: ET_DYN, senza un PT_INTERP proprio e
/// senza rilocazioni, perché all'avvio nessuno le applicherebbe.
fn interpreter(p: &Path) -> Result<()> {
    regular_file(p)?;
    let c_path = CString::new(p.as_os_str().as_bytes())
        .with_context(|| format!("{} contains a NUL byte", p.display()))?;
    if unsafe { libc::access(c_path.as_ptr(), libc::R_OK | libc::X_OK) } != 0 {
        bail!(
            "{} is not readable and executable by the current user",
            p.display()
        );
    }
    let out = Command::new("readelf")
        .args(["-h", "-l", "-r", "-W"])
        .arg(p)
        .env("LC_ALL", "C")
        .output()
        .context("cannot run readelf")?;
    if !out.status.success() {
        bail!("{} is not a valid ELF file", p.display());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let is_dyn = text
        .lines()
        .any(|l| l.trim_start().starts_with("Type:") && l.contains("DYN"));
    if !is_dyn {
        bail!("{} is not ET_DYN (link it with -static-pie)", p.display());
    }
    if text.contains("Requesting program interpreter") {
        bail!(
            "{} has its own PT_INTERP (link it with -static-pie)",
            p.display()
        );
    }
    let relocations: usize = text
        .lines()
        .filter(|l| l.starts_with("Relocation section"))
        .filter_map(|l| {
            l.split_once(" contains ")?
                .1
                .split_whitespace()
                .next()?
                .parse::<usize>()
                .ok()
        })
        .sum();
    if relocations > 0 {
        bail!(
            "{} has {relocations} relocations that nobody would apply",
            p.display()
        );
    }
    Ok(())
}

fn regular_file(p: &Path) -> Result<()> {
    match p.metadata() {
        Ok(m) if m.is_file() => Ok(()),
        Ok(_) => bail!("{} is not a regular file", p.display()),
        Err(e) if e.kind() == ErrorKind::NotFound => bail!("{} not found", p.display()),
        Err(e) => Err(e).with_context(|| format!("cannot access {}", p.display())),
    }
}

fn shadow_device(p: &Path) -> Result<()> {
    let meta = match p.metadata() {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            bail!("{} not found: the kernel module is not loaded", p.display());
        }
        Err(e) => return Err(e).with_context(|| format!("cannot access {}", p.display())),
    };
    if !meta.file_type().is_char_device() {
        bail!("{} exists but is not a char device", p.display());
    }
    let c_path = CString::new(p.as_os_str().as_bytes())
        .with_context(|| format!("{} contains a NUL byte", p.display()))?;
    if unsafe { libc::access(c_path.as_ptr(), libc::R_OK | libc::W_OK) } != 0 {
        let e = std::io::Error::last_os_error();
        if e.kind() == ErrorKind::PermissionDenied {
            bail!(
                "{} is not accessible by the current user (check permissions or udev rule)",
                p.display()
            );
        }
        return Err(e).with_context(|| format!("cannot access {}", p.display()));
    }
    Ok(())
}
