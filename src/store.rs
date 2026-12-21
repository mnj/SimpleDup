use anyhow::{Context, Result, bail, ensure};
use rusqlite::{
    Connection as Db, OpenFlags,
    backup::{Backup, StepResult},
};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::Write,
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
pub struct Settings {
    pub exclusions: Vec<String>,
    pub memory_protection: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            exclusions: vec![],
            memory_protection: true,
        }
    }
}
pub fn save_guard(root: &Path, enabled: bool) -> Result<()> {
    let lock = File::open(root)?;
    lock.try_lock().context("Root already in use")?;
    ensure!(
        root.parent().is_some() && !root.components().any(|c| c.as_os_str() == ".simpledup"),
        "Choose a master folder"
    );
    private_dir(&root.join(".simpledup"))?;
    let mut existing = settings(root)?;
    existing.memory_protection = enabled;
    save(root, &existing)
}
pub fn bytes(p: &Path) -> &[u8] {
    p.as_os_str().as_bytes()
}
pub fn path(b: Vec<u8>) -> PathBuf {
    std::ffi::OsString::from_vec(b).into()
}
pub fn id() -> String {
    format!(
        "{:032}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    )
}
pub fn sync(p: &Path) -> Result<()> {
    File::open(p)?.sync_all()?;
    Ok(())
}
pub fn private_dir(p: &Path) -> Result<()> {
    if !p.try_exists()? {
        DirBuilder::new().mode(0o700).create(p)?;
        sync(p.parent().unwrap())?;
    }
    let m = p.symlink_metadata()?;
    ensure!(
        m.is_dir()
            && !crate::scan::mountpoint(p)?
            && m.uid() == unsafe { libc::geteuid() }
            && m.mode() & 0o077 == 0,
        "Expected private directory owned by you at {}",
        p.display()
    );
    Ok(())
}
pub fn check_file(p: &Path) -> Result<bool> {
    match p.symlink_metadata() {
        Ok(m) => {
            ensure!(m.is_file() && m.nlink() == 1, "Unsafe file {}", p.display());
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}
pub fn settings(root: &Path) -> Result<Settings> {
    let d = root.join(".simpledup");
    if !d.try_exists()? {
        return Ok(Settings::default());
    }
    ensure!(d.symlink_metadata()?.is_dir(), "Invalid data directory");
    let p = d.join("settings.toml");
    if !check_file(&p)? {
        return Ok(Settings::default());
    }
    ensure!(p.metadata()?.len() < 1024 * 1024, "Settings too large");
    Ok(toml::from_str(&fs::read_to_string(p)?)?)
}
pub fn save(root: &Path, s: &Settings) -> Result<()> {
    let d = root.join(".simpledup");
    let tmp = d.join(format!("settings-{}", id()));
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(toml::to_string(s)?.as_bytes())?;
    f.sync_all()?;
    fs::rename(tmp, d.join("settings.toml"))?;
    sync(&d)
}

pub fn db(p: &Path, ro: bool) -> Result<Db> {
    check_file(p)?;
    let flags = if ro {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    } else {
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE
    };
    let c = Db::open_with_flags(p, flags | OpenFlags::SQLITE_OPEN_NOFOLLOW)?;
    c.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA temp_store=MEMORY; PRAGMA cache_size=-16384; PRAGMA mmap_size=0; PRAGMA foreign_keys=ON;")?;
    if !ro {
        c.execute_batch("PRAGMA synchronous=FULL; PRAGMA journal_mode=DELETE;")?;
    }
    Ok(c)
}
pub fn backup(src: &Db, d: &Path, stop: impl Fn() -> Result<()>) -> Result<()> {
    private_dir(d)?;
    let name = id();
    let tmp = d.join(format!("{name}.part"));
    let target = d.join(format!("{name}.sqlite"));
    ensure!(
        !target.try_exists()? && !tmp.try_exists()?,
        "Backup name conflict"
    );
    let result = (|| -> Result<()> {
        let mut dest = db(&tmp, false)?;
        {
            let b = Backup::new(src, &mut dest)?;
            loop {
                stop()?;
                match b.step(512)? {
                    StepResult::More => (),
                    StepResult::Done => break,
                    _ => bail!("Database busy"),
                }
            }
        }
        let status: String = dest.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
        ensure!(status == "ok", "Backup validation failed: {status}");
        drop(dest);
        sync(&tmp)?;
        fs::rename(&tmp, &target)?;
        sync(d)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.context("Backup failed. Scan stopped")?;
    let mut names = vec![];
    for e in fs::read_dir(d)? {
        let e = e?;
        let n = e.file_name();
        let n = n.as_bytes();
        if n.len() == 39
            && n.ends_with(b".sqlite")
            && n[..32].iter().all(u8::is_ascii_digit)
            && e.file_type()?.is_file()
        {
            names.push(e.path());
        }
    }
    names.sort();
    for p in names.iter().rev().skip(5) {
        fs::remove_file(p)?;
    }
    sync(d)
}

pub struct Scratch(pub PathBuf);
impl Scratch {
    pub fn new(base: &Path) -> Result<Self> {
        let d = base.join("tmp");
        private_dir(&d)?;
        for e in fs::read_dir(&d)? {
            let e = e?;
            let n = e.file_name();
            let n = n.as_bytes();
            if n.len() == 36
                && n.starts_with(b"run-")
                && n[4..].iter().all(u8::is_ascii_digit)
                && e.file_type()?.is_dir()
            {
                Self::clear(&e.path())?;
            }
        }
        let p = d.join(format!("run-{}", id()));
        DirBuilder::new().mode(0o700).create(&p)?;
        Ok(Self(p))
    }
    fn clear(p: &Path) -> Result<()> {
        for name in [
            "work.sqlite",
            "work.sqlite-journal",
            "work.sqlite-shm",
            "work.sqlite-wal",
        ] {
            let f = p.join(name);
            if check_file(&f)? {
                fs::remove_file(f)?;
            }
        }
        fs::remove_dir(p)?;
        Ok(())
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = Self::clear(&self.0);
    }
}

pub const SCHEMA:&str="
CREATE TABLE IF NOT EXISTS files(p BLOB PRIMARY KEY,size INTEGER,stamp BLOB,mtime INTEGER,ns INTEGER,head BLOB,hash BLOB,chosen INTEGER,seen TEXT,verified TEXT);
CREATE INDEX IF NOT EXISTS by_size ON files(seen,size,p);
CREATE INDEX IF NOT EXISTS by_head ON files(seen,size,head,p);
CREATE INDEX IF NOT EXISTS by_hash ON files(seen,hash,chosen DESC,mtime,ns,p);
CREATE TABLE IF NOT EXISTS links(p BLOB PRIMARY KEY,target BLOB,hash BLOB,stamp BLOB);
CREATE TABLE IF NOT EXISTS actions(id INTEGER PRIMARY KEY, p BLOB, target BLOB, hash BLOB, stage BLOB UNIQUE, old BLOB, state TEXT,size INTEGER);
CREATE TABLE IF NOT EXISTS dirs(id INTEGER PRIMARY KEY,p BLOB);
CREATE TABLE IF NOT EXISTS diff(a BLOB PRIMARY KEY,b BLOB,sa BLOB,sb BLOB);
CREATE TABLE IF NOT EXISTS report(id INTEGER PRIMARY KEY,msg TEXT);
";
