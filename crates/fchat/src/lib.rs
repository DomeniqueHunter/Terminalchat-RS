//! Protocol library for the F-Chat chat server of f-list.net and servers with the same protocol.

pub mod connection;
pub mod error;
pub mod friends;
mod http;
pub mod login;
pub mod notes;
pub mod opcode;
pub mod profile;
pub mod site;

pub use connection::{Connection, Event, Identity, ServerMessage};
pub use error::{Error, Result};
pub use friends::{Answer, FriendData, FriendRequest, Friendship};
pub use login::{fetch_ticket, LoginResult};
pub use notes::{Folder, NoteHeader, NotesSession};
pub use profile::{fetch_profile, Profile};
