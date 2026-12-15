mod transport;

use async_server::accounts::{
    Accounts, GUEST_SLOTS, INVITE_DAYS, LoginError, guest_name, invite_link, is_guest_name,
};
use axum::Router;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::{Value, json};
use socket2::{SockRef, TcpKeepalive};
use std::collections::{BTreeMap, HashMap};
use std::env;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast::{self, Sender, error::RecvError};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use transport::{PING_INTERVAL, StreamTransport, Transport, WsTransport, encode_packet};

// how long a new connection gets to finish tls and send a hello
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);

// how long a write to one client can take before that client gets dropped
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

// probe a quiet connection after a minute, then every 10 seconds, giving up after 3 misses
// this notices dead clients, and keeps home routers from forgetting idle connections
const KEEPALIVE_IDLE: Duration = Duration::from_secs(60);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
const KEEPALIVE_RETRIES: u32 = 3;

// how many packets a client can fall behind before it gets dropped
const CHANNEL_SIZE: usize = 100;

// connection limits, for the whole server and for one ip address
const MAX_CONNECTIONS: usize = 100;
const MAX_PER_IP: usize = 5;

// wrong passwords allowed from one ip before it's locked out
const MAX_FAILURES: u32 = 5;
const LOCKOUT: Duration = Duration::from_secs(10 * 60);

// a client can send a burst of this many messages, then one per second
const BURST: f64 = 5.0;
const REFILL_PER_SEC: f64 = 1.0;

// longest chat message and nick, in characters
const MAX_MESSAGE_CHARS: usize = 1000;
const MAX_NICK_CHARS: usize = 32;

// everyone starts in this room, and old clients never leave it
const DEFAULT_ROOM: &str = "#lobby";
// longest room name, in characters after the #
const MAX_ROOM_CHARS: usize = 24;

// every encoded packet goes out through one channel, private ones say who can see them
#[derive(Clone)]
struct Delivery {
    packet: Arc<Vec<u8>>,
    // None for everyone, or the sender and recipient of a private message
    only: Option<(String, String)>,
    // None for everyone, or only the people in this room
    room: Option<String>,
}

// how many password checks can run at once, argon2 uses about 19 MB for each one
const MAX_HASHING: usize = 2;

// one logged in client: its connection number, a way to tell it to leave, and its room
struct Session {
    id: u64,
    kick: UnboundedSender<String>,
    room: String,
}

// who is in the chat right now, by username
type Sessions = Arc<Mutex<HashMap<String, Session>>>;

// what the server remembers about each ip address
#[derive(Default)]
struct IpState {
    connections: usize,
    failures: u32,
    blocked_until: Option<Instant>,
}

type IpTable = Arc<Mutex<HashMap<IpAddr, IpState>>>;

// everything the client tasks share
#[derive(Clone)]
struct Shared {
    sender: Sender<Delivery>,
    password: Arc<Option<String>>,
    // set when CHAT_ACCOUNTS is, then everyone logs in with their own account
    accounts: Option<Arc<Accounts>>,
    hashing: Arc<Semaphore>,
    sessions: Sessions,
    ips: IpTable,
    // MAX_CONNECTIONS spots, shared by tcp and websocket connections
    connections: Arc<Semaphore>,
    // each connection's number, for the logs and to tell old logins from new ones
    next_id: Arc<AtomicU64>,
    // where the browser client lives, so /invite can make a link
    web_url: Option<Arc<str>>,
}

// counts one connection for an ip, and gives the slot back automatically when dropped
struct IpSlot {
    ip: IpAddr,
    ips: IpTable,
    // holding the permit keeps one of the MAX_CONNECTIONS spots taken
    _permit: OwnedSemaphorePermit,
}

impl Drop for IpSlot {
    fn drop(&mut self) {
        let mut ips = self.ips.lock().unwrap();
        if let Some(state) = ips.get_mut(&self.ip) {
            state.connections -= 1;
            // forget ips with nothing left to remember
            if state.connections == 0 && state.failures == 0 {
                ips.remove(&self.ip);
            }
        }
    }
}

#[tokio::main]
async fn main() {
    // port is required, no default
    let args: Vec<String> = env::args().collect();
    if args.len() != 2 {
        eprintln!("usage: async_server port");
        std::process::exit(1);
    }
    let port: u16 = args[1].parse().expect("port must be a number");

    // accounts if CHAT_ACCOUNTS is set, otherwise one shared CHAT_PASSWORD,
    // otherwise anyone can join like the class spec
    let accounts = env::var("CHAT_ACCOUNTS")
        .ok()
        .filter(|p| !p.is_empty())
        .map(|path| Arc::new(Accounts::new(path)));
    let password = match &accounts {
        Some(_) => None,
        None => env::var("CHAT_PASSWORD").ok().filter(|p| !p.is_empty()),
    };
    match (&accounts, &password) {
        (Some(accounts), _) => match accounts.load() {
            Ok(store) if store.users.is_empty() => {
                println!("accounts on, but there are none yet, make one with chat_admin add")
            }
            Ok(store) => println!("accounts on, {} accounts", store.users.len()),
            Err(e) => {
                eprintln!("could not read the accounts file: {}", e);
                std::process::exit(1);
            }
        },
        (None, Some(_)) => println!("shared password required"),
        (None, None) => println!("no password, anyone can join"),
    }

    // tls is on when both certificate files are given
    let acceptor = match (env::var("CHAT_CERT"), env::var("CHAT_KEY")) {
        (Ok(cert), Ok(key)) => {
            println!("tls on");
            Some(load_tls(&cert, &key))
        }
        _ => {
            println!("tls off, traffic is not encrypted");
            None
        }
    };

    let (sender, _) = broadcast::channel::<Delivery>(CHANNEL_SIZE);
    let shared = Shared {
        sender,
        password: Arc::new(password),
        accounts,
        hashing: Arc::new(Semaphore::new(MAX_HASHING)),
        sessions: Arc::new(Mutex::new(HashMap::new())),
        ips: Arc::new(Mutex::new(HashMap::new())),
        connections: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
        next_id: Arc::new(AtomicU64::new(0)),
        web_url: env::var("CHAT_WEB_URL")
            .ok()
            .filter(|url| !url.is_empty())
            .map(Arc::from),
    };

    // websockets for the browser client, meant for localhost with caddy in front
    if let Ok(web_addr) = env::var("CHAT_WEB_ADDR")
        && !web_addr.is_empty()
    {
        let web_listener = TcpListener::bind(&web_addr)
            .await
            .expect("could not listen on CHAT_WEB_ADDR");
        println!("websockets on {}", web_addr);
        let app = Router::new()
            .route("/ws", get(websocket))
            .with_state(shared.clone());
        tokio::spawn(async move {
            let service = app.into_make_service_with_connect_info::<SocketAddr>();
            if let Err(e) = axum::serve(web_listener, service).await {
                println!("websocket listener stopped: {}", e);
            }
        });
    }

    // make listener socket, bind to port and start listening
    let listener = TcpListener::bind(("0.0.0.0", port))
        .await
        .expect("bind failed");
    println!("waiting for connection");

    loop {
        let (stream, addr) = match listener.accept().await {
            Ok(s) => s,
            Err(_) => continue,
        };
        let id = shared.next_id.fetch_add(1, Ordering::Relaxed);

        // turn away connections over the limits before spending anything on them
        let slot = match take_slot(&shared.connections, &shared.ips, addr.ip()) {
            Ok(slot) => slot,
            Err(reason) => {
                println!("{}: refused, {}", addr, reason);
                continue;
            }
        };
        println!("{}: connected", addr);
        set_keepalive(&stream);

        let shared = shared.clone();
        let acceptor = acceptor.clone();
        tokio::spawn(async move {
            match acceptor {
                // the tls handshake has to finish within the hello time limit too
                Some(acceptor) => match timeout(HELLO_TIMEOUT, acceptor.accept(stream)).await {
                    Ok(Ok(tls)) => {
                        handle_client(id, addr.ip(), StreamTransport::new(tls), shared).await
                    }
                    _ => println!("client {}: tls handshake failed", id),
                },
                None => handle_client(id, addr.ip(), StreamTransport::new(stream), shared).await,
            }
            // the slot drops here, giving the connection back
            drop(slot);
        });
    }
}

// check the server and per ip limits, and lockouts from wrong passwords
fn take_slot(
    connections: &Arc<Semaphore>,
    ips: &IpTable,
    ip: IpAddr,
) -> Result<IpSlot, &'static str> {
    let mut table = ips.lock().unwrap();
    let state = table.entry(ip).or_default();

    if let Some(until) = state.blocked_until {
        if Instant::now() < until {
            return Err("locked out for wrong passwords");
        }
        // lockout is over, start fresh
        state.blocked_until = None;
        state.failures = 0;
    }
    if state.connections >= MAX_PER_IP {
        return Err("too many connections from this ip");
    }
    let permit = Arc::clone(connections)
        .try_acquire_owned()
        .map_err(|_| "server is full")?;

    state.connections += 1;
    Ok(IpSlot {
        ip,
        ips: Arc::clone(ips),
        _permit: permit,
    })
}

// a browser connecting to /ws, the limits are checked before the upgrade
async fn websocket(
    upgrade: WebSocketUpgrade,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    State(shared): State<Shared>,
) -> Response {
    let ip = client_ip(peer, &headers);
    let slot = match take_slot(&shared.connections, &shared.ips, ip) {
        Ok(slot) => slot,
        Err(reason) => {
            println!("{} (web): refused, {}", ip, reason);
            return (StatusCode::SERVICE_UNAVAILABLE, reason).into_response();
        }
    };
    let id = shared.next_id.fetch_add(1, Ordering::Relaxed);
    println!("{} (web): connected", ip);
    upgrade
        // nothing bigger than a tcp packet can be, its length has 2 bytes
        .max_message_size(u16::MAX as usize)
        .max_frame_size(u16::MAX as usize)
        .on_upgrade(move |socket| async move {
            handle_client(id, ip, WsTransport::new(socket), shared).await;
            // the slot drops here, giving the connection back
            drop(slot);
        })
}

// the browser's real address: caddy on this machine adds it to the end of X-Forwarded-For,
// anything not from this machine uses its own address, so the header can't be faked from outside
fn client_ip(peer: SocketAddr, headers: &HeaderMap) -> IpAddr {
    if !peer.ip().is_loopback() {
        return peer.ip();
    }
    headers
        .get("x-forwarded-for")
        .and_then(|value| value.to_str().ok())
        .and_then(|list| list.rsplit(',').next())
        .and_then(|last| last.trim().parse().ok())
        .unwrap_or(peer.ip())
}

// turn on tcp keepalive so dead connections get noticed
fn set_keepalive(stream: &TcpStream) {
    let keepalive = TcpKeepalive::new()
        .with_time(KEEPALIVE_IDLE)
        .with_interval(KEEPALIVE_INTERVAL)
        .with_retries(KEEPALIVE_RETRIES);
    if let Err(e) = SockRef::from(stream).set_tcp_keepalive(&keepalive) {
        println!("could not turn on keepalive: {}", e);
    }
}

// read the certificate and key files into a tls acceptor
fn load_tls(cert_path: &str, key_path: &str) -> TlsAcceptor {
    let certs: Vec<CertificateDer> = CertificateDer::pem_file_iter(cert_path)
        .expect("could not open CHAT_CERT")
        .collect::<Result<_, _>>()
        .expect("CHAT_CERT is not a valid certificate");
    let key = PrivateKeyDer::from_pem_file(key_path).expect("could not read CHAT_KEY");
    let config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .expect("certificate and key don't match");
    TlsAcceptor::from(Arc::new(config))
}

// works the same over tcp, tls or a websocket
async fn handle_client<T: Transport>(id: u64, ip: IpAddr, mut transport: T, shared: Shared) {
    // the first packet has to be a hello, and it has to show up in time
    let hello = match timeout(HELLO_TIMEOUT, transport.next_packet()).await {
        Ok(Ok(Some(message))) if message["type"] == "hello" => message,
        _ => {
            println!("client {}: disconnected without joining", id);
            return;
        }
    };

    // a guest asks for any free guest name, everyone else names themselves and logs in
    let wanted = if hello["guest"] == true {
        if shared.accounts.is_none() {
            let line = "this server has no guest logins, pick a username".to_string();
            send_errors(&mut transport, &[line]).await;
            return;
        }
        Wanted::AnyGuest
    } else {
        let nick = hello["nick"].as_str().unwrap_or("").trim().to_string();
        if let Err(line) = check_nick(&nick) {
            println!("client {}: bad nick {:?}", id, nick);
            send_errors(&mut transport, &[line]).await;
            return;
        }
        // check the password, the account, the invite code, or the guest password
        if let Err(lines) = authenticate(id, ip, &hello, &nick, &shared).await {
            send_errors(&mut transport, &lines).await;
            return;
        }
        Wanted::Nick(nick)
    };

    let (kick_sender, mut kick_receiver) = unbounded_channel::<String>();
    let (nick, replaced, mut room) = match claim_session(&shared, id, kick_sender, wanted) {
        Ok(claimed) => claimed,
        Err(lines) => {
            println!("client {}: {}", id, lines[0]);
            send_errors(&mut transport, &lines).await;
            return;
        }
    };

    // subscribe before the join goes out so this client sees its own join
    let mut receiver = shared.sender.subscribe();

    // tell the new client who is already here, taken after subscribing so no join is missed,
    // whether they're an admin so their client can show the admin commands,
    // and their own username, which a guest didn't pick
    let mut users: Vec<String> = shared.sessions.lock().unwrap().keys().cloned().collect();
    users.sort();
    let admin = shared.accounts.as_ref().is_some_and(|a| a.is_admin(&nick));
    let welcome = json!({"type": "users", "nicks": users, "admin": admin, "nick": nick});
    let room_packet = room_packet(&shared.sessions, &room);
    let rooms = rooms_packet(&shared.sessions.lock().unwrap());
    if !send_packets(&mut transport, &[welcome, room_packet, rooms]).await {
        end_session(&shared, &nick, id);
        return;
    }
    if replaced {
        // they were already in the chat, so everyone else doesn't need a second join
        println!(
            "*** {} ({}) logged in again, old session replaced",
            nick, ip
        );
    } else {
        println!("*** {} ({}) has joined the chat", nick, ip);
        let join = json!({"type": "join", "nick": nick, "room": room});
        broadcast_message(&shared.sender, &join, None);
        broadcast_rooms(&shared);
    }

    let mut limiter = RateLimit::new();
    let mut replies: Vec<Value> = Vec::new();
    // websockets get pinged on this timer, tcp has keepalive instead
    let first_ping = tokio::time::Instant::now() + PING_INTERVAL;
    let mut ping_timer = tokio::time::interval_at(first_ping, PING_INTERVAL);

    loop {
        // answers meant only for this client, like errors and room lists
        if !replies.is_empty() {
            let packets = std::mem::take(&mut replies);
            if !send_packets(&mut transport, &packets).await {
                break;
            }
        }

        // wait for whichever happens first: a packet from this client, a packet for everyone,
        // a kick, or time to check the connection
        tokio::select! {
            result = transport.next_packet() => match result {
                Ok(Some(message)) => {
                    replies = handle_packet(&message, id, &nick, &mut room, &shared, &mut limiter);
                }
                // the client hung up
                Ok(None) => break,
                Err(e) => {
                    println!("client {}: connection lost ({})", id, e);
                    break;
                }
            },
            // an admin kicked or banned this user, or they logged in somewhere else
            // final tells the browser client not to reconnect on its own
            Some(reason) = kick_receiver.recv() => {
                let packet = json!({"type": "error", "message": reason, "final": true});
                send_packet(&mut transport, &packet).await;
                break;
            }
            result = receiver.recv() => match result {
                Ok(delivery) => {
                    // private messages only go to the two people in them
                    if let Some((from, to)) = &delivery.only
                        && *from != nick
                        && *to != nick
                    {
                        continue;
                    }
                    // room packets only go to the people in that room
                    if let Some(to_room) = &delivery.room
                        && *to_room != room
                    {
                        continue;
                    }
                    // a client that won't take data gets dropped instead of hanging here
                    match timeout(WRITE_TIMEOUT, transport.write_packet(&delivery.packet)).await {
                        Ok(Ok(())) => {}
                        // the write failed, the client is already gone
                        Ok(Err(_)) => break,
                        Err(_) => {
                            println!("client {}: stopped reading, dropping", id);
                            break;
                        }
                    }
                }
                // this client stopped reading, drop it instead of slowing everyone down
                Err(RecvError::Lagged(_)) => {
                    println!("client {}: fell too far behind, dropping", id);
                    break;
                }
                Err(RecvError::Closed) => break,
            },
            _ = ping_timer.tick() => {
                match timeout(WRITE_TIMEOUT, transport.check_alive()).await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        println!("client {}: {}", id, e);
                        break;
                    }
                    Err(_) => {
                        println!("client {}: stopped reading, dropping", id);
                        break;
                    }
                }
            }
        }
    }

    // stop receiving before the leave goes out, then tell everyone else
    // unless a newer login took over this username, then it hasn't really left
    drop(receiver);
    if end_session(&shared, &nick, id) {
        println!("*** {} ({}) has left the chat", nick, ip);
        let leave = json!({"type": "leave", "nick": nick, "room": room});
        broadcast_message(&shared.sender, &leave, None);
        broadcast_rooms(&shared);
    }
}

// remove this connection's session, false if a newer login already replaced it
fn end_session(shared: &Shared, nick: &str, id: u64) -> bool {
    let mut sessions = shared.sessions.lock().unwrap();
    if sessions.get(nick).is_some_and(|s| s.id == id) {
        sessions.remove(nick);
        true
    } else {
        false
    }
}

// what a new connection wants to be called
enum Wanted {
    Nick(String),
    // whichever guest name is free
    AnyGuest,
}

// claim a username for this connection: the name, whether it replaced an older login, and its room
// with accounts a new login replaces the old one, but guests and servers without accounts
// have no way to prove who you are, so for them it's first come first served
fn claim_session(
    shared: &Shared,
    id: u64,
    kick: UnboundedSender<String>,
    wanted: Wanted,
) -> Result<(String, bool, String), Vec<String>> {
    // picking a guest name and taking it happen under one lock, so two guests can't get the same one
    let mut sessions = shared.sessions.lock().unwrap();
    let nick = match wanted {
        Wanted::AnyGuest => (1..=GUEST_SLOTS)
            .map(guest_name)
            .find(|name| !sessions.contains_key(name))
            .ok_or_else(|| vec!["all guest spots are taken, try again later".to_string()])?,
        Wanted::Nick(nick) => {
            let first_come = shared.accounts.is_none() || is_guest_name(&nick);
            if first_come && sessions.contains_key(&nick) {
                return Err(vec![
                    format!("username {} is already in use", nick),
                    "Try again with a different username.".to_string(),
                ]);
            }
            nick
        }
    };

    // a new login takes over the old session's room
    let room = sessions
        .get(&nick)
        .map(|s| s.room.clone())
        .unwrap_or_else(|| DEFAULT_ROOM.to_string());
    let old = sessions.insert(
        nick.clone(),
        Session {
            id,
            kick,
            room: room.clone(),
        },
    );
    if let Some(old) = &old {
        let _ = old
            .kick
            .send("you logged in from somewhere else".to_string());
    }
    Ok((nick, old.is_some(), room))
}

// nick has to be something, not huge, and one word so /message can find it
// control characters could send escape codes to other people's terminals
fn check_nick(nick: &str) -> Result<(), String> {
    let nick_chars = nick.chars().count();
    if nick_chars == 0
        || nick_chars > MAX_NICK_CHARS
        || nick.contains(char::is_whitespace)
        || nick.contains(char::is_control)
    {
        return Err(format!(
            "username must be 1 to {} characters with no spaces or control characters",
            MAX_NICK_CHARS
        ));
    }
    Ok(())
}

// what a login attempt turned out to be
enum Auth {
    LoggedIn,
    Registered(String),
    WrongLogin,
    Banned,
    Failed(String),
}

// check the hello against accounts or the shared password, or the error lines to send back
async fn authenticate(
    id: u64,
    ip: IpAddr,
    hello: &Value,
    nick: &str,
    shared: &Shared,
) -> Result<(), Vec<String>> {
    let password = hello["password"].as_str().unwrap_or("").to_string();

    let Some(accounts) = &shared.accounts else {
        // no accounts: just the shared password, if there is one
        return match shared.password.as_ref() {
            Some(expected) if password != *expected => {
                println!("client {}: wrong password as {:?}", id, nick);
                Err(failure_lines(&shared.ips, ip, "wrong password"))
            }
            Some(_) => {
                clear_failures(&shared.ips, ip);
                Ok(())
            }
            None => Ok(()),
        };
    };

    // guests have no account, their password is just their username so anyone can use them
    // getting it wrong isn't counted as a failure, and getting it right doesn't clear failures,
    // otherwise a guest login between guesses would get around the lockout
    if is_guest_name(nick) {
        return if password == nick {
            Ok(())
        } else {
            Err(vec![format!("the password for {} is {}", nick, nick)])
        };
    }

    // argon2 is slow and memory hungry on purpose, so only a couple run at once
    // and they run off the main threads so other clients aren't held up
    let _permit = shared.hashing.acquire().await;
    let accounts = Arc::clone(accounts);
    let name = nick.to_string();
    let invite = hello["invite"].as_str().map(String::from);
    let result = tokio::task::spawn_blocking(move || match invite {
        Some(code) => match accounts.register(&name, &password, &code) {
            Ok(inviter) => Auth::Registered(inviter),
            Err(e) => Auth::Failed(e),
        },
        None => match accounts.login(&name, &password) {
            Ok(_) => Auth::LoggedIn,
            Err(LoginError::WrongLogin) => Auth::WrongLogin,
            Err(LoginError::Banned) => Auth::Banned,
            Err(LoginError::Io(e)) => Auth::Failed(format!("server error: {}", e)),
        },
    })
    .await
    .unwrap_or_else(|_| Auth::Failed("server error".to_string()));

    match result {
        Auth::LoggedIn => {
            clear_failures(&shared.ips, ip);
            Ok(())
        }
        Auth::Registered(inviter) => {
            println!("client {}: {} registered, invited by {}", id, nick, inviter);
            clear_failures(&shared.ips, ip);
            Ok(())
        }
        Auth::WrongLogin => {
            println!("client {}: wrong username or password as {:?}", id, nick);
            Err(failure_lines(&shared.ips, ip, "wrong username or password"))
        }
        Auth::Banned => {
            println!("client {}: banned account {:?} tried to log in", id, nick);
            Err(vec!["this account is banned".to_string()])
        }
        // bad invite codes count like wrong passwords, so they can't be guessed
        Auth::Failed(reason) => {
            println!("client {}: could not register {:?}: {}", id, nick, reason);
            Err(failure_lines(&shared.ips, ip, &reason))
        }
    }
}

// count a failed login against the ip, with a second line if it's now locked out
fn failure_lines(ips: &IpTable, ip: IpAddr, reason: &str) -> Vec<String> {
    let mut lines = vec![reason.to_string()];
    if record_failure(ips, ip) {
        println!("{}: locked out for {} minutes", ip, LOCKOUT.as_secs() / 60);
        lines.push("too many failed logins, try again later".to_string());
    }
    lines
}

// a real login worked, so earlier wrong passwords from this ip are forgiven
fn clear_failures(ips: &IpTable, ip: IpAddr) {
    if let Some(state) = ips.lock().unwrap().get_mut(&ip) {
        state.failures = 0;
    }
}

// count a wrong password, true if this one locked the ip out
fn record_failure(ips: &IpTable, ip: IpAddr) -> bool {
    let mut table = ips.lock().unwrap();
    let state = table.entry(ip).or_default();
    state.failures += 1;
    if state.failures >= MAX_FAILURES {
        state.blocked_until = Some(Instant::now() + LOCKOUT);
        return true;
    }
    false
}

// token bucket: tokens refill over time and each message spends one
struct RateLimit {
    tokens: f64,
    last: Instant,
    // so a spammer gets told once, not once per dropped message
    warned: bool,
}

impl RateLimit {
    fn new() -> Self {
        RateLimit {
            tokens: BURST,
            last: Instant::now(),
            warned: false,
        }
    }

    fn allow(&mut self) -> bool {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last).as_secs_f64();
        self.last = now;
        self.tokens = (self.tokens + elapsed * REFILL_PER_SEC).min(BURST);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            self.warned = false;
            true
        } else {
            false
        }
    }
}

// handle one packet from the client, returns packets for the sender only
fn handle_packet(
    message: &Value,
    id: u64,
    nick: &str,
    room: &mut String,
    shared: &Shared,
    limiter: &mut RateLimit,
) -> Vec<Value> {
    let kind = message["type"].as_str().unwrap_or("");
    if kind != "chat" && kind != "private" && kind != "command" {
        return Vec::new();
    }
    let text = message["message"].as_str().unwrap_or("");
    if text.chars().count() > MAX_MESSAGE_CHARS {
        return vec![error_packet(&format!(
            "message too long, the limit is {} characters",
            MAX_MESSAGE_CHARS
        ))];
    }
    // escape codes in a message would run in other people's terminals
    if text.contains(char::is_control) {
        return vec![error_packet("messages can't contain control characters")];
    }
    if !limiter.allow() {
        if !limiter.warned {
            limiter.warned = true;
            return vec![error_packet("slow down, messages are being dropped")];
        }
        return Vec::new();
    }

    if kind == "command" {
        return run_command(message, id, nick, room, shared);
    }

    if kind == "chat" {
        println!("{} {}: {}", room, nick, text);
        let chat = json!({"type": "chat", "nick": nick, "message": text, "room": room});
        broadcast_message(&shared.sender, &chat, Some(room));
        return Vec::new();
    }

    // private message: the recipient has to be in the chat right now
    let to = message["to"].as_str().unwrap_or("").trim();
    if !shared.sessions.lock().unwrap().contains_key(to) {
        return vec![error_packet(&format!(
            "no user named {} is in the chat",
            to
        ))];
    }
    println!("{} -> {}: {}", nick, to, text);
    let payload = json!({"type": "private", "from": nick, "to": to, "message": text});
    if let Some(packet) = encode_packet(&payload) {
        let _ = shared.sender.send(Delivery {
            packet: Arc::new(packet),
            only: Some((nick.to_string(), to.to_string())),
            room: None,
        });
    }
    Vec::new()
}

// slash commands, answered with packets for the sender only
fn run_command(
    message: &Value,
    id: u64,
    nick: &str,
    room: &mut String,
    shared: &Shared,
) -> Vec<Value> {
    let command = message["command"].as_str().unwrap_or("");
    let target = message["target"].as_str().unwrap_or("").trim();

    // room commands work for everyone, checked before anything admin only
    match command {
        "join" if target.is_empty() => vec![error_packet("usage: /join #room")],
        "join" => change_room(id, nick, room, target, shared),
        "leave" if room == DEFAULT_ROOM => {
            vec![error_packet(&format!("you're already in {}", DEFAULT_ROOM))]
        }
        "leave" => change_room(id, nick, room, DEFAULT_ROOM, shared),
        "rooms" => vec![error_packet(&list_rooms(&shared.sessions.lock().unwrap()))],
        _ => admin_command(command, target, nick, shared)
            .iter()
            .map(|line| error_packet(line))
            .collect(),
    }
}

// move this client to another room, telling both rooms about it
fn change_room(
    id: u64,
    nick: &str,
    room: &mut String,
    target: &str,
    shared: &Shared,
) -> Vec<Value> {
    // the # is optional when typing, and room names ignore case
    let name = target.trim_start_matches('#').to_lowercase();
    let name_chars = name.chars().count();
    if name_chars == 0
        || name_chars > MAX_ROOM_CHARS
        || name.contains(char::is_whitespace)
        || name.contains(char::is_control)
    {
        let line = format!(
            "room names are 1 to {} characters with no spaces or control characters",
            MAX_ROOM_CHARS
        );
        return vec![error_packet(&line)];
    }
    let new_room = format!("#{}", name);
    if new_room == *room {
        return vec![error_packet(&format!("you're already in {}", new_room))];
    }

    // only move the session if it's still this connection, not a newer login
    {
        let mut sessions = shared.sessions.lock().unwrap();
        match sessions.get_mut(nick) {
            Some(session) if session.id == id => session.room = new_room.clone(),
            _ => return Vec::new(),
        }
    }
    let old_room = std::mem::replace(room, new_room.clone());
    println!("*** {} moved from {} to {}", nick, old_room, new_room);

    let exit = json!({"type": "exit", "nick": nick, "room": old_room});
    broadcast_message(&shared.sender, &exit, Some(&old_room));
    let enter = json!({"type": "enter", "nick": nick, "room": new_room});
    broadcast_message(&shared.sender, &enter, Some(&new_room));
    broadcast_rooms(shared);
    vec![room_packet(&shared.sessions, &new_room)]
}

// the room's name and everyone in it, sorted
fn room_packet(sessions: &Sessions, room: &str) -> Value {
    let mut members: Vec<String> = sessions
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, session)| session.room == room)
        .map(|(nick, _)| nick.clone())
        .collect();
    members.sort();
    json!({"type": "room", "room": room, "nicks": members})
}

// who is in each room, rooms and names sorted, the lobby always listed
fn room_members(sessions: &HashMap<String, Session>) -> BTreeMap<String, Vec<String>> {
    let mut rooms: BTreeMap<String, Vec<String>> = BTreeMap::new();
    rooms.insert(DEFAULT_ROOM.to_string(), Vec::new());
    for (nick, session) in sessions {
        rooms
            .entry(session.room.clone())
            .or_default()
            .push(nick.clone());
    }
    for members in rooms.values_mut() {
        members.sort();
    }
    rooms
}

// every room and who is in it, for the tui's users and rooms columns
fn rooms_packet(sessions: &HashMap<String, Session>) -> Value {
    let rooms: Vec<Value> = room_members(sessions)
        .into_iter()
        .map(|(room, nicks)| json!({"room": room, "nicks": nicks}))
        .collect();
    json!({"type": "rooms", "rooms": rooms})
}

// send everyone the room list, built and sent under the lock so lists can't arrive out of order
fn broadcast_rooms(shared: &Shared) {
    let sessions = shared.sessions.lock().unwrap();
    broadcast_message(&shared.sender, &rooms_packet(&sessions), None);
}

// every room and how many people are in it, as one line
fn list_rooms(sessions: &HashMap<String, Session>) -> String {
    let rooms: Vec<String> = room_members(sessions)
        .iter()
        .map(|(room, nicks)| format!("{} ({})", room, nicks.len()))
        .collect();
    format!("rooms: {}", rooms.join(", "))
}

// admin commands: /invite, /kick, /ban and /unban, answered with lines for the sender
fn admin_command(command: &str, target: &str, nick: &str, shared: &Shared) -> Vec<String> {
    let Some(accounts) = &shared.accounts else {
        return vec!["admin commands need accounts, and this server doesn't use them".to_string()];
    };
    // checked from the file each time, so a removed admin can't keep using commands
    if !accounts.is_admin(nick) {
        return vec![format!("only admins can use /{}", command)];
    }

    match command {
        "invite" => match accounts.create_invite(nick) {
            Ok(code) => {
                println!("{} made an invite code", nick);
                let mut lines = vec![format!(
                    "invite code: {}  (works once, for {} days)",
                    code, INVITE_DAYS
                )];
                // a link for the browser too, when CHAT_WEB_URL says where the site is
                if let Some(web_url) = &shared.web_url {
                    lines.push(format!("invite link: {}", invite_link(web_url, &code)));
                }
                lines
            }
            Err(e) => vec![e],
        },
        "kick" | "ban" | "unban" if target.is_empty() => {
            vec![format!("usage: /{} username", command)]
        }
        "kick" | "ban" if target == nick => vec![format!("you can't {} yourself", command)],
        "kick" => {
            if kick_session(shared, target, &format!("you were kicked by {}", nick)) {
                println!("{} kicked {}", nick, target);
                vec![format!("kicked {}", target)]
            } else {
                vec![format!("{} isn't in the chat", target)]
            }
        }
        "ban" => match accounts.set_banned(target, true) {
            Ok(()) => {
                println!("{} banned {}", nick, target);
                if kick_session(shared, target, &format!("you were banned by {}", nick)) {
                    vec![format!("banned {} and removed them from the chat", target)]
                } else {
                    vec![format!("banned {}", target)]
                }
            }
            Err(e) => vec![e],
        },
        "unban" => match accounts.set_banned(target, false) {
            Ok(()) => {
                println!("{} unbanned {}", nick, target);
                vec![format!("{} can log in again", target)]
            }
            Err(e) => vec![e],
        },
        _ => vec![format!("unknown command /{}", command)],
    }
}

// tell a logged in user's connection to leave, false if they aren't in the chat
fn kick_session(shared: &Shared, nick: &str, reason: &str) -> bool {
    match shared.sessions.lock().unwrap().get(nick) {
        Some(session) => session.kick.send(reason.to_string()).is_ok(),
        None => false,
    }
}

// send error lines to one client, false if the write failed or took too long
async fn send_errors<T: Transport>(transport: &mut T, lines: &[String]) -> bool {
    let packets: Vec<Value> = lines.iter().map(|text| error_packet(text)).collect();
    send_packets(transport, &packets).await
}

// send several packets to one client, false if a write failed or took too long
async fn send_packets<T: Transport>(transport: &mut T, packets: &[Value]) -> bool {
    for packet in packets {
        if !send_packet(transport, packet).await {
            return false;
        }
    }
    true
}

// an error or notice for one client
fn error_packet(text: &str) -> Value {
    json!({"type": "error", "message": text})
}

// send one packet to one client, false if the write failed or took too long
async fn send_packet<T: Transport>(transport: &mut T, payload: &Value) -> bool {
    let Some(packet) = encode_packet(payload) else {
        return true;
    };
    matches!(
        timeout(WRITE_TIMEOUT, transport.write_packet(&packet)).await,
        Ok(Ok(()))
    )
}

// encode once and hand it to every subscribed client, or everyone in one room
fn broadcast_message(sender: &Sender<Delivery>, payload: &Value, room: Option<&str>) {
    if let Some(packet) = encode_packet(payload) {
        // an error only means nobody is subscribed right now
        let _ = sender.send(Delivery {
            packet: Arc::new(packet),
            only: None,
            room: room.map(String::from),
        });
    }
}
