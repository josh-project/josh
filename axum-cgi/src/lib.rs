use axum::body::Body;
use futures::TryStreamExt;
use http::{Request, StatusCode};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio_util::io::ReaderStream;

use std::io;
use std::process::Stdio;
use std::str::FromStr;
use tokio::process::Child;

pub type BodyStream = ReaderStream<BufReader<tokio::process::ChildStdout>>;

async fn copy_request_body_to_stdin(
    req: Request<Body>,
    mut stdin: tokio::process::ChildStdin,
) -> io::Result<()> {
    // Convert axum body to async read
    let data_stream = req.into_body().into_data_stream();
    let stream_of_bytes = TryStreamExt::map_err(data_stream, io::Error::other);
    let async_read = tokio_util::io::StreamReader::new(stream_of_bytes);

    let mut req_body = std::pin::pin!(async_read);

    tokio::io::copy(&mut req_body, &mut stdin).await?;
    stdin.flush().await?;

    Ok(())
}

// Type erased, only relying on drop handler
pub type CgiGuard = Box<dyn Send>;

/// Small helper for child process to avoid manually tracking
/// whether the child has been reaped or not.
struct ReapedOnce {
    child: Child,
    reaped: bool,
}

impl ReapedOnce {
    fn new(child: Child) -> Self {
        Self {
            child,
            reaped: false,
        }
    }

    async fn wait(&mut self) -> io::Result<std::process::ExitStatus> {
        let status = self.child.wait().await?;
        self.reaped = true;
        Ok(status)
    }

    async fn kill(&mut self) -> io::Result<()> {
        if self.reaped {
            return Ok(());
        }

        self.child.kill().await?;
        self.reaped = true;
        Ok(())
    }
}

impl AsMut<Child> for ReapedOnce {
    fn as_mut(&mut self) -> &mut Child {
        &mut self.child
    }
}

async fn monitor_process_completion(
    child: &mut ReapedOnce,
    mut stderr: tokio::process::ChildStderr,
) -> io::Result<()> {
    let mut err_output = Vec::new();
    stderr.read_to_end(&mut err_output).await?;
    let status = child.wait().await?;

    if !status.success() {
        let stderr_str = String::from_utf8_lossy(&err_output);
        tracing::error!(
            status = ?status,
            stderr = %stderr_str,
            "CGI process exited with non-zero status",
        );
    }

    Ok(())
}

pub async fn do_cgi(
    req: Request<Body>,
    cmd: tokio::process::Command,
    guard: Option<CgiGuard>,
) -> io::Result<(http::response::Builder, BodyStream)> {
    let mut cmd = cmd;
    setup_cmd(&mut cmd, &req);

    let mut child = ReapedOnce::new(cmd.spawn()?);
    let (response_tx, response_rx) = tokio::sync::oneshot::channel();

    tokio::spawn(async move {
        let _guard = guard;
        handle_response(req, &mut child, response_tx).await;
        let _ = child.kill().await;
    });

    response_rx
        .await
        .map_err(|_| io::Error::other("CGI task ended before producing a response"))?
}

/// Runs for the whole CGI process lifetime
async fn handle_response(
    req: Request<Body>,
    child: &mut ReapedOnce,
    response_tx: tokio::sync::oneshot::Sender<io::Result<(http::response::Builder, BodyStream)>>,
) {
    let (stderr, response, stream) = match start_response(req, child).await {
        Ok(started) => started,
        Err(error) => {
            let _ = response_tx.send(Err(error));
            return;
        }
    };

    if response_tx.send(Ok((response, stream))).is_err() {
        return;
    }

    if let Err(e) = monitor_process_completion(child, stderr).await {
        tracing::error!("Failed to monitor CGI process: {}", e);
    }
}

/// Runs only while the CGI process is sending out headers
async fn start_response(
    req: Request<Body>,
    child: &mut ReapedOnce,
) -> io::Result<(
    tokio::process::ChildStderr,
    http::response::Builder,
    BodyStream,
)> {
    let stdin = child
        .as_mut()
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("unable to open stdin"))?;
    let stdout = child
        .as_mut()
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("unable to open stdout"))?;
    let stderr = child
        .as_mut()
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("unable to open stderr"))?;

    tokio::spawn(async move {
        match copy_request_body_to_stdin(req, stdin).await {
            Ok(()) => {}
            Err(e) => {
                tracing::error!("Failed to copy request body to CGI stdin: {}", e);
            }
        }
    });

    // Parse headers from stdout
    let mut stdout = BufReader::new(stdout);
    let mut response = http::Response::builder();
    let mut line = String::new();

    while stdout.read_line(&mut line).await.unwrap_or(0) > 0 {
        line = line
            .trim_end_matches('\n')
            .trim_end_matches('\r')
            .to_owned();

        let l: Vec<&str> = line.splitn(2, ": ").collect();
        if l.len() < 2 {
            break;
        }

        if l[0] == "Status" {
            response = response.status(
                StatusCode::from_u16(
                    u16::from_str(l[1].split(' ').next().unwrap_or("500")).unwrap_or(500),
                )
                .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            );
        } else {
            response = response.header(l[0], l[1]);
        }

        line.clear();
    }

    Ok((stderr, response, ReaderStream::new(stdout)))
}

fn setup_cmd(cmd: &mut tokio::process::Command, req: &Request<Body>) {
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd.stdin(Stdio::piped());
    cmd.env("SERVER_SOFTWARE", "axum")
        .env("SERVER_NAME", "localhost") // TODO
        .env("GATEWAY_INTERFACE", "CGI/1.1")
        .env("SERVER_PROTOCOL", "HTTP/1.1") // TODO
        .env("SERVER_PORT", "80") // TODO
        .env("REQUEST_METHOD", format!("{}", req.method()))
        .env("SCRIPT_NAME", "") // TODO
        .env("QUERY_STRING", req.uri().query().unwrap_or(""))
        .env("REMOTE_ADDR", "") // TODO
        .env("AUTH_TYPE", "") // TODO
        .env("REMOTE_USER", "") // TODO
        .env(
            "CONTENT_TYPE",
            req.headers()
                .get(http::header::CONTENT_TYPE)
                .and_then(|x| x.to_str().ok())
                .unwrap_or_default(),
        )
        .env(
            "HTTP_CONTENT_ENCODING",
            req.headers()
                .get(http::header::CONTENT_ENCODING)
                .and_then(|x| x.to_str().ok())
                .unwrap_or_default(),
        )
        .env(
            "CONTENT_LENGTH",
            req.headers()
                .get(http::header::CONTENT_LENGTH)
                .and_then(|x| x.to_str().ok())
                .unwrap_or_default(),
        );
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;

    #[tokio::test]
    async fn guard_lives_until_child_exit_after_stream_drop() {
        struct DropFlag(std::sync::Arc<std::sync::atomic::AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::Release);
            }
        }

        let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let req = http::Request::builder()
            .method("GET")
            .body(Body::empty())
            .unwrap();
        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", "printf 'Content-Type: text/plain\\n\\n'; sleep 0.2"]);
        let (_, stream) = do_cgi(req, cmd, Some(Box::new(DropFlag(dropped.clone()))))
            .await
            .unwrap();
        drop(stream);
        assert!(!dropped.load(std::sync::atomic::Ordering::Acquire));
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        assert!(dropped.load(std::sync::atomic::Ordering::Acquire));
    }

    #[tokio::test]
    async fn run_cmd() {
        let body_content = "a body";

        let req = http::Request::builder()
            .method("GET")
            .uri("/some/file?query=aquery")
            .version(http::Version::HTTP_11)
            .header(http::header::HOST, "localhost:8001")
            .header(http::header::USER_AGENT, "test/2.25.1")
            .header(http::header::ACCEPT, "*/*")
            .header(http::header::ACCEPT_ENCODING, "deflate, gzip, br")
            .header(http::header::ACCEPT_LANGUAGE, "en-US, *;q=0.9")
            .header(http::header::PRAGMA, "no-cache")
            .body(Body::from("\r\na body"))
            .unwrap();

        let mut cmd = tokio::process::Command::new("cat");
        cmd.arg("-");

        let (response_builder, stream) = do_cgi(req, cmd, None).await.unwrap();
        let resp = response_builder.body(Body::from_stream(stream)).unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let body_bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let resp_string = String::from_utf8_lossy(&body_bytes);
        assert_eq!(body_content, resp_string);
    }
}
