//! `putio schedule`: run `putio sync` every so often on a Mac, with launchd.
//!
//! `install` writes a LaunchAgent to `~/Library/LaunchAgents` and loads it, so
//! sync runs at login and then on an interval, with nobody editing a plist.
//! launchd never starts a run while the last one is still going, and an
//! interval missed while the Mac slept becomes one run when it wakes.
//!
//! Each run is wrapped in `caffeinate -i`, so the Mac does not idle-sleep in
//! the middle of a download. Closing the lid still sleeps it.

use anyhow::{bail, Context, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The launchd job's name.
pub const LABEL: &str = "putio.sync";

/// Shortest interval allowed: more often only spends put.io API calls.
const MIN_INTERVAL_SECS: u64 = 5 * 60;

/// Where launchd looks for `PATH` lookups made by the job; rclone's usual
/// homes come first.
const JOB_PATH: &str = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";

/// Everything that goes into the LaunchAgent.
#[derive(Debug, Clone, PartialEq)]
pub struct Job {
    /// The `putio` program, as an absolute path.
    pub program: PathBuf,
    /// Arguments before `sync`, such as `--token-file PATH`.
    pub token_args: Vec<String>,
    /// The configuration file `sync` reads, as an absolute path.
    pub config: PathBuf,
    /// Seconds between runs.
    pub interval_secs: u64,
    /// Where the job's output goes.
    pub log: PathBuf,
    /// The folder holding the rclone `putio schedule install` found, searched
    /// first by the job: launchd does not use the shell's `PATH`.
    pub rclone_dir: Option<PathBuf>,
}

impl Job {
    /// The command launchd runs, program first.
    pub fn arguments(&self) -> Vec<String> {
        let mut args = vec![
            "/usr/bin/caffeinate".to_string(),
            "-i".to_string(),
            self.program.display().to_string(),
        ];
        args.extend(self.token_args.iter().cloned());
        args.extend([
            "sync".to_string(),
            "--config".to_string(),
            self.config.display().to_string(),
        ]);
        args
    }

    /// The `PATH` the job runs with: rclone's folder, then the usual places.
    /// A folder that cannot go in a `PATH` (it holds a `:`) is left out.
    pub fn path(&self) -> String {
        match &self.rclone_dir {
            Some(dir) => {
                let dir = dir.display().to_string();
                if dir.contains(':') || JOB_PATH.split(':').any(|d| d == dir) {
                    JOB_PATH.to_string()
                } else {
                    format!("{}:{}", dir, JOB_PATH)
                }
            }
            None => JOB_PATH.to_string(),
        }
    }

    /// The LaunchAgent property list.
    pub fn plist(&self) -> String {
        let args: String = self
            .arguments()
            .iter()
            .map(|a| format!("        <string>{}</string>\n", xml_escape(a)))
            .collect();
        let log = xml_escape(&self.log.display().to_string());
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
{args}    </array>
    <key>StartInterval</key>
    <integer>{interval}</integer>
    <key>RunAtLoad</key>
    <true/>
    <key>EnvironmentVariables</key>
    <dict>
        <key>PATH</key>
        <string>{path}</string>
        <key>RUST_LOG</key>
        <string>info</string>
    </dict>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
</dict>
</plist>
"#,
            label = LABEL,
            args = args,
            interval = self.interval_secs,
            path = xml_escape(&self.path()),
            log = log,
        )
    }
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Parse an interval such as `90m`, `1h` or `3600s` into seconds. A bare
/// number is minutes.
pub fn parse_interval(text: &str) -> Result<u64> {
    let text = text.trim();
    let split = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let number: u64 = number
        .parse()
        .with_context(|| format!("`{}` is not an interval such as 30m or 2h", text))?;
    let unit_secs = match unit.trim() {
        "s" | "sec" | "secs" => 1,
        "" | "m" | "min" | "mins" => 60,
        "h" | "hr" | "hrs" | "hour" | "hours" => 3600,
        other => bail!("unknown unit `{}` in `{}`; use s, m or h", other, text),
    };
    let secs = number
        .checked_mul(unit_secs)
        .with_context(|| format!("`{}` is too long", text))?;
    if secs < MIN_INTERVAL_SECS {
        bail!(
            "`{}` is too often; the shortest interval is {} minutes",
            text,
            MIN_INTERVAL_SECS / 60
        );
    }
    Ok(secs)
}

/// `30 minutes`, `1 hour`, `90 minutes`, `2 hours`.
pub fn describe_interval(secs: u64) -> String {
    let plural = |n: u64, unit: &str| format!("{} {}{}", n, unit, if n == 1 { "" } else { "s" });
    if secs.is_multiple_of(3600) {
        plural(secs / 3600, "hour")
    } else if secs.is_multiple_of(60) {
        plural(secs / 60, "minute")
    } else {
        plural(secs, "second")
    }
}

fn home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .context("$HOME is not set")
}

/// `~/Library/LaunchAgents/putio.sync.plist`.
pub fn plist_path() -> Result<PathBuf> {
    Ok(home()?
        .join("Library/LaunchAgents")
        .join(format!("{}.plist", LABEL)))
}

/// `~/Library/Logs/putio/sync.log`, where Console.app finds it.
pub fn log_path() -> Result<PathBuf> {
    Ok(home()?.join("Library/Logs/putio/sync.log"))
}

fn ensure_macos() -> Result<()> {
    if !cfg!(target_os = "macos") {
        bail!(
            "putio schedule uses launchd, so it works on macOS only. Elsewhere, run \
             `putio sync` from a systemd timer or cron; the README has an example"
        );
    }
    Ok(())
}

/// `gui/<uid>`, the launchd domain of the logged-in user.
fn domain() -> Result<String> {
    let output = Command::new("/usr/bin/id")
        .arg("-u")
        .output()
        .context("running id -u")?;
    let uid = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !output.status.success() || uid.is_empty() {
        bail!("could not find the user id");
    }
    Ok(format!("gui/{}", uid))
}

fn launchctl(args: &[&str]) -> Result<std::process::Output> {
    Command::new("/bin/launchctl")
        .args(args)
        .output()
        .with_context(|| format!("running launchctl {}", args.join(" ")))
}

/// Write the LaunchAgent for `job` and load it, replacing any earlier one.
/// The first run starts straight away.
pub fn install(job: &Job) -> Result<()> {
    ensure_macos()?;
    let plist = plist_path()?;
    for dir in [plist.parent(), job.log.parent()].into_iter().flatten() {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let domain = domain()?;
    let target = format!("{}/{}", domain, LABEL);
    // Unload an earlier version first; launchd refuses to load a label twice.
    // Failing here only means it was not loaded.
    let _ = launchctl(&["bootout", &target]);

    let tmp = plist.with_extension("plist.tmp");
    fs::write(&tmp, job.plist()).with_context(|| format!("writing {}", tmp.display()))?;
    fs::rename(&tmp, &plist).with_context(|| format!("writing {}", plist.display()))?;

    // A job switched off with `launchctl disable` stays off across loads.
    let _ = launchctl(&["enable", &target]);
    let plist_arg = plist.display().to_string();
    let output = launchctl(&["bootstrap", &domain, &plist_arg])?;
    if !output.status.success() {
        bail!(
            "launchctl could not load {}: {}",
            plist.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

/// Unload the LaunchAgent and delete it. Returns whether there was one.
pub fn remove() -> Result<bool> {
    ensure_macos()?;
    let plist = plist_path()?;
    let target = format!("{}/{}", domain()?, LABEL);
    let loaded = launchctl(&["bootout", &target])?.status.success();
    let existed = match fs::remove_file(&plist) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(e).with_context(|| format!("removing {}", plist.display())),
    };
    Ok(loaded || existed)
}

/// What [`status`] found.
#[derive(Debug, Default, PartialEq)]
pub struct Status {
    pub installed: bool,
    pub loaded: bool,
    pub running: bool,
    pub interval_secs: Option<u64>,
    pub last_exit: Option<String>,
}

/// Whether the LaunchAgent is installed and loaded, and how its last run went.
pub fn status() -> Result<Status> {
    ensure_macos()?;
    let mut status = Status::default();
    if let Ok(text) = fs::read_to_string(plist_path()?) {
        status.installed = true;
        status.interval_secs = plist_interval(&text);
    }
    let target = format!("{}/{}", domain()?, LABEL);
    let output = launchctl(&["print", &target])?;
    if output.status.success() {
        status.loaded = true;
        let text = String::from_utf8_lossy(&output.stdout);
        status.running = print_field(&text, "state").as_deref() == Some("running");
        status.last_exit = print_field(&text, "last exit code");
    }
    Ok(status)
}

/// The `StartInterval` of a plist [`Job::plist`] wrote.
fn plist_interval(plist: &str) -> Option<u64> {
    let after = plist.split("<key>StartInterval</key>").nth(1)?;
    let value = after
        .split("<integer>")
        .nth(1)?
        .split("</integer>")
        .next()?;
    value.trim().parse().ok()
}

/// A top-level `key = value` line from `launchctl print`.
fn print_field(text: &str, key: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let (k, v) = line.trim().split_once(" = ")?;
        (k == key).then(|| v.trim().to_string())
    })
}

/// The last `n` lines of the file at `path`, or nothing if it is missing.
pub fn tail(path: &Path, n: usize) -> Vec<String> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(n)..]
        .iter()
        .map(|l| l.to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job() -> Job {
        Job {
            program: PathBuf::from("/usr/local/bin/putio"),
            token_args: vec![],
            config: PathBuf::from("/Users/me/.config/putio/config.toml"),
            interval_secs: 3600,
            log: PathBuf::from("/Users/me/Library/Logs/putio/sync.log"),
            rclone_dir: None,
        }
    }

    #[test]
    fn the_job_searches_rclones_folder_first() {
        let mut job = job();
        assert_eq!(job.path(), JOB_PATH);
        job.rclone_dir = Some(PathBuf::from("/Users/me/.local/bin"));
        assert_eq!(job.path(), format!("/Users/me/.local/bin:{}", JOB_PATH));
        assert!(job.plist().contains(&format!(
            "<string>/Users/me/.local/bin:{}</string>",
            JOB_PATH
        )));
        job.rclone_dir = Some(PathBuf::from("/usr/local/bin"));
        assert_eq!(job.path(), JOB_PATH, "already searched");
        job.rclone_dir = Some(PathBuf::from("/Users/me/odd:dir"));
        assert_eq!(job.path(), JOB_PATH, "cannot go in a PATH");
    }

    #[test]
    fn intervals() {
        assert_eq!(parse_interval("1h").unwrap(), 3600);
        assert_eq!(parse_interval("90m").unwrap(), 5400);
        assert_eq!(parse_interval("45").unwrap(), 2700);
        assert_eq!(parse_interval("2 hours").unwrap(), 7200);
        assert_eq!(parse_interval("600s").unwrap(), 600);
        for bad in ["", "h", "1d", "-5m", "1m", "299s", "99999999999999999999h"] {
            assert!(parse_interval(bad).is_err(), "{:?}", bad);
        }
    }

    #[test]
    fn interval_descriptions() {
        assert_eq!(describe_interval(3600), "1 hour");
        assert_eq!(describe_interval(7200), "2 hours");
        assert_eq!(describe_interval(5400), "90 minutes");
        assert_eq!(describe_interval(301), "301 seconds");
    }

    #[test]
    fn runs_sync_under_caffeinate() {
        let mut job = job();
        job.token_args = vec!["--token-file".into(), "/Users/me/token".into()];
        assert_eq!(
            job.arguments(),
            [
                "/usr/bin/caffeinate",
                "-i",
                "/usr/local/bin/putio",
                "--token-file",
                "/Users/me/token",
                "sync",
                "--config",
                "/Users/me/.config/putio/config.toml"
            ]
        );
    }

    #[test]
    fn plist_has_the_job_and_reads_back_its_interval() {
        let plist = job().plist();
        assert!(plist.contains("<string>putio.sync</string>"));
        assert!(plist.contains("<string>/usr/local/bin/putio</string>"));
        assert!(plist.contains("<key>RunAtLoad</key>\n    <true/>"));
        assert!(plist.contains("/opt/homebrew/bin"));
        assert_eq!(plist_interval(&plist), Some(3600));
    }

    /// Apple's own checker accepts the plist, odd characters and all.
    #[cfg(target_os = "macos")]
    #[test]
    fn plutil_accepts_the_plist() {
        let mut job = job();
        job.config = PathBuf::from("/Users/me/Tom & Jerry's <tv>/config.toml");
        let path = std::env::temp_dir().join(format!("putio-plist-{}.plist", std::process::id()));
        fs::write(&path, job.plist()).unwrap();
        let output = Command::new("/usr/bin/plutil")
            .arg("-lint")
            .arg(&path)
            .output()
            .unwrap();
        let _ = fs::remove_file(&path);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }

    #[test]
    fn plist_escapes_paths() {
        let mut job = job();
        job.config = PathBuf::from("/Users/me/Tom & Jerry <tv>/config.toml");
        let plist = job.plist();
        assert!(plist.contains("Tom &amp; Jerry &lt;tv&gt;"));
        assert!(!plist.contains("Tom & Jerry"));
    }

    #[test]
    fn reads_launchctl_print_fields() {
        let text = "gui/501/putio.sync = {\n\tactive count = 0\n\tstate = not running\n\
                    \tlast exit code = 1\n\tprogram = /usr/bin/caffeinate\n}";
        assert_eq!(print_field(text, "state").as_deref(), Some("not running"));
        assert_eq!(print_field(text, "last exit code").as_deref(), Some("1"));
        assert_eq!(print_field(text, "runs"), None);
    }

    #[test]
    fn tail_keeps_the_last_lines() {
        let path = std::env::temp_dir().join(format!("putio-tail-{}", std::process::id()));
        fs::write(&path, "a\nb\nc\n").unwrap();
        assert_eq!(tail(&path, 2), ["b", "c"]);
        assert_eq!(tail(&path, 10), ["a", "b", "c"]);
        let _ = fs::remove_file(&path);
        assert!(tail(&path, 2).is_empty());
    }
}
