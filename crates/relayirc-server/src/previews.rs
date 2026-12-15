//! What a linked page says about itself: its title and description.
//!
//! The server opens addresses here that strangers have chosen. It must not
//! become their way into the network it runs in, so it connects to public
//! addresses only, and to the very address that was checked. Looking a name up
//! again for the connection could give another answer.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use http_body_util::{BodyExt, Empty};
use hyper::body::Bytes;
use hyper::header::{ACCEPT, ACCEPT_ENCODING, CONTENT_TYPE, HOST, HeaderMap, LOCATION, USER_AGENT};
use hyper::{Request, StatusCode};
use hyper_util::rt::TokioIo;
use relayirc_proto::truncate_utf8;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpStream, lookup_host};
use tokio::sync::Semaphore;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tracing::debug;
use url::{Host, Url};

/// For everything: looking up, connecting, redirects and reading.
const PATIENCE: Duration = Duration::from_secs(8);
const MAX_REDIRECTS: usize = 3;
/// Some pages have their description far down.
const MAX_PAGE: usize = 1024 * 1024;
const MAX_FETCHES: usize = 8;
/// In bytes, so that each fits a line.
const MAX_TITLE: usize = 200;
const MAX_DESCRIPTION: usize = 300;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preview {
    /// Where the page really is. What it calls itself could be a lie.
    pub host: String,
    pub title: String,
    pub description: String,
}

pub struct Fetcher {
    tls: TlsConnector,
    fetches: Semaphore,
    /// For tests, whose pages are on this machine.
    anywhere: bool,
}

impl Fetcher {
    pub fn new(anywhere: bool) -> Result<Self> {
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(Self {
            tls: TlsConnector::from(Arc::new(config)),
            fetches: Semaphore::new(MAX_FETCHES),
            anywhere,
        })
    }

    /// `None` if there is nothing to show, for whatever reason.
    pub async fn preview(&self, url: Url) -> Option<Preview> {
        let _turn = self.fetches.acquire().await.ok()?;
        match timeout(PATIENCE, self.follow(url)).await {
            Ok(Ok(preview)) => preview,
            Ok(Err(error)) => {
                debug!("no preview: {error:#}");
                None
            }
            Err(_) => None,
        }
    }

    async fn follow(&self, mut url: Url) -> Result<Option<Preview>> {
        for _ in 0..=MAX_REDIRECTS {
            let host = url.host_str().unwrap_or_default().to_owned();
            match self.get(&url).await? {
                Answer::Page(page) => return Ok(describe(&page, host)),
                // Checked like the first one.
                Answer::Moved(to) => url = url.join(&to).context("redirected to nowhere")?,
            }
        }
        bail!("too many redirects")
    }

    async fn get(&self, url: &Url) -> Result<Answer> {
        let secure = match url.scheme() {
            "https" => true,
            "http" => false,
            _ => bail!("not a web address"),
        };
        ensure!(
            url.username().is_empty() && url.password().is_none(),
            "has a password"
        );
        let host = url.host().context("has no host")?;
        let port = url.port_or_known_default().context("has no port")?;
        ensure!(self.anywhere || matches!(port, 80 | 443), "unusual port");
        let addresses: Vec<SocketAddr> = match host {
            Host::Ipv4(ip) => vec![(ip, port).into()],
            Host::Ipv6(ip) => vec![(ip, port).into()],
            Host::Domain(name) => lookup_host((name, port)).await?.collect(),
        };
        ensure!(
            self.anywhere || addresses.iter().all(|a| is_public(a.ip())),
            "not a public address"
        );
        // Tries one after the other. There is no further lookup.
        let stream = TcpStream::connect(&*addresses).await?;
        if !secure {
            return request(stream, url).await;
        }
        let name = match host {
            Host::Ipv4(ip) => ServerName::from(IpAddr::V4(ip)),
            Host::Ipv6(ip) => ServerName::from(IpAddr::V6(ip)),
            Host::Domain(name) => ServerName::try_from(name.to_owned())?,
        };
        request(self.tls.connect(name, stream).await?, url).await
    }
}

enum Answer {
    Page(String),
    Moved(String),
}

async fn request<S>(stream: S, url: &Url) -> Result<Answer>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, connection) = hyper::client::conn::http1::Builder::new()
        .max_buf_size(64 * 1024)
        .handshake(TokioIo::new(stream))
        .await?;
    let host = url.host_str().unwrap_or_default();
    let request = Request::get(&url[url::Position::BeforePath..url::Position::AfterQuery])
        .header(
            HOST,
            match url.port() {
                Some(port) => format!("{host}:{port}"),
                None => host.to_owned(),
            },
        )
        .header(USER_AGENT, "RelayIRC-LinkPreview/1")
        .header(ACCEPT, "text/html")
        .header(ACCEPT_ENCODING, "identity")
        .body(Empty::<Bytes>::new())?;
    let exchange = async {
        let mut response = sender.send_request(request).await?;
        let status = response.status();
        if status.is_redirection() && status != StatusCode::NOT_MODIFIED {
            let to = header(response.headers(), LOCATION).context("redirected to nowhere")?;
            return Ok(Answer::Moved(to.to_owned()));
        }
        ensure!(status == StatusCode::OK, "answered {status}");
        let kind = header(response.headers(), CONTENT_TYPE).unwrap_or_default();
        ensure!(
            kind.trim_start()
                .to_ascii_lowercase()
                .starts_with("text/html"),
            "not a page"
        );
        let mut page: Vec<u8> = Vec::new();
        while let Some(frame) = response.frame().await {
            let Ok(data) = frame?.into_data() else {
                continue;
            };
            let searched = page.len().saturating_sub(b"</head".len());
            let room = MAX_PAGE - page.len();
            page.extend_from_slice(&data[..data.len().min(room)]);
            let mut recent = page[searched..].windows(b"</head".len());
            if page.len() == MAX_PAGE || recent.any(|end| end.eq_ignore_ascii_case(b"</head")) {
                break;
            }
        }
        Ok(Answer::Page(String::from_utf8_lossy(&page).into_owned()))
    };
    // The connection does its work only while it is polled. It may also end
    // right after the last byte, with the answer still to be read.
    tokio::pin!(exchange);
    tokio::select! {
        answer = &mut exchange => answer,
        _ = connection => exchange.await,
    }
}

fn header(headers: &HeaderMap, name: hyper::header::HeaderName) -> Option<&str> {
    headers.get(name)?.to_str().ok()
}

/// Whether an address belongs to the internet at large, and not to a machine, a
/// local network or a special purpose.
fn is_public(address: IpAddr) -> bool {
    match address.to_canonical() {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => is_public_v6(ip),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    !matches!(
        ip.octets(),
        [0 | 10 | 127 | 224.., ..]
            | [100, 64..=127, ..]
            | [169, 254, ..]
            | [172, 16..=31, ..]
            | [192, 0, 0 | 2, _]
            | [192, 88, 99, _]
            | [192, 168, ..]
            | [198, 18 | 19, ..]
            | [198, 51, 100, _]
            | [203, 0, 113, _]
            // Looks public, but gives machines at Azure their configuration.
            | [168, 63, 129, 16]
    )
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    // Everything public is in 2000::/3. Within that, some ranges are for
    // documentation, or lead to an IPv4 address by a detour.
    !matches!(
        ip.segments(),
        [0..=0x1fff | 0x4000.., ..]
            | [0x2001, 0..=0x01ff, ..]
            | [0x2001, 0x0db8, ..]
            | [0x2002, ..]
            | [0x3fff, 0..=0x0fff, ..]
    )
}

/// Finds the title and description in a page, which may be cut off or garbage.
fn describe(page: &str, host: String) -> Option<Preview> {
    let (mut title, mut heading) = (String::new(), String::new());
    let (mut description, mut summary) = (String::new(), String::new());
    let mut rest = page;
    while let Some(start) = rest.find('<') {
        rest = &rest[start + 1..];
        if let Some(comment) = rest.strip_prefix("!--") {
            rest = comment.split_once("-->").map_or("", |(_, after)| after);
            continue;
        }
        let end = rest
            .find(|c: char| !c.is_ascii_alphanumeric() && c != '/')
            .unwrap_or(rest.len());
        let name = rest[..end].to_ascii_lowercase();
        rest = &rest[end..];
        match name.as_str() {
            "/head" | "body" => break,
            // Their content is not markup.
            "script" | "style" | "title" => {
                let (_, after) = attributes(rest);
                let (content, after) = until_closed(after, &name);
                if name == "title" && title.is_empty() {
                    title = plain(content, MAX_TITLE);
                }
                rest = after;
            }
            "meta" => {
                let (attributes, after) = attributes(rest);
                rest = after;
                let get = |wanted: &str| {
                    let mut all = attributes.iter();
                    all.find(|(name, _)| name.eq_ignore_ascii_case(wanted))
                        .map(|(_, value)| *value)
                };
                let Some(about) = get("property").or_else(|| get("name")) else {
                    continue;
                };
                let (into, most) = match about.to_ascii_lowercase().as_str() {
                    "og:title" => (&mut heading, MAX_TITLE),
                    "og:description" => (&mut summary, MAX_DESCRIPTION),
                    "description" => (&mut description, MAX_DESCRIPTION),
                    _ => continue,
                };
                if into.is_empty() {
                    *into = plain(get("content").unwrap_or_default(), most);
                }
            }
            _ => {}
        }
    }
    let first = |a: String, b: String| if a.is_empty() { b } else { a };
    let preview = Preview {
        host,
        title: first(heading, title),
        description: first(summary, description),
    };
    (!preview.title.is_empty()).then_some(preview)
}

/// Splits after the end tag of an element whose content is text.
fn until_closed<'a>(text: &'a str, name: &str) -> (&'a str, &'a str) {
    let mut from = 0;
    while let Some(at) = text[from..].find("</") {
        let (start, tag) = (from + at, from + at + 2);
        let closes = text.get(tag..tag + name.len());
        if closes.is_some_and(|found| found.eq_ignore_ascii_case(name)) {
            return (&text[..start], &text[tag + name.len()..]);
        }
        from = tag;
    }
    (text, "")
}

/// The attributes of a tag, after its name, and what comes after the tag.
fn attributes(mut rest: &str) -> (Vec<(&str, &str)>, &str) {
    let mut found = Vec::new();
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == '/');
        if rest.is_empty() {
            return (found, rest);
        }
        if let Some(after) = rest.strip_prefix('>') {
            return (found, after);
        }
        let ends_name = |c: char| c.is_ascii_whitespace() || matches!(c, '=' | '>' | '/');
        // At least one character, so that a stray '=' does not go on forever.
        let first = rest.chars().next().map_or(0, char::len_utf8);
        let end = rest[first..]
            .find(ends_name)
            .map_or(rest.len(), |end| first + end);
        let name = &rest[..end];
        rest = rest[end..].trim_start();
        let Some(value) = rest.strip_prefix('=') else {
            found.push((name, ""));
            continue;
        };
        let value = value.trim_start();
        let quote = value.chars().next().filter(|c| matches!(c, '"' | '\''));
        let (value, after) = match quote {
            Some(quote) => value[1..].split_once(quote).unwrap_or((&value[1..], "")),
            None => value.split_at(
                value
                    .find(|c: char| c.is_ascii_whitespace() || c == '>')
                    .unwrap_or(value.len()),
            ),
        };
        found.push((name, value));
        rest = after;
    }
}

/// Text in one line, without markup codes, and not too long.
fn plain(text: &str, most: usize) -> String {
    // Enough to fill it, however much is written as codes.
    let decoded = decode(truncate_utf8(text, most * 10));
    // Written in another encoding than UTF-8.
    if decoded.contains('\u{fffd}') {
        return String::new();
    }
    let words: Vec<&str> = decoded
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|word| !word.is_empty())
        .collect();
    let line = words.join(" ");
    if line.len() <= most {
        return line;
    }
    format!("{}…", truncate_utf8(&line, most - 3).trim_end())
}

/// Replaces character references, of the named ones only the common ones.
fn decode(text: &str) -> String {
    let mut decoded = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('&') {
        decoded.push_str(&rest[..start]);
        rest = &rest[start..];
        let name = rest[1..].split_once(';').map(|(name, _)| name);
        let character = name.filter(|name| name.len() <= 8).and_then(|name| {
            if let Some(number) = name.strip_prefix('#') {
                let code = match number.strip_prefix(['x', 'X']) {
                    Some(digits) => u32::from_str_radix(digits, 16),
                    None => number.parse(),
                };
                return char::from_u32(code.ok()?);
            }
            Some(match name {
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                "nbsp" => ' ',
                "ndash" => '–',
                "mdash" => '—',
                "hellip" => '…',
                "lsquo" => '‘',
                "rsquo" => '’',
                "ldquo" => '“',
                "rdquo" => '”',
                "middot" => '·',
                "bull" => '•',
                "raquo" => '»',
                "laquo" => '«',
                "copy" => '©',
                _ => return None,
            })
        });
        match (character, name) {
            (Some(character), Some(name)) => {
                decoded.push(character);
                rest = &rest[name.len() + 2..];
            }
            _ => {
                decoded.push('&');
                rest = &rest[1..];
            }
        }
    }
    decoded + rest
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_internet_is_public() {
        for private in [
            "0.0.0.0",
            "10.1.2.3",
            "100.64.0.1",
            "100.100.100.200",
            "127.0.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "172.31.255.255",
            "192.0.0.1",
            "192.0.2.1",
            "192.168.1.1",
            "198.18.0.1",
            "224.0.0.1",
            "255.255.255.255",
            "168.63.129.16",
            "::",
            "::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::127.0.0.1",
            "64:ff9b::a00:1",
            "fc00::1",
            "fd12::1",
            "fe80::1",
            "ff02::1",
            "2001::1",
            "2001:db8::1",
            "2002:7f00:1::",
            "3fff::1",
        ] {
            assert!(!is_public(private.parse().unwrap()), "{private}");
        }
        for public in [
            "1.1.1.1",
            "100.63.0.1",
            "172.32.0.1",
            "192.167.0.1",
            "::ffff:1.1.1.1",
            "2606:4700::1111",
            "2a00:1450::1",
            "2001:4860::1",
        ] {
            assert!(is_public(public.parse().unwrap()), "{public}");
        }
    }

    #[tokio::test]
    async fn private_addresses_are_refused_however_they_are_written() {
        let fetcher = Fetcher::new(false).unwrap();
        for url in [
            "http://127.0.0.1/",
            "http://2130706433/",
            "http://0x7f.1/",
            "http://localhost/",
            "http://[::1]/",
            "http://[::ffff:169.254.169.254]/latest/meta-data",
        ] {
            let Err(error) = fetcher.get(&Url::parse(url).unwrap()).await else {
                panic!("{url}");
            };
            assert_eq!(error.to_string(), "not a public address", "{url}");
        }
        for url in [
            "ftp://1.1.1.1/",
            "http://1.1.1.1:22/",
            "http://user@1.1.1.1/",
            "file:///etc/passwd",
        ] {
            assert!(fetcher.get(&Url::parse(url).unwrap()).await.is_err());
        }
    }

    fn read(page: &str) -> Option<(String, String)> {
        describe(page, "a.b".into()).map(|p| (p.title, p.description))
    }

    fn pair(title: &str, description: &str) -> Option<(String, String)> {
        Some((title.into(), description.into()))
    }

    #[test]
    fn titles_and_descriptions() {
        let page = "<!doctype html><HTML><head><!-- <title>no</title> -->
            <script>'<title>nor this</title>'</script>
            <Title lang=en>\n  Crabs &amp; \n&#8220;co&#x201d; &bogus; </TITLE>
            <meta name=description content='About > crabs'></head><title>late</title>";
        assert_eq!(read(page), pair("Crabs & “co” &bogus;", "About > crabs"));
        let page = r#"<title>T</title><meta content="Better" property="og:title"/>
            <meta name="description" content="d"><meta property="og:description" content="D">"#;
        assert_eq!(read(page), pair("Better", "D"));
        assert_eq!(read("<meta name=description content=x>"), None);
        assert_eq!(read("<title>caf\u{fffd}</title>"), None, "not UTF-8");
        assert_eq!(
            read("<title>a\r\nQUIT\u{0} b</title>"),
            pair("a QUIT b", "")
        );
        let (long, _) = read(&format!("<title>{}</title>", "é ".repeat(900))).unwrap();
        assert!(long.len() <= MAX_TITLE && long.ends_with('…'));
    }

    #[test]
    fn garbage_does_no_harm() {
        let page = "<title é='\"><meta = == name='description' content=\"é<title>x</title><!-- </é &#xffffffff; &;";
        for (start, _) in page.char_indices() {
            for (end, _) in page.char_indices().filter(|(end, _)| *end >= start) {
                read(&page[start..end]);
            }
        }
        let started = std::time::Instant::now();
        for part in [
            "<",
            "</",
            "<meta ",
            "<meta a=\"",
            "<title>",
            "<!--",
            "&",
            "= ",
        ] {
            read(&part.repeat(MAX_PAGE / part.len()));
            read(&format!("<title>{}", part.repeat(MAX_PAGE / part.len())));
        }
        assert!(started.elapsed() < Duration::from_secs(20), "quadratic");
    }
}
