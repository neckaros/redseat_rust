use std::{
    collections::HashSet,
    fs::read_dir,
    path::{Path, PathBuf},
    pin::Pin,
    str::FromStr,
    time::{Duration, SystemTime},
};

use axum::{async_trait, extract::path};
use bytes::Bytes;
use chrono::{Datelike, Utc};
use futures::Stream;
use human_bytes::human_bytes;
use query_external_ip::SourceError;
use sha2::{Digest, Sha256};
use tokio::{
    fs::{create_dir_all, remove_file, File},
    io::{
        copy, AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt, BufReader,
        BufWriter,
    },
    sync::OwnedRwLockReadGuard,
};

use crate::{
    domain::{
        backup::Backup,
        library::{LibraryStorage, ServerLibrary},
        media::MediaForUpdate,
    },
    error::{RsError, RsResult},
    model::ModelController,
    routes::mw_range::RangeDefinition,
    tools::{
        file_tools::get_mime_from_filename,
        image_tools::resize_image_reader,
        log::{log_error, log_info, LogServiceType},
    },
};

use super::{
    error::{SourcesError, SourcesResult},
    AsyncReadPinBox, AsyncSeekableWrite, BoxedStringFuture, FileStreamResult, RangeResponse,
    Source, SourceRead,
};

pub struct PathProvider {
    root: PathBuf,
    for_local: bool,
    _maintenance_guard: Option<OwnedRwLockReadGuard<()>>,
}

const FILE_IO_BUFFER_SIZE: usize = 4 * 1024 * 1024;

impl PathProvider {
    pub fn with_maintenance_guard(mut self, guard: OwnedRwLockReadGuard<()>) -> Self {
        self._maintenance_guard = Some(guard);
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn get_full_path(&self, source: &str) -> PathBuf {
        let mut path = self.root.clone();
        path.push(&source);
        path
    }

    pub async fn ensure_filepath(full_file_path: &PathBuf) -> SourcesResult<()> {
        if let Some(p) = full_file_path.parent() {
            create_dir_all(&p).await?;
        }
        Ok(())
    }

    pub fn get_all_file_paths(dir: &Path, include_hidden: bool) -> HashSet<String> {
        let mut file_paths = HashSet::new();

        if dir.is_dir() {
            for entry in read_dir(dir).expect("Failed to read directory") {
                let entry = entry.expect("Failed to get directory entry");
                let path = entry.path();
                let filename = entry.file_name();

                if path.is_file() {
                    file_paths.insert(path.to_string_lossy().into_owned());
                } else if path.is_dir()
                    && (include_hidden || !filename.to_string_lossy().starts_with("."))
                {
                    file_paths.extend(PathProvider::get_all_file_paths(&path, include_hidden));
                }
            }
        }

        file_paths
    }

    pub fn move_to_trash<P: AsRef<Path>>(path: P) -> RsResult<()> {
        trash::delete(path)?;
        Ok(())
    }

    fn source_key(source: &str) -> String {
        source.replace('\\', "/")
    }

    fn storage_filename(name: &str) -> String {
        const MAX_WINDOWS_FILENAME_CHARS: usize = 255;

        let mut filename: String = name
            .chars()
            .map(|c| match c {
                '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
                c if c.is_control() => '_',
                c => c,
            })
            .collect();

        filename = filename.trim_matches([' ', '.']).to_string();
        if filename.is_empty() {
            filename = "file".to_string();
        }

        let stem = filename
            .split('.')
            .next()
            .unwrap_or("")
            .to_ascii_uppercase();
        if matches!(
            stem.as_str(),
            "CON"
                | "PRN"
                | "AUX"
                | "NUL"
                | "COM1"
                | "COM2"
                | "COM3"
                | "COM4"
                | "COM5"
                | "COM6"
                | "COM7"
                | "COM8"
                | "COM9"
                | "LPT1"
                | "LPT2"
                | "LPT3"
                | "LPT4"
                | "LPT5"
                | "LPT6"
                | "LPT7"
                | "LPT8"
                | "LPT9"
        ) {
            filename = format!("_{}", filename);
        }

        Self::truncate_filename(filename, MAX_WINDOWS_FILENAME_CHARS)
    }

    fn truncate_filename(filename: String, max_chars: usize) -> String {
        if filename.chars().count() <= max_chars {
            return filename;
        }

        let extension = Path::new(&filename)
            .extension()
            .and_then(|extension| extension.to_str())
            .map(|extension| format!(".{}", extension))
            .unwrap_or_default();
        let extension_chars = extension.chars().count();
        if extension_chars >= max_chars {
            return filename.chars().take(max_chars).collect();
        }

        let stem_limit = max_chars.saturating_sub(extension_chars).max(1);
        let mut truncated: String = filename.chars().take(stem_limit).collect();
        truncated.push_str(&extension);
        truncated
    }

    pub async fn get_file_write_stream(
        &self,
        name: &str,
    ) -> SourcesResult<(String, Pin<Box<dyn AsyncWrite + Send>>)> {
        let path = self.root.clone();
        let mut sourcepath = PathBuf::new();

        if !self.for_local {
            let year = Utc::now().year().to_string();
            sourcepath.push(year);
            let month = Utc::now().month().to_string();
            sourcepath.push(month);
        }
        let mut folder = path.clone();
        folder.push(&sourcepath);

        let mut file_path = path.clone();
        let original_source = sourcepath.clone();
        sourcepath.push(&name);
        file_path.push(&sourcepath);

        if let Some(p) = file_path.parent() {
            create_dir_all(&p).await?;
        }

        let original_name = name;
        let mut i = 1;
        while file_path.exists() {
            i = i + 1;
            let extension = file_path.extension().and_then(|r| r.to_str());
            let new_name = if let Some(extension) = extension {
                original_name.replace(&format!(".{}", extension), &format!("-{}.{}", i, extension))
            } else {
                format!("{}-{}", original_name, i)
            };
            file_path = path.clone();
            sourcepath = original_source.clone();
            sourcepath.push(new_name);
            file_path.push(&sourcepath);
        }

        let file = BufWriter::with_capacity(FILE_IO_BUFFER_SIZE, File::create(&file_path).await?);
        let source = sourcepath
            .to_str()
            .ok_or(SourcesError::Other(
                "Unable to convert path to string".into(),
            ))?
            .to_string();
        Ok((source.to_string(), Box::pin(file)))
    }
}

/// Identifies the disk holding `path`: the device number on Unix, the drive or share
/// on Windows.
#[cfg(unix)]
fn volume_id(path: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).ok().map(|m| m.dev().to_string())
}

#[cfg(windows)]
fn volume_id(path: &Path) -> Option<String> {
    use std::path::{Component, Prefix};
    let path = std::fs::canonicalize(path).ok()?;
    let Component::Prefix(prefix) = path.components().next()? else {
        return None;
    };
    Some(match prefix.kind() {
        Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => format!("{}:", drive as char),
        Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => format!(
            r"\\{}\{}",
            server.to_string_lossy(),
            share.to_string_lossy()
        ),
        _ => prefix.as_os_str().to_string_lossy().to_string(),
    })
}

impl PathProvider {
    pub fn new_for_local(path: PathBuf) -> Self {
        PathProvider {
            root: path,
            for_local: true,
            _maintenance_guard: None,
        }
    }
}

#[async_trait]
impl Source for PathProvider {
    async fn new(library: ServerLibrary, _: ModelController) -> RsResult<Self> {
        if let Some(root) = library.root {
            Ok(PathProvider {
                root: PathBuf::from_str(&root).map_err(|_| SourcesError::Error)?,
                for_local: false,
                _maintenance_guard: None,
            })
        } else {
            Err(SourcesError::Error.into())
        }
    }

    async fn new_from_backup(backup: Backup, _: ModelController) -> RsResult<Self> {
        Ok(PathProvider {
            root: PathBuf::from_str(&backup.path).map_err(|_| SourcesError::Error)?,
            for_local: true,
            _maintenance_guard: None,
        })
    }

    async fn init(&self) -> SourcesResult<()> {
        log_info(
            LogServiceType::LibraryCreation,
            format!("init libary {}", self.root.to_string_lossy()),
        );
        let path_lib = self.get_full_path(".redseat");

        log_info(
            LogServiceType::LibraryCreation,
            format!(
                "init libary {} - creating dir {}",
                self.root.to_string_lossy(),
                path_lib.to_string_lossy()
            ),
        );
        create_dir_all(path_lib).await?;

        let path_lib = self.get_full_path(".redseat/.thumbs");
        log_info(
            LogServiceType::LibraryCreation,
            format!(
                "init libary {} - creating dir {}",
                self.root.to_string_lossy(),
                path_lib.to_string_lossy()
            ),
        );
        create_dir_all(path_lib).await?;
        let path_lib = self.get_full_path(".redseat/.portraits");
        log_info(
            LogServiceType::LibraryCreation,
            format!(
                "init libary {} - creating dir {}",
                self.root.to_string_lossy(),
                path_lib.to_string_lossy()
            ),
        );
        create_dir_all(path_lib).await?;
        let path_lib = self.get_full_path(".redseat/.cache");
        log_info(
            LogServiceType::LibraryCreation,
            format!(
                "init libary {} - creating dir {}",
                self.root.to_string_lossy(),
                path_lib.to_string_lossy()
            ),
        );
        create_dir_all(path_lib).await?;
        let path_lib = self.get_full_path(".redseat/.series");
        log_info(
            LogServiceType::LibraryCreation,
            format!(
                "init libary {} - creating dir {}",
                self.root.to_string_lossy(),
                path_lib.to_string_lossy()
            ),
        );
        create_dir_all(path_lib).await?;
        Ok(())
    }

    async fn exists(&self, source: &str) -> bool {
        let path = self.get_full_path(&source);
        path.exists()
    }

    async fn remove(&self, source: &str) -> RsResult<()> {
        let path = self.get_full_path(&source);
        remove_file(path).await?;
        Ok(())
    }

    async fn fill_infos(&self, source: &str, infos: &mut MediaForUpdate) -> RsResult<()> {
        let path = self.get_full_path(&source);
        let metadata = path.metadata()?;
        infos.size = Some(metadata.len());
        let hash = {
            let mut file = File::open(&path).await?;
            let mut hasher = Sha256::new();
            let mut buf = vec![0u8; 1024 * 1024];
            loop {
                let n = file.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
            }
            format!("{:x}", hasher.finalize())
        };
        infos.md5 = Some(hash);
        let mime = get_mime_from_filename(source);
        if let Some(mime) = mime {
            infos.mimetype = Some(mime);
        }
        Ok(())
    }

    fn local_path(&self, source: &str) -> Option<PathBuf> {
        Some(self.get_full_path(&source))
    }

    async fn get_file(&self, source: &str, range: Option<RangeDefinition>) -> RsResult<SourceRead> {
        let path = self.get_full_path(&source);
        let guess = mime_guess::from_path(&source);
        let filename = path.file_name().map(|f| f.to_string_lossy().into_owned());

        let file = File::open(&path).await.map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                SourcesError::NotFound(path.to_str().map(|a| a.to_string()))
            } else {
                SourcesError::Io(err)
            }
        })?;
        let total_size = file.metadata().await?.len();
        let mut filereader = BufReader::with_capacity(FILE_IO_BUFFER_SIZE, file);
        let mime = guess.first().map(|g| g.to_string());

        if let Some(range) = &range {
            let (start, end) = range
                .resolve(total_size)
                .ok_or(crate::Error::RangeNotSatisfiable(total_size))?;
            filereader.seek(std::io::SeekFrom::Start(start)).await?;
            let size = end - start + 1;
            return Ok(SourceRead::Stream(FileStreamResult {
                stream: Box::pin(filereader.take(size)),
                size: Some(size),
                accept_range: true,
                range: Some(RangeResponse {
                    size: Some(total_size),
                    start: Some(start),
                    end: Some(end),
                }),
                mime,
                name: filename,
                cleanup: None,
            }));
        }

        Ok(SourceRead::Stream(FileStreamResult {
            stream: Box::pin(filereader),
            size: Some(total_size),
            accept_range: true,
            range: None,
            mime,
            name: filename,
            cleanup: None,
        }))
    }

    async fn writer(
        &self,
        name: &str,
        length: Option<u64>,
        mime: Option<String>,
    ) -> RsResult<(BoxedStringFuture, Pin<Box<dyn AsyncWrite + Send>>)> {
        let path = self.root.clone();
        let mut sourcepath = PathBuf::new();

        if !self.for_local {
            let year = Utc::now().year().to_string();
            sourcepath.push(year);
            let month = Utc::now().month().to_string();
            sourcepath.push(month);
        }
        let mut folder = path.clone();
        folder.push(&sourcepath);

        let mut file_path = path.clone();
        let original_source = sourcepath.clone();
        let storage_name = Self::storage_filename(name);
        sourcepath.push(&storage_name);
        file_path.push(&sourcepath);

        if let Some(p) = file_path.parent() {
            create_dir_all(&p).await?;
        }

        let original_name = storage_name;
        let mut i = 1;
        while file_path.exists() {
            i += 1;
            let extension = file_path.extension().and_then(|r| r.to_str());
            let new_name = if let Some(extension) = extension {
                original_name.replace(&format!(".{}", extension), &format!("-{}.{}", i, extension))
            } else {
                format!("{}-{}", original_name, i)
            };
            file_path = path.clone();
            sourcepath = original_source.clone();
            sourcepath.push(new_name);
            file_path.push(&sourcepath);
        }

        let source = sourcepath
            .to_str()
            .ok_or(SourcesError::Other(
                "Unable to convert path to string".into(),
            ))?
            .to_string();
        let file = BufWriter::with_capacity(FILE_IO_BUFFER_SIZE, File::create(&file_path).await?);

        let source =
            Box::pin(async { Ok::<RsResult<String>, RsError>(Ok::<String, RsError>(source)) });
        Ok((source, Box::pin(file)))
    }

    async fn writerseek(
        &self,
        name: &str,
    ) -> RsResult<(String, Pin<Box<dyn AsyncSeekableWrite + Send>>)> {
        let path = self.root.clone();
        let mut sourcepath = PathBuf::new();

        if !self.for_local {
            let year = Utc::now().year().to_string();
            sourcepath.push(year);
            let month = Utc::now().month().to_string();
            sourcepath.push(month);
        }
        let mut folder = path.clone();
        folder.push(&sourcepath);

        let mut file_path = path.clone();
        let original_source = sourcepath.clone();
        let storage_name = Self::storage_filename(name);
        sourcepath.push(&storage_name);
        file_path.push(&sourcepath);

        if let Some(p) = file_path.parent() {
            create_dir_all(&p).await?;
        }

        let original_name = storage_name;
        let mut i = 1;
        while file_path.exists() {
            i += 1;
            let extension = file_path.extension().and_then(|r| r.to_str());
            let new_name = if let Some(extension) = extension {
                original_name.replace(&format!(".{}", extension), &format!("-{}.{}", i, extension))
            } else {
                format!("{}-{}", original_name, i)
            };
            file_path = path.clone();
            sourcepath = original_source.clone();
            sourcepath.push(new_name);
            file_path.push(&sourcepath);
        }

        let source = sourcepath
            .to_str()
            .ok_or(SourcesError::Other(
                "Unable to convert path to string".into(),
            ))?
            .to_string();
        let file = BufWriter::with_capacity(FILE_IO_BUFFER_SIZE, File::create(&file_path).await?);

        Ok((source, Box::pin(file)))
    }

    async fn storage(&self) -> RsResult<Option<LibraryStorage>> {
        let root = self.root.clone();
        let storage = tokio::task::spawn_blocking(move || -> RsResult<LibraryStorage> {
            let stats = fs4::statvfs(&root)?;
            Ok(LibraryStorage {
                used: Some(stats.total_space().saturating_sub(stats.free_space())),
                free: Some(stats.available_space()),
                total: Some(stats.total_space()),
                volume: volume_id(&root),
            })
        })
        .await??;
        Ok(Some(storage))
    }

    async fn clean(&self, sources: Vec<String>) -> RsResult<Vec<(String, u64)>> {
        let mut result = vec![];
        println!("CLEAN get paths");
        let existing = Self::get_all_file_paths(&self.root, false);
        println!("Got {} paths", existing.len());
        let mut total = 0u64;
        let source_keys: HashSet<String> = sources
            .iter()
            .map(|source| Self::source_key(source))
            .collect();
        let mut existing_source_keys: HashSet<String> = HashSet::with_capacity(existing.len());
        for existing_file in existing.iter() {
            let path = Path::new(&existing_file);
            let existing_as_source = match path.strip_prefix(&self.root) {
                Ok(relative) => relative.to_string_lossy().to_string(),
                Err(_) => {
                    log_error(
                        crate::tools::log::LogServiceType::Other,
                        format!("Unable to strip root prefix from {}", existing_file),
                    );
                    continue;
                }
            };
            let existing_source_key = Self::source_key(&existing_as_source);
            existing_source_keys.insert(existing_source_key.clone());

            if !source_keys.contains(&existing_source_key) {
                let metadata = path.metadata()?;
                println!("{} TO DELETE {}", existing_as_source, metadata.len());
                result.push((path.to_string_lossy().into_owned(), metadata.len()));
                total += metadata.len();
                Self::move_to_trash(path)?;
            }
        }
        println!(
            "Total clean: {} ({})",
            result.len(),
            human_bytes(total as f64)
        );
        for source in sources {
            if !existing_source_keys.contains(&Self::source_key(&source)) {
                log_error(
                    crate::tools::log::LogServiceType::Other,
                    format!("Unable to find file {}", source),
                );
            }
        }
        Ok(result)
    }
}

impl PathProvider {
    /// Will replace existing library file
    pub async fn get_file_write_library_overwrite(
        &self,
        name: &str,
    ) -> SourcesResult<BufWriter<File>> {
        let mut path = self.root.clone();
        path.push(&name);
        if let Some(p) = path.parent() {
            create_dir_all(&p).await?;
        }
        let file = BufWriter::with_capacity(FILE_IO_BUFFER_SIZE, File::create(&path).await?);
        Ok(file)
    }
    pub async fn get_file_library(&self, name: &str) -> SourcesResult<BufReader<File>> {
        let mut path = self.root.clone();
        path.push(&name);
        let file = BufReader::with_capacity(FILE_IO_BUFFER_SIZE, File::open(&path).await?);
        Ok(file)
    }

    pub fn clean_temp(&self) -> RsResult<Vec<(String, u64)>> {
        let dest = self.get_full_path(".cache");
        let mut result = vec![];
        let paths = PathProvider::get_all_file_paths(dest.as_path(), false);
        println!("dest: {:?}", dest);
        let mut total = 0u64;

        let now = SystemTime::now();
        let one_day = Duration::from_secs(86400); // 86400 seconds in a day

        for path_string in paths {
            let path = Path::new(&path_string);
            let metadata = path.metadata()?;
            let modified = metadata.modified()?;

            if now.duration_since(modified)? >= one_day {
                println!("{} TO DELETE {}", path_string, metadata.len());

                result.push((path.to_string_lossy().into_owned(), metadata.len()));
                total += metadata.len();
                PathProvider::move_to_trash(path)?;
            } else {
                println!("{} TOO YOUNG {}", path_string, metadata.len());
            }
        }
        println!(
            "Total clean: {} ({})",
            result.len(),
            human_bytes(total as f64)
        );

        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Body,
        http::{self, header, Request, StatusCode},
    };
    use http_body_util::BodyExt;
    // for `collect`
    use serde_json::{json, Value};
    use tower::ServiceExt; // for `call`, `oneshot`, and `ready`

    #[test]
    fn storage_filename_flattens_remote_path_segments() {
        assert_eq!(
            PathProvider::storage_filename("Anna_divina/videos/file.mp4"),
            "Anna_divina_videos_file.mp4"
        );
        assert_eq!(
            PathProvider::storage_filename(r"Anna_divina\videos\file.mp4"),
            "Anna_divina_videos_file.mp4"
        );
    }

    #[test]
    fn storage_filename_replaces_windows_invalid_characters() {
        assert_eq!(
            PathProvider::storage_filename(r#"bad<name>:with"chars|and?stars*.mp4"#),
            "bad_name__with_chars_and_stars_.mp4"
        );
        assert_eq!(PathProvider::storage_filename("CON.mp4"), "_CON.mp4");
        assert_eq!(PathProvider::storage_filename("..."), "file");
    }

    #[test]
    fn storage_filename_limits_windows_filename_length() {
        let filename = PathProvider::storage_filename(&format!("{}.mp4", "a".repeat(300)));

        assert_eq!(filename.chars().count(), 255);
        assert!(filename.ends_with(".mp4"));
    }

    #[test]
    fn storage_filename_replaces_question_mark() {
        assert_eq!(
            PathProvider::storage_filename("folder/video.mp4?download=true"),
            "folder_video.mp4_download=true"
        );
    }

    /// Reads `range` of `source` and returns the bytes and the range answered.
    async fn read_range(
        provider: &PathProvider,
        source: &str,
        range: Option<RangeDefinition>,
    ) -> (Vec<u8>, Option<RangeResponse>, Option<u64>) {
        let SourceRead::Stream(mut reader) = provider.get_file(source, range).await.unwrap() else {
            panic!("a local file is a stream");
        };
        let mut bytes = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut reader.stream, &mut bytes)
            .await
            .unwrap();
        (bytes, reader.range, reader.size)
    }

    #[tokio::test]
    async fn serves_byte_ranges_anywhere_in_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let data: Vec<u8> = (0..2000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(dir.path().join("file.bin"), &data).unwrap();
        let provider = PathProvider::new_for_local(dir.path().to_path_buf());
        let range = |start, end| Some(RangeDefinition { start, end });

        // A bounded range in the second half of the file.
        let (bytes, answered, size) =
            read_range(&provider, "file.bin", range(Some(1500), Some(1599))).await;
        assert_eq!(bytes, data[1500..=1599]);
        assert_eq!(size, Some(100));
        assert_eq!(answered.unwrap().header_value(), "bytes 1500-1599/2000");

        // Open and suffix ranges.
        let (bytes, answered, _) = read_range(&provider, "file.bin", range(Some(1990), None)).await;
        assert_eq!(bytes, data[1990..]);
        assert_eq!(answered.unwrap().header_value(), "bytes 1990-1999/2000");
        let (bytes, _, _) = read_range(&provider, "file.bin", range(None, Some(5))).await;
        assert_eq!(bytes, data[1995..]);

        // The whole file, then a range outside it.
        let (bytes, answered, size) = read_range(&provider, "file.bin", None).await;
        assert_eq!(
            (bytes.len(), answered.is_none(), size),
            (2000, true, Some(2000))
        );
        assert!(matches!(
            provider.get_file("file.bin", range(Some(2000), None)).await,
            Err(crate::Error::RangeNotSatisfiable(2000))
        ));
    }

    /// The ranges of an encrypted media's data, as `library_file` asks for them: the
    /// client addresses the data after the header and thumbnail, and gets an answer
    /// relative to it.
    #[tokio::test]
    async fn serves_ranges_of_an_encrypted_media_data() {
        let dir = tempfile::tempdir().unwrap();
        let offset = crate::model::medias::CRYPTO_HEADER_SIZE + 48;
        let data: Vec<u8> = (0..1024u32).map(|i| (i % 253) as u8).collect();
        let mut file = vec![0xEE; offset as usize];
        file.extend_from_slice(&data);
        std::fs::write(dir.path().join("media"), &file).unwrap();
        let provider = PathProvider::new_for_local(dir.path().to_path_buf());

        for (asked, expected, header) in [
            (
                RangeDefinition {
                    start: Some(512),
                    end: Some(527),
                },
                512..528,
                "bytes 512-527/1024",
            ),
            (
                RangeDefinition {
                    start: Some(1000),
                    end: None,
                },
                1000..1024,
                "bytes 1000-1023/1024",
            ),
            (
                RangeDefinition {
                    start: None,
                    end: Some(32),
                },
                992..1024,
                "bytes 992-1023/1024",
            ),
        ] {
            let in_file = asked.within(offset, Some(data.len() as u64));
            let (bytes, answered, _) = read_range(&provider, "media", Some(in_file)).await;
            assert_eq!(bytes, data[expected]);
            assert_eq!(answered.unwrap().relative_to(offset).header_value(), header);
        }
    }
}
