//! Sends an image file to a server's web address, for `/image`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Bytes;
use hyper::header::{AUTHORIZATION, HOST};
use hyper::{Request, StatusCode};
use hyper_util::rt::TokioIo;
use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use url::{Host, Url};

use crate::link::Target;
use crate::{net, picture};

/// The server does not wait for longer either.
const PATIENCE: Duration = Duration::from_secs(300);
/// Larger files are not even read. Some get smaller by being cleaned.
const MAX_FILE: u64 = 200_000_000;
const MAX_ANSWER: usize = 4096;
const ENDINGS: [&str; 5] = ["png", "jpg", "jpeg", "gif", "webp"];

/// An image to be uploaded, and what the server said about that.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upload {
    pub id: u64,
    /// As entered by the user.
    pub path: String,
    /// The address of the web client.
    pub web: String,
    pub permit: String,
    /// Bytes accepted.
    pub most: usize,
}

/// Returns the address of the image.
pub async fn upload(upload: Upload, server: Target) -> Result<String> {
    let images = address(&upload.web, server.address.is_local())?;
    let (path, most) = (locate(&upload.path), upload.most);
    let content = tokio::task::spawn_blocking(move || read(&path, most)).await??;
    let id = timeout(PATIENCE, send(&images, &upload.permit, content, &server))
        .await
        .context("it took too long")??;
    Ok(format!("{images}/{id}"))
}

/// Where to send images. The server tells us, so it is not to be trusted with
/// sending them in the clear, or to a program on this machine.
fn address(web: &str, server_is_local: bool) -> Result<Url> {
    let web = Url::parse(web).context("the server gave a wrong address")?;
    let local = match web.host() {
        Some(Host::Domain(name)) => name == "localhost",
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    ensure!(
        server_is_local || !local,
        "the server gave an address on this machine"
    );
    ensure!(
        web.scheme() == "https" || (web.scheme() == "http" && local),
        "the server's web address is not secure"
    );
    web.join("images")
        .context("the server gave a wrong address")
}

fn read(path: &Path, most: usize) -> Result<Vec<u8>> {
    let about = std::fs::metadata(path)?;
    // Reading from others could take forever.
    ensure!(about.is_file(), "this is not a file");
    ensure!(about.len() <= MAX_FILE, "the file is too large");
    let content = picture::clean(std::fs::read(path)?)?;
    ensure!(
        content.len() <= most,
        "it has {:.1} MB, and the server accepts {:.1}",
        content.len() as f64 / 1e6,
        most as f64 / 1e6
    );
    Ok(content)
}

async fn send(images: &Url, permit: &str, content: Vec<u8>, server: &Target) -> Result<String> {
    let host = images.host_str().context("the address has no host")?;
    let port = images.port_or_known_default().unwrap_or(443);
    // Addresses of IPv6 have brackets in a URL only.
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    let stream = TcpStream::connect((bare, port))
        .await
        .with_context(|| format!("cannot connect to {host}"))?;
    if images.scheme() != "https" {
        return post(stream, images, permit, content).await;
    }
    let tls = TlsConnector::from(Arc::new(net::tls_config(server.ca_file.as_ref())?));
    let name = ServerName::try_from(bare.to_owned())?;
    let stream = tls.connect(name, stream).await;
    let stream = stream.with_context(|| format!("no secure connection to {host}"))?;
    post(stream, images, permit, content).await
}

async fn post<S>(stream: S, images: &Url, permit: &str, content: Vec<u8>) -> Result<String>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, connection) =
        hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
    let host = &images[url::Position::BeforeHost..url::Position::AfterPort];
    let request = Request::post(images.path())
        .header(HOST, host)
        .header(AUTHORIZATION, format!("Bearer {permit}"))
        .body(Full::new(Bytes::from(content)))?;
    let exchange = async {
        let response = sender.send_request(request).await?;
        let status = response.status();
        let body = Limited::new(response.into_body(), MAX_ANSWER);
        let body = body.collect().await.map(|body| body.to_bytes());
        let text = String::from_utf8_lossy(&body.unwrap_or_default())
            .trim()
            .to_owned();
        let is_id = text.len() == 32 && text.bytes().all(|b| b.is_ascii_hexdigit());
        match status {
            StatusCode::CREATED if is_id => Ok(text),
            // From a proxy in front of the server, unlike the rest.
            StatusCode::PAYLOAD_TOO_LARGE => bail!("the server finds it too large"),
            _ if text.is_empty() || text.contains('<') || text.contains('\n') => {
                bail!("the server answered {status}")
            }
            _ => bail!("{text}"),
        }
    };
    // The connection does its work only while it is polled.
    tokio::pin!(exchange);
    tokio::select! {
        answer = &mut exchange => answer,
        _ = connection => exchange.await,
    }
}

/// Understands how terminals write a file that is dropped on them.
fn locate(text: &str) -> PathBuf {
    let text = text.trim();
    if let Some(path) = Url::parse(text)
        .ok()
        .filter(|url| url.scheme() == "file")
        .and_then(|url| url.to_file_path().ok())
    {
        return path;
    }
    let path = expand(text);
    if path.exists() {
        return path;
    }
    for quote in ['\'', '"'] {
        let inner = text.strip_prefix(quote).and_then(|t| t.strip_suffix(quote));
        if let Some(inner) = inner {
            return expand(&inner.replace(r"'\''", "'"));
        }
    }
    let mut plain = String::new();
    let mut characters = text.chars();
    while let Some(c) = characters.next() {
        plain.extend(if c == '\\' {
            characters.next()
        } else {
            Some(c)
        });
    }
    let unescaped = expand(&plain);
    if unescaped.exists() { unescaped } else { path }
}

/// Replaces `~` by the home directory.
fn expand(text: &str) -> PathBuf {
    match text.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => std::env::home_dir().map_or_else(
            || text.into(),
            |home| home.join(rest.trim_start_matches('/')),
        ),
        _ => text.into(),
    }
}

/// Directories and images whose path starts like this, for completion.
pub fn matching(start: &str) -> Vec<String> {
    let (directory, name) = match start.rfind('/') {
        Some(slash) => start.split_at(slash + 1),
        None => ("", start),
    };
    let place = if directory.is_empty() {
        PathBuf::from(".")
    } else {
        expand(directory)
    };
    let Ok(entries) = std::fs::read_dir(place) else {
        return Vec::new();
    };
    let mut found: Vec<String> = entries
        .flatten()
        .filter_map(|entry| {
            let found = entry.file_name().into_string().ok()?;
            let hidden = found.starts_with('.') && !name.starts_with('.');
            if hidden || !found.starts_with(name) || found.contains(char::is_control) {
                return None;
            }
            let path = entry.path();
            if path.is_dir() {
                return Some(format!("{directory}{found}/"));
            }
            let ending = path.extension()?.to_str()?;
            let known = ENDINGS.iter().any(|e| ending.eq_ignore_ascii_case(e));
            known.then(|| format!("{directory}{found}"))
        })
        .collect();
    found.sort();
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::Address;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn where_images_may_go() {
        let at = |web, local| address(web, local).map(String::from).ok();
        let images = |text: &str| Some(text.to_owned());
        assert_eq!(at("https://a.b/", false), images("https://a.b/images"));
        assert_eq!(at("https://a.b/c/", false), images("https://a.b/c/images"));
        assert_eq!(
            at("http://localhost:8067/", true),
            images("http://localhost:8067/images")
        );
        assert_eq!(at("http://127.0.0.1:8067/", false), None);
        assert_eq!(at("https://[::1]/", false), None);
        assert_eq!(at("http://a.b/", true), None);
        assert_eq!(at("file:///etc", true), None);
        assert_eq!(at("", true), None);
    }

    #[test]
    fn finding_files() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_str().unwrap();
        for name in ["my cat.PNG", "my.txt", ".my.png", "it's.gif"] {
            std::fs::write(directory.path().join(name), "x").unwrap();
        }
        std::fs::create_dir(directory.path().join("my trip")).unwrap();
        let cat = directory.path().join("my cat.PNG");
        for text in [
            format!("{root}/my cat.PNG"),
            format!(" '{root}/my cat.PNG' "),
            format!("\"{root}/my cat.PNG\""),
            format!("{root}/my\\ cat.PNG"),
            format!("file://{root}/my%20cat.PNG"),
        ] {
            assert_eq!(locate(&text), cat, "{text}");
        }
        let quoted = format!(r"'{root}/it'\''s.gif'");
        assert_eq!(locate(&quoted), directory.path().join("it's.gif"));
        assert_eq!(locate("~/x"), std::env::home_dir().unwrap().join("x"));
        assert_eq!(
            matching(&format!("{root}/my")),
            [format!("{root}/my cat.PNG"), format!("{root}/my trip/")]
        );
        assert!(matching("/nowhere/at/all").is_empty());
    }

    /// Uploads to a server that gives this answer, and returns what it got.
    async fn attempt(answer: &'static str, most: usize) -> (Result<String>, String) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("a.gif");
        std::fs::write(&path, "GIF89a-content").unwrap();
        let job = Upload {
            id: 1,
            path: path.to_str().unwrap().into(),
            web: format!("http://127.0.0.1:{port}/chat/"),
            permit: "secret".into(),
            most,
        };
        let server = Target {
            address: Address {
                host: "localhost".into(),
                port: 1,
            },
            tls: false,
            ca_file: None,
        };
        let serve = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut got = Vec::new();
            while !got.ends_with(b"-content") {
                assert!(stream.read_buf(&mut got).await.unwrap() > 0);
            }
            stream.write_all(answer.as_bytes()).await.unwrap();
            String::from_utf8(got).unwrap()
        };
        let upload = upload(job, server);
        tokio::pin!(upload);
        tokio::select! {
            result = &mut upload => (result, String::new()),
            got = serve => (upload.await, got),
        }
    }

    #[tokio::test]
    async fn uploading() {
        let created =
            "HTTP/1.1 201 Created\r\nContent-Length: 32\r\n\r\n0123456789abcdef0123456789abcdef";
        let (result, got) = attempt(created, 100).await;
        let url = result.unwrap();
        assert!(url.ends_with("/chat/images/0123456789abcdef0123456789abcdef"));
        assert!(got.starts_with("POST /chat/images HTTP/1.1\r\n"), "{got}");
        let got = got.to_lowercase();
        assert!(got.contains("authorization: bearer secret\r\n"), "{got}");
        assert!(got.contains("content-length: 14\r\n"), "{got}");
        assert!(got.contains("host: 127.0.0.1:"), "{got}");

        for (answer, error) in [
            (
                "HTTP/1.1 507 x\r\nContent-Length: 8\r\n\r\nNo room\n",
                "No room",
            ),
            (
                "HTTP/1.1 413 x\r\nContent-Length: 6\r\n\r\n<html>",
                "the server finds it too large",
            ),
            (
                "HTTP/1.1 502 x\r\nContent-Length: 6\r\n\r\n<html>",
                "the server answered 502 Bad Gateway",
            ),
            (
                "HTTP/1.1 201 x\r\nContent-Length: 0\r\n\r\n",
                "the server answered 201 Created",
            ),
        ] {
            let (result, _) = attempt(answer, 100).await;
            assert_eq!(result.unwrap_err().to_string(), error);
        }
        let (result, got) = attempt(created, 10).await;
        assert!(result.is_err() && got.is_empty(), "too large to be sent");
    }
}
