#!/bin/bash
# Dictation through the Sokki keyboard on an Android emulator, with no hands
# and no microphone: the debug build's keyboard "hears" a WAV instead
# (SokkiVoice.testRecording). Proves that the keyboard reaches the Rust speech
# engine over JNI (keyboard_voice.rs) and types what was said.
#
#   scripts/android-keyboard-test.sh <app.apk> <model.gguf> <speech.wav> <word>...
#
# speech.wav: 16 kHz mono 16-bit, made-up text, no one's real voice. Every
# <word> must come out in the text field. Needs adb, bun and one emulator
# (ANDROID_SERIAL picks one). Runs the model: on Robin's Mac only at night,
# and through the queue (build-slot submit --name "keyboard test" -- …).
set -euo pipefail
[[ -n "${SOKKI_TRACE:-}" ]] && set -x
APK="$1" MODEL="$2" WAV="$3"; shift 3
WORDS=("$@")
PKG=org.sokki.app
IME="$PKG/helium314.keyboard.latin.LatinIME"
cd "$(dirname "$0")/.."

adb wait-for-device
adb install -r "$APK" >/dev/null
adb shell pm grant "$PKG" android.permission.RECORD_AUDIO
# The model where the app's Dictate tab puts it (SokkiVoice.modelFile).
adb push "$MODEL" /data/local/tmp/model.gguf >/dev/null
adb shell "run-as $PKG mkdir -p models && run-as $PKG cp /data/local/tmp/model.gguf models/$(basename "$MODEL")"
adb shell rm /data/local/tmp/model.gguf
adb shell mkdir -p "/sdcard/Android/data/$PKG/files"
adb push "$WAV" "/sdcard/Android/data/$PKG/files/sokki_test.wav" >/dev/null
adb shell ime enable "$IME" >/dev/null
adb shell ime set "$IME" >/dev/null

adb shell am start -n "$PKG/dev.verbatim.mobile.MainActivity" >/dev/null
for _ in $(seq 30); do adb shell pidof "$PKG" >/dev/null && break; sleep 1; done
# A text field at the top of the app's page, then a tap into it. The page
# may still load or reload after start (run 10 on 31.12.: the field was
# gone before the tap): put it in until it stays and has the focus.
field() {
  bun scripts/cdp.ts eval '(() => { if (document.readyState !== "complete") return false;
    if (!document.getElementById("kbtest")) { const t = document.createElement("textarea"); t.id = "kbtest";
      t.style.cssText = "position:fixed;top:0;left:0;width:100%;height:140px;z-index:99999;font-size:20px";
      document.body.appendChild(t); }
    return true; })()' 2>/dev/null | grep -q true
}
focused() {
  bun scripts/cdp.ts eval 'document.activeElement?.id === "kbtest"' 2>/dev/null | grep -q true
}
for _ in $(seq 10); do
  sleep 3
  field || continue
  adb shell input tap 300 80
  sleep 3
  focused && break
done
focused || echo "the test field never got the focus" >&2

# The keyboard's mic, at the top right of its strip (SuggestionStripView).
# uiautomator sees only the app's window, not the keyboard's: the place comes
# from the keyboard window's frame.
read -r W H <<<"$(adb shell wm size | sed -n 's/.*: \([0-9]*\)x\([0-9]*\).*/\1 \2/p' | tail -1)"
# The window may span the screen; its touchable part is the keyboard.
IMW="$(adb shell dumpsys window InputMethod)"
grep -E 'touchable region|mFrame=|mGivenContentInsets' <<<"$IMW" | head -5 >&2 || true
TOP="$(sed -n 's/.*touchable region=SkRegion((0,\([0-9]*\),.*/\1/p' <<<"$IMW" | head -1 || true)"
[[ -n "$TOP" && "$TOP" -gt $((H / 3)) ]] ||
  TOP="$(sed -n 's/.*mFrame=\[[0-9]*,\([0-9]*\)\].*/\1/p' <<<"$IMW" | head -1 || true)"
adb shell dumpsys input_method | grep -E 'mCurMethodId|mInputShown' >&2 || true
if [[ -n "$TOP" && "$TOP" -gt $((H / 3)) ]]; then
  Y=$((TOP + H * 3 / 100))
else
  # Neither says where it is (API 34 emulator): where the mic is on the
  # emulator's screen, measured on its screenshot (54 % down, 92.5 % across).
  Y=$((H * 54 / 100))
fi
adb shell run-as "$PKG" ls -la models >&2 || true
adb logcat -c || true
adb shell input tap $((W * 925 / 1000)) "$Y"
# The WAV plays in real time, then the rest is read; on the emulator the
# engine is slower than real time. Wait for the keyboard's own "done".
for _ in $(seq 120); do
  sleep 2
  adb logcat -d -s SokkiVoice:I | grep -q "dictation done" && break
done
sleep 1
adb exec-out screencap -p > keyboard-test.png
adb logcat -d | grep -iE 'SokkiVoice|sokki|mobile_lib|AndroidRuntime' | tail -60 > keyboard-test.log || true
cat keyboard-test.log >&2
TEXT="$(bun scripts/cdp.ts eval 'document.getElementById("kbtest")?.value ?? "(the page was reloaded)"')"
echo "typed: $TEXT"
low="$(tr '[:upper:]' '[:lower:]' <<<"$TEXT")"
missing=0
for w in "${WORDS[@]}"; do
  grep -q -- "$w" <<<"$low" || { echo "missing: $w" >&2; missing=1; }
done
exit $missing
