// MIM, the browser client: a leptos page that talks to the chat server over a websocket
mod app;
mod net;
mod state;

fn main() {
    // panics show up in the browser console instead of failing silently
    console_error_panic_hook::set_once();
    leptos::mount::mount_to_body(app::App);
}
