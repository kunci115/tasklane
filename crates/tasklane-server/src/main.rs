use std::sync::Arc;

use sqlx::postgres::PgPoolOptions;
use tasklane_orchestrator::host::PluginClient;
use tasklane_orchestrator::{Config, Orchestrator};
use tasklane_queue::Queue;
use tasklane_server::config::Settings;
use tasklane_server::connections::{self, Secrets};
use tasklane_server::leader::Timing;
use tasklane_server::{api, console, runtime, AppState};
use tokio::sync::watch;

#[tokio::main]
async fn main() {
    let cmd = std::env::args().nth(1).unwrap_or_else(|| "serve".into());
    if cmd == "--help" || cmd == "help" {
        println!("tasklane serve     run the daemon (default)\ntasklane migrate   apply database migrations and exit\ntasklane doctor    check the installation (database, plug-ins, git, Docker) and exit\n\nConfiguration is read from environment variables; see docs/operations.md.");
        return;
    }
    if let Err(e) = run(&cmd).await {
        eprintln!("tasklane: {e}");
        std::process::exit(1);
    }
}

async fn run(cmd: &str) -> Result<(), Box<dyn std::error::Error>> {
    let s = Settings::from_env()?;
    if cmd == "doctor" {
        let (pool, err) = match PgPoolOptions::new()
            .max_connections(2)
            .acquire_timeout(std::time::Duration::from_secs(8))
            .connect(&s.database_url)
            .await
        {
            Ok(p) => (Some(p), None),
            Err(e) => (None, Some(e.to_string())),
        };
        let checks = tasklane_server::doctor::run(&s, pool.as_ref(), err).await;
        if !tasklane_server::doctor::print(&checks) {
            std::process::exit(1);
        }
        return Ok(());
    }
    // Bind first: a second daemon on the same address stops here, before it has claimed a job, and the
    // address is held from now on so a request that arrives while the rest starts waits instead of failing.
    // A web process always listens; a worker only when TASKLANE_BIND is set (then it answers /healthz and /readyz).
    let listens = cmd != "migrate" && (s.role.serves_console() || s.bind_set);
    let listener = if listens {
        Some(tokio::net::TcpListener::bind(&s.bind).await?)
    } else {
        None
    };
    std::fs::create_dir_all(&s.data_dir)?;
    let secrets = Secrets::new(&s.data_dir)?;
    let (admin_token, fresh) = connections::admin_token(s.admin_token.clone(), &secrets)?;
    let pool = PgPoolOptions::new()
        .max_connections(16)
        .connect(&s.database_url)
        .await?;
    tasklane_orchestrator::migrate(&pool).await?;
    if cmd == "migrate" {
        eprintln!("migrations applied");
        return Ok(());
    }
    runtime::ensure_admin(&pool).await?;
    if fresh {
        eprintln!("\n  First start. Sign in to the console with this admin token (shown once; it is kept in {}):\n\n    {admin_token}\n", secrets.path(connections::ADMIN_TOKEN).display());
    }

    let queue = Queue::new(pool.clone(), 3);
    let mut cfg = Config::new(runtime::process_id(), s.data_dir.clone());
    cfg.source_name = s.source_name.clone();
    cfg.max_dev_parallel = s.max_dev_parallel;
    cfg.min_free_mem_mb = s.min_free_mem_mb;
    cfg.min_free_disk_gb = s.min_free_disk_gb;
    cfg.max_tokens_per_ticket = s.max_tokens_per_ticket;
    cfg.max_in_ci = s.max_in_ci;
    cfg.duplicate_model = s.duplicate_model;
    cfg.dev_timeout = std::time::Duration::from_secs(s.dev_timeout_secs);
    cfg.ci_timeout_secs = s.ci_timeout_secs;
    cfg.allow_no_checks = s.allow_no_checks;
    cfg.review_split = s.review_split;
    cfg.attribution = s.attribution;
    cfg.cleanup_ended = s.cleanup_ended;
    cfg.watch_failed = s.watch_failed;
    cfg.gc = tasklane_orchestrator::gc::GcConfig::from_vars(&std::env::vars().collect())?;
    cfg.steward =
        tasklane_orchestrator::steward::StewardConfig::from_vars(&std::env::vars().collect())?;
    cfg.envs = tasklane_orchestrator::envs::EnvConfig::from_vars(&std::env::vars().collect())?;
    cfg.hidden_repos = tasklane_server::console::hidden_repos();
    // what the console connected (an App, the agent's key and isolation) is added to what the environment says
    let connections_rev = connections::revision(&pool).await;
    let gh: Option<connections::GithubConn> = connections::get(&pool, "github").await;
    let agent: connections::AgentSettings =
        connections::get(&pool, "agent").await.unwrap_or_default();
    if !agent.image.is_empty() {
        cfg.gc.policy.protect.push(agent.image.clone()); // the sandbox image set in the console is never cleaned
        if cfg.envs.base_image.is_empty() {
            cfg.envs.base_image = agent.image.clone(); // environments are built on the sandbox image the console set
        }
    }
    let source_spec = connections::source_spec(&s.source, gh.as_ref(), &secrets);
    let engine_spec = connections::engine_spec(&s.engine, &agent, &secrets);
    let mut orchestrator = Orchestrator::new(
        pool.clone(),
        queue,
        PluginClient::spawn(&source_spec)?,
        PluginClient::spawn(&engine_spec)?,
        cfg,
    );
    if let Some(spec) = &s.reviewer_engine {
        orchestrator.set_reviewer_engine(Some(PluginClient::spawn(spec)?));
        eprintln!("the reviewer runs on its own engine: {}", spec.program);
    }
    let orch = Arc::new(orchestrator);

    let (stop_tx, stop_rx) = watch::channel(false);
    let mut tasks: Vec<tokio::task::JoinHandle<()>> = vec![];
    if s.role.runs_jobs() {
        tasks.push(orch.spawn_gc(stop_rx.clone())); // the disk cleaner; one pass at a time across daemons
        tasks.push(orch.spawn_envs(stop_rx.clone())); // prepared environments; off unless TASKLANE_ENV_NETWORK is set
    }
    let chat_bridge = match &s.chat {
        Some(spec) if s.role.runs_jobs() => Some(Arc::new(tasklane_server::chat::ChatBridge {
            orch: orch.clone(),
            chat: PluginClient::spawn(spec)?,
            channel: "telegram".into(),
            user_daily_limit: s.user_daily_limit,
            public_url: s.public_url.clone(),
        })),
        _ => None,
    };

    for line in tasklane_server::reports::startup_lines(
        &s.jwt_secrets,
        &s.jwt_repos,
        s.platform_daily_limit,
    ) {
        eprintln!("{line}");
    }
    for line in
        tasklane_server::mcp::startup_lines(s.mcp_knowledge_url.as_deref(), s.mcp_notes.as_ref())
    {
        eprintln!("{line}");
    }
    let state = Arc::new(AppState {
        orch: orch.clone(),
        admin_token,
        jwt_secrets: s.jwt_secrets.clone(),
        platform_repos: s.jwt_repos.clone(),
        user_daily_limit: s.user_daily_limit,
        platform_daily_limit: s.platform_daily_limit,
        secure_cookies: s.secure_cookies,
        login_throttle: Default::default(),
        secrets,
        base_source: s.source.clone(),
        base_engine: s.engine.clone(),
        public_url: s.public_url.clone(),
        metrics_token: s.metrics_token.clone(),
        metrics_open: s.metrics_open,
        alert_secret: s.alert_secret.clone(),
        siem_token: s.siem_token.clone(),
        mcp_knowledge_url: s.mcp_knowledge_url.clone(),
        mcp_notes: s.mcp_notes.clone(),
    });
    tasks.extend(runtime::spawn_background(
        runtime::Background {
            role: s.role,
            workers: s.workers,
            retention_days: s.retention_days,
            sync_every: s.sync_every,
            database_url: s.database_url.clone(),
            leader_timing: Timing::default(),
            chat: chat_bridge,
        },
        &orch,
        &stop_rx,
    ));
    // the console may run in another process (or another replica); pick up what it connects
    tasks.push(connections::spawn_watch(
        state.clone(),
        connections_rev,
        stop_rx.clone(),
    ));
    let app = if s.role.serves_console() {
        api::routes().merge(console::routes(state.clone()))
    } else {
        api::health_routes()
    }
    .with_state(state);
    // a page on another site cannot reach the console through a name of its own (DNS rebinding)
    let app = app.layer(axum::middleware::from_fn_with_state(
        Arc::new(tasklane_server::host_guard::HostGuard::new(
            &s.bind,
            s.public_url.as_deref(),
            s.allowed_hosts.as_deref(),
        )),
        tasklane_server::host_guard::check,
    ));
    eprintln!(
        "tasklane ({:?}) listening on {}; {} workers",
        s.role,
        listener
            .as_ref()
            .map(|l| l.local_addr().map(|a| a.to_string()).unwrap_or_default())
            .unwrap_or_else(|| "no address".into()),
        if s.role.runs_jobs() { s.workers } else { 0 }
    );
    // SIGTERM or Ctrl-C: drain the workers first, close HTTP last (the console keeps answering
    // meanwhile, and /readyz says "draining").
    let (http_stop_tx, http_stop_rx) = tokio::sync::oneshot::channel::<()>();
    let grace = std::time::Duration::from_secs(s.drain_secs);
    let drainer = tokio::spawn(async move {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
        eprintln!(
            "shutting down: no new jobs; waiting up to {}s for running ones",
            grace.as_secs()
        );
        let report = runtime::drain(&orch, &stop_tx, tasks, grace).await;
        eprintln!("shutdown: {report:?}; closing the console");
        let _ = http_stop_tx.send(());
    });
    match listener {
        Some(listener) => {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .with_graceful_shutdown(async move {
                let _ = http_stop_rx.await;
            })
            .await?;
        }
        // a worker without an address: nothing to close, just wait for the drain
        None => {
            let _ = http_stop_rx.await;
        }
    }
    let _ = drainer.await;
    Ok(())
}
