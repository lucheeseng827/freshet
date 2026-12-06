/* The planner, in the browser.
 *
 * One export does the work: `plan(request, priorStateRaw)` — the same JSON funnel
 * every other binding calls, running as WebAssembly in the page. There is no server,
 * no HTTP and no Python; `freshet_wasm_bg.wasm` is about 1.1 MB (359 KB gzipped)
 * because the planner *parses* SQL for lineage and never executes it, so no query
 * engine is shipped.
 *
 * ## Why state is handled as text, and the response is parsed exactly
 *
 * `StateSnapshot.fingerprints` maps a model name to a **u64**. JavaScript numbers are
 * IEEE-754 doubles with 53 bits of integer precision, and a fingerprint routinely
 * exceeds that:
 *
 *     wasm emits    16899773155021735464     (exact)
 *     JSON.parse -> 16899773155021736000     (rounded, and silently)
 *
 * The fingerprints ARE the state: they are what a later plan compares against to
 * decide which models were edited. Parse them into JS numbers and every stored
 * fingerprint differs from the freshly computed one, so every model looks changed and
 * the incremental planner quietly degrades into "rebuild the world, every time" —
 * which looks like conservatism rather than like corruption, and would never be
 * noticed.
 *
 * Two defences, one per direction:
 *
 * - The state never becomes an object on its way back in. It is extracted from the
 *   response as raw text by [`rawField`] and spliced into the next request as raw text
 *   by [`withRawField`], so the bytes the planner wrote are the bytes it reads. This is
 *   the same instinct `dagron-state`'s wire.rs records — "the snapshot is carried
 *   opaquely as raw JSON; dagron has no business interpreting fingerprints".
 *
 * - Everything the page *does* read is parsed by `parseExact` (`json.js`), never by
 *   `JSON.parse`: any integer past 2^53 arrives as an exact BigInt. That covers the
 *   fields that exist today and every u64 the contract adds later, which a per-field
 *   rule could not. Requests are written by `stringifyExact` for the same reason.
 */

import * as glue from "./freshet_wasm.js";
import { parseExact, stringifyExact } from "./json.js";

// ── one instance at a time, and a fresh one after a crash ─────────────────────
//
// A panic in WebAssembly does not unwind (SHORTFALLS.md §4). The module's panic hook
// turns it into a thrown Error carrying the panic's location and message, but the
// instance it came out of is left stopped mid-call: a second panic in it is a bare
// `RuntimeError: unreachable`, its shadow stack and heap as the first one left them.
// So any throw out of the module ends that instance, and `__wbg_reset_state()`
// (wasm-bindgen's `--experimental-reset-state-function`, which `scripts/build.sh`
// passes) replaces it in place: a fresh instance of the module the glue already
// holds, its start function run again, the old one and its memory dropped. Nothing
// is fetched or compiled again, and nothing accumulates however often it happens.
// The planner keeps nothing between calls (state lives in the page, as text), so the
// fresh instance loses nothing.

const WASM_URL = new URL("./freshet_wasm_bg.wasm", import.meta.url);

/** What `ready()` returns: the one load at startup. */
let started = null;
/** Whether that load finished, so a call before it is told so, not taken for a crash. */
let loaded = false;
/** Why the last restart failed, while it has not been retried successfully. */
let unrestarted = null;
let restarts = 0;

/** Load the WebAssembly module. Idempotent; the page awaits it at startup and before
 *  each plan. `source` is the `.wasm`'s URL in the page, or its bytes (or a compiled
 *  `WebAssembly.Module`), as a test under node hands it. A load that fails is tried
 *  again by the next call. */
export function ready(source = WASM_URL) {
  if (!started) {
    started = load(source);
    started.catch(() => {
      started = null;
    });
  }
  return started;
}

async function load(source) {
  await glue.default({ module_or_path: await compile(source) });
  loaded = true;
}

async function compile(source) {
  if (source instanceof WebAssembly.Module) return source;
  if (!(source instanceof URL) && typeof source !== "string") return WebAssembly.compile(source);
  const response = await fetch(source);
  if (!response.ok) throw new Error(`fetching ${source}: HTTP ${response.status}`);
  try {
    return await WebAssembly.compileStreaming(response.clone());
  } catch {
    // Served without `application/wasm`: compile the bytes instead, as the glue would.
    return WebAssembly.compile(await response.arrayBuffer());
  }
}

/** A throw out of the planner: a panic, with where it happened and what it said, or a
 *  trap. By the time the caller sees it, the planner has been restarted (`restarted`)
 *  or could not be, in which case the next call tries again first. */
export class PlannerCrashed extends Error {
  constructor(cause, restartFailure = null) {
    const said = cause instanceof Error ? cause.message : String(cause);
    const what = said.startsWith("the planner panicked")
      ? said
      : `the planner stopped (${cause instanceof Error ? cause.name : "Error"}: ${said})`;
    const after = restartFailure
      ? `It could not be restarted (${restartFailure.message}): reload the page.`
      : "It has been restarted, and nothing was lost: plan again.";
    super(`${what}\n${after}`);
    this.name = "PlannerCrashed";
    this.cause = cause;
    this.restarted = !restartFailure;
  }
}

/** A call refused because the planner crashed earlier and has not been restarted
 *  since: the restart was tried again first, and failed again. */
export class PlannerUnavailable extends Error {
  constructor(why) {
    super(`the planner could not be restarted (${why.message}): reload the page`);
    this.name = "PlannerUnavailable";
    this.cause = why;
    this.restarted = false;
  }
}

/** Replace the instance in place; false, and why kept, when that fails. */
function restart() {
  restarts += 1;
  try {
    glue.__wbg_reset_state();
    unrestarted = null;
  } catch (e) {
    unrestarted = e instanceof Error ? e : new Error(String(e));
  }
  return !unrestarted;
}

/** Call into the instance; replace it if the call throws. */
function guarded(call) {
  if (!loaded) throw new Error("the planner is not loaded yet: await ready() first");
  // A restart that failed is tried again before anything reaches the stopped instance.
  if (unrestarted && !restart()) throw new PlannerUnavailable(unrestarted);
  try {
    return call(glue);
  } catch (e) {
    restart();
    throw new PlannerCrashed(e, unrestarted);
  }
}

/** How many times the planner has been restarted after a crash. */
export function restartCount() {
  return restarts;
}

/** Panic, on purpose, through the same guard a plan goes through. For the restart
 *  test only: nothing in the page calls it. */
export function panicForTest() {
  return guarded((instance) => instance.panic_for_test());
}

/** Run one plan.
 *
 * `request` is a plain object (models, sources, materializations, include_cost,
 * include_queue, and optionally `restate`). `priorStateRaw` is the *text* of a
 * previous response's `next_state`, or null for a cold plan.
 *
 * Returns `{ plan, nextStateRaw, responseText }`: `plan` is parsed exactly (a u64 past
 * 2^53 is a BigInt), `nextStateRaw` is exact text to persist, `responseText` is the
 * untouched output. A refusal is in band, as `plan.error`; a crash throws
 * [`PlannerCrashed`], with the planner already restarted for the next call.
 */
export function plan(request, priorStateRaw = null) {
  let requestText = stringifyExact(request);
  if (priorStateRaw) requestText = withRawField(requestText, "prior_state", priorStateRaw);
  const responseText = guarded((instance) => instance.plan(requestText));
  return {
    plan: parseExact(responseText),
    nextStateRaw: rawField(responseText, "next_state"),
    responseText,
  };
}

// ── raw JSON field surgery ────────────────────────────────────────────────────
// Small on purpose. These two functions are the entire reason the planner's state
// survives a trip through a browser, so they are scanned rather than regexed and are
// tested against nesting, escapes, and keys that appear inside string values.

/** The raw text of a **top-level** field's value, or null if absent.
 *
 *  Scans rather than parses: the value is returned exactly as the producer wrote it,
 *  digits and all. Only depth-1 keys match, so a `"next_state"` nested inside some
 *  other object is not mistaken for the real one. */
export function rawField(json, key) {
  const span = topLevelSpan(json, key);
  return span ? json.slice(span[0], span[1]) : null;
}

/** Return `json` with `key` set to `rawValue`, inserted as text.
 *
 *  Replaces the field if it is already there, appends it if not. `rawValue` is spliced
 *  verbatim — it must be valid JSON, which it is when it came from [`rawField`]. */
export function withRawField(json, key, rawValue) {
  const span = topLevelSpan(json, key);
  if (span) return json.slice(0, span[0]) + rawValue + json.slice(span[1]);

  const close = json.lastIndexOf("}");
  if (close < 0) throw new Error("not a JSON object");
  const body = json.slice(0, close).trim();
  const sep = body.endsWith("{") ? "" : ",";
  return `${body}${sep}"${key}":${rawValue}}`;
}

/** `[start, end)` of the value for a depth-1 `key`, or null.
 *
 *  One pass, tracking string state and nesting depth so that neither a brace inside a
 *  string nor a same-named key one level down can fool it. */
function topLevelSpan(json, key) {
  const needle = `"${key}"`;
  let depth = 0;
  let inString = false;
  let escaped = false;

  for (let i = 0; i < json.length; i++) {
    const c = json[i];

    if (inString) {
      if (escaped) escaped = false;
      else if (c === "\\") escaped = true;
      else if (c === '"') inString = false;
      continue;
    }

    if (c === '"') {
      // A key at depth 1 is the only thing that can match. Confirm it is a key by
      // looking for the colon that must follow the closing quote.
      if (depth === 1 && json.startsWith(needle, i)) {
        const afterKey = i + needle.length;
        const colon = skipSpace(json, afterKey);
        if (json[colon] === ":") {
          const start = skipSpace(json, colon + 1);
          return [start, valueEnd(json, start)];
        }
      }
      inString = true;
      continue;
    }

    if (c === "{" || c === "[") depth++;
    else if (c === "}" || c === "]") depth--;
  }
  return null;
}

/** The index just past the JSON value beginning at `start`. */
function valueEnd(json, start) {
  const first = json[start];

  if (first === '"') {
    let escaped = false;
    for (let i = start + 1; i < json.length; i++) {
      const c = json[i];
      if (escaped) escaped = false;
      else if (c === "\\") escaped = true;
      else if (c === '"') return i + 1;
    }
    throw new Error("unterminated string");
  }

  if (first === "{" || first === "[") {
    let depth = 0;
    let inString = false;
    let escaped = false;
    for (let i = start; i < json.length; i++) {
      const c = json[i];
      if (inString) {
        if (escaped) escaped = false;
        else if (c === "\\") escaped = true;
        else if (c === '"') inString = false;
        continue;
      }
      if (c === '"') inString = true;
      else if (c === "{" || c === "[") depth++;
      else if (c === "}" || c === "]") {
        depth--;
        if (depth === 0) return i + 1;
      }
    }
    throw new Error("unterminated object or array");
  }

  // A number, or one of true / false / null: runs until a structural character.
  let i = start;
  while (i < json.length && !",}]".includes(json[i]) && !/\s/.test(json[i])) i++;
  return i;
}

const skipSpace = (json, i) => {
  while (i < json.length && /\s/.test(json[i])) i++;
  return i;
};
