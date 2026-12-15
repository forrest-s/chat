// the browser's side of the connection: one websocket to /ws on the same site,
// the login kept for reconnecting, and reconnecting when the connection drops
use crate::state::{Chat, Status};
use chat_core::{Event, parse_event};
use leptos::prelude::*;
use serde_json::{Value, json};
use std::time::Duration;
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::Closure;
use web_sys::{CloseEvent, MessageEvent, WebSocket};

// where the login is kept while the tab is open, so a reload or dropped connection logs back in
const SAVED_LOGIN: &str = "mim_login";

// seconds between reconnect tries, the last one repeats
const RETRY_SECONDS: [u64; 5] = [1, 2, 5, 10, 30];

// how to log in
#[derive(Clone)]
pub enum Login {
    Account {
        nick: String,
        password: String,
    },
    // making an account with an invite code, only ever sent once
    Register {
        nick: String,
        password: String,
        invite: String,
    },
    // any free guest name, or the one you had before a reconnect
    Guest {
        prefer: Option<String>,
    },
}

impl Login {
    fn hello(&self) -> Value {
        match self {
            Login::Account { nick, password } => {
                json!({"type": "hello", "nick": nick, "password": password})
            }
            Login::Register {
                nick,
                password,
                invite,
            } => {
                json!({"type": "hello", "nick": nick, "password": password, "invite": invite})
            }
            // a guest's password is their username
            Login::Guest { prefer: Some(nick) } => {
                json!({"type": "hello", "nick": nick, "password": nick})
            }
            Login::Guest { prefer: None } => json!({"type": "hello", "guest": true}),
        }
    }
}

// one websocket and the callbacks it calls, dropped together
struct Socket {
    ws: WebSocket,
    _on_open: Closure<dyn FnMut()>,
    _on_message: Closure<dyn FnMut(MessageEvent)>,
    _on_close: Closure<dyn FnMut(CloseEvent)>,
}

#[derive(Clone, Copy)]
pub struct Net {
    chat: Chat,
    socket: StoredValue<Option<Socket>, LocalStorage>,
    // the login to repeat after a dropped connection
    login: StoredValue<Option<Login>>,
    // set when the server said it's ending this session (kick, ban, newer login), so don't reconnect
    ended: StoredValue<Option<String>>,
    // the room to go back to after reconnecting
    rejoin: StoredValue<Option<String>>,
    retries: StoredValue<usize>,
    // each websocket gets a number, so a late callback from an old one is ignored
    generation: StoredValue<u64>,
}

impl Net {
    pub fn new(chat: Chat) -> Self {
        Net {
            chat,
            socket: StoredValue::new_local(None),
            login: StoredValue::new(None),
            ended: StoredValue::new(None),
            rejoin: StoredValue::new(None),
            retries: StoredValue::new(0),
            generation: StoredValue::new(0),
        }
    }

    // start logging in from the login screen
    pub fn log_in(&self, login: Login) {
        self.login.set_value(Some(login));
        self.ended.set_value(None);
        self.rejoin.set_value(None);
        self.retries.set_value(0);
        self.chat.login_errors.set(Vec::new());
        self.chat.status.set(Status::Connecting);
        self.open();
    }

    // log in with what this tab saved, after a page reload
    pub fn resume(&self) {
        if let Some(login) = load_login() {
            self.log_in(login);
        }
    }

    // back to the login screen, showing why if there's a reason
    pub fn log_out(&self, errors: Vec<String>) {
        self.close_socket();
        self.login.set_value(None);
        forget_login();
        self.chat.clear();
        self.chat.login_errors.set(errors);
        self.chat.status.set(Status::LoggedOut);
    }

    // send one packet, false if not connected
    pub fn send(&self, packet: &Value) -> bool {
        if self.chat.status.get_untracked() != Status::Online {
            return false;
        }
        self.socket.with_value(|socket| match socket {
            Some(socket) => socket.ws.send_with_str(&packet.to_string()).is_ok(),
            None => false,
        })
    }

    // open a new websocket and say hello once it's open
    fn open(&self) {
        self.close_socket();
        let generation = self.generation.get_value() + 1;
        self.generation.set_value(generation);
        let Some(login) = self.login.get_value() else {
            return;
        };
        let ws = match WebSocket::new(&socket_url()) {
            Ok(ws) => ws,
            Err(_) => {
                self.dropped(generation);
                return;
            }
        };

        let net = *self;
        let hello = login.hello().to_string();
        let opened = ws.clone();
        let on_open = Closure::<dyn FnMut()>::new(move || {
            let _ = opened.send_with_str(&hello);
        });
        let on_message = Closure::<dyn FnMut(MessageEvent)>::new(move |event: MessageEvent| {
            if net.generation.get_value() == generation
                && let Some(text) = event.data().as_string()
            {
                net.received(&text);
            }
        });
        let on_close = Closure::<dyn FnMut(CloseEvent)>::new(move |_| net.dropped(generation));
        ws.set_onopen(Some(on_open.as_ref().unchecked_ref()));
        ws.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
        ws.set_onclose(Some(on_close.as_ref().unchecked_ref()));
        self.socket.set_value(Some(Socket {
            ws,
            _on_open: on_open,
            _on_message: on_message,
            _on_close: on_close,
        }));
    }

    // unhook the callbacks first, so closing doesn't call back into a dropped closure
    fn close_socket(&self) {
        if let Some(socket) = self.socket.try_update_value(Option::take).flatten() {
            socket.ws.set_onopen(None);
            socket.ws.set_onmessage(None);
            socket.ws.set_onclose(None);
            let _ = socket.ws.close();
        }
    }

    // one packet from the server
    fn received(&self, text: &str) {
        let Ok(message) = serde_json::from_str::<Value>(text) else {
            return;
        };
        let chat = self.chat;
        let status = chat.status.get_untracked();

        if message["type"] == "error" {
            let reason = message["message"].as_str().unwrap_or("").to_string();
            if message["final"] == true {
                self.ended.set_value(Some(reason.clone()));
            }
            // until the server says yes, errors are about the login and go on the login screen
            if status != Status::Online {
                chat.login_errors.update(|errors| errors.push(reason));
                return;
            }
        }

        let Some(event) = parse_event(&message) else {
            return;
        };
        let logged_in = matches!(event, Event::Users { .. });
        let room = match &event {
            Event::Room { name, .. } => Some(name.clone()),
            _ => None,
        };
        chat.apply(event);

        if logged_in {
            if status == Status::Reconnecting {
                chat.notice("reconnected");
            }
            self.logged_in();
        }
        // back to the room you were in before the connection dropped
        if let Some(room) = room
            && let Some(previous) = self.rejoin.try_update_value(Option::take).flatten()
            && previous != room
        {
            let join = json!({"type": "command", "command": "join", "target": previous});
            self.send(&join);
        }
    }

    // the server said yes: remember how to log back in
    fn logged_in(&self) {
        self.chat.status.set(Status::Online);
        self.retries.set_value(0);
        let nick = self.chat.nick.get_untracked();
        let again = match self.login.get_value() {
            // the invite code only works once, log in normally from now on
            Some(Login::Register { password, .. }) => {
                forget_invite_link();
                Some(Login::Account { nick, password })
            }
            // try for the same guest name next time
            Some(Login::Guest { .. }) => Some(Login::Guest { prefer: Some(nick) }),
            other => other,
        };
        if let Some(login) = &again {
            save_login(login);
        }
        self.login.set_value(again);
    }

    // the websocket closed, decide whether to try again
    fn dropped(&self, generation: u64) {
        if self.generation.get_value() != generation {
            return;
        }
        let chat = self.chat;
        let status = chat.status.get_untracked();
        let errors = chat.login_errors.get_untracked();
        if status == Status::LoggedOut {
            return;
        }

        // someone else took the guest name you had, so take any free one instead
        if !errors.is_empty()
            && let Some(Login::Guest { prefer: Some(_) }) = self.login.get_value()
        {
            self.login.set_value(Some(Login::Guest { prefer: None }));
            chat.login_errors.set(Vec::new());
            self.retry_later(Duration::ZERO);
            return;
        }

        match status {
            // the server turned the login down, or couldn't be reached at all
            Status::Connecting | Status::Reconnecting if !errors.is_empty() => {
                self.log_out(errors);
            }
            Status::Connecting => {
                self.log_out(vec!["could not reach the server".to_string()]);
            }
            _ => {
                // kicked, banned, or logged in somewhere else
                if let Some(reason) = self.ended.get_value() {
                    self.log_out(vec![reason]);
                    return;
                }
                if status == Status::Online {
                    chat.notice("connection lost, reconnecting");
                    chat.status.set(Status::Reconnecting);
                    let room = chat.room.get_untracked();
                    self.rejoin.set_value((!room.is_empty()).then_some(room));
                }
                let tries = self.retries.get_value();
                self.retries.set_value(tries + 1);
                let seconds = RETRY_SECONDS[tries.min(RETRY_SECONDS.len() - 1)];
                self.retry_later(Duration::from_secs(seconds));
            }
        }
    }

    // never reopen from inside a websocket callback, the old callbacks get dropped
    fn retry_later(&self, delay: Duration) {
        let net = *self;
        set_timeout(
            move || {
                let status = net.chat.status.get_untracked();
                if status == Status::Connecting || status == Status::Reconnecting {
                    net.chat.login_errors.set(Vec::new());
                    net.open();
                }
            },
            delay,
        );
    }
}

// ws://host/ws, or wss:// when the page came over https
fn socket_url() -> String {
    let location = window().location();
    let protocol = match location.protocol().as_deref() {
        Ok("https:") => "wss:",
        _ => "ws:",
    };
    let host = location.host().unwrap_or_default();
    format!("{}//{}/ws", protocol, host)
}

// the invite code from a link like https://site/#invite=abcd-efgh-jkmn
pub fn invite_from_link() -> Option<String> {
    let hash = window().location().hash().ok()?;
    let code = hash.strip_prefix("#invite=")?.trim();
    (!code.is_empty()).then(|| code.to_string())
}

// take the used invite code out of the address bar
fn forget_invite_link() {
    if invite_from_link().is_some()
        && let Ok(history) = window().history()
        && let Ok(path) = window().location().pathname()
    {
        let _ = history.replace_state_with_url(&wasm_bindgen::JsValue::NULL, "", Some(&path));
    }
}

// sessionStorage is cleared when the tab closes, so the password doesn't stay on the device
fn save_login(login: &Login) {
    let saved = match login {
        Login::Account { nick, password } => json!({"nick": nick, "password": password}),
        Login::Guest { prefer } => json!({"guest": prefer}),
        Login::Register { .. } => return,
    };
    if let Ok(Some(storage)) = window().session_storage() {
        let _ = storage.set_item(SAVED_LOGIN, &saved.to_string());
    }
}

fn load_login() -> Option<Login> {
    let storage = window().session_storage().ok()??;
    let saved: Value = serde_json::from_str(&storage.get_item(SAVED_LOGIN).ok()??).ok()?;
    if let Some(guest) = saved.get("guest") {
        let prefer = guest.as_str().map(String::from);
        return Some(Login::Guest { prefer });
    }
    Some(Login::Account {
        nick: saved["nick"].as_str()?.to_string(),
        password: saved["password"].as_str()?.to_string(),
    })
}

fn forget_login() {
    if let Ok(Some(storage)) = window().session_storage() {
        let _ = storage.remove_item(SAVED_LOGIN);
    }
}
