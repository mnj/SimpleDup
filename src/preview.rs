//! Decode one small frame per requested file. No media parser runs in the UI process.
use crate::{
    ops::safe,
    report::{Pair, media_tag},
};
use anyhow::{Context, Result, bail, ensure};
use eframe::egui::ColorImage;
use rustix::fs::{Mode, OFlags, ResolveFlags, openat2};
use std::{
    fs::File,
    io::Read,
    os::unix::process::CommandExt,
    path::Path,
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

const WIDTH: usize = 480;
const HEIGHT: usize = 270;
const FRAME: usize = WIDTH * HEIGHT * 3;

pub fn frames(root: &Path, pair: &Pair, stop: &AtomicBool) -> [Result<ColorImage>; 2] {
    let audio =
        media_tag(&pair.original) == Some("audio") || media_tag(&pair.duplicate) == Some("audio");
    [&pair.original, pair.second()].map(|p| decode(root, p, pair.size, audio, stop))
}
fn input(root: &Path, p: &Path, size: u64) -> Result<File> {
    safe(p)?;
    let fd = openat2(
        File::open(root)?,
        p,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
    )
    .context("File unavailable, moved or replaced by a link")?;
    let f = File::from(fd);
    let meta = f.metadata()?;
    ensure!(
        meta.is_file() && meta.len() == size,
        "File type or size changed since the scan"
    );
    Ok(f)
}
fn decode(root: &Path, p: &Path, size: u64, audio: bool, stop: &AtomicBool) -> Result<ColorImage> {
    ensure!(!stop.load(Ordering::Relaxed), "Preview cancelled");
    let file = input(root, p, size)?;
    ensure!(
        Path::new("/usr/bin/ffmpeg").is_file(),
        "Install FFmpeg to preview media"
    );
    let mut cmd = Command::new("/usr/bin/bwrap");
    // Bubblewrap binds the already checked descriptor. Never expose the archive,
    // a shell, network, or a writable host directory to the decoder.
    cmd.env_clear().args([
        "--unshare-all",
        "--new-session",
        "--die-with-parent",
        "--clearenv",
        "--ro-bind",
        "/usr/bin/ffmpeg",
        "/bin/ffmpeg",
        "--ro-bind",
        "/usr/lib",
        "/usr/lib",
        "--ro-bind",
        "/lib",
        "/lib",
        "--ro-bind-try",
        "/lib64",
        "/lib64",
        "--ro-bind-try",
        "/usr/lib64",
        "/usr/lib64",
        "--dev",
        "/dev",
        "--ro-bind-fd",
        "0",
        "/media",
        "--",
        "/bin/ffmpeg",
        "-nostdin",
        "-v",
        "error",
        "-max_alloc",
        "67108864",
        "-threads",
        "1",
        "-filter_threads",
        "1",
        "-filter_complex_threads",
        "1",
        "-protocol_whitelist",
        "file",
        "-probesize",
        "4194304",
        "-analyzeduration",
        "3000000",
        "-i",
        "/media",
    ]);
    if audio {
        cmd.args([
            "-filter_complex",
            "[0:a:0]atrim=duration=10,aresample=8000,showwavespic=s=480x270:colors=0x96e1c7[v]",
            "-map",
            "[v]",
        ]);
    } else {
        cmd.args([
            "-map",
            "0:v:0",
            "-vf",
            "scale=480:270:force_original_aspect_ratio=decrease,pad=480:270:(ow-iw)/2:(oh-ih)/2",
        ]);
    }
    cmd.args([
        "-frames:v",
        "1",
        "-threads",
        "1",
        "-f",
        "rawvideo",
        "-pix_fmt",
        "rgb24",
        "pipe:1",
    ])
    .stdin(file)
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    // Only the child gets this address-space cap. setrlimit is async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            let cap = 1024 * 1024 * 1024;
            if libc::setrlimit(
                libc::RLIMIT_AS,
                &libc::rlimit {
                    rlim_cur: cap,
                    rlim_max: cap,
                },
            ) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd
        .spawn()
        .context("Cannot start Bubblewrap. Install bubblewrap for isolated previews")?;
    let stdout = child.stdout.take().unwrap();
    let reader = thread::spawn(move || {
        let mut bytes = Vec::with_capacity(FRAME);
        stdout
            .take(FRAME as u64)
            .read_to_end(&mut bytes)
            .map(|_| bytes)
    });
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if stop.load(Ordering::Relaxed) || started.elapsed() > Duration::from_secs(10) {
            let _ = child.kill();
            let _ = child.wait();
            bail!("Preview cancelled or timed out")
        }
        thread::sleep(Duration::from_millis(25));
    };
    let bytes = reader
        .join()
        .map_err(|_| anyhow::anyhow!("Cannot read preview"))??;
    if !status.success() || bytes.len() != FRAME {
        let mut error = String::new();
        let _ = child
            .stderr
            .take()
            .unwrap()
            .take(512)
            .read_to_string(&mut error);
        if error.starts_with("bwrap:") {
            bail!(
                "Bubblewrap unavailable: {}",
                error.lines().next().unwrap_or_default()
            )
        }
        bail!("No preview available for this media format")
    }
    Ok(ColorImage::from_rgb([WIDTH, HEIGHT], &bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn refuses_links_and_traversal() {
        let d = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        std::fs::write(d.path().join("sample"), b"abc").unwrap();
        std::os::unix::fs::symlink("sample", d.path().join("link")).unwrap();
        assert!(input(d.path(), Path::new("link"), 3).is_err());
        assert!(input(d.path(), Path::new("../sample"), 3).is_err());
        assert!(input(d.path(), Path::new("sample"), 4).is_err());
    }
    #[test]
    #[ignore = "requires local FFmpeg and Bubblewrap with working user namespaces"]
    fn sandboxed_media() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let d = tempfile::tempdir_in(root).unwrap();
        let stop = AtomicBool::new(false);
        for (name, source) in [
            ("test.png", "color=c=red:s=64x64"),
            ("test.mp4", "testsrc2=s=128x72"),
            ("test.wav", "sine=frequency=440"),
        ] {
            let path = d.path().join(name);
            let mut cmd = Command::new("/usr/bin/ffmpeg");
            cmd.args(["-v", "error", "-f", "lavfi", "-i", source, "-t", "1"]);
            if name.ends_with("png") {
                cmd.args(["-frames:v", "1"]);
            }
            if name.ends_with("mp4") {
                cmd.args(["-c:v", "mpeg4"]);
            }
            assert!(cmd.arg(&path).status().unwrap().success());
            let frame = decode(
                d.path(),
                Path::new(name),
                path.metadata().unwrap().len(),
                name.ends_with("wav"),
                &stop,
            )
            .unwrap();
            assert_eq!(frame.size, [WIDTH, HEIGHT]);
            assert!(frame.pixels.iter().any(|c| c.r() > 50 || c.g() > 50));
        }
    }
}
