# IMAP tools (read-only email)

An optional set of read-only email tools that works with any provider that offers IMAP, with
**several named accounts** (for example `work` and `personal`). It needs no Google Cloud app, so
there is no Google verification and no user cap, unlike the [Gmail tools](GMAIL_SUPPORT.md).

The tools can never change a mailbox: mailboxes are opened read-only (`EXAMINE`) and messages are
fetched with `BODY.PEEK`, so reading a message does **not** mark it as read. Sending is out of
scope; use `gmail_email_send` or the Email channel for that.

| Tool | What it does |
| --- | --- |
| `imap_accounts` | Lists the configured account names (host, user name, default mailbox; never passwords). |
| `imap_email_list` | Newest messages of a mailbox: UID, date, sender, subject, unread marker. Filters: `unseen_only`, `since`, `before`, `limit`. |
| `imap_email_search` | The same listing with structured filters: `from`, `to`, `subject`, `text` (substring match, all given filters must match). This is plain IMAP search, not Gmail query syntax. |
| `imap_email_read` | One message by UID: headers, attachment list and body text (`body_limit`, default 5000 characters). |
| `imap_email_download` | One message by UID saved to disk: `body.txt`, `body.html` when present, every attachment, and the raw `message.eml` with `save_raw`. |

Every tool except `imap_accounts` takes `account` (optional when exactly one is configured) and
`mailbox` (default: the account's `mailbox`, usually `INBOX`). Each call opens its own connection
and logs out afterwards.

## Configuration

Add the accounts to the config file under `tools.imap` and switch the tools on:

```json
{
  "tools": {
    "imap": {
      "enable": true,
      "maxResults": 20,
      "downloadDir": "",
      "accounts": {
        "work": {
          "host": "imap.example.com",
          "username": "me@example.com",
          "password": "${WORK_IMAP_PASSWORD}"
        },
        "personal": {
          "host": "imap.gmail.com",
          "port": 993,
          "tls": true,
          "username": "me@gmail.com",
          "password": "${GMAIL_APP_PASSWORD}",
          "mailbox": "INBOX"
        }
      }
    }
  }
}
```

- `enable` (default `false`) can also be switched on the Tools page; **accounts are edited in the
  config file only** for now.
- `maxResults` (default 20) caps `limit` for list and search.
- `downloadDir`: where downloads go, as `<downloadDir>/<account>/<mailbox>-<uid>/`. Blank means
  `emails/imap` inside the workspace.
- Account fields: `host`, `username`, `password` are required; `port` defaults to 993, `tls` to
  `true` (implicit TLS; plain IMAP on port 143 is available with `"tls": false` but sends the
  password unencrypted), `mailbox` to `INBOX`.
- `${VAR}` in the password reads an environment variable, as everywhere in the config. Prefer it to
  storing the password in the file. Passwords are never written to logs or shown on the Tools page.

When the tools are enabled but no account is configured, an account lacks a host, user name or
password, or a `${VAR}` is unresolved, the agent starts without the IMAP tools and shows a warning
instead of exiting.

## Provider notes

- **Gmail**: turn on 2-Step Verification, create an [app password](https://myaccount.google.com/apppasswords)
  and use it as `password`, with `imap.gmail.com`. Your normal password does not work.
  Google Workspace accounts may have app passwords disabled by their administrator.
- **iCloud, Fastmail, Yahoo and most other providers**: also require an app-specific password.
- **Microsoft 365 / Outlook.com**: Microsoft has turned off password ("basic") authentication for
  IMAP, so these accounts **cannot be used yet**. They need OAuth 2.0 (XOAUTH2), which is a planned
  follow-up. Use the Gmail tools or another provider meanwhile.

## Limits

Read-only: no sending, deleting, flagging or moving messages. No XOAUTH2, no IDLE/push. Searching
with non-ASCII text uses `CHARSET UTF-8`, which most servers accept but a few reject.
