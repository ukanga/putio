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

use crate::config::RcloneConfig;
use crate::problem::{Kind, Problem};
use crate::token::Token;
use anyhow::{bail, Context, Result};
use log::debug;
use std::path::{Path, PathBuf};
use std::process::Command;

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
        let status = self
            .command(remote_path, dest)
            .status()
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
            .arg("--quiet")
            .arg("--multi-thread-streams")
            .arg(self.streams.to_string())
            .arg("copyto")
            .arg(format!(":putio:{}", remote_path))
            .arg(dest);
        command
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
                "--quiet",
                "--multi-thread-streams",
                "10",
                "copyto",
                ":putio:Folder/ep.mkv",
                "/staging/1.part"
            ]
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
