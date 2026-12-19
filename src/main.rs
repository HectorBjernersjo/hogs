//! hogs — vad äter min maskin, per tmux-session.
//!
//! Grupperar alla processer per tmux-session (sessioner sorterade på total
//! förbrukning), och inom varje session per processtyp. Containrar,
//! maskiner och Kubernetes utanför tmux samlas i en egen hink, en rad per
//! container eller kluster (se containers.rs), och VM:ar i en till, en rad
//! per VM med namnet ur qemus `-name`. Övriga processer hamnar i
//! en hink för allt utanför tmux. Default beskärs outputen till det som
//! faktiskt förklarar förbrukningen; `--all` visar allt.
//!
//! Varje rad visar minne, CPU och disk-IO. Sortering och stapel följer ett
//! av måtten, minne (default), CPU (`--cpu`) eller IO (`--io`), men en rad
//! visas om den är stor i något av dem.
//!
//! Minne: RAM + swap, eftersom båda frigörs när processen dör. RAM är PSS
//! och swap SwapPss ur /proc/<pid>/smaps_rollup när det går att läsa (delade
//! sidor räknas proportionellt, så summorna går ihop), annars VmRSS/VmSwap.
//! zram och zswap visas som egna rader: det komprimerade innehållet ligger i
//! RAM men tillhör ingen process. Samma sidor syns alltså två gånger,
//! okomprimerat som processens swap och komprimerat som zram/zswaps RAM.
//!
//! Allt som inte är en process hamnar under [machine]: tmpfs, zram, zswap,
//! kernelns minne och [other RAM/swap/CPU/IO] för resten. Totalraden blir då
//! samma som maskinens använda RAM, swap, CPU och IO, och en stor
//! [other]-rad visar att något inte går ihop.
//!
//! CPU: utime+stime ur /proc/<pid>/stat, avläst före och efter att minnet
//! läses, minst en sekund emellan. Barn som dör under fönstret räknas på
//! föräldern genom dess cutime+cstime. Den dyra minnesläsningen ryms alltså i
//! mätfönstret och kostar ingen extra tid. Visas i procent av en kärna, så
//! 400 % är fyra fulla kärnor. hogs eget arbete räknas inte.
//!
//! IO: read_bytes + write_bytes ur /proc/<pid>/io under samma fönster, i
//! byte per sekund. Det är disk-IO, inte läsningar ur page cache. Skrivning
//! räknas när processen smutsar sidan, även om disken skriver den senare.
//! Bara egna processer går att läsa; containrar räknas ur cgroupens io.stat.
//! Det de fysiska diskarna gjort som ingen process står för (andra
//! användares processer, swap, filsystemets egna skrivningar, sena
//! writebacks) blir raden [other IO], så totalen stämmer med diskarna.
//! Trycket (PSI ur /proc/pressure) mäts också över fönstret: hur stor del
//! av tiden något fick vänta på CPU, minne eller IO.
//!
//! Sessionstillhörighet: förälderkedjan upp till en tmux-pane-pid. Faller
//! tillbaka på TMUX_PANE i processens environ — det fångar föräldralösa
//! daemons (t.ex. MSBuild-noder med PPID 1) som annars ser sessionslösa ut.

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::io::IsTerminal;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

mod containers;

thread_local! {
    /// En hel bild, så att --watch kan skriva den i ett svep.
    static FRAME: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

/// En rad till bilden.
macro_rules! out {
    ($($arg:tt)*) => {{
        use std::fmt::Write;
        FRAME.with(|f| writeln!(f.borrow_mut(), $($arg)*).expect("writing to a String"));
    }};
}

fn take_frame() -> String {
    FRAME.with(|f| std::mem::take(&mut *f.borrow_mut()))
}

/// Avslutar tyst när läsaren stängt pipen (`hogs | head`) i stället för att
/// panika.
fn emit(s: &str) {
    use std::io::Write;
    let mut stdout = std::io::stdout().lock();
    if let Err(e) = stdout.write_all(s.as_bytes()).and_then(|_| stdout.flush()) {
        if e.kind() == std::io::ErrorKind::BrokenPipe {
            std::process::exit(0);
        }
        panic!("could not write to stdout: {e}");
    }
}

/// Terminalens höjd, om stdin är en terminal.
fn terminal_rows() -> Option<usize> {
    let out = Command::new("stty")
        .arg("size")
        .stdin(std::process::Stdio::inherit())
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

const OUTSIDE: &str = "[outside tmux]";
const CONTAINERS: &str = "[containers]";
const VMS: &str = "[VMs]";
// Det som inte är en process: kernelns eget minne, komprimerad swap, tmpfs
// och det ingen rad står för.
const MACHINE: &str = "[machine]";
const ZRAM: &str = "[zram]";
const ZSWAP: &str = "[zswap]";
const TMPFS: &str = "[tmpfs]";
const KERNEL: &str = "[kernel]";
const OTHER_RAM: &str = "[other RAM]";
const OTHER_SWAP: &str = "[other swap]";
const OTHER_CPU: &str = "[other CPU]";
const INTERRUPTS: &str = "[interrupts]";
const GPU: &str = "[GPU]";
const OTHER_IO: &str = "[other IO]";
const BAR_WIDTH: usize = 20;
// Längre namn kortas, så att ett långt klusternamn inte breddar hela tabellen.
const NAME_MAX: usize = 40;
// Rader visas vid >= 1 % av sessionens förbrukning; sessioner vid >= 2 % av
// totalen — en session ska förtjäna sin plats mer än en enskild rad.
const ROW_MIN_PERCENT: u64 = 1;
const SESSION_MIN_PERCENT: u64 = 2;
// CPU under 2 % av en kärna är brus och tar inte en egen rad.
const CPU_FLOOR: u64 = 200;
// IO under 1 MB/s likaså.
const IO_FLOOR: u64 = 1 << 20;
const CPU_SAMPLE: Duration = Duration::from_secs(1);
// Linux-default; libc::sysconf(_SC_CLK_TCK) hade varit rätt men kostar ett beroende.
const CLK_TCK: u64 = 100;

/// Det som sorteras och ritas som stapel.
#[derive(Clone, Copy, PartialEq)]
enum Metric {
    Mem,
    Cpu,
    Io,
}

impl Metric {
    const ALL: [Metric; 3] = [Metric::Mem, Metric::Cpu, Metric::Io];

    /// Minsta värde som kan ge en egen rad.
    fn floor(self) -> u64 {
        match self {
            Metric::Mem => 1,
            Metric::Cpu => CPU_FLOOR,
            Metric::Io => IO_FLOOR,
        }
    }
}

struct Proc {
    pid: u32,
    ppid: u32,
    name: String,
    ram: u64,  // bytes
    swap: u64, // bytes
    pss: bool,
    // Den del av ram som är filer respektive delat minne (tmpfs, memfd).
    // Behövs för att inte räkna samma sidor som både process och cache.
    file: u64,
    shmem: u64,
    cpu: u64,                      // hundradels procent av en kärna, under mätfönstret
    read: u64,                     // byte per sekund från disk, under mätfönstret
    write: u64,                    // byte per sekund till disk
    tmux_pane_env: Option<String>, // "%194"
    cgroup: Option<String>,
    vm: Option<String>, // qemus -name
}

#[derive(Clone, Copy, Default)]
struct Usage {
    ram: u64,   // bytes
    swap: u64,  // bytes
    cpu: u64,   // hundradels procent av en kärna
    read: u64,  // byte per sekund från disk
    write: u64, // byte per sekund till disk
}

impl Usage {
    fn add(&mut self, o: &Usage) {
        self.ram += o.ram;
        self.swap += o.swap;
        self.cpu += o.cpu;
        self.read += o.read;
        self.write += o.write;
    }

    fn mem(&self) -> u64 {
        self.ram + self.swap
    }

    fn io(&self) -> u64 {
        self.read + self.write
    }

    fn get(&self, m: Metric) -> u64 {
        match m {
            Metric::Mem => self.mem(),
            Metric::Cpu => self.cpu,
            Metric::Io => self.io(),
        }
    }

    /// Sorteringsnyckel: måttet, och vid lika minne (eller CPU för minne).
    fn rank(&self, m: Metric) -> (u64, u64) {
        match m {
            Metric::Mem => (self.mem(), self.cpu),
            Metric::Cpu => (self.cpu, self.mem()),
            Metric::Io => (self.io(), self.mem()),
        }
    }
}

struct Row {
    name: String,
    count: u32,
    usage: Usage,
}

struct Session {
    name: String,
    rows: Vec<Row>,
    total: Usage,
}

fn sum<'a>(it: impl Iterator<Item = &'a Usage>) -> Usage {
    let mut u = Usage::default();
    it.for_each(|x| u.add(x));
    u
}

#[derive(Clone, Copy)]
struct Paint {
    on: bool,
}

impl Paint {
    const BOLD: &'static str = "1";
    const DIM: &'static str = "2";
    const RED: &'static str = "31";
    const GREEN: &'static str = "32";
    const YELLOW: &'static str = "33";
    const BLUE: &'static str = "34";
    const MAGENTA: &'static str = "35";
    const CYAN: &'static str = "36";

    fn w(self, code: &str, s: &str) -> String {
        if self.on && !s.is_empty() {
            format!("\x1b[{code}m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }
}

const WATCH_EVERY: Duration = Duration::from_secs(2);

fn main() {
    let mut all = false;
    let mut watch = false;
    let mut sort = Metric::Mem;
    for a in env::args().skip(1) {
        match a.as_str() {
            "-a" | "--all" => all = true,
            "-w" | "--watch" => watch = true,
            "-c" | "--cpu" => sort = Metric::Cpu,
            "-m" | "--mem" => sort = Metric::Mem,
            "-i" | "--io" => sort = Metric::Io,
            "-h" | "--help" => {
                println!(
                    "hogs [--mem|--cpu|--io] [--all] [--watch]\n  memory (RAM + swap), CPU and disk IO per tmux session; CPU and IO are sampled for at least one second\n  containers, VMs and Kubernetes outside tmux get one row per container, VM or cluster\n  --mem    sort by memory (default)\n  --cpu    sort by CPU\n  --io     sort by disk IO (read + write)\n  --all    show every row and session\n  --watch  redraw every two seconds until Ctrl-C"
                );
                return;
            }
            _ => {
                eprintln!("unknown flag: {a}");
                std::process::exit(2);
            }
        }
    }
    let paint = Paint {
        on: std::io::stdout().is_terminal() && env::var_os("NO_COLOR").is_none(),
    };
    if !watch {
        report(all, sort, paint);
        emit(&take_frame());
        return;
    }
    loop {
        let began = Instant::now();
        report(all, sort, paint);
        let frame = take_frame();
        // Det största står längst ner, så det är toppen som får ge vika.
        let lines: Vec<&str> = frame.lines().collect();
        let keep = terminal_rows().map_or(lines.len(), |r| r.saturating_sub(1));
        let shown = &lines[lines.len().saturating_sub(keep)..];
        // Till hemläget och skriv över rad för rad: inget flimmer.
        let mut screen = String::from("\x1b[H");
        for l in shown {
            screen += l;
            screen += "\x1b[K\n";
        }
        screen += "\x1b[J";
        emit(&screen);
        if let Some(rest) = WATCH_EVERY.checked_sub(began.elapsed()) {
            thread::sleep(rest);
        }
    }
}

/// En bild: mät, gruppera och skriv tabellen med out!.
fn report(all: bool, sort: Metric, paint: Paint) {
    let start = Start::take();
    let mut procs = read_procs();
    let sample = start.finish(&mut procs);
    let (pane_pid_to_session, pane_id_to_session) = tmux_panes();
    let ppid: HashMap<u32, u32> = procs.iter().map(|p| (p.pid, p.ppid)).collect();

    // session -> processtyp -> (antal, förbrukning)
    let mut by_session: HashMap<String, HashMap<String, (u32, Usage)>> = HashMap::new();
    let mut containers = containers::Collector::default();
    let mut any_rss_fallback = false;
    for p in &procs {
        let usage = Usage {
            ram: p.ram,
            swap: p.swap,
            cpu: p.cpu,
            read: p.read,
            write: p.write,
        };
        // En egen cgroup (libvirt) går före qemus namn: den räknas exakt.
        let member = p
            .cgroup
            .as_deref()
            .and_then(containers::classify)
            .or_else(|| {
                let name = p.vm.clone()?;
                Some(containers::vm(p.cgroup.as_deref(), name))
            });
        if usage.mem() == 0 && usage.cpu == 0 && usage.io() == 0 {
            // Kärntrådar, sovande processer m.m. En sovande pod ska ändå
            // räknas i sitt klusters antal pods.
            if let Some(m) = member {
                containers.seen(m);
            }
            continue;
        }
        // tmux vinner över containern: kör tmux själv i en container
        // (distrobox, toolbox) ska sessionerna ändå synas som sessioner.
        let session = match (
            session_of(p, &ppid, &pane_pid_to_session, &pane_id_to_session),
            member,
        ) {
            (Some(s), m) => {
                if let Some(m) = m {
                    containers.mark_in_tmux(m);
                }
                s
            }
            (None, Some(m)) => {
                containers.add(m, &usage, p.pss);
                continue;
            }
            (None, None) => OUTSIDE.to_string(),
        };
        // Kärntrådar har ingen smaps_rollup men heller inget minne.
        any_rss_fallback |= !p.pss && usage.mem() > 0;
        // Flera VM:ar i samma session ska gå att skilja åt.
        let row = match &p.vm {
            Some(vm) => format!("qemu {vm}"),
            None => p.name.clone(),
        };
        let e = by_session
            .entry(session)
            .or_default()
            .entry(row)
            .or_default();
        e.0 += 1;
        e.1.add(&usage);
    }
    let (groups, groups_rss) = containers.groups(&sample.cgroups);
    any_rss_fallback |= groups_rss;
    for g in groups {
        let bucket = if g.vm { VMS } else { CONTAINERS };
        by_session
            .entry(bucket.to_string())
            .or_default()
            .insert(g.name, (g.procs, g.usage));
    }
    let attributed = sum(by_session
        .values()
        .flat_map(|types| types.values().map(|(_, u)| u)));
    let swaps = read_swaps();
    let zswap = read_zswap();
    let mut kernel_row = |name: &str, usage: Usage| {
        by_session
            .entry(MACHINE.to_string())
            .or_default()
            .insert(name.to_string(), (0, usage));
    };
    let ram = |ram| Usage {
        ram,
        ..Default::default()
    };
    let zram: Vec<&SwapDev> = swaps.iter().filter(|d| d.zram_ram.is_some()).collect();
    let zram_ram: u64 = zram.iter().filter_map(|d| d.zram_ram).sum();
    if !zram.is_empty() {
        kernel_row(ZRAM, ram(zram_ram));
    }
    let zswap_ram = zswap.as_ref().map_or(0, |z| z.ram);
    if zswap_ram > 0 {
        kernel_row(ZSWAP, ram(zswap_ram));
    }

    // Raderna ska tillsammans bli det maskinen använder, så att totalen går
    // att jämföra med RAM- och swap-raderna. Det som återstår blir [other
    // RAM] och [other swap].
    let mem = Mem::read();
    let mapped_file: u64 = procs.iter().map(|p| p.file).sum();
    let mapped_shmem: u64 = procs.iter().map(|p| p.shmem).sum();
    // tmpfs-sidor ligger antingen i RAM eller i swap. De i RAM är delat
    // minne som ingen process har mappat.
    let tmpfs_total = tmpfs_used();
    let tmpfs_ram = tmpfs_total.min(mem.shmem.saturating_sub(mapped_shmem));
    let tmpfs_swap = tmpfs_total - tmpfs_ram;
    if tmpfs_total > 0 {
        kernel_row(
            TMPFS,
            Usage {
                ram: tmpfs_ram,
                swap: tmpfs_swap,
                ..Default::default()
            },
        );
    }
    // Page cache och swap cache som ingen process mappar; resten av cachen
    // står redan i processernas PSS.
    let cache = mem.cache.saturating_sub(mapped_file);
    let used = mem.total.saturating_sub(mem.free + cache);
    if mem.kernel > 0 {
        kernel_row(KERNEL, ram(mem.kernel));
    }
    let gpu = gpu_ram();
    if gpu > 0 {
        kernel_row(GPU, ram(gpu));
    }
    // Negativt när rader räknat samma minne flera gånger (RSS i stället för
    // PSS); det sägs under totalen.
    let rows_ram = attributed.ram + tmpfs_ram + zram_ram + zswap_ram + mem.kernel + gpu;
    let other_ram = used as i64 - rows_ram as i64;
    if other_ram > 0 {
        kernel_row(OTHER_RAM, ram(other_ram as u64));
    }
    // Utswappat delat minne (VM:ars RAM, tmpfs utanför mounts) syns inte i
    // någon process SwapPss eller VmSwap.
    let swap_used: u64 = swaps.iter().map(|d| d.used).sum();
    let other = Usage {
        swap: swap_used.saturating_sub(attributed.swap + tmpfs_swap),
        ..Default::default()
    };
    if other.swap > 0 {
        kernel_row(OTHER_SWAP, other);
    }
    let interrupts = Usage {
        cpu: sample.interrupts.unwrap_or(0),
        ..Default::default()
    };
    if interrupts.cpu > 0 {
        kernel_row(INTERRUPTS, interrupts);
    }
    // Döda processer vars förälder också dog, steal och mätfel.
    let other = Usage {
        cpu: sample
            .machine
            .map_or(0, |m| m.saturating_sub(attributed.cpu + interrupts.cpu)),
        ..Default::default()
    };
    if other.cpu > 0 {
        kernel_row(OTHER_CPU, other);
    }
    let disk = sample.disk_total();
    let other = Usage {
        read: disk.read.saturating_sub(attributed.read),
        write: disk.write.saturating_sub(attributed.write),
        ..Default::default()
    };
    if other.io() > 0 {
        kernel_row(OTHER_IO, other);
    }

    let mut sessions: Vec<Session> = by_session
        .into_iter()
        .map(|(name, types)| {
            let mut rows: Vec<Row> = types
                .into_iter()
                .map(|(name, (count, usage))| Row { name, count, usage })
                .collect();
            rows.sort_by(|a, b| b.usage.rank(sort).cmp(&a.usage.rank(sort)));
            let total = sum(rows.iter().map(|r| &r.usage));
            Session { name, rows, total }
        })
        .collect();
    sessions.sort_by(|a, b| b.total.rank(sort).cmp(&a.total.rank(sort)));
    let grand = sum(sessions.iter().map(|s| &s.total));

    // Sessioner under gränsen i båda måtten kollapsar till en samlingsrad.
    let n_show = show_first(&mut sessions, |i, s| {
        all || i == 0
            || Metric::ALL
                .iter()
                .any(|&m| notable(m, &s.total, &grand, SESSION_MIN_PERCENT))
    });
    // En rad visas om den är stor i ett mått där sessionen själv är stor.
    // Annars skulle en session som bara syns för sin CPU visa varje liten
    // process, eftersom de alla är stora jämfört med sessionens lilla minne.
    let visible: Vec<usize> = sessions[..n_show]
        .iter_mut()
        .map(|s| {
            let ms: Vec<Metric> = Metric::ALL
                .into_iter()
                .filter(|&m| notable(m, &s.total, &grand, SESSION_MIN_PERCENT))
                .collect();
            let total = &s.total;
            show_first(&mut s.rows, |i, r| {
                all || i == 0
                    || ms
                        .iter()
                        .any(|&m| notable(m, &r.usage, total, ROW_MIN_PERCENT))
            })
        })
        .collect();

    let sys = system_rows(&mem, cache, &swaps, zswap.as_ref(), &sample);
    // Processnamn indenteras två steg under sessionen; alla tabeller delar kolumner.
    let name_w = sessions[..n_show]
        .iter()
        .zip(&visible)
        .flat_map(|(s, &k)| {
            std::iter::once(s.name.chars().count())
                .chain(s.rows[..k].iter().map(|r| r.name.chars().count() + 2))
        })
        .chain(sys.iter().map(|r| r.name.chars().count()))
        .max()
        .unwrap_or(0)
        .clamp(22, NAME_MAX);
    let t = Table {
        sort,
        name_w,
        grand: grand.get(sort),
        paint,
    };
    let procs_in = |rows: &[Row]| rows.iter().map(|r| r.count).sum::<u32>();

    // Stigande ordning: det största hamnar längst ner, närmast prompten.
    t.header();
    if n_show < sessions.len() {
        let rest = &sessions[n_show..];
        t.row(
            &format!("… {} more sessions", rest.len()),
            rest.iter().map(|s| procs_in(&s.rows)).sum(),
            &sum(rest.iter().map(|s| &s.total)),
            Style::Dim,
        );
    }
    for (s, &k) in sessions[..n_show].iter().zip(&visible).rev() {
        out!();
        t.row(&s.name, procs_in(&s.rows), &s.total, Style::Head);
        // Rader fallande: sessionens största process direkt under rubriken.
        for r in &s.rows[..k] {
            t.row(&format!("  {}", r.name), r.count, &r.usage, Style::Normal);
        }
        if k < s.rows.len() {
            let rest = &s.rows[k..];
            // Processrader är processtyper; container- och VM-rader är redan en per enhet.
            let what = if s.name == CONTAINERS || s.name == VMS || s.name == MACHINE {
                "more"
            } else {
                "more types"
            };
            t.row(
                &format!("  … {} {what}", rest.len()),
                procs_in(rest),
                &sum(rest.iter().map(|r| &r.usage)),
                Style::Dim,
            );
        }
    }
    t.rule();
    t.row(
        "total",
        sessions.iter().map(|s| procs_in(&s.rows)).sum(),
        &grand,
        Style::Total,
    );
    if any_rss_fallback {
        out!(
            "{}",
            paint.w(
                Paint::DIM,
                if running_as_root() {
                    "(some processes could not be read as PSS; RSS/VmSwap used instead, may overcount shared memory)"
                } else {
                    "(other users' processes could not be read as PSS; RSS/VmSwap used instead, may overcount shared memory. sudo gives exact numbers)"
                },
            )
        );
    }
    // Avrundning och mätfel ska inte larma; dubbelräkning över 2 % av RAM ska.
    if -other_ram * 50 > mem.total as i64 {
        out!(
            "{}",
            paint.w(
                Paint::YELLOW,
                &format!(
                    "rows add up to {} more RAM than is in use: shared memory counted more than once",
                    human(-other_ram as u64)
                ),
            )
        );
    }

    out!();
    t.system(&sys);
}

const VAL_W: usize = 9;

#[derive(Clone, Copy, PartialEq)]
enum Style {
    Head,
    Total, // som Head, men utan andel: den är alltid 100 %
    Normal,
    Dim,
}

/// Kolumnerna: namn, antal processer, summa, RAM, swap, CPU och en stapel
/// för sorteringsmåttets andel av totalen.
struct Table {
    sort: Metric,
    name_w: usize,
    grand: u64, // sorteringsmåttets total, stapelns skala
    paint: Paint,
}

const N_VALS: usize = 5;

impl Table {
    fn text(&self, name: &str, count: &str, vals: &[String]) -> String {
        let name = shorten(name, self.name_w);
        let mut s = format!("{name:<w$} {count:>5}", w = self.name_w);
        for v in vals {
            s += &format!(" {v:>VAL_W$}");
        }
        s
    }

    fn header(&self) {
        let legend = match self.sort {
            Metric::Mem => format!(
                "{} RAM  {} swap",
                self.paint.w(Paint::CYAN, "█"),
                self.paint.w(Paint::MAGENTA, "▓")
            ),
            Metric::Cpu => format!("{} CPU", self.paint.w(Paint::BLUE, "█")),
            Metric::Io => format!(
                "{} read  {} write",
                self.paint.w(Paint::GREEN, "█"),
                self.paint.w(Paint::YELLOW, "▓")
            ),
        };
        let cols = ["total", "RAM", "swap", "CPU", "IO"].map(String::from);
        let head = format!(
            "{}  {legend}",
            self.paint.w(Paint::DIM, &self.text("", "procs", &cols))
        );
        out!("{}", head.trim_end());
    }

    fn rule(&self) {
        let w = self.name_w + 6 + N_VALS * (VAL_W + 1) + 2 + BAR_WIDTH;
        out!("{}", self.paint.w(Paint::DIM, &"─".repeat(w)));
    }

    /// count 0 lämnar antal tomt, t.ex. för zram som inte är en process.
    fn row(&self, name: &str, count: u32, u: &Usage, style: Style) {
        let count = if count == 0 {
            String::new()
        } else {
            count.to_string()
        };
        let or_dash = |v: u64, f: fn(u64) -> String| if v == 0 { "–".to_string() } else { f(v) };
        let vals = [
            or_dash(u.mem(), human),
            or_dash(u.ram, human),
            or_dash(u.swap, human),
            or_dash(u.cpu, cpu),
            or_dash(u.io(), io_rate),
        ];
        let text = self.text(name, &count, &vals);
        let text = match style {
            Style::Head | Style::Total => self.paint.w(Paint::BOLD, &text),
            Style::Normal => text,
            Style::Dim => self.paint.w(Paint::DIM, &text),
        };
        out!(
            "{}",
            format!("{text}  {}", self.share_bar(u, style)).trim_end()
        );
    }

    /// Sorteringsmåttets andel av totalen; för minne uppdelad i RAM och swap,
    /// för IO i läsning och skrivning.
    /// Samma skala på alla rader, så staplarna går att jämföra mellan
    /// sessioner. Räknas i åttondelar av ett tecken, så även en procent syns;
    /// RAM-delen avrundas till hela tecken.
    fn share_bar(&self, u: &Usage, style: Style) -> String {
        const PARTIAL: [&str; 8] = ["", "▏", "▎", "▍", "▌", "▋", "▊", "▉"];
        let eighths = |v: u64| {
            if self.grand == 0 {
                return 0;
            }
            let w = BAR_WIDTH as u128 * 8;
            ((v as u128 * w + self.grand as u128 / 2) / self.grand as u128) as usize
        };
        let total = eighths(u.get(self.sort)).min(BAR_WIDTH * 8);
        let head = match self.sort {
            Metric::Mem => (eighths(u.ram) + 4) / 8,
            Metric::Io => (eighths(u.read) + 4) / 8,
            Metric::Cpu => total / 8,
        }
        .min(total / 8);
        let rest = total - head * 8; // swap, skrivning, eller CPU:s sista bråkdel
        let (head_c, rest_c) = match (style, self.sort) {
            (Style::Dim, _) => (Paint::DIM, Paint::DIM),
            (_, Metric::Mem) => (Paint::CYAN, Paint::MAGENTA),
            (_, Metric::Io) => (Paint::GREEN, Paint::YELLOW),
            (_, Metric::Cpu) => (Paint::BLUE, Paint::BLUE),
        };
        let full = if self.sort == Metric::Cpu {
            "█"
        } else {
            "▓"
        };
        let tail = format!("{}{}", full.repeat(rest / 8), PARTIAL[rest % 8]);
        format!(
            "{}{}",
            self.paint.w(head_c, &"█".repeat(head)),
            self.paint.w(rest_c, &tail)
        )
    }

    /// RAM, swap-enheterna, CPU och IO, i samma kolumner som tabellen
    /// ovanför (ett steg in), så att fyllnadsstaplarna hamnar under
    /// andelsstaplarna.
    fn system(&self, rows: &[SysRow]) {
        let cols = ["", "used", "total", "available", "%"].map(String::from);
        out!("{}", self.paint.w(Paint::DIM, &self.text("", "", &cols)));
        for r in rows {
            let [used, total, free] = r.vals.clone();
            let vals = [String::new(), used, total, free, format!("{}%", r.pct)];
            let text = self.text(&r.name, "", &vals);
            out!(
                "{}  {}  {}",
                self.paint.w(Paint::BOLD, &text),
                fill_bar(r.pct, self.paint),
                self.paint.w(Paint::DIM, &r.note),
            );
        }
    }
}

/// Kortar till `w` tecken med "…". Det som står efter " · " (antal pods,
/// containrar) behålls, så att det är själva namnet som kortas.
fn shorten(name: &str, w: usize) -> String {
    if name.chars().count() <= w {
        return name.to_string();
    }
    let (head, tail) = match name.rfind(" · ") {
        Some(i) => (&name[..i], &name[i..]),
        None => (name, ""),
    };
    let keep = w.saturating_sub(tail.chars().count() + 1);
    format!("{}…{tail}", head.chars().take(keep).collect::<String>())
}

/// Hur full en resurs är; färgen varnar när den närmar sig full.
fn fill_bar(pct: u64, paint: Paint) -> String {
    let filled = ((pct as usize * BAR_WIDTH + 50) / 100).clamp(usize::from(pct > 0), BAR_WIDTH);
    let color = match pct {
        90.. => Paint::RED,
        70.. => Paint::YELLOW,
        _ => Paint::GREEN,
    };
    format!(
        "{}{}",
        paint.w(color, &"█".repeat(filled)),
        paint.w(Paint::DIM, &"░".repeat(BAR_WIDTH - filled)),
    )
}

/// Om `part` är stor nog för en egen rad jämfört med `whole` i måttet `m`.
fn notable(m: Metric, part: &Usage, whole: &Usage, pct: u64) -> bool {
    let (p, w) = (part.get(m), whole.get(m));
    p >= m.floor() && p * 100 >= w * pct
}

/// Flyttar det som ska visas först, med ordningen bevarad inom båda
/// delarna, och returnerar hur många det är. Döljs bara en visas den
/// ändå: "… 1 till" tar samma plats som raden själv.
fn show_first<T>(items: &mut Vec<T>, show: impl Fn(usize, &T) -> bool) -> usize {
    let mut flags: Vec<bool> = items.iter().enumerate().map(|(i, x)| show(i, x)).collect();
    if flags.iter().filter(|&&f| !f).count() == 1 {
        flags.fill(true);
    }
    let n = flags.iter().filter(|&&f| f).count();
    let mut tagged: Vec<(bool, T)> = flags.into_iter().zip(items.drain(..)).collect();
    tagged.sort_by_key(|(f, _)| !f); // stabil
    items.extend(tagged.into_iter().map(|(_, x)| x));
    n
}

fn pids() -> Vec<u32> {
    let Ok(dir) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    dir.flatten()
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
        .collect()
}

/// Det dyra: smaps_rollup för varje process. Körs inuti CPU-mätfönstret.
fn read_procs() -> Vec<Proc> {
    let mut out = Vec::new();
    for pid in pids() {
        let base = format!("/proc/{pid}");
        let Ok(status) = fs::read_to_string(format!("{base}/status")) else {
            continue;
        };
        let mut comm = String::new();
        let mut ppid = 0u32;
        let mut rss = Rollup::default();
        for line in status.lines() {
            match line.split_once(':') {
                Some(("Name", v)) => comm = v.trim().to_string(),
                Some(("PPid", v)) => ppid = v.trim().parse().unwrap_or(0),
                Some(("VmRSS", v)) => rss.ram = kb_value(v),
                Some(("VmSwap", v)) => rss.swap = kb_value(v),
                Some(("RssFile", v)) => rss.file = kb_value(v),
                Some(("RssShmem", v)) => rss.shmem = kb_value(v),
                _ => {}
            }
        }
        let (kb, pss) = match pss_kb(&base) {
            Some(v) => (v, true),
            None => (rss, false),
        };
        let argv = argv(&base);
        out.push(Proc {
            pid,
            ppid,
            name: proc_name(&argv, &comm),
            ram: kb.ram * 1024,
            swap: kb.swap * 1024,
            pss,
            file: kb.file * 1024,
            shmem: kb.shmem * 1024,
            cpu: 0,
            read: 0,
            write: 0,
            tmux_pane_env: tmux_pane_from_environ(&base),
            cgroup: containers::cgroup_path(pid),
            vm: containers::qemu_name(&argv),
        });
    }
    out
}

/// Första avläsningen: CPU-tid och disk-IO för maskinen, varje process och
/// varje containers cgroup, plus trycket. Den andra görs av `finish`, efter
/// att minnet lästs.
struct Start {
    at: Instant,
    machine: Option<Ticks>,
    cpu: HashMap<u32, ProcTicks>,
    io: HashMap<u32, (u64, u64)>,
    cgroups: HashMap<String, containers::Counters>,
    disks: Vec<Disk>,
    swap_io: Option<u64>,
    pressure: Pressure,
}

/// Mätfönstret: CPU, IO och tryck.
struct Sample {
    secs: f64,
    cores: u64,
    /// Hela maskinen enligt /proc/stat, utan hogs själv. Räknar till
    /// skillnad från processerna även de som hann avslutas.
    machine: Option<u64>,
    /// Den del av machine som gick till avbrott (irq och softirq).
    interrupts: Option<u64>,
    cgroups: HashMap<String, containers::Counters>,
    /// read/write i byte per sekund, busy i procent.
    disks: Vec<Disk>,
    /// Swap till och från disk (inte zram), byte per sekund.
    swap_io: Option<u64>,
    /// Procent av fönstret.
    pressure: Pressure,
}

impl Sample {
    fn disk_total(&self) -> Usage {
        let mut u = Usage::default();
        for d in &self.disks {
            u.read += d.read;
            u.write += d.write;
        }
        u
    }
}

impl Start {
    fn take() -> Start {
        let at = Instant::now();
        let machine = machine_ticks();
        let disks = read_disks();
        let devs = dev_set(&disks);
        let mut cpu = HashMap::new();
        let mut io = HashMap::new();
        let mut cgroups = HashMap::new();
        for pid in pids() {
            if let Some(t) = cpu_ticks(pid) {
                cpu.insert(pid, t);
            }
            if let Some(v) = proc_io(pid) {
                io.insert(pid, v);
            }
            let Some(m) = containers::cgroup_path(pid)
                .as_deref()
                .and_then(containers::classify)
            else {
                continue;
            };
            cgroups
                .entry(m.dir)
                .or_insert_with_key(|dir| containers::counters(dir, &devs));
        }
        Start {
            at,
            machine,
            cpu,
            io,
            cgroups,
            disks,
            swap_io: swap_io(),
            pressure: Pressure::read(),
        }
    }

    /// Väntar tills fönstret är minst CPU_SAMPLE och sätter varje process
    /// cpu och IO. En process som startat under fönstret räknas från noll;
    /// en som dött får 0.
    fn finish(self, procs: &mut [Proc]) -> Sample {
        if let Some(rest) = CPU_SAMPLE.checked_sub(self.at.elapsed()) {
            thread::sleep(rest);
        }
        let secs = self.at.elapsed().as_secs_f64();
        let rate = |seconds: f64| (seconds / secs * 10_000.0).round() as u64;
        let per_sec =
            |after: u64, before: u64| (after.saturating_sub(before) as f64 / secs).round() as u64;
        let me = std::process::id();
        let mut own = 0;
        // Barn som dött under fönstret: föräldern får hela deras tid i sin
        // barntid när den väntar in dem. Det de hann använda före fönstret
        // dras av, så att bara fönstrets del blir kvar.
        // Dog föräldern också hamnar tiden hos närmaste förfader som lever.
        let dead: HashSet<u32> = self
            .cpu
            .keys()
            .copied()
            .filter(|&pid| cpu_ticks(pid).is_none())
            .collect();
        let mut before_window: HashMap<u32, u64> = HashMap::new();
        for pid in &dead {
            let t = self.cpu[pid];
            let mut up = t.ppid;
            while dead.contains(&up) {
                up = self.cpu[&up].ppid;
            }
            *before_window.entry(up).or_default() += t.own + t.children;
        }
        for p in procs.iter_mut() {
            let seen = self.cpu.contains_key(&p.pid);
            if let Some(after) = cpu_ticks(p.pid) {
                let before = self.cpu.get(&p.pid).copied().unwrap_or_default();
                let exited = after
                    .children
                    .saturating_sub(before.children)
                    .saturating_sub(before_window.get(&p.pid).copied().unwrap_or(0));
                let delta = after.own.saturating_sub(before.own) + exited;
                let v = rate(delta as f64 / CLK_TCK as f64);
                if p.pid == me {
                    own = v; // smaps-läsningen; den mäter vi inte
                } else {
                    p.cpu = v;
                }
            }
            // Fanns processen men gick inte att läsa då finns inget att jämföra med.
            let before = match self.io.get(&p.pid) {
                Some(&v) => Some(v),
                None if seen => None,
                None => Some((0, 0)),
            };
            if let (Some((r0, w0)), Some((r1, w1))) = (before, proc_io(p.pid))
                && p.pid != me
            {
                p.read = per_sec(r1, r0);
                p.write = per_sec(w1, w0);
            }
        }
        let devs = dev_set(&self.disks);
        let cgroups = self
            .cgroups
            .into_iter()
            .map(|(dir, before)| {
                let after = containers::counters(&dir, &devs);
                let cpu = before
                    .cpu
                    .zip(after.cpu)
                    .map(|(b, a)| rate(a.saturating_sub(b) as f64 / 1e6));
                let io = before
                    .io
                    .zip(after.io)
                    .map(|((r0, w0), (r1, w1))| (per_sec(r1, r0), per_sec(w1, w0)));
                (dir, containers::Counters { cpu, io })
            })
            .collect();
        let disks = read_disks()
            .into_iter()
            .filter_map(|after| {
                let before = self.disks.iter().find(|d| d.name == after.name)?;
                let busy_ms = after.busy.saturating_sub(before.busy) as f64;
                Some(Disk {
                    read: per_sec(after.read, before.read),
                    write: per_sec(after.write, before.write),
                    busy: ((busy_ms / (secs * 1000.0)) * 100.0).round().min(100.0) as u64,
                    ..after
                })
            })
            .collect();
        let swap_io = self.swap_io.zip(swap_io()).map(|(b, a)| per_sec(a, b));
        let pressure = Pressure::read().since(&self.pressure, secs);
        let now = machine_ticks();
        let cores = now.as_ref().map_or(1, |t| t.cores);
        // Andel av alla kärnors tid: tåligt mot att avläsningarna inte
        // görs exakt samtidigt som klockan läses.
        let share = |before: u64, after: u64, b: &Ticks, a: &Ticks| {
            let all = a.all.checked_sub(b.all).filter(|&d| d > 0)?;
            let part = after.saturating_sub(before);
            Some(((part as f64 / all as f64) * cores as f64 * 10_000.0).round() as u64)
        };
        let machine = self
            .machine
            .as_ref()
            .zip(now.as_ref())
            .and_then(|(b, a)| share(b.busy, a.busy, b, a));
        let interrupts = self
            .machine
            .as_ref()
            .zip(now.as_ref())
            .and_then(|(b, a)| share(b.irq, a.irq, b, a));
        Sample {
            secs,
            cores,
            machine: machine.map(|m| m.saturating_sub(own)),
            interrupts,
            cgroups,
            disks,
            swap_io,
            pressure,
        }
    }
}

/// (read_bytes, write_bytes) ur /proc/<pid>/io: det som faktiskt gått till
/// eller från disk. Kräver att man äger processen.
fn proc_io(pid: u32) -> Option<(u64, u64)> {
    let io = fs::read_to_string(format!("/proc/{pid}/io")).ok()?;
    let field = |key: &str| {
        io.lines()
            .find_map(|l| l.strip_prefix(key)?.trim().parse::<u64>().ok())
    };
    Some((field("read_bytes:")?, field("write_bytes:")?))
}

/// En fysisk disk. Staplade enheter (dm, loop, md) skulle räkna samma IO
/// igen och zram är minne; ingen av dem har en `device` i sysfs.
struct Disk {
    name: String,
    dev: String, // "8:16"
    read: u64,   // byte; efter mätfönstret byte per sekund
    write: u64,
    busy: u64, // ms med IO på gång; efter mätfönstret procent
}

fn read_disks() -> Vec<Disk> {
    let Ok(dir) = fs::read_dir("/sys/block") else {
        return Vec::new();
    };
    let physical: HashMap<String, String> = dir
        .flatten()
        .filter(|e| e.path().join("device").exists())
        .filter_map(|e| {
            let dev = fs::read_to_string(e.path().join("dev"))
                .ok()?
                .trim()
                .to_string();
            Some((e.file_name().to_str()?.to_string(), dev))
        })
        .collect();
    let Ok(stats) = fs::read_to_string("/proc/diskstats") else {
        return Vec::new();
    };
    stats
        .lines()
        .filter_map(|l| parse_diskstat(l, &physical))
        .collect()
}

/// En rad ur /proc/diskstats: maj min namn, sedan bl.a. lästa sektorer
/// (fält 6), skrivna sektorer (fält 10) och ms med IO på gång (fält 13).
/// Sektorerna är alltid 512 byte här, oavsett diskens egen sektorstorlek.
fn parse_diskstat(line: &str, physical: &HashMap<String, String>) -> Option<Disk> {
    let f: Vec<&str> = line.split_whitespace().collect();
    let name = *f.get(2)?;
    let dev = physical.get(name)?.clone();
    let n = |i: usize| f.get(i)?.parse::<u64>().ok();
    Some(Disk {
        name: name.to_string(),
        dev,
        read: n(5)? * 512,
        write: n(9)? * 512,
        busy: n(12)?,
    })
}

fn dev_set(disks: &[Disk]) -> HashSet<String> {
    disks.iter().map(|d| d.dev.clone()).collect()
}

/// Swappad IO som inte gått till zram, i byte: alla swappade sidor ur
/// /proc/vmstat minus det zram-enheterna läst och skrivit.
fn swap_io() -> Option<u64> {
    const PAGE: u64 = 4096;
    let vmstat = fs::read_to_string("/proc/vmstat").ok()?;
    let pages: u64 = vmstat
        .lines()
        .filter_map(|l| {
            l.strip_prefix("pswpin ")
                .or_else(|| l.strip_prefix("pswpout "))
        })
        .filter_map(|v| v.trim().parse::<u64>().ok())
        .sum();
    let zram: u64 = fs::read_to_string("/proc/diskstats")
        .ok()?
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            f.get(2)?.starts_with("zram").then_some(())?;
            Some((f.get(5)?.parse::<u64>().ok()? + f.get(9)?.parse::<u64>().ok()?) * 512)
        })
        .sum();
    Some((pages * PAGE).saturating_sub(zram))
}

/// Stall: hur länge någon (some) respektive alla (full) icke-vilande
/// uppgifter väntat. Ur `read` är det summor i mikrosekunder, ur `since`
/// procent av fönstret. CPU:s full är inte meningsfull på systemnivå.
#[derive(Clone, Copy)]
struct Stall {
    some: u64,
    full: u64,
}

/// PSI ur /proc/pressure; None utan CONFIG_PSI eller med psi=0.
struct Pressure {
    cpu: Option<Stall>,
    memory: Option<Stall>,
    io: Option<Stall>,
}

impl Pressure {
    fn read() -> Pressure {
        let stall =
            |res: &str| parse_pressure(&fs::read_to_string(format!("/proc/pressure/{res}")).ok()?);
        Pressure {
            cpu: stall("cpu"),
            memory: stall("memory"),
            io: stall("io"),
        }
    }

    /// Andelen av fönstret som gått åt till att vänta, i procent. Samma
    /// fönster som allt annat, istället för kernelns avg10.
    fn since(&self, before: &Pressure, secs: f64) -> Pressure {
        let pct = |a: Option<Stall>, b: Option<Stall>| {
            let (a, b) = (a?, b?);
            let p = |x: u64, y: u64| {
                (x.saturating_sub(y) as f64 / (secs * 1e4))
                    .round()
                    .min(100.0) as u64
            };
            Some(Stall {
                some: p(a.some, b.some),
                full: p(a.full, b.full),
            })
        };
        Pressure {
            cpu: pct(self.cpu, before.cpu),
            memory: pct(self.memory, before.memory),
            io: pct(self.io, before.io),
        }
    }
}

/// "some avg10=… total=N" och "full … total=M" -> summorna.
fn parse_pressure(s: &str) -> Option<Stall> {
    let total = |kind: &str| {
        s.lines()
            .find(|l| l.starts_with(kind))?
            .split_whitespace()
            .find_map(|kv| kv.strip_prefix("total="))?
            .parse::<u64>()
            .ok()
    };
    // Äldre kärnor har ingen full-rad för cpu.
    Some(Stall {
        some: total("some ")?,
        full: total("full ").unwrap_or(0),
    })
}

/// (upptagen, totalt, antal kärnor) ur /proc/stat, i ticks över alla kärnor.
/// Kärnornas tid ur /proc/stat, i ticks sedan boot.
struct Ticks {
    busy: u64,
    all: u64,
    irq: u64, // irq + softirq, ingår i busy
    cores: u64,
}

fn machine_ticks() -> Option<Ticks> {
    let stat = fs::read_to_string("/proc/stat").ok()?;
    let mut lines = stat.lines();
    // cpu user nice system idle iowait irq softirq steal guest guest_nice;
    // guest ingår redan i user.
    let f: Vec<u64> = lines
        .next()?
        .split_whitespace()
        .skip(1)
        .take(8)
        .filter_map(|v| v.parse().ok())
        .collect();
    let all: u64 = f.iter().sum();
    let idle = f.get(3)? + f.get(4)?;
    let cores = lines.filter(|l| l.starts_with("cpu")).count() as u64;
    Some(Ticks {
        busy: all - idle,
        all,
        irq: f.get(5)? + f.get(6)?,
        cores: cores.max(1),
    })
}

#[derive(Clone, Copy, Default)]
struct ProcTicks {
    own: u64,      // utime + stime
    children: u64, // cutime + cstime: barn som dött och väntats in
    ppid: u32,
}

/// Ur /proc/<pid>/stat, fält 4 och 14 till 17, räknat efter comm.
fn cpu_ticks(pid: u32) -> Option<ProcTicks> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // comm kan innehålla mellanslag och parenteser; hoppa till sista ')'.
    let f: Vec<u64> = stat[stat.rfind(')')? + 1..]
        .split_whitespace()
        .skip(1) // state
        .take(14)
        .map(|v| v.parse().unwrap_or(0))
        .collect();
    Some(ProcTicks {
        ppid: *f.first()? as u32,
        own: f.get(10)? + f.get(11)?,
        children: f.get(12)? + f.get(13)?,
    })
}

/// Processtypens namn: basename ur cmdline (comm huggs av vid 15 tecken).
/// För interpreters (node, dotnet, …) används skriptets/dll:ens namn
/// istället — så MSBuild-noder heter "MSBuild", inte "dotnet".
/// /proc/<pid>/cmdline som argv; tom för kärntrådar eller om den inte går att läsa.
fn argv(base: &str) -> Vec<String> {
    let Ok(raw) = fs::read(format!("{base}/cmdline")) else {
        return Vec::new();
    };
    raw.split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .filter_map(|s| std::str::from_utf8(s).ok().map(str::to_string))
        .collect()
}

fn proc_name(argv: &[String], comm: &str) -> String {
    // Processer som skriver om sin titel ("npm exec …") har mellanslag i
    // ett enda argv-fält; platta ut till tokens oavsett.
    let toks: Vec<&str> = argv.iter().flat_map(|a| a.split_whitespace()).collect();
    let Some(first) = toks.first() else {
        return comm.to_string();
    };
    // Login-shells har argv0 "-zsh"; setproctitle-namn kan sluta med ":".
    let name = basename(first)
        .trim_start_matches('-')
        .trim_end_matches(':');
    const INTERPRETERS: &[&str] = &[
        "node", "dotnet", "python", "python3", "ruby", "java", "bun", "deno", "mono",
    ];
    if INTERPRETERS.contains(&name) {
        for t in &toks[1..] {
            if t.starts_with('-') {
                continue;
            }
            let b = basename(t);
            for ext in [".dll", ".js", ".mjs", ".cjs", ".py", ".jar", ".rb"] {
                if let Some(stem) = b.strip_suffix(ext) {
                    return stem.to_string();
                }
            }
        }
    }
    if name.is_empty() {
        comm.to_string()
    } else {
        name.to_string()
    }
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// "  1234 kB" -> 1234
fn kb_value(v: &str) -> u64 {
    v.split_whitespace()
        .next()
        .and_then(|n| n.parse().ok())
        .unwrap_or(0)
}

/// En process minne i kB: PSS ur smaps_rollup, eller RSS ur status.
#[derive(Default)]
struct Rollup {
    ram: u64,
    swap: u64,
    file: u64,
    shmem: u64,
}

fn pss_kb(base: &str) -> Option<Rollup> {
    let rollup = fs::read_to_string(format!("{base}/smaps_rollup")).ok()?;
    let field = |key: &str| {
        rollup
            .lines()
            .find_map(|l| l.strip_prefix(key))
            .map(kb_value)
    };
    Some(Rollup {
        ram: field("Pss:")?,
        swap: field("SwapPss:").unwrap_or(0),
        file: field("Pss_File:").unwrap_or(0),
        shmem: field("Pss_Shmem:").unwrap_or(0),
    })
}

/// zswap: komprimerad cache i RAM framför swap-enheterna. Sidorna har
/// fortfarande en plats reserverad på enheten och räknas i dess "använt".
struct Zswap {
    ram: u64,   // komprimerat, det RAM poolen tar
    data: u64,  // okomprimerat
    limit: u64, // max_pool_percent av RAM
}

/// None när zswap är avslaget och tomt.
fn read_zswap() -> Option<Zswap> {
    let mi = fs::read_to_string("/proc/meminfo").ok()?;
    let param =
        |name: &str| fs::read_to_string(format!("/sys/module/zswap/parameters/{name}")).ok();
    let enabled = param("enabled").is_some_and(|v| v.trim() == "Y");
    let (ram, data) = (meminfo(&mi, "Zswap:"), meminfo(&mi, "Zswapped:"));
    if !enabled && data == 0 {
        return None;
    }
    let pct: u64 = param("max_pool_percent")
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(20);
    Some(Zswap {
        ram,
        data,
        limit: meminfo(&mi, "MemTotal:") * pct / 100,
    })
}

/// Ett fält ur /proc/meminfo i bytes.
fn meminfo(mi: &str, key: &str) -> u64 {
    mi.lines()
        .find_map(|l| l.strip_prefix(key))
        .map(kb_value)
        .unwrap_or(0)
        * 1024
}

/// Det ur /proc/meminfo som tabellen inte räknar själv, i bytes.
struct Mem {
    total: u64,
    free: u64,
    /// Page cache, buffers och swap cache, utan delat minne. Mappade sidor
    /// ingår och dras av mot processernas PSS.
    cache: u64,
    /// Delat minne i RAM: tmpfs, memfd (VM:ars RAM) och SysV.
    shmem: u64,
    /// Slab, vmalloc, kernelstackar, sidtabeller och per-CPU-minne.
    kernel: u64,
}

impl Mem {
    fn read() -> Mem {
        let mi = fs::read_to_string("/proc/meminfo").unwrap_or_default();
        let b = |key: &str| meminfo(&mi, key);
        // Cached räknar med Shmem, som inte går att ta tillbaka.
        let shmem = b("Shmem:");
        Mem {
            total: b("MemTotal:"),
            free: b("MemFree:"),
            cache: (b("Cached:") + b("Buffers:") + b("SwapCached:")).saturating_sub(shmem),
            shmem,
            kernel: b("Slab:")
                + b("VmallocUsed:")
                + b("KernelStack:")
                + b("PageTables:")
                + b("SecPageTables:")
                + b("Percpu:"),
        }
    }
}

/// Systemminne som GPU:er håller (amdgpu:s GTT). Det står inte i
/// /proc/meminfo. i915 och xe lägger sitt i shmem, som redan räknas.
fn gpu_ram() -> u64 {
    let Ok(dir) = fs::read_dir("/sys/class/drm") else {
        return 0;
    };
    dir.flatten()
        .filter(|e| {
            let n = e.file_name();
            let n = n.to_string_lossy();
            n.starts_with("card") && !n.contains('-')
        })
        .filter_map(|e| fs::read_to_string(e.path().join("device/mem_info_gtt_used")).ok())
        .filter_map(|v| v.trim().parse::<u64>().ok())
        .sum()
}

/// Det som ligger i tmpfs, i RAM eller swap. 0 om df saknas.
fn tmpfs_used() -> u64 {
    // std har ingen statvfs; df räknar bara varje filsystem en gång.
    let Ok(out) = Command::new("df")
        .args(["-B1", "--output=used", "-t", "tmpfs"])
        .output()
    else {
        return 0;
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .skip(1)
        .filter_map(|l| l.trim().parse::<u64>().ok())
        .sum()
}

struct SwapDev {
    name: String, // "zram0", "swapfile"
    size: u64,    // bytes
    used: u64,
    zram_ram: Option<u64>, // RAM som zram-enheten faktiskt tar
}

/// Swap-enheter ur /proc/swaps, i den ordning kernel fyller dem.
fn read_swaps() -> Vec<SwapDev> {
    let Ok(s) = fs::read_to_string("/proc/swaps") else {
        return Vec::new();
    };
    let mut devs: Vec<(i64, SwapDev)> = s
        .lines()
        .skip(1)
        .filter_map(|l| {
            // Filename Type Size Used Priority; filnamnet kan innehålla mellanslag.
            let mut f = l.split_whitespace().rev();
            let prio: i64 = f.next()?.parse().ok()?;
            let used: u64 = f.next()?.parse().ok()?;
            let size: u64 = f.next()?.parse().ok()?;
            let path = l.split_whitespace().next()?;
            let name = basename(path).to_string();
            // mm_stat fält 3: mem_used_total, komprimerad data plus overhead.
            let zram_ram = name
                .starts_with("zram")
                .then(|| fs::read_to_string(format!("/sys/block/{name}/mm_stat")).ok())
                .flatten()
                .and_then(|m| m.split_whitespace().nth(2)?.parse().ok());
            Some((
                prio,
                SwapDev {
                    name,
                    size: size * 1024,
                    used: used * 1024,
                    zram_ram,
                },
            ))
        })
        .collect();
    devs.sort_by(|a, b| b.0.cmp(&a.0));
    devs.into_iter().map(|(_, d)| d).collect()
}

fn tmux_pane_from_environ(base: &str) -> Option<String> {
    let environ = fs::read(format!("{base}/environ")).ok()?;
    environ
        .split(|&b| b == 0)
        .find_map(|kv| std::str::from_utf8(kv).ok()?.strip_prefix("TMUX_PANE="))
        .map(str::to_string)
}

fn running_as_root() -> bool {
    fs::read_to_string("/proc/self/status").is_ok_and(|s| {
        s.lines()
            .find_map(|l| l.strip_prefix("Uid:"))
            .and_then(|v| v.split_whitespace().nth(1)) // effektivt uid
            == Some("0")
    })
}

/// Panes via `tmux list-panes -a`: (pane_pid -> session, pane_id -> session).
fn tmux_panes() -> (HashMap<u32, String>, HashMap<String, String>) {
    let mut by_pid = HashMap::new();
    let mut by_id = HashMap::new();
    let mut tmux = Command::new("tmux");
    // Under sudo letar tmux efter roots server; sessionerna är användarens.
    if let Some(uid) = env::var("SUDO_UID").ok().filter(|_| running_as_root()) {
        tmux.args(["-S", &format!("/tmp/tmux-{uid}/default")]);
    }
    let Ok(out) = tmux
        .args([
            "list-panes",
            "-a",
            "-F",
            "#{pane_pid} #{pane_id} #{session_name}",
        ])
        .output()
    else {
        return (by_pid, by_id);
    };
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let mut it = line.splitn(3, ' ');
        if let (Some(pid), Some(id), Some(sess)) = (it.next(), it.next(), it.next()) {
            if let Ok(pid) = pid.parse::<u32>() {
                by_pid.insert(pid, sess.to_string());
            }
            by_id.insert(id.to_string(), sess.to_string());
        }
    }
    (by_pid, by_id)
}

fn session_of(
    p: &Proc,
    ppid: &HashMap<u32, u32>,
    by_pane_pid: &HashMap<u32, String>,
    by_pane_id: &HashMap<String, String>,
) -> Option<String> {
    // Förälderkedjan: pid, förälder, farförälder ... tills en pane-pid.
    let mut cur = p.pid;
    for _ in 0..128 {
        if let Some(sess) = by_pane_pid.get(&cur) {
            return Some(sess.clone());
        }
        match ppid.get(&cur) {
            Some(&parent) if parent > 1 => cur = parent,
            _ => break,
        }
    }
    // Föräldralös: TMUX_PANE i environ pekar ut panen som startade den.
    p.tmux_pane_env
        .as_ref()
        .and_then(|id| by_pane_id.get(id))
        .cloned()
}

struct SysRow {
    name: String,
    vals: [String; 3], // used, total, free
    pct: u64,
    note: String,
}

impl SysRow {
    /// En resurs med storlek: used, total, free och hur full den är.
    fn filled(name: String, used: u64, size: u64, fmt: fn(u64) -> String, note: String) -> SysRow {
        let pct = (used * 100).checked_div(size).unwrap_or(0);
        SysRow {
            name,
            vals: [fmt(used), fmt(size), fmt(size.saturating_sub(used))],
            pct,
            note,
        }
    }
}

/// En rad för RAM, en för zswap om den är på, en per swap-enhet, en för CPU
/// och en för IO.
fn system_rows(
    mem: &Mem,
    cache: u64,
    swaps: &[SwapDev],
    zswap: Option<&Zswap>,
    sample: &Sample,
) -> Vec<SysRow> {
    let compressed = |data: u64, ram: u64| format!("{:.1}× compressed", data as f64 / ram as f64);
    let pressure =
        |s: Option<Stall>| s.map_or(String::new(), |s| format!(" · pressure {}%", s.some));
    // Used är det raderna ovanför står för; cachen går att ta tillbaka.
    let mut rows = vec![SysRow::filled(
        "RAM".to_string(),
        mem.total.saturating_sub(mem.free + cache),
        mem.total,
        human,
        format!(
            "available = cache {} + free {}{}",
            human(cache),
            human(mem.free),
            pressure(sample.pressure.memory)
        ),
    )];
    if let Some(z) = zswap {
        let ratio = if z.ram > 0 {
            format!(" ({})", compressed(z.data, z.ram))
        } else {
            String::new()
        };
        rows.push(SysRow::filled(
            "zswap".to_string(),
            z.ram,
            z.limit,
            human,
            format!(
                "{} data{ratio} · counted in the swap devices' used",
                human(z.data)
            ),
        ));
    }
    for d in swaps {
        let note = match d.zram_ram {
            Some(ram) if ram > 0 => format!(
                "zram, uses {} RAM ({})",
                human(ram),
                compressed(d.used, ram)
            ),
            Some(_) => "zram".to_string(),
            None => "disk".to_string(),
        };
        rows.push(SysRow::filled(
            format!("swap {}", d.name),
            d.used,
            d.size,
            human,
            note,
        ));
    }
    if let Some(used) = sample.machine {
        let load = fs::read_to_string("/proc/loadavg")
            .map(|s| s.split_whitespace().take(3).collect::<Vec<_>>().join(" "))
            .unwrap_or_default();
        rows.push(SysRow::filled(
            "CPU".to_string(),
            used,
            sample.cores * 10_000,
            cpu,
            format!(
                "{} cores · load {load}{} · sampled {:.1} s",
                sample.cores,
                pressure(sample.pressure.cpu),
                sample.secs
            ),
        ));
    }
    if let Some(row) = io_row(sample, swaps) {
        rows.push(row);
    }
    rows
}

/// Diskarnas takt, och hur full IO:n är: trycket (andel av tiden något
/// väntade på IO) när kerneln mäter det, annars den mest upptagna disken.
fn io_row(sample: &Sample, swaps: &[SwapDev]) -> Option<SysRow> {
    let busiest = sample
        .disks
        .iter()
        .max_by_key(|d| (d.busy, d.read + d.write));
    if busiest.is_none() && sample.pressure.io.is_none() {
        return None;
    }
    let disk = sample.disk_total();
    let mut note = Vec::new();
    let pct = match sample.pressure.io {
        Some(p) => {
            note.push(format!(
                "% = time something waited for IO, everything waited {}%",
                p.full
            ));
            p.some
        }
        None => busiest.map_or(0, |d| d.busy),
    };
    if let Some(d) = busiest {
        note.push(format!("{} {}% busy", d.name, d.busy));
    }
    note.push(format!("read {}", io_rate(disk.read)));
    note.push(format!("write {}", io_rate(disk.write)));
    let disk_swap = swaps.iter().any(|d| d.zram_ram.is_none());
    if let Some(v) = sample.swap_io.filter(|&v| disk_swap && v > 0) {
        note.push(format!("swap {}", io_rate(v)));
    }
    Some(SysRow {
        name: "IO".to_string(),
        vals: [io_rate(disk.io()), String::new(), String::new()],
        pct,
        note: note.join(" · "),
    })
}

/// Byte per sekund -> "38 MB/s".
fn io_rate(v: u64) -> String {
    format!("{}/s", human(v))
}

/// Hundradels procent av en kärna -> "12.3%".
fn cpu(v: u64) -> String {
    format!("{:.1}%", v as f64 / 100.0)
}

fn human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "kB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut unit = 0;
    while v >= 1024.0 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    if unit >= 3 {
        format!("{v:.1} {}", UNITS[unit])
    } else {
        format!("{v:.0} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Metric, Usage, cpu_ticks, notable, parse_diskstat, parse_pressure, shorten, show_first,
    };
    use std::collections::HashMap;

    #[test]
    fn shown_items_first_in_order_and_a_lone_hidden_one_is_shown() {
        let mut v = vec![5, 1, 4, 2, 3];
        assert_eq!(show_first(&mut v, |_, &x| x >= 3), 3);
        assert_eq!(v, [5, 4, 3, 1, 2]);
        let mut v = vec![5, 1, 4];
        assert_eq!(show_first(&mut v, |_, &x| x >= 3), 3);
        assert_eq!(v, [5, 1, 4]);
    }

    #[test]
    fn cpu_noise_does_not_earn_a_row() {
        let whole = Usage {
            cpu: 300,
            ..Default::default()
        };
        let tiny = Usage {
            cpu: 100,
            ..Default::default()
        };
        assert!(!notable(Metric::Cpu, &tiny, &whole, 1));
        assert!(notable(
            Metric::Cpu,
            &Usage {
                cpu: 250,
                ..Default::default()
            },
            &whole,
            1
        ));
        assert!(!notable(Metric::Mem, &tiny, &whole, 1));
    }

    #[test]
    fn pressure_totals() {
        let io = "some avg10=99.14 avg60=93.17 avg300=73.70 total=993794050\n\
                  full avg10=67.78 avg60=61.05 avg300=45.33 total=623063764\n";
        let s = parse_pressure(io).unwrap();
        assert_eq!((s.some, s.full), (993794050, 623063764));
        let cpu_without_full = "some avg10=5.02 avg60=5.84 avg300=8.66 total=357207843\n";
        assert_eq!(parse_pressure(cpu_without_full).unwrap().full, 0);
        assert!(parse_pressure("").is_none());
    }

    #[test]
    fn diskstats_only_physical_disks() {
        let physical = HashMap::from([("sdb".to_string(), "8:16".to_string())]);
        let line = |name: &str| {
            format!("   8      16 {name} 54199 0 3387536 900 80775 0 3595176 1200 0 4567 2100")
        };
        let d = parse_diskstat(&line("sdb"), &physical).unwrap();
        assert_eq!(
            (d.dev.as_str(), d.read, d.write, d.busy),
            ("8:16", 3387536 * 512, 3595176 * 512, 4567)
        );
        assert!(parse_diskstat(&line("dm-0"), &physical).is_none());
        assert!(parse_diskstat(&line("sdb1"), &physical).is_none());
    }

    #[test]
    fn io_noise_does_not_earn_a_row() {
        let whole = Usage {
            write: 10 << 20,
            ..Default::default()
        };
        assert!(!notable(
            Metric::Io,
            &Usage {
                read: 512 << 10,
                ..Default::default()
            },
            &whole,
            1
        ));
        assert!(notable(
            Metric::Io,
            &Usage {
                read: 1 << 20,
                write: 1 << 20,
                ..Default::default()
            },
            &whole,
            1
        ));
    }

    #[test]
    fn a_reaped_child_moves_its_cpu_time_to_the_parent() {
        let me = std::process::id();
        let before = cpu_ticks(me).unwrap();
        assert_eq!(before.ppid, std::os::unix::process::parent_id());
        // Minst en sekund CPU i ett barn som väntas in.
        let ok = std::process::Command::new("sh")
            .args([
                "-c",
                "end=$(($(date +%s) + 2)); while [ $(date +%s) -lt $end ]; do :; done",
            ])
            .status()
            .unwrap()
            .success();
        assert!(ok);
        let after = cpu_ticks(me).unwrap();
        assert!(
            after.children - before.children >= 50,
            "{}",
            after.children - before.children
        );
    }

    #[test]
    fn shorten_keeps_the_count_suffix() {
        assert_eq!(shorten("k3d abc · 3 pods", 40), "k3d abc · 3 pods");
        assert_eq!(
            shorten("k3d gbandit-gba-95-thin-pool-monitor · 28 pods", 30),
            "k3d gbandit-gba-95-… · 28 pods"
        );
        assert_eq!(shorten("abcdefgh", 5), "abcd…");
    }
}
