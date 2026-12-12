use client::{ChatSender, Incoming, connect};
use ratatui::{
    DefaultTerminal, Frame,
    crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    layout::{Constraint, Layout, Position},
    style::{Color, Style, Stylize},
    text::Line,
    widgets::{Block, List, ListItem, Paragraph},
};
use serde_json::json;
use std::env;
use std::sync::mpsc::Receiver;
use std::time::Duration;

struct App {
    nick: String,
    input: String,
    messages: Vec<String>,
    connected: bool,
}

fn main() -> std::io::Result<()> {
    // nick, host and port are required
    let args: Vec<String> = env::args().collect();
    if args.len() != 4 {
        eprintln!("usage: tui nick host port");
        std::process::exit(1);
    }
    let nick = args[1].clone();
    let host = &args[2];
    let port: u16 = args[3].parse().expect("port must be a number");

    // ask before the tui takes over the screen, just press enter if the server has no password
    let password = rpassword::prompt_password("password (enter for none): ")?;

    // connect and say hello, tls is used when a ca.pem is found
    // a server without passwords ignores the extra field
    let connection = match connect(host, port, &nick, &password) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("could not connect: {}", e);
            std::process::exit(1);
        }
    };
    let first_line = if connection.encrypted {
        "*** encrypted connection"
    } else {
        "*** not encrypted, no ca.pem found"
    };

    let app = App {
        nick,
        input: String::new(),
        messages: vec![first_line.to_string()],
        connected: true,
    };

    let terminal = ratatui::init();
    let result = run(terminal, app, &connection.sender, &connection.incoming);
    ratatui::restore();
    result
}

fn run(
    mut terminal: DefaultTerminal,
    mut app: App,
    sender: &ChatSender,
    incoming: &Receiver<Incoming>,
) -> std::io::Result<()> {
    loop {
        // move anything the server sent onto the screen
        while let Ok(item) = incoming.try_recv() {
            match item {
                Incoming::Message(line) => app.messages.push(line),
                Incoming::Disconnected => {
                    app.messages.push("*** server disconnected".to_string());
                    app.connected = false;
                }
            }
        }

        terminal.draw(|frame| draw(frame, &app))?;

        // wait a little for a key so new messages still show up while you're idle
        if !event::poll(Duration::from_millis(50))? {
            continue;
        }
        let Event::Key(key) = event::read()? else {
            continue;
        };
        // windows also sends key releases, only handle presses
        if key.kind != KeyEventKind::Press {
            continue;
        }

        match key.code {
            KeyCode::Esc => return Ok(()),
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => return Ok(()),
            KeyCode::Char(c) => app.input.push(c),
            KeyCode::Backspace => {
                app.input.pop();
            }
            KeyCode::Enter => {
                let line = app.input.trim().to_string();
                app.input.clear();
                if line == "/q" {
                    return Ok(());
                } else if line.starts_with('/') || line.is_empty() {
                    // other / commands are skipped like in the python client
                } else if !app.connected {
                    app.messages.push("*** not connected, message not sent".to_string());
                } else if !sender.send(json!({"type": "chat", "message": line})) {
                    app.messages.push("*** message too long, not sent".to_string());
                }
            }
            _ => {}
        }
    }
}

fn draw(frame: &mut Frame, app: &App) {
    let [chat_area, input_area, help_area] = Layout::vertical([
        Constraint::Min(3),
        Constraint::Length(3),
        Constraint::Length(1),
    ])
        .areas(frame.area());

    // only the newest messages that fit inside the box
    let rows = chat_area.height.saturating_sub(2) as usize;
    let start = app.messages.len().saturating_sub(rows);
    let items: Vec<ListItem> = app.messages[start..]
        .iter()
        .map(|m| {
            // server notices in yellow, your own messages in cyan
            let style = if m.starts_with("***") {
                Style::new().fg(Color::Yellow)
            } else if m.starts_with(&format!("{}: ", app.nick)) {
                Style::new().fg(Color::Cyan)
            } else {
                Style::new()
            };
            ListItem::new(m.as_str()).style(style)
        })
        .collect();
    frame.render_widget(List::new(items).block(Block::bordered().title(" Chat ")), chat_area);

    let input = Paragraph::new(app.input.as_str())
        .block(Block::bordered().title(format!(" {} ", app.nick)));
    frame.render_widget(input, input_area);

    // put the blinking cursor at the end of what you've typed
    let x = input_area.x + 1 + app.input.chars().count() as u16;
    frame.set_cursor_position(Position::new(
        x.min(input_area.right().saturating_sub(2)),
        input_area.y + 1,
    ));

    let help = Line::from(" Enter: send   /q or Esc: quit").dark_gray();
    frame.render_widget(help, help_area);
}
