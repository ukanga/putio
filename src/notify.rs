//! Desktop notifications for `putio sync`: files arrived, a folder failed, a
//! destination went missing.
//!
//! macOS only, through `osascript`; elsewhere nothing is shown. A notification
//! that cannot be shown is logged and otherwise ignored: it never fails a run.
//!
//! Lasting conditions, a failing folder or a missing drive, are announced when
//! they start or their reason changes, not on every run while they last. Each
//! is remembered by a marker file under `~/.config/putio/state/` holding the
//! message shown, removed once it clears.

use log::{debug, warn};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const TITLE: &str = "putio";

/// Shows notifications, or does nothing when they are off.
pub struct Notifier {
    enabled: bool,
    state_dir: Option<PathBuf>,
}

impl Notifier {
    /// Notifications as configured. Off anywhere but macOS.
    pub fn new(enabled: bool) -> Notifier {
        Notifier {
            enabled: enabled && cfg!(target_os = "macos"),
            state_dir: crate::token::config_dir().map(|d| d.join("state")),
        }
    }

    /// Files delivered by one folder in one run.
    pub fn delivered(&self, folder: &str, paths: &[PathBuf]) {
        if let Some(message) = delivered_message(paths) {
            self.show(folder, &message);
        }
    }

    /// Whether a folder's run failed. Announced when it starts failing, when
    /// it fails for a different reason, and again once it has worked in
    /// between.
    pub fn outcome(&self, key: &str, folder: &str, error: Option<&anyhow::Error>) {
        let message = error.map(crate::problem::summary);
        if self.changed(&format!("failed-{}", key), message.as_deref()) {
            if let Some(message) = message {
                self.show(folder, &message);
            }
        }
    }

    /// Whether a folder's destination is missing. Announced when it goes
    /// missing, and again once it has been back in between.
    pub fn destination(&self, key: &str, folder: &str, destination: &Path, missing: bool) {
        let message = missing.then(|| {
            format!(
                "{} was not found. Is the drive connected?",
                destination.display()
            )
        });
        if self.changed(&format!("missing-{}", key), message.as_deref()) {
            if let Some(message) = message {
                self.show(folder, &message);
            }
        }
    }

    /// Record `condition`'s message, `None` when it does not hold; true when
    /// it has just started or its message changed.
    fn changed(&self, condition: &str, message: Option<&str>) -> bool {
        if !self.enabled {
            return false;
        }
        match &self.state_dir {
            Some(dir) => started(dir, condition, message),
            None => message.is_some(),
        }
    }

    fn show(&self, subtitle: &str, message: &str) {
        if !self.enabled {
            return;
        }
        debug!("Notifying: {}: {}", subtitle, message);
        // The text goes in as arguments, never into the script itself, so
        // nothing in a file name can change what the script does.
        let result = Command::new("/usr/bin/osascript")
            .args([
                "-e",
                "on run argv",
                "-e",
                "display notification (item 1 of argv) with title (item 2 of argv) \
                 subtitle (item 3 of argv)",
                "-e",
                "end run",
                message,
                TITLE,
                subtitle,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        match result {
            Ok(status) if status.success() => {}
            Ok(status) => warn!("Could not show a notification: osascript {}", status),
            Err(e) => warn!("Could not show a notification: {}", e),
        }
    }
}

/// Record in `dir` the message of `condition`, `None` when it does not hold,
/// returning true only when it holds now with a message it did not have
/// before. Errors count as "did not before", so a broken state directory
/// means more notifications, never fewer.
fn started(dir: &Path, condition: &str, message: Option<&str>) -> bool {
    let marker = dir.join(condition);
    let Some(message) = message else {
        let _ = fs::remove_file(&marker);
        return false;
    };
    if fs::read_to_string(&marker).is_ok_and(|before| before == message) {
        return false;
    }
    if let Err(e) = fs::create_dir_all(dir).and_then(|()| fs::write(&marker, message)) {
        debug!("Could not record {}: {}", marker.display(), e);
    }
    true
}

/// "Delivered ep1.mkv", "Delivered 3 files: a.mkv, b.mkv and 1 more".
pub fn delivered_message(paths: &[PathBuf]) -> Option<String> {
    let names: Vec<String> = paths
        .iter()
        .map(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.display().to_string())
        })
        .collect();
    match names.as_slice() {
        [] => None,
        [one] => Some(format!("Delivered {}", one)),
        [a, b] => Some(format!("Delivered 2 files: {} and {}", a, b)),
        [a, b, rest @ ..] => Some(format!(
            "Delivered {} files: {}, {} and {} more",
            names.len(),
            a,
            b,
            rest.len()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delivered_messages() {
        let p = |names: &[&str]| -> Vec<PathBuf> {
            names
                .iter()
                .map(|n| PathBuf::from("/dest").join(n))
                .collect()
        };
        assert_eq!(delivered_message(&p(&[])), None);
        assert_eq!(
            delivered_message(&p(&["a.mkv"])).unwrap(),
            "Delivered a.mkv"
        );
        assert_eq!(
            delivered_message(&p(&["a.mkv", "b.mkv"])).unwrap(),
            "Delivered 2 files: a.mkv and b.mkv"
        );
        assert_eq!(
            delivered_message(&p(&["a.mkv", "b.mkv", "c.mkv", "d.mkv"])).unwrap(),
            "Delivered 4 files: a.mkv, b.mkv and 2 more"
        );
    }

    #[test]
    fn a_lasting_condition_is_announced_once_per_reason_until_it_clears() {
        let dir = std::env::temp_dir().join(format!("putio-notify-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        assert!(started(&dir, "failed-1", Some("a")), "first time");
        assert!(!started(&dir, "failed-1", Some("a")), "still failing");
        assert!(
            started(&dir, "failed-1", Some("b")),
            "failing for another reason"
        );
        assert!(!started(&dir, "failed-1", Some("b")), "still that reason");
        assert!(!started(&dir, "failed-1", None), "working again");
        assert!(started(&dir, "failed-1", Some("b")), "failing again");
        assert!(started(&dir, "failed-2", Some("b")), "another folder");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn off_means_silent_and_no_state() {
        let notifier = Notifier {
            enabled: false,
            state_dir: Some(PathBuf::from("/nonexistent/putio-state")),
        };
        assert!(!notifier.changed("failed-1", Some("boom")));
    }
}
