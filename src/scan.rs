use crate::{ops::*, report::Report, store::*};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{
    Connection as Db, OptionalExtension,
    backup::{Backup, StepResult},
    params,
};
use std::{
    fs::{self, File, OpenOptions},
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{
        Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
};

#[derive(Default, Clone)]
pub struct Progress {
    pub filesystem: String,
    pub snapshot: Option<(u64, f64)>,
    pub phase: String,
    pub count: u64,
    pub read: u64,
    pub matches: u64,
    pub amount: u64,
    pub repairs: u64,
    pub issues: u64,
    pub removed: u64,
    pub held: u64,
    pub current: PathBuf,
    pub skipped_small: u64,
}
#[derive(Debug)]
pub struct Cancelled;
impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Scan cancelled")
    }
}
impl std::error::Error for Cancelled {}
#[derive(Default)]
pub struct Shared {
    pub data: Mutex<Progress>,
    pub stop: AtomicBool,
    disabled: AtomicBool,
    pub guard: Mutex<crate::memory::Guard>,
    #[cfg(test)]
    pub trip_after_exchange: AtomicBool,
}
impl Shared {
    pub fn checkpoint(&self, force: bool) -> Result<()> {
        ensure!(!self.stop.load(Ordering::Relaxed), Cancelled);
        if !self.disabled.load(Ordering::Relaxed) {
            self.guard.lock().unwrap().check(force)?;
        }
        Ok(())
    }
}
#[derive(Clone, Copy, PartialEq)]
pub enum Mode {
    Apply,
    Dry,
    Empty,
}
pub struct Engine<'a> {
    pub root: PathBuf,
    pub dev: u64,
    pub run: String,
    pub c: Db,
    pub dry: bool,
    pub shared: &'a Shared,
    excludes: Vec<PathBuf>,
    pub minimum_bytes: u64,
}
pub fn run(root: &Path, settings: Settings, mode: Mode, shared: &Shared) -> Result<Report> {
    shared
        .disabled
        .store(!settings.memory_protection, Ordering::Relaxed);
    shared.checkpoint(true)?;
    let root = root.canonicalize()?;
    ensure!(
        root.is_dir()
            && root.parent().is_some()
            && !root.components().any(|c| c.as_os_str() == ".simpledup"),
        "Choose a data folder or mounted disk"
    );
    let dev = root.metadata()?.dev();
    let lock = File::open(&root)?;
    let mut fs_info = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // The open directory identifies the filesystem even if the mount name changes.
    let magic = unsafe {
        use std::os::fd::AsRawFd;
        ensure!(
            libc::fstatfs(lock.as_raw_fd(), fs_info.as_mut_ptr()) == 0,
            "Cannot identify filesystem"
        );
        fs_info.assume_init().f_type
    };
    let filesystem = match magic {
        libc::BTRFS_SUPER_MAGIC => "Btrfs",
        libc::EXT4_SUPER_MAGIC => "ext4 family",
        _ if mode == Mode::Dry || cfg!(test) => "Other",
        _ => bail!("Automatic operations require a Btrfs or ext4 disk"),
    };
    shared.data.lock().unwrap().filesystem = filesystem.into();
    lock.try_lock().context("Another scan owns this root")?;
    let base = root.join(".simpledup");
    let main = base.join("index.sqlite");
    let dry = mode == Mode::Dry;
    if mode == Mode::Empty {
        ensure!(check_file(&main)?, "No catalog")
    }
    private_dir(&base)?;
    ensure!(
        base.metadata()?.dev() == dev,
        "Catalog must be on the selected disk"
    );
    let mut excludes = settings
        .exclusions
        .iter()
        .map(PathBuf::from)
        .collect::<Vec<_>>();
    for p in &excludes {
        safe(p)?;
    }
    // A portable installation may keep exports inside its scan root.
    if let Ok(reports) = crate::report::reports_dir()
        && let Ok(rel) = reports.strip_prefix(&root)
    {
        ensure!(
            !rel.as_os_str().is_empty(),
            "Choose a folder other than the reports directory"
        );
        excludes.push(rel.to_owned());
    }
    let scratch = Scratch::new(&base)?;
    let file = if dry {
        scratch.0.join("work.sqlite")
    } else {
        main.clone()
    };
    let exists = check_file(&main)?;
    let set = |s: &str| shared.data.lock().unwrap().phase = s.into();
    if exists && !dry && mode != Mode::Empty {
        set("Backing up catalog");
        let started = std::time::Instant::now();
        // Allow SQLite to roll back a hot journal after a crash before taking the snapshot.
        let src = db(&main, false)?;
        backup(&src, &base.join("backups"), || {
            shared.checkpoint(false)?;
            Ok(())
        })?;
        shared.data.lock().unwrap().snapshot =
            Some((main.metadata()?.len(), started.elapsed().as_secs_f64()));
    }
    let mut c = db(&file, false)?;
    if dry && exists {
        set("Preparing preview");
        let source = db(&main, true)?;
        let copy = Backup::new(&source, &mut c)?;
        loop {
            shared.checkpoint(false)?;
            match copy.step(512)? {
                StepResult::More => (),
                StepResult::Done => break,
                _ => bail!("Catalog busy"),
            }
        }
    }
    shared.checkpoint(true)?;
    c.execute_batch(SCHEMA)?;
    crate::report::reset(&c)?;
    c.execute_batch("DELETE FROM dirs;")?;
    let e = Engine {
        root,
        dev,
        run: id(),
        c,
        dry,
        shared,
        excludes,
        minimum_bytes: settings.minimum_kb.saturating_mul(1000),
    };
    if dry {
        let pending: i64 = e.c.query_row(
            "SELECT count(*) FROM actions WHERE state='pending'",
            [],
            |r| r.get(0),
        )?;
        if pending > 0 {
            e.warn(format!(
                "{pending} interrupted operations need a normal run"
            ))?;
        }
    } else {
        set("Checking interrupted operations");
        e.recover()?;
    }
    if mode == Mode::Empty {
        set("Verifying quarantine");
        e.empty()?;
    } else {
        if !dry {
            save(&e.root, &settings)?;
        }
        set("Indexing files");
        e.index()?;
        e.locate()?;
        set("Comparing candidates");
        e.groups()?;
        set("Checking managed links");
        e.repair()?;
    }
    shared.checkpoint(true)?;
    let held = e.c.query_row(
        "SELECT coalesce(sum(size),0) FROM actions WHERE state='held'",
        [],
        |r| r.get(0),
    )?;
    e.progress().held = held;
    e.progress().current.clear();
    Report::finish(&e, mode, file, dry.then_some(scratch), dry.then_some(lock))
}

const BLOCK: usize = 1024 * 1024;
type Entry = (PathBuf, Vec<u8>);
impl Engine<'_> {
    pub fn progress(&self) -> MutexGuard<'_, Progress> {
        self.shared.data.lock().unwrap()
    }
    pub fn stop(&self) -> Result<()> {
        self.shared.checkpoint(false)
    }
    pub fn excluded(&self, p: &Path) -> bool {
        p.starts_with(".simpledup") || self.excludes.iter().any(|x| p.starts_with(x))
    }
    pub fn log(&self, s: String) -> Result<()> {
        self.c.execute("INSERT INTO report(msg) VALUES(?)", [&s])?;
        Ok(())
    }
    pub fn warn(&self, s: String) -> Result<()> {
        self.progress().issues += 1;
        self.log(s)
    }
    fn index(&self) -> Result<()> {
        self.c
            .execute("INSERT INTO dirs(p) VALUES(?)", [bytes(Path::new(""))])?;
        self.c.execute_batch("BEGIN; CREATE TABLE IF NOT EXISTS hardlinks(ino INTEGER PRIMARY KEY); DELETE FROM hardlinks;")?;
        let mut put=self.c.prepare_cached("INSERT INTO files(p,size,stamp,mtime,ns,seen,chosen) VALUES(?,?,?,?,?,?,0)
    ON CONFLICT(p) DO UPDATE SET size=excluded.size,mtime=excluded.mtime,ns=excluded.ns,seen=excluded.seen,
    head=CASE WHEN stamp=excluded.stamp THEN head END, hash=CASE WHEN stamp=excluded.stamp THEN hash END,
    chosen=CASE WHEN substr(stamp,1,8)=substr(excluded.stamp,1,8) THEN chosen ELSE 0 END,stamp=excluded.stamp")?;
        let mut pending = 0;
        while let Some((n, dir)) = self
            .c
            .query_row("SELECT id,p FROM dirs ORDER BY id LIMIT 1", [], |r| {
                Ok((r.get::<_, i64>(0)?, path(r.get(1)?)))
            })
            .optional()?
        {
            self.stop()?;
            self.c.execute("DELETE FROM dirs WHERE id=?", [n])?;
            let abs = self.root.join(&dir);
            if abs.canonicalize().ok().as_ref() != Some(&abs) {
                self.warn(format!("Skipped changed directory {}", dir.display()))?;
                continue;
            }
            let list = match fs::read_dir(abs) {
                Ok(x) => x,
                Err(e) => {
                    self.warn(format!("{} · {e}", dir.display()))?;
                    continue;
                }
            };
            for item in list {
                self.stop()?;
                let entry = match item {
                    Ok(x) => x,
                    Err(e) => {
                        self.warn(e.to_string())?;
                        continue;
                    }
                };
                let p = dir.join(entry.file_name());
                if self.excluded(&p) || entry.file_name() == ".simpledup" {
                    continue;
                }
                let m = match entry.metadata() {
                    Ok(m) => m,
                    Err(e) => {
                        self.warn(format!("{} · {e}", p.display()))?;
                        continue;
                    }
                };
                if m.dev() != self.dev {
                    continue;
                }
                if m.is_file() && m.len() < self.minimum_bytes {
                    self.progress().skipped_small += 1;
                    continue;
                }
                if m.is_dir() {
                    if mountpoint(&entry.path())? {
                        continue;
                    }
                    self.c
                        .execute("INSERT INTO dirs(p) VALUES(?)", [bytes(&p)])?;
                } else if m.is_file() && m.nlink() > 1 {
                    // Already-shared files are counted once, and their names remain untouched.
                    let added = self.c.execute(
                        "INSERT OR IGNORE INTO hardlinks VALUES(?)",
                        [m.ino() as i64],
                    )?;
                    self.progress().count += added as u64;
                } else if m.is_file() && m.len() > 0 {
                    put.execute(params![
                        bytes(&p),
                        m.len(),
                        stamp(&m),
                        m.mtime(),
                        m.mtime_nsec(),
                        self.run
                    ])?;
                    let mut progress = self.progress();
                    progress.count += 1;
                    progress.current = p;
                }
                pending += 1;
                if pending == 4096 {
                    self.c.execute_batch("COMMIT;BEGIN")?;
                    pending = 0;
                }
            }
        }
        self.c.execute_batch("COMMIT")?;
        Ok(())
    }
    fn open(&self, p: &Path) -> Result<File> {
        self.progress().current = p.to_owned();
        let f = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(self.checked(p)?)?;
        let m = f.metadata()?;
        ensure!(m.is_file() && m.dev() == self.dev, "Unexpected file type");
        Ok(f)
    }
    pub fn digest(&self, p: &Path, short: bool) -> Result<Vec<u8>> {
        let mut f = self.open(p)?;
        let mut buf = vec![0; if short { 16384 } else { BLOCK }];
        let mut hash = blake3::Hasher::new();
        let mut left = f.metadata()?.len();
        while left > 0 {
            self.stop()?;
            let n = left.min(buf.len() as u64) as usize;
            f.read_exact(&mut buf[..n])?;
            self.progress().read += n as u64;
            hash.update(&buf[..n]);
            left -= n as u64;
            if short {
                break;
            }
        }
        Ok(hash.finalize().as_bytes().to_vec())
    }
    fn compare(&self, a: &Entry, b: &Entry) -> Result<Option<Vec<u8>>> {
        let mut x = self.open(&a.0)?;
        let mut y = self.open(&b.0)?;
        let stable = || -> Result<()> {
            ensure!(
                stamp(&x.metadata()?) == a.1 && stamp(&y.metadata()?) == b.1,
                "Candidate changed"
            );
            Ok(())
        };
        stable()?;
        let mut left = x.metadata()?.len();
        ensure!(left == y.metadata()?.len(), "Sizes changed");
        let (mut u, mut v) = (vec![0; BLOCK], vec![0; BLOCK]);
        let mut h = blake3::Hasher::new();
        let mut first = true;
        while left > 0 {
            self.stop()?;
            let n = left.min(if first { 16384 } else { BLOCK as u64 }) as usize;
            first = false;
            x.read_exact(&mut u[..n])?;
            y.read_exact(&mut v[..n])?;
            self.progress().read += 2 * n as u64;
            if u[..n] != v[..n] {
                return Ok(None);
            }
            h.update(&u[..n]);
            left -= n as u64;
        }
        ensure!(
            stamp(&x.metadata()?) == a.1 && stamp(&y.metadata()?) == b.1,
            "Changed during comparison"
        );
        Ok(Some(h.finalize().as_bytes().to_vec()))
    }
    pub fn first(&self, h: &[u8]) -> Result<Option<PathBuf>> {
        Ok(self.c.query_row("SELECT p FROM files WHERE seen=? AND hash=? ORDER BY chosen DESC,mtime,ns,p LIMIT 1",params![self.run,h],|r|Ok(path(r.get(0)?))).optional()?)
    }
    fn pair(&self, a: Entry, b: Entry, size: u64) -> Result<()> {
        if self.c.query_row(
            "SELECT EXISTS(SELECT 1 FROM diff WHERE a=? AND b=? AND sa=? AND sb=?)",
            params![bytes(&a.0), bytes(&b.0), a.1, b.1],
            |r| r.get::<_, bool>(0),
        )? {
            return Ok(());
        }
        let Some(h) = self.compare(&a, &b)? else {
            if self.c.is_autocommit() {
                self.c.execute_batch("BEGIN")?;
            }
            self.c.execute(
                "INSERT OR REPLACE INTO diff VALUES(?,?,?,?)",
                params![bytes(&a.0), bytes(&b.0), a.1, b.1],
            )?;
            return Ok(());
        };
        if !self.c.is_autocommit() && !self.dry {
            self.c.execute_batch("COMMIT")?;
        }
        if self.dry && self.c.is_autocommit() {
            self.c.execute_batch("BEGIN")?;
        }
        self.c.execute(
            "UPDATE files SET hash=?,verified=seen WHERE p IN (?,?)",
            params![h, bytes(&a.0), bytes(&b.0)],
        )?;
        self.install(&b.0, &a.0, &h, &b.1, false)?;
        {
            let mut g = self.progress();
            g.matches += 1;
            g.amount += size;
        }
        let stage = (!self.dry).then(|| self.quarantine_path(&b.0));
        self.c.execute(
            "INSERT INTO report(msg,original,duplicate,stage,size) VALUES(?,?,?,?,?)",
            params![
                if self.dry { "Would link" } else { "Linked" },
                bytes(&a.0),
                bytes(&b.0),
                stage.as_deref().map(bytes),
                size
            ],
        )?;
        Ok(())
    }
    fn groups(&self) -> Result<()> {
        let mut last = 0u64;
        let mut sizes=self.c.prepare("SELECT size,count(*) FROM files INDEXED BY by_size WHERE seen=? AND size>? GROUP BY size HAVING count(*)>1 ORDER BY size LIMIT 1")?;
        while let Some((size, count)) = sizes
            .query_row(params![self.run, last], |r| {
                Ok((r.get::<_, u64>(0)?, r.get::<_, u64>(1)?))
            })
            .optional()?
        {
            self.stop()?;
            last = size;
            if count == 2 {
                let mut q=self.c.prepare_cached("SELECT p,stamp FROM files WHERE seen=? AND size=? ORDER BY chosen DESC,mtime,ns,p")?;
                let mut it = q.query_map(params![self.run, size], row_entry)?;
                let a = it.next().unwrap()?;
                let b = it.next().unwrap()?;
                drop(it);
                self.try_pair(a, b, size)?;
            } else {
                if !self.c.is_autocommit() {
                    self.c.execute_batch("COMMIT")?;
                }
                self.large(size)?
            }
        }
        if !self.c.is_autocommit() {
            self.c.execute_batch("COMMIT")?;
        }
        Ok(())
    }
    fn try_pair(&self, a: Entry, b: Entry, size: u64) -> Result<()> {
        let name = b.0.display().to_string();
        if let Err(e) = self.pair(a, b, size) {
            self.stop()?;
            if e.is::<rusqlite::Error>()
                || self.c.query_row(
                    "SELECT EXISTS(SELECT 1 FROM actions WHERE state='pending')",
                    [],
                    |r| r.get::<_, bool>(0),
                )?
            {
                return Err(e.context("Operation stopped. Check recovery on the next run"));
            }
            self.warn(format!("Skipped {name} · {e}"))?;
        }
        Ok(())
    }
    fn large(&self, size: u64) -> Result<()> {
        self.c.execute_batch("BEGIN")?;
        let mut last = vec![];
        let mut n = 0;
        let mut q=self.c.prepare_cached("SELECT p,stamp,head FROM files INDEXED BY by_size WHERE seen=? AND size=? AND p>? AND head IS NULL ORDER BY p LIMIT 1")?;
        while let Some((p, s, head)) = q
            .query_row(params![self.run, size, last], |r| {
                Ok((
                    path(r.get(0)?),
                    r.get::<_, Vec<u8>>(1)?,
                    r.get::<_, Option<Vec<u8>>>(2)?,
                ))
            })
            .optional()?
        {
            self.stop()?;
            last = bytes(&p).to_vec();
            let short = size > 16384;
            let h = if let Some(h) = head {
                h
            } else {
                match self.digest(&p, short) {
                    Ok(h) => h,
                    Err(e) => {
                        self.warn(format!("{} · {e}", p.display()))?;
                        continue;
                    }
                }
            };
            if self
                .root
                .join(&p)
                .symlink_metadata()
                .map(|m| stamp(&m))
                .ok()
                != Some(s)
            {
                self.warn(format!("Changed   {}", p.display()))?;
                continue;
            }
            self.c.execute(
                "UPDATE files SET head=?,hash=CASE WHEN ? THEN hash ELSE ? END WHERE p=?",
                params![h, short, h, last],
            )?;
            n += 1;
            if n % 1024 == 0 {
                self.c.execute_batch("COMMIT;BEGIN")?;
            }
        }
        last.clear();
        let mut q=self.c.prepare_cached("SELECT p,stamp FROM files f INDEXED BY by_size WHERE seen=? AND size=? AND p>? AND hash IS NULL AND head IS NOT NULL AND EXISTS (SELECT 1 FROM files g WHERE g.seen=f.seen AND g.size=f.size AND g.head=f.head AND g.p!=f.p) ORDER BY p LIMIT 1")?;
        while let Some((p, s)) = q
            .query_row(params![self.run, size, last], row_entry)
            .optional()?
        {
            self.stop()?;
            last = bytes(&p).to_vec();
            match self.digest(&p, false) {
                Ok(h) if stamp(&self.root.join(&p).symlink_metadata()?) == s => {
                    self.c
                        .execute("UPDATE files SET hash=? WHERE p=?", params![h, last])?;
                }
                Err(e) => self.warn(format!("{} · {e}", p.display()))?,
                _ => (),
            }
        }
        self.c.execute_batch("COMMIT")?;
        last.clear();
        let mut q=self.c.prepare_cached("SELECT p,stamp,hash FROM files INDEXED BY by_size WHERE seen=? AND size=? AND p>? AND hash IS NOT NULL ORDER BY p LIMIT 1")?;
        while let Some((p, s, h)) = q
            .query_row(params![self.run, size, last], |r| {
                Ok((
                    path(r.get(0)?),
                    r.get::<_, Vec<u8>>(1)?,
                    r.get::<_, Vec<u8>>(2)?,
                ))
            })
            .optional()?
        {
            self.stop()?;
            last = bytes(&p).to_vec();
            if let Some(first) = self.first(&h)?
                && first != p
            {
                let st = self.c.query_row(
                    "SELECT stamp FROM files WHERE p=?",
                    [bytes(&first)],
                    |r| r.get(0),
                )?;
                self.try_pair((first, st), (p, s), size)?;
            }
        }
        Ok(())
    }
}
fn row_entry(r: &rusqlite::Row) -> rusqlite::Result<Entry> {
    Ok((path(r.get(0)?), r.get(1)?))
}
pub fn mountpoint(p: &Path) -> Result<bool> {
    let name = std::ffi::CString::new(bytes(p))?;
    let mut st = std::mem::MaybeUninit::<libc::statx>::zeroed();
    // statx initializes the output structure on success.
    unsafe {
        if libc::statx(
            libc::AT_FDCWD,
            name.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
            libc::STATX_BASIC_STATS,
            st.as_mut_ptr(),
        ) != 0
        {
            bail!("{}", std::io::Error::last_os_error())
        }
        Ok(st.assume_init().stx_attributes & 0x2000 != 0)
    }
}
