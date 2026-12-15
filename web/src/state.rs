// what the screen shows: lines, users, rooms, and who you are
use chat_core::{Event, Kind, Line};
use leptos::prelude::*;
use std::collections::BTreeMap;

// how many lines the chat keeps, older ones drop off the top
const MAX_LINES: usize = 500;

#[derive(Clone, Copy, PartialEq)]
pub enum Status {
    // on the login screen
    LoggedOut,
    // the login form was sent, waiting for the server to say yes
    Connecting,
    Online,
    // the connection dropped, trying to log back in with the same login
    Reconnecting,
}

// one chat line with a number, so the list knows which lines are new
#[derive(Clone)]
pub struct Entry {
    pub id: u64,
    pub line: Line,
}

#[derive(Clone, Copy)]
pub struct Chat {
    pub status: RwSignal<Status>,
    pub nick: RwSignal<String>,
    pub admin: RwSignal<bool>,
    // the room you're in
    pub room: RwSignal<String>,
    // everyone logged in and the room they're in, sorted by name
    pub users: RwSignal<BTreeMap<String, String>>,
    // every room and how many are in it
    pub rooms: RwSignal<Vec<(String, usize)>>,
    pub lines: RwSignal<Vec<Entry>>,
    // why a login didn't work, shown on the login screen
    pub login_errors: RwSignal<Vec<String>>,
    next_id: StoredValue<u64>,
}

impl Chat {
    pub fn new() -> Self {
        Chat {
            status: RwSignal::new(Status::LoggedOut),
            nick: RwSignal::new(String::new()),
            admin: RwSignal::new(false),
            room: RwSignal::new(String::new()),
            users: RwSignal::new(BTreeMap::new()),
            rooms: RwSignal::new(Vec::new()),
            lines: RwSignal::new(Vec::new()),
            login_errors: RwSignal::new(Vec::new()),
            next_id: StoredValue::new(0),
        }
    }

    // a line from this page, not the server, shown like a server notice
    pub fn notice(&self, text: &str) {
        self.add(Line::notice(format!("*** {}", text)));
    }

    pub fn add(&self, line: Line) {
        let id = self.next_id.get_value();
        self.next_id.set_value(id + 1);
        self.lines.update(|lines| {
            lines.push(Entry { id, line });
            if lines.len() > MAX_LINES {
                lines.drain(..lines.len() - MAX_LINES);
            }
        });
    }

    // update the screen from one server packet
    pub fn apply(&self, event: Event) {
        match event {
            Event::Message(line) => {
                // the rooms list keeps the users column up to date,
                // joins and leaves do it on a server without rooms
                match line.kind {
                    Kind::Join => self.users.update(|users| {
                        users.insert(line.from.clone(), line.room.clone());
                    }),
                    Kind::Leave => self.users.update(|users| {
                        users.remove(&line.from);
                    }),
                    _ => {}
                }
                self.add(line);
            }
            Event::Users { names, admin, nick } => {
                self.users
                    .set(names.into_iter().map(|n| (n, String::new())).collect());
                self.admin.set(admin);
                // a guest finds out their name here
                if let Some(nick) = nick {
                    self.nick.set(nick);
                }
            }
            Event::Room { name, .. } => {
                self.notice(&format!("you're in {}", name));
                self.room.set(name);
            }
            // every room and who's in it, which rebuilds both side columns
            Event::Rooms(rooms) => {
                let mut users = BTreeMap::new();
                let mut counts = Vec::new();
                for (room, members) in rooms {
                    counts.push((room.clone(), members.len()));
                    for nick in members {
                        users.insert(nick, room.clone());
                    }
                }
                self.users.set(users);
                self.rooms.set(counts);
            }
        }
    }

    // back to an empty screen, for logging out
    pub fn clear(&self) {
        self.nick.set(String::new());
        self.admin.set(false);
        self.room.set(String::new());
        self.users.set(BTreeMap::new());
        self.rooms.set(Vec::new());
        self.lines.set(Vec::new());
    }
}
