//! The language model's pass over typed text, with a stand-in for the model. Made-up sentences only.
use std::cell::{Cell, RefCell};
use std::path::Path;

use sokki_autocorrect::pass::{claude_prompt, local_turns, Answer, Applied, MAX_WORDS};
use sokki_autocorrect::{u16_len, Autocorrect, Field, Held, Outcome};

struct Fake {
    text: RefCell<String>,
    sel: Cell<(usize, usize)>,
    keys: Cell<u64>,
    /// what the app counts more than Accessibility says before a place
    off: usize,
    /// ⌘ is down
    command: Cell<bool>,
    /// a shortcut ended the hold
    let_go: Cell<bool>,
    /// the cursor stands at the start of the next line, which has the same place
    below: Cell<bool>,
    /// Accessibility gives a selection's no-break spaces as plain ones
    plain_spaces: bool,
}

impl Fake {
    fn new() -> Fake {
        Fake {
            text: RefCell::new(String::new()),
            sel: Cell::new((0, 0)),
            keys: Cell::new(0),
            off: 0,
            command: Cell::new(false),
            let_go: Cell::new(false),
            below: Cell::new(false),
            plain_spaces: false,
        }
    }
    fn put(&self, s: &str) {
        let (at, len) = self.sel.get();
        let at = at + usize::from(self.below.take());
        let mut t: Vec<u16> = self.text.borrow().encode_utf16().collect();
        t.splice(at..at + len, s.encode_utf16());
        *self.text.borrow_mut() = String::from_utf16(&t).unwrap();
        self.sel.set((at + u16_len(s), 0));
    }
    fn is(&self, s: &str) {
        assert_eq!(self.text.borrow().as_str(), s);
        assert_eq!(self.sel.get(), (u16_len(s), 0), "the cursor is at the end");
    }
}

impl Field for Fake {
    fn app(&self) -> &str {
        "com.example.chat"
    }
    fn value(&self) -> Option<String> {
        Some(self.text.borrow().clone())
    }
    fn selection(&self) -> Option<(usize, usize)> {
        Some(self.sel.get())
    }
    fn replaceable(&self) -> bool {
        true
    }
    fn select(&self, start: usize, len: usize) -> bool {
        self.sel.set((start, len));
        // as Chrome does it: before a line break the cursor goes into the next line
        let next = self.text.borrow().encode_utf16().nth(start);
        self.below.set(len == 0 && next == Some(0x0a));
        true
    }
    fn selected_text(&self) -> Option<String> {
        let (at, len) = self.sel.get();
        let t: Vec<u16> = self.text.borrow().encode_utf16().collect();
        let at = at + self.off;
        let s = String::from_utf16_lossy(&t[at..(at + len).min(t.len())]);
        Some(if self.plain_spaces {
            s.replace('\u{a0}', " ")
        } else {
            s
        })
    }
    fn insert(&self, text: &str) -> bool {
        self.put(text);
        true
    }
    fn step_right(&self, n: usize) -> bool {
        if n > 0 {
            let (at, len) = self.sel.get();
            self.sel.set((at + len + n, 0));
            self.below.set(false);
        }
        true
    }
    fn hold_keys(&self) -> Option<Held> {
        Some(Held {
            keys: self.keys.get(),
            since_last_key_ms: 500,
        })
    }
    fn holding(&self) -> bool {
        !self.let_go.get()
    }
    fn shortcut_down(&self) -> bool {
        self.command.get()
    }
}

fn ac() -> Autocorrect {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let typos = sokki_typos::Typos::load(
        &root.join("mobile/keyboard/src/main/assets/sokki"),
        &root.join("crates/sokki-typos/data"),
    )
    .unwrap();
    Autocorrect::new(typos, None)
}

fn type_in(ac: &mut Autocorrect, f: &Fake, s: &str) {
    for c in s.chars() {
        f.keys.set(f.keys.get() + 1);
        if c == '\u{8}' {
            let (at, _) = f.sel.get();
            f.sel.set((at - 1, 1));
            f.put("");
        } else {
            f.put(&c.to_string());
        }
        ac.on_key(f, &|| f.keys.get());
    }
}

/// Asks, answers with `fix` of the text, applies.
fn pass(ac: &mut Autocorrect, f: &Fake, fix: impl Fn(&str) -> String) -> Applied {
    let Some(ask) = ac.pass_ask(1) else {
        return Applied::Nothing;
    };
    ac.pass_answer(Some(Answer::Text(fix(&ask.text))));
    ac.pass_apply(f)
}

fn passed(typed: &str, fix: &str) -> Applied {
    Applied::Done {
        fixes: vec![Outcome::Passed {
            typed: typed.into(),
            fix: fix.into(),
        }],
        stopped: None,
    }
}

#[test]
fn puts_a_real_word_right_further_back_and_the_cursor_stays() {
    let (mut ac, f) = (ac(), Fake::new());
    type_in(&mut ac, &f, "ich glaube das wurde helfen, sag bescheid");
    assert_eq!(
        pass(&mut ac, &f, |t| t.replace("wurde", "würde")),
        passed("wurde", "würde")
    );
    f.is("ich glaube das würde helfen, sag bescheid");
    // read once: nothing new to ask about, until there is
    assert_eq!(ac.pass_ask(1), None);
    type_in(&mut ac, &f, " dann ");
    assert!(ac.pass_ask(3).is_none());
    assert!(ac.pass_ask(2).is_some());
}

#[test]
fn with_a_line_below_the_cursor_stays_in_its_line() {
    let (mut ac, f) = (ac(), Fake::new());
    f.put("\nzweite Zeile");
    f.sel.set((0, 0));
    type_in(&mut ac, &f, "ich glaube das wurde helfen ");
    let r = pass(&mut ac, &f, |t| t.replace("wurde", "würde"));
    assert_eq!(r, passed("wurde", "würde"));
    type_in(&mut ac, &f, "und mehr");
    assert_eq!(
        f.text.borrow().as_str(),
        "ich glaube das würde helfen und mehr\nzweite Zeile"
    );
    // Enter into an empty line there: Chrome shows neither a new text nor another place
    type_in(&mut ac, &f, " und das wurde gehen ");
    f.keys.set(f.keys.get() + 1);
    ac.on_key(&f, &|| f.keys.get());
    let r = pass(&mut ac, &f, |t| t.replace("wurde", "würde"));
    assert_eq!(r, Applied::NotNow("at a line's edge"));
}

#[test]
fn no_word_is_selected_while_a_shortcut_comes() {
    let (mut ac, f) = (ac(), Fake::new());
    type_in(&mut ac, &f, "ich glaube das wurde helfen ");
    f.command.set(true);
    let r = pass(&mut ac, &f, |t| t.replace("wurde", "würde"));
    assert_eq!(r, Applied::NotNow("a shortcut comes"));
    f.is("ich glaube das wurde helfen ");
    // the change waits until ⌘ is up
    f.command.set(false);
    assert_eq!(ac.pass_apply(&f), passed("wurde", "würde"));
    f.is("ich glaube das würde helfen ");
}

#[test]
fn a_word_is_not_typed_over_once_the_keys_are_let_go() {
    let (mut ac, f) = (ac(), Fake::new());
    type_in(&mut ac, &f, "ich glaube das wurde helfen ");
    f.let_go.set(true);
    let r = pass(&mut ac, &f, |t| t.replace("wurde", "würde"));
    assert_eq!(
        r,
        Applied::Done {
            fixes: vec![],
            stopped: Some("a shortcut came")
        }
    );
    f.is("ich glaube das wurde helfen ");
}

#[test]
fn a_no_break_space_shown_as_a_plain_one_is_the_same_place() {
    let (mut ac, mut f) = (ac(), Fake::new());
    f.plain_spaces = true;
    type_in(&mut ac, &f, "wir machen das zu\u{a0}sammen und dann ");
    let r = pass(&mut ac, &f, |t| {
        t.replace("zu\u{a0}sammen", "zusammen")
            .replace("zu sammen", "zusammen")
    });
    assert!(
        matches!(&r, Applied::Done { fixes, stopped: None } if fixes.len() == 1),
        "{r:?}"
    );
    f.is("wir machen das zusammen und dann ");
}

#[test]
fn the_word_being_typed_is_not_shown_to_the_model_and_not_touched() {
    let (mut ac, f) = (ac(), Fake::new());
    type_in(&mut ac, &f, "wir sehen uns am Donnersta");
    let ask = ac.pass_ask(1).unwrap();
    assert_eq!(ask.text, "wir sehen uns am");
}

#[test]
fn pasted_words_stay_as_they_are() {
    let (mut ac, f) = (ac(), Fake::new());
    type_in(&mut ac, &f, "er schreibt mir ");
    f.put("das wurde helfen ");
    type_in(&mut ac, &f, "und das wurde gehen ");
    let r = pass(&mut ac, &f, |t| t.replace("wurde", "würde"));
    assert_eq!(r, passed("wurde", "würde"));
    f.is("er schreibt mir das wurde helfen und das würde gehen ");
}

#[test]
fn a_word_put_back_by_hand_is_not_changed_that_way_again() {
    let (mut ac, f) = (ac(), Fake::new());
    let fix = |t: &str| t.replace("wurde", "würde");
    type_in(&mut ac, &f, "sag das wurde ");
    pass(&mut ac, &f, fix);
    f.is("sag das würde ");
    type_in(&mut ac, &f, "\u{8}\u{8}\u{8}\u{8}\u{8}\u{8}wurde ");
    assert_eq!(
        ac.pass_notes(),
        vec![Outcome::Refused {
            typed: "wurde".into(),
            fix: "würde".into()
        }]
    );
    type_in(&mut ac, &f, "gemacht ");
    pass(&mut ac, &f, fix);
    f.is("sag das wurde gemacht ");
}

#[test]
fn addresses_commands_and_open_lists_are_left_alone() {
    let (mut ac, f) = (ac(), Fake::new());
    type_in(
        &mut ac,
        &f,
        "schau auf seite.de und /seite und a_seite und --seite an ",
    );
    pass(&mut ac, &f, |t| t.replace("seite", "Seite"));
    f.is("schau auf seite.de und /seite und a_seite und --seite an ");
    let f = Fake::new();
    ac.reset();
    type_in(&mut ac, &f, "das wurde gehen sagt @ro");
    let r = pass(&mut ac, &f, |t| t.replace("wurde", "würde"));
    assert_eq!(r, Applied::NotNow("a list may be open"));
    type_in(&mut ac, &f, "bin ");
    assert_eq!(ac.pass_apply(&f), passed("wurde", "würde"));
    f.is("das würde gehen sagt @robin ");
}

#[test]
fn a_rewrite_changes_nothing_but_near_words() {
    let (mut ac, f) = (ac(), Fake::new());
    type_in(&mut ac, &f, "kannst du mir das mal eben schicken bitte ");
    pass(&mut ac, &f, |_| {
        "Könnten Sie mir das bitte zusenden? Gern!".into()
    });
    f.is("kannst du mir das mal eben schicken bitte ");
}

#[test]
fn a_field_that_counts_places_another_way_is_not_typed_into() {
    let (mut ac, mut f) = (ac(), Fake::new());
    type_in(&mut ac, &f, "ich glaube das wurde helfen ");
    f.off = 1;
    let r = pass(&mut ac, &f, |t| t.replace("wurde", "würde"));
    assert_eq!(
        r,
        Applied::Done {
            fixes: vec![],
            stopped: Some("selected another place")
        }
    );
    f.is("ich glaube das wurde helfen ");
}

#[test]
fn a_sent_message_drops_the_answer_that_comes_too_late() {
    let (mut ac, f) = (ac(), Fake::new());
    type_in(&mut ac, &f, "ich glaube das wurde helfen ");
    let ask = ac.pass_ask(1).unwrap();
    f.sel.set((0, u16_len(&f.text.borrow())));
    f.put("");
    type_in(&mut ac, &f, "ok das wurde ");
    ac.pass_answer(Some(Answer::Text(ask.text.replace("wurde", "würde"))));
    assert_eq!(ac.pass_apply(&f), Applied::Nothing);
    f.is("ok das wurde ");
}

#[test]
fn undoing_a_fix_with_backspace_still_works_after_a_pass() {
    let (mut ac, f) = (ac(), Fake::new());
    type_in(&mut ac, &f, "ich glaube das wurde nihct ");
    f.is("ich glaube das wurde nicht ");
    pass(&mut ac, &f, |t| t.replace("wurde", "würde"));
    type_in(&mut ac, &f, "\u{8}");
    f.is("ich glaube das würde nihct");
}

#[test]
fn claudes_list_goes_in_word_by_word() {
    let (mut ac, f) = (ac(), Fake::new());
    type_in(&mut ac, &f, "das wurde und wurde danach auch gehen da ");
    ac.pass_ask(1).unwrap();
    let list = "wurde => würde\nwurde => würde\nfehlt => Fehlt\nda => OK";
    assert_eq!(ac.pass_answer(Some(Answer::Fixes(list.into()))), 2);
    ac.pass_apply(&f);
    f.is("das würde und würde danach auch gehen da ");
    ac.reset();
    assert_eq!(ac.pass_answer(Some(Answer::Fixes("OK".into()))), 0);
}

#[test]
fn a_long_paragraph_goes_in_parts() {
    let (mut ac, f) = (ac(), Fake::new());
    type_in(&mut ac, &f, &"das ist alles gut so. ".repeat(40));
    let mut asks = 0;
    while let Some(ask) = ac.pass_ask(1) {
        assert!(ask.text.split(' ').count() <= MAX_WORDS);
        assert!(ask.text.starts_with("das ist"));
        ac.pass_answer(Some(Answer::Text(ask.text)));
        asks += 1;
    }
    assert!((4..=6).contains(&asks), "{asks}");
}

/// The privacy page says at most 60 words at a time: whatever stands between two spaces counts.
#[test]
fn numbers_and_addresses_count_towards_the_sixty_words() {
    let (mut ac, f) = (ac(), Fake::new());
    let line = "wir treffen uns um 10:30 in Raum 4711 mit 12 Leuten ";
    type_in(&mut ac, &f, &line.repeat(12));
    let mut read = 0;
    while let Some(ask) = ac.pass_ask(1) {
        assert!(ask.text.split_whitespace().count() <= MAX_WORDS);
        ac.pass_answer(Some(Answer::Text(ask.text)));
        read += 1;
    }
    assert!(read > 1);
}

#[test]
fn the_prompts_have_their_examples_and_words() {
    let (system, shots) = local_turns();
    assert!(system.contains("Tippfehler"));
    assert!(shots.len() >= 10 && shots.len() % 2 == 0);
    let p = claude_prompt(&["Nordlicht".into(), "Tapey".into()]);
    assert!(p.contains("Nordlicht, Tapey") && !p.contains("{words}"));
}

/// The real-app test of 31 Dec 2026: two typed words in the last line kept the pass from every
/// paragraph above them.
#[test]
fn a_short_last_line_does_not_keep_the_paragraphs_above_from_being_read() {
    let mut ac = ac();
    let f = Fake::new();
    type_in(&mut ac, &f, "ich glaube das wir morgen kommen\n\nBis dann ");
    let ask = ac.pass_ask(1).map(|a| a.text);
    assert_eq!(ask.as_deref(), Some("ich glaube das wir morgen kommen"));
}

/// Second review, 31 Dec 2026: while the model still loaded, the first words were never read.
#[test]
fn words_no_model_answered_for_are_asked_about_again() {
    let mut ac = ac();
    let f = Fake::new();
    type_in(&mut ac, &f, "ich glaube das wir morgen kommen ");
    let first = ac.pass_ask(1).map(|a| a.text);
    assert!(first.is_some());
    assert_eq!(ac.pass_answer(None), 0);
    assert_eq!(ac.pass_ask(1).map(|a| a.text), first);
    // answered: read, not asked about again
    ac.pass_answer(Some(Answer::Fixes("OK".into())));
    assert_eq!(ac.pass_ask(1), None);
}

#[test]
fn claude_can_neither_swap_in_another_word_nor_change_the_users_own() {
    let mut ac = ac();
    ac.set_user_words(&["Sokki".to_string()]);
    let f = Fake::new();
    type_in(
        &mut ac,
        &f,
        "der Termin mit Sokki war gestern fiel zu lang ",
    );
    assert!(ac.pass_ask(1).is_some());
    let list = "Termin => Treffen\nSokki => Socke\nfiel => viel";
    assert_eq!(ac.pass_answer(Some(Answer::Fixes(list.into()))), 1);
    assert_eq!(ac.pass_apply(&f), passed("fiel", "viel"));
    f.is("der Termin mit Sokki war gestern viel zu lang ");
}

/// Slack and Gmail keep no-break spaces between words.
#[test]
fn two_words_with_a_no_break_space_between_them_are_joined() {
    let mut ac = ac();
    let f = Fake::new();
    type_in(&mut ac, &f, "wir gehen morgen zu\u{a0}sammen dahin ");
    assert!(ac.pass_ask(1).is_some());
    let answer = "wir gehen morgen zusammen dahin";
    assert_eq!(ac.pass_answer(Some(Answer::Text(answer.into()))), 1);
    ac.pass_apply(&f);
    f.is("wir gehen morgen zusammen dahin ");
}

/// The arrow keys move the cursor as a late text would; what is typed after them is typed.
#[test]
fn a_word_typed_after_the_arrow_keys_counts_as_typed() {
    let mut ac = ac();
    let f = Fake::new();
    f.put("ab Der Rest steht schon da");
    f.sel.set((0, 0));
    f.keys.set(1);
    ac.on_key(&f, &|| f.keys.get());
    // three times the Right arrow
    f.sel.set((3, 0));
    f.keys.set(4);
    let looks = (0..10).take_while(|_| {
        ac.on_key(&f, &|| f.keys.get());
        ac.stale()
    });
    assert!(looks.count() <= 4, "still waiting for text");
    type_in(&mut ac, &f, "ich glaube das wir ");
    let ask = ac.pass_ask(1).map(|a| a.text).unwrap_or_default();
    assert!(ask.starts_with("ab ich glaube das wir"), "{ask}");
}

#[test]
fn words_in_a_field_that_cannot_be_changed_are_not_asked_about_again() {
    let (mut ac, f) = (ac(), Fake::new());
    type_in(&mut ac, &f, "wir sehen uns morgen dort ");
    assert!(ac.pass_ask(1).is_some());
    ac.pass_skip();
    assert!(!ac.pass_busy());
    assert_eq!(ac.pass_waiting(), 0);
    assert!(ac.pass_ask(1).is_none());
}

#[test]
fn a_moment_in_another_window_loses_neither_the_typed_words_nor_a_waiting_change() {
    let (mut ac, f) = (ac(), Fake::new());
    type_in(&mut ac, &f, "wir haben den fiel besseren Plan ");
    let ask = ac.pass_ask(1).expect("nothing asked");
    ac.pass_answer(Some(Answer::Text(ask.text.replace("fiel", "viel"))));
    assert_eq!(ac.pass_waiting(), 1);
    // the focus moves before the change is made
    ac.reset();
    assert_eq!(ac.pass_waiting(), 0);
    // back by mouse: the first look is after the next letter
    type_in(&mut ac, &f, "und ");
    let done = pass(&mut ac, &f, |t| t.replace("fiel", "viel"));
    assert_eq!(done, passed("fiel", "viel"));
    f.is("wir haben den viel besseren Plan und ");
}

#[test]
fn another_text_in_the_same_app_was_not_typed() {
    let (mut ac, f) = (ac(), Fake::new());
    type_in(&mut ac, &f, "wir haben den fiel besseren Plan ");
    ac.reset();
    let all = f.value().map_or(0, |v| v.encode_utf16().count());
    f.sel.set((0, all));
    f.put("ein anderer Text mit fiel mehr Worten darin ");
    type_in(&mut ac, &f, "und ");
    if let Some(ask) = ac.pass_ask(1) {
        ac.pass_answer(Some(Answer::Text(ask.text.replace("fiel", "viel"))));
        ac.pass_apply(&f);
    }
    f.is("ein anderer Text mit fiel mehr Worten darin und ");
}

#[test]
fn the_same_slip_in_the_next_message_is_no_word_put_back() {
    let (mut ac, f) = (ac(), Fake::new());
    for _ in 0..2 {
        type_in(&mut ac, &f, "wir haben den fiel besseren Plan ");
        let done = pass(&mut ac, &f, |t| t.replace("fiel", "viel"));
        assert_eq!(done, passed("fiel", "viel"));
        // sent: the field is empty
        let all = f.value().map_or(0, |v| u16_len(&v));
        f.sel.set((0, all));
        f.put("");
        f.keys.set(f.keys.get() + 1);
        ac.on_key(&f, &|| f.keys.get());
        assert!(ac.pass_notes().is_empty());
    }
}

#[test]
fn another_field_of_the_same_app_that_begins_alike_was_not_typed() {
    let (mut ac, f) = (ac(), Fake::new());
    type_in(&mut ac, &f, "wir haben den fiel besseren Plan ");
    // no reset: the focus went straight from one field to the other
    let all = f.value().map_or(0, |v| u16_len(&v));
    f.sel.set((0, all));
    f.put("wir haben den fiel zu lange nicht mehr gesehenen alten Text hier eingesetzt ");
    f.keys.set(f.keys.get() + 1);
    ac.on_key(&f, &|| f.keys.get());
    assert!(ac.pass_ask(1).is_none());
}

#[test]
fn a_word_typed_again_in_the_middle_of_the_text_counts_as_put_back() {
    let (mut ac, f) = (ac(), Fake::new());
    type_in(&mut ac, &f, "wir haben den fiel besseren Plan ");
    let done = pass(&mut ac, &f, |t| t.replace("fiel", "viel"));
    assert_eq!(done, passed("fiel", "viel"));
    // double click on the word, then typed over letter by letter
    f.sel.set((14, 4));
    type_in(&mut ac, &f, "fiel");
    assert_eq!(ac.pass_notes().len(), 1);
}

#[test]
fn only_capitals_at_the_front_are_a_shift_held_too_long() {
    for (typed, fix, taken) in [
        ("UNterlagen", "Unterlagen", true),
        ("LaTeX", "Latex", false),
        ("Ich", "ich", false),
    ] {
        let (mut ac, f) = (ac(), Fake::new());
        type_in(&mut ac, &f, &format!("wir haben {typed} hier gesehen "));
        let before = f.value().unwrap_or_default();
        pass(&mut ac, &f, |t| t.replace(typed, fix));
        let after = if taken {
            before.replace(typed, fix)
        } else {
            before
        };
        assert_eq!(f.value(), Some(after), "{typed}");
    }
}

#[test]
fn a_sentence_pasted_over_another_leaves_the_rest_typed() {
    let (mut ac, f) = (ac(), Fake::new());
    type_in(
        &mut ac,
        &f,
        "wir haben den fiel besseren Plan heute lange besprochen. ",
    );
    type_in(&mut ac, &f, "Danach sind alle nach Hause. ");
    f.sel.set((57, 28));
    f.keys.set(f.keys.get() + 1);
    f.put("Eingesetzt aus einem anderen Text.");
    ac.on_key(&f, &|| f.keys.get());
    let end = f.value().map_or(0, |v| u16_len(&v));
    f.sel.set((end, 0));
    type_in(&mut ac, &f, "ja ");
    let done = pass(&mut ac, &f, |t| t.replace("fiel", "viel"));
    assert_eq!(done, passed("fiel", "viel"));
}

#[test]
fn words_the_user_types_often_are_left_alone() {
    let (mut ac, f) = (ac(), Fake::new());
    assert_eq!(ac.set_own_words(&["zorbix".into()]), 1);
    let typed = "wir haben das zorbix genannt und Zorbix bleibt ";
    type_in(&mut ac, &f, typed);
    let r = pass(&mut ac, &f, |t| {
        t.replace("zorbix", "Zorbix")
            .replace("Zorbix b", "Zorbixe b")
    });
    assert_eq!(r, Applied::Nothing);
    type_in(&mut ac, &f, "und das zorbix auch ");
    ac.pass_ask(1).unwrap();
    assert_eq!(
        ac.pass_answer(Some(Answer::Fixes("zorbix => zorbit".into()))),
        0
    );
    f.is(&format!("{typed}und das zorbix auch "));
    // its spelling in the Wörterbuch still counts
    ac.set_user_words(&["ZorBix".into()]);
    type_in(&mut ac, &f, "wie ein zorbix eben ");
    ac.pass_ask(1).unwrap();
    assert_eq!(
        ac.pass_answer(Some(Answer::Fixes("ein zorbix => ein ZorBix".into()))),
        1
    );
    // nor does another word beside it let it go
    type_in(&mut ac, &f, "und dein zorbix da ");
    ac.pass_apply(&f);
    ac.pass_ask(1).unwrap();
    let fix = Answer::Fixes("dein zorbix => dein zorbit".into());
    assert_eq!(ac.pass_answer(Some(fix)), 0);
}

#[test]
fn after_a_swap_that_stopped_the_rest_waits_without_another_question() {
    let (mut ac, f) = (ac(), Fake::new());
    type_in(
        &mut ac,
        &f,
        "ich glaube das wurde helfen und das wurde gehen ",
    );
    f.let_go.set(true);
    let r = pass(&mut ac, &f, |t| t.replace("wurde", "würde"));
    assert!(
        matches!(
            r,
            Applied::Done {
                stopped: Some("a shortcut came"),
                ..
            }
        ),
        "{r:?}"
    );
    assert_eq!(ac.pass_waiting(), 1);
    assert_eq!(ac.pass_ask(1), None, "the model isn't asked again");
    f.let_go.set(false);
    assert_eq!(ac.pass_apply(&f), passed("wurde", "würde"));
}

#[test]
fn a_hyphen_the_model_writes_stays_a_hyphen() {
    let (mut ac, f) = (ac(), Fake::new());
    type_in(&mut ac, &f, "ich schreibe dir eine Emial dazu heute ");
    pass(&mut ac, &f, |t| t.replace("Emial", "E-Mail"));
    f.is("ich schreibe dir eine E-Mail dazu heute ");
    // another mark between the two is no slip put right
    type_in(&mut ac, &f, "und dann kommtnoch mehr ");
    pass(&mut ac, &f, |t| t.replace("kommtnoch", "kommt, noch"));
    f.is("ich schreibe dir eine E-Mail dazu heute und dann kommtnoch mehr ");
}

#[test]
fn a_fix_for_one_of_several_same_words_is_left_out() {
    let (mut ac, f) = (ac(), Fake::new());
    let typed = "ich sehe das Auto und denke das es passt ";
    type_in(&mut ac, &f, typed);
    ac.pass_ask(1).unwrap();
    // which of the two? the first one is right
    let n = ac.pass_answer(Some(Answer::Fixes("das => dass".into())));
    assert_eq!(n, 0);
    type_in(&mut ac, &f, "heute noch ");
    ac.pass_ask(1).unwrap();
    // a line that says "fine" names no slip
    let fine = "das => OK\ndas => das\ndas => dass";
    assert_eq!(ac.pass_answer(Some(Answer::Fixes(fine.into()))), 0);
    type_in(&mut ac, &f, "das wurde gehen und das wurde helfen ");
    ac.pass_ask(1).unwrap();
    // both are named, or the words beside it say which
    let fixes = "denke das => denke dass\nwurde => würde\nwurde => würde";
    assert_eq!(ac.pass_answer(Some(Answer::Fixes(fixes.into()))), 3);
}

#[test]
fn a_woerterbuch_word_with_sz_keeps_its_spelling() {
    let (mut ac, f) = (ac(), Fake::new());
    ac.set_user_words(&["Zorbßix".into()]);
    assert_eq!(ac.set_own_words(&["zorbssix".into()]), 1);
    type_in(&mut ac, &f, "wir fragen zorbssix dazu ");
    ac.pass_ask(1).unwrap();
    let fix = Answer::Fixes("zorbssix => Zorbßix".into());
    assert_eq!(ac.pass_answer(Some(fix)), 1);
}

#[test]
fn backspace_after_the_pass_changed_the_fixed_word_itself_only_deletes() {
    let (mut ac, f) = (ac(), Fake::new());
    type_in(&mut ac, &f, "ich glaube nihct ");
    f.is("ich glaube nicht ");
    pass(&mut ac, &f, |t| t.replace("nicht", "nichts"));
    f.is("ich glaube nichts ");
    type_in(&mut ac, &f, "\u{8}");
    f.is("ich glaube nichts");
}

#[test]
fn what_autocorrect_writes_another_way_is_not_written_back() {
    let (mut ac, f) = (ac(), Fake::new());
    // British spelling, or a typo fix the user made
    ac.set_abbreviations(&[("color".into(), "colour".into())]);
    type_in(&mut ac, &f, "we want this color here ");
    f.is("we want this colour here ");
    let r = pass(&mut ac, &f, |t| t.replace("colour", "color"));
    assert_eq!(r, Applied::Nothing);
    f.is("we want this colour here ");
}

/// A swap that changes a long word from its first letter to its last leaves the same text.
#[test]
fn a_long_word_swapped_in_a_short_text_leaves_the_rest_typed() {
    let (mut ac, f) = (ac(), Fake::new());
    type_in(&mut ac, &f, "wir Zusammenarbeiten und das wurde ");
    let done = pass(&mut ac, &f, |t| {
        t.replace("Zusammenarbeiten", "zusammenarbeitet")
            .replace("wurde", "würde")
    });
    assert!(matches!(done, Applied::Done { fixes, .. } if fixes.len() == 2));
    f.is("wir zusammenarbeitet und das würde ");
    // the other word, put back, is still known as one the pass changed
    type_in(&mut ac, &f, "\u{8}\u{8}\u{8}\u{8}\u{8}\u{8}wurde ");
    assert_eq!(
        ac.pass_notes(),
        vec![Outcome::Refused {
            typed: "wurde".into(),
            fix: "würde".into()
        }]
    );
}
