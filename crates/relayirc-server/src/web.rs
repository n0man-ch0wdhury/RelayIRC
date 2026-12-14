//! Just enough HTTP for the web client, a few static files served on the
//! WebSocket port, and for the metrics.

use std::io::Cursor;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use tokio::io::{
    AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, Chain, Join, ReadHalf, WriteHalf,
};
use tokio::time::timeout;
use tracing::debug;

use crate::metrics::Metrics;

/// The longest request accepted, up to the end of its headers.
const MAX_HEAD: usize = 16 * 1024;
const MAX_HEADERS: usize = 100;

const HTML: &str = "text/html; charset=utf-8";
const FILES: [(&str, &str, &str); 6] = [
    ("/", HTML, include_str!("../web/index.html")),
    ("/index.html", HTML, include_str!("../web/index.html")),
    (
        "/style.css",
        "text/css; charset=utf-8",
        include_str!("../web/style.css"),
    ),
    (
        "/app.js",
        "text/javascript; charset=utf-8",
        include_str!("../web/app.js"),
    ),
    (
        "/irc.js",
        "text/javascript; charset=utf-8",
        include_str!("../web/irc.js"),
    ),
    (
        "/format.js",
        "text/javascript; charset=utf-8",
        include_str!("../web/format.js"),
    ),
];

/// Only the page's own files may run, and it may only talk to its own server.
/// So even a mistake in showing messages would not let them run code.
const HEADERS: &str = "Content-Security-Policy: default-src 'none'; script-src 'self'; \
     style-src 'self'; connect-src 'self'; img-src data:; base-uri 'none'; form-action 'none'; \
     frame-ancestors 'none'\r\n\
     X-Content-Type-Options: nosniff\r\n\
     Referrer-Policy: no-referrer\r\n\
     Cache-Control: no-cache\r\n\
     Connection: close\r\n";

/// A stream whose first bytes have been read already, and are read again.
pub type Rewound<S> = Join<Chain<Cursor<Vec<u8>>, ReadHalf<S>>, WriteHalf<S>>;

fn rewind<S: AsyncRead + AsyncWrite>(head: Vec<u8>, stream: S) -> Rewound<S> {
    let (reader, writer) = tokio::io::split(stream);
    tokio::io::join(Cursor::new(head).chain(reader), writer)
}

pub struct Request {
    pub method: String,
    pub path: String,
    /// It asks for another protocol, such as WebSocket.
    upgrade: bool,
}

/// Answers a request for a file. Anything asking for a WebSocket is returned
/// untouched, and so is everything if `enabled` is false.
pub async fn serve<S>(mut stream: S, enabled: bool) -> Result<Option<Rewound<S>>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut head = Vec::new();
    if enabled {
        let request = read_request(&mut stream, &mut head).await?;
        if !request.as_ref().is_some_and(|r| r.upgrade) {
            send(stream, request, |r| respond(&r.method, &r.path)).await?;
            return Ok(None);
        }
    }
    Ok(Some(rewind(head, stream)))
}

/// Answers a single request with what `respond` makes of its path.
pub async fn answer<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    respond: impl FnOnce(&Request) -> String,
) -> Result<()> {
    let request = read_request(&mut stream, &mut Vec::new()).await?;
    send(stream, request, respond).await
}

/// Reads into `head`, up to the end of the headers or a little further. `None`
/// if this is not a proper request.
async fn read_request<S: AsyncRead + Unpin>(
    stream: &mut S,
    head: &mut Vec<u8>,
) -> Result<Option<Request>> {
    loop {
        let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
        let mut request = httparse::Request::new(&mut headers);
        match request.parse(head) {
            Ok(httparse::Status::Complete(_)) => {
                debug!(method = request.method, path = request.path, "web request");
                let mut names = request.headers.iter().map(|header| header.name);
                return Ok(Some(Request {
                    method: request.method.unwrap_or_default().into(),
                    path: request.path.unwrap_or_default().into(),
                    upgrade: names.any(|name| name.eq_ignore_ascii_case("upgrade")),
                }));
            }
            Ok(httparse::Status::Partial) if head.len() < MAX_HEAD => {}
            _ => return Ok(None),
        }
        let read = stream.read_buf(head).await?;
        ensure!(read > 0, "closed during the request");
    }
}

async fn send<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    request: Option<Request>,
    respond: impl FnOnce(&Request) -> String,
) -> Result<()> {
    let response = match &request {
        Some(request) => respond(request),
        None => response("400 Bad Request", "text/plain", "Bad request\n", true),
    };
    let sent = async {
        stream.write_all(response.as_bytes()).await?;
        stream.shutdown().await
    };
    sent.await.context("cannot send the response")?;
    // Closing with unread input would reset the connection, and could destroy
    // the response on its way.
    let mut sink = [0; 1024];
    let drain = async { while matches!(stream.read(&mut sink).await, Ok(n) if n > 0) {} };
    let _ = timeout(Duration::from_millis(500), drain).await;
    Ok(())
}

/// The metrics, for any request to `/metrics`.
pub fn metrics_page(request: &Request, metrics: &Metrics) -> String {
    let path = request.path.split('?').next().unwrap_or_default();
    match (request.method.as_str(), path) {
        ("GET" | "HEAD", "/metrics") => {
            let kind = "text/plain; version=0.0.4; charset=utf-8";
            response("200 OK", kind, &metrics.render(), request.method == "GET")
        }
        _ => response("404 Not Found", "text/plain", "See /metrics\n", true),
    }
}

fn respond(method: &str, target: &str) -> String {
    let with_body = method != "HEAD";
    if !matches!(method, "GET" | "HEAD") {
        return response(
            "405 Method Not Allowed",
            "text/plain",
            "Not allowed\n",
            true,
        );
    }
    let path = target.split('?').next().unwrap_or_default();
    match FILES.iter().find(|(name, ..)| *name == path) {
        Some((_, kind, body)) => response("200 OK", kind, body, with_body),
        None => response("404 Not Found", "text/plain", "Not found\n", with_body),
    }
}

fn response(status: &str, kind: &str, body: &str, with_body: bool) -> String {
    let length = body.len();
    let body = if with_body { body } else { "" };
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {length}\r\n{HEADERS}\r\n{body}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn ask(request: &str) -> String {
        let (mut near, far) = tokio::io::duplex(1 << 20);
        near.write_all(request.as_bytes()).await.unwrap();
        near.shutdown().await.unwrap();
        let passed_on = serve(far, true).await.unwrap().is_some();
        assert!(!passed_on);
        let mut answer = String::new();
        near.read_to_string(&mut answer).await.unwrap();
        answer
    }

    #[tokio::test]
    async fn files() {
        let page = ask("GET /?x=1 HTTP/1.1\r\nHost: a\r\n\r\n").await;
        assert!(page.starts_with("HTTP/1.1 200 OK\r\n"), "{page}");
        assert!(page.contains("Content-Security-Policy: default-src 'none';"));
        assert!(page.ends_with(FILES[0].2));
        let head = ask("HEAD /app.js HTTP/1.1\r\n\r\n").await;
        assert!(head.contains("text/javascript") && head.ends_with("\r\n\r\n"));
        for (request, status) in [
            ("GET /../Cargo.toml HTTP/1.1\r\n\r\n", "404"),
            ("POST / HTTP/1.1\r\n\r\n", "405"),
            ("NICK alice\r\nUSER a 0 * :a\r\n", "400"),
        ] {
            let answer = ask(request).await;
            assert!(
                answer.starts_with(&format!("HTTP/1.1 {status} ")),
                "{answer}"
            );
        }
        let endless = format!("GET / HTTP/1.1\r\nx: {}", "x".repeat(MAX_HEAD));
        assert!(ask(&endless).await.starts_with("HTTP/1.1 400 "));
    }

    #[tokio::test]
    async fn websockets_are_passed_on_whole() {
        let request = "GET / HTTP/1.1\r\nUpgrade: websocket\r\n\r\nmore";
        for enabled in [true, false] {
            let (mut near, far) = tokio::io::duplex(1024);
            near.write_all(request.as_bytes()).await.unwrap();
            near.shutdown().await.unwrap();
            let mut stream = serve(far, enabled).await.unwrap().unwrap();
            let mut read = String::new();
            stream.read_to_string(&mut read).await.unwrap();
            assert_eq!(read, request);
        }
    }
}
