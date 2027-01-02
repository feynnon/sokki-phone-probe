//! `sokki transcribe`'s own decoding: the app's decoders
//! (`--decode-audio-worker`, src-tauri/src/decode_worker.rs) turn the usual
//! audio files (WAV, MP3, M4A, Ogg/Opus, WebM, FLAC, AIFF, MP4/MOV sound)
//! into the 16 kHz WAV the app transcribes, so a Mac without ffmpeg gets
//! text too. ffmpeg stays for everything else ([`crate::ffmpeg`]).
//!
//! The file may come from anyone, so on macOS the worker runs in the same
//! kind of sandbox as ffmpeg: it reads only the input and its own app,
//! writes only below the output folder, opens no network connection and
//! starts no other program. The worker itself caps size, length, CPU time
//! and written bytes; here a wall clock stops it after [`TIMEOUT`].

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The worker's exit codes, copied from src-tauri/src/decode_worker.rs
/// (`EXIT_UNSUPPORTED`, `EXIT_TOO_LARGE`): the CLI doesn't link the app.
const EXIT_UNSUPPORTED: i32 = 3;
const EXIT_TOO_LARGE: i32 = 4;

/// Longest a decode may take; 8 hours of Opus decode in about a minute.
const TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Longest a probe (the worker without a file) may take.
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);

/// What the app's decoders made of a file.
#[derive(Debug)]
pub enum Decoded {
    /// The WAV is written.
    Wav,
    /// Not a format the app decodes itself: ffmpeg may still read it.
    Unsupported(String),
    /// The installed app is older than this command and has no decoder.
    NoWorker,
    /// Over the size or length limit (ffmpeg has none).
    TooLarge(String),
    /// Damaged, or the worker failed otherwise.
    Failed(String),
    /// Stopped: killed for its CPU time or for writing too much. A file that does that goes to no other decoder.
    Stopped(String),
}

/// Decodes `input` to `wav` (inside `out_dir`) with the app at `app`.
/// Before the file, a probe without any file checks that the worker starts
/// in its sandbox. Where the sandbox can't be applied there (a caller that
/// is sandboxed itself) the worker runs without it, with its own limits,
/// and says so once, as ffmpeg does. Once the file is open nothing is
/// retried: a worker taken over by a crafted file can't ask for a run
/// without the sandbox.
pub fn to_wav(app: &Path, input: &Path, out_dir: &Path, wav: &Path) -> Decoded {
    // The worker opens the very path the sandbox allows.
    let input = match input.canonicalize() {
        Ok(p) => p,
        Err(e) => return Decoded::Failed(format!("opening the file: {e}")),
    };
    let input = input.as_path();
    #[cfg(target_os = "macos")]
    if !Path::new(SANDBOX_EXEC).is_file() {
        eprintln!("sokki: {SANDBOX_EXEC} is missing; decoding without the sandbox");
    }
    to_wav_from(|| command(app, input, out_dir), SANDBOXED, app, input, wav)
}

/// Whether [`command`] wraps the worker in a sandbox on this platform.
const SANDBOXED: bool = cfg!(target_os = "macos");

/// The worker's usage line: a worker that prints it on a bare start is
/// there and running (`src-tauri/src/decode_worker.rs`).
const USAGE: &str = "usage: sokki --decode-audio-worker";

/// [`to_wav`] with the way to make the (sandboxed) command.
fn to_wav_from(
    make: impl Fn() -> std::io::Result<Command>,
    sandboxed: bool,
    app: &Path,
    input: &Path,
    wav: &Path,
) -> Decoded {
    let made = |m: std::io::Result<Command>| {
        m.map_err(|e| Decoded::Failed(format!("preparing the decoder: {e}")))
    };
    let ready = |r: &Run| matches!(r, Run::Done(Some(2), _, log) if log.contains(USAGE));
    let first = match made(make()) {
        Ok(c) => run(c, &[], PROBE_TIMEOUT),
        Err(d) => return d,
    };
    let unsandboxable = sandboxed
        && match &first {
            Run::Done(Some(SANDBOX_FAILED), _, log) => log.contains("sandbox_apply"),
            // sandbox-exec can't even start inside the caller's sandbox
            // (EPERM or EACCES); any other spawn error keeps the sandbox.
            Run::NotStarted(e) => e.kind() == std::io::ErrorKind::PermissionDenied,
            _ => false,
        };
    let cmd = if ready(&first) {
        match made(make()) {
            Ok(c) => c,
            Err(d) => return d,
        }
    } else if unsandboxable {
        let bare = run(Command::new(app), &[], PROBE_TIMEOUT);
        if !ready(&bare) {
            return not_ready(bare);
        }
        eprintln!(
            "sokki: the sandbox could not be applied here; decoding without it, \
             within the decoder's own limits"
        );
        Command::new(app)
    } else {
        return not_ready(first);
    };
    outcome(run(cmd, &[input, wav], TIMEOUT), wav)
}

/// Why a probe of the worker didn't answer with its usage line.
fn not_ready(probe: Run) -> Decoded {
    match probe {
        // An app without the worker rejects the flag.
        Run::Done(Some(2), _, _) => Decoded::NoWorker,
        // A probe is no file: whatever stops it, ffmpeg may still be tried.
        Run::TimedOut => Decoded::Failed(format!(
            "{NOT_STARTED} within {} s",
            PROBE_TIMEOUT.as_secs()
        )),
        other => match outcome(other, Path::new("")) {
            Decoded::Failed(why) | Decoded::Stopped(why) => {
                Decoded::Failed(format!("{NOT_STARTED}: {why}"))
            }
            d => d,
        },
    }
}

/// How the worker's message starts for a file proven damaged (mirrors
/// `DAMAGED` in `src-tauri/src/audio_toolkit/audio/decode.rs`).
pub const DAMAGED: &str = "the file is damaged";

/// How a failed probe starts its message ([`crate::mac`] tells it apart
/// from a damaged file).
pub const NOT_STARTED: &str = "Sokki's decoder didn't start";

/// sandbox-exec's exit code when it can't apply the profile.
const SANDBOX_FAILED: i32 = 71;

enum Run {
    /// The exit code, the signal that killed it (Unix) and stderr.
    Done(Option<i32>, Option<i32>, String),
    TimedOut,
    NotStarted(std::io::Error),
    /// Lost track of the running worker (waiting on it failed).
    Lost(std::io::Error),
}

/// Runs the worker with `files` (input and output; none for a probe).
fn run(mut cmd: Command, files: &[&Path], timeout: Duration) -> Run {
    cmd.arg("--decode-audio-worker")
        .args(files)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return Run::NotStarted(e),
    };
    let mut stderr = child.stderr.take();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        use std::io::Read;
        // At most 64 kB kept (a taken-over worker could write gigabytes);
        // the rest is read and dropped so the worker never blocks on it.
        let mut kept = Vec::new();
        if let Some(e) = stderr.as_mut() {
            let _ = e.by_ref().take(64 * 1024).read_to_end(&mut kept);
            let _ = std::io::copy(e, &mut std::io::sink());
        }
        // Only printable text: a taken-over worker's escape sequences
        // (clipboard writes, spoofed links) never reach the terminal.
        let text: String = String::from_utf8_lossy(&kept)
            .chars()
            .filter(|c| *c == '\n' || *c == '\t' || !c.is_control())
            .collect();
        let _ = tx.send(text);
    });
    // Whatever else still holds the pipe, the answer waits a few seconds.
    let log = move || rx.recv_timeout(Duration::from_secs(5)).unwrap_or_default();
    let began = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                #[cfg(unix)]
                let signal = std::os::unix::process::ExitStatusExt::signal(&st);
                #[cfg(not(unix))]
                let signal = None;
                return Run::Done(st.code(), signal, log());
            }
            Ok(None) if began.elapsed() > timeout => {
                let _ = child.kill();
                let _ = child.wait();
                return Run::TimedOut;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Run::Lost(e);
            }
        }
    }
}

fn outcome(run: Run, wav: &Path) -> Decoded {
    let (code, signal, log) = match run {
        Run::Done(code, signal, log) => (code, signal, log),
        // Wall-clock time includes slow reads: ffmpeg may still be tried.
        // Only the worker's own CPU and size limits stop for good.
        Run::TimedOut => {
            return Decoded::Failed(format!(
                "decoding took longer than {} minutes",
                TIMEOUT.as_secs() / 60
            ))
        }
        Run::NotStarted(e) => return Decoded::Failed(format!("starting the decoder: {e}")),
        // A wait error on this side proves nothing about the file.
        Run::Lost(e) => return Decoded::Failed(format!("lost track of the decoder: {e}")),
    };
    let last = log
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim()
        .to_string();
    // A worker taken over by a crafted file could leave a link to another
    // of the user's files there for the app to transcribe: only a plain file.
    // Nor a hard link to one: a WAV the worker wrote has one name.
    let plain = std::fs::symlink_metadata(wav).is_ok_and(|m| {
        #[cfg(unix)]
        let one_name = std::os::unix::fs::MetadataExt::nlink(&m) == 1;
        #[cfg(not(unix))]
        let one_name = true;
        m.file_type().is_file() && one_name
    });
    match code {
        Some(0) if !plain => Decoded::Failed("the decoder left no plain WAV file".into()),
        // A panic: its message, not the backtrace note after it.
        Some(101) => Decoded::Failed(format!(
            "the decoder crashed: {}",
            log.lines()
                .find(|l| l.contains("panicked"))
                .unwrap_or(&last)
        )),
        Some(0) => {
            // The worker's notes (parts skipped as damaged, a limit it
            // couldn't set): the user should see them with the transcript.
            for line in log.lines().filter(|l| !l.trim().is_empty()).take(20) {
                eprintln!("{line}");
            }
            Decoded::Wav
        }
        Some(EXIT_UNSUPPORTED) => Decoded::Unsupported(last),
        Some(EXIT_TOO_LARGE) => Decoded::TooLarge(last),
        // Killed for its own limits: RLIMIT_CPU (SIGXCPU), RLIMIT_FSIZE
        // (SIGXFSZ). Any other signal is a crash, which ffmpeg may survive.
        None => match signal {
            #[cfg(unix)]
            Some(libc::SIGXCPU | libc::SIGXFSZ) => {
                Decoded::Stopped("the decoder was stopped for using too much time or space".into())
            }
            Some(sig) => Decoded::Failed(format!("the decoder crashed (signal {sig})")),
            None => Decoded::Failed("the decoder stopped".into()),
        },
        _ if last.is_empty() => Decoded::Failed("the decoder stopped".into()),
        _ => Decoded::Failed(last),
    }
}

#[cfg(target_os = "macos")]
const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

/// The app binary, sandboxed on macOS.
#[cfg(target_os = "macos")]
fn command(app: &Path, input: &Path, out_dir: &Path) -> std::io::Result<Command> {
    let found = std::path::absolute(app)?;
    if !Path::new(SANDBOX_EXEC).is_file() {
        return Ok(Command::new(found));
    }
    let real = found.canonicalize()?;
    // The app's bundle (`Contents`), else only the binary's own folder.
    let dir = real
        .parent()
        .and_then(|macos| macos.parent())
        .filter(|c| c.file_name().is_some_and(|n| n == "Contents"))
        .or_else(|| real.parent())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| real.clone());
    let mut c = Command::new(SANDBOX_EXEC);
    c.arg("-p").arg(PROFILE);
    for (k, v) in [
        ("APP", found.clone()),
        ("APP_REAL", real),
        ("APP_DIR", dir),
        ("INPUT", input.canonicalize()?),
        ("OUT", out_dir.canonicalize()?),
    ] {
        let mut d = std::ffi::OsString::from(format!("{k}="));
        d.push(v.as_os_str());
        c.arg("-D").arg(d);
    }
    c.arg("--").arg(&found);
    Ok(c)
}

/// What the worker may do on macOS. Only parameters (`-D`) name paths.
#[cfg(target_os = "macos")]
const PROFILE: &str = r#"(version 1)
(deny default)
(import "system.sb")
(allow process-exec (literal (param "APP")) (literal (param "APP_REAL")))
(allow file-read* (literal (param "APP")) (literal (param "APP_REAL"))
  (subpath (param "APP_DIR")))
(allow file-read* (subpath "/usr/lib") (subpath "/System") (subpath "/Library/Apple")
  (subpath "/private/var/db/dyld"))
(allow file-read* (literal (param "INPUT")))
(allow file-read* file-write* (subpath (param "OUT")))
(deny network*)
"#;

/// Windows has no sandbox here; the worker's own limits apply.
#[cfg(not(target_os = "macos"))]
fn command(app: &Path, _input: &Path, _out_dir: &Path) -> std::io::Result<Command> {
    Ok(Command::new(app))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// The app (with the worker) and the folder of made-up audio files
    /// scripts/test-transcribe-no-ffmpeg.sh makes; `None` skips the test.
    fn setup() -> Option<(PathBuf, PathBuf, PathBuf)> {
        let (Some(app), Some(dir)) = (
            std::env::var_os("SOKKI_TEST_APP_BIN"),
            std::env::var_os("SOKKI_TEST_AUDIO_DIR"),
        ) else {
            eprintln!("SOKKI_TEST_APP_BIN / SOKKI_TEST_AUDIO_DIR not set; skipped");
            return None;
        };
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let out =
            std::env::temp_dir().join(format!("sokki-decode-test-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&out);
        std::fs::create_dir_all(&out).unwrap();
        Some((app.into(), dir.into(), out.canonicalize().unwrap()))
    }

    /// A fake app: a shell script that runs `body` with the worker's
    /// arguments ($2 input, $3 output).
    #[cfg(unix)]
    fn fake_app(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    #[cfg(unix)]
    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("sokki-decode-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d.canonicalize().unwrap()
    }

    /// A decoder that crashes is no limit hit: ffmpeg gets the file next.
    /// Only SIGXCPU and SIGXFSZ (the worker's own limits) stop for good.
    #[cfg(unix)]
    #[test]
    fn a_crash_is_a_failure_ffmpeg_may_retry_but_a_limit_stops() {
        let d = scratch("signals");
        let wav = d.join("out.wav");
        for (sig, stopped) in [
            ("SEGV", false),
            ("ABRT", false),
            ("XCPU", true),
            ("XFSZ", true),
        ] {
            let app = fake_app(&d, &format!("app-{sig}"), &format!("kill -{sig} $$"));
            let got = outcome(run(Command::new(&app), &[&d, &wav], TIMEOUT), &wav);
            if stopped {
                assert!(matches!(got, Decoded::Stopped(_)), "SIG{sig}: {got:?}");
            } else {
                assert!(
                    matches!(&got, Decoded::Failed(m) if m.contains("signal")),
                    "SIG{sig}: {got:?}"
                );
            }
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A worker that leaves a link (to another of the user's files) instead
    /// of a WAV is refused; a panic is reported by its message.
    #[cfg(unix)]
    #[test]
    fn a_link_instead_of_the_wav_is_refused_and_a_panic_named() {
        let d = scratch("link");
        let wav = d.join("out.wav");
        let private = d.join("private.wav");
        std::fs::write(&private, b"RIFF").unwrap();
        for ln in ["ln -s", "ln"] {
            let app = fake_app(
                &d,
                "app-link",
                &format!("{ln} '{}' \"$2\"", private.display()),
            );
            let got = outcome(run(Command::new(&app), &[&d, &wav], TIMEOUT), &wav);
            assert!(matches!(&got, Decoded::Failed(_)), "{ln}: {got:?}");
            let _ = std::fs::remove_file(&wav);
        }
        // Escape sequences are dropped.
        let app = fake_app(
            &d,
            "app-esc",
            "printf '\\033]52;c;eA==\\007ok\\n' >&2; exit 1",
        );
        match run(Command::new(&app), &[&d, &wav], TIMEOUT) {
            Run::Done(_, _, log) => {
                assert!(!log.contains('\u{1b}') && log.contains("ok"), "{log:?}")
            }
            _ => panic!("the worker didn't finish"),
        }
        // Megabytes on stderr: kept to 64 kB, and the run still ends.
        let app = fake_app(&d, "app-loud", "head -c 50000000 /dev/zero >&2; exit 1");
        match run(Command::new(&app), &[&d, &wav], TIMEOUT) {
            Run::Done(_, _, log) => assert!(log.len() <= 64 * 1024 * 3, "{}", log.len()),
            _ => panic!("the loud worker didn't finish"),
        }
        let app = fake_app(
            &d,
            "app-panic",
            "echo \"thread 'main' panicked at x.rs:1:1:\" >&2; echo 'note: run with RUST_BACKTRACE=1' >&2; exit 101",
        );
        let got = outcome(run(Command::new(&app), &[&d, &wav], TIMEOUT), &wav);
        assert!(
            matches!(&got, Decoded::Failed(m) if m.contains("panicked")),
            "{got:?}"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The fake worker's answer to a probe (no files): its usage line.
    const PROBE: &str =
        "[ -z \"$2\" ] && { echo 'usage: sokki --decode-audio-worker <input> <output.wav>' >&2; exit 2; }";

    /// A caller whose own sandbox won't even start sandbox-exec: the worker
    /// runs without it, as when sandbox-exec can't apply its profile.
    #[cfg(unix)]
    #[test]
    fn a_sandbox_that_cannot_start_falls_back_to_the_bare_worker() {
        let d = scratch("nostart");
        let input = d.join("in.wav");
        std::fs::write(&input, b"RIFF").unwrap();
        let wav = d.join("out.wav");
        let app = fake_app(&d, "app", &format!("{PROBE}\ncp \"$2\" \"$3\""));
        // Exec denied (EACCES, as a caller's sandbox refuses it).
        let denied = d.join("sandbox-exec");
        std::fs::write(&denied, "").unwrap();
        let cannot = || Ok(Command::new(&denied));
        let got = to_wav_from(cannot, true, &app, &input, &wav);
        assert!(matches!(got, Decoded::Wav), "{got:?}");
        // Any other failure to start (here: no such program) is no reason
        // to drop the sandbox.
        let _ = std::fs::remove_file(&wav);
        let missing = || Ok(Command::new(d.join("no-such-sandbox-exec")));
        let got = to_wav_from(missing, true, &app, &input, &wav);
        assert!(matches!(got, Decoded::Failed(_)), "{got:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A worker that is in its sandbox and reads the file can't get a
    /// second run without the sandbox by faking sandbox-exec's failure.
    #[cfg(unix)]
    #[test]
    fn a_worker_on_the_file_cannot_ask_for_a_run_without_the_sandbox() {
        let d = scratch("fake71");
        let input = d.join("in.wav");
        std::fs::write(&input, b"RIFF").unwrap();
        let wav = d.join("out.wav");
        // "Sandboxed": answers the probe, then pretends sandbox_apply failed.
        let jail = fake_app(
            &d,
            "jail",
            &format!(
                "{PROBE}\necho 'sandbox-exec: sandbox_apply: Operation not permitted' >&2; exit 71"
            ),
        );
        let bare_ran = d.join("bare-ran");
        let app = fake_app(
            &d,
            "app",
            &format!(
                "{PROBE}\ntouch \"{}\"; cp \"$2\" \"$3\"",
                bare_ran.display()
            ),
        );
        let got = to_wav_from(|| Ok(Command::new(&jail)), true, &app, &input, &wav);
        assert!(
            !bare_ran.exists(),
            "the file went to the worker without its sandbox"
        );
        assert!(matches!(got, Decoded::Failed(_)), "{got:?}");
        // An app without the worker (it rejects the flag) is named as such.
        let old = fake_app(
            &d,
            "old",
            "echo \"error: unexpected argument '$1' found\" >&2; exit 2",
        );
        let got = to_wav_from(|| Ok(Command::new(&old)), false, &old, &input, &wav);
        assert!(matches!(got, Decoded::NoWorker), "{got:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The sandboxed worker on every file: the usual audio formats become
    /// WAV, the others are named as not Sokki's own (ffmpeg then reads them).
    #[test]
    fn the_sandboxed_worker_decodes_everyday_audio() {
        let Some((app, dir, out)) = setup() else {
            return;
        };
        // The sandbox itself must apply here, or this tests the bare worker.
        #[cfg(target_os = "macos")]
        {
            let probe = dir.join("speech.wav");
            let cmd = command(&app, &probe, &out).unwrap();
            let r = run(cmd, &[&probe, &out.join("probe.wav")], TIMEOUT);
            assert!(
                matches!(r, Run::Done(Some(0), _, _)),
                "the sandboxed worker didn't run (a sandboxed shell can't nest sandbox-exec)"
            );
        }
        let mut n = 0;
        for f in std::fs::read_dir(&dir).unwrap() {
            let f = f.unwrap().path();
            let wav = out.join("audio.wav");
            let _ = std::fs::remove_file(&wav);
            let got = to_wav(&app, &f, &out, &wav);
            let ext = f.extension().and_then(|e| e.to_str()).unwrap_or_default();
            if ["wma", "txt"].contains(&ext) {
                assert!(
                    matches!(got, Decoded::Unsupported(_)),
                    "{}: {got:?}",
                    f.display()
                );
                continue;
            }
            assert!(matches!(got, Decoded::Wav), "{}: {got:?}", f.display());
            // Header plus at least half a second of 16 kHz 16-bit audio.
            let len = std::fs::metadata(&wav).unwrap().len();
            assert!(len > 44 + 16_000, "{}: {len} bytes", f.display());
            n += 1;
        }
        assert!(n >= 4, "only {n} audio files decoded");
        let _ = std::fs::remove_dir_all(&out);
    }

    /// The sandbox itself: told to read another file than the input, or to
    /// write outside its folder, the worker gets nothing done.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_sandbox_holds_the_worker_to_its_file_and_folder() {
        let Some((app, dir, out)) = setup() else {
            return;
        };
        let wav_in = dir.join("speech.wav");
        let other = out.join("other");
        std::fs::create_dir_all(&other).unwrap();
        let copy = other.join("copy.wav");
        std::fs::copy(&wav_in, &copy).unwrap();
        let worker = |input: &Path, read: &Path, write: &Path| {
            let mut c = command(&app, input, &out.join("w")).unwrap();
            c.arg("--decode-audio-worker")
                .arg(read)
                .arg(write)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap()
        };
        std::fs::create_dir_all(out.join("w")).unwrap();
        // Allowed: the input, into the folder.
        assert!(worker(&wav_in, &wav_in, &out.join("w/a.wav")).success());
        // Another file than the input.
        assert!(!worker(&wav_in, &copy, &out.join("w/b.wav")).success());
        assert!(!out.join("w/b.wav").exists());
        // Writing outside the folder.
        assert!(!worker(&wav_in, &wav_in, &other.join("c.wav")).success());
        assert!(!other.join("c.wav").exists());
        let _ = std::fs::remove_dir_all(&out);
    }
}
