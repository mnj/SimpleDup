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
