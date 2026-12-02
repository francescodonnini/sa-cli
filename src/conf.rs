use crate::common::NonEmptySet;
use anyhow::{Context, Error, bail};
use clap::builder::PossibleValue;
use std::cmp::PartialEq;
use std::fmt;
use std::str::FromStr;

/// Le protezioni di una configurazione:
///     Vanilla: program is compiled as is
///     RuntimeOnly: relocate_stack + libruntime, no custom pass
///     StoreProtection: runtime + store masking
///     FunctionProtection: runtime + function protection
///     Full: runtime + store masking + function protection
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Base {
    Vanilla,
    RuntimeOnly,
    StoreProtection,
    FunctionProtection,
    Full,
}

impl Base {
    pub const ALL: [Base; 5] = [
        Base::Vanilla,
        Base::RuntimeOnly,
        Base::StoreProtection,
        Base::FunctionProtection,
        Base::Full,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Base::Vanilla => "vanilla",
            Base::RuntimeOnly => "ro",
            Base::StoreProtection => "mask",
            Base::FunctionProtection => "func",
            Base::Full => "full",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Base::Vanilla => "no protection",
            Base::RuntimeOnly => "runtime only (relocate_stack + libruntime), no pass",
            Base::StoreProtection => "runtime + store masking",
            Base::FunctionProtection => "runtime + function protection",
            Base::Full => "runtime + store masking + function protection",
        }
    }
}

/// Una configurazione di build: le protezioni (`base`) e le ottimizzazioni dei pass attive
/// (`opts`, nomi dichiarati in toolchain.toml). Si scrive `full`, `full+ripme`,
/// `mask+ripme+altra`: senza ottimizzazioni è la versione di base dei pass, con tutte le
/// ottimizzazioni dichiarate disattivate esplicitamente.
///
/// `opts` è ordinato e senza ripetizioni, così `full+a+b` e `full+b+a` sono la stessa
/// configurazione (stesso nome, stesse cartelle). Le stringhe vivono per tutto il programma
/// (create una volta sola, da riga di comando): il tipo resta `Copy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BuildConf {
    pub base: Base,
    opts: &'static [&'static str],
}

#[allow(non_upper_case_globals)]
impl BuildConf {
    pub const Vanilla: BuildConf = BuildConf::of(Base::Vanilla);
    pub const RuntimeOnly: BuildConf = BuildConf::of(Base::RuntimeOnly);
    pub const StoreProtection: BuildConf = BuildConf::of(Base::StoreProtection);
    pub const FunctionProtection: BuildConf = BuildConf::of(Base::FunctionProtection);
    pub const Full: BuildConf = BuildConf::of(Base::Full);

    /// Le configurazioni di base (senza ottimizzazioni): quelle di `all`.
    pub const ALL: [BuildConf; 5] = [
        BuildConf::Vanilla,
        BuildConf::RuntimeOnly,
        BuildConf::StoreProtection,
        BuildConf::FunctionProtection,
        BuildConf::Full,
    ];

    pub const fn of(base: Base) -> BuildConf {
        BuildConf { base, opts: &[] }
    }

    /// Le ottimizzazioni attive, in ordine alfabetico.
    pub fn opts(self) -> &'static [&'static str] {
        self.opts
    }

    /// Il nome della configurazione, come si scrive da riga di comando: `full+ripme`.
    pub fn name(self) -> String {
        self.to_string()
    }

    /// Come `name`, ma con `_` al posto di `+`: per gli strumenti che accettano solo lettere,
    /// cifre, `-`, `_` e `.` (es. le label di runcpu in SPEC). Non `.`: con una label che
    /// contiene un punto runcpu non trova più gli eseguibili. `_` non compare nei nomi delle
    /// ottimizzazioni ([a-z0-9-]), quindi il nome resta non ambiguo.
    pub fn id(self) -> String {
        self.name().replace('+', "_")
    }

    pub fn protects_functions(self) -> bool {
        matches!(self.base, Base::FunctionProtection | Base::Full)
    }

    pub fn protects_stores(self) -> bool {
        matches!(self.base, Base::StoreProtection | Base::Full)
    }

    pub fn runtime_only(self) -> bool {
        self.base == Base::RuntimeOnly
    }

    pub fn uses_runtime(self) -> bool {
        self.base != Base::Vanilla
    }

    pub fn description(self) -> &'static str {
        self.base.description()
    }
}

/// Una stringa che dura quanto il programma: le configurazioni vengono create una volta sola
/// dalla riga di comando, quindi la memoria persa è di pochi byte.
fn intern(s: &str) -> &'static str {
    Box::leak(s.to_owned().into_boxed_str())
}

impl FromStr for BuildConf {
    type Err = Error;

    /// `base[+ottimizzazione]...`. I nomi delle ottimizzazioni vengono controllati qui solo
    /// nella forma; quelli sconosciuti li rifiuta `Toolchain::check`, che sa quali esistono.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();
        let mut parts = s.split('+');
        let base_name = parts.next().unwrap_or_default();
        let Some(base) = Base::ALL.into_iter().find(|b| b.name() == base_name) else {
            bail!(
                "unknown build configuration: '{base_name}' (try one of {})",
                Base::ALL.map(Base::name).join(",")
            );
        };
        let mut opts: Vec<&str> = Vec::new();
        for o in parts {
            let ok = !o.is_empty()
                && o.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
            if !ok {
                bail!("bad optimization name '{o}' in '{s}' (lowercase letters, digits, -)");
            }
            opts.push(o);
        }
        opts.sort_unstable();
        opts.dedup();
        let opts: Vec<&'static str> = opts.into_iter().map(intern).collect();
        Ok(BuildConf {
            base,
            opts: Box::leak(opts.into_boxed_slice()),
        })
    }
}

impl fmt::Display for BuildConf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut s = String::from(self.base.name());
        for o in self.opts {
            s.push('+');
            s.push_str(o);
        }
        // pad rispetta la larghezza richiesta ({:<8})
        f.pad(&s)
    }
}

/// I valori proposti dal completamento e da --help: le configurazioni di base.
pub fn possible_values() -> impl Iterator<Item = PossibleValue> {
    Base::ALL
        .into_iter()
        .map(|b| PossibleValue::new(b.name()).help(b.description()))
}

impl FromStr for NonEmptySet<BuildConf> {
    type Err = Error;

    fn from_str(s: &str) -> anyhow::Result<Self> {
        if s.trim() == "all" {
            return NonEmptySet::try_from(BuildConf::ALL.to_vec());
        }
        let configurations = s
            .split(',')
            .map(|p| p.parse::<BuildConf>())
            .collect::<anyhow::Result<Vec<_>>>()?;
        NonEmptySet::try_from(configurations).context("no configurations")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_order() {
        let a: BuildConf = "full+ripme+abc".parse().unwrap();
        let b: BuildConf = "full+abc+ripme+abc".parse().unwrap();
        assert_eq!(a, b);
        assert_eq!(a.name(), "full+abc+ripme");
        assert_eq!(a.id(), "full_abc_ripme");
        assert_eq!(format!("{:<12}|", BuildConf::Full), "full        |");
        assert_eq!("vanilla".parse::<BuildConf>().unwrap(), BuildConf::Vanilla);
        assert!(a.protects_stores() && a.protects_functions());
        assert_ne!(a, BuildConf::Full);
        assert!("full+".parse::<BuildConf>().is_err());
        assert!("full+Ripme".parse::<BuildConf>().is_err());
        assert!("nope+ripme".parse::<BuildConf>().is_err());
    }
}
