//! Mirroring a put.io folder to a local directory.
//!
//! Two ways in: [`sync_folder`] downloads with rclone and is what `putio sync`
//! runs; [`download`] prints URLs for another downloader (aria2c) and promotes
//! what it finds already on disk, which is what `putio <folder-id>` runs.
//!
//! Takes plain options rather than the command line's `Config`, so it can be
//! driven by something other than `putio`'s arguments.

use crate::api::{Client, Entry, File, FileType};
use crate::config::{FolderConfig, Layout, DEFAULT_DELETE_NAMES};
use crate::rclone::{self, Rclone};
use anyhow::{bail, Context, Result};
use log::{debug, info, warn};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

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

/// What [`sync_folder`] did. Filled in as it goes, so it is complete up to
/// the point of a failure too.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SyncReport {
    /// Files moved into the destination this run.
    pub delivered: Vec<PathBuf>,
    /// The destination was missing, so nothing was done.
    pub destination_missing: bool,
}

/// Bring `folder` down: delete the junk named by `delete_names` from put.io,
/// download each other file into the staging directory, delete it from put.io,
/// move it into the destination, then delete the `delete_types` from put.io.
/// Each delivered path is written to `out` and recorded in `report`.
///
/// put.io's copy is deleted before the move, not after. A failed delete then
/// leaves a finished file in staging, which the next run delivers without
/// downloading it again. The other order would leave it in the destination,
/// where whatever picks files up may already have taken it away, and the next
/// run would download it a second time.
pub fn sync_folder(
    client: &Client,
    rclone: &Rclone,
    folder: &FolderConfig,
    out: &mut impl Write,
    report: &mut SyncReport,
) -> Result<()> {
    if !folder.destination.is_dir() {
        // Most often an unplugged drive. Creating the directory would fill
        // the disk underneath its mount point.
        warn!(
            "{}: destination {} does not exist; skipping. Is the drive connected?",
            folder.label(),
            folder.destination.display()
        );
        report.destination_missing = true;
        return Ok(());
    }
    let staging = folder.staging_dir();
    fs::create_dir_all(&staging).with_context(|| format!("creating {}", staging.display()))?;

    let file_type = folder.file_type.map(FileType::as_str);
    let entries = client.list_tree(folder.putio_id, folder.per_page, file_type)?;
    debug!("{}: {} files on put.io", folder.label(), entries.len());
    let root = client.folder_path(folder.putio_id)?;
    let remotes = remote_paths(&root, &entries);
    let mut downloaded: u32 = 0;
    let mut junked = HashSet::new();

    for (entry, remote) in entries.iter().zip(remotes) {
        let file = &entry.file;
        if is_junk(folder.delete_names.as_deref(), file) {
            info!(
                "{}: deleting {} from put.io without downloading it (delete_names)",
                folder.label(),
                file.name
            );
            client.delete(file.id)?;
            junked.insert(file.id);
            delete_emptied_folders(
                &entry.folder_ids,
                &mut junked,
                |id| client.list_folder(id, EMPTY_CHECK_PAGE),
                |id| client.delete(id),
            );
            continue;
        }
        let target = match target_path(&folder.destination, folder.layout, entry) {
            Ok(target) => target,
            Err(e) => {
                warn!("{}: skipping {}: {:#}", folder.label(), file.name, e);
                continue;
            }
        };
        let size = u64::try_from(file.size)
            .with_context(|| format!("put.io gave {} a size of {}", file.name, file.size))?;

        if let Some(existing) = file_len(&target)? {
            if existing == size {
                // Delivered before, but put.io kept its copy.
                info!(
                    "{} is already in place; deleting it from put.io",
                    target.display()
                );
                client.delete(file.id)?;
                delete_parent_if_empty(client, file, folder.putio_id, folder.per_page)?;
            } else {
                warn!(
                    "{}: {} already exists and is a different size ({} bytes, put.io has {}); \
                     leaving both alone",
                    folder.label(),
                    target.display(),
                    existing,
                    size
                );
            }
            continue;
        }

        let staged = staging.join(format!("{}.part", file.id));
        if file_len(&staged)? != Some(size) {
            if folder.max_per_run.is_some_and(|max| downloaded >= max) {
                debug!(
                    "{}: max_per_run reached, leaving {}",
                    folder.label(),
                    file.name
                );
                continue;
            }
            let remote = match remote {
                Ok(remote) => remote,
                Err(e) => {
                    warn!("{}: skipping {}: {:#}", folder.label(), file.name, e);
                    continue;
                }
            };
            remove_partials(&staging, file.id)?;
            info!("Downloading {} ({} bytes)", file.name, size);
            rclone.copy(&remote, &staged)?;
            downloaded += 1;
            // rclone has checked put.io's checksum; this catches it having
            // found a different file by the same path.
            let got = file_len(&staged)?;
            if got != Some(size) {
                bail!(
                    "{}: rclone finished but {} is {} bytes, not {}; put.io's copy is kept",
                    file.name,
                    staged.display(),
                    got.map_or("missing".to_string(), |n| n.to_string()),
                    size
                );
            }
        }

        // Strict, as in `download`: see this function's documentation.
        client.delete(file.id)?;
        delete_parent_if_empty(client, file, folder.putio_id, folder.per_page)?;
        deliver(&staged, &target)?;
        info!("Delivered {}", target.display());
        writeln!(out, "{}", target.display())?;
        report.delivered.push(target);
    }

    if !folder.delete_types.is_empty() {
        cleanup(
            client,
            &CleanupOptions {
                parent_id: folder.putio_id,
                per_page: folder.per_page,
                delete_types: folder.delete_types.clone(),
            },
        )?;
    }
    Ok(())
}

/// Whether `file` is junk to delete without downloading: its name matches one
/// of the folder's `delete_names`. If the folder sets none, it is junk if it is
/// a video and its name matches one of [`DEFAULT_DELETE_NAMES`].
fn is_junk(delete_names: Option<&[String]>, file: &File) -> bool {
    match delete_names {
        Some(patterns) => patterns.iter().any(|p| name_matches(p, &file.name)),
        None => {
            file.file_type == FileType::Video.as_str()
                && DEFAULT_DELETE_NAMES
                    .iter()
                    .any(|p| name_matches(p, &file.name))
        }
    }
}

/// Whether the whole of `name` matches `pattern`, ignoring case, where `*`
/// stands for any text, including none.
fn name_matches(pattern: &str, name: &str) -> bool {
    let pattern = pattern.to_lowercase();
    let name = name.to_lowercase();
    let Some((start, rest)) = pattern.split_once('*') else {
        return pattern == name;
    };
    let Some(mut name) = name.strip_prefix(start) else {
        return false;
    };
    let (middle, end) = rest.rsplit_once('*').unwrap_or(("", rest));
    // The earliest place for each part leaves the most room for the next.
    for part in middle.split('*') {
        match name.find(part) {
            Some(at) => name = &name[at + part.len()..],
            None => return false,
        }
    }
    name.ends_with(end)
}

/// Entries to ask for when checking that a folder is empty.
const EMPTY_CHECK_PAGE: i8 = 100;

/// Delete the folders that are empty once a junk file is gone. `folder_ids`
/// are the folders containing the file, outermost first, without the synced
/// folder. Works from the innermost folder out and stops at the first one with
/// anything in it.
///
/// [`delete_parent_if_empty`] checks only for videos, because it runs after the
/// folder's video was delivered. Here the real video may still be in an archive
/// beside the junk, so a file of any type keeps the folder.
///
/// `deleted` holds the ids this run has deleted, because put.io may still list
/// them. This function adds the folders it deletes. A failure is logged and
/// does not stop the run, for the same reason as in `delete_parent_if_empty`.
fn delete_emptied_folders(
    folder_ids: &[i64],
    deleted: &mut HashSet<i64>,
    list: impl Fn(i64) -> Result<Vec<File>>,
    delete: impl Fn(i64) -> Result<()>,
) {
    for &id in folder_ids.iter().rev() {
        let items = match list(id) {
            Ok(items) => items,
            Err(e) => {
                warn!("Could not check whether folder {} is empty: {:#}", id, e);
                return;
            }
        };
        // If the page is full, the folder may hold more than it lists.
        if items.len() >= EMPTY_CHECK_PAGE as usize
            || items.iter().any(|item| !deleted.contains(&item.id))
        {
            debug!("Folder {} is not empty, keeping it", id);
            return;
        }
        debug!("Deleting empty folder {}", id);
        if let Err(e) = delete(id) {
            warn!("Could not delete empty folder {}: {:#}", id, e);
            return;
        }
        deleted.insert(id);
    }
}

/// Run `folder`'s `after` command, if it has one and `delivered` is not
/// empty: `sh -c` with the delivered paths as `"$@"`, and `PUTIO_FOLDER` and
/// `PUTIO_DESTINATION` in the environment.
pub fn run_after(folder: &FolderConfig, delivered: &[PathBuf]) -> Result<()> {
    let Some(command) = &folder.after else {
        return Ok(());
    };
    if delivered.is_empty() {
        return Ok(());
    }
    info!("{}: running after command", folder.label());
    let status = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(command)
        .arg("putio-after") // $0
        .args(delivered)
        .env("PUTIO_FOLDER", folder.label())
        .env("PUTIO_DESTINATION", &folder.destination)
        .stdin(std::process::Stdio::null())
        .status()
        .with_context(|| format!("running after command `{}`", command))?;
    if !status.success() {
        bail!(
            "after command `{}` failed ({}); the files were delivered",
            command,
            status
        );
    }
    Ok(())
}

/// The path rclone reaches each entry by, under the folder at `root`.
///
/// rclone finds files by name, and put.io allows two files of one name in a
/// folder. Such a path could fetch the wrong one, so both are refused.
fn remote_paths(root: &[String], entries: &[Entry]) -> Vec<Result<String>> {
    let paths: Vec<Result<String>> = entries
        .iter()
        .map(|entry| {
            let parts = root
                .iter()
                .chain(&entry.folders)
                .map(String::as_str)
                .chain([entry.file.name.as_str()]);
            rclone::remote_path(parts)
        })
        .collect();
    let mut seen: HashMap<&str, u32> = HashMap::new();
    for path in paths.iter().flatten() {
        *seen.entry(path.as_str()).or_default() += 1;
    }
    let duplicated: Vec<String> = seen
        .into_iter()
        .filter(|(_, n)| *n > 1)
        .map(|(path, _)| path.to_string())
        .collect();
    paths
        .into_iter()
        .map(|path| match path {
            Ok(path) if duplicated.contains(&path) => Err(anyhow::anyhow!(
                "put.io has more than one file at {}; rename one on put.io",
                path
            )),
            other => other,
        })
        .collect()
}

/// Remove what an interrupted rclone left for file `id`: its temporary
/// `<id>.part.<suffix>.partial` files.
fn remove_partials(staging: &Path, id: i64) -> Result<()> {
    let prefix = format!("{}.part.", id);
    for item in fs::read_dir(staging).with_context(|| format!("reading {}", staging.display()))? {
        let path = item?.path();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name.starts_with(&prefix) && name.ends_with(".partial") {
            debug!("Removing leftover {}", path.display());
            fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
        }
    }
    Ok(())
}

/// Where `entry` goes under `destination`.
///
/// Names come from put.io, so each is checked to be one plain path component:
/// a file called `..` must not be written outside the destination.
fn target_path(destination: &Path, layout: Layout, entry: &Entry) -> Result<PathBuf> {
    let mut target = destination.to_path_buf();
    if layout == Layout::Mirror {
        for folder in &entry.folders {
            target.push(plain_component(folder)?);
        }
    }
    target.push(plain_component(&entry.file.name)?);
    Ok(target)
}

fn plain_component(name: &str) -> Result<&str> {
    let bad = name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\', '\0']);
    if bad {
        bail!("`{}` is not usable as a file name", name);
    }
    Ok(name)
}

/// The length of the file at `path`, or `None` if there is none.
fn file_len(path: &Path) -> Result<Option<u64>> {
    match fs::metadata(path) {
        Ok(meta) => Ok(Some(meta.len())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Move a finished download from staging to its place, never over a file
/// that is already there.
fn deliver(staged: &Path, target: &Path) -> Result<()> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    if file_len(target)?.is_some() {
        bail!(
            "{} appeared while downloading; the download is kept at {}",
            target.display(),
            staged.display()
        );
    }
    fs::rename(staged, target).map_err(|e| {
        let hint = if e.raw_os_error() == Some(libc_exdev()) {
            " (staging and destination are on different drives; set `staging` to a \
             folder on the destination's drive)"
        } else {
            ""
        };
        anyhow::Error::new(e).context(format!(
            "moving {} to {}{}; the download is kept there",
            staged.display(),
            target.display(),
            hint
        ))
    })
}

/// `EXDEV`, "cross-device link", on every Unix this builds for.
fn libc_exdev() -> i32 {
    18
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

    fn entry(folders: &[&str], name: &str) -> Entry {
        Entry {
            folders: folders.iter().map(|f| f.to_string()).collect(),
            folder_ids: (100..).take(folders.len()).collect(),
            file: File {
                content_type: String::new(),
                file_type: "VIDEO".to_string(),
                id: 1,
                name: name.to_string(),
                parent_id: 0,
                size: 0,
            },
        }
    }

    #[test]
    fn names_match_whole_ignoring_case() {
        for (pattern, name) in [
            ("readme.*", "readme.mkv"),
            ("readme.*", "README.MKV"),
            ("ReadMe.mkv", "readme.mkv"),
            ("*.sample.*", "Show.S01E01.Sample.mkv"),
            ("*sample*", "sample"),
            ("a*b*c", "a-b-b-c"),
            ("*.mkv", "a.mkv.mkv"),
            ("é*", "É.mkv"),
        ] {
            assert!(name_matches(pattern, name), "{:?} {:?}", pattern, name);
        }
        for (pattern, name) in [
            ("readme.*", "Show readme.mkv"),
            ("readme.*", "readme"),
            ("sample.*", "The Sample S01E01.mkv"),
            ("*.sample.*", "The Sample S01E01.mkv"),
            ("*.sample.*", "sample.mkv"),
            ("readme.mkv", "readme.mkv.mp4"),
            ("ab*ba", "aba"),
            ("a*b*b", "ab"),
            ("readme.mkv", "readmeXmkv"),
        ] {
            assert!(!name_matches(pattern, name), "{:?} {:?}", pattern, name);
        }
    }

    fn file(name: &str, file_type: &str) -> File {
        File {
            file_type: file_type.to_string(),
            ..entry(&[], name).file
        }
    }

    #[test]
    fn readme_and_sample_videos_are_junk_by_default() {
        assert!(is_junk(None, &file("readme.mkv", "VIDEO")));
        assert!(is_junk(None, &file("Sample.mp4", "VIDEO")));
        assert!(!is_junk(None, &file("Show S01E01.mkv", "VIDEO")));
        assert!(!is_junk(None, &file("The Sample S01E01.mkv", "VIDEO")));
        // Someone's document, not a junk video.
        assert!(!is_junk(None, &file("readme.txt", "TEXT")));
        assert!(!is_junk(None, &file("sample.pdf", "PDF")));
    }

    #[test]
    fn delete_names_replaces_the_default() {
        let patterns = ["trailer.*".to_string()];
        assert!(is_junk(Some(&patterns), &file("trailer.mkv", "VIDEO")));
        assert!(is_junk(Some(&patterns), &file("trailer.txt", "TEXT")));
        assert!(!is_junk(Some(&patterns), &file("readme.mkv", "VIDEO")));
        assert!(!is_junk(Some(&[]), &file("readme.mkv", "VIDEO")));
    }

    /// Which folders go after junk file 1 is deleted from folder 11, inside
    /// folder 10, when put.io lists `contents` as (folder, ids inside).
    fn emptied(contents: &[(i64, &[i64])], already_deleted: &[i64]) -> Vec<i64> {
        let gone = std::cell::RefCell::new(Vec::new());
        let mut deleted: HashSet<i64> = already_deleted.iter().copied().collect();
        delete_emptied_folders(
            &[10, 11],
            &mut deleted,
            |id| {
                let (_, ids) = contents
                    .iter()
                    .find(|(folder, _)| *folder == id)
                    .context("no such folder")?;
                Ok(ids
                    .iter()
                    .map(|&id| File {
                        id,
                        ..entry(&[], "x").file
                    })
                    .collect())
            },
            |id| {
                gone.borrow_mut().push(id);
                Ok(())
            },
        );
        gone.into_inner()
    }

    #[test]
    fn emptied_folders_go_from_the_inside_out() {
        assert_eq!(emptied(&[(11, &[]), (10, &[])], &[1]), [11, 10]);
        // put.io still lists what was just deleted.
        assert_eq!(emptied(&[(11, &[1]), (10, &[11])], &[1]), [11, 10]);
        // Two junk files in one folder, both deleted.
        assert_eq!(emptied(&[(11, &[1, 2]), (10, &[11])], &[1, 2]), [11, 10]);
    }

    #[test]
    fn a_folder_with_anything_left_is_kept() {
        assert_eq!(emptied(&[(11, &[]), (10, &[11, 5])], &[1]), [11]);
        assert!(emptied(&[(11, &[1, 5]), (10, &[11])], &[1]).is_empty());
        // The folder may hold more than one full page.
        let full: Vec<i64> = (1..=100).collect();
        assert!(emptied(&[(11, &full), (10, &[])], &full).is_empty());
        // If the listing fails, the folder may not be empty.
        assert!(emptied(&[(10, &[])], &[1]).is_empty());
    }

    #[test]
    fn flat_puts_every_file_in_the_destination() {
        let target = target_path(
            Path::new("/dest"),
            Layout::Flat,
            &entry(&["Show.S01", "Sub"], "ep.mkv"),
        )
        .unwrap();
        assert_eq!(target, PathBuf::from("/dest/ep.mkv"));
    }

    #[test]
    fn mirror_keeps_the_put_io_folders() {
        let target = target_path(
            Path::new("/dest"),
            Layout::Mirror,
            &entry(&["Show.S01", "Sub"], "ep.mkv"),
        )
        .unwrap();
        assert_eq!(target, PathBuf::from("/dest/Show.S01/Sub/ep.mkv"));
    }

    #[test]
    fn a_name_that_climbs_out_of_the_destination_is_refused() {
        for (folders, name) in [
            (&[][..], ".."),
            (&[".."][..], "ep.mkv"),
            (&["a/b"][..], "ep.mkv"),
            (&[][..], "../../etc/passwd"),
            (&[][..], ""),
        ] {
            assert!(
                target_path(Path::new("/dest"), Layout::Mirror, &entry(folders, name)).is_err(),
                "{:?} {:?}",
                folders,
                name
            );
        }
    }

    #[test]
    fn remote_paths_start_at_put_io_top_level() {
        let root = vec!["TV".to_string()];
        let entries = [entry(&["Show S01"], "ep1.mkv"), entry(&[], "ep2.mkv")];
        let paths: Vec<String> = remote_paths(&root, &entries)
            .into_iter()
            .map(Result::unwrap)
            .collect();
        assert_eq!(paths, ["TV/Show S01/ep1.mkv", "TV/ep2.mkv"]);
    }

    #[test]
    fn remote_paths_refuse_names_put_io_holds_twice() {
        let root = vec!["TV".to_string()];
        let entries = [
            entry(&[], "ep.mkv"),
            entry(&[], "ep.mkv"),
            entry(&[], "other.mkv"),
            entry(&[], "a\\b.mkv"),
        ];
        let paths = remote_paths(&root, &entries);
        assert!(paths[0].is_err());
        assert!(paths[1].is_err());
        assert_eq!(paths[2].as_deref().unwrap(), "TV/other.mkv");
        assert!(paths[3].is_err());
    }

    #[test]
    fn remove_partials_only_touches_that_files_leftovers() {
        let dir = TempDir::new("partials");
        for name in [
            "7.part.abc123.partial",
            "7.part",
            "70.part.x.partial",
            "8.part.y.partial",
        ] {
            fs::write(dir.0.join(name), b"").unwrap();
        }
        remove_partials(&dir.0, 7).unwrap();
        let mut left: Vec<String> = fs::read_dir(&dir.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["7.part", "70.part.x.partial", "8.part.y.partial"]);
    }

    fn folder_with_after(after: Option<&str>, destination: &Path) -> FolderConfig {
        let text = format!(
            "[[folder]]\nname = \"TV\"\nputio_id = 1\ndestination = \"{}\"\n",
            destination.display()
        );
        let mut config = crate::config::SyncConfig::parse(&text).unwrap();
        let mut folder = config.folders.remove(0);
        folder.after = after.map(str::to_string);
        folder
    }

    #[test]
    fn after_gets_the_delivered_paths_and_folder() {
        let dir = TempDir::new("after");
        let record = dir.0.join("record");
        let command = format!(
            "printf '%s|' \"$PUTIO_FOLDER\" \"$#\" \"$@\" > '{}'",
            record.display()
        );
        let folder = folder_with_after(Some(&command), &dir.0);
        let delivered = [dir.0.join("a b.mkv"), dir.0.join("c.mkv")];
        run_after(&folder, &delivered).unwrap();
        let got = fs::read_to_string(&record).unwrap();
        assert_eq!(
            got,
            format!(
                "TV|2|{}|{}|",
                delivered[0].display(),
                delivered[1].display()
            )
        );
    }

    #[test]
    fn after_is_skipped_without_deliveries_and_reports_failure() {
        let dir = TempDir::new("after-fail");
        let folder = folder_with_after(Some("exit 3"), &dir.0);
        run_after(&folder, &[]).unwrap();
        let err = run_after(&folder, &[dir.0.join("a.mkv")]).unwrap_err();
        assert!(
            err.to_string().contains("files were delivered"),
            "{:#}",
            err
        );
        run_after(&folder_with_after(None, &dir.0), &[dir.0.join("a.mkv")]).unwrap();
    }

    #[test]
    fn deliver_moves_the_file_into_new_folders() {
        let dir = TempDir::new("deliver");
        let staged = dir.0.join("1.part");
        fs::write(&staged, b"video").unwrap();
        let target = dir.0.join("Show").join("ep.mkv");
        deliver(&staged, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"video");
        assert!(!staged.exists());
    }

    #[test]
    fn deliver_never_overwrites() {
        let dir = TempDir::new("deliver-exists");
        let staged = dir.0.join("1.part");
        let target = dir.0.join("ep.mkv");
        fs::write(&staged, b"new").unwrap();
        fs::write(&target, b"old").unwrap();
        assert!(deliver(&staged, &target).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"old");
        assert_eq!(fs::read(&staged).unwrap(), b"new");
    }
}
