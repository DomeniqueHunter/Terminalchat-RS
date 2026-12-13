//! `config.json`, compatible with the Python version. Unknown keys are kept when saving.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::ser::PrettyFormatter;
use serde_json::{Map, Value};

use crate::paths;

/// A saved server: website (login ticket, API, notes) and chat, with the login of that server.
/// The active one is mirrored in the top-level keys, which the rest of the client (and the
/// Python version) uses.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Connection {
    pub name: String,
    pub base_url: String,
    pub chat_url: String,
    pub account: String,
    pub character: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub password: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub password_storage: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password_secret: Option<String>,
}

impl Connection {
    /// The name under which the password manager and the onetime file keep its password.
    pub fn secret_id(&self) -> String {
        secret_id(&self.account, &self.base_url)
    }
}

pub fn is_flist(base_url: &str) -> bool {
    base_url.trim_end_matches('/').eq_ignore_ascii_case(fchat::site::DEFAULT_BASE_URL)
}

/// f-list.net keeps the plain account name, so passwords stored before connections stay valid.
pub fn secret_id(account: &str, base_url: &str) -> String {
    if is_flist(base_url) {
        account.to_string()
    } else {
        format!("{account}@{}", base_url.trim_end_matches('/'))
    }
}

/// A connection name as folder name: only letters, digits, space, '-', '_' and '.'.
pub fn folder_name(name: &str) -> String {
    let cleaned: String = name.chars().map(|c| if c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.') { c } else { '_' }).collect();
    cleaned.trim_matches(|c| c == '.' || c == ' ').to_string()
}

/// `chats/@<name>` for a connection, plain `chats` without one.
pub fn chats_folder(name: Option<&str>) -> PathBuf {
    match name {
        Some(name) => PathBuf::from("chats").join(format!("@{}", folder_name(name))),
        None => PathBuf::from("chats"),
    }
}

/// Splits `wss://host:port/path` into protocol, server and endpoint.
pub fn split_chat_url(url: &str) -> Option<(String, String, String)> {
    let url = url.trim();
    let lowered = url.to_lowercase();
    let protocol = ["wss://", "ws://"].into_iter().find(|protocol| lowered.starts_with(protocol))?;
    let rest = &url[protocol.len()..];
    let (server, endpoint) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, ""),
    };
    (!server.is_empty()).then(|| (protocol.to_string(), server.to_string(), endpoint.to_string()))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Config {
    pub account: String,
    pub password: String,
    pub character: String,
    pub remember_password: bool,
    /// Where the password is kept: flat, onetime, masterpass or systemstore (see secrets.rs).
    /// Empty in old files: flat if a password is remembered, else chosen at the next login.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub password_storage: String,
    /// The password encrypted with the master password (masterpass).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password_secret: Option<String>,
    pub protocol: String,
    pub server: String,
    pub endpoint: String,
    /// Website with login ticket, JSON API and notes: f-list.net or a server with the same API.
    pub base_url: String,
    /// All saved servers; None in files from before connections (filled when loading).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connections: Option<Vec<Connection>>,
    /// Name of the connection mirrored in the top-level keys; empty when none is chosen.
    pub active_connection: String,
    pub default_channels: Vec<String>,
    pub show_sidebar: bool,
    pub show_ads: bool,
    /// Terminal bell for every incoming message, except in chats muted with /mute.
    pub ping: bool,
    pub log_keep_days: u32,
    pub eicons: String,
    pub eicon_height: u32,
    pub eicon_animate: bool,
    pub eicon_max_age_hours: f64,
    /// Seconds between two lines of /linebyline (at least 1, the server limit).
    pub linebyline_pause: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cell_size: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub colors: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_dir: Option<String>,

    #[serde(flatten)]
    pub extra: Map<String, Value>,

    #[serde(skip)]
    pub path: PathBuf,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            account: String::new(),
            password: String::new(),
            character: String::new(),
            remember_password: true,
            password_storage: String::new(),
            password_secret: None,
            protocol: "wss://".into(),
            server: "chat.f-list.net".into(),
            endpoint: "/chat2".into(),
            base_url: fchat::site::DEFAULT_BASE_URL.into(),
            connections: None,
            active_connection: String::new(),
            default_channels: Vec::new(),
            show_sidebar: false,
            show_ads: true,
            ping: false,
            log_keep_days: 0,
            eicons: "inline".into(),
            eicon_height: 4,
            eicon_animate: true,
            eicon_max_age_hours: 24.0,
            linebyline_pause: 1.2,
            cell_size: None,
            colors: None,
            data_dir: None,
            extra: Map::new(),
            path: PathBuf::new(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read {path}: {source}")]
    Read { path: PathBuf, source: io::Error },
    #[error("invalid JSON in {path}: {source}")]
    Parse { path: PathBuf, source: serde_json::Error },
    #[error("cannot write {path}: {source}")]
    Write { path: PathBuf, source: io::Error },
}

impl Config {
    /// Loads the file; a missing file gives the defaults.
    pub fn load(path: &Path) -> Result<Config, ConfigError> {
        let mut config = match fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text)
                .map_err(|source| ConfigError::Parse { path: path.to_path_buf(), source })?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Config::default(),
            Err(source) => return Err(ConfigError::Read { path: path.to_path_buf(), source }),
        };
        config.path = path.to_path_buf();
        config.migrate_connections();
        Ok(config)
    }

    /// The storage method in effect; empty when none was chosen yet.
    pub fn storage(&self) -> &str {
        if crate::secrets::METHODS.contains(&self.password_storage.as_str()) {
            &self.password_storage
        } else if self.remember_password && !self.password.is_empty() {
            crate::secrets::FLAT
        } else {
            ""
        }
    }

    pub fn is_complete(&self) -> bool {
        !self.account.is_empty() && !self.password.is_empty() && !self.character.is_empty()
    }

    pub fn data_dir(&self) -> PathBuf {
        paths::data_dir(self.data_dir.as_deref())
    }

    pub fn websocket_url(&self) -> String {
        format!("{}{}{}", self.protocol, self.server, self.endpoint)
    }

    /// Files from before connections get one connection from their top-level values.
    fn migrate_connections(&mut self) {
        if self.connections.is_some() {
            return;
        }
        let name = if is_flist(&self.base_url) { "F-List" } else { "Server" };
        self.active_connection = name.into();
        self.connections = Some(vec![Connection { name: name.into(), ..Connection::default() }]);
        self.store_active();
    }

    pub fn connections(&self) -> &[Connection] {
        self.connections.as_deref().unwrap_or_default()
    }

    pub fn find_connection(&self, name: &str) -> Option<&Connection> {
        self.connections().iter().find(|connection| connection.name.eq_ignore_ascii_case(name))
    }

    pub fn active(&self) -> Option<&Connection> {
        self.find_connection(&self.active_connection)
    }

    /// Writes the top-level keys back into the active connection.
    pub fn store_active(&mut self) {
        let storage = self.storage().to_string();
        let flat = storage == crate::secrets::FLAT;
        let chat_url = self.websocket_url();
        let active = self.active_connection.clone();
        let Some(connection) = self.connections.as_mut().and_then(|list| list.iter_mut().find(|connection| connection.name.eq_ignore_ascii_case(&active))) else {
            return;
        };
        connection.base_url = self.base_url.clone();
        connection.chat_url = chat_url;
        connection.account = self.account.clone();
        connection.character = self.character.clone();
        connection.password = if flat { self.password.clone() } else { String::new() };
        connection.password_storage = storage;
        connection.password_secret = self.password_secret.clone();
    }

    /// Makes a connection the active one: its values go into the top-level keys.
    pub fn select(&mut self, name: &str) -> bool {
        self.store_active();
        let Some(connection) = self.find_connection(name).cloned() else { return false };
        self.active_connection = connection.name.clone();
        self.base_url = connection.base_url.clone();
        if let Some((protocol, server, endpoint)) = split_chat_url(&connection.chat_url) {
            self.protocol = protocol;
            self.server = server;
            self.endpoint = endpoint;
        }
        self.account = connection.account;
        self.character = connection.character;
        self.password = connection.password;
        self.password_storage = connection.password_storage;
        self.password_secret = connection.password_secret;
        self.remember_password = self.password_storage == crate::secrets::FLAT;
        fchat::site::set_base_url(&self.base_url);
        true
    }

    /// Adds a connection, or changes the one named `original`. Returns a message for wrong values.
    pub fn save_connection(&mut self, original: Option<&str>, name: &str, base_url: &str, chat_url: &str) -> Result<(), String> {
        let name = name.trim();
        let base_url = base_url.trim().trim_end_matches('/');
        let chat_url = chat_url.trim();
        if folder_name(name).is_empty() {
            return Err("The name needs a letter or digit".into());
        }
        let lowered = base_url.to_lowercase();
        if !(lowered.starts_with("http://") || lowered.starts_with("https://")) || base_url.split("://").nth(1).is_none_or(str::is_empty) {
            return Err("The website URL must start with http:// or https://".into());
        }
        if split_chat_url(chat_url).is_none() {
            return Err("The chat URL must start with ws:// or wss://".into());
        }
        let taken = self.connections().iter().any(|connection| {
            connection.name.eq_ignore_ascii_case(name) && original.is_none_or(|original| !original.eq_ignore_ascii_case(name))
        });
        if taken {
            return Err(format!("There is already a connection called {name}"));
        }
        self.store_active();
        let list = self.connections.get_or_insert_with(Vec::new);
        let index = original.and_then(|original| list.iter().position(|connection| connection.name.eq_ignore_ascii_case(original)));
        let connection = match index {
            Some(index) => &mut list[index],
            None => {
                list.push(Connection::default());
                list.last_mut().expect("just pushed")
            }
        };
        connection.name = name.to_string();
        connection.base_url = base_url.to_string();
        connection.chat_url = chat_url.to_string();
        let was_active = original.is_some_and(|original| original.eq_ignore_ascii_case(&self.active_connection));
        if was_active {
            self.active_connection = name.to_string();
            self.base_url = base_url.to_string();
            if let Some((protocol, server, endpoint)) = split_chat_url(chat_url) {
                self.protocol = protocol;
                self.server = server;
                self.endpoint = endpoint;
            }
            fchat::site::set_base_url(base_url);
        }
        Ok(())
    }

    /// Removes a connection; when it was the active one, the first of the rest becomes active.
    pub fn remove_connection(&mut self, name: &str) -> Option<Connection> {
        let list = self.connections.as_mut()?;
        let index = list.iter().position(|connection| connection.name.eq_ignore_ascii_case(name))?;
        let removed = list.remove(index);
        if removed.name.eq_ignore_ascii_case(&self.active_connection) {
            self.active_connection.clear();
            self.account.clear();
            self.character.clear();
            self.password.clear();
            self.password_storage.clear();
            self.password_secret = None;
            if let Some(first) = self.connections().first().map(|connection| connection.name.clone()) {
                self.select(&first);
            }
        }
        Some(removed)
    }

    /// The folder for chats, below the data folder: `chats/@<connection name>`.
    pub fn chats_folder(&self) -> PathBuf {
        chats_folder(self.active().map(|connection| connection.name.as_str()))
    }

    pub fn secret_id(&self) -> String {
        secret_id(&self.account, &self.base_url)
    }

    /// Writes the file with 4 space indentation and permissions 600, via a temporary file.
    pub fn save(&self) -> Result<(), ConfigError> {
        let write_error = |source| ConfigError::Write { path: self.path.clone(), source };
        let mut data = self.clone();
        data.store_active();
        // only flat keeps the password in the file; remember_password stays for the Python version
        let flat = self.storage() == crate::secrets::FLAT;
        data.remember_password = flat;
        if !flat {
            data.password.clear();
        }
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).map_err(write_error)?;
        }

        let mut buffer = Vec::new();
        let formatter = PrettyFormatter::with_indent(b"    ");
        let mut serializer = serde_json::Serializer::with_formatter(&mut buffer, formatter);
        data.serialize(&mut serializer)
            .map_err(|error| write_error(io::Error::new(io::ErrorKind::InvalidData, error)))?;

        let tmp_path = self.path.with_extension("tmp");
        fs::write(&tmp_path, buffer).map_err(write_error)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600)).map_err(write_error)?;
        }
        fs::rename(&tmp_path, &self.path).map_err(write_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("terminalchat-test-{}-{name}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir.join("config.json")
    }

    #[test]
    fn missing_file_gives_defaults() {
        let config = Config::load(Path::new("/nonexistent/config.json")).unwrap();
        assert_eq!(config.server, "chat.f-list.net");
        assert!(!config.is_complete());
        assert_eq!(config.websocket_url(), "wss://chat.f-list.net/chat2");
        assert_eq!(config.base_url, "https://www.f-list.net");
    }

    #[test]
    fn reads_python_config_and_keeps_unknown_keys() {
        let path = temp_file("compat");
        fs::write(
            &path,
            r#"{"account": "a", "password": "p", "character": "c", "port": 8722, "default_channels": ["Development"]}"#,
        )
        .unwrap();
        let config = Config::load(&path).unwrap();
        assert!(config.is_complete());
        assert_eq!(config.default_channels, vec!["Development"]);

        config.save().unwrap();
        let saved: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["port"], 8722);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn password_is_dropped_when_not_remembered() {
        let path = temp_file("nopass");
        let mut config = Config::load(&path).unwrap();
        config.password = "secret".into();
        config.remember_password = false;
        config.save().unwrap();
        assert!(!fs::read_to_string(&path).unwrap().contains("secret"));
    }

    #[test]
    fn only_flat_writes_the_password_into_the_file() {
        let path = temp_file("storage");
        let mut config = Config::load(&path).unwrap();
        config.password = "secret".into();
        for (method, written) in [("flat", true), ("onetime", false), ("masterpass", false), ("systemstore", false)] {
            config.password_storage = method.into();
            config.save().unwrap();
            let text = fs::read_to_string(&path).unwrap();
            assert_eq!(text.contains("secret"), written, "{method}");
            assert_eq!(Config::load(&path).unwrap().storage(), method);
        }
        let mut old = Config::load(&path).unwrap();
        old.password_storage.clear();
        old.password = "secret".into();
        old.remember_password = true;
        assert_eq!(old.storage(), "flat", "old files with a remembered password stay flat");
    }

    #[test]
    fn old_files_get_one_connection() {
        let path = temp_file("migrate");
        fs::write(&path, r#"{"account": "a", "character": "c", "protocol": "wss://", "server": "chat.f-list.net", "endpoint": "/chat2"}"#).unwrap();
        let config = Config::load(&path).unwrap();
        assert_eq!(config.active_connection, "F-List");
        let connection = config.active().unwrap();
        assert_eq!(connection.chat_url, "wss://chat.f-list.net/chat2");
        assert_eq!(connection.account, "a");
        assert_eq!(config.chats_folder(), PathBuf::from("chats").join("@F-List"));
        assert_eq!(config.secret_id(), "a");
    }

    #[test]
    fn connections_swap_the_top_level_values() {
        let path = temp_file("connections");
        let mut config = Config::load(&path).unwrap();
        config.account = "real".into();
        config.save_connection(None, "Mock", "http://localhost/", "ws://localhost/chat2").unwrap();
        assert!(config.save_connection(None, "mock", "http://x", "ws://x").is_err());
        assert!(config.save_connection(None, "Other", "localhost", "ws://x").is_err());
        assert!(config.save_connection(None, "Other", "http://x", "localhost").is_err());

        assert!(config.select("Mock"));
        assert_eq!(config.websocket_url(), "ws://localhost/chat2");
        assert_eq!(config.base_url, "http://localhost");
        assert_eq!(config.account, "");
        assert_eq!(config.chats_folder(), PathBuf::from("chats").join("@Mock"));
        config.account = "test".into();
        assert_eq!(config.secret_id(), "test@http://localhost");
        config.save().unwrap();

        let mut config = Config::load(&path).unwrap();
        assert_eq!(config.account, "test");
        config.save_connection(Some("Mock"), "Mock 2", "http://localhost:8080", "ws://localhost:8080/chat2").unwrap();
        assert_eq!(config.active_connection, "Mock 2");
        assert_eq!(config.server, "localhost:8080");
        assert!(config.select("F-List"));
        assert_eq!(config.account, "real");
        assert_eq!(config.server, "chat.f-list.net");

        config.remove_connection("F-List").unwrap();
        assert_eq!(config.active_connection, "Mock 2");
        assert_eq!(config.account, "test");
        config.remove_connection("Mock 2").unwrap();
        assert!(config.connections().is_empty());
        assert_eq!(config.active_connection, "");
        config.save().unwrap();
        assert!(Config::load(&path).unwrap().connections().is_empty(), "deleting all stays deleted");
        fchat::site::set_base_url("");
    }

    #[test]
    fn chat_urls_are_split() {
        assert_eq!(split_chat_url("ws://localhost/chat2"), Some(("ws://".into(), "localhost".into(), "/chat2".into())));
        assert_eq!(split_chat_url("WSS://host:9722"), Some(("wss://".into(), "host:9722".into(), "".into())));
        assert_eq!(split_chat_url("http://host/chat"), None);
        assert_eq!(folder_name("My/Server: 1"), "My_Server_ 1");
    }
}
