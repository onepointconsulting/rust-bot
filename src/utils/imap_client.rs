//! Shared IMAP client used by the Email channel and the read-only IMAP tools.
//!
//! The client speaks plain TCP or implicit TLS and is driven by a small
//! [`ImapCredentials`] value, so it does not depend on any particular config
//! struct. Besides the connection types this module holds the pure helpers that
//! build IMAP command text ([`quote_imap_string`], [`uid_set`],
//! [`ImapSearchCriteria`]), which are unit tested without a server.

use async_imap::{Client, Session};
use chrono::NaiveDate;
use futures::TryStreamExt;
use native_tls::TlsConnector as NativeTlsConnector;
use tokio::net::TcpStream;
use tokio_native_tls::{TlsConnector, TlsStream};

use crate::{channels::types::MessageBytes, config::channels::EmailConfig};

type ImapTlsStream = TlsStream<TcpStream>;

/// Everything needed to open and authenticate one IMAP connection.
#[derive(Clone)]
pub struct ImapCredentials {
    pub host: String,
    pub port: u16,
    /// Connect over implicit TLS (IMAPS, usually port 993) instead of plain TCP.
    pub tls: bool,
    pub username: String,
    pub password: String,
}

// Hand-written so that the password can never reach a log line or a panic message.
impl std::fmt::Debug for ImapCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImapCredentials")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("tls", &self.tls)
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .finish()
    }
}

impl From<&EmailConfig> for ImapCredentials {
    /// The IMAP half of the Email channel's settings.
    fn from(config: &EmailConfig) -> Self {
        Self {
            host: config.imap_host.clone(),
            port: config.imap_port,
            tls: config.imap_use_ssl,
            username: config.imap_username.clone(),
            password: config.imap_password.clone(),
        }
    }
}

/// Unauthenticated IMAP client over plain TCP or implicit TLS.
#[allow(clippy::large_enum_variant)]
pub enum ImapClient {
    Plain(Client<TcpStream>),
    Tls(Client<ImapTlsStream>),
}

/// Authenticated IMAP session over plain TCP or implicit TLS.
#[allow(clippy::large_enum_variant)]
pub enum ImapSession {
    Plain(Session<TcpStream>),
    Tls(Session<ImapTlsStream>),
}

/// One message returned by [`ImapSession::uid_fetch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImapFetchedMessage {
    pub uid: u32,
    /// Whether the `\Seen` flag is set.
    pub seen: bool,
    /// Raw header block (`BODY.PEEK[HEADER]`), when it was requested.
    pub header: Option<Vec<u8>>,
    /// Raw RFC 822 message (`BODY.PEEK[]`), when it was requested.
    pub body: Option<Vec<u8>>,
}

/// Run `$body` against the concrete session of either transport, binding it to `$session`.
macro_rules! on_session {
    ($self:expr, $session:ident => $body:expr) => {
        match $self {
            ImapSession::Plain($session) => $body,
            ImapSession::Tls($session) => $body,
        }
    };
}

/// Open a connection to the server and read its greeting. Does not log in.
pub async fn connect_imap_client(credentials: &ImapCredentials) -> Result<ImapClient, String> {
    let addr = (credentials.host.as_str(), credentials.port);
    let tcp = TcpStream::connect(addr).await.map_err(|e| e.to_string())?;
    if credentials.tls {
        let tls = TlsConnector::from(NativeTlsConnector::new().map_err(|e| e.to_string())?);
        let tls_stream = tls
            .connect(credentials.host.as_str(), tcp)
            .await
            .map_err(|e| e.to_string())?;
        let mut client = Client::new(tls_stream);
        read_greeting(&mut client).await?;
        Ok(ImapClient::Tls(client))
    } else {
        let mut client = Client::new(tcp);
        read_greeting(&mut client).await?;
        Ok(ImapClient::Plain(client))
    }
}

/// Consume the server's untagged greeting line.
async fn read_greeting<T>(client: &mut Client<T>) -> Result<(), String>
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + std::fmt::Debug + Send,
{
    client
        .read_response()
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "IMAP server closed before greeting".to_string())?;
    Ok(())
}

/// Connect and log in, returning an authenticated session.
pub async fn open_imap_session(credentials: &ImapCredentials) -> Result<ImapSession, String> {
    connect_imap_client(credentials)
        .await?
        .login(credentials)
        .await
}

impl ImapClient {
    /// Authenticate with the credentials' username and password.
    pub async fn login(self, credentials: &ImapCredentials) -> Result<ImapSession, String> {
        match self {
            ImapClient::Plain(client) => client
                .login(&credentials.username, &credentials.password)
                .await
                .map(ImapSession::Plain)
                .map_err(|(e, _)| e.to_string()),
            ImapClient::Tls(client) => client
                .login(&credentials.username, &credentials.password)
                .await
                .map(ImapSession::Tls)
                .map_err(|(e, _)| e.to_string()),
        }
    }
}

impl ImapSession {
    /// `SELECT` the mailbox. Use [`Self::examine_mailbox`] when nothing may change.
    pub async fn select_mailbox(&mut self, mailbox: &str) -> Result<(), String> {
        on_session!(self, session => session
            .select(mailbox)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string()))
    }

    /// `EXAMINE` the mailbox: open it read-only, so no flag can be changed.
    pub async fn examine_mailbox(&mut self, mailbox: &str) -> Result<(), String> {
        on_session!(self, session => session
            .examine(mailbox)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string()))
    }

    /// `SEARCH` by message sequence number; an empty `criteria` means `ALL`.
    pub async fn search(
        &mut self,
        criteria: &[&str],
    ) -> Result<std::collections::HashSet<u32>, String> {
        let query = if criteria.is_empty() {
            "ALL".to_string()
        } else {
            criteria.join(" ")
        };
        on_session!(self, session => session
            .search(query.as_str())
            .await
            .map_err(|e| e.to_string()))
    }

    /// `UID SEARCH` with an already-built `query` (see [`ImapSearchCriteria::to_query`]).
    /// The UIDs come back in ascending order.
    pub async fn uid_search(&mut self, query: &str) -> Result<Vec<u32>, String> {
        let found = on_session!(self, session => session
            .uid_search(query)
            .await
            .map_err(|e| e.to_string()))?;
        let mut uids: Vec<u32> = found.into_iter().collect();
        uids.sort_unstable();
        Ok(uids)
    }

    /// `FETCH` one message by sequence number (Email channel).
    pub async fn fetch(&mut self, imap_id: u32, query: &str) -> Result<MessageBytes, String> {
        let imap_id_str = imap_id.to_string();
        let fetches = on_session!(self, session => {
            let stream = session
                .fetch(&imap_id_str, query)
                .await
                .map_err(|e| e.to_string())?;
            stream
                .try_collect::<Vec<_>>()
                .await
                .map_err(|e| e.to_string())?
        });

        let fetch = fetches
            .into_iter()
            .next()
            .ok_or_else(|| format!("IMAP FETCH returned no message for id {imap_id}"))?;

        let uid = fetch
            .uid
            .ok_or_else(|| format!("IMAP FETCH missing UID for id {imap_id}"))?;
        let bytes = fetch
            .body()
            .ok_or_else(|| format!("IMAP FETCH missing body for id {imap_id}"))?
            .to_vec();

        Ok(MessageBytes::new(uid, bytes))
    }

    /// `UID FETCH` of `uid_set` (see [`uid_set`]) with the given item `query`, for
    /// example `(UID FLAGS BODY.PEEK[HEADER])`. Use `BODY.PEEK`, never `BODY`, to
    /// keep the `\Seen` flag untouched.
    pub async fn uid_fetch(
        &mut self,
        uid_set: &str,
        query: &str,
    ) -> Result<Vec<ImapFetchedMessage>, String> {
        let fetches = on_session!(self, session => {
            let stream = session
                .uid_fetch(uid_set, query)
                .await
                .map_err(|e| e.to_string())?;
            stream
                .try_collect::<Vec<_>>()
                .await
                .map_err(|e| e.to_string())?
        });
        Ok(fetches
            .iter()
            .filter_map(|fetch| {
                Some(ImapFetchedMessage {
                    uid: fetch.uid?,
                    seen: fetch
                        .flags()
                        .any(|flag| matches!(flag, async_imap::types::Flag::Seen)),
                    header: fetch.header().map(<[u8]>::to_vec),
                    body: fetch.body().map(<[u8]>::to_vec),
                })
            })
            .collect())
    }

    /// Mark message(s) with IMAP flags via `UID STORE` (e.g. `+FLAGS (\\Seen)`).
    pub async fn uid_store(&mut self, uid: u32, query: &str) -> Result<(), String> {
        let uid_str = uid.to_string();
        on_session!(self, session => {
            let stream = session
                .uid_store(&uid_str, query)
                .await
                .map_err(|e| e.to_string())?;
            stream
                .try_collect::<Vec<_>>()
                .await
                .map_err(|e| e.to_string())?;
        });
        Ok(())
    }

    pub async fn logout(&mut self) -> Result<(), String> {
        on_session!(self, session => session.logout().await.map_err(|e| e.to_string()))
    }
}

/// Comma-separated UID set for `UID FETCH`, e.g. `[3, 9]` → `"3,9"`.
pub fn uid_set(uids: &[u32]) -> String {
    uids.iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

/// `value` as an IMAP quoted string (`"..."`), with `\` and `"` escaped.
///
/// Refuses CR, LF and NUL, which a quoted string cannot carry and which would let
/// a search term end the command and start another.
pub fn quote_imap_string(value: &str) -> Result<String, String> {
    if value.chars().any(|c| matches!(c, '\r' | '\n' | '\0')) {
        return Err("search text must not contain line breaks or NUL characters".to_string());
    }
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    Ok(format!("\"{escaped}\""))
}

/// A date in the `1-Jan-2026` form IMAP SEARCH expects, from `YYYY-MM-DD`.
pub fn format_imap_date(iso_date: &str) -> Result<String, String> {
    let date = NaiveDate::parse_from_str(iso_date.trim(), "%Y-%m-%d")
        .map_err(|_| format!("invalid date '{iso_date}' (expected YYYY-MM-DD)"))?;
    Ok(date.format("%-d-%b-%Y").to_string())
}

/// Structured IMAP SEARCH filters. Every set filter must match (logical AND);
/// text filters match as case-insensitive substrings on the server.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImapSearchCriteria {
    /// Only messages without the `\Seen` flag.
    pub unseen_only: bool,
    pub from: Option<String>,
    pub to: Option<String>,
    pub subject: Option<String>,
    /// Matches anywhere in the header or body.
    pub text: Option<String>,
    /// Sent on or after this `YYYY-MM-DD` date (`SINCE`).
    pub since: Option<String>,
    /// Sent before this `YYYY-MM-DD` date (`BEFORE`).
    pub before: Option<String>,
}

impl ImapSearchCriteria {
    /// The SEARCH command arguments, `ALL` when no filter is set.
    ///
    /// Adds `CHARSET UTF-8` when a text filter holds non-ASCII characters, which
    /// the servers this tool targets accept (best effort for others).
    pub fn to_query(&self) -> Result<String, String> {
        let mut tokens: Vec<String> = Vec::new();
        let mut needs_utf8 = false;
        if self.unseen_only {
            tokens.push("UNSEEN".to_string());
        }
        for (keyword, value) in [
            ("FROM", &self.from),
            ("TO", &self.to),
            ("SUBJECT", &self.subject),
            ("TEXT", &self.text),
        ] {
            if let Some(value) = value.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
                needs_utf8 |= !value.is_ascii();
                tokens.push(format!("{keyword} {}", quote_imap_string(value)?));
            }
        }
        for (keyword, value) in [("SINCE", &self.since), ("BEFORE", &self.before)] {
            if let Some(value) = value.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
                tokens.push(format!("{keyword} {}", format_imap_date(value)?));
            }
        }
        if tokens.is_empty() {
            return Ok("ALL".to_string());
        }
        let query = tokens.join(" ");
        Ok(if needs_utf8 {
            format!("CHARSET UTF-8 {query}")
        } else {
            query
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_output_hides_the_password() {
        let credentials = ImapCredentials {
            host: "imap.example.com".into(),
            port: 993,
            tls: true,
            username: "me@example.com".into(),
            password: "hunter2".into(),
        };
        let text = format!("{credentials:?}");
        assert!(!text.contains("hunter2"));
        assert!(text.contains("imap.example.com"));
    }

    #[test]
    fn credentials_come_from_the_email_config() {
        let config = EmailConfig {
            imap_host: "imap.example.com".into(),
            imap_port: 143,
            imap_use_ssl: false,
            imap_username: "bot".into(),
            imap_password: "pw".into(),
            ..EmailConfig::default()
        };
        let credentials = ImapCredentials::from(&config);
        assert_eq!(credentials.host, "imap.example.com");
        assert_eq!(credentials.port, 143);
        assert!(!credentials.tls);
        assert_eq!(credentials.username, "bot");
        assert_eq!(credentials.password, "pw");
    }

    #[test]
    fn uid_set_joins_with_commas() {
        assert_eq!(uid_set(&[]), "");
        assert_eq!(uid_set(&[7]), "7");
        assert_eq!(uid_set(&[3, 9, 12]), "3,9,12");
    }

    #[test]
    fn quote_escapes_backslash_and_quote() {
        assert_eq!(quote_imap_string(r#"a"b\c"#).unwrap(), r#""a\"b\\c""#);
    }

    #[test]
    fn quote_rejects_command_injection() {
        assert!(quote_imap_string("x\r\nA1 DELETE INBOX").is_err());
        assert!(quote_imap_string("x\0y").is_err());
    }

    #[test]
    fn imap_date_uses_day_month_name_year() {
        assert_eq!(format_imap_date("2026-01-05").unwrap(), "5-Jan-2026");
        assert_eq!(format_imap_date(" 2026-12-31 ").unwrap(), "31-Dec-2026");
        assert!(format_imap_date("05/01/2026").is_err());
    }

    #[test]
    fn empty_criteria_search_everything() {
        assert_eq!(ImapSearchCriteria::default().to_query().unwrap(), "ALL");
    }

    #[test]
    fn criteria_combine_with_and_semantics() {
        let criteria = ImapSearchCriteria {
            unseen_only: true,
            from: Some("alice@example.com".into()),
            subject: Some("Invoice".into()),
            since: Some("2026-06-01".into()),
            before: Some("2026-07-01".into()),
            ..Default::default()
        };
        assert_eq!(
            criteria.to_query().unwrap(),
            "UNSEEN FROM \"alice@example.com\" SUBJECT \"Invoice\" SINCE 1-Jun-2026 BEFORE 1-Jul-2026"
        );
    }

    #[test]
    fn blank_filters_are_ignored() {
        let criteria = ImapSearchCriteria {
            from: Some("   ".into()),
            ..Default::default()
        };
        assert_eq!(criteria.to_query().unwrap(), "ALL");
    }

    #[test]
    fn non_ascii_text_requests_utf8_charset() {
        let criteria = ImapSearchCriteria {
            text: Some("café".into()),
            ..Default::default()
        };
        assert_eq!(criteria.to_query().unwrap(), "CHARSET UTF-8 TEXT \"café\"");
    }

    #[test]
    fn criteria_reject_bad_dates_and_injection() {
        let bad_date = ImapSearchCriteria {
            since: Some("yesterday".into()),
            ..Default::default()
        };
        assert!(bad_date.to_query().unwrap_err().contains("invalid date"));
        let injection = ImapSearchCriteria {
            subject: Some("a\r\nb".into()),
            ..Default::default()
        };
        assert!(injection.to_query().is_err());
    }
}
