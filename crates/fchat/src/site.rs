//! The website behind the chat: f-list.net or a server with the same API. Login ticket, JSON API
//! and notes are built from its base URL, which the client sets from its config.

use std::sync::RwLock;

pub const DEFAULT_BASE_URL: &str = "https://www.f-list.net";

static BASE_URL: RwLock<String> = RwLock::new(String::new());

/// Sets the base URL, e.g. `http://localhost`; empty means f-list.net.
pub fn set_base_url(url: &str) {
    let url = url.trim().trim_end_matches('/').to_string();
    match BASE_URL.write() {
        Ok(mut base) => *base = url,
        Err(poisoned) => *poisoned.into_inner() = url,
    }
}

/// The base URL without a trailing slash.
pub fn base_url() -> String {
    let base = match BASE_URL.read() {
        Ok(base) => base.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    };
    if base.is_empty() {
        DEFAULT_BASE_URL.to_string()
    } else {
        base
    }
}

pub fn ticket_url() -> String {
    format!("{}/json/getApiTicket.php", base_url())
}

pub fn api_url(endpoint: &str) -> String {
    format!("{}/json/api/{endpoint}", base_url())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_follow_the_base_url() {
        assert_eq!(ticket_url(), "https://www.f-list.net/json/getApiTicket.php");
        set_base_url("http://localhost/ ");
        assert_eq!(ticket_url(), "http://localhost/json/getApiTicket.php");
        assert_eq!(api_url("friend-list.php"), "http://localhost/json/api/friend-list.php");
        set_base_url("");
        assert_eq!(base_url(), DEFAULT_BASE_URL);
    }
}
