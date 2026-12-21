use crate::{scan::*, store::*};
use std::{fs, os::unix::fs::symlink, path::Path};
fn temp() -> tempfile::TempDir {
    tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap()
}
fn go(d: &Path, m: Mode) -> Progress {
    let s = Shared::default();
    let result = run(d, Settings::default(), m, &s).unwrap();
    let _ = result.page(0).unwrap();
    s.data.into_inner().unwrap()
}
fn sample(d: &Path) {
    fs::create_dir(d.join("deep")).unwrap();
    fs::write(d.join("a"), b"abc").unwrap();
    fs::write(d.join("deep/b"), b"abc").unwrap();
    let f = fs::File::open(d.join("a")).unwrap();
    f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(10))
        .unwrap();
}
#[test]
fn repeat_move_and_empty() {
    let dir = temp();
    let d = dir.path();
    sample(d);
    assert_eq!(go(d, Mode::Apply).matches, 1);
    assert_eq!(fs::read_link(d.join("deep/b")).unwrap(), Path::new("../a"));
    assert_eq!(go(d, Mode::Apply).read, 0);
    fs::write(d.join("c"), b"abc").unwrap();
    fs::File::open(d.join("c"))
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH)
        .unwrap();
    assert_eq!(go(d, Mode::Apply).matches, 1);
    assert_eq!(fs::read_link(d.join("c")).unwrap(), Path::new("a"));
    fs::rename(d.join("a"), d.join("z")).unwrap();
    let preview = go(d, Mode::Dry);
    assert_eq!(preview.repairs, 2);
    assert_eq!(preview.read, 3);
    assert!(!d.join("c").exists());
    assert_eq!(go(d, Mode::Apply).repairs, 2);
    assert_eq!(fs::read(d.join("c")).unwrap(), b"abc");
    assert_eq!(go(d, Mode::Empty).removed, 6);
}
#[test]
fn dry_and_backup() {
    let dir = temp();
    let d = dir.path();
    sample(d);
    assert_eq!(go(d, Mode::Dry).matches, 1);
    let main = d.join(".simpledup/index.sqlite");
    assert!(!main.exists());
    assert!(!d.join("deep/b").is_symlink());
    go(d, Mode::Apply);
    let before = fs::read(&main).unwrap();
    go(d, Mode::Dry);
    assert_eq!(before, fs::read(main).unwrap());
    let backups = d.join(".simpledup/backups");
    assert!(!backups.exists());
    for _ in 0..6 {
        go(d, Mode::Apply);
    }
    assert_eq!(fs::read_dir(backups).unwrap().count(), 5);
    assert_eq!(fs::read_dir(d.join(".simpledup/tmp")).unwrap().count(), 0);
}
#[test]
fn filters_and_cache() {
    let dir = temp();
    let d = dir.path();
    fs::write(d.join("x"), b"123").unwrap();
    fs::write(d.join("y"), b"321").unwrap();
    fs::write(d.join("z"), b"1234").unwrap();
    symlink("x", d.join("alias")).unwrap();
    assert_eq!(go(d, Mode::Apply).read, 6);
    assert_eq!(go(d, Mode::Apply).read, 0);
    fs::write(d.join("y"), b"123").unwrap();
    assert_eq!(go(d, Mode::Apply).matches, 1);
    fs::write(d.join("x"), b"456").unwrap();
    let p = go(d, Mode::Empty);
    assert_eq!(p.removed, 0);
    assert_eq!(p.held, 3);
}
#[test]
fn many() {
    let dir = temp();
    let d = dir.path();
    for i in 0..8 {
        let mut data = vec![42; 100000];
        data[99999] = i % 3;
        fs::write(d.join(i.to_string()), data).unwrap();
    }
    assert_eq!(go(d, Mode::Apply).matches, 5);
    assert_eq!(go(d, Mode::Apply).read, 0);
}
#[test]
fn exclusions_and_hardlinks() {
    let dir = temp();
    let d = dir.path();
    sample(d);
    fs::hard_link(d.join("a"), d.join("hard")).unwrap();
    let s = Shared::default();
    run(
        d,
        Settings {
            exclusions: vec!["deep".into()],
            ..Default::default()
        },
        Mode::Apply,
        &s,
    )
    .unwrap();
    assert_eq!(settings(d).unwrap().exclusions, ["deep"]);
    assert_eq!(s.data.lock().unwrap().matches, 0);
    assert_eq!(go(d, Mode::Apply).matches, 0);
}
#[test]
fn cancel_and_blocked_backup() {
    let dir = temp();
    let d = dir.path();
    sample(d);
    let s = Shared::default();
    s.stop.store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(run(d, Settings::default(), Mode::Dry, &s).is_err());
    assert!(!d.join(".simpledup").exists());
    go(d, Mode::Apply);
    fs::write(d.join("extra"), b"abc").unwrap();
    fs::write(d.join(".simpledup/backups"), b"occupied").unwrap();
    let main = d.join(".simpledup/index.sqlite");
    let before = fs::read(&main).unwrap();
    assert!(run(d, Settings::default(), Mode::Apply, &Shared::default()).is_err());
    assert_eq!(before, fs::read(main).unwrap());
    assert!(!d.join("extra").is_symlink());
}
#[test]
fn recovery_on_either_side_of_exchange() {
    for exchanged in [false, true] {
        let dir = temp();
        let d = dir.path();
        sample(d);
        go(d, Mode::Apply);
        let c = db(&d.join(".simpledup/index.sqlite"), false).unwrap();
        let stage = d.join(path(
            c.query_row("SELECT stage FROM actions", [], |r| r.get(0))
                .unwrap(),
        ));
        c.execute_batch(
            "DELETE FROM links;UPDATE actions SET state='pending',old=substr(old,1,40);",
        )
        .unwrap();
        drop(c);
        if !exchanged {
            fs::remove_file(d.join("deep/b")).unwrap();
            fs::rename(stage, d.join("deep/b")).unwrap();
        }
        let p = go(d, Mode::Apply);
        assert_eq!(p.held, 3);
        assert_eq!(fs::read(d.join("deep/b")).unwrap(), b"abc");
        assert!(d.join("deep/b").is_symlink());
    }
}
#[test]
fn changed_link_untouched() {
    let dir = temp();
    let d = dir.path();
    sample(d);
    go(d, Mode::Apply);
    fs::remove_file(d.join("deep/b")).unwrap();
    symlink("../other", d.join("deep/b")).unwrap();
    fs::rename(d.join("a"), d.join("z")).unwrap();
    assert_eq!(go(d, Mode::Apply).repairs, 0);
    assert_eq!(
        fs::read_link(d.join("deep/b")).unwrap(),
        Path::new("../other")
    );
}
#[test]
fn unique_large_sparse() {
    let dir = temp();
    let d = dir.path();
    fs::File::create(d.join("large"))
        .unwrap()
        .set_len(8 * 1024 * 1024 * 1024)
        .unwrap();
    let p = go(d, Mode::Dry);
    assert_eq!(p.read, 0);
    assert_eq!(p.count, 1);
}
#[test]
#[ignore = "large synthetic SQLite catalog for peak memory measurement"]
fn memory_catalog() {
    let dir = temp();
    let d = dir.path();
    go(d, Mode::Apply);
    let c = db(&d.join(".simpledup/index.sqlite"), false).unwrap();
    c.execute_batch("WITH RECURSIVE seq(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM seq WHERE x<250000)
 INSERT INTO files(p,size,stamp,mtime,ns,seen,chosen)
 SELECT CAST(printf('library/archive/%08d.mkv',x) AS BLOB),1000000,zeroblob(56),0,0,'old',0 FROM seq;").unwrap();
    drop(c);
    go(d, Mode::Dry);
    println!(
        "{}",
        fs::read_to_string("/proc/self/status")
            .unwrap()
            .lines()
            .find(|l| l.starts_with("VmHWM"))
            .unwrap()
    );
}

#[test]
fn memory_preferences() {
    let dir = temp();
    let d = dir.path();
    assert!(settings(d).unwrap().memory_protection);
    save_guard(d, false).unwrap();
    let saved = settings(d).unwrap();
    assert!(!saved.memory_protection);
    let s = Shared::default();
    s.guard.lock().unwrap().simulated = Some(u64::MAX);
    run(d, saved, Mode::Dry, &s).unwrap();
    save_guard(d, true).unwrap();
    assert!(settings(d).unwrap().memory_protection);
    assert!(run(d, settings(d).unwrap(), Mode::Apply, &s).is_err());
    assert!(!d.join(".simpledup/index.sqlite").exists());
}
#[test]
fn memory_stop_during_exchange() {
    let dir = temp();
    let d = dir.path();
    sample(d);
    let s = Shared::default();
    s.trip_after_exchange
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let error = run(d, Settings::default(), Mode::Apply, &s).err().unwrap();
    assert!(error.to_string().contains("1536 MiB"), "{error:#}");
    assert_eq!(fs::read(d.join("deep/b")).unwrap(), b"abc");
    assert_eq!(go(d, Mode::Apply).held, 3);
}

#[test]
fn minimum_size_is_inclusive_and_skips_content_reads() {
    let dir = temp();
    let root = dir.path();
    for (name, len) in [
        ("tiny", 99_999),
        ("tiny2", 99_999),
        ("exact", 100_000),
        ("exact2", 100_000),
    ] {
        fs::File::create(root.join(name))
            .unwrap()
            .set_len(len)
            .unwrap();
    }
    let s = Shared::default();
    let config = Settings {
        minimum_kb: 100,
        ..Default::default()
    };
    let preview = run(root, config.clone(), Mode::Dry, &s).unwrap();
    assert_eq!(
        (preview.files, preview.matches, preview.amount),
        (2, 1, 100_000)
    );
    assert_eq!(s.data.lock().unwrap().read, 200_000);
    assert_eq!(s.data.lock().unwrap().skipped_small, 2);
    drop(preview);
    assert_eq!(settings(root).unwrap().minimum_kb, 0);
    run(root, config, Mode::Apply, &Shared::default()).unwrap();
    assert_eq!(settings(root).unwrap().minimum_kb, 100);
    assert!(!root.join("tiny2").is_symlink());
    assert_eq!(go(root, Mode::Dry).matches, 1);
}

#[test]
fn paged_export_uses_escaped_relative_links() {
    let dir = temp();
    let root = dir.path().join("Media #1");
    fs::create_dir(&root).unwrap();
    let name = "A → <b> & #%.png";
    for f in [name, "b.png", "c.png", "d.png"] {
        fs::write(root.join(f), b"data").unwrap();
    }
    fs::File::open(root.join(name))
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH)
        .unwrap();
    let r = run(&root, Settings::default(), Mode::Dry, &Shared::default()).unwrap();
    assert_eq!(r.total, 3);
    let out = dir.path().join("reports");
    assert!(r.export_to(&out, 0).is_err());
    let index = r.export_to(&out, 2).unwrap();
    let first = fs::read_to_string(&index).unwrap();
    assert_eq!(first.matches("<article>").count(), 2);
    assert!(first.contains("A → &lt;b&gt; &amp; #%.png"));
    assert!(first.contains("../../Media%20%231/A%20%E2%86%92%20%3Cb%3E%20%26%20%23%25.png"));
    assert!(first.contains("href=\"page-2.html\""));
    assert!(first.contains("<template>"));
    let second = fs::read_to_string(index.with_file_name("page-2.html")).unwrap();
    assert_eq!(second.matches("<article>").count(), 1);
    assert!(second.contains("href=\"index.html\""));
    assert!(!index.with_file_name("page-3.html").exists());
    drop(r);
    assert!(!root.join(".simpledup/index.sqlite").exists());
    assert!(index.is_file());
    assert!(crate::report::reports_dir().unwrap().ends_with("reports"));
}

#[test]
fn automatic_comparison_uses_quarantine_and_dry_run_does_not_replace_it() {
    use crate::report::Report;
    let dir = temp();
    let d = dir.path();
    sample(d);
    go(d, Mode::Apply);
    let report = Report::latest(d).unwrap().unwrap();
    let pair = report.page(0).unwrap().pop().unwrap().pair.unwrap();
    assert_eq!(pair.original, Path::new("a"));
    assert_eq!(pair.duplicate, Path::new("deep/b"));
    assert!(pair.second().starts_with(".simpledup/quarantine"));
    assert!(!d.join(pair.second()).is_symlink());
    assert_eq!(fs::read(d.join(pair.second())).unwrap(), b"abc");
    let html = report.export_to(&d.join("reports"), 5).unwrap();
    assert!(
        fs::read_to_string(html)
            .unwrap()
            .contains(".simpledup/quarantine/")
    );
    let dry = run(d, Settings::default(), Mode::Dry, &Shared::default()).unwrap();
    assert_eq!(dry.total, 0);
    drop(dry);
    assert_eq!(Report::latest(d).unwrap().unwrap().total, 1);
}

#[test]
fn cancellation_is_distinct_from_scan_errors() {
    let dir = temp();
    let s = Shared::default();
    s.stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let error = run(dir.path(), Settings::default(), Mode::Dry, &s)
        .err()
        .unwrap();
    assert!(error.is::<Cancelled>());
}
