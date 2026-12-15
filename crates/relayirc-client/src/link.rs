//! Keeps the client connected: the current connection, or progress towards the
//! next one.

use std::hash::{BuildHasher, Hasher, RandomState};
use std::path::PathBuf;
use std::pin::Pin;
use std::time::Duration;

use anyhow::Result;
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep_until};

use crate::net::{self, Address, Connection, NetEvent};
use crate::upload::{Upload, upload};

const FIRST_DELAY: Duration = Duration::from_secs(2);
const MAX_DELAY: Duration = Duration::from_secs(120);
/// A connection that lasted this long was healthy, so retries start over.
const STABLE: Duration = Duration::from_secs(30);

/// Where and how to connect.
#[derive(Debug, Clone)]
pub struct Target {
    pub address: Address,
    pub tls: bool,
    pub ca_file: Option<PathBuf>,
}

impl Target {
    pub async fn connect(self) -> Result<Connection> {
        net::connect(&self.address, self.tls, self.ca_file.as_ref()).await
    }
}

enum State {
    Up {
        connection: Connection,
        since: Instant,
    },
    Waiting(Instant),
    Connecting(Pin<Box<dyn Future<Output = Result<Connection>>>>),
    /// Waiting for the user to ask for a connection.
    Down,
}

pub enum LinkEvent {
    Net(NetEvent),
    /// Connecting succeeded.
    Connected,
    /// Connecting failed.
    Failed(String),
    /// An image has an address now, or there was a problem.
    Uploaded(u64, Result<String, String>),
}

pub struct Link {
    target: Target,
    state: State,
    /// Reconnections scheduled since the last healthy connection.
    attempts: u32,
    /// Images on their way. They have their own connections.
    uploads: JoinSet<LinkEvent>,
}

impl Link {
    pub fn new(target: Target, connection: Connection) -> Self {
        Self {
            target,
            state: up(connection),
            attempts: 0,
            uploads: JoinSet::new(),
        }
    }

    /// One that is yet to be established.
    pub fn connecting(target: Target) -> Self {
        let mut link = Self {
            target,
            state: State::Down,
            attempts: 0,
            uploads: JoinSet::new(),
        };
        link.connect_now();
        link
    }

    pub fn connection(&mut self) -> Option<&mut Connection> {
        match &mut self.state {
            State::Up { connection, .. } => Some(connection),
            _ => None,
        }
    }

    /// Waits for the next event. Dropping the future loses nothing: progress
    /// is kept in `self`.
    pub async fn next(&mut self) -> LinkEvent {
        tokio::select! {
            event = advance(&mut self.state, &self.target) => event,
            Some(Ok(event)) = self.uploads.join_next() => event,
        }
    }

    pub fn upload(&mut self, image: Upload) {
        let target = self.target.clone();
        self.uploads.spawn(async move {
            let id = image.id;
            let result = upload(image, target).await;
            LinkEvent::Uploaded(id, result.map_err(|error| format!("{error:#}")))
        });
    }

    /// Drops any connection and schedules the next, returning the delay.
    pub fn retry_later(&mut self) -> Duration {
        if matches!(&self.state, State::Up { since, .. } if since.elapsed() >= STABLE) {
            self.attempts = 0;
        }
        let delay = backoff(self.attempts, random_fraction());
        self.attempts = self.attempts.saturating_add(1);
        self.state = State::Waiting(Instant::now() + delay);
        delay
    }

    /// Drops any connection and stays disconnected.
    pub fn give_up(&mut self) {
        self.state = State::Down;
    }

    /// Starts connecting, unless already connected or trying.
    pub fn connect_now(&mut self) {
        if matches!(self.state, State::Waiting(_) | State::Down) {
            self.state = connecting(&self.target);
        }
    }
}

/// Waits for what happens next to the connection.
async fn advance(state: &mut State, target: &Target) -> LinkEvent {
    loop {
        match state {
            State::Up { connection, .. } => {
                let event = connection.events.recv().await;
                return LinkEvent::Net(
                    event.unwrap_or_else(|| NetEvent::Closed("Connection lost".into())),
                );
            }
            State::Waiting(until) => {
                sleep_until(*until).await;
                *state = connecting(target);
            }
            State::Connecting(attempt) => {
                let result = attempt.await;
                // Replaced at once: a finished future must not be polled.
                *state = State::Down;
                return match result {
                    Ok(connection) => {
                        *state = up(connection);
                        LinkEvent::Connected
                    }
                    Err(error) => LinkEvent::Failed(format!("{error:#}")),
                };
            }
            State::Down => std::future::pending().await,
        }
    }
}

fn connecting(target: &Target) -> State {
    State::Connecting(Box::pin(target.clone().connect()))
}

fn up(connection: Connection) -> State {
    State::Up {
        connection,
        since: Instant::now(),
    }
}

/// Doubles up to a limit, then takes off up to a quarter at random, so that
/// clients cut off together do not all return together.
fn backoff(attempts: u32, random: f64) -> Duration {
    let delay = FIRST_DELAY
        .saturating_mul(2_u32.saturating_pow(attempts))
        .min(MAX_DELAY);
    delay.mul_f64(1.0 - random * 0.25)
}

/// A number from 0 to 1. The standard library seeds its hashers randomly, which
/// is good enough for jitter.
fn random_fraction() -> f64 {
    f64::from(RandomState::new().build_hasher().finish() as u32) / f64::from(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn backoff_grows_to_a_limit() {
        let seconds = |n| backoff(n, 0.0).as_secs();
        assert_eq!(
            [0, 1, 2, 5, 6, 40, u32::MAX].map(seconds),
            [2, 4, 8, 64, 120, 120, 120]
        );
        assert_eq!(backoff(1, 1.0), Duration::from_secs(3));
        assert!((0.0..=1.0).contains(&random_fraction()));
    }

    #[tokio::test]
    async fn reconnects_after_the_server_hangs_up() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = Target {
            address: Address {
                host: "127.0.0.1".into(),
                port: listener.local_addr().unwrap().port(),
            },
            tls: false,
            ca_file: None,
        };
        let connection = target.clone().connect().await.unwrap();
        let mut link = Link::new(target, connection);
        drop(listener.accept().await.unwrap());
        assert!(matches!(
            link.next().await,
            LinkEvent::Net(NetEvent::Closed(_))
        ));

        assert!(link.retry_later() <= FIRST_DELAY);
        assert!(
            link.retry_later() > FIRST_DELAY,
            "short-lived links back off"
        );
        assert!(link.connection().is_none());
        link.connect_now();
        assert!(matches!(link.next().await, LinkEvent::Connected));
        let (mut peer, _) = listener.accept().await.unwrap();
        peer.write_all(b"PING x\r\n").await.unwrap();
        assert!(matches!(
            link.next().await,
            LinkEvent::Net(NetEvent::Message(_))
        ));

        link.give_up();
        assert_eq!(
            peer.read(&mut [0; 8]).await.unwrap(),
            0,
            "the old socket is closed"
        );
        drop(listener);
        link.connect_now();
        assert!(matches!(link.next().await, LinkEvent::Failed(_)));
    }
}
