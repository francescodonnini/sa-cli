use crate::common::NonEmptySet;
use crate::conf::BuildConf;
use crate::program::{Program, Source};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::{env, fs, io};

const TEMPLATE: &str = include_str!("toolchain.toml");

/// Crea un file .toml in `path` solamente se già non esiste un file in quel percorso,
/// almeno che `force` sia `true`; in tal caso il file viene sovrascritto.
///
/// Fallisce se non è possibile creare una o più directory presenti in `path` oppure se non
/// è possibile creare o scrivere il file in `path`.
pub(crate) fn init(path: &Path, force: bool) -> Result<()> {
    if path.exists() && !force {
        bail!(
            "{} already exists (use --force to overwrite)",
            path.display()
        );
    }
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)
            .with_context(|| format!("cannot create directory {}", dir.display()))?;
    }
    fs::write(path, TEMPLATE).with_context(|| format!("cannot write {}", path.display()))?;
    eprintln!("created: {}", path.display());
    Ok(())
}

/// Contiene percorsi a cartelle e programmi utili durante il processo di build, testing e
/// benchmarking.
pub struct Toolchain {
    /// `clang` è il percorso all'eseguibile del compilatore.
    pub clang: PathBuf,
    /// `clangxx` è il percorso al compilatore C++; se assente viene ricavato da `clang`
    /// (`clang-20` -> `clang++-20`),
    pub clangxx: Option<PathBuf>,
    /// `passes` sono i pass di ciascuna protezione (funzioni, store), divisi tra plugin IR e
    /// pass MIR compilati dentro LLVM.
    pub passes: Protections,
    /// `programs` è il percorso alla cartella contenente i file .toml che specificano come effettuare
    /// la build, test e benchmarking.
    pub programs: PathBuf,
    /// `results` è il percorso alla cartella dove vengono salvati i risultati delle esecuzioni.
    pub results: PathBuf,
    /// `runtime` è il percorso all'oggetto condiviso caricato nello spazio d'indirizzamento del
    /// programma protetto.
    pub runtime: PathBuf,
    /// `interp` è il percorso assoluto dell'interprete ELF (trampolino) scritto in `PT_INTERP`
    /// dei programmi protetti. Default: `{runtime}/ld-shadow.so`.
    pub interp: PathBuf,
    pub targets: PathBuf,
}

/// I pass di ogni protezione. Una configurazione attiva quelli delle protezioni che
/// prevede (`BuildConf::protects_functions`, `BuildConf::protects_stores`).
#[derive(Debug, Default)]
pub struct Protections {
    pub functions: Passes,
    pub stores: Passes,
}

/// I pass che realizzano una protezione, divisi per livello.
#[derive(Debug, Default)]
pub struct Passes {
    /// Plugin LLVM IR (percorsi assoluti), caricati con `-fpass-plugin=<percorso>`.
    pub ir: Vec<PathBuf>,
    /// Pass MIR compilati dentro LLVM, attivati con `-mllvm -<nome>` (le `cl::opt` booleane
    /// del sorgente LLVM). Solo il nome, senza il trattino.
    pub mir: Vec<String>,
    /// Ottimizzazioni dei pass: nome usato nelle configurazioni (`full+ripme`) -> `cl::opt`
    /// booleana di LLVM. Ognuna viene sempre passata in modo esplicito, `=true` se la
    /// configurazione la nomina e `=false` altrimenti: il risultato non dipende dal default
    /// scritto nel sorgente LLVM.
    pub opts: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolchainFile {
    pub clang: PathBuf,
    pub clangxx: Option<PathBuf>,
    #[serde(default)]
    pub passes: ProtectionsFile,
    pub programs: Option<PathBuf>,
    pub results: Option<PathBuf>,
    pub runtime: Option<PathBuf>,
    pub interp: Option<PathBuf>,
    pub targets: Option<PathBuf>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PassesFile {
    #[serde(default)]
    ir: Vec<PathBuf>,
    #[serde(default)]
    mir: Vec<String>,
    #[serde(default)]
    opts: BTreeMap<String, String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProtectionsFile {
    #[serde(default)]
    functions: PassesFile,
    #[serde(default)]
    stores: PassesFile,
}

/// Dove vive su disco una coppia (programma, configurazione), sotto `targets`:
/// ```text
/// <targets>/<programma>/src          sorgente (condiviso tra le configurazioni)
/// <targets>/<programma>/build-<conf> cartella di build (con copy_source, una copia del sorgente)
/// <targets>/<programma>/btp-<conf>   file di btp: log degli step, statistics.csv (plugin IR)
///                                    e stats/<pass>.csv (statistiche dei pass)
/// <targets>/<programma>/<conf>       installazione (prefix)
/// ```
/// `<conf>` è l'id della configurazione, ottimizzazioni comprese (`build-full_ripme` per
/// `full+ripme`): ogni variante ha le sue cartelle. L'id e non il nome perché alcuni strumenti
/// usano i percorsi dentro espressioni regolari senza escape, e `+` è un quantificatore
/// (runcpu di SPEC cancella gli eseguibili dalle cartelle di esecuzione se output_root ha un `+`).
pub(crate) struct Layout {
    pub build: PathBuf,
    pub meta: PathBuf,
    pub prefix: PathBuf,
    pub report: PathBuf,
    pub source: PathBuf,
}

impl Layout {
    fn new(targets: &Path, program: &str, conf: BuildConf, source: PathBuf) -> Layout {
        let base = targets.join(program);
        let id = conf.id();
        let meta = base.join(format!("btp-{id}"));
        Layout {
            build: base.join(format!("build-{id}")),
            report: meta.join("statistics.csv"),
            meta,
            prefix: base.join(&id),
            source,
        }
    }
}

impl Toolchain {
    pub(crate) fn layout(&self, program: &Program, conf: BuildConf) -> Layout {
        let source = match &program.source {
            Source::Git { .. } => self.targets.join(&program.name).join("src"),
            Source::Path { path, .. } => path.clone(),
        };
        Layout::new(&self.targets, &program.name, conf, source)
    }

    /// Legge il file .toml in `path`. Per quanto riguarda `programs`, `results`, `runtime`,
    /// `interp` e `targets` se non sono presenti valori nel file .toml indicato, allora vengono
    /// assegnati a valori di default. `passes` è vuoto se assente: nessuna configurazione
    /// applica pass.
    /// `programs` <- {project root}/programs
    /// `results` <- ~/results
    /// `runtime` <- ~/runtime/build
    /// `interp` <- {runtime}/ld-shadow.so
    /// `targets` <- ~/targets
    /// Per quanto riguarda `clang` il valore deve essere obbligatoriamente specificato nel file
    /// .toml.
    ///
    /// La funzione fallisce nel caso in cui non è possibile leggere il contenuto del file indicato
    /// in `path` oppure se presenta degli errori di formato.
    pub fn load(path: &Path) -> Result<Self> {
        let text = match fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                bail!("{} does not exist (run `btp init`)", path.display())
            }
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
        };
        let file: ToolchainFile =
            toml::from_str(&text).with_context(|| format!("invalid {}", path.display()))?;
        let home = env::var_os("HOME")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let r = Resolver {
            home: home.as_deref(),
            base: path.parent().unwrap_or(Path::new(".")),
        };
        let clang = r.exe(&file.clang).context("clang")?;
        let clangxx = match file.clangxx {
            Some(p) => Some(r.exe(&p).context("clangxx")?),
            None => Self::from_clang(&clang),
        };
        let runtime = r
            .or_home(file.runtime, "runtime/build")
            .context("runtime")?;
        // finisce in PT_INTERP: il kernel lo apre così com'è, quindi deve essere assoluto
        let interp = match file.interp {
            Some(p) => r.path(&p).context("interp")?,
            None => runtime.join("ld-shadow.so"),
        };
        if !interp.is_absolute() {
            bail!("interp: {} must be an absolute path", interp.display());
        }
        Ok(Self {
            clang,
            clangxx,
            passes: Protections {
                functions: r
                    .passes(file.passes.functions)
                    .context("passes.functions")?,
                stores: r.passes(file.passes.stores).context("passes.stores")?,
            },
            programs: match file.programs {
                Some(p) => r.path(&p).context("programs")?,
                None => PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/programs")),
            },
            results: r.or_home(file.results, "results").context("results")?,
            runtime,
            interp,
            targets: r.or_home(file.targets, "targets").context("targets")?,
        })
    }

    /// Il compilatore C++ ricavato da `clang`, solo se esiste.
    fn from_clang(clang: &Path) -> Option<PathBuf> {
        let name = clang.file_name().unwrap_or_default().to_string_lossy();
        let cxx = match name.strip_prefix("clang") {
            Some(rest) => format!("clang++{rest}"),
            None => format!("{name}++"),
        };
        let cxx = clang.with_file_name(cxx);
        let bare = cxx.parent().is_some_and(|d| d.as_os_str().is_empty());
        let found = if bare {
            env::var_os("PATH")
                .is_some_and(|paths| env::split_paths(&paths).any(|d| d.join(&cxx).is_file()))
        } else {
            cxx.is_file()
        };
        found.then_some(cxx)
    }

    pub(crate) fn compile_flags(&self, conf: BuildConf) -> Vec<String> {
        // statistiche dei pass in <oggetto>.stats, in tutte le configurazioni (vanilla fa da
        // riferimento per quelle di LLVM, es. regalloc); non cambia il codice generato
        let mut v = vec!["-save-stats=obj".to_string()];
        for p in self.active_passes(conf) {
            for ir in &p.ir {
                v.push(format!("-fpass-plugin={}", ir.display()));
            }
            for mir in &p.mir {
                v.push("-mllvm".into());
                v.push(format!("-{mir}"));
            }
            for (name, opt) in &p.opts {
                let on = conf.opts().contains(&name.as_str());
                v.push("-mllvm".into());
                v.push(format!("-{opt}={on}"));
            }
        }
        v
    }

    /// Controlla che le ottimizzazioni di ogni configurazione esistano tra quelle dei pass
    /// che la configurazione attiva (es. `ripme` è dei pass delle store: `func+ripme` è un
    /// errore, come un nome che toolchain.toml non dichiara).
    pub(crate) fn check(&self, builds: &NonEmptySet<BuildConf>) -> Result<()> {
        for conf in builds.iter().copied() {
            let known: Vec<&str> = self
                .active_passes(conf)
                .flat_map(|p| p.opts.keys().map(String::as_str))
                .collect();
            for o in conf.opts() {
                if !known.contains(o) {
                    let hint = if known.is_empty() {
                        format!("{} has no optimizations", conf.base.name())
                    } else {
                        format!("known for {}: {}", conf.base.name(), known.join(", "))
                    };
                    bail!("{conf}: unknown optimization '{o}' ({hint}; see passes.*.opts)");
                }
            }
        }
        Ok(())
    }

    /// I pass attivi in `conf`: quelli delle protezioni che la configurazione prevede.
    pub(crate) fn active_passes(&self, conf: BuildConf) -> impl Iterator<Item = &Passes> {
        [
            (conf.protects_functions(), &self.passes.functions),
            (conf.protects_stores(), &self.passes.stores),
        ]
        .into_iter()
        .filter_map(|(on, p)| on.then_some(p))
    }

    pub(crate) fn link_flags(&self, conf: BuildConf) -> Vec<String> {
        if !conf.uses_runtime() {
            return Vec::new();
        }
        let rt = self.runtime.display();
        vec![
            format!("{rt}/stckcpy.o"),
            "-Wl,-e,relocate_stack".into(),
            format!("-Wl,--dynamic-linker={}", self.interp.display()),
            format!("-L{rt}"),
            format!("-Wl,-rpath,{rt}"),
            "-Wl,--push-state,--no-as-needed".into(),
            "-lruntime".into(),
            "-Wl,--pop-state".into(),
        ]
    }
}

struct Resolver<'a> {
    home: Option<&'a Path>,
    base: &'a Path,
}

impl Resolver<'_> {
    fn home(&self) -> Result<&Path> {
        self.home
            .context("HOME is not set: cannot expand `~` or use a default path")
    }

    /// "~/x" -> $HOME/x; relativo -> base/x; assoluto invariato.
    fn path(&self, p: &Path) -> Result<PathBuf> {
        match p.strip_prefix("~") {
            Ok(rest) => Ok(self.home()?.join(rest)),
            Err(_) => Ok(self.base.join(p)),
        }
    }

    /// Come `path`, ma un nome semplice ("clang") resta invariato: lo cerca `Command` nel PATH.
    fn exe(&self, p: &Path) -> Result<PathBuf> {
        let bare = p.parent().is_some_and(|d| d.as_os_str().is_empty()) && p != Path::new("~");
        if bare {
            Ok(p.to_path_buf())
        } else {
            self.path(p)
        }
    }

    /// I pass di una protezione: i plugin IR devono avere un percorso assoluto (o con ~), i
    /// pass MIR un nome semplice, senza trattino iniziale né spazi.
    fn passes(&self, f: PassesFile) -> Result<Passes> {
        let mut ir = Vec::new();
        for p in f.ir {
            let abs = self.path(&p)?;
            if !p.starts_with("~") && !p.is_absolute() {
                bail!("ir: {} must be absolute or start with ~", p.display());
            }
            ir.push(abs);
        }
        for m in &f.mir {
            if m.is_empty() || m.starts_with('-') || m.contains(char::is_whitespace) {
                bail!("mir: \"{m}\" must be a bare option name (e.g. x86-shadow-stack-pass)");
            }
        }
        for (name, opt) in &f.opts {
            let name_ok = !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
            if !name_ok {
                bail!("opts: \"{name}\" must use lowercase letters, digits and -");
            }
            if opt.is_empty() || opt.starts_with('-') || opt.contains(['=', ' ', '\t']) {
                bail!("opts.{name}: \"{opt}\" must be a bare cl::opt name, without - or =");
            }
        }
        Ok(Passes {
            ir,
            mir: f.mir,
            opts: f.opts,
        })
    }

    /// Il valore del file, se presente; altrimenti $HOME/`default`.
    fn or_home(&self, from_file: Option<PathBuf>, default: &str) -> Result<PathBuf> {
        match from_file {
            Some(p) => self.path(&p),
            None => Ok(self.home()?.join(default)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_valid() {
        toml::from_str::<ToolchainFile>(TEMPLATE).unwrap();
    }

    fn load_str(text: &str) -> Result<Toolchain> {
        let dir = env::temp_dir().join(format!("btp-tc-{}-{}", std::process::id(), text.len()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("toolchain.toml");
        fs::write(&path, text).unwrap();
        let tc = Toolchain::load(&path);
        fs::remove_dir_all(&dir).unwrap();
        tc
    }

    #[test]
    fn passes_per_protection() {
        let tc = load_str(
            r#"
clang = "/usr/bin/clang"
runtime = "/opt/rt"
[passes.functions]
mir = ["x86-shadow-stack-pass"]
[passes.stores]
mir = ["x86-shadow-stack-btr"]
ir = ["/opt/ss/ShadowStack.so"]
"#,
        )
        .unwrap();
        assert_eq!(tc.interp, Path::new("/opt/rt/ld-shadow.so"));
        let stats = ["-save-stats=obj"];
        assert_eq!(tc.compile_flags(BuildConf::Vanilla), stats);
        assert_eq!(tc.compile_flags(BuildConf::RuntimeOnly), stats);
        assert_eq!(
            tc.compile_flags(BuildConf::FunctionProtection),
            ["-save-stats=obj", "-mllvm", "-x86-shadow-stack-pass"]
        );
        assert_eq!(
            tc.compile_flags(BuildConf::Full),
            [
                "-save-stats=obj",
                "-mllvm",
                "-x86-shadow-stack-pass",
                "-fpass-plugin=/opt/ss/ShadowStack.so",
                "-mllvm",
                "-x86-shadow-stack-btr"
            ]
        );
        assert!(
            tc.link_flags(BuildConf::RuntimeOnly)
                .contains(&"-Wl,--dynamic-linker=/opt/rt/ld-shadow.so".to_string())
        );
    }

    #[test]
    fn optimizations_explicit() {
        let tc = load_str(
            r#"
clang = "/usr/bin/clang"
[passes.functions]
mir = ["x86-shadow-stack-func-pass"]
[passes.stores]
mir = ["x86-shadow-stack-mask-pass"]
opts = { ripme = "x86-shadow-stack-mask-ripme" }
"#,
        )
        .unwrap();
        let naive: BuildConf = "mask".parse().unwrap();
        let ripme: BuildConf = "mask+ripme".parse().unwrap();
        assert_eq!(
            tc.compile_flags(naive),
            [
                "-save-stats=obj",
                "-mllvm",
                "-x86-shadow-stack-mask-pass",
                "-mllvm",
                "-x86-shadow-stack-mask-ripme=false"
            ]
        );
        assert!(
            tc.compile_flags(ripme)
                .contains(&"-x86-shadow-stack-mask-ripme=true".to_string())
        );
        // func non ha i pass delle store: nessuna opzione di mascheramento
        assert!(
            !tc.compile_flags(BuildConf::FunctionProtection)
                .iter()
                .any(|f| f.contains("ripme"))
        );
        let ok: NonEmptySet<BuildConf> = "full,full+ripme".parse().unwrap();
        assert!(tc.check(&ok).is_ok());
        let wrong: NonEmptySet<BuildConf> = "func+ripme".parse().unwrap();
        assert!(tc.check(&wrong).is_err());
        let unknown: NonEmptySet<BuildConf> = "full+nope".parse().unwrap();
        assert!(tc.check(&unknown).is_err());
    }

    #[test]
    fn passes_rejected() {
        let relative = "clang = \"/usr/bin/clang\"\n[passes.stores]\nir = [\"build/x.so\"]\n";
        assert!(load_str(relative).is_err());
        let dashed =
            "clang = \"/usr/bin/clang\"\n[passes.functions]\nmir = [\"-x86-shadow-stack-pass\"]\n";
        assert!(load_str(dashed).is_err());
    }
}
