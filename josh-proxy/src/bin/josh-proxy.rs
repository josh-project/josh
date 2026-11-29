use anyhow::{Context, anyhow};
use josh_proxy::service::{JoshProxyService, make_service};
use josh_proxy::upstream::{RemoteAuth, RepoUpdate};
use josh_proxy::{FetchError, TmpGitNamespace};

use clap::Parser;
use tokio::sync::mpsc;
use tracing_futures::Instrument;

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

async fn shutdown_signal(shutdown_tx: Option<mpsc::Sender<josh_proxy::housekeeping::Request>>) {
    tokio::signal::ctrl_c()
        .await
        .expect("failed to install CTRL+C signal handler");
    eprintln!("shutdown requested, draining connections (press Ctrl-C again to force quit)");

    let Some(shutdown_tx) = shutdown_tx else {
        return;
    };
    let (shutdown_ack_tx, shutdown_ack_rx) = tokio::sync::oneshot::channel();
    if shutdown_tx
        .send(josh_proxy::housekeeping::Request::Shutdown(shutdown_ack_tx))
        .await
        .is_err()
    {
        tracing::warn!("housekeeping actor already terminated");
        return;
    }

    tokio::select! {
        _ = tokio::signal::ctrl_c() => {
            eprintln!("forcing shutdown, skipping repack");
            std::process::exit(130);
        }
        _ = shutdown_ack_rx => {}
    }
}

fn init_trace() -> Option<opentelemetry_sdk::trace::SdkTracerProvider> {
    use opentelemetry::{KeyValue, global, trace::TracerProvider};
    use opentelemetry_sdk::trace::SdkTracerProvider;
    use opentelemetry_semantic_conventions::resource::SERVICE_NAME;
    use tracing_subscriber::Layer;

    use opentelemetry_otlp::WithExportConfig;
    use opentelemetry_sdk::propagation::TraceContextPropagator;

    // Set format for propagating tracing context. This allows to link traces from one invocation
    // of josh to the next
    global::set_text_map_propagator(TraceContextPropagator::new());

    let fmt_layer = tracing_subscriber::fmt::layer()
        .compact()
        .with_ansi(false)
        .with_writer(io::stderr);

    let filter = match std::env::var("RUST_LOG") {
        Ok(_) => tracing_subscriber::EnvFilter::from_default_env(),
        _ => tracing_subscriber::EnvFilter::new("josh=trace,josh_proxy=trace"),
    };

    let service_name = std::env::var("JOSH_SERVICE_NAME").unwrap_or("josh-proxy".to_owned());

    if let Ok(endpoint) =
        std::env::var("JOSH_OTLP_ENDPOINT").or(std::env::var("JOSH_JAEGER_ENDPOINT"))
    {
        let otlp_exporter = opentelemetry_otlp::SpanExporter::builder()
            .with_tonic()
            .with_endpoint(endpoint)
            .build()
            .expect("failed to build OTLP endpoint");

        let resource = opentelemetry_sdk::Resource::builder()
            .with_attribute(KeyValue::new(SERVICE_NAME, service_name.clone()))
            .build();

        let tracer_provider = SdkTracerProvider::builder()
            .with_resource(resource)
            .with_batch_exporter(otlp_exporter)
            .build();

        let tracer = tracer_provider.tracer(service_name);
        global::set_tracer_provider(tracer_provider.clone());

        let telemetry_layer = tracing_opentelemetry::layer().with_tracer(tracer);
        let subscriber = filter
            .and_then(fmt_layer)
            .and_then(telemetry_layer)
            .with_subscriber(tracing_subscriber::Registry::default());

        tracing::subscriber::set_global_default(subscriber).expect("can't set_global_default");

        Some(tracer_provider)
    } else {
        let subscriber = filter
            .and_then(fmt_layer)
            .with_subscriber(tracing_subscriber::Registry::default());
        tracing::subscriber::set_global_default(subscriber).expect("can't set_global_default");

        None
    }
}

async fn run_polling(serv: Arc<JoshProxyService>) -> anyhow::Result<()> {
    loop {
        let polls = serv.poll.lock().unwrap().clone();

        for (upstream_repo, auth, url) in polls {
            let remote_auth = RemoteAuth::Http { auth };
            let fetch_result = josh_proxy::upstream::fetch_upstream(
                serv.clone(),
                &upstream_repo,
                &remote_auth,
                url.clone(),
                &nonempty::nonempty![josh_core::git::HeadRef::Implicit],
                None,
                true,
            )
            .in_current_span()
            .await;

            match fetch_result {
                Ok(()) => {}
                Err(FetchError::Other(e)) => return Err(e),
                Err(FetchError::AuthRequired) => {
                    return Err(anyhow!("auth: access denied while polling"));
                }
            }
        }
        tokio::time::sleep(tokio::time::Duration::from_secs(10)).await;
    }
}

fn io_thread(mut rx: tokio::sync::mpsc::UnboundedReceiver<josh_proxy::service::IoCleanup>) {
    use josh_proxy::service::IoCleanup;

    while let Some(IoCleanup { repo_path, name }) = rx.blocking_recv() {
        TmpGitNamespace::cleanup(&repo_path, &name);
    }
}

async fn run_proxy(args: josh_proxy::cli::Args) -> anyhow::Result<i32> {
    let local = std::path::PathBuf::from(&args.local.as_ref().unwrap());
    let local = if local.is_absolute() {
        local
    } else {
        std::env::current_dir()?.join(local)
    };

    let (io_thread_tx, io_thread_rx) = tokio::sync::mpsc::unbounded_channel();
    let io_thread = tokio::task::spawn_blocking(move || io_thread(io_thread_rx));

    let background = !args.no_background;

    josh_proxy::service::create_repo(&local, None)?;
    // The proxy serves many concurrent transactions and should keep the cache hot rather than
    // reopen it in the gaps between them, so pin the sled db open for the whole process.
    josh_core::cache::SledCacheBackend::new(&local).pin()?;

    let packflow_config = josh_proxy::housekeeping::PackflowConfig {
        soft_packs: args.packflow_soft_packs,
        hard_packs: args.packflow_hard_packs,
        memory_high_mib: args.packflow_memory_high_mib,
        admission_timeout: std::time::Duration::from_millis(args.packflow_admission_timeout_ms),
        retry_base: std::time::Duration::from_millis(args.packflow_retry_base_ms),
        ..Default::default()
    };
    let (housekeeping, housekeeping_shutdown) = if background || args.gc {
        let (actor, shutdown) = josh_proxy::housekeeping::Actor::new(
            local.clone(),
            args.gc,
            background,
            packflow_config,
        )?;
        (Some(actor), Some(shutdown))
    } else {
        josh_proxy::housekeeping::configure_without_maintenance(&local, packflow_config)?;
        (None, None)
    };

    let proxy_service = make_service()
        .port(args.port)
        .repo_path(&local)
        .remotes(&args.remote)
        .require_auth(args.require_auth)
        .cache_duration(args.cache_duration)
        .io_thread_tx(io_thread_tx)
        .maybe_filter_prefix(args.filter_prefix)
        .maybe_poll_user(args.poll_user)
        .http_retry(args.http_retry)
        .call()?;

    // Create axum router
    let app = josh_proxy::service::make_service_router(proxy_service.clone());

    let addr: SocketAddr = format!("[::]:{}", args.port).parse()?;
    let listener = make_listener(addr)?;

    // Housekeeping runs as its own task so that a repack in flight when the shutdown below
    // is requested is awaited instead of being dropped with the select! branch.
    let mut housekeeping_task = housekeeping.map(|actor| tokio::spawn(actor.run()));

    let server_future = async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(shutdown_signal(housekeeping_shutdown))
            .await
            .context("Server error")
    };

    eprintln!("Now listening on {}", addr);

    if !background && !args.gc {
        eprintln!(
            "Background maintenance and continuous packflow are disabled; client flushes fail explicitly at the hard limit instead of waiting"
        );
    }

    let wait_for_housekeeping = if background {
        let task = housekeeping_task
            .as_mut()
            .expect("housekeeping runs in background mode");
        tokio::select! {
            r = task => {
                eprintln!("run_housekeeping exited: {:?}", r);
                false
            }
            r = run_polling(proxy_service.clone()) => {
                eprintln!("run_polling exited: {:?}", r);
                false
            }
            r = server_future => {
                eprintln!("http server exited: {:?}", r);
                true
            }
        }
    } else {
        let r = server_future.await;
        eprintln!("http server exited: {:?}", r);
        true
    };

    if wait_for_housekeeping && let Some(task) = housekeeping_task {
        let r = task.await;
        eprintln!("run_housekeeping exited: {:?}", r);
    }

    // Drop our last reference to the proxy service so that the io thread's
    // sender is dropped and `io_thread.await` below can return.
    drop(proxy_service);

    // Once sender is dropped, IO thread will finish
    io_thread.await?;

    Ok(0)
}

fn repo_update_from_env() -> anyhow::Result<crate::RepoUpdate> {
    let repo_update = std::env::var("JOSH_REPO_UPDATE").context("JOSH_REPO_UPDATE not set")?;

    serde_json::from_str(&repo_update).context("Failed to parse JOSH_REPO_UPDATE")
}

fn update_hook(refname: &str, old: &str, new: &str) -> anyhow::Result<i32> {
    let mut repo_update = repo_update_from_env()?;

    repo_update
        .refs
        .insert(refname.to_owned(), (old.to_owned(), new.to_owned()));

    let client = reqwest::blocking::Client::builder().timeout(None).build()?;
    let resp = client
        .post(format!("http://localhost:{}/repo_update", repo_update.port))
        .json(&repo_update)
        .send();

    match resp {
        Ok(resp) => {
            let success = resp.status().is_success();
            println!("upstream: response status: {}", resp.status());

            match resp.text() {
                Ok(text) if text.trim().is_empty() => {
                    println!("upstream: no response body");
                }
                Ok(text) => {
                    println!("upstream: response body:\n\n{}", text);
                }
                Err(err) => {
                    println!("upstream: warn: failed to read response body: {:?}", err);
                }
            }

            if success { Ok(0) } else { Ok(1) }
        }
        Err(err) => {
            tracing::warn!("/repo_update request failed {:?}", err);
            Ok(1)
        }
    }
}

/// Bind the listener dual-stack: a bare [::] socket accepts IPv4 on Linux, where bindv6only
/// defaults off, but is v6-only on Windows.
fn make_listener(addr: SocketAddr) -> anyhow::Result<tokio::net::TcpListener> {
    let socket = socket2::Socket::new(
        socket2::Domain::IPV6,
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    )?;
    socket.set_only_v6(false)?;
    socket.bind(&addr.into())?;
    socket.listen(1024)?;
    socket.set_nonblocking(true)?;
    Ok(tokio::net::TcpListener::from_std(socket.into())?)
}

/// The hook this process was invoked as, for the Windows shim hooks. On unix the hooks are
/// symlinks and argv[0] names them, so the environment is not consulted.
fn hook_from_env() -> Option<&'static str> {
    #[cfg(windows)]
    {
        static JOSH_PROXY_HOOK: std::sync::LazyLock<Option<String>> =
            std::sync::LazyLock::new(|| std::env::var("JOSH_PROXY_HOOK").ok());
        JOSH_PROXY_HOOK.as_deref()
    }

    #[cfg(not(windows))]
    {
        None
    }
}

fn pre_receive_hook() -> anyhow::Result<i32> {
    let repo_update = repo_update_from_env()?;

    let push_options_path = std::path::PathBuf::from(repo_update.git_dir)
        .join("refs/namespaces")
        .join(repo_update.git_ns)
        .join("push_options");

    let push_option_count: usize = std::env::var("GIT_PUSH_OPTION_COUNT")?.parse()?;

    let mut push_options = HashMap::<String, serde_json::Value>::new();
    for i in 0..push_option_count {
        let push_option = std::env::var(format!("GIT_PUSH_OPTION_{}", i))?;
        if let Some((key, value)) = push_option.split_once("=") {
            push_options.insert(key.into(), value.into());
        } else {
            push_options.insert(push_option, true.into());
        }
    }

    std::fs::write(push_options_path, serde_json::to_string(&push_options)?)?;

    Ok(0)
}

fn main() -> std::process::ExitCode {
    let _flush_guard = josh_core::memodb::FlushGuard::new();
    // josh-proxy creates a symlink to itself as a git update hook.
    // When it gets called by git as that hook, the binary name will end
    // end in "/update" and this will not be a new server.
    // The update hook will then make a http request back to the main
    // process to do the actual computation while taking advantage of the
    // cached data already loaded into the main process's memory.
    if let [a0, a1, a2, a3, ..] = &std::env::args().collect::<Vec<_>>().as_slice()
        && (a0.ends_with("/update") || hook_from_env() == Some("update"))
    {
        return std::process::ExitCode::from(update_hook(a1, a2, a3).unwrap_or(1) as u8);
    }

    if let [a0, ..] = &std::env::args().collect::<Vec<_>>().as_slice()
        && (a0.ends_with("/pre-receive") || hook_from_env() == Some("pre-receive"))
    {
        eprintln!("josh-proxy: pre-receive hook");
        return std::process::ExitCode::from(match pre_receive_hook() {
            Ok(code) => code,
            Err(e) => {
                eprintln!("josh-proxy: pre-receive hook failed: {}", e);
                1
            }
        } as u8);
    }

    let args = josh_proxy::cli::Args::parse();
    let exit_code = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let tracer_provider = init_trace();
            let exit_code = run_proxy(args).await.unwrap_or(1);

            if let Some(tracer_provider) = tracer_provider {
                tracer_provider
                    .shutdown()
                    .expect("failed to shutdown tracer");
            }

            exit_code
        });

    std::process::ExitCode::from(exit_code as u8)
}
