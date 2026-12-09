//! Read-only IMAP tools over several named mailbox accounts.
//!
//! - `imap_accounts`: the configured account names.
//! - `imap_email_list` / `imap_email_search`: message summaries (UID, date, sender, subject).
//! - `imap_email_read`: one message, header fields plus a length-limited body.
//! - `imap_email_download`: one message's body and attachments saved to disk.
//!
//! Nothing here can change a mailbox: mailboxes are opened with `EXAMINE` (read-only)
//! and messages are fetched with `BODY.PEEK`, so reading never sets `\Seen`. Each call
//! opens its own connection and logs out when it is done.

use std::{
    future::Future,
    path::{Path, PathBuf},
    time::Duration,
};

use async_trait::async_trait;
use chrono::DateTime;
use mailparse::{MailHeaderMap, parse_headers, parse_mail};

use crate::{
    agent::tools::base::Tool,
    config::schema::ImapToolConfig,
    utils::{
        attachment_files::{limit_text, sanitize_attachment_filename, unique_attachment_path},
        imap_client::{
            ImapCredentials, ImapSearchCriteria, ImapSession, open_imap_session, uid_set,
        },
        mail_body,
    },
};

const DEFAULT_LIMIT: u32 = 20;
const DEFAULT_BODY_LIMIT: usize = 5000;
/// Longest a single connect/login/select/search/fetch may take.
const OPERATION_TIMEOUT: Duration = Duration::from_secs(60);
/// What `uid_fetch` asks for to build a listing line.
const SUMMARY_FETCH_ITEMS: &str = "(UID FLAGS BODY.PEEK[HEADER])";
/// What `uid_fetch` asks for to read or download a whole message.
const FULL_FETCH_ITEMS: &str = "(UID FLAGS BODY.PEEK[])";

fn imap_err(message: impl Into<String>) -> String {
    let message = message.into();
    log::error!("{message}");
    message
}

/// Why the IMAP tools cannot be registered with `config`, or `None` when they can.
///
/// An empty account list, an account without host, username or password, or a password
/// that still holds an unresolved `${VAR}` each make the tools unusable.
pub fn imap_unavailable_reason(config: &ImapToolConfig) -> Option<String> {
    if config.accounts.is_empty() {
        return Some(
            "The IMAP tools are enabled but tools.imap.accounts is empty. Add at least one \
             account (host, username, password) to the config file."
                .to_string(),
        );
    }
    for (name, account) in &config.accounts {
        let missing: Vec<&str> = [
            ("host", account.host.trim()),
            ("username", account.username.trim()),
            ("password", account.password.as_str()),
        ]
        .into_iter()
        .filter(|(_, value)| value.is_empty())
        .map(|(field, _)| field)
        .collect();
        if !missing.is_empty() {
            return Some(format!(
                "IMAP account '{name}' is missing {} in tools.imap.accounts.",
                missing.join(", ")
            ));
        }
        if account.password.contains("${") {
            return Some(format!(
                "The password of IMAP account '{name}' contains an unresolved ${{VAR}} \
                 placeholder; set that environment variable."
            ));
        }
    }
    None
}

/// The five IMAP tools for `config`, sharing one copy of the configuration.
/// Downloads go to `config.download_root(workspace)`.
pub fn imap_tools(config: &ImapToolConfig, workspace: &Path) -> Vec<Box<dyn Tool>> {
    let common = ImapToolCommon::new(config, workspace);
    vec![
        Box::new(ImapAccountsTool {
            common: common.clone(),
        }),
        Box::new(ImapEmailListTool {
            common: common.clone(),
        }),
        Box::new(ImapEmailSearchTool {
            common: common.clone(),
        }),
        Box::new(ImapEmailReadTool {
            common: common.clone(),
        }),
        Box::new(ImapEmailDownloadTool { common }),
    ]
}

// ── parameter helpers ─────────────────────────────────────────────────────────

/// A non-blank string parameter, trimmed.
fn str_param<'a>(params: &'a serde_json::Value, name: &str) -> Option<&'a str> {
    params
        .get(name)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// The `uid` parameter, given as a number or a numeric string.
fn uid_param(params: &serde_json::Value) -> Result<u32, String> {
    let uid = match params.get("uid") {
        Some(serde_json::Value::Number(number)) => number.as_u64(),
        Some(serde_json::Value::String(text)) => text.trim().parse::<u64>().ok(),
        _ => None,
    };
    uid.filter(|uid| *uid > 0)
        .and_then(|uid| u32::try_from(uid).ok())
        .ok_or_else(|| {
            "Error: uid is required (a positive integer from imap_email_list)".to_string()
        })
}

/// The `limit` parameter, defaulting to 20, within `1..=max_results`.
fn limit_param(params: &serde_json::Value, max_results: u32) -> Result<usize, String> {
    let limit = params
        .get("limit")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(u64::from(DEFAULT_LIMIT).min(u64::from(max_results)));
    if limit < 1 {
        return Err("Error: limit must be greater than 0".to_string());
    }
    if limit > u64::from(max_results) {
        return Err(format!(
            "Error: limit must be less than or equal to {max_results}"
        ));
    }
    Ok(limit as usize)
}

/// Run `operation`, failing with a timeout message when it takes too long.
async fn with_timeout<T>(operation: impl Future<Output = Result<T, String>>) -> Result<T, String> {
    tokio::time::timeout(OPERATION_TIMEOUT, operation)
        .await
        .unwrap_or_else(|_| {
            Err(format!(
                "IMAP server did not answer within {} seconds",
                OPERATION_TIMEOUT.as_secs()
            ))
        })
}

// ── shared state: account lookup and connections ──────────────────────────────

/// An authenticated, read-only session on one mailbox.
struct OpenMailbox {
    session: ImapSession,
    account: String,
    mailbox: String,
}

impl OpenMailbox {
    /// Log out; a failure is only worth a warning.
    async fn close(mut self) {
        if let Err(error) = self.session.logout().await {
            log::warn!("IMAP logout for account '{}' failed: {error}", self.account);
        }
    }
}

/// Configuration and helpers every IMAP tool shares.
#[derive(Clone)]
struct ImapToolCommon {
    config: ImapToolConfig,
    workspace: PathBuf,
}

impl ImapToolCommon {
    fn new(config: &ImapToolConfig, workspace: &Path) -> Self {
        Self {
            config: config.clone(),
            workspace: workspace.to_path_buf(),
        }
    }

    /// The JSON Schema of the `account` parameter, naming the valid accounts.
    fn account_property(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "string",
            "description": format!(
                "Name of the IMAP account. Required unless only one is configured. Valid: {}",
                self.config.account_names().join(", ")
            ),
        })
    }

    /// The JSON Schema of the `mailbox` parameter.
    fn mailbox_property() -> serde_json::Value {
        serde_json::json!({
            "type": "string",
            "description": "Mailbox (folder) to use, e.g. INBOX. Defaults to the account's default mailbox.",
        })
    }

    /// Connect, log in and open the mailbox named by `params` read-only.
    async fn open(&self, params: &serde_json::Value) -> Result<OpenMailbox, String> {
        let (name, account) = self.config.resolve_account(str_param(params, "account"))?;
        let mailbox = str_param(params, "mailbox")
            .map(str::to_string)
            .unwrap_or_else(|| {
                let default = account.mailbox.trim();
                if default.is_empty() { "INBOX" } else { default }.to_string()
            });
        let credentials = ImapCredentials {
            host: account.host.trim().to_string(),
            port: account.port,
            tls: account.tls,
            username: account.username.trim().to_string(),
            password: account.password.clone(),
        };
        let mut session = with_timeout(open_imap_session(&credentials))
            .await
            .map_err(|error| {
                imap_err(format!(
                    "Error: could not log in to IMAP account '{name}': {error}"
                ))
            })?;
        if let Err(error) = with_timeout(session.examine_mailbox(&mailbox)).await {
            let _ = session.logout().await;
            return Err(imap_err(format!(
                "Error: could not open mailbox '{mailbox}' of account '{name}': {error}"
            )));
        }
        Ok(OpenMailbox {
            session,
            account: name.to_string(),
            mailbox,
        })
    }
}

// ── message summaries (list and search) ───────────────────────────────────────

/// One line of a listing.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MessageSummary {
    uid: u32,
    date: String,
    from: String,
    subject: String,
    seen: bool,
}

/// `text` on one line with runs of whitespace collapsed.
fn single_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A `Date:` header as `YYYY-MM-DD HH:MM ±ZZZZ`, or the header text when it does not parse.
fn format_date_header(raw: &str) -> String {
    DateTime::parse_from_rfc2822(raw.trim())
        .map(|date| date.format("%Y-%m-%d %H:%M %z").to_string())
        .unwrap_or_else(|_| single_line(raw))
}

/// Build the summary of one message from its raw header block.
fn summarise_header(uid: u32, seen: bool, header_bytes: &[u8]) -> MessageSummary {
    let headers = parse_headers(header_bytes)
        .map(|(headers, _)| headers)
        .unwrap_or_default();
    let value_of = |name: &str, default: &str| {
        headers
            .get_first_value(name)
            .map(|value| single_line(&value))
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| default.to_string())
    };
    MessageSummary {
        uid,
        date: headers
            .get_first_value("Date")
            .map(|value| format_date_header(&value))
            .unwrap_or_else(|| "(no date)".to_string()),
        from: value_of("From", "(no sender)"),
        subject: value_of("Subject", "(no subject)"),
        seen,
    }
}

fn format_summary_line(summary: &MessageSummary) -> String {
    format!(
        "UID {} | {} | {} | {}{}",
        summary.uid,
        summary.date,
        summary.from,
        summary.subject,
        if summary.seen { "" } else { " | UNREAD" }
    )
}

/// The newest `limit` UIDs of an ascending list (UIDs grow with arrival).
fn newest_uids(ascending_uids: &[u32], limit: usize) -> &[u32] {
    &ascending_uids[ascending_uids.len().saturating_sub(limit)..]
}

/// The listing text: a heading naming the account, then one line per message.
fn format_listing(
    account: &str,
    mailbox: &str,
    summaries: &[MessageSummary],
    total_matching: usize,
) -> String {
    if summaries.is_empty() {
        return format!("No messages found in '{mailbox}' of account '{account}'.");
    }
    let mut lines = vec![format!(
        "Account '{account}', mailbox '{mailbox}': showing {} of {total_matching} matching message(s), newest first.",
        summaries.len()
    )];
    lines.extend(summaries.iter().map(format_summary_line));
    lines.join("\n")
}

/// Search `session` with `criteria` and summarise the newest `limit` matches.
async fn list_matching(
    session: &mut ImapSession,
    criteria: &ImapSearchCriteria,
    limit: usize,
) -> Result<(Vec<MessageSummary>, usize), String> {
    let query = criteria.to_query()?;
    let uids = with_timeout(session.uid_search(&query)).await?;
    let selected = newest_uids(&uids, limit);
    if selected.is_empty() {
        return Ok((Vec::new(), 0));
    }
    let fetched = with_timeout(session.uid_fetch(&uid_set(selected), SUMMARY_FETCH_ITEMS)).await?;
    let mut summaries: Vec<MessageSummary> = fetched
        .iter()
        .map(|message| {
            summarise_header(
                message.uid,
                message.seen,
                message.header.as_deref().unwrap_or_default(),
            )
        })
        .collect();
    summaries.sort_by_key(|summary| std::cmp::Reverse(summary.uid));
    Ok((summaries, uids.len()))
}

/// Run a listing for `criteria` against the mailbox named by `params`.
async fn run_listing(
    common: &ImapToolCommon,
    params: &serde_json::Value,
    criteria: ImapSearchCriteria,
) -> String {
    let limit = match limit_param(params, common.config.max_results) {
        Ok(limit) => limit,
        Err(error) => return error,
    };
    let mut opened = match common.open(params).await {
        Ok(opened) => opened,
        Err(error) => return error,
    };
    let result = list_matching(&mut opened.session, &criteria, limit).await;
    let output = match result {
        Ok((summaries, total)) => {
            format_listing(&opened.account, &opened.mailbox, &summaries, total)
        }
        Err(error) => imap_err(format!("Error: {error}")),
    };
    opened.close().await;
    output
}

/// Parameters shared by the listing and search tools.
fn listing_parameters(common: &ImapToolCommon, extra: serde_json::Value) -> serde_json::Value {
    let mut properties = serde_json::json!({
        "account": common.account_property(),
        "mailbox": ImapToolCommon::mailbox_property(),
        "limit": {
            "type": "integer",
            "description": "Maximum number of messages to return (newest first).",
            "minimum": 1,
            "maximum": common.config.max_results,
            "default": DEFAULT_LIMIT.min(common.config.max_results),
        },
        "since": {
            "type": "string",
            "description": "Only messages sent on or after this date, YYYY-MM-DD.",
        },
        "before": {
            "type": "string",
            "description": "Only messages sent before this date, YYYY-MM-DD.",
        },
        "unseen_only": {
            "type": "boolean",
            "description": "Only unread messages.",
            "default": false,
        },
    });
    if let (Some(map), Some(extra)) = (properties.as_object_mut(), extra.as_object()) {
        map.extend(extra.clone());
    }
    serde_json::json!({ "type": "object", "properties": properties })
}

/// The `since` / `before` / `unseen_only` filters shared by list and search.
fn base_criteria(params: &serde_json::Value) -> ImapSearchCriteria {
    ImapSearchCriteria {
        unseen_only: params
            .get("unseen_only")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        since: str_param(params, "since").map(str::to_string),
        before: str_param(params, "before").map(str::to_string),
        ..ImapSearchCriteria::default()
    }
}

// ── reading one message ───────────────────────────────────────────────────────

/// Render one raw message for the model: header fields, attachments, then the body
/// cut to `body_limit` characters.
fn format_message(uid: u32, seen: bool, raw: &[u8], body_limit: usize) -> Result<String, String> {
    let parsed = parse_mail(raw).map_err(|error| format!("could not parse message: {error}"))?;
    let header = |name: &str| {
        parsed
            .headers
            .get_first_value(name)
            .map(|value| single_line(&value))
            .filter(|value| !value.is_empty())
    };
    let mut lines = vec![
        format!("UID: {uid}"),
        format!("From: {}", header("From").unwrap_or_default()),
        format!("To: {}", header("To").unwrap_or_default()),
    ];
    if let Some(cc) = header("Cc") {
        lines.push(format!("Cc: {cc}"));
    }
    lines.push(format!(
        "Date: {}",
        parsed
            .headers
            .get_first_value("Date")
            .map(|value| format_date_header(&value))
            .unwrap_or_else(|| "(no date)".to_string())
    ));
    lines.push(format!(
        "Subject: {}",
        header("Subject").unwrap_or_else(|| "(no subject)".to_string())
    ));
    lines.push(format!(
        "Status: {}",
        if seen {
            "read"
        } else {
            "unread (reading it here leaves it unread)"
        }
    ));
    let attachments = mail_body::collect_attachments(&parsed);
    if attachments.is_empty() {
        lines.push("Attachments: none".to_string());
    } else {
        lines.push(format!("Attachments ({}):", attachments.len()));
        for attachment in &attachments {
            lines.push(format!(
                "  - {} ({}, {} bytes)",
                attachment.filename,
                attachment.content_type,
                attachment.bytes.len()
            ));
        }
    }
    let body = mail_body::extract_text_body(&parsed);
    let body = if body.is_empty() {
        "(no body)".to_string()
    } else {
        limit_text(&body, body_limit)
    };
    lines.push(String::new());
    lines.push(format!("Body:\n{body}"));
    Ok(lines.join("\n"))
}

/// Fetch one whole message by UID without touching its flags.
async fn fetch_full_message(
    session: &mut ImapSession,
    uid: u32,
) -> Result<(bool, Vec<u8>), String> {
    let fetched = with_timeout(session.uid_fetch(&uid.to_string(), FULL_FETCH_ITEMS)).await?;
    fetched
        .into_iter()
        .find(|message| message.uid == uid)
        .and_then(|message| message.body.map(|body| (message.seen, body)))
        .ok_or_else(|| format!("no message with UID {uid} in this mailbox"))
}

// ── downloading one message ───────────────────────────────────────────────────

/// What [`save_message_to_disk`] wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SavedMessage {
    directory: PathBuf,
    subject: String,
    date: String,
    /// Names of the files holding the body, relative to `directory`.
    body_files: Vec<String>,
    /// Attachment paths relative to `directory`.
    attachments: Vec<String>,
    errors: Vec<String>,
}

const ATTACHMENTS_DIR: &str = "attachments";

/// Write the message's text body, HTML body (when present), attachments and optionally
/// the raw `.eml` into `directory`. Attachment names are sanitised and made unique.
fn save_message_to_disk(
    raw: &[u8],
    directory: &Path,
    save_raw: bool,
) -> Result<SavedMessage, String> {
    let parsed = parse_mail(raw).map_err(|error| format!("could not parse message: {error}"))?;
    let attachments_dir = directory.join(ATTACHMENTS_DIR);
    std::fs::create_dir_all(&attachments_dir).map_err(|error| {
        format!(
            "could not create directory {}: {error}",
            directory.display()
        )
    })?;
    let write = |name: &str, content: &[u8]| {
        std::fs::write(directory.join(name), content)
            .map_err(|error| format!("could not write {name}: {error}"))
    };

    let mut body_files = Vec::new();
    let text_body = mail_body::extract_text_body(&parsed);
    write(
        "body.txt",
        if text_body.is_empty() {
            "(no body)"
        } else {
            &text_body
        }
        .as_bytes(),
    )?;
    body_files.push("body.txt".to_string());
    if let Some(html) = mail_body::extract_html_body(&parsed) {
        write("body.html", html.as_bytes())?;
        body_files.push("body.html".to_string());
    }
    if save_raw {
        write("message.eml", raw)?;
        body_files.push("message.eml".to_string());
    }

    let mut saved = Vec::new();
    let mut errors = Vec::new();
    for attachment in mail_body::collect_attachments(&parsed) {
        let path = unique_attachment_path(&attachments_dir, &attachment.filename);
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("attachment")
            .to_string();
        match std::fs::write(&path, &attachment.bytes) {
            Ok(()) => saved.push(format!("{ATTACHMENTS_DIR}/{file_name}")),
            Err(error) => errors.push(format!("{}: {error}", attachment.filename)),
        }
    }

    Ok(SavedMessage {
        directory: directory.to_path_buf(),
        subject: parsed
            .headers
            .get_first_value("Subject")
            .map(|value| single_line(&value))
            .unwrap_or_else(|| "(no subject)".to_string()),
        date: parsed
            .headers
            .get_first_value("Date")
            .map(|value| format_date_header(&value))
            .unwrap_or_else(|| "(no date)".to_string()),
        body_files,
        attachments: saved,
        errors,
    })
}

fn format_saved_summary(saved: &SavedMessage) -> String {
    let mut lines = vec![
        format!("Email downloaded to: {}", saved.directory.display()),
        format!("Subject: {}", saved.subject),
        format!("Date: {}", saved.date),
        format!("Files: {}", saved.body_files.join(", ")),
        format!("Attachments ({}):", saved.attachments.len()),
    ];
    lines.extend(saved.attachments.iter().map(|path| format!("  - {path}")));
    lines.extend(
        saved
            .errors
            .iter()
            .map(|error| format!("  - Error: {error}")),
    );
    lines.join("\n")
}

/// `<root>/<account>/<mailbox>-<uid>`, with account and mailbox made file-name safe.
fn message_directory(root: &Path, account: &str, mailbox: &str, uid: u32) -> PathBuf {
    root.join(sanitize_attachment_filename(account))
        .join(format!("{}-{uid}", sanitize_attachment_filename(mailbox)))
}

// ── the tools ─────────────────────────────────────────────────────────────────

/// `imap_accounts`: which accounts exist.
pub struct ImapAccountsTool {
    common: ImapToolCommon,
}

#[async_trait]
impl Tool for ImapAccountsTool {
    fn name(&self) -> String {
        "imap_accounts".to_string()
    }

    fn description(&self) -> String {
        "Lists the configured IMAP mail accounts (name, server, user name, default mailbox). \
         Use the name as the `account` of the other imap_* tools."
            .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object", "properties": {} })
    }

    fn read_only(&self) -> bool {
        true
    }

    fn replay_safe(&self) -> bool {
        true
    }

    async fn execute(&self, _params: &serde_json::Value) -> String {
        let accounts = &self.common.config.accounts;
        if accounts.is_empty() {
            return "No IMAP accounts are configured.".to_string();
        }
        let mut lines = vec![format!("{} IMAP account(s):", accounts.len())];
        lines.extend(accounts.iter().map(|(name, account)| {
            format!(
                "- {name}: {} as {} (default mailbox {})",
                account.host, account.username, account.mailbox
            )
        }));
        lines.join("\n")
    }
}

/// `imap_email_list`: newest messages of a mailbox.
pub struct ImapEmailListTool {
    common: ImapToolCommon,
}

#[async_trait]
impl Tool for ImapEmailListTool {
    fn name(&self) -> String {
        "imap_email_list".to_string()
    }

    fn description(&self) -> String {
        "Lists the newest emails of an IMAP mailbox (UID, date, sender, subject, unread marker). \
         Read-only. Filter with unseen_only and a since/before date range; use the UID with \
         imap_email_read or imap_email_download."
            .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        listing_parameters(&self.common, serde_json::json!({}))
    }

    fn read_only(&self) -> bool {
        true
    }

    fn replay_safe(&self) -> bool {
        true
    }

    async fn execute(&self, params: &serde_json::Value) -> String {
        run_listing(&self.common, params, base_criteria(params)).await
    }
}

/// `imap_email_search`: structured filters, not free-form syntax.
pub struct ImapEmailSearchTool {
    common: ImapToolCommon,
}

#[async_trait]
impl Tool for ImapEmailSearchTool {
    fn name(&self) -> String {
        "imap_email_search".to_string()
    }

    fn description(&self) -> String {
        "Searches an IMAP mailbox with structured filters (from, to, subject, text, since, \
         before, unseen_only; all given filters must match; text filters are case-insensitive \
         substrings). Read-only. This is plain IMAP search, not Gmail query syntax."
            .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        let text_filter = |what: &str| serde_json::json!({ "type": "string", "description": format!("Only messages {what}.") });
        listing_parameters(
            &self.common,
            serde_json::json!({
                "from": text_filter("whose sender contains this text"),
                "to": text_filter("whose recipients contain this text"),
                "subject": text_filter("whose subject contains this text"),
                "text": text_filter("containing this text in the header or body"),
            }),
        )
    }

    fn read_only(&self) -> bool {
        true
    }

    fn replay_safe(&self) -> bool {
        true
    }

    async fn execute(&self, params: &serde_json::Value) -> String {
        let criteria = ImapSearchCriteria {
            from: str_param(params, "from").map(str::to_string),
            to: str_param(params, "to").map(str::to_string),
            subject: str_param(params, "subject").map(str::to_string),
            text: str_param(params, "text").map(str::to_string),
            ..base_criteria(params)
        };
        run_listing(&self.common, params, criteria).await
    }
}

/// `imap_email_read`: one message, without marking it read.
pub struct ImapEmailReadTool {
    common: ImapToolCommon,
}

#[async_trait]
impl Tool for ImapEmailReadTool {
    fn name(&self) -> String {
        "imap_email_read".to_string()
    }

    fn description(&self) -> String {
        "Reads one email by UID: sender, recipients, date, subject, attachment list and body \
         text. Read-only: the message keeps its unread state."
            .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "account": self.common.account_property(),
                "mailbox": ImapToolCommon::mailbox_property(),
                "uid": {
                    "type": "integer",
                    "description": "UID of the message, from imap_email_list or imap_email_search.",
                    "minimum": 1,
                },
                "body_limit": {
                    "type": "integer",
                    "description": "Maximum characters of body text (0 omits the body).",
                    "minimum": 0,
                    "default": DEFAULT_BODY_LIMIT,
                },
            },
            "required": ["uid"],
        })
    }

    fn read_only(&self) -> bool {
        true
    }

    fn replay_safe(&self) -> bool {
        true
    }

    async fn execute(&self, params: &serde_json::Value) -> String {
        let uid = match uid_param(params) {
            Ok(uid) => uid,
            Err(error) => return error,
        };
        let body_limit = params
            .get("body_limit")
            .and_then(serde_json::Value::as_u64)
            .map_or(DEFAULT_BODY_LIMIT, |limit| limit as usize);
        let mut opened = match self.common.open(params).await {
            Ok(opened) => opened,
            Err(error) => return error,
        };
        let output = match fetch_full_message(&mut opened.session, uid).await {
            Ok((seen, raw)) => format_message(uid, seen, &raw, body_limit)
                .unwrap_or_else(|error| imap_err(format!("Error: {error}"))),
            Err(error) => imap_err(format!("Error: {error}")),
        };
        opened.close().await;
        output
    }
}

/// `imap_email_download`: one message and its attachments saved to disk.
pub struct ImapEmailDownloadTool {
    common: ImapToolCommon,
}

#[async_trait]
impl Tool for ImapEmailDownloadTool {
    fn name(&self) -> String {
        "imap_email_download".to_string()
    }

    fn description(&self) -> String {
        "Downloads one email by UID to disk: body text/HTML, all attachments and optionally \
         the raw .eml. Returns the folder and file names. Read-only on the mailbox."
            .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "account": self.common.account_property(),
                "mailbox": ImapToolCommon::mailbox_property(),
                "uid": {
                    "type": "integer",
                    "description": "UID of the message, from imap_email_list or imap_email_search.",
                    "minimum": 1,
                },
                "save_raw": {
                    "type": "boolean",
                    "description": "Also save the complete raw message as message.eml.",
                    "default": false,
                },
            },
            "required": ["uid"],
        })
    }

    async fn execute(&self, params: &serde_json::Value) -> String {
        let uid = match uid_param(params) {
            Ok(uid) => uid,
            Err(error) => return error,
        };
        let save_raw = params
            .get("save_raw")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let mut opened = match self.common.open(params).await {
            Ok(opened) => opened,
            Err(error) => return error,
        };
        let fetched = fetch_full_message(&mut opened.session, uid).await;
        let directory = message_directory(
            &self.common.config.download_root(&self.common.workspace),
            &opened.account,
            &opened.mailbox,
            uid,
        );
        opened.close().await;
        let result = fetched.and_then(|(_, raw)| save_message_to_disk(&raw, &directory, save_raw));
        match result {
            Ok(saved) => format_saved_summary(&saved),
            Err(error) => imap_err(format!("Error: {error}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::schema::ImapAccountConfig;
    use serde_json::json;

    const SAMPLE_MESSAGE: &str = "From: =?UTF-8?Q?Jos=C3=A9?= <jose@example.com>\r\n\
To: me@example.com\r\n\
Cc: team@example.com\r\n\
Subject: Quarterly\r\n report\r\n\
Date: Mon, 1 Jun 2026 10:30:00 +0000\r\n\
MIME-Version: 1.0\r\n\
Content-Type: multipart/mixed; boundary=\"b1\"\r\n\r\n\
--b1\r\n\
Content-Type: text/plain; charset=utf-8\r\n\r\n\
Hello, please find the report attached.\r\n\
--b1\r\n\
Content-Type: application/pdf; name=\"../evil.pdf\"\r\n\
Content-Disposition: attachment; filename=\"../evil.pdf\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
SGVsbG8=\r\n\
--b1--\r\n";

    fn account(host: &str, password: &str) -> ImapAccountConfig {
        ImapAccountConfig {
            host: host.into(),
            username: "me@example.com".into(),
            password: password.into(),
            ..ImapAccountConfig::default()
        }
    }

    fn config_with(accounts: &[(&str, ImapAccountConfig)]) -> ImapToolConfig {
        ImapToolConfig {
            enable: true,
            accounts: accounts
                .iter()
                .map(|(name, account)| (name.to_string(), account.clone()))
                .collect(),
            ..ImapToolConfig::default()
        }
    }

    // availability and registration

    #[test]
    fn no_accounts_is_unavailable() {
        let reason = imap_unavailable_reason(&config_with(&[])).unwrap();
        assert!(reason.contains("tools.imap.accounts"));
    }

    #[test]
    fn account_missing_fields_is_unavailable_and_named() {
        let config = config_with(&[("work", account("", ""))]);
        let reason = imap_unavailable_reason(&config).unwrap();
        assert!(reason.contains("'work'"));
        assert!(reason.contains("host"));
        assert!(reason.contains("password"));
    }

    #[test]
    fn unresolved_placeholder_in_password_is_unavailable() {
        let config = config_with(&[("work", account("imap.example.com", "${WORK_IMAP_PASSWORD}"))]);
        let reason = imap_unavailable_reason(&config).unwrap();
        assert!(reason.contains("unresolved"));
        assert!(!reason.contains("WORK_IMAP_PASSWORD}"), "{reason}");
    }

    #[test]
    fn complete_accounts_are_available() {
        let config = config_with(&[
            ("work", account("imap.example.com", "secret")),
            ("personal", account("imap.gmail.com", "app-password")),
        ]);
        assert!(imap_unavailable_reason(&config).is_none());
    }

    #[test]
    fn factory_builds_all_five_tools() {
        let config = config_with(&[("work", account("imap.example.com", "secret"))]);
        let names: Vec<String> = imap_tools(&config, Path::new("."))
            .iter()
            .map(|tool| tool.name())
            .collect();
        assert_eq!(
            names,
            [
                "imap_accounts",
                "imap_email_list",
                "imap_email_search",
                "imap_email_read",
                "imap_email_download"
            ]
        );
    }

    #[test]
    fn only_the_download_tool_writes_files() {
        let config = config_with(&[("work", account("imap.example.com", "secret"))]);
        for tool in imap_tools(&config, Path::new(".")) {
            assert_eq!(
                tool.read_only(),
                tool.name() != "imap_email_download",
                "{}",
                tool.name()
            );
        }
    }

    // parameters

    #[test]
    fn uid_accepts_numbers_and_numeric_strings() {
        assert_eq!(uid_param(&json!({"uid": 42})), Ok(42));
        assert_eq!(uid_param(&json!({"uid": " 42 "})), Ok(42));
    }

    #[test]
    fn uid_rejects_missing_zero_and_garbage() {
        assert!(uid_param(&json!({})).is_err());
        assert!(uid_param(&json!({"uid": 0})).is_err());
        assert!(uid_param(&json!({"uid": "abc"})).is_err());
        assert!(uid_param(&json!({"uid": u64::MAX})).is_err());
    }

    #[test]
    fn limit_defaults_and_is_bounded() {
        assert_eq!(limit_param(&json!({}), 50), Ok(20));
        assert_eq!(limit_param(&json!({}), 5), Ok(5));
        assert_eq!(limit_param(&json!({"limit": 7}), 50), Ok(7));
        assert!(limit_param(&json!({"limit": 0}), 50).is_err());
        assert!(
            limit_param(&json!({"limit": 51}), 50)
                .unwrap_err()
                .contains("50")
        );
    }

    #[test]
    fn base_criteria_reads_the_shared_filters() {
        let criteria = base_criteria(&json!({
            "unseen_only": true, "since": "2026-06-01", "before": " ", "from": "ignored"
        }));
        assert!(criteria.unseen_only);
        assert_eq!(criteria.since.as_deref(), Some("2026-06-01"));
        assert_eq!(criteria.before, None);
        assert_eq!(criteria.from, None);
    }

    #[test]
    fn account_schema_names_valid_accounts() {
        let common = ImapToolCommon::new(
            &config_with(&[("work", account("a", "p")), ("personal", account("b", "p"))]),
            Path::new("."),
        );
        let description = common.account_property()["description"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(description.contains("personal, work"));
    }

    #[test]
    fn listing_schema_caps_limit_at_max_results() {
        let mut config = config_with(&[("work", account("a", "p"))]);
        config.max_results = 7;
        let schema = listing_parameters(
            &ImapToolCommon::new(&config, Path::new(".")),
            json!({"from": {"type": "string"}}),
        );
        assert_eq!(schema["properties"]["limit"]["maximum"], 7);
        assert_eq!(schema["properties"]["limit"]["default"], 7);
        assert!(schema["properties"]["from"].is_object());
    }

    // summaries

    #[test]
    fn header_summary_decodes_and_flattens_fields() {
        let header = "From: =?UTF-8?Q?Jos=C3=A9?= <jose@example.com>\r\nSubject: Quarterly\r\n report\r\nDate: Mon, 1 Jun 2026 10:30:00 +0000\r\n\r\n";
        let summary = summarise_header(9, false, header.as_bytes());
        assert_eq!(summary.from, "José <jose@example.com>");
        assert_eq!(summary.subject, "Quarterly report");
        assert_eq!(summary.date, "2026-06-01 10:30 +0000");
        assert_eq!(
            format_summary_line(&summary),
            "UID 9 | 2026-06-01 10:30 +0000 | José <jose@example.com> | Quarterly report | UNREAD"
        );
    }

    #[test]
    fn header_summary_has_placeholders_for_missing_fields() {
        let summary = summarise_header(1, true, b"X-Other: 1\r\n\r\n");
        assert_eq!(summary.from, "(no sender)");
        assert_eq!(summary.subject, "(no subject)");
        assert_eq!(summary.date, "(no date)");
        assert!(!format_summary_line(&summary).contains("UNREAD"));
    }

    #[test]
    fn unparsable_date_header_is_kept_as_text() {
        assert_eq!(
            format_date_header("  sometime   last week "),
            "sometime last week"
        );
    }

    #[test]
    fn newest_uids_keeps_the_tail() {
        assert_eq!(newest_uids(&[1, 2, 3, 4, 5], 2), &[4, 5]);
        assert_eq!(newest_uids(&[1, 2], 10), &[1, 2]);
        assert!(newest_uids(&[], 3).is_empty());
    }

    #[test]
    fn listing_names_account_mailbox_and_counts() {
        let summaries = vec![summarise_header(2, true, b"Subject: B\r\n\r\n")];
        let text = format_listing("work", "INBOX", &summaries, 5);
        assert!(text.starts_with(
            "Account 'work', mailbox 'INBOX': showing 1 of 5 matching message(s), newest first."
        ));
        assert!(text.contains("UID 2 |"));
        assert_eq!(
            format_listing("work", "INBOX", &[], 0),
            "No messages found in 'INBOX' of account 'work'."
        );
    }

    // reading

    #[test]
    fn read_output_has_headers_attachments_and_body() {
        let text = format_message(7, false, SAMPLE_MESSAGE.as_bytes(), 1000).unwrap();
        assert!(text.contains("UID: 7"));
        assert!(text.contains("From: José <jose@example.com>"));
        assert!(text.contains("Cc: team@example.com"));
        assert!(text.contains("Subject: Quarterly report"));
        assert!(text.contains("Status: unread"));
        assert!(text.contains("Attachments (1):"));
        assert!(text.contains("../evil.pdf (application/pdf, 5 bytes)"));
        assert!(text.contains("Body:\nHello, please find the report attached."));
    }

    #[test]
    fn read_output_truncates_body_to_the_limit() {
        let text = format_message(7, true, SAMPLE_MESSAGE.as_bytes(), 5).unwrap();
        assert!(text.contains("Body:\nHello... (truncated)"));
        assert!(text.contains("Status: read"));
    }

    #[test]
    fn read_output_omits_body_when_limit_is_zero() {
        let text = format_message(7, true, SAMPLE_MESSAGE.as_bytes(), 0).unwrap();
        assert!(text.ends_with("Body:\n"));
    }

    // downloading

    #[test]
    fn download_writes_body_attachment_and_raw_with_safe_names() {
        let root = tempfile::tempdir().unwrap();
        let directory = message_directory(root.path(), "work", "INBOX", 7);
        let saved = save_message_to_disk(SAMPLE_MESSAGE.as_bytes(), &directory, true).unwrap();

        assert_eq!(saved.body_files, ["body.txt", "message.eml"]);
        assert_eq!(
            saved.attachments,
            ["attachments/_evil.pdf"].map(String::from)
        );
        assert!(saved.errors.is_empty());
        assert_eq!(
            std::fs::read(directory.join("attachments").join("_evil.pdf")).unwrap(),
            b"Hello"
        );
        assert!(
            std::fs::read_to_string(directory.join("body.txt"))
                .unwrap()
                .contains("report attached")
        );
        assert_eq!(
            std::fs::read(directory.join("message.eml")).unwrap(),
            SAMPLE_MESSAGE.as_bytes()
        );
        // nothing escaped the target directory
        assert!(!root.path().join("evil.pdf").exists());
        let summary = format_saved_summary(&saved);
        assert!(summary.contains("Attachments (1):"));
        assert!(summary.contains("attachments/_evil.pdf"));
    }

    #[test]
    fn download_skips_raw_unless_asked() {
        let root = tempfile::tempdir().unwrap();
        let saved =
            save_message_to_disk(SAMPLE_MESSAGE.as_bytes(), &root.path().join("m"), false).unwrap();
        assert!(!saved.body_files.contains(&"message.eml".to_string()));
        assert!(!root.path().join("m").join("message.eml").exists());
    }

    #[test]
    fn message_directory_separates_accounts_and_mailboxes() {
        let directory = message_directory(Path::new("/dl"), "work", "[Gmail]/All Mail", 3);
        assert_eq!(
            directory,
            Path::new("/dl").join("work").join("[Gmail]_All Mail-3")
        );
    }

    // accounts tool

    #[tokio::test]
    async fn accounts_tool_lists_names_without_secrets() {
        let config = config_with(&[("work", account("imap.example.com", "s3cret-value"))]);
        let tool = ImapAccountsTool {
            common: ImapToolCommon::new(&config, Path::new(".")),
        };
        let output = tool.execute(&json!({})).await;
        assert!(output.contains("work: imap.example.com as me@example.com"));
        assert!(!output.contains("s3cret-value"));
    }

    #[tokio::test]
    async fn unknown_account_error_lists_valid_names() {
        let config = config_with(&[
            ("work", account("imap.example.com", "p")),
            ("personal", account("imap.gmail.com", "p")),
        ]);
        let tool = ImapEmailListTool {
            common: ImapToolCommon::new(&config, Path::new(".")),
        };
        let output = tool.execute(&json!({"account": "nope"})).await;
        assert!(output.starts_with("Error: unknown IMAP account 'nope'"));
        assert!(output.contains("personal, work"));
    }

    #[tokio::test]
    async fn missing_account_with_several_configured_is_an_error() {
        let config = config_with(&[
            ("work", account("imap.example.com", "p")),
            ("personal", account("imap.gmail.com", "p")),
        ]);
        let tool = ImapEmailReadTool {
            common: ImapToolCommon::new(&config, Path::new(".")),
        };
        let output = tool.execute(&json!({"uid": 1})).await;
        assert!(output.contains("'account' is required"));
    }

    #[tokio::test]
    async fn read_without_uid_is_an_error() {
        let config = config_with(&[("work", account("imap.example.com", "p"))]);
        let tool = ImapEmailReadTool {
            common: ImapToolCommon::new(&config, Path::new(".")),
        };
        assert!(tool.execute(&json!({})).await.contains("uid is required"));
    }
}
