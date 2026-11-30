//! `rust-bot bots ...`: manage Bots and run their supervisor.
//!
//! Thin handlers over [`crate::supervisor`]. Lifecycle commands change the
//! bots root on disk only; a running `rust-bot bots serve` picks the change up
//! on its next reconcile (within a few seconds), so they work whether or not
//! the supervisor is running.

use std::fs;
use std::io::{self, BufRead};
use std::path::Path;

use crate::channels::websocket::types::DEFAULT_AUD;
use crate::cli::command_specifications::{
    BotsAddUserArgs, BotsAdminTokenArgs, BotsArgs, BotsCommand, BotsCreateArgs, BotsServeArgs,
};
use crate::cli::commands::CliError;
use crate::cli::wizard::{
    WebUiUser, prompt_first_web_ui_user, prompt_login_password, prompt_user_role,
    register_web_ui_user,
};
use crate::security::jwt::UserRole;
use crate::supervisor::auth::mint_admin_token;
use crate::supervisor::create::{TOKEN_ISSUER, TemplateSource, ensure_shared_credentials};
use crate::supervisor::lifecycle::{self, CreateBotRequest, LifecycleError};
use crate::supervisor::registry::{BotManifest, BotStore};
use crate::supervisor::server::{ServeOptions, serve};

/// Run a `rust-bot bots` subcommand.
pub async fn run_bots(args: BotsArgs) -> Result<(), CliError> {
    let store = BotStore::new(&args.root);
    match args.command {
        BotsCommand::Create(create) => create_bot(&store, create),
        BotsCommand::Enable(bot) => set_enabled(&store, &bot.name, true),
        BotsCommand::Disable(bot) => set_enabled(&store, &bot.name, false),
        BotsCommand::Delete(bot) => delete_bot(&store, &bot.name),
        BotsCommand::List => {
            print!("{}", format_bot_table(store.root(), &store.list()));
            Ok(())
        }
        BotsCommand::AddUser(user) => add_user(&store, user),
        BotsCommand::AdminToken(token) => print_admin_token(&store, token),
        BotsCommand::Serve(serve_args) => serve_bots(&store, serve_args).await,
    }
}

/// What happened to the bots root's users file on `create --users-from`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsersAdoption {
    /// The file was copied into the bots root.
    Copied,
    /// The bots root already had users; they were kept.
    KeptExisting,
}

/// Copy `source` to the bots root's `users.json` unless the root already has
/// one. Users keep their passwords (stored as hashes); the tokens stored next
/// to them were signed with another key and are replaced at the next login.
pub fn adopt_users_file(store: &BotStore, source: &Path) -> io::Result<UsersAdoption> {
    if store.users_file().is_file() {
        return Ok(UsersAdoption::KeptExisting);
    }
    fs::create_dir_all(store.root())?;
    fs::copy(source, store.users_file())?;
    Ok(UsersAdoption::Copied)
}

/// The password on the first line of `input`, without its line ending or a
/// leading byte-order mark (Windows PowerShell starts piped text with one
/// when its output encoding is UTF-8: `'pw' | rust-bot bots add-user ...`).
pub fn read_password_line(mut input: impl BufRead) -> Result<String, CliError> {
    let mut line = String::new();
    input
        .read_line(&mut line)
        .map_err(|e| CliError::Other(format!("cannot read the password from stdin: {e}")))?;
    let password = line
        .trim_start_matches('\u{feff}')
        .trim_end_matches(['\r', '\n'])
        .to_string();
    if password.is_empty() {
        return Err(CliError::Other(
            "the password on stdin is empty".to_string(),
        ));
    }
    Ok(password)
}

/// The `bots list` table, or a hint when there are no Bots.
pub fn format_bot_table(root: &Path, bots: &[BotManifest]) -> String {
    if bots.is_empty() {
        return format!(
            "No Bots in {}. Create one with `rust-bot bots create <name>`.\n",
            root.display()
        );
    }
    let name_width = column_width("NAME", bots.iter().map(|bot| bot.name.as_str()));
    let title_width = column_width("TITLE", bots.iter().map(|bot| bot.title.as_str()));
    let mut table = format!(
        "{:<name_width$}  {:<title_width$}  {:<5}  ENABLED\n",
        "NAME", "TITLE", "PORT"
    );
    for bot in bots {
        table.push_str(&format!(
            "{:<name_width$}  {:<title_width$}  {:<5}  {}\n",
            bot.name,
            bot.title,
            bot.port,
            if bot.enabled { "yes" } else { "no" }
        ));
    }
    table
}

fn column_width<'a>(header: &str, values: impl Iterator<Item = &'a str>) -> usize {
    values
        .map(|value| value.chars().count())
        .fold(header.len(), usize::max)
}

fn create_bot(store: &BotStore, args: BotsCreateArgs) -> Result<(), CliError> {
    if let Some(users) = &args.users_from {
        match adopt_users_file(store, users).map_err(|e| {
            CliError::Other(format!("cannot copy users from {}: {e}", users.display()))
        })? {
            UsersAdoption::Copied => println!("Copied users from {}", users.display()),
            UsersAdoption::KeptExisting => {
                println!("Kept the existing {}", store.users_file().display())
            }
        }
    }
    let template = match (&args.from, &args.template) {
        (Some(path), _) => TemplateSource::File(path.clone()),
        (None, Some(name)) => TemplateSource::Named(name.clone()),
        (None, None) => TemplateSource::Default,
    };
    let uses_default = template == TemplateSource::Default;
    let request = CreateBotRequest {
        name: args.name,
        title: args.title,
        description: args.description,
        template,
        port: args.port,
        minimal: args.minimal,
    };
    let manifest =
        lifecycle::create(store, &request).map_err(|e| CliError::Other(e.to_string()))?;
    println!(
        "Created Bot '{}' on port {} in {}",
        manifest.name,
        manifest.port,
        store.bot_dir(&manifest.name).display()
    );
    if uses_default {
        println!(
            "It has no model provider yet: set one in {} before chatting.",
            store.config_path(&manifest.name).display()
        );
    }
    if !store.users_file().is_file() {
        println!("No web UI users yet: add one with `rust-bot bots add-user`.");
    }
    Ok(())
}

fn set_enabled(store: &BotStore, name: &str, enabled: bool) -> Result<(), CliError> {
    lifecycle::set_enabled(store, name, enabled).map_err(|e| CliError::Other(e.to_string()))?;
    let (state, effect) = if enabled {
        ("enabled", "starts")
    } else {
        ("disabled", "stops")
    };
    println!("Bot '{name}' {state}; a running supervisor {effect} it within a few seconds.");
    Ok(())
}

fn delete_bot(store: &BotStore, name: &str) -> Result<(), CliError> {
    let trashed_to = lifecycle::delete(store, name).map_err(|error| match error {
        // On Windows a Bot's folder cannot be moved while its process still has files open.
        LifecycleError::Io(_) => CliError::Other(format!(
            "{error} (if the supervisor is still stopping the Bot, try again in a few seconds)"
        )),
        other => CliError::Other(other.to_string()),
    })?;
    println!("Moved Bot '{name}' to {}", trashed_to.display());
    Ok(())
}

fn add_user(store: &BotStore, args: BotsAddUserArgs) -> Result<(), CliError> {
    ensure_shared_credentials(store).map_err(|e| CliError::Other(e.to_string()))?;
    let fully_interactive = args.email.is_none() && args.role.is_none() && !args.password_stdin;
    let user = if fully_interactive {
        prompt_first_web_ui_user()?
    } else {
        let email = args.email.ok_or_else(|| {
            CliError::Other("--email is required with --role or --password-stdin".to_string())
        })?;
        let password = if args.password_stdin {
            read_password_line(io::stdin().lock())?
        } else {
            prompt_login_password()?
        };
        let role = match args.role {
            Some(role) => role,
            None if args.password_stdin => UserRole::User,
            None => prompt_user_role()?,
        };
        WebUiUser {
            email,
            password,
            role,
        }
    };
    let email = user.email.clone();
    register_web_ui_user(
        &store.users_file(),
        &store.private_key_path(),
        TOKEN_ISSUER,
        DEFAULT_AUD,
        user,
    )?;
    println!("Added '{email}' to {}", store.users_file().display());
    Ok(())
}

fn print_admin_token(store: &BotStore, args: BotsAdminTokenArgs) -> Result<(), CliError> {
    ensure_shared_credentials(store).map_err(|e| CliError::Other(e.to_string()))?;
    let token = mint_admin_token(store, &args.email, args.months).map_err(CliError::Other)?;
    // Token only on stdout, so it can be captured: TOKEN=$(rust-bot bots admin-token ...)
    println!("{token}");
    Ok(())
}

async fn serve_bots(store: &BotStore, args: BotsServeArgs) -> Result<(), CliError> {
    crate::config::log::init_runtime_logging(true, None);
    serve(ServeOptions {
        root: store.root().to_path_buf(),
        host: args.host,
        port: args.port,
    })
    .await
    .map_err(|e| CliError::Other(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bot(name: &str, title: &str, port: u16, enabled: bool) -> BotManifest {
        BotManifest {
            name: name.to_string(),
            title: title.to_string(),
            description: String::new(),
            port,
            enabled,
            created_at: String::new(),
        }
    }

    #[test]
    fn the_table_lists_each_bot_with_aligned_columns() {
        let table = format_bot_table(
            Path::new("/bots"),
            &[
                bot("alpha", "Research Buddy", 18800, true),
                bot("b", "B", 18801, false),
            ],
        );
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(lines[0], "NAME   TITLE           PORT   ENABLED");
        assert_eq!(lines[1], "alpha  Research Buddy  18800  yes");
        assert_eq!(lines[2], "b      B               18801  no");
    }

    #[test]
    fn an_empty_root_gets_a_hint() {
        let table = format_bot_table(Path::new("/bots"), &[]);
        assert!(table.contains("rust-bot bots create"));
    }

    #[test]
    fn users_are_copied_once_and_never_overwritten() {
        let root = tempfile::tempdir().unwrap();
        let store = BotStore::new(root.path().join("bots"));
        let first = root.path().join("first.json");
        let second = root.path().join("second.json");
        fs::write(&first, r#"{"a@b.c": {}}"#).unwrap();
        fs::write(&second, r#"{"x@y.z": {}}"#).unwrap();

        assert_eq!(
            adopt_users_file(&store, &first).unwrap(),
            UsersAdoption::Copied
        );
        assert_eq!(
            adopt_users_file(&store, &second).unwrap(),
            UsersAdoption::KeptExisting
        );
        assert_eq!(
            fs::read_to_string(store.users_file()).unwrap(),
            r#"{"a@b.c": {}}"#
        );
    }

    #[test]
    fn the_password_is_the_first_line_without_its_line_ending() {
        let password = read_password_line(io::Cursor::new("s3cret pass\r\nignored\n")).unwrap();
        assert_eq!(password, "s3cret pass");
        assert!(read_password_line(io::Cursor::new("\n")).is_err());
    }

    #[test]
    fn a_byte_order_mark_from_powershell_is_not_part_of_the_password() {
        let piped = b"\xef\xbb\xbfpw12345\r\n";
        let password = read_password_line(io::Cursor::new(&piped[..])).unwrap();
        assert_eq!(password, "pw12345");
    }

    #[test]
    fn added_users_can_be_checked_with_the_shared_key() {
        let root = tempfile::tempdir().unwrap();
        let store = BotStore::new(root.path());
        ensure_shared_credentials(&store).unwrap();
        let user = WebUiUser {
            email: "user@example.test".to_string(),
            password: "pw".to_string(),
            role: UserRole::Admin,
        };
        register_web_ui_user(
            &store.users_file(),
            &store.private_key_path(),
            TOKEN_ISSUER,
            DEFAULT_AUD,
            user,
        )
        .unwrap();
        let users: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(store.users_file()).unwrap()).unwrap();
        let token = users["user@example.test"]["token"].as_str().unwrap();
        let public_key = fs::read(store.public_key_path()).unwrap();
        let claims = crate::supervisor::auth::check_chat_token(Some(token), &public_key).unwrap();
        assert!(claims.role.is_admin());
    }
}
