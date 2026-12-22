//! `freshet-serve` — the planner daemon.
//!
//! The point of this binary is that a user never writes Rust. Point it at a
//! directory of `.sql` files and it holds the parsed project warm and answers plan,
//! restatement, graph and commit requests over HTTP, using the same funnel every
//! other binding calls.
//!
//! ```sh
//! freshet-serve --project ./models --port 8788
//! curl -s localhost:8788/rpc -d '{"op":"plan","include_cost":true,"include_queue":true}'
//! ```
//!
//! The models are loaded once at startup. Reloading is a `{"op":"reload"}` request, or,
//! with `--watch` (the `watch` feature), the files changing on disk: opted into,
//! because a watched edit is a reload, and a plan staged before it can no longer commit.
//!
//! Set `FRESHET_SERVE_TOKEN` and `/rpc` requires `Authorization: Bearer <token>`.
//!
//! Committed state lives in the daemon's memory unless `--state URL` names hosted
//! state (`freshet-state-server`), which it then starts from and commits to, with the
//! token in `FRESHET_STATE_TOKEN`: a restarted daemon plans warm, and two daemons, or a
//! daemon and `freshet --state` in CI, plan against one state.

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

use clap::Parser;
use freshet_serve::{http, ProjectCache, ProjectFiles, Response};

#[derive(Debug, Parser)]
#[command(
    name = "freshet-serve",
    version,
    about = "Serve the backfill planner over HTTP: what a change rebuilds, what it will cost, and the queue to run it."
)]
struct Cli {
    /// A directory of `.sql` models. Each file's stem is the model name.
    ///
    /// A `project.json` beside them, `{"warehouse": "postgres"}`, names the warehouse
    /// the project runs on, and names are then compared as it reads them, as
    /// `freshet plan` does: re-casing a model rebuilds nothing.
    #[arg(long, value_name = "DIR")]
    project: Option<PathBuf>,

    /// A JSON file of source-table schemas: `{"raw_orders": ["id", "amount"]}`.
    ///
    /// Without it, columns of tables the project selects from but does not define
    /// cannot be resolved, and the planner falls back to its conservative behaviour
    /// (an unresolved column means "assume it changed").
    #[arg(long, value_name = "FILE")]
    sources: Option<PathBuf>,

    /// A JSON file of materializations: `{"events": "incremental"}`.
    ///
    /// Anything unnamed is a `table`. This is what makes partition scoping reachable:
    /// only `incremental` models are partition-scopable, so a project with no hints
    /// plans every rebuild as a whole model.
    #[arg(long, value_name = "FILE")]
    materializations: Option<PathBuf>,

    /// A JSON file of per-model incremental declarations, in the shape
    /// `freshet_incremental::IncrementalConfig` deserialises.
    ///
    /// Only the `replace` half is read here — the daemon plans through
    /// `plan_backfill`, not `plan_incremental` — and omitting it resolves every model
    /// to no replace op, which is the pre-v3 behaviour exactly. It is a startup flag
    /// as well as a `reload` field because a daemon that can only be given this by a
    /// client cannot be *started* on a v3 project.
    #[arg(long, value_name = "FILE")]
    incremental: Option<PathBuf>,

    /// The `costs.json` that `freshet cost record` keeps: what the team's runs of each
    /// model cost, in its own unit. With it, a plan or restatement that asks for
    /// `include_cost` carries `cost.measured`, the effort map priced from those runs
    /// beside the rate card. A record with no unit or a negative run is refused. A
    /// file that does not exist yet is no record, as for `freshet plan`; under
    /// `--watch` it is read once it is written.
    #[arg(long, value_name = "FILE")]
    costs: Option<PathBuf>,

    /// Reload from disk whenever `--project`'s `.sql` files and `project.json` (or the
    /// `--sources`, `--materializations`, `--incremental`, `--costs` files) change,
    /// once they are quiet, so a run `freshet cost record` writes prices the next
    /// plan. A folder mounted from a Kubernetes ConfigMap reloads on each update too:
    /// the kubelet swaps its `..data` link, and the files are read through their links.
    /// A plan staged before an edit a plan would see can then no longer commit: the
    /// stale guard rejects it, as it would after any reload.
    #[cfg(feature = "watch")]
    #[arg(long, requires = "project")]
    watch: bool,

    /// Refuse every reload whose project reads a table that is neither a model nor a
    /// declared source, `--project`'s and `--watch`'s included and whatever a `reload`
    /// request says, as `freshet --strict-refs` does: a typo fails with the names one
    /// edit from it instead of becoming an external table. Without it such a table is
    /// planned as external, and a reload one edit from a model or source says so in
    /// its `warnings`.
    #[arg(long)]
    strict_refs: bool,

    /// Start from and commit to hosted state (`freshet-state-server`'s
    /// `https://host/v1/<name>`, the URL `freshet --state` takes), with the bearer
    /// token in `FRESHET_STATE_TOKEN`. Without it the committed state lives in this
    /// process and a restart plans cold. With it, each plan first catches up with
    /// any commit another writer made, and a commit lands only if the state is still
    /// where its plan started; otherwise it is refused and the client re-plans. The
    /// daemon exits at startup if the state cannot be read.
    #[arg(long, value_name = "URL")]
    state: Option<String>,

    /// The port to listen on. `0` takes a free one, which the startup line names.
    #[arg(long, default_value_t = 8788)]
    port: u16,

    /// The address to bind. Defaults to loopback. Anywhere else, set
    /// `FRESHET_SERVE_TOKEN` so `/rpc` requires `Authorization: Bearer <token>`;
    /// without it the daemon warns that anyone who can reach it can use it.
    #[arg(long, default_value = "127.0.0.1")]
    host: IpAddr,
}

/// A reload's near misses, as the CLI prints them without `--strict-refs`.
fn warn(warnings: &[String]) {
    for warning in warnings {
        eprintln!("warning: {warning}");
    }
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let token = match std::env::var(http::TOKEN_ENV) {
        Ok(t) if t.trim().is_empty() => anyhow::bail!("{} is set but empty", http::TOKEN_ENV),
        Ok(t) => Some(t),
        Err(std::env::VarError::NotPresent) => None,
        Err(e) => anyhow::bail!("{}: {e}", http::TOKEN_ENV),
    };
    let mut cache = ProjectCache::new().with_strict_refs(cli.strict_refs);
    if let Some(url) = &cli.state {
        let store = freshet_serve::hosted::HostedState::from_url(url)?;
        cache = cache.with_store(Arc::new(store)).map_err(|e| anyhow::anyhow!("--state {url}: {e:#}"))?;
        match cache.state_version() {
            Some(version) => eprintln!(
                "state: {url} at version {version}, {} model(s) committed",
                cache.committed_models()
            ),
            None => eprintln!("state: {url} has no commit yet; the first plan is cold"),
        }
    }
    let cache = Arc::new(cache);

    let files = cli.project.as_ref().map(|dir| ProjectFiles {
        dir: dir.clone(),
        sources: cli.sources.clone(),
        materializations: cli.materializations.clone(),
        incremental: cli.incremental.clone(),
        costs: cli.costs.clone(),
    });
    if let Some(files) = &files {
        // Fail at startup rather than on the first request: a daemon that accepts a
        // connection is claiming it has a project, and a bad `--project` is an
        // operator error worth exiting for.
        let dir = files.dir.display();
        match cache.handle(files.reload_request().map_err(|e| anyhow::anyhow!("loading {dir}: {e:#}"))?) {
            Response::Reloaded { models, warnings, .. } => {
                eprintln!("loaded {models} model(s) from {dir}");
                warn(&warnings);
            }
            Response::Error { message } => anyhow::bail!("loading {dir}: {message}"),
            other => anyhow::bail!("unexpected reload response: {other:?}"),
        }
    } else {
        // These three are read only alongside `--project`. Without it they are
        // silently inert, and a silently ignored `--incremental` is the worst of the
        // three: the daemon then plans with no replace ops at all, which looks like a
        // correct plan for a project that declared none.
        if cli.incremental.is_some() || cli.sources.is_some() || cli.materializations.is_some() || cli.costs.is_some()
        {
            eprintln!(
                "warning: --incremental, --sources, --materializations and --costs are read only \
                 alongside --project, so they are being ignored. Send them on the `reload` \
                 request instead."
            );
        }
        eprintln!("no --project given; send a `{{\"op\":\"reload\"}}` request to load one");
    }

    // Held until the server returns: dropping it stops the watch.
    #[cfg(feature = "watch")]
    let _watching = match (&files, cli.watch) {
        (Some(files), true) => {
            let dir = files.dir.display().to_string();
            eprintln!("watching {dir} for changes");
            Some(freshet_serve::watch::start(
                cache.clone(),
                files.clone(),
                freshet_serve::watch::QUIET,
                move |response| match response {
                    Response::Reloaded { revision, models, reparsed, warnings, .. } => {
                        eprintln!("{dir} changed: reloaded {models} model(s), reparsed {reparsed}, revision {revision}");
                        warn(warnings);
                    }
                    Response::Error { message } => {
                        eprintln!("{dir} changed, and the reload failed (still serving the previous project): {message}")
                    }
                    other => eprintln!("{dir} changed: unexpected reload response {other:?}"),
                },
            )?)
        }
        (None, true) => anyhow::bail!("--watch needs --project: there is nothing on disk to watch"),
        (_, false) => None,
    };

    let addr = SocketAddr::new(cli.host, cli.port);
    http::warn_if_exposed(addr, token.is_some());
    // Bound before it is announced, so `--port 0` announces the port the system chose.
    let listener = std::net::TcpListener::bind(addr)?;
    listener.set_nonblocking(true)?;
    let auth = if token.is_some() { " (/rpc requires the bearer token)" } else { "" };
    eprintln!("freshet-serve listening on http://{}{auth}", listener.local_addr()?);

    tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(async move {
        let listener = tokio::net::TcpListener::from_std(listener)?;
        http::serve_on_with(cache, listener, token).await
    })?;
    Ok(())
}
