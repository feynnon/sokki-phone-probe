import { useCallback, useEffect, useRef, useState } from "react";
import "./App.css";
import * as link from "./link";
import { DictateView } from "./DictateView";
import { KeyboardSetup } from "./KeyboardSetup";
import { GetComputerCard } from "./GetComputerCard";
import { JournalView, journalAvailable } from "./JournalView";
import { LicensesView } from "./LicensesView";
import { isIos, iosState, leftRecordings, NativeRecorder } from "./ios";

/** "https://sokki.org/p#sokki1:…" or "sokki1:…" → the ticket. */
function ticketOf(text: string) {
  const t = text.trim();
  return t.includes("#") ? t.slice(t.indexOf("#") + 1) : t;
}

/** "sokki1:<mac key>:<code>" → its parts, or null. */
function ticketParts(ticket: string) {
  const m = ticket.match(/^sokki1:([^:]+):(.+)$/);
  return m ? { mac: m[1], code: m[2] } : null;
}

interface Links {
  takeTicket(): string | null;
}
const links = () => (window as unknown as { SokkiLinks?: Links }).SokkiLinks;
/** Keeps the screen on while recording (MainActivity.kt): with the screen
 * off the app is in the background and its microphone gives silence. */
const screen = () =>
  (
    window as unknown as {
      SokkiScreen?: { keepOn(on: boolean): void; uses24Hour?(): boolean };
    }
  ).SokkiScreen;
/** The Quick Settings tile (RecordTile.kt) opens Sokki to record and stops
 * a recording in place; the page tells it when it records. `silenced()`:
 * Android gives the recording silence right now (during a call).
 * `offerTile` shows Android's "Add tile" dialog, once per install. */
const tile = () =>
  (
    window as unknown as {
      SokkiRecorder?: {
        takeStart(): boolean;
        recording(on: boolean): void;
        silenced?(): boolean;
        offerTile?(): void;
      };
    }
  ).SokkiRecorder;
/** "Note ready" while Sokki is closed (NoteCheck.kt): the page reports each
 * recording the Mac has taken (`watch`) and each note it fetched itself
 * (`seen`); Android asks the Mac about the rest every 15 minutes. */
const notes = () =>
  (
    window as unknown as {
      SokkiNotes?: {
        watch(id: string): void;
        seen(id: string): void;
        askPermission(): void;
        share(title: string, text: string): void;
        copy?(text: string): void;
      };
    }
  ).SokkiNotes;
/** The meeting being sent to the paired Mac while it records: the Mac
 * transcribes it live, so the note is ready soon after the stop. `sent`:
 * the bytes the Mac has. `off`: sent whole after the stop instead (no Mac,
 * an older Mac, or it lost the meeting). `run`: the request under way. */
type Live = {
  id: string | null;
  started: Date;
  native: boolean;
  off: boolean;
  run: Promise<void> | null;
  sent: number;
  chunks: Blob[];
  mime: string;
};
/** A recording under way, with its own live state. */
type Current = {
  started: Date;
  chunks: Blob[];
  mime: string;
  native: boolean;
  live: Live | null;
};
/** The Mac's live meetings, by the start time of their recording. */
const LIVE_KEY = "sokki_live_by_start";
/** Entries older than this belong to recordings long gone (the Mac gives
 * up on an open live meeting after 2 h). */
const LIVE_KEEP_MS = 2 * 86_400_000;
function liveIds(): Record<string, string> {
  try {
    localStorage.removeItem("sokki_live"); // the one-entry form before
    const l = JSON.parse(localStorage.getItem(LIVE_KEY) ?? "{}") as unknown;
    if (!l || typeof l !== "object") return {};
    const now = Date.now();
    return Object.fromEntries(
      Object.entries(l as Record<string, string>).filter(
        ([at]) => now - Number(at) < LIVE_KEEP_MS,
      ),
    );
  } catch {
    return {};
  }
}
function setLive(at: Date, id: string | null) {
  const l = liveIds();
  if (id) l[+at] = id;
  else delete l[+at];
  try {
    localStorage.setItem(LIVE_KEY, JSON.stringify(l));
  } catch {
    /* full: the rest of the recording goes whole after the stop */
  }
}
/** iPhone: the app's recording outlives the page; a reloaded page sends on
 * into the live meeting it had (the Mac keeps what it has from `offset`
 * 0), instead of opening a second one that the first then waits beside.
 * Keyed by start time, so a left-over recording and a new one never take
 * each other's entry. */
function sameLive(at: Date): string | null {
  return liveIds()[+at] ?? null;
}

/** Ends a meeting sent while it recorded: sends what the Mac doesn't have
 * yet (from the byte it reports), until it has all of `audio` and starts
 * the note. Returns the Mac's meeting id. */
async function finishLive(id: string, audio: Blob): Promise<string> {
  // Piece by piece, as long as the Mac takes more each round. The piece
  // grows to what the link carries in ~6 s: small on the relay (the 12 s
  // limit), big on a fast link (the Mac takes 120 pieces a minute).
  let last = -1;
  let piece = LIVE_PART;
  for (let stuck = 0; stuck < 5;) {
    const { have } = await link.liveEnd(id, audio.size);
    if (have >= audio.size) return id;
    stuck = have > last ? 0 : stuck + 1;
    last = have;
    const t0 = performance.now();
    const part = audio.slice(have, have + piece);
    await link.livePart(id, have, part);
    const perMs = part.size / Math.max(1, performance.now() - t0);
    piece = Math.min(
      LIVE_PART_MAX,
      Math.max(LIVE_PART, Math.floor(perMs * 6000)),
    );
  }
  throw new Error("The Mac didn't take the end of the recording.");
}

/** The note is on screen, so "Note ready" isn't needed (and is taken
 * back). Not while the app is out of sight: Android also runs the page's
 * checks when it wakes the app for NoteJob, and the notification must stay. */
function seenIfShown(remoteId: string) {
  if (document.visibilityState === "visible") notes()?.seen(remoteId);
}
/** While the app is open: the Mac's progress every few seconds, and an
 * unsent recording tried again every minute. */
const POLL_MS = 4000;
/** While recording with a Mac: the new audio goes over this often. */
const LIVE_EVERY_MS = 5000;
/** The most one live call sends: fits the 12 s limit (LIVE_TIMEOUT in
 * src-tauri/src/link.rs) at the relay's ~5 KB/s, and still outruns the
 * recording (32 kbit/s, 20 KB a round). */
const LIVE_PART = 48 * 1024;
/** finishLive's largest piece (the Mac takes up to 64 MB). */
const LIVE_PART_MAX = 8 * 1024 * 1024;
const RESEND_MS = 60_000;
import { Format, scan } from "@tauri-apps/plugin-barcode-scanner";
import { openUrl } from "@tauri-apps/plugin-opener";
import { inviteMailto } from "../../shared/invite";
import {
  type Recording,
  deleteAudio,
  getAudio,
  loadList,
  putAudio,
  saveList,
} from "./storage";

type View =
  | { name: "list" }
  | { name: "setup"; link?: number }
  | { name: "detail"; id: string }
  | { name: "licenses" }
  | { name: "journal" };

function clock(s: number) {
  const m = Math.floor(s / 60);
  return `${m}:${String(Math.floor(s % 60)).padStart(2, "0")}`;
}

/** "24.11. · 15:20" on a German phone, "11/24 · 2:45 AM" on a US one: the
 * phone's language, and its own 12/24-hour setting (like the Mac's list). */
function when(iso: string) {
  const d = new Date(iso);
  let h24: boolean | undefined;
  try {
    h24 = screen()?.uses24Hour?.();
  } catch {
    h24 = undefined;
  }
  const date = d.toLocaleDateString(undefined, {
    day: "numeric",
    month: "numeric",
  });
  const time = d.toLocaleTimeString(undefined, {
    hour: "numeric",
    minute: "2-digit",
    ...(h24 === undefined ? {} : { hour12: !h24 }),
  });
  return `${date} · ${time}`;
}

const STAGE: Record<string, string> = {
  waiting: "Waiting on the Mac…",
  diarizing: "Finding speakers…",
  transcribing: "Transcribing…",
  summarizing: "Writing summary…",
  writing: "Saving note…",
};

/** Without a Mac a recording waits on the phone: meetings are never
 * transcribed on the phone, it costs too much battery (Robin, 26.11.2026;
 * 30 minutes took 12.6 minutes and ~7 % battery on a Pixel 7,
 * docs/research/android-phone-transcript-2026-11.md). */
function stateLine(r: Recording, paired: boolean) {
  switch (r.state) {
    case "waiting":
      if (!paired) return "Connect your Mac for a transcript";
      return r.error ? "Not sent: Mac not reachable" : "Not sent yet";
    case "uploading":
      return "Sending to the Mac…";
    case "processing": {
      const stage = STAGE[r.stage ?? ""] ?? "Processing on the Mac…";
      return r.progress != null
        ? `${stage} ${Math.round(r.progress * 100)} %`
        : stage;
    }
    case "done":
      return "Ready";
    case "failed":
      return r.error ?? "Failed";
  }
}

/** The Mac's summary (Markdown) as plain text for pasting and sharing,
 * like NoteCheck.plain: "## Tasks" → "Tasks", "- [ ] x" → "☐ x",
 * "- x" → "• x", no "**". */
function plain(md: string) {
  return md
    .split("\n")
    .map((raw) => {
      const l = raw.trimEnd().split("**").join("");
      if (l.startsWith("## ")) return l.slice(3);
      if (l.startsWith("- [ ] ")) return `☐ ${l.slice(6)}`;
      if (l.startsWith("- [x] ")) return `☑ ${l.slice(6)}`;
      if (l.startsWith("- ")) return `• ${l.slice(2)}`;
      return l;
    })
    .join("\n")
    .trim();
}

/** "**bold**" → <strong>. */
function inline(text: string) {
  return text
    .split(/(\*\*[^*]+\*\*)/g)
    .filter(Boolean)
    .map((p, i) =>
      p.startsWith("**") && p.endsWith("**") ? (
        <strong key={i}>{p.slice(2, -2)}</strong>
      ) : (
        <span key={i}>{p}</span>
      ),
    );
}

function Summary({ md }: { md: string }) {
  return (
    <div className="summary">
      {md.split("\n").map((raw, i) => {
        const line = raw.trimEnd();
        if (!line.trim()) return null;
        if (line.startsWith("## ")) return <h3 key={i}>{line.slice(3)}</h3>;
        const task = line.match(/^- \[( |x)\] (.*)$/);
        if (task)
          return (
            <p key={i} className="task">
              <span className={`box ${task[1] === "x" ? "on" : ""}`} />
              <span>{inline(task[2])}</span>
            </p>
          );
        if (line.startsWith("- "))
          return (
            <p key={i} className="bullet">
              <span className="dot">•</span>
              <span>{inline(line.slice(2))}</span>
            </p>
          );
        return <p key={i}>{inline(line)}</p>;
      })}
    </div>
  );
}

export default function App() {
  const [view, setView] = useState<View>({ name: "list" });
  const [mode, setMode] = useState<"meeting" | "dictate">(() =>
    localStorage.getItem("verbatim.mode") === "dictate" ? "dictate" : "meeting",
  );
  const switchMode = (m: "meeting" | "dictate") => {
    setMode(m);
    try {
      localStorage.setItem("verbatim.mode", m);
    } catch {
      /* ignore */
    }
  };
  const [pairing, setPairing] = useState<link.Pairing | null>(null);
  const [pairingKnown, setPairingKnown] = useState(false);
  useEffect(() => {
    // A pairing link (sokki.org/p#… or sokki://pair#…) opens the scan page.
    // Its code is never used: a link can come from anyone, only a code
    // scanned from the Mac's own screen pairs (security review 26.11.).
    // `link`: the time it opened, so tapping it again shows the page again.
    const fromLink = () => {
      const t = links()?.takeTicket();
      if (t) setView({ name: "setup", link: Date.now() });
      return !!t;
    };
    (window as unknown as { __sokkiPairLink: unknown }).__sokkiPairLink =
      fromLink;
    const opened = fromLink();
    void link.pairing().then((p) => {
      setPairing(p);
      setPairingKnown(true);
      // Without a Mac the app starts on Dictate (the keyboard works on its
      // own); pairing is under "Mac" at the top.
      let chosen: string | null = null;
      try {
        chosen = localStorage.getItem("verbatim.mode");
      } catch {
        /* ignore */
      }
      if (!opened && !openedToRecord.current && !p && chosen === null)
        setMode("dictate");
    });
  }, []);
  const pairingRef = useRef<link.Pairing | null>(null);
  useEffect(() => {
    pairingRef.current = pairing;
  });
  const [list, setList] = useState<Recording[]>(loadList);
  const [recording, setRecording] = useState(false);
  const [elapsed, setElapsed] = useState(0);
  const [silenced, setSilenced] = useState(false);
  const [micError, setMicError] = useState<string | null>(null);
  const recorder = useRef<MediaRecorder | NativeRecorder | null>(null);
  const starting = useRef(false);
  /** Stop came while a start was still opening the microphone. */
  const stopAsked = useRef(false);
  const openedToRecord = useRef(false);
  const started = useRef<Date | null>(null);
  const listRef = useRef(list);

  const update = useCallback((localId: string, patch: Partial<Recording>) => {
    const next = listRef.current.map((r) =>
      r.localId === localId ? { ...r, ...patch } : r,
    );
    listRef.current = next;
    setList(next);
    saveList(next);
  }, []);

  const sending = useRef(new Set<string>());
  const send = useCallback(
    async (r: Recording): Promise<boolean> => {
      if (sending.current.has(r.localId)) return false;
      sending.current.add(r.localId);
      try {
        const audio = await getAudio(r.localId);
        if (!audio) {
          update(r.localId, { state: "failed", error: "The audio is gone." });
          return false;
        }
        update(r.localId, { state: "uploading", error: null });
        try {
          let id: string | null = null;
          if (r.liveId) {
            try {
              id = await finishLive(r.liveId, audio);
            } catch (e) {
              // The link failed: wait and retry. The Mac refused (lost the
              // meeting, or a cap): the recording goes whole.
              if (link.linkFailed(e)) throw e;
              update(r.localId, { liveId: null });
            }
          }
          id ??= await link.upload(audio, new Date(r.startedAt));
          update(r.localId, {
            state: "processing",
            remoteId: id,
            stage: "waiting",
          });
          await deleteAudio(r.localId);
          // "Note ready" also while Sokki is closed; Android asks once.
          notes()?.watch(id);
          notes()?.askPermission();
          return true;
        } catch (e) {
          update(r.localId, { state: "waiting", error: String(e) });
          return false;
        }
      } finally {
        sending.current.delete(r.localId);
      }
    },
    [update],
  );

  /** A finished recording: keep it on the phone, then send it to the Mac
   * (without a Mac it waits until one is connected). */
  /** Start times being kept right now (two add() calls for one recording). */
  const adding = useRef(new Map<string, Promise<string>>());
  const add = useCallback(
    async (
      audio: Blob,
      startedAt: Date,
      durationS: number,
      /** Pending: a liveStart still under way decides it; the recording
       * shows and is kept at once, and is sent once that is known. */
      liveId: string | null | Promise<string | null> = null,
    ) => {
      // The same recording again (iPhone: the page ended between keeping it
      // and telling the app, so its file came back as a left-over).
      const key = startedAt.toISOString();
      const have = listRef.current.find((x) => x.startedAt === key);
      if (have) return have.localId;
      // Under way for this start time: the caller waits for that one, so it
      // never tells the app to delete its file before the audio is kept.
      const pending = adding.current.get(key);
      if (pending) return pending;
      let done: (id: string) => void = () => {};
      let fail: (e: unknown) => void = () => {};
      const kept = new Promise<string>((res, rej) => {
        done = res;
        fail = rej;
      });
      kept.catch(() => {}); // the first caller gets the error itself
      adding.current.set(key, kept);
      const r: Recording = {
        localId: `${Date.now()}`,
        startedAt: startedAt.toISOString(),
        durationS,
        remoteId: null,
        liveId: typeof liveId === "string" ? liveId : null,
        state: "waiting",
        stage: null,
        error: null,
        title: null,
        summary: null,
        transcript: null,
      };
      try {
        await putAudio(r.localId, audio);
        const next = [r, ...listRef.current];
        listRef.current = next;
        setList(next);
        saveList(next);
        done(r.localId);
      } catch (e) {
        fail(e);
        throw e;
      } finally {
        adding.current.delete(key);
      }
      if (liveId instanceof Promise) {
        // Nothing sends it meanwhile (refresh's resend either).
        sending.current.add(r.localId);
        void liveId
          .catch(() => null)
          .then((id) => {
            sending.current.delete(r.localId);
            if (id) update(r.localId, { liveId: id });
            const now = listRef.current.find((x) => x.localId === r.localId);
            if (now && pairingRef.current) void send(now);
          });
      } else if (pairingRef.current) void send(r);
      return r.localId;
    },
    [send, update],
  );

  /** Fetches the Mac's progress and finished notes, and with `resend`
   * sends what is unsent. Runs by itself while the app is open (no "Check
   * again"): every few seconds while the Mac works, every minute while a
   * recording waits, and whenever the app comes to the front. */
  const busy = useRef(false);
  const refresh = useCallback(
    async (resend: boolean) => {
      if (busy.current || !pairingRef.current) return;
      busy.current = true;
      try {
        for (const r of listRef.current) {
          if (r.state === "waiting" || r.state === "uploading") {
            if (resend) await send(r);
          } else if (r.state === "processing" && r.remoteId) {
            try {
              const s = await link.status(r.remoteId);
              if (s.status === "done") {
                update(r.localId, {
                  state: "done",
                  title: s.title,
                  summary: s.summary,
                  transcript: s.transcript,
                  stage: null,
                  progress: null,
                });
                seenIfShown(r.remoteId);
              } else if (s.status === "failed") {
                update(r.localId, { state: "failed", error: s.error });
                seenIfShown(r.remoteId);
              } else {
                update(r.localId, { stage: s.stage, progress: s.progress });
              }
            } catch {
              /* The Mac isn't reachable right now: the next round asks again. */
            }
          }
        }
      } finally {
        busy.current = false;
      }
    },
    [send, update],
  );
  const working = list.some((r) => r.state === "processing");
  const unsent = list.some((r) => r.state === "waiting");
  useEffect(() => {
    if (!pairing) return;
    void refresh(true);
    const onShow = () => {
      if (document.visibilityState !== "visible") return;
      // Notes fetched while the app was out of sight: now they're seen.
      for (const r of listRef.current)
        if (r.remoteId && (r.state === "done" || r.state === "failed"))
          notes()?.seen(r.remoteId);
      void refresh(true);
    };
    document.addEventListener("visibilitychange", onShow);
    return () => document.removeEventListener("visibilitychange", onShow);
  }, [pairing, refresh]);
  useEffect(() => {
    if (!pairing || !working) return;
    const t = setInterval(() => void refresh(false), POLL_MS);
    return () => clearInterval(t);
  }, [pairing, working, refresh]);
  useEffect(() => {
    if (!pairing || !unsent) return;
    const t = setInterval(() => void refresh(true), RESEND_MS);
    return () => clearInterval(t);
  }, [pairing, unsent, refresh]);

  // For automated tests: add a recording without the microphone.
  useEffect(() => {
    (window as unknown as { __verbatim: unknown }).__verbatim = {
      add: (b64: string, type: string, durationS: number) => {
        const bytes = Uint8Array.from(atob(b64), (c) => c.charCodeAt(0));
        return add(new Blob([bytes], { type }), new Date(), durationS);
      },
      list: () => listRef.current,
      // Records a file as if it were the microphone, in real time, and
      // stops at its end: the whole recording path, live sending included.
      recordFile: async (b64: string) => {
        const bytes = Uint8Array.from(atob(b64), (c) => c.charCodeAt(0));
        const ctx = new AudioContext();
        const buffer = await ctx.decodeAudioData(bytes.buffer);
        const src = ctx.createBufferSource();
        src.buffer = buffer;
        const dest = ctx.createMediaStreamDestination();
        src.connect(dest);
        src.onended = () => {
          controls.current.stop();
          void ctx.close();
        };
        await controls.current.start(dest.stream);
        src.start();
        return buffer.duration;
      },
      checkAgain: () => refresh(true),
      pair: (ticket: string) =>
        link.pair(ticket).then((p) => (setPairing(p), p)),
    };
  }, [add, refresh]);

  useEffect(() => {
    if (!recording) return;
    screen()?.keepOn(true);
    return () => screen()?.keepOn(false);
  }, [recording]);

  useEffect(() => {
    if (!recording) return;
    const t = setInterval(() => {
      if (started.current)
        setElapsed((Date.now() - started.current.getTime()) / 1000);
      setSilenced(tile()?.silenced?.() ?? false);
    }, 250);
    return () => {
      clearInterval(t);
      setSilenced(false);
    };
  }, [recording]);

  /** The live state of the recording under way (Live, above). */
  const live = useRef<Live | null>(null);
  const pumpLive = useCallback(async () => {
    const l = live.current;
    if (!l || l.off || l.run) return;
    const run = (async () => {
      try {
        if (!l.id) {
          // Started at the first round, and again while the link fails.
          l.id = await link.liveStart(l.started, l.mime);
          // iPhone: a page iOS reloads mid-meeting goes on with this one.
          // Not after the stop: onstop already cleared the entry.
          if (l.native && live.current === l) setLive(l.started, l.id);
          return;
        }
        const all = new Blob(l.chunks, { type: l.mime });
        // At most LIVE_PART per round: after a reload the page sends from
        // byte 0 again, and all of it at once wouldn't fit the time limit.
        if (all.size > l.sent)
          l.sent = await link.livePart(
            l.id,
            l.sent,
            all.slice(l.sent, l.sent + LIVE_PART),
          );
      } catch (e) {
        // The link failed: next round again (from what the Mac has). The
        // Mac refused (an older Mac) or lost the meeting: sent whole after
        // the stop.
        if (!link.linkFailed(e)) l.off = true;
      }
    })();
    // Set after: a round with nothing to send ends before this line.
    l.run = run;
    void run.finally(() => {
      if (l.run === run) l.run = null;
    });
    await run;
  }, []);
  useEffect(() => {
    if (!recording) return;
    const t = setInterval(() => void pumpLive(), LIVE_EVERY_MS);
    return () => clearInterval(t);
  }, [recording, pumpLive]);

  /** The recording under way, to send live once a Mac is known (the pairing
   * can load after an iPhone page rejoins the app's recording). */
  const current = useRef<Current | null>(null);
  const goLive = useCallback(() => {
    const c = current.current;
    if (!c || c.live || !pairingRef.current) return;
    c.live = {
      id: c.native ? sameLive(c.started) : null,
      started: c.started,
      native: c.native,
      off: false,
      run: null,
      sent: 0,
      chunks: c.chunks,
      mime: c.mime,
    };
    live.current = c.live;
    void pumpLive();
  }, [pumpLive]);
  useEffect(() => {
    if (recording && pairing) goLive();
  }, [recording, pairing, goLive]);

  /** `from`: a stream instead of the microphone (tests: a file played in
   * real time, `__verbatim.recordFile`). */
  const start = async (from?: MediaStream) => {
    if (recorder.current || starting.current) return;
    starting.current = true;
    stopAsked.current = false;
    setMicError(null);
    try {
      // iPhone: the app records, not the page (tests still bring a stream).
      const native = isIos() && !from ? await NativeRecorder.open() : null;
      const stream = native
        ? null
        : (from ??
          (await navigator.mediaDevices.getUserMedia({ audio: true })));
      const type = MediaRecorder.isTypeSupported("audio/webm;codecs=opus")
        ? "audio/webm;codecs=opus"
        : "";
      // 32 kbit/s Opus: plenty for speech (the transcript measurement used
      // it), and a quarter of the browser's default, so the audio keeps up
      // with the link while it's sent live (the emulator's relay managed
      // ~5 KB/s; 128 kbit/s needs 16).
      const rec =
        native ??
        new MediaRecorder(stream!, {
          ...(type ? { mimeType: type } : {}),
          audioBitsPerSecond: 32_000,
        });
      const chunks: Blob[] = [];
      rec.ondataavailable = (e: { data: Blob }) =>
        e.data.size && chunks.push(e.data);
      // This recording's own state: its stop may end after the next one
      // started, and must not read or clear that one's.
      const at = native?.startedAt ?? new Date();
      const mine: Current = {
        started: at,
        chunks,
        mime: rec.mimeType,
        native: !!native,
        live: null,
      };
      rec.onstop = async () => {
        try {
          stream?.getTracks().forEach((tr) => tr.stop());
          const dur = (Date.now() - at.getTime()) / 1000;
          const l = mine.live;
          if (live.current === l) live.current = null;
          if (current.current === mine) current.current = null;
          // A liveStart under way decides where the rest goes (add waits
          // for it, the list doesn't); a livePart under way doesn't matter
          // (finishLive sends from what the Mac has).
          const liveId =
            !l || l.off
              ? null
              : (l.id ??
                (l.run
                  ? l.run.then(() => (l.id && !l.off ? l.id : null))
                  : null));
          // iPhone: a stop whose reads failed keeps nothing here; the app's
          // file comes back whole as a left-over, with this live meeting.
          if (native && !native.isComplete) {
            window.setTimeout(() => takeLeft.current(), 2000);
            return;
          }
          await add(new Blob(chunks, { type: rec.mimeType }), at, dur, liveId);
          if (native) setLive(at, null);
          native?.saved();
          // A left-over that didn't come back while this one recorded.
          if (native) takeLeft.current();
        } catch (e) {
          // Not kept (storage full): on iPhone the app's file stays.
          console.warn("the recording was not kept", e);
        }
      };
      started.current = at;
      current.current = mine;
      setElapsed(0);
      rec.start(1000);
      goLive();
      recorder.current = rec;
      setRecording(true);
      // Stop tapped while it opened (on iPhone that can take a moment).
      if (stopAsked.current) stop();
    } catch (e) {
      setMicError(`Microphone not available: ${(e as Error).message}`);
    } finally {
      starting.current = false;
    }
  };

  const stop = () => {
    if (starting.current) stopAsked.current = true;
    recorder.current?.stop();
    recorder.current = null;
    setRecording(false);
  };

  // The tile: window.__sokkiRecord() starts a recording the tile asked for
  // (when Sokki opens, or from MainActivity if it's already open);
  // window.__sokkiRecord("stop") stops one.
  const controls = useRef({ start, stop });
  useEffect(() => {
    controls.current = { start, stop };
  });
  useEffect(() => {
    const record = (cmd?: "stop") => {
      if (cmd === "stop") return controls.current.stop();
      if (!tile()?.takeStart()) return;
      openedToRecord.current = true;
      setView({ name: "list" });
      setMode("meeting");
      void controls.current.start();
    };
    (window as unknown as { __sokkiRecord: unknown }).__sokkiRecord = record;
    record();
    // iPhone: iOS ended this page, but not the app and its recording. The
    // state comes fresh from the app a moment after the page starts (ios.ts).
    let joined = false;
    const rejoin = () => {
      if (joined || !iosState()?.recording) return;
      joined = true;
      openedToRecord.current = true;
      setMode("meeting");
      void controls.current.start();
    };
    rejoin();
    window.addEventListener("sokki-ios-loaded", rejoin);
    return () => window.removeEventListener("sokki-ios-loaded", rejoin);
  }, []);
  // iPhone: recordings the app kept when it ended in the middle.
  // Again after a stop whose reads failed (its file is left over now).
  const takeLeft = useRef(() => {});
  useEffect(() => {
    takeLeft.current = () =>
      void leftRecordings(
        (audio, at, seconds, l) =>
          add(audio, at, seconds, l).then(() => setLive(at, null)),
        sameLive,
      );
  }, [add]);
  const askedForLeft = useRef(false);
  useEffect(() => {
    if (askedForLeft.current) return;
    askedForLeft.current = true;
    takeLeft.current();
    // And whenever the app comes back: a stop's left-over, or one the app
    // skipped because another recording was opening.
    const back = () => {
      if (document.visibilityState === "visible") takeLeft.current();
    };
    document.addEventListener("visibilitychange", back);
    return () => document.removeEventListener("visibilitychange", back);
  }, [add]);
  useEffect(() => {
    tile()?.recording(recording);
  }, [recording]);
  // The first time the Meeting tab shows (after the Mac setup, if that comes
  // first), offer the tile: Android lets no app add it by itself.
  const onMeetingTab =
    pairingKnown && view.name === "list" && mode === "meeting";
  useEffect(() => {
    if (onMeetingTab) tile()?.offerTile?.();
  }, [onMeetingTab]);

  if (view.name === "setup") {
    return (
      <Setup
        key={view.link ? `link@${view.link}` : "setup"}
        initial={pairing}
        fromLink={!!view.link}
        onDone={(p) => {
          setPairing(p);
          // Recordings made before the Mac was connected go to it now.
          pairingRef.current = p;
          setView({ name: "list" });
        }}
        onUnpair={async () => {
          await link.unpair();
          setPairing(null);
        }}
        onCancel={() => {
          try {
            localStorage.setItem("sokki.setupSkipped", "1");
          } catch {
            /* ignore */
          }
          setView({ name: "list" });
        }}
      />
    );
  }

  if (view.name === "licenses") {
    return <LicensesView onBack={() => setView({ name: "list" })} />;
  }

  if (view.name === "journal") {
    return (
      <JournalView pairing={pairing} onBack={() => setView({ name: "list" })} />
    );
  }

  if (view.name === "detail") {
    const r = list.find((x) => x.localId === view.id);
    if (!r) return null;
    return (
      <Detail
        r={r}
        paired={!!pairing}
        onConnect={() => setView({ name: "setup" })}
        onBack={() => setView({ name: "list" })}
        onDelete={async () => {
          await deleteAudio(r.localId);
          const next = listRef.current.filter((x) => x.localId !== r.localId);
          listRef.current = next;
          setList(next);
          saveList(next);
          setView({ name: "list" });
        }}
      />
    );
  }

  return (
    <main className="page">
      <header className="top">
        <Logo />
        <button className="link" onClick={() => setView({ name: "setup" })}>
          Mac
        </button>
      </header>

      <div className="tabs" role="tablist">
        {(["meeting", "dictate"] as const).map((m) => (
          <button
            key={m}
            role="tab"
            aria-selected={mode === m}
            className={mode === m ? "on" : ""}
            onClick={() => switchMode(m)}
          >
            {m === "meeting" ? "Meeting" : "Dictate"}
          </button>
        ))}
      </div>

      <GetComputerCard paired={!!pairing} recorded={list.length > 0} />

      {mode === "dictate" ? (
        <>
          <KeyboardSetup />
          <DictateView />
          {journalAvailable() && (
            <button
              className="link dev-link"
              onClick={() => setView({ name: "journal" })}
            >
              Developer: Keep what I write
            </button>
          )}
        </>
      ) : (
        <>
          <section className="recorder">
            <button
              className={`rec ${recording ? "on" : ""}`}
              onClick={recording ? stop : () => void start()}
              aria-label={recording ? "Stop recording" : "Start recording"}
            >
              <span className="rec-inner" />
            </button>
            <p className="rec-label">
              {recording ? clock(elapsed) : "Tap to record a meeting"}
            </p>
            {recording && silenced && (
              <p className="error">
                {isIos() ? "iOS" : "Android"} mutes the microphone during calls:
                this part stays silent
              </p>
            )}
            {micError && <p className="error">{micError}</p>}
            <p className="hint">Tell everyone you are recording.</p>
            {pairingKnown && !pairing && (
              <p className="hint">
                The transcript comes from Sokki on your Mac.{" "}
                <button
                  className="link inline"
                  onClick={() => setView({ name: "setup" })}
                >
                  Connect your Mac
                </button>
              </p>
            )}
          </section>

          <section className="list">
            {list.length === 0 && (
              <p className="empty">
                {pairing
                  ? "Your recordings appear here. The Mac turns each one into a note with a summary."
                  : "Your recordings appear here. Connect Sokki on your Mac for a transcript, with speakers and a summary."}
              </p>
            )}
            {list.map((r) => (
              <button
                key={r.localId}
                className="item"
                onClick={() => setView({ name: "detail", id: r.localId })}
              >
                <span className="item-title">
                  {r.title ?? when(r.startedAt)}
                </span>
                <span className={`item-state s-${r.state}`}>
                  {clock(r.durationS)} · {stateLine(r, !!pairing)}
                </span>
                {r.state === "processing" && r.progress != null && (
                  <span className="bar" aria-hidden="true">
                    <i style={{ width: `${Math.round(r.progress * 100)}%` }} />
                  </span>
                )}
                {r.state === "processing" && (
                  <span className="item-state">
                    We'll let you know when it's ready.
                  </span>
                )}
              </button>
            ))}
          </section>
        </>
      )}
      {isIos() && (
        <button
          className="link dev-link"
          onClick={() => setView({ name: "licenses" })}
        >
          Licenses
        </button>
      )}
    </main>
  );
}

function Logo() {
  const bars: [number, number, number][] = [
    [5, 10, 22],
    [13, 16, 22],
    [21, 22, 22],
    [29.5, 28, 26],
    [38, 22, 22],
    [46, 16, 22],
    [54, 10, 22],
  ];
  return (
    <span className="logo">
      <svg width="22" height="22" viewBox="0 0 64 64" aria-hidden="true">
        {bars.map(([x, y, h], i) => (
          <rect
            key={x}
            x={x}
            y={y}
            width={5}
            height={h}
            rx={2.5}
            fill={i === 3 ? "var(--accent)" : "currentColor"}
          />
        ))}
      </svg>
      Sokki
    </span>
  );
}

function Setup({
  initial,
  fromLink,
  onDone,
  onUnpair,
  onCancel,
}: {
  initial: link.Pairing | null;
  fromLink?: boolean;
  onDone: (p: link.Pairing) => void;
  onUnpair: () => Promise<void>;
  onCancel?: () => void;
}) {
  const [state, setState] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  // A scanned code that would replace the paired Mac, waiting for "Replace".
  const [replacing, setReplacing] = useState<string | null>(null);

  const connect = async (t: string) => {
    setBusy(true);
    setState("Connecting to your Mac…");
    try {
      // Replacing another Mac was asked about first (`replacing`).
      const p = await link.pair(t, true);
      setState(`Connected to ${p.name}.`);
      setReplacing(null);
      onDone(p);
    } catch (e) {
      setState(String(e));
    } finally {
      setBusy(false);
    }
  };
  // Only a code scanned from the Mac's screen pairs: whoever scans it
  // stands in front of that Mac. Links and pasted codes never pair
  // (security review 26.11., Robin picked "scan only" on 1.12.).
  const scanned = (content: string) => {
    const t = ticketOf(content);
    const parts = ticketParts(t);
    if (!parts) {
      setState("That isn't a Sokki code. Scan the code shown on the Mac.");
      return;
    }
    setState(null);
    if (initial && initial.mac !== parts.mac) setReplacing(t);
    else void connect(t);
  };
  const scanCode = async () => {
    setState(null);
    try {
      const r = await scan({ formats: [Format.QRCode] });
      scanned(r.content);
    } catch (e) {
      setState(`Scanning didn't work: ${String(e)}`);
    }
  };
  // For automated tests: what the camera would read (the emulator has none).
  useEffect(() => {
    (window as unknown as { __sokkiScanned: unknown }).__sokkiScanned = scanned;
  });

  if (replacing && initial) {
    const keep = () => {
      setReplacing(null);
      setState(null);
    };
    return (
      <main className="page" data-testid="pair-replace">
        <header className="top">
          <Logo />
          <button className="link" onClick={keep} disabled={busy}>
            Cancel
          </button>
        </header>
        <h1>Replace {initial.name}?</h1>
        <p className="muted">
          You scanned the code of another Mac. New recordings and dictation will
          go there.
        </p>
        <p className="pair-warn">
          {initial.name} stops getting recordings from this phone.
        </p>
        <div className="grow" />
        <button
          className="primary"
          data-testid="pair-replace-yes"
          onClick={() => void connect(replacing)}
          disabled={busy}
        >
          {busy ? "Connecting…" : "Replace"}
        </button>
        <button
          className="secondary"
          data-testid="pair-replace-keep"
          onClick={keep}
          disabled={busy}
        >
          Keep {initial.name}
        </button>
        {state && <p className="muted">{state}</p>}
      </main>
    );
  }
  return (
    <main
      className="page"
      data-testid={fromLink ? "pair-from-link" : "pair-setup"}
    >
      <header className="top">
        <Logo />
        {onCancel && (
          <button className="link" onClick={onCancel}>
            {fromLink ? "Cancel" : initial ? "Done" : "Skip"}
          </button>
        )}
      </header>
      <h1>{fromLink ? "Scan the code on your Mac" : "Connect to your Mac"}</h1>
      {fromLink && (
        <p className="muted">
          For your safety, Sokki connects only to a code you scan from your own
          Mac's screen, not from a link.
        </p>
      )}
      {initial && !fromLink && (
        <p className="muted">
          Paired with {initial.name}.{" "}
          <button className="link danger" onClick={() => void onUnpair()}>
            Unpair
          </button>
        </p>
      )}
      <p className="muted">
        On the Mac: Sokki → Meetings → settings → Phone. Switch it on, then scan
        the code shown there. Phone and Mac can be on different networks; the
        Mac just has to be on when you send.
      </p>
      <button
        className="primary"
        onClick={() => void scanCode()}
        disabled={busy}
      >
        {fromLink ? "Open camera" : "Scan the code"}
      </button>
      {state && <p className="muted">{state}</p>}
      <p className="muted small">
        No Sokki on your Mac yet?{" "}
        <button
          className="link"
          onClick={() =>
            void openUrl(inviteMailto(isIos() ? "iphone" : "android"))
          }
        >
          Email me the setup
        </button>
      </p>
    </main>
  );
}

function Detail({
  r,
  paired,
  onConnect,
  onBack,
  onDelete,
}: {
  r: Recording;
  paired: boolean;
  onConnect: () => void;
  onBack: () => void;
  onDelete: () => void;
}) {
  const [copied, setCopied] = useState<"summary" | "transcript" | null>(null);
  const [showTranscript, setShowTranscript] = useState(false);
  const title = r.title ?? when(r.startedAt);
  const summary = plain(r.summary ?? "");
  const copy = async (what: "summary" | "transcript") => {
    const text =
      what === "summary" ? `${title}\n\n${summary}` : (r.transcript ?? "");
    try {
      // The WebView's own clipboard is refused (no secure context), so
      // Android's clipboard through the bridge.
      const bridge = notes();
      if (bridge?.copy) bridge.copy(text);
      else await navigator.clipboard.writeText(text);
      setCopied(what);
      setTimeout(() => setCopied(null), 1500);
    } catch {
      setShowTranscript(true);
    }
  };
  // The whole note: title, summary, then the transcript.
  const share = () =>
    notes()?.share(
      title,
      [title, summary, r.transcript ? `Transcript\n${r.transcript}` : ""]
        .filter(Boolean)
        .join("\n\n"),
    );
  return (
    <main className="page">
      <header className="top">
        <button className="link" onClick={onBack}>
          ‹ Back
        </button>
        <button className="link danger" onClick={onDelete}>
          Remove
        </button>
      </header>
      <h1>{title}</h1>
      <p className="muted">
        {when(r.startedAt)} · {clock(r.durationS)} · {stateLine(r, paired)}
      </p>
      {r.state === "done" ? (
        <>
          {notes() && (
            <button className="primary" onClick={share}>
              Share
            </button>
          )}
          <div className="row">
            <button className="secondary" onClick={() => void copy("summary")}>
              {copied === "summary" ? "Copied" : "Copy summary"}
            </button>
            <button
              className="secondary"
              onClick={() => void copy("transcript")}
            >
              {copied === "transcript" ? "Copied" : "Copy transcript"}
            </button>
          </div>
          {r.summary ? (
            <Summary md={r.summary} />
          ) : (
            <p className="muted">No summary.</p>
          )}
          <button className="link" onClick={() => setShowTranscript((s) => !s)}>
            {showTranscript ? "Hide transcript" : "Show transcript"}
          </button>
          {showTranscript && <pre className="transcript">{r.transcript}</pre>}
        </>
      ) : (
        <>
          <p className="muted">
            {!paired
              ? "This recording stays on your phone. Connect Sokki on your Mac and it writes the transcript, with speakers and a summary."
              : r.state === "waiting"
                ? "This recording is on your phone. Sokki sends it as soon as the Mac is reachable."
                : "The Mac turns it into a note with a summary. We'll let you know when it's ready."}
          </p>
          {paired && r.error && r.state === "waiting" && (
            <p className="muted small">{r.error}</p>
          )}
          {!paired && (
            <button className="primary" onClick={onConnect}>
              Connect your Mac
            </button>
          )}
        </>
      )}
    </main>
  );
}
