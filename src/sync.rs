//! Mirroring a put.io folder to a local directory: list what is still to
//! download, promote what has arrived, and clean up unwanted file types.
//!
//! Takes plain options rather than the command line's `Config`, so it can be
//! driven by something other than `putio`'s arguments.

use crate::api::{Client, File, FileType};
use anyhow::{Context, Result};
use log::{debug, warn};
use std::fs;
use std::io::{self, Write};
use std::path::Path;

/// Options for [`download`].
#[derive(Debug, Clone)]
pub struct DownloadOptions {
    /// The put.io folder to mirror.
    pub parent_id: i64,
    /// Results per API page.
    pub per_page: i8,
    /// Most URLs to print in one run; `None` prints them all.
    pub max_display: Option<u32>,
    /// Only consider files of this type.
    pub file_type: Option<FileType>,
}

/// Options for [`cleanup`].
#[derive(Debug, Clone)]
pub struct CleanupOptions {
    /// The put.io folder to clean.
    pub parent_id: i64,
    /// Results per API page.
    pub per_page: i8,
    /// File types to delete from put.io.
    pub delete_types: Vec<FileType>,
}

/// Download step: list files (optionally filtered by type), write a download
/// URL to `out` for each file not yet in `dir`, and for each file already in
/// `dir` delete put.io's copy and move the local one into `dir/completed`.
pub fn download(
    client: &Client,
    options: &DownloadOptions,
    dir: &Path,
    out: &mut impl Write,
) -> Result<()> {
    let downloaded_files = list_dir(dir)?;
    let file_type = options.file_type.map(FileType::as_str);

    let files = client.list_files(options.parent_id, options.per_page, file_type)?;
    debug!("Total files to process: {}", files.len());
    let mut num_printed: u32 = 0;

    for file in files {
        debug!(
            "Processing file: {} (type: {}, id: {})",
            file.name, file.file_type, file.id
        );
        if !downloaded_files.iter().any(|x| x == &file.name) {
            if options.max_display.is_none_or(|max| num_printed < max) {
                // Only this arm needs a URL. A file already on disk is about
                // to be deleted from put.io, and one past `max_display` is not
                // being downloaded this run.
                let download_url = client.file_url(file.id)?;
                num_printed += 1;
                writeln!(out, "{}", download_url)?;
            }
        } else {
            debug!("Deleting file with ID: {} (file: {})", file.id, file.name);
            // Strict: the rename below moves the local copy out of the way,
            // so a delete that did not take means a later run downloads the
            // file again. Failing here leaves both copies in place to retry.
            client.delete(file.id)?;
            delete_parent_if_empty(client, &file, options.parent_id, options.per_page)?;
            let completed_dir = dir.join("completed");
            if !completed_dir.is_dir() {
                fs::create_dir(&completed_dir)
                    .with_context(|| format!("creating {}", completed_dir.display()))?;
            }
            let local_path = dir.join(&file.name);
            let completed_path = completed_dir.join(&file.name);
            fs::rename(&local_path, &completed_path).with_context(|| {
                format!(
                    "moving {} to {}",
                    local_path.display(),
                    completed_path.display()
                )
            })?;
        }
    }

    Ok(())
}

/// Cleanup step: for each of `options.delete_types`, list matching files on
/// put.io and delete them. Empty parent folders are removed when safe.
pub fn cleanup(client: &Client, options: &CleanupOptions) -> Result<()> {
    for delete_type in &options.delete_types {
        let type_name = delete_type.as_str();
        let files = client.list_files(options.parent_id, options.per_page, Some(type_name))?;
        debug!("Cleanup: found {} files of type {}", files.len(), type_name);
        for file in files {
            debug!(
                "Deleting file with ID: {} (file: {}, type: {})",
                file.id, file.name, file.file_type
            );
            client.delete(file.id)?;
            delete_parent_if_empty(client, &file, options.parent_id, options.per_page)?;
        }
    }
    Ok(())
}

/// Names of the files in `dir` that are fully downloaded: everything except
/// aria2's `.aria2` control files and the files they belong to.
fn list_dir(dir: &Path) -> Result<Vec<String>> {
    let mut all_files: Vec<String> = Vec::new();
    let mut files: Vec<String> = Vec::new();
    if dir.is_dir() {
        for entry in fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
            let entry = entry?;
            let path = entry.path();
            let path = path.file_name().and_then(|n| n.to_str()).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid filename encoding")
            })?;
            all_files.push(String::from(path));
        }
    }
    for file in &all_files {
        let aria2_extension = ".aria2";
        if !file.ends_with(&aria2_extension) {
            let aria2_file = format!("{}.aria2", file);
            if file != &aria2_file && !all_files.iter().any(|x| x == &aria2_file) {
                files.push(file.clone());
            }
        }
    }
    Ok(files)
}

/// Delete `file`'s parent folder if the file came from a subfolder of
/// `root_id` that is now empty of videos.
///
/// Best-effort, unlike the file delete that precedes it: that one has already
/// succeeded, so aborting here would leave the file gone from put.io with the
/// run unfinished. An empty folder left behind costs nothing and the next run
/// tries again.
fn delete_parent_if_empty(client: &Client, file: &File, root_id: i64, per_page: i8) -> Result<()> {
    if file.parent_id == root_id || !parent_safe_to_delete(client, file, per_page)? {
        return Ok(());
    }
    debug!(
        "Deleting empty parent directory with ID: {} (file: {})",
        file.parent_id, file.name
    );
    if let Err(e) = client.delete(file.parent_id) {
        warn!(
            "Could not delete parent directory {} (file: {}): {}",
            file.parent_id, file.name, e
        );
    }
    Ok(())
}

fn parent_safe_to_delete(client: &Client, file: &File, per_page: i8) -> Result<bool> {
    debug!(
        "Checking if parent {} is safe to delete (file: {})",
        file.parent_id, file.name
    );
    // Always ask for VIDEO, whatever the caller filtered on: the rule is
    // "keep folders that still hold videos", and a FILE or IMAGE filter
    // would hide every video sibling from this check.
    //
    // One more entry than the caller's per_page, so the listing has room for
    // the just-deleted file (put.io may still list it) and for at least one
    // survivor. At per_page=1 the check would otherwise be blind.
    let files = client.list_files(file.parent_id, per_page.saturating_add(1), Some("VIDEO"))?;
    debug!("Found {} total files in parent directory", files.len());
    for file_in_dir in files {
        debug!(
            "  Checking file: {} (type: {}, id: {})",
            file_in_dir.name, file_in_dir.file_type, file_in_dir.id
        );
        if file_in_dir.file_type == "VIDEO" && file_in_dir.id != file.id {
            debug!(
                "Another VIDEO found ({}), parent NOT safe to delete",
                file_in_dir.name
            );
            return Ok(false);
        }
    }
    debug!("No other videos in parent, parent IS safe to delete");
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh, empty directory under the system temp dir, removed on drop.
    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new(name: &str) -> TempDir {
            let path =
                std::env::temp_dir().join(format!("putio-test-{}-{}", name, std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            TempDir(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// A file aria2 is still writing has a `.aria2` control file beside it and
    /// must not count as downloaded, or it would be promoted half-written.
    #[test]
    fn list_dir_skips_files_aria2_is_still_writing() {
        let dir = TempDir::new("list-dir");
        for name in ["done.mkv", "partial.mkv", "partial.mkv.aria2"] {
            fs::write(dir.0.join(name), b"").unwrap();
        }
        let mut files = list_dir(&dir.0).unwrap();
        files.sort();
        assert_eq!(files, ["done.mkv"]);
    }

    #[test]
    fn list_dir_of_a_missing_directory_is_empty() {
        let dir = TempDir::new("list-dir-missing");
        assert!(list_dir(&dir.0.join("absent")).unwrap().is_empty());
    }
}
