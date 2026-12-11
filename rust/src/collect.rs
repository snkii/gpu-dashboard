// Copyright (c) 2026 Seonuk Kim, Human Interface Laboratory, Seoul National University
// SPDX-License-Identifier: MIT
//! Persistent-stream collector.
//!
//! One SSH connection per server, held open. The remote forced command emits a
//! block per second, so 1-second data costs ZERO connections after the first.
//! That is the whole reason this design exists: the campus network limits how
//! often a host may OPEN a connection, not how much data flows through one.

use crate::gate::{self, Gate};
use crate::model::*;
use crate::db::{self, Db, Row};
use crate::power::PowerLog;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

pub fn ssh_argv(cfg: &Config, s: &Server) -> Vec<String> {
    let mut v = vec![
        "-p".into(),
        s.port.to_string(),
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "StrictHostKeyChecking=accept-new".into(),
        "-o".into(),
        format!("ConnectTimeout={}", cfg.connect_timeout),
        // Without these a half-dead TCP session can hang for many minutes
        // before the OS gives up, and the stream looks alive while delivering
        // nothing.
        "-o".into(),
        "ServerAliveInterval=15".into(),
        "-o".into(),
        "ServerAliveCountMax=3".into(),
    ];
    // Pin the restricted monitoring key. Falling back to ~/.ssh/config would
    // offer a human's unrestricted login key instead, throwing away the point
    // of the forced-command key.
    if let Some(id) = &s.identity {
        v.push("-i".into());
        v.push(expand_home(id));
        v.push("-o".into());
        v.push("IdentitiesOnly=yes".into());
    }
    // Per-host login wins: the B300 nodes are shared with other groups and
    // the account there is not the one used on the lab's own machines.
    let user = s.user.as_deref().unwrap_or(&cfg.ssh_user);
    v.push(format!("{}@{}", user, s.host));
    v
}

fn expand_home(p: &str) -> String {
    if let Some(rest) = p.strip_prefix("~/") {
        let home = std::env::var("USERPROFILE")
            .or_else(|_| std::env::var("HOME"))
            .unwrap_or_default();
        format!("{}/{}", home, rest)
    } else {
        p.to_string()
    }
}

/// Parse one `###`-delimited block into whatever it carried.
///
/// Fast blocks carry only GPU lines; the caller merges the last slow block's
/// host stats onto them so a card never flickers between populated and blank.
pub fn parse_block(text: &str) -> (Vec<Gpu>, Option<Host>, Option<BTreeMap<String, Vec<f64>>>) {
    let mut section = "";
    let mut gpus: Vec<Gpu> = Vec::new();
    let mut uuid_to_index: BTreeMap<String, u32> = BTreeMap::new();
    let mut procs: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    let mut host = Host::default();
    let mut saw_host = false;
    let mut saw_proc = false;

    for line in text.lines() {
        if let Some(tag) = line.strip_prefix("###") {
            section = match tag.trim() {
                "GPU" => "gpu",
                "PROC" => "proc",
                "LOAD" => "load",
                "NPROC" => "nproc",
                "MEM" => "mem",
                "DISK" => "disk",
                "UP" => "up",
                _ => "",
            };
            continue;
        }
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match section {
            "gpu" => {
                let p: Vec<&str> = line.split(',').map(|x| x.trim()).collect();
                if p.len() < 10 {
                    continue;
                }
                let idx = match p[0].parse::<u32>() {
                    Ok(i) => i,
                    Err(_) => continue,
                };
                uuid_to_index.insert(p[2].to_string(), idx);
                gpus.push(Gpu {
                    index: idx,
                    name: p[1].to_string(),
                    util: num(p[3]),
                    mem_used: num(p[4]),
                    mem_total: num(p[5]),
                    power: num(p[6]),
                    power_limit: num(p[7]),
                    temp: num(p[8]),
                    fan: num(p[9]),
                    procs: Vec::new(),
                });
            }
            "proc" => {
                saw_proc = true;
                let p: Vec<&str> = line.split(',').map(|x| x.trim()).collect();
                if p.len() < 3 {
                    continue;
                }
                if let Some(m) = num(p[2]) {
                    procs.entry(p[0].to_string()).or_default().push(m);
                }
            }
            "load" => {
                saw_host = true;
                host.load1 = line.split_whitespace().next().and_then(num);
            }
            "nproc" => {
                saw_host = true;
                host.nproc = line.parse().unwrap_or(0);
            }
            "mem" => {
                saw_host = true;
                let f: Vec<&str> = line.split_whitespace().collect();
                if f.len() > 2 {
                    host.ram_total_mb = num(f[1]);
                    host.ram_used_mb = num(f[2]);
                }
            }
            "disk" => {
                saw_host = true;
                let f: Vec<&str> = line.split_whitespace().collect();
                if f.len() > 2 {
                    host.disk_total_kb = num(f[1]);
                    host.disk_used_kb = num(f[2]);
                }
            }
            "up" => {
                saw_host = true;
                host.uptime_sec = num(line);
            }
            _ => {}
        }
    }

    gpus.sort_by_key(|g| g.index);
    // Attach process memory by GPU uuid.
    let mut by_index: BTreeMap<u32, Vec<f64>> = BTreeMap::new();
    for (uuid, mems) in &procs {
        if let Some(i) = uuid_to_index.get(uuid) {
            by_index.insert(*i, mems.clone());
        }
    }
    if saw_proc {
        for g in &mut gpus {
            g.procs = by_index.get(&g.index).cloned().unwrap_or_default();
        }
    }

    (
        gpus,
        if saw_host { Some(host) } else { None },
        if saw_proc { Some(by_index_to_map(&by_index)) } else { None },
    )
}

fn by_index_to_map(m: &BTreeMap<u32, Vec<f64>>) -> BTreeMap<String, Vec<f64>> {
    m.iter().map(|(k, v)| (k.to_string(), v.clone())).collect()
}

fn num(s: &str) -> Option<f64> {
    let s = s.trim();
    // nvidia-smi prints these for a card that does not report the value.
    if s.is_empty()
        || s == "N/A"
        || s == "[N/A]"
        || s == "[Not Supported]"
        || s == "Not Supported"
        || s == "unknown"
    {
        return None;
    }
    s.parse().ok()
}

struct Shared {
    samples: Mutex<BTreeMap<String, Sample>>,
    power: Mutex<PowerLog>,
    db: Mutex<Db>,
    /// The live ssh process per server with the moment it was spawned, so
    /// something other than its own reader can end it. A reader blocked on a
    /// pipe that will never produce again cannot time itself out; the pipe has
    /// to be closed from outside. The spawn time is what separates a stream
    /// that has been connected and silent from one still waiting its turn at
    /// the rate gate.
    kids: Mutex<BTreeMap<String, (u64, Child)>>,
}

/// Columns published for each server. `gpus == 0` marks a slot with no data.
const COLS: [(&str, fn(&Row) -> f64); 6] = [
    ("w", |r| r.watts as f64),
    ("u", |r| r.util_avg as f64),
    ("x", |r| r.util_max as f64),
    ("t", |r| r.temp_max as f64),
    ("b", |r| r.busy as f64),
    ("g", |r| r.gpus as f64),
];

pub struct Collector {
    cfg: Arc<Config>,
    /// Watched by a worker whose key was rejected; see `park_until_changed`.
    cfg_path: Arc<std::path::PathBuf>,
    shared: Arc<Shared>,
    stop: Arc<AtomicBool>,
    handles: Vec<thread::JoinHandle<()>>,
}

impl Collector {
    /// `stats_dir` is where the history is kept. The caller passes it rather
    /// than it being derived from the working directory here: a launch that
    /// does not get the directory it was registered with would otherwise start
    /// a second, empty history somewhere else and go on writing to it, with
    /// nothing to say the old one had been left behind.
    pub fn new(cfg: Config, stats_dir: std::path::PathBuf, cfg_path: std::path::PathBuf) -> Collector {
        let mut samples = BTreeMap::new();
        for s in cfg.active() {
            samples.insert(s.name.clone(), Sample::default());
        }
        let power = PowerLog::new(cfg.power_points, cfg.power_log);
        let stats = Db::open(stats_dir, cfg.stats_period);
        Collector {
            cfg: Arc::new(cfg),
            cfg_path: Arc::new(cfg_path),
            shared: Arc::new(Shared {
                samples: Mutex::new(samples),
                kids: Mutex::new(BTreeMap::new()),
                power: Mutex::new(power),
                db: Mutex::new(stats),
            }),
            stop: Arc::new(AtomicBool::new(false)),
            handles: Vec::new(),
        }
    }

    pub fn start(&mut self) {
        let gate = Arc::new(Gate::new(
            self.cfg.min_gap,
            self.cfg.window,
            self.cfg.max_per_window,
        ));
        for s in self.cfg.active() {
            let cfg = Arc::clone(&self.cfg);
            let shared = Arc::clone(&self.shared);
            let stop = Arc::clone(&self.stop);
            let gate = Arc::clone(&gate);
            let cfg_path = Arc::clone(&self.cfg_path);
            let name = s.name.clone();
            self.handles.push(thread::spawn(move || {
                worker(cfg, cfg_path, shared, stop, gate, name);
            }));
        }
        let shared = Arc::clone(&self.shared);
        let stop = Arc::clone(&self.stop);
        self.handles
            .push(thread::spawn(move || Collector::watch_for_stalls(shared, stop)));
    }

    /// Restart a stream that has gone quiet.
    ///
    /// ssh keepalives catch a dead link, not a live one carrying nothing, and
    /// that is the case that actually happened: one host kept a healthy
    /// session while its remote loop stopped, so the sample froze with `Ok`
    /// still on it and eleven hours later the dashboard was still presenting
    /// those numbers as current.
    ///
    /// Killing the process closes the pipe, the reader unblocks, and the
    /// supervisor reconnects the same way it does after any other drop --
    /// through the rate gate, with the same backoff. No new path to the
    /// network is introduced, so the connection ceiling still holds.
    fn watch_for_stalls(shared: Arc<Shared>, stop: Arc<AtomicBool>) {
        while !stop.load(Ordering::SeqCst) {
            for _ in 0..15 {
                if stop.load(Ordering::SeqCst) {
                    return;
                }
                thread::sleep(Duration::from_secs(1));
            }
            let now = gate::now() as u64;
            let spawned: BTreeMap<String, u64> = shared
                .kids
                .lock()
                .unwrap()
                .iter()
                .map(|(k, (t, _))| (k.clone(), *t))
                .collect();
            let wedged: Vec<(String, String)> = {
                let smp = shared.samples.lock().unwrap();
                smp.iter()
                    .filter(|(k, v)| is_wedged(&v.status, v.ts, spawned.get(*k).copied(), now))
                    .map(|(k, v)| (k.clone(), v.error.clone()))
                    .collect()
            };
            for (name, why) in wedged {
                // A stream that is sending blocks with no GPU rows in them is
                // not silent, and saying so sent the last diagnosis looking
                // for a hung process that did not exist.
                if why.is_empty() {
                    eprintln!(
                        "{}   {}: silent for over {}s, restarting the stream",
                        crate::stamp(),
                        name,
                        STALE_AFTER_SEC
                    );
                } else {
                    eprintln!(
                        "{}   {}: no GPU rows for over {}s ({}), restarting the stream",
                        crate::stamp(),
                        name,
                        STALE_AFTER_SEC,
                        why
                    );
                }
                if let Some((_, c)) = shared.kids.lock().unwrap().get_mut(&name) {
                    let _ = c.kill();
                }
            }
        }
    }

    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }

    pub fn snapshot_json(&self, public: bool, cadence: Cadence) -> String {
        let samples = self.shared.samples.lock().unwrap();
        // listed(), not active(): the page shows hosts that are still being
        // set up, which the collector never connects to.
        let order = self.cfg.listed();
        write_snapshot(&self.cfg, &order, &samples, public, cadence)
    }

    pub fn samples(&self) -> BTreeMap<String, Sample> {
        self.shared.samples.lock().unwrap().clone()
    }

    pub fn config(&self) -> Arc<Config> {
        Arc::clone(&self.cfg)
    }

    /// The ranges the statistics view offers, including the all-time one.
    ///
    /// All-time is computed rather than fixed because its start is wherever the
    /// database happens to begin; on a fresh install that is today, and it
    /// lengthens on its own.
    pub fn stats_ranges(&self, now: u32) -> Vec<(&'static str, u32, usize)> {
        let mut v = db::STATS_RANGES.to_vec();
        let earliest = self.shared.db.lock().unwrap().earliest();
        // One hour is the floor: a span shorter than a single slot would make
        // an empty chart out of data that does exist.
        let span = earliest
            .map(|e| now.saturating_sub(e))
            .unwrap_or(0)
            .max(3600);
        v.push(("all", span, 200));
        v
    }

    /// Statistics for the page, as several fixed time grids.
    ///
    /// Columnar rather than an array of objects per point: the same numbers in
    /// about a third of the bytes, and the page plots columns anyway. Every
    /// server shares one slot grid per range, so the page can sum servers into
    /// racks without re-aligning timestamps.
    pub fn stats_json(&self, ranges: &[(&str, u32, usize)], now: u32) -> String {
        let d = self.shared.db.lock().unwrap();
        let active = self.cfg.active();
        let mut w = crate::json::Writer::new();
        w.raw("{");
        w.key("now");
        w.num(now as f64);
        w.raw(",");
        w.key("servers");
        w.raw("[");
        for (i, s) in active.iter().enumerate() {
            if i > 0 {
                w.raw(",");
            }
            w.raw("{");
            w.key("name");
            w.str(&s.name);
            w.raw(",");
            w.key("gpu");
            w.str(&s.gpu_model);
            w.raw(",");
            w.key("n_gpu");
            w.num(s.n_gpu as f64);
            w.raw(",");
            w.key("loc");
            w.str(&s.loc);
            w.raw("}");
        }
        w.raw("],");
        w.key("ranges");
        w.raw("{");
        for (ri, (label, span, buckets)) in ranges.iter().enumerate() {
            if ri > 0 {
                w.raw(",");
            }
            let buckets = (*buckets).max(1);
            let step = (span / buckets as u32).max(1);
            // Snap the grid to a step boundary so the slots do not shift under
            // the viewer every time the file is republished.
            let from = (now.saturating_sub(*span) / step) * step;
            w.key(label);
            w.raw("{");
            w.key("from");
            w.num(from as f64);
            w.raw(",");
            w.key("step");
            w.num(step as f64);
            w.raw(",");
            w.key("n");
            w.num(buckets as f64);
            w.raw(",");
            w.key("data");
            w.raw("{");
            for (i, s) in active.iter().enumerate() {
                if i > 0 {
                    w.raw(",");
                }
                // Eight samples per slot is far more than the average of a
                // slot needs, and it bounds the read for a range that may
                // cover a year.
                let rows = db::grid(
                    &d.range_strided(&s.name, from, now, buckets * 8),
                    from,
                    step,
                    buckets,
                );
                w.key(&s.name);
                w.raw("{");
                for (ci, col) in COLS.iter().enumerate() {
                    if ci > 0 {
                        w.raw(",");
                    }
                    w.key(col.0);
                    w.raw("[");
                    for (j, r) in rows.iter().enumerate() {
                        if j > 0 {
                            w.raw(",");
                        }
                        w.num((col.1)(r));
                    }
                    w.raw("]");
                }
                w.raw("}");
            }
            w.raw("}}");
        }
        w.raw("}}");
        w.buf
    }

    pub fn prune_db(&self, keep_days: i64) -> usize {
        let d = self.shared.db.lock().unwrap();
        d.prune(keep_days, gate::now() as i64)
    }

    pub fn db_info(&self) -> (u64, String) {
        let d = self.shared.db.lock().unwrap();
        (d.size_bytes(), d.dir().display().to_string())
    }
}

fn worker(
    cfg: Arc<Config>,
    cfg_path: Arc<std::path::PathBuf>,
    shared: Arc<Shared>,
    stop: Arc<AtomicBool>,
    gate: Arc<Gate>,
    name: String,
) {
    let mut fails = 0u32;
    // The reason the last attempt failed, kept across the backoff sleep. The
    // sleep used to overwrite it with "reconnecting in 300s", which is where
    // every published snapshot was taken from -- so the one thing worth
    // knowing lived on the sample for a fraction of a second and the page
    // always read "unreachable".
    let mut why = String::new();
    while !stop.load(Ordering::SeqCst) {
        let srv = match cfg.servers.iter().find(|s| s.name == name) {
            Some(s) => s.clone(),
            None => return,
        };
        set_state(&shared, &name, Status::Pending, "connecting");

        gate.acquire();
        if stop.load(Ordering::SeqCst) {
            return;
        }

        match session(&cfg, &srv, &shared, &stop) {
            Ok(_) => fails = 0,
            Err(e) => {
                // Say why, here, where a person can read it. The reason lives
                // on the sample, but the sample is not published with it --
                // ssh error text names hosts and accounts, so `public` drops
                // it -- and there is no other copy. A server would sit at DOWN
                // with nothing anywhere to say whether it was refused, timed
                // out, or had its key rejected.
                eprintln!("{}   {}: {}", crate::stamp(), name, e);
                set_state(&shared, &name, Status::Down, &e);
                why = e.clone();
                if needs_a_person(&e) {
                    eprintln!(
                        "{}   {}: not retrying until {} changes (re-provision the host)",
                        crate::stamp(),
                        name,
                        cfg_path.display()
                    );
                    set_state(&shared, &name, Status::Down, "key rejected; waiting for re-provisioning");
                    if !park_until_changed(&cfg_path, &stop) {
                        return;
                    }
                    eprintln!("{}   {}: config changed, trying once more", crate::stamp(), name);
                    fails = 0;
                    continue;
                }
            }
        }
        if stop.load(Ordering::SeqCst) {
            return;
        }
        fails += 1;
        // Back off so a powered-down or fail2ban'd host is not hammered --
        // retrying into a block is what extends it.
        let delay = (5u64 << fails.min(6)).min(300);
        set_state(
            &shared,
            &name,
            Status::Down,
            &if why.is_empty() {
                format!("reconnecting in {}s", delay)
            } else {
                format!("{} \u{2014} reconnecting in {}s", why, delay)
            },
        );
        for _ in 0..delay {
            if stop.load(Ordering::SeqCst) {
                return;
            }
            thread::sleep(Duration::from_secs(1));
        }
    }
}

/// Is this a failure that retrying cannot fix and only makes worse?
///
/// A rejected key is the dangerous one. Each attempt is a failed login in the
/// server's auth log, which is exactly what fail2ban counts, and the backoff
/// does not save us: once a host that used to work loses its authorized_keys
/// (a replaced /home disk did it), five-minute retries ran for ten days and
/// thousands of failures before anyone looked. Nothing on this side can fix
/// it; a person has to reinstall the key.
///
/// A changed host key is the same shape -- it never clears on its own -- and
/// it is the one case where connecting again would be the wrong thing to want.
pub fn needs_a_person(err: &str) -> bool {
    err.contains("Permission denied (")
        || err.contains("Too many authentication failures")
        || err.contains("Host key verification failed")
}

/// Wait until the config file is rewritten. False if asked to stop first.
///
/// Re-provisioning a host rewrites servers.json (it records `provisioned`),
/// so that is the signal that a retry might now succeed -- the worker comes
/// back without the collector being restarted, which would cost a connection
/// to every other server. A file that cannot be read counts as unchanged.
fn park_until_changed(path: &std::path::Path, stop: &AtomicBool) -> bool {
    let mtime = || std::fs::metadata(path).and_then(|m| m.modified()).ok();
    let seen = mtime();
    loop {
        for _ in 0..5 {
            if stop.load(Ordering::SeqCst) {
                return false;
            }
            thread::sleep(Duration::from_secs(1));
        }
        let now = mtime();
        if now.is_some() && now != seen {
            return true;
        }
    }
}

/// Text in the `###GPU` section that is not a GPU row: nvidia-smi's own
/// complaint, such as a card it cannot get a handle for. `None` if there is
/// none.
///
/// One unreadable card listed in `-i` makes nvidia-smi print only the error
/// and no rows for the healthy cards either, so the stream keeps sending
/// blocks with nothing in them. This is the only place the reason shows up.
pub fn gpu_errors(text: &str) -> Option<String> {
    let mut in_gpu = false;
    let mut errs: Vec<&str> = Vec::new();
    for line in text.lines() {
        if let Some(tag) = line.strip_prefix("###") {
            in_gpu = tag.trim() == "GPU";
            continue;
        }
        let line = line.trim();
        if !in_gpu || line.is_empty() {
            continue;
        }
        let p: Vec<&str> = line.split(',').collect();
        let is_row = p.len() >= 10 && p[0].trim().parse::<u32>().is_ok();
        if !is_row && !errs.contains(&line) {
            errs.push(line);
        }
    }
    if errs.is_empty() {
        return None;
    }
    let mut s = errs.join(" | ");
    if s.len() > 300 {
        let mut cut = 300;
        while !s.is_char_boundary(cut) {
            cut -= 1;
        }
        s.truncate(cut);
    }
    Some(s)
}

fn session(
    cfg: &Config,
    srv: &Server,
    shared: &Arc<Shared>,
    stop: &Arc<AtomicBool>,
) -> Result<(), String> {
    let mut ssh = Command::new("ssh");
    ssh.args(ssh_argv(cfg, srv))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null());
    crate::no_window(&mut ssh);
    let mut child: Child = ssh.spawn().map_err(|e| format!("spawn ssh: {}", e))?;

    let out = child.stdout.take().ok_or("no stdout")?;
    let mut errpipe = child.stderr.take();
    // Hand the process over before blocking on its output. From here on the
    // stall watchdog can close this pipe, which is the only thing that will
    // wake a reader whose far side has gone silent for good.
    shared
        .kids
        .lock()
        .unwrap()
        .insert(srv.name.clone(), (gate::now() as u64, child));
    let reader = BufReader::new(out);
    let mut buf = String::new();
    let mut last_host: Option<Host> = None;
    let mut got_any = false;
    let mut gpu_err: Option<String> = None;

    for line in reader.lines() {
        if stop.load(Ordering::SeqCst) {
            reap(shared, &srv.name);
            return Ok(());
        }
        let line = match line {
            Ok(l) => l,
            Err(e) => {
                reap(shared, &srv.name);
                return Err(format!("read: {}", e));
            }
        };
        if line.trim() == "###END" {
            let (gpus, host, _) = parse_block(&buf);
            let err = gpu_errors(&buf);
            buf.clear();
            // Logged when it changes, not every second it persists.
            if err != gpu_err {
                match &err {
                    Some(e) => eprintln!("{}   {}: nvidia-smi: {}", crate::stamp(), srv.name, e),
                    None => eprintln!("{}   {}: nvidia-smi errors cleared", crate::stamp(), srv.name),
                }
                gpu_err = err;
            }
            if let Some(h) = host {
                last_host = Some(h);
            }
            if !gpus.is_empty() {
                got_any = true;
                commit(shared, &srv.name, gpus, last_host.clone());
            } else if let Some(e) = &gpu_err {
                // Status is left alone so the stall watchdog still restarts
                // the stream -- a restart is what picks up an edited
                // ~/.hil-gpus -- but it can now say why.
                set_error(shared, &srv.name, &format!("nvidia-smi: {}", e));
            }
            continue;
        }
        buf.push_str(&line);
        buf.push('\n');
        if buf.len() > 256 * 1024 {
            buf.clear(); // runaway remote output; resync on the next ###END
        }
    }

    // stdout closed: the remote command exited or the link dropped.
    let mut err = String::new();
    if let Some(mut e) = errpipe.take() {
        use std::io::Read;
        let _ = e.read_to_string(&mut err);
    }
    reap(shared, &srv.name);
    // The remote complaint, if there was one, beats whatever ssh said last:
    // after a watchdog kill that is only a line about the terminal.
    if let Some(e) = gpu_err {
        return Err(format!("nvidia-smi: {}", e));
    }
    Err(ssh_complaint(&err, got_any))
}

/// Pick the line of ssh's stderr that says what went wrong.
///
/// The last line is the wrong answer. ssh signs off with "Connection to HOST
/// closed." however the session ended, so that is what every failure looked
/// like -- including the one that mattered, where the line two above it read
/// "Password change required but no TTY available." and three servers spent a
/// day filed under "unreachable".
fn ssh_complaint(stderr: &str, got_any: bool) -> String {
    stderr
        .lines()
        .rev()
        .find(|l| {
            let t = l.trim();
            !t.is_empty()
                && !t.contains("Pseudo-terminal")
                && !t.contains("PTY allocation request failed")
                && !(t.starts_with("Connection to ") && t.ends_with("closed."))
                // OpenSSH 10's post-quantum advisory -- four lines of it, and
                // printed on connections that go on to work perfectly well.
                && !t.starts_with("**")
        })
        .map(str::trim)
        .unwrap_or(if got_any { "stream ended" } else { "no data" })
        .to_string()
}

/// Should this stream be torn down and started again?
///
/// Two shapes of the same fault, and neither of them ends on its own:
///
///   - `Ok` with a timestamp that stopped advancing. The stream delivered for
///     a while and then the far side went quiet, leaving the last readings in
///     place with `Ok` still on them.
///   - `Pending` with a live ssh process and no first block at all. Same
///     cause, caught before anything ever arrived, so there is no timestamp to
///     measure and the sample never leaves `Pending`.
///
/// `Pending` with no process is a stream still waiting its turn at the rate
/// gate -- at startup that is half a minute for the last of thirteen -- and is
/// not a fault. That is the whole reason the spawn time is recorded.
fn is_wedged(status: &Status, ts: u64, spawned_at: Option<u64>, now: u64) -> bool {
    match status {
        Status::Ok => ts > 0 && now.saturating_sub(ts) > STALE_AFTER_SEC,
        Status::Pending => {
            spawned_at.map_or(false, |t| now.saturating_sub(t) > STALE_AFTER_SEC)
        }
        _ => false,
    }
}

/// Take the process back out of `Shared` and make sure it is gone.
///
/// Called on every exit from a session, including the one the watchdog caused:
/// killing a process that has already exited is harmless, and leaving a slot
/// behind would let a later kill land on a pid that no longer belongs to us.
fn reap(shared: &Arc<Shared>, name: &str) {
    if let Some((_, mut c)) = shared.kids.lock().unwrap().remove(name) {
        let _ = c.kill();
        let _ = c.wait();
    }
}

fn commit(shared: &Arc<Shared>, name: &str, gpus: Vec<Gpu>, host: Option<Host>) {
    let watts: f64 = gpus.iter().filter_map(|g| g.power).sum();
    let has_power = gpus.iter().any(|g| g.power.is_some());

    let hist = {
        let mut p = shared.power.lock().unwrap();
        if has_power {
            p.record(name, watts, &gpus);
        }
        p.series(name)
    };

    // Statistics store. Throttled inside Db::append, so calling it every
    // second is fine -- it writes one row per stats_period.
    if !gpus.is_empty() {
        let n = gpus.len() as u32;
        let util_sum: f64 = gpus.iter().filter_map(|g| g.util).sum();
        let mem_used: f64 = gpus.iter().filter_map(|g| g.mem_used).sum();
        let mem_tot: f64 = gpus.iter().filter_map(|g| g.mem_total).sum();
        let row = Row {
            ts: gate::now() as u32,
            watts: watts.round().clamp(0.0, 65535.0) as u16,
            watt_cap: gpus.iter().filter_map(|g| g.power_limit).sum::<f64>()
                .round().clamp(0.0, 65535.0) as u16,
            util_avg: (util_sum / n as f64).round().clamp(0.0, 100.0) as u8,
            util_max: gpus.iter().filter_map(|g| g.util).fold(0.0f64, f64::max)
                .round().clamp(0.0, 100.0) as u8,
            temp_max: gpus.iter().filter_map(|g| g.temp).fold(0.0f64, f64::max)
                .round().clamp(0.0, 255.0) as u8,
            gpus: n.min(255) as u8,
            busy: gpus.iter().filter(|g| crate::model::gpu_is_busy(g)).count().min(255) as u8,
            mem_pct: if mem_tot > 0.0 {
                ((mem_used / mem_tot) * 1000.0).round().clamp(0.0, 1000.0) as u16
            } else { 0 },
        };
        if let Ok(mut d) = shared.db.lock() {
            let _ = d.append(name, row);
        }
    }

    let mut s = shared.samples.lock().unwrap();
    let prev = s.get(name).cloned().unwrap_or_default();
    let mut gpus = gpus;
    // procs only arrive on slow blocks; keep the previous counts on fast ones
    // so the "N jobs" label does not blink out every second.
    if gpus.iter().all(|g| g.procs.is_empty()) {
        for g in &mut gpus {
            if let Some(old) = prev.gpus.iter().find(|o| o.index == g.index) {
                g.procs = old.procs.clone();
            }
        }
    }
    s.insert(
        name.to_string(),
        Sample {
            status: Status::Ok,
            error: String::new(),
            ts: gate::now() as u64,
            gpus,
            host: host.unwrap_or(prev.host),
            watts: if has_power { Some(watts) } else { None },
            watt_history: hist,
        },
    );
}

fn set_error(shared: &Arc<Shared>, name: &str, err: &str) {
    if let Some(x) = shared.samples.lock().unwrap().get_mut(name) {
        x.error = err.to_string();
    }
}

fn set_state(shared: &Arc<Shared>, name: &str, st: Status, err: &str) {
    let mut s = shared.samples.lock().unwrap();
    if let Some(x) = s.get_mut(name) {
        // Keep the last good numbers on screen while reconnecting; only the
        // status and the age change.
        x.status = st;
        x.error = err.to_string();
    }
}

#[cfg(test)]
mod tests {
    const T: u64 = STALE_AFTER_SEC;

    #[test]
    fn a_stream_that_went_quiet_is_restarted() {
        // Delivered, then stopped. The sample still says Ok.
        assert!(!is_wedged(&Status::Ok, 1_000, None, 1_000 + T));
        assert!(is_wedged(&Status::Ok, 1_000, None, 1_000 + T + 1));
    }

    #[test]
    fn a_stream_that_never_delivered_is_restarted_too() {
        // Connected -- there is a process -- but no first block ever arrived,
        // so ts is still zero and the sample never leaves Pending.
        assert!(!is_wedged(&Status::Pending, 0, Some(1_000), 1_000 + T));
        assert!(is_wedged(&Status::Pending, 0, Some(1_000), 1_000 + T + 1));
    }

    #[test]
    fn waiting_at_the_rate_gate_is_not_a_fault() {
        // Pending with no process means the connection has not been made yet.
        // At startup the last of thirteen waits half a minute for its turn;
        // killing something here would be killing nothing, forever.
        assert!(!is_wedged(&Status::Pending, 0, None, 9_999_999));
    }

    #[test]
    fn a_server_already_known_to_be_down_is_left_to_its_backoff() {
        // The supervisor is already sleeping before its next attempt. Nothing
        // to kill, and pretending otherwise would fight the backoff that keeps
        // a powered-off host from being hammered.
        assert!(!is_wedged(&Status::Down, 1_000, None, 9_999_999));
        assert!(!is_wedged(&Status::NoGpu, 1_000, Some(1_000), 9_999_999));
    }

    #[test]
    fn a_fresh_sample_with_no_timestamp_is_not_restarted() {
        assert!(!is_wedged(&Status::Ok, 0, None, 9_999_999));
    }

    use super::*;

    const BLOCK: &str = "\
###GPU
0, NVIDIA GeForce RTX 3090, GPU-aaa, 97, 21916, 24576, 249.46, 250.00, 69, 83
1, NVIDIA GeForce RTX 3090, GPU-bbb, 0, 1, 24576, [N/A], [N/A], 46, 58
###PROC
GPU-aaa, 3584667, 21910
###LOAD
12.44 9.87 8.10 5/2411 31999
###NPROC
48
###MEM
Mem:  515000 312000 1200
###DISK
/dev/sda2 3844280832 1122334455 2721946377 30% /
###UP
1728394
";

    #[test]
    fn parses_a_full_block() {
        let (gpus, host, procs) = parse_block(BLOCK);
        assert_eq!(gpus.len(), 2);
        assert_eq!(gpus[0].util, Some(97.0));
        assert_eq!(gpus[0].power, Some(249.46));
        assert_eq!(gpus[1].power, None, "[N/A] must become None, not 0");
        assert_eq!(gpus[0].procs, vec![21910.0]);
        assert!(gpus[1].procs.is_empty());
        let h = host.expect("host stats present");
        assert_eq!(h.nproc, 48);
        assert_eq!(h.load1, Some(12.44));
        assert_eq!(h.ram_total_mb, Some(515000.0));
        assert!(procs.is_some());
    }

    #[test]
    fn fast_block_has_no_host_stats() {
        let fast = "###GPU\n0, X, GPU-a, 50, 1, 2, 10, 20, 30, 40\n";
        let (gpus, host, procs) = parse_block(fast);
        assert_eq!(gpus.len(), 1);
        assert!(host.is_none(), "caller must merge the last slow block");
        assert!(procs.is_none());
    }

    #[test]
    fn a_card_nvidia_smi_cannot_open_is_reported() {
        // What a server with one dead card actually sent: blocks keep arriving,
        // with no rows in them.
        let b = "###GPU\nUnable to determine the device handle for GPU0000:3D:00.0: Unknown Error\n";
        let (gpus, _, _) = parse_block(b);
        assert!(gpus.is_empty());
        assert_eq!(
            gpu_errors(b).as_deref(),
            Some("Unable to determine the device handle for GPU0000:3D:00.0: Unknown Error")
        );
    }

    #[test]
    fn healthy_rows_and_other_sections_are_not_errors() {
        assert_eq!(gpu_errors(BLOCK), None);
        assert_eq!(gpu_errors("###GPU\n###END\n"), None);
    }

    #[test]
    fn a_partial_failure_still_names_the_bad_card() {
        let b = "###GPU\n0, X, GPU-a, 50, 1, 2, 10, 20, 30, 40\nUnable to determine the device handle for GPU0000:3F:00.0: Unknown Error\n";
        assert_eq!(parse_block(b).0.len(), 1);
        assert!(gpu_errors(b).unwrap().contains("3F:00.0"));
    }

    #[test]
    fn a_rejected_key_is_not_retried() {
        assert!(needs_a_person("sukim@10.0.0.1: Permission denied (publickey,password)."));
        assert!(needs_a_person("Received disconnect: Too many authentication failures"));
        assert!(needs_a_person("Host key verification failed."));
    }

    #[test]
    fn ordinary_outages_keep_their_backoff() {
        // A powered-off or rebooting host comes back by itself; parking it
        // would leave it dark until someone touched servers.json.
        for e in [
            "ssh: connect to host 10.0.0.1 port 22: Connection timed out",
            "ssh: connect to host 10.0.0.1 port 22: Connection refused",
            "Connection to 10.0.0.1 closed.",
            "stream ended",
            "no data",
            "nvidia-smi: Unable to determine the device handle for GPU0000:3D:00.0: Unknown Error",
        ] {
            assert!(!needs_a_person(e), "{}", e);
        }
    }

    /// The stderr of a real hi22 session on 2026-12-11, in order.
    const EXPIRED: &str = "\
Pseudo-terminal will not be allocated because stdin is not a terminal.
** WARNING: connection is not using a post-quantum key exchange algorithm.
** This session may be vulnerable to \"store now, decrypt later\" attacks.
** The server may need to be upgraded. See https://openssh.com/pq.html
WARNING: Your password has expired.
Password change required but no TTY available.
Connection to hi22.snu.ac.kr closed.
";

    #[test]
    fn the_reason_beats_sshs_sign_off() {
        assert_eq!(
            ssh_complaint(EXPIRED, false),
            "Password change required but no TTY available."
        );
    }

    #[test]
    fn an_expired_password_is_recognised_as_such() {
        assert!(crate::model::password_expired(&ssh_complaint(EXPIRED, false)));
        assert!(!crate::model::password_expired(
            "ssh: connect to host hi14.snu.ac.kr port 22: Connection timed out"
        ));
    }

    #[test]
    fn an_expired_password_is_retried_rather_than_parked() {
        // The key is accepted, so the attempt is a *successful* publickey auth
        // -- nothing fail2ban counts. Parking it would mean the host stayed
        // dark after someone with root finally ran `chage -M -1`.
        assert!(!needs_a_person(&ssh_complaint(EXPIRED, false)));
    }

    #[test]
    fn a_session_that_only_ever_signed_off_still_says_something() {
        // Nothing but the epilogue: fall through to the generic reason rather
        // than to an empty string.
        assert_eq!(
            ssh_complaint("Connection to hi22.snu.ac.kr closed.\n", true),
            "stream ended"
        );
        assert_eq!(ssh_complaint("", false), "no data");
    }

    #[test]
    fn the_post_quantum_advisory_is_not_a_failure() {
        // It is printed on healthy connections too, so it must never become
        // the reason a server is shown as down.
        let s = "** WARNING: connection is not using a post-quantum key exchange algorithm.\n\
                 ssh: connect to host hi14.snu.ac.kr port 22: Connection timed out\n";
        assert_eq!(
            ssh_complaint(s, false),
            "ssh: connect to host hi14.snu.ac.kr port 22: Connection timed out"
        );
    }

    #[test]
    fn a_parked_worker_wakes_when_the_config_is_rewritten() {
        let p = std::env::temp_dir().join(format!("hilmon-park-{}.json", std::process::id()));
        std::fs::write(&p, "{}").unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let (p2, s2) = (p.clone(), Arc::clone(&stop));
        let t = thread::spawn(move || park_until_changed(&p2, &s2));
        thread::sleep(Duration::from_millis(1500));
        // Some filesystems keep whole-second mtimes; make the change visible.
        let later = std::time::SystemTime::now() + Duration::from_secs(10);
        std::fs::File::options().write(true).open(&p).unwrap().set_modified(later).unwrap();
        assert!(t.join().unwrap(), "should wake on the rewrite");

        stop.store(true, Ordering::SeqCst);
        assert!(!park_until_changed(&p, &stop), "should give up when stopping");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn identity_is_pinned_in_argv() {
        let cfg = Config {
            ssh_user: "sukim".into(), public_mode: true,
            min_gap: 2.5, window: 10.0, max_per_window: 5, connect_timeout: 6,
            power_points: 10, power_log: false, stats_period: 10, stats_keep_days: 365,
            servers: vec![], racks: vec![],
        };
        let s = Server {
            name: "hi14".into(), host: "h".into(), port: 2222,
            gpu_model: String::new(), n_gpu: 1, loc: String::new(),
            user: None,
            identity: Some("~/.ssh/hil_monitor".into()),
            enabled: true, pin_address: false, note: String::new(),
            preparing: false,
        };
        let a = ssh_argv(&cfg, &s);
        assert!(a.contains(&"IdentitiesOnly=yes".to_string()));
        assert!(a.iter().any(|x| x.ends_with("hil_monitor")));
        assert!(a.contains(&"2222".to_string()));
        assert_eq!(a.last().unwrap(), "sukim@h");
    }

    #[test]
    fn a_host_can_override_the_login() {
        // The B300 nodes are shared with other groups; the account there
        // is not the one used on the lab's own machines.
        let cfg = Config {
            ssh_user: "sukim".into(), public_mode: true,
            min_gap: 2.5, window: 10.0, max_per_window: 5, connect_timeout: 6,
            power_points: 10, power_log: false, stats_period: 10, stats_keep_days: 365,
            servers: vec![], racks: vec![],
        };
        let s = Server {
            name: "B300-1".into(), host: "h".into(), port: 22,
            gpu_model: String::new(), n_gpu: 8, loc: String::new(),
            user: Some("hil".into()),
            identity: None,
            enabled: true, pin_address: false, note: String::new(),
            preparing: false,
        };
        assert_eq!(ssh_argv(&cfg, &s).last().unwrap(), "hil@h");
    }
}
