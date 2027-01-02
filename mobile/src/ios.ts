/** The page's side of the iPhone app. On Android the page talks to
 * `window.Sokki…` objects that MainActivity.kt puts there, and gets answers at
 * once. A Tauri call takes a moment, so here the same objects answer from a
 * copy of the app's state: Rust puts the first one into the page
 * (`window.__sokkiIos`, src-tauri/src/ios.rs), Swift sends each change
 * (`ios/App/Bridge.swift`). */
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

interface State {
  device: string; // "iPhone"
  uses24Hour: boolean;
  /** "on": switched on, but it hasn't run with Full Access yet. */
  keyboard: "off" | "on" | "active";
  micAllowed: boolean;
  keyboardDictations: number;
  /** Words to pick above the keys. */
  suggestions: boolean;
  silenced: boolean;
  recording: boolean;
}

const page = window as unknown as {
  __sokkiIos?: State;
  __sokkiPairLink?: () => void;
  __sokkiRecord?: () => void;
} & Record<string, unknown>;

export const isIos = () => !!page.__sokkiIos;
export const iosState = () => page.__sokkiIos;

const call = <T = void>(name: string, args: Record<string, unknown> = {}) =>
  invoke<T>("ios_call", { name, args });
const tell = (name: string, args?: Record<string, unknown>) =>
  void call(name, args).catch((e) => console.error(name, e));

interface Started {
  id: string;
  startedAt: number;
  error?: string;
}

function bytes(b64: string) {
  return Uint8Array.from(atob(b64), (c) => c.charCodeAt(0));
}

const MIME = "audio/aac";

/** The last recordStop under way: a new start waits for it, or it would join
 * the recording that is being stopped (two calls, two threads, any order). */
let stopping: Promise<unknown> = Promise.resolve();

/** recordStop until it works: a bridge error mustn't leave the microphone
 * on while the page shows it stopped (the next open() waits for this). */
async function stopNative() {
  for (let tries = 1; ; tries++) {
    try {
      return await call("recordStop");
    } catch (e) {
      console.warn("recordStop failed, again", e);
      await new Promise((r) => setTimeout(r, Math.min(5000, 500 * tries)));
    }
  }
}

/** The part of MediaRecorder the page uses, over the app's own recorder
 * (ios/App/MeetingRecorder.swift). That one goes on while the phone is locked;
 * iOS may stop this page meanwhile, which then catches up from the file. */
export class NativeRecorder {
  readonly mimeType = MIME;
  ondataavailable: ((e: { data: Blob }) => void) | null = null;
  onstop: (() => void) | null = null;
  private at = 0;
  private timer = 0;
  private reading: Promise<void> | null = null;
  /** The page has every byte of the file (the stop and its reads worked). */
  private complete = false;

  private constructor(
    private id: string,
    readonly startedAt: Date,
  ) {}

  /** Starts recording, or joins the recording that is running already. */
  static async open() {
    // The last stop first (or this would join its file), but not for long:
    // a stop that keeps failing shows as an error, not as a dead button.
    const wait = await Promise.race([
      stopping.then(
        () => true,
        () => true,
      ),
      new Promise<boolean>((r) => setTimeout(() => r(false), 3000)),
    ]);
    if (!wait) throw new Error("The last recording is still stopping.");
    const r = await call<Started>("recordStart");
    if (r.error) throw new Error(r.error);
    return new NativeRecorder(r.id, new Date(r.startedAt));
  }

  start(everyMs: number) {
    this.timer = window.setInterval(() => void this.read(), everyMs);
  }

  stop() {
    window.clearInterval(this.timer);
    // The next open() waits only for recordStop (recording outranks the
    // rest); this recording's reads and onstop use its own id and offset.
    // Again if the bridge failed: the app must not go on recording while
    // the page shows it stopped (the next open() would join this file).
    const stopped = stopNative();
    stopping = stopped.catch(() => undefined);
    void (async () => {
      try {
        await stopped;
        await this.read();
        // The last seconds may have come after a read that was under way.
        await this.read();
        this.complete = true;
      } catch (e) {
        console.warn("the stop's reads failed; the app keeps the file", e);
      } finally {
        this.onstop?.();
      }
    })();
  }

  /** The page got every byte. If not, the app's file stays and comes back
   * whole as a left-over recording (leftRecordings): the page then keeps
   * nothing of this one, so the Mac never gets the meeting twice. */
  get isComplete() {
    return this.complete;
  }

  /** The page keeps the recording now (storage.ts): the app's file can go. */
  saved() {
    // A stop that went wrong: the app's file may hold more than the page; it
    // stays and comes back as a left-over recording (leftRecordings).
    if (!this.complete) return;
    tell("recordSaved", { id: this.id });
  }

  private read() {
    this.reading ??= (async () => {
      try {
        for (;;) {
          const r = await call<{ data: string; end: boolean }>("recordRead", {
            id: this.id,
            offset: this.at,
          });
          const data = bytes(r.data);
          if (data.length) {
            this.at += data.length;
            this.ondataavailable?.({ data: new Blob([data], { type: MIME }) });
          }
          if (r.end) return;
        }
      } finally {
        this.reading = null;
      }
    })();
    return this.reading;
  }
}

/** Recordings the page never took over, because the app ended first. */
export async function leftRecordings(
  keep: (
    audio: Blob,
    startedAt: Date,
    seconds: number,
    live: string | null,
  ) => Promise<unknown>,
  /** The Mac's live meeting for a recording that started then, if any. */
  liveFor: (startedAt: Date) => string | null,
) {
  if (!isIos()) return;
  let left: { id: string; startedAt: number; seconds: number }[];
  try {
    left = await call("recordLeft");
  } catch (e) {
    console.warn("left-over recordings: next time", e);
    return;
  }
  for (const r of left) {
    // One that can't be kept now (storage full) stays for the next launch;
    // the others still come.
    try {
      const parts: Uint8Array<ArrayBuffer>[] = [];
      for (let at = 0, end = false; !end;) {
        const p = await call<{ data: string; end: boolean }>("recordRead", {
          id: r.id,
          offset: at,
        });
        const data = bytes(p.data);
        parts.push(data);
        at += data.length;
        end = p.end;
      }
      const at = new Date(r.startedAt);
      // The Mac may have most of it live already: it gets the rest there.
      await keep(new Blob(parts, { type: MIME }), at, r.seconds, liveFor(at));
      tell("recordSaved", { id: r.id });
    } catch (e) {
      console.warn("a left-over recording stays for later", e);
    }
  }
}

/** The Dictate tab's microphone; the audio goes from Swift straight to Rust. */
export async function startNativeMic(): Promise<() => Promise<void>> {
  const r = await call<{ error?: string }>("micStart");
  if (r.error) throw new Error(r.error);
  return () => call("micStop");
}

export const keyboard = {
  openSettings: () => tell("openSettings"),
  allowMic: () => tell("allowMic"),
  suggest: (on: boolean) => tell("suggestions", { on }),
};

/** Puts the `window.Sokki…` objects in place, before the page starts. */
export function installIos() {
  const state = page.__sokkiIos;
  if (!state) return;
  const now = () => page.__sokkiIos ?? state;
  let ticket: string | null = null;
  let record = false;

  page.SokkiLinks = {
    takeTicket: () => {
      const t = ticket;
      ticket = null;
      return t;
    },
    share: (text: string) => tell("share", { text }),
    keyboardDictations: () => now().keyboardDictations,
  };
  page.SokkiScreen = {
    keepOn: (on: boolean) => tell("keepOn", { on }),
    uses24Hour: () => now().uses24Hour,
  };
  page.SokkiRecorder = {
    takeStart: () => {
      const r = record;
      record = false;
      return r;
    },
    recording: () => {},
    silenced: () => now().silenced,
  };
  page.SokkiNotes = {
    watch: (id: string) => tell("notesWatch", { id }),
    seen: (id: string) => tell("notesSeen", { id }),
    askPermission: () => tell("notesAsk"),
    share: (title: string, text: string) => tell("share", { title, text }),
    copy: (text: string) => tell("copy", { text }),
  };

  // A pairing link or "Record meeting" that opened the app: the app keeps it
  // until the page asks, as the page may not have been there yet.
  const pending = async () => {
    const p = await call<{ ticket: string | null; record: boolean }>("pending");
    if (p.ticket) {
      ticket = p.ticket;
      page.__sokkiPairLink?.();
    }
    if (p.record) {
      record = true;
      page.__sokkiRecord?.();
    }
  };
  // The state put into the page is the app's at launch; a page iOS reloaded
  // later (a meeting going on meanwhile) asks for today's.
  void call<State>("state").then((s) => {
    if (!s) return;
    page.__sokkiIos = s;
    window.dispatchEvent(new Event("sokki-ios"));
    window.dispatchEvent(new Event("sokki-ios-loaded"));
  });
  type IosEvent = { state?: State; pending?: boolean; micTaken?: boolean };
  void listen<IosEvent>("ios", (e) => {
    // A meeting took the microphone from the Dictate tab (DictateView).
    if (e.payload.micTaken) {
      window.dispatchEvent(new Event("sokki-mic-taken"));
    }
    if (e.payload.state) {
      page.__sokkiIos = e.payload.state;
      window.dispatchEvent(new Event("sokki-ios"));
    }
    if (e.payload.pending) void pending();
  }).then(pending);
}
