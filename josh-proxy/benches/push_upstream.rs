use josh_proxy::service::{make_service, make_service_router};

use axum::response::IntoResponse;
use axum::{Router, extract::Request, response::Response, routing::any};
use clap::Parser;
use josh_proxy::TmpGitNamespace;
use reqwest::StatusCode;

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
struct Args {
    #[arg(long)]
    upstream_dir: std::path::PathBuf,

    #[arg(long)]
    proxy_dir: std::path::PathBuf,

    #[arg(long)]
    local_dir: std::path::PathBuf,

    /// Source ref to use for benchmark
    #[arg(long, default_value = "refs/heads/master")]
    source_ref: String,

    /// Ignore --bench flag passed by cargo bench
    #[arg(long)]
    bench: bool,

    /// Path to josh-proxy binary for git hooks
    #[arg(long)]
    josh_proxy_path: std::path::PathBuf,
}

async fn git_handler(upstream_dir: std::path::PathBuf, req: Request) -> Response {
    let path = req.uri().path().to_string();

    // Strip /repo.git prefix if present, since GIT_PROJECT_ROOT points to the repo itself
    let git_path = path.strip_prefix("/repo.git").unwrap_or(&path);

    let mut cmd = tokio::process::Command::new("git");
    cmd.arg("http-backend");
    cmd.current_dir(&upstream_dir);
    cmd.env("GIT_PROJECT_ROOT", &upstream_dir);
    cmd.env("GIT_HTTP_EXPORT_ALL", "1");
    cmd.env("PATH_INFO", git_path);

    let (response, stream) = match axum_cgi::do_cgi(req, cmd, None).await {
        Ok((r, s)) => (r, s),
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };

    response
        .body(axum::body::Body::from_stream(stream))
        .expect("failed to build response")
        .into_response()
}

async fn start_git_server(upstream_dir: &std::path::Path) -> tokio::task::JoinHandle<()> {
    std::process::Command::new("git")
        .arg("-C")
        .arg(upstream_dir)
        .args(["config", "http.receivepack", "true"])
        .status()
        .expect("Failed to configure upstream repo");

    let upstream_dir = upstream_dir.to_path_buf();
    let git_app = Router::new().route(
        "/{*path}",
        any(move |req| git_handler(upstream_dir.clone(), req)),
    );

    let git_listener = tokio::net::TcpListener::bind("127.0.0.1:8001")
        .await
        .expect("Failed to bind git server");

    tokio::spawn(async move {
        axum::serve(git_listener, git_app)
            .await
            .expect("Git server error");
    })
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let repo_path = args.proxy_dir;

    josh_proxy::service::create_repo(&repo_path, Some(&args.josh_proxy_path))
        .expect("Failed to create repo");
    josh_core::cache::SledCacheBackend::new(&repo_path)
        .pin()
        .expect("Failed to load cache");

    let git_server_task = start_git_server(&args.upstream_dir).await;
    let (io_tx, mut io_rx) = tokio::sync::mpsc::unbounded_channel();

    let io_task = tokio::task::spawn_blocking(move || {
        while let Some(josh_proxy::service::IoCleanup { repo_path, name }) = io_rx.blocking_recv() {
            TmpGitNamespace::cleanup(&repo_path, &name);
        }
    });

    let proxy_task = {
        let proxy_service = make_service()
            .port(8000)
            .repo_path(&repo_path)
            .remotes(&[josh_proxy::cli::Remote::Http(
                "http://127.0.0.1:8001".to_string(),
            )])
            .io_thread_tx(io_tx)
            .call()
            .expect("failed to build proxy service");

        let app = make_service_router(proxy_service);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:8000")
            .await
            .expect("Failed to bind");

        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("Server error");
        })
    };

    let source_repo = gix::open(&args.local_dir)?;
    let current_commit = source_repo
        .rev_parse_single(args.source_ref.as_str())?
        .object()?
        .peel_to_commit()?;
    let current_commit_oid = current_commit.id().detach();
    let tree_oid = current_commit.tree_id()?.detach();

    let sig = gix::actor::Signature {
        name: "Benchmark".into(),
        email: "benchmark@example.com".into(),
        time: gix::date::Time::now_local_or_utc(),
    };
    let mut committer_time = gix::date::parse::TimeBuf::default();
    let mut author_time = gix::date::parse::TimeBuf::default();
    let new_commit_oid = source_repo
        .commit_as(
            sig.to_ref(&mut committer_time),
            sig.to_ref(&mut author_time),
            "refs/heads/benchmark",
            "Benchmark commit",
            tree_oid,
            [current_commit_oid],
        )?
        .detach();

    println!("Created benchmark commit: {}", new_commit_oid);
    let branch = args
        .source_ref
        .strip_prefix("refs/heads/")
        .unwrap_or(args.source_ref.as_str());

    let start = std::time::Instant::now();
    let output = tokio::process::Command::new("git")
        .arg("-C")
        .arg(&args.local_dir)
        .arg("push")
        .arg("--force")
        .arg("http://127.0.0.1:8000/repo.git")
        .arg("refs/heads/benchmark")
        .args(["-o", &format!("base={}", branch)])
        .args(["-o", "force"])
        .output()
        .await?;

    let duration = start.elapsed();

    if !output.status.success() {
        println!("Stdout: {}", String::from_utf8_lossy(&output.stdout));
        println!("Stderr: {}", String::from_utf8_lossy(&output.stderr));
    } else {
        println!("Push completed in {:?}", duration);
    }

    proxy_task.abort();
    git_server_task.abort();
    io_task.await?;

    Ok(())
}
