//! Statistiche dei pass, raccolte da clang con -save-stats=obj: per ogni unità di
//! compilazione un file JSON `<oggetto>.stats` accanto all'oggetto, con chiavi
//! "<DEBUG_TYPE>.<nome>" (le STATISTIC di LLVM). Dopo la build, per ogni pass si scrive un
//! file `<out>/<DEBUG_TYPE>.csv`: una riga per unità e statistica, più i totali.
use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

/// I pass da raccogliere: i propri (DEBUG_TYPE con prefisso "ss-") e quelli di LLVM che
/// servono al confronto tra configurazioni (spill e reload dell'allocatore dei registri).
fn wanted(pass: &str) -> bool {
    pass.starts_with("ss-") || pass == "regalloc"
}

/// Tutti i file .stats sotto `dir`, senza seguire i link simbolici.
fn find(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for e in fs::read_dir(dir).with_context(|| format!("cannot read {}", dir.display()))? {
        let e = e?;
        let ty = e.file_type()?;
        let p = e.path();
        if ty.is_dir() {
            find(&p, out)?;
        } else if ty.is_file() && p.extension().is_some_and(|x| x == "stats") {
            out.push(p);
        }
    }
    Ok(())
}

/// Cancella i .stats di una build precedente: altrimenti i file degli oggetti non
/// ricompilati verrebbero contati di nuovo.
pub(crate) fn clear(build: &Path) -> Result<()> {
    let mut files = Vec::new();
    find(build, &mut files)?;
    for f in files {
        fs::remove_file(&f).with_context(|| format!("cannot remove {}", f.display()))?;
    }
    Ok(())
}

/// Raccoglie i .stats sotto `build` e scrive un CSV per pass in `out`. Restituisce i pass
/// scritti; nessuno se LLVM non registra statistiche (serve LLVM_FORCE_ENABLE_STATS).
pub(crate) fn collect(build: &Path, out: &Path) -> Result<Vec<String>> {
    let mut files = Vec::new();
    find(build, &mut files)?;
    files.sort();
    // pass -> statistica -> [(unità, valore)]
    let mut by_pass: BTreeMap<String, BTreeMap<String, Vec<(String, f64)>>> = BTreeMap::new();
    for f in &files {
        let text = fs::read_to_string(f).with_context(|| format!("cannot read {}", f.display()))?;
        if text.trim().is_empty() {
            continue;
        }
        let map: BTreeMap<String, serde_json::Value> =
            serde_json::from_str(&text).with_context(|| format!("invalid {}", f.display()))?;
        let unit = f.strip_prefix(build).unwrap_or(f).display().to_string();
        let unit = unit.strip_suffix(".stats").unwrap_or(&unit).to_string();
        for (key, v) in map {
            let Some((pass, name)) = key.split_once('.') else {
                continue;
            };
            let Some(v) = v.as_f64() else {
                continue;
            };
            if wanted(pass) {
                by_pass
                    .entry(pass.to_string())
                    .or_default()
                    .entry(name.to_string())
                    .or_default()
                    .push((unit.clone(), v));
            }
        }
    }
    fs::create_dir_all(out).with_context(|| format!("cannot create {}", out.display()))?;
    for (pass, stats) in &by_pass {
        let path = out.join(format!("{pass}.csv"));
        let mut w =
            fs::File::create(&path).with_context(|| format!("cannot create {}", path.display()))?;
        writeln!(w, "unit,statistic,value")?;
        for (name, rows) in stats {
            for (unit, v) in rows {
                writeln!(w, "{unit},{name},{v}")?;
            }
        }
        for (name, rows) in stats {
            let total: f64 = rows.iter().map(|(_, v)| v).sum();
            writeln!(w, "(total),{name},{total}")?;
        }
    }
    Ok(by_pass.into_keys().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn per_pass_files() {
        let dir = std::env::temp_dir().join(format!("btp-stats-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("a.stats"), r#"{ "ss-mask.NumStores": 10, "ss-mask.NumRspWrites": 2, "regalloc.NumSpills": 4, "isel.NumFastIselFailures": 1 }"#).unwrap();
        fs::write(
            dir.join("src/b.stats"),
            r#"{ "ss-mask.NumStores": 5, "ss-func.NumProtected": 3 }"#,
        )
        .unwrap();
        let out = dir.join("out");
        let passes = collect(&dir, &out).unwrap();
        assert_eq!(passes, ["regalloc", "ss-func", "ss-mask"]);
        let mask = fs::read_to_string(out.join("ss-mask.csv")).unwrap();
        assert!(mask.contains("a,NumStores,10"));
        assert!(mask.contains("src/b,NumStores,5"));
        assert!(mask.contains("(total),NumStores,15"));
        assert!(!out.join("isel.csv").exists());
        clear(&dir).unwrap();
        assert!(!dir.join("a.stats").exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}
