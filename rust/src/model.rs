// Copyright (c) 2026 Seonuk Kim, Human Interface Laboratory, Seoul National University
// SPDX-License-Identifier: MIT
//! Config, sample types, and the snapshot the dashboard consumes.

use crate::json::{self, Value, Writer};
use std::collections::BTreeMap;

#[derive(Debug, Clone)]
pub struct Server {
    pub name: String,
    pub host: String,
    pub port: u16,
    pub gpu_model: String,
    pub n_gpu: usize,
    pub loc: String,
    /// Login for this host when it is not the config-wide `ssh_user`. The B300
    /// nodes are shared with other groups and the account we are given there is
    /// not the one we use on the lab's own machines.
    pub user: Option<String>,
    pub identity: Option<String>,
    /// Listed on the page but never connected to. A machine that is being set
    /// up is not the same thing as one that is down, and it is not the same
    /// thing as one we have hidden: people want to see that it is coming.
    pub preparing: bool,
    pub enabled: bool,
    pub pin_address: bool,
    pub note: String,
}

#[derive(Debug, Clone)]
pub struct Rack {
    pub room: String,
    pub short: String,
    pub slots: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub ssh_user: String,
    pub public_mode: bool,
    pub min_gap: f64,
    pub window: f64,
    pub max_per_window: usize,
    pub connect_timeout: u64,
    pub power_points: usize,
    pub power_log: bool,
    pub stats_period: u32,
    pub stats_keep_days: i64,
    pub servers: Vec<Server>,
    pub racks: Vec<Rack>,
}

impl Config {
    pub fn load(path: &str) -> Result<Config, String> {
        let raw = std::fs::read_to_string(path).map_err(|e| format!("{}: {}", path, e))?;
        let v = json::parse(&raw)?;

        let mut servers = Vec::new();
        for s in v.get("servers").and_then(|x| x.as_arr()).unwrap_or(&vec![]) {
            let name = s.str_or("name", "").to_string();
            let host = s.str_or("host", "").to_string();
            let pin = s.bool_or("pin_address", false);

            // Same guard as the Python loader: hi23 has no DNS record at all,
            // so a hostname there means someone "tidied up" the config and
            // silently took the host offline. Fail loudly instead.
            if pin && !host.chars().all(|c| c.is_ascii_digit() || c == '.' || c == ':') {
                return Err(format!(
                    "{}: host {:?} is pinned to a literal IP but looks like a hostname.\n  {}",
                    name,
                    host,
                    s.str_or("note", "")
                ));
            }

            servers.push(Server {
                name,
                host,
                port: s.num_or("port", 22.0) as u16,
                gpu_model: s.str_or("gpu", "").to_string(),
                n_gpu: s.num_or("n_gpu", 0.0) as usize,
                loc: s.str_or("loc", "").to_string(),
                user: s.get("user").and_then(|x| x.as_str()).map(String::from),
                identity: s.get("identity").and_then(|x| x.as_str()).map(String::from),
                preparing: s.bool_or("preparing", false),
                enabled: s.bool_or("enabled", true),
                pin_address: pin,
                note: s.str_or("note", "").to_string(),
            });
        }

        let mut racks = Vec::new();
        for r in v.get("racks").and_then(|x| x.as_arr()).unwrap_or(&vec![]) {
            racks.push(Rack {
                room: r.str_or("room", "").to_string(),
                short: r.str_or("short", "").to_string(),
                slots: r
                    .get("slots")
                    .and_then(|x| x.as_arr())
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default(),
            });
        }

        Ok(Config {
            ssh_user: v.str_or("ssh_user", "sukim").to_string(),
            public_mode: v.bool_or("public_mode", true),
            min_gap: v.num_or("min_ssh_interval_sec", crate::gate::DEFAULT_MIN_GAP),
            window: v.num_or("ssh_rate_window_sec", crate::gate::DEFAULT_WINDOW),
            max_per_window: v.num_or(
                "ssh_max_per_window",
                crate::gate::DEFAULT_MAX_PER_WINDOW as f64,
            ) as usize,
            connect_timeout: v.num_or("ssh_connect_timeout", 6.0) as u64,
            power_points: v.num_or("power_history_points", 120.0) as usize,
            power_log: v.bool_or("power_log", true),
            // 10s rows: the statistics view cannot resolve finer, and
            // 1 Hz would be 1.4 MB per server per day.
            stats_period: v.num_or("stats_period_sec", 10.0) as u32,
            stats_keep_days: v.num_or("stats_keep_days", 365.0) as i64,
            servers,
            racks,
        })
    }

    /// Hosts to connect to.
    pub fn active(&self) -> Vec<&Server> {
        self.sorted(|s| s.enabled)
    }

    /// Hosts to show, which includes the ones still being set up.
    pub fn listed(&self) -> Vec<&Server> {
        self.sorted(|s| s.enabled || s.preparing)
    }

    fn sorted(&self, keep: impl Fn(&Server) -> bool) -> Vec<&Server> {
        let fam = self.family_order();
        let mut v: Vec<&Server> = self.servers.iter().filter(|s| keep(s)).collect();
        v.sort_by_key(|s| {
            let (n, name) = sort_key(&s.name);
            (*fam.get(&family(&s.name)).unwrap_or(&usize::MAX), n, name)
        });
        v
    }

    /// Families in the order they first appear in servers.json.
    ///
    /// Sorting on the number alone put B300-1 after hi30, because it compares
    /// 3001 with 30. Rather than add a sort field that nobody will remember to
    /// set, the file's own order decides which family comes first and the
    /// number keeps ordering the machines inside it.
    fn family_order(&self) -> BTreeMap<String, usize> {
        let mut m = BTreeMap::new();
        for s in &self.servers {
            let f = family(&s.name);
            let next = m.len();
            m.entry(f).or_insert(next);
        }
        m
    }
}

/// The leading letters of a name: `hi14` -> `hi`, `B300-1` -> `b`.
pub fn family(name: &str) -> String {
    name.chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// hi9 must sort before hi14, so compare the numeric part first.
pub fn sort_key(name: &str) -> (u32, String) {
    let digits: String = name.chars().filter(|c| c.is_ascii_digit()).collect();
    (digits.parse().unwrap_or(0), name.to_string())
}

#[derive(Debug, Clone, Default)]
pub struct Gpu {
    pub index: u32,
    pub name: String,
    pub util: Option<f64>,
    pub mem_used: Option<f64>,
    pub mem_total: Option<f64>,
    pub power: Option<f64>,
    pub power_limit: Option<f64>,
    pub temp: Option<f64>,
    pub fan: Option<f64>,
    pub procs: Vec<f64>, // per-process memory only; identity never leaves the host
}

#[derive(Debug, Clone, Default)]
pub struct Host {
    pub load1: Option<f64>,
    pub nproc: u32,
    pub ram_total_mb: Option<f64>,
    pub ram_used_mb: Option<f64>,
    pub disk_total_kb: Option<f64>,
    pub disk_used_kb: Option<f64>,
    pub uptime_sec: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Status {
    Ok,
    Pending,
    Down,
    NoGpu,
    /// Connected, but the far side stopped talking. See `STALE_AFTER_SEC`.
    Stale,
    /// Not connected to at all yet -- the host is still being set up.
    Setup,
}

/// How long a sample may go without advancing before it stops counting as live.
///
/// An ssh session can stay perfectly healthy while the command on the other end
/// stops producing -- a wedged nvidia-smi is the usual way -- and then nothing
/// reports a problem. ssh sees a live connection, our reader simply blocks, and
/// the sample keeps its last values with `Ok` still on them. Published as-is,
/// hours-old numbers are indistinguishable from current ones.
///
/// The remote emits once a second, so this is two orders of magnitude of slack.
pub const STALE_AFTER_SEC: u64 = 120;

/// The status to publish, which is not always the status on the sample.
pub fn effective_status(smp: &Sample, now: u64) -> Status {
    if smp.status == Status::Ok && smp.ts > 0 && now.saturating_sub(smp.ts) > STALE_AFTER_SEC {
        Status::Stale
    } else {
        smp.status.clone()
    }
}

impl Status {
    pub fn as_str(&self) -> &'static str {
        match self {
            Status::Ok => "ok",
            Status::Pending => "pending",
            Status::Down => "down",
            Status::NoGpu => "nogpu",
            Status::Stale => "stale",
            Status::Setup => "setup",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Sample {
    pub status: Status,
    pub error: String,
    pub ts: u64,
    pub gpus: Vec<Gpu>,
    pub host: Host,
    pub watts: Option<f64>,
    pub watt_history: Vec<f64>,
}

impl Default for Sample {
    fn default() -> Self {
        Sample {
            status: Status::Pending,
            error: "연결 중".into(),
            ts: 0,
            gpus: Vec::new(),
            host: Host::default(),
            watts: None,
            watt_history: Vec::new(),
        }
    }
}

pub fn gpu_is_busy(g: &Gpu) -> bool {
    g.util.unwrap_or(0.0) >= 5.0 || g.mem_used.unwrap_or(0.0) > 512.0
}

/// Has the account's password aged out on the far side?
///
/// `/etc/login.defs` on the lab machines carries `PASS_MAX_DAYS 90`, and the
/// monitoring account is key-only with a locked password -- so ninety days
/// after it was created sshd accepts the key, PAM declares the password
/// expired, and the session is refused before the stream ever starts. There is
/// nothing to retry and nothing wrong with the network; a person with root has
/// to run `chage -M -1`. hi15, hi22 and hi24 all fell off within the same
/// second of a collector restart this way, each reporting "unreachable".
///
/// Deliberately NOT part of `needs_a_person`: parking the worker would stop it
/// noticing the fix. Reconnecting every five minutes costs one *successful*
/// publickey auth, which no fail2ban rule counts, so the host comes back on
/// its own the moment the aging is cleared.
pub fn password_expired(err: &str) -> bool {
    err.contains("password has expired")
        || err.contains("Password change required")
        || err.contains("password expired")
}

/// Serialise the snapshot exactly as the dashboard expects.
///
/// `public` drops everything that identifies the network or a person. Unlike a
/// front-end auth check, this cannot be bypassed: the bytes never exist.
/// How often the published files are actually refreshed.
///
/// It goes into the snapshot so the page can poll at the rate the data
/// changes instead of guessing. Every fetch is a billed read on the object
/// store, so a 1 Hz poll of a file rewritten every five seconds spends five
/// reads to learn something once.
#[derive(Clone, Copy, Debug)]
pub struct Cadence {
    pub publish_sec: u64,
    pub stats_sec: u64,
}

impl Default for Cadence {
    /// What `--serve` offers: the snapshot is rendered per request, so it is
    /// as current as the collector itself.
    fn default() -> Cadence {
        Cadence { publish_sec: 1, stats_sec: 60 }
    }
}

pub fn write_snapshot(
    cfg: &Config,
    order: &[&Server],
    samples: &BTreeMap<String, Sample>,
    public: bool,
    cadence: Cadence,
) -> String {
    let mut total = 0usize;
    let mut busy = 0usize;
    let mut up = 0usize;
    // The headline age answers "how current is this page", so it comes from
    // the freshest live server, not the least fresh one. Taking the minimum
    // made one disconnected host speak for the whole cluster: twelve servers
    // current to the second, and the header saying eleven hours. Each server's
    // own state is already on its own card, which is where it belongs.
    //
    // The fallback keeps the "collector is dead" banner working: if nothing is
    // live there is no live timestamp to use, and the newest of whatever is
    // left still shows how long ago that was.
    let mut newest_live: Option<u64> = None;
    let mut newest_any: Option<u64> = None;
    let now = crate::gate::now() as u64;

    for s in order {
        // A host still being set up has no data and is not expected to answer.
        // Counting it would make "15/16" mean one server is in trouble.
        if s.preparing {
            continue;
        }
        if let Some(smp) = samples.get(&s.name) {
            if smp.ts > 0 {
                newest_any = Some(newest_any.map_or(smp.ts, |o: u64| o.max(smp.ts)));
            }
            if effective_status(smp, now) == Status::Ok {
                up += 1;
                for g in &smp.gpus {
                    total += 1;
                    if gpu_is_busy(g) {
                        busy += 1;
                    }
                }
                if smp.ts > 0 {
                    newest_live = Some(newest_live.map_or(smp.ts, |o: u64| o.max(smp.ts)));
                }
            }
        }
    }

    let mut w = Writer::new();
    w.raw("{");
    w.key("generated_at");
    w.num(newest_live.or(newest_any).unwrap_or(0) as f64);
    w.raw(",");
    w.key("poll_interval_sec");
    w.num(cadence.publish_sec as f64);
    w.raw(",");
    w.key("stats_interval_sec");
    w.num(cadence.stats_sec as f64);

    w.raw(",");
    w.key("racks");
    w.raw("[");
    for (i, r) in cfg.racks.iter().enumerate() {
        if i > 0 {
            w.raw(",");
        }
        w.raw("{");
        w.key("room");
        w.str(&r.room);
        w.raw(",");
        w.key("short");
        w.str(&r.short);
        w.raw(",");
        w.key("slots");
        w.raw("[");
        for (j, s) in r.slots.iter().enumerate() {
            if j > 0 {
                w.raw(",");
            }
            w.str(s);
        }
        w.raw("]}");
    }
    w.raw("]");

    w.raw(",");
    w.key("summary");
    w.raw("{");
    w.key("servers_total");
    // Not order.len(): the list now carries hosts that are only being shown,
    // and "15 of 16" would read as one machine in trouble.
    w.num(order.iter().filter(|s| !s.preparing).count() as f64);
    w.raw(",");
    w.key("servers_up");
    w.num(up as f64);
    w.raw(",");
    w.key("gpus_total");
    w.num(total as f64);
    w.raw(",");
    w.key("gpus_busy");
    w.num(busy as f64);
    w.raw(",");
    w.key("gpus_free");
    w.num((total - busy) as f64);
    w.raw("}");

    w.raw(",");
    w.key("servers");
    w.raw("[");
    for (i, s) in order.iter().enumerate() {
        if i > 0 {
            w.raw(",");
        }
        let d = Sample::default();
        let smp = samples.get(&s.name).unwrap_or(&d);
        let st = if s.preparing {
            Status::Setup
        } else {
            effective_status(smp, now)
        };
        write_server(&mut w, s, smp, st, public);
    }
    w.raw("]");

    if public {
        w.raw(",");
        w.key("redacted");
        w.raw("true");
    }
    w.raw("}");
    w.buf
}

fn write_server(w: &mut Writer, s: &Server, smp: &Sample, status: Status, public: bool) {
    w.raw("{");
    w.key("name");
    w.str(&s.name);
    w.raw(",");
    w.key("gpu_model");
    w.str(&s.gpu_model);
    w.raw(",");
    w.key("n_gpu_expected");
    w.num(s.n_gpu as f64);
    w.raw(",");
    w.key("loc");
    w.str(&s.loc);
    w.raw(",");
    w.key("ts");
    w.num(smp.ts as f64);
    w.raw(",");
    w.key("status");
    w.str(status.as_str());

    if !public {
        // Internal mode keeps the address and the raw error, which is what
        // --check needs to be diagnosable.
        w.raw(",");
        w.key("host");
        w.str(&s.host);
        w.raw(",");
        w.key("port");
        w.num(s.port as f64);
        if !s.note.is_empty() {
            w.raw(",");
            w.key("note");
            w.str(&s.note);
        }
    }

    // Keyed off the status being published, not the one on the sample. A host
    // being set up carries a default sample that still says Pending, and
    // "연결 중" on a machine nothing has dialled is simply untrue.
    if status != Status::Ok {
        w.raw(",");
        w.key("error");
        if public {
            // An SSH error string echoes the host and port back, so the public
            // payload gets a fixed phrase per status instead.
            w.str(if password_expired(&smp.error) {
                // Its own phrase, not "unreachable". The host answers, the key
                // is accepted, and then PAM refuses the session -- so everyone
                // reading "unreachable" went looking at the network, which was
                // fine. The phrase names neither host nor account.
                "계정 비밀번호 만료"
            } else {
                match status {
                    Status::Pending => "연결 중",
                    Status::Setup => "오픈 준비 중",
                    Status::Stale => "응답 지연",
                    Status::NoGpu => "no GPU reported",
                    _ => "unreachable",
                }
            });
        } else {
            w.str(&smp.error);
        }
    }

    if let Some(v) = smp.host.load1 {
        w.raw(",");
        w.key("load1");
        w.num(v);
    }
    if smp.host.nproc > 0 {
        w.raw(",");
        w.key("nproc");
        w.num(smp.host.nproc as f64);
    }
    for (k, v) in [
        ("ram_total_mb", smp.host.ram_total_mb),
        ("ram_used_mb", smp.host.ram_used_mb),
        ("disk_total_kb", smp.host.disk_total_kb),
        ("disk_used_kb", smp.host.disk_used_kb),
        ("uptime_sec", smp.host.uptime_sec),
    ] {
        if let Some(x) = v {
            w.raw(",");
            w.key(k);
            w.num(x);
        }
    }

    if let Some(v) = smp.watts {
        w.raw(",");
        w.key("watts");
        w.num(v);
    }
    if !smp.watt_history.is_empty() {
        w.raw(",");
        w.key("watt_history");
        w.raw("[");
        for (i, v) in smp.watt_history.iter().enumerate() {
            if i > 0 {
                w.raw(",");
            }
            w.num(v.round());
        }
        w.raw("]");
    }

    if !smp.gpus.is_empty() {
        w.raw(",");
        w.key("gpus");
        w.raw("[");
        for (i, g) in smp.gpus.iter().enumerate() {
            if i > 0 {
                w.raw(",");
            }
            w.raw("{");
            w.key("index");
            w.num(g.index as f64);
            w.raw(",");
            w.key("name");
            w.str(&g.name);
            w.raw(",");
            w.key("util");
            w.opt_num(g.util);
            w.raw(",");
            w.key("mem_used");
            w.opt_num(g.mem_used);
            w.raw(",");
            w.key("mem_total");
            w.opt_num(g.mem_total);
            w.raw(",");
            w.key("power");
            w.opt_num(g.power);
            w.raw(",");
            w.key("power_limit");
            w.opt_num(g.power_limit);
            w.raw(",");
            w.key("temp");
            w.opt_num(g.temp);
            w.raw(",");
            w.key("fan");
            w.opt_num(g.fan);
            w.raw(",");
            w.key("procs");
            w.raw("[");
            for (j, m) in g.procs.iter().enumerate() {
                if j > 0 {
                    w.raw(",");
                }
                w.raw("{");
                w.key("mem");
                w.num(*m);
                w.raw("}");
            }
            w.raw("]}");
        }
        w.raw("]");
    }
    w.raw("}");
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_stream_that_stopped_talking_is_not_reported_as_live() {
        let mut smp = Sample::default();
        smp.status = Status::Ok;
        smp.ts = 1_000_000;

        // Inside the window it is simply live.
        assert_eq!(effective_status(&smp, 1_000_000 + 5), Status::Ok);
        assert_eq!(effective_status(&smp, 1_000_000 + STALE_AFTER_SEC), Status::Ok);

        // Past it, the Ok on the sample stops being the truth. This is the
        // case that shipped hours-old numbers as current readings.
        assert_eq!(
            effective_status(&smp, 1_000_000 + STALE_AFTER_SEC + 1),
            Status::Stale
        );
    }

    #[test]
    fn staleness_does_not_relabel_a_server_that_is_already_down() {
        let mut smp = Sample::default();
        smp.status = Status::Down;
        smp.ts = 1_000_000;
        assert_eq!(effective_status(&smp, 2_000_000), Status::Down);
    }

    #[test]
    fn a_sample_with_no_timestamp_yet_is_left_alone() {
        // Before the first block arrives ts is zero; age is meaningless then,
        // and calling that stale would flag every server at startup.
        let mut smp = Sample::default();
        smp.status = Status::Ok;
        smp.ts = 0;
        assert_eq!(effective_status(&smp, 9_999_999), Status::Ok);
    }

    use super::*;

    fn srv(name: &str) -> Server {
        Server {
            name: name.into(),
            host: "10.0.0.1".into(),
            port: 22,
            gpu_model: "3090 24GB".into(),
            n_gpu: 1,
            loc: "301-207".into(),
            user: None,
            identity: None,
            enabled: true,
            preparing: false,
            pin_address: false,
            note: "출입문 비번 1234".into(),
        }
    }

    fn ok_sample() -> Sample {
        Sample {
            status: Status::Ok,
            error: String::new(),
            ts: 1_700_000_000,
            gpus: vec![Gpu {
                index: 0,
                name: "NVIDIA GeForce RTX 3090".into(),
                util: Some(97.0),
                mem_used: Some(21000.0),
                mem_total: Some(24576.0),
                power: Some(249.5),
                power_limit: Some(250.0),
                temp: Some(75.0),
                fan: Some(83.0),
                procs: vec![21000.0],
            }],
            host: Host { nproc: 48, ..Default::default() },
            watts: Some(249.5),
            watt_history: vec![100.0, 249.5],
        }
    }

    fn cfg_with(servers: Vec<Server>) -> Config {
        Config {
            ssh_user: "sukim".into(), public_mode: true,
            min_gap: 2.5, window: 10.0, max_per_window: 5, connect_timeout: 6,
            power_points: 120, power_log: false, stats_period: 10, stats_keep_days: 365,
            servers, racks: vec![],
        }
    }

    #[test]
    fn a_host_being_set_up_is_shown_but_never_connected_to() {
        let mut later = srv("B300-3");
        later.enabled = false;
        later.preparing = true;
        let cfg = cfg_with(vec![srv("hi14"), later]);

        assert_eq!(cfg.active().len(), 1, "the collector must not dial it");
        assert_eq!(cfg.listed().len(), 2, "but the page must show it");

        let mut m = BTreeMap::new();
        m.insert("hi14".to_string(), ok_sample());
        let out = write_snapshot(&cfg, &cfg.listed(), &m, true, Cadence::default());
        assert!(out.contains("\"setup\""), "{}", out);
    }

    #[test]
    fn a_host_being_set_up_does_not_count_as_a_server_that_is_down() {
        // Counting it would read as "15/16" -- one machine in trouble -- when
        // nothing is wrong and the sixteenth simply is not open yet.
        let mut later = srv("B300-3");
        later.enabled = false;
        later.preparing = true;
        let cfg = cfg_with(vec![srv("hi14"), later]);
        let mut m = BTreeMap::new();
        let mut live = ok_sample();
        live.ts = crate::gate::now() as u64;   // ok_sample is fixed in 2023
        m.insert("hi14".to_string(), live);
        let out = write_snapshot(&cfg, &cfg.listed(), &m, true, Cadence::default());
        let v = json::parse(&out).expect("valid json");
        let t = v.get("summary").expect("summary");
        assert_eq!(t.num_or("servers_total", 0.0), 1.0, "{}", out);
        assert_eq!(t.num_or("servers_up", 0.0), 1.0, "{}", out);
    }

    #[test]
    fn families_sort_in_the_order_they_appear_in_the_file() {
        // Sorting on the number alone puts B300-1 (3001) after hi30 (30).
        // Listing the B300 nodes first in servers.json is what puts them first
        // on the page; the number still orders the machines inside a family.
        let cfg = Config {
            ssh_user: "sukim".into(), public_mode: true,
            min_gap: 2.5, window: 10.0, max_per_window: 5, connect_timeout: 6,
            power_points: 120, power_log: false, stats_period: 10, stats_keep_days: 365,
            servers: vec![srv("B300-2"), srv("B300-1"), srv("hi30"), srv("hi9")],
            racks: vec![],
        };
        let got: Vec<&str> = cfg.active().iter().map(|s| s.name.as_str()).collect();
        assert_eq!(got, ["B300-1", "B300-2", "hi9", "hi30"]);
    }

    #[test]
    fn a_family_listed_later_sorts_later() {
        let cfg = Config {
            ssh_user: "sukim".into(), public_mode: true,
            min_gap: 2.5, window: 10.0, max_per_window: 5, connect_timeout: 6,
            power_points: 120, power_log: false, stats_period: 10, stats_keep_days: 365,
            servers: vec![srv("hi14"), srv("B300-1")],
            racks: vec![],
        };
        let got: Vec<&str> = cfg.active().iter().map(|s| s.name.as_str()).collect();
        assert_eq!(got, ["hi14", "B300-1"]);
    }

    #[test]
    fn family_is_the_leading_letters() {
        assert_eq!(family("hi14"), "hi");
        assert_eq!(family("B300-1"), "b");
        assert_eq!(family("7"), "");
    }

    #[test]
    fn public_payload_leaks_nothing() {
        let cfg = Config {
            ssh_user: "sukim".into(), public_mode: true,
            min_gap: 2.5, window: 10.0, max_per_window: 5, connect_timeout: 6,
            power_points: 120, power_log: false, stats_period: 10, stats_keep_days: 365,
            servers: vec![srv("hi14")], racks: vec![],
        };
        let order = cfg.active();
        let mut m = BTreeMap::new();
        m.insert("hi14".to_string(), ok_sample());
        let out = write_snapshot(&cfg, &order, &m, true, Cadence::default());

        for needle in ["10.0.0.1", "\"host\"", "\"port\"", "\"note\"", "1234", "sukim"] {
            assert!(!out.contains(needle), "leaked {:?} in {}", needle, out);
        }
        assert!(out.contains("\"redacted\":true"));
        assert!(out.contains("\"util\":97"));
        assert!(out.contains("\"watts\":249.5"));
    }

    /// The page polls at whatever rate the snapshot reports. Publishing one
    /// number and refreshing at another makes every viewer spend billed reads
    /// on a file that has not changed, which is what put a bill on a free
    /// tier in the first place.
    #[test]
    fn the_snapshot_states_how_often_it_is_refreshed() {
        let cfg = Config {
            ssh_user: "sukim".into(), public_mode: true,
            min_gap: 2.5, window: 10.0, max_per_window: 5, connect_timeout: 6,
            power_points: 120, power_log: false, stats_period: 10, stats_keep_days: 365,
            servers: vec![srv("hi14")], racks: vec![],
        };
        let order = cfg.active();
        let mut m = BTreeMap::new();
        m.insert("hi14".to_string(), ok_sample());
        let out = write_snapshot(&cfg, &order, &m, true,
                                 Cadence { publish_sec: 5, stats_sec: 300 });
        assert!(out.contains("\"poll_interval_sec\":5"), "{}", out);
        assert!(out.contains("\"stats_interval_sec\":300"), "{}", out);
    }

    #[test]
    fn internal_payload_keeps_diagnostics() {
        let cfg = Config {
            ssh_user: "sukim".into(), public_mode: false,
            min_gap: 2.5, window: 10.0, max_per_window: 5, connect_timeout: 6,
            power_points: 120, power_log: false, stats_period: 10, stats_keep_days: 365,
            servers: vec![srv("hi14")], racks: vec![],
        };
        let order = cfg.active();
        let mut m = BTreeMap::new();
        let mut s = ok_sample();
        s.status = Status::Down;
        s.error = "ssh: connect to host 10.0.0.1 port 22: refused".into();
        m.insert("hi14".to_string(), s);
        let out = write_snapshot(&cfg, &order, &m, false, Cadence::default());
        assert!(out.contains("10.0.0.1"));
        assert!(out.contains("refused"));
    }

    #[test]
    fn an_expired_password_says_so_instead_of_unreachable() {
        // The host answers and the key is accepted; only PAM refuses. Calling
        // that "unreachable" sent everyone to check the network, which was
        // fine, and three servers stayed down for a day. The phrase carries no
        // host name and no account name, so it is safe to publish.
        let cfg = cfg_with(vec![srv("hi22")]);
        let mut m = BTreeMap::new();
        let mut s = ok_sample();
        s.status = Status::Down;
        s.error = "Password change required but no TTY available.".into();
        m.insert("hi22".to_string(), s);

        let out = write_snapshot(&cfg, &cfg.listed(), &m, true, Cadence::default());
        assert!(out.contains("계정 비밀번호 만료"), "{}", out);
        assert!(!out.contains("unreachable"), "{}", out);
        assert!(!out.contains("TTY"), "the raw ssh text must not be published");
    }

    #[test]
    fn the_reason_survives_the_backoff_text() {
        // What a snapshot actually catches is the waiting worker, whose error
        // reads "<reason> — reconnecting in 300s". Matching only a bare reason
        // meant the page read "unreachable" for every host that had got as far
        // as its first retry, which is all of them.
        for e in [
            "Password change required but no TTY available. — reconnecting in 300s",
            "WARNING: Your password has expired. — reconnecting in 40s",
        ] {
            assert!(password_expired(e), "{}", e);
        }
        assert!(!password_expired(
            "ssh: connect to host hi14 port 22: Connection timed out — reconnecting in 300s"
        ));
    }

    #[test]
    fn an_ordinary_outage_still_reads_unreachable() {
        let cfg = cfg_with(vec![srv("hi14")]);
        let mut m = BTreeMap::new();
        let mut s = ok_sample();
        s.status = Status::Down;
        s.error = "ssh: connect to host hi14.snu.ac.kr port 22: Connection timed out".into();
        m.insert("hi14".to_string(), s);

        let out = write_snapshot(&cfg, &cfg.listed(), &m, true, Cadence::default());
        assert!(out.contains("unreachable"), "{}", out);
        assert!(!out.contains("hi14.snu.ac.kr"), "{}", out);
    }

    #[test]
    fn sorts_numerically_not_lexically() {
        let mut names = vec!["hi30", "hi9", "hi14", "hi2"];
        names.sort_by_key(|n| sort_key(n));
        assert_eq!(names, vec!["hi2", "hi9", "hi14", "hi30"]);
    }

    #[test]
    fn busy_matches_the_python_rule() {
        let idle = Gpu { util: Some(0.0), mem_used: Some(4.0), ..Default::default() };
        let warm = Gpu { util: Some(0.0), mem_used: Some(10_000.0), ..Default::default() };
        let hot = Gpu { util: Some(97.0), mem_used: Some(4.0), ..Default::default() };
        assert!(!gpu_is_busy(&idle));
        assert!(gpu_is_busy(&warm), "memory alone counts as busy");
        assert!(gpu_is_busy(&hot));
    }
}
