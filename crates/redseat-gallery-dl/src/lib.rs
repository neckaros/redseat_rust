//! gallery-dl: reads the posts and files of the sites it supports. The server runs it
//! for the sites an admin adds as plugins (`src/plugins/gallery_dl.rs`) and for page
//! links of these sites no plugin takes. See `docs/GALLERY_DL.md`.
//!
//! - [`binary`]: the gallery-dl executable and its list of sites, downloaded into the
//!   server's `tools` folder and refreshed weekly.
//! - [`sites`]: that list, parsed, and what the server builds from a site (a profile's
//!   link, the site of a link on one of its domains).
//! - [`matcher`]: the site of any link, as gallery-dl reads it (kept running while
//!   links come).
//! - [`run`]: one run of gallery-dl on a link, read into posts and their files.
//! - [`credentials`]: a plugin credential as gallery-dl options (cookies file, login,
//!   API key).

use std::{
    fmt,
    path::{Path, PathBuf},
};

pub mod binary;
pub mod credentials;
pub mod matcher;
pub mod run;
pub mod sites;

pub use binary::{initialize, load_saved_sites};

/// The code plugins answer when the site wants an anti-bot check, the link where a
/// person passes it as message (`model::blockers::CHECK_REQUIRED`).
pub const CHECK_REQUIRED: i32 = 428;

/// Joins `segments` onto `local_dir`, creating the parent directories as needed.
pub(crate) async fn local_file_path(
    local_dir: &Path,
    segments: &[&str],
) -> std::io::Result<PathBuf> {
    let mut path = local_dir.to_path_buf();
    if let Some((last, parents)) = segments.split_last() {
        for segment in parents {
            path.push(segment);
        }
        tokio::fs::create_dir_all(&path).await?;
        path.push(last);
    } else {
        tokio::fs::create_dir_all(&path).await?;
    }
    Ok(path)
}

/// A failed gallery-dl run, with the code a plugin would answer: 401 the site refused
/// the credential, 403 a private or forbidden resource, 404 nothing there (or a link
/// gallery-dl doesn't read), 428 an anti-bot check (its message the link that met it),
/// 429 rate limited, 504 too long, 500 anything else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GalleryDlError {
    pub code: i32,
    pub message: String,
}

impl GalleryDlError {
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn internal(message: impl fmt::Display) -> Self {
        Self::new(500, message.to_string())
    }
}

impl fmt::Display for GalleryDlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "gallery-dl ({}): {}", self.code, self.message)
    }
}

impl std::error::Error for GalleryDlError {}

impl From<std::io::Error> for GalleryDlError {
    fn from(error: std::io::Error) -> Self {
        Self::internal(error)
    }
}

impl From<reqwest::Error> for GalleryDlError {
    fn from(error: reqwest::Error) -> Self {
        Self::internal(error)
    }
}

impl From<serde_json::Error> for GalleryDlError {
    fn from(error: serde_json::Error) -> Self {
        Self::internal(error)
    }
}

pub type GalleryDlResult<T> = Result<T, GalleryDlError>;
