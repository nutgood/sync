//! Outbound email (server.md S-14): the `Mailer` trait and the log, directory and memory
//! implementations.
//!
//! Mail is sent after commit, best effort: a failure is logged and never fails the call.
//! SMTP is out of scope for milestone 1; `DirMailer` writes an outbox that an operator can
//! relay.

#[cfg(not(target_arch = "wasm32"))]
use std::path::PathBuf;
use std::sync::Mutex;

use crate::blob::BoxFut;
#[cfg(not(target_arch = "wasm32"))]
use crate::clock::Clock;
use crate::clock::Ms;
#[cfg(not(target_arch = "wasm32"))]
use crate::ids;

/// One message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Email {
    pub to: String,
    pub subject: String,
    pub text: String,
}

#[derive(Debug, thiserror::Error)]
pub enum MailError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid message: {0}")]
    Invalid(String),
}

pub trait Mailer: Send + Sync + 'static {
    fn send(&self, m: Email) -> BoxFut<'_, Result<(), MailError>>;
}

/// Logs every message with `tracing::info!` (the default, S-15.1 `mail.kind = "log"`).
#[derive(Clone, Copy, Debug, Default)]
pub struct LogMailer;

impl Mailer for LogMailer {
    fn send(&self, m: Email) -> BoxFut<'_, Result<(), MailError>> {
        Box::pin(async move {
            tracing::info!(to = %m.to, subject = %m.subject, "mail:\n{}", m.text);
            Ok(())
        })
    }
}

/// Writes `<dir>/<ms>-<random>.eml` (RFC 5322, text/plain UTF-8).
#[cfg(not(target_arch = "wasm32"))]
pub struct DirMailer {
    dir: PathBuf,
    from: String,
    clock: std::sync::Arc<dyn Clock>,
}

#[cfg(not(target_arch = "wasm32"))]
impl DirMailer {
    /// `from` is the `From:` address (e.g. `fsync@<host>`).
    pub fn new(dir: PathBuf, from: String, clock: std::sync::Arc<dyn Clock>) -> Self {
        DirMailer { dir, from, clock }
    }
}

/// A header-safe single line: CR/LF become spaces.
fn one_line(s: &str) -> String {
    s.chars()
        .map(|c| if c == '\r' || c == '\n' { ' ' } else { c })
        .collect()
}

/// RFC 2047 `B` encoding when the value is not plain printable ASCII.
fn encode_header_value(s: &str) -> String {
    let s = one_line(s);
    if s.bytes().all(|b| (0x20..0x7f).contains(&b)) {
        s
    } else {
        use base64::Engine as _;
        format!(
            "=?utf-8?B?{}?=",
            base64::engine::general_purpose::STANDARD.encode(s.as_bytes())
        )
    }
}

/// Renders an RFC 5322 message with CRLF line endings.
pub fn render_eml(from: &str, m: &Email, now: Ms, message_id: &str) -> Result<String, MailError> {
    if m.to.is_empty() || m.to.contains(['\r', '\n', '<', '>', ',']) {
        return Err(MailError::Invalid(format!("bad recipient {:?}", m.to)));
    }
    let mut out = String::new();
    out.push_str(&format!("From: {}\r\n", one_line(from)));
    out.push_str(&format!("To: {}\r\n", m.to));
    out.push_str(&format!("Subject: {}\r\n", encode_header_value(&m.subject)));
    out.push_str(&format!("Date: {}\r\n", crate::http::imf_fixdate(now)));
    out.push_str(&format!("Message-ID: <{message_id}>\r\n"));
    out.push_str("MIME-Version: 1.0\r\n");
    out.push_str("Content-Type: text/plain; charset=utf-8\r\n");
    out.push_str("Content-Transfer-Encoding: 8bit\r\n\r\n");
    for line in m.text.split('\n') {
        out.push_str(line.trim_end_matches('\r'));
        out.push_str("\r\n");
    }
    Ok(out)
}

#[cfg(not(target_arch = "wasm32"))]
impl Mailer for DirMailer {
    fn send(&self, m: Email) -> BoxFut<'_, Result<(), MailError>> {
        Box::pin(async move {
            let now = self.clock.now_ms();
            let rnd = ids::random_bytes::<8>()
                .map_err(|e| MailError::Invalid(format!("randomness: {e}")))?;
            let name = format!("{now}-{}", hex::encode(rnd));
            let host = self.from.rsplit('@').next().unwrap_or("localhost");
            let eml = render_eml(&self.from, &m, now, &format!("{name}@{host}"))?;
            tokio::fs::create_dir_all(&self.dir).await?;
            let tmp = self.dir.join(format!(".{name}.tmp"));
            tokio::fs::write(&tmp, eml.as_bytes()).await?;
            tokio::fs::rename(&tmp, self.dir.join(format!("{name}.eml"))).await?;
            Ok(())
        })
    }
}

/// Tests: keeps every message in memory.
#[derive(Debug, Default)]
pub struct MemoryMailer {
    sent: Mutex<Vec<Email>>,
}

impl MemoryMailer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Takes (and clears) every message sent so far.
    pub fn take(&self) -> Vec<Email> {
        match self.sent.lock() {
            Ok(mut g) => std::mem::take(&mut *g),
            Err(p) => std::mem::take(&mut *p.into_inner()),
        }
    }
}

impl Mailer for MemoryMailer {
    fn send(&self, m: Email) -> BoxFut<'_, Result<(), MailError>> {
        Box::pin(async move {
            match self.sent.lock() {
                Ok(mut g) => g.push(m),
                Err(p) => p.into_inner().push(m),
            }
            Ok(())
        })
    }
}

/// Message texts (S-14).
pub mod messages {
    use super::Email;

    /// Reset started; contains `effective_at`.
    pub fn reset_started(to: &str, effective_at: &str) -> Email {
        Email {
            to: to.to_string(),
            subject: "Your Sync account reset has started".into(),
            text: format!(
                "A reset of your Sync account was requested.\n\
                 It takes effect at {effective_at}. After that, all data stored with the \
                 old account becomes unreadable.\n\
                 If you did not ask for this, cancel it from any device that holds your \
                 primary key.\n"
            ),
        }
    }

    pub fn reset_cancelled(to: &str) -> Email {
        Email {
            to: to.to_string(),
            subject: "Your Sync account reset was cancelled".into(),
            text: "The pending reset of your Sync account was cancelled.\n".into(),
        }
    }

    pub fn master_blob_fetched(to: &str, at: &str) -> Email {
        Email {
            to: to.to_string(),
            subject: "Your Sync recovery key was used".into(),
            text: format!(
                "At {at}, a device fetched your account's recovery data to sign in with \
                 your master key.\n\
                 If this was not you, remove unknown devices and issue a new master key.\n"
            ),
        }
    }

    /// Invitation: subject `"<inviter email> invited you to <name or namespace>"`, body
    /// with the link on its own line.
    pub fn invitation(to: &str, inviter_email: &str, space_name: &str, link: &str) -> Email {
        Email {
            to: to.to_string(),
            subject: format!("{inviter_email} invited you to {space_name}"),
            text: format!(
                "{inviter_email} invited you to {space_name}.\n\
                 Open this invitation in the application:\n\
                 {link}\n"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::ManualClock;

    /// server.md S-14: DirMailer writes `<dir>/<ms>-<random>.eml`, RFC 5322 with a
    /// text/plain UTF-8 body; header injection is neutralized.
    #[tokio::test]
    async fn dir_mailer_writes_eml() {
        let d = tempfile::tempdir().unwrap();
        let clock = ManualClock::new(1_765_000_000_123);
        let m = DirMailer::new(d.path().join("out"), "fsync@example.org".into(), clock);
        m.send(messages::invitation(
            "bob@example.org",
            "alice@example.org",
            "Ünïcode\r\nBcc: evil@x",
            "https://sync.example.org/invite/00",
        ))
        .await
        .unwrap();
        let files: Vec<_> = std::fs::read_dir(d.path().join("out"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(files.len(), 1);
        assert!(files[0].starts_with("1765000000123-") && files[0].ends_with(".eml"));
        let s = std::fs::read_to_string(d.path().join("out").join(&files[0])).unwrap();
        assert!(s.contains("To: bob@example.org\r\n"));
        assert!(s.contains("Subject: =?utf-8?B?"));
        let headers = s.split("\r\n\r\n").next().unwrap();
        assert!(!headers.contains("\r\nBcc:"), "no header injection");
        assert!(s.contains("\r\nhttps://sync.example.org/invite/00\r\n"));
        assert!(s.contains("Content-Type: text/plain; charset=utf-8"));

        // A recipient that would inject headers is refused.
        let bad = Email {
            to: "a@b\r\nBcc: c@d".into(),
            subject: "x".into(),
            text: "y".into(),
        };
        assert!(m.send(bad).await.is_err());
    }

    #[tokio::test]
    async fn memory_mailer_take() {
        let m = MemoryMailer::new();
        m.send(messages::reset_cancelled("a@b.c")).await.unwrap();
        let got = m.take();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].to, "a@b.c");
        assert!(m.take().is_empty());
        LogMailer.send(got[0].clone()).await.unwrap();
    }
}
