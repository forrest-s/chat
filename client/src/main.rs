use client::{Incoming, Input, ask_password, connect, help_lines, parse_args, parse_input};
use std::io::{self, BufRead, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::thread;

fn main() {
    // nick, host and port, with defaults for anything left out
    let args = parse_args("client");
    let nick = args.nick;

    // ask for the password without showing it on screen
    // a new account asks for the password twice
    let password = match ask_password(args.invite.is_some()) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{}", e);
            std::process::exit(1);
        }
    };

    // connect and say hello, tls is used when a ca.pem is found
    let connection = match connect(
        &args.host,
        args.port,
        &nick,
        &password,
        args.invite.as_deref(),
    ) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("could not connect: {}", e);
            std::process::exit(1);
        }
    };
    if connection.encrypted {
        println!("*** encrypted connection");
    } else {
        println!("*** not encrypted, no ca.pem found");
    }

    // receiver thread prints whatever the network side passes along
    let prompt = format!("{}> ", nick);
    let receiver_prompt = prompt.clone();
    let sender = connection.sender;
    let incoming = connection.incoming;
    // the receiver learns whether you're an admin, /help reads it here
    let admin = Arc::new(AtomicBool::new(false));
    let receiver_admin = Arc::clone(&admin);
    thread::spawn(move || receiver(incoming, receiver_prompt, receiver_admin));

    // main thread reads input and sends chat messages
    print_prompt(&prompt);
    for line in io::stdin().lock().lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => break,
        };
        // erase the line you just typed, the server's copy replaces it
        print!("\x1b[1A\r\x1b[K");
        let input = parse_input(&line);
        match &input {
            Input::Quit => break,
            Input::Usage(help) => println!("*** {}", help),
            Input::Help => {
                for line in help_lines(admin.load(Ordering::Relaxed), false) {
                    println!("{}", line);
                }
            }
            Input::Ignore => {}
            Input::Chat(_) | Input::Private { .. } | Input::Command { .. } => {
                if let Some(packet) = input.packet()
                    && !sender.send(packet)
                {
                    println!("*** message too long, not sent");
                }
            }
        }
        print_prompt(&prompt);
    }

    // returning from main ends the program, receiver thread included
}

// print every line from the server until it hangs up
fn receiver(incoming: Receiver<Incoming>, prompt: String, admin: Arc<AtomicBool>) {
    while let Ok(item) = incoming.recv() {
        match item {
            Incoming::Message(line) => print_message(&line.text, &prompt),
            Incoming::Users {
                names,
                admin: is_admin,
            } => {
                admin.store(is_admin, Ordering::Relaxed);
                print_message(&format!("*** in the chat: {}", names.join(", ")), &prompt);
                print_message("*** type /help to see the commands", &prompt);
            }
            Incoming::Room { name, members } => {
                print_message(&format!("*** in {}: {}", name, members.join(", ")), &prompt);
            }
            // the tui shows these in a column, here /rooms lists them on request
            Incoming::Rooms(_) => {}
            Incoming::Disconnected => {
                print_message("*** server disconnected", &prompt);
                return;
            }
        }
    }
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
