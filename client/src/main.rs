use client::{Incoming, Input, connect, parse_args, parse_input};
use std::io::{self, BufRead, Write};
use std::sync::mpsc::Receiver;
use std::thread;

fn main() {
    // nick, host and port, with defaults for anything left out
    let args = parse_args("client");
    let nick = args.nick;

    // ask for the password without showing it on screen
    let password = rpassword::prompt_password("password (enter for none): ")
        .expect("could not read password");

    // connect and say hello, tls is used when a ca.pem is found
    let connection = match connect(&args.host, args.port, &nick, &password) {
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
    thread::spawn(move || receiver(incoming, receiver_prompt));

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
            Input::Ignore => {}
            Input::Chat(_) | Input::Private { .. } => {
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
fn receiver(incoming: Receiver<Incoming>, prompt: String) {
    while let Ok(item) = incoming.recv() {
        match item {
            Incoming::Message(line) => print_message(&line.text, &prompt),
            Incoming::Users(users) => {
                print_message(&format!("*** in the chat: {}", users.join(", ")), &prompt)
            }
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
