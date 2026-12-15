use serde_json::{Value, json};
use socket2::{SockRef, TcpKeepalive};
use std::collections::{HashMap, HashSet};
use std::env;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast::{self, Sender, error::RecvError};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};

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

// every encoded packet goes out through one channel, private ones say who can see them
#[derive(Clone)]
struct Delivery {
    packet: Arc<Vec<u8>>,
    // None for everyone, or the sender and recipient of a private message
    only: Option<(String, String)>,
}

// nicks currently in the chat, so two clients can't share one
type Nicks = Arc<Mutex<HashSet<String>>>;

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
    nicks: Nicks,
    ips: IpTable,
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

    // password is optional, without it any client can join like the class spec
    let password = env::var("CHAT_PASSWORD").ok().filter(|p| !p.is_empty());
    if password.is_some() {
        println!("password required");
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

    // make listener socket, bind to port and start listening
    let listener = TcpListener::bind(("0.0.0.0", port))
        .await
        .expect("bind failed");
    println!("waiting for connection");

    let (sender, _) = broadcast::channel::<Delivery>(CHANNEL_SIZE);
    let shared = Shared {
        sender,
        password: Arc::new(password),
        nicks: Arc::new(Mutex::new(HashSet::new())),
        ips: Arc::new(Mutex::new(HashMap::new())),
    };
    let connections = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let mut next_id: u64 = 0;

    loop {
        let (stream, addr) = match listener.accept().await {
            Ok(s) => s,
            Err(_) => continue,
        };
        let id = next_id;
        next_id += 1;

        // turn away connections over the limits before spending anything on them
        let slot = match take_slot(&connections, &shared.ips, addr) {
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
                    Ok(Ok(tls)) => handle_client(id, addr.ip(), tls, shared).await,
                    _ => println!("client {}: tls handshake failed", id),
                },
                None => handle_client(id, addr.ip(), stream, shared).await,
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
    addr: SocketAddr,
) -> Result<IpSlot, &'static str> {
    let ip = addr.ip();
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

// works the same over a plain tcp stream or a tls stream
async fn handle_client<S>(id: u64, ip: IpAddr, stream: S, shared: Shared)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // separate halves so this task can read and write at the same time
    let (mut reader, mut writer) = tokio::io::split(stream);
    let mut buffer: Vec<u8> = Vec::new();

    // the first packet has to be a hello, and it has to show up in time
    let hello = match timeout(HELLO_TIMEOUT, read_packet(&mut reader, &mut buffer)).await {
        Ok(Some(message)) if message["type"] == "hello" => message,
        _ => {
            println!("client {}: disconnected without joining", id);
            return;
        }
    };
    let nick = hello["nick"].as_str().unwrap_or("").trim().to_string();

    // wrong password: count it against the ip, tell this client why, then hang up
    if let Some(expected) = shared.password.as_ref()
        && hello["password"].as_str() != Some(expected.as_str())
    {
        let locked = record_failure(&shared.ips, ip);
        println!("client {}: wrong password as {:?}", id, nick);
        let mut lines = vec!["wrong password".to_string()];
        if locked {
            println!("{}: locked out for {} minutes", ip, LOCKOUT.as_secs() / 60);
            lines.push("too many wrong passwords, try again later".to_string());
        }
        send_errors(&mut writer, &lines).await;
        return;
    }
    shared.ips.lock().unwrap().entry(ip).or_default().failures = 0;

    // nick has to be something, not huge, and one word so /message can find it
    let nick_chars = nick.chars().count();
    if nick_chars == 0 || nick_chars > MAX_NICK_CHARS || nick.contains(char::is_whitespace) {
        println!("client {}: bad nick {:?}", id, nick);
        let line = format!(
            "username must be 1 to {} characters with no spaces",
            MAX_NICK_CHARS
        );
        send_errors(&mut writer, &[line]).await;
        return;
    }

    // claim the nick, insert returns false if someone already has it
    let taken = !shared.nicks.lock().unwrap().insert(nick.clone());
    if taken {
        println!("client {}: nick {:?} already in use", id, nick);
        let lines = [
            format!("username {} is already in use", nick),
            "Try again with a different username.".to_string(),
        ];
        send_errors(&mut writer, &lines).await;
        return;
    }

    // subscribe before the join goes out so this client sees its own join
    let mut receiver = shared.sender.subscribe();

    // tell the new client who is already here, taken after subscribing so no join is missed
    let mut users: Vec<String> = shared.nicks.lock().unwrap().iter().cloned().collect();
    users.sort();
    if !send_packet(&mut writer, &json!({"type": "users", "nicks": users})).await {
        shared.nicks.lock().unwrap().remove(&nick);
        return;
    }
    println!("*** {} ({}) has joined the chat", nick, ip);
    broadcast_message(&shared.sender, &json!({"type": "join", "nick": nick}));

    let mut limiter = RateLimit::new();
    let mut chunk = [0u8; 4096];

    // chat packets that arrived in the same read as the hello
    let mut notices = handle_packets(&mut buffer, &nick, &shared, &mut limiter);

    loop {
        // tell only this client about anything it did wrong
        if !notices.is_empty() {
            let lines = std::mem::take(&mut notices);
            if !send_errors(&mut writer, &lines).await {
                break;
            }
        }

        // wait for whichever happens first: data from this client or a packet for everyone
        tokio::select! {
            result = reader.read(&mut chunk) => {
                // 0 bytes means the client hung up, an error means the connection died
                let n = match result {
                    Ok(0) => break,
                    Err(e) => {
                        println!("client {}: connection lost ({})", id, e.kind());
                        break;
                    }
                    Ok(n) => n,
                };
                buffer.extend_from_slice(&chunk[..n]);
                notices = handle_packets(&mut buffer, &nick, &shared, &mut limiter);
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
                    let packet = delivery.packet;
                    // a client that won't take data gets dropped instead of hanging here
                    match timeout(WRITE_TIMEOUT, writer.write_all(&packet)).await {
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
            }
        }
    }

    // stop receiving before the leave goes out, then tell everyone else
    drop(receiver);
    shared.nicks.lock().unwrap().remove(&nick);
    println!("*** {} ({}) has left the chat", nick, ip);
    broadcast_message(&shared.sender, &json!({"type": "leave", "nick": nick}));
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

// handle every complete packet in the buffer, returns notices for the sender
fn handle_packets(
    buffer: &mut Vec<u8>,
    nick: &str,
    shared: &Shared,
    limiter: &mut RateLimit,
) -> Vec<String> {
    let mut notices = Vec::new();
    while let Some(message) = extract_packet(buffer) {
        let kind = message["type"].as_str().unwrap_or("");
        if kind != "chat" && kind != "private" {
            continue;
        }
        let text = message["message"].as_str().unwrap_or("");
        if text.chars().count() > MAX_MESSAGE_CHARS {
            notices.push(format!(
                "message too long, the limit is {} characters",
                MAX_MESSAGE_CHARS
            ));
            continue;
        }
        if !limiter.allow() {
            if !limiter.warned {
                limiter.warned = true;
                notices.push("slow down, messages are being dropped".to_string());
            }
            continue;
        }

        if kind == "chat" {
            println!("{}: {}", nick, text);
            broadcast_message(
                &shared.sender,
                &json!({"type": "chat", "nick": nick, "message": text}),
            );
            continue;
        }

        // private message: the recipient has to be in the chat right now
        let to = message["to"].as_str().unwrap_or("").trim();
        if !shared.nicks.lock().unwrap().contains(to) {
            notices.push(format!("no user named {} is in the chat", to));
            continue;
        }
        println!("{} -> {}: {}", nick, to, text);
        let payload = json!({"type": "private", "from": nick, "to": to, "message": text});
        if let Some(packet) = encode_packet(&payload) {
            let _ = shared.sender.send(Delivery {
                packet: Arc::new(packet),
                only: Some((nick.to_string(), to.to_string())),
            });
        }
    }
    notices
}

// send error lines to one client, false if the write failed or took too long
async fn send_errors<W: AsyncWrite + Unpin>(writer: &mut W, lines: &[String]) -> bool {
    for text in lines {
        if !send_packet(writer, &json!({"type": "error", "message": text})).await {
            return false;
        }
    }
    true
}

// send one packet to one client, false if the write failed or took too long
async fn send_packet<W: AsyncWrite + Unpin>(writer: &mut W, payload: &Value) -> bool {
    let Some(packet) = encode_packet(payload) else {
        return true;
    };
    match timeout(WRITE_TIMEOUT, writer.write_all(&packet)).await {
        Ok(Ok(())) => {}
        _ => return false,
    }
    let _ = writer.flush().await;
    true
}

// keep reading until one whole packet is in the buffer, None if the client hung up
async fn read_packet<R: AsyncRead + Unpin>(reader: &mut R, buffer: &mut Vec<u8>) -> Option<Value> {
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(message) = extract_packet(buffer) {
            return Some(message);
        }
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => return None,
            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
        }
    }
}

// encode once and hand it to every subscribed client
fn broadcast_message(sender: &Sender<Delivery>, payload: &Value) {
    if let Some(packet) = encode_packet(payload) {
        // an error only means nobody is subscribed right now
        let _ = sender.send(Delivery {
            packet: Arc::new(packet),
            only: None,
        });
    }
}

// 2 byte big endian length followed by utf-8 json, None if too big for 2 bytes
fn encode_packet(payload: &Value) -> Option<Vec<u8>> {
    let body = payload.to_string().into_bytes();
    let length = u16::try_from(body.len()).ok()?;
    let mut packet = length.to_be_bytes().to_vec();
    packet.extend_from_slice(&body);
    Some(packet)
}

// pull one complete packet off the front of the buffer, or None if not all here yet
fn extract_packet(buffer: &mut Vec<u8>) -> Option<Value> {
    if buffer.len() < 2 {
        return None;
    }
    let length = u16::from_be_bytes([buffer[0], buffer[1]]) as usize;
    if buffer.len() < 2 + length {
        return None;
    }
    let body: Vec<u8> = buffer.drain(..2 + length).skip(2).collect();
    // a bad packet becomes Null and gets ignored
    Some(serde_json::from_slice(&body).unwrap_or(Value::Null))
}
