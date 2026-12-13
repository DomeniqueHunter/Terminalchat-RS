//! The application state and the client logic: connection, server events, chats.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use fchat::opcode;
use fchat::{Connection, Identity, LoginResult};
use ratatui::crossterm::event::Event as TermEvent;
use ratatui::layout::Rect;
use serde_json::{json, Value};
use tokio::sync::mpsc::UnboundedSender;

use crate::bbcode::{Seg, CHANNEL_LINK, SPOILER_LINK, USER_LINK};
use crate::config::Config;
use crate::images::{Frames, ImageStore, Key};
use crate::input::InputBox;
use crate::pager::{EntryKey, Pager, Source};
use crate::paths;
use crate::presence::Presence;
use crate::sanitize::{clean_data, html_unescape, is_safe_url};
use crate::screens::{CharacterScreen, InfoScreen, LoginMode, LoginScreen, Screen};
use crate::session::Session;
use crate::store::{make_id, ChatStore, AD_PREFIX, CHANNEL, CONSOLE, USER};
use crate::stores::{AdDrafts, AdSettings, GenderStore, OwnStatus, Pins};
use crate::style::gender_style;

pub const TITLE: &str = "Terminal Chat";
pub const RECONNECT_DELAYS: [u64; 6] = [5, 15, 30, 60, 120, 300];
const LIST_REFRESH: Duration = Duration::from_secs(300);
const GENDER_SAVE: Duration = Duration::from_secs(30);
const TOAST_SECONDS: u64 = 6;
const NO_RECONNECT_ERRORS: [i64; 2] = [9, 31];

pub enum TicketPurpose {
    /// Start of the program or character switch: continue with the connection.
    Startup,
    Reconnect,
    /// Result of the login screen.
    Login { account: String, password: String, storage: String, master: String },
}

pub enum AppEvent {
    /// Whether a system password manager answered.
    SystemStore(bool),
    /// The password read from the system password manager at start.
    PasswordLoaded(Result<Option<String>, String>),
    /// The result of storing the password in the system password manager.
    PasswordStored(Result<(), String>),
    Term(TermEvent),
    Tick,
    /// The pause of a /linebyline job is over.
    LinesDue,
    Server(u64, fchat::Event),
    Ticket(TicketPurpose, fchat::Result<LoginResult>),
    Connected(u64, fchat::Result<Connection>),
    Profile(String, Result<fchat::Profile, String>),
    /// An answer of the website for the notes window.
    Notes(crate::notes::Reply),
    /// An answer of the friends and bookmarks API.
    Friends(crate::friends::Reply),
    /// The gender of a character read from its profile, for the name color.
    Gender(String, Option<String>),
    Image(Key, Option<Frames>),
    /// Whether a tmux client is attached (animations pause while detached), where the pane sits
    /// and the cell size in pixels of the client, if tmux knows it.
    Attached(bool, u16, u16, Option<(u16, u16)>),
    /// SIGTERM or SIGHUP: quit cleanly, e.g. for `./build.sh --restart`.
    Quit,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Severity {
    Information,
    Warning,
    Error,
}

pub struct Toast {
    pub title: String,
    pub text: String,
    pub severity: Severity,
    pub expires: Instant,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum InputMode {
    Chat,
    Ads,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Focus {
    Input,
    List,
    Chat,
    Sidebar,
}

/// A mouse selection in the chat view or in the text of a window, in screen coordinates (column, row).
#[derive(Clone, Copy, Debug)]
pub struct Selection {
    pub start: (u16, u16),
    pub end: (u16, u16),
}

impl Selection {
    /// (first, last) in reading order.
    pub fn ordered(&self) -> ((u16, u16), (u16, u16)) {
        if (self.start.1, self.start.0) <= (self.end.1, self.end.0) {
            (self.start, self.end)
        } else {
            (self.end, self.start)
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SidebarTab {
    Friends,
    Channel,
}

pub struct Reconnect {
    pub attempt: usize,
    pub due: Instant,
    pub in_flight: bool,
}

/// An own message the server may not have received yet.
pub struct Unconfirmed {
    pub chat_id: String,
    pub text: String,
    pub sent: Instant,
}

/// /linebyline: lines still to send, one per second, to one chat.
pub struct LinesJob {
    pub chat_id: String,
    pub lines: std::collections::VecDeque<String>,
    pub total: usize,
    pub sent: usize,
    pub next_due: Instant,
}

/// Data from the server this long after a message means the link was still up when it went out.
const DELIVERY_GRACE: Duration = Duration::from_secs(2);

/// Clickable areas of the last drawn frame.
#[derive(Default)]
pub struct Regions {
    pub links: Vec<(Rect, String, Option<EntryKey>)>,
    pub modal_links: Vec<(Rect, String)>,
    pub chats: Vec<(Rect, String)>,
    pub names: Vec<(Rect, String)>,
    pub modes: Vec<(Rect, InputMode)>,
    pub sidebar_tabs: Vec<(Rect, SidebarTab)>,
    pub footer: Vec<(Rect, char)>,
    pub chat: Rect,
    /// Plain text of the chat rows on screen, from the top of `chat`.
    pub chat_text: Vec<String>,
    /// A window with selectable text (e.g. a note) and its rows as drawn; empty if none.
    pub modal_text_area: Rect,
    pub modal_text: Vec<String>,
    pub title: Rect,
}

pub struct App {
    pub config: Config,
    /// The data folder of this run; a changed data_dir counts after a restart.
    pub data_dir: PathBuf,
    pub tx: UnboundedSender<AppEvent>,
    pub should_quit: bool,
    pub osc_queue: Vec<String>,

    pub conn: Option<Connection>,
    pub generation: u64,
    pub online: bool,
    /// Whether this session was online before, so a new connection is a reconnect.
    was_online: bool,
    pub sub_title: String,
    pub character: String,
    pub characters: Vec<String>,
    /// The ticket the chat connection was opened with.
    pub ticket: String,
    /// The saved login of the active connection, shared by all requests.
    session: Option<Session>,
    /// The login of the login window until it is accepted.
    login_session: Option<Session>,
    pub bookmarks: Vec<String>,
    pub friend_pairs: Option<Vec<(String, String)>>,
    pub reconnect: Option<Reconnect>,
    pub startup_notes: Vec<String>,

    pub store: ChatStore,
    pub pins: Pins,
    pub ads: AdSettings,
    pub muted: crate::stores::Muted,
    last_ping: Option<Instant>,
    /// Own characters whose gender was asked for, so it happens once.
    gender_lookups: HashSet<String>,
    /// Whether a system password manager is there; None until checked.
    pub system_store: Option<bool>,
    pub ad_drafts: AdDrafts,
    pub genders: GenderStore,
    pub own_status: OwnStatus,
    pub presence: Presence,
    pub variables: HashMap<String, Value>,
    pub last_ad: HashMap<String, Instant>,
    pub descriptions: HashMap<String, String>,
    pub last_error: Option<i64>,
    pub unconfirmed: Vec<Unconfirmed>,
    pub lines_job: Option<LinesJob>,
    pub joining: HashSet<String>,
    pub pending_open: HashSet<String>,
    pub pending_create: HashSet<String>,
    pub joined: BTreeMap<String, String>,
    pub official: BTreeMap<String, String>,
    pub open_private: BTreeMap<String, String>,

    pub active_chat: Option<String>,
    pub input: InputBox,
    pub input_mode: InputMode,
    pub ad_channel: Option<String>,
    pub chat_draft: String,
    pub pager: Pager,
    pub images: ImageStore,
    pub screens: Vec<Screen>,
    pub toasts: Vec<Toast>,
    pub show_sidebar: bool,
    pub sidebar_tab: SidebarTab,
    pub title_expanded: bool,
    pub regions: Regions,
    pub focus: Focus,
    pub clipboard: String,
    pub selection: Option<Selection>,
    pub press: Option<(u16, u16)>,
    pub sidebar_cursor: usize,

    last_list_refresh: Option<Instant>,
    last_gender_save: Instant,
    ticks: u64,
    pub minimize_requested: bool,
}

fn text_of<'a>(data: &'a Value, key: &str) -> &'a str {
    data.get(key).and_then(Value::as_str).unwrap_or("")
}

impl App {
    pub fn new(config: Config, tx: UnboundedSender<AppEvent>) -> App {
        let data_dir = config.data_dir();
        let character = config.character.clone();
        let chats_dir = data_dir.join(config.chats_folder());
        let store = ChatStore::new(&character, &chats_dir);
        let base = store.base.clone();
        let show_sidebar = config.show_sidebar;
        let show_ads = config.show_ads;
        let mut app = App {
            images: ImageStore::new(tx.clone()),
            tx,
            should_quit: false,
            osc_queue: Vec::new(),
            conn: None,
            generation: 0,
            online: false,
            was_online: false,
            sub_title: "offline".into(),
            character,
            characters: Vec::new(),
            ticket: String::new(),
            session: None,
            login_session: None,
            bookmarks: Vec::new(),
            friend_pairs: None,
            reconnect: None,
            startup_notes: Vec::new(),
            pins: Pins::load(base.join("pins.json")),
            ads: AdSettings::load(base.join("ads.json"), show_ads),
            muted: crate::stores::Muted::load(base.join("muted.json")),
            last_ping: None,
            gender_lookups: HashSet::new(),
            system_store: None,
            ad_drafts: AdDrafts::load(base.join("ad_drafts.json")),
            genders: GenderStore::load(chats_dir.join("genders.json")),
            own_status: OwnStatus::load(base.join("status.json")),
            store,
            presence: Presence::default(),
            variables: default_variables(),
            last_ad: HashMap::new(),
            descriptions: HashMap::new(),
            last_error: None,
            unconfirmed: Vec::new(),
            lines_job: None,
            joining: HashSet::new(),
            pending_open: HashSet::new(),
            pending_create: HashSet::new(),
            joined: BTreeMap::new(),
            official: BTreeMap::new(),
            open_private: BTreeMap::new(),
            active_chat: None,
            input: InputBox::new(),
            input_mode: InputMode::Chat,
            ad_channel: None,
            chat_draft: String::new(),
            pager: Pager::default(),
            screens: Vec::new(),
            toasts: Vec::new(),
            show_sidebar,
            sidebar_tab: SidebarTab::Friends,
            title_expanded: false,
            regions: Regions::default(),
            focus: Focus::Input,
            clipboard: String::new(),
            selection: None,
            press: None,
            sidebar_cursor: 0,
            last_list_refresh: None,
            last_gender_save: Instant::now(),
            ticks: 0,
            minimize_requested: false,
            data_dir: data_dir.clone(),
            config,
        };
        app.store.get_or_create(CONSOLE, CONSOLE_KIND, Some("Console"));
        app.pager.live = true;
        app
    }

    // ---------------------------------------------------------------- notifications

    pub fn notify(&mut self, text: impl Into<String>, severity: Severity) {
        self.notify_titled("", text, severity, TOAST_SECONDS);
    }

    pub fn notify_titled(&mut self, title: &str, text: impl Into<String>, severity: Severity, seconds: u64) {
        self.toasts.push(Toast {
            title: title.into(),
            text: text.into(),
            severity,
            expires: Instant::now() + Duration::from_secs(seconds),
        });
        if self.toasts.len() > 6 {
            self.toasts.remove(0);
        }
    }

    pub fn warn(&mut self, text: impl Into<String>) {
        self.notify(text, Severity::Warning);
    }

    pub fn copy_to_clipboard(&mut self, text: &str) {
        use base64::Engine;
        self.clipboard = text.to_string();
        let encoded = base64::engine::general_purpose::STANDARD.encode(text);
        self.osc_queue.push(format!("\x1b]52;c;{encoded}\x07"));
    }

    /// Where text can be selected: the text of the open window, else the chat.
    pub fn selection_area(&self) -> (Rect, &[String]) {
        if self.screens.is_empty() {
            (self.regions.chat, &self.regions.chat_text)
        } else {
            (self.regions.modal_text_area, &self.regions.modal_text)
        }
    }

    /// The text under the mouse selection.
    pub fn selected_text(&self) -> String {
        let Some(selection) = &self.selection else { return String::new() };
        let ((c0, r0), (c1, r1)) = selection.ordered();
        let (area, rows) = self.selection_area();
        let mut lines = Vec::new();
        for y in r0..=r1 {
            let Some(line) = rows.get(y.saturating_sub(area.y) as usize) else { continue };
            let from = if y == r0 { c0.saturating_sub(area.x) } else { 0 } as usize;
            let to = if y == r1 { c1.saturating_sub(area.x) as usize } else { usize::MAX };
            let mut column = 0usize;
            let mut text = String::new();
            for c in line.chars() {
                let width = crate::rows::char_width(c).max(1);
                if column + width > from && column <= to {
                    text.push(c);
                }
                column += width;
            }
            lines.push(text.trim_end().to_string());
        }
        lines.join("\n")
    }

    // ---------------------------------------------------------------- start

    /// Called once the event loop runs.
    pub fn start(&mut self) {
        if let Some(first) = self.first_chat_id() {
            self.open_chat(&first);
        }
        self.startup_notes.push(format!("Config: {} | Data: {}", self.config.path.display(), self.config.data_dir().display()));
        let tx = self.tx.clone();
        tokio::task::spawn_blocking(move || {
            let _ = tx.send(AppEvent::SystemStore(crate::secrets::system_available()));
        });
        self.restore_password();
    }

    /// Gets the stored password back, the way it was stored, then logs in or shows the login.
    fn restore_password(&mut self) {
        let account = self.config.account.clone();
        let secret_id = self.config.secret_id();
        match self.config.storage() {
            crate::secrets::ONETIME => {
                if let Some(password) = crate::secrets::onetime_load(&secret_id) {
                    self.config.password = password;
                }
                self.continue_start();
            }
            crate::secrets::SYSTEMSTORE if !account.is_empty() => {
                self.sub_title = "reading the password manager...".into();
                let tx = self.tx.clone();
                tokio::task::spawn_blocking(move || {
                    let _ = tx.send(AppEvent::PasswordLoaded(crate::secrets::system_load(&secret_id)));
                });
            }
            crate::secrets::MASTERPASS if self.config.password_secret.is_some() => {
                let screen = LoginScreen::new(&account, self.login_methods(), crate::secrets::MASTERPASS, "Enter your master password (ctrl+l: log in with the F-List password instead)");
                self.screens.push(Screen::Login(screen.with_mode(LoginMode::Unlock).with_connection(&self.config.active_connection)));
            }
            _ => self.continue_start(),
        }
    }

    fn continue_start(&mut self) {
        if self.config.is_complete() {
            self.begin_session();
        } else {
            self.show_login("");
        }
    }

    pub fn on_password_loaded(&mut self, result: Result<Option<String>, String>) {
        self.sub_title = "offline".into();
        match result {
            Ok(Some(password)) => {
                self.config.password = password;
                self.continue_start();
            }
            Ok(None) => self.show_login("No password in the password manager yet"),
            Err(error) => self.show_login(&error),
        }
    }

    pub fn on_system_store(&mut self, available: bool) {
        self.system_store = Some(available);
        let methods = self.login_methods();
        let wanted = self.default_storage();
        for screen in &mut self.screens {
            if let Screen::Login(login) = screen {
                let chosen = login.method();
                login.methods = methods.clone();
                let keep = if login.mode == LoginMode::Login && chosen == crate::secrets::ONETIME && self.config.storage().is_empty() { wanted } else { chosen };
                login.storage = login.methods.iter().position(|method| *method == keep).unwrap_or(0);
            }
        }
    }

    /// The storage methods to offer: systemstore only with a password manager.
    pub fn login_methods(&self) -> Vec<&'static str> {
        crate::secrets::METHODS.iter().copied().filter(|method| *method != crate::secrets::SYSTEMSTORE || self.system_store == Some(true)).collect()
    }

    /// The chosen method, else the password manager if there is one, else onetime.
    fn default_storage(&self) -> &'static str {
        let chosen = self.config.storage();
        if let Some(method) = crate::secrets::METHODS.iter().find(|method| **method == chosen) {
            return method;
        }
        if self.system_store == Some(true) {
            crate::secrets::SYSTEMSTORE
        } else {
            crate::secrets::ONETIME
        }
    }

    /// Keeps the password of the config the given way and removes it from the other places.
    pub fn store_password(&mut self, method: &str, master: &str) {
        let account = self.config.secret_id();
        let password = self.config.password.clone();
        let before = self.config.storage().to_string();
        if method != crate::secrets::ONETIME {
            crate::secrets::onetime_forget(&account);
        }
        if method != crate::secrets::MASTERPASS {
            self.config.password_secret = None;
        }
        if method != crate::secrets::SYSTEMSTORE && before == crate::secrets::SYSTEMSTORE {
            let account = account.clone();
            tokio::task::spawn_blocking(move || crate::secrets::system_forget(&account));
        }
        match method {
            crate::secrets::ONETIME => {
                if let Err(error) = crate::secrets::onetime_save(&account, &password) {
                    self.warn(format!("Could not keep the password: {error}"));
                }
            }
            crate::secrets::MASTERPASS => self.config.password_secret = Some(crate::secrets::lock_with_master(&password, master)),
            crate::secrets::SYSTEMSTORE => {
                let tx = self.tx.clone();
                tokio::task::spawn_blocking(move || {
                    let _ = tx.send(AppEvent::PasswordStored(crate::secrets::system_save(&account, &password)));
                });
            }
            _ => {}
        }
        self.config.password_storage = method.to_string();
        if let Err(error) = self.config.save() {
            self.warn(error.to_string());
        }
    }

    pub fn on_password_stored(&mut self, result: Result<(), String>) {
        if let Err(error) = result {
            self.warn(format!("{error}; the password is kept until reboot instead"));
            self.store_password(crate::secrets::ONETIME, "");
        }
    }

    pub fn unlock(&mut self, master: &str) {
        let secret = self.config.password_secret.clone().unwrap_or_default();
        match crate::secrets::unlock_with_master(&secret, master) {
            Some(password) => {
                self.config.password = password;
                self.screens.retain(|screen| !matches!(screen, Screen::Login(_)));
                self.continue_start();
            }
            None => {
                if let Some(Screen::Login(login)) = self.screens.last_mut() {
                    login.busy = false;
                    login.master.clear();
                    login.message = "Wrong master password (ctrl+l: log in with the F-List password instead)".into();
                }
            }
        }
    }

    /// A new master password from the settings.
    pub fn set_master(&mut self, master: &str) {
        self.screens.pop();
        self.store_password(crate::secrets::MASTERPASS, master);
        self.notify("Password now kept encrypted with your master password", Severity::Information);
    }

    /// The setting password_storage: stores the password of this session the new way.
    pub fn change_storage(&mut self, method: &str) -> Result<String, String> {
        let method = if method.is_empty() { self.default_storage_without_choice() } else { method };
        if !crate::secrets::METHODS.contains(&method) {
            return Err(format!("one of {}", crate::secrets::METHODS.join(", ")));
        }
        if self.config.password.is_empty() {
            return Err("log in first, the password is needed to store it".into());
        }
        if method == crate::secrets::SYSTEMSTORE && self.system_store != Some(true) {
            return Err("no system password manager found (it needs a desktop session)".into());
        }
        if method == crate::secrets::MASTERPASS {
            let screen = LoginScreen::new(&self.config.account, self.login_methods(), method, "Choose a master password; it is asked at every start");
            self.screens.push(Screen::Login(screen.with_mode(LoginMode::SetMaster)));
            return Ok("enter the master password".into());
        }
        self.store_password(method, "");
        Ok(format!("password: {}", crate::secrets::describe(method)))
    }

    fn default_storage_without_choice(&self) -> &'static str {
        if self.system_store == Some(true) {
            crate::secrets::SYSTEMSTORE
        } else {
            crate::secrets::ONETIME
        }
    }

    pub fn show_login(&mut self, message: &str) {
        let screen = LoginScreen::new(&self.config.account, self.login_methods(), self.default_storage(), message);
        self.screens.push(Screen::Login(screen.with_connection(&self.config.active_connection)));
        if self.config.connections().is_empty() {
            self.open_connections();
        }
    }

    // ---------------------------------------------------------------- connections

    pub fn open_connections(&mut self) {
        let mut screen = crate::screens::ConnectionsScreen::new(&self.config);
        screen.ask_switch = !self.has_login();
        self.screens.push(Screen::Connections(screen));
    }

    fn has_login(&self) -> bool {
        self.screens.iter().any(|screen| matches!(screen, Screen::Login(_)))
    }

    /// Shows the active connection in the login window and the settings page.
    fn update_login_connection(&mut self) {
        let name = self.config.active_connection.clone();
        let account = self.config.account.clone();
        for screen in &mut self.screens {
            match screen {
                Screen::Login(login) => {
                    login.switch_connection(&name, &account);
                    login.message.clear();
                }
                Screen::Settings(settings) => settings.refresh(&self.config),
                _ => {}
            }
        }
    }

    /// Ends the session of the active connection: ticket, characters and notes belong to its server.
    fn leave_connection(&mut self) {
        self.shutdown_client();
        self.ticket.clear();
        self.session = None;
        self.characters.clear();
        self.sub_title = "offline".into();
    }

    /// From the settings page the session ends: back to the start, with the stored password of
    /// the connection now active, or the login.
    fn restart_with_connection(&mut self) {
        self.screens.retain(|screen| !matches!(screen, Screen::Settings(_) | Screen::Connections(_)));
        self.reset_view();
        self.restore_password();
    }

    /// Makes a connection active.
    pub fn select_connection(&mut self, name: &str) {
        let switching = !self.config.active_connection.eq_ignore_ascii_case(name);
        if switching {
            self.leave_connection();
            self.config.select(name);
            if let Err(error) = self.config.save() {
                self.warn(error.to_string());
            }
        }
        if matches!(self.screens.last(), Some(Screen::Connections(_))) {
            self.screens.pop();
        }
        if switching && !self.has_login() {
            self.restart_with_connection();
        } else {
            self.update_login_connection();
        }
    }

    pub fn save_connection(&mut self, original: Option<String>, name: &str, base_url: &str, chat_url: &str) {
        let before = self.config.clone();
        let old_folder = self.data_dir.join(self.connection_folder(original.as_deref()));
        if let Err(message) = self.config.save_connection(original.as_deref(), name, base_url, chat_url) {
            if let Some(Screen::Connections(screen)) = self.screens.last_mut() {
                if let Some(form) = &mut screen.form {
                    form.message = message;
                }
            }
            return;
        }
        if let Err(error) = self.config.save() {
            self.config = before;
            self.warn(error.to_string());
            return;
        }
        // a renamed connection takes its chats along
        let new_folder = self.data_dir.join(self.connection_folder(Some(name.trim())));
        if original.is_some() && old_folder != new_folder && old_folder.is_dir() && !new_folder.exists() {
            if let Err(error) = std::fs::rename(&old_folder, &new_folder) {
                self.warn(format!("Could not move {}: {error}", old_folder.display()));
            }
        }
        // the ticket belongs to the website it came from
        if before.base_url != self.config.base_url {
            self.ticket.clear();
            self.session = None;
        }
        if self.has_login() {
            self.select_connection(name.trim());
            return;
        }
        let edited_active = name.trim().eq_ignore_ascii_case(&self.config.active_connection);
        if let Some(Screen::Connections(screen)) = self.screens.last_mut() {
            screen.form = None;
            screen.refresh(&self.config);
            screen.message = if edited_active && before.websocket_url() != self.config.websocket_url() {
                format!("{} saved, the chat URL counts after /reconnect", name.trim())
            } else {
                format!("{} saved", name.trim())
            };
        }
        self.update_login_connection();
    }

    /// The chats folder of a connection, relative to the data folder.
    fn connection_folder(&self, name: Option<&str>) -> std::path::PathBuf {
        crate::config::chats_folder(name.and_then(|name| self.config.find_connection(name)).map(|connection| connection.name.as_str()))
    }

    /// Deletes a connection and forgets its stored password; the chats stay on disk.
    pub fn delete_connection(&mut self, name: &str) {
        let was_active = self.config.active_connection.eq_ignore_ascii_case(name);
        let Some(removed) = self.config.remove_connection(name) else { return };
        let secret_id = removed.secret_id();
        crate::secrets::onetime_forget(&secret_id);
        crate::session::forget(&secret_id);
        if removed.password_storage == crate::secrets::SYSTEMSTORE {
            tokio::task::spawn_blocking(move || crate::secrets::system_forget(&secret_id));
        }
        if was_active {
            self.leave_connection();
        }
        if let Err(error) = self.config.save() {
            self.warn(error.to_string());
        }
        if was_active && !self.has_login() {
            self.restart_with_connection();
            return;
        }
        if let Some(Screen::Connections(screen)) = self.screens.last_mut() {
            screen.refresh(&self.config);
            screen.message = format!("{} deleted", removed.name);
        }
        self.update_login_connection();
    }

    pub fn choose_character(&mut self, preferred: &str) {
        let preferred = if preferred.is_empty() { self.character.clone() } else { preferred.to_string() };
        self.screens.push(Screen::Character(CharacterScreen::new(self.characters.clone(), &preferred)));
    }

    /// The login of the active connection; a new one when account, password or website changed.
    fn session(&mut self) -> Session {
        let secret_id = self.config.secret_id();
        match &self.session {
            Some(session) if session.matches(&self.config.account, &self.config.password, &secret_id) => session.clone(),
            _ => {
                let session = Session::new(&self.config.account, &self.config.password, &secret_id);
                self.session = Some(session.clone());
                session
            }
        }
    }

    /// Logs in for the chat. The chat server takes a ticket only once, so every chat login gets a
    /// new one; the API calls go on with it.
    pub fn spawn_ticket(&mut self, purpose: TicketPurpose) {
        let tx = self.tx.clone();
        let session = match &purpose {
            TicketPurpose::Login { account, password, .. } => {
                let session = Session::new(account, password, &crate::config::secret_id(account, &self.config.base_url));
                self.login_session = Some(session.clone());
                session
            }
            _ => self.session(),
        };
        if matches!(purpose, TicketPurpose::Startup) {
            self.sub_title = "logging in...".into();
        }
        tokio::spawn(async move {
            let result = session.fresh_login().await;
            let _ = tx.send(AppEvent::Ticket(purpose, result));
        });
    }

    pub fn begin_session(&mut self) {
        self.spawn_ticket(TicketPurpose::Startup);
    }

    pub fn start_connection(&mut self) {
        self.generation += 1;
        let generation = self.generation;
        self.conn = None;
        self.online = false;
        self.sub_title = "connecting...".into();
        let identity = Identity {
            account: self.config.account.clone(),
            ticket: self.ticket.clone(),
            character: self.character.clone(),
            client_name: "Terminal Chat Client".into(),
            client_version: env!("CARGO_PKG_VERSION").into(),
        };
        let url = self.config.websocket_url();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            match Connection::connect(&url, &identity).await {
                Ok((connection, mut events)) => {
                    let _ = tx.send(AppEvent::Connected(generation, Ok(connection)));
                    while let Some(event) = events.recv().await {
                        if tx.send(AppEvent::Server(generation, event)).is_err() {
                            break;
                        }
                    }
                }
                Err(error) => {
                    let _ = tx.send(AppEvent::Connected(generation, Err(error)));
                }
            }
        });
    }

    pub fn on_ticket(&mut self, purpose: TicketPurpose, result: fchat::Result<LoginResult>) {
        match purpose {
            TicketPurpose::Login { account, password, storage, master } => match result {
                Err(error) => {
                    if let Some(Screen::Login(screen)) = self.screens.last_mut() {
                        screen.busy = false;
                        screen.message = error.to_string();
                    }
                }
                Ok(login) if login.characters.is_empty() => {
                    if let Some(Screen::Login(screen)) = self.screens.last_mut() {
                        screen.busy = false;
                        screen.message = "This account has no characters".into();
                    }
                }
                Ok(login) => {
                    self.screens.retain(|screen| !matches!(screen, Screen::Login(_)));
                    self.config.account = account;
                    self.config.password = password;
                    self.session = self.login_session.take();
                    self.store_password(&storage, &master);
                    let preferred = self.match_character(&self.config.character).unwrap_or(login.default_character.clone());
                    self.accept_login(login);
                    self.choose_character(&preferred);
                }
            },
            TicketPurpose::Startup => match result {
                Err(error) => {
                    self.sub_title = "offline".into();
                    self.show_login(&error.to_string());
                }
                Ok(login) => {
                    let default_character = login.default_character.clone();
                    self.accept_login(login);
                    match self.match_character(&self.config.character) {
                        None => {
                            self.sub_title = "offline".into();
                            let name = self.config.character.clone();
                            self.warn(format!("Character '{name}' not found on this account"));
                            self.choose_character(&default_character);
                        }
                        Some(name) => {
                            self.set_character(&name);
                            self.start_connection();
                        }
                    }
                }
            },
            TicketPurpose::Reconnect => match result {
                Err(error) if !error.is_temporary() => {
                    self.reconnect = None;
                    self.sub_title = "offline".into();
                    self.show_login(&error.to_string());
                }
                Err(error) => self.reconnect_failed(&error.to_string()),
                Ok(login) => {
                    self.accept_login(login);
                    self.start_connection();
                }
            },
        }
    }

    fn accept_login(&mut self, login: LoginResult) {
        self.ticket = login.ticket;
        self.characters = login.characters;
        self.bookmarks = login.bookmarks;
        self.bookmarks.sort_by_key(|name| name.to_lowercase());
        self.presence.set_bookmarks(&self.bookmarks);
        self.friend_pairs = login.friends;
    }

    pub fn match_character(&self, name: &str) -> Option<String> {
        let name = name.trim().to_lowercase();
        self.characters.iter().find(|character| character.to_lowercase() == name).cloned()
    }

    /// Makes `name` the active character; loads its chats, pins and status.
    pub fn set_character(&mut self, name: &str) {
        if self.config.character != name {
            self.config.character = name.to_string();
            let _ = self.config.save();
        }
        let chats_dir = self.data_dir.join(self.config.chats_folder());
        if self.character == name && self.store.base == chats_dir.join(name) {
            return;
        }
        self.character = name.to_string();
        self.store = ChatStore::new(name, &chats_dir);
        let base = self.store.base.clone();
        self.pins = Pins::load(base.join("pins.json"));
        self.ads = AdSettings::load(base.join("ads.json"), self.config.show_ads);
        self.muted = crate::stores::Muted::load(base.join("muted.json"));
        self.ad_drafts = AdDrafts::load(base.join("ad_drafts.json"));
        self.genders = GenderStore::load(chats_dir.join("genders.json"));
        self.own_status = OwnStatus::load(base.join("status.json"));
        self.store.get_or_create(CONSOLE, CONSOLE_KIND, Some("Console"));
        self.reset_view();
    }

    fn reset_view(&mut self) {
        if self.input_mode == InputMode::Ads {
            self.leave_ad_mode();
        }
        self.active_chat = None;
        self.pager.reset();
    }

    pub fn on_character_chosen(&mut self, name: Option<String>) {
        let Some(name) = name else {
            if !self.online && self.conn.is_none() && self.config.character.is_empty() {
                self.show_login("");
            }
            return;
        };
        self.shutdown_client();
        self.config.character = name.clone();
        let _ = self.config.save();
        self.set_character(&name);
        self.begin_session();
    }

    pub fn shutdown_client(&mut self) {
        self.save_files();
        self.online = false;
        self.was_online = false;
        self.reconnect = None;
        self.generation += 1;
        self.conn = None;
        self.pending_open.clear();
        self.unconfirmed.clear();
        self.forget_channels();
    }

    /// Forgets the server-side channel state, so the channels are joined again after a reconnect.
    /// The chats themselves stay in the store.
    fn forget_channels(&mut self) {
        self.joining.clear();
        self.pending_create.clear();
        self.joined.clear();
        self.presence = Presence::default();
        self.presence.set_bookmarks(&self.bookmarks);
    }

    pub fn logout(&mut self) {
        self.shutdown_client();
        self.ticket.clear();
        self.session = None;
        // logging out forgets the password and the saved login everywhere; the chosen method stays
        let account = self.config.secret_id();
        crate::secrets::onetime_forget(&account);
        crate::session::forget(&account);
        if self.config.storage() == crate::secrets::SYSTEMSTORE {
            tokio::task::spawn_blocking(move || crate::secrets::system_forget(&account));
        }
        self.config.password_secret = None;
        self.config.password.clear();
        let _ = self.config.save();
        self.reset_view();
        self.sub_title = "offline".into();
        self.show_login("");
    }

    pub fn save_files(&mut self) {
        self.genders.save();
        self.store_ad_draft();
        self.ad_drafts.save();
    }

    // ---------------------------------------------------------------- connection events

    pub fn on_connected(&mut self, generation: u64, result: fchat::Result<Connection>) {
        if generation != self.generation {
            return;
        }
        match result {
            Ok(connection) => self.conn = Some(connection),
            Err(error) => self.connection_failed(&error.to_string()),
        }
    }

    fn connection_failed(&mut self, error: &str) {
        if self.reconnect.is_some() {
            self.reconnect_failed(error);
        } else {
            self.sub_title = "offline".into();
            self.notify(error.to_string(), Severity::Error);
        }
    }

    fn reconnect_failed(&mut self, error: &str) {
        let Some(state) = self.reconnect.as_mut() else { return };
        state.attempt += 1;
        let attempt = state.attempt;
        let delay = RECONNECT_DELAYS[attempt.min(RECONNECT_DELAYS.len() - 1)];
        state.due = Instant::now() + Duration::from_secs(delay);
        state.in_flight = false;
        self.log_console(&format!("Reconnect attempt {attempt} failed: {error}"));
    }

    pub fn schedule_reconnect(&mut self, immediate: bool) {
        let delay = if immediate { 0 } else { RECONNECT_DELAYS[0] };
        self.reconnect = Some(Reconnect { attempt: 0, due: Instant::now() + Duration::from_secs(delay), in_flight: false });
    }

    fn connection_lost(&mut self, reason: &str) {
        if self.reconnect.as_ref().is_some_and(|state| state.in_flight) {
            self.conn = None;
            self.reconnect_failed(reason);
            return;
        }
        if !self.online && self.reconnect.is_none() && self.conn.is_none() {
            return;
        }
        self.online = false;
        self.conn = None;
        self.stop_lines();
        self.forget_channels();
        self.sub_title = "disconnected".into();
        self.log_console(&format!("Connection to the chat server lost: {reason}"));
        self.report_unconfirmed();
        if self.last_error.is_some_and(|number| NO_RECONNECT_ERRORS.contains(&number)) {
            self.log_console("Not reconnecting automatically after this error, use /reconnect");
            self.notify_titled("", "Connection to the chat server lost, use /reconnect", Severity::Error, 15);
            return;
        }
        self.notify_titled("", "Connection to the chat server lost, reconnecting ...", Severity::Error, 10);
        if self.reconnect.is_none() {
            // a rejected ticket is replaced right away
            self.schedule_reconnect(self.last_error == Some(4));
        }
    }

    /// Asks tmux in the background whether a client is attached, where the pane sits and how big
    /// a cell of the client is. Answers with `AppEvent::Attached`.
    pub fn query_tmux(&self) {
        if !self.images.enabled() || std::env::var_os("TMUX").is_none() {
            return;
        }
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let format = "#{session_attached} #{pane_left} #{pane_top} #{client_cell_width} #{client_cell_height}";
            let output = std::process::Command::new("tmux").args(["display-message", "-p", format]).output();
            if let Ok(output) = output {
                let (attached, left, top, cell) = parse_tmux_state(&String::from_utf8_lossy(&output.stdout));
                let _ = tx.send(AppEvent::Attached(attached, left, top, cell));
            }
        });
    }

    /// The terminal changed its size: maybe the cell size too (other font, other terminal).
    pub fn on_resize(&mut self) {
        if !self.images.enabled() {
            return;
        }
        if std::env::var_os("TMUX").is_some() {
            self.query_tmux();
        } else if let Some((width, height)) = crate::images::window_font() {
            self.images.set_font(width, height);
        }
    }

    /// Answer of `query_tmux`. On attaching, the client may be another terminal with other cells.
    pub fn on_attached(&mut self, attached: bool, left: u16, top: u16, cell: Option<(u16, u16)>) {
        self.images.attached = attached;
        self.images.set_pane(left, top);
        if !attached {
            return;
        }
        // tmux older than 3.4 does not know the cell size; it passes the pixels on in TIOCGWINSZ
        if let Some((width, height)) = cell.or_else(crate::images::window_font) {
            self.images.set_font(width, height);
        }
    }

    /// Called every second.
    pub fn on_tick(&mut self) {
        let now = Instant::now();
        self.toasts.retain(|toast| toast.expires > now);
        self.step_lines(now);
        self.ticks += 1;
        if self.ticks.is_multiple_of(5) {
            self.query_tmux();
        }

        if let Some(state) = &self.reconnect {
            if !self.online && !state.in_flight {
                if now >= state.due {
                    self.reconnect.as_mut().unwrap().in_flight = true;
                    self.sub_title = "reconnecting...".into();
                    self.spawn_ticket(TicketPurpose::Reconnect);
                } else {
                    let remaining = (state.due - now).as_secs() + 1;
                    self.sub_title = format!("disconnected \u{2014} reconnecting in {remaining}s (/reconnect: now)");
                }
            }
        }

        if now.duration_since(self.last_gender_save) >= GENDER_SAVE {
            self.last_gender_save = now;
            self.save_files();
        }
        if self.online && self.last_list_refresh.is_none_or(|time| now.duration_since(time) >= LIST_REFRESH) {
            self.last_list_refresh = Some(now);
            let removed = self.store.cleanup(self.config.log_keep_days);
            if removed > 0 {
                self.log_console(&format!("Removed {removed} old log files"));
            }
            self.send(opcode::LIST_OFFICIAL_CHANNELS, None);
            self.send(opcode::LIST_PRIVATE_CHANNELS, None);
        }
        self.pager_op(|pager, src| pager.check_day(src));
    }

    pub fn on_server(&mut self, generation: u64, event: fchat::Event) {
        if generation != self.generation {
            return;
        }
        match event {
            fchat::Event::Closed(reason) => self.connection_lost(&reason),
            fchat::Event::Message(message) => {
                let now = Instant::now();
                self.unconfirmed.retain(|item| now.duration_since(item.sent) < DELIVERY_GRACE);
                let data = clean_data(message.data);
                self.handle_message(&message.op, data);
            }
        }
    }

    pub fn send(&self, op: &str, data: Option<Value>) {
        if let Some(connection) = &self.conn {
            connection.send(op, data);
        }
    }

    // ---------------------------------------------------------------- server messages

    fn handle_message(&mut self, op: &str, mut data: Value) {
        if let Some(channel) = data.get("channel").and_then(Value::as_str).map(String::from) {
            data["channel"] = Value::String(self.canonical_channel(&channel));
        }
        match op {
            opcode::PING => {
                if let Some(connection) = &self.conn {
                    connection.send_priority(opcode::PING, None);
                }
            }
            opcode::IDENTIFY => self.on_identified(),
            opcode::PRIVATE_MESSAGE => {
                self.on_private_message(text_of(&data, "character"), text_of(&data, "message"));
            }
            opcode::CHANNEL_MESSAGE => {
                self.on_channel_message(text_of(&data, "channel"), text_of(&data, "character"), text_of(&data, "message"));
            }
            opcode::ROLEPLAY_AD => {
                self.on_ad(text_of(&data, "channel"), text_of(&data, "character"), text_of(&data, "message"));
            }
            opcode::ROLL => self.on_roll(&data),
            opcode::LIST_OFFICIAL_CHANNELS => {
                for channel in data.get("channels").and_then(Value::as_array).into_iter().flatten() {
                    let name = text_of(channel, "name");
                    self.official.entry(name.to_string()).or_insert_with(|| name.to_string());
                }
            }
            opcode::LIST_PRIVATE_CHANNELS => {
                for channel in data.get("channels").and_then(Value::as_array).into_iter().flatten() {
                    let code = text_of(channel, "name");
                    self.open_private.entry(code.to_string()).or_insert_with(|| text_of(channel, "title").to_string());
                }
            }
            opcode::JOIN_CHANNEL => self.on_join(&data),
            opcode::LEAVE_CHANNEL => {
                let (code, character) = (text_of(&data, "channel"), text_of(&data, "character"));
                if self.is_me(character) {
                    self.on_left(code);
                } else {
                    self.presence.remove_member(code, character);
                }
            }
            opcode::LIST_CHARACTERS => {
                for entry in data.get("characters").and_then(Value::as_array).into_iter().flatten() {
                    let field = |index: usize| entry.get(index).and_then(Value::as_str);
                    let Some(name) = field(0) else { continue };
                    self.presence.set_online(name, field(2).unwrap_or("online"), field(3).unwrap_or(""));
                    self.genders.set(name, field(1));
                }
            }
            opcode::USER_CONNECTED => {
                let name = text_of(&data, "identity").to_string();
                self.presence.set_online(&name, data.get("status").and_then(Value::as_str).unwrap_or("online"), "");
                self.genders.set(&name, data.get("gender").and_then(Value::as_str));
                let friend = self.is_friend(&name);
                self.on_presence_notice(&name, "is online", friend);
            }
            opcode::GONE_OFFLINE => {
                let name = text_of(&data, "character").to_string();
                let friend = self.is_friend(&name);
                self.presence.set_offline(&name);
                self.on_presence_notice(&name, "went offline", friend);
            }
            opcode::FRIENDS_LIST => self.on_friends(&data),
            opcode::STATUS => {
                self.presence.set_status(text_of(&data, "character"), text_of(&data, "status"), text_of(&data, "statusmsg"));
            }
            opcode::CHANNEL_DESCRIPTION => {
                self.descriptions.insert(text_of(&data, "channel").to_string(), text_of(&data, "description").to_string());
            }
            opcode::INITIAL_CHANNEL_DATA => {
                let names: Vec<String> = data
                    .get("users")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .map(|user| text_of(user, "identity").to_string())
                    .collect();
                self.presence.set_members(text_of(&data, "channel"), &names);
            }
            opcode::LIST_OPS => {
                let names: Vec<String> = data
                    .get("oplist")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|name| name.as_str().map(String::from))
                    .collect();
                self.presence.set_ops(text_of(&data, "channel"), &names);
            }
            opcode::PROMOTE_OP => {
                let (code, name) = (text_of(&data, "channel").to_string(), text_of(&data, "character").to_string());
                self.presence.add_op(&code, &name);
                self.on_channel_event(&code, &format!("{name} is now a channel operator"), "");
            }
            opcode::DEMOTE_OP => {
                let (code, name) = (text_of(&data, "channel").to_string(), text_of(&data, "character").to_string());
                self.presence.remove_op(&code, &name);
                self.on_channel_event(&code, &format!("{name} is no longer a channel operator"), "");
            }
            opcode::INVITE => {
                let code = text_of(&data, "name").to_string();
                let title = match text_of(&data, "title") {
                    "" => code.clone(),
                    title => title.to_string(),
                };
                self.on_invited(text_of(&data, "sender"), &code, &title);
            }
            opcode::KICK | opcode::BAN => {
                let verb = if op == opcode::KICK { "kicked" } else { "banned" };
                let name = text_of(&data, "character").to_string();
                let operator = data.get("operator").and_then(Value::as_str).unwrap_or("?");
                let text = format!("{operator} {verb} {name}");
                self.on_channel_event(text_of(&data, "channel"), &text, &name);
            }
            opcode::TIMEOUT => {
                let name = text_of(&data, "character").to_string();
                let operator = data.get("operator").and_then(Value::as_str).unwrap_or("?");
                let length = data.get("length").map(|v| v.to_string()).unwrap_or_else(|| "?".into());
                let text = format!("{operator} timed out {name} for {length} minutes");
                self.on_channel_event(text_of(&data, "channel"), &text, &name);
            }
            opcode::BANLIST => {
                let list = text_of(&data, "banlist").to_string();
                let code = text_of(&data, "channel").to_string();
                let text = if list.is_empty() { "The ban list is empty".to_string() } else { format!("Ban list: {list}") };
                if self.store.find(CHANNEL, &code).is_some() {
                    self.on_channel_message(&code, "System", &text);
                } else {
                    self.log_console(&text);
                }
            }
            opcode::ERROR => self.on_error(&data),
            opcode::SERVER_HELLO => {
                let message = data.get("message").and_then(Value::as_str).unwrap_or("Server hello").to_string();
                self.log_console(&message);
            }
            opcode::NUMBER_OF_CONNECTED_USERS => {
                let count = data.get("count").map(|v| v.to_string()).unwrap_or_else(|| "?".into());
                self.log_console(&format!("{count} users online"));
            }
            opcode::BROADCAST => {
                let message = text_of(&data, "message").to_string();
                self.notify_titled("Broadcast", message.clone(), Severity::Information, 20);
                self.log_console(&format!("Broadcast: {message}"));
            }
            opcode::SITE_EVENT => self.on_site_event(&data),
            opcode::VARIABLES => {
                if let Some(name) = data.get("variable").and_then(Value::as_str) {
                    self.variables.insert(name.to_string(), data.get("value").cloned().unwrap_or(Value::Null));
                }
            }
            opcode::SYSTEM_MESSAGE => {
                let message = text_of(&data, "message").to_string();
                let channel = text_of(&data, "channel");
                if !channel.is_empty() && self.store.find(CHANNEL, channel).is_some() {
                    self.on_channel_message(channel, "System", &message);
                } else {
                    self.notify_titled("System", message.clone(), Severity::Information, TOAST_SECONDS);
                    self.log_console(&message);
                }
            }
            _ => {}
        }
    }

    fn on_identified(&mut self) {
        self.online = true;
        self.last_list_refresh = None;
        self.update_subtitle();
        if !self.own_status.is_default() {
            self.send_status();
        }
        // a first connection that needed a second attempt still joins the pins and default channels
        let was_reconnect = self.reconnect.take().is_some() && self.was_online;
        self.was_online = true;
        self.send(opcode::LIST_OFFICIAL_CHANNELS, None);
        self.send(opcode::LIST_PRIVATE_CHANNELS, None);
        if was_reconnect {
            let channels: Vec<String> =
                self.store.chats.iter().filter(|chat| chat.kind == CHANNEL).map(|chat| chat.key.clone()).collect();
            for code in channels {
                self.join(&code, false);
            }
            let character = self.character.clone();
            self.log_console(&format!("Reconnected as [user]{character}[/user]"));
            self.notify("Reconnected to the chat server", Severity::Information);
            return;
        }
        self.restore_pins();
        let defaults = self.config.default_channels.clone();
        for (index, channel) in defaults.iter().enumerate() {
            self.join(channel, index == 0);
        }
        for note in std::mem::take(&mut self.startup_notes) {
            self.log_console(&note);
        }
        let character = self.character.clone();
        self.log_console(&format!("Connected as [user]{character}[/user]"));
        if defaults.is_empty() && self.active_chat.is_none() {
            if let Some(first) = self.first_chat_id() {
                self.open_chat(&first);
            }
        }
    }

    pub fn update_subtitle(&mut self) {
        self.sub_title = format!("{} \u{2014} as {}", self.own_status.status, self.character);
    }

    fn on_error(&mut self, data: &Value) {
        if let Some(number) = data.get("number").and_then(Value::as_i64) {
            self.last_error = Some(number);
            // identification failed: the next connection needs a new ticket
            if number == 4 {
                if let Some(session) = &self.session {
                    session.forget_ticket(&self.ticket);
                }
            }
        }
        let number = data.get("number").map(|v| v.to_string()).unwrap_or_else(|| "null".into());
        let text = format!("Error {number}: {}", text_of(data, "message"));
        self.notify(text.clone(), Severity::Error);
        self.log_console(&text);
    }

    fn on_site_event(&mut self, data: &Value) {
        let kind = data.get("type").and_then(Value::as_str).unwrap_or("event");
        let name = data.get("name").and_then(Value::as_str).filter(|n| !n.is_empty());
        let friend_news = match kind {
            "friendrequest" => Some("Friend request from"),
            "friendadd" => Some("New friend:"),
            "friendremove" => Some("Friendship ended:"),
            _ => None,
        };
        if let Some(news) = friend_news {
            self.notify(format!("{news} {}", name.unwrap_or("?")), Severity::Information);
            self.bell();
            self.friends_call(crate::friends::Request::Load);
        }
        if let (true, Some(name)) = (kind == "bookmarkadd" || kind == "bookmarkremove", name) {
            if kind == "bookmarkadd" {
                self.presence.add_bookmark(name);
                if !self.bookmarks.iter().any(|b| b.eq_ignore_ascii_case(name)) {
                    self.bookmarks.push(name.to_string());
                }
            } else {
                self.presence.remove_bookmark(name);
                self.bookmarks.retain(|b| !b.eq_ignore_ascii_case(name));
            }
        }
        let who = ["name", "sender", "character"].iter().map(|key| text_of(data, key)).find(|v| !v.is_empty()).unwrap_or("");
        let details = ["subject", "title"].iter().map(|key| text_of(data, key)).find(|v| !v.is_empty()).unwrap_or("");
        let mut text = format!("Site event: {kind}");
        if !who.is_empty() {
            text.push_str(&format!(" from [user]{who}[/user]"));
        }
        if !details.is_empty() {
            text.push_str(&format!(" - {details}"));
        }
        self.log_console(&text);
    }

    fn account_friends(&self) -> Option<Vec<String>> {
        let pairs = self.friend_pairs.as_ref().filter(|pairs| !pairs.is_empty())?;
        let own: HashSet<String> = self.characters.iter().map(|name| name.to_lowercase()).collect();
        let mut friends: Vec<String> = Vec::new();
        for (source, dest) in pairs {
            let chosen = if own.contains(&source.to_lowercase()) {
                dest
            } else if own.contains(&dest.to_lowercase()) || own.is_empty() {
                source
            } else {
                continue;
            };
            if !friends.contains(chosen) {
                friends.push(chosen.clone());
            }
        }
        friends.sort_by_key(|name| name.to_lowercase());
        (!friends.is_empty()).then_some(friends)
    }

    fn on_friends(&mut self, data: &Value) {
        let friends = self.account_friends().unwrap_or_else(|| {
            data.get("characters")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .filter(|name| !self.presence.bookmarks.contains(&name.to_lowercase()))
                .map(String::from)
                .collect()
        });
        self.presence.set_friends(&friends);
    }

    fn is_friend(&self, name: &str) -> bool {
        self.presence.friends.contains(&name.to_lowercase()) && !self.is_me(name)
    }

    pub fn is_me(&self, name: &str) -> bool {
        !name.is_empty() && name.eq_ignore_ascii_case(&self.character)
    }

    fn on_roll(&mut self, data: &Value) {
        let message = text_of(data, "message").to_string();
        if let Some(channel) = data.get("channel").and_then(Value::as_str) {
            self.on_channel_message(channel, "System", &message);
            return;
        }
        let character = text_of(data, "character");
        let partner = if self.is_me(character) { text_of(data, "recipient") } else { character };
        if !partner.is_empty() {
            let partner = partner.to_string();
            self.on_private_system(&partner, &message);
        }
    }

    fn on_join(&mut self, data: &Value) {
        let code = text_of(data, "channel").to_string();
        let identity = data.get("character").and_then(|c| c.get("identity")).and_then(Value::as_str).unwrap_or("");
        if !self.is_me(identity) {
            self.presence.add_member(&code, identity);
            return;
        }
        let title = match text_of(data, "title") {
            "" => code.clone(),
            title => title.to_string(),
        };
        self.on_joined(&code, &title);
    }

    // ---------------------------------------------------------------- channels and chats

    pub fn canonical_channel(&self, code: &str) -> String {
        let lowered = code.to_lowercase();
        let known = self
            .joined
            .keys()
            .chain(self.joining.iter())
            .chain(self.pending_open.iter())
            .chain(self.store.chats.iter().filter(|chat| chat.kind == CHANNEL).map(|chat| &chat.key));
        known.into_iter().find(|key| key.to_lowercase() == lowered).cloned().unwrap_or_else(|| code.to_string())
    }

    pub fn resolve_channel(&self, name_or_code: &str) -> String {
        let lowered = name_or_code.to_lowercase();
        let by_name = self
            .joined
            .iter()
            .chain(self.open_private.iter())
            .find(|(_, title)| title.to_lowercase() == lowered)
            .map(|(code, _)| code.clone())
            .or_else(|| self.official.contains_key(name_or_code).then(|| name_or_code.to_string()));
        if let Some(code) = by_name {
            return code;
        }
        self.joined
            .keys()
            .find(|code| code.to_lowercase() == lowered)
            .cloned()
            .or_else(|| self.open_private.contains_key(name_or_code).then(|| name_or_code.to_string()))
            .or_else(|| self.official.contains_key(name_or_code).then(|| name_or_code.to_string()))
            .unwrap_or_else(|| name_or_code.to_string())
    }

    pub fn channel_title(&self, code: &str) -> Option<String> {
        self.joined.get(code).cloned().or_else(|| {
            let lowered = code.to_lowercase();
            self.joined.iter().find(|(key, _)| key.to_lowercase() == lowered).map(|(_, title)| title.clone())
        })
    }

    pub fn join(&mut self, name_or_code: &str, open_chat: bool) {
        let code = self.resolve_channel(name_or_code);
        if self.joined.contains_key(&code) {
            if open_chat {
                self.open_chat(&make_id(CHANNEL, &code));
            }
            return;
        }
        if open_chat {
            self.pending_open.insert(code.clone());
        }
        if self.joining.contains(&code) {
            return;
        }
        self.joining.insert(code.clone());
        self.send(opcode::JOIN_CHANNEL, Some(json!({"channel": code})));
    }

    pub fn leave(&mut self, code: &str) {
        self.joining.remove(code);
        self.joined.remove(code);
        self.presence.drop_channel(code);
        self.send(opcode::LEAVE_CHANNEL, Some(json!({"channel": code})));
    }

    fn restore_pins(&mut self) {
        let pins = self.pins.items.clone();
        for pin in pins {
            if pin.kind == CHANNEL {
                self.store.get_or_create(&pin.key, CHANNEL, pin.title.as_deref());
                self.join(&pin.key, false);
            } else {
                self.store.get_or_create(&pin.key, USER, pin.title.as_deref());
            }
        }
    }

    fn on_joined(&mut self, code: &str, title: &str) {
        self.joining.remove(code);
        self.joined.insert(code.to_string(), title.to_string());
        let chat_id = self.store.get_or_create(code, CHANNEL, Some(title)).id();
        if self.pending_open.remove(code) | self.pending_create.remove(&title.to_lowercase()) {
            self.open_chat(&chat_id);
        }
    }

    fn on_left(&mut self, code: &str) {
        self.joined.remove(code);
        self.presence.drop_channel(code);
        let chat_id = make_id(CHANNEL, code);
        self.store.remove(&chat_id);
        self.chat_removed(&chat_id);
    }

    pub fn create_room(&mut self, title: &str) {
        self.pending_create.insert(title.to_lowercase());
        self.send(opcode::CREATE_PRIVATE_CHANNEL, Some(json!({"channel": title})));
    }

    fn on_channel_event(&mut self, code: &str, text: &str, removed: &str) {
        if !removed.is_empty() {
            self.presence.remove_member(code, removed);
            if self.is_me(removed) {
                self.notify_titled("", text, Severity::Warning, 15);
                self.on_left(code);
                return;
            }
        }
        if self.store.find(CHANNEL, code).is_some() {
            self.on_channel_message(code, "System", text);
        }
    }

    pub fn invite(&mut self, code: &str, name: &str) {
        self.send(opcode::INVITE, Some(json!({"channel": code, "character": name})));
    }

    fn on_invited(&mut self, sender: &str, code: &str, title: &str) {
        self.open_private.entry(code.to_string()).or_insert_with(|| title.to_string());
        let title = html_unescape(title);
        self.notify_titled("Invitation", format!("{sender} invited you to {title}\n/join {title}"), Severity::Information, 30);
        self.log_console(&format!("[user]{sender}[/user] invited you to {title} - /join {title}"));
    }

    pub fn log_console(&mut self, text: &str) {
        let Some(chat) = self.store.find(CONSOLE, CONSOLE).cloned() else { return };
        let line = self.store.append(&chat, "System", text);
        self.show_line(&chat.id(), &line, true);
    }

    pub fn find_online(&self, name: &str) -> Option<String> {
        self.presence.find_online(name)
    }

    pub fn open_private(&mut self, character: &str) {
        let name = match self.find_online(character) {
            Some(name) => name,
            None => match self.store.find_user(character) {
                Some(existing) => existing.key.clone(),
                None => {
                    self.warn(format!("'{character}' is not online or does not exist"));
                    return;
                }
            },
        };
        let chat_id = self.store.get_or_create(&name, USER, None).id();
        self.open_chat(&chat_id);
    }

    pub fn check_online(&mut self) -> bool {
        if !self.online {
            self.warn("Not connected, nothing was sent");
        }
        self.online
    }

    /// Sends a chat or private message and logs it. Returns false if nothing was sent.
    pub fn send_message(&mut self, chat_id: &str, message: &str) -> bool {
        if !self.check_online() {
            return false;
        }
        let Some(chat) = self.store.get(chat_id).cloned() else { return false };
        if chat.kind == USER && self.find_online(&chat.key).is_none() {
            self.warn(format!("{} is offline, message not sent", chat.title));
            return false;
        }
        if chat.kind == CHANNEL {
            self.send(opcode::CHANNEL_MESSAGE, Some(json!({"channel": chat.key, "message": message})));
        } else {
            self.send(opcode::PRIVATE_MESSAGE, Some(json!({"recipient": chat.key, "message": message})));
        }
        let line = self.store.append(&chat, &self.character, message);
        self.show_line(chat_id, &line, true);
        self.remember_unconfirmed(chat_id, message);
        true
    }

    fn remember_unconfirmed(&mut self, chat_id: &str, text: &str) {
        self.unconfirmed.push(Unconfirmed { chat_id: chat_id.to_string(), text: text.to_string(), sent: Instant::now() });
    }

    /// After a lost connection: marks the own messages sent after the last sign of life.
    fn report_unconfirmed(&mut self) {
        let items = std::mem::take(&mut self.unconfirmed);
        if !items.is_empty() {
            self.warn(format!("{} message(s) possibly not delivered, see the chat log", items.len()));
        }
        for item in items {
            let Some(chat) = self.store.get(&item.chat_id).cloned() else { continue };
            let short: String = item.text.chars().take(60).collect();
            let short = if short.len() < item.text.len() { format!("{short}...") } else { short };
            let line = self.store.append(&chat, "System", &format!("(possibly not delivered) {short}"));
            self.show_line(&item.chat_id, &line, true);
            self.log_console(&format!("Possibly not delivered to {}: {short}", chat.title));
        }
    }

    pub fn ad_wait_seconds(&self, code: &str) -> u64 {
        let flood = self.variables.get("lfrp_flood").and_then(Value::as_f64).unwrap_or(600.0);
        match self.last_ad.get(&code.to_lowercase()) {
            Some(time) => (flood - time.elapsed().as_secs_f64() + 0.999).max(0.0) as u64,
            None => 0,
        }
    }

    pub fn send_ad(&mut self, chat_id: &str, message: &str) {
        if !self.check_online() {
            return;
        }
        let Some(chat) = self.store.get(chat_id).cloned() else { return };
        self.send(opcode::ROLEPLAY_AD, Some(json!({"channel": chat.key, "message": message})));
        self.last_ad.insert(chat.key.to_lowercase(), Instant::now());
        let line = self.store.append(&chat, &format!("{AD_PREFIX}{}", self.character), message);
        self.show_line(chat_id, &line, true);
        self.remember_unconfirmed(chat_id, message);
    }

    pub fn roll(&mut self, chat_id: &str, dice: &str) {
        let Some(chat) = self.store.get(chat_id).cloned() else { return };
        let payload = if chat.kind == CHANNEL {
            json!({"channel": chat.key, "dice": dice})
        } else {
            json!({"recipient": chat.key, "dice": dice})
        };
        self.send(opcode::ROLL, Some(payload));
    }

    fn on_private_system(&mut self, partner: &str, message: &str) {
        let chat = self.store.get_or_create(partner, USER, None).clone();
        let line = self.store.append(&chat, "System", message);
        self.show_line(&chat.id(), &line, true);
    }

    fn on_presence_notice(&mut self, name: &str, text: &str, friend: bool) {
        let chat = self.store.find_user(name).cloned();
        if let Some(chat) = &chat {
            let line = self.store.append(chat, "System", &format!("[user]{name}[/user] {text}"));
            self.show_line(&chat.id(), &line, false);
        }
        if chat.is_some() || friend {
            self.log_console(&format!("[user]{name}[/user] {text}"));
        }
    }

    fn on_private_message(&mut self, sender: &str, message: &str) {
        let chat = self.store.get_or_create(sender, USER, None).clone();
        let line = self.store.append(&chat, sender, message);
        self.show_line(&chat.id(), &line, true);
        self.ping(&chat.id());
    }

    /// The terminal bell for a new message, unless the chat is muted.
    fn ping(&mut self, chat_id: &str) {
        if !self.muted.contains(chat_id) {
            self.bell();
        }
    }

    /// The terminal bell if `ping` is on, at most once a second.
    fn bell(&mut self) {
        if !self.config.ping {
            return;
        }
        if self.last_ping.is_some_and(|last| last.elapsed() < Duration::from_secs(1)) {
            return;
        }
        self.last_ping = Some(Instant::now());
        self.osc_queue.push("\x07".into());
    }

    fn channel_chat(&mut self, code: &str) -> crate::store::Chat {
        if let Some(chat) = self.store.find(CHANNEL, code) {
            return chat.clone();
        }
        let title = self.channel_title(code);
        self.store.get_or_create(code, CHANNEL, title.as_deref()).clone()
    }

    fn on_channel_message(&mut self, code: &str, sender: &str, message: &str) {
        let chat = self.channel_chat(code);
        let line = self.store.append(&chat, sender, message);
        self.show_line(&chat.id(), &line, true);
        self.ping(&chat.id());
    }

    fn on_ad(&mut self, code: &str, sender: &str, message: &str) {
        let chat = self.channel_chat(code);
        let line = self.store.append(&chat, &format!("{AD_PREFIX}{sender}"), message);
        if self.ads.visible(code) {
            self.show_line(&chat.id(), &line, true);
        }
    }

    pub fn send_status(&mut self) {
        let payload = json!({"status": self.own_status.status, "statusmsg": self.own_status.message});
        self.send(opcode::STATUS, Some(payload));
    }

    // ---------------------------------------------------------------- chat view

    /// Runs `f` with the pager and a source for the open chat.
    pub fn pager_op<R>(&mut self, f: impl FnOnce(&mut Pager, &Source) -> R) -> Option<R> {
        let id = self.active_chat.clone()?;
        let chat = self.store.get(&id)?.clone();
        let App { pager, store, ads, genders, images, .. } = self;
        let name_style = |name: &str| gender_style(genders.get(name));
        let image_width = |key: &Key| images.slot_width(key);
        let source = Source { store, ads, chat: &chat, name_style: &name_style, image_width: &image_width };
        Some(f(pager, &source))
    }

    pub fn name_style(&self, name: &str) -> ratatui::style::Style {
        gender_style(self.genders.get(name))
    }

    pub fn first_chat_id(&self) -> Option<String> {
        [CHANNEL, USER, CONSOLE]
            .iter()
            .find_map(|kind| self.store.chats.iter().find(|chat| chat.kind == *kind))
            .map(|chat| chat.id())
    }

    /// Chat ids in the order of the chat list: console, channels, private chats.
    pub fn list_ids(&self) -> Vec<Option<String>> {
        let mut ids = Vec::new();
        for kind in [CONSOLE, CHANNEL, USER] {
            let group: Vec<String> = self.store.chats.iter().filter(|chat| chat.kind == kind).map(|chat| chat.id()).collect();
            if group.is_empty() {
                continue;
            }
            if !ids.is_empty() {
                ids.push(None);
            }
            ids.extend(group.into_iter().map(Some));
        }
        ids
    }

    pub fn current_chat(&self) -> Option<&crate::store::Chat> {
        self.active_chat.as_ref().and_then(|id| self.store.get(id))
    }

    pub fn open_chat(&mut self, chat_id: &str) {
        let Some(chat) = self.store.get(chat_id).cloned() else { return };
        if self.input_mode == InputMode::Ads && self.ad_channel.as_deref() != Some(chat.key.as_str()) {
            if chat.kind == CHANNEL {
                self.store_ad_draft();
                self.ad_channel = Some(chat.key.clone());
                let draft = self.ad_drafts.get(&chat.key);
                self.input.set_text(&draft);
            } else {
                self.leave_ad_mode();
            }
        }
        self.active_chat = Some(chat_id.to_string());
        self.input.use_history(chat_id);
        if let Some(chat) = self.store.get_mut(chat_id) {
            chat.unread = false;
        }
        self.sidebar_tab = if chat.kind == CHANNEL { SidebarTab::Channel } else { SidebarTab::Friends };
        let id = chat_id.to_string();
        self.pager_op(|pager, src| pager.open(src, &id, None, true));
        self.update_input_mode();
    }

    pub fn show_line(&mut self, chat_id: &str, line: &str, mark_unread: bool) {
        if self.active_chat.as_deref() == Some(chat_id) {
            let line = line.to_string();
            self.pager_op(|pager, src| pager.append(src, &line));
            return;
        }
        if mark_unread {
            if let Some(chat) = self.store.get_mut(chat_id) {
                chat.unread = true;
            }
        }
    }

    fn chat_removed(&mut self, chat_id: &str) {
        if self.active_chat.as_deref() != Some(chat_id) {
            return;
        }
        self.active_chat = None;
        match self.first_chat_id() {
            Some(first) => self.open_chat(&first),
            None => self.pager.reset(),
        }
    }

    pub fn close_chat(&mut self) {
        let Some(chat) = self.current_chat().cloned() else { return };
        if chat.kind == CONSOLE {
            self.warn("The console cannot be closed");
            return;
        }
        if chat.kind == CHANNEL {
            self.leave(&chat.key);
        }
        self.store.remove(&chat.id());
        self.chat_removed(&chat.id());
    }

    pub fn select_relative_chat(&mut self, step: isize) {
        let ids: Vec<String> = self.list_ids().into_iter().flatten().collect();
        if ids.is_empty() {
            return;
        }
        let current = self.active_chat.as_ref().and_then(|id| ids.iter().position(|other| other == id)).unwrap_or(0);
        let next = (current as isize + step).rem_euclid(ids.len() as isize) as usize;
        let id = ids[next].clone();
        self.open_chat(&id);
    }

    // ---------------------------------------------------------------- links

    pub fn open_link(&mut self, url: &str, key: Option<EntryKey>) {
        if let Some(name) = url.strip_prefix(USER_LINK) {
            self.open_private(name);
            return;
        }
        if let Some(code) = url.strip_prefix(CHANNEL_LINK) {
            self.join(code, true);
            return;
        }
        if url == SPOILER_LINK {
            if let Some(key) = key {
                self.pager.reveal_spoilers(key);
            }
            return;
        }
        if !is_safe_url(url) {
            self.notify_titled("", format!("Not copying link, only http and https are allowed: {url}"), Severity::Warning, 10);
            return;
        }
        self.copy_to_clipboard(url);
        self.notify_titled("Link copied to clipboard", url, Severity::Information, 15);
    }

    pub fn show_profile(&mut self, name: &str) {
        if self.screens.iter().any(|screen| matches!(screen, Screen::Profile(_))) {
            return;
        }
        self.screens.push(Screen::Profile(crate::screens::ProfileScreen::new(name)));
        self.spawn_profile(name);
    }

    fn spawn_profile(&mut self, name: &str) {
        let tx = self.tx.clone();
        let name = name.to_string();
        let session = self.session();
        let mapping_file = paths::cache_dir().join("mapping-list.json");
        tokio::spawn(async move {
            let account = session.account().to_string();
            let (account_ref, name_ref, mapping_ref) = (&account, &name, &mapping_file);
            let result = session.with_ticket(|ticket| async move { fchat::fetch_profile(account_ref, &ticket, name_ref, mapping_ref).await }).await;
            let _ = tx.send(AppEvent::Profile(name, result.map_err(|error| error.to_string())));
        });
    }

    pub fn on_profile(&mut self, name: &str, result: Result<fchat::Profile, String>) {
        for screen in &mut self.screens {
            if let Screen::Profile(profile) = screen {
                if profile.character == name {
                    profile.result = Some(result);
                    return;
                }
            }
        }
    }

    pub fn show_friends(&mut self, search: &str) {
        if self.screens.iter().any(|screen| matches!(screen, Screen::Friends(_))) {
            return;
        }
        if self.config.account.is_empty() || self.config.password.is_empty() {
            self.notify("Friends need the account and password of the chat login", Severity::Warning);
            return;
        }
        self.screens.push(Screen::Friends(Box::new(crate::friends::FriendsScreen::new(&self.characters, &self.character, search))));
        self.flush_friends();
    }

    fn friends_call(&mut self, request: crate::friends::Request) {
        let session = self.session();
        crate::friends::spawn(self.tx.clone(), session, self.characters.clone(), request);
    }

    /// Starts the API calls the friends window asked for.
    pub fn flush_friends(&mut self) {
        let mut requests = Vec::new();
        for screen in &mut self.screens {
            if let Screen::Friends(friends) = screen {
                requests.append(&mut friends.requests);
            }
        }
        for request in requests {
            self.friends_call(request);
        }
    }

    pub fn on_friends_reply(&mut self, reply: crate::friends::Reply) {
        match &reply {
            crate::friends::Reply::Data(data) => {
                self.bookmarks = data.bookmarks.clone();
                self.presence.set_bookmarks(&self.bookmarks);
                self.friend_pairs = Some(data.friends.iter().map(|friend| (friend.own.clone(), friend.other.clone())).collect());
                let friends = self.account_friends().unwrap_or_default();
                self.presence.set_friends(&friends);
                let own = data.friends.iter().map(|friend| &friend.own).chain(data.incoming.iter().map(|request| &request.dest)).chain(data.outgoing.iter().map(|request| &request.source));
                let unknown: Vec<String> = own.filter(|name| self.genders.get(name).is_none()).cloned().collect();
                for name in unknown {
                    self.look_up_gender(&name);
                }
            }
            crate::friends::Reply::Done(text) => self.notify(text.clone(), Severity::Information),
            crate::friends::Reply::Failed(error) => self.notify(error.clone(), Severity::Warning),
        }
        for screen in &mut self.screens {
            if let Screen::Friends(friends) = screen {
                friends.on_reply(reply);
                break;
            }
        }
        self.flush_friends();
    }

    /// Reads the gender of an own character from its profile, since offline characters send none.
    fn look_up_gender(&mut self, name: &str) {
        if !self.gender_lookups.insert(name.to_lowercase()) {
            return;
        }
        let tx = self.tx.clone();
        let name = name.to_string();
        let session = self.session();
        let mapping_file = paths::cache_dir().join("mapping-list.json");
        tokio::spawn(async move {
            let account = session.account().to_string();
            let (account_ref, name_ref, mapping_ref) = (&account, &name, &mapping_file);
            let Ok(profile) = session.with_ticket(|ticket| async move { fchat::fetch_profile(account_ref, &ticket, name_ref, mapping_ref).await }).await else { return };
            let gender = profile.infotags.iter().flat_map(|(_, tags)| tags).find(|(label, _)| label.eq_ignore_ascii_case("gender")).map(|(_, value)| value.clone());
            let _ = tx.send(AppEvent::Gender(name, gender));
        });
    }

    pub fn on_gender(&mut self, name: &str, gender: Option<String>) {
        if gender.is_some() {
            self.genders.set(name, gender.as_deref());
            self.genders.save();
        }
    }

    pub fn toggle_bookmark(&mut self, name: &str) {
        let name = name.trim();
        if name.is_empty() {
            return;
        }
        let known = self.bookmarks.iter().any(|bookmark| bookmark.eq_ignore_ascii_case(name));
        self.friends_call(crate::friends::Request::Bookmark(name.to_string(), !known));
    }

    pub fn friend_request(&mut self, name: &str) {
        let name = name.trim();
        if name.is_empty() || self.is_me(name) {
            return;
        }
        self.friends_call(crate::friends::Request::Send { source: self.character.clone(), dest: name.to_string() });
    }

    /// Ends a friendship; with several, the one of the active character comes first.
    pub fn unfriend(&mut self, name: &str) {
        let name = name.trim();
        let pairs = self.friend_pairs.clone().unwrap_or_default();
        let own: Vec<&String> = self.characters.iter().collect();
        let is_own = |character: &str| own.iter().any(|own| own.eq_ignore_ascii_case(character));
        let mut matches: Vec<(String, String)> = pairs
            .into_iter()
            .filter_map(|(a, b)| match (is_own(&a), is_own(&b)) {
                (true, _) if b.eq_ignore_ascii_case(name) => Some((a, b)),
                (_, true) if a.eq_ignore_ascii_case(name) => Some((b, a)),
                _ => None,
            })
            .collect();
        matches.sort_by_key(|(character, _)| !character.eq_ignore_ascii_case(&self.character));
        match matches.into_iter().next() {
            Some((own, other)) => self.friends_call(crate::friends::Request::Remove { own, other }),
            None => self.warn(format!("{name} is not a friend of your characters")),
        }
    }

    pub fn show_notes(&mut self) {
        if self.screens.iter().any(|screen| matches!(screen, Screen::Notes(_))) {
            return;
        }
        if self.config.account.is_empty() || self.config.password.is_empty() {
            self.notify("Notes need the account and password of the chat login", Severity::Warning);
            return;
        }
        self.screens.push(Screen::Notes(Box::new(crate::notes::NotesScreen::new(&self.character))));
        self.flush_notes();
    }

    /// Starts the website calls the notes window asked for.
    pub fn flush_notes(&mut self) {
        let mut requests = Vec::new();
        for screen in &mut self.screens {
            if let Screen::Notes(notes) = screen {
                requests.append(&mut notes.requests);
            }
        }
        for request in requests {
            let session = self.session();
            crate::notes::spawn(self.tx.clone(), session, request);
        }
    }

    pub fn on_notes(&mut self, reply: crate::notes::Reply) {
        for screen in &mut self.screens {
            if let Screen::Notes(notes) = screen {
                notes.on_reply(reply);
                break;
            }
        }
        self.flush_notes();
    }

    pub fn show_info(&mut self, title: &str, lines: Vec<Vec<Seg>>, wide: bool) {
        self.screens.push(Screen::Info(InfoScreen::new(title, lines, wide)));
    }

    // ---------------------------------------------------------------- input modes

    pub fn store_ad_draft(&mut self) {
        if self.input_mode != InputMode::Ads {
            return;
        }
        let Some(code) = self.ad_channel.clone() else { return };
        let text = self.input.text().to_string();
        if !text.starts_with('/') {
            self.ad_drafts.set(&code, &text);
        }
    }

    pub fn leave_ad_mode(&mut self) {
        self.store_ad_draft();
        self.ad_drafts.save();
        self.input_mode = InputMode::Chat;
        self.ad_channel = None;
        let draft = self.chat_draft.clone();
        self.input.set_text(&draft);
        self.update_input_mode();
    }

    pub fn set_input_mode(&mut self, mode: InputMode) {
        if mode == self.input_mode {
            return;
        }
        if mode == InputMode::Chat {
            self.leave_ad_mode();
            return;
        }
        let Some(chat) = self.current_chat().cloned().filter(|chat| chat.kind == CHANNEL) else {
            self.warn("Ads can only be posted in channels");
            return;
        };
        self.chat_draft = self.input.text().to_string();
        self.input_mode = InputMode::Ads;
        self.ad_channel = Some(chat.key.clone());
        let draft = self.ad_drafts.get(&chat.key);
        self.input.set_text(&draft);
        self.update_input_mode();
    }

    pub fn toggle_ad_mode(&mut self) {
        let mode = if self.input_mode == InputMode::Ads { InputMode::Chat } else { InputMode::Ads };
        self.set_input_mode(mode);
    }

    pub fn update_input_mode(&mut self) {
        self.input.history_enabled = self.input_mode == InputMode::Chat;
    }

    /// Server limit of the input, if any.
    pub fn input_limit(&self) -> Option<usize> {
        let chat = self.current_chat()?;
        if chat.kind == CONSOLE {
            return None;
        }
        let name = if self.input_mode == InputMode::Ads {
            "lfrp_max"
        } else if chat.kind == CHANNEL {
            "chat_max"
        } else {
            "priv_max"
        };
        Some(self.variables.get(name).and_then(Value::as_u64).unwrap_or(50000) as usize)
    }

    /// Server limit of one message in a chat.
    fn message_limit(&self, chat: &crate::store::Chat) -> usize {
        let name = if chat.kind == CHANNEL { "chat_max" } else { "priv_max" };
        self.variables.get(name).and_then(Value::as_u64).unwrap_or(50000) as usize
    }

    /// /linebyline: queues every non-empty line for the current chat. False keeps the window open.
    pub fn start_lines(&mut self, text: &str) -> bool {
        if self.lines_job.is_some() {
            self.warn("Still sending lines (esc stops it)");
            return false;
        }
        let lines = crate::screens::split_lines(text);
        if lines.is_empty() {
            self.warn("No text to send");
            return false;
        }
        if !self.check_online() {
            return false;
        }
        let Some(chat) = self.current_chat().cloned() else {
            self.warn("No chat open");
            return false;
        };
        if chat.kind == CONSOLE {
            self.warn("The console is read-only");
            return false;
        }
        let limit = self.message_limit(&chat);
        let before = lines.len();
        let lines: std::collections::VecDeque<String> = lines.into_iter().filter(|line| line.chars().count() <= limit).collect();
        if lines.len() < before {
            self.warn(format!("{} line(s) longer than {limit} characters left out", before - lines.len()));
        }
        if lines.is_empty() {
            return false;
        }
        self.lines_job = Some(LinesJob { chat_id: chat.id(), total: lines.len(), lines, sent: 0, next_due: Instant::now() });
        self.step_lines(Instant::now());
        true
    }

    /// Sends the next line of the job when its pause is over.
    pub fn step_lines(&mut self, now: Instant) {
        let Some(job) = &mut self.lines_job else { return };
        if now < job.next_due {
            return;
        }
        let Some(line) = job.lines.pop_front() else {
            return self.finish_lines();
        };
        let pause = Duration::from_secs_f64(self.config.linebyline_pause.clamp(1.0, 3600.0));
        job.next_due = now + pause;
        let tx = self.tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(pause).await;
            let _ = tx.send(AppEvent::LinesDue);
        });
        let chat_id = job.chat_id.clone();
        if !self.send_message(&chat_id, &line) {
            return self.stop_lines();
        }
        let Some(job) = &mut self.lines_job else { return };
        job.sent += 1;
        if job.lines.is_empty() {
            self.finish_lines();
        }
    }

    fn finish_lines(&mut self) {
        if let Some(job) = self.lines_job.take() {
            self.notify(format!("Sent {} line(s)", job.sent), Severity::Information);
        }
    }

    /// Esc, a lost connection or a failed send: the lines still waiting are dropped.
    pub fn stop_lines(&mut self) {
        if let Some(job) = self.lines_job.take() {
            self.warn(format!("Stopped after {} of {} lines", job.sent, job.total));
        }
    }

    /// Submits the input (enter).
    pub fn submit(&mut self) {
        let value = self.input.text().to_string();
        if !value.trim().is_empty() && !value.starts_with('/') && !self.online {
            self.warn("Not connected, message not sent (/reconnect to try now)");
            return;
        }
        if self.input_mode == InputMode::Ads && !value.starts_with('/') {
            if !value.trim().is_empty() {
                self.cmd_ad(value.trim());
            }
            self.store_ad_draft();
            self.ad_drafts.save();
            return;
        }

        let text = value.trim().to_string();
        self.input.clear();
        if text.is_empty() {
            return;
        }
        self.input.remember(&text);

        if text.starts_with('/') {
            self.run_command(&text);
            if self.input_mode == InputMode::Ads && self.input.text().is_empty() {
                if let Some(code) = self.ad_channel.clone() {
                    let draft = self.ad_drafts.get(&code);
                    self.input.set_text(&draft);
                }
            }
            return;
        }

        let Some(chat) = self.current_chat().cloned() else {
            self.warn("No chat open");
            return;
        };
        if chat.kind == CONSOLE {
            self.warn("The console is read-only, use /commands here");
            return;
        }
        if !self.send_message(&chat.id(), &text) {
            self.input.set_text(&text);
        }
    }
}

pub const CONSOLE_KIND: &str = CONSOLE;

fn default_variables() -> HashMap<String, Value> {
    [("lfrp_flood", json!(600)), ("lfrp_max", json!(50000)), ("chat_max", json!(4096)), ("priv_max", json!(50000))]
        .into_iter()
        .map(|(key, value)| (key.to_string(), value))
        .collect()
}


// ------------------------------------------------------------------ settings page

impl App {
    /// Checks and saves one general setting and applies what takes effect at once. The text
    /// tells when the change counts.
    pub fn change_setting(&mut self, key: &str, text: &str) -> Result<String, String> {
        if key == "password_storage" {
            return self.change_storage(text);
        }
        let before = self.config.clone();
        crate::settings::apply(&mut self.config, key, text)?;
        if let Err(error) = self.config.save() {
            self.config = before;
            return Err(error.to_string());
        }
        match key {
            "show_sidebar" => self.show_sidebar = self.config.show_sidebar,
            "show_ads" => self.ads.set_default(self.config.show_ads),
            "eicon_height" => self.images.set_eicon_rows(self.config.eicon_height),
            "eicon_animate" => self.images.animate = self.config.eicon_animate,
            "eicon_max_age_hours" => self.images.set_max_age(self.config.eicon_max_age_hours),
            _ => {}
        }
        let effect = crate::settings::setting(key).map(|setting| setting.effect.note()).unwrap_or_default();
        Ok(match key {
            "data_dir" => format!("{key} saved, {effect}; existing data stays in {}", self.data_dir.display()),
            _ if effect.is_empty() => format!("{key} saved"),
            _ => format!("{key} saved, {effect}"),
        })
    }

    pub fn reset_setting(&mut self, key: &str) -> Result<String, String> {
        self.change_setting(key, &crate::settings::default_value(key)).map(|_| format!("{key} back to default"))
    }

    /// Checks, uses and saves one color.
    pub fn change_color(&mut self, path: &str, spec: &str) -> Result<String, String> {
        crate::colors::set(&mut self.config.colors, path, spec)?;
        self.config.save().map_err(|error| error.to_string())?;
        Ok(format!("{path} saved"))
    }

    /// Everything of one tab back to default, the reset button of the settings page.
    pub fn reset_tab(&mut self, tab: crate::screens::Tab) -> Result<String, String> {
        match tab {
            crate::screens::Tab::General => {
                for setting in crate::settings::SETTINGS.iter().filter(|setting| setting.field != crate::settings::Field::Connections) {
                    self.change_setting(setting.key, &crate::settings::default_value(setting.key))?;
                }
                Ok("General settings back to default (eicons, cell_size and data_dir after restart; connections unchanged)".into())
            }
            crate::screens::Tab::Colors => {
                self.config.colors = None;
                crate::colors::init(None);
                self.config.save().map_err(|error| error.to_string())?;
                Ok("All colors back to default".into())
            }
        }
    }

    pub fn reset_color(&mut self, path: &str) -> Result<String, String> {
        crate::colors::reset(&mut self.config.colors, path);
        self.config.save().map_err(|error| error.to_string())?;
        Ok(format!("{path} back to default"))
    }
}

/// "attached left top [cell_width cell_height]" from `tmux display-message`.
fn parse_tmux_state(text: &str) -> (bool, u16, u16, Option<(u16, u16)>) {
    let mut fields = text.split_whitespace();
    let attached = fields.next().and_then(|field| field.parse::<u32>().ok()).is_some_and(|count| count > 0);
    let left = fields.next().and_then(|field| field.parse::<u16>().ok()).unwrap_or(0);
    let top = fields.next().and_then(|field| field.parse::<u16>().ok()).unwrap_or(0);
    let width = fields.next().and_then(|field| field.parse::<u16>().ok()).filter(|value| *value > 0);
    let height = fields.next().and_then(|field| field.parse::<u16>().ok()).filter(|value| *value > 0);
    (attached, left, top, width.zip(height))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tmux_state_is_parsed() {
        assert_eq!(parse_tmux_state("1 0 2 9 18\n"), (true, 0, 2, Some((9, 18))));
        assert_eq!(parse_tmux_state("0 3 4  \n"), (false, 3, 4, None));
        assert_eq!(parse_tmux_state("1 0 0 0 0"), (true, 0, 0, None));
        assert_eq!(parse_tmux_state(""), (false, 0, 0, None));
    }
}
