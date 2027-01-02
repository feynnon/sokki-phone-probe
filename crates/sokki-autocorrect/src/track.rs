//! Which parts of the focused field's text the user typed key by key, and where a place in an
//! earlier text is now. The language model's pass (`pass.rs`) answers a second after it was
//! asked and changes words further back; both need to know what moved meanwhile.
//! SPDX-License-Identifier: GPL-3.0-only

use std::collections::VecDeque;

/// Not typed: pasted, dictated, or in the field before.
pub const FOREIGN: u8 = 0;
/// Typed, and no pass has read it yet.
pub const NEW: u8 = 1;
/// Typed, and read by a pass.
pub const READ: u8 = 2;

/// One change of the text: `del` units at `at` became `ins` others (UTF-16).
#[derive(Debug, Clone, Copy, PartialEq)]
struct Change {
    at: usize,
    del: usize,
    ins: usize,
}

/// Changes kept for [`Track::map`]; an answer that waited longer is dropped.
const KEEP: usize = 400;

/// More characters than this replaced by others at once, and less than that or than [`ALIKE`]
/// left as it was: another field, not a sentence pasted over one of many.
const OTHER: usize = 12;
/// Two fields can begin or end alike for this long.
const ALIKE: usize = 40;

/// So many characters may have come before the first look back in a field ([`Track::still`]).
const BACK: usize = 3;

#[derive(Default)]
pub struct Track {
    text: Vec<u16>,
    class: Vec<u8>,
    /// how many changes there were in all
    rev: usize,
    changes: VecDeque<Change>,
}

fn same(x: u16, y: u16) -> bool {
    // a web editor turns the space at a line's end into a no-break space and back
    x == y || (matches!(x, 0x20 | 0xa0) && matches!(y, 0x20 | 0xa0))
}

impl Track {
    pub fn clear(&mut self) {
        // a place in the old text is nowhere now
        self.rev += KEEP + 1;
        self.changes.clear();
        self.text.clear();
        self.class.clear();
    }

    pub fn rev(&self) -> usize {
        self.rev
    }

    pub fn text(&self) -> &[u16] {
        &self.text
    }

    pub fn class(&self) -> &[u8] {
        &self.class
    }

    /// Whether `text` is still this one, or with a few characters more ([`BACK`]): the user was
    /// away for a moment and types on.
    pub fn still(&self, text: &str) -> bool {
        let new: Vec<u16> = text.encode_utf16().collect();
        let old = &self.text;
        if old.is_empty() || new.len() < old.len() || new.len() > old.len() + BACK {
            return false;
        }
        let eq = |(x, y): &(&u16, &u16)| same(**x, **y);
        let at = old.iter().zip(&new).take_while(eq).count();
        let tail = old.iter().rev().zip(new.iter().rev()).take_while(eq);
        at + tail.count() >= old.len()
    }

    /// Words read whose change was never made are unread again.
    pub fn mark_unread(&mut self, from: usize, to: usize) {
        for c in &mut self.class[from..to] {
            if *c == READ {
                *c = NEW;
            }
        }
    }

    pub fn mark_read(&mut self, from: usize, to: usize) {
        for c in &mut self.class[from..to] {
            if *c == NEW {
                *c = READ;
            }
        }
    }

    /// The field's text now. `typed`: the part [from, to) known to be typed; the rest of what
    /// changed counts as not typed. Whether it is another text ([`OTHER`]): then nothing of the
    /// old one counts, whatever it happens to share. `own`: Sokki typed that part over a word, and
    /// a change inside it is no other text, however long the word.
    pub fn update(&mut self, text: &str, typed: (usize, usize), own: bool) -> bool {
        let new: Vec<u16> = text.encode_utf16().collect();
        let old = &self.text;
        let most = old.len().min(new.len());
        let mut at = old
            .iter()
            .zip(&new)
            .take_while(|(x, y)| same(**x, **y))
            .count();
        let tail = old
            .iter()
            .rev()
            .zip(new.iter().rev())
            .take(most - at)
            .take_while(|(x, y)| same(**x, **y))
            .count();
        let (mut del, mut ins) = (old.len() - at - tail, new.len() - at - tail);
        if del == 0 && ins == 0 {
            self.text = new;
            self.found_typed(typed);
            return false;
        }
        if del == 0 && typed.1 >= ins && typed.0 + ins <= typed.1 {
            // "helo" with an l typed after "he": the same text as one typed after "hel"
            let cursor = typed.1 - ins;
            if cursor < at && new[cursor..at] == new[cursor + ins..at + ins] {
                at = cursor;
            }
        }
        let kept = at + tail;
        let swap = own && typed.0 <= at && at + ins <= typed.1;
        let other = !swap && del > OTHER && ins > OTHER && (del > kept || kept < ALIKE);
        if other {
            (at, del, ins) = (0, old.len(), new.len());
        }
        self.class.splice(
            at..at + del,
            (at..at + ins).map(|i| {
                if typed.0 <= i && i < typed.1 {
                    NEW
                } else {
                    FOREIGN
                }
            }),
        );
        if ins == 0 {
            // letters deleted: the word around that place is another one now
            for i in [at.wrapping_sub(1), at] {
                if let Some(c) = self.class.get_mut(i) {
                    if *c == READ {
                        *c = NEW;
                    }
                }
            }
        }
        self.text = new;
        self.found_typed(typed);
        self.rev += 1;
        self.changes.push_back(Change { at, del, ins });
        if self.changes.len() > KEEP {
            self.changes.pop_front();
        }
        other
    }

    /// A letter that showed before the cursor had moved past it (T3 Code) is known to be typed only
    /// at the next look.
    fn found_typed(&mut self, (from, to): (usize, usize)) {
        let to = to.min(self.class.len());
        for c in &mut self.class[from.min(to)..to] {
            if *c == FOREIGN {
                *c = NEW;
            }
        }
    }

    /// Where `len` units that stood at `start` when there had been `rev` changes stand now;
    /// `None` when one of the changes since touched them.
    pub fn map(&self, rev: usize, start: usize, len: usize) -> Option<usize> {
        let since = self.rev.checked_sub(rev)?;
        if since > self.changes.len() {
            return None;
        }
        let mut s = start;
        for c in self.changes.iter().skip(self.changes.len() - since) {
            if s + len <= c.at {
                continue;
            }
            if s < c.at + c.del {
                return None;
            }
            s = s + c.ins - c.del;
        }
        Some(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follows_a_place_through_changes_before_and_after_it() {
        let mut t = Track::default();
        t.update("eins zwei drei", (0, 14), false);
        let r = t.rev();
        t.update("eins zwei drei vier", (14, 19), false);
        assert_eq!(t.map(r, 5, 4), Some(5));
        t.update("und eins zwei drei vier", (0, 4), false);
        assert_eq!(t.map(r, 5, 4), Some(9));
        t.update("und eins zwXi drei vier", (11, 12), false);
        assert_eq!(t.map(r, 5, 4), None);
        assert_eq!(t.map(r, 10, 4), Some(14));
        t.clear();
        assert_eq!(t.map(r, 0, 1), None);
    }

    #[test]
    fn only_what_was_typed_counts_as_typed() {
        let mut t = Track::default();
        t.update("Hallo ", (0, 6), false);
        // a paste
        t.update("Hallo aus der Ablage", (20, 20), false);
        assert!(t.class()[..6].iter().all(|c| *c == NEW));
        assert!(t.class()[6..].iter().all(|c| *c == FOREIGN));
        t.mark_read(0, 20);
        assert_eq!(t.class()[0], READ);
        assert_eq!(t.class()[10], FOREIGN);
        // a letter deleted from a word already read: read it again
        t.update("Hall aus der Ablage", (4, 4), false);
        assert_eq!(t.class()[3], NEW);
    }

    #[test]
    fn a_no_break_space_is_no_change() {
        let mut t = Track::default();
        t.update("ja\u{a0}", (0, 3), false);
        let r = t.rev();
        t.update("ja ", (0, 3), false);
        assert_eq!(t.rev(), r);
    }

    #[test]
    fn a_letter_doubled_inside_a_word_is_typed() {
        let mut t = Track::default();
        t.update("helo", (0, 4), false);
        // an l after "he": the cursor is at 3
        t.update("hello", (2, 3), false);
        assert_eq!(t.class(), [NEW; 5]);
    }
}
