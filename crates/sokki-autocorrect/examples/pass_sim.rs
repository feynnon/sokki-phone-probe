//! The language model's pass (`src/pass.rs`) over paragraphs that grow as they were typed, for
//! `scripts/typing-truth/llm_live.py`: the real code decides what to ask, what of the answer to
//! take and where to put it, in a field that shows every key at once.
//! `pass_sim <sokki repo> <local|claude> <words> <fix>`: reads JSON lines on stdin. First
//! `{"words": [...], "own": [...]}` (the Wörterbuch, words typed often), then per paragraph
//! `{"text": …, "typed": [[from, to], …], "stops": [n, …]}` (`stops`: a pause after so many
//! characters). Asks with `{"ask": …}` on stdout, reads `{"answer": …}`, and ends a paragraph with
//! `{"text": …, "asks": n, "fixes": n}`. `words`: ask without a pause once so many wait.
//! `fix` = 1: autocorrect fixes its own words too, as in the app.
use std::cell::{Cell, RefCell};
use std::io::{BufRead, Write};
use std::path::Path;

use serde_json::{json, Value};
use sokki_autocorrect::pass::{Answer, Applied};
use sokki_autocorrect::{u16_len, Autocorrect, Field, Held};

struct Plain {
    text: RefCell<Vec<u16>>,
    sel: Cell<(usize, usize)>,
    keys: Cell<u64>,
}

impl Plain {
    fn put(&self, s: &str) {
        let (at, len) = self.sel.get();
        self.text
            .borrow_mut()
            .splice(at..at + len, s.encode_utf16());
        self.sel.set((at + u16_len(s), 0));
    }
}

impl Field for Plain {
    fn app(&self) -> &str {
        "org.example.chat"
    }
    fn value(&self) -> Option<String> {
        Some(String::from_utf16_lossy(&self.text.borrow()))
    }
    fn selection(&self) -> Option<(usize, usize)> {
        Some(self.sel.get())
    }
    fn replaceable(&self) -> bool {
        true
    }
    fn select(&self, start: usize, len: usize) -> bool {
        self.sel.set((start, len));
        true
    }
    fn selected_text(&self) -> Option<String> {
        let (at, len) = self.sel.get();
        Some(String::from_utf16_lossy(&self.text.borrow()[at..at + len]))
    }
    fn insert(&self, text: &str) -> bool {
        self.put(text);
        true
    }
    fn step_right(&self, n: usize) -> bool {
        let (at, len) = self.sel.get();
        self.sel
            .set(((at + len.max(n)).min(self.text.borrow().len()), 0));
        true
    }
    fn settle_within(&self, _: u64, ok: &dyn Fn(&str) -> bool) -> bool {
        self.value().is_some_and(|v| ok(&v))
    }
    fn hold_keys(&self) -> Option<Held> {
        Some(Held {
            keys: self.keys.get(),
            since_last_key_ms: 1000,
        })
    }
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let root = Path::new(&a[1]);
    let local = a[2] == "local";
    let enough: usize = a[3].parse().unwrap();
    let fix = a[4] == "1";
    let typos = sokki_typos::Typos::load(
        &root.join("mobile/keyboard/src/main/assets/sokki"),
        &root.join("crates/sokki-typos/data"),
    )
    .unwrap();
    let mut ac = Autocorrect::new(typos, None);
    let mut lines = std::io::stdin().lock().lines();
    let mut next = || -> Option<Value> {
        lines
            .next()
            .map(|l| serde_json::from_str(&l.unwrap()).unwrap())
    };
    let say = |v: Value| {
        let mut o = std::io::stdout().lock();
        writeln!(o, "{v}").unwrap();
        o.flush().unwrap();
    };
    let list = |v: &Value| -> Vec<String> {
        v.as_array()
            .map(|x| {
                x.iter()
                    .filter_map(|w| w.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    let first = next().unwrap();
    ac.set_user_words(&list(&first["words"]));
    ac.set_own_words(&list(&first["own"]));
    while let Some(p) = next() {
        ac.reset();
        let f = Plain {
            text: RefCell::new(Vec::new()),
            sel: Cell::new((0, 0)),
            keys: Cell::new(0),
        };
        let chars: Vec<char> = p["text"].as_str().unwrap().chars().collect();
        let nums = |v: &Value| v.as_u64().unwrap() as usize;
        let stops: Vec<usize> = p["stops"].as_array().unwrap().iter().map(nums).collect();
        let typed: Vec<(usize, usize)> = p["typed"]
            .as_array()
            .map(|v| v.iter().map(|r| (nums(&r[0]), nums(&r[1]))).collect())
            .unwrap_or_else(|| vec![(0, chars.len())]);
        let (mut asks, mut fixes, mut i) = (0, 0, 0);
        while i < chars.len() {
            let key = typed.iter().any(|(s, e)| *s <= i && i < *e);
            // a pasted part goes in at once
            let to = if key {
                i + 1
            } else {
                typed
                    .iter()
                    .map(|(s, _)| *s)
                    .filter(|s| *s > i)
                    .min()
                    .unwrap_or(chars.len())
            };
            f.put(&chars[i..to].iter().collect::<String>());
            f.keys.set(f.keys.get() + 1);
            let was = f.value();
            if fix {
                ac.on_key(&f, &|| f.keys.get());
            } else {
                let sel = f.sel.get();
                ac.look_only(&f, &|| f.keys.get());
                assert!(was == f.value() && sel == f.sel.get());
            }
            let stop = stops.iter().any(|s| i < *s && *s <= to);
            i = to;
            let mut n = if stop { 1 } else { enough };
            while let Some(ask) = ac.pass_ask(n) {
                asks += 1;
                say(json!({"ask": ask.text}));
                let answer = next().unwrap()["answer"].as_str().map(|s| {
                    if local {
                        Answer::Text(s.to_string())
                    } else {
                        Answer::Fixes(s.to_string())
                    }
                });
                ac.pass_answer(answer);
                while ac.pass_waiting() > 0 {
                    match ac.pass_apply(&f) {
                        Applied::Done { fixes: x, .. } => fixes += x.len(),
                        Applied::Nothing => {}
                        // at a list: when the user is past it
                        Applied::NotNow(_) => {
                            ac.pass_drop();
                        }
                    }
                }
                n = if stop { 1 } else { enough };
            }
        }
        say(json!({"text": f.value().unwrap(), "asks": asks, "fixes": fixes}));
    }
}
