//! RelayIRC terminal client: argument parsing and the event loop.

mod app;
mod format;
mod keys;
mod link;
mod net;
mod picture;
mod presence;
mod servers;
mod ui;
mod upload;

use std::io::{self, IsTerminal};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use clap::Parser;
use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, EnableBracketedPaste, EnableFocusChange, Event,
    EventStream,
};
use crossterm::execute;
use crossterm::style::Print;
use futures_util::StreamExt;
use futures_util::future::{join_all, select_all};
use ratatui::DefaultTerminal;
use relayirc_proto::{is_valid_channel, is_valid_nick};
use tokio::sync::mpsc::error::TrySendError;
use tokio::time::{sleep, timeout};

use crate::app::{App, Identity, Login};
use crate::link::{Link, LinkEvent, Target};
use crate::net::{Address, Connection, NetEvent};
use crate::servers::{Change, Place, Servers};

/// Network events handled between redraws, at most.
const EVENT_BATCH: usize = 500;

/// RelayIRC terminal client.
#[derive(Parser)]
#[command(name = "relayirc-client", version)]
struct Args {
    /// Server as HOST or HOST:PORT; the port defaults to 6667, or 6697 with --tls
    #[arg(short, long, default_value = "127.0.0.1")]
    server: String,

    /// Another server, such as ircs://nick@irc.example.org:6697/channel,channel;
    /// may be repeated. Add ?login to log in to the account with that nickname,
    /// and ?ca=FILE to trust only these certificates
    #[arg(long = "also", value_name = "URL")]
    others: Vec<String>,

    /// Nickname
    #[arg(short, long)]
    nick: String,

    /// Username [default: the nickname]
    #[arg(short, long)]
    user: Option<String>,

    /// Channel to join on connecting; may be repeated
    #[arg(short, long = "channel", value_name = "CHANNEL")]
    channels: Vec<String>,

    /// Hide what this person writes; may be repeated
    #[arg(long = "ignore", value_name = "NICK")]
    ignored: Vec<String>,

    /// Alert to messages with this word or phrase, as to your name; may be repeated
    #[arg(long = "alert", value_name = "WORD")]
    alerts: Vec<String>,

    /// Never alert to this channel or conversation; may be repeated
    #[arg(long = "mute", value_name = "CHANNEL|NICK")]
    muted: Vec<String>,

    /// Tell when this person comes and goes; may be repeated
    #[arg(long = "monitor", value_name = "NICK")]
    monitored: Vec<String>,

    /// Ring the terminal's bell for mentions and private messages
    #[arg(long)]
    bell: bool,

    /// Do not let others see that you are typing
    #[arg(long)]
    no_typing: bool,

    /// Where to keep the keys of this device [default: ~/.local/share/relayirc]
    #[arg(long, value_name = "DIRECTORY")]
    data_dir: Option<PathBuf>,

    /// Connect with TLS
    #[arg(long)]
    tls: bool,

    /// Trust only the certificates in this PEM file, for private servers
    #[arg(long, value_name = "FILE", requires = "tls")]
    tls_ca: Option<PathBuf>,

    /// Server password. Prefer the environment variable: command lines are
    /// visible to other local users
    #[arg(long, env = "RELAYIRC_PASSWORD", hide_env_values = true)]
    password: Option<String>,

    /// Log in to this account. The password is asked for, or taken from the
    /// environment variable RELAYIRC_ACCOUNT_PASSWORD
    #[arg(short, long)]
    account: Option<String>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    ensure!(
        is_valid_nick(&args.nick),
        "'{}' is not a valid nickname",
        args.nick
    );
    let user = args.user.unwrap_or_else(|| args.nick.clone());
    ensure!(
        !user.is_empty()
            && !user.contains([' ', '@', '!', ':'])
            && !user.contains(char::is_control),
        "'{user}' is not a valid username"
    );
    let channels: Vec<String> = args
        .channels
        .into_iter()
        .map(|c| {
            if c.starts_with('#') {
                c
            } else {
                format!("#{c}")
            }
        })
        .collect();
    for channel in &channels {
        ensure!(
            is_valid_channel(channel),
            "'{channel}' is not a valid channel name"
        );
    }
    for nick in &args.monitored {
        ensure!(is_valid_nick(nick), "'{nick}' is not a valid nickname");
    }
    ensure!(io::stdout().is_terminal(), "this program needs a terminal");

    let address = Address::parse(&args.server, if args.tls { 6697 } else { 6667 })?;
    let private = args.tls || address.is_local();
    let login = match args.account {
        Some(account) => {
            ensure!(
                private,
                "use --tls with --account, or your password could be read on the way"
            );
            ensure!(
                is_valid_nick(&account),
                "'{account}' is not a valid account"
            );
            let password = match std::env::var("RELAYIRC_ACCOUNT_PASSWORD") {
                Ok(password) => password,
                Err(_) => rpassword::prompt_password(format!("Password for {account}: "))
                    .context("cannot read the password")?,
            };
            Some(Login { account, password })
        }
        None => None,
    };
    let mut others = Vec::new();
    for url in &args.others {
        // The address is repeated only where it cannot hold a password.
        others.push(Place::parse(url).context("--also")?);
    }
    let target = Target {
        address,
        tls: args.tls,
        ca_file: args.tls_ca,
    };
    let identity = Identity {
        nick: args.nick,
        user,
        password: args.password.filter(|p| !p.is_empty()),
        login,
        private,
        channels,
        ignored: args.ignored,
        alerts: args.alerts,
        muted: args.muted,
        monitored: args.monitored,
        data_dir: args.data_dir.or_else(keys::default_directory),
        address: target.address.to_string(),
    };
    let mut app = App::new(&target.address.host, &identity);
    app.bell = args.bell;
    app.tell_typing = !args.no_typing;
    let mut servers = Servers::new(app, target.address.clone(), identity);
    let mut targets = Vec::new();
    for place in others {
        let password = if place.login {
            let nick = servers.check(&place, true)?;
            let prompt = format!("Password for {nick} on {}: ", place.target.address.host);
            Some(rpassword::prompt_password(prompt).context("cannot read the password")?)
        } else {
            None
        };
        targets.push(servers.add(place, password)?);
    }
    // This failure ends the program: it is most likely a typing error.
    let connection = target.clone().connect().await?;
    let mut links = vec![Link::new(target, connection)];
    links.extend(targets.into_iter().map(Link::connecting));

    // `init` also restores the terminal if the program panics.
    let terminal = ratatui::init();
    let pasting = execute!(io::stdout(), EnableBracketedPaste);
    // To know whether the user is looking. Terminals that cannot tell ignore it.
    let _ = execute!(io::stdout(), EnableFocusChange);
    let result = run(terminal, servers, links).await;
    let _ = execute!(io::stdout(), DisableFocusChange);
    if pasting.is_ok() {
        let _ = execute!(io::stdout(), DisableBracketedPaste);
    }
    ratatui::restore();
    result
}

/// `links` are in the order of `servers`.
async fn run(
    mut terminal: DefaultTerminal,
    mut servers: Servers,
    mut links: Vec<Link>,
) -> Result<()> {
    let mut keys = EventStream::new();
    let terminated = termination();
    tokio::pin!(terminated);

    // Where to look first, so that a busy server does not keep others waiting.
    let mut turn = 0;

    while !servers.active_app().should_quit {
        for (app, link) in servers.apps_mut().iter_mut().zip(&mut links) {
            post(app, link);
        }
        terminal
            .draw(|frame| ui::draw(frame, servers.apps(), servers.active()))
            .context("cannot draw")?;
        let page = usize::from(terminal.size().map_or(24, |size| size.height)).max(6) / 2;

        let typing = !servers.active_app().typing().is_empty();

        tokio::select! {
            key = keys.next() => match key {
                Some(Ok(Event::Key(key))) => match servers.on_key(key, page) {
                    Some(Change::Added(target)) => links.push(Link::connecting(target)),
                    Some(Change::Removed(index)) => {
                        let mut app = servers.remove(index);
                        // Its connection closes once this is written.
                        post(&mut app, &mut links.remove(index));
                    }
                    None => {}
                },
                Some(Ok(Event::Paste(text))) => servers.active_app().on_paste(&text),
                Some(Ok(Event::FocusGained)) => servers.focus(true),
                Some(Ok(Event::FocusLost)) => servers.focus(false),
                Some(Ok(_)) => {} // a resize only needs the redraw
                Some(Err(error)) => return Err(error).context("cannot read the keyboard"),
                None => break,
            },
            (index, event) = next(&mut links, turn) => {
                turn = index + 1;
                let (app, link) = (&mut servers.apps_mut()[index], &mut links[index]);
                handle(app, link, event);
                // Redraw once for a burst of messages, not once for each.
                for _ in 0..EVENT_BATCH {
                    let Some(connection) = link.connection() else { break };
                    let Ok(event) = connection.events.try_recv() else { break };
                    handle(app, link, LinkEvent::Net(event));
                }
            }
            // Whoever is typing may stop without telling.
            () = sleep(Duration::from_secs(1)), if typing => {}
            () = &mut terminated => break,
        }
        let mut ring = false;
        for (app, link) in servers.apps_mut().iter_mut().zip(&mut links) {
            ring |= app.take_bell();
            if app.take_reconnect() {
                app.on_link("Connecting");
                link.connect_now();
            }
            for image in app.take_uploads() {
                link.upload(image);
            }
        }
        if ring {
            let _ = execute!(io::stdout(), Print('\u{7}'));
        }
    }

    // Deliver QUIT, then give the servers a moment to close the connections.
    let apps = servers.apps_mut().iter_mut();
    let closed = apps.zip(&mut links).filter_map(|(app, link)| {
        post(app, link);
        link.connection().map(closed)
    });
    let _ = timeout(Duration::from_secs(1), join_all(closed)).await;
    Ok(())
}

/// Passes on what a server is to be sent.
fn post(app: &mut App, link: &mut Link) {
    for message in app.take_outgoing() {
        // Never wait here: a stalled network must not freeze the screen.
        if let Some(connection) = link.connection()
            && let Err(TrySendError::Full(_)) = connection.outgoing.try_send(message)
        {
            app.error("The connection is stalled; a message was not sent");
        }
    }
}

/// Waits for the next event of any link. Dropping the future loses nothing.
async fn next(links: &mut [Link], first: usize) -> (usize, LinkEvent) {
    let count = links.len();
    let mut waiting: Vec<_> = links
        .iter_mut()
        .enumerate()
        .map(|(index, link)| Box::pin(async move { (index, link.next().await) }))
        .collect();
    waiting.rotate_left(first % count);
    select_all(waiting).await.0
}

async fn closed(connection: &mut Connection) {
    while let Some(event) = connection.events.recv().await {
        if matches!(event, NetEvent::Closed(_)) {
            break;
        }
    }
}

fn handle(app: &mut App, link: &mut Link, event: LinkEvent) {
    match event {
        LinkEvent::Net(NetEvent::Message(message)) => return app.on_message(&message),
        LinkEvent::Net(NetEvent::Closed(reason)) => app.on_closed(&reason),
        LinkEvent::Connected => return app.on_connected(),
        LinkEvent::Uploaded(id, result) => return app.on_uploaded(id, result),
        LinkEvent::Failed(reason) => app.on_link(reason),
    }
    if app.refused {
        // Trying again would only be refused again.
        link.give_up();
        app.on_link("Not reconnecting. /reconnect to try anyway");
    } else {
        let delay = link.retry_later().as_secs_f64().ceil();
        app.on_link(format!("Reconnecting in {delay} seconds"));
    }
}

/// Resolves on SIGTERM or SIGHUP, so that the terminal is restored on the way
/// out. Ctrl+C arrives as a key press instead.
#[cfg(unix)]
async fn termination() {
    use tokio::signal::unix::{SignalKind, signal};
    let (Ok(mut terminate), Ok(mut hangup)) = (
        signal(SignalKind::terminate()),
        signal(SignalKind::hangup()),
    ) else {
        return std::future::pending().await;
    };
    tokio::select! {
        _ = terminate.recv() => {}
        _ = hangup.recv() => {}
    }
}

#[cfg(not(unix))]
async fn termination() {
    std::future::pending().await
}
