use serde_json::{Value, json};
use std::collections::HashSet;
use std::env;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::OwnedReadHalf;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast::{self, Sender, error::RecvError};
use tokio::time::timeout;

// how long a new connection gets to send a hello
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);

// how many packets a client can fall behind before it gets dropped
const CHANNEL_SIZE: usize = 100;

// every encoded packet goes out to all joined clients through this channel
type Packet = Arc<Vec<u8>>;

// nicks currently in the chat, so two clients can't share one
type Nicks = Arc<Mutex<HashSet<String>>>;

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
    let password = Arc::new(password);
    if password.is_some() {
        println!("password required");
    }

    // make listener socket, bind to port and start listening
    let listener = TcpListener::bind(("0.0.0.0", port))
        .await
        .expect("bind failed");
    println!("waiting for connection");

    // one channel for the whole server, each joined client subscribes to it
    let (sender, _) = broadcast::channel::<Packet>(CHANNEL_SIZE);
    let nicks: Nicks = Arc::new(Mutex::new(HashSet::new()));
    let mut next_id: u64 = 0;

    loop {
        let (stream, addr) = match listener.accept().await {
            Ok(s) => s,
            Err(_) => continue,
        };
        let id = next_id;
        next_id += 1;
        println!("{}: connected", addr);

        // a task is like a thread but cheap, thousands of idle clients cost very little
        let sender = sender.clone();
        let password = Arc::clone(&password);
        let nicks = Arc::clone(&nicks);
        tokio::spawn(handle_client(id, stream, sender, password, nicks));
    }
}

async fn handle_client(
    id: u64,
    stream: TcpStream,
    sender: Sender<Packet>,
    password: Arc<Option<String>>,
    nicks: Nicks,
) {
    // separate halves so this task can read and write at the same time
    let (mut reader, mut writer) = stream.into_split();
    let mut buffer: Vec<u8> = Vec::new();

    // the first packet has to be a hello, and it has to show up in time
    let hello = match timeout(HELLO_TIMEOUT, read_packet(&mut reader, &mut buffer)).await {
        Ok(Some(message)) if message["type"] == "hello" => message,
        _ => {
            println!("client {}: disconnected without joining", id);
            return;
        }
    };
    let nick = hello["nick"].as_str().unwrap_or("").to_string();

    // wrong password: tell this client why, then hang up without a join
    if let Some(expected) = password.as_ref()
        && hello["password"].as_str() != Some(expected.as_str())
    {
        println!("client {}: wrong password as {:?}", id, nick);
        let error = json!({"type": "error", "message": "wrong password"});
        if let Some(packet) = encode_packet(&error) {
            let _ = writer.write_all(&packet).await;
        }
        return;
    }

    // claim the nick, insert returns false if someone already has it
    let taken = !nicks.lock().unwrap().insert(nick.clone());
    if taken {
        println!("client {}: nick {:?} already in use", id, nick);
        let lines = [
            format!("username {} is already in use", nick),
            "Try again with a different username.".to_string(),
        ];
        for text in lines {
            if let Some(packet) = encode_packet(&json!({"type": "error", "message": text})) {
                let _ = writer.write_all(&packet).await;
            }
        }
        return;
    }

    // subscribe before the join goes out so this client sees its own join
    let mut receiver = sender.subscribe();
    println!("*** {} has joined the chat", nick);
    broadcast_message(&sender, &json!({"type": "join", "nick": nick}));

    // chat packets that arrived in the same read as the hello
    handle_packets(&mut buffer, &nick, &sender);

    let mut chunk = [0u8; 4096];
    loop {
        // wait for whichever happens first: data from this client or a packet for everyone
        tokio::select! {
            result = reader.read(&mut chunk) => {
                // 0 bytes or an error (like a connection reset) means the client is gone
                let n = match result {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                buffer.extend_from_slice(&chunk[..n]);
                handle_packets(&mut buffer, &nick, &sender);
            }
            result = receiver.recv() => match result {
                Ok(packet) => {
                    if writer.write_all(&packet).await.is_err() {
                        break;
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
    nicks.lock().unwrap().remove(&nick);
    println!("*** {} has left the chat", nick);
    broadcast_message(&sender, &json!({"type": "leave", "nick": nick}));
}

// keep reading until one whole packet is in the buffer, None if the client hung up
async fn read_packet(reader: &mut OwnedReadHalf, buffer: &mut Vec<u8>) -> Option<Value> {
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

// rebroadcast every complete chat packet in the buffer
fn handle_packets(buffer: &mut Vec<u8>, nick: &str, sender: &Sender<Packet>) {
    while let Some(message) = extract_packet(buffer) {
        if message["type"] == "chat" {
            let text = message["message"].as_str().unwrap_or("");
            println!("{}: {}", nick, text);
            broadcast_message(
                sender,
                &json!({"type": "chat", "nick": nick, "message": text}),
            );
        }
    }
}

// encode once and hand it to every subscribed client
fn broadcast_message(sender: &Sender<Packet>, payload: &Value) {
    if let Some(packet) = encode_packet(payload) {
        // an error only means nobody is subscribed right now
        let _ = sender.send(Arc::new(packet));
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