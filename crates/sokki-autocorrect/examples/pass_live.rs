//! Night test: the language model's pass in a real app (Robin, 31 Dec 2026: words further back
//! change while he types on). `pass-live <pid> <bundle id> <out file> <keys per second> <runs>
//! [lines|undo|shortcut|plain] [standin|<llama-server url>]`, started from the lab bundle (`scripts/autocorrect-lab.sh pass-live`), so it runs
//! with the lab's Accessibility grant.
//!
//! It runs Sokki's own thread (`runner::start`) and keyboard hook, and types a made-up text as
//! real key events (from a second process), with pauses. The model is a stand-in that answers after half a second with the
//! known slips put right. Every slip is a real word, so the Sokki installed on this Mac, which runs
//! too, leaves them. Each run must end with nothing changed but slips. `lines`: another paragraph
//! below. `undo`: ⌘Z after the last change must bring the typed word back, and it stays.
//! `shortcut`: into two of three swaps comes ⌃D, which deletes what is selected, and nothing at
//! the text's end, where the cursor belongs: no word may go.
//! Posts keys into the front window: run ONLY when nobody uses the Mac.
//!
//! `behind` as the last word: any time, while somebody works. Keys go to `<pid>` alone (a Chrome
//! on backstage's hidden display), through the hook's own code but without a tap, so nobody's
//! keys are held, and nothing comes to the front (BEHIND=1 test-autocorrect-pass.sh). A Chrome
//! behind others doesn't run its menu's shortcuts, so the lab page does ⌘A and ⌘Z itself, with
//! the browser's own commands.
use std::ffi::c_void;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use sokki_autocorrect::pass::{Answer, Applied};
use sokki_autocorrect::{mac, runner, Field};

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn CGEventCreateKeyboardEvent(source: *const c_void, key: u16, down: bool) -> *const c_void;
    fn CGEventKeyboardSetUnicodeString(e: *const c_void, n: usize, s: *const u16);
    fn CGEventSetFlags(e: *const c_void, flags: u64);
    fn CGEventPost(tap: u32, e: *const c_void);
}
extern "C" {
    fn kill(pid: i32, signal: i32) -> i32;
}
#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(cf: *const c_void);
}

const TYPED: &str = "Gestern wahr ich lange im Garten und es ging mir gut. Ich glaube das wir \
                     noch mehr Licht brauchen, aber es sind schon fiel bessere als im letzten Jahr. \
                     Ich hoffe das du morgen auch kommst, weil wir seid Montag nichts gegessen haben \
                     und dann alles zusammen lesen ";
/// typed, meant: only words autocorrect leaves, here and in the installed Sokki
const SLIPS: [(&str, &str); 5] = [
    ("Gestern wahr", "Gestern war"),
    ("glaube das ", "glaube dass "),
    ("fiel", "viel"),
    ("hoffe das ", "hoffe dass "),
    ("wir seid", "wir seit"),
];
const BELOW: &str = "\n\nZweite Zeile";

fn meant(text: &str) -> String {
    SLIPS
        .iter()
        .fold(text.to_string(), |t, (a, b)| t.replace(a, b))
}

static FRONT: OnceLock<(i32, String)> = OnceLock::new();
/// The app needn't be in front: keys go to it alone.
static BEHIND: AtomicBool = AtomicBool::new(false);
type Keys = std::sync::mpsc::Sender<(u16, Option<char>, u64, bool)>;
static HOOK: OnceLock<Mutex<Keys>> = OnceLock::new();
fn ours(pid: i32) -> bool {
    if BEHIND.load(Ordering::SeqCst) {
        // ended by its guard when the hidden display went: no result, not a wrong one
        return unsafe { kill(pid, 0) } == 0;
    }
    mac::is_front(pid)
}
fn front() -> Option<(i32, String)> {
    FRONT.get().filter(|f| ours(f.0)).cloned()
}

/// The typist: Sokki's hook doesn't count keys its own process posted, so another one types.
static TYPIST: OnceLock<Mutex<std::process::ChildStdin>> = OnceLock::new();

fn key(code: u16, text: Option<char>, flags: u64) {
    if let Some(Ok(hook)) = HOOK.get().map(|h| h.lock()) {
        for down in [true, false] {
            let _ = hook.send((code, text, flags, down));
            std::thread::sleep(Duration::from_millis(4));
        }
        return;
    }
    if let Some(Ok(mut t)) = TYPIST.get().map(|t| t.lock()) {
        let c = text.map_or(0, u32::from);
        let _ = writeln!(t, "{code} {c} {flags}").and_then(|()| t.flush());
    }
}

/// `pass_live type`: posts the keys it is told on its input.
fn typist() {
    for line in std::io::stdin().lines().map_while(Result::ok) {
        let n: Vec<u64> = line.split(' ').filter_map(|x| x.parse().ok()).collect();
        if let [code, c, flags] = n[..] {
            let c = char::from_u32(c as u32).filter(|c| *c != '\0');
            post(code as u16, c, flags);
        }
    }
}

/// One key press and release at the HID level, as a keyboard sends it.
fn post(code: u16, text: Option<char>, flags: u64) {
    for down in [true, false] {
        unsafe {
            let e = CGEventCreateKeyboardEvent(std::ptr::null(), code, down);
            if e.is_null() {
                continue;
            }
            CGEventSetFlags(e, flags);
            if let Some(c) = text {
                let mut b = [0u16; 2];
                let u = c.encode_utf16(&mut b);
                CGEventKeyboardSetUnicodeString(e, u.len(), u.as_ptr());
            }
            CGEventPost(0, e); // kCGHIDEventTap
            CFRelease(e);
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}

fn text(c: char) {
    match c {
        ' ' => key(49, Some(c), 0),
        '\n' => key(36, Some('\r'), 0),
        _ => key(0, Some(c), 0),
    }
}

/// ⌃D into two of three holds, 0 to 40 ms after they begin. Returns how many there were.
fn shortcuts() -> Arc<AtomicUsize> {
    let sent = Arc::new(AtomicUsize::new(0));
    let n = sent.clone();
    std::thread::spawn(move || {
        let (mut seed, mut was) = (0x2545_f491_4f6c_dd1du64, false);
        loop {
            let holds = sokki_keys::hold::holding();
            if holds && !was {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                if seed % 3 != 0 {
                    std::thread::sleep(Duration::from_millis(seed / 3 % 40));
                    key(2, None, 1 << 18);
                    n.fetch_add(1, Ordering::SeqCst);
                }
            }
            was = holds;
            std::thread::sleep(Duration::from_millis(1));
        }
    });
    sent
}

static START: OnceLock<Instant> = OnceLock::new();
struct Lines(Mutex<std::fs::File>);
impl log::Log for Lines {
    fn enabled(&self, _: &log::Metadata) -> bool {
        true
    }
    fn log(&self, r: &log::Record) {
        if r.target().starts_with("sokki") || r.target().starts_with("pass_live") {
            say(
                &self.0,
                &format!(
                    "  {:>6} [{}] {}",
                    START.get_or_init(Instant::now).elapsed().as_millis(),
                    r.level(),
                    r.args()
                ),
            );
        }
    }
    fn flush(&self) {}
}

/// The built-in model behind a llama-server at `url`.
fn gemma(url: &str, text: &str) -> Option<Answer> {
    let (system, turns) = sokki_autocorrect::pass::local_turns();
    let mut messages = vec![serde_json::json!({"role": "system", "content": system})];
    for (i, turn) in turns.iter().chain([&text]).enumerate() {
        let role = if i % 2 == 0 { "user" } else { "assistant" };
        messages.push(serde_json::json!({"role": role, "content": turn}));
    }
    let body = serde_json::json!({"messages": messages, "max_tokens": 700});
    let out = std::process::Command::new("/usr/bin/curl")
        .args(["-s", "-H", "Content-Type: application/json", "-d"])
        .arg(body.to_string())
        .arg(format!("{url}/v1/chat/completions"))
        .output()
        .ok()?;
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    let answer = v["choices"][0]["message"]["content"].as_str()?;
    Some(Answer::Text(answer.trim().to_string()))
}

fn say(out: &Mutex<std::fs::File>, line: &str) {
    if let Ok(mut f) = out.lock() {
        let _ = writeln!(f, "{line}");
    }
}

fn value(front: &(i32, String)) -> String {
    mac::focused(Some(front.clone()), &[])
        .and_then(|f| f.value())
        .unwrap_or_default()
        .replace('\u{a0}', " ")
}

fn main() {
    let mut a: Vec<String> = std::env::args().collect();
    if a.get(1).is_some_and(|x| x == "type") {
        return typist();
    }
    let pid: i32 = a[1].parse().unwrap();
    let behind = a.last().is_some_and(|x| x == "behind");
    if behind {
        a.pop();
        BEHIND.store(true, Ordering::SeqCst);
        let _ = HOOK.set(Mutex::new(sokki_keys::type_through_hook(pid)));
    }
    let target = (pid, a[2].clone());
    let per_s: f64 = a[4].parse().unwrap();
    let runs: usize = a[5].parse().unwrap();
    let lines = a.get(6).is_some_and(|x| x == "lines");
    let undo = a.get(6).is_some_and(|x| x == "undo");
    // `undo`: the last slip is the last thing changed, so ⌘Z meets the change first
    let typed = if undo {
        TYPED.split_inclusive("nichts ").next().unwrap_or(TYPED)
    } else {
        TYPED
    };
    let out: &'static Lines = Box::leak(Box::new(Lines(Mutex::new(
        std::fs::File::create(&a[3]).unwrap(),
    ))));
    let _ = log::set_logger(out);
    log::set_max_level(log::LevelFilter::Debug);
    say(&out.0, &format!("trusted: {}", mac::trusted()));
    if !mac::trusted() {
        return;
    }
    let _hook = match (!behind)
        .then(sokki_keys::KeyboardListener::new)
        .transpose()
    {
        Ok(h) => h,
        Err(e) => return say(&out.0, &format!("no keyboard hook: {e}")),
    };
    let _ = FRONT.set(target.clone());
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .arg("type")
        .stdin(std::process::Stdio::piped())
        .spawn();
    let Some(stdin) = child.ok().and_then(|mut c| c.stdin.take()) else {
        return say(&out.0, "no typist");
    };
    let _ = TYPIST.set(Mutex::new(stdin));
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let done = Arc::new(AtomicUsize::new(0));
    let took = Arc::new(Mutex::new(Vec::<u128>::new()));
    let on = Arc::new(AtomicBool::new(true));
    let server = a.get(7).filter(|u| u.starts_with("http")).cloned();
    // how long a key takes to show, with a stand-in or the real model at work
    let latency = a.len() > 7;
    let mut shown: Vec<u128> = Vec::new();
    let (counted, times, enabled) = (done.clone(), took.clone(), on.clone());
    runner::start(runner::Options {
        load: Box::new(move || {
            sokki_typos::Typos::load(
                &root.join("mobile/keyboard/src/main/assets/sokki"),
                &root.join("crates/sokki-typos/data"),
            )
        }),
        kept_file: None,
        keys: sokki_keys::key_downs,
        trusted: mac::trusted,
        enabled: Box::new(move || enabled.load(Ordering::SeqCst)),
        front,
        report: Box::new(|_, outcome, _| log::info!("autocorrect: {outcome:?}")),
        keyboard: Box::new(|| None),
        user_words: Box::new(Vec::new),
        own_words: Box::new(Vec::new),
        abbreviations: Box::new(Vec::new),
        pass: Some(runner::PassHost {
            mode: Box::new(|| {
                Some(runner::PassMode {
                    pause: Duration::from_millis(500),
                    words: 8,
                })
            }),
            ready: Box::new(|| {}),
            ask: Arc::new(move |text| match &server {
                Some(url) => gemma(url, text),
                None => {
                    std::thread::sleep(Duration::from_millis(500));
                    Some(Answer::Text(meant(text)))
                }
            }),
            report: Box::new(move |_, applied, took| {
                if let Applied::Done { fixes, stopped } = applied {
                    counted.fetch_add(fixes.len(), Ordering::SeqCst);
                    log::info!("pass: {fixes:?}, stopped {stopped:?}, {took:?}");
                    if let Ok(mut t) = times.lock() {
                        t.push(took.as_millis());
                    }
                }
            }),
        }),
    });
    mac::prepare(Some(target.clone()), &[]);
    if behind {
        say(&out.0, "behind: keys to this app alone");
    } else {
        say(&out.0, &format!("in front: {}", mac::bring_to_front(pid)));
    }
    // Chrome shows its fields to Accessibility about 2 s after it is asked
    std::thread::sleep(Duration::from_secs(8));
    let shortcuts = a.get(6).is_some_and(|x| x == "shortcut").then(shortcuts);
    let (mut wrong, mut seed) = (0, 0x9e37_79b9_7f4a_7c15u64);
    for run in 0..runs {
        if !ours(pid) {
            say(&out.0, "result: the app is not in front, stopping");
            return;
        }
        // clear the field: ⌘A, Delete
        for _ in 0..4 {
            key(0, None, 1 << 20); // ⌘A
            std::thread::sleep(Duration::from_millis(150));
            key(51, None, 0);
            std::thread::sleep(Duration::from_millis(400));
            if value(&target).trim().is_empty() {
                break;
            }
        }
        if lines {
            BELOW.chars().for_each(text);
            key(126, None, 1 << 20); // ⌘↑
            std::thread::sleep(Duration::from_millis(400));
        }
        let mut words = 0;
        for c in typed.chars() {
            if !ours(pid) {
                return say(&out.0, "result: another app came to the front, stopping");
            }
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let r = (seed % 1000) as f64 / 1000.0;
            let mut wait = (1.0 / per_s) * (0.5 + r);
            if latency {
                let before = value(&target).chars().count();
                let t = Instant::now();
                text(c);
                while value(&target).chars().count() == before
                    && t.elapsed() < Duration::from_millis(500)
                {
                    std::thread::sleep(Duration::from_millis(1));
                }
                shown.push(t.elapsed().as_millis());
                wait = (wait - t.elapsed().as_secs_f64()).max(0.0);
            } else {
                text(c);
            }
            if c == ' ' {
                words += 1;
                if words % 7 == 0 {
                    wait += 0.4 + r; // a pause to think, shorter or longer than the pass waits
                }
            }
            std::thread::sleep(Duration::from_secs_f64(wait));
        }
        std::thread::sleep(Duration::from_secs(2));
        let end = value(&target);
        let below = if lines { BELOW } else { "" };
        // nothing changed but slips: putting the rest of them right gives the meant text
        // (Chrome leaves out the break of an empty line now and then: one or two are the same)
        let one_break = |t: String| t.replace("\n\n", "\n");
        let shape = one_break(meant(&end)) == one_break(meant(typed) + below);
        let left = SLIPS.iter().filter(|(a, _)| end.contains(a)).count();
        let mut ok = shape;
        let mut note = String::new();
        if undo {
            key(6, None, 1 << 20); // ⌘Z, on a U.S. layout
            std::thread::sleep(Duration::from_millis(500));
            let back = value(&target);
            let again = SLIPS.iter().filter(|(a, _)| back.contains(a)).count();
            // the app selects the word it brought back: on past it, as one would, and typed on
            key(124, None, 0);
            // the word put back stays
            "und so weiter ".chars().for_each(|c| {
                text(c);
                std::thread::sleep(Duration::from_millis(110));
            });
            std::thread::sleep(Duration::from_secs(2));
            let after = value(&target);
            let still = SLIPS.iter().filter(|(a, _)| after.contains(a)).count();
            ok &= again > left && still == again;
            note = format!(", ⌘Z: {left} -> {again} slips, after typing on {still}: {back:?}");
        }
        wrong += usize::from(!ok);
        let ok = if ok { "ok" } else { "WRONG" };
        say(&out.0, &format!("run {run}: {ok}, {left} slips left{note}"));
        if !shape {
            say(&out.0, &format!("  {end:?}"));
        }
    }
    on.store(false, Ordering::SeqCst);
    if latency {
        shown.sort_unstable();
        let at = |q: f64| shown[((shown.len() - 1) as f64 * q) as usize];
        say(
            &out.0,
            &format!(
                "latency: {} keys, shown after {} ms (median), {} (p95), {} (p99), {} (longest)",
                shown.len(),
                at(0.5),
                at(0.95),
                at(0.99),
                at(1.0)
            ),
        );
    }
    if let Some(n) = shortcuts {
        say(
            &out.0,
            &format!("⌃D into {} swaps", n.load(Ordering::SeqCst)),
        );
    }
    let mut t = took.lock().map(|t| t.clone()).unwrap_or_default();
    t.sort_unstable();
    say(
        &out.0,
        &format!(
            "result: {per_s}/s, {runs} runs, {wrong} wrong, {} of {} slips fixed, a swap took {} ms (longest {})",
            done.load(Ordering::SeqCst),
            runs * SLIPS.len(),
            t.get(t.len() / 2).unwrap_or(&0),
            t.last().unwrap_or(&0)
        ),
    );
}
