//! One client connection: a read loop, a write loop, and the rules for how
//! they end.
//!
//! Only the hub closes a connection. When the read side ends first (EOF, ping
//! timeout) it reports that to the hub, which removes the client and then
//! signals `close`, so there is a single teardown path.

use std::io;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use bytes::{Bytes, BytesMut};
use futures_util::StreamExt;
use relayirc_proto::{Frame, FrameError, Limits, LineCodec, MessageRef, ParseError};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, watch};
use tokio::time::{Duration, Instant, sleep, sleep_until, timeout};
use tokio_util::codec::{Decoder, FramedRead};

use crate::config::Config;
use crate::hub::{ClientId, HubEvent, NewClient, RejectReason};
use crate::metrics::Metrics;
use crate::rate_limit::TokenBucket;

/// Upper bound on bytes moved from the SendQ into the socket write buffer.
const WRITE_BATCH: usize = 16 * 1024;
/// What a part of an encrypted message counts for, in messages.
const ENCRYPTED_PART: f64 = 0.2;

/// The hub's instruction to end a connection.
#[derive(Debug, Clone)]
pub struct Close {
    /// Sent to the client as `ERROR :<reason>`.
    pub reason: String,
    /// Whether to deliver queued messages first. False for slow consumers,
    /// whose queue is the problem.
    pub drain: bool,
}

type CloseSignal = watch::Receiver<Option<Close>>;

async fn closed(signal: &mut CloseSignal) -> Close {
    match signal.wait_for(Option::is_some).await {
        Ok(close) => close.clone(),
        Err(_) => None,
    }
    // The hub itself is gone.
    .unwrap_or_else(|| Close {
        reason: "Server shutting down".into(),
        drain: true,
    })
}

/// Who is on the other end of a connection.
#[derive(Debug, Clone)]
pub struct Peer {
    pub address: IpAddr,
    /// The address as shown in hostmasks.
    pub host: String,
    /// The address, or the /64 network for IPv6, where single addresses are
    /// free to change. Used to count login attempts.
    pub network: String,
    /// Whether the connection uses TLS.
    pub secure: bool,
    /// Whether passwords are safe from eavesdroppers: TLS, or the same machine.
    pub private: bool,
}

/// Serves one connection until it is fully closed.
pub async fn run<S>(
    stream: S,
    id: ClientId,
    peer: Peer,
    hub: mpsc::Sender<HubEvent>,
    config: Arc<Config>,
    metrics: Arc<Metrics>,
) where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (reader, writer) = tokio::io::split(stream);
    let (out, sendq) = mpsc::channel(config.sendq);
    let (close_tx, mut close) = watch::channel(None);
    let tags_enabled = Arc::new(AtomicBool::new(false));

    let connect = HubEvent::Connect(NewClient {
        id,
        peer,
        out: out.clone(),
        close: close_tx,
        tags_enabled: tags_enabled.clone(),
    });
    if hub.send(connect).await.is_err() {
        return;
    }

    let write_task = tokio::spawn({
        let (hub, close, config) = (hub.clone(), close.clone(), config.clone());
        async move {
            if let Err(error) = write_loop(writer, sendq, close, config.flush_timeout).await {
                let reason = format!("Write error: {}", error.kind());
                let _ = hub.send(HubEvent::Disconnect { id, reason }).await;
            }
        }
    });

    let codec = SessionCodec {
        inner: LineCodec::new(Limits::BASE),
        tags_enabled,
    };
    let mut frames = FramedRead::new(reader, codec);
    if let Some(reason) =
        read_loop(&mut frames, &mut close, id, &out, &hub, &config, &metrics).await
    {
        // If the hub is gone, `close` resolves anyway.
        let _ = hub.send(HubEvent::Disconnect { id, reason }).await;
    }
    let _ = write_task.await;
    linger(frames.into_inner()).await;
}

/// Reads until the peer goes away (`Some(reason)`) or the hub closes the
/// connection (`None`).
async fn read_loop<R: AsyncRead + Unpin>(
    frames: &mut FramedRead<R, SessionCodec>,
    close: &mut CloseSignal,
    id: ClientId,
    out: &mpsc::Sender<Bytes>,
    hub: &mpsc::Sender<HubEvent>,
    config: &Config,
    metrics: &Metrics,
) -> Option<String> {
    let mut last_heard = Instant::now();
    let mut ping_sent: Option<Instant> = None;
    let mut bucket = TokenBucket::new(config.rate, config.burst, last_heard);

    loop {
        let deadline = match ping_sent {
            Some(sent) => sent + config.pong_timeout,
            None => last_heard + config.ping_interval,
        };
        let frame = tokio::select! {
            biased;
            _ = closed(close) => return None,
            frame = frames.next() => frame,
            () = sleep_until(deadline) => {
                if ping_sent.is_some() {
                    return Some("Ping timeout".into());
                }
                // A full queue needs no handling: the client is not reading,
                // so the timeout will catch it.
                let _ = out.try_send(Bytes::from(format!("PING :{}\r\n", config.server_name)));
                ping_sent = Some(Instant::now());
                continue;
            }
        };
        let frame = match frame {
            None => return Some("Connection closed".into()),
            Some(Err(FrameError::Unterminated)) => return Some("Line too long".into()),
            Some(Err(FrameError::Io(error))) => {
                return Some(format!("Read error: {}", error.kind()));
            }
            Some(Ok(frame)) => frame,
        };
        // Any complete line proves the peer is alive, not only PONG.
        last_heard = Instant::now();
        ping_sent = None;

        // Over the limit, stop reading rather than discard: TCP pushes back on
        // the sender and nothing is lost.
        let delay = match &frame {
            // A single message takes many of these, several for each device.
            Frame::Line(line) if line.starts_with(b"ENCRYPTED PART ") => {
                bucket.take_part(last_heard, ENCRYPTED_PART)
            }
            _ => bucket.take(last_heard),
        };
        if !delay.is_zero() {
            metrics.throttled.add(1);
            tokio::select! {
                _ = closed(close) => return None,
                () = sleep(delay) => {}
            }
        }

        let event = match &frame {
            Frame::TooLong => HubEvent::Reject {
                id,
                reason: RejectReason::TooLong,
            },
            Frame::Line(line) => match MessageRef::parse_bytes(line) {
                Ok(message) => HubEvent::Command {
                    id,
                    message: message.to_owned(),
                },
                Err(ParseError::InvalidUtf8) => HubEvent::Reject {
                    id,
                    reason: RejectReason::InvalidUtf8,
                },
                Err(_) => continue,
            },
        };
        if hub.send(event).await.is_err() {
            return None;
        }
    }
}

/// Moves the SendQ to the socket until told to close, then says goodbye.
async fn write_loop<W: AsyncWrite + Unpin>(
    mut writer: W,
    mut sendq: mpsc::Receiver<Bytes>,
    mut close: CloseSignal,
    flush_timeout: Duration,
) -> io::Result<()> {
    let mut buf = BytesMut::new();
    let mut flushed = true;
    let close = loop {
        tokio::select! {
            biased;
            close = closed(&mut close) => break close,
            result = write_step(&mut writer, &mut sendq, &mut buf, &mut flushed) => result?,
        }
    };

    if close.drain {
        while let Ok(chunk) = sendq.try_recv() {
            buf.extend_from_slice(&chunk);
        }
    } else if let Some(newline) = buf.iter().position(|&b| b == b'\n') {
        // Finish the line in flight so that ERROR starts on a fresh one.
        buf.truncate(newline + 1);
    }
    buf.extend_from_slice(format!("ERROR :{}\r\n", close.reason).as_bytes());
    let goodbye = async {
        writer.write_all(&buf).await?;
        writer.shutdown().await
    };
    // The client is already gone from the hub, so failure here is not news.
    let _ = timeout(flush_timeout, goodbye).await;
    Ok(())
}

/// Makes one unit of progress: write, else flush, else fetch more to write.
///
/// Each branch has a single cancel-safe await, so a blocked socket cannot delay
/// the close signal, and `buf` always holds exactly what is still unsent.
async fn write_step<W: AsyncWrite + Unpin>(
    writer: &mut W,
    sendq: &mut mpsc::Receiver<Bytes>,
    buf: &mut BytesMut,
    flushed: &mut bool,
) -> io::Result<()> {
    if !buf.is_empty() {
        if writer.write_buf(buf).await? == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        *flushed = false;
    } else if !*flushed {
        writer.flush().await?;
        *flushed = true;
    } else {
        match sendq.recv().await {
            Some(chunk) => buf.extend_from_slice(&chunk),
            // Every sender is gone, so only the close signal can follow.
            None => std::future::pending().await,
        }
        while buf.len() < WRITE_BATCH
            && let Ok(chunk) = sendq.try_recv()
        {
            buf.extend_from_slice(&chunk);
        }
    }
    Ok(())
}

/// Reads and discards briefly after the final write. Closing a socket with
/// unread input makes the kernel send RST, which can destroy the ERROR line
/// before the client sees it.
async fn linger<R: AsyncRead + Unpin>(mut reader: R) {
    let mut sink = [0; 1024];
    let drain = async { while matches!(reader.read(&mut sink).await, Ok(n) if n > 0) {} };
    let _ = timeout(Duration::from_millis(500), drain).await;
}

/// A [`LineCodec`] whose limits follow the client's `message-tags` capability.
struct SessionCodec {
    inner: LineCodec,
    tags_enabled: Arc<AtomicBool>,
}

impl Decoder for SessionCodec {
    type Item = Frame;
    type Error = FrameError;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Frame>, FrameError> {
        // Read here, not between frames: the capability can be granted while a
        // read is already pending.
        self.inner
            .set_limits(if self.tags_enabled.load(Ordering::Relaxed) {
                Limits::TAGGED
            } else {
                Limits::BASE
            });
        self.inner.decode(src)
    }

    fn decode_eof(&mut self, src: &mut BytesMut) -> Result<Option<Frame>, FrameError> {
        self.inner.decode_eof(src)
    }
}
