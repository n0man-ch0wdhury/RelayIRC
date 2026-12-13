//! `AUTHENTICATE` (SASL PLAIN), `REGISTER` and `PASSWD`.

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;

use super::*;
use crate::accounts::{Action, Job, MAX_PASSWORD_LEN, password_problem};

/// A full `AUTHENTICATE` line. A shorter one ends the response.
const SASL_CHUNK: usize = 400;
const MAX_SASL_RESPONSE: usize = 1024;
/// Failed logins before the connection is closed.
const MAX_FAILED_LOGINS: u8 = 3;
/// Failed logins and registrations allowed per network in each window.
const MAX_ATTEMPTS: u32 = 10;
const ATTEMPT_WINDOW: Duration = Duration::from_secs(600);
/// Time to send the new password after the current one.
const CONFIRMATION_LIFETIME: Duration = Duration::from_secs(120);

pub(super) struct Attempts {
    count: u32,
    since: Instant,
}

impl Hub {
    pub(super) fn authenticate(&mut self, id: ClientId, args: &[String]) {
        let available = self.accounts.is_some();
        let logged_in = self.account_of(id).is_some();
        let Some(client) = self.clients.get_mut(&id) else {
            return;
        };
        let Some(data) = args.first() else {
            return self.need_more_params(id, "AUTHENTICATE");
        };
        if !available || !client.peer.private {
            return self.error(id, ERR_SASLFAIL, &[], "Login is not available here");
        }
        if logged_in {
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
        let (Some(client), Some(user)) = (self.clients.get(&id), self.identity(id)) else {
            return;
        };
        let [account, _email, password, ..] = args else {
            return self.need_more_params(id, "REGISTER");
        };
        let nick = user.nick().to_owned();
        let refusal = if !user.registered {
            Some(("COMPLETE_CONNECTION_REQUIRED", "Finish connecting first"))
        } else if self.accounts.is_none() {
            Some(("TEMPORARILY_UNAVAILABLE", "This server has no accounts"))
        } else if !client.peer.private {
            let text = "Connect with TLS to register, so that your password stays secret";
            Some(("TEMPORARILY_UNAVAILABLE", text))
        } else if user.account.is_some() {
            Some(("ALREADY_AUTHENTICATED", "You are already logged in"))
        } else if account != "*" && irc_lower(account) != irc_lower(&nick) {
            let text = "You can only register your current nickname";
            Some(("ACCOUNT_NAME_MUST_BE_NICK", text))
        } else if self.is_account(&nick) {
            Some(("ACCOUNT_EXISTS", "This account already exists"))
        } else if let Some(problem) = password_problem(password) {
            Some(problem)
        } else if client.account_busy || !self.allow_attempt(id) {
            let text = "Too many attempts, try again later";
            Some(("TEMPORARILY_UNAVAILABLE", text))
        } else {
            None
        };
        if let Some((code, text)) = refusal {
            return self.account_command_failed(id, "REGISTER", code, &nick, text);
        }
        if !self.submit(id, Action::Register, nick.clone(), password.clone()) {
            let text = "Try again in a moment";
            self.account_command_failed(id, "REGISTER", "TEMPORARILY_UNAVAILABLE", &nick, text);
        }
    }

    /// `PASSWD <password>`, our own command since IRCv3 has none. It is sent
    /// twice: first with the current password, then with the new one. A session
    /// left open is thus not enough to take over the account, and either
    /// password may contain spaces.
    pub(super) fn change_password(&mut self, id: ClientId, args: &[String]) {
        let Some(client) = self.clients.get(&id) else {
            return;
        };
        let Some(password) = args.first() else {
            return self.need_more_params(id, "PASSWD");
        };
        let Some(account) = self.account_of(id).map(str::to_owned) else {
            let text = "Log in first";
            return self.account_command_failed(id, "PASSWD", "NOT_LOGGED_IN", "*", text);
        };
        let busy = client.account_busy;
        let confirmed = client
            .password_confirmed
            .is_some_and(|at| at.elapsed() < CONFIRMATION_LIFETIME);
        let action = if confirmed {
            Action::ChangePassword
        } else {
            Action::ConfirmPassword
        };
        let refusal = if let Some(problem) = password_problem(password).filter(|_| confirmed) {
            Some(problem)
        } else if busy || !confirmed && !self.allow_attempt(id) {
            let text = "Too many attempts, try again later";
            Some(("TEMPORARILY_UNAVAILABLE", text))
        } else if !self.submit(id, action, account.clone(), password.clone()) {
            Some(("TEMPORARILY_UNAVAILABLE", "Try again in a moment"))
        } else {
            None
        };
        if let Some((code, text)) = refusal {
            self.account_command_failed(id, "PASSWD", code, &account, text);
        }
    }

    /// Whoever knew only the old password must not stay logged in with it.
    fn end_other_sessions(&mut self, id: ClientId, account: &str) {
        let key = irc_lower(account);
        let others: Vec<ClientId> = self
            .clients
            .keys()
            .copied()
            .filter(|&other| other != id && self.identity(other).is_some_and(|u| u.owns(&key)))
            .collect();
        for other in others {
            self.remove(other, "Password changed", true);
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
                self.metrics.logins.add(1);
                self.forgive_attempt(id);
                self.confirm_login(id, &name);
                self.error(id, RPL_SASLSUCCESS, &[], "Login successful");
                self.log_in(id, name);
            }
            Outcome::WrongPassword => self.login_failed(id, "Wrong account name or password"),
            Outcome::LoginFailed => self.login_failed(id, "Login is temporarily unavailable"),
            Outcome::Registered(name) => {
                self.metrics.accounts_created.add(1);
                self.account_command_done(id, "REGISTER", "SUCCESS", &name, "Account created");
                self.confirm_login(id, &name);
                self.log_in(id, name);
            }
            Outcome::PasswordConfirmed(name) => {
                client.password_confirmed = Some(Instant::now());
                self.forgive_attempt(id);
                let text = "Now send the new password in the same way";
                self.account_command_done(id, "PASSWD", "CONTINUE", &name, text);
            }
            Outcome::PasswordNotConfirmed(name) => {
                let text = "This is not your current password, which has to come first";
                self.account_command_failed(id, "PASSWD", "WRONG_PASSWORD", &name, text);
                self.count_failed_login(id);
            }
            Outcome::PasswordChanged(name) => {
                client.password_confirmed = None;
                self.account_command_done(id, "PASSWD", "SUCCESS", &name, "Password changed");
                self.end_other_sessions(id, &name);
            }
            Outcome::PasswordChangeFailed(name) => {
                let code = "TEMPORARILY_UNAVAILABLE";
                let text = "Password change failed, try again later";
                self.account_command_failed(id, "PASSWD", code, &name, text);
            }
            Outcome::NameTaken(name) => {
                let text = "This account already exists";
                self.account_command_failed(id, "REGISTER", "ACCOUNT_EXISTS", &name, text);
            }
            Outcome::RegisterFailed(name) => {
                let text = "Registration failed, try again later";
                self.account_command_failed(id, "REGISTER", "TEMPORARILY_UNAVAILABLE", &name, text);
            }
        }
        // The connection may have been waiting for this.
        self.try_register(id);
    }

    fn confirm_login(&mut self, id: ClientId, name: &str) {
        let hostmask = self.hostmask(id);
        info!(id, account = name, "logged in");
        let text = format!("You are now logged in as {name}");
        self.error(id, RPL_LOGGEDIN, &[&hostmask, name], &text);
    }

    fn log_in(&mut self, id: ClientId, name: String) {
        let online = self.online_as(&name);
        let (Some(own), Some(user)) = (self.user_id(id), self.identity_mut(id)) else {
            return;
        };
        if user.registered
            && let Some(online) = online
        {
            return self.merge(id, online);
        }
        let key = irc_lower(&name);
        user.account = Some(name);
        if !user.registered {
            // `try_register` does the rest.
            return;
        }
        let channels: Vec<String> = user.channels.iter().cloned().collect();
        self.online.insert(key, own);
        for key in channels {
            self.restore_standing(id, &key);
            self.replay_missed(id, &key);
        }
        self.replay_private(id, false);
        self.announce_login(id);
        self.grant_operator(id);
    }

    fn login_failed(&mut self, id: ClientId, text: &str) {
        self.error(id, ERR_SASLFAIL, &[], text);
        self.count_failed_login(id);
    }

    fn count_failed_login(&mut self, id: ClientId) {
        self.metrics.failed_logins.add(1);
        let Some(client) = self.clients.get_mut(&id) else {
            return;
        };
        client.failed_logins += 1;
        if client.failed_logins >= MAX_FAILED_LOGINS {
            info!(id, host = client.peer.host, "too many failed logins");
            self.remove(id, "Too many failed logins", true);
        }
    }

    fn account_command_done(
        &mut self,
        id: ClientId,
        command: &str,
        result: &str,
        account: &str,
        text: &str,
    ) {
        let success = Message::new(command)
            .from(Prefix::server(&self.config.server_name))
            .param(result)
            .param(account)
            .trailing(text);
        let mut reply = self.reply(id);
        reply.message(&success);
        self.send(id, reply);
    }

    pub(super) fn account_command_failed(
        &mut self,
        id: ClientId,
        command: &str,
        code: &str,
        account: &str,
        text: &str,
    ) {
        let fail = Message::new("FAIL")
            .from(Prefix::server(&self.config.server_name))
            .param(command)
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

    /// The account that a client is logged in to.
    pub(super) fn account_of(&self, id: ClientId) -> Option<&str> {
        self.identity(id)?.account.as_deref()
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

    /// Takes back an attempt that has turned out to be honest.
    fn forgive_attempt(&mut self, id: ClientId) {
        if let Some(client) = self.clients.get(&id)
            && let Some(attempts) = self.attempts.get_mut(&client.peer.network)
        {
            attempts.count = attempts.count.saturating_sub(1);
        }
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
