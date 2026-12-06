/* A panic is reported and the planner restarted, not a dead tab (SHORTFALLS.md §4).
 *
 * In its own file, so its own process: the crash and the restarts it causes cannot
 * reach the other tests' planner. Each test loads the planner itself (`ready` is
 * idempotent), so each runs alone too, but the first must run before any load.
 * `node --test test/*.test.mjs` — requires `scripts/build.sh` to have run.
 */

import { test } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import { fileURLToPath } from "node:url";

import { ready, plan, panicForTest, restartCount, PlannerCrashed, PlannerUnavailable } from "../assets/planner.js";

const here = (p) => fileURLToPath(new URL(p, import.meta.url));
const WASM = fs.readFileSync(here("../assets/freshet_wasm_bg.wasm"));
const REQUEST = JSON.parse(fs.readFileSync(here("golden/request.json"), "utf8"));
const GOLDEN = fs.readFileSync(here("golden/response.json"), "utf8").trim();

/** `fn()` with `console.error` captured: the panic hook writes there too. */
function quietly(fn) {
  const logged = [];
  const original = console.error;
  console.error = (...args) => logged.push(args.join(" "));
  try {
    return { result: fn(), logged };
  } catch (e) {
    return { error: e, logged };
  } finally {
    console.error = original;
  }
}

// What the hook reports: where the planner panicked, then what it said.
const PANIC = /^the planner panicked at crates\/freshet-wasm\/src\/lib\.rs:\d+:\d+:\na deliberate panic, for the page's restart test\n/;

test("a call before the planner has loaded is refused, not taken for a crash", async () => {
  assert.throws(() => plan(REQUEST), /the planner is not loaded yet: await ready\(\) first/);
  assert.equal(restartCount(), 0, "no restart for a planner that never ran");
  await ready(WASM);
  assert.equal(plan(REQUEST).responseText.trim(), GOLDEN);
});

test("a panic is reported where it happened, and the planner answers again at once", async () => {
  await ready(WASM);
  const before = restartCount();
  const { error, logged } = quietly(() => panicForTest());
  assert.ok(error instanceof PlannerCrashed, `${error}`);
  assert.match(error.message, PANIC);
  assert.match(error.message, /It has been restarted, and nothing was lost: plan again\.$/);
  assert.equal(error.restarted, true);
  assert.equal(logged.length, 1, "the hook also tells the console");
  assert.match(logged[0], /^the planner panicked at crates\/freshet-wasm\/src\/lib\.rs:/);
  assert.equal(restartCount(), before + 1);
  // Restarted in place before the throw reached us: no wait, no second load.
  assert.equal(plan(REQUEST).responseText.trim(), GOLDEN, "the fresh instance answers exactly");
});

test("each crash gets a fresh instance: a second panic is reported, not a bare trap", async () => {
  // The instance a panic came out of is damaged: panicking in it again ends in
  // `RuntimeError: unreachable`, with nothing said. A fresh one reports it in full.
  await ready(WASM);
  for (let round = 0; round < 3; round++) {
    const { error } = quietly(() => panicForTest());
    assert.ok(error instanceof PlannerCrashed, `round ${round}: ${error}`);
    assert.match(error.message, PANIC, `round ${round}`);
  }
  assert.equal(plan(REQUEST).responseText.trim(), GOLDEN);
  // The state round trip survives the restarts: nothing lived in the instance.
  const first = plan(REQUEST);
  assert.deepEqual(plan(REQUEST, first.nextStateRaw).plan.models, [], "an unchanged project replans to nothing");
});

test("a restart that fails says so, and the next call tries again", async () => {
  await ready(WASM);
  // The reset makes its instance with `new WebAssembly.Instance`; make that fail, as
  // a page out of memory would, and then work again.
  const Instance = WebAssembly.Instance;
  WebAssembly.Instance = function () {
    throw new RangeError("out of memory");
  };
  try {
    const { error } = quietly(() => panicForTest());
    assert.ok(error instanceof PlannerCrashed, `${error}`);
    assert.equal(error.restarted, false);
    assert.match(error.message, PANIC);
    assert.match(error.message, /It could not be restarted \(out of memory\): reload the page\.$/);
    // Nothing reaches the stopped instance while the restart keeps failing.
    assert.throws(
      () => plan(REQUEST),
      (e) =>
        e instanceof PlannerUnavailable &&
        e.restarted === false &&
        e.message === "the planner could not be restarted (out of memory): reload the page"
    );
  } finally {
    WebAssembly.Instance = Instance;
  }
  // The next call tries the restart again, and now it works.
  assert.equal(plan(REQUEST).responseText.trim(), GOLDEN);
});

test("a throw that is not a panic is reported as the planner stopping", () => {
  const crash = new PlannerCrashed(new RangeError("Maximum call stack size exceeded"));
  assert.equal(
    crash.message,
    "the planner stopped (RangeError: Maximum call stack size exceeded)\nIt has been restarted, and nothing was lost: plan again."
  );
  assert.equal(crash.name, "PlannerCrashed");
});
