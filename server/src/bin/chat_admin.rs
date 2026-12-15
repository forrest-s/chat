// manage chat accounts from the command line
// reads the accounts file from CHAT_ACCOUNTS, the same one the server uses
use async_server::accounts::{Accounts, INVITE_DAYS, check_password, invite_link};
use std::env;
use std::process::exit;
use std::time::{Duration, UNIX_EPOCH};

const USAGE: &str = "usage: chat_admin <command>

  add <username> [--admin]   make an account, asks for its password
  invite                     print a one time invite code
  list                       show every account and unused invite
  reset <username>           set a new password, asks for it
  ban <username>             block an account from logging in
  unban <username>           let a banned account log in again
  remove <username>          delete an account

the accounts file comes from the CHAT_ACCOUNTS environment variable,
and invite also prints a browser link when CHAT_WEB_URL is set";

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let Some(command) = args.first() else {
        eprintln!("{}", USAGE);
        exit(1);
    };
    let Ok(path) = env::var("CHAT_ACCOUNTS") else {
        eprintln!("set CHAT_ACCOUNTS to the accounts file first");
        exit(1);
    };
    let accounts = Accounts::new(&path);
    let name = args.get(1).map(String::as_str);

    let result = match (command.as_str(), name) {
        ("add", Some(name)) => {
            let admin = args.iter().any(|a| a == "--admin");
            let password = ask_new_password();
            accounts.add(name, &password, admin).map(|_| {
                let role = if admin { "admin" } else { "user" };
                format!("added {} as {}", name, role)
            })
        }
        ("invite", _) => accounts.create_invite("chat_admin").map(|code| {
            let mut text = format!(
                "invite code: {}  (works once, for {} days)",
                code, INVITE_DAYS
            );
            // a link for the browser too, when CHAT_WEB_URL says where the site is
            if let Ok(web_url) = env::var("CHAT_WEB_URL")
                && !web_url.is_empty()
            {
                text.push_str(&format!("\ninvite link: {}", invite_link(&web_url, &code)));
            }
            text
        }),
        ("list", _) => list(&accounts),
        ("reset", Some(name)) => {
            let password = ask_new_password();
            accounts
                .set_password(name, &password)
                .map(|_| format!("new password set for {}", name))
        }
        ("ban", Some(name)) => accounts.set_banned(name, true).map(|_| {
            format!(
                "{} is banned from their next login, use /ban in the chat to remove them now",
                name
            )
        }),
        ("unban", Some(name)) => accounts
            .set_banned(name, false)
            .map(|_| format!("{} can log in again", name)),
        ("remove", Some(name)) => accounts.remove(name).map(|_| format!("removed {}", name)),
        _ => Err(USAGE.to_string()),
    };

    match result {
        Ok(message) => println!("{}", message),
        Err(e) => {
            eprintln!("{}", e);
            exit(1);
        }
    }
}

// ask twice so a typo doesn't lock someone out
fn ask_new_password() -> String {
    let first = rpassword::prompt_password("password: ").unwrap_or_default();
    if let Err(e) = check_password(&first) {
        eprintln!("{}", e);
        exit(1);
    }
    let second = rpassword::prompt_password("same password again: ").unwrap_or_default();
    if first != second {
        eprintln!("the passwords didn't match");
        exit(1);
    }
    first
}

fn list(accounts: &Accounts) -> Result<String, String> {
    let store = accounts.load().map_err(|e| e.to_string())?;
    let mut out = String::new();
    out.push_str(&format!("{} accounts\n", store.users.len()));
    for (name, account) in &store.users {
        let mut tags = Vec::new();
        if account.admin {
            tags.push("admin");
        }
        if account.banned {
            tags.push("banned");
        }
        out.push_str(&format!("  {:<32} {}\n", name, tags.join(", ")));
    }
    out.push_str(&format!("{} invites\n", store.invites.len()));
    for (code, invite) in &store.invites {
        let made = UNIX_EPOCH + Duration::from_secs(invite.created);
        let age_days = made.elapsed().map(|d| d.as_secs() / 86_400).unwrap_or(0);
        out.push_str(&format!(
            "  {}  from {}, {} days old\n",
            code, invite.created_by, age_days
        ));
    }
    Ok(out.trim_end().to_string())
}
