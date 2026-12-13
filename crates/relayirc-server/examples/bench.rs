//! Measures parser speed and end-to-end channel fan-out on loopback.
//!
//! ```text
//! cargo run --release -p relayirc-server --example bench -- [members] [messages]
//! ```
//!
//! One sender posts to a channel of `members` receivers, pausing for a PING
//! round trip every 32 messages so that the SendQ limit is not the thing
//! being measured. Server and clients share the machine and the runtime.

use std::hint::black_box;
use std::time::Duration;

use anyhow::{Context, Result};
use relayirc_proto::{Message, MessageRef};
use relayirc_server::{Config, Server};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

const WINDOW: usize = 32;

async fn until(stream: &mut BufReader<TcpStream>, marker: &str) -> Result<()> {
    let mut line = String::new();
    loop {
        line.clear();
        anyhow::ensure!(stream.read_line(&mut line).await? > 0, "disconnected");
        if line.contains(marker) {
            return Ok(());
        }
    }
}

fn parser() -> Result<()> {
    const ROUNDS: u32 = 5_000_000;
    let line = ":alice!~alice@198.51.100.7 PRIVMSG #rust :The quick brown fox jumps over the dog";
    let started = Instant::now();
    for _ in 0..ROUNDS {
        black_box(MessageRef::parse(black_box(line))?);
    }
    println!(
        "parse (borrowed)   {:>8.0} ns/message",
        per(started, ROUNDS)
    );
    let started = Instant::now();
    for _ in 0..ROUNDS {
        black_box(Message::parse(black_box(line))?);
    }
    println!(
        "parse (owned)      {:>8.0} ns/message",
        per(started, ROUNDS)
    );
    let message = Message::parse(line)?;
    let started = Instant::now();
    for _ in 0..ROUNDS {
        black_box(black_box(&message).encode()?);
    }
    println!(
        "encode             {:>8.0} ns/message",
        per(started, ROUNDS)
    );
    Ok(())
}

fn per(started: Instant, rounds: u32) -> f64 {
    started.elapsed().as_nanos() as f64 / f64::from(rounds)
}

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let members: usize = args.next().map_or(Ok(100), |a| a.parse())?;
    let messages: usize = args.next().map_or(Ok(10_000), |a| a.parse())?;
    parser()?;

    let mut server = Server::new(Config {
        rate: 1e9,
        burst: 1e9,
        max_clients: members + 1,
        ..Config::default()
    });
    let addr = server.listen("127.0.0.1:0".parse()?, None).await?;
    let shutdown = CancellationToken::new();
    let running = tokio::spawn(server.run(shutdown.clone()));

    let mut clients = Vec::new();
    for n in 0..=members {
        let stream = TcpStream::connect(addr).await?;
        // Otherwise Nagle's algorithm adds 40 ms that is not the server's.
        stream.set_nodelay(true)?;
        let mut stream = BufReader::new(stream);
        let hello = format!("NICK c{n}\r\nUSER c{n} 0 * :c\r\nJOIN #bench\r\n");
        stream.write_all(hello.as_bytes()).await?;
        until(&mut stream, " 366 ").await?;
        clients.push(stream);
    }
    let mut sender = clients.pop().context("no sender")?;

    let started = Instant::now();
    let mut tasks = Vec::new();
    for mut client in clients {
        tasks.push(tokio::spawn(async move {
            let mut line = String::new();
            let mut latencies = Vec::with_capacity(messages);
            while latencies.len() < messages {
                line.clear();
                anyhow::ensure!(client.read_line(&mut line).await? > 0, "disconnected");
                if let Some((_, sent)) = line.split_once(" PRIVMSG #bench :") {
                    let sent = Duration::from_nanos(sent.trim_end().parse()?);
                    latencies.push(started.elapsed().saturating_sub(sent));
                }
            }
            Ok(latencies)
        }));
    }
    for n in 0..messages {
        let line = format!("PRIVMSG #bench :{}\r\n", started.elapsed().as_nanos());
        sender.write_all(line.as_bytes()).await?;
        if n % WINDOW == WINDOW - 1 {
            sender.write_all(b"PING x\r\n").await?;
            until(&mut sender, " PONG ").await?;
        }
    }
    let mut latencies = Vec::new();
    for task in tasks {
        latencies.extend(task.await??);
    }
    let elapsed = started.elapsed().as_secs_f64();
    latencies.sort_unstable();
    let percentile = |p: usize| latencies[(latencies.len() - 1) * p / 100].as_secs_f64() * 1e3;
    println!("fan-out            {members} members, {messages} messages in {elapsed:.2} s");
    println!(
        "deliveries         {:>8.0} /s",
        latencies.len() as f64 / elapsed
    );
    println!(
        "latency            p50 {:.2} ms, p99 {:.2} ms",
        percentile(50),
        percentile(99)
    );

    shutdown.cancel();
    running.await?;
    Ok(())
}
