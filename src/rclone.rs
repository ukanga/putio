//! Downloading put.io files with rclone.
//!
//! rclone does the transfer: several streams per file, retries, and a check
//! against put.io's checksum. It writes to a temporary name and renames only
//! once the file is complete and checked, so a file at the destination path is
//! always whole.
//!
//! rclone is run with an in-memory configuration and none of the caller's
//! `RCLONE_*` variables, so a user's own rclone setup can neither change how
//! it downloads nor be changed by it. The token reaches rclone through its
//! environment, never its arguments, which other users can list.
//!
//! rclone runs at its most detailed log level, but only some of what it says
//! reaches putio's log: its errors and notices as they are, and its retries
//! (throttling by put.io, dropped connections) as warnings, so they can be
//! counted. Everything else is dropped. The token is masked in whatever is
//! passed on.

use crate::config::RcloneConfig;
use crate::problem::{Kind, Problem};
use crate::token::Token;
use anyhow::{bail, Context, Result};
use log::{debug, warn};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Where to look for rclone after the configured path, the directory `putio`
/// runs from and `PATH`. launchd jobs get a minimal `PATH` without Homebrew's.
const FALLBACK_DIRS: [&str; 2] = ["/opt/homebrew/bin", "/usr/local/bin"];

/// A way to run rclone against put.io.
pub struct Rclone {
    program: PathBuf,
    streams: u32,
    token: Token,
}

impl Rclone {
    /// Find rclone and get ready to download with `token`.
    pub fn new(settings: &RcloneConfig, token: &Token) -> Result<Rclone> {
        let program = match &settings.path {
            Some(path) if path.is_file() => path.clone(),
            Some(path) => {
                return Err(Problem::new(
                    Kind::RcloneMissing,
                    format!("rclone was not found at {}", path.display()),
                )
                .into())
            }
            None => find_program()?,
        };
        debug!("Using rclone at {}", program.display());
        Ok(Rclone {
            program,
            streams: settings.streams,
            token: token.clone(),
        })
    }

    /// The rclone program that runs.
    pub fn program(&self) -> &Path {
        &self.program
    }

    /// Download the put.io file at `remote_path` (from put.io's top level,
    /// as [`remote_path`] builds it) to `dest`.
    pub fn copy(&self, remote_path: &str, dest: &Path) -> Result<()> {
        let mut child = self
            .command(remote_path, dest)
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("running {}", self.program.display()))?;
        if let Some(stderr) = child.stderr.take() {
            for line in BufReader::new(stderr).lines() {
                let Ok(line) = line else { break };
                match triage(&line) {
                    Some(Said::Retry(text)) => {
                        warn!("rclone: {}", mask_secrets(text, self.token.expose()))
                    }
                    Some(Said::Problem(text)) => {
                        eprintln!("rclone: {}", mask_secrets(text, self.token.expose()))
                    }
                    None => {}
                }
            }
        }
        let status = child
            .wait()
            .with_context(|| format!("running {}", self.program.display()))?;
        if !status.success() {
            bail!(
                "rclone could not download {} ({}); its messages are above",
                remote_path,
                status
            );
        }
        Ok(())
    }

    fn command(&self, remote_path: &str, dest: &Path) -> Command {
        let mut command = Command::new(&self.program);
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("RCLONE_") {
                command.env_remove(key);
            }
        }
        let token = serde_json::json!({
            "access_token": self.token.expose(),
            "token_type": "Bearer",
            // put.io tokens do not expire; a zero expiry stops rclone trying
            // to refresh it.
            "expiry": "0001-01-01T00:00:00Z",
        });
        command
            .env("RCLONE_PUTIO_TOKEN", token.to_string())
            .arg("--config")
            .arg("")
            .arg("--log-level")
            .arg("DEBUG")
            .arg("--multi-thread-streams")
            .arg(self.streams.to_string())
            .arg("copyto")
            .arg(format!(":putio:{}", remote_path))
            .arg(dest);
        command
    }
}

/// What a line rclone printed is worth passing on.
#[derive(Debug, PartialEq)]
enum Said<'a> {
    /// A retry: put.io throttling, or a request or connection that failed
    /// and is being tried again.
    Retry(&'a str),
    /// An error or notice.
    Problem(&'a str),
}

/// Sort a line of rclone's log (`2026/01/02 03:04:05 LEVEL : text`), returning
/// its text without the time and level, or `None` for a line to drop.
fn triage(line: &str) -> Option<Said<'_>> {
    const LEVELS: [&str; 6] = ["DEBUG", "INFO", "NOTICE", "ERROR", "CRITICAL", "EMERGENCY"];
    let (level, text) = LEVELS.iter().find_map(|level| {
        let marker = format!(" {}", level);
        let at = line.find(&marker)?;
        let rest = line[at + marker.len()..].trim_start();
        Some((*level, rest.strip_prefix(':')?.trim()))
    })?;
    let lower = text.to_ascii_lowercase();
    let retry = [
        "low level retry",
        "rate limit",
        "too many requests",
        "attempt ",
    ]
    .iter()
    .any(|p| lower.contains(p));
    if retry {
        Some(Said::Retry(text))
    } else if matches!(level, "NOTICE" | "ERROR" | "CRITICAL" | "EMERGENCY") {
        Some(Said::Problem(text))
    } else {
        None
    }
}

/// Mask the account token and the query string of every link in `text`. The
/// query string of a put.io download link holds a separate token, and anyone
/// with the link can download the file.
fn mask_secrets(text: &str, token: &str) -> String {
    mask_queries(&mask(text, token))
}

/// Replace the query string of every link in `text` with `***`. A link ends at
/// a space, a quote or an angle bracket.
fn mask_queries(text: &str) -> String {
    let mut masked = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(scheme) = rest.find("://") {
        let (before, link) = rest.split_at(scheme + "://".len());
        masked.push_str(before);
        let end = link
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '<' | '>'))
            .unwrap_or(link.len());
        let (link, after) = link.split_at(end);
        match link.split_once('?') {
            Some((address, _)) => {
                masked.push_str(address);
                masked.push_str("?***");
            }
            None => masked.push_str(link),
        }
        rest = after;
    }
    masked.push_str(rest);
    masked
}

/// `text` with every copy of `secret` replaced by `***`.
fn mask(text: &str, secret: &str) -> String {
    if secret.is_empty() {
        text.to_string()
    } else {
        text.replace(secret, "***")
    }
}

/// rclone in the directory `putio` runs from (where an installer puts both),
/// else on `PATH`, else in Homebrew's directories.
fn find_program() -> Result<PathBuf> {
    let beside = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    let path_dirs = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .unwrap_or_default();
    let fallback = FALLBACK_DIRS.iter().map(PathBuf::from);
    beside
        .into_iter()
        .chain(path_dirs)
        .chain(fallback)
        .map(|dir| dir.join("rclone"))
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| {
            Problem::new(
                Kind::RcloneMissing,
                "rclone was not found. Install it (on a Mac: `brew install rclone`), \
                 or set `path` under [rclone] in the configuration",
            )
            .into()
        })
}

/// The path rclone knows a put.io file by: every folder from put.io's top
/// level down, then the file name, joined with `/`.
///
/// rclone escapes some characters in put.io names (`/`, `\`, control
/// characters, names `.` and `..`) and marks the escapes with look-alike
/// characters. A name holding either kind cannot be passed through as it is,
/// so it is refused rather than risk naming a different file.
pub fn remote_path<'a>(parts: impl IntoIterator<Item = &'a str>) -> Result<String> {
    let mut path = Vec::new();
    for part in parts {
        if !rclone_plain(part) {
            bail!(
                "rclone cannot address the put.io name `{}`",
                part.escape_debug()
            );
        }
        path.push(part);
    }
    Ok(path.join("/"))
}

fn rclone_plain(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.chars().any(|c| {
            c == '/'
                || c == '\\'
                || c.is_control()
                // rclone's replacements and its quote character.
                || c == '\u{FF0F}'
                || c == '\u{FF3C}'
                || c == '\u{FF0E}'
                || c == '\u{201B}'
                || ('\u{2400}'..='\u{2421}').contains(&c)
        })
}

/// Arguments as given to the rclone process, for tests and logs.
#[cfg(test)]
fn args_of(command: &Command) -> Vec<std::ffi::OsString> {
    command.get_args().map(std::ffi::OsString::from).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rclone() -> Rclone {
        Rclone {
            program: PathBuf::from("rclone"),
            streams: 10,
            token: Token::parse("secret-token", "test").unwrap(),
        }
    }

    #[test]
    fn joins_folders_and_name() {
        let path = remote_path(["Inbox ", "Show S01", "ep 1.mkv"]).unwrap();
        assert_eq!(path, "Inbox /Show S01/ep 1.mkv");
    }

    #[test]
    fn refuses_names_rclone_would_escape() {
        for bad in [
            "a/b",
            "a\\b",
            ".",
            "..",
            "",
            "tab\there",
            "del\u{7f}",
            "x\u{FF0F}y",
            "\u{201B}q",
            "\u{2400}",
        ] {
            assert!(remote_path(["Folder", bad]).is_err(), "{:?}", bad);
        }
        assert!(remote_path(["Folder", "...", ".hidden", "a.b"]).is_ok());
    }

    #[test]
    fn token_is_in_the_environment_not_the_arguments() {
        let command = rclone().command("Folder/ep.mkv", Path::new("/staging/1.part"));
        let args = args_of(&command);
        assert!(!args
            .iter()
            .any(|a| a.to_string_lossy().contains("secret-token")));
        let token = command
            .get_envs()
            .find(|(k, _)| *k == "RCLONE_PUTIO_TOKEN")
            .and_then(|(_, v)| v)
            .unwrap();
        let token: serde_json::Value = serde_json::from_str(&token.to_string_lossy()).unwrap();
        assert_eq!(token["access_token"], "secret-token");
    }

    #[test]
    fn runs_copyto_with_an_in_memory_config() {
        let command = rclone().command("Folder/ep.mkv", Path::new("/staging/1.part"));
        let args: Vec<String> = args_of(&command)
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            [
                "--config",
                "",
                "--log-level",
                "DEBUG",
                "--multi-thread-streams",
                "10",
                "copyto",
                ":putio:Folder/ep.mkv",
                "/staging/1.part"
            ]
        );
    }

    #[test]
    fn retries_and_problems_are_kept_and_the_rest_dropped() {
        let t = "2026/12/25 12:00:00";
        assert_eq!(
            triage(&format!(
                "{t} DEBUG : pacer: low level retry 1/10 (error 429 Too Many Requests)"
            )),
            Some(Said::Retry(
                "pacer: low level retry 1/10 (error 429 Too Many Requests)"
            ))
        );
        assert_eq!(
            triage(&format!(
                "{t} DEBUG : pacer: Rate limited, increasing sleep to 20ms"
            )),
            Some(Said::Retry("pacer: Rate limited, increasing sleep to 20ms"))
        );
        assert_eq!(
            triage(&format!(
                "{t} ERROR : Attempt 1/3 failed with 1 errors and: EOF"
            )),
            Some(Said::Retry("Attempt 1/3 failed with 1 errors and: EOF"))
        );
        assert_eq!(
            triage(&format!("{t} ERROR : ep.mkv: Failed to copy: not found")),
            Some(Said::Problem("ep.mkv: Failed to copy: not found"))
        );
        assert_eq!(
            triage(&format!("{t} NOTICE: Config file \"\" not found")),
            Some(Said::Problem("Config file \"\" not found"))
        );
        assert_eq!(
            triage(&format!("{t} DEBUG : multi-thread copy: chunk 3/8")),
            None
        );
        assert_eq!(triage(&format!("{t} INFO  : ep.mkv: Copied (new)")), None);
        assert_eq!(triage("Transferred: 1 / 1, 100%"), None);
    }

    #[test]
    fn the_token_is_masked() {
        assert_eq!(
            mask(
                "Setting --putio-token=\"abc429\" from environment",
                "abc429"
            ),
            "Setting --putio-token=\"***\" from environment"
        );
        assert_eq!(mask("nothing here", ""), "nothing here");
    }

    #[test]
    fn the_query_of_a_download_link_is_masked() {
        for (text, want) in [
            (
                "low level retry 1/10 (error Get \"https://s1.example.com/a/b.mkv?oauth_token=XYZ&e=9\": EOF)",
                "low level retry 1/10 (error Get \"https://s1.example.com/a/b.mkv?***\": EOF)",
            ),
            (
                "from https://a.example/x?t=XYZ to http://b.example/y?t=XYZ&u=https://c.example/?v=XYZ failed",
                "from https://a.example/x?*** to http://b.example/y?*** failed",
            ),
            // A bracket does not end a link, because a token could contain one.
            ("(https://a.example/x?t=(XYZ)XYZ)", "(https://a.example/x?***"),
            ("https://a.example/x?t=XYZ", "https://a.example/x?***"),
            ("Get \"https://a.example/x\": EOF?", "Get \"https://a.example/x\": EOF?"),
            ("é: is this it? no://", "é: is this it? no://"),
            ("nothing here", "nothing here"),
        ] {
            assert_eq!(mask_queries(text), want);
        }
    }

    #[test]
    fn the_token_and_links_are_masked_together() {
        assert_eq!(
            mask_secrets("abc429 https://abc429.example/?t=XYZ", "abc429"),
            "*** https://***.example/?***"
        );
    }

    #[test]
    fn a_configured_path_that_is_missing_is_an_error() {
        let settings = RcloneConfig {
            path: Some(PathBuf::from("/nonexistent/rclone")),
            streams: 10,
        };
        let token = Token::parse("t", "test").unwrap();
        assert!(Rclone::new(&settings, &token).is_err());
    }

    /// A stand-in rclone: records its arguments and token, and writes the
    /// destination, so `copy` can be checked end to end.
    #[cfg(unix)]
    #[test]
    fn copy_runs_rclone_and_reports_failure() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("putio-rclone-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("rclone");
        std::fs::write(
            &fake,
            "#!/bin/sh\n\
             for last; do :; done\n\
             printf '%s\\n' \"$RCLONE_PUTIO_TOKEN\" \"${RCLONE_PUTIO_TEST_LEAK-unset}\" > \"$last\"\n\
             case \"$*\" in *fail*) exit 3;; esac\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let settings = RcloneConfig {
            path: Some(fake),
            streams: 4,
        };
        let rclone = Rclone::new(&settings, &Token::parse("tok", "test").unwrap()).unwrap();

        // As if the user had rclone settings of their own in the environment.
        std::env::set_var("RCLONE_PUTIO_TEST_LEAK", "leaked");
        let dest = dir.join("1.part");
        rclone.copy("Folder/ep.mkv", &dest).unwrap();
        std::env::remove_var("RCLONE_PUTIO_TEST_LEAK");
        let written = std::fs::read_to_string(&dest).unwrap();
        assert!(written.contains("\"access_token\":\"tok\""), "{}", written);
        assert!(written.ends_with("unset\n"), "{}", written);

        let err = rclone.copy("Folder/fail.mkv", &dest).unwrap_err();
        assert!(err.to_string().contains("could not download"), "{:#}", err);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
