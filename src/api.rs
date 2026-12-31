//! The put.io HTTP API: listing, download URLs and deletes.
//!
//! Knows nothing about the command line or the local filesystem, so the same
//! client serves `putio` today and whatever drives it later.

use crate::problem::Problem;
use anyhow::{anyhow, bail, Context, Result};
use log::{debug, warn};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::token::Token;

/// A put.io file type, as reported by the API.
///
/// `FOLDER` is deliberately absent: deleting a folder on put.io deletes
/// everything inside it, so it is not a type callers may ask to delete.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileType {
    Video,
    Audio,
    Image,
    Archive,
    Pdf,
    Text,
    File,
}

impl FileType {
    /// Every type, in the order they are listed to users.
    pub const ALL: [FileType; 7] = [
        FileType::Video,
        FileType::Audio,
        FileType::Image,
        FileType::Archive,
        FileType::Pdf,
        FileType::Text,
        FileType::File,
    ];

    /// The name the put.io API uses for this type.
    pub fn as_str(self) -> &'static str {
        match self {
            FileType::Video => "VIDEO",
            FileType::Audio => "AUDIO",
            FileType::Image => "IMAGE",
            FileType::Archive => "ARCHIVE",
            FileType::Pdf => "PDF",
            FileType::Text => "TEXT",
            FileType::File => "FILE",
        }
    }

    /// The type put.io calls `name`, in any case. `FOLDER` is not one.
    pub fn from_api_name(name: &str) -> Option<FileType> {
        FileType::ALL
            .into_iter()
            .find(|t| t.as_str().eq_ignore_ascii_case(name))
    }
}

impl<'de> Deserialize<'de> for FileType {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = String::deserialize(deserializer)?;
        FileType::from_api_name(&name).ok_or_else(|| {
            let names: Vec<&str> = FileType::ALL.iter().map(|t| t.as_str()).collect();
            serde::de::Error::custom(format!(
                "unknown file type `{}`, expected one of {}",
                name,
                names.join(", ")
            ))
        })
    }
}

/// A file or folder on put.io.
#[derive(Serialize, Deserialize, Debug)]
pub struct File {
    pub content_type: String,
    pub file_type: String,
    pub id: i64,
    pub name: String,
    pub parent_id: i64,
    pub size: i64,
}

/// A file found by [`Client::list_tree`], with where it sits.
#[derive(Debug)]
pub struct Entry {
    /// Folder names from the listed folder down to the file, outermost first.
    /// Empty for a file directly inside the listed folder.
    pub folders: Vec<String>,
    /// The ids of `folders`, in the same order.
    pub folder_ids: Vec<i64>,
    pub file: File,
}

impl Entry {
    fn new(folders: &[(i64, String)], file: File) -> Entry {
        Entry {
            folders: folders.iter().map(|(_, name)| name.clone()).collect(),
            folder_ids: folders.iter().map(|(id, _)| *id).collect(),
            file,
        }
    }
}

#[derive(Serialize, Deserialize, Debug)]
struct Files {
    files: Vec<File>,
    status: String,
    /// Where the next page starts. Null or absent on the last page.
    #[serde(default)]
    cursor: Option<String>,
}

/// How much of each folder to list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pages {
    /// The first `per_page` entries.
    First,
    /// Every entry, `per_page` at a time.
    All,
}

/// The parts of `GET /files/{id}` that [`Client::folder_path`] needs.
#[derive(Deserialize)]
struct FileInfo {
    file: FileInfoFile,
}

#[derive(Deserialize)]
struct FileInfoFile {
    name: String,
    parent_id: Option<i64>,
}

#[derive(Serialize, Deserialize)]
struct FileURL {
    url: String,
}

/// Represents the Put.io API error response body.
///
/// Returned by the API when a request fails (e.g., file not found).
/// Example: `{"error_id":null,"error_message":"File not found.","error_type":"FileNotFound",...}`
// Fields are populated by serde deserialization and used in tests; not read in non-test code paths.
#[allow(dead_code)]
#[derive(Deserialize, Debug)]
struct ApiError {
    error_type: Option<String>,
    error_message: Option<String>,
    status_code: Option<i32>,
}

/// Number of additional attempts after the first try fails transiently.
const MAX_RETRIES: u32 = 3;
/// Base backoff between retries; doubled each attempt (0.5s, 1s, 2s).
const RETRY_BASE_DELAY_MS: u64 = 500;

/// An authenticated put.io API client.
pub struct Client {
    oauth_token: Token,
}

impl Client {
    pub fn new(oauth_token: &Token) -> Client {
        Client {
            oauth_token: oauth_token.clone(),
        }
    }

    fn get(&self, url: &str) -> Result<reqwest::blocking::RequestBuilder> {
        let client = reqwest::blocking::Client::new();
        let headers = get_authorization_header(&self.oauth_token)?;

        Ok(client.get(url).headers(headers))
    }

    fn post(&self, url: &str) -> Result<reqwest::blocking::RequestBuilder> {
        let client = reqwest::blocking::Client::new();
        let headers = get_authorization_header(&self.oauth_token)?;

        Ok(client.post(url).headers(headers))
    }

    /// The folders directly inside `parent_id` (0 for the top level), up to
    /// 100 of them.
    pub fn list_folders(&self, parent_id: i64) -> Result<Vec<File>> {
        self.fetch_files(parent_id, 100, Some("FOLDER"), Pages::First)
    }

    /// Everything directly inside `parent_id`, files and folders alike, up to
    /// `per_page` of them.
    pub fn list_folder(&self, parent_id: i64, per_page: i8) -> Result<Vec<File>> {
        self.fetch_files(parent_id, per_page, None, Pages::First)
    }

    /// Recursively list files under `parent_id`, optionally filtered by
    /// `file_type` (e.g. `Some("VIDEO")`). Folders are walked, not returned.
    /// Each file comes with the folders between `parent_id` and it, outermost
    /// first.
    ///
    /// When `file_type` is `Some(t)`, the API returns only files of that type, so
    /// folders are fetched separately to drive recursion. When `None`, a single
    /// unfiltered call is used and folders are discovered inline.
    pub fn list_tree(
        &self,
        parent_id: i64,
        per_page: i8,
        file_type: Option<&str>,
        pages: Pages,
    ) -> Result<Vec<Entry>> {
        let mut entries = Vec::new();
        self.walk(parent_id, per_page, file_type, pages, &[], &mut entries)?;
        Ok(entries)
    }

    fn walk(
        &self,
        parent_id: i64,
        per_page: i8,
        file_type: Option<&str>,
        pages: Pages,
        folders: &[(i64, String)],
        entries: &mut Vec<Entry>,
    ) -> Result<()> {
        let inside = |folder: &File| {
            let mut path = folders.to_vec();
            path.push((folder.id, folder.name.clone()));
            path
        };
        if let Some(ft) = file_type {
            // Fetch + recurse into subfolders.
            for folder in self.fetch_files(parent_id, per_page, Some("FOLDER"), pages)? {
                self.walk(
                    folder.id,
                    per_page,
                    Some(ft),
                    pages,
                    &inside(&folder),
                    entries,
                )?;
            }
            // Fetch the requested type.
            for file in self.fetch_files(parent_id, per_page, Some(ft), pages)? {
                entries.push(Entry::new(folders, file));
            }
        } else {
            // Unfiltered: one call, recurse on FOLDER inline, return everything else.
            for file in self.fetch_files(parent_id, per_page, None, pages)? {
                if file.file_type == "FOLDER" {
                    self.walk(file.id, per_page, None, pages, &inside(&file), entries)?;
                } else {
                    entries.push(Entry::new(folders, file));
                }
            }
        }
        Ok(())
    }

    /// Fetch what is directly inside `parent_id`, optionally filtered by
    /// `file_type` (e.g. `Some("VIDEO")`, `Some("FOLDER")`).
    fn fetch_files(
        &self,
        parent_id: i64,
        per_page: i8,
        file_type: Option<&str>,
        pages: Pages,
    ) -> Result<Vec<File>> {
        let mut url = format!(
            "https://api.put.io/v2/files/list?parent_id={}&per_page={}",
            parent_id, per_page
        );
        if let Some(ft) = file_type {
            url.push_str("&file_type=");
            url.push_str(ft);
        }
        debug!(
            "Listing files for parent_id={} per_page={} file_type={:?} pages={:?}",
            parent_id, per_page, file_type, pages
        );
        let first = files_page(parent_id, self.get(&url)?)?;
        match pages {
            Pages::First => Ok(first.files),
            Pages::All => all_pages(first, |cursor| {
                let url = format!(
                    "https://api.put.io/v2/files/list/continue?per_page={}",
                    per_page
                );
                let body = json!({ "cursor": cursor }).to_string();
                files_page(
                    parent_id,
                    self.post(&url)?
                        .header(
                            reqwest::header::CONTENT_TYPE,
                            reqwest::header::HeaderValue::from_static("application/json"),
                        )
                        .body(body),
                )
            }),
        }
    }

    /// The names of the folders from put.io's top level down to `folder_id`,
    /// outermost first, `folder_id`'s own name last. Empty for the top level.
    pub fn folder_path(&self, folder_id: i64) -> Result<Vec<String>> {
        let mut names = Vec::new();
        let mut id = folder_id;
        while id != 0 {
            // put.io folders are not nested this deep; a loop means a bad reply.
            if names.len() > 256 {
                bail!("put.io folder {} seems to be inside itself", folder_id);
            }
            let url = format!("https://api.put.io/v2/files/{}", id);
            debug!("Fetching file info for file_id={}", id);
            let response = send_with_retry(self.get(&url)?)?;
            let status = response.status();
            if !status.is_success() {
                let detail = format!(
                    "Error fetching put.io folder {}: {}",
                    id,
                    api_error_message(response, status)
                );
                return Err(Problem::from_status(status, detail));
            }
            let info: FileInfo = response.json()?;
            names.push(info.file.name);
            id = info.file.parent_id.unwrap_or(0);
        }
        names.reverse();
        Ok(names)
    }

    /// The download URL for `file_id`.
    pub fn file_url(&self, file_id: i64) -> Result<String> {
        let url = format!("https://api.put.io/v2/files/{}/url", file_id);
        debug!("Fetching download URL for file_id={}", file_id);
        let response = send_with_retry(self.get(&url)?)?;
        if response.status().is_success() {
            let file_url: FileURL = response.json()?;
            debug!("Got download URL for file_id={}", file_id);
            Ok(file_url.url)
        } else {
            let status = response.status();
            debug!("file_url failed for file_id={}: HTTP {}", file_id, status);
            let detail = format!(
                "Error fetching download url for file_id={}: {}",
                file_id,
                api_error_message(response, status)
            );
            Err(Problem::from_status(status, detail))
        }
    }

    /// Delete a file or folder from put.io.
    ///
    /// A refused delete is an error, because callers act on success: the
    /// download step moves the local copy away once put.io confirms its copy
    /// is gone. A 404, or a `FileNotFound` body under any status, counts as
    /// deleted, so a delete retried after an earlier run removed the file does
    /// not fail forever.
    pub fn delete(&self, file_id: i64) -> Result<()> {
        let url = "https://api.put.io/v2/files/delete".to_string();
        let body = json!({ "file_ids": file_id }).to_string();
        let response = send_with_retry(
            self.post(&url)?
                .header(
                    reqwest::header::CONTENT_TYPE,
                    reqwest::header::HeaderValue::from_static("application/json"),
                )
                .body(body),
        )?;

        let status = response.status();
        if status.is_success() {
            debug!("Deleted file_id={}", file_id);
            return Ok(());
        }
        delete_outcome(file_id, status, response.json::<ApiError>().ok())
    }
}

/// `first` and every page after it, fetching each with the cursor of the one
/// before. A page that cannot be read fails the whole listing.
fn all_pages(first: Files, mut next: impl FnMut(&str) -> Result<Files>) -> Result<Vec<File>> {
    let mut files = first.files;
    let mut cursor = first.cursor;
    while let Some(at) = cursor.filter(|c| !c.is_empty()) {
        let page = next(&at)?;
        files.extend(page.files);
        // Asking again from the same place would never end.
        if page.cursor.as_deref() == Some(at.as_str()) {
            bail!("put.io returned the same page of a listing twice");
        }
        cursor = page.cursor;
    }
    Ok(files)
}

/// Send a listing request for `parent_id` and read the page it returns.
fn files_page(parent_id: i64, request: reqwest::blocking::RequestBuilder) -> Result<Files> {
    let response = send_with_retry(request)?;
    let status = response.status();
    if status.is_success() {
        let page: Files = response.json()?;
        debug!("Got {} files (status: {})", page.files.len(), page.status);
        return Ok(page);
    }
    debug!(
        "files_list failed for parent_id={}: HTTP {}",
        parent_id, status
    );
    let detail = format!(
        "Error listing files for parent_id={}: {}",
        parent_id,
        api_error_message(response, status)
    );
    Err(Problem::from_status(status, detail))
}

/// Send `builder`, retrying on transient transport errors (e.g. the
/// intermittent TLS "bad record mac" failures seen against api.put.io) and on
/// retryable HTTP statuses (429 throttling and 5xx). Uses exponential backoff.
///
/// Non-retryable responses (success, 4xx other than 429) are returned as-is so
/// callers keep their existing status handling.
fn send_with_retry(
    builder: reqwest::blocking::RequestBuilder,
) -> Result<reqwest::blocking::Response> {
    let mut attempt: u32 = 0;
    loop {
        let attempt_builder = builder
            .try_clone()
            .ok_or_else(|| anyhow!("request is not cloneable, cannot retry"))?;
        match attempt_builder.send() {
            Ok(response) => {
                let status = response.status();
                let retryable =
                    status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error();
                if retryable && attempt < MAX_RETRIES {
                    let delay = RETRY_BASE_DELAY_MS << attempt;
                    warn!(
                        "put.io answered HTTP {}, retry {}/{} in {}ms",
                        status,
                        attempt + 1,
                        MAX_RETRIES,
                        delay
                    );
                    std::thread::sleep(std::time::Duration::from_millis(delay));
                    attempt += 1;
                    continue;
                }
                return Ok(response);
            }
            Err(e) if attempt < MAX_RETRIES => {
                let delay = RETRY_BASE_DELAY_MS << attempt;
                warn!(
                    "Could not reach put.io ({}), retry {}/{} in {}ms",
                    e,
                    attempt + 1,
                    MAX_RETRIES,
                    delay
                );
                std::thread::sleep(std::time::Duration::from_millis(delay));
                attempt += 1;
            }
            Err(e) => {
                return Err(e).with_context(|| format!("giving up after {} retries", MAX_RETRIES))
            }
        }
    }
}

fn get_access_token_header(access_token: &str) -> String {
    format!("Token {}", access_token)
}

fn get_authorization_header(oauth_token: &Token) -> Result<reqwest::header::HeaderMap> {
    let token = get_access_token_header(oauth_token.expose());
    let mut headers = reqwest::header::HeaderMap::with_capacity(1);
    let mut value = reqwest::header::HeaderValue::from_str(&token)
        .context("the put.io token cannot be sent in an HTTP header")?;
    value.set_sensitive(true);
    headers.insert(reqwest::header::AUTHORIZATION, value);

    Ok(headers)
}

/// What a non-success response to a delete means. Separate from the request so
/// it can be tested without an HTTP server.
fn delete_outcome(
    file_id: i64,
    status: reqwest::StatusCode,
    error: Option<ApiError>,
) -> Result<()> {
    let already_gone = status == reqwest::StatusCode::NOT_FOUND
        || error
            .as_ref()
            .and_then(|e| e.error_type.as_deref())
            .is_some_and(|t| t == "FileNotFound");
    if already_gone {
        debug!(
            "file_id={} is already absent from put.io (HTTP {}), counting as deleted",
            file_id, status
        );
        return Ok(());
    }

    let error_msg = error
        .and_then(|e| e.error_message)
        .unwrap_or_else(|| format!("HTTP {}", status));
    Err(Problem::from_status(
        status,
        format!("Error deleting file_id={}: {}", file_id, error_msg),
    ))
}

/// The `error_message` put.io returned for a failed request, or the status
/// itself when the body does not parse as an error.
fn api_error_message(response: reqwest::blocking::Response, status: reqwest::StatusCode) -> String {
    response
        .json::<ApiError>()
        .ok()
        .and_then(|e| e.error_message)
        .unwrap_or_else(|| format!("HTTP {}", status))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn api_error(error_type: Option<&str>, message: Option<&str>) -> ApiError {
        ApiError {
            error_type: error_type.map(String::from),
            error_message: message.map(String::from),
            status_code: None,
        }
    }

    /// A throttled delete must be an error: the caller moves the local copy
    /// away on success, and put.io still holds its own.
    #[test]
    fn delete_outcome_throttled_is_an_error() {
        let err = delete_outcome(
            42,
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            Some(api_error(Some("Throttled"), Some("Too many requests."))),
        )
        .expect_err("a 429 must not count as deleted");
        assert!(
            err.to_string().contains("Too many requests."),
            "the put.io message belongs in the error: {}",
            err
        );
        assert!(err.to_string().contains("42"), "and the file id: {}", err);
    }

    #[test]
    fn delete_outcome_server_error_is_an_error() {
        assert!(delete_outcome(42, reqwest::StatusCode::INTERNAL_SERVER_ERROR, None).is_err());
    }

    /// A delete retried after an earlier run removed the file must not fail.
    #[test]
    fn delete_outcome_404_counts_as_deleted() {
        assert!(delete_outcome(42, reqwest::StatusCode::NOT_FOUND, None).is_ok());
    }

    #[test]
    fn delete_outcome_file_not_found_body_counts_as_deleted() {
        assert!(delete_outcome(
            42,
            reqwest::StatusCode::BAD_REQUEST,
            Some(api_error(Some("FileNotFound"), Some("File not found."))),
        )
        .is_ok());
    }

    /// An unparseable body must still fail, with the status as the message.
    #[test]
    fn delete_outcome_unreadable_body_still_fails_with_the_status() {
        let err = delete_outcome(42, reqwest::StatusCode::BAD_REQUEST, None)
            .expect_err("a 400 must not count as deleted");
        assert!(err.to_string().contains("400"), "{}", err);
    }

    #[test]
    fn api_error_deserialize_file_not_found() {
        let json = r#"{"error_id":null,"error_message":"File not found.","error_type":"FileNotFound","error_uri":"http://api.put.io/v2/docs","extra":{"file_id":789844},"status":"ERROR","status_code":404}"#;
        let api_error: ApiError = serde_json::from_str(json).unwrap();
        assert_eq!(api_error.error_type.as_deref(), Some("FileNotFound"));
        assert_eq!(api_error.error_message.as_deref(), Some("File not found."));
        assert_eq!(api_error.status_code, Some(404));
    }

    #[test]
    fn api_error_deserialize_minimal() {
        let json = r#"{"status":"ERROR"}"#;
        let api_error: ApiError = serde_json::from_str(json).unwrap();
        assert!(api_error.error_type.is_none());
        assert!(api_error.error_message.is_none());
        assert!(api_error.status_code.is_none());
    }

    #[test]
    fn file_url_deserialize_valid() {
        let json = r#"{"status":"OK","url":"https://example.com/download"}"#;
        let file_url: FileURL = serde_json::from_str(json).unwrap();
        assert_eq!(file_url.url, "https://example.com/download");
    }

    // The root folder has no parent, so put.io answers a parent_id=0 listing
    // with a parent object whose every field is null.
    /// A page of files with these ids, as put.io sends it.
    fn page(ids: &[i64], cursor: &str) -> Files {
        let files: Vec<_> = ids
            .iter()
            .map(|id| {
                json!({"content_type": "", "file_type": "VIDEO", "id": id,
                       "name": "a.mkv", "parent_id": 1, "size": 0})
            })
            .collect();
        let cursor: serde_json::Value = serde_json::from_str(cursor).unwrap();
        serde_json::from_value(json!({"files": files, "status": "OK", "cursor": cursor})).unwrap()
    }

    #[test]
    fn all_pages_follows_the_cursor_to_the_end() {
        for end in ["null", "\"\""] {
            let mut asked = Vec::new();
            let files = all_pages(page(&[1, 2], "\"x\""), |cursor| {
                asked.push(cursor.to_string());
                Ok(match cursor {
                    "x" => page(&[3], "\"y\""),
                    _ => page(&[4], end),
                })
            })
            .unwrap();
            let ids: Vec<i64> = files.iter().map(|f| f.id).collect();
            assert_eq!(ids, [1, 2, 3, 4]);
            assert_eq!(asked, ["x", "y"]);
        }
    }

    #[test]
    fn a_single_page_asks_for_no_more() {
        let files = all_pages(page(&[1], "null"), |_| panic!("asked for more")).unwrap();
        assert_eq!(files.len(), 1);
    }

    /// Part of a listing must not pass for all of it.
    #[test]
    fn all_pages_fails_if_a_page_fails_or_repeats() {
        assert!(all_pages(page(&[1], "\"x\""), |_| bail!("no")).is_err());
        assert!(all_pages(page(&[1], "\"x\""), |_| Ok(page(&[2], "\"x\""))).is_err());
    }

    #[test]
    fn files_deserialize_root_listing() {
        let json = r#"{"files":[],"parent":{"content_type":null,"file_type":null,
            "id":null,"name":null,"parent_id":null,"size":null},
            "status":"OK","total":0}"#;
        let files: Files = serde_json::from_str(json).unwrap();
        assert!(files.files.is_empty());
        assert_eq!(files.status, "OK");
    }

    #[test]
    fn file_type_from_api_name_ignores_case_and_refuses_folder() {
        assert_eq!(FileType::from_api_name("video"), Some(FileType::Video));
        assert_eq!(FileType::from_api_name("ARCHIVE"), Some(FileType::Archive));
        assert_eq!(FileType::from_api_name("FOLDER"), None);
        assert_eq!(FileType::from_api_name("VIDEOS"), None);
    }

    #[test]
    fn file_type_all_covers_every_variant_once() {
        let names: Vec<&str> = FileType::ALL.iter().map(|t| t.as_str()).collect();
        assert_eq!(
            names,
            ["VIDEO", "AUDIO", "IMAGE", "ARCHIVE", "PDF", "TEXT", "FILE"]
        );
    }
}
