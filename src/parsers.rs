use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::cmp::PartialEq;
use std::collections::BTreeSet;
use std::time::Duration;

/// Come ricavare i valori di una misura di benchmark.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum MetricParser {
    /// Tempo di esecuzione del comando, misurato da btp: solo per i casi single (in un caso
    /// client-server sarebbe la durata del client)
    #[default]
    Time,
    /// wrk: "Requests/sec:"; errore con risposte non 2xx/3xx o errori di socket
    Wrk,
    /// `redis-benchmark --csv`: rps, p50 e p99 per ogni comando
    RedisBenchmark,
    /// pgbench: tps e latenza media; errore con transazioni fallite
    Pgbench,
    /// benchmark_runner di DuckDB: la mediana delle esecuzioni misurate di ogni benchmark
    Duckdb,
    /// runcpu di SPEC CPU 2017: il tempo di ogni benchmark, dai CSV che runcpu indica
    /// nell'output ("format: CSV -> ...")
    Spec,
}

/// Verso di un valore: serve al riepilogo per calcolare l'overhead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Better {
    Lower,
    Higher,
}

impl Better {
    pub fn as_str(self) -> &'static str {
        match self {
            Better::Lower => "lower",
            Better::Higher => "higher",
        }
    }
}

/// Un valore prodotto da una misura. Una misura può produrne più d'uno (es. un valore per
/// ogni comando di redis-benchmark).
#[derive(Debug, Clone)]
pub struct Sample {
    pub metric: String,
    pub value: f64,
    pub unit: &'static str,
    pub better: Better,
}

impl Sample {
    fn new(metric: impl Into<String>, value: f64, unit: &'static str, better: Better) -> Sample {
        Sample {
            metric: metric.into(),
            value,
            unit,
            better,
        }
    }
}

impl MetricParser {
    /// Vero se i valori vengono dall'output del comando, e non dal tempo misurato da btp.
    pub fn reads_output(self) -> bool {
        self != MetricParser::Time
    }

    /// `raw` è l'output del comando misurato, `elapsed` la sua durata.
    pub(crate) fn parse(self, raw: &str, elapsed: Duration) -> Result<Vec<Sample>> {
        let clean = strip_ansi(raw);
        let log = clean.as_str();
        match self {
            MetricParser::Time => Ok(vec![Sample::new(
                "time",
                elapsed.as_secs_f64(),
                "s",
                Better::Lower,
            )]),
            MetricParser::Wrk => wrk(log),
            MetricParser::RedisBenchmark => redis_benchmark(log),
            MetricParser::Pgbench => pgbench(log),
            MetricParser::Duckdb => duckdb(log),
            MetricParser::Spec => spec_times(log),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum FailureParser {
    Catch2,
    Cpython,
    Ctest,
    /// Solo codice d'uscita
    #[default]
    ExitCode,
    /// `make check` di PostgreSQL: pg_regress e prove, divisi in sezioni per cartella
    Pg,
    Php,
    /// Riepilogo di prove (nginx)
    Prove,
    Redis,
    Spec,
    Sqlite,
    /// Output TAP (pg_regress)
    Tap,
}

/// Conteggi di una suite, sempre per singolo test dove il formato lo permette: TAP
/// (pg_regress), prove, regrtest, testrunner di SQLite, runtest di Redis, Catch2, run-tests
/// di PHP (un file .phpt è un test). Eccezioni: ctest conta i test registrati (spesso un
/// programma ciascuno), spec i benchmark.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub(crate) struct Counts {
    pub total: usize,
    pub failed: usize,
    pub skipped: usize,
}

impl Counts {
    pub fn passed(&self) -> usize {
        self.total.saturating_sub(self.failed + self.skipped)
    }
}

#[derive(Debug, Default)]
pub(crate) struct Outcome {
    /// `None` se il formato non permette di contare (exit-code)
    pub counts: Option<Counts>,
    /// Nomi dei test falliti, ordinati e senza duplicati
    pub failed: Vec<String>,
}

impl FailureParser {
    pub(crate) fn parse(self, raw: &str) -> Outcome {
        let clean = strip_ansi(raw);
        let log = clean.as_str();
        let (tap, prove, sections) = match self {
            FailureParser::Catch2 => return catch2(log),
            FailureParser::Cpython => return cpython(log),
            FailureParser::Ctest => return ctest(log),
            FailureParser::ExitCode => return Outcome::default(),
            FailureParser::Pg => (true, true, true),
            FailureParser::Php => return php(log),
            FailureParser::Prove => (false, true, false),
            FailureParser::Redis => return redis(log),
            FailureParser::Spec => return spec(log),
            FailureParser::Sqlite => return sqlite(log),
            FailureParser::Tap => (true, false, false),
        };
        let mut dir = "";
        let mut c = Counts::default();
        let mut failed = Vec::new();
        for l in log.lines() {
            if sections {
                if let Some(d) = section(l) {
                    dir = d;
                    continue;
                }
            }
            if tap {
                if let Some((name, st)) = tap_result(l) {
                    c.total += 1;
                    match st {
                        Status::Failed => {
                            c.failed += 1;
                            failed.push(qualify(dir, name));
                        }
                        Status::Skipped => c.skipped += 1,
                        Status::Passed => {}
                    }
                    continue;
                }
            }
            if prove {
                if let Some(n) = prove_tests(l) {
                    c.total += n;
                } else if let Some((name, n)) = prove_failed(l) {
                    c.failed += n;
                    failed.push(qualify(dir, name));
                }
            }
        }
        // prove in modalità verbosa (prove -v, make test V=1 in OpenSSL): ogni test ha la sua
        // riga TAP, quindi i conteggi si fanno direttamente, saltati compresi, invece di
        // prenderli dal riepilogo "Files=, Tests=" che non separa i saltati
        if self == FailureParser::Prove {
            if let Some(v) = tap_leaves(log) {
                c = v;
            }
        }
        failed.sort();
        failed.dedup();
        Outcome {
            counts: Some(c),
            failed,
        }
    }
}

/// Conta i singoli test di un output TAP verboso, a qualunque livello di annidamento. Un
/// sottotest TAP stampa prima i figli (rientrati) e poi una riga riassuntiva al livello del
/// padre: quella riga non è un test a sé e non conta. Si riconosce perché la riga TAP che la
/// precede è più rientrata. `None` se l'output non ha righe TAP (prove non verboso).
fn tap_leaves(log: &str) -> Option<Counts> {
    let mut c = Counts::default();
    let mut prev_indent: Option<usize> = None;
    for l in log.lines() {
        let t = l.trim_start();
        // intestazione di un file di prove ("t/x.t .. "): i livelli ripartono da capo
        if t.split_whitespace().next().is_some_and(is_test_file) && !l.starts_with(' ') {
            prev_indent = None;
            continue;
        }
        let Some((_, st)) = tap_result(t) else {
            continue;
        };
        let indent = l.len() - t.len();
        let parent = prev_indent.is_some_and(|p| p > indent);
        prev_indent = Some(indent);
        if parent {
            continue;
        }
        c.total += 1;
        match st {
            Status::Failed => c.failed += 1,
            Status::Skipped => c.skipped += 1,
            Status::Passed => {}
        }
    }
    (c.total > 0).then_some(c)
}

enum Status {
    Passed,
    Failed,
    Skipped,
}

/// regrtest di CPython. I conteggi sono per singolo test, da "Total tests: run=N
/// failures=F skipped=S" (unittest conta i saltati tra gli eseguiti). L'elenco dei falliti
/// resta per file: è quello che regrtest stampa, rientrato sotto "N tests failed:" ("tests"
/// lì sono i moduli). Un file che va in crash non produce risultati di unittest: i falliti
/// sono almeno quanti i file falliti. Senza riepilogo, regrtest non è arrivato alla fine.
fn cpython(log: &str) -> Outcome {
    let num = |v: &str| v.replace(',', "").parse::<usize>().ok();
    let mut tests: Option<Counts> = None;
    let mut files_failed = 0;
    let mut failed = Vec::new();
    let mut in_list = false;
    for l in log.lines() {
        if in_list {
            if l.starts_with(char::is_whitespace) && !l.trim().is_empty() {
                failed.extend(l.split_whitespace().map(str::to_string));
                continue;
            }
            in_list = false;
        }
        let t = l.trim();
        if let Some(rest) = t.strip_prefix("Total tests:") {
            let mut c = Counts::default();
            for kv in rest.split_whitespace() {
                match kv.split_once('=') {
                    Some(("run", v)) => c.total = num(v).unwrap_or(0),
                    Some(("failures" | "errors", v)) => c.failed += num(v).unwrap_or(0),
                    Some(("skipped", v)) => c.skipped = num(v).unwrap_or(0),
                    _ => {}
                }
            }
            tests = Some(c);
        } else if let Some(rest) = t.strip_prefix("Total test files:") {
            for kv in rest.split_whitespace() {
                if let Some(("failed", v)) = kv.split_once('=') {
                    files_failed = num(v).unwrap_or(0);
                }
            }
        } else if t.ends_with(" failed:") && t.starts_with(|c: char| c.is_ascii_digit()) {
            in_list = true;
        }
    }
    let Some(mut c) = tests else {
        return Outcome {
            counts: None,
            failed: vec!["(no summary: regrtest did not finish)".into()],
        };
    };
    c.failed = c.failed.max(files_failed);
    failed.sort();
    failed.dedup();
    Outcome {
        counts: Some(c),
        failed,
    }
}

/// Catch2 (duckdb unittest): "All tests passed (A assertions in N test cases)" oppure
/// "test cases: N | P passed | F failed". Il nome di un caso fallito sta tra due righe di
/// trattini, nell'intestazione che il reporter stampa per ogni fallimento.
fn catch2(log: &str) -> Outcome {
    fn nums(s: &str) -> Vec<usize> {
        s.split(|c: char| !c.is_ascii_digit())
            .filter_map(|n| n.parse().ok())
            .collect()
    }
    let lines: Vec<&str> = log.lines().collect();
    let dashes = |l: &str| l.len() >= 20 && l.chars().all(|c| c == '-');
    let mut failed = Vec::new();
    for w in lines.windows(3) {
        if dashes(w[0]) && dashes(w[2]) && !w[1].trim().is_empty() {
            failed.push(w[1].trim().to_string());
        }
    }
    let mut counts = None;
    for l in &lines {
        if let Some(rest) = l.strip_prefix("All tests passed") {
            // "(A assertions in N test cases)": N è il secondo numero
            if let Some(&n) = nums(rest).get(1) {
                counts = Some(Counts {
                    total: n,
                    failed: 0,
                    skipped: 0,
                });
            }
        } else if let Some(rest) = l.strip_prefix("test cases:") {
            // "T | P passed | F failed | S skipped": il primo campo è il totale, gli altri
            // si riconoscono dall'etichetta (l'ordine e la presenza variano tra le versioni)
            let mut c = Counts::default();
            for (i, field) in rest.split('|').enumerate() {
                let mut words = field.split_whitespace();
                let n = words.next().and_then(|n| n.parse().ok()).unwrap_or(0);
                match (i, words.next()) {
                    (0, _) => c.total = n,
                    (_, Some("failed")) => c.failed = n,
                    (_, Some("skipped")) => c.skipped = n,
                    _ => {}
                }
            }
            counts = Some(c);
        }
    }
    let Some(c) = counts else {
        return Outcome {
            counts: None,
            failed: vec!["(no summary: unittest did not finish)".into()],
        };
    };
    failed.sort();
    failed.dedup();
    Outcome {
        counts: Some(c),
        failed,
    }
}

/// `testrunner.tcl` di SQLite: "E errors out of T tests in 00:35 on ...". I dettagli dei
/// fallimenti stanno in testrunner.log (righe "!"), non nell'output. Senza riepilogo,
/// testrunner non è arrivato alla fine: conta come fallimento.
fn sqlite(log: &str) -> Outcome {
    let summary = log.lines().rev().find_map(|l| {
        let (e, rest) = l.split_once(" errors out of ")?;
        let t = rest.split_whitespace().next()?;
        Some((e.trim().parse::<usize>().ok()?, t.parse::<usize>().ok()?))
    });
    match summary {
        Some((errors, total)) => Outcome {
            counts: Some(Counts {
                total,
                failed: errors,
                skipped: 0,
            }),
            failed: if errors > 0 {
                vec![format!("{errors} errors (see testrunner.log)")]
            } else {
                Vec::new()
            },
        },
        None => Outcome {
            counts: None,
            failed: vec!["(no summary: testrunner did not finish)".into()],
        },
    }
}

/// `runtest` di Redis: una riga per test, "[ok]: nome (N ms)", "[err]: nome in file",
/// "[skip]: nome"; "[exception]: ..." è un crash del client o del server.
/// Il riepilogo finale ("*** [err]: ...") non inizia con "[" e non viene contato.
fn redis(log: &str) -> Outcome {
    let mut c = Counts::default();
    let mut failed = Vec::new();
    for l in log.lines() {
        let Some((tag, rest)) = l.strip_prefix('[').and_then(|r| r.split_once("]: ")) else {
            continue;
        };
        match tag {
            "ok" => c.total += 1,
            "skip" | "ignore" => {
                c.total += 1;
                c.skipped += 1;
            }
            "err" | "exception" => {
                c.total += 1;
                c.failed += 1;
                failed.push(rest.trim().to_string());
            }
            _ => {}
        }
    }
    failed.sort();
    failed.dedup();
    Outcome {
        counts: Some(c),
        failed,
    }
}

/// run-tests.php di PHP: tabella di riepilogo ("Number of tests : T E", "Tests failed : N
/// (...)") e sezioni "FAILED TEST SUMMARY" / "BORKED TEST SUMMARY" con una riga per test,
/// "titolo [percorso.phpt]". Senza riepilogo, run-tests non è arrivato alla fine.
fn php(log: &str) -> Outcome {
    /// Il primo numero dopo i due punti: "Tests failed    :     3 (  0.0%)" -> 3
    fn first_num(l: &str) -> Option<usize> {
        l.split_once(':')?.1.split_whitespace().next()?.parse().ok()
    }
    let mut c = Counts::default();
    let mut summary = false;
    let mut failed = Vec::new();
    let mut in_list = false;
    for l in log.lines() {
        let key = l.split(':').next().unwrap_or("").trim();
        match key {
            "Number of tests" => {
                c.total = first_num(l).unwrap_or(0);
                summary = true;
                continue;
            }
            "Tests skipped" => c.skipped = first_num(l).unwrap_or(0),
            "Tests failed" | "Tests borked" => c.failed += first_num(l).unwrap_or(0),
            _ => {}
        }
        if l.starts_with("FAILED TEST SUMMARY") || l.starts_with("BORKED TEST SUMMARY") {
            in_list = true;
            continue;
        }
        if in_list {
            if l.starts_with("=====") {
                in_list = false;
            } else if let Some((_, rest)) = l.rsplit_once('[') {
                if let Some(path) = rest.strip_suffix(']').filter(|p| p.ends_with(".phpt")) {
                    failed.push(path.to_string());
                }
            }
        }
    }
    if !summary {
        return Outcome {
            counts: None,
            failed: vec!["(no summary: run-tests did not finish)".into()],
        };
    }
    failed.sort();
    failed.dedup();
    Outcome {
        counts: Some(c),
        failed,
    }
}

/// Riepilogo di ctest: "N% tests passed, F tests failed out of T", poi gli elenchi
/// "The following tests FAILED:" e "The following tests did not run:".
fn ctest(log: &str) -> Outcome {
    let mut c = Counts::default();
    let mut failed = Vec::new();
    // Some(true): elenco dei falliti, Some(false): elenco dei non eseguiti
    let mut block = None;
    for l in log.lines() {
        if let Some((_, n)) = l.split_once("tests failed out of ") {
            if let Ok(n) = n.trim().parse() {
                c.total = n;
            }
            continue;
        }
        if l.starts_with("The following tests FAILED:") {
            block = Some(true);
            continue;
        }
        if l.starts_with("The following tests did not run:") {
            block = Some(false);
            continue;
        }
        match (block, ctest_entry(l)) {
            (Some(true), Some(name)) => {
                c.failed += 1;
                failed.push(name);
            }
            (Some(false), Some(_)) => c.skipped += 1,
            _ => block = None,
        }
    }
    failed.sort();
    failed.dedup();
    Outcome {
        counts: Some(c),
        failed,
    }
}

/// "\t  5 - test_index (Failed)" -> "test_index"
fn ctest_entry(l: &str) -> Option<String> {
    let (num, rest) = l.trim_start().split_once(" - ")?;
    num.parse::<u32>().ok()?;
    let name = rest.rsplit_once(" (").map_or(rest, |(n, _)| n);
    Some(name.trim().to_string())
}

fn qualify(dir: &str, name: String) -> String {
    if dir.is_empty() {
        name
    } else {
        format!("{dir}/{name}")
    }
}

/// "# +++ regress check in contrib/amcheck +++" -> "contrib/amcheck"
fn section(l: &str) -> Option<&str> {
    let rest = l.strip_prefix("# +++ ")?.strip_suffix(" +++")?;
    rest.split_once(" check in ").map(|(_, d)| d.trim())
}

/// Riga TAP di primo livello: "ok N - nome", "not ok N + nome" (gruppi paralleli di
/// pg_regress). "# SKIP" conta come saltato, un "not ok # TODO" come passato (fallimento
/// previsto).
fn tap_result(l: &str) -> Option<(String, Status)> {
    let (ok, rest) = match l.strip_prefix("not ok") {
        Some(r) => (false, r),
        None => (true, l.strip_prefix("ok")?),
    };
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let directive = rest
        .split_once('#')
        .map(|(_, d)| d.trim_start().to_ascii_lowercase());
    let skip = directive.as_deref().is_some_and(|d| d.starts_with("skip"));
    let todo = directive.as_deref().is_some_and(|d| d.starts_with("todo"));
    let rest = rest
        .trim_start()
        .trim_start_matches(|c: char| c.is_ascii_digit())
        .trim_start();
    let rest = rest.strip_prefix(['-', '+']).unwrap_or(rest);
    let name = rest.split_whitespace().next().unwrap_or("").to_string();
    let st = if skip {
        Status::Skipped
    } else if ok || todo {
        Status::Passed
    } else {
        Status::Failed
    };
    Some((name, st))
}

fn is_test_file(name: &str) -> bool {
    name.ends_with(".t") || name.ends_with(".pl")
}

/// "Files=5, Tests=233, ..." -> 233: i singoli test eseguiti da una invocazione di prove,
/// compresi quelli saltati con `skip` (prove non li separa senza -v). Un file saltato per
/// intero ("t/x.t .. skipped: ...") non esegue test e non conta.
fn prove_tests(l: &str) -> Option<usize> {
    let rest = l.strip_prefix("Files=")?;
    let tests = rest
        .split(',')
        .find_map(|f| f.trim().strip_prefix("Tests="))?;
    tests.trim().parse().ok()
}

/// Il numero che segue `label` in `s` (es. "Wstat: 256" -> 256).
fn num_after(s: &str, label: &str) -> Option<u64> {
    let i = s.find(label)? + label.len();
    s[i..]
        .trim_start()
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

/// Riga del "Test Summary Report" di prove per un file fallito: il nome e quanti suoi test
/// sono falliti. Il riepilogo compare anche senza errori (es. "TODO passed"): conta solo se
/// il processo è uscito con errore o se qualche test è fallito. Un file uscito con errore
/// senza test falliti (crash, piano non rispettato) conta come un test fallito.
fn prove_failed(l: &str) -> Option<(String, usize)> {
    let (name, rest) = l.split_once(char::is_whitespace)?;
    let rest = rest.trim_start();
    if !is_test_file(name) || !rest.starts_with("(Wstat") {
        return None;
    }
    // se il formato non si legge, meglio un falso positivo che un fallimento perso
    let wstat = num_after(rest, "Wstat:").unwrap_or(1);
    let failed = num_after(rest, "Failed:").unwrap_or(0) as usize;
    (wstat != 0 || failed != 0).then(|| (name.trim_start_matches("./").to_string(), failed.max(1)))
}

/// Rimuove le sequenze di escape ANSI (colori, stili): ESC '[' parametri lettera-finale.
/// Un ESC non seguito da '[' viene scartato insieme al carattere successivo.
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        if chars.next() == Some('[') {
            // la sequenza termina con un carattere tra '@' e '~'
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
        }
    }
    out
}

/// wrk: "Requests/sec:  12345.67". Una misura con risposte non 2xx/3xx o errori di socket non
/// vale: il server ha risposto male o ha chiuso connessioni.
fn wrk(log: &str) -> Result<Vec<Sample>> {
    let mut rps = None;
    for line in log.lines().map(str::trim) {
        if let Some(n) = line.strip_prefix("Non-2xx or 3xx responses:") {
            bail!("wrk: {} non-2xx/3xx responses", n.trim());
        }
        if line.starts_with("Socket errors:") {
            bail!("wrk: {line}");
        }
        if let Some(v) = line.strip_prefix("Requests/sec:") {
            rps = Some(v.trim().parse::<f64>().context("wrk: bad Requests/sec")?);
        }
    }
    let rps = rps.context("wrk: no Requests/sec line")?;
    Ok(vec![Sample::new("rps", rps, "req/s", Better::Higher)])
}

/// `redis-benchmark --csv`: un'intestazione e una riga per comando, tutti i campi tra virgolette:
/// "test","rps","avg_latency_ms","min_latency_ms","p50_latency_ms","p95_latency_ms",...
fn redis_benchmark(log: &str) -> Result<Vec<Sample>> {
    let split = |l: &str| -> Vec<String> {
        l.split(',')
            .map(|f| f.trim().trim_matches('"').to_string())
            .collect()
    };
    let mut lines = log.lines().filter(|l| l.starts_with('"'));
    let header = split(lines.next().context("redis-benchmark: no CSV header")?);
    let col = |name: &str| {
        header
            .iter()
            .position(|h| h == name)
            .with_context(|| format!("redis-benchmark: no column {name}"))
    };
    let (test, rps, p50, p99) = (
        col("test")?,
        col("rps")?,
        col("p50_latency_ms")?,
        col("p99_latency_ms")?,
    );
    let mut out = Vec::new();
    for line in lines {
        let f = split(line);
        // "LRANGE_100 (first 100 elements)" -> "LRANGE_100"
        let name = f[test].split_whitespace().next().unwrap_or_default();
        let num = |i: usize| -> Result<f64> {
            f.get(i)
                .and_then(|v| v.parse().ok())
                .with_context(|| format!("redis-benchmark: bad value in {line:?}"))
        };
        out.push(Sample::new(
            format!("{name}.rps"),
            num(rps)?,
            "req/s",
            Better::Higher,
        ));
        out.push(Sample::new(
            format!("{name}.p50"),
            num(p50)?,
            "ms",
            Better::Lower,
        ));
        out.push(Sample::new(
            format!("{name}.p99"),
            num(p99)?,
            "ms",
            Better::Lower,
        ));
    }
    if out.is_empty() {
        bail!("redis-benchmark: no results");
    }
    Ok(out)
}

/// pgbench: "latency average = 0.648 ms", "tps = 12345.678901 (without initial connection
/// time)" e "number of failed transactions: 0 (0.000%)". Una misura con transazioni fallite
/// (errori SQL, connessioni perse) non vale.
fn pgbench(log: &str) -> Result<Vec<Sample>> {
    let (mut tps, mut latency) = (None, None);
    for l in log.lines().map(str::trim) {
        if let Some(rest) = l.strip_prefix("number of failed transactions:") {
            let n: u64 = rest
                .split_whitespace()
                .next()
                .and_then(|n| n.parse().ok())
                .unwrap_or(1);
            if n != 0 {
                bail!("pgbench: {n} failed transactions");
            }
        } else if let Some(rest) = l.strip_prefix("tps = ") {
            let v = rest.split_whitespace().next().unwrap_or_default();
            tps = Some(v.parse::<f64>().context("pgbench: bad tps")?);
        } else if let Some(rest) = l.strip_prefix("latency average = ") {
            let v = rest
                .strip_suffix(" ms")
                .context("pgbench: latency not in ms")?;
            latency = Some(v.trim().parse::<f64>().context("pgbench: bad latency")?);
        }
    }
    let tps = tps.context("pgbench: no tps line")?;
    let mut out = vec![Sample::new("tps", tps, "tx/s", Better::Higher)];
    if let Some(l) = latency {
        out.push(Sample::new("latency", l, "ms", Better::Lower));
    }
    Ok(out)
}

/// runcpu scrive i risultati in un CSV per suite (intrate, fprate) e ne stampa il percorso:
/// "    format: CSV -> <output_root>/result/CPU2017.003.intrate.refrate.csv". Si leggono solo
/// quei file, non altri CSV rimasti da esecuzioni precedenti.
fn spec_times(log: &str) -> Result<Vec<Sample>> {
    let mut out = Vec::new();
    let mut files = 0;
    for l in log.lines() {
        let Some(path) = l.trim().strip_prefix("format: CSV -> ") else {
            continue;
        };
        let csv = std::fs::read_to_string(path.trim())
            .with_context(|| format!("spec: cannot read {}", path.trim()))?;
        out.extend(spec_csv(&csv).with_context(|| format!("spec: {}", path.trim()))?);
        files += 1;
    }
    if files == 0 {
        bail!("spec: no CSV in the runcpu output");
    }
    if out.is_empty() {
        bail!("spec: no benchmark results in the CSV");
    }
    Ok(out)
}

/// La tabella "Selected Results Table" di un CSV di runcpu: per ogni benchmark il tempo
/// dell'iterazione selezionata (la mediana se --iterations > 1).
/// Colonne: Benchmark, "Base # Copies", "Est. Base Run Time", "Est. Base Rate",
/// "Base Selected", "Base Status", ...; stato S = riuscito e validato, NR = non eseguito.
/// Qualsiasi altro stato (RE, VE, CE, ...) rende la misura non valida.
fn spec_csv(csv: &str) -> Result<Vec<Sample>> {
    let mut lines = csv
        .lines()
        .skip_while(|l| l.trim() != "\"Selected Results Table\"")
        .skip(1)
        .skip_while(|l| l.trim().is_empty());
    let header: Vec<&str> = lines
        .next()
        .context("no Selected Results Table")?
        .split(',')
        .map(|h| h.trim_matches('"'))
        .collect();
    let col = |name: &str| {
        header
            .iter()
            .position(|h| *h == name)
            .with_context(|| format!("no column {name}"))
    };
    let (time, status) = (col("Est. Base Run Time")?, col("Base Status")?);
    let mut out = Vec::new();
    let mut bad = Vec::new();
    for l in lines.take_while(|l| !l.trim().is_empty()) {
        let f: Vec<&str> = l.split(',').collect();
        let name = f[0];
        match f.get(status).copied() {
            Some("NR") => continue,
            Some("S") => {
                let t = f
                    .get(time)
                    .and_then(|v| v.parse().ok())
                    .with_context(|| format!("bad run time in {l:?}"))?;
                out.push(Sample::new(name, t, "s", Better::Lower));
            }
            st => bad.push(format!("{name} ({})", st.unwrap_or("?"))),
        }
    }
    if !bad.is_empty() {
        bail!("failed: {}", bad.join(", "));
    }
    Ok(out)
}

fn spec(log: &str) -> Outcome {
    let mut running = BTreeSet::new();
    let mut ok = BTreeSet::new();
    let mut build_failed = BTreeSet::new();
    let mut nothing_to_run = false;
    for l in log.lines() {
        let t = l.trim_start();
        if let Some(rest) = t.strip_prefix("Running ") {
            if let Some(name) = spec_name(rest) {
                running.insert(name);
            }
        } else if let Some(rest) = t.strip_prefix("Success: ") {
            for s in rest.split_whitespace() {
                if let Some((_, name)) = s.split_once('x') {
                    ok.insert(String::from(name));
                }
            }
        } else if let Some((_, list)) = t
            .strip_prefix("Build errors for ")
            .and_then(|r| r.split_once(": "))
        {
            // "500.perlbench_r(base; nobuild), 502.gcc_r(base; nobuild)" oppure "None"
            if list.trim() != "None" {
                for item in list.split(", ") {
                    let name = item.split('(').next().unwrap_or(item).trim();
                    build_failed.insert(String::from(name));
                }
            }
        } else if t.starts_with("NOTICE: Nothing to run!") {
            nothing_to_run = true;
        }
    }
    let mut failed = running.difference(&ok).cloned().collect::<Vec<_>>();
    failed.extend(build_failed.iter().map(|b| format!("{b} (build)")));
    if nothing_to_run {
        failed.push(String::from("(nothing to run)"));
    }
    if running.is_empty() && failed.is_empty() {
        failed.push(String::from("(no summary: runcpu did not run anything)"));
    }
    let total = running.union(&build_failed).count();
    let n_failed = running.difference(&ok).count() + build_failed.len();
    Outcome {
        counts: Some(Counts {
            total,
            failed: n_failed,
            skipped: 0,
        }),
        failed,
    }
}

fn spec_name(s: &str) -> Option<String> {
    let mut name = String::new();
    let mut n = 0;
    for c in s.chars() {
        if c.is_ascii_digit() {
            name.push(c);
            n += 1;
        } else {
            break;
        }
    }
    if n == 0 {
        return None;
    }
    for c in s[n..].chars() {
        if c.is_whitespace() {
            return Some(name);
        } else {
            name.push(c);
        }
    }
    None
}

/// `benchmark_runner` di DuckDB (su stderr): l'intestazione "name\trun\ttiming", poi una
/// riga per esecuzione misurata, "<file .benchmark>\t<n>\t<secondi>". La prima esecuzione
/// di ogni benchmark (a freddo) non viene stampata. Il valore è la mediana delle esecuzioni,
/// in ms; il nome è il percorso senza "benchmark/" e ".benchmark" (es. "tpch/sf1/q01").
/// ERROR, TIMEOUT e INCORRECT (risultato diverso da quello atteso) invalidano la misura: un
/// risultato sbagliato in una configurazione protetta è un difetto da vedere, non un valore.
fn duckdb(log: &str) -> Result<Vec<Sample>> {
    let mut runs: Vec<(String, Vec<f64>)> = Vec::new();
    let mut bad = Vec::new();
    for l in log.lines() {
        let f: Vec<&str> = l.split('\t').collect();
        if f.len() != 3 || f[1].parse::<u32>().is_err() {
            continue;
        }
        let name = f[0].strip_prefix("benchmark/").unwrap_or(f[0]);
        let name = name.strip_suffix(".benchmark").unwrap_or(name);
        let secs = match f[2].trim().parse::<f64>() {
            Ok(v) => v,
            Err(_) => {
                bad.push(format!("{name} ({})", f[2].trim()));
                continue;
            }
        };
        match runs.iter_mut().find(|(n, _)| n == name) {
            Some((_, v)) => v.push(secs),
            None => runs.push((name.to_string(), vec![secs])),
        }
    }
    if !bad.is_empty() {
        bail!("duckdb: {}", bad.join(", "));
    }
    if runs.is_empty() {
        bail!("duckdb: no benchmark results");
    }
    Ok(runs
        .into_iter()
        .map(|(name, mut v)| {
            v.sort_by(f64::total_cmp);
            let n = v.len();
            let median = if n % 2 == 1 {
                v[n / 2]
            } else {
                (v[n / 2 - 1] + v[n / 2]) / 2.0
            };
            Sample::new(name, median * 1000.0, "ms", Better::Lower)
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spec_outcomes() {
        let ok = "\
  Running 508.namd_r test base vanilla (1 copy) [2026-11-11 23:43:50]
  Running 519.lbm_r test base vanilla (1 copy) [2026-11-11 23:43:55]
Success: 1x508.namd_r 1x519.lbm_r
";
        let o = FailureParser::Spec.parse(ok);
        assert!(o.failed.is_empty());
        assert_eq!(
            o.counts,
            Some(Counts {
                total: 2,
                failed: 0,
                skipped: 0
            })
        );

        let one_failed = "\
  Running 508.namd_r test base func (1 copy) [2026-11-11 23:43:50]
  Running 519.lbm_r test base func (1 copy) [2026-11-11 23:43:55]
Success: 1x508.namd_r
";
        assert_eq!(FailureParser::Spec.parse(one_failed).failed, ["519.lbm_r"]);

        let not_built = "\
Build errors for intrate: 500.perlbench_r(base; nobuild), 502.gcc_r(base; nobuild)
NOTICE: Nothing to run!  No results will be generated.
";
        let o = FailureParser::Spec.parse(not_built);
        assert_eq!(
            o.failed,
            [
                "500.perlbench_r (build)",
                "502.gcc_r (build)",
                "(nothing to run)"
            ]
        );
    }

    #[test]
    fn catch2_summary_with_skipped() {
        let log = "test cases:    7848 |    7823 passed | 25 failed | 162 skipped\n";
        let o = FailureParser::Catch2.parse(log);
        assert_eq!(
            o.counts,
            Some(Counts {
                total: 7848,
                failed: 25,
                skipped: 162
            })
        );
    }

    #[test]
    fn sqlite_summary() {
        let ok = "0 errors out of 334087 tests in 00:35 on localhost.localdomain Linux 64-bit\n";
        let o = FailureParser::Sqlite.parse(ok);
        assert!(o.failed.is_empty());
        assert_eq!(
            o.counts,
            Some(Counts {
                total: 334087,
                failed: 0,
                skipped: 0
            })
        );

        let interrupted = "00:12 tcl(400/1210) ETC 00:20\n";
        assert_eq!(FailureParser::Sqlite.parse(interrupted).failed.len(), 1);
    }

    #[test]
    fn php_summary() {
        let log = "\
Number of tests : 100                80
Tests skipped   :    20 ( 20.0%) --------
Tests warned    :     0 (  0.0%) (  0.0%)
Tests failed    :     2 (  2.0%) (  2.5%)
Expected fail   :     1 (  1.0%) (  1.3%)
Tests passed    :    77 ( 77.0%) ( 96.3%)
=====================================================================
FAILED TEST SUMMARY
---------------------------------------------------------------------
Bug #1 (something) [Zend/tests/bug1.phpt]
Test foo() with [brackets] in the title [ext/standard/tests/foo.phpt]
=====================================================================
";
        let o = FailureParser::Php.parse(log);
        assert_eq!(
            o.failed,
            ["Zend/tests/bug1.phpt", "ext/standard/tests/foo.phpt"]
        );
        assert_eq!(
            o.counts,
            Some(Counts {
                total: 100,
                failed: 2,
                skipped: 20
            })
        );
    }

    #[test]
    fn tap_pg_regress() {
        let log = "\
# parallel group (2 tests):  boolean char
ok 1         - test_setup                                366 ms
not ok 2     + boolean                                    12 ms
ok 3         + char                                        8 ms
ok 4 - optional # SKIP no feature
not ok 5 - flaky # TODO known issue
";
        let o = FailureParser::Tap.parse(log);
        assert_eq!(o.failed, ["boolean"]);
        assert_eq!(
            o.counts,
            Some(Counts {
                total: 5,
                failed: 1,
                skipped: 1
            })
        );
    }

    #[test]
    fn pg_sections_and_prove() {
        let log = "\
# +++ tap check in src/bin/pgbench +++
t/001_pgbench_with_server.pl .. ok
t/002_pgbench_no_server.pl .... ok
Test Summary Report
-------------------
t/001_pgbench_with_server.pl (Wstat: 0 Tests: 469 Failed: 0)
  TODO passed:   4-6
Files=2, Tests=677,  3 wallclock secs
# +++ tap check in src/bin/psql +++
t/001_basic.pl ........... ok
t/010_tab_completion.pl .. skipped: readline is not supported by this build
t/020_cancel.pl .......... Dubious, test returned 1
Test Summary Report
-------------------
t/020_cancel.pl (Wstat: 256 (exited 1) Tests: 3 Failed: 1)
Files=3, Tests=133,  1 wallclock secs
";
        let o = FailureParser::Pg.parse(log);
        assert_eq!(o.failed, ["src/bin/psql/t/020_cancel.pl"]);
        assert_eq!(
            o.counts,
            Some(Counts {
                total: 810,
                failed: 1,
                skipped: 0
            })
        );
    }

    #[test]
    fn redis_colored() {
        let log = "\
[\x1b[0;32;49mok\x1b[0m]: BITCOUNT against wrong type (0 ms)
[\x1b[0;31;49merr\x1b[0m]: LPOS RANK in tests/unit/type/list.tcl
[\x1b[0;33;49mskip\x1b[0m]: Test requires jemalloc
";
        let o = FailureParser::Redis.parse(log);
        assert_eq!(o.failed, ["LPOS RANK in tests/unit/type/list.tcl"]);
        assert_eq!(
            o.counts,
            Some(Counts {
                total: 3,
                failed: 1,
                skipped: 1
            })
        );
    }

    #[test]
    fn wrk_ok() {
        let log = "Running 10s test\n  2 threads and 64 connections\nRequests/sec:  51234.50\nTransfer/sec: 41.2MB\n";
        assert_eq!(wrk(log).unwrap()[0].value, 51234.5);
        assert!(
            wrk("Socket errors: connect 0, read 3, write 0, timeout 0\nRequests/sec: 1\n").is_err()
        );
    }

    #[test]
    fn redis_ok() {
        let log = "\"test\",\"rps\",\"avg_latency_ms\",\"min_latency_ms\",\"p50_latency_ms\",\"p95_latency_ms\",\"p99_latency_ms\",\"max_latency_ms\"\n\"SET\",\"98231.43\",\"0.271\",\"0.080\",\"0.263\",\"0.375\",\"0.471\",\"1.231\"\n\"LRANGE_100 (first 100 elements)\",\"40000.00\",\"1.0\",\"0.5\",\"0.9\",\"1.2\",\"1.5\",\"3.0\"\n";
        let s = redis_benchmark(log).unwrap();
        assert_eq!(s.len(), 6);
        assert_eq!(s[0].metric, "SET.rps");
        assert_eq!(s[5].metric, "LRANGE_100.p99");
    }

    #[test]
    fn spec_selected() {
        let csv = "valid,0\n\n\"Full Results Table\"\n\nBenchmark,\"Base # Copies\",\"Est. Base Run Time\",\"Est. Base Rate\",\"Base Selected\",\"Base Status\",\"Peak # Copies\",\"Est. Peak Run Time\",\"Est. Peak Rate\",\"Peak Selected\",\"Peak Status\",Description\n508.namd_r,1,99.0,--,0,S,,,,,,\"ref iteration #1\"\n\n\"Selected Results Table\"\n\nBenchmark,\"Base # Copies\",\"Est. Base Run Time\",\"Est. Base Rate\",\"Base Selected\",\"Base Status\",\"Peak # Copies\",\"Est. Peak Run Time\",\"Est. Peak Rate\",\"Peak Selected\",\"Peak Status\",Description\n503.bwaves_r,,,,,NR,,,,,NR\n508.namd_r,1,1.473951,--,1,S,,,,,NR,\"SelectedIteration (base #1; peak NR)\"\n519.lbm_r,1,0.770007,--,1,S,,,,,NR,\"SelectedIteration (base #1; peak NR)\"\n\n\"SPECrate2017_fp_base\",--\n";
        let s = spec_csv(csv).unwrap();
        assert_eq!(s.len(), 2);
        assert_eq!((s[0].metric.as_str(), s[0].value), ("508.namd_r", 1.473951));
        let ve = csv.replace(
            "519.lbm_r,1,0.770007,--,1,S",
            "519.lbm_r,1,0.770007,--,1,VE",
        );
        assert!(spec_csv(&ve).is_err());
    }

    #[test]
    fn pgbench_ok() {
        let log = "transaction type: <builtin: select only>\nscaling factor: 10\nnumber of clients: 8\nnumber of transactions actually processed: 1234567\nnumber of failed transactions: 0 (0.000%)\nlatency average = 0.194 ms\ninitial connection time = 9.871 ms\ntps = 41152.233041 (without initial connection time)\n";
        let s = pgbench(log).unwrap();
        assert_eq!((s[0].metric.as_str(), s[0].value), ("tps", 41152.233041));
        assert_eq!((s[1].metric.as_str(), s[1].value), ("latency", 0.194));
        let failed = log.replace(
            "failed transactions: 0 (0.000%)",
            "failed transactions: 3 (0.001%)",
        );
        assert!(pgbench(&failed).is_err());
    }

    #[test]
    fn cpython_counts_tests() {
        let log = "\
== Tests result: FAILURE ==

2 tests failed:
    test_faulthandler test_sys

Total duration: 1 min 30 sec
Total tests: run=44,516 failures=3 skipped=2,084
Total test files: run=538/538 failed=2 skipped=77
Result: FAILURE
";
        let o = FailureParser::Cpython.parse(log);
        assert_eq!(o.failed, ["test_faulthandler", "test_sys"]);
        assert_eq!(
            o.counts,
            Some(Counts {
                total: 44516,
                failed: 3,
                skipped: 2084
            })
        );
        // un file in crash senza risultati di unittest: almeno un fallito per file
        let crash = log.replace("failures=3 ", "");
        assert_eq!(
            FailureParser::Cpython.parse(&crash).counts.unwrap().failed,
            2
        );
    }

    #[test]
    fn prove_verbose_counts_leaves() {
        // formato di make test V=1 in OpenSSL: sottotest annidati, riga riassuntiva del padre
        let log = "\
90-test_async.t ..
1..2
    # Subtest: ../../test/asynctest
    1..3
    ok 1 - test_async_init_thread
    not ok 2 - test_async_start_job
    ok 3 - test_async_wait # skip no threads
not ok 1 - running asynctest
ok 2 - plain check
05-test_bf.t ..
1..1
ok 1 - running bftest
Test Summary Report
-------------------
90-test_async.t (Wstat: 256 (exited 1) Tests: 2 Failed: 1)
Files=2, Tests=3,  1 wallclock secs
";
        let o = FailureParser::Prove.parse(log);
        assert_eq!(o.failed, ["90-test_async.t"]);
        assert_eq!(
            o.counts,
            Some(Counts {
                total: 5,
                failed: 1,
                skipped: 1
            })
        );
    }

    #[test]
    fn duckdb_runner() {
        let log = "Starting benchmark run.\nname\trun\ttiming\n\
benchmark/tpch/sf1/q01.benchmark\t1\t0.120000\n\
benchmark/tpch/sf1/q01.benchmark\t2\t0.100000\n\
benchmark/tpch/sf1/q01.benchmark\t3\t0.110000\n\
benchmark/tpch/sf1/q02.benchmark\t1\t0.030000\n\
benchmark/tpch/sf1/q02.benchmark\t2\t0.040000\n";
        let s = duckdb(log).unwrap();
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].metric, "tpch/sf1/q01");
        assert!((s[0].value - 110.0).abs() < 1e-9);
        assert!((s[1].value - 35.0).abs() < 1e-9);
        let bad = log.to_string()
            + "benchmark/tpch/sf1/q03.benchmark\t1\tINCORRECT\nINCORRECT RESULT: ...\n";
        assert!(
            duckdb(&bad)
                .unwrap_err()
                .to_string()
                .contains("tpch/sf1/q03 (INCORRECT)")
        );
    }
}
