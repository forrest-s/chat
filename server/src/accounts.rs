// user accounts and invite codes, kept in one json file
//
// every change loads the file, changes it and writes it back under a lock, so the
// running server and the chat_admin tool can both edit it without losing changes
use argon2::Argon2;
use argon2::password_hash::phc::PasswordHash;
use argon2::password_hash::{PasswordHasher, PasswordVerifier};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

// how long an invite code works, and the shortest password allowed
pub const INVITE_DAYS: u64 = 7;
pub const MIN_PASSWORD_CHARS: usize = 8;

// guest_1 to guest_10: no account, the password is the username, first come first served
pub const GUEST_SLOTS: u32 = 10;
pub const GUEST_PREFIX: &str = "guest_";

// letters and digits that can't be mistaken for each other (no 0/o, 1/l/i)
const CODE_LETTERS: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";

#[derive(Serialize, Deserialize, Default)]
pub struct Store {
    #[serde(default)]
    pub users: BTreeMap<String, Account>,
    #[serde(default)]
    pub invites: BTreeMap<String, Invite>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Account {
    // argon2 hash of the password, never the password itself
    pub password_hash: String,
    #[serde(default)]
    pub admin: bool,
    #[serde(default)]
    pub banned: bool,
    // seconds since 1970, when the account was made
    #[serde(default)]
    pub created: u64,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Invite {
    pub created_by: String,
    pub created: u64,
}

// why a login didn't work
pub enum LoginError {
    // wrong username or wrong password, kept the same so nobody can tell which
    WrongLogin,
    Banned,
    Io(io::Error),
}

pub struct Accounts {
    path: PathBuf,
    lock: Mutex<()>,
}

impl Accounts {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Accounts {
            path: path.into(),
            lock: Mutex::new(()),
        }
    }

    // read the whole file, an empty store if it doesn't exist yet
    pub fn load(&self) -> io::Result<Store> {
        match fs::read_to_string(&self.path) {
            Ok(text) => serde_json::from_str(&text).map_err(|e| {
                io::Error::other(format!("{} is not valid: {}", self.path.display(), e))
            }),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Store::default()),
            Err(e) => Err(e),
        }
    }

    // write to a temporary file first, then swap it in, so a crash never leaves half a file
    fn save(&self, store: &Store) -> io::Result<()> {
        if let Some(dir) = self.path.parent()
            && !dir.as_os_str().is_empty()
        {
            fs::create_dir_all(dir)?;
        }
        let text = serde_json::to_string_pretty(store).map_err(io::Error::other)?;
        let temp = self.path.with_extension("json.tmp");
        write_private(&temp, text.as_bytes())?;
        fs::rename(&temp, &self.path)
    }

    // load, let the closure change the store, then save, all while holding the lock
    pub fn update<T>(
        &self,
        change: impl FnOnce(&mut Store) -> Result<T, String>,
    ) -> Result<T, String> {
        let _guard = self.lock.lock().unwrap();
        let mut store = self.load().map_err(|e| e.to_string())?;
        let result = change(&mut store)?;
        self.save(&store).map_err(|e| e.to_string())?;
        Ok(result)
    }

    // check a username and password, slow on purpose because of argon2
    pub fn login(&self, name: &str, password: &str) -> Result<Account, LoginError> {
        let account = {
            let _guard = self.lock.lock().unwrap();
            self.load()
                .map_err(LoginError::Io)?
                .users
                .get(name)
                .cloned()
        };
        match account {
            Some(account) => {
                if !verify_password(password, &account.password_hash) {
                    return Err(LoginError::WrongLogin);
                }
                if account.banned {
                    return Err(LoginError::Banned);
                }
                Ok(account)
            }
            None => {
                // check against a made up hash anyway, so a missing user takes as long as a real one
                let _ = verify_password(password, dummy_hash());
                Err(LoginError::WrongLogin)
            }
        }
    }

    // make a new account with an invite code, the code only works once
    // returns who made the invite
    pub fn register(&self, name: &str, password: &str, code: &str) -> Result<String, String> {
        check_name(name)?;
        check_password(password)?;
        // hash before taking the lock, it's the slow part
        let hash = hash_password(password)?;
        let code = normalize_code(code);
        self.update(|store| {
            let invite = match store.invites.get(&code) {
                Some(invite) if !expired(invite) => invite.clone(),
                _ => return Err("that invite code isn't valid".to_string()),
            };
            if store.users.contains_key(name) {
                return Err(format!("the username {} is already taken", name));
            }
            store.invites.remove(&code);
            store.users.insert(
                name.to_string(),
                Account {
                    password_hash: hash,
                    admin: false,
                    banned: false,
                    created: now(),
                },
            );
            Ok(invite.created_by)
        })
    }

    // a fresh one time invite code, also clearing out expired ones
    pub fn create_invite(&self, created_by: &str) -> Result<String, String> {
        let code = new_code()?;
        self.update(|store| {
            store.invites.retain(|_, invite| !expired(invite));
            store.invites.insert(
                code.clone(),
                Invite {
                    created_by: created_by.to_string(),
                    created: now(),
                },
            );
            Ok(code.clone())
        })
    }

    // add an account directly, used by chat_admin to make the first admin
    pub fn add(&self, name: &str, password: &str, admin: bool) -> Result<(), String> {
        check_name(name)?;
        check_password(password)?;
        let hash = hash_password(password)?;
        self.update(|store| {
            if store.users.contains_key(name) {
                return Err(format!("{} already has an account", name));
            }
            store.users.insert(
                name.to_string(),
                Account {
                    password_hash: hash,
                    admin,
                    banned: false,
                    created: now(),
                },
            );
            Ok(())
        })
    }

    pub fn set_password(&self, name: &str, password: &str) -> Result<(), String> {
        check_password(password)?;
        let hash = hash_password(password)?;
        self.update(|store| match store.users.get_mut(name) {
            Some(account) => {
                account.password_hash = hash;
                Ok(())
            }
            None => Err(format!("there's no account named {}", name)),
        })
    }

    pub fn set_banned(&self, name: &str, banned: bool) -> Result<(), String> {
        self.update(|store| match store.users.get_mut(name) {
            Some(account) => {
                account.banned = banned;
                Ok(())
            }
            None => Err(format!("there's no account named {}", name)),
        })
    }

    pub fn remove(&self, name: &str) -> Result<(), String> {
        self.update(|store| match store.users.remove(name) {
            Some(_) => Ok(()),
            None => Err(format!("there's no account named {}", name)),
        })
    }

    pub fn is_admin(&self, name: &str) -> bool {
        let _guard = self.lock.lock().unwrap();
        self.load()
            .map(|store| store.users.get(name).is_some_and(|a| a.admin))
            .unwrap_or(false)
    }
}

pub fn check_password(password: &str) -> Result<(), String> {
    if password.chars().count() < MIN_PASSWORD_CHARS {
        return Err(format!(
            "passwords need at least {} characters",
            MIN_PASSWORD_CHARS
        ));
    }
    Ok(())
}

pub fn hash_password(password: &str) -> Result<String, String> {
    Argon2::default()
        .hash_password(password.as_bytes())
        .map(|hash| hash.to_string())
        .map_err(|e| format!("could not hash password: {}", e))
}

pub fn verify_password(password: &str, hash: &str) -> bool {
    match PasswordHash::new(hash) {
        Ok(parsed) => Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok(),
        Err(_) => false,
    }
}

// a real argon2 hash of nothing in particular, made once
fn dummy_hash() -> &'static str {
    static DUMMY: OnceLock<String> = OnceLock::new();
    DUMMY.get_or_init(|| hash_password("not a real password").unwrap_or_default())
}

// codes look like abcd-efgh-jkmn, and are typed back the same way
fn new_code() -> Result<String, String> {
    let mut code = String::new();
    while code.chars().filter(|c| *c != '-').count() < 12 {
        let mut byte = [0u8; 1];
        getrandom::fill(&mut byte).map_err(|e| format!("could not make a code: {}", e))?;
        // skip bytes past the last full set of letters so every letter is equally likely
        let usable = 256 - (256 % CODE_LETTERS.len());
        if (byte[0] as usize) >= usable {
            continue;
        }
        if code.len() == 4 || code.len() == 9 {
            code.push('-');
        }
        code.push(CODE_LETTERS[byte[0] as usize % CODE_LETTERS.len()] as char);
    }
    Ok(code)
}

// accept codes typed in upper case or without the dashes
fn normalize_code(code: &str) -> String {
    let letters: String = code
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if letters.len() != 12 {
        return letters;
    }
    format!("{}-{}-{}", &letters[0..4], &letters[4..8], &letters[8..12])
}

fn expired(invite: &Invite) -> bool {
    now().saturating_sub(invite.created) > INVITE_DAYS * 24 * 60 * 60
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// the file holds password hashes, so only the server's own account may read it
#[cfg(unix)]
fn write_private(path: &std::path::Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

#[cfg(not(unix))]
fn write_private(path: &std::path::Path, bytes: &[u8]) -> io::Result<()> {
    fs::write(path, bytes)
}

// the username for one guest slot, guest_1 and up
pub fn guest_name(slot: u32) -> String {
    format!("{}{}", GUEST_PREFIX, slot)
}

// exactly guest_1 to guest_10, not guest_01 or guest_11
pub fn is_guest_name(name: &str) -> bool {
    name.strip_prefix(GUEST_PREFIX)
        .and_then(|number| number.parse::<u32>().ok())
        .is_some_and(|slot| (1..=GUEST_SLOTS).contains(&slot) && guest_name(slot) == name)
}

// account names can't look like guests, in any case
fn check_name(name: &str) -> Result<(), String> {
    if name.to_lowercase().starts_with(GUEST_PREFIX) {
        return Err(format!(
            "usernames starting with {} are kept for guests",
            GUEST_PREFIX
        ));
    }
    Ok(())
}

// the browser link for an invite, the code goes after # so browsers never send it to the server
pub fn invite_link(web_url: &str, code: &str) -> String {
    format!("{}/#invite={}", web_url.trim_end_matches('/'), code)
}
