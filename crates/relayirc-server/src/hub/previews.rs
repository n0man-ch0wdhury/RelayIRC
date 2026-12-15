//! `PREVIEW`: what the page behind a link is about.

use url::Url;

use super::*;
use crate::previews::{Fetcher, Preview};

/// How long an answer is reused, and the lack of one.
const FRESH: Duration = Duration::from_secs(3600);
const FRESH_FAILURE: Duration = Duration::from_secs(600);
const MAX_CACHED: usize = 1000;
/// Pages being fetched or waiting for that.
const MAX_WAITING: usize = 64;
/// Pages fetched for one user in a minute.
const MAX_PER_MINUTE: u32 = 30;
const MAX_REFERENCE: usize = 30;

pub(super) struct Previews {
    fetcher: Arc<Fetcher>,
    /// Where results are to be sent: our own queue.
    results: mpsc::Sender<HubEvent>,
    cache: HashMap<String, (Option<Preview>, Instant)>,
    /// Who wants to know about a page that is being fetched, and what they call
    /// their question.
    waiting: HashMap<String, Vec<(ClientId, String)>>,
}

impl Hub {
    /// Lets people ask about links. `results` leads to this hub.
    pub fn use_previews(&mut self, fetcher: Fetcher, results: mpsc::Sender<HubEvent>) {
        self.previews = Some(Previews {
            fetcher: Arc::new(fetcher),
            results,
            cache: HashMap::new(),
            waiting: HashMap::new(),
        });
    }

    /// `PREVIEW <reference> <url>`. The answer may take a while, and ends with
    /// `PREVIEW <reference> END` in any case.
    pub(super) fn preview(&mut self, id: ClientId, args: &[String]) {
        let [reference, url, ..] = args else {
            return self.need_more_params(id, "PREVIEW");
        };
        if self.account_of(id).is_none() {
            let text = "Log in to an account to see previews";
            return self.fail(id, "PREVIEW", "ACCOUNT_REQUIRED", &[reference], text);
        }
        if reference.is_empty()
            || reference.len() > MAX_REFERENCE
            || reference.starts_with(':')
            || reference.contains(' ')
        {
            let text = "Use a short reference without spaces";
            return self.fail(id, "PREVIEW", "INVALID_PARAMS", &["*"], text);
        }
        let Ok(mut url) = Url::parse(url) else {
            return self.send_preview(id, reference, None);
        };
        url.set_fragment(None);
        let now = Instant::now();
        let allowed = self.identity_mut(id).is_some_and(|user| {
            let (since, count) = &mut user.previews;
            if now.duration_since(*since) >= Duration::from_secs(60) {
                (*since, *count) = (now, 0);
            }
            *count < MAX_PER_MINUTE
        });
        let Some(previews) = &mut self.previews else {
            return;
        };
        previews.cache.retain(|_, (_, until)| *until > now);
        if let Some((known, _)) = previews.cache.get(url.as_str()) {
            let known = known.clone();
            return self.send_preview(id, reference, known.as_ref());
        }
        if let Some(waiting) = previews.waiting.get_mut(url.as_str()) {
            return waiting.push((id, reference.clone()));
        }
        if !allowed || previews.waiting.len() >= MAX_WAITING {
            return self.send_preview(id, reference, None);
        }
        let key = url.to_string();
        let asking = vec![(id, reference.clone())];
        previews.waiting.insert(key.clone(), asking);
        let (fetcher, results) = (previews.fetcher.clone(), previews.results.clone());
        tokio::spawn(async move {
            let preview = fetcher.preview(url).await;
            let _ = results.send(HubEvent::Preview { url: key, preview }).await;
        });
        if let Some(user) = self.identity_mut(id) {
            user.previews.1 += 1;
        }
    }

    pub(super) fn preview_result(&mut self, url: String, preview: Option<Preview>) {
        let Some(previews) = &mut self.previews else {
            return;
        };
        let waiting = previews.waiting.remove(&url).unwrap_or_default();
        if previews.cache.len() >= MAX_CACHED {
            let oldest = previews.cache.iter().min_by_key(|(_, (_, until))| *until);
            if let Some(oldest) = oldest.map(|(url, _)| url.clone()) {
                previews.cache.remove(&oldest);
            }
        }
        let fresh = if preview.is_some() {
            FRESH
        } else {
            FRESH_FAILURE
        };
        let until = Instant::now() + fresh;
        previews.cache.insert(url, (preview.clone(), until));
        for (id, reference) in waiting {
            // They may have left.
            if self.clients.contains_key(&id) {
                self.send_preview(id, &reference, preview.as_ref());
            }
        }
    }

    fn send_preview(&mut self, id: ClientId, reference: &str, preview: Option<&Preview>) {
        let mut reply = self.reply(id);
        let line = |part: &str| {
            Message::new("PREVIEW")
                .from(Prefix::server(&self.config.server_name))
                .param(reference)
                .param(part)
        };
        if let Some(preview) = preview {
            for (part, text) in [
                ("HOST", &preview.host),
                ("TITLE", &preview.title),
                ("DESCRIPTION", &preview.description),
            ] {
                if !text.is_empty() {
                    reply.message(&line(part).trailing(text));
                }
            }
        }
        reply.message(&line("END"));
        self.send(id, reply);
    }
}
