//! Plain-language summaries of what went wrong, for people who will only ever
//! see a notification, never the log.
//!
//! Errors keep their technical messages for the log. Where the cause is a
//! common one (a refused login, no internet, put.io having trouble, a full
//! disk, rclone missing), [`summary`] says so in plain words instead.

use std::fmt;
use std::io;

/// A cause [`summary`] can put in plain words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// put.io refused the token.
    LoginRejected,
    /// No token is set up.
    NoLogin,
    /// put.io answered with a server error or kept throttling.
    PutioTrouble,
    /// rclone is not installed, or not where the configuration says.
    RcloneMissing,
}

/// An error whose cause is known. Displays as its technical message.
#[derive(Debug)]
pub struct Problem {
    kind: Kind,
    detail: String,
}

impl Problem {
    pub fn new(kind: Kind, detail: impl Into<String>) -> Problem {
        Problem {
            kind,
            detail: detail.into(),
        }
    }

    pub fn kind(&self) -> Kind {
        self.kind
    }

    /// The error for a failed put.io API response: a [`Problem`] when the
    /// status is a known cause, otherwise just `detail`.
    pub fn from_status(status: reqwest::StatusCode, detail: String) -> anyhow::Error {
        let kind = if status == reqwest::StatusCode::UNAUTHORIZED {
            Some(Kind::LoginRejected)
        } else if status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
            Some(Kind::PutioTrouble)
        } else {
            None
        };
        match kind {
            Some(kind) => Problem::new(kind, detail).into(),
            None => anyhow::Error::msg(detail),
        }
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.detail)
    }
}

impl std::error::Error for Problem {}

/// One or two short sentences saying what went wrong and, where there is
/// one, what to do about it.
pub fn summary(error: &anyhow::Error) -> String {
    for cause in error.chain() {
        if let Some(problem) = cause.downcast_ref::<Problem>() {
            return match problem.kind {
                Kind::LoginRejected => {
                    "put.io did not accept the saved login. Save a new put.io token.".into()
                }
                Kind::NoLogin => "No put.io login is set up. Save a put.io token.".into(),
                Kind::PutioTrouble => {
                    "put.io is having trouble right now. putio will try again on its next run."
                        .into()
                }
                Kind::RcloneMissing => {
                    "rclone, which putio downloads with, is not installed.".into()
                }
            };
        }
        if let Some(e) = cause.downcast_ref::<reqwest::Error>() {
            if e.is_connect() || e.is_timeout() {
                return "Could not reach put.io. Is this computer online?".into();
            }
        }
        if let Some(e) = cause.downcast_ref::<io::Error>() {
            if e.kind() == io::ErrorKind::StorageFull {
                return "The disk is full. Free up some space.".into();
            }
        }
    }
    let text = format!("{:#}", error);
    format!(
        "Sync failed: {}",
        text.lines()
            .next()
            .unwrap_or_default()
            .trim_end_matches(':')
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_causes_are_put_plainly_even_under_context() {
        let err = Problem::from_status(reqwest::StatusCode::UNAUTHORIZED, "invalid_grant".into())
            .context("listing folder 123456789");
        assert!(summary(&err).contains("did not accept the saved login"));

        let err = Problem::from_status(reqwest::StatusCode::BAD_GATEWAY, "HTTP 502".into());
        assert!(summary(&err).contains("having trouble"));
        let err = Problem::from_status(reqwest::StatusCode::TOO_MANY_REQUESTS, "slow".into());
        assert!(summary(&err).contains("having trouble"));

        let err = anyhow::Error::new(Problem::new(Kind::RcloneMissing, "rclone was not found"));
        assert!(summary(&err).contains("not installed"));

        let full = io::Error::new(io::ErrorKind::StorageFull, "No space left on device");
        let err = anyhow::Error::new(full).context("writing /media/tv/a.mkv");
        assert!(summary(&err).contains("disk is full"));
    }

    #[test]
    fn other_statuses_keep_their_message() {
        let err = Problem::from_status(reqwest::StatusCode::NOT_FOUND, "File not found.".into());
        assert!(err.downcast_ref::<Problem>().is_none());
        assert_eq!(summary(&err), "Sync failed: File not found.");
    }

    #[test]
    fn anything_else_shows_its_first_line() {
        let err = anyhow::anyhow!("boom\nmore detail").context("downloading Inbox");
        assert_eq!(summary(&err), "Sync failed: downloading Inbox: boom");
    }
}
