// VoiceOver evidence for the M0.1 trial window on a disposable macOS session.
//
// Starts VoiceOver through Guidepup, launches the trial window, drives the
// history-to-detail path with keystrokes sent through System Events, and
// writes VoiceOver's own spoken-phrase log.
//
// Usage: node macos-voiceover.mjs <exe> <out-dir>
// Requires @guidepup/guidepup and a session prepared by `@guidepup/setup --ci`.
import { voiceOver } from "@guidepup/guidepup";
import { spawn, execFileSync } from "node:child_process";
import { mkdirSync, writeFileSync, appendFileSync } from "node:fs";
import { join, resolve } from "node:path";

const exe = resolve(process.argv[2]);
const out = resolve(process.argv[3]);
mkdirSync(out, { recursive: true });
const steps = [];
const log = (m) => {
  const line = `[${new Date().toISOString().slice(11, 19)}] ${m}`;
  console.log(line);
  steps.push(line);
  appendFileSync(join(out, "steps.log"), line + "\n");
};
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const osa = (script) => execFileSync("osascript", ["-e", script], { encoding: "utf8" }).trim();

const result = { phrases_after: {}, ax_focus_after: {} };

// The element the macOS accessibility API reports as focused in the app,
// independent of where the VoiceOver cursor is.
const axFocus = (pid) => {
  const script = `
tell application "System Events"
  set p to first process whose unix id is ${pid}
  try
    set f to value of attribute "AXFocusedUIElement" of p
  on error e
    return "no focused element: " & e
  end try
  set out to ""
  repeat with a in {"AXRole", "AXRoleDescription", "AXTitle", "AXDescription", "AXValue", "AXSelected"}
    try
      set out to out & a & "=" & (value of attribute a of f as text) & "; "
    end try
  end repeat
  return out
end tell`;
  try { return osa(script); } catch (e) { return `error: ${e.message.split("\n")[0]}`; }
};
let app;
try {
  await voiceOver.start();
  log("voiceover started");
  app = spawn(exe, [], { stdio: ["ignore", "pipe", "pipe"] });
  await sleep(6000);
  try {
    osa(`tell application "System Events" to set frontmost of (first process whose unix id is ${app.pid}) to true`);
    log("app frontmost");
  } catch (e) {
    log(`frontmost failed: ${e.message.split("\n")[0]}`);
  }
  await sleep(2000);
  const mark = async (label) => {
    await sleep(1500);
    const last = await voiceOver.lastSpokenPhrase().catch((e) => `error: ${e.message}`);
    result.phrases_after[label] = last;
    const ax = app ? axFocus(app.pid) : "no app";
    result.ax_focus_after[label] = ax;
    log(`${label} -> ${JSON.stringify(last)} | AX focus: ${ax.slice(0, 200)}`);
  };
  // Pass A runs as launched. Pass B runs after the window loses and regains
  // key status, which makes GPUI report the view focus state to AccessKit.
  const path = async (p) => {
    await mark(`${p} start`);
    await voiceOver.press("Control+l"); await mark(`${p} ctrl+l`);
    await voiceOver.type("status:404"); await voiceOver.press("Enter"); await mark(`${p} filter enter`);
    await voiceOver.press("Tab"); await mark(`${p} tab`);
    for (const n of [1, 2, 3]) { await voiceOver.press("Down"); await mark(`${p} down ${n}`); }
    await voiceOver.press("Control+Digit2"); await mark(`${p} ctrl+2`);
    await voiceOver.press("Shift+Down"); await mark(`${p} shift+down`);
    await voiceOver.press("Control+c"); await mark(`${p} ctrl+c`);
    result[`${p}_clipboard`] = execFileSync("pbpaste", { encoding: "utf8" }).slice(0, 200);
    log(`${p} clipboard: ${result[`${p}_clipboard`]}`);
    await voiceOver.press("Control+t"); await mark(`${p} ctrl+t`);
    await voiceOver.press("Shift+Tab"); await mark(`${p} shift+tab`);
  };
  await path("A");
  try {
    osa('tell application "Finder" to activate');
    await sleep(2000);
    osa(`tell application "System Events" to set frontmost of (first process whose unix id is ${app.pid}) to true`);
    log("re-activated app window (Finder, then app)");
  } catch (e) {
    log(`re-activation failed: ${e.message.split("\n")[0]}`);
  }
  await sleep(2000);
  await path("B");
  result.spoken_phrase_log = await voiceOver.spokenPhraseLog();
  result.item_text_log = await voiceOver.itemTextLog().catch(() => []);
  log(`spoken phrases: ${result.spoken_phrase_log.length}`);
} catch (e) {
  const chain = [];
  for (let c = e; c; c = c.cause) chain.push(c.stack || String(c));
  log(`error: ${chain.join(" | caused by: ")}`);
  result.error = chain;
} finally {
  try { await voiceOver.stop(); } catch {}
  if (app) app.kill();
  writeFileSync(join(out, "voiceover.json"), JSON.stringify(result, null, 2));
}
