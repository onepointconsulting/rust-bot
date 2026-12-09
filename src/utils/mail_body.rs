//! Readable text and attachment discovery for parsed RFC 822 messages, shared by the
//! Email channel and the IMAP tools.

use mailparse::{DispositionType, ParsedMail};

/// Whether the message root is a `multipart/*` container.
pub fn is_multipart(parsed: &ParsedMail<'_>) -> bool {
    parsed.ctype.mimetype.starts_with("multipart/")
}

/// HTML converted to Markdown-ish plain text.
pub fn html_to_text(raw_html: &str) -> String {
    html2md::parse_html(raw_html)
}

/// Best-effort extraction of readable body text: the `text/plain` parts if there are
/// any, else the `text/html` parts converted to text. Attachments are skipped.
pub fn extract_text_body(parsed: &ParsedMail<'_>) -> String {
    if is_multipart(parsed) {
        let mut plain_parts: Vec<String> = Vec::new();
        let mut html_parts: Vec<String> = Vec::new();

        for part in parsed.parts() {
            if part.get_content_disposition().disposition == DispositionType::Attachment {
                continue;
            }

            let content_type = part.ctype.mimetype.as_str();
            let Ok(payload) = part.get_body() else {
                continue;
            };

            match content_type {
                "text/plain" => plain_parts.push(payload),
                "text/html" => html_parts.push(payload),
                _ => {}
            }
        }

        if !plain_parts.is_empty() {
            return plain_parts.join("\n\n").trim().to_string();
        }
        if !html_parts.is_empty() {
            return html_to_text(&html_parts.join("\n\n")).trim().to_string();
        }
        return String::new();
    }

    let Ok(payload) = parsed.get_body() else {
        return String::new();
    };

    if parsed.ctype.mimetype == "text/html" {
        html_to_text(&payload).trim().to_string()
    } else {
        payload.trim().to_string()
    }
}

/// The first `text/html` part that is not an attachment, as decoded text.
pub fn extract_html_body(parsed: &ParsedMail<'_>) -> Option<String> {
    parsed
        .parts()
        .filter(|part| part.get_content_disposition().disposition != DispositionType::Attachment)
        .filter(|part| part.ctype.mimetype == "text/html")
        .find_map(|part| part.get_body().ok())
}

/// One attachment of a message: its (unsanitised) file name and decoded bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailAttachment {
    pub filename: String,
    pub content_type: String,
    pub bytes: Vec<u8>,
}

/// Every attachment of the message, in order. A part counts when its disposition is
/// `attachment`, or it is neither `text/*` body nor `multipart/*` and has a file name
/// (inline images, for example). Unnamed ones are called `attachment-N`.
pub fn collect_attachments(parsed: &ParsedMail<'_>) -> Vec<MailAttachment> {
    let mut attachments = Vec::new();
    for part in parsed.parts() {
        let mimetype = part.ctype.mimetype.as_str();
        if mimetype.starts_with("multipart/") {
            continue;
        }
        let disposition = part.get_content_disposition();
        let declared_name = disposition
            .params
            .get("filename")
            .or_else(|| part.ctype.params.get("name"))
            .cloned();
        let is_attachment = disposition.disposition == DispositionType::Attachment
            || (declared_name.is_some() && !mimetype.starts_with("text/"))
            || (declared_name.is_some() && disposition.disposition == DispositionType::Inline);
        if !is_attachment {
            continue;
        }
        let Ok(bytes) = part.get_body_raw() else {
            continue;
        };
        let filename =
            declared_name.unwrap_or_else(|| format!("attachment-{}", attachments.len() + 1));
        attachments.push(MailAttachment {
            filename,
            content_type: mimetype.to_string(),
            bytes,
        });
    }
    attachments
}

#[cfg(test)]
mod tests {
    use super::*;
    use mailparse::parse_mail;

    const MULTIPART_WITH_ATTACHMENT: &str = "From: a@example.com\r\n\
Subject: Report\r\n\
MIME-Version: 1.0\r\n\
Content-Type: multipart/mixed; boundary=\"b1\"\r\n\r\n\
--b1\r\n\
Content-Type: text/plain; charset=utf-8\r\n\r\n\
Hello body\r\n\
--b1\r\n\
Content-Type: application/pdf; name=\"report.pdf\"\r\n\
Content-Disposition: attachment; filename=\"report.pdf\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
SGVsbG8=\r\n\
--b1--\r\n";

    #[test]
    fn plain_message_body_is_returned() {
        let raw = "Subject: Hi\r\nContent-Type: text/plain\r\n\r\nJust text\r\n";
        let parsed = parse_mail(raw.as_bytes()).unwrap();
        assert_eq!(extract_text_body(&parsed), "Just text");
    }

    #[test]
    fn multipart_body_skips_attachment() {
        let parsed = parse_mail(MULTIPART_WITH_ATTACHMENT.as_bytes()).unwrap();
        assert_eq!(extract_text_body(&parsed), "Hello body");
    }

    #[test]
    fn attachments_are_decoded_with_their_names() {
        let parsed = parse_mail(MULTIPART_WITH_ATTACHMENT.as_bytes()).unwrap();
        let attachments = collect_attachments(&parsed);
        assert_eq!(attachments.len(), 1);
        assert_eq!(attachments[0].filename, "report.pdf");
        assert_eq!(attachments[0].content_type, "application/pdf");
        assert_eq!(attachments[0].bytes, b"Hello");
    }

    #[test]
    fn message_without_attachments_yields_none() {
        let raw = "Subject: Hi\r\nContent-Type: text/plain\r\n\r\nJust text\r\n";
        let parsed = parse_mail(raw.as_bytes()).unwrap();
        assert!(collect_attachments(&parsed).is_empty());
    }

    #[test]
    fn html_body_is_found_when_present() {
        let raw = "Content-Type: multipart/alternative; boundary=\"x\"\r\n\r\n\
--x\r\nContent-Type: text/plain\r\n\r\nplain\r\n\
--x\r\nContent-Type: text/html\r\n\r\n<p>rich</p>\r\n--x--\r\n";
        let parsed = parse_mail(raw.as_bytes()).unwrap();
        assert!(extract_html_body(&parsed).unwrap().contains("<p>rich</p>"));
    }
}
