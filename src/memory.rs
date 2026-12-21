//! A cooperative RSS checkpoint and optional kernel limits for this process only.
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use zbus::{blocking::connection::Builder, zvariant::Value};

const MIB: u64 = 1024 * 1024;
const GUARD: u64 = 1536 * MIB;
const HIGH: u64 = 1792 * MIB;
const MAX: u64 = 2048 * MIB;

fn parse_rss(s: &str) -> Option<u64> {
    let mut fields = s
        .lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))?
        .split_whitespace();
    let kb = fields.next()?.parse::<u64>().ok()?;
    (fields.next()? == "kB").then_some(kb.checked_mul(1024)?)
}
pub(crate) fn rss() -> Result<u64> {
    parse_rss(&fs::read_to_string("/proc/self/status")?)
        .context("Cannot read resident memory usage")
}

#[derive(Default)]
pub struct Guard {
    last: Option<Instant>,
    tripped: bool,
    #[cfg(test)]
    pub simulated: Option<u64>,
}
impl Guard {
    pub fn check(&mut self, force: bool) -> Result<()> {
        if !self.tripped
            && (force
                || self
                    .last
                    .is_none_or(|t| t.elapsed() >= Duration::from_millis(100)))
        {
            self.last = Some(Instant::now());
            let used = rss()?;
            #[cfg(test)]
            let used = self.simulated.unwrap_or(used);
            self.tripped = used >= GUARD;
        }
        ensure!(
            !self.tripped,
            "Scan stopped safely at the 1536 MiB resident memory limit. Completed operations are retained."
        );
        Ok(())
    }
}

fn current_group() -> Result<PathBuf> {
    let file = fs::read_to_string("/proc/self/cgroup")?;
    let rel = file
        .lines()
        .find_map(|l| l.strip_prefix("0::/"))
        .context("No unified cgroup")?;
    ensure!(
        !rel.split('/').any(|p| p == ".."),
        "Cgroup namespace unavailable"
    );
    Ok(Path::new("/sys/fs/cgroup").join(rel))
}
fn owns(group: &Path, unit: &str, pid: u32) -> bool {
    group.file_name().is_some_and(|s| s == unit)
        && fs::read_to_string(group.join("cgroup.procs")).is_ok_and(|s| s.trim() == pid.to_string())
}
fn limit(path: &Path, name: &str) -> Option<u64> {
    fs::read_to_string(path.join(name))
        .ok()?
        .trim()
        .parse()
        .ok()
}
type Properties<'a> = Vec<(&'a str, Value<'a>)>;
fn properties(enabled: bool) -> Properties<'static> {
    vec![
        (
            "MemoryHigh",
            Value::from(if enabled { HIGH } else { u64::MAX }),
        ),
        (
            "MemoryMax",
            Value::from(if enabled { MAX } else { u64::MAX }),
        ),
    ]
}

#[derive(Debug, Default)]
pub struct Scope {
    unit: String,
    pub high: Option<u64>,
    pub max: Option<u64>,
    pub note: String,
}
impl Scope {
    fn update(&self, enabled: bool) -> Result<()> {
        let pid = std::process::id();
        let group = current_group()?;
        let already = owns(&group, &self.unit, pid);
        if !enabled && !already {
            ensure!(
                group.file_name().is_none_or(|s| s != self.unit.as_str()),
                "Scope shared. Restart to disable limits"
            );
            return Ok(());
        }
        let bus = Builder::session()?
            .method_timeout(Duration::from_secs(2))
            .build()?;
        // Never send a namespace-local PID to a manager seeing different PIDs.
        let sender = bus.unique_name().context("No session bus name")?;
        let reply = bus.call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "GetConnectionUnixProcessID",
            &(sender.as_str(),),
        )?;
        ensure!(
            reply.body().deserialize::<u32>()? == pid,
            "Different PID namespace"
        );
        let dest = Some("org.freedesktop.systemd1");
        let path = "/org/freedesktop/systemd1";
        let iface = Some("org.freedesktop.systemd1.Manager");
        let mut props = properties(enabled);
        if already {
            ensure!(
                owns(&current_group()?, &self.unit, pid),
                "Scope membership changed"
            );
            bus.call_method(
                dest,
                path,
                iface,
                "SetUnitProperties",
                &(self.unit.as_str(), true, props),
            )?;
        } else {
            ensure!(enabled, "Protection disabled");
            props.push(("PIDs", Value::from(vec![pid])));
            let aux: Vec<(&str, Properties<'_>)> = vec![];
            bus.call_method(
                dest,
                path,
                iface,
                "StartTransientUnit",
                &(self.unit.as_str(), "fail", props, aux),
            )?;
        }
        // A successful job submission alone does not establish that limits apply.
        for _ in 0..50 {
            let g = current_group()?;
            if owns(&g, &self.unit, pid)
                && limit(&g, "memory.high") == enabled.then_some(HIGH)
                && limit(&g, "memory.max") == enabled.then_some(MAX)
            {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        bail!("Private cgroup limits could not be verified")
    }
    pub fn configure(mut self, enabled: bool) -> Self {
        if self.unit.is_empty() {
            self.unit = format!(
                "simpledup-{}-{}.scope",
                std::process::id(),
                crate::store::id()
            );
        }
        let result = self.update(enabled);
        self.note = result.err().map(|e| format!("{e:#}")).unwrap_or_default();
        self.refresh();
        self
    }
    pub fn refresh(&mut self) {
        self.high = None;
        self.max = None;
        if let Ok(g) = current_group()
            && g.file_name().is_some_and(|n| n == self.unit.as_str())
        {
            self.high = limit(&g, "memory.high");
            self.max = limit(&g, "memory.max");
        }
    }
    pub fn summary(&self, enabled: bool) -> String {
        let app = if enabled {
            "RSS guard 1536 MiB"
        } else {
            "RSS guard off"
        };
        let show = |n: Option<u64>| n.map_or_else(|| "off".into(), |x| format!("{} MiB", x / MIB));
        format!(
            "{app}  ·  MemoryHigh {}  ·  MemoryMax {}",
            show(self.high),
            show(self.max)
        )
    }
    pub fn partial(&self, enabled: bool) -> bool {
        self.high != enabled.then_some(HIGH) || self.max != enabled.then_some(MAX)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn resident_only() {
        assert_eq!(
            parse_rss("VmSize: 999999999 kB\nVmRSS: 512 kB\n"),
            Some(512 * 1024)
        );
        assert!(parse_rss("VmSize: 999999999 kB").is_none());
        let mut guard = Guard {
            simulated: Some(GUARD - 1),
            ..Default::default()
        };
        guard.check(true).unwrap();
        guard.simulated = Some(GUARD);
        assert!(guard.check(true).is_err());
    }
    #[test]
    fn scope_membership() {
        let d = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let g = d.path().join("me.scope");
        fs::create_dir(&g).unwrap();
        fs::write(g.join("cgroup.procs"), "33\n44\n").unwrap();
        assert!(!owns(&g, "me.scope", 33));
        fs::write(g.join("cgroup.procs"), "33\n").unwrap();
        assert!(owns(&g, "me.scope", 33));
        assert!(!owns(&g, "other.scope", 33));
        let s = Scope::default();
        assert!(s.partial(true));
        assert!(!s.partial(false));
        assert!(s.summary(true).contains("MemoryMax off"));
    }
}

#[test]
#[ignore = "run alone in a process with a systemd user session"]
fn live_user_scope() {
    let s = Scope::default().configure(true);
    println!("{} {}", s.summary(true), s.note);
    assert!(!s.partial(true));
    let s = s.configure(false);
    assert!(!s.partial(false), "{}", s.note);
    let s = s.configure(true);
    assert!(!s.partial(true), "{}", s.note);
}
#[test]
fn without_bus() {
    if std::env::var_os("SIMPLEDUP_TEST_NO_BUS").is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "memory::without_bus"])
            .env("SIMPLEDUP_TEST_NO_BUS", "1")
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                "unix:path=/nonexistent-simpledup-session",
            )
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let s = Scope::default().configure(true);
    assert!(s.partial(true));
    assert!(!s.note.is_empty());
    assert!(s.summary(true).contains("RSS guard 1536"));
    Guard::default().check(true).unwrap();
}
