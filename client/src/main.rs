use client::{encode_packet, format_message, get_next_packet};
use serde_json::{json, Value};
use std::env;
use std::io::{self, BufRead, Write};
use std::net::TcpStream;
use std::thread;

fn main() {
    // nick, host and port are required
    let args: Vec<String> = env::args().collect();
    if args.len() != 4 {
        eprintln!("usage: chat_client nick host port");
        std::process::exit(1);
    }
    let nick = args[1].clone();
    let host = &args[2];
    let port: u16 = args[3].parse().expect("port must be a number");

    // ask for the password without showing it on screen
    let password = rpassword::prompt_password("password: ").expect("could not read password");

    // connect and say hello with the password
    let mut stream = TcpStream::connect((host.as_str(), port)).expect("connect failed");
    send_packet(
        &mut stream,
        &json!({"type": "hello", "nick": nick, "password": password}),
    );

    // receiver thread gets its own handle to the socket
    let reader = stream.try_clone().expect("clone failed");
    let prompt = format!("{}> ", nick);
    let receiver_prompt = prompt.clone();
    thread::spawn(move || receiver(reader, receiver_prompt));

    // main thread reads input and sends chat messages
    print_prompt(&prompt);
    for line in io::stdin().lock().lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => break,
        };
        let line = line.trim_end();
        // erase the line you just typed, the server's copy replaces it
        print!("\x1b[1A\r\x1b[K");
        if line.starts_with('/') {
            if line == "/q" {
                break;
            }
            // other / commands are skipped like in the python client
        } else if !line.is_empty() {
            send_packet(&mut stream, &json!({"type": "chat", "message": line}));
        }
        print_prompt(&prompt);
    }

    // returning from main ends the program, receiver thread included
}

// print every packet from the server until it hangs up
fn receiver(mut stream: TcpStream, prompt: String) {
    let mut buffer: Vec<u8> = Vec::new();
    loop {
        let message = match get_next_packet(&mut stream, &mut buffer) {
            Some(m) => m,
            None => {
                print_message("*** server disconnected", &prompt);
                return;
            }
        };
        if let Some(line) = format_message(&message) {
            print_message(&line, &prompt);
        }
    }
}

// 2 byte big endian length followed by utf-8 json, too big messages are dropped
fn send_packet(stream: &mut TcpStream, payload: &Value) {
    let packet = match encode_packet(payload) {
        Some(p) => p,
        None => {
            println!("*** message too long, not sent");
            return;
        }
    };
    let _ = stream.write_all(&packet);
}

// print a message on its own line, then put the prompt back
fn print_message(text: &str, prompt: &str) {
    // \r returns to the start of the line, \x1b[K clears it
    print!("\r\x1b[K{}\n", text);
    print_prompt(prompt);
}

fn print_prompt(prompt: &str) {
    print!("{}", prompt);
    let _ = io::stdout().flush();
}
