//! freshet-wasm — the browser/Node "what will this PR rebuild?" surface.
//!
//! Stateless marshalling over [`freshet_embed::plan_from_json`]: a CI bot or a
//! review UI hands in the changed project + the prior snapshot and gets back the
//! minimal, column-pruned backfill — no server, no Python, no dbt install.
//!
//! All wasm-bindgen glue is gated behind the off-by-default `wasm` feature, so a
//! bare `cargo build` never selects a `wasm32` target. With the feature off this is a
//! plain library exposing the same [`plan`] function (handy for native tests). The
//! real artifact is produced with `wasm-pack build --features wasm`.
//!
//! ## A panic is reported, not a dead tab
//!
//! The funnel returns errors as data, but a panic in WebAssembly does not unwind: it
//! traps with `unreachable`, which reaches JavaScript as a `RuntimeError` saying
//! nothing about what went wrong, and it leaves the instance stopped mid-call (its
//! shadow stack and heap as the panic left them). So the module installs a panic hook
//! when it starts: the panic's message and location go to `console.error`, and then
//! to the caller as a thrown JavaScript `Error` carrying them, in place of the bare
//! trap. The page (`planner.js`) treats any throw out of this module as the end of
//! that instance and replaces it in place with a fresh one, through the
//! `__wbg_reset_state` that `scripts/build.sh` asks wasm-bindgen for; the planner
//! keeps no state between calls, so nothing is lost.

/// The pure-Rust core. Identical behaviour in every build; the `wasm` glue just
/// re-exports it across the JS boundary.
pub fn plan(request_json: &str) -> String {
    freshet_embed::plan_from_json(request_json)
}

/// What the panic hook reports: `the planner panicked at <file>:<line>:<col>:` and
/// the panic's message.
pub fn panic_report(info: &std::panic::PanicHookInfo<'_>) -> String {
    format!("the planner {info}")
}

#[cfg(feature = "wasm")]
mod glue {
    use wasm_bindgen::prelude::*;

    #[wasm_bindgen]
    extern "C" {
        #[wasm_bindgen(js_namespace = console, js_name = error)]
        fn console_error(message: &str);
    }

    /// Run when the module is instantiated: install the panic hook (crate docs).
    #[wasm_bindgen(start)]
    pub fn start() {
        std::panic::set_hook(Box::new(|info| {
            let report = super::panic_report(info);
            console_error(&report);
            // Thrown to the caller as a JS Error, in place of the `unreachable` trap
            // the panic would otherwise end in. Never returns.
            wasm_bindgen::throw_str(&report);
        }));
    }

    /// `plan(requestJson: string): string` — see `freshet_embed` for the wire shape.
    #[wasm_bindgen]
    pub fn plan(request_json: &str) -> String {
        super::plan(request_json)
    }

    /// Panic, on purpose. The planner does not panic on any input the tests know of,
    /// so this is how the page's tests show a panic is reported and the planner
    /// restarted; nothing in the page calls it. It ships in the module the page
    /// loads, so those tests run against the artifact that is served, not a test
    /// build of it.
    #[wasm_bindgen]
    pub fn panic_for_test() {
        panic!("a deliberate panic, for the page's restart test");
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn core_plan_returns_json() {
        let out = super::plan(r#"{"models":[{"name":"m","sql":"select 1 as x"}]}"#);
        assert!(out.contains("\"models\""));
    }

    #[test]
    fn a_panic_report_names_where_it_happened_and_what_it_said() {
        use std::sync::{Arc, Mutex};
        const SAID: &str = "a deliberate panic, from the panic report's test";
        // The hook is process-wide and tests run in parallel: keep only this test's
        // panic, and hand any other test's to the hook that was there before.
        let seen = Arc::new(Mutex::new(String::new()));
        let sink = seen.clone();
        let previous: Arc<dyn Fn(&std::panic::PanicHookInfo<'_>) + Send + Sync> =
            Arc::from(std::panic::take_hook());
        let others = previous.clone();
        std::panic::set_hook(Box::new(move |info| {
            let payload = info.payload();
            let said = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str));
            if said == Some(SAID) {
                *sink.lock().unwrap() = super::panic_report(info);
            } else {
                others(info);
            }
        }));
        let _ = std::panic::catch_unwind(|| panic!("{}", SAID));
        std::panic::set_hook(Box::new(move |info| previous(info)));
        let report = seen.lock().unwrap().clone();
        assert!(report.starts_with("the planner panicked at "), "{report}");
        assert!(report.contains("src/lib.rs:"), "{report}");
        assert!(report.ends_with(SAID), "{report}");
    }
}
