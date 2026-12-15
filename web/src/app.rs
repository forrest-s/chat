// the login screen and the chat screen, laid out like the tui:
// users on the left, chat in the middle, rooms on the right, typing at the bottom
// on a phone the side columns slide in from buttons at the top
use crate::net::{Login, Net, invite_from_link};
use crate::state::{Chat, Status};
use chat_core::{
    Input, Kind, Line, MAX_MESSAGE_CHARS, MIN_PASSWORD_CHARS, help_lines, parse_input,
};
use leptos::ev::SubmitEvent;
use leptos::html;
use leptos::prelude::*;
use serde_json::json;

const THEME_KEY: &str = "mim_theme";

#[component]
pub fn App() -> impl IntoView {
    let chat = Chat::new();
    let net = Net::new(chat);
    provide_context(chat);
    provide_context(net);
    provide_context(Theme::load());

    // log back in after a page reload, with what this tab saved
    net.resume();

    let logged_in = move || matches!(chat.status.get(), Status::Online | Status::Reconnecting);
    view! {
        <Show when=logged_in fallback=|| view! { <LoginScreen /> }>
            <ChatScreen />
        </Show>
    }
}

// dark by default, light when picked, remembered on this device
#[derive(Clone, Copy)]
struct Theme {
    light: RwSignal<bool>,
}

impl Theme {
    fn load() -> Self {
        let saved = window()
            .local_storage()
            .ok()
            .flatten()
            .and_then(|storage| storage.get_item(THEME_KEY).ok().flatten());
        let light = RwSignal::new(saved.as_deref() == Some("light"));
        Effect::new(move |_| {
            let name = if light.get() { "light" } else { "dark" };
            if let Some(root) = document().document_element() {
                let _ = root.set_attribute("data-theme", name);
            }
            if let Ok(Some(storage)) = window().local_storage() {
                let _ = storage.set_item(THEME_KEY, name);
            }
        });
        Theme { light }
    }
}

#[component]
fn ThemeButton() -> impl IntoView {
    let theme = expect_context::<Theme>();
    view! {
        <button
            type="button"
            class="key theme"
            title="switch between dark and light"
            aria-label="switch between dark and light"
            on:click=move |_| theme.light.update(|light| *light = !*light)
        >
            // the word on wider screens, a half circle where space is short
            <span class="long">
                {move || if theme.light.get() { "[ dark ]" } else { "[ light ]" }}
            </span>
            <span class="short">"[◐]"</span>
        </button>
    }
}

#[component]
fn LoginScreen() -> impl IntoView {
    let chat = expect_context::<Chat>();
    let net = expect_context::<Net>();

    let nick = RwSignal::new(String::new());
    let password = RwSignal::new(String::new());
    let password_again = RwSignal::new(String::new());
    // an invite link opens straight into signing up
    let invite = RwSignal::new(invite_from_link().unwrap_or_default());
    let signing_up = RwSignal::new(!invite.get_untracked().is_empty());
    let busy = move || chat.status.get() == Status::Connecting;

    let submit = move |ev: SubmitEvent| {
        ev.prevent_default();
        let name = nick.get_untracked().trim().to_string();
        let secret = password.get_untracked();
        if name.is_empty() || secret.is_empty() {
            chat.login_errors
                .set(vec!["type a username and password".to_string()]);
            return;
        }
        if !signing_up.get_untracked() {
            net.log_in(Login::Account {
                nick: name,
                password: secret,
            });
            return;
        }
        // the same checks the terminal clients make, so a typo doesn't use up the invite
        let code = invite.get_untracked().trim().to_string();
        let problem = if code.is_empty() {
            Some("an invite code is needed to sign up".to_string())
        } else if secret.chars().count() < MIN_PASSWORD_CHARS {
            Some(format!(
                "passwords need at least {} characters",
                MIN_PASSWORD_CHARS
            ))
        } else if secret != password_again.get_untracked() {
            Some("the passwords didn't match".to_string())
        } else {
            None
        };
        match problem {
            Some(problem) => chat.login_errors.set(vec![problem]),
            None => net.log_in(Login::Register {
                nick: name,
                password: secret,
                invite: code,
            }),
        }
    };

    view! {
        <main class="login">
            <section class="box login-box">
                <h1 class="box-title">" MIM "</h1>
                <p class="tagline">"Modest Instant Messenger"</p>
                <form on:submit=submit>
                    <label>
                        "username"
                        <input
                            type="text"
                            autocomplete="username"
                            autocapitalize="none"
                            spellcheck="false"
                            maxlength="32"
                            prop:value=nick
                            on:input=move |ev| nick.set(event_target_value(&ev))
                        />
                    </label>
                    <label>
                        {move || if signing_up.get() { "choose a password" } else { "password" }}
                        <input
                            type="password"
                            autocomplete=move || {
                                if signing_up.get() { "new-password" } else { "current-password" }
                            }
                            prop:value=password
                            on:input=move |ev| password.set(event_target_value(&ev))
                        />
                    </label>
                    <Show when=move || signing_up.get()>
                        <label>
                            "same password again"
                            <input
                                type="password"
                                autocomplete="new-password"
                                prop:value=password_again
                                on:input=move |ev| password_again.set(event_target_value(&ev))
                            />
                        </label>
                        <label>
                            "invite code"
                            <input
                                type="text"
                                autocapitalize="none"
                                spellcheck="false"
                                placeholder="abcd-efgh-jkmn"
                                prop:value=invite
                                on:input=move |ev| invite.set(event_target_value(&ev))
                            />
                        </label>
                    </Show>
                    <button type="submit" class="key primary" disabled=busy>
                        {move || if signing_up.get() { "[ sign up ]" } else { "[ log in ]" }}
                    </button>
                </form>

                <div class="or">"or"</div>
                <button
                    type="button"
                    class="key primary"
                    disabled=busy
                    on:click=move |_| net.log_in(Login::Guest { prefer: None })
                >
                    "[ join as guest ]"
                </button>
                <button
                    type="button"
                    class="link"
                    on:click=move |_| {
                        signing_up.update(|on| *on = !*on);
                        chat.login_errors.set(Vec::new());
                    }
                >
                    {move || {
                        if signing_up.get() { "I already have an account" } else { "I have an invite code" }
                    }}
                </button>

                <div class="messages" aria-live="polite">
                    <Show when=busy>
                        <p class="notice">"*** connecting..."</p>
                    </Show>
                    <For
                        each=move || chat.login_errors.get()
                        key=|error| error.clone()
                        children=|error| view! { <p class="notice">"*** "{error}</p> }
                    />
                </div>
            </section>
            <ThemeButton />
        </main>
    }
}

#[component]
fn ChatScreen() -> impl IntoView {
    let chat = expect_context::<Chat>();
    let net = expect_context::<Net>();

    let input = RwSignal::new(String::new());
    let input_ref = NodeRef::<html::Input>::new();
    let lines_ref = NodeRef::<html::Div>::new();
    // which side column is slid in, on a phone
    let users_open = RwSignal::new(false);
    let rooms_open = RwSignal::new(false);
    // follow new lines unless you've scrolled up to read older ones
    let stick = StoredValue::new(true);

    let close_drawers = move || {
        users_open.set(false);
        rooms_open.set(false);
    };
    let focus_input = move || {
        if let Some(field) = input_ref.get_untracked() {
            let _ = field.focus();
        }
    };

    // scroll to the newest line after each new one, when following
    Effect::new(move |_| {
        chat.lines.track();
        if stick.get_value() {
            request_animation_frame(move || {
                if let Some(lines) = lines_ref.get_untracked() {
                    lines.set_scroll_top(lines.scroll_height());
                }
            });
        }
    });
    let on_scroll = move |_| {
        if let Some(lines) = lines_ref.get_untracked() {
            let bottom = lines.scroll_top() + lines.client_height();
            stick.set_value(bottom >= lines.scroll_height() - 24);
        }
    };

    let send = move |ev: SubmitEvent| {
        ev.prevent_default();
        let typed = input.get_untracked();
        let parsed = parse_input(&typed);
        // over the limit: keep the text so it can be trimmed instead of lost
        if parsed.message_chars() > MAX_MESSAGE_CHARS {
            chat.notice(&format!(
                "message too long, the limit is {} characters",
                MAX_MESSAGE_CHARS
            ));
            return;
        }
        input.set(String::new());
        stick.set_value(true);
        match &parsed {
            Input::Quit => net.log_out(Vec::new()),
            Input::Usage(help) => chat.notice(help),
            Input::Help => {
                for line in help_lines(chat.admin.get_untracked(), false) {
                    chat.add(Line::notice(line));
                }
                chat.add(Line::notice(
                    "*** tap a name to message them, or a room to go there".to_string(),
                ));
            }
            Input::Ignore => {}
            Input::Chat(_) | Input::Private { .. } | Input::Command { .. } => {
                if let Some(packet) = parsed.packet()
                    && !net.send(&packet)
                {
                    chat.notice("not connected, message not sent");
                }
            }
        }
    };

    // a name in the users column starts a private message
    let message_user = move |name: String| {
        input.set(format!("/m {} ", name));
        close_drawers();
        focus_input();
    };
    // a room in the rooms column moves you there
    let go_to_room = move |room: String| {
        close_drawers();
        if room != chat.room.get_untracked() {
            let join = json!({"type": "command", "command": "join", "target": room});
            if !net.send(&join) {
                chat.notice("not connected");
            }
        }
    };

    // you first, then everyone else by name
    let user_rows = move || {
        let me = chat.nick.get();
        let users = chat.users.get();
        let mut rows: Vec<(String, String)> = Vec::new();
        if let Some(room) = users.get(&me) {
            rows.push((me.clone(), room.clone()));
        }
        rows.extend(users.into_iter().filter(|(name, _)| *name != me));
        rows
    };

    // the counter turns yellow near the limit and red over it, like the tui
    let used = move || parse_input(&input.get()).message_chars();
    let near_limit = move || used() * 10 >= MAX_MESSAGE_CHARS * 9;
    let over_limit = move || used() > MAX_MESSAGE_CHARS;
    let reconnecting = move || chat.status.get() == Status::Reconnecting;

    view! {
        <div class="screen" class:users-open=users_open class:rooms-open=rooms_open>
            <header class="topbar">
                <button
                    type="button"
                    class="key drawer users-key"
                    on:click=move |_| {
                        rooms_open.set(false);
                        users_open.update(|open| *open = !*open);
                    }
                >
                    {move || format!("[users {}]", chat.users.get().len())}
                </button>
                <span class="brand">
                    <span class="logo">"MIM"</span>
                    <span class="where">{move || chat.room.get()}</span>
                    <Show when=reconnecting>
                        <span class="status">"reconnecting..."</span>
                    </Show>
                </span>
                <button
                    type="button"
                    class="key drawer rooms-key"
                    on:click=move |_| {
                        users_open.set(false);
                        rooms_open.update(|open| *open = !*open);
                    }
                >
                    {move || format!("[rooms {}]", chat.rooms.get().len())}
                </button>
                <ThemeButton />
            </header>

            <aside class="box users">
                <h2 class="box-title">{move || format!(" Users ({}) ", chat.users.get().len())}</h2>
                <ul>
                    <For
                        each=user_rows
                        key=|row| row.clone()
                        children=move |(name, room)| {
                            let me = name == chat.nick.get_untracked();
                            let target = name.clone();
                            let title = format!("message {}", name);
                            view! {
                                <li>
                                    <button
                                        type="button"
                                        class="row"
                                        class:me=me
                                        title=title
                                        on:click=move |_| message_user(target.clone())
                                    >
                                        <span class="name">{if me { "● " } else { "  " }}{name}</span>
                                        <span class="sub">"    "{room}</span>
                                    </button>
                                </li>
                            }
                        }
                    />
                </ul>
            </aside>

            <section class="box chat">
                <h2 class="box-title">" Chat "</h2>
                <div class="lines" node_ref=lines_ref on:scroll=on_scroll>
                    <For
                        each=move || chat.lines.get()
                        key=|entry| entry.id
                        children=move |entry| line_view(&entry.line, &chat.nick.get_untracked())
                    />
                </div>
            </section>

            <aside class="box rooms">
                <h2 class="box-title">{move || format!(" Rooms ({}) ", chat.rooms.get().len())}</h2>
                <ul>
                    <For
                        each=move || chat.rooms.get()
                        key=|room| room.clone()
                        children=move |(room, count)| {
                            let mine = room == chat.room.get_untracked();
                            let target = room.clone();
                            let title = format!("go to {}", room);
                            view! {
                                <li>
                                    <button
                                        type="button"
                                        class="row"
                                        class:me=mine
                                        title=title
                                        on:click=move |_| go_to_room(target.clone())
                                    >
                                        <span class="name">
                                            {if mine { "● " } else { "  " }}{room}" ("{count}")"
                                        </span>
                                    </button>
                                </li>
                            }
                        }
                    />
                </ul>
            </aside>

            <form class="box typing" on:submit=send>
                <h2 class="box-title">
                    {move || format!(" {} in {} ", chat.nick.get(), chat.room.get())}
                    <span
                        class="count"
                        class:near=near_limit
                        class:over=over_limit
                    >
                        {move || format!("({}/{})", used(), MAX_MESSAGE_CHARS)}
                    </span>
                    " "
                </h2>
                <input
                    type="text"
                    node_ref=input_ref
                    enterkeyhint="send"
                    autocomplete="off"
                    autocapitalize="sentences"
                    placeholder="type a message, or /help"
                    prop:value=input
                    on:input=move |ev| input.set(event_target_value(&ev))
                />
                // keeps the phone keyboard open after tapping send
                <button type="submit" class="key send" on:pointerdown=|ev| ev.prevent_default()>
                    "send"
                </button>
            </form>

            <footer class="hints">
                "Enter: send   /m username text: private   /join #room   /help   tap a name or room"
            </footer>

            <div class="scrim" on:click=move |_| close_drawers()></div>
        </div>
    }
}

// one chat line, your name in cyan, private messages in magenta, notices in yellow
fn line_view(line: &Line, me: &str) -> AnyView {
    let mine = |name: &str| name == me;
    match line.kind {
        Kind::Chat => view! {
            <div class="line">
                <span class="name" class:me=mine(&line.from)>{line.from.clone()}</span>
                ": "
                {line.body.clone()}
            </div>
        }
        .into_any(),
        Kind::Private => view! {
            <div class="line private">
                <span class="name" class:me=mine(&line.from)>{line.from.clone()}</span>
                " -> "
                <span class="name" class:me=mine(&line.to)>{line.to.clone()}</span>
                ": "
                {line.body.clone()}
            </div>
        }
        .into_any(),
        _ => view! { <div class="line notice">{line.text.clone()}</div> }.into_any(),
    }
}
