//! Model files downloaded on first use, each pinned to one URL (a commit of its
//! repository) and checked against its SHA-256. Used by the embedding and tagging models.
//!
//! Free of `crate::model`, routes and store imports, like `tools::embedding` and
//! `tools::tagging` that use it.

use std::{fmt, path::Path};

use bytes::Bytes;
use futures::{Stream, StreamExt};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

#[derive(Debug)]
pub enum ModelFileError {
    Io(std::io::Error),
    /// The file could not be fetched, or is not the one expected.
    Download(String),
}

impl fmt::Display for ModelFileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "model file io error: {error}"),
            Self::Download(message) => write!(f, "model file download failed: {message}"),
        }
    }
}

impl std::error::Error for ModelFileError {}

impl From<std::io::Error> for ModelFileError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

/// A file of a model: its name in the model's folder, where it comes from and its
/// SHA-256 (lowercase hex).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelFile {
    pub name: &'static str,
    /// Pinned: names one commit of its repository, never a branch.
    pub url: &'static str,
    pub sha256: &'static str,
    /// Bytes, for the logs and the docs.
    pub size: u64,
}

/// Whether every file is in `directory`. A file is only there once checked: a download
/// runs into a `.tmp` file first.
pub fn files_present(directory: &Path, files: &[ModelFile]) -> bool {
    files.iter().all(|file| directory.join(file.name).exists())
}

/// Downloads the files missing from `directory`, checking each against its checksum.
pub async fn ensure_files(
    directory: &Path,
    files: &[ModelFile],
    on_progress: &(dyn Fn(String) + Send + Sync),
) -> Result<(), ModelFileError> {
    tokio::fs::create_dir_all(directory).await?;
    for file in files {
        ensure_file(directory, file.name, file.url, file.sha256, on_progress).await?;
    }
    Ok(())
}

/// Downloads `url` to `directory/name` unless it is there, checking it against `sha256`.
pub async fn ensure_file(
    directory: &Path,
    name: &str,
    url: &str,
    sha256: &str,
    on_progress: &(dyn Fn(String) + Send + Sync),
) -> Result<(), ModelFileError> {
    let destination = directory.join(name);
    if destination.exists() {
        return Ok(());
    }
    on_progress(format!("Downloading model file: {name}"));
    // Download to .tmp first so an interrupted transfer never looks complete.
    let temporary = directory.join(format!("{name}.tmp"));
    match download_file(url, &temporary, sha256, on_progress).await {
        Ok(()) => tokio::fs::rename(&temporary, &destination).await?,
        Err(error) => {
            let _ = tokio::fs::remove_file(&temporary).await;
            return Err(error);
        }
    }
    Ok(())
}

async fn download_file(
    url: &str,
    destination: &Path,
    sha256: &str,
    on_progress: &(dyn Fn(String) + Send + Sync),
) -> Result<(), ModelFileError> {
    let response = reqwest::get(url)
        .await
        .map_err(|error| ModelFileError::Download(format!("{url}: {error}")))?;
    if !response.status().is_success() {
        return Err(ModelFileError::Download(format!(
            "{url}: HTTP {}",
            response.status()
        )));
    }
    let total_size = response.content_length().unwrap_or(0);
    write_checked(
        url,
        response.bytes_stream(),
        total_size,
        destination,
        sha256,
        on_progress,
    )
    .await
}

/// Writes the chunks of `stream` to `destination`, then checks the size (when known,
/// `total_size` above 0) and the SHA-256 of what came.
async fn write_checked<E: fmt::Display>(
    url: &str,
    mut stream: impl Stream<Item = Result<Bytes, E>> + Unpin,
    total_size: u64,
    destination: &Path,
    sha256: &str,
    on_progress: &(dyn Fn(String) + Send + Sync),
) -> Result<(), ModelFileError> {
    let mut file = tokio::fs::File::create(destination).await?;
    let mut downloaded: u64 = 0;
    let mut last_percent: u64 = 0;
    let mut hasher = Sha256::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| ModelFileError::Download(format!("{url}: {error}")))?;
        file.write_all(&chunk).await?;
        hasher.update(&chunk);
        downloaded += chunk.len() as u64;
        if total_size > 0 {
            let percent = downloaded * 100 / total_size;
            if percent >= last_percent + 10 {
                on_progress(format!("Downloading {}: {percent}%", destination.display()));
                last_percent = percent;
            }
        }
    }
    file.flush().await?;
    if total_size > 0 && downloaded != total_size {
        return Err(ModelFileError::Download(format!(
            "{url}: received {downloaded} of {total_size} bytes"
        )));
    }
    let received = format!("{:x}", hasher.finalize());
    if received != sha256 {
        return Err(ModelFileError::Download(format!(
            "{url}: checksum {received} does not match the expected {sha256}"
        )));
    }
    Ok(())
}

/// Whether `url` names one commit of its repository (40 hex characters in its path)
/// rather than a branch, as every [`ModelFile`] must.
pub fn is_pinned(url: &str) -> bool {
    url.split('/')
        .any(|part| part.len() == 40 && part.chars().all(|c| c.is_ascii_hexdigit()))
}

/// Whether `sha256` is 64 lowercase hex characters, as [`ModelFile::sha256`] must be.
pub fn is_sha256(sha256: &str) -> bool {
    sha256.len() == 64
        && sha256
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quiet(_: String) {}

    fn sha_of(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    fn chunks(parts: &[&'static [u8]]) -> impl Stream<Item = Result<Bytes, String>> + Unpin {
        futures::stream::iter(
            parts
                .iter()
                .map(|part| Ok(Bytes::from_static(part)))
                .collect::<Vec<_>>(),
        )
    }

    fn test_dir(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("redseat-model-files-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn a_file_with_its_checksum_is_written() {
        let dir = test_dir("ok");
        let destination = dir.join("model.onnx");
        let sha = sha_of(b"hello world");
        write_checked(
            "u",
            chunks(&[b"hello ", b"world"]),
            11,
            &destination,
            &sha,
            &quiet,
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(&destination).unwrap(), b"hello world");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn another_checksum_is_refused() {
        let dir = test_dir("sha");
        let sha = sha_of(b"something else");
        let error = write_checked(
            "u",
            chunks(&[b"hello world"]),
            0,
            &dir.join("m"),
            &sha,
            &quiet,
        )
        .await
        .unwrap_err();
        assert!(matches!(error, ModelFileError::Download(message) if message.contains("checksum")));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_short_transfer_is_refused() {
        let dir = test_dir("short");
        let sha = sha_of(b"hello");
        let error = write_checked("u", chunks(&[b"hello"]), 11, &dir.join("m"), &sha, &quiet)
            .await
            .unwrap_err();
        assert!(matches!(error, ModelFileError::Download(message) if message.contains("5 of 11")));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_file_already_there_is_not_downloaded() {
        let dir = test_dir("present");
        std::fs::write(dir.join("tags.csv"), b"x").unwrap();
        let file = ModelFile {
            name: "tags.csv",
            // Never fetched: the file is there.
            url: "http://127.0.0.1:9/tags.csv",
            sha256: "0000000000000000000000000000000000000000000000000000000000000000",
            size: 1,
        };
        assert!(files_present(&dir, &[file]));
        ensure_files(&dir, &[file], &quiet).await.unwrap();
        assert!(!files_present(
            &dir,
            &[ModelFile {
                name: "model.onnx",
                ..file
            }]
        ));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn pinned_urls_and_checksums() {
        assert!(is_pinned(
            "https://huggingface.co/a/b/resolve/627aef95638667ddcaa3ac8ae625e88ea5b02f51/model.onnx"
        ));
        assert!(!is_pinned(
            "https://huggingface.co/a/b/resolve/main/model.onnx"
        ));
        assert!(is_sha256(&sha_of(b"x")));
        assert!(!is_sha256(&sha_of(b"x").to_uppercase()));
        assert!(!is_sha256("abc"));
    }
}
