use crate::{
    ops::{relative, safe},
    scan::{Engine, Mode},
    store::*,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, Row, params};
use std::{
    fs::{DirBuilder, File},
    io::{BufWriter, Write},
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    time::SystemTime,
};

pub fn size(n: u64) -> String {
    let mut value = n as f64;
    for unit in ["B", "KiB", "MiB", "GiB", "TiB", "PiB"] {
        if value < 1024. {
            return if unit == "B" {
                format!("{n} B")
            } else {
                format!("{value:.1} {unit}")
            };
        }
        value /= 1024.;
    }
    format!("{n} B")
}

pub const PAGE_SIZE: usize = 100;
pub const MAX_EXPORT: usize = 10_000;

#[derive(Clone, Debug)]
pub struct Pair {
    pub original: PathBuf,
    pub duplicate: PathBuf,
    pub stage: Option<PathBuf>,
    pub size: u64,
}
impl Pair {
    pub fn second(&self) -> &Path {
        self.stage.as_deref().unwrap_or(&self.duplicate)
    }
}
pub struct Item {
    pub text: String,
    pub pair: Option<Pair>,
}
fn item(r: &Row) -> rusqlite::Result<Item> {
    let pair = if let Some(original) = r.get::<_, Option<Vec<u8>>>(1)? {
        Some(Pair {
            original: path(original),
            duplicate: path(r.get(2)?),
            stage: r.get::<_, Option<Vec<u8>>>(3)?.map(path),
            size: r.get(4)?,
        })
    } else {
        None
    };
    Ok(Item {
        text: r.get(0)?,
        pair,
    })
}

// The old text-only report was also replaced on every run. Do this only in
// the working database, after backup or in the disposable dry-run copy.
pub fn reset(db: &Connection) -> Result<()> {
    db.execute_batch("BEGIN;
        DROP TABLE IF EXISTS report;
        CREATE TABLE report(id INTEGER PRIMARY KEY,msg TEXT NOT NULL,original BLOB,duplicate BLOB,stage BLOB,size INTEGER);
        CREATE TABLE IF NOT EXISTS report_info(run TEXT,kind TEXT,total INTEGER,files INTEGER,matches INTEGER,amount INTEGER,minimum INTEGER,details TEXT);
        DELETE FROM report_info;
        COMMIT;")?;
    Ok(())
}

pub struct Report {
    pub root: PathBuf,
    file: PathBuf,
    run: String,
    pub kind: String,
    pub total: usize,
    pub files: u64,
    pub matches: u64,
    pub amount: u64,
    pub minimum: u64,
    pub details: String,
    pub scratch: Option<Scratch>,
    _preview_lock: Option<File>,
}
const SELECT: &str =
    "SELECT msg,original,duplicate,stage,size FROM report WHERE id>? ORDER BY id LIMIT ?";
impl Report {
    pub fn finish(
        e: &Engine,
        mode: Mode,
        file: PathBuf,
        scratch: Option<Scratch>,
        lock: Option<File>,
    ) -> Result<Self> {
        let kind = match mode {
            Mode::Dry => "Dry run",
            Mode::Apply => "Automatic scan",
            Mode::Empty => "Quarantine cleanup",
        };
        let total =
            e.c.query_row("SELECT count(*) FROM report", [], |r| r.get(0))?;
        let p = e.progress().clone();
        let mut details = format!(
            "{} read   ·   {} below minimum   ·   {} link repairs   ·   {} issues",
            size(p.read),
            p.skipped_small,
            p.repairs,
            p.issues
        );
        if !e.dry {
            details.push_str(&format!(
                "   ·   {} held   ·   {} removed",
                size(p.held),
                size(p.removed)
            ));
        }
        e.c.execute(
            "INSERT INTO report_info VALUES(?,?,?,?,?,?,?,?)",
            params![
                e.run,
                kind,
                total,
                p.count,
                p.matches,
                p.amount,
                e.minimum_bytes,
                details
            ],
        )?;
        Ok(Self {
            root: e.root.clone(),
            file,
            run: e.run.clone(),
            kind: kind.into(),
            total,
            files: p.count,
            matches: p.matches,
            amount: p.amount,
            minimum: e.minimum_bytes,
            details,
            scratch,
            _preview_lock: lock,
        })
    }
    pub fn latest(root: &Path) -> Result<Option<Self>> {
        use rusqlite::OptionalExtension;
        let file = root.join(".simpledup/index.sqlite");
        if !check_file(&file)? {
            return Ok(None);
        }
        let c = db(&file, true)?;
        if !c.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='report_info' AND type='table')",
            [],
            |r| r.get::<_, bool>(0),
        )? {
            return Ok(None);
        }
        Ok(c.query_row(
            "SELECT run,kind,total,files,matches,amount,minimum,details FROM report_info LIMIT 1",
            [],
            |r| {
                Ok(Self {
                    root: root.to_owned(),
                    file,
                    run: r.get(0)?,
                    kind: r.get(1)?,
                    total: r.get(2)?,
                    files: r.get(3)?,
                    matches: r.get(4)?,
                    amount: r.get(5)?,
                    minimum: r.get(6)?,
                    details: r.get(7)?,
                    scratch: None,
                    _preview_lock: None,
                })
            },
        )
        .optional()?)
    }
    fn reader(&self) -> Result<Connection> {
        let c = db(&self.file, true)?;
        c.execute_batch("BEGIN")?;
        ensure!(
            c.query_row(
                "SELECT EXISTS(SELECT 1 FROM report_info WHERE run=?)",
                [&self.run],
                |r| r.get::<_, bool>(0)
            )?,
            "Results have changed. Reopen this master folder."
        );
        Ok(c)
    }
    pub fn page(&self, offset: usize) -> Result<Vec<Item>> {
        let c = self.reader()?;
        let mut st = c.prepare(SELECT)?;
        Ok(st
            .query_map(params![offset, PAGE_SIZE], item)?
            .collect::<rusqlite::Result<_>>()?)
    }
    pub fn export(&self, per_page: usize) -> Result<PathBuf> {
        self.export_to(&reports_dir()?, per_page)
    }
    pub(crate) fn export_to(&self, base: &Path, per_page: usize) -> Result<PathBuf> {
        ensure!(
            (1..=MAX_EXPORT).contains(&per_page),
            "Choose 1–10,000 rows per HTML page"
        );
        let db = self.reader()?;
        if !base.try_exists()? {
            DirBuilder::new()
                .mode(0o700)
                .create(base)
                .with_context(|| {
                    format!(
                        "Cannot create {}. The app directory must be writable",
                        base.display()
                    )
                })?;
        }
        ensure!(
            base.symlink_metadata()?.is_dir(),
            "Expected a reports directory, not a symlink"
        );
        let now = chrono::DateTime::<chrono::Utc>::from(SystemTime::now());
        let stamp = now.format("%Y-%m-%d_%H-%M-%S%.6fZ").to_string();
        let dir = base.join(&stamp);
        DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .with_context(|| format!("Cannot create {}", dir.display()))?;
        let pages = self.total.div_ceil(per_page).max(1);
        let mut query = db.prepare(SELECT)?;
        for page in 1..=pages {
            let output = dir.join(filename(page));
            let mut out = BufWriter::new(File::create_new(&output)?);
            writeln!(out, "{}", include_str!("report.html"))?;
            writeln!(
                out,
                "<header><div>SimpleDup &nbsp; / &nbsp; {} &nbsp; / &nbsp; {stamp}</div><h1>{} duplicates · {} files indexed</h1><p>{} · Minimum {} bytes · {} duplicate bytes</p></header>",
                escape(&self.kind),
                self.matches,
                self.files,
                escape(&self.root.display().to_string()),
                self.minimum,
                self.amount
            )?;
            writeln!(
                out,
                "<p>Open A for the original or B for the {}. Links depend on the files remaining in place. Inline previews use your browser.</p>",
                if self.scratch.is_some() {
                    "duplicate"
                } else {
                    "quarantined copy"
                }
            )?;
            writeln!(out, "<p>{}</p>", escape(&self.details))?;
            navigation(&mut out, page, pages)?;
            let rows = query.query_map(params![(page - 1) * per_page, per_page], item)?;
            for row in rows {
                let row = row?;
                if let Some(pair) = row.pair {
                    for p in [&pair.original, &pair.duplicate, pair.second()] {
                        safe(p)?;
                    }
                    let a = url(&output, &self.root.join(&pair.original));
                    let b = url(&output, &self.root.join(pair.second()));
                    writeln!(
                        out,
                        "<article><strong>{} · {} bytes</strong><a href=\"{a}\" target=_blank rel=noreferrer>A · {}</a><a href=\"{b}\" target=_blank rel=noreferrer>B · {}</a>",
                        escape(&row.text),
                        pair.size,
                        escape(&pair.original.display().to_string()),
                        escape(&pair.duplicate.display().to_string())
                    )?;
                    if let Some(tag) =
                        media_tag(&pair.original).or_else(|| media_tag(&pair.duplicate))
                    {
                        writeln!(
                            out,
                            "<details><summary>Compare A and B</summary><template><div class=pair>"
                        )?;
                        for (name, src) in [("A", a), ("B", b)] {
                            write!(out, "<div>{name}")?;
                            if tag == "img" {
                                write!(out, "<img src=\"{src}\" alt=\"Preview unavailable\">")?;
                            } else {
                                write!(
                                    out,
                                    "<{tag} controls preload=metadata src=\"{src}\"></{tag}>"
                                )?;
                            }
                            writeln!(out, "</div>")?;
                        }
                        writeln!(out, "</div></template></details>")?;
                    }
                    writeln!(out, "</article>")?;
                } else {
                    writeln!(out, "<article>{}</article>", escape(&row.text))?;
                }
            }
            if self.total == 0 {
                writeln!(out, "<p>No matches or issues to report.</p>")?;
            }
            navigation(&mut out, page, pages)?;
            writeln!(out, "</main></body></html>")?;
            out.flush()?;
        }
        Ok(dir.join(filename(1)))
    }
}
pub fn reports_dir() -> Result<PathBuf> {
    Ok(std::env::current_exe()?
        .parent()
        .context("No executable directory")?
        .join("reports"))
}
fn filename(page: usize) -> String {
    if page == 1 {
        "index.html".into()
    } else {
        format!("page-{page}.html")
    }
}
fn navigation(out: &mut impl Write, page: usize, pages: usize) -> Result<()> {
    write!(out, "<nav>Page {page} of {pages}")?;
    if page > 1 {
        write!(
            out,
            "<a href=\"index.html\">First</a><a href=\"{}\">Previous</a>",
            filename(page - 1)
        )?;
    }
    if page < pages {
        write!(out, "<a href=\"{}\">Next</a>", filename(page + 1))?;
    }
    writeln!(out, "</nav>")?;
    Ok(())
}
fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}
fn url(from: &Path, to: &Path) -> String {
    use std::fmt::Write;
    let mut result = String::new();
    for &b in bytes(&relative(from, to)) {
        if b.is_ascii_alphanumeric() || b"/.-_~".contains(&b) {
            result.push(char::from(b));
        } else {
            write!(result, "%{b:02X}").unwrap();
        }
    }
    result
}
pub fn media_tag(p: &Path) -> Option<&'static str> {
    match p.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" | "png" | "webp" | "gif" | "avif" | "bmp" | "apng" => Some("img"),
        "mp4" | "webm" | "m4v" | "mov" | "mkv" | "ogv" => Some("video"),
        "wav" | "flac" | "aac" | "m4a" | "mp3" | "ogg" | "opus" | "aiff" | "wma" => Some("audio"),
        _ => None,
    }
}
