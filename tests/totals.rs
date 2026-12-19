//! Kör binären på den här maskinen och kollar att tabellen går ihop: att
//! sessionerna summerar till totalen, och att totalen stämmer med maskinens
//! använda RAM, swap, CPU och IO längst ner. Det är det löfte [machine]-raderna
//! ger, och det som bröts när cache räknade med Shmem.

use std::process::Command;

const GB: f64 = 1024.0 * 1024.0 * 1024.0;

struct Table {
    /// Sessionsrader, "… N more sessions" inräknad: total, RAM, swap, CPU, IO.
    sessions: Vec<[f64; 5]>,
    total: [f64; 5],
    machine_rows: Vec<(String, [f64; 5])>,
    /// Sammanfattningen: namn -> (used, total).
    summary: Vec<(String, f64, f64)>,
    mem_total: f64,
}

fn run(args: &[&str]) -> Table {
    let out = Command::new(env!("CARGO_BIN_EXE_hogs"))
        .args(args)
        .env("NO_COLOR", "1")
        .output()
        .expect("running the binary");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    parse(&String::from_utf8(out.stdout).unwrap())
}

/// Värdena står i fasta kolumner om nio tecken efter "procs".
fn parse(text: &str) -> Table {
    let lines: Vec<Vec<char>> = text.lines().map(|l| l.chars().collect()).collect();
    let header: String = lines[0].iter().collect();
    let start = header.find("procs").expect("header") + "procs".len();
    let col = |l: &[char], i: usize| -> String {
        let from = (start + i * 10).min(l.len());
        let to = (start + (i + 1) * 10).min(l.len());
        l[from..to].iter().collect::<String>().trim().to_string()
    };
    let vals = |l: &[char]| -> [f64; 5] { std::array::from_fn(|i| value(&col(l, i))) };

    let mut t = Table {
        sessions: Vec::new(),
        total: [0.0; 5],
        machine_rows: Vec::new(),
        summary: Vec::new(),
        mem_total: 0.0,
    };
    let mut in_summary = false;
    let mut machine = false;
    for l in &lines[1..] {
        let s: String = l.iter().collect();
        if s.trim().is_empty() || s.starts_with('─') || s.starts_with('(') {
            continue;
        }
        if s.trim_start().starts_with("used") {
            in_summary = true;
            continue;
        }
        if in_summary {
            let name = s[..s.find("  ").unwrap()].to_string();
            // Kolumnerna: "", used, total, available, %.
            let (used, total) = (value(&col(l, 1)), value(&col(l, 2)));
            if name == "RAM" {
                t.mem_total = total;
            }
            t.summary.push((name, used, total));
        } else if s.starts_with("total") {
            t.total = vals(l);
        } else if !s.starts_with(' ') {
            machine = s.starts_with("[machine]");
            t.sessions.push(vals(l));
        } else if machine {
            t.machine_rows.push((
                s.trim_start()[..s.trim_start().find("  ").unwrap()].to_string(),
                vals(l),
            ));
        }
    }
    t
}

/// "3.6 GB" -> byte, "25.8%" -> 25.8, "2 MB/s" -> byte per sekund, "–" -> 0.
fn value(v: &str) -> f64 {
    let v = v.trim_end_matches("/s");
    if v.is_empty() || v == "–" {
        return 0.0;
    }
    if let Some(p) = v.strip_suffix('%') {
        return p.parse().unwrap();
    }
    let (n, unit) = v.split_once(' ').unwrap_or((v, "B"));
    let mult = match unit {
        "B" => 1.0,
        "kB" => 1024.0,
        "MB" => 1024.0 * 1024.0,
        "GB" => GB,
        "TB" => GB * 1024.0,
        u => panic!("unknown unit {u} in {v}"),
    };
    n.parse::<f64>().unwrap() * mult
}

fn summary(t: &Table, prefix: &str) -> (f64, f64) {
    t.summary
        .iter()
        .filter(|(n, _, _)| n.starts_with(prefix))
        .fold((0.0, 0.0), |(u, s), (_, used, size)| (u + used, s + size))
}

fn close(what: &str, got: f64, want: f64, slack: f64) {
    assert!(
        (got - want).abs() <= slack,
        "{what}: {got:.2} vs {want:.2}, more than {slack:.2} apart"
    );
}

fn check(t: &Table) {
    assert!(t.mem_total > 0.0, "no RAM row");
    // Varje visat värde är avrundat; tillåt en halv sista siffra per rad.
    let rows = t.sessions.len() as f64;
    for (i, name) in ["total", "RAM", "swap", "CPU", "IO"].iter().enumerate() {
        let sum: f64 = t.sessions.iter().map(|s| s[i]).sum();
        let slack = rows * if i == 3 { 0.1 } else { 0.06 * GB } + t.total[i] * 0.01;
        close(&format!("sessions' {name}"), sum, t.total[i], slack);
    }

    let (ram_used, _) = summary(t, "RAM");
    close(
        "total RAM vs RAM used",
        t.total[1],
        ram_used,
        t.mem_total * 0.03,
    );

    let (swap_used, swap_size) = summary(t, "swap");
    close(
        "total swap vs swap used",
        t.total[2],
        swap_used,
        0.1 * GB + swap_size * 0.01,
    );

    // Tabellen och /proc/stat läses inte i exakt samma ögonblick.
    let (cpu_used, cpu_size) = summary(t, "CPU");
    close(
        "total CPU vs CPU used",
        t.total[3],
        cpu_used,
        cpu_size * 0.1,
    );

    // Det som inte förklaras ska vara litet. [other swap] kan vara stort med
    // rätta (utswappat delat minne), så det lämnas.
    for (name, v) in &t.machine_rows {
        if name == "[other RAM]" {
            assert!(
                v[1] < t.mem_total * 0.05,
                "[other RAM] is {:.1} GB",
                v[1] / GB
            );
        }
    }
}

#[test]
fn totals_add_up_to_the_machine() {
    check(&run(&[]));
}

#[test]
fn totals_add_up_with_every_row_shown() {
    check(&run(&["--all"]));
}
