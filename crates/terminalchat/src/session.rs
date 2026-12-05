//! The login of a connection, shared by all requests: one API ticket for the JSON API and the
//! chat, and one website session for the notes. Both are kept on disk, encrypted with a key from
//! the password, and fetched again only when the server rejects them. Only one login runs at a
//! time; requests that need one meanwhile wait for its result.

use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use base64::Engine;
use fchat::{LoginResult, NotesSession};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Clone)]
pub struct Session {
    inner: Arc<Inner>,
}

struct Inner {
    account: String,
    password: String,
    secret_id: String,
    state: Mutex<State>,
    ticket_lock: tokio::sync::Mutex<()>,
    notes_lock: tokio::sync::Mutex<()>,
}

#[derive(Default)]
struct State {
    loaded: bool,
    salt: [u8; 16],
    key: Option<[u8; 32]>,
    login: Option<LoginResult>,
    notes: Option<NotesSession>,
    /// Counts the website logins, so a failed request renews only the session it used.
    notes_generation: u64,
}

#[derive(Default, Serialize, Deserialize)]
struct Saved {
    login: Option<LoginResult>,
    cookies: String,
    note_characters: Vec<(String, u64)>,
}

/// Whether the API rejected the ticket.
pub fn is_ticket_error(error: &fchat::Error) -> bool {
    error.to_string().to_lowercase().contains("ticket")
}

fn file(secret_id: &str) -> PathBuf {
    let name: String = Sha256::digest(secret_id.to_lowercase().as_bytes()).iter().take(8).map(|byte| format!("{byte:02x}")).collect();
    crate::paths::cache_dir().join("sessions").join(format!("{name}.bin"))
}

/// Deletes the saved login of an account.
pub fn forget(secret_id: &str) {
    let _ = std::fs::remove_file(file(secret_id));
}

impl Session {
    pub fn new(account: &str, password: &str, secret_id: &str) -> Session {
        Session {
            inner: Arc::new(Inner {
                account: account.to_string(),
                password: password.to_string(),
                secret_id: secret_id.to_string(),
                state: Mutex::new(State::default()),
                ticket_lock: tokio::sync::Mutex::new(()),
                notes_lock: tokio::sync::Mutex::new(()),
            }),
        }
    }

    pub fn matches(&self, account: &str, password: &str, secret_id: &str) -> bool {
        self.inner.account == account && self.inner.password == password && self.inner.secret_id == secret_id
    }

    pub fn account(&self) -> &str {
        &self.inner.account
    }

    /// The ticket in use, without asking the server.
    pub fn current_ticket(&self) -> Option<String> {
        self.inner.state.lock().unwrap().login.as_ref().map(|login| login.ticket.clone()).filter(|ticket| !ticket.is_empty())
    }

    /// The saved login, or a new one if there is none.
    pub async fn login(&self) -> fchat::Result<LoginResult> {
        let _guard = self.inner.ticket_lock.lock().await;
        self.load().await;
        if let Some(login) = self.inner.state.lock().unwrap().login.clone() {
            return Ok(login);
        }
        self.fetch().await
    }

    /// Always a new login, e.g. from the login window.
    pub async fn fresh_login(&self) -> fchat::Result<LoginResult> {
        let _guard = self.inner.ticket_lock.lock().await;
        self.load().await;
        self.fetch().await
    }

    /// A new ticket after `old` was rejected; another task may have renewed it already.
    pub async fn renew(&self, old: &str) -> fchat::Result<String> {
        let _guard = self.inner.ticket_lock.lock().await;
        self.load().await;
        if let Some(ticket) = self.current_ticket().filter(|ticket| ticket != old) {
            return Ok(ticket);
        }
        Ok(self.fetch().await?.ticket)
    }

    /// The chat server did not accept the ticket: the next connection fetches a new one.
    pub fn forget_ticket(&self, ticket: &str) {
        let mut state = self.inner.state.lock().unwrap();
        if state.login.as_ref().is_some_and(|login| login.ticket == ticket) {
            state.login = None;
            drop(state);
            self.save();
        }
    }

    /// Runs an API call with the ticket; a rejected ticket is renewed once.
    pub async fn with_ticket<T, F, Fut>(&self, call: F) -> fchat::Result<T>
    where
        F: Fn(String) -> Fut,
        Fut: Future<Output = fchat::Result<T>>,
    {
        let ticket = self.login().await?.ticket;
        match call(ticket.clone()).await {
            Err(error) if is_ticket_error(&error) => call(self.renew(&ticket).await?).await,
            other => other,
        }
    }

    /// The website session for the notes with its generation and whether it is a new login;
    /// logs in only if there is none.
    pub async fn notes(&self) -> fchat::Result<(NotesSession, u64, bool)> {
        let _guard = self.inner.notes_lock.lock().await;
        self.load().await;
        let current = {
            let state = self.inner.state.lock().unwrap();
            state.notes.clone().map(|notes| (notes, state.notes_generation))
        };
        match current {
            Some((notes, generation)) => Ok((notes, generation, false)),
            None => self.notes_login().await.map(|(notes, generation)| (notes, generation, true)),
        }
    }

    /// A new website login after the session of `generation` failed.
    pub async fn renew_notes(&self, generation: u64) -> fchat::Result<(NotesSession, u64)> {
        let _guard = self.inner.notes_lock.lock().await;
        let current = {
            let state = self.inner.state.lock().unwrap();
            state.notes.clone().filter(|_| state.notes_generation != generation).map(|notes| (notes, state.notes_generation))
        };
        match current {
            Some(current) => Ok(current),
            None => self.notes_login().await,
        }
    }

    async fn notes_login(&self) -> fchat::Result<(NotesSession, u64)> {
        let notes = NotesSession::login(&self.inner.account, &self.inner.password).await?;
        let generation = {
            let mut state = self.inner.state.lock().unwrap();
            state.notes = Some(notes.clone());
            state.notes_generation += 1;
            state.notes_generation
        };
        self.save();
        Ok((notes, generation))
    }

    async fn fetch(&self) -> fchat::Result<LoginResult> {
        let login = fchat::fetch_ticket(&self.inner.account, &self.inner.password).await?;
        self.inner.state.lock().unwrap().login = Some(login.clone());
        self.save();
        Ok(login)
    }

    /// Reads the saved login once; the key derivation runs off the async threads.
    async fn load(&self) {
        if self.inner.state.lock().unwrap().loaded {
            return;
        }
        let inner = self.inner.clone();
        let _ = tokio::task::spawn_blocking(move || inner.load()).await;
    }

    fn save(&self) {
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || inner.save());
    }
}

impl Inner {
    fn load(&self) {
        let path = file(&self.secret_id);
        let data = std::fs::read(&path).ok().and_then(|text| base64::engine::general_purpose::STANDARD.decode(text.trim_ascii()).ok());
        let mut saved = None;
        let (salt, key) = match data.filter(|data| data.len() > 16) {
            Some(data) => {
                let salt: [u8; 16] = data[..16].try_into().unwrap();
                let key = crate::secrets::password_key(&self.password, &salt);
                saved = crate::secrets::open(&key, &data[16..]).and_then(|text| serde_json::from_str::<Saved>(&text).ok());
                (salt, key)
            }
            None => {
                let salt = crate::secrets::random::<16>();
                (salt, crate::secrets::password_key(&self.password, &salt))
            }
        };
        let mut state = self.state.lock().unwrap();
        state.loaded = true;
        state.salt = salt;
        state.key = Some(key);
        if let Some(saved) = saved {
            state.login = state.login.take().or(saved.login);
            if state.notes.is_none() && !saved.cookies.is_empty() {
                state.notes = NotesSession::restore(&saved.cookies, saved.note_characters).ok();
            }
        }
    }

    fn save(&self) {
        let (salt, key, saved) = {
            let state = self.state.lock().unwrap();
            let Some(key) = state.key else { return };
            let saved = Saved {
                login: state.login.clone(),
                cookies: state.notes.as_ref().map(NotesSession::cookies).unwrap_or_default(),
                note_characters: state.notes.as_ref().map(|notes| notes.characters.clone()).unwrap_or_default(),
            };
            (state.salt, key, saved)
        };
        let Ok(text) = serde_json::to_string(&saved) else { return };
        let mut data = salt.to_vec();
        data.extend(crate::secrets::seal(&key, &text));
        let _ = crate::secrets::write_private(&file(&self.secret_id), base64::engine::general_purpose::STANDARD.encode(data).as_bytes());
    }
}
