//! The `putio sync` configuration file: which put.io folders to bring down,
//! and where to.
//!
//! ```toml
//! notify = true                     # macOS notifications; the default.
//!                                   # Top-level keys go before any [table].
//!
//! [[folder]]
//! name = "TV Shows"                 # a label for logs; optional
//! putio_id = 123456789              # app.put.io/files/<id>
//! destination = "~/Movies/put.io/TV"
//! staging = "~/Movies/put.io/.putio-incoming"   # optional
//! layout = "flat"                   # flat | mirror
//! file_type = "VIDEO"               # only bring down this type; optional
//! max_per_run = 1                   # optional; unlimited when absent
//! delete_types = ["ARCHIVE", "IMAGE", "TEXT", "FILE"]
//! delete_names = ["readme.*", "sample.*"]       # never download, just delete;
//!                                   # when absent, these two, videos only
//! after = "~/bin/rescan \"$@\""     # optional; run after files are delivered
//!
//! [rclone]                          # optional
//! path = "/opt/homebrew/bin/rclone" # found automatically when absent
//! streams = 10                      # connections per file
//! ```

use crate::api::FileType;
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::fs;
use std::path::{Path, PathBuf};

/// Everything `putio sync` does in one run.
#[derive(Deserialize, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SyncConfig {
    #[serde(rename = "folder", default)]
    pub folders: Vec<FolderConfig>,
    #[serde(default)]
    pub rclone: RcloneConfig,
    /// Show a desktop notification when files arrive, a run fails, or a
    /// destination goes missing. macOS only; ignored elsewhere.
    #[serde(default = "default_notify")]
    pub notify: bool,
}

fn default_notify() -> bool {
    true
}

/// How rclone, which does the downloading, is run.
#[derive(Deserialize, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RcloneConfig {
    /// The rclone program. When absent it is looked for beside `putio`, on
    /// `PATH`, then in Homebrew's directories.
    pub path: Option<PathBuf>,
    /// Connections per file. put.io serves each connection at a limited rate,
    /// so more connections finish a large file sooner.
    #[serde(default = "default_streams")]
    pub streams: u32,
}

impl Default for RcloneConfig {
    fn default() -> RcloneConfig {
        RcloneConfig {
            path: None,
            streams: default_streams(),
        }
    }
}

fn default_streams() -> u32 {
    10
}

/// The `delete_names` patterns used when a folder does not set its own. They
/// apply only to videos, so a document such as `readme.txt` is still downloaded.
pub const DEFAULT_DELETE_NAMES: [&str; 2] = ["readme.*", "sample.*"];

/// One put.io folder and the local directory it is brought down into.
#[derive(Deserialize, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct FolderConfig {
    /// A label for logs. Defaults to the put.io id.
    pub name: Option<String>,
    /// The put.io folder, as in `app.put.io/files/<id>`.
    pub putio_id: i64,
    /// Where finished files go. Must already exist: a missing destination is
    /// most often an unplugged drive, and creating it would fill the disk
    /// underneath the mount point.
    pub destination: PathBuf,
    /// Where downloads in progress are kept. Must be on the same drive as
    /// `destination`, so a finished file arrives with a rename rather than a
    /// copy. Defaults to `<destination>/.putio-incoming`.
    pub staging: Option<PathBuf>,
    #[serde(default)]
    pub layout: Layout,
    /// Only bring down files of this type.
    pub file_type: Option<FileType>,
    /// Most files to download from this folder in one run. Unlimited when
    /// absent. Files already delivered are always finished off.
    pub max_per_run: Option<u32>,
    /// Entries per put.io listing request. Every page is read, whatever this is.
    #[serde(default = "default_per_page")]
    pub per_page: i8,
    /// File types to delete from this folder on put.io after the downloads.
    #[serde(default)]
    pub delete_types: Vec<FileType>,
    /// Name patterns for junk files, which are deleted from put.io without
    /// being downloaded. A pattern must match the whole file name, ignoring
    /// case, and `*` stands for any text. If `file_type` is set, only files of
    /// that type are checked. When absent, videos matching
    /// [`DEFAULT_DELETE_NAMES`] are deleted; an empty list deletes nothing.
    pub delete_names: Option<Vec<String>>,
    /// A shell command run once after a run that delivered files into this
    /// folder's destination, with their paths as `"$@"`; for example, to tell
    /// a media server to rescan. putio knows nothing about what it does.
    pub after: Option<String>,
}

impl FolderConfig {
    /// Where downloads in progress are kept.
    pub fn staging_dir(&self) -> PathBuf {
        self.staging
            .clone()
            .unwrap_or_else(|| self.destination.join(".putio-incoming"))
    }

    /// How this folder is named in logs.
    pub fn label(&self) -> String {
        self.name
            .clone()
            .unwrap_or_else(|| format!("put.io folder {}", self.putio_id))
    }
}

/// How files are laid out under the destination.
#[derive(Deserialize, Debug, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Layout {
    /// Every file directly in the destination, whatever folder it was in on
    /// put.io.
    #[default]
    Flat,
    /// The folders inside the put.io folder are recreated under the
    /// destination.
    Mirror,
}

fn default_per_page() -> i8 {
    10
}

/// `$XDG_CONFIG_HOME/putio/config.toml`, else `~/.config/putio/config.toml`:
/// beside the token file.
pub fn default_path() -> Option<PathBuf> {
    Some(crate::token::config_dir()?.join("config.toml"))
}

impl SyncConfig {
    /// Read and check the configuration at `path`.
    pub fn load(path: &Path) -> Result<SyncConfig> {
        let text = fs::read_to_string(path)
            .with_context(|| format!("reading configuration {}", path.display()))?;
        SyncConfig::parse(&text).with_context(|| format!("in {}", path.display()))
    }

    /// Parse and check configuration text, expanding `~` in destinations.
    pub fn parse(text: &str) -> Result<SyncConfig> {
        let mut config: SyncConfig = toml::from_str(text)?;
        if config.folders.is_empty() {
            bail!("no [[folder]] entries, so there is nothing to sync");
        }
        if config.rclone.streams < 1 {
            bail!("[rclone] streams must be at least 1");
        }
        if let Some(path) = &config.rclone.path {
            config.rclone.path = Some(absolute("[rclone]", "path", path)?);
        }
        for folder in &mut config.folders {
            if folder.putio_id <= 0 {
                bail!(
                    "{}: putio_id must be a folder id, not {} (0 is the top level, which \
                     holds everything on the account)",
                    folder.label(),
                    folder.putio_id
                );
            }
            if folder.per_page < 1 {
                bail!("{}: per_page must be at least 1", folder.label());
            }
            for pattern in folder.delete_names.iter().flatten() {
                check_delete_name(pattern).with_context(|| folder.label())?;
            }
            folder.destination = absolute(&folder.label(), "destination", &folder.destination)?;
            if let Some(staging) = &folder.staging {
                folder.staging = Some(absolute(&folder.label(), "staging", staging)?);
            }
        }
        Ok(config)
    }
}

/// Refuse a `delete_names` pattern that names no particular file, or that has
/// a `/`, which no file name can match.
fn check_delete_name(pattern: &str) -> Result<()> {
    if pattern
        .chars()
        .all(|c| c == '*' || c == '.' || c.is_whitespace())
    {
        bail!(
            "delete_names: \"{}\" does not name any particular file",
            pattern
        );
    }
    if pattern.contains('/') {
        bail!(
            "delete_names: \"{}\" has a /, but only file names are compared, not folders",
            pattern
        );
    }
    Ok(())
}

/// `path` with `~` expanded, refused unless it is then absolute.
fn absolute(label: &str, key: &str, path: &Path) -> Result<PathBuf> {
    let expanded = expand_home(path)?;
    if !expanded.is_absolute() {
        bail!(
            "{}: {} {} must be an absolute path or start with ~/",
            label,
            key,
            path.display()
        );
    }
    Ok(expanded)
}

/// `~/x` to `$HOME/x`. Other paths are returned as they are.
fn expand_home(path: &Path) -> Result<PathBuf> {
    let Ok(rest) = path.strip_prefix("~") else {
        return Ok(path.to_path_buf());
    };
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .context("a path starts with ~ but $HOME is not set")?;
    Ok(PathBuf::from(home).join(rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: &str = r#"
        [[folder]]
        name = "TV Shows"
        putio_id = 123456789
        destination = "/media/tv"
        file_type = "VIDEO"
        max_per_run = 1
        delete_types = ["ARCHIVE", "image"]

        [[folder]]
        putio_id = 987654321
        destination = "/media/movies"
        layout = "mirror"
    "#;

    #[test]
    fn parses_every_field_and_fills_defaults() {
        let config = SyncConfig::parse(FULL).unwrap();
        assert_eq!(config.folders.len(), 2);
        let tv = &config.folders[0];
        assert_eq!(tv.label(), "TV Shows");
        assert_eq!(tv.putio_id, 123456789);
        assert_eq!(tv.layout, Layout::Flat);
        assert_eq!(tv.file_type, Some(FileType::Video));
        assert_eq!(tv.max_per_run, Some(1));
        assert_eq!(tv.per_page, 10);
        assert_eq!(tv.delete_types, vec![FileType::Archive, FileType::Image]);
        let movies = &config.folders[1];
        assert_eq!(movies.label(), "put.io folder 987654321");
        assert_eq!(movies.layout, Layout::Mirror);
        assert_eq!(movies.max_per_run, None);
        assert!(movies.delete_types.is_empty());
    }

    #[test]
    fn rclone_defaults_to_ten_streams_found_automatically() {
        let config = SyncConfig::parse(FULL).unwrap();
        assert_eq!(config.rclone, RcloneConfig::default());
        assert_eq!(config.rclone.path, None);
        assert_eq!(config.rclone.streams, 10);
    }

    #[test]
    fn notify_defaults_on_and_after_off() {
        let config = SyncConfig::parse(FULL).unwrap();
        assert!(config.notify);
        assert_eq!(config.folders[0].after, None);
    }

    #[test]
    fn notify_and_after_can_be_set() {
        let text = format!("notify = false\n{}after = \"rescan \\\"$@\\\"\"\n", FULL);
        let config = SyncConfig::parse(&text).unwrap();
        assert!(!config.notify);
        assert_eq!(config.folders[1].after.as_deref(), Some("rescan \"$@\""));
    }

    /// TOML puts a key written after `[[folder]]` into that folder, so a
    /// misplaced `notify` must be an error, not silently ignored.
    #[test]
    fn notify_inside_a_folder_is_an_error() {
        let text = format!("{}notify = false\n", FULL);
        let err = SyncConfig::parse(&text).unwrap_err();
        assert!(format!("{:#}", err).contains("notify"), "{:#}", err);
    }

    #[test]
    fn rclone_can_be_set() {
        let text = format!(
            "{}\n[rclone]\npath = \"/usr/bin/rclone\"\nstreams = 4\n",
            FULL
        );
        let config = SyncConfig::parse(&text).unwrap();
        assert_eq!(config.rclone.path, Some(PathBuf::from("/usr/bin/rclone")));
        assert_eq!(config.rclone.streams, 4);
    }

    #[test]
    fn rclone_streams_must_be_positive_and_path_absolute() {
        let zero = format!("{}\n[rclone]\nstreams = 0\n", FULL);
        assert!(SyncConfig::parse(&zero).is_err());
        let relative = format!("{}\n[rclone]\npath = \"bin/rclone\"\n", FULL);
        assert!(SyncConfig::parse(&relative).is_err());
    }

    #[test]
    fn a_misspelt_key_is_an_error() {
        let err = SyncConfig::parse(
            r#"
            [[folder]]
            putio_id = 1
            destination = "/tmp"
            max_per_rnu = 1
            "#,
        )
        .expect_err("a typo must not be ignored");
        assert!(format!("{:#}", err).contains("max_per_rnu"), "{:#}", err);
    }

    #[test]
    fn folder_is_not_a_file_type() {
        assert!(SyncConfig::parse(
            r#"
            [[folder]]
            putio_id = 1
            destination = "/tmp"
            delete_types = ["FOLDER"]
            "#,
        )
        .is_err());
    }

    fn with_delete_names(list: &str) -> Result<SyncConfig> {
        SyncConfig::parse(&format!(
            "[[folder]]\nputio_id = 1\ndestination = \"/tmp\"\ndelete_names = {}\n",
            list
        ))
    }

    #[test]
    fn delete_names_can_be_set_or_emptied() {
        let config = SyncConfig::parse(FULL).unwrap();
        assert_eq!(config.folders[0].delete_names, None);
        let config = with_delete_names(r#"["readme.*", "*.sample.*"]"#).unwrap();
        assert_eq!(
            config.folders[0].delete_names,
            Some(vec!["readme.*".to_string(), "*.sample.*".to_string()])
        );
        let config = with_delete_names("[]").unwrap();
        assert_eq!(config.folders[0].delete_names, Some(vec![]));
    }

    /// Matching files are deleted without a download, so a pattern that matches
    /// everything is an error.
    #[test]
    fn delete_names_refuses_patterns_that_name_nothing() {
        for pattern in ["", " ", "*", "**", "*.*", ".", "readme/*"] {
            let err = with_delete_names(&format!("[\"{}\"]", pattern))
                .expect_err(&format!("{:?} must be refused", pattern));
            assert!(format!("{:#}", err).contains("delete_names"), "{:#}", err);
        }
    }

    #[test]
    fn the_top_level_is_refused() {
        let err = SyncConfig::parse(
            r#"
            [[folder]]
            putio_id = 0
            destination = "/tmp"
            "#,
        )
        .expect_err("folder 0 is the whole account");
        assert!(err.to_string().contains("top level"), "{}", err);
    }

    #[test]
    fn an_empty_file_is_an_error() {
        assert!(SyncConfig::parse("").is_err());
    }

    #[test]
    fn a_relative_destination_is_refused() {
        assert!(SyncConfig::parse(
            r#"
            [[folder]]
            putio_id = 1
            destination = "downloads"
            "#,
        )
        .is_err());
    }

    #[test]
    fn staging_defaults_to_a_hidden_folder_in_the_destination() {
        let config = SyncConfig::parse(FULL).unwrap();
        assert_eq!(
            config.folders[0].staging_dir(),
            PathBuf::from("/media/tv/.putio-incoming")
        );
    }

    #[test]
    fn staging_can_be_set() {
        let config = SyncConfig::parse(
            r#"
            [[folder]]
            putio_id = 1
            destination = "/media/tv"
            staging = "/media/.putio-incoming"
            "#,
        )
        .unwrap();
        assert_eq!(
            config.folders[0].staging_dir(),
            PathBuf::from("/media/.putio-incoming")
        );
    }

    #[test]
    fn tilde_is_the_home_directory() {
        let config = SyncConfig::parse(
            r#"
            [[folder]]
            putio_id = 1
            destination = "~/Movies/put.io"
            "#,
        )
        .unwrap();
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        assert_eq!(
            config.folders[0].destination,
            home.join("Movies").join("put.io")
        );
    }
}
