# Where the WebAssembly build falls short

Measured on 2026-09-08 against this tree, not reasoned about. Several things people
expect to be problems are not, and the ones that are real are mostly not about
WebAssembly at all.

## Not problems, measured

**Payload.** 1.1 MiB raw, 359 KiB gzipped. dagpane's `ROADMAP.md` §4 is right that
"Rust/WASM means a smaller payload" is false for anything shipping a SQL *engine* —
DuckDB-Wasm is 34.25 MB, shinylive's Pyodide base ~13 MB — and it does not apply here,
because the planner parses SQL for lineage and never executes it.

**Scale.** A synthetic project through the compiled artifact under node:

| Models | Plan | Response | |
|---|---|---|---|
| 51 | 24 ms | 11 KB | |
| 501 | 58 ms | 109 KB | |
| 1 001 | 83 ms | 218 KB | |
| 2 001 | 169 ms | 444 KB | 7 MB heap |

A dbt project larger than most plans in under a fifth of a second in a browser tab.
The wasm32 4 GB ceiling and the COOP/COEP threading problem are both irrelevant at
this size, and planning is single-threaded anyway.

**Determinism across bindings.** The native and wasm builds produce byte-identical
responses, and `test/wasm.test.mjs` plus `crates/freshet-wasm/tests/golden.rs` hold
them to it.

## Real, and caused by the browser

**1. Every u64 that crosses into JavaScript is a trap.** Fingerprints are `u64`;
JS numbers carry 53 bits. `JSON.parse` rounds them silently, and because the
fingerprints *are* the state, the incremental planner degrades into "rebuild
everything, every time" while looking merely conservative. Fixed for state by
handling it as raw text (`planner.js`), and the golden test compares raw bytes so it
cannot come back. **But the fix is per-field, not structural**: the next `i64` or `u64`
added anywhere in the wire will arrive with the same trap armed and no test watching
for it. The structural fix is serializing large integers as strings in the contract,
which is a change to `freshet-state` and would break existing `state.json` files.

*Now fixed structurally, without that contract change (2026-10-27).* The page no
longer calls `JSON.parse` on anything the planner wrote. `parseExact` (`json.js`) is
`JSON.parse` except that an integer literal past 2^53 becomes an exact `BigInt`; a
fraction or an exponent stays a number, because it is an f64 on the Rust side and a
double loses nothing of it. `stringifyExact` writes a `BigInt` back as its digits,
for requests, the `plan.json` download and the queue's NDJSON. A new u64 therefore
arrives exact, and arithmetic that forgets it is a `BigInt` throws instead of
rounding: exact or loud, never quietly wrong. The tests hold it both ways. On
documents without a large integer the two functions are the built-ins byte for byte,
refusals included. Every response the tests produce parses and writes back to its
own bytes. The parse costs 9 ms against `JSON.parse`'s 4 ms on the 2,001-model plan
above (494 KB). State is still carried as text as well: it is the one field already
known to need it, and text cannot be wrong. Changing the contract was rejected. It
would have broken every committed `state.json` and every other binding to fix one
caller.

**2. Directory access is uneven and cannot be evened out.** `showDirectoryPicker()`
keeps a re-readable handle but is Chromium-only. Firefox and Safari get a
`webkitdirectory` input: it works, but the folder must be re-picked every session and
nothing can be written back. Against `freshet-serve --project ./models` this is the
real regression, and it is a platform gap, not something to engineer around.

*Now labelled, and the handle used (2026-10-27).* On the `webkitdirectory` path the
page says beside the button that a folder is read once per pick, that nothing is
written back, and that one-click re-reading needs a Chromium browser. Where the
browser gives a handle, the page keeps it: *Re-read the folder* reads the same folder
again and plans it, which is the edit loop. Neither survives a reload. A handle could
be kept in IndexedDB, but Chromium asks for permission again on each visit, so that
buys one dialog for another. Against `freshet-serve --project ./models --watch`, which
replans as files change, the gap stays real: no browser can watch a folder.

**3. State is per-browser.** `localStorage` is not shared, so two engineers looking at
the same repository get two different answers about what has been built. Exporting
`state.json` and committing it makes one answer — a snapshot is ~40 bytes per model, so
even a thousand-model project is ~40 KB and reviewable in a diff — but that is a
convention a team has to keep, not a property of the tool.

**4. A panic is a dead tab.** Rust panics abort across the wasm boundary with no
unwinding and no usable backtrace. The funnel returns errors as data rather than
panicking, which is why this has not bitten, but the day something does panic the page
will simply stop with nothing in the console worth reading. The native daemon prints a
backtrace and keeps serving.

*Now reported, and the planner restarted (2026-11-29).* The module installs a panic
hook when it starts, which writes the panic's location and message to the console and
throws them as an `Error`, in place of the bare `RuntimeError: unreachable` the abort
ends in. Throwing out of the hook does not make the instance whole again. A second
panic in it is that bare trap after all, its first still counting, and its shadow
stack and heap are as the panic left them. So `planner.js` treats every throw out of
the module (a panic, a trap, the stack running out) as the end of that instance. It
replaces the instance in place before the throw reaches the page, with the
`__wbg_reset_state()` that wasm-bindgen generates under
`--experimental-reset-state-function` (`scripts/build.sh` passes it): a fresh instance
of the module the glue already holds, its start function run again, the old instance
and its memory dropped. Nothing is fetched or compiled again, and nothing piles up
however many crashes there are. Then it throws `PlannerCrashed`, whose message is the
panic's. Nothing is lost: the planner keeps no state between calls, and the page's
state is its own text. The page shows the panic where the plan would have been, and
the next plan goes to the fresh instance. If the replacement itself fails, the crash
says so ("reload the page"), the status dot goes red, and each later call tries the
replacement again before anything reaches the stopped instance, refusing with
`PlannerUnavailable` until one works. Checked in Chromium (plan, panic, plan again;
a replacement made to fail, then working again; the glue and the `.wasm` each fetched
once), and in `test/restart.test.mjs`: three panics in a row each reported in full,
the golden answered exactly after them, a failed replacement retried. With the restart
taken out, the second panic fails that test as `RuntimeError: unreachable`. What is
still not there is a backtrace: a release build carries no symbols, so the location is
the panic's own `file:line:col`.

**5. Toolchain friction for whoever builds it.** `wasm-bindgen`'s CLI and crate
versions must match exactly, and the mismatch fails at generation with a version
banner. `scripts/build.sh` reads the version out of `Cargo.lock` so this cannot drift
silently, but building still needs cargo, the wasm32 target and that CLI. Only
maintainers pay this; users get a static page.

## Real, and not about WebAssembly at all

These are planner behaviours. They matter more in the browser only because there is no
CLI beside it to cross-check against.

**6. A typo'd model reference is silent, and produces a wrong plan.** Given

```sql
-- mart.sql, meaning to read stg
select a from stgg
```

the planner reports no error. `stgg` is unknown, so it is assumed to be an external
table, `mart` gets **no edge to `stg`**, and both land in wave 0 — a runner would
rebuild them concurrently and `mart` would read stale data. This is precisely the
"a wrong edge is a wrong app" failure dagpane's `ROADMAP.md` §6 says the design exists
to avoid, and here it happens without a word.

The fix is a strictness setting: an unknown table is only external if it is declared in
`sources`, and otherwise an error. That cannot default to on without breaking projects
that legitimately read undeclared tables, so it wants to be a flag — and the flag wants
to be on in CI.

*Now fixed that way.* `strict_refs` on the request (`--strict-refs` on the CLI, the
checkbox under *Sources and materializations* here) refuses every table that is neither
a model nor a declared source, with the closest names, as `undeclared_table`:
``model `mart` reads `stgg`, which is neither a model nor a declared source: did you
mean `stg`?``. `"raw": []` declares a table without listing its columns. Off, the CLI
still warns on stderr about a table one edit from a model or source.

*And so does this page (2026-12-01).* The wire has a channel for it now (contract v8's
`warnings`), and the page shows each near miss above the plan, in the planner's words,
whether or not the checkbox is on. The checkbox is still the way to refuse one.

**7. Cost is a rate card, not a measurement.** One CU is *defined* as one full rebuild
of one `table` model. Two `table` models therefore always cost exactly 2.00 CU whether
one has a thousand rows and the other a billion. The number ranks a plan against
another plan of the same project; it does not predict a bill or a duration, and every
surface here says so. Making it predictive means feeding real execution telemetry back
into `CostModel`, which needs a runner reporting outcomes.

*The CLI now takes that feedback.* `freshet cost record` keeps what a team's runs cost
in `costs.json`, in its own unit, and `plan` then prices the plan from it, saying how
much of the figure was measured.

*And so does this page (2026-11-29).* A `costs.json` in the chosen folder goes out on
the request (contract v7's `costs`), and the plan comes back priced in the team's unit
as `cost.measured`. The page shows the measured cost and the work avoided in that unit
beside the CU figures, never in their place, with how much of it came from recorded
runs. Each model with runs of its own is priced at their median, the rest at the
project's measured rate per CU. Without a `costs.json`, or with no run in it, cost is
still the rate card alone. What is still missing is a runner that records its runs:
the record is what someone writes with `freshet cost record`.

**8. The planner has no data.** It reads SQL text and computes lineage. It never
connects to a warehouse, never sees a row, and cannot show anyone their data. Anything
of the form "let an analyst look at their data" is a different product, and
that product is dagpane, not this.

## What was fixed while writing this

- The error chain now reaches the wire. A bad statement used to report `parsing model
  \`m\`` and stop; it now reports ``parsing model `m`: SQL parse error: Expected: an SQL
  statement, found: selct at Line: 1, Column: 1``. One `{:#}` instead of
  `to_string()` — anyhow prints only the outermost context otherwise, and in a browser
  there is no CLI to re-run for the detail.
