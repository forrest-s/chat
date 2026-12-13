use client::{
    ChatSender, Incoming, Input, Kind, Line as ChatLine, connect, parse_args, parse_input,
};
use ratatui::{
    DefaultTerminal, Frame,
    crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    layout::{Constraint, Layout, Position},
    style::{Color, Style, Stylize},
    text::{Line, Span},
    widgets::{Block, List, ListItem, Paragraph},
};
use std::sync::mpsc::Receiver;
use std::time::Duration;

struct App {
    nick: String,
    input: String,
    messages: Vec<ChatLine>,
    connected: bool,
}

impl App {
    // a line from this client, not the server, shown like a server notice
    fn notice(&mut self, text: &str) {
        self.messages.push(ChatLine::notice(format!("*** {}", text)));
    }
}

fn main() -> std::io::Result<()> {
    // nick, host and port, with defaults for anything left out
    let args = parse_args("tui");
    let nick = args.nick;

    // ask before the tui takes over the screen, just press enter if the server has no password
    let password = rpassword::prompt_password("password (enter for none): ")?;

    // connect and say hello, tls is used when a ca.pem is found
    // a server without passwords ignores the extra field
    let connection = match connect(&args.host, args.port, &nick, &password) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("could not connect: {}", e);
            std::process::exit(1);
        }
    };
    let mut app = App {
        nick,
        input: String::new(),
        messages: Vec::new(),
        connected: true,
    };
    if connection.encrypted {
        app.notice("encrypted connection");
    } else {
        app.notice("not encrypted, no ca.pem found");
    }

    let terminal = ratatui::init();
    let result = run(terminal, app, &connection.sender, &connection.incoming);
    ratatui::restore();

    // the tui screen is gone now, so say why it closed in the normal terminal
    let reason = result?;
    println!("left chat: {}", reason);
    Ok(())
}

fn run(
    mut terminal: DefaultTerminal,
    mut app: App,
    sender: &ChatSender,
    incoming: &Receiver<Incoming>,
) -> std::io::Result<&'static str> {
    loop {
        // move anything the server sent onto the screen
        while let Ok(item) = incoming.try_recv() {
            match item {
                Incoming::Message(line) => app.messages.push(line),
                Incoming::Disconnected => {
                    app.notice("server disconnected");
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
            KeyCode::Esc => return Ok("Esc pressed"),
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                return Ok("Ctrl+C pressed");
            }
            KeyCode::Char(c) => app.input.push(c),
            KeyCode::Backspace => {
                app.input.pop();
            }
            KeyCode::Enter => {
                let input = parse_input(&app.input);
                app.input.clear();
                match &input {
                    Input::Quit => return Ok("/q typed"),
                    Input::Usage(help) => app.notice(help),
                    Input::Ignore => {}
                    Input::Chat(_) | Input::Private { .. } => {
                        if !app.connected {
                            app.notice("not connected, message not sent");
                        } else if let Some(packet) = input.packet()
                            && !sender.send(packet)
                        {
                            app.notice("message too long, not sent");
                        }
                    }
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
            // your name is cyan everywhere, the rest is white in chat and magenta in private
            let white = Style::new();
            let private = Style::new().fg(Color::Magenta);
            let line = match m.kind {
                Kind::Notice => Line::styled(m.text.as_str(), Style::new().fg(Color::Yellow)),
                Kind::Chat => Line::from(vec![
                    Span::styled(m.from.as_str(), name_style(&m.from, &app.nick, white)),
                    Span::styled(format!(": {}", m.body), white),
                ]),
                Kind::Private => Line::from(vec![
                    Span::styled(m.from.as_str(), name_style(&m.from, &app.nick, private)),
                    Span::styled(" -> ", private),
                    Span::styled(m.to.as_str(), name_style(&m.to, &app.nick, private)),
                    Span::styled(format!(": {}", m.body), private),
                ]),
            };
            ListItem::new(line)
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

    let help = Line::from(" Enter: send   /m username text: private   /q or Esc: quit").dark_gray();
    frame.render_widget(help, help_area);
}

// your name is always cyan, anyone else's name matches the rest of the line
fn name_style(name: &str, me: &str, others: Style) -> Style {
    if name == me {
        Style::new().fg(Color::Cyan)
    } else {
        others
    }
}