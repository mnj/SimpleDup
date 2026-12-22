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

const FFMPEG: &str = "/usr/bin/ffmpeg";
const GST: &str = "/usr/bin/gst-launch-1.0";
const BWRAP: &str = "/usr/bin/bwrap";
const WIDTH: usize = 480;
const HEIGHT: usize = 270;
const FRAME: usize = WIDTH * HEIGHT * 3;

pub struct Check {
    pub name: &'static str,
    pub result: Result<String>,
}

impl Check {
    pub fn summary(&self) -> String {
        match &self.result {
            Ok(detail) => format!("PASS   {}  ·  {detail}", self.name),
            Err(error) => format!("FAIL   {}  ·  {error:#}", self.name),
        }
    }
}

fn executable(path: &str) -> Result<()> {
    ensure!(
        std::fs::metadata(path)
            .with_context(|| path.to_owned())?
            .is_file(),
        "{path} is not a file"
    );
    rustix::fs::access(path, rustix::fs::Access::EXEC_OK)
        .with_context(|| format!("Cannot execute {path}"))
}

#[derive(Clone, Copy, PartialEq)]
enum Decoder {
    FFmpeg,
    GStreamer,
}

impl Decoder {
    fn path(self) -> &'static str {
        match self {
            Self::FFmpeg => FFMPEG,
            Self::GStreamer => GST,
        }
    }

    fn check(self, stop: &AtomicBool) -> Result<String> {
        executable(self.path())?;
        let sample = include_bytes!("preview.jpg");
        let name = Path::new("sample.jpg");
        let size = sample.len() as u64;
        let dir = tempfile::tempdir().context("Cannot create temporary folder for JPEG test")?;
        std::fs::write(dir.path().join(name), sample).context("Cannot write test JPEG")?;
        let file = input(dir.path(), name, size)?;
        let mut cmd = sandbox_command(file, self);
        cmd.arg(if self == Self::FFmpeg {
            "-version"
        } else {
            "--version"
        });
        let version = version(cmd, stop).context("Sandbox startup (--ro-bind-fd)")?;
        let image = self
            .render(input(dir.path(), name, size)?, false, stop)
            .with_context(|| format!("{version} · JPEG decode"))?;
        let center = image[(WIDTH / 2, HEIGHT / 2)];
        ensure!(
            center.r() > 200 && center.g() < 50 && center.b() < 50,
            "Unexpected color in decoded JPEG"
        );
        Ok(format!("{version} · JPEG verified"))
    }

    fn render(self, file: File, audio: bool, stop: &AtomicBool) -> Result<ColorImage> {
        let mut cmd = sandbox_command(file, self);
        match self {
            Self::FFmpeg => ffmpeg_args(&mut cmd, audio),
            Self::GStreamer => gst_args(&mut cmd, audio),
        }
        let bytes = run(cmd, stop)?;
        if self == Self::GStreamer && audio {
            return waveform(&bytes);
        }
        ensure!(
            bytes.len() == FRAME,
            "Incomplete preview (received {} of {FRAME} bytes)",
            bytes.len()
        );
        Ok(ColorImage::from_rgb([WIDTH, HEIGHT], &bytes))
    }
}

pub fn diagnostics() -> Vec<Check> {
    let stop = AtomicBool::new(false);
    let bwrap = executable(BWRAP).and_then(|_| {
        let mut cmd = Command::new(BWRAP);
        cmd.env_clear().arg("--version").stdin(Stdio::null());
        version(cmd, &stop)
    });
    vec![
        Check {
            name: "Bubblewrap executable · /usr/bin/bwrap",
            result: bwrap,
        },
        Check {
            name: "FFmpeg · /usr/bin/ffmpeg",
            result: Decoder::FFmpeg.check(&stop),
        },
        Check {
            name: "GStreamer (fallback) · /usr/bin/gst-launch-1.0",
            result: Decoder::GStreamer.check(&stop),
        },
    ]
}

fn version(cmd: Command, stop: &AtomicBool) -> Result<String> {
    let bytes = run(cmd, stop)?;
    let line = String::from_utf8_lossy(&bytes)
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned();
    ensure!(!line.is_empty(), "No version returned");
    Ok(line)
}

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
    with_fallback(stop, |decoder| {
        executable(decoder.path())?;
        decoder.render(file.try_clone()?, audio, stop)
    })
}

fn with_fallback(
    stop: &AtomicBool,
    mut render: impl FnMut(Decoder) -> Result<ColorImage>,
) -> Result<ColorImage> {
    render(Decoder::FFmpeg).or_else(|error| {
        if stop.load(Ordering::Relaxed) {
            return Err(error);
        }
        render(Decoder::GStreamer).with_context(|| format!("FFmpeg: {error:#}\nGStreamer"))
    })
}

fn gst_args(cmd: &mut Command, audio: bool) {
    cmd.args(["-q", "filesrc", "location=/media", "!", "decodebin", "!"]);
    if audio {
        cmd.args([
            "audioconvert",
            "!",
            "audioresample",
            "!",
            "audio/x-raw,format=S16LE,channels=1,rate=8000",
            "!",
            "audiobuffersplit",
            "output-buffer-duration=1/10",
            "!",
            "identity",
            "eos-after=101",
        ]);
    } else {
        cmd.args([
            "videoconvert",
            "!",
            "videoscale",
            "!",
            "video/x-raw,format=RGB,width=480,height=270,pixel-aspect-ratio=1/1",
            "!",
            "imagefreeze",
            "num-buffers=1",
        ]);
    }
    cmd.args(["!", "fdsink", "fd=1", "sync=false"]);
}

// Only fixed-format PCM crosses the sandbox boundary, never encoded audio.
fn waveform(bytes: &[u8]) -> Result<ColorImage> {
    let bytes = &bytes[..bytes.len().min(160_000)];
    ensure!(
        !bytes.is_empty() && bytes.len().is_multiple_of(2),
        "Invalid waveform samples"
    );
    let mut image = ColorImage::filled([WIDTH, HEIGHT], eframe::egui::Color32::BLACK);
    let samples = bytes.len() / 2;
    for x in 0..WIDTH {
        let start = x * samples / WIDTH;
        let end = ((x + 1) * samples / WIDTH).max(start + 1);
        let peak = bytes[2 * start..2 * end]
            .chunks_exact(2)
            .map(|pair| i16::from_le_bytes([pair[0], pair[1]]).unsigned_abs() as usize)
            .max()
            .unwrap_or_default();
        let height = peak * (HEIGHT / 2 - 1) / 32768;
        for y in HEIGHT / 2 - height..=HEIGHT / 2 + height {
            image[(x, y)] = eframe::egui::Color32::from_rgb(150, 225, 199);
        }
    }
    Ok(image)
}

fn ffmpeg_args(cmd: &mut Command, audio: bool) {
    cmd.args([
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
    ]);
}

fn sandbox_command(file: File, decoder: Decoder) -> Command {
    let mut cmd = Command::new(BWRAP);
    // Bubblewrap binds the already checked descriptor. Never expose the archive,
    // a shell, network, or a writable host directory to the decoder.
    cmd.env_clear()
        .args([
            "--unshare-all",
            "--new-session",
            "--die-with-parent",
            "--clearenv",
            "--setenv",
            "HOME",
            "/tmp",
            "--ro-bind",
            decoder.path(),
            "/bin/decoder",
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
            "/bin/decoder",
        ])
        .stdin(file);
    cmd
}

fn run(mut cmd: Command, stop: &AtomicBool) -> Result<Vec<u8>> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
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
    // Drain stderr concurrently so repeated decoder errors cannot stall the child.
    let mut stderr = child.stderr.take().unwrap();
    let errors = thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stderr.by_ref().take(2048).read_to_end(&mut bytes);
        let _ = std::io::copy(&mut stderr, &mut std::io::sink());
        bytes
    });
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
    let errors = errors.join().unwrap_or_default();
    if !status.success() {
        let message = String::from_utf8_lossy(&errors)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if message.starts_with("bwrap:") {
            bail!("Bubblewrap unavailable: {message}")
        }
        if !message.is_empty() {
            bail!("{status}: {message}")
        }
        bail!("Preview process failed ({status})")
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fallback_only_after_failure_and_never_after_cancellation() {
        let stop = AtomicBool::new(false);
        let mut calls = vec![];
        with_fallback(&stop, |decoder| {
            calls.push(decoder);
            if decoder == Decoder::FFmpeg {
                bail!("missing decoder");
            }
            waveform(&[0, 0])
        })
        .unwrap();
        assert!(calls == [Decoder::FFmpeg, Decoder::GStreamer]);
        with_fallback(&stop, |decoder| {
            assert!(decoder == Decoder::FFmpeg);
            waveform(&[0, 0])
        })
        .unwrap();
        assert!(
            with_fallback(&stop, |decoder| {
                assert!(decoder == Decoder::FFmpeg);
                stop.store(true, Ordering::Relaxed);
                bail!("cancelled")
            })
            .is_err()
        );
    }

    #[test]
    fn checks_executable_access() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("tool");
        assert!(executable(file.to_str().unwrap()).is_err());
        std::fs::write(&file, b"").unwrap();
        assert!(executable(file.to_str().unwrap()).is_err());
        assert!(executable("/bin/sh").is_ok());
    }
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
        Decoder::FFmpeg.check(&AtomicBool::new(false)).unwrap();
        media(Decoder::FFmpeg);
    }

    #[test]
    #[ignore = "requires GStreamer plugins, FFmpeg fixture generation and Bubblewrap"]
    fn sandboxed_media_gstreamer() {
        Decoder::GStreamer.check(&AtomicBool::new(false)).unwrap();
        media(Decoder::GStreamer);
    }

    fn media(decoder: Decoder) {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let d = tempfile::tempdir_in(root).unwrap();
        let stop = AtomicBool::new(false);
        for (name, source) in [
            ("photo.jpg", "color=c=red:s=6000x4000"),
            ("test.png", "color=c=red:s=64x64"),
            ("test.mp4", "testsrc2=s=128x72"),
            ("test.wav", "sine=frequency=440"),
        ] {
            let path = d.path().join(name);
            let mut cmd = Command::new("/usr/bin/ffmpeg");
            cmd.args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                source,
                "-t",
                if name.ends_with("wav") { "12" } else { "1" },
            ]);
            if name.ends_with("png") || name.ends_with("jpg") {
                cmd.args(["-frames:v", "1"]);
            }
            if name.ends_with("mp4") {
                cmd.args(["-c:v", "mpeg4"]);
            }
            assert!(cmd.arg(&path).status().unwrap().success());
            let size = path.metadata().unwrap().len();
            let audio = name.ends_with("wav");
            let frame = match decoder {
                Decoder::FFmpeg => decode(d.path(), Path::new(name), size, audio, &stop),
                Decoder::GStreamer => with_fallback(&stop, |backend| {
                    if backend == Decoder::FFmpeg {
                        bail!("FFmpeg unavailable");
                    }
                    backend.render(input(d.path(), Path::new(name), size)?, audio, &stop)
                }),
            }
            .with_context(|| name)
            .unwrap();
            assert_eq!(frame.size, [WIDTH, HEIGHT]);
            assert!(frame.pixels.iter().any(|c| c.r() > 50 || c.g() > 50));
        }
    }
}
