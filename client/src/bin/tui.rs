use client::{
    ChatSender, Incoming, Input, Kind, Line as ChatLine, MAX_MESSAGE_CHARS, ask_password, connect,
    help_lines, parse_args, parse_input,
};
use ratatui::{
    DefaultTerminal, Frame,
    crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    layout::{Constraint, Layout, Margin, Position},
    style::{Color, Style, Stylize},
    text::{Line, Span},
    widgets::{
        Block, BorderType, List, ListItem, ListState, Paragraph, Scrollbar, ScrollbarOrientation,
        ScrollbarState,
    },
};
use std::collections::BTreeMap;
use std::sync::mpsc::Receiver;
use std::time::Duration;

// width of the users column, and the narrowest window that still shows it
const USERS_WIDTH: u16 = 22;
const MIN_WIDTH_FOR_USERS: u16 = 60;

// width of the rooms column, and the narrowest window that shows both columns
const ROOMS_WIDTH: u16 = 22;
const MIN_WIDTH_FOR_ROOMS: u16 = 90;

// which box Tab has moved to
#[derive(PartialEq, Clone, Copy)]
enum Focus {
    Input,
    Chat,
    Users,
    Rooms,
}

struct App {
    nick: String,
    focus: Focus,
    // highlighted row in the users column, you're row 0
    selected_user: usize,
    input: String,
    messages: Vec<ChatLine>,
    // the room you're in, empty on a server without rooms
    room: String,
    // everyone logged in and the room they're in, sorted by name
    // the room is empty on a server without rooms
    users: BTreeMap<String, String>,
    // every room and how many are in it, from the server
    rooms: Vec<(String, usize)>,
    // highlighted row in the rooms column
    selected_room: usize,
    // how many lines up from the newest message, 0 means following the latest
    scroll: usize,
    // whether the server says you're an admin, so /help shows the admin commands
    admin: bool,
    connected: bool,
}

impl App {
    // a line from this client, not the server, shown like a server notice
    fn notice(&mut self, text: &str) {
        self.add(ChatLine::notice(format!("*** {}", text)));
    }

    // users in the order they're drawn: you first, then everyone else
    fn user_rows(&self) -> Vec<String> {
        let mut rows = Vec::new();
        if self.users.contains_key(&self.nick) {
            rows.push(self.nick.clone());
        }
        rows.extend(self.users.keys().filter(|u| **u != self.nick).cloned());
        rows
    }

    // which side columns fit in this width, users first, rooms only on a server with rooms
    fn columns(&self, width: u16) -> (bool, bool) {
        let users_shown = width >= MIN_WIDTH_FOR_USERS;
        let rooms_shown = width >= MIN_WIDTH_FOR_ROOMS && !self.room.is_empty();
        (users_shown, rooms_shown)
    }

    // move focus forward or back, skipping columns that are hidden
    fn cycle_focus(&mut self, forward: bool, width: u16) {
        let (users_shown, rooms_shown) = self.columns(width);
        let mut order = vec![Focus::Input, Focus::Chat];
        if users_shown {
            order.push(Focus::Users);
        }
        if rooms_shown {
            order.push(Focus::Rooms);
        }
        let at = order.iter().position(|f| *f == self.focus).unwrap_or(0);
        let next = if forward {
            (at + 1) % order.len()
        } else {
            (at + order.len() - 1) % order.len()
        };
        self.focus = order[next];
    }

    // add a line, staying in place if you've scrolled up to read older messages
    fn add(&mut self, line: ChatLine) {
        // the rooms list keeps the users column up to date on a server with rooms,
        // joins and leaves do it on an older one
        match line.kind {
            Kind::Join => {
                self.users.insert(line.from.clone(), line.room.clone());
            }
            Kind::Leave => {
                self.users.remove(&line.from);
            }
            _ => {}
        }
        self.messages.push(line);
        if self.scroll > 0 {
            self.scroll += 1;
        }
    }
}

fn main() -> std::io::Result<()> {
    // nick, host and port, with defaults for anything left out
    let args = parse_args("tui");
    let nick = args.nick;

    // ask before the tui takes over the screen, twice when making a new account
    let password = match ask_password(args.invite.is_some()) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{}", e);
            std::process::exit(1);
        }
    };

    // connect and say hello, tls is used when a ca.pem is found
    // a server without passwords ignores the extra field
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
    let mut app = App {
        nick,
        focus: Focus::Input,
        selected_user: 0,
        input: String::new(),
        messages: Vec::new(),
        room: String::new(),
        users: BTreeMap::new(),
        rooms: Vec::new(),
        selected_room: 0,
        scroll: 0,
        admin: false,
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
                Incoming::Message(line) => app.add(line),
                Incoming::Users { names, admin } => {
                    app.users = names.into_iter().map(|n| (n, String::new())).collect();
                    app.admin = admin;
                    app.notice("type /help to see the commands");
                }
                // a newer server says which room you're in
                Incoming::Room { name, .. } => {
                    app.notice(&format!("you're in {}", name));
                    app.room = name;
                }
                // every room and who's in it, which rebuilds both side columns
                Incoming::Rooms(rooms) => {
                    app.users.clear();
                    app.rooms.clear();
                    for (room, members) in rooms {
                        app.rooms.push((room.clone(), members.len()));
                        for nick in members {
                            app.users.insert(nick, room.clone());
                        }
                    }
                }
                Incoming::Disconnected => {
                    app.notice("server disconnected");
                    app.users.clear();
                    app.rooms.clear();
                    app.connected = false;
                }
            }
        }

        terminal.draw(|frame| draw(frame, &mut app))?;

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

        // one page is the chat box height, less a line so you keep some context
        let size = terminal.size()?;
        let page = (size.height as usize).saturating_sub(8).max(1);

        // keys that work the same in every box
        match key.code {
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                return Ok("Ctrl+C pressed");
            }
            KeyCode::Tab => {
                app.cycle_focus(true, size.width);
                continue;
            }
            KeyCode::BackTab => {
                app.cycle_focus(false, size.width);
                continue;
            }
            KeyCode::PageUp => {
                app.scroll += page;
                continue;
            }
            KeyCode::PageDown => {
                app.scroll = app.scroll.saturating_sub(page);
                continue;
            }
            // esc backs out to the input box first, and quits from there
            KeyCode::Esc if app.focus != Focus::Input => {
                app.focus = Focus::Input;
                continue;
            }
            KeyCode::Esc => return Ok("Esc pressed"),
            // typing anywhere goes to the input box
            KeyCode::Char(c) => {
                app.focus = Focus::Input;
                app.input.push(c);
                continue;
            }
            _ => {}
        }

        // keys that depend on which box has focus
        match app.focus {
            Focus::Chat => match key.code {
                KeyCode::Up => app.scroll += 1,
                KeyCode::Down => app.scroll = app.scroll.saturating_sub(1),
                KeyCode::Home => app.scroll = usize::MAX,
                KeyCode::End => app.scroll = 0,
                _ => {}
            },
            Focus::Users => {
                let rows = app.user_rows();
                match key.code {
                    KeyCode::Up => app.selected_user = app.selected_user.saturating_sub(1),
                    KeyCode::Down => {
                        app.selected_user =
                            (app.selected_user + 1).min(rows.len().saturating_sub(1))
                    }
                    // start a private message to the highlighted user
                    KeyCode::Enter => {
                        if let Some(name) = rows.get(app.selected_user) {
                            app.input = format!("/m {} ", name);
                            app.focus = Focus::Input;
                        }
                    }
                    _ => {}
                }
            }
            Focus::Rooms => match key.code {
                KeyCode::Up => app.selected_room = app.selected_room.saturating_sub(1),
                KeyCode::Down => {
                    app.selected_room =
                        (app.selected_room + 1).min(app.rooms.len().saturating_sub(1))
                }
                // move to the highlighted room, the server answers with the new room
                KeyCode::Enter => {
                    if let Some((name, _)) = app.rooms.get(app.selected_room) {
                        let join = Input::Command {
                            name: "join".to_string(),
                            target: name.clone(),
                        };
                        if !app.connected {
                            app.notice("not connected");
                        } else if *name != app.room
                            && let Some(packet) = join.packet()
                        {
                            sender.send(packet);
                        }
                        app.focus = Focus::Input;
                    }
                }
                _ => {}
            },
            Focus::Input => match key.code {
                KeyCode::Backspace => {
                    app.input.pop();
                }
                KeyCode::Enter => {
                    let input = parse_input(&app.input);
                    // over the limit: keep the text so it can be trimmed instead of lost
                    if input.message_chars() > MAX_MESSAGE_CHARS {
                        app.notice(&format!(
                            "message too long, the limit is {} characters",
                            MAX_MESSAGE_CHARS
                        ));
                        continue;
                    }
                    app.input.clear();
                    // sending something jumps back to the newest messages
                    app.scroll = 0;
                    match &input {
                        Input::Quit => return Ok("/q typed"),
                        Input::Usage(help) => app.notice(help),
                        Input::Help => {
                            for line in help_lines(app.admin, true) {
                                app.add(ChatLine::notice(line));
                            }
                        }
                        Input::Ignore => {}
                        Input::Chat(_) | Input::Private { .. } | Input::Command { .. } => {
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
            },
        }
    }
}

fn draw(frame: &mut Frame, app: &mut App) {
    let [main_area, input_area, help_area] = Layout::vertical([
        Constraint::Min(5),
        Constraint::Length(3),
        Constraint::Length(1),
    ])
    .areas(frame.area());

    // users on the left and rooms on the right when there's room, chat takes the rest
    let (users_shown, rooms_shown) = app.columns(main_area.width);
    let [users_area, chat_area, rooms_area] = Layout::horizontal([
        Constraint::Length(if users_shown { USERS_WIDTH } else { 0 }),
        Constraint::Min(20),
        Constraint::Length(if rooms_shown { ROOMS_WIDTH } else { 0 }),
    ])
    .areas(main_area);
    if users_shown {
        draw_users(frame, app, users_area);
    }
    draw_chat(frame, app, chat_area);
    if rooms_shown {
        draw_rooms(frame, app, rooms_area);
    }

    // username with a character count, yellow near the limit and red over it
    let used = parse_input(&app.input).message_chars();
    let count_style = if used > MAX_MESSAGE_CHARS {
        Style::new().fg(Color::Red)
    } else if used * 10 >= MAX_MESSAGE_CHARS * 9 {
        Style::new().fg(Color::Yellow)
    } else {
        Style::new()
    };
    let input_title = Line::from(vec![
        Span::raw(format!(" {} ", app.nick)),
        Span::raw(if app.room.is_empty() {
            String::new()
        } else {
            format!("in {} ", app.room)
        }),
        Span::styled(format!("({}/{})", used, MAX_MESSAGE_CHARS), count_style),
        Span::raw(" "),
    ]);
    let input_block = rounded(input_title, app.focus == Focus::Input);
    let input = Paragraph::new(app.input.as_str()).block(input_block);
    frame.render_widget(input, input_area);

    // the blinking cursor only shows while typing
    if app.focus == Focus::Input {
        let x = input_area.x + 1 + app.input.chars().count() as u16;
        frame.set_cursor_position(Position::new(
            x.min(input_area.right().saturating_sub(2)),
            input_area.y + 1,
        ));
    }

    // help for whichever box has focus
    let help = match app.focus {
        Focus::Input => {
            " Enter: send  /m username text: private  /join #room  /help  Tab: switch box  Esc: quit"
        }
        Focus::Chat => {
            " ↑/↓ PgUp/PgDn: scroll  Home/End: oldest/newest  Tab: switch box  Esc: back"
        }
        Focus::Users => " ↑/↓: pick  Enter: private message  Tab: switch box  Esc: back",
        Focus::Rooms => " ↑/↓: pick  Enter: move to room  Tab: switch box  Esc: back",
    };
    frame.render_widget(Line::from(help).dark_gray(), help_area);
}

// everyone logged in with their room indented below, you first in cyan with a dot
fn draw_users(frame: &mut Frame, app: &mut App, area: ratatui::layout::Rect) {
    let rows = app.user_rows();
    app.selected_user = app.selected_user.min(rows.len().saturating_sub(1));
    let items: Vec<ListItem> = rows
        .iter()
        .map(|user| {
            let name = if *user == app.nick {
                Line::styled(format!("● {}", user), Style::new().fg(Color::Cyan))
            } else {
                Line::raw(format!("  {}", user))
            };
            // one item per user so the highlight covers the name and room together
            let room = app.users.get(user).map(String::as_str).unwrap_or("");
            if room.is_empty() {
                ListItem::new(name)
            } else {
                let room_line = Line::styled(format!("    {}", room), Style::new().dark_gray());
                ListItem::new(vec![name, room_line])
            }
        })
        .collect();

    let focused = app.focus == Focus::Users;
    let title = format!(" Users ({}) ", app.users.len());
    let list = List::new(items)
        .block(rounded(title, focused))
        .highlight_style(Style::new().reversed());

    // only highlight a row while the users box has focus
    let mut state = ListState::default();
    if focused && !rows.is_empty() {
        state.select(Some(app.selected_user));
    }
    frame.render_stateful_widget(list, area, &mut state);
}

// every room with how many are in it, yours in cyan with a dot
fn draw_rooms(frame: &mut Frame, app: &mut App, area: ratatui::layout::Rect) {
    app.selected_room = app.selected_room.min(app.rooms.len().saturating_sub(1));
    let items: Vec<ListItem> = app
        .rooms
        .iter()
        .map(|(name, count)| {
            if *name == app.room {
                ListItem::new(format!("● {} ({})", name, count)).style(Style::new().fg(Color::Cyan))
            } else {
                ListItem::new(format!("  {} ({})", name, count))
            }
        })
        .collect();

    let focused = app.focus == Focus::Rooms;
    let title = format!(" Rooms ({}) ", app.rooms.len());
    let list = List::new(items)
        .block(rounded(title, focused))
        .highlight_style(Style::new().reversed());

    // only highlight a row while the rooms box has focus
    let mut state = ListState::default();
    if focused && !app.rooms.is_empty() {
        state.select(Some(app.selected_room));
    }
    frame.render_stateful_widget(list, area, &mut state);
}

fn draw_chat(frame: &mut Frame, app: &mut App, area: ratatui::layout::Rect) {
    // how many messages fit, and how far up it's possible to scroll
    let rows = area.height.saturating_sub(2) as usize;
    let max_scroll = app.messages.len().saturating_sub(rows);
    app.scroll = app.scroll.min(max_scroll);

    let end = app.messages.len() - app.scroll;
    let start = end.saturating_sub(rows);
    let items: Vec<ListItem> = app.messages[start..end]
        .iter()
        .map(|m| ListItem::new(chat_line(m, &app.nick)))
        .collect();

    let title = if app.scroll > 0 {
        format!(" Chat ↑ {} newer below, End to jump back ", app.scroll)
    } else {
        " Chat ".to_string()
    };
    let block = rounded(title, app.focus == Focus::Chat);
    frame.render_widget(List::new(items).block(block), area);

    // scrollbar on the right edge once there's more than fits
    if max_scroll > 0 {
        let mut state = ScrollbarState::new(max_scroll).position(max_scroll - app.scroll);
        frame.render_stateful_widget(
            Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .begin_symbol(None)
                .end_symbol(None),
            area.inner(Margin {
                vertical: 1,
                horizontal: 0,
            }),
            &mut state,
        );
    }
}

// your name is cyan everywhere, the rest is white in chat and magenta in private
fn chat_line<'a>(m: &'a ChatLine, me: &str) -> Line<'a> {
    let white = Style::new();
    let private = Style::new().fg(Color::Magenta);
    match m.kind {
        Kind::Notice | Kind::Join | Kind::Leave | Kind::Enter | Kind::Exit => {
            Line::styled(m.text.as_str(), Style::new().fg(Color::Yellow))
        }
        Kind::Chat => Line::from(vec![
            Span::styled(m.from.as_str(), name_style(&m.from, me, white)),
            Span::styled(format!(": {}", m.body), white),
        ]),
        Kind::Private => Line::from(vec![
            Span::styled(m.from.as_str(), name_style(&m.from, me, private)),
            Span::styled(" -> ", private),
            Span::styled(m.to.as_str(), name_style(&m.to, me, private)),
            Span::styled(format!(": {}", m.body), private),
        ]),
    }
}

// a box with rounded corners and a title, cyan when it has focus
fn rounded<'a>(title: impl Into<Line<'a>>, focused: bool) -> Block<'a> {
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .title(title);
    if focused {
        block.border_style(Style::new().fg(Color::Cyan))
    } else {
        block
    }
}

// your name is always cyan, anyone else's name matches the rest of the line
fn name_style(name: &str, me: &str, others: Style) -> Style {
    if name == me {
        Style::new().fg(Color::Cyan)
    } else {
        others
    }
}
