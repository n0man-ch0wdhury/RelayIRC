//! `AUTHENTICATE` (SASL PLAIN) and `REGISTER`.

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;

use super::*;
use crate::accounts::{Action, Job};

/// A full `AUTHENTICATE` line. A shorter one ends the response.
const SASL_CHUNK: usize = 400;
const MAX_SASL_RESPONSE: usize = 1024;
const MIN_PASSWORD_LEN: usize = 8;
const MAX_PASSWORD_LEN: usize = 300;
/// Failed logins before the connection is closed.
const MAX_FAILED_LOGINS: u8 = 3;
/// Failed logins and registrations allowed per network in each window.
const MAX_ATTEMPTS: u32 = 10;
const ATTEMPT_WINDOW: Duration = Duration::from_secs(600);

pub(super) struct Attempts {
    count: u32,
    since: Instant,
}

impl Hub {
    pub(super) fn authenticate(&mut self, id: ClientId, args: &[String]) {
        let available = self.accounts.is_some();
        let Some(client) = self.clients.get_mut(&id) else {
            return;
        };
        let Some(data) = args.first() else {
            return self.need_more_params(id, "AUTHENTICATE");
        };
        if !available || !client.peer.private {
            return self.error(id, ERR_SASLFAIL, &[], "Login is not available here");
        }
        if client.account.is_some() {
            return self.error(id, ERR_SASLALREADY, &[], "You are already logged in");
        }
        if client.account_busy {
            return self.error(id, ERR_SASLFAIL, &[], "Another request is in progress");
        }
        if data == "*" {
            client.sasl = None;
            return self.error(id, ERR_SASLABORTED, &[], "Login aborted");
        }
        let Some(response) = &mut client.sasl else {
            if !data.eq_ignore_ascii_case("PLAIN") {
                let text = "are available SASL mechanisms";
                self.error(id, RPL_SASLMECHS, &["PLAIN"], text);
                return self.error(id, ERR_SASLFAIL, &[], "Unknown SASL mechanism");
            }
            client.sasl = Some(String::new());
            let mut reply = self.reply(id);
            reply.message(&Message::new("AUTHENTICATE").param("+"));
            return self.send(id, reply);
        };

        if data.len() > SASL_CHUNK || response.len() + data.len() > MAX_SASL_RESPONSE {
            client.sasl = None;
            return self.error(id, ERR_SASLTOOLONG, &[], "Login message is too long");
        }
        // A lone `+` stands for an empty chunk.
        if data != "+" {
            response.push_str(data);
        }
        if data.len() == SASL_CHUNK {
            return;
        }
        let credentials = decode_plain(response);
        client.sasl = None;
        let Some((name, password)) = credentials else {
            return self.login_failed(id, "Malformed login message");
        };
        if !self.allow_attempt(id) {
            return self.login_failed(id, "Too many attempts, try again later");
        }
        if !self.submit(id, Action::Login, name, password) {
            self.login_failed(id, "Login is temporarily unavailable");
        }
    }

    /// `REGISTER <account> <email> <password>`, from the IRCv3 draft. The
    /// account must be the current nickname, and the email is not used.
    pub(super) fn register(&mut self, id: ClientId, args: &[String]) {
        let Some(client) = self.clients.get(&id) else {
            return;
        };
        let [account, _email, password, ..] = args else {
            return self.need_more_params(id, "REGISTER");
        };
        let nick = client.nick().to_owned();
        let refusal = if !client.registered {
            Some(("COMPLETE_CONNECTION_REQUIRED", "Finish connecting first"))
        } else if self.accounts.is_none() {
            Some(("TEMPORARILY_UNAVAILABLE", "This server has no accounts"))
        } else if !client.peer.private {
            let text = "Connect with TLS to register, so that your password stays secret";
            Some(("TEMPORARILY_UNAVAILABLE", text))
        } else if client.account.is_some() {
            Some(("ALREADY_AUTHENTICATED", "You are already logged in"))
        } else if account != "*" && irc_lower(account) != irc_lower(&nick) {
            let text = "You can only register your current nickname";
            Some(("ACCOUNT_NAME_MUST_BE_NICK", text))
        } else if self.is_account(&nick) {
            Some(("ACCOUNT_EXISTS", "This account already exists"))
        } else if password.len() < MIN_PASSWORD_LEN {
            Some(("WEAK_PASSWORD", "Use at least 8 characters"))
        } else if password.len() > MAX_PASSWORD_LEN {
            Some(("UNACCEPTABLE_PASSWORD", "Use at most 300 bytes"))
        } else if client.account_busy || !self.allow_attempt(id) {
            let text = "Too many attempts, try again later";
            Some(("TEMPORARILY_UNAVAILABLE", text))
        } else {
            None
        };
        if let Some((code, text)) = refusal {
            return self.register_failed(id, code, &nick, text);
        }
        if !self.submit(id, Action::Register, nick.clone(), password.clone()) {
            let text = "Try again in a moment";
            self.register_failed(id, "TEMPORARILY_UNAVAILABLE", &nick, text);
        }
    }

    pub(super) fn account_result(&mut self, id: ClientId, outcome: Outcome) {
        // Recorded even if the client has left in the meantime.
        if let (Outcome::Registered(name), Some(accounts)) = (&outcome, &mut self.accounts) {
            accounts.keys.insert(irc_lower(name));
        }
        let Some(client) = self.clients.get_mut(&id) else {
            return;
        };
        client.account_busy = false;
        match outcome {
            Outcome::LoggedIn(name) => {
                let network = client.peer.network.clone();
                if let Some(attempts) = self.attempts.get_mut(&network) {
                    attempts.count = attempts.count.saturating_sub(1);
                }
                self.log_in(id, name);
                self.error(id, RPL_SASLSUCCESS, &[], "Login successful");
            }
            Outcome::WrongPassword => self.login_failed(id, "Wrong account name or password"),
            Outcome::LoginFailed => self.login_failed(id, "Login is temporarily unavailable"),
            Outcome::Registered(name) => {
                let success = Message::new("REGISTER")
                    .from(Prefix::server(&self.config.server_name))
                    .param("SUCCESS")
                    .param(&name)
                    .trailing("Account created");
                let mut reply = self.reply(id);
                reply.message(&success);
                self.send(id, reply);
                self.log_in(id, name);
            }
            Outcome::NameTaken(name) => {
                let text = "This account already exists";
                self.register_failed(id, "ACCOUNT_EXISTS", &name, text);
            }
            Outcome::RegisterFailed(name) => {
                let text = "Registration failed, try again later";
                self.register_failed(id, "TEMPORARILY_UNAVAILABLE", &name, text);
            }
        }
        // The connection may have been waiting for this.
        self.try_register(id);
    }

    fn log_in(&mut self, id: ClientId, name: String) {
        let hostmask = self.hostmask(id);
        info!(id, account = name, "logged in");
        let text = format!("You are now logged in as {name}");
        self.error(id, RPL_LOGGEDIN, &[&hostmask, &name], &text);
        if let Some(client) = self.clients.get_mut(&id) {
            client.account = Some(name);
        }
    }

    fn login_failed(&mut self, id: ClientId, text: &str) {
        self.error(id, ERR_SASLFAIL, &[], text);
        let Some(client) = self.clients.get_mut(&id) else {
            return;
        };
        client.failed_logins += 1;
        if client.failed_logins >= MAX_FAILED_LOGINS {
            info!(id, host = client.peer.host, "too many failed logins");
            self.remove(id, "Too many failed logins", true);
        }
    }

    fn register_failed(&mut self, id: ClientId, code: &str, account: &str, text: &str) {
        let fail = Message::new("FAIL")
            .from(Prefix::server(&self.config.server_name))
            .param("REGISTER")
            .param(code)
            .param(account)
            .trailing(text);
        let mut reply = self.reply(id);
        reply.message(&fail);
        self.send(id, reply);
    }

    /// Hands a job to the account worker. False if it is overloaded.
    fn submit(&mut self, id: ClientId, action: Action, name: String, password: String) -> bool {
        let job = Job {
            id,
            action,
            name,
            password,
        };
        let sent = self
            .accounts
            .as_ref()
            .is_some_and(|accounts| accounts.jobs.try_send(job).is_ok());
        if let Some(client) = self.clients.get_mut(&id) {
            client.account_busy = sent;
        }
        sent
    }

    pub(super) fn is_account(&self, name: &str) -> bool {
        self.accounts
            .as_ref()
            .is_some_and(|accounts| accounts.keys.contains(&irc_lower(name)))
    }

    /// Counts an attempt against the client's network. Password checks are
    /// expensive, so this also keeps one host from hogging the worker.
    fn allow_attempt(&mut self, id: ClientId) -> bool {
        let Some(client) = self.clients.get(&id) else {
            return false;
        };
        let attempts = self
            .attempts
            .entry(client.peer.network.clone())
            .or_insert_with(|| Attempts {
                count: 0,
                since: Instant::now(),
            });
        if attempts.since.elapsed() >= ATTEMPT_WINDOW {
            attempts.count = 0;
            attempts.since = Instant::now();
        }
        attempts.count += 1;
        attempts.count <= MAX_ATTEMPTS
    }

    pub(super) fn forget_attempts(&mut self) {
        self.attempts
            .retain(|_, attempts| attempts.since.elapsed() < ATTEMPT_WINDOW);
    }
}

/// Decodes `[authzid] NUL authcid NUL password`. Acting as another account is
/// not supported, so an authzid must repeat the authcid.
fn decode_plain(response: &str) -> Option<(String, String)> {
    let decoded = String::from_utf8(BASE64.decode(response).ok()?).ok()?;
    let mut fields = decoded.split('\0');
    let (authzid, authcid, password) = (fields.next()?, fields.next()?, fields.next()?);
    let valid = fields.next().is_none()
        && !authcid.is_empty()
        && (authzid.is_empty() || irc_lower(authzid) == irc_lower(authcid))
        && password.len() <= MAX_PASSWORD_LEN;
    valid.then(|| (authcid.into(), password.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_responses() {
        let decode = |raw: &[u8]| decode_plain(&BASE64.encode(raw));
        let alice = Some(("alice".to_owned(), "pass word".to_owned()));
        assert_eq!(decode(b"\0alice\0pass word"), alice);
        assert_eq!(decode(b"ALICE\0alice\0pass word"), alice);
        for bad in [
            &b""[..],
            b"alice",
            b"alice\0pw",
            b"bob\0alice\0pw",
            b"\0\0pw",
            b"\0a\0b\0c",
            b"\0alice\0\xff",
        ] {
            assert_eq!(decode(bad), None, "{bad:?}");
        }
        assert_eq!(decode_plain("not base64!"), None);
    }
}
