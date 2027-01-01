//! Size and hash (`size`, `md5`) of the files of a library: always those of the file itself,
//! never of what a password-encrypted library stores, whose hash changes at each write.

use std::{
    pin::Pin,
    task::{Context, Poll, ready},
};

use rs_plugin_common_interfaces::domain::media::MediaForUpdate;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWrite};

use crate::{
    error::RsResult,
    plugins::sources::Source,
    tools::{
        encryption::{CTR_NONCE_SIZE, CtrDecryptReader},
        file_tools::get_mime_from_filename,
    },
};

/// Writes a file, hashing what goes through. Put it around the encryption, so it sees the
/// plain bytes: the hash costs no second read, and a plugin's storage no download.
pub struct HashingWriter<W> {
    writer: W,
    hasher: Sha256,
    size: u64,
}

/// What a [`HashingWriter`] wrote.
pub struct WrittenFile {
    size: u64,
    hash: String,
}

impl WrittenFile {
    /// Over the infos its storage gave, if any: those of an encrypted file aren't the file's.
    fn fill(self, encrypted: bool, infos: &mut MediaForUpdate) {
        infos.size = Some(self.size);
        if encrypted || infos.md5.is_none() {
            infos.md5 = Some(self.hash);
        }
    }
}

impl<W> HashingWriter<W> {
    pub fn new(writer: W) -> Self {
        Self {
            writer,
            hasher: Sha256::new(),
            size: 0,
        }
    }

    /// Drops the writer, which was shut down before: what it wrote.
    pub fn written(self) -> WrittenFile {
        WrittenFile {
            size: self.size,
            hash: format!("{:x}", self.hasher.finalize()),
        }
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for HashingWriter<W> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        let written = ready!(Pin::new(&mut this.writer).poll_write(cx, buf))?;
        this.hasher.update(&buf[..written]);
        this.size += written as u64;
        Poll::Ready(Ok(written))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().writer).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().writer).poll_shutdown(cx)
    }
}

/// Fills the infos of a file just written. A hash sent with it is never kept: it says nothing
/// of what was received. A plugin's storage keeps its own hash for a file stored as it is, so
/// the medias already there are still recognized.
pub async fn fill_written_infos(
    storage: &dyn Source,
    source: &str,
    encrypted: bool,
    written: WrittenFile,
    infos: &mut MediaForUpdate,
) -> RsResult<()> {
    infos.md5 = None;
    let filled = if storage.local_path(source).is_some() {
        infos.mimetype = get_mime_from_filename(source).or(infos.mimetype.take());
        Ok(())
    } else {
        storage.fill_infos(source, infos).await
    };
    written.fill(encrypted, infos);
    filled
}

/// Reads the infos of a file already in the library. In a password-encrypted one (`key`), a
/// file on disk is decrypted; one of a plugin's storage isn't downloaded, its hash left unset.
pub async fn fill_stored_infos(
    storage: &dyn Source,
    source: &str,
    key: Option<&[u8; 32]>,
    infos: &mut MediaForUpdate,
) -> RsResult<()> {
    let Some(key) = key else {
        return storage.fill_infos(source, infos).await;
    };
    let Some(path) = storage.local_path(source) else {
        storage.fill_infos(source, infos).await?;
        infos.md5 = None;
        infos.size = infos.size.map(|size| size.saturating_sub(CTR_NONCE_SIZE));
        return Ok(());
    };
    let file = tokio::fs::File::open(&path).await?;
    let mut plain = CtrDecryptReader::new(file, key);
    let mut hashed = HashingWriter::new(tokio::io::sink());
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let read = plain.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        tokio::io::AsyncWriteExt::write_all(&mut hashed, &buffer[..read]).await?;
    }
    fill_written_infos(storage, source, true, hashed.written(), infos).await
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncWriteExt;

    use super::*;
    use crate::{
        plugins::sources::path_provider::PathProvider, tools::encryption::CtrEncryptWriter,
    };

    /// The same file twice has the same hash, though encrypted differently each time, when it
    /// is written and when it is read again.
    #[tokio::test]
    async fn an_encrypted_file_keeps_the_size_and_hash_of_the_plain_one() {
        let root = tempfile::tempdir().unwrap();
        let storage = PathProvider::new_for_local(root.path().to_path_buf());
        let key = [7u8; 32];
        let plain = b"the same photo".repeat(200_000);
        let hash = format!("{:x}", Sha256::digest(&plain));
        for name in ["first", "second"] {
            let (source, file) = storage.writer(name, None, None).await.unwrap();
            let mut file = HashingWriter::new(CtrEncryptWriter::new(file, &key).unwrap());
            file.write_all(&plain).await.unwrap();
            file.shutdown().await.unwrap();
            let source = source.await.unwrap().unwrap();

            let mut infos = MediaForUpdate {
                md5: Some("what the sender says".to_string()),
                ..Default::default()
            };
            fill_written_infos(&storage, &source, true, file.written(), &mut infos)
                .await
                .unwrap();
            assert_eq!(infos.size, Some(plain.len() as u64));
            assert_eq!(infos.md5.as_deref(), Some(hash.as_str()));

            let mut infos = MediaForUpdate::default();
            fill_stored_infos(&storage, &source, Some(&key), &mut infos)
                .await
                .unwrap();
            assert_eq!(infos.size, Some(plain.len() as u64));
            assert_eq!(infos.md5.as_deref(), Some(hash.as_str()));
        }
    }

    /// A plugin's storage may hash its files or not: a media always gets a hash, and never the
    /// one of an encrypted file.
    #[test]
    fn a_media_always_has_a_hash_and_never_the_encrypted_one() {
        for (encrypted, stored, kept) in [
            (false, Some("stored"), "stored"),
            (false, None, "written"),
            (true, Some("stored"), "written"),
            (true, None, "written"),
        ] {
            let mut infos = MediaForUpdate {
                md5: stored.map(str::to_string),
                size: Some(7 + CTR_NONCE_SIZE),
                ..Default::default()
            };
            let written = WrittenFile {
                size: 7,
                hash: "written".to_string(),
            };
            written.fill(encrypted, &mut infos);
            assert_eq!(infos.md5.as_deref(), Some(kept), "{encrypted} {stored:?}");
            assert_eq!(infos.size, Some(7));
        }
    }

    /// Without encryption, the hash taken while writing is the one read from the disk before.
    #[tokio::test]
    async fn a_file_stored_as_it_is_keeps_its_hash_and_type() {
        let root = tempfile::tempdir().unwrap();
        let storage = PathProvider::new_for_local(root.path().to_path_buf());
        let (source, file) = storage.writer("photo.jpg", None, None).await.unwrap();
        let mut file = HashingWriter::new(file);
        file.write_all(b"a photo").await.unwrap();
        file.shutdown().await.unwrap();
        let source = source.await.unwrap().unwrap();

        let (mut written, mut read) = (MediaForUpdate::default(), MediaForUpdate::default());
        fill_written_infos(&storage, &source, false, file.written(), &mut written)
            .await
            .unwrap();
        fill_stored_infos(&storage, &source, None, &mut read)
            .await
            .unwrap();
        assert_eq!(written.size, Some(7));
        assert_eq!(written.size, read.size);
        assert_eq!(written.md5, read.md5);
        assert_eq!(written.mimetype.as_deref(), Some("image/jpeg"));
        assert_eq!(written.mimetype, read.mimetype);
    }
}
