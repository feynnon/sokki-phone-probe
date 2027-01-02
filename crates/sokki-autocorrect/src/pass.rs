//! A language model as a second pass behind autocorrect (Robin, 31 Dec 2026: "lass es uns mal so
//! einbauen"). Autocorrect fixes a word at its space; this reads the paragraph in a short pause and
//! puts right what autocorrect can't see: a real word that isn't the one meant, nouns in lower
//! case, slips in long words. Measured in `docs/research/llm-live-pass-2026-12.md`.
//!
//! 1. **What it may touch.** Only words typed key by key and finished ([`crate::track`]): no
//!    paste, no dictation, not the word the cursor stands at.
//! 2. **Ask.** [`Autocorrect::pass_ask`] gives the paragraph (at most [`MAX_WORDS`] words of it)
//!    once it has words no pass has read. The host asks its model; typing goes on meanwhile.
//! 3. **Answer.** The model on this Mac writes the paragraph again, Claude lists its fixes
//!    ([`Answer`]). Either way only small word changes are taken over, never a rewrite.
//! 4. **Swap.** [`Autocorrect::pass_apply`]: with the user's keys held, each word is selected,
//!    checked to be the one meant, typed over, and the cursor goes back.
//! 5. **Undo.** A word the user puts back (⌘Z, or typed again) is not changed that way again.
//!
//! SPDX-License-Identifier: GPL-3.0-only

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::track::{self, Track};
use crate::KEY_SHOWS_MS;
use crate::{at_line_break, same_text, text, Autocorrect, Field, Outcome};

/// The instructions for the model on this Mac, with examples as earlier turns ([`local_turns`]).
/// Also used by the measurement (`scripts/typing-truth/llm_pass.py`).
pub const LOCAL_PROMPT: &str = include_str!("pass_local_prompt.md");
/// The instructions for Claude; `{words}` becomes the Wörterbuch ([`claude_prompt`]).
pub const CLAUDE_PROMPT: &str = include_str!("pass_claude_prompt.md");

/// [`LOCAL_PROMPT`] as chat turns: the instructions, then "typed" and "meant" by turns.
pub fn local_turns() -> (&'static str, Vec<&'static str>) {
    let (system, shots) = LOCAL_PROMPT
        .split_once("\n===\n")
        .unwrap_or((LOCAL_PROMPT, ""));
    let shots = shots.split("\n---\n").map(|s| s.trim_matches('\n'));
    (system, shots.filter(|s| !s.is_empty()).collect())
}

/// The instructions for Claude, with the Wörterbuch's words.
pub fn claude_prompt(words: &[String]) -> String {
    CLAUDE_PROMPT.replace("{words}", &words.join(", "))
}

/// At most this many words go to the model at once: it writes them all again (0.5 s for 25 words
/// on an M1 Pro, 1 s for 50).
pub const MAX_WORDS: usize = 60;
/// The changes the user put back that are remembered until Sokki ends.
const MAX_REFUSED: usize = 500;
/// Words of a long paragraph before the first new one that go along, for the sense.
const BEFORE: usize = 15;
/// Fewer words than this say too little.
const MIN_WORDS: usize = 3;
/// No swap of a hold begins later than this; the rest wait for the next look. A swap takes 25 ms,
/// a slow app needs the time that is left: at 300 ms the hook lets go of the keys by itself.
const HOLD_BUDGET: Duration = Duration::from_millis(100);
/// The last swap of a hold gives up here, before the hook lets go: a key that came then would
/// replace the word still selected.
const HOLD_END: Duration = Duration::from_millis(220);
/// An app shows a typed fix within this; with less time left the word isn't typed over.
const FIX_SHOWS_MS: u64 = 60;
/// The cursor's way back, before the held keys follow.
const CURSOR_BACK_MS: u64 = 40;

/// What to ask the model.
#[derive(Debug, Clone, PartialEq)]
pub struct Ask {
    pub text: String,
    rev: usize,
    /// where `text` starts in the field
    at: usize,
}

/// What the model said.
#[derive(Debug, Clone, PartialEq)]
pub enum Answer {
    /// The text again, with its slips put right.
    Text(String),
    /// One fix a line, "wrong => right"; "OK" for none.
    Fixes(String),
}

/// One change: `old`, at `start` (UTF-16) of the text asked about, becomes `new`.
#[derive(Debug, Clone, PartialEq)]
pub struct Edit {
    pub start: usize,
    pub old: String,
    pub new: String,
}

/// What [`Autocorrect::pass_apply`] did.
#[derive(Debug, Clone, PartialEq)]
pub enum Applied {
    /// nothing waits
    Nothing,
    /// not now (a selection, an open @mention, the field behind the keys); try again
    NotNow(&'static str),
    /// [`Outcome::Passed`] for each word changed; `stopped`: what kept Sokki from the rest,
    /// which are dropped
    Done {
        fixes: Vec<Outcome>,
        stopped: Option<&'static str>,
    },
}

#[derive(Debug, Clone)]
struct Waiting {
    rev: usize,
    edit: Edit,
}

/// A change made, to notice when the user takes it back.
#[derive(Debug, Clone)]
struct Placed {
    rev: usize,
    start: usize,
    /// the user is changing it: only its start is followed
    open: bool,
    old: String,
    new: String,
}

/// The pass's state, next to autocorrect's own.
#[derive(Default)]
pub(crate) struct Pass {
    pub track: Track,
    /// the app whose field the track follows
    app: String,
    asked: Option<Ask>,
    waiting: Vec<Waiting>,
    placed: Vec<Placed>,
    /// changes the user took back
    refused: Vec<(String, String)>,
    notes: Vec<Outcome>,
    /// the Wörterbuch's one-word entries, by their lower-case form
    pub own: HashMap<String, String>,
}

#[derive(Debug, Clone, PartialEq)]
struct Word {
    start: usize,
    end: usize,
    text: String,
}

/// The words of a text (letters, with an apostrophe inside), at their UTF-16 places.
fn words(s: &str) -> Vec<Word> {
    let mut out: Vec<Word> = Vec::new();
    let c: Vec<char> = s.chars().collect();
    let (mut i, mut at) = (0, 0);
    while i < c.len() {
        if !c[i].is_alphabetic() {
            at += c[i].len_utf16();
            i += 1;
            continue;
        }
        let (start, from) = (at, i);
        while i < c.len()
            && (c[i].is_alphabetic()
                || (matches!(c[i], '\'' | '’') && c.get(i + 1).is_some_and(|n| n.is_alphabetic())))
        {
            at += c[i].len_utf16();
            i += 1;
        }
        out.push(Word {
            start,
            end: at,
            text: c[from..i].iter().collect(),
        });
    }
    out
}

fn space(u: &u16) -> bool {
    char::from_u32(*u as u32).is_some_and(char::is_whitespace)
}

fn letter(u: &u16) -> bool {
    char::from_u32(*u as u32).is_some_and(char::is_alphanumeric)
}

/// What stands between two spaces from `from` to `to`, numbers and addresses too.
fn between_spaces(t: &[u16], from: usize, to: usize) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut at = from;
    for part in t[from..to].split(space) {
        if !part.is_empty() {
            out.push((at, at + part.len()));
        }
        at += part.len() + 1;
    }
    out
}

fn slice(t: &[u16], from: usize, to: usize) -> String {
    String::from_utf16_lossy(t.get(from..to).unwrap_or(&[]))
}

fn unit(t: &[u16], i: usize) -> Option<char> {
    t.get(i).and_then(|&u| char::from_u32(u as u32))
}

/// Part of an address, a path, a tag, a number or a command: no word to put right.
fn in_code(t: &[u16], start: usize, end: usize) -> bool {
    let odd = |c: char| "/\\@#_$=<>`~|{}".contains(c) || c.is_numeric();
    let before = start.checked_sub(1).and_then(|i| unit(t, i));
    let before2 = start.checked_sub(2).and_then(|i| unit(t, i));
    let (after, after2) = (unit(t, end), unit(t, end + 1));
    before.is_some_and(odd)
        || after.is_some_and(odd)
        || (before == Some('.') && before2.is_some_and(char::is_alphanumeric))
        || (after == Some('.') && after2.is_some_and(char::is_alphanumeric))
        || (before == Some('-') && before2.is_none_or(|c| c == '-' || c.is_whitespace()))
        || (after == Some(':') && after2 == Some('/'))
}

/// The runs of equal items of two lists, longest first, as Python's difflib finds them (the
/// measurement ran with it).
fn matching(a: &[Word], b: &[Word], out: &mut Vec<(usize, usize, usize)>, off: (usize, usize)) {
    let mut best = (0, 0, 0);
    let mut row = vec![0usize; b.len() + 1];
    for (i, x) in a.iter().enumerate() {
        let mut next = vec![0usize; b.len() + 1];
        for (j, y) in b.iter().enumerate() {
            if x.text == y.text {
                let n = row[j] + 1;
                next[j + 1] = n;
                if n > best.2 {
                    best = (i + 1 - n, j + 1 - n, n);
                }
            }
        }
        row = next;
    }
    let (i, j, n) = best;
    if n == 0 {
        return;
    }
    matching(&a[..i], &b[..j], out, off);
    out.push((off.0 + i, off.1 + j, n));
    matching(
        &a[i + n..],
        &b[j + n..],
        out,
        (off.0 + i + n, off.1 + j + n),
    );
}

/// At most two slips apart, one in a word of up to four letters (a swap counts as one).
fn near(a: &str, b: &str) -> bool {
    let a: Vec<char> = a.to_lowercase().chars().collect();
    let b: Vec<char> = b.to_lowercase().chars().collect();
    if a == b {
        return true;
    }
    let mut rows: Vec<Vec<usize>> = vec![(0..=b.len()).collect()];
    for i in 1..=a.len() {
        let mut row = vec![i];
        for j in 1..=b.len() {
            let mut d = (rows[i - 1][j] + 1)
                .min(row[j - 1] + 1)
                .min(rows[i - 1][j - 1] + usize::from(a[i - 1] != b[j - 1]));
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                d = d.min(rows[i - 2][j - 2] + 1);
            }
            row.push(d);
        }
        rows.push(row);
    }
    rows[a.len()][b.len()] <= if a.len().min(b.len()) <= 4 { 1 } else { 2 }
}

/// The word changes in a text written again: a word (or two) for a near one, nothing added,
/// dropped or reworded.
fn from_text(asked: &str, answer: &str) -> Vec<Edit> {
    let (a, b) = (words(asked), words(answer));
    let t: Vec<u16> = asked.encode_utf16().collect();
    let mut blocks = Vec::new();
    matching(&a, &b, &mut blocks, (0, 0));
    blocks.push((a.len(), b.len(), 0));
    let u: Vec<u16> = answer.encode_utf16().collect();
    let mut out = Vec::new();
    let (mut i, mut j) = (0, 0);
    for (bi, bj, n) in blocks {
        let (x, y) = (&a[i..bi], &b[j..bj]);
        (i, j) = (bi + n, bj + n);
        if x.is_empty() || y.is_empty() {
            continue;
        }
        let pairs: Vec<(&[Word], &[Word])> = if x.len() == y.len() {
            x.chunks(1).zip(y.chunks(1)).collect()
        } else {
            vec![(x, y)]
        };
        for (x, y) in pairs {
            // two words are one slip only with nothing but a space between them
            if x.len() > 2
                || y.len() > 2
                || (x.len() == 2 && !matches!(t[x[0].end..x[1].start], [0x20 | 0xa0]))
            {
                continue;
            }
            // nor is a comma put in one; a hyphen the model wrote stays one
            if y.len() == 2 && !matches!(u[y[0].end..y[1].start], [0x20 | 0xa0 | 0x2d]) {
                continue;
            }
            // as it stands there: a web editor may have a no-break space between the two
            let old = slice(&t, x[0].start, x[x.len() - 1].end);
            let new = slice(&u, y[0].start, y[y.len() - 1].end).replace('\u{a0}', " ");
            if near(&old, &new) {
                out.push(Edit {
                    start: x[0].start,
                    old,
                    new,
                });
            }
        }
    }
    out
}

/// The fixes of a list, each at one place. A word that stands there more than once is put right
/// only when the list names it as often: which one is meant isn't said (Sonnet does name them all;
/// over its stored answers this loses nothing). A fix whose words aren't there is dropped.
fn from_list(asked: &str, answer: &str) -> Vec<Edit> {
    let quote = |s: &str| s.trim_matches(|c| "\"'`„“”".contains(c)).to_string();
    let n16 = |s: &str| s.encode_utf16().count();
    let mut out: Vec<Edit> = Vec::new();
    let mut last = 0;
    let lines: Vec<(String, String)> = answer
        .lines()
        .filter_map(|l| {
            let l = l.trim().trim_start_matches(['-', '*']).trim_start();
            l.split_once("=>")
        })
        .map(|(a, b)| (quote(a.trim()), quote(b.trim())))
        // no fix: "THE => OK", or a remark behind the fix ("x => y Not a slip, skip")
        .filter(|(a, b)| {
            !(a.is_empty()
                || b.is_empty()
                || a == b
                || b == "OK"
                || b.split_whitespace().count() > a.split_whitespace().count() + 1
                || b.chars().count() > 2 * a.chars().count() + 3)
        })
        .collect();
    for (a, b) in &lines {
        let (a, b) = (a.clone(), b.clone());
        let inside = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
        let mut spots: Vec<usize> = asked
            .match_indices(&a)
            .filter(|(i, _)| {
                !inside(asked[..*i].chars().next_back())
                    && !inside(asked[i + a.len()..].chars().next())
            })
            .map(|(i, _)| n16(&asked[..i]))
            .collect();
        let named = lines.iter().filter(|(x, _)| *x == a).count();
        let all = spots.len() <= named;
        spots.retain(|&s| {
            out.iter()
                .all(|e| s + n16(&a) <= e.start || s >= e.start + n16(&e.old))
        });
        if !all && spots.len() > 1 {
            continue;
        }
        let Some(&start) = spots.iter().find(|s| **s >= last).or(spots.first()) else {
            continue;
        };
        last = start + n16(&a);
        out.push(Edit {
            start,
            old: a,
            new: b,
        });
    }
    out.sort_by_key(|e| e.start);
    out
}

impl Autocorrect {
    /// The guard on a word the model on this Mac changed (measured with it): one of the user's
    /// own words changes only to its spelling in the Wörterbuch; no capital is taken away, and
    /// none given to a word German has in lower case, or English has and German not as a noun.
    fn pass_allowed(&self, old: &str, new: &str) -> bool {
        let low = old.to_lowercase();
        if let Some(w) = self.pass.own.get(&low) {
            return new == w;
        }
        if low != new.to_lowercase() {
            return true;
        }
        let lex = &self.typos.lexicon;
        let (de, en) = (|w: &str| lex.has(w, "de"), |w: &str| lex.has(w, "en"));
        if old == low {
            let mut c = low.chars();
            let up: String = c
                .next()
                .map(|f| f.to_uppercase().chain(c).collect())
                .unwrap_or_default();
            return new == up && !de(&low) && (!en(&low) || de(new));
        }
        // Shift held too long (UNterlagen); never Ich to ich or LLMs to llms
        // (nor LaTeX to Latex): two capitals or more at the front, the rest small
        let caps = old.chars().take_while(|c| c.is_uppercase()).count();
        caps >= 2
            && old.chars().count() >= caps + 2
            && old.chars().skip(caps).all(char::is_lowercase)
            && (de(new) || en(new) || de(&low) || en(&low))
    }

    /// The text to ask the model about, once the field holds finished words no pass has read.
    /// `enough`: how many of them make it worth asking.
    pub fn pass_ask(&mut self, enough: usize) -> Option<Ask> {
        let last = self.last.as_ref()?;
        let p = &mut self.pass;
        if p.asked.is_some() || !p.waiting.is_empty() {
            return None;
        }
        let t = p.track.text();
        let class = p.track.class();
        let text = String::from_utf16_lossy(t);
        let all = words(&text);
        let cursor = last.cursor;
        let at_cursor = |w: &Word| w.start <= cursor && cursor <= w.end;
        let new = |w: &Word| {
            let c = &class[w.start..w.end];
            !at_cursor(w) && c.contains(&track::NEW) && !c.contains(&track::FOREIGN)
        };
        if all.iter().filter(|w| new(w)).count() < enough.max(1) {
            return None;
        }
        // the last paragraph with a new word and enough words to say something
        let mut before = t.len();
        let (start, end) = loop {
            let w = all.iter().rfind(|w| new(w) && w.end <= before)?;
            let br = |u: &u16| matches!(u, 0x0a | 0x0d | 0x2028 | 0x2029);
            let from = t[..w.start].iter().rposition(br).map_or(0, |i| i + 1);
            let to = t[w.end..]
                .iter()
                .position(br)
                .map_or(t.len(), |i| w.end + i);
            let para: Vec<&Word> = all
                .iter()
                .filter(|w| w.start >= from && w.end <= to)
                .collect();
            let (mut start, mut end) = (from, to);
            let parts = between_spaces(t, from, to);
            if parts.len() > MAX_WORDS {
                let first = para.iter().find(|w| new(w))?.start;
                let first = parts.iter().position(|p| first < p.1)?;
                let mut lo = first.saturating_sub(BEFORE);
                let begins = |i: usize| {
                    i == 0
                        || t[parts[i - 1].0..parts[i - 1].1]
                            .iter()
                            .rev()
                            .take_while(|u| !letter(u))
                            .any(|u| matches!(*u, 0x2e | 0x21 | 0x3f | 0x3a))
                };
                for i in (lo.saturating_sub(BEFORE)..=lo).rev() {
                    if begins(i) {
                        lo = i;
                        break;
                    }
                }
                start = parts[lo].0;
                end = parts.get(lo + MAX_WORDS).map_or(to, |p| p.0);
            }
            // a word still being typed at the end stays out: half a word reads like a slip
            if let Some(w) = para.iter().rfind(|w| w.end <= end) {
                if at_cursor(w) {
                    end = w.start;
                }
            }
            while start < end && space(&t[start]) {
                start += 1;
            }
            while end > start && space(&t[end - 1]) {
                end -= 1;
            }
            let inside = |w: &&&Word| w.start >= start && w.end <= end;
            if para.iter().filter(inside).count() >= MIN_WORDS {
                break (start, end);
            }
            // a heading, a greeting: the paragraphs before it may still have something
            before = from;
        };
        let ask = slice(t, start, end);
        let ask = Ask {
            text: ask,
            rev: p.track.rev(),
            at: start,
        };
        p.asked = Some(ask.clone());
        Some(ask)
    }

    /// The field can't be changed: the last [`Autocorrect::pass_ask`] isn't put to the model, and
    /// its words count as read, so that they aren't asked about at every pause.
    pub fn pass_skip(&mut self) {
        self.pass_answer(Some(Answer::Fixes(String::new())));
    }

    /// The model's answer to the last [`Autocorrect::pass_ask`] (`None`: it failed). Returns how
    /// many changes wait for [`Autocorrect::pass_apply`].
    pub fn pass_answer(&mut self, answer: Option<Answer>) -> usize {
        let Some(ask) = self.pass.asked.take() else {
            return 0;
        };
        // no answer: the words stay unread and are asked about again
        let Some(answer) = answer else { return 0 };
        for w in words(&ask.text) {
            // a word changed meanwhile is another one now, and new
            let len = w.end - w.start;
            if let Some(at) = self.pass.track.map(ask.rev, ask.at + w.start, len) {
                self.pass.track.mark_read(at, at + len);
            }
        }
        let edits: Vec<Edit> = match &answer {
            Answer::Text(s) => from_text(&ask.text, s)
                .into_iter()
                .filter(|e| self.pass_allowed(&e.old, &e.new))
                .collect(),
            Answer::Fixes(s) => from_list(&ask.text, s)
                .into_iter()
                .filter(|e| near(&e.old, &e.new))
                .collect(),
        };
        let t: Vec<u16> = ask.text.encode_utf16().collect();
        let kept = |e: &Edit| {
            e.old
                .split(char::is_whitespace)
                .any(|w| self.kept.contains(&sokki_typos::fold(w)))
        };
        // words the user types often are theirs, unless the Wörterbuch has them spelled another
        // way: no slip lost in the measurement, 4 to 5 wrong changes of Gemma fewer
        let theirs = |e: &Edit| {
            e.old.split(char::is_whitespace).any(|w| {
                let w = sokki_typos::fold(w);
                let is = |o: &String| sokki_typos::fold(o) == w;
                self.own_words.iter().any(is) && !self.pass.own.keys().any(is)
            })
        };
        // a short form, a typo fix or the other English spelling: autocorrect would write it out
        // again
        let rewritten = |e: &Edit| {
            e.new.split(char::is_whitespace).any(|n| {
                !e.old.split(char::is_whitespace).any(|o| o == n) && self.expansion(n).is_some()
            })
        };
        // and one of the Wörterbuch's comes out in its spelling, also among others
        let spelled = |e: &Edit| {
            e.old.split(char::is_whitespace).all(|o| {
                let own = self.pass.own.get(&o.to_lowercase());
                own.is_none_or(|w| e.new.split(char::is_whitespace).any(|n| n == w))
            })
        };
        let refused = |e: &Edit| {
            self.pass
                .refused
                .iter()
                .any(|(o, n)| *o == e.old && *n == e.new)
        };
        let waiting: Vec<Waiting> = edits
            .into_iter()
            .filter(|e| {
                !in_code(&t, e.start, e.start + text::u16_len(&e.old))
                    && !kept(e)
                    && !theirs(e)
                    && spelled(e)
                    && !rewritten(e)
                    && !refused(e)
            })
            .map(|e| Waiting {
                rev: ask.rev,
                edit: Edit {
                    start: e.start + ask.at,
                    ..e
                },
            })
            .collect();
        self.pass.waiting = waiting;
        self.pass.waiting.len()
    }

    /// Whether a model is being asked.
    pub fn pass_busy(&self) -> bool {
        self.pass.asked.is_some()
    }

    /// Whether `field` is in the app last typed in: what there is to ask and change is about it.
    pub fn pass_here(&self, field: &dyn Field) -> bool {
        self.last.as_ref().is_some_and(|l| l.app == field.app())
    }

    /// How many changes wait for [`Autocorrect::pass_apply`].
    pub fn pass_waiting(&self) -> usize {
        self.pass.waiting.len()
    }

    /// Whether the field shows more than at the last look, though no key came since (the app was
    /// behind the keys then): worth another [`Autocorrect::on_key`].
    pub fn pass_behind(&self, field: &dyn Field) -> bool {
        self.last.as_ref().is_some_and(|l| {
            l.app == field.app() && field.value().is_some_and(|v| !same_text(&v, &l.text))
        })
    }

    /// The changes that wait are not made (the host gave up, the focus moved): their words are
    /// asked about again.
    pub fn pass_drop(&mut self) {
        for w in std::mem::take(&mut self.pass.waiting) {
            self.unread(&w);
        }
    }

    fn unread(&mut self, w: &Waiting) {
        let len = text::u16_len(&w.edit.old);
        if let Some(at) = self.pass.track.map(w.rev, w.edit.start, len) {
            self.pass.track.mark_unread(at, at + len);
        }
    }

    /// A field is looked at for the first time, or again after a moment away: then what was
    /// typed there still counts as typed.
    pub(crate) fn pass_field(&mut self, app: &str, text: &str) {
        let p = &mut self.pass;
        if p.app != app || !p.track.still(text) {
            p.track.clear();
            p.placed.clear();
            p.app = app.to_string();
        }
    }

    /// Words the user put back since the last call ([`Outcome::Refused`]).
    pub fn pass_notes(&mut self) -> Vec<Outcome> {
        std::mem::take(&mut self.pass.notes)
    }

    /// [`Autocorrect::track_text`] with the text of the last look: after a fix it can be another
    /// than was meant, and the cursor belongs to that one.
    pub(crate) fn track_last(&mut self, typed: (usize, usize)) {
        if let Some(text) = self.last.as_ref().map(|l| l.text.clone()) {
            self.track(&text, typed, true);
        }
    }

    /// The field's text changed (or is seen for the first time); `typed` as in
    /// [`Track::update`].
    pub(crate) fn track_text(&mut self, text: &str, typed: (usize, usize)) {
        self.track(text, typed, false);
    }

    /// `own`: Sokki itself typed that part over a word.
    pub(crate) fn track(&mut self, text: &str, typed: (usize, usize), own: bool) {
        let p = &mut self.pass;
        if p.track.update(text, typed, own) || text.trim().is_empty() {
            // sent, or another field: the next words there aren't the old ones put back
            p.placed.clear();
        }
        if p.placed.is_empty() {
            return;
        }
        let rev = p.track.rev();
        let cursor = self.last.as_ref().map(|l| l.cursor);
        let t = p.track.text().to_vec();
        let whole = |start: usize, w: &str| {
            let end = start + text::u16_len(w);
            slice(&t, start, end) == w
                && !unit(&t, end).is_some_and(char::is_alphabetic)
                && !start
                    .checked_sub(1)
                    .and_then(|i| unit(&t, i))
                    .is_some_and(char::is_alphabetic)
        };
        for mut c in std::mem::take(&mut p.placed) {
            let len = if c.open { 0 } else { text::u16_len(&c.new) };
            match p.track.map(c.rev, c.start, len) {
                Some(start) => c.start = start,
                None => c.open = true,
            }
            c.rev = rev;
            // put back, and ended: at the text's end it may be a word just being typed
            let ended = c.start + text::u16_len(&c.old) < t.len();
            if c.open && ended && whole(c.start, &c.old) {
                p.notes.push(Outcome::Refused {
                    typed: c.old.clone(),
                    fix: c.new.clone(),
                });
                p.refused.push((c.old, c.new));
                let n = p.refused.len();
                p.refused.drain(..n.saturating_sub(MAX_REFUSED));
                continue;
            }
            // another word stands there, ended and left: no more to learn from it
            let end = (c.start..t.len()).find(|i| !unit(&t, *i).is_some_and(char::is_alphabetic));
            let left = |e: usize| cursor.is_none_or(|at| at < c.start || at > e);
            if !(c.open && end.is_some_and(|e| e > c.start && left(e))) {
                p.placed.push(c);
            }
        }
        let n = p.placed.len();
        p.placed.drain(..n.saturating_sub(50));
    }

    /// Makes the changes that wait, while the hook holds the user's keys: each word is
    /// selected, read back, and typed over; then the cursor goes back to where it was.
    pub fn pass_apply(&mut self, field: &dyn Field) -> Applied {
        if self.pass.waiting.is_empty() {
            return Applied::Nothing;
        }
        if self.last.as_ref().is_none_or(|l| l.app != field.app()) {
            self.pass_drop();
            return Applied::Nothing;
        }
        if !field.replaceable() {
            self.pass.waiting.clear();
            return Applied::Done {
                fixes: Vec::new(),
                stopped: Some("field can't be replaced"),
            };
        }
        // ⌘V would paste over the word just selected; the ⌘ comes well before the V
        if field.shortcut_down() {
            return Applied::NotNow("a shortcut comes");
        }
        let Some(held) = field.hold_keys() else {
            return Applied::NotNow("can't hold keys");
        };
        let out = self.pass_apply_holding(field, held);
        field.release_keys();
        out
    }

    fn pass_apply_holding(&mut self, field: &dyn Field, held: crate::Held) -> Applied {
        let started = Instant::now();
        let wait = KEY_SHOWS_MS.saturating_sub(held.since_last_key_ms);
        if wait > 0 {
            field.settle_within(wait, &|_| false);
        }
        let (Some(mut now), Some((cursor, sel))) = (field.value(), field.selection()) else {
            return Applied::NotNow("field not readable");
        };
        let Some(last) = &self.last else {
            return Applied::NotNow("field not readable");
        };
        if !same_text(&now, &last.text) || cursor > text::u16_len(&now) {
            return Applied::NotNow("field behind the keys");
        }
        if sel != 0 {
            return Applied::NotNow("text selected");
        }
        // an open @mention, :emoji or /command list closes when the cursor leaves it
        let t: Vec<u16> = now.encode_utf16().collect();
        let begun = t[..cursor]
            .iter()
            .rposition(|u| char::from_u32(*u as u32).is_some_and(char::is_whitespace))
            .map_or(0, |i| i + 1);
        if begun < cursor && unit(&t, begun).is_some_and(|c| "@:/#".contains(c)) {
            return Applied::NotNow("a list may be open");
        }
        let run_start = last.cursor - last.run.min(last.cursor);
        let typed_run = last.run > 0 && last.cursor == cursor;
        // Before a line break Chrome gives the end of this line and the start of the next one
        // the same place, and puts the cursor into the next one (Lexical, contenteditable;
        // 31 Dec 2026: the rest of a sentence went on a line below). It is this line's end when
        // the last key typed the letter before it; else the swap waits.
        let line_end = at_line_break(&now, cursor);
        if line_end {
            let one = cursor
                .checked_sub(1)
                .and_then(|i| unit(&t, i))
                .is_some_and(|c| c.is_alphanumeric() || c.is_ascii_punctuation() || c == ' ');
            if !(typed_run && last.keys == held.keys && one) {
                return Applied::NotNow("at a line's edge");
            }
        }
        // the ones still there, whole, typed and finished; from the end, so the places before
        // stay right
        let mut todo: Vec<Edit> = Vec::new();
        for w in std::mem::take(&mut self.pass.waiting) {
            let len = text::u16_len(&w.edit.old);
            let Some(start) = self.pass.track.map(w.rev, w.edit.start, len) else {
                continue;
            };
            let end = start + len;
            let letter =
                |i: Option<usize>| i.and_then(|i| unit(&t, i)).is_some_and(char::is_alphabetic);
            if slice(&t, start, end) != w.edit.old
                // the model saw a part of the text: an @ or a dot may stand right before it
                || in_code(&t, start, end)
                || letter(start.checked_sub(1))
                || letter(Some(end))
                || self.pass.track.class()[start..end].contains(&track::FOREIGN)
            {
                continue;
            }
            if start <= cursor && cursor <= end {
                // asked about again once the cursor has left it
                self.unread(&w);
                continue;
            }
            todo.push(Edit { start, ..w.edit });
        }
        todo.sort_by_key(|e| std::cmp::Reverse(e.start));
        todo.dedup_by(|a, b| a.start + text::u16_len(&a.old) > b.start);
        let (mut at, mut run_from) = (cursor, run_start);
        let mut fixes = Vec::new();
        let mut stopped = None;
        let mut moved = false;
        let mut left = todo.into_iter();
        for e in left.by_ref() {
            let (mut start, mut old, mut new) = (e.start, e.old.as_str(), e.new.as_str());
            if at_line_break(&now, start + text::u16_len(old)) {
                // A web editor takes a selection that ends at a line's end as running into the
                // next line (`replace`): only the letters before the last one.
                let (Some(x), Some(y)) = (old.chars().next_back(), new.chars().next_back()) else {
                    continue;
                };
                if x != y || old.chars().count() < 2 || new.chars().count() < 2 {
                    continue;
                }
                old = &old[..old.len() - x.len_utf8()];
                new = &new[..new.len() - y.len_utf8()];
                let same = old
                    .chars()
                    .zip(new.chars())
                    .take_while(|(a, b)| a == b)
                    .map(|(c, _)| c)
                    .collect::<String>();
                if same.len() < old.len() && same.len() < new.len() {
                    start += text::u16_len(&same);
                    (old, new) = (&old[same.len()..], &new[same.len()..]);
                }
            }
            let (len, new_len) = (text::u16_len(old), text::u16_len(new));
            moved = true;
            let left_ms = || HOLD_END.saturating_sub(started.elapsed()).as_millis() as u64;
            if !field.select_within(left_ms(), start, len) {
                stopped = Some("can't select");
                break;
            }
            // the place Accessibility counts is the place the app counts
            // (an editor may show a space as a no-break one, or the other way round)
            if !field.selected_text().is_some_and(|s| same_text(&s, old)) {
                stopped = Some("selected another place");
                break;
            }
            if left_ms() < FIX_SHOWS_MS {
                stopped = Some("no time left");
                break;
            }
            if !field.holding() {
                stopped = Some("a shortcut came");
                break;
            }
            if !field.insert(new) {
                stopped = Some("can't type the fix");
                break;
            }
            let expected = text::replace_u16(&now, start, len, new);
            if !field.settle_within(left_ms(), &|v| same_text(v, &expected)) {
                let v = field.value().unwrap_or_default();
                stopped = Some(if same_text(&v, &now) {
                    "the fix didn't arrive"
                } else {
                    // whatever stands there, the cursor belongs as far from the end as before
                    at = (at + text::u16_len(&v)).saturating_sub(text::u16_len(&now));
                    now = v;
                    "the fix didn't arrive, field changed"
                });
                break;
            }
            let shift = |p: usize| {
                if p >= start + len {
                    p + new_len - len
                } else {
                    p
                }
            };
            (at, run_from) = (shift(at), shift(run_from));
            self.shift_places(
                &now,
                &expected,
                (start, start + len),
                new_len as isize - len as isize,
            );
            now = expected;
            self.track(&now, (start, start + new_len), true);
            self.pass.track.mark_read(start, start + new_len);
            let rev = self.pass.track.rev();
            self.pass.placed.push(Placed {
                rev,
                start: e.start,
                open: false,
                old: e.old.clone(),
                new: e.new.clone(),
            });
            fixes.push(Outcome::Passed {
                typed: e.old,
                fix: e.new,
            });
            if started.elapsed() > HOLD_BUDGET || field.shortcut_down() || !field.holding() {
                break;
            }
        }
        // out of time, or a shortcut comes: the rest at the next look. A swap that stopped isn't
        // tried again, the ones after it are, and the model isn't asked about them once more.
        let rev = self.pass.track.rev();
        self.pass.waiting = left.map(|edit| Waiting { rev, edit }).collect();
        let mut back = true;
        if moved {
            // at a line's end: one letter before it, and on with the arrow key
            let step = usize::from(line_end && at > 0 && at_line_break(&now, at));
            // twice, but never past the moment the hook lets go of the keys
            back = field.select_within(CURSOR_BACK_MS, at - step, 0)
                || field.select_within(CURSOR_BACK_MS / 4, at - step, 0);
            if back {
                field.step_right(step);
            }
        }
        // not seen back at its place: what was typed where isn't known any more
        if !back || stopped.is_some_and(|s| s.ends_with("field changed")) {
            // nor is the rest asked about again: it would end here each time
            self.pass.waiting.clear();
            self.reset();
        } else if let Some(l) = self.last.as_mut() {
            l.run = if typed_run { at - run_from.min(at) } else { 0 };
            l.cursor = at;
            l.text = now;
            // the held keys come next
            l.keys = held.keys;
            l.owed = 0;
        }
        if fixes.is_empty() && stopped.is_none() {
            return Applied::Nothing;
        }
        Applied::Done { fixes, stopped }
    }

    /// The text before what autocorrect remembers (a fix to undo, a word ended by a dot) got
    /// `by` units longer in the word from `start` to `from`. When that is the very word, there is
    /// nothing left to undo.
    fn shift_places(
        &mut self,
        before: &str,
        after: &str,
        (start, from): (usize, usize),
        by: isize,
    ) {
        let hit = |at: usize, word: &str| at < from && start < at + text::u16_len(word);
        if self.done.as_ref().is_some_and(|d| hit(d.start, &d.fix)) {
            self.done = None;
        }
        let dotted = |d: &crate::Dotted| hit(d.start, d.fix.as_ref().unwrap_or(&d.typed));
        if self.dotted.as_ref().is_some_and(dotted) {
            self.dotted = None;
        }
        let shift = |p: &mut usize| {
            if *p >= from {
                *p = p.saturating_add_signed(by);
            }
        };
        if let Some(d) = self.done.as_mut().filter(|d| same_text(&d.text, before)) {
            d.text = after.to_string();
            shift(&mut d.start);
            shift(&mut d.cursor);
        }
        if let Some(d) = self
            .reverted
            .as_mut()
            .filter(|d| same_text(&d.text, before))
        {
            d.text = after.to_string();
            shift(&mut d.cursor);
        }
        if let Some(d) = self.dotted.as_mut().filter(|d| same_text(&d.text, before)) {
            d.text = after.to_string();
            shift(&mut d.start);
            shift(&mut d.cursor);
        }
    }
}
