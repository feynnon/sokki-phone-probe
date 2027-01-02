//! The thread that runs autocorrect while its switch is on (off until the user turns it on).
//!
//! The keyboard hook only counts key presses; this thread notices a new count and reads the
//! focused field. It sleeps while the switch is off or Accessibility isn't granted, so the
//! hook and the permission watch in `src-tauri/src/accessibility.rs` stay exactly as they are.
//! SPDX-License-Identifier: GPL-3.0-only

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::pass::{Answer, Applied};
use crate::{Autocorrect, Outcome};

/// How often the thread looks at the key count.
const TICK: Duration = Duration::from_millis(15);
/// How long after a key the thread keeps looking while the app hasn't shown it yet.
const CATCH_UP: Duration = Duration::from_millis(300);

/// Called with every fix, skip and undo: the app, what happened, and how long it took.
pub type Report = Box<dyn Fn(&str, &Outcome, Duration) + Send>;

/// What the host gives the thread.
pub struct Options {
    /// Loads the phone's model ([`sokki_typos::Typos::load`]): only once the switch is first
    /// turned on, so Sokki doesn't carry its ~50 MB while autocorrect is off.
    pub load: Box<dyn FnOnce() -> Result<sokki_typos::Typos, String> + Send>,
    /// Where the words kept by undoing a fix live.
    pub kept_file: Option<std::path::PathBuf>,
    /// Key presses so far (`sokki_keys::key_downs`).
    pub keys: fn() -> u64,
    /// Whether Sokki has Accessibility right now (always on Windows).
    pub trusted: fn() -> bool,
    /// The user's switch (read about once a second).
    pub enabled: Box<dyn Fn() -> bool + Send>,
    /// The app in front: (pid, bundle id), from NSWorkspace; (pid, file name) on Windows.
    pub front: fn() -> Option<(i32, String)>,
    /// Called with every fix, skip and undo, for the log and counts.
    pub report: Report,
    /// The letter keys of the layout in use, row by row ([`sokki_typos::Typos::set_keyboard`]);
    /// read every few seconds while autocorrect is on. None keeps what the model has.
    pub keyboard: Box<dyn Fn() -> Option<[String; 3]> + Send>,
    /// The user's own words (Sokki's Vocabulary and learned words), read every few seconds
    /// while autocorrect is on ([`Autocorrect::set_user_words`]).
    pub user_words: Box<dyn Fn() -> Vec<String> + Send>,
    /// Words the user typed key by key 3+ times (from the journal), read with the user's words;
    /// the host keeps the count cheap ([`Autocorrect::set_own_words`]).
    pub own_words: Box<dyn Fn() -> Vec<String> + Send>,
    /// The user's abbreviations (short form, long form), read with the user's words
    /// ([`Autocorrect::set_abbreviations`]).
    pub abbreviations: Box<dyn Fn() -> Vec<(String, String)> + Send>,
    /// The language model's pass over what was typed ([`crate::pass`]); None: this host has none.
    pub pass: Option<PassHost>,
}

/// Asks the model about a text; None: no answer.
pub type AskModel = Arc<dyn Fn(&str) -> Option<Answer> + Send + Sync>;
/// Called with the app, what happened and how long it took.
pub type PassReport = Box<dyn Fn(&str, &Applied, Duration) + Send>;

/// The language model behind [`crate::pass`], as the host runs it.
pub struct PassHost {
    /// How to ask, or None while the pass is off (read about once a second and before a swap).
    pub mode: Box<dyn Fn() -> Option<PassMode> + Send>,
    /// The user is typing where the pass works: get the model ready. Called at most every
    /// [`READY_EVERY`]; must return at once.
    pub ready: Box<dyn Fn() + Send>,
    /// Runs on a thread of its own.
    pub ask: AskModel,
    /// After words were changed or couldn't be ([`Applied::Done`]).
    pub report: PassReport,
}

/// When to ask the model.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PassMode {
    /// after this long without a key
    pub pause: Duration,
    /// or as soon as this many finished words wait, without a pause
    pub words: usize,
}

/// See [`PassHost::ready`].
pub const READY_EVERY: Duration = Duration::from_secs(20);
/// The changes are made once no key came for this long: between two words of normal typing,
/// seldom inside one.
const GAP: Duration = Duration::from_millis(150);
/// How often to try again while the field isn't ready for the changes, and for how long.
const RETRY: Duration = Duration::from_millis(200);
const GIVE_UP: Duration = Duration::from_secs(10);
/// After no answer (the model loads, or is gone) nothing is asked for this long; and so often
/// again without a new key.
const FAILED: Duration = Duration::from_secs(3);
const TRIES: u32 = 3;

/// So often in a row another place is selected than asked until an app is left alone.
const ODD: u32 = 3;

/// How often it is seen, while typing on, whether enough words wait.
const ASK_EVERY: Duration = Duration::from_millis(300);

/// The app list, shared with the thread.
#[derive(Clone, Default)]
pub struct Handle {
    excluded: Arc<Mutex<Vec<String>>>,
}

impl Handle {
    /// Apps the user excluded (bundle ids), besides [`crate::NEVER`] and Apple's own.
    pub fn set_excluded(&self, apps: Vec<String>) {
        if let Ok(mut x) = self.excluded.lock() {
            *x = apps;
        }
    }
}

/// Starts the thread. It does nothing until `enabled` says yes.
pub fn start(options: Options) -> Handle {
    let handle = Handle::default();
    let h = handle.clone();
    let spawned = std::thread::Builder::new()
        .name("autocorrect".into())
        .spawn(move || run(h, options));
    if let Err(e) = spawned {
        log::error!("autocorrect: could not start its thread: {e}");
    }
    handle
}

fn run(h: Handle, o: Options) {
    let mut load = Some(o.load);
    let mut ac: Option<Autocorrect> = None;
    let mut seen = (o.keys)();
    let mut on = false;
    let mut checked = Instant::now() - Duration::from_secs(10);
    let mut key_at = Instant::now();
    let mut rows: Option<[String; 3]> = None;
    let mut user_words: Option<Vec<String>> = None;
    let mut abbreviations: Option<Vec<(String, String)>> = None;
    let mut own_words: Option<Vec<String>> = None;
    let mut rows_at = Instant::now() - Duration::from_secs(60);
    let mut pass = PassLoop::new();
    loop {
        std::thread::sleep(TICK);
        if checked.elapsed() >= Duration::from_secs(1) {
            checked = Instant::now();
            let now_on = (o.enabled)();
            if now_on != on {
                log::info!("autocorrect: {}", if now_on { "on" } else { "off" });
                on = now_on;
            }
            if let Some(p) = &o.pass {
                pass.set_mode((p.mode)().filter(|_| on));
            }
        }
        if !on || !(o.trusted)() {
            if let Some(a) = ac.as_mut() {
                a.reset();
            }
            seen = (o.keys)();
            // off: wake twice a second, not 66 times
            std::thread::sleep(Duration::from_millis(485));
            continue;
        }
        if ac.is_none() {
            let Some(f) = load.take() else {
                std::thread::sleep(Duration::from_secs(5));
                continue;
            };
            let t = Instant::now();
            match f() {
                Ok(typos) => {
                    log::info!(
                        "autocorrect: model loaded in {} ms",
                        t.elapsed().as_millis()
                    );
                    ac = Some(Autocorrect::new(typos, o.kept_file.clone()));
                }
                Err(e) => {
                    log::error!("autocorrect: can't load the model, staying off: {e}");
                    continue;
                }
            }
        }
        let Some(ac) = ac.as_mut() else { continue };
        if rows_at.elapsed() >= Duration::from_secs(5) {
            rows_at = Instant::now();
            let now_rows = (o.keyboard)();
            if now_rows.is_some() && now_rows != rows {
                if let Some(r) = &now_rows {
                    ac.set_keyboard(r);
                    log::info!(
                        "autocorrect: keyboard rows set ({} letters)",
                        r.iter().map(|x| x.trim().chars().count()).sum::<usize>()
                    );
                }
                rows = now_rows;
            }
            ac.reload_kept();
            let now_words = (o.user_words)();
            if user_words.as_ref() != Some(&now_words) {
                let n = ac.set_user_words(&now_words);
                log::info!("autocorrect: {n} of the user's own words");
                user_words = Some(now_words);
            }
            let now_own = (o.own_words)();
            if own_words.as_ref() != Some(&now_own) {
                let n = ac.set_own_words(&now_own);
                log::info!(
                    "autocorrect: {n} own words of {} typed often",
                    now_own.len()
                );
                own_words = Some(now_own);
            }
            let now_abbr = (o.abbreviations)();
            if abbreviations.as_ref() != Some(&now_abbr) {
                ac.set_abbreviations(&now_abbr);
                log::info!("autocorrect: {} abbreviations", now_abbr.len());
                abbreviations = Some(now_abbr);
            }
        }
        if checked.elapsed() < TICK {
            // just checked the switch: also get the app in front ready (once per app)
            let excluded = h.excluded.lock().map(|x| x.clone()).unwrap_or_default();
            crate::platform::prepare((o.front)(), &excluded);
        }
        let now = (o.keys)();
        if let Some(p) = &o.pass {
            if now == seen && (!ac.stale() || key_at.elapsed() >= CATCH_UP) {
                let field = || {
                    let excluded = h.excluded.lock().map(|x| x.clone()).unwrap_or_default();
                    crate::platform::focused((o.front)(), &excluded)
                };
                // the app was behind the keys at the last look: look again
                let look = |ac: &mut Autocorrect, f: &crate::platform::PlatformField| {
                    if !ac.pass_behind(f) {
                        return;
                    }
                    let started = Instant::now();
                    let outcome = ac.on_key(f, &o.keys);
                    // a change that wasn't typed is no word missed
                    if !matches!(outcome, Outcome::Nothing | Outcome::Missed { .. }) {
                        (o.report)(crate::Field::app(f), &outcome, started.elapsed());
                    }
                };
                pass.tick(p, ac, seen, key_at.elapsed(), &field, &look);
            }
        }
        let catching_up = ac.stale() && key_at.elapsed() < CATCH_UP;
        if now == seen && !catching_up {
            continue;
        }
        if now != seen {
            seen = now;
            key_at = Instant::now();
        }
        let excluded = h.excluded.lock().map(|x| x.clone()).unwrap_or_default();
        let started = Instant::now();
        let Some(field) = crate::platform::focused((o.front)(), &excluded) else {
            ac.reset();
            continue;
        };
        let outcome = ac.on_key(&field, &o.keys);
        if outcome != Outcome::Nothing {
            (o.report)(crate::Field::app(&field), &outcome, started.elapsed());
        }
        if let Some(p) = &o.pass {
            pass.typed(p, ac, &field);
            for note in ac.pass_notes() {
                (o.report)(crate::Field::app(&field), &note, started.elapsed());
            }
        }
    }
}

/// When the pass asks its model and makes the changes, between the keys.
struct PassLoop {
    mode: Option<PassMode>,
    answers: (
        std::sync::mpsc::Sender<Option<Answer>>,
        std::sync::mpsc::Receiver<Option<Answer>>,
    ),
    /// the key count at the last look after a pause: one look a pause is enough
    looked: Option<u64>,
    /// the key count at which the changes that wait were left alone until the next key
    rest: Option<u64>,
    ready_at: Option<Instant>,
    answered_at: Instant,
    tried_at: Instant,
    /// Apps where another place was selected than asked, and how often in a row. From [`ODD`] on
    /// their fields count places in another way than they show, and they are left alone; once
    /// can be a click in that moment.
    odd: HashMap<String, u32>,
    /// the app typed in isn't left alone
    here: bool,
    /// why the changes wait
    why: Option<&'static str>,
    /// asked in a row without an answer, and when last
    failures: u32,
    failed_at: Instant,
    /// when it was last seen whether enough words wait, while typing on
    asked_at: Instant,
}

impl PassLoop {
    fn new() -> PassLoop {
        PassLoop {
            mode: None,
            answers: std::sync::mpsc::channel(),
            looked: None,
            rest: None,
            ready_at: None,
            answered_at: Instant::now(),
            tried_at: Instant::now(),
            odd: HashMap::new(),
            here: true,
            why: None,
            failures: 0,
            failed_at: Instant::now(),
            asked_at: Instant::now(),
        }
    }

    fn set_mode(&mut self, mode: Option<PassMode>) {
        if mode.is_some() != self.mode.is_some() {
            log::info!(
                "autocorrect: the language model reads along: {}",
                if mode.is_some() { "on" } else { "off" }
            );
        }
        self.mode = mode;
    }

    /// What came of a swap in `app`, for [`PassLoop::odd`].
    fn swapped(&mut self, app: &str, done: &Applied) {
        let Applied::Done { fixes, stopped } = done else {
            return;
        };
        if *stopped == Some("selected another place") {
            let n = self.odd.entry(app.to_string()).or_default();
            *n += 1;
            self.here = *n < ODD;
        } else if !fixes.is_empty() {
            self.odd.remove(app);
        }
    }

    fn ask(&mut self, p: &PassHost, ac: &mut Autocorrect, field: &dyn crate::Field, enough: usize) {
        if self.failures > 0 && self.failed_at.elapsed() < FAILED {
            return;
        }
        let Some(ask) = ac.pass_ask(enough) else {
            return;
        };
        if !field.replaceable() {
            ac.pass_skip();
            return;
        }
        log::debug!(
            "autocorrect: the pass asks about {} characters",
            ask.text.chars().count()
        );
        let (tx, model) = (self.answers.0.clone(), p.ask.clone());
        let started = std::thread::Builder::new()
            .name("autocorrect-pass".into())
            .spawn(move || {
                let answer =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| model(&ask.text)));
                let _ = tx.send(answer.unwrap_or(None));
            });
        if started.is_err() {
            ac.pass_answer(None);
        }
    }

    /// After a look at the field for a new key.
    fn typed(&mut self, p: &PassHost, ac: &mut Autocorrect, field: &dyn crate::Field) {
        self.here = self.odd.get(field.app()).is_none_or(|n| *n < ODD);
        let Some(mode) = self.mode.filter(|_| self.here) else {
            return;
        };
        if self.ready_at.is_none_or(|t| t.elapsed() >= READY_EVERY) && field.replaceable() {
            self.ready_at = Some(Instant::now());
            self.failures = self.failures.min(TRIES);
            (p.ready)();
        }
        // finding the words takes longer the longer the text: not at every key
        if self.asked_at.elapsed() >= ASK_EVERY {
            self.asked_at = Instant::now();
            self.ask(p, ac, field, mode.words);
        }
    }

    /// While no key came. `quiet`: since when.
    fn tick(
        &mut self,
        p: &PassHost,
        ac: &mut Autocorrect,
        seen: u64,
        quiet: Duration,
        field: &dyn Fn() -> Option<crate::platform::PlatformField>,
        look: &dyn Fn(&mut Autocorrect, &crate::platform::PlatformField),
    ) {
        if let Ok(answer) = self.answers.1.try_recv() {
            let answered = answer.is_some();
            let n = ac.pass_answer(answer);
            log::debug!("autocorrect: the pass answered: {answered}, {n} changes");
            self.answered_at = Instant::now();
            self.rest = None;
            if answered {
                self.looked = None; // more may wait to be read
                self.failures = 0;
            } else {
                self.failed_at = Instant::now();
                self.failures += 1;
            }
        }
        let Some(mode) = self.mode else {
            ac.pass_drop();
            return;
        };
        if ac.pass_waiting() > 0 {
            if !self.here {
                // too many odd places in this app: its changes are not made any more
                ac.pass_drop();
                return;
            }
            if self.rest == Some(seen) {
                return;
            }
            if self.answered_at.elapsed().min(quiet) > GIVE_UP {
                // a list or a selection stays open: tried again in the next pause. The model
                // isn't asked once more, it would say the same.
                log::debug!("autocorrect: the pass rests: {:?}", self.why);
                self.rest = Some(seen);
            } else if quiet >= GAP && self.tried_at.elapsed() >= RETRY {
                self.tried_at = Instant::now();
                let Some(f) = field() else { return };
                if !ac.pass_here(&f) {
                    // another app is in front: nothing more until a key comes
                    ac.pass_drop();
                    self.looked = Some(seen);
                    return;
                }
                // asked again right before the swap: a dictation or meeting may have started
                // since the last look at the switch, and its paste must not meet a selection
                if (p.mode)().is_none() {
                    self.mode = None;
                    ac.pass_drop();
                    return;
                }
                let app = crate::Field::app(&f).to_string();
                let started = Instant::now();
                let done = ac.pass_apply(&f);
                self.swapped(&app, &done);
                if let Applied::Done {
                    stopped: Some(_), ..
                } = &done
                {
                    // what is left waits for the next key
                    self.looked = Some(seen);
                    self.rest = Some(seen);
                }
                self.why = None;
                match &done {
                    Applied::Nothing => {}
                    Applied::NotNow(why) => {
                        log::debug!("autocorrect: the pass waits: {why}");
                        self.why = Some(why);
                        look(ac, &f);
                    }
                    Applied::Done { .. } => (p.report)(&app, &done, started.elapsed()),
                }
            }
            return;
        }
        // the model was still loading: ask again in the same pause, a few times
        let again = (1..=TRIES).contains(&self.failures) && self.failed_at.elapsed() >= FAILED;
        if self.here
            && quiet >= mode.pause
            && (self.looked != Some(seen) || again)
            && !ac.pass_busy()
        {
            self.looked = Some(seen);
            if let Some(f) = field().filter(|f| ac.pass_here(f)) {
                look(ac, &f);
                self.ask(p, ac, &f, 1);
            }
            if again && !ac.pass_busy() {
                // nothing left to ask about (sent, or another field): no look without a key
                self.failures = 0;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_app_is_left_alone_only_after_several_odd_places_in_a_row() {
        let done = |n: usize, stopped| Applied::Done {
            fixes: vec![
                Outcome::Passed {
                    typed: "hasu".into(),
                    fix: "Haus".into(),
                };
                n
            ],
            stopped,
        };
        let odd = || done(0, Some("selected another place"));
        let mut l = PassLoop::new();
        // a click in that moment, then it works again
        for _ in 0..ODD {
            l.swapped("chat", &odd());
            assert!(l.here);
            l.swapped("chat", &done(1, None));
        }
        for _ in 0..ODD {
            assert!(l.here);
            l.swapped("chat", &odd());
        }
        assert!(!l.here);
        assert!(!l.odd.contains_key("mail"));
    }

    /// A field that shows a list, or a selection, for as long as it likes.
    struct Typed(std::cell::RefCell<String>, bool);
    impl crate::Field for Typed {
        fn app(&self) -> &str {
            "chat"
        }
        fn value(&self) -> Option<String> {
            Some(self.0.borrow().clone())
        }
        fn selection(&self) -> Option<(usize, usize)> {
            Some((crate::u16_len(&self.0.borrow()), 0))
        }
        fn replaceable(&self) -> bool {
            self.1
        }
        fn select(&self, _: usize, _: usize) -> bool {
            true
        }
        fn insert(&self, _: &str) -> bool {
            true
        }
    }

    #[test]
    fn changes_that_cannot_be_made_wait_without_another_question() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let typos = sokki_typos::Typos::load(
            &root.join("mobile/keyboard/src/main/assets/sokki"),
            &root.join("crates/sokki-typos/data"),
        );
        let mut ac = Autocorrect::new(typos.expect("the word lists"), None);
        let (f, mut keys) = (Typed(Default::default(), true), 0u64);
        for c in "ich glaube das wurde helfen sagt ".chars() {
            keys += 1;
            f.0.borrow_mut().push(c);
            ac.on_key(&f, &|| keys);
        }
        let ask = ac.pass_ask(1).expect("something to ask");
        let answer = Answer::Text(ask.text.replace("wurde", "würde"));
        assert_eq!(ac.pass_answer(Some(answer)), 1);
        let p = PassHost {
            mode: Box::new(|| None),
            ready: Box::new(|| {}),
            ask: std::sync::Arc::new(|_| None),
            report: Box::new(|_, _, _| {}),
        };
        let looks = std::cell::Cell::new(0);
        let field = || {
            looks.set(looks.get() + 1);
            None
        };
        let mut l = PassLoop::new();
        l.mode = Some(PassMode {
            pause: GAP,
            words: 1,
        });
        // ten seconds of one pause went by: no more looks, and the change still waits
        l.answered_at = Instant::now() - GIVE_UP - Duration::from_secs(1);
        l.tried_at = l.answered_at;
        let long = GIVE_UP + Duration::from_secs(1);
        l.tick(&p, &mut ac, keys, long, &field, &|_, _| {});
        l.tick(&p, &mut ac, keys, long, &field, &|_, _| {});
        assert_eq!((ac.pass_waiting(), looks.get()), (1, 0));
        assert_eq!(ac.pass_ask(1), None, "the model isn't asked again");
        // the next pause: tried again
        l.tick(&p, &mut ac, keys + 1, GAP, &field, &|_, _| {});
        assert_eq!((ac.pass_waiting(), looks.get()), (1, 1));
        // the app is left alone from now on: nothing waits there
        l.here = false;
        l.tried_at = l.answered_at;
        l.tick(&p, &mut ac, keys + 2, GAP, &field, &|_, _| {});
        assert_eq!((ac.pass_waiting(), looks.get()), (0, 1));
    }

    #[test]
    fn no_model_is_made_ready_for_a_field_that_cannot_be_changed() {
        let ready = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let n = ready.clone();
        let p = PassHost {
            mode: Box::new(|| None),
            ready: Box::new(move || {
                n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }),
            ask: std::sync::Arc::new(|_| None),
            report: Box::new(|_, _, _| {}),
        };
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let typos = sokki_typos::Typos::load(
            &root.join("mobile/keyboard/src/main/assets/sokki"),
            &root.join("crates/sokki-typos/data"),
        );
        let mut ac = Autocorrect::new(typos.expect("the word lists"), None);
        let mut l = PassLoop::new();
        l.mode = Some(PassMode {
            pause: GAP,
            words: 1,
        });
        // and at once for the next one that can
        for (can, times) in [(false, 0), (true, 1)] {
            l.typed(&p, &mut ac, &Typed(Default::default(), can));
            assert_eq!(ready.load(std::sync::atomic::Ordering::SeqCst), times);
        }
    }
}
