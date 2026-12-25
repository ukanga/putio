//! The `putio` command line: argument parsing, the token flags, and turning
//! arguments into calls on [`crate::sync`].

use crate::api::{Client, FileType};
use crate::config::{self, SyncConfig};
use crate::notify::Notifier;
use crate::problem::{Kind, Problem};
use crate::rclone::Rclone;
use crate::schedule::{self, Job};
use crate::setup;
use crate::sync::{self, CleanupOptions, DownloadOptions, SyncReport};
use crate::token::{self, Token};
use anyhow::{anyhow, bail, Context, Result};
use clap::builder::PossibleValue;
use clap::{Parser, Subcommand, ValueEnum};
use log::error;
use std::fs;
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
#[command(version, about = "List, download, and clean up files on put.io", long_about = None)]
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
    /// Answer a few questions to set up `putio sync`: the put.io login, which
    /// folders to download and where to, and (on a Mac) running it on its own
    Setup {
        /// Configuration file to write [default: ~/.config/putio/config.toml]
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
        Some(Command::Setup { config: path }) => return run_setup(&mut config, path),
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

/// How often `putio setup` schedules `putio sync`.
const SETUP_INTERVAL_SECS: u64 = 3600;

/// `putio setup`: questions on the terminal, ending in a configuration file,
/// a saved token, and on a Mac a schedule.
fn run_setup(config: &mut Config, path: Option<PathBuf>) -> Result<()> {
    use std::io::IsTerminal;
    if !io::stdin().is_terminal() {
        bail!("putio setup asks questions, so run it in a terminal window");
    }
    let path = config_path(path)?;
    let home = PathBuf::from(
        std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .context("$HOME is not set")?,
    );
    let mut prompt = setup::Prompt::new(io::stdin().lock(), io::stdout());

    prompt.say("putio setup: a few questions, and putio will download your put.io folders.")?;
    prompt.say("Press Enter to take the suggestion in [brackets]. Ctrl-C stops at any time.\n")?;

    // rclone first: without it nothing can download, so asking anything else
    // would only mean answering it all again later.
    let rclone_settings = SyncConfig::load(&path)
        .map(|existing| existing.rclone)
        .unwrap_or_default();
    let has_rclone = || Rclone::new(&rclone_settings, &Token::default()).is_ok();
    if !has_rclone() && !(setup_rclone(&mut prompt)? && has_rclone()) {
        prompt.say(
            "putio downloads with rclone, which is not installed. Install it from \
             https://rclone.org/install/, then run putio setup again.",
        )?;
        return Ok(());
    }

    let client = setup_login(config, &mut prompt)?;

    // Folders.
    let listed = client.list_folders(0)?;
    if listed.is_empty() {
        prompt.say("\nYour put.io account has no folders at its top level.")?;
    } else {
        prompt.say("\nYour put.io folders:")?;
        for (i, folder) in listed.iter().enumerate() {
            prompt.say(&format!("  {}. {}", i + 1, folder.name))?;
        }
    }
    let picked: Vec<(String, i64)> = loop {
        let answer = prompt.ask(
            "\nWhich folders should putio download? Type their numbers \
             (e.g. 1,3), or paste a put.io folder link:",
            None,
        )?;
        if let Some(id) = setup::folder_id_from(&answer).filter(|_| answer.contains("put.io")) {
            match client.folder_path(id) {
                Ok(names) => break vec![(names.last().cloned().unwrap_or_default(), id)],
                Err(e) => prompt.say(&format!("That folder could not be opened: {:#}", e))?,
            }
            continue;
        }
        match setup::parse_selection(&answer, listed.len()) {
            Ok(indexes) => {
                break indexes
                    .into_iter()
                    .map(|i| (listed[i].name.clone(), listed[i].id))
                    .collect()
            }
            Err(e) => prompt.say(&format!("{}. Try again.", e))?,
        }
    };

    // Destinations.
    let mut choices = Vec::new();
    for (name, putio_id) in picked {
        let suggested = setup::default_destination(&home, &name);
        let destination = loop {
            let answer = prompt.ask(
                &format!("Where should files from “{}” go?", name),
                Some(&suggested.display().to_string()),
            )?;
            let created = setup::destination_from(&home, &answer).and_then(|dir| {
                fs::create_dir_all(&dir)
                    .with_context(|| format!("could not create {}", dir.display()))?;
                Ok(dir)
            });
            match created {
                Ok(dir) => break dir,
                Err(e) => prompt.say(&format!("{:#}. Try again.", e))?,
            }
        };
        choices.push(setup::Choice {
            name,
            putio_id,
            destination,
        });
    }

    prompt
        .say("\nputio moves files: each one is downloaded, checked, then deleted from put.io.")?;
    if !prompt.confirm("Go ahead with these folders?", true)? {
        bail!("nothing was changed");
    }

    // The configuration file. An old one is kept beside it.
    if path.exists() {
        if !prompt.confirm(
            &format!("{} already exists. Replace it?", path.display()),
            false,
        )? {
            bail!("{} was left as it was", path.display());
        }
        let backup = path.with_extension("toml.bak");
        fs::copy(&path, &backup).with_context(|| format!("backing up {}", path.display()))?;
        prompt.say(&format!("The old one is saved as {}.", backup.display()))?;
    }
    let text = setup::config_text(&choices, &rclone_settings);
    SyncConfig::parse(&text).context("putio setup wrote a configuration it cannot read")?;
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    fs::write(&path, text).with_context(|| format!("writing {}", path.display()))?;
    prompt.say(&format!("Saved the settings in {}.", path.display()))?;

    // Running on its own.
    if cfg!(target_os = "macos")
        && prompt.confirm("\nDownload on its own every hour from now on?", true)?
    {
        let job = schedule_job(config, Some(path.clone()), SETUP_INTERVAL_SECS)?;
        schedule::install(&job)?;
        prompt.say("Done. putio will download every hour, starting now.")?;
        prompt.say("You will get a notification when files arrive.")?;
        prompt.say(
            "To stop: putio schedule remove. To see how it is going: putio schedule status.",
        )?;
    } else {
        prompt.say("\nDone. Run `putio sync` to download now.")?;
    }
    Ok(())
}

/// The put.io login for `putio setup`: the one given or saved if put.io
/// accepts it, otherwise one pasted in and then saved.
fn setup_login(
    config: &mut Config,
    prompt: &mut setup::Prompt<impl io::BufRead, impl io::Write>,
) -> Result<Client> {
    let given = config.token_command.is_some() || config.token_file.is_some();
    let existing = if given {
        Some(token::resolve(
            config.token_command.as_deref(),
            config.token_file.as_deref(),
        )?)
    } else {
        token::resolve_stored().ok()
    };
    if let Some(token) = existing {
        let client = Client::new(&token);
        match client.list_folders(0) {
            Ok(_) => {
                prompt.say("Your saved put.io login works.")?;
                config.oauth_token = token;
                return Ok(client);
            }
            Err(e) if given || !is_login_rejected(&e) => return Err(e),
            Err(_) => prompt.say("put.io no longer accepts the saved login.")?,
        }
    }

    prompt.say("putio needs a put.io token to reach your files. To get one:")?;
    prompt.say(&format!("  1. Open {}", token::TOKEN_PAGE))?;
    prompt.say("  2. Click Create App, give it any name, and save")?;
    prompt.say("  3. Click the key icon next to the app and copy its OAuth token")?;
    for _ in 0..3 {
        let answer =
            prompt.ask_hidden("Paste the token here (it will not show) and press Enter:")?;
        let Ok(token) = Token::parse(&answer, "the pasted text") else {
            prompt.say(
                "That does not look like a put.io token. Copy only the token and paste it again.",
            )?;
            continue;
        };
        let client = Client::new(&token);
        match client.list_folders(0) {
            Ok(_) => {
                let saved = token::save(&token)?;
                prompt.say(&format!(
                    "put.io accepted it. Saved in {}.",
                    saved.display()
                ))?;
                config.oauth_token = token;
                return Ok(client);
            }
            Err(e) if is_login_rejected(&e) => {
                prompt.say("put.io did not accept that token. Check it and paste it again.")?
            }
            Err(e) => return Err(e),
        }
    }
    bail!("no working put.io token was given; run putio setup again when you have one")
}

fn is_login_rejected(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<Problem>()
        .is_some_and(|p| p.kind() == Kind::LoginRejected)
}

/// Offer to install rclone with Homebrew. True once rclone is installed.
fn setup_rclone(prompt: &mut setup::Prompt<impl io::BufRead, impl io::Write>) -> Result<bool> {
    let brew = ["/opt/homebrew/bin/brew", "/usr/local/bin/brew"]
        .into_iter()
        .map(Path::new)
        .find(|p| p.is_file());
    let Some(brew) = brew else {
        return Ok(false);
    };
    if !prompt.confirm(
        "putio downloads with rclone, which is not installed. Install it with Homebrew now?",
        true,
    )? {
        return Ok(false);
    }
    let status = std::process::Command::new(brew)
        .args(["install", "rclone"])
        .status()
        .context("running Homebrew")?;
    Ok(status.success())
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
                Some(code) if code.starts_with("(never") => {
                    if status.running {
                        println!("This is its first run.");
                    } else {
                        println!("It has not run yet.");
                    }
                }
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
    // Fails now, not at 3am, if rclone is missing. The job looks in the
    // folder it was found in, since launchd does not use this shell's PATH.
    let rclone = Rclone::new(&sync_config.rclone, &token)?;
    let rclone_dir = rclone.program().parent().map(Path::to_path_buf);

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
        rclone_dir,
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
