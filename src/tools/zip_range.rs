//! Album pages of a ZIP read by HTTP byte ranges, without downloading the archive:
//! its end, its central directory (the page list), then the one page.
//!
//! The file may be encrypted, in a library the server protects: a [`StoredFile`] says which
//! stored bytes to read for a part of it, and decrypts them.
//!
//! An album's pages are read one after another: its page list is kept in memory ([`DIRECTORIES_KEPT`] archives, for [`DIRECTORY_TTL`]), so a page
//! after the first is one request.

use std::{
    io::{Cursor, Read},
    path::Path,
    sync::{Arc, LazyLock, Mutex, PoisonError},
    time::{Duration, Instant},
};

use flate2::read::DeflateDecoder;
use futures::TryStreamExt;
use rs_plugin_common_interfaces::request::{RsRequest, RsRequestStatus};
use tokio::io::AsyncReadExt;

use crate::{
    error::{Error, RsResult},
    model::library_crypt::StoredFile,
    plugins::sources::{RsRequestHeader, SourceRead},
    routes::mw_range::RangeDefinition,
    tools::rar::is_image_name,
};

const EOCD_MIN_SIZE: u64 = 22;
const EOCD_MAX_SIZE: u64 = EOCD_MIN_SIZE + u16::MAX as u64;
const MAX_CENTRAL_DIRECTORY_SIZE: u64 = 16 * 1024 * 1024;
const MAX_ARCHIVE_ENTRIES: u64 = 65_536;
const MAX_PAGE_SIZE: u64 = 512 * 1024 * 1024;
const MAX_COMPRESSED_PAGE_SIZE: u64 = 512 * 1024 * 1024;
/// Read past a page's local header in the same request as its data, for a local
/// extra field longer than the central directory's.
const LOCAL_HEADER_SLACK: u64 = 1024;
/// Page lists kept, and for how long.
const DIRECTORIES_KEPT: usize = 16;
const DIRECTORY_TTL: Duration = Duration::from_secs(30 * 60);

#[derive(Debug, Clone)]
struct CentralDirectoryEntry {
    local_header_offset: u64,
    compressed_size: u64,
    uncompressed_size: u64,
    crc32: u32,
    compression: u16,
    flags: u16,
    filename: String,
    /// The lengths of its name and extra field: those of its local header, usually.
    name_and_extra: u64,
}

/// One client for every range: pages reuse the source's connection.
static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(reqwest::Client::new);

/// Where a ZIP's ranges come from: a source answering byte ranges, its file encrypted or
/// not.
struct Ranges<'a> {
    request: &'a RsRequest,
    encrypted: Option<&'a StoredFile>,
}

impl Ranges<'_> {
    /// Plaintext bytes `start..=end`.
    async fn fetch(&self, start: u64, end: u64) -> RsResult<Vec<u8>> {
        let Some(file) = self.encrypted else {
            return fetch_range(&CLIENT, self.request, start, end).await;
        };
        let (from, to) = file.stored_range(start, end)?;
        let stored = fetch_range(&CLIENT, self.request, from, to).await?;
        let mut plain = file.decrypt_range(Box::pin(Cursor::new(stored)), start, end)?;
        let mut bytes = Vec::with_capacity((end - start + 1) as usize);
        plain.read_to_end(&mut bytes).await?;
        Ok(bytes)
    }
}

/// What reading a page needs of its archive, kept between pages.
#[derive(Clone)]
struct Directory {
    entries: Arc<Vec<CentralDirectoryEntry>>,
    /// The plaintext size.
    size: u64,
}

static DIRECTORIES: LazyLock<Mutex<Vec<(String, Instant, Directory)>>> =
    LazyLock::new(|| Mutex::new(Vec::new()));

fn directories() -> std::sync::MutexGuard<'static, Vec<(String, Instant, Directory)>> {
    DIRECTORIES.lock().unwrap_or_else(PoisonError::into_inner)
}

fn cached_directory(key: &str) -> Option<Directory> {
    let mut kept = directories();
    kept.retain(|(_, at, _)| at.elapsed() < DIRECTORY_TTL);
    let (_, at, directory) = kept.iter_mut().find(|(k, _, _)| k == key)?;
    *at = Instant::now();
    Some(directory.clone())
}

fn keep_directory(key: &str, directory: Directory) {
    let mut kept = directories();
    kept.retain(|(k, at, _)| k != key && at.elapsed() < DIRECTORY_TTL);
    if kept.len() >= DIRECTORIES_KEPT {
        // The one read least recently goes.
        if let Some(oldest) = (kept.iter().enumerate())
            .min_by_key(|(_, (_, at, _))| *at)
            .map(|(index, _)| index)
        {
            kept.remove(oldest);
        }
    }
    kept.push((key.to_owned(), Instant::now(), directory));
}

fn forget_directory(key: &str) {
    directories().retain(|(k, _, _)| k != key);
}

fn invalid_zip(message: impl Into<String>) -> Error {
    Error::Error(message.into())
}

/// A range request that failed, without its URL (a source's link may be signed).
fn request_failed(error: reqwest::Error) -> Error {
    invalid_zip(format!("ZIP range request failed: {}", error.without_url()))
}

/// Bytes `start..=end` of the source.
async fn fetch_range(
    client: &reqwest::Client,
    request: &RsRequest,
    start: u64,
    end: u64,
) -> RsResult<Vec<u8>> {
    if start > end {
        return Err(invalid_zip(format!("Invalid ZIP byte range {start}-{end}")));
    }
    let range = Some(RangeDefinition {
        start: Some(start),
        end: Some(end),
    });
    let response = client
        .get(&request.url)
        .add_request_headers(request, &range)?
        .header(reqwest::header::ACCEPT_ENCODING, "identity")
        .send()
        .await
        .map_err(request_failed)?;

    if response.status() != reqwest::StatusCode::PARTIAL_CONTENT {
        return Err(invalid_zip(format!(
            "ZIP source did not honor byte range {start}-{end} (status {})",
            response.status()
        )));
    }

    let expected = end - start + 1;
    let expected_content_range = format!("bytes {start}-{end}/");
    let content_range = response
        .headers()
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|value| value.to_str().ok());
    if !content_range.is_some_and(|value| value.starts_with(&expected_content_range)) {
        return Err(invalid_zip(format!(
            "ZIP source returned an invalid Content-Range for {start}-{end}"
        )));
    }
    if response
        .content_length()
        .is_some_and(|content_length| content_length != expected)
    {
        return Err(invalid_zip(format!(
            "ZIP range {start}-{end} returned an unexpected Content-Length"
        )));
    }

    let mut bytes = Vec::with_capacity(expected.min(16 * 1024 * 1024) as usize);
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.try_next().await.map_err(request_failed)? {
        if bytes.len() as u64 + chunk.len() as u64 > expected {
            return Err(invalid_zip(format!(
                "ZIP range {start}-{end} returned more than {expected} bytes"
            )));
        }
        bytes.extend_from_slice(&chunk);
    }
    if bytes.len() as u64 != expected {
        return Err(invalid_zip(format!(
            "ZIP range {start}-{end} returned {} bytes instead of {expected}",
            bytes.len()
        )));
    }
    Ok(bytes)
}

fn read_u16_le(data: &[u8], offset: usize) -> RsResult<u16> {
    let bytes = data
        .get(offset..offset + 2)
        .ok_or_else(|| invalid_zip("Truncated ZIP structure"))?;
    Ok(u16::from_le_bytes(bytes.try_into().unwrap()))
}

fn read_u32_le(data: &[u8], offset: usize) -> RsResult<u32> {
    let bytes = data
        .get(offset..offset + 4)
        .ok_or_else(|| invalid_zip("Truncated ZIP structure"))?;
    Ok(u32::from_le_bytes(bytes.try_into().unwrap()))
}

fn read_u64_le(data: &[u8], offset: usize) -> RsResult<u64> {
    let bytes = data
        .get(offset..offset + 8)
        .ok_or_else(|| invalid_zip("Truncated ZIP64 structure"))?;
    Ok(u64::from_le_bytes(bytes.try_into().unwrap()))
}

fn locate_eocd(tail: &[u8]) -> RsResult<usize> {
    const EOCD_SIGNATURE: [u8; 4] = [0x50, 0x4b, 0x05, 0x06];
    for position in (0..tail.len().saturating_sub(3)).rev() {
        if tail.get(position..position + 4) != Some(EOCD_SIGNATURE.as_slice())
            || position + EOCD_MIN_SIZE as usize > tail.len()
        {
            continue;
        }
        let comment_length = read_u16_le(tail, position + 20)? as usize;
        if position + EOCD_MIN_SIZE as usize + comment_length == tail.len() {
            return Ok(position);
        }
    }
    Err(invalid_zip("ZIP end-of-central-directory record not found"))
}

fn parse_zip64_values(
    extra: &[u8],
    uncompressed_32: u32,
    compressed_32: u32,
    offset_32: u32,
) -> RsResult<(u64, u64, u64)> {
    let mut position = 0usize;
    while position + 4 <= extra.len() {
        let header_id = read_u16_le(extra, position)?;
        let size = read_u16_le(extra, position + 2)? as usize;
        let start = position + 4;
        let end = start
            .checked_add(size)
            .filter(|end| *end <= extra.len())
            .ok_or_else(|| invalid_zip("Invalid ZIP extra field size"))?;
        if header_id == 0x0001 {
            let field = &extra[start..end];
            let mut cursor = 0usize;
            let mut next = || {
                let value = read_u64_le(field, cursor)?;
                cursor += 8;
                Ok::<u64, Error>(value)
            };
            let uncompressed = if uncompressed_32 == u32::MAX {
                next()?
            } else {
                uncompressed_32 as u64
            };
            let compressed = if compressed_32 == u32::MAX {
                next()?
            } else {
                compressed_32 as u64
            };
            let offset = if offset_32 == u32::MAX {
                next()?
            } else {
                offset_32 as u64
            };
            return Ok((uncompressed, compressed, offset));
        }
        position = end;
    }

    if uncompressed_32 == u32::MAX || compressed_32 == u32::MAX || offset_32 == u32::MAX {
        Err(invalid_zip("ZIP64 entry is missing its ZIP64 extra field"))
    } else {
        Ok((
            uncompressed_32 as u64,
            compressed_32 as u64,
            offset_32 as u64,
        ))
    }
}

fn parse_central_directory(
    data: &[u8],
    declared_entries: u64,
) -> RsResult<Vec<CentralDirectoryEntry>> {
    const CDR_SIGNATURE: [u8; 4] = [0x50, 0x4b, 0x01, 0x02];
    let mut entries = Vec::with_capacity(declared_entries.min(MAX_ARCHIVE_ENTRIES) as usize);
    let mut position = 0usize;

    while position < data.len() {
        if data.get(position..position + 4) != Some(CDR_SIGNATURE.as_slice()) {
            return Err(invalid_zip("Invalid central-directory entry signature"));
        }
        let filename_length = read_u16_le(data, position + 28)? as usize;
        let extra_length = read_u16_le(data, position + 30)? as usize;
        let comment_length = read_u16_le(data, position + 32)? as usize;
        let filename_start = position + 46;
        let filename_end = filename_start
            .checked_add(filename_length)
            .filter(|end| *end <= data.len())
            .ok_or_else(|| invalid_zip("ZIP filename extends beyond central directory"))?;
        let extra_end = filename_end
            .checked_add(extra_length)
            .filter(|end| *end <= data.len())
            .ok_or_else(|| invalid_zip("ZIP extra field extends beyond central directory"))?;
        let next_position = extra_end
            .checked_add(comment_length)
            .filter(|end| *end <= data.len())
            .ok_or_else(|| invalid_zip("ZIP comment extends beyond central directory"))?;

        let uncompressed_32 = read_u32_le(data, position + 24)?;
        let compressed_32 = read_u32_le(data, position + 20)?;
        let offset_32 = read_u32_le(data, position + 42)?;
        let (uncompressed_size, compressed_size, local_header_offset) = parse_zip64_values(
            &data[filename_end..extra_end],
            uncompressed_32,
            compressed_32,
            offset_32,
        )?;
        entries.push(CentralDirectoryEntry {
            local_header_offset,
            compressed_size,
            uncompressed_size,
            crc32: read_u32_le(data, position + 16)?,
            compression: read_u16_le(data, position + 10)?,
            flags: read_u16_le(data, position + 8)?,
            filename: String::from_utf8_lossy(&data[filename_start..filename_end]).into_owned(),
            name_and_extra: (filename_length + extra_length) as u64,
        });
        if entries.len() as u64 > MAX_ARCHIVE_ENTRIES {
            return Err(invalid_zip("ZIP contains too many entries"));
        }
        position = next_position;
    }

    if entries.len() as u64 != declared_entries {
        return Err(invalid_zip(format!(
            "ZIP central directory declares {declared_entries} entries but contains {}",
            entries.len()
        )));
    }
    Ok(entries)
}

fn select_page(entries: &[CentralDirectoryEntry], page: usize) -> RsResult<CentralDirectoryEntry> {
    let files = entries
        .iter()
        .filter(|entry| !entry.filename.ends_with('/'))
        .collect::<Vec<_>>();
    let contains_images = files
        .iter()
        .any(|entry| is_image_name(Path::new(&entry.filename)));
    let pages = files
        .into_iter()
        .filter(|entry| !contains_images || is_image_name(Path::new(&entry.filename)))
        .collect::<Vec<_>>();
    let index = page
        .checked_sub(1)
        .ok_or_else(|| invalid_zip("Page index must be >= 1"))?;
    let page_count = pages.len();
    pages.into_iter().nth(index).cloned().ok_or_else(|| {
        invalid_zip(format!(
            "Unable to get ZIP page {page}. Pages in archive: {page_count}"
        ))
    })
}

fn count_pages(entries: &[CentralDirectoryEntry]) -> usize {
    let contains_images = entries
        .iter()
        .any(|entry| !entry.filename.ends_with('/') && is_image_name(Path::new(&entry.filename)));
    entries
        .iter()
        .filter(|entry| {
            !entry.filename.ends_with('/')
                && (!contains_images || is_image_name(Path::new(&entry.filename)))
        })
        .count()
}

async fn read_central_directory(
    ranges: &Ranges<'_>,
    file_size: u64,
) -> RsResult<Vec<CentralDirectoryEntry>> {
    if file_size < EOCD_MIN_SIZE {
        return Err(invalid_zip("ZIP file is too short"));
    }

    let tail_start = file_size.saturating_sub(EOCD_MAX_SIZE);
    let tail = ranges.fetch(tail_start, file_size - 1).await?;
    let eocd_position = locate_eocd(&tail)?;
    let eocd = &tail[eocd_position..];
    if read_u16_le(eocd, 4)? != 0
        || read_u16_le(eocd, 6)? != 0
        || read_u16_le(eocd, 8)? != read_u16_le(eocd, 10)?
    {
        return Err(invalid_zip("Multi-disk ZIP archives are not supported"));
    }

    let entries_16 = read_u16_le(eocd, 10)?;
    let cd_size_32 = read_u32_le(eocd, 12)?;
    let cd_offset_32 = read_u32_le(eocd, 16)?;
    let needs_zip64 = entries_16 == u16::MAX || cd_size_32 == u32::MAX || cd_offset_32 == u32::MAX;
    let (declared_entries, cd_size, cd_offset) = if needs_zip64 {
        let eocd_absolute = tail_start + eocd_position as u64;
        if eocd_absolute < 20 {
            return Err(invalid_zip("ZIP64 locator is missing"));
        }
        let locator = ranges.fetch(eocd_absolute - 20, eocd_absolute - 1).await?;
        if read_u32_le(&locator, 0)? != 0x0706_4b50 {
            return Err(invalid_zip("Invalid ZIP64 locator signature"));
        }
        if read_u32_le(&locator, 4)? != 0 || read_u32_le(&locator, 16)? != 1 {
            return Err(invalid_zip("Multi-disk ZIP64 archives are not supported"));
        }
        let zip64_offset = read_u64_le(&locator, 8)?;
        let zip64_end = zip64_offset
            .checked_add(55)
            .filter(|end| *end < file_size)
            .ok_or_else(|| invalid_zip("ZIP64 end record is outside the file"))?;
        let zip64 = ranges.fetch(zip64_offset, zip64_end).await?;
        if read_u32_le(&zip64, 0)? != 0x0606_4b50 {
            return Err(invalid_zip("Invalid ZIP64 end record signature"));
        }
        if read_u32_le(&zip64, 16)? != 0
            || read_u32_le(&zip64, 20)? != 0
            || read_u64_le(&zip64, 24)? != read_u64_le(&zip64, 32)?
        {
            return Err(invalid_zip("Multi-disk ZIP64 archives are not supported"));
        }
        (
            read_u64_le(&zip64, 32)?,
            read_u64_le(&zip64, 40)?,
            read_u64_le(&zip64, 48)?,
        )
    } else {
        (entries_16 as u64, cd_size_32 as u64, cd_offset_32 as u64)
    };

    if declared_entries > MAX_ARCHIVE_ENTRIES {
        return Err(invalid_zip("ZIP contains too many entries"));
    }
    if cd_size > MAX_CENTRAL_DIRECTORY_SIZE {
        return Err(invalid_zip("ZIP central directory is too large"));
    }
    let cd_end = cd_offset
        .checked_add(cd_size)
        .filter(|end| *end <= file_size)
        .ok_or_else(|| invalid_zip("ZIP central directory is outside the file"))?;
    let central_directory = if cd_size == 0 {
        Vec::new()
    } else {
        ranges.fetch(cd_offset, cd_end - 1).await?
    };
    parse_central_directory(&central_directory, declared_entries)
}

/// Count album pages using only the ZIP central directory and HTTP byte ranges.
pub async fn count_zip_pages_from_request(request: &RsRequest, file_size: u64) -> RsResult<usize> {
    let ranges = Ranges {
        request,
        encrypted: None,
    };
    let entries = read_central_directory(&ranges, file_size).await?;
    Ok(count_pages(&entries))
}

/// The link to read by ranges in what a source gave: `None` for a stream, a request
/// still to resolve, or a streaming manifest (read by yt-dlp). Keep `read` until done: it
/// holds the source's maintenance guard.
pub fn ranged_link(read: &SourceRead) -> Option<RsRequest> {
    read.request()
        .filter(|request| {
            matches!(
                request.status,
                RsRequestStatus::FinalPrivate | RsRequestStatus::FinalPublic
            ) && request.manifest.is_none()
        })
        .cloned()
}

/// Extract a 1-based album page using HTTP ranges rather than downloading the full ZIP.
/// Supports ZIP32 and ZIP64 central directories and verifies page size and CRC.
///
/// - `file_size`: the ZIP's size; needed for a plain file (an encrypted one has its own).
/// - `encrypted`: what decrypts it, in a library the server protects.
/// - `cache_key`: names this file (its library, media and size): its page list is kept
///   for the next pages.
pub async fn extract_zip_page_from_request(
    request: &RsRequest,
    page: usize,
    file_size: Option<u64>,
    encrypted: Option<&StoredFile>,
    cache_key: &str,
) -> RsResult<(Vec<u8>, Option<String>)> {
    if let Some(directory) = cached_directory(cache_key) {
        match read_page(request, page, encrypted, &directory).await {
            Ok(found) => return Ok(found),
            // Changed since, or the request failed: read again from the start.
            Err(_) => forget_directory(cache_key),
        }
    }
    let directory = open_directory(request, file_size, encrypted).await?;
    keep_directory(cache_key, directory.clone());
    read_page(request, page, encrypted, &directory).await
}

/// Reads a ZIP's page list.
async fn open_directory(
    request: &RsRequest,
    file_size: Option<u64>,
    encrypted: Option<&StoredFile>,
) -> RsResult<Directory> {
    let size = (encrypted.map(StoredFile::size).or(file_size))
        .ok_or_else(|| invalid_zip("ZIP size is unknown"))?;
    let ranges = Ranges { request, encrypted };
    let entries = read_central_directory(&ranges, size).await?;
    Ok(Directory {
        entries: Arc::new(entries),
        size,
    })
}

async fn read_page(
    request: &RsRequest,
    page: usize,
    encrypted: Option<&StoredFile>,
    directory: &Directory,
) -> RsResult<(Vec<u8>, Option<String>)> {
    let ranges = Ranges { request, encrypted };
    let file_size = directory.size;
    let entry = select_page(&directory.entries, page)?;

    if entry.flags & 1 != 0 {
        return Err(invalid_zip("Encrypted ZIP entries are not supported"));
    }
    if entry.uncompressed_size > MAX_PAGE_SIZE {
        return Err(invalid_zip(format!(
            "ZIP page is too large ({} bytes; limit is {MAX_PAGE_SIZE} bytes)",
            entry.uncompressed_size
        )));
    }
    if entry.compressed_size > MAX_COMPRESSED_PAGE_SIZE {
        return Err(invalid_zip(format!(
            "Compressed ZIP page is too large ({} bytes; limit is {MAX_COMPRESSED_PAGE_SIZE} bytes)",
            entry.compressed_size
        )));
    }

    entry
        .local_header_offset
        .checked_add(29)
        .filter(|end| *end < file_size)
        .ok_or_else(|| invalid_zip("ZIP local header is outside the file"))?;
    // The local header and the data in one request: the header's name and extra field
    // are usually the central directory's.
    let guessed_end = (entry.local_header_offset)
        .saturating_add(30 + entry.name_and_extra + LOCAL_HEADER_SLACK)
        .saturating_add(entry.compressed_size)
        .min(file_size);
    let mut read = ranges
        .fetch(entry.local_header_offset, guessed_end - 1)
        .await?;
    let local_header = &read[..30];
    if read_u32_le(local_header, 0)? != 0x0403_4b50 {
        return Err(invalid_zip("Invalid ZIP local-header signature"));
    }
    if read_u16_le(local_header, 8)? != entry.compression {
        return Err(invalid_zip(
            "ZIP compression method differs between headers",
        ));
    }
    if read_u16_le(local_header, 6)? != entry.flags {
        return Err(invalid_zip("ZIP flags differ between headers"));
    }
    let filename_length = read_u16_le(local_header, 26)? as u64;
    let extra_length = read_u16_le(local_header, 28)? as u64;
    let data_start = entry
        .local_header_offset
        .checked_add(30)
        .and_then(|value| value.checked_add(filename_length))
        .and_then(|value| value.checked_add(extra_length))
        .ok_or_else(|| invalid_zip("ZIP page data offset overflow"))?;
    let data_end = data_start
        .checked_add(entry.compressed_size)
        .filter(|end| *end <= file_size)
        .ok_or_else(|| invalid_zip("ZIP page data is outside the file"))?;
    let compressed = if entry.compressed_size == 0 {
        Vec::new()
    } else if data_end <= guessed_end {
        let from = (data_start - entry.local_header_offset) as usize;
        let to = (data_end - entry.local_header_offset) as usize;
        read.truncate(to);
        read.split_off(from)
    } else {
        // A longer local extra field: the rest of the data.
        let have = read.len() as u64;
        let from = (data_start - entry.local_header_offset).min(have) as usize;
        let mut compressed = read.split_off(from);
        let next = entry.local_header_offset + have.max(data_start - entry.local_header_offset);
        compressed.extend(ranges.fetch(next, data_end - 1).await?);
        compressed
    };

    let expected_size = entry.uncompressed_size;
    let expected_crc = entry.crc32;
    let compression = entry.compression;
    let data = tokio::task::spawn_blocking(move || -> RsResult<Vec<u8>> {
        let mut output = Vec::with_capacity(expected_size.min(16 * 1024 * 1024) as usize);
        match compression {
            0 => output = compressed,
            8 => {
                let decoder = DeflateDecoder::new(compressed.as_slice());
                decoder
                    .take(MAX_PAGE_SIZE + 1)
                    .read_to_end(&mut output)
                    .map_err(|error| {
                        invalid_zip(format!("Deflate decompression failed: {error}"))
                    })?;
            }
            other => {
                return Err(invalid_zip(format!(
                    "Unsupported ZIP compression method: {other}"
                )));
            }
        }
        if output.len() as u64 != expected_size {
            return Err(invalid_zip(format!(
                "ZIP page size mismatch: expected {expected_size} bytes, read {} bytes",
                output.len()
            )));
        }
        let actual_crc = crc32fast::hash(&output);
        if actual_crc != expected_crc {
            return Err(invalid_zip(format!(
                "ZIP page CRC mismatch: expected {expected_crc:08x}, got {actual_crc:08x}"
            )));
        }
        Ok(output)
    })
    .await??;

    Ok((data, Some(entry.filename)))
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Write};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use axum::http::{HeaderMap, StatusCode, header};
    use axum::response::IntoResponse;
    use redseat_crypto::v2::Subject;
    use rs_plugin_common_interfaces::request::{RsRequest, RsRequestStatus};
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    use std::future::Future;
    use std::path::PathBuf;
    use std::pin::Pin;

    use axum::async_trait;
    use tokio::io::AsyncWrite;

    use super::{extract_zip_page_from_request, locate_eocd, parse_zip64_values, ranged_link};
    use crate::domain::backup::Backup;
    use crate::domain::library::{LibraryStorage, ServerLibrary};
    use crate::domain::media::MediaForUpdate;
    use crate::error::RsResult;
    use crate::model::ModelController;
    use crate::model::library_crypt::{FileKeys, StoredFile, tests::first_version};
    use crate::plugins::sources::error::SourcesResult;
    use crate::plugins::sources::{AsyncSeekableWrite, GuardedSource, Source, SourceRead};
    use crate::routes::mw_range::RangeDefinition;

    /// A ZIP of `pages` pages: `NNN.jpg`, stored and deflated in turn, page `n` made
    /// of `n` repeated.
    fn album(pages: u8) -> Vec<u8> {
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        for page in 1..=pages {
            let method = if page % 2 == 0 {
                CompressionMethod::Deflated
            } else {
                CompressionMethod::Stored
            };
            let options = SimpleFileOptions::default().compression_method(method);
            zip.start_file(format!("{page:03}.jpg"), options).unwrap();
            zip.write_all(&vec![page; 3000 + page as usize]).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    /// A file as a library the server protects stores it, and what decrypts it.
    fn encrypted(plain: &[u8]) -> (Vec<u8>, StoredFile) {
        let keys = FileKeys::generate(None).unwrap();
        let media = Subject::media("album");
        let stored = keys.encrypt(&media, plain).unwrap();
        let opened = StoredFile::of_bytes(&stored, &keys, &[media]).unwrap();
        (stored, opened)
    }

    /// The same, in the first version of the format.
    async fn encrypted_before(plain: &[u8]) -> (Vec<u8>, StoredFile) {
        let keys = FileKeys::parse("password").unwrap();
        let stored = first_version("password", plain).await;
        let opened = StoredFile::of_bytes(&stored, &keys, &[]).unwrap();
        (stored, opened)
    }

    /// A file in clear, in a library whose protection is being turned on.
    fn not_encrypted_yet(plain: &[u8]) -> (Vec<u8>, StoredFile) {
        let keys = FileKeys::turned_on().unwrap();
        let opened = StoredFile::of_bytes(plain, &keys, &[Subject::media("album")]).unwrap();
        (plain.to_vec(), opened)
    }

    /// A source answering byte ranges of the file it holds; counts its requests.
    struct RangeServer {
        url: String,
        file: Arc<Mutex<Vec<u8>>>,
        requests: Arc<AtomicUsize>,
    }

    impl RangeServer {
        async fn start(file: Vec<u8>) -> RangeServer {
            let file = Arc::new(Mutex::new(file));
            let requests = Arc::new(AtomicUsize::new(0));
            let (served, counted) = (file.clone(), requests.clone());
            let router = axum::Router::new().route(
                "/file",
                axum::routing::get(move |headers: HeaderMap| {
                    let (file, requests) = (served.clone(), counted.clone());
                    async move {
                        requests.fetch_add(1, Ordering::SeqCst);
                        let file = file.lock().unwrap().clone();
                        let range = headers[header::RANGE].to_str().unwrap();
                        let (start, end) = range
                            .strip_prefix("bytes=")
                            .and_then(|r| r.split_once('-'))
                            .unwrap();
                        let start: usize = start.parse().unwrap();
                        let end = end.parse::<usize>().unwrap().min(file.len() - 1);
                        (
                            StatusCode::PARTIAL_CONTENT,
                            [(
                                header::CONTENT_RANGE,
                                format!("bytes {start}-{end}/{}", file.len()),
                            )],
                            file[start..=end].to_vec(),
                        )
                            .into_response()
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/file", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, router).await });
            RangeServer {
                url,
                file,
                requests,
            }
        }

        fn request(&self) -> RsRequest {
            RsRequest {
                url: self.url.clone(),
                status: RsRequestStatus::FinalPublic,
                ..Default::default()
            }
        }

        fn requests(&self) -> usize {
            self.requests.swap(0, Ordering::SeqCst)
        }
    }

    #[tokio::test]
    async fn reads_a_page_of_a_plain_zip_by_ranges() {
        let zip = album(4);
        let size = zip.len() as u64;
        let server = RangeServer::start(zip).await;
        for page in 1..=4u8 {
            let (data, name) = extract_zip_page_from_request(
                &server.request(),
                page as usize,
                Some(size),
                None,
                "plain",
            )
            .await
            .unwrap();
            assert_eq!(data, vec![page; 3000 + page as usize]);
            assert_eq!(name.as_deref(), Some(format!("{page:03}.jpg").as_str()));
        }
    }

    #[tokio::test]
    async fn reads_a_page_of_an_encrypted_zip_decrypting_its_ranges_only() {
        let files = [
            ("second", encrypted(&album(6))),
            ("first", encrypted_before(&album(6)).await),
            ("in clear", not_encrypted_yet(&album(6))),
        ];
        for (version, (stored, opened)) in files {
            let server = RangeServer::start(stored).await;
            let request = server.request();
            let page = async |page: u8| {
                extract_zip_page_from_request(&request, page as usize, None, Some(&opened), version)
                    .await
                    .unwrap()
                    .0
            };
            assert_eq!(page(3).await, vec![3; 3003]);
            // The end of the ZIP, its directory, the page.
            assert_eq!(server.requests(), 3);

            // The next pages: the page list is kept, one request each.
            for number in [4u8, 6, 1] {
                assert_eq!(page(number).await, vec![number; 3000 + number as usize]);
                assert_eq!(server.requests(), 1, "page {number}");
            }
        }
    }

    /// A plugin source (pCloud...): its files are links, here to a [`RangeServer`].
    struct LinkSource {
        url: String,
    }

    #[async_trait]
    impl Source for LinkSource {
        async fn new(_: ServerLibrary, _: ModelController) -> RsResult<Self> {
            unreachable!()
        }
        async fn new_from_backup(_: Backup, _: ModelController) -> RsResult<Self> {
            unreachable!()
        }
        async fn init(&self) -> SourcesResult<()> {
            Ok(())
        }
        async fn exists(&self, _: &str) -> bool {
            true
        }
        async fn remove(&self, _: &str) -> RsResult<()> {
            unreachable!()
        }
        async fn fill_infos(&self, _: &str, _: &mut MediaForUpdate) -> RsResult<()> {
            Ok(())
        }
        fn local_path(&self, _: &str) -> Option<PathBuf> {
            None
        }
        async fn get_file(&self, _: &str, _: Option<RangeDefinition>) -> RsResult<SourceRead> {
            Ok(SourceRead::Request(RsRequest {
                url: self.url.clone(),
                status: RsRequestStatus::FinalPrivate,
                ..Default::default()
            }))
        }
        #[allow(clippy::type_complexity)]
        async fn writer(
            &self,
            _: &str,
            _: Option<u64>,
            _: Option<String>,
        ) -> RsResult<(
            Pin<Box<dyn Future<Output = RsResult<RsResult<String>>> + Send>>,
            Pin<Box<dyn AsyncWrite + Send>>,
        )> {
            unreachable!()
        }
        async fn writerseek(
            &self,
            _: &str,
        ) -> RsResult<(String, Pin<Box<dyn AsyncSeekableWrite + Send>>)> {
            unreachable!()
        }
        async fn clean(&self, _: Vec<String>) -> RsResult<Vec<(String, u64)>> {
            unreachable!()
        }
        async fn storage(&self) -> RsResult<Option<LibraryStorage>> {
            Ok(None)
        }
    }

    #[tokio::test]
    async fn a_page_of_a_guarded_plugin_link_is_read_by_ranges_under_the_guard() {
        let (stored, opened) = encrypted(&album(3));
        let server = RangeServer::start(stored).await;
        // As the model gives sources: guarded against a library's maintenance.
        let maintenance = Arc::new(tokio::sync::RwLock::new(()));
        let source = GuardedSource::new(
            Box::new(LinkSource {
                url: server.url.clone(),
            }),
            maintenance.clone().read_owned().await,
        );
        let read = source.get_file("album.zip", None).await.unwrap();
        assert!(matches!(read, SourceRead::Guarded(..)));
        let request = ranged_link(&read).expect("the link inside the guard");
        let (data, _) = extract_zip_page_from_request(&request, 2, None, Some(&opened), "guarded")
            .await
            .unwrap();
        assert_eq!(data, vec![2; 3002]);
        // The guard holds while the read and its source do.
        drop(source);
        assert!(maintenance.try_write().is_err());
        drop(read);
        assert!(maintenance.try_write().is_ok());
    }

    #[tokio::test]
    async fn a_kept_page_list_of_a_file_changed_since_is_read_again() {
        let (former, replaced) = (album(2), album(5));
        let size = Some(former.len() as u64);
        let server = RangeServer::start(former).await;
        let request = server.request();
        extract_zip_page_from_request(&request, 1, size, None, "changed")
            .await
            .unwrap();
        // Replaced by an album of other pages, under the same name.
        let size = Some(replaced.len() as u64);
        *server.file.lock().unwrap() = replaced;
        let (data, _) = extract_zip_page_from_request(&request, 5, size, None, "changed")
            .await
            .unwrap();
        assert_eq!(data, vec![5; 3005]);
    }

    #[test]
    fn finds_eocd_before_a_comment_that_contains_a_signature() {
        let mut bytes = vec![0x50, 0x4b, 0x05, 0x06];
        bytes.extend_from_slice(&[0; 16]);
        bytes.extend_from_slice(&4u16.to_le_bytes());
        bytes.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
        assert_eq!(locate_eocd(&bytes).unwrap(), 0);
    }

    #[test]
    fn parses_zip64_entry_values_in_spec_order() {
        let mut extra = vec![0x01, 0x00, 24, 0];
        extra.extend_from_slice(&7u64.to_le_bytes());
        extra.extend_from_slice(&5u64.to_le_bytes());
        extra.extend_from_slice(&3u64.to_le_bytes());
        assert_eq!(
            parse_zip64_values(&extra, u32::MAX, u32::MAX, u32::MAX).unwrap(),
            (7, 5, 3)
        );
    }
}
