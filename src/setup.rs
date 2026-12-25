//! `putio setup`: questions in plain words that end in a working
//! configuration, for people who would rather not write one.
//!
//! The pieces here do no I/O of their own beyond the [`Prompt`] they are
//! given, so they can be tested; `cli` strings them together with put.io and
//! the file system.

use crate::config::RcloneConfig;
use anyhow::{bail, Context, Result};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

/// A put.io folder to download, and where its files go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    pub name: String,
    pub putio_id: i64,
    pub destination: PathBuf,
}

/// Questions and answers over any reader and writer.
pub struct Prompt<R, W> {
    input: R,
    output: W,
}

impl<R: BufRead, W: Write> Prompt<R, W> {
    pub fn new(input: R, output: W) -> Prompt<R, W> {
        Prompt { input, output }
    }

    /// Print a line.
    pub fn say(&mut self, text: &str) -> Result<()> {
        writeln!(self.output, "{}", text)?;
        Ok(())
    }

    /// The answer to `question`, trimmed; `default` when the answer is empty.
    /// Fails when the input ends, so a closed terminal cannot loop forever.
    pub fn ask(&mut self, question: &str, default: Option<&str>) -> Result<String> {
        match default {
            Some(d) => write!(self.output, "{} [{}] ", question, d)?,
            None => write!(self.output, "{} ", question)?,
        }
        self.output.flush()?;
        let mut line = String::new();
        if self.input.read_line(&mut line)? == 0 {
            bail!("setup stopped: no more answers");
        }
        let answer = line.trim();
        Ok(match (answer.is_empty(), default) {
            (true, Some(d)) => d.to_string(),
            _ => answer.to_string(),
        })
    }

    /// Like [`Prompt::ask`] without a default, but what is typed is not shown
    /// when the input is a terminal.
    pub fn ask_hidden(&mut self, question: &str) -> Result<String> {
        let hidden = terminal_echo(false);
        let answer = self.ask(question, None);
        if hidden {
            terminal_echo(true);
            writeln!(self.output)?;
        }
        answer
    }

    /// A yes or no answer; Enter gives `default`.
    pub fn confirm(&mut self, question: &str, default: bool) -> Result<bool> {
        let hint = if default { "Y/n" } else { "y/N" };
        loop {
            let answer = self.ask(&format!("{} [{}]", question, hint), None)?;
            match answer.to_ascii_lowercase().as_str() {
                "" => return Ok(default),
                "y" | "yes" => return Ok(true),
                "n" | "no" => return Ok(false),
                _ => self.say("Please answer y or n.")?,
            }
        }
    }
}

/// Turn the terminal's echo of typed characters on or off with `stty`;
/// false when stdin is not a terminal or `stty` failed.
fn terminal_echo(on: bool) -> bool {
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() {
        return false;
    }
    std::process::Command::new("stty")
        .arg(if on { "echo" } else { "-echo" })
        .stdin(std::process::Stdio::inherit())
        .status()
        .is_ok_and(|status| status.success())
}

/// Which of `count` listed folders the answer picks, as zero-based indexes:
/// numbers from 1, separated by commas or spaces. Repeats count once.
pub fn parse_selection(answer: &str, count: usize) -> Result<Vec<usize>> {
    let mut picked = Vec::new();
    for word in answer.split(|c: char| c == ',' || c.is_whitespace()) {
        if word.is_empty() {
            continue;
        }
        let n: usize = word
            .parse()
            .ok()
            .filter(|n| (1..=count).contains(n))
            .with_context(|| format!("“{}” is not a number from 1 to {}", word, count))?;
        if !picked.contains(&(n - 1)) {
            picked.push(n - 1);
        }
    }
    if picked.is_empty() {
        bail!("pick at least one folder");
    }
    Ok(picked)
}

/// The put.io folder id in a link such as `https://app.put.io/files/123`, or
/// in a bare id.
pub fn folder_id_from(answer: &str) -> Option<i64> {
    let answer = answer.trim().trim_end_matches('/');
    let id = match answer.split_once("put.io/files/") {
        Some((_, rest)) => rest.split(['/', '?', '#']).next()?,
        None => answer,
    };
    id.parse().ok().filter(|id| *id > 0)
}

/// Where a folder's files go unless the person says otherwise:
/// `~/Downloads/put.io/<name>`, with characters a Mac folder name cannot
/// hold replaced.
pub fn default_destination(home: &Path, name: &str) -> PathBuf {
    let safe: String = name
        .chars()
        .map(|c| match c {
            '/' | ':' => '-',
            c if c.is_control() => '-',
            c => c,
        })
        .collect();
    let safe = safe.trim().trim_start_matches('.');
    let safe = if safe.is_empty() {
        "put.io folder"
    } else {
        safe
    };
    home.join("Downloads").join("put.io").join(safe)
}

/// A destination typed by the person: `~` expanded, and absolute.
pub fn destination_from(home: &Path, answer: &str) -> Result<PathBuf> {
    let path = match answer.strip_prefix('~') {
        Some(rest) => home.join(rest.trim_start_matches('/')),
        None => PathBuf::from(answer),
    };
    if !path.is_absolute() {
        bail!("give a full path, starting with / or ~");
    }
    Ok(path)
}

/// The configuration file for `choices`, keeping `rclone` settings that differ
/// from the defaults (from an earlier configuration).
pub fn config_text(choices: &[Choice], rclone: &RcloneConfig) -> String {
    let mut text = String::from(
        "# Written by `putio setup`. Each [[folder]] is a put.io folder that\n\
         # `putio sync` downloads to `destination`, deleting each file from\n\
         # put.io once it is safely here. See the README for more settings.\n",
    );
    for choice in choices {
        text.push_str(&format!(
            "\n[[folder]]\nname = {}\nputio_id = {}\ndestination = {}\n",
            toml_string(&choice.name),
            choice.putio_id,
            toml_string(&choice.destination.to_string_lossy()),
        ));
    }
    if *rclone != RcloneConfig::default() {
        text.push_str("\n[rclone]\n");
        if let Some(path) = &rclone.path {
            text.push_str(&format!(
                "path = {}\n",
                toml_string(&path.to_string_lossy())
            ));
        }
        text.push_str(&format!("streams = {}\n", rclone.streams));
    }
    text
}

fn toml_string(s: &str) -> String {
    toml::Value::String(s.to_string()).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SyncConfig;

    fn prompt(input: &str) -> Prompt<&[u8], Vec<u8>> {
        Prompt::new(input.as_bytes(), Vec::new())
    }

    #[test]
    fn selections() {
        assert_eq!(parse_selection("1", 3).unwrap(), vec![0]);
        assert_eq!(parse_selection(" 3, 1 2,3 ", 3).unwrap(), vec![2, 0, 1]);
        assert!(parse_selection("4", 3).is_err());
        assert!(parse_selection("0", 3).is_err());
        assert!(parse_selection("tv", 3).is_err());
        assert!(parse_selection(" , ", 3).is_err());
    }

    #[test]
    fn folder_links_and_ids() {
        assert_eq!(
            folder_id_from("https://app.put.io/files/123456789"),
            Some(123456789)
        );
        assert_eq!(folder_id_from("app.put.io/files/42/?x=1"), Some(42));
        assert_eq!(folder_id_from(" 987654321 "), Some(987654321));
        assert_eq!(folder_id_from("https://app.put.io/files/"), None);
        assert_eq!(folder_id_from("0"), None);
        assert_eq!(folder_id_from("Inbox"), None);
    }

    #[test]
    fn default_destinations_are_safe_folder_names() {
        let home = Path::new("/Users/someone");
        assert_eq!(
            default_destination(home, "TV Shows"),
            PathBuf::from("/Users/someone/Downloads/put.io/TV Shows")
        );
        assert_eq!(
            default_destination(home, "a/b: c"),
            PathBuf::from("/Users/someone/Downloads/put.io/a-b- c")
        );
        assert_eq!(
            default_destination(home, ".."),
            PathBuf::from("/Users/someone/Downloads/put.io/put.io folder")
        );
    }

    #[test]
    fn typed_destinations() {
        let home = Path::new("/Users/someone");
        assert_eq!(
            destination_from(home, "~/Movies/TV").unwrap(),
            PathBuf::from("/Users/someone/Movies/TV")
        );
        assert_eq!(
            destination_from(home, "/Volumes/Media/TV").unwrap(),
            PathBuf::from("/Volumes/Media/TV")
        );
        assert!(destination_from(home, "Movies").is_err());
    }

    #[test]
    fn written_config_loads_back_even_with_awkward_names() {
        let choices = vec![
            Choice {
                name: "Inbox \"new\" \\ stuff".into(),
                putio_id: 123456789,
                destination: PathBuf::from("/media/tv"),
            },
            Choice {
                name: "Movies".into(),
                putio_id: 987654321,
                destination: PathBuf::from("/Users/someone/Downloads/put.io/Movies"),
            },
        ];
        let config = SyncConfig::parse(&config_text(&choices, &RcloneConfig::default())).unwrap();
        assert_eq!(config.folders.len(), 2);
        assert_eq!(
            config.folders[0].name.as_deref(),
            Some("Inbox \"new\" \\ stuff")
        );
        assert_eq!(config.folders[0].putio_id, 123456789);
        assert_eq!(config.folders[0].destination, PathBuf::from("/media/tv"));
        assert_eq!(config.folders[1].putio_id, 987654321);
        assert!(config.notify);
    }

    #[test]
    fn earlier_rclone_settings_are_kept() {
        let choices = vec![Choice {
            name: "Inbox".into(),
            putio_id: 123456789,
            destination: PathBuf::from("/media/tv"),
        }];
        assert!(!config_text(&choices, &RcloneConfig::default()).contains("[rclone]"));
        let rclone = RcloneConfig {
            path: Some(PathBuf::from("/opt/rclone/rclone")),
            streams: 4,
        };
        let config = SyncConfig::parse(&config_text(&choices, &rclone)).unwrap();
        assert_eq!(config.rclone, rclone);
    }

    #[test]
    fn answers_defaults_and_yes_no() {
        let mut p = prompt("\nhere\n\nmaybe\nY\n");
        assert_eq!(p.ask("Where?", Some("there")).unwrap(), "there");
        assert_eq!(p.ask("Where?", Some("there")).unwrap(), "here");
        assert!(!p.confirm("Go?", false).unwrap());
        assert!(p.confirm("Go?", false).unwrap(), "asks again after maybe");
        assert!(p.ask("More?", None).is_err(), "input ended");
        let shown = String::from_utf8(p.output).unwrap();
        assert!(shown.contains("Where? [there]"));
        assert!(shown.contains("Go? [y/N]"));
        assert!(shown.contains("Please answer y or n."));
    }
}
