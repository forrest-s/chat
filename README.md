# chat

A multi-user chat server, terminal clients, and MIM (Modest Instant Messenger), a browser client, all written in Rust. Messages are encrypted with TLS, people log in with their own accounts, and new accounts need an invite code.

```
╭ Users (3) ─────────╮╭ Chat ────────────────────────────╮╭ Rooms (2) ─────────╮
│● forrest           ││*** encrypted connection          ││● #lobby (2)        │
│    #lobby          ││*** type /help to see commands    ││  #rust (1)         │
│  harry             ││*** you're in #lobby              ││                    │
│    #lobby          ││*** harry has joined the chat     ││                    │
│  ron               ││harry: hey everyone               ││                    │
│    #rust           ││ron -> forrest: come to #rust     ││                    │
╰────────────────────╯╰──────────────────────────────────╯╰────────────────────╯
╭ forrest in #lobby (0/1000) ──────────────────────────────────────────────────╮
│                                                                              │
╰──────────────────────────────────────────────────────────────────────────────╯
 Enter: send  /m username text: private  /join #room  /help  Tab: switch box  Esc: quit
```

## Features

- Rooms (`/join #name`), everyone starts in `#lobby`
- Public chat and private messages (`/m username text`), private messages work across rooms
- TLS encryption with a private certificate authority
- Accounts with argon2 password hashes, sign up by invite code only
- Admin commands: `/invite`, `/kick`, `/ban`, `/unban`, with invite links for the browser
- Up to 10 guests without accounts, `guest_1` to `guest_10`
- MIM, a browser client in Leptos at https://chat.modestmightweb.com, made for phones first, with a dark and a light theme
- WebSockets for the browser client, behind Caddy for HTTPS
- Terminal UI with everyone and their room on the left, the rooms on the right, scrolling, Tab between boxes and a character counter
- Limits on connections, message rate, message length and failed logins
- TCP keepalive, so dead connections are noticed and idle ones stay open

## Layout

```
chat/
├── server/                 package async_server
│   └── src/
│       ├── main.rs         the chat server (tokio)
│       ├── transport.rs    TCP/TLS streams and WebSockets (axum)
│       ├── lib.rs          shares accounts.rs with chat_admin
│       ├── accounts.rs     accounts, invite codes and guest names
│       └── bin/
│           ├── chat_admin.rs   manage accounts from the command line
│           └── gen_cert.rs     make the TLS certificates
├── client/                 package client
│   └── src/
│       ├── lib.rs          connection and packets for both terminal clients
│       ├── main.rs         plain terminal client
│       └── bin/tui.rs      terminal UI client (ratatui)
├── chat_core/              commands, help text and packet-to-line code every client shares
├── web/                    MIM, the browser client (Leptos, built with trunk)
│   ├── src/                app.rs (screens), net.rs (websocket, reconnecting), state.rs
│   ├── index.html, style.css, Trunk.toml
└── deploy/                 Caddyfile and VM-SETUP.md, the steps for the VM
```

## Running it locally

Needs Rust 1.88 or newer. From the `chat` folder:

```
# certificates for localhost
cargo gen_cert localhost

# your first account, as an admin
cargo admin add yourname --admin

# start the server on port 3490
cargo run_server
```

In another terminal, point the client at the local certificate and connect:

```
# PowerShell
$env:CHAT_CA = "certs\ca.pem"
cargo chat yourname localhost

# bash
CHAT_CA=certs/ca.pem cargo chat yourname localhost
```

Without `localhost`, `cargo chat` connects to the deployed server at chat.modestmightweb.com.

### Shortcuts

`.cargo/config.toml` defines these, and sets the certificate and accounts paths for `cargo` commands:

| Shortcut | Runs |
|---|---|
| `cargo run_server` | `cargo run -p async_server -- 3490` |
| `cargo chat ...` | `cargo run -p client --bin tui -- ...` |
| `cargo admin ...` | `cargo run -p async_server --bin chat_admin -- ...` |
| `cargo gen_cert ...` | `cargo run -p async_server --bin gen_cert -- ...` |

Its `CHAT_CA` points at `certs/remote-ca.pem`, the certificate of the deployed server, which isn't in the repo. That's why local testing sets `CHAT_CA` itself.

## The browser client

Once, to set up:

```
rustup target add wasm32-unknown-unknown
cargo install trunk --locked
```

Then with `cargo run_server` running in another terminal:

```
cd web
trunk serve
```

Open http://127.0.0.1:8080. Trunk rebuilds on every save and passes `/ws` to the local server, the way Caddy does on the VM. `trunk build --release` makes the finished page in `web/dist/`.

Plain `cargo build` skips the web crate, since it only makes sense built for WebAssembly. `cargo clippy --workspace` still checks it.

## Joining with an invite

An admin types `/invite` in the chat and sends you the code. Then:

```
tui yourname --invite abcd-efgh-jkmn
```

You choose a password the first time. After that, just run `tui yourname`. The client needs the server's `ca.pem` in the folder you run it from.

When the server has `CHAT_WEB_URL` set, `/invite` and `chat_admin invite` also print a link for the browser, like `https://chat.modestmightweb.com/#invite=abcd-efgh-jkmn`.

## Guests

Up to 10 people can join without an account, as `guest_1` to `guest_10`. The password is the same as the username, so from a terminal:

```
tui guest_3
password: guest_3
```

A guest name that's already in use is refused instead of taking over, so try the next one. Accounts can't be made with names starting with `guest_`. Guests need a server with accounts turned on.

## Commands

| Command | Who | What it does |
|---|---|---|
| `/m username text` | everyone | private message (also `/msg`, `/message`) |
| `/join #room` | everyone | move to a room, made if nobody is in it yet (also `/j`) |
| `/leave` | everyone | go back to `#lobby` |
| `/rooms` | everyone | list the rooms people are in and how many |
| `/help` | everyone | list the commands |
| `/q` | everyone | leave |
| `/invite` | admins | make a one time invite code, good for 7 days |
| `/kick username` | admins | remove someone from the chat |
| `/ban username` | admins | remove someone and block their account |
| `/unban username` | admins | let a banned account back in |

`chat_admin` (`cargo admin` locally) manages accounts on the server: `add`, `invite`, `list`, `reset`, `ban`, `unban`, `remove`.

## Settings

| Variable | Used by | What it does |
|---|---|---|
| `CHAT_ACCOUNTS` | server, chat_admin | path to the accounts file, turns accounts on |
| `CHAT_CERT`, `CHAT_KEY` | server | TLS certificate and key, turns TLS on |
| `CHAT_PASSWORD` | server | one shared password, only used without accounts |
| `CHAT_WEB_ADDR` | server | where to listen for WebSockets from the browser client, like `127.0.0.1:3491` |
| `CHAT_WEB_URL` | server, chat_admin | the browser client's address, so invites come with a link |
| `CHAT_CA` | clients | the CA certificate to trust, otherwise `ca.pem` in the current folder |
| `CHAT_USERNAME` | clients | default username |

Without `CHAT_ACCOUNTS` or `CHAT_PASSWORD` anyone can join, and without the certificate settings traffic isn't encrypted.

## Protocol

Every packet is a 2-byte big-endian length followed by UTF-8 JSON. Over a WebSocket (`/ws`, for the browser client) it's the same JSON, one packet per text message, with no length.

| From | Packet |
|---|---|
| client | `{"type": "hello", "nick": ..., "password": ..., "invite": ...}` (invite only when signing up) |
| client | `{"type": "hello", "guest": true}` (any free guest name, the `users` packet says which) |
| client | `{"type": "chat", "message": ...}` |
| client | `{"type": "private", "to": ..., "message": ...}` |
| client | `{"type": "command", "command": ..., "target": ...}` |
| server | `{"type": "users", "nicks": [...], "admin": ..., "nick": ...}` (once, after logging in: everyone on the server, and your own username) |
| server | `{"type": "room", "room": ..., "nicks": [...]}` (your room and who's in it, after logging in and after moving) |
| server | `{"type": "rooms", "rooms": [{"room": ..., "nicks": [...]}, ...]}` (to everyone, whenever someone logs in, leaves or moves) |
| server | `{"type": "join", "nick": ..., "room": ...}`, `{"type": "leave", "nick": ..., "room": ...}` (to everyone) |
| server | `{"type": "enter", "nick": ..., "room": ...}`, `{"type": "exit", "nick": ..., "room": ...}` (to that room) |
| server | `{"type": "chat", "nick": ..., "message": ..., "room": ...}` (to that room) |
| server | `{"type": "private", "from": ..., "to": ..., "message": ...}` |
| server | `{"type": "error", "message": ...}` (errors and notices for one client, with `"final": true` when the server is about to disconnect you for a kick, ban or newer login) |

Room commands go as `command` packets: `join` with the room as `target`, `leave` and `rooms`. Clients that don't know about rooms stay in `#lobby` and see only its chat.

## License

MIT