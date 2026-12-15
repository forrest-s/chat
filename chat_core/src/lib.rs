// what every client shares: limits, the / commands, help text, and turning
// server packets into lines and lists, with no networking so it also builds for the browser
use serde_json::{Value, json};

// longest message the server accepts, in characters, keep in step with the server
pub const MAX_MESSAGE_CHARS: usize = 1000;

// shortest password the server accepts for a new account
pub const MIN_PASSWORD_CHARS: usize = 8;

// a server packet, sorted into what the screen does with it
pub enum Event {
    // a line for the chat
    Message(Line),
    // everyone in the chat, whether you're an admin, and your own name, sent once after logging in
    Users {
        names: Vec<String>,
        admin: bool,
        nick: Option<String>,
    },
    // the room you're in now and everyone in it, after logging in and after /join
    Room {
        name: String,
        members: Vec<String>,
    },
    // every room and who is in it, sent whenever someone logs in, leaves or moves
    Rooms(Vec<(String, Vec<String>)>),
}

// sort one server packet, None for packets to ignore
pub fn parse_event(message: &Value) -> Option<Event> {
    match message["type"].as_str() {
        Some("users") => Some(Event::Users {
            names: nick_list(message),
            admin: message["admin"].as_bool().unwrap_or(false),
            nick: message["nick"].as_str().map(String::from),
        }),
        Some("room") => Some(Event::Room {
            name: message["room"].as_str().unwrap_or("").to_string(),
            members: nick_list(message),
        }),
        Some("rooms") => Some(Event::Rooms(room_list(message))),
        _ => format_message(message).map(Event::Message),
    }
}

// one line to show, with its parts kept separate so each name can get its own color
#[derive(Clone)]
pub struct Line {
    pub text: String,
    pub kind: Kind,
    // who sent it, who it went to (private only), and the message itself
    pub from: String,
    pub to: String,
    pub body: String,
    // the room it happened in, empty for private messages, notices and older servers
    pub room: String,
}

impl Line {
    // a notice line with no sender, like joins, leaves and errors
    pub fn notice(text: String) -> Self {
        Line {
            text,
            kind: Kind::Notice,
            from: String::new(),
            to: String::new(),
            body: String::new(),
            room: String::new(),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Chat,
    Private,
    Notice,
    // joins and leaves are notices too, kept apart so the user list can follow them
    Join,
    Leave,
    // someone moving into or out of your room
    Enter,
    Exit,
}

// what a line typed by the user means
pub enum Input {
    Chat(String),
    Private { to: String, text: String },
    // admin commands, the server checks who's allowed
    Command { name: String, target: String },
    Help,
    Quit,
    Usage(&'static str),
    Ignore,
}

// turn a typed line into something to send or do
pub fn parse_input(line: &str) -> Input {
    let line = line.trim();
    if line.is_empty() {
        return Input::Ignore;
    }
    if !line.starts_with('/') {
        return Input::Chat(line.to_string());
    }

    // split "/message chris how's it going?" into the command, the nick and the rest
    let mut parts = line.splitn(3, char::is_whitespace);
    let command = parts.next().unwrap_or("");
    match command {
        "/q" => Input::Quit,
        "/help" | "/?" => Input::Help,
        "/message" | "/msg" | "/m" => {
            let to = parts.next().unwrap_or("").trim();
            let text = parts.next().unwrap_or("").trim();
            if to.is_empty() || text.is_empty() {
                Input::Usage("usage: /m username text")
            } else {
                Input::Private {
                    to: to.to_string(),
                    text: text.to_string(),
                }
            }
        }
        "/join" | "/j" => {
            let room = parts.next().unwrap_or("").trim();
            if room.is_empty() {
                Input::Usage("usage: /join #room")
            } else {
                Input::Command {
                    name: "join".to_string(),
                    target: room.to_string(),
                }
            }
        }
        "/leave" | "/rooms" => Input::Command {
            name: command.trim_start_matches('/').to_string(),
            target: String::new(),
        },
        "/invite" => Input::Command {
            name: "invite".to_string(),
            target: String::new(),
        },
        "/kick" | "/ban" | "/unban" => {
            let target = parts.next().unwrap_or("").trim();
            if target.is_empty() {
                Input::Usage("usage: /kick, /ban or /unban followed by a username")
            } else {
                Input::Command {
                    name: command.trim_start_matches('/').to_string(),
                    target: target.to_string(),
                }
            }
        }
        _ => Input::Usage("unknown command, type /help to see them all"),
    }
}

// the /help list, with admin commands only for admins and keys only for the tui
pub fn help_lines(admin: bool, keys: bool) -> Vec<String> {
    let mut lines = vec![
        "*** commands".to_string(),
        "***   /m username text     private message (also /msg, /message)".to_string(),
        "***   /join #room          move to a room, made if it's new (also /j)".to_string(),
        "***   /leave               go back to #lobby".to_string(),
        "***   /rooms               list rooms and how many are in each".to_string(),
        "***   /help                show this list".to_string(),
        "***   /q                   leave the chat".to_string(),
    ];
    if admin {
        lines.extend([
            "*** admin commands".to_string(),
            "***   /invite              make a one time invite code".to_string(),
            "***   /kick username       remove someone from the chat".to_string(),
            "***   /ban username        remove someone and block their account".to_string(),
            "***   /unban username      let a banned account back in".to_string(),
        ]);
    }
    if keys {
        lines.extend([
            "*** keys".to_string(),
            "***   Tab / Shift+Tab      move between boxes".to_string(),
            "***   PgUp / PgDn          scroll the chat".to_string(),
            "***   Home / End           oldest / newest, in the chat box".to_string(),
            "***   Up / Down, Enter     message someone, in the users box".to_string(),
            "***   Up / Down, Enter     move to a room, in the rooms box".to_string(),
            "***   Esc                  back to typing, then quit".to_string(),
        ]);
    }
    lines
}

impl Input {
    // characters in the part the server counts against the limit
    pub fn message_chars(&self) -> usize {
        match self {
            Input::Chat(text) | Input::Private { text, .. } => text.chars().count(),
            _ => 0,
        }
    }

    // the packet to send for chat and private messages
    pub fn packet(&self) -> Option<Value> {
        match self {
            Input::Chat(text) => Some(json!({"type": "chat", "message": text})),
            Input::Private { to, text } => {
                Some(json!({"type": "private", "to": to, "message": text}))
            }
            Input::Command { name, target } => {
                Some(json!({"type": "command", "command": name, "target": target}))
            }
            _ => None,
        }
    }
}

// the "nicks" list from a users or room packet
pub fn nick_list(message: &Value) -> Vec<String> {
    message["nicks"]
        .as_array()
        .map(|list| {
            list.iter()
                .filter_map(|n| n.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

// each room's name and who is in it, from a rooms packet
pub fn room_list(message: &Value) -> Vec<(String, Vec<String>)> {
    message["rooms"]
        .as_array()
        .map(|list| {
            list.iter()
                .filter_map(|r| Some((r["room"].as_str()?.to_string(), nick_list(r))))
                .collect()
        })
        .unwrap_or_default()
}

// turn a server packet into the line to show, None for packets to ignore
pub fn format_message(message: &Value) -> Option<Line> {
    let nick = message["nick"].as_str().unwrap_or("?");
    let body = message["message"].as_str().unwrap_or("");
    let room = message["room"].as_str().unwrap_or("").to_string();
    let line = match message["type"].as_str() {
        Some("chat") => Line {
            text: format!("{}: {}", nick, body),
            kind: Kind::Chat,
            from: nick.to_string(),
            to: String::new(),
            body: body.to_string(),
            room,
        },
        Some("private") => {
            let from = message["from"].as_str().unwrap_or("?");
            let to = message["to"].as_str().unwrap_or("?");
            Line {
                text: format!("{} -> {}: {}", from, to, body),
                kind: Kind::Private,
                from: from.to_string(),
                to: to.to_string(),
                body: body.to_string(),
                room: String::new(),
            }
        }
        Some("join") => Line {
            from: nick.to_string(),
            kind: Kind::Join,
            room,
            ..Line::notice(format!("*** {} has joined the chat", nick))
        },
        Some("leave") => Line {
            from: nick.to_string(),
            kind: Kind::Leave,
            room,
            ..Line::notice(format!("*** {} has left the chat", nick))
        },
        Some("enter") => Line {
            from: nick.to_string(),
            kind: Kind::Enter,
            ..Line::notice(format!("*** {} came into {}", nick, room))
        },
        Some("exit") => Line {
            from: nick.to_string(),
            kind: Kind::Exit,
            ..Line::notice(format!("*** {} left {}", nick, room))
        },
        Some("error") => Line::notice(format!("*** {}", body)),
        _ => return None,
    };
    Some(line)
}
