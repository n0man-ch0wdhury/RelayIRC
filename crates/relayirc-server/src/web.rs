//! Just enough HTTP for the web client, a few static files served on the
//! WebSocket port, for the images shared there, and for the metrics.

use std::io::Cursor;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use std::sync::Arc;
use tokio::io::{
    AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, Chain, Join, ReadHalf, WriteHalf,
};
use tokio::time::timeout;
use tracing::{debug, warn};

use crate::images::{self, Images, Refusal};
use crate::metrics::Metrics;

/// The longest request accepted, up to the end of its headers.
const MAX_HEAD: usize = 16 * 1024;
const MAX_HEADERS: usize = 100;

const HTML: &str = "text/html; charset=utf-8";
const FILES: [(&str, &str, &str); 7] = [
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
    (
        "/picture.js",
        "text/javascript; charset=utf-8",
        include_str!("../web/picture.js"),
    ),
];

/// Only the page's own files may run, and it may only talk to its own server.
/// So even a mistake in showing messages would not let them run code.
const HEADERS: &str = "Content-Security-Policy: default-src 'none'; script-src 'self'; \
     style-src 'self'; connect-src 'self'; img-src 'self' data:; base-uri 'none'; form-action 'none'; \
     frame-ancestors 'none'\r\n\
     X-Content-Type-Options: nosniff\r\n\
     Referrer-Policy: no-referrer\r\n\
     Cache-Control: no-cache\r\n\
     Connection: close\r\n";

/// For images. Should a browser take one for a page, it could do nothing. They
/// are not kept for long, so that deleting them has an effect.
const IMAGE_HEADERS: &str = "Content-Security-Policy: default-src 'none'; sandbox\r\n\
     X-Content-Type-Options: nosniff\r\n\
     Cross-Origin-Resource-Policy: same-origin\r\n\
     Referrer-Policy: no-referrer\r\n\
     Cache-Control: private, max-age=300\r\n\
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
    /// Bytes that follow the headers.
    length: Option<usize>,
    /// What allows it, as in `Authorization: Bearer <permit>`.
    permit: Option<String>,
}

impl Request {
    /// The path without a query.
    fn file(&self) -> &str {
        self.path.split('?').next().unwrap_or_default()
    }

    fn concerns_images(&self) -> bool {
        self.file() == "/images" || self.file().starts_with("/images/")
    }
}

/// What became of a connection.
pub enum Served<S> {
    /// It is for someone else, and untouched.
    Passed(Rewound<S>),
    Answered,
    /// To be answered with [`serve_image`], which may take longer.
    Image(Request, Rewound<S>),
}

/// Answers a request for a file. Anything asking for a WebSocket is passed on,
/// and so is everything if `enabled` is false.
pub async fn serve<S>(mut stream: S, enabled: bool, images: bool) -> Result<Served<S>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut head = Vec::new();
    if enabled {
        let request = read_request(&mut stream, &mut head).await?;
        let request = match request {
            Some((request, end)) if images && !request.upgrade && request.concerns_images() => {
                head.drain(..end);
                return Ok(Served::Image(request, rewind(head, stream)));
            }
            request => request.map(|(request, _)| request),
        };
        if !request.as_ref().is_some_and(|r| r.upgrade) {
            send(stream, request, |r| respond(&r.method, &r.path)).await?;
            return Ok(Served::Answered);
        }
    }
    Ok(Served::Passed(rewind(head, stream)))
}

/// Answers a single request with what `respond` makes of its path.
pub async fn answer<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    respond: impl FnOnce(&Request) -> String,
) -> Result<()> {
    let request = read_request(&mut stream, &mut Vec::new()).await?;
    send(stream, request.map(|(request, _)| request), respond).await
}

/// Takes in an image, or shows one.
pub async fn serve_image<S>(request: Request, mut stream: S, images: &Arc<Images>) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let with_body = request.method != "HEAD";
    let refusal = |status, text| response(status, "text/plain", text, with_body).into_bytes();
    let Some(_transfer) = images.transfer().await else {
        let text = "Too many images at once. Try again\n";
        return finish(stream, &refusal("503 Service Unavailable", text)).await;
    };
    let answer = match (request.method.as_str(), request.file()) {
        ("POST", "/images") => match take_image(&request, &mut stream, images).await? {
            Ok(id) => response("201 Created", "text/plain", &id, true).into_bytes(),
            Err((status, text)) => refusal(status, text),
        },
        ("GET" | "HEAD", path) => {
            let id = path.strip_prefix("/images/").filter(|id| images::is_id(id));
            let image = match id {
                Some(id) => images.load(id).await.unwrap_or_else(|error| {
                    warn!("cannot read an image: {error:#}");
                    None
                }),
                None => None,
            };
            match image {
                Some(image) => {
                    let (kind, length) = (image.kind, image.content.len());
                    let mut answer = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\n\
                         Content-Length: {length}\r\n{IMAGE_HEADERS}\r\n"
                    )
                    .into_bytes();
                    if with_body {
                        answer.extend(image.content);
                    }
                    answer
                }
                None => refusal("404 Not Found", "There is no such image, or no longer\n"),
            }
        }
        _ => refusal("405 Method Not Allowed", "Not allowed\n"),
    };
    finish(stream, &answer).await
}

/// Receives an image and returns its ID, or else a status and an explanation.
async fn take_image<S: AsyncRead + Unpin>(
    request: &Request,
    stream: &mut S,
    images: &Arc<Images>,
) -> Result<Result<String, (&'static str, &'static str)>> {
    let account = request.permit.as_deref().and_then(|p| images.redeem(p));
    let Some(account) = account else {
        let text = "This needs a permit. See UPLOAD in the protocol\n";
        return Ok(Err(("403 Forbidden", text)));
    };
    let Some(length) = request.length else {
        return Ok(Err(("411 Length Required", "Say how long it is\n")));
    };
    if length > images.limits.size {
        return Ok(Err(("413 Content Too Large", "This image is too large\n")));
    }
    // Grows with what arrives, not with what was announced.
    let mut content = Vec::new();
    stream
        .take(length as u64)
        .read_to_end(&mut content)
        .await
        .context("cannot receive the image")?;
    ensure!(content.len() == length, "closed during the upload");
    Ok(images
        .store(account, content)
        .await?
        .map_err(|refusal| match refusal {
            Refusal::Kind => (
                "415 Unsupported Media Type",
                "Only PNG, JPEG, GIF and WebP images can be shared\n",
            ),
            Refusal::Share => (
                "507 Insufficient Storage",
                "You have shared too many images. Wait until older ones are gone, or delete some\n",
            ),
            Refusal::Full => (
                "507 Insufficient Storage",
                "The server has no room for more images now\n",
            ),
        }))
}

/// Reads into `head`, up to the end of the headers or a little further, and
/// also returns where they end. `None` if this is not a proper request.
async fn read_request<S: AsyncRead + Unpin>(
    stream: &mut S,
    head: &mut Vec<u8>,
) -> Result<Option<(Request, usize)>> {
    loop {
        let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
        let mut request = httparse::Request::new(&mut headers);
        match request.parse(head) {
            Ok(httparse::Status::Complete(end)) => {
                debug!(method = request.method, path = request.path, "web request");
                let header = |name: &str| {
                    let mut headers = request.headers.iter();
                    let header = headers.find(|header| header.name.eq_ignore_ascii_case(name))?;
                    std::str::from_utf8(header.value).ok()
                };
                let permit = header("authorization").and_then(|v| v.strip_prefix("Bearer "));
                let request = Request {
                    method: request.method.unwrap_or_default().into(),
                    path: request.path.unwrap_or_default().into(),
                    upgrade: header("upgrade").is_some(),
                    length: header("content-length").and_then(|length| length.parse().ok()),
                    permit: permit.map(str::to_owned),
                };
                return Ok(Some((request, end)));
            }
            Ok(httparse::Status::Partial) if head.len() < MAX_HEAD => {}
            _ => return Ok(None),
        }
        let read = stream.read_buf(head).await?;
        ensure!(read > 0, "closed during the request");
    }
}

async fn send<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    request: Option<Request>,
    respond: impl FnOnce(&Request) -> String,
) -> Result<()> {
    let response = match &request {
        Some(request) => respond(request),
        None => response("400 Bad Request", "text/plain", "Bad request\n", true),
    };
    finish(stream, response.as_bytes()).await
}

async fn finish<S: AsyncRead + AsyncWrite + Unpin>(mut stream: S, response: &[u8]) -> Result<()> {
    let sent = async {
        stream.write_all(response).await?;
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
    match (request.method.as_str(), request.file()) {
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
        let passed_on = serve(far, true, false).await.unwrap();
        assert!(matches!(passed_on, Served::Answered));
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
            let Served::Passed(mut stream) = serve(far, enabled, true).await.unwrap() else {
                panic!("it was answered");
            };
            let mut read = String::new();
            stream.read_to_string(&mut read).await.unwrap();
            assert_eq!(read, request);
        }
    }
}
