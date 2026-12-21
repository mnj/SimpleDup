use crate::{scan::*, store::*};
use anyhow::{Result, ensure};
use rusqlite::{OptionalExtension, params};
use std::{
    ffi::CString,
    fs,
    os::unix::fs::{MetadataExt, symlink},
    path::{Component, Path, PathBuf},
};

pub fn safe(p: &Path) -> Result<()> {
    ensure!(
        !p.as_os_str().is_empty() && p.components().all(|c| matches!(c, Component::Normal(_))),
        "Invalid relative path"
    );
    Ok(())
}
pub fn relative(from: &Path, to: &Path) -> PathBuf {
    let parent = from.parent().unwrap();
    let common = parent
        .components()
        .zip(to.components())
        .take_while(|(a, b)| a == b)
        .count();
    let mut r = PathBuf::new();
    for _ in parent.components().skip(common) {
        r.push("..");
    }
    r.extend(to.components().skip(common));
    r
}
fn exchange(a: &Path, b: &Path) -> Result<()> {
    let a = CString::new(bytes(a))?;
    let b = CString::new(bytes(b))?;
    // Both names remain present, including across a crash.
    if unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            a.as_ptr(),
            libc::AT_FDCWD,
            b.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}
fn identity(m: &fs::Metadata) -> Vec<u8> {
    [
        m.ino(),
        m.size(),
        m.mtime() as u64,
        m.mtime_nsec() as u64,
        m.mode() as u64,
    ]
    .into_iter()
    .flat_map(u64::to_le_bytes)
    .collect()
}
pub fn stamp(m: &fs::Metadata) -> Vec<u8> {
    let mut v = identity(m);
    v.extend(m.ctime().to_le_bytes());
    v.extend(m.ctime_nsec().to_le_bytes());
    v
}
impl Engine<'_> {
    pub fn checked(&self, p: &Path) -> Result<PathBuf> {
        safe(p)?;
        let abs = self.root.join(p);
        let parent = abs.parent().unwrap();
        ensure!(
            parent.canonicalize()? == parent && parent.metadata()?.dev() == self.dev,
            "Parent changed or outside scan"
        );
        Ok(abs)
    }
    pub fn quarantine_path(&self, p: &Path) -> PathBuf {
        Path::new(".simpledup/quarantine").join(&self.run).join(p)
    }
    pub fn install(
        &self,
        p: &Path,
        target: &Path,
        h: &[u8],
        old: &[u8],
        repair: bool,
    ) -> Result<()> {
        let a = self.checked(p)?;
        let t = self.checked(target)?;
        let om = a.symlink_metadata()?;
        ensure!(
            stamp(&om) == old && om.is_symlink() == repair && om.nlink() == 1,
            "Source changed"
        );
        let tm = t.symlink_metadata()?;
        let indexed = self.c.query_row(
            "SELECT EXISTS(SELECT 1 FROM files WHERE p=? AND stamp=? AND hash=? AND seen=?)",
            params![bytes(target), stamp(&tm), h, self.run],
            |r| r.get::<_, bool>(0),
        )?;
        ensure!(
            tm.is_file() && tm.dev() == self.dev && indexed,
            "Original changed"
        );
        if repair {
            ensure!(!a.try_exists()?, "Link now resolves");
        }
        if self.dry {
            return Ok(());
        }
        // From the journal insert through finish(), do not observe cancellation.
        // Leave the pair in one recoverable state before checking again.
        self.shared.checkpoint(true)?;
        let mut dir = PathBuf::from(".simpledup/quarantine");
        private_dir(&self.root.join(&dir))?;
        dir.push(&self.run);
        private_dir(&self.root.join(&dir))?;
        for part in p.parent().unwrap().components() {
            dir.push(part);
            private_dir(&self.root.join(&dir))?;
        }
        let stage = self.quarantine_path(p);
        let s = self.checked(&stage)?;
        ensure!(s.symlink_metadata().is_err(), "Quarantine path occupied");
        let link = relative(p, target);
        self.c.execute(
            "INSERT INTO actions(p,target,hash,stage,old,state,size) VALUES(?,?,?,?,?,'pending',?)",
            params![
                bytes(p),
                bytes(target),
                h,
                bytes(&stage),
                identity(&om),
                om.len()
            ],
        )?;
        let n = self.c.last_insert_rowid();
        symlink(&link, &s)?;
        sync(s.parent().unwrap())?;
        ensure!(
            stamp(&a.symlink_metadata()?) == old && stamp(&t.symlink_metadata()?) == stamp(&tm),
            "Changed before exchange"
        );
        exchange(&a, &s)?;
        sync(a.parent().unwrap())?;
        sync(s.parent().unwrap())?;
        ensure!(
            identity(&s.symlink_metadata()?) == identity(&om)
                && a.read_link()? == link
                && stamp(&t.symlink_metadata()?) == stamp(&tm)
                && a.metadata()?.ino() == tm.ino(),
            "Post-exchange check failed. Displaced file retained"
        );
        #[cfg(test)]
        if self
            .shared
            .trip_after_exchange
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            self.shared.guard.lock().unwrap().simulated = Some(u64::MAX);
        }
        self.finish(n)?;
        self.shared.checkpoint(true)
    }
    fn finish(&self, n: i64) -> Result<()> {
        let (p, t, h, s, old) = self.c.query_row(
            "SELECT p,target,hash,stage,old FROM actions WHERE id=? AND state='pending'",
            [n],
            |r| {
                Ok((
                    path(r.get(0)?),
                    path(r.get(1)?),
                    r.get::<_, Vec<u8>>(2)?,
                    path(r.get(3)?),
                    r.get::<_, Vec<u8>>(4)?,
                ))
            },
        )?;
        ensure!(
            s.starts_with(".simpledup/quarantine")
                && !p.starts_with(".simpledup")
                && !t.starts_with(".simpledup"),
            "Unsafe recovery record"
        );
        let a = self.checked(&p)?;
        let q = self.checked(&s)?;
        let m = a.symlink_metadata()?;
        if identity(&m) == old {
            if let Ok(sm) = q.symlink_metadata() {
                ensure!(
                    sm.is_symlink() && q.read_link()? == relative(&p, &t),
                    "Unexpected staging file"
                );
                fs::remove_file(q)?;
            }
            self.c.execute("DELETE FROM actions WHERE id=?", [n])?;
            return Ok(());
        }
        let displaced = q.symlink_metadata()?;
        ensure!(
            identity(&displaced) == old && m.is_symlink() && a.read_link()? == relative(&p, &t),
            "Ambiguous operation {n}. Both paths retained"
        );
        let tx = self.c.unchecked_transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO links VALUES(?,?,?,?)",
            params![bytes(&p), bytes(&t), h, stamp(&m)],
        )?;
        tx.execute("DELETE FROM files WHERE p=?", [bytes(&p)])?;
        tx.execute("UPDATE files SET chosen=1 WHERE p=?", [bytes(&t)])?;
        tx.execute(
            "UPDATE actions SET state=?,old=? WHERE id=?",
            params![
                if displaced.is_symlink() {
                    "retired"
                } else {
                    "held"
                },
                stamp(&displaced),
                n
            ],
        )?;
        tx.commit()?;
        if displaced.is_symlink() {
            fs::remove_file(q)?;
        }
        Ok(())
    }
    pub fn recover(&self) -> Result<()> {
        while let Some(n) = self
            .c
            .query_row(
                "SELECT id FROM actions WHERE state='pending' LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()?
        {
            self.stop()?;
            self.finish(n)?;
        }
        Ok(())
    }
    // A moved original may have a unique size. Only read an otherwise unique
    // file if its identity agrees with a missing managed target.
    pub fn locate(&self) -> Result<()> {
        let mut st=self.c.prepare("SELECT l.target,l.hash,f.size,f.stamp FROM links l JOIN files f ON f.p=l.target WHERE f.seen!=? AND f.chosen=1")?;
        let mut rows = st.query([&self.run])?;
        while let Some(row) = rows.next()? {
            self.stop()?;
            let old = path(row.get(0)?);
            let h: Vec<u8> = row.get(1)?;
            let size: u64 = row.get(2)?;
            let s: Vec<u8> = row.get(3)?;
            if self.excluded(&old)
                || self.root.join(old).try_exists().unwrap_or(true)
                || s.len() < 40
            {
                continue;
            }
            let found=self.c.query_row("SELECT p,stamp FROM files WHERE seen=? AND size=? AND substr(stamp,1,40)=? LIMIT 1",params![self.run,size,&s[..40]],|r|Ok((path(r.get(0)?),r.get::<_,Vec<u8>>(1)?))).optional()?;
            if let Some((p, new)) = found {
                if self
                    .c
                    .query_row("SELECT chosen FROM files WHERE p=?", [bytes(&p)], |r| {
                        r.get::<_, bool>(0)
                    })?
                {
                    continue;
                }
                if self.digest(&p, false)? == h
                    && stamp(&self.checked(&p)?.symlink_metadata()?) == new
                {
                    self.c.execute(
                        "UPDATE files SET hash=?,chosen=1,verified=seen WHERE p=?",
                        params![h, bytes(&p)],
                    )?;
                }
            }
        }
        Ok(())
    }
    fn verified_target(&self, t: &Path, hash: &[u8]) -> Result<bool> {
        // install() revalidates the live stamp immediately before each exchange.
        let verified = self.c.query_row(
            "SELECT verified IS seen FROM files WHERE p=?",
            [bytes(t)],
            |r| r.get::<_, bool>(0),
        )?;
        if verified {
            return Ok(true);
        }
        if self.digest(t, false)? != hash {
            return Ok(false);
        }
        self.c
            .execute("UPDATE files SET verified=seen WHERE p=?", [bytes(t)])?;
        Ok(true)
    }
    pub fn repair(&self) -> Result<()> {
        let mut last = 0;
        while let Some((n, p, h, old)) = self
            .c
            .query_row(
                "SELECT rowid,p,hash,stamp FROM links WHERE rowid>? ORDER BY rowid LIMIT 1",
                [last],
                |r| {
                    Ok((
                        r.get(0)?,
                        path(r.get(1)?),
                        r.get::<_, Vec<u8>>(2)?,
                        r.get::<_, Vec<u8>>(3)?,
                    ))
                },
            )
            .optional()?
        {
            last = n;
            self.stop()?;
            if self.excluded(&p) {
                continue;
            }
            let Ok(a) = self.checked(&p) else { continue };
            let Ok(m) = a.symlink_metadata() else {
                continue;
            };
            if !m.is_symlink() || stamp(&m) != old || a.try_exists().unwrap_or(true) {
                continue;
            }
            let found = self.first(&h)?;
            if let Some(t) = found
                && self.verified_target(&t, &h)?
            {
                self.install(&p, &t, &h, &old, true)?;
                self.progress().repairs += 1;
                self.log(format!("Repair   {} → {}", p.display(), t.display()))?;
            } else {
                self.warn(format!("Unresolved link   {}", p.display()))?;
            }
        }
        Ok(())
    }
    pub fn empty(&self) -> Result<()> {
        let mut last = 0;
        let mut verified = None;
        let mut held=self.c.prepare("SELECT id,p,stage,old,hash,size FROM actions WHERE state='held' AND id>? ORDER BY id LIMIT 1")?;
        while let Some((n, p, s, old, h, size)) = held
            .query_row([last], |r| {
                Ok((
                    r.get(0)?,
                    path(r.get(1)?),
                    path(r.get(2)?),
                    r.get::<_, Vec<u8>>(3)?,
                    r.get::<_, Vec<u8>>(4)?,
                    r.get::<_, u64>(5)?,
                ))
            })
            .optional()?
        {
            last = n;
            self.stop()?;
            ensure!(
                s.starts_with(".simpledup/quarantine") && !p.starts_with(".simpledup"),
                "Invalid quarantine path"
            );
            let check = (|| -> Result<()> {
                let q = self.checked(&s)?;
                let a = self.checked(&p)?;
                let t = path(self.c.query_row(
                    "SELECT target FROM links WHERE p=? AND hash=?",
                    params![bytes(&p), h],
                    |r| r.get(0),
                )?);
                let target = self.checked(&t)?;
                ensure!(
                    a.read_link()? == relative(&p, &t) && target.symlink_metadata()?.is_file(),
                    "Link or target changed"
                );
                let before = stamp(&target.symlink_metadata()?);
                let key = (t.clone(), before.clone(), h.clone());
                if verified.as_ref() != Some(&key) {
                    ensure!(self.digest(&t, false)? == h, "Target changed");
                    verified = Some(key);
                }
                ensure!(
                    before == stamp(&target.symlink_metadata()?)
                        && old == stamp(&q.symlink_metadata()?),
                    "Copy or target changed"
                );
                self.shared.checkpoint(true)?;
                fs::remove_file(q)?;
                Ok(())
            })();
            if let Err(e) = check {
                self.warn(format!("Retained {} · {e}", s.display()))?;
                continue;
            }
            self.c
                .execute("UPDATE actions SET state='cleared' WHERE id=?", [n])?;
            self.progress().removed += size;
        }
        Ok(())
    }
}
