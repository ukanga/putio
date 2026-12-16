//! The `putio` command line: argument parsing, the token flags, and turning
//! arguments into calls on [`crate::sync`].

use crate::api::{Client, FileType};
use crate::config::{self, SyncConfig};
use crate::notify::Notifier;
use crate::rclone::Rclone;
use crate::schedule::{self, Job};
use crate::sync::{self, CleanupOptions, DownloadOptions, SyncReport};
use crate::token::{self, Token};
use anyhow::{anyhow, bail, Context, Result};
use clap::builder::PossibleValue;
use clap::{Parser, Subcommand, ValueEnum};
use log::error;
use std::io;
use std::path::{Path, PathBuf};

/// `--file-type` and `--delete-type` accept the API's own names, in any case.
impl ValueEnum for FileType {
    fn value_variants<'a>() -> &'a [Self] {
        &FileType::ALL
    }

    fn to_possible_value(&self) -> Option<PossibleValue> {
        Some(PossibleValue::new(self.as_str()))
    }
}

/// Command-line configuration for the put.io tool.
///
/// `parent_id` is required and positional. The OAuth token is not a flag; it
/// is found by [`Config::resolve_token`].
#[derive(Parser, Debug)]
// long_about = None keeps the rustdoc above out of --help, which is written for
// someone running the binary, not reading the crate.
#[command(about = "List, download, and clean up files on put.io", long_about = None)]
// `putio sync` needs no folder id: the configuration file names the folders.
#[command(subcommand_negates_reqs = true)]
pub struct Config {
    #[command(subcommand)]
    pub command: Option<Command>,

    /// Parent folder ID on put.io
    #[arg(required_unless_present_any = ["login", "logout"])]
    pub parent_id: Option<i64>,

    /// Maximum number of download URLs to output
    #[arg(long)]
    pub max_display: Option<u32>,

    /// Results per API page
    #[arg(long, default_value_t = 1)]
    pub per_page: i8,

    /// Filter download mode to a single file type.
    ///
    /// Mutually exclusive with `--delete-type`.
    #[arg(long, value_enum, ignore_case = true)]
    pub file_type: Option<FileType>,

    /// File types to delete from put.io (repeatable). Activates cleanup mode.
    ///
    /// Mutually exclusive with `--file-type`.
    #[arg(long, value_enum, ignore_case = true, conflicts_with = "file_type")]
    pub delete_type: Vec<FileType>,

    /// Shell command printing the put.io OAuth token, e.g. 'pass putio/token'
    #[arg(long, env = "PUTIO_TOKEN_COMMAND", value_name = "CMD")]
    pub token_command: Option<String>,

    /// File holding the put.io OAuth token, mode 0600
    #[arg(long, env = "PUTIO_TOKEN_FILE", value_name = "PATH")]
    pub token_file: Option<PathBuf>,

    /// Store the put.io OAuth token read from stdin in the OS keyring, then exit
    #[arg(long, conflicts_with_all = ["logout", "parent_id"])]
    pub login: bool,

    /// Delete the put.io OAuth token from the OS keyring, then exit
    #[arg(long, conflicts_with = "parent_id")]
    pub logout: bool,

    #[arg(skip)]
    pub oauth_token: Token,
}

/// Subcommands. With none, `putio <folder-id>` prints download URLs.
#[derive(Subcommand, Debug)]
pub enum Command {
    /// Download every folder in the configuration file, deliver finished
    /// files to their destinations and delete them from put.io
    Sync {
        /// Configuration file [default: ~/.config/putio/config.toml]
        #[arg(long, env = "PUTIO_CONFIG", value_name = "PATH")]
        config: Option<PathBuf>,
    },
    /// Run `putio sync` on its own every so often (macOS)
    Schedule {
        #[command(subcommand)]
        action: ScheduleAction,
    },
}

/// What `putio schedule` does.
#[derive(Subcommand, Debug, PartialEq)]
pub enum ScheduleAction {
    /// Run `putio sync` now, then every so often, from login on
    Install {
        /// How often, e.g. 30m, 1h, 2h
        #[arg(long, default_value = "1h", value_parser = schedule::parse_interval)]
        every: u64,
        /// Configuration file [default: ~/.config/putio/config.toml]
        #[arg(long, env = "PUTIO_CONFIG", value_name = "PATH")]
        config: Option<PathBuf>,
    },
    /// Stop running `putio sync` on its own
    Remove,
    /// Show whether `putio sync` runs on its own, and how the last run went
    Status,
}

impl Config {
    fn folder_id(&self) -> i64 {
        self.parent_id
            .expect("clap requires parent_id outside --login/--logout")
    }

    /// Find the OAuth token. See [`token::resolve`] for the sources and their
    /// order.
    ///
    /// # Errors
    ///
    /// Returns an error if no source yields a usable token, or if a source the
    /// caller named explicitly fails.
    pub fn resolve_token(&mut self) -> Result<()> {
        self.oauth_token =
            token::resolve(self.token_command.as_deref(), self.token_file.as_deref())?;
        Ok(())
    }

    fn ensure_token(&mut self) -> Result<()> {
        if self.oauth_token.is_empty() {
            self.resolve_token()?;
        }
        Ok(())
    }
}

/// Entry point. Handles the keyring flags, then runs cleanup when
/// `--delete-type` is given, otherwise the download step against the current
/// directory, printing URLs to stdout.
///
/// # Errors
///
/// Returns any error from token resolution, the put.io API, or local
/// filesystem operations.
pub fn run(mut config: Config) -> Result<()> {
    if config.login {
        return token::login();
    }
    if config.logout {
        return token::logout();
    }

    match config.command.take() {
        Some(Command::Sync { config: path }) => {
            let sync_config = SyncConfig::load(&config_path(path)?)?;
            let notifier = Notifier::new(sync_config.notify);
            let ready = config
                .ensure_token()
                .and_then(|()| Rclone::new(&sync_config.rclone, &config.oauth_token));
            notifier.outcome("setup", "putio", ready.as_ref().err());
            let rclone = ready?;
            return run_sync(
                &Client::new(&config.oauth_token),
                &rclone,
                &sync_config,
                &notifier,
            );
        }
        Some(Command::Schedule { action }) => return run_schedule(&config, action),
        None => {}
    }

    config.ensure_token()?;
    let client = Client::new(&config.oauth_token);
    let parent_id = config.folder_id();
    if !config.delete_type.is_empty() {
        sync::cleanup(
            &client,
            &CleanupOptions {
                parent_id,
                per_page: config.per_page,
                delete_types: config.delete_type,
            },
        )
    } else {
        sync::download(
            &client,
            &DownloadOptions {
                parent_id,
                per_page: config.per_page,
                max_display: config.max_display,
                file_type: config.file_type,
            },
            Path::new("."),
            &mut io::stdout().lock(),
        )
    }
}

/// The configuration file to use: the one given, else the default.
fn config_path(path: Option<PathBuf>) -> Result<PathBuf> {
    match path {
        Some(path) => Ok(path),
        None => config::default_path()
            .ok_or_else(|| anyhow!("cannot find a configuration file: $HOME is not set")),
    }
}

/// `putio schedule`.
fn run_schedule(config: &Config, action: ScheduleAction) -> Result<()> {
    match action {
        ScheduleAction::Install {
            every,
            config: path,
        } => {
            let job = schedule_job(config, path, every)?;
            schedule::install(&job)?;
            println!(
                "putio sync will run every {}, starting now.",
                schedule::describe_interval(job.interval_secs)
            );
            println!("Its log is {} (open it with Console).", job.log.display());
            println!("To stop it: putio schedule remove");
        }
        ScheduleAction::Remove => {
            if schedule::remove()? {
                println!("Removed: putio sync no longer runs on its own.");
            } else {
                println!("Nothing to remove: putio sync was not scheduled.");
            }
        }
        ScheduleAction::Status => {
            let status = schedule::status()?;
            if !status.installed && !status.loaded {
                println!("putio sync is not scheduled. Start with: putio schedule install");
                return Ok(());
            }
            match status.interval_secs {
                Some(secs) => println!(
                    "putio sync is scheduled every {}.",
                    schedule::describe_interval(secs)
                ),
                None => println!("putio sync is scheduled."),
            }
            if !status.loaded {
                println!("It is not loaded; run `putio schedule install` again.");
            } else if status.running {
                println!("It is running now.");
            }
            match status.last_exit.as_deref() {
                Some("0") => println!("The last run succeeded."),
                Some(code) if code.starts_with("(never") => println!("It has not run yet."),
                Some(code) => println!("The last run failed (exit code {}).", code),
                None => {}
            }
            let log = schedule::log_path()?;
            let tail = schedule::tail(&log, 10);
            if !tail.is_empty() {
                println!("\nThe end of {}:", log.display());
                for line in tail {
                    println!("  {}", line);
                }
            }
        }
    }
    Ok(())
}

/// The launchd job for `putio schedule install`, after checking that a run
/// started by launchd would find everything it needs.
fn schedule_job(config: &Config, path: Option<PathBuf>, every: u64) -> Result<Job> {
    let path = config_path(path)?;
    let path = path
        .canonicalize()
        .with_context(|| format!("no configuration at {}", path.display()))?;
    let sync_config = SyncConfig::load(&path)?;

    // launchd starts the job with none of this shell's environment, so the
    // token has to come from a flag or from where it is stored.
    let (token, token_args) = if let Some(command) = &config.token_command {
        let token = token::resolve(Some(command), None)?;
        (token, vec!["--token-command".to_string(), command.clone()])
    } else if let Some(file) = &config.token_file {
        let file = file
            .canonicalize()
            .with_context(|| format!("no token file at {}", file.display()))?;
        let token = token::resolve(None, Some(&file))?;
        (
            token,
            vec!["--token-file".to_string(), file.display().to_string()],
        )
    } else {
        let token = token::resolve_stored().map_err(|e| {
            if std::env::var_os("PUTIO_TOKEN").is_some() {
                anyhow!(
                    "the token is only in $PUTIO_TOKEN, which a scheduled run cannot see. \
                     Store it first (putio --login, or a token file), then try again.\n\n{:#}",
                    e
                )
            } else {
                e
            }
        })?;
        (token, Vec::new())
    };
    // Fails now, not at 3am, if rclone is missing.
    Rclone::new(&sync_config.rclone, &token)?;

    // As invoked, not with symlinks resolved: Homebrew's bin/putio links into
    // a versioned folder that the next upgrade deletes.
    let program = std::env::current_exe().context("finding the putio program")?;
    let program = if program.is_absolute() {
        program
    } else {
        std::env::current_dir()?.join(program)
    };
    Ok(Job {
        program,
        token_args,
        config: path,
        interval_secs: every,
        log: schedule::log_path()?,
    })
}

/// `putio sync`: every folder in turn. A folder that fails is reported and
/// the rest still run; the command fails if any did. After each folder, its
/// `after` command runs for what it delivered, even if it then failed.
fn run_sync(
    client: &Client,
    rclone: &Rclone,
    sync_config: &SyncConfig,
    notifier: &Notifier,
) -> Result<()> {
    let mut out = io::stdout().lock();
    let mut failed = Vec::new();
    for folder in &sync_config.folders {
        let label = folder.label();
        let key = folder.putio_id.to_string();
        let mut report = SyncReport::default();
        let synced = sync::sync_folder(client, rclone, folder, &mut out, &mut report);
        notifier.destination(
            &key,
            &label,
            &folder.destination,
            report.destination_missing,
        );
        notifier.delivered(&label, &report.delivered);
        let after = sync::run_after(folder, &report.delivered);

        let errors: Vec<anyhow::Error> =
            [synced.err(), after.err()].into_iter().flatten().collect();
        for e in &errors {
            error!("{}: {:#}", label, e);
        }
        notifier.outcome(&key, &label, errors.first());
        if !errors.is_empty() {
            failed.push(label);
        }
    }
    if !failed.is_empty() {
        bail!("sync failed for {}", failed.join(", "));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::Mutex;

    // Serialize tests that mutate the environment the token chain reads, so
    // cargo's parallel test runner can't race a set/remove against another
    // test's read.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// Stops a test picking up a real token from the developer's environment.
    /// Caller holds `ENV_LOCK`.
    fn clear_token_env() {
        std::env::remove_var("PUTIO_TOKEN");
        std::env::remove_var("PUTIO_TOKEN_COMMAND");
        std::env::remove_var("PUTIO_TOKEN_FILE");
        std::env::set_var("XDG_CONFIG_HOME", "/nonexistent-putio-test-config");
    }

    #[test]
    fn config_missing_parent_id() {
        let result = Config::try_parse_from(["putio"]);
        assert!(result.is_err(), "Should fail when parent_id is missing");
    }

    #[test]
    fn config_resolve_token_no_source_lists_every_source() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_token_env();
        let mut config = Config::try_parse_from(["putio", "921234"]).expect("parse");
        let err = config.resolve_token().expect_err("no token is an error");
        let msg = err.to_string();
        assert!(msg.contains("--token-command"), "{}", msg);
        assert!(msg.contains("--token-file"), "{}", msg);
        assert!(msg.contains("PUTIO_TOKEN"), "{}", msg);
    }

    #[test]
    fn config_resolve_token_from_env() -> Result<(), String> {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_token_env();
        std::env::set_var("PUTIO_TOKEN", "test_token_from_env");
        let mut config = Config::try_parse_from(["putio", "921234"]).map_err(|e| e.to_string())?;
        let resolved = config.resolve_token();
        std::env::remove_var("PUTIO_TOKEN");
        resolved.map_err(|e| e.to_string())?;
        assert_eq!(config.oauth_token.expose(), "test_token_from_env");
        assert_eq!(config.parent_id, Some(921234));
        Ok(())
    }

    #[test]
    fn config_login_needs_no_parent_id() -> Result<(), String> {
        let config = Config::try_parse_from(["putio", "--login"]).map_err(|e| e.to_string())?;
        assert!(config.login);
        assert_eq!(config.parent_id, None);
        Ok(())
    }

    #[test]
    fn config_logout_needs_no_parent_id() -> Result<(), String> {
        let config = Config::try_parse_from(["putio", "--logout"]).map_err(|e| e.to_string())?;
        assert!(config.logout);
        Ok(())
    }

    #[test]
    fn config_login_and_logout_conflict() {
        let result = Config::try_parse_from(["putio", "--login", "--logout"]);
        assert!(result.is_err());
    }

    #[test]
    fn config_login_rejects_a_parent_id() {
        let result = Config::try_parse_from(["putio", "--login", "921234"]);
        assert!(result.is_err());
    }

    #[test]
    fn config_resolve_token_from_command() -> Result<(), String> {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_token_env();
        let mut config = Config::try_parse_from([
            "putio",
            "921234",
            "--token-command",
            "echo token_from_command",
        ])
        .map_err(|e| e.to_string())?;
        config.resolve_token().map_err(|e| e.to_string())?;
        assert_eq!(config.oauth_token.expose(), "token_from_command");
        Ok(())
    }

    #[test]
    fn config_resolve_token_failing_command_does_not_fall_back_to_env() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_token_env();
        std::env::set_var("PUTIO_TOKEN", "token_from_env");
        let mut config = Config::try_parse_from(["putio", "921234", "--token-command", "exit 3"])
            .expect("parse");
        let result = config.resolve_token();
        std::env::remove_var("PUTIO_TOKEN");
        let err = result.expect_err("a failing token command is an error");
        assert!(err.to_string().contains("exit status 3"), "{}", err);
    }

    #[test]
    fn config_resolve_token_command_beats_env() -> Result<(), String> {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_token_env();
        std::env::set_var("PUTIO_TOKEN", "token_from_env");
        let mut config = Config::try_parse_from([
            "putio",
            "921234",
            "--token-command",
            "echo token_from_command",
        ])
        .map_err(|e| e.to_string())?;
        let resolved = config.resolve_token();
        std::env::remove_var("PUTIO_TOKEN");
        resolved.map_err(|e| e.to_string())?;
        assert_eq!(config.oauth_token.expose(), "token_from_command");
        Ok(())
    }

    #[test]
    fn config_resolve_token_from_file() -> Result<(), String> {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_token_env();
        let path = write_token_file("from_file", "token_from_file\n", 0o600)?;
        let mut config = Config::try_parse_from([
            "putio",
            "921234",
            "--token-file",
            &path.display().to_string(),
        ])
        .map_err(|e| e.to_string())?;
        let resolved = config.resolve_token();
        let _ = fs::remove_file(&path);
        resolved.map_err(|e| e.to_string())?;
        assert_eq!(config.oauth_token.expose(), "token_from_file");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn config_resolve_token_rejects_a_world_readable_file() -> Result<(), String> {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_token_env();
        let path = write_token_file("world_readable", "token_from_file\n", 0o644)?;
        let mut config = Config::try_parse_from([
            "putio",
            "921234",
            "--token-file",
            &path.display().to_string(),
        ])
        .map_err(|e| e.to_string())?;
        let result = config.resolve_token();
        let _ = fs::remove_file(&path);
        let err = result.expect_err("a 0644 token file must be refused");
        assert!(err.to_string().contains("chmod 600"), "{}", err);
        Ok(())
    }

    #[test]
    fn config_resolve_token_from_the_default_file() -> Result<(), String> {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_token_env();
        let config_home = std::env::temp_dir().join(format!(
            "putio-test-xdg-{}-{}",
            std::process::id(),
            "default"
        ));
        let dir = config_home.join("putio");
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let path = dir.join("token");
        fs::write(&path, "token_from_default_file\n").map_err(|e| e.to_string())?;
        set_mode(&path, 0o600)?;
        std::env::set_var("XDG_CONFIG_HOME", &config_home);

        let mut config = Config::try_parse_from(["putio", "921234"]).map_err(|e| e.to_string())?;
        let resolved = config.resolve_token();
        let _ = fs::remove_dir_all(&config_home);
        resolved.map_err(|e| e.to_string())?;
        assert_eq!(config.oauth_token.expose(), "token_from_default_file");
        Ok(())
    }

    #[test]
    fn ensure_token_keeps_a_token_the_caller_already_set() -> Result<(), String> {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_token_env();
        std::env::set_var("PUTIO_TOKEN", "token_from_env");
        let mut config = Config::try_parse_from(["putio", "921234"]).map_err(|e| e.to_string())?;
        config.oauth_token =
            Token::parse("token_from_the_caller", "a test").map_err(|e| e.to_string())?;
        let ensured = config.ensure_token();
        std::env::remove_var("PUTIO_TOKEN");
        ensured.map_err(|e| e.to_string())?;
        assert_eq!(config.oauth_token.expose(), "token_from_the_caller");
        Ok(())
    }

    #[test]
    fn ensure_token_resolves_when_the_caller_set_none() -> Result<(), String> {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_token_env();
        std::env::set_var("PUTIO_TOKEN", "token_from_env");
        let mut config = Config::try_parse_from(["putio", "921234"]).map_err(|e| e.to_string())?;
        let ensured = config.ensure_token();
        std::env::remove_var("PUTIO_TOKEN");
        ensured.map_err(|e| e.to_string())?;
        assert_eq!(config.oauth_token.expose(), "token_from_env");
        Ok(())
    }

    #[test]
    fn config_debug_does_not_leak_the_token() -> Result<(), String> {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_token_env();
        std::env::set_var("PUTIO_TOKEN", "sup3rs3cret");
        let mut config = Config::try_parse_from(["putio", "921234"]).map_err(|e| e.to_string())?;
        let resolved = config.resolve_token();
        std::env::remove_var("PUTIO_TOKEN");
        resolved.map_err(|e| e.to_string())?;
        let debug = format!("{:?}", config);
        assert!(!debug.contains("sup3rs3cret"), "{}", debug);
        assert!(debug.contains("Token(***)"), "{}", debug);
        Ok(())
    }

    fn write_token_file(name: &str, contents: &str, mode: u32) -> Result<PathBuf, String> {
        let path =
            std::env::temp_dir().join(format!("putio-test-token-{}-{}", std::process::id(), name));
        fs::write(&path, contents).map_err(|e| e.to_string())?;
        set_mode(&path, mode)?;
        Ok(path)
    }

    #[cfg(unix)]
    fn set_mode(path: &Path, mode: u32) -> Result<(), String> {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(|e| e.to_string())
    }

    #[cfg(not(unix))]
    fn set_mode(_path: &Path, _mode: u32) -> Result<(), String> {
        Ok(())
    }

    #[test]
    fn config_file_type_and_delete_type_conflict() {
        let result = Config::try_parse_from([
            "putio",
            "921234",
            "--file-type",
            "VIDEO",
            "--delete-type",
            "ARCHIVE",
        ]);
        assert!(
            result.is_err(),
            "--file-type and --delete-type must be mutually exclusive"
        );
    }

    #[test]
    fn config_delete_type_repeatable() -> Result<(), String> {
        let config = Config::try_parse_from([
            "putio",
            "921234",
            "--delete-type",
            "ARCHIVE",
            "--delete-type",
            "IMAGE",
        ])
        .map_err(|e| e.to_string())?;
        assert_eq!(config.delete_type, vec![FileType::Archive, FileType::Image]);
        Ok(())
    }

    #[test]
    fn config_rejects_unknown_file_type() {
        let result = Config::try_parse_from(["putio", "921234", "--file-type", "VIDEOS"]);
        assert!(result.is_err(), "a typo must not be passed to the API");
    }

    /// Deleting a folder on put.io deletes everything inside it.
    #[test]
    fn config_rejects_folder_as_a_delete_type() {
        let result = Config::try_parse_from(["putio", "921234", "--delete-type", "FOLDER"]);
        assert!(result.is_err());
    }

    #[test]
    fn config_file_type_is_case_insensitive() -> Result<(), String> {
        let config = Config::try_parse_from(["putio", "921234", "--file-type", "video"])
            .map_err(|e| e.to_string())?;
        assert_eq!(config.file_type, Some(FileType::Video));
        Ok(())
    }

    #[test]
    fn schedule_install_defaults_to_hourly() {
        let config = Config::try_parse_from(["putio", "schedule", "install"]).expect("parse");
        match config.command {
            Some(Command::Schedule {
                action: ScheduleAction::Install { every, .. },
            }) => assert_eq!(every, 3600),
            other => panic!("{:?}", other),
        }
    }

    #[test]
    fn schedule_install_takes_an_interval_and_refuses_a_short_one() {
        let config = Config::try_parse_from(["putio", "schedule", "install", "--every", "30m"])
            .expect("parse");
        assert!(matches!(
            config.command,
            Some(Command::Schedule {
                action: ScheduleAction::Install { every: 1800, .. }
            })
        ));
        assert!(Config::try_parse_from(["putio", "schedule", "install", "--every", "1m"]).is_err());
    }

    #[test]
    fn schedule_remove_and_status_parse() {
        for (arg, action) in [
            ("remove", ScheduleAction::Remove),
            ("status", ScheduleAction::Status),
        ] {
            let config = Config::try_parse_from(["putio", "schedule", arg]).expect("parse");
            match config.command {
                Some(Command::Schedule { action: got }) => assert_eq!(got, action),
                other => panic!("{:?}", other),
            }
        }
    }

    #[test]
    fn sync_needs_no_folder_id() {
        let config = Config::try_parse_from(["putio", "sync"]).expect("parse");
        assert!(matches!(
            config.command,
            Some(Command::Sync { config: None })
        ));
        assert_eq!(config.parent_id, None);
    }

    #[test]
    fn sync_takes_a_config_path_and_the_token_flags() {
        let config = Config::try_parse_from([
            "putio",
            "--token-file",
            "/run/putio-token",
            "sync",
            "--config",
            "/etc/putio.toml",
        ])
        .expect("parse");
        assert_eq!(config.token_file, Some(PathBuf::from("/run/putio-token")));
        match config.command {
            Some(Command::Sync { config }) => {
                assert_eq!(config, Some(PathBuf::from("/etc/putio.toml")))
            }
            other => panic!("{:?}", other),
        }
    }

    /// The old form keeps working for scripts like the server's.
    #[test]
    fn a_folder_id_is_still_not_a_subcommand() {
        let config =
            Config::try_parse_from(["putio", "123456789", "--max-display", "1"]).expect("parse");
        assert!(config.command.is_none());
        assert_eq!(config.parent_id, Some(123456789));
    }

    /// Every type the API knows is accepted under its API name.
    #[test]
    fn config_accepts_every_api_type_name() {
        for file_type in FileType::ALL {
            let config =
                Config::try_parse_from(["putio", "921234", "--file-type", file_type.as_str()])
                    .unwrap_or_else(|e| panic!("{} rejected: {}", file_type.as_str(), e));
            assert_eq!(config.file_type, Some(file_type));
        }
    }

    #[test]
    fn config_invalid_parent_id() {
        let result = Config::try_parse_from(["putio", "not_a_number"]);
        assert!(result.is_err());
    }

    #[test]
    fn config_invalid_max_display() {
        let result = Config::try_parse_from(["putio", "123", "--max-display", "not_a_number"]);
        assert!(result.is_err());
    }
}
