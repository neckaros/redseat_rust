use std::{
    future::Future,
    io,
    path::PathBuf,
    pin::Pin,
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use axum::async_trait;
use bytes::Bytes;
use chrono::{Datelike, Utc};
use futures::{AsyncReadExt, Stream, TryFutureExt, TryStreamExt, ready};
use nanoid::nanoid;
use rs_plugin_common_interfaces::{
    provider::{RsProviderAddRequest, RsProviderEntryType, RsProviderPath},
    request::RsRequest,
};
use tokio::{
    fs::{File, create_dir_all},
    io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, BufWriter, DuplexStream, ReadBuf},
    sync::watch,
};
use tokio_stream::StreamExt;
use tokio_util::io::ReaderStream;

use crate::{
    Error,
    domain::{
        backup::Backup,
        library::{LibraryStorage, ServerLibrary},
        media::MediaForUpdate,
        plugin::PluginWithCredential,
    },
    error::{RsError, RsResult},
    model::{ModelController, users::ConnectedUser},
    plugins::{
        PluginManager,
        sources::{
            RsRequestHeader, TRANSFER_IDLE_TIMEOUT, path_provider::PathProvider,
            streaming_http_client,
        },
    },
    routes::mw_range::RangeDefinition,
    server::get_server_file_path_array,
};

use super::{
    AsyncReadPinBox, AsyncSeekableWrite, BoxedStringFuture, FileStreamResult, Source, SourceRead,
    error::{SourcesError, SourcesResult},
    is_missing_file_error, local_provider,
};

fn stream_with_idle_timeout<R>(mut stream: ReaderStream<R>) -> impl Stream<Item = io::Result<Bytes>>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    async_stream::stream! {
        loop {
            match tokio::time::timeout(TRANSFER_IDLE_TIMEOUT, stream.next()).await {
                Ok(Some(chunk)) => yield chunk,
                Ok(None) => break,
                Err(_) => {
                    yield Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "provider transfer made no progress before the idle timeout",
                    ));
                    break;
                }
            }
        }
    }
}

/// The writer of a plugin upload. Only a writer shut down marks the file complete: a
/// write stopped early (an error, a client gone) ends the reader too, and what came so
/// far must never be uploaded as the whole file.
struct UploadWriter {
    inner: DuplexStream,
    finished: Arc<AtomicBool>,
}

impl AsyncWrite for UploadWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        this.finished.store(true, Ordering::SeqCst);
        Pin::new(&mut this.inner).poll_shutdown(cx)
    }
}

/// `stream`, failing at its end unless its [`UploadWriter`] was shut down.
fn until_finished<S>(stream: S, finished: Arc<AtomicBool>) -> impl Stream<Item = io::Result<Bytes>>
where
    S: Stream<Item = io::Result<Bytes>> + Send + 'static,
{
    async_stream::stream! {
        tokio::pin!(stream);
        let mut failed = false;
        while let Some(chunk) = stream.next().await {
            failed |= chunk.is_err();
            yield chunk;
        }
        // A stream that failed already said why.
        if !failed && !finished.load(Ordering::SeqCst) {
            yield Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the upload stopped before the end of the file",
            ));
        }
    }
}

async fn wait_for_upload_with_idle_timeout<F, T>(
    upload: F,
    mut progress: watch::Receiver<()>,
    idle_timeout: Duration,
) -> RsResult<T>
where
    F: Future<Output = RsResult<T>>,
{
    tokio::pin!(upload);

    loop {
        tokio::select! {
            result = &mut upload => return result,
            progress_result = tokio::time::timeout(idle_timeout, progress.changed()) => {
                match progress_result {
                    Ok(Ok(())) => {}
                    // The request body finished. Reqwest's read timeout now protects the
                    // response wait, so the upload-progress watchdog is no longer needed.
                    Ok(Err(_)) => return upload.await,
                    Err(_) => {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "provider upload made no progress before the idle timeout",
                        ).into());
                    }
                }
            }
        }
    }
}

async fn send_upload_with_idle_timeout(
    request: reqwest::RequestBuilder,
    progress: watch::Receiver<()>,
) -> RsResult<reqwest::Response> {
    wait_for_upload_with_idle_timeout(
        async move { Ok(request.send().await?) },
        progress,
        TRANSFER_IDLE_TIMEOUT,
    )
    .await
}

/// The plugin and credential configured for a library or backup; `owner` names it in errors.
async fn plugin_with_credential(
    controller: &ModelController,
    plugin_id: Option<String>,
    credential_id: Option<String>,
    owner: &str,
) -> RsResult<PluginWithCredential> {
    let plugin_id =
        plugin_id.ok_or_else(|| SourcesError::Other(format!("{owner} has no plugin")))?;
    let plugin = controller
        .get_plugin(plugin_id.clone(), &ConnectedUser::ServerAdmin)
        .await
        .map_err(|error| {
            SourcesError::Other(format!(
                "{owner}: unable to get plugin {plugin_id}: {error}"
            ))
        })?;
    let credential = match credential_id {
        Some(credential_id) => controller
            .get_credential(credential_id.clone(), &ConnectedUser::ServerAdmin)
            .await
            .map_err(|error| {
                SourcesError::Other(format!(
                    "{owner}: unable to get credential {credential_id}: {error}"
                ))
            })?,
        None => None,
    };
    Ok(PluginWithCredential { plugin, credential })
}

/// Sends `body` (`length` bytes) to the storage as the plugin's upload request asks, and
/// returns the source of the stored file.
async fn upload_to_provider<S>(
    plugin_manager: &PluginManager,
    plugin: &PluginWithCredential,
    request: &RsRequest,
    body: S,
    length: u64,
    mime: &str,
) -> RsResult<String>
where
    S: Stream<Item = io::Result<Bytes>> + Send + 'static,
{
    let (progress_tx, progress_rx) = watch::channel(());
    let body = reqwest::Body::wrap_stream(async_stream::stream! {
        tokio::pin!(body);
        while let Some(chunk) = body.next().await {
            if chunk.is_ok() {
                progress_tx.send_replace(());
            }
            yield chunk;
        }
    });
    let upload = streaming_http_client()?
        .post(request.url.clone())
        .add_request_headers(request, &None)?
        .header("Content-Length", length)
        .header("Content-Type", mime)
        .body(body);
    let response = send_upload_with_idle_timeout(upload, progress_rx).await?;
    let text = response.text().await?;
    let entry = plugin_manager
        .provider_upload_parse_response(text, plugin)
        .await?;
    Ok(entry.source)
}

struct StagedUploadCleanup(PathBuf);

impl Drop for StagedUploadCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub struct PluginProvider {
    id: String,
    plugin: PluginWithCredential,
    plugin_manager: Arc<PluginManager>,
    root: String,
    data_path: Option<String>,
}

#[async_trait]
impl Source for PluginProvider {
    async fn new(library: ServerLibrary, controller: ModelController) -> RsResult<Self> {
        let owner = format!("library {} ({})", library.name, library.id);
        let plugin = plugin_with_credential(
            &controller,
            library.plugin.clone(),
            library.credentials.clone(),
            &owner,
        )
        .await?;
        Ok(Self {
            id: library.id.clone(),
            root: library.root.clone().unwrap_or("/".to_string()),
            data_path: library.settings.data_path.clone(),
            plugin,
            plugin_manager: controller.plugin_manager.clone(),
        })
    }

    async fn new_from_backup(backup: Backup, controller: ModelController) -> RsResult<Self> {
        let owner = format!("backup {} ({})", backup.name, backup.id);
        let plugin = plugin_with_credential(
            &controller,
            backup.plugin.clone(),
            backup.credentials.clone(),
            &owner,
        )
        .await?;
        Ok(PluginProvider {
            id: backup.id.clone(),
            root: backup.path,
            data_path: None,
            plugin,
            plugin_manager: controller.plugin_manager.clone(),
        })
    }

    async fn init(&self) -> SourcesResult<()> {
        let local = local_provider(
            &self.id,
            "PluginProvider",
            &Some(self.root.clone()),
            &self.data_path,
        )
        .await
        .map_err(|_| SourcesError::Other("Unable to init library".to_string()))?;

        local.init().await?;
        Ok(())
    }

    async fn exists(&self, source: &str) -> bool {
        self.plugin_manager
            .provider_info_file(
                RsProviderPath {
                    root: Some(self.root.clone()),
                    source: source.to_string(),
                },
                &self.plugin,
            )
            .await
            .is_ok()
    }

    async fn has(&self, source: &str) -> RsResult<bool> {
        let path = RsProviderPath {
            root: Some(self.root.clone()),
            source: source.to_string(),
        };
        match (self.plugin_manager)
            .provider_info_file(path, &self.plugin)
            .await
        {
            Ok(_) => Ok(true),
            Err(error) if is_missing_file_error(&error) => Ok(false),
            Err(error) => Err(error),
        }
    }

    async fn list(&self) -> RsResult<Vec<String>> {
        let entries = (self.plugin_manager)
            .provider_list(&self.root, &self.plugin)
            .await?;
        Ok((entries.into_iter())
            .filter(|entry| entry.kind != RsProviderEntryType::Directory)
            .map(|entry| entry.source)
            .collect())
    }

    async fn remove(&self, source: &str) -> RsResult<()> {
        self.plugin_manager
            .provider_remove_file(
                RsProviderPath {
                    root: Some(self.root.clone()),
                    source: source.to_string(),
                },
                &self.plugin,
            )
            .await
    }

    fn local_path(&self, _source: &str) -> Option<PathBuf> {
        None
    }

    async fn fill_infos(&self, source: &str, infos: &mut MediaForUpdate) -> RsResult<()> {
        let entry = self
            .plugin_manager
            .provider_info_file(
                RsProviderPath {
                    root: Some(self.root.clone()),
                    source: source.to_string(),
                },
                &self.plugin,
            )
            .await?;
        if let Some(size) = entry.size {
            infos.size = Some(size);
        }
        if let Some(hash) = entry.hash {
            infos.md5 = Some(hash);
        }

        if let Some(mime) = entry.mimetype {
            infos.mimetype = Some(mime);
        }
        if let Some(created) = entry.created {
            infos.created = Some(created);
        }
        if let Some(modified) = entry.modified {
            infos.modified = Some(modified);
        }
        Ok(())
    }
    async fn get_file(
        &self,
        source: &str,
        _range: Option<RangeDefinition>,
    ) -> RsResult<SourceRead> {
        //println!("root: {}, source: {}", self.root, source);
        let request = self
            .plugin_manager
            .provider_get_file(
                RsProviderPath {
                    root: Some(self.root.clone()),
                    source: source.to_string(),
                },
                &self.plugin,
            )
            .await?;
        Ok(SourceRead::Request(request))
    }

    async fn writerseek(
        &self,
        name: &str,
    ) -> RsResult<(String, Pin<Box<dyn AsyncSeekableWrite + Send>>)> {
        Err(crate::Error::NotImplemented(
            "Writerseek not implemented for plugin provider".to_string(),
        ))
    }

    async fn writer(
        &self,
        name: &str,
        length: Option<u64>,
        mime: Option<String>,
    ) -> RsResult<(BoxedStringFuture, Pin<Box<dyn AsyncWrite + Send>>)> {
        let (asyncwriter, asyncreader) = tokio::io::duplex(256 * 1024);
        let streamreader = tokio_util::io::ReaderStream::new(asyncreader);
        let finished = Arc::new(AtomicBool::new(false));
        let asyncwriter = UploadWriter {
            inner: asyncwriter,
            finished: finished.clone(),
        };

        let request = self
            .plugin_manager
            .provider_upload_file_request(
                RsProviderAddRequest {
                    root: self.root.clone(),
                    name: name.to_string(),
                    overwrite: false,
                },
                &self.plugin,
            )
            .await?
            .request;

        let mime = mime.unwrap_or("application/octet-stream".to_string());
        let plugin = self.plugin.clone();
        let local = local_provider(
            &self.id,
            "PluginProvider",
            &Some(self.root.clone()),
            &self.data_path,
        )
        .await?;
        let filename = name.to_string();
        let plugin_manager = self.plugin_manager.clone();
        let source = tokio::spawn(async move {
            if let Some(length) = length {
                let body = until_finished(stream_with_idle_timeout(streamreader), finished);
                return upload_to_provider(&plugin_manager, &plugin, &request, body, length, &mime)
                    .await;
            }
            // The upload needs the size: stage the file locally first.
            let dest_source = format!(".cache/{}-{}", nanoid!(), filename);
            let dest = local.get_full_path(&dest_source);
            let _cleanup = StagedUploadCleanup(dest.clone());
            PathProvider::ensure_filepath(&dest).await?;

            let mut writer = BufWriter::new(File::create(&dest).await?);
            let streamreader = until_finished(stream_with_idle_timeout(streamreader), finished);
            tokio::pin!(streamreader);
            while let Some(chunk) = streamreader.next().await {
                writer.write_all(&chunk?).await?;
            }
            writer.flush().await?;
            writer.shutdown().await?;

            let file = File::open(&dest).await?;
            let file_size = file.metadata().await?.len();
            let body = stream_with_idle_timeout(ReaderStream::new(file));
            upload_to_provider(&plugin_manager, &plugin, &request, body, file_size, &mime).await
        })
        .map_err(|error| Error::Error(format!("Plugin upload stopped unexpectedly: {error}")));

        Ok((Box::pin(source), Box::pin(asyncwriter)))
    }

    async fn clean(&self, sources: Vec<String>) -> RsResult<Vec<(String, u64)>> {
        Ok(vec![])
    }

    async fn storage(&self) -> RsResult<Option<LibraryStorage>> {
        self.plugin_manager
            .provider_storage(
                RsProviderPath {
                    root: Some(self.root.clone()),
                    source: String::new(),
                },
                &self.plugin,
            )
            .await
    }
}

struct RsReaderStream<'a, R: AsyncRead + Unpin> {
    reader: &'a mut R,
    buf: Vec<u8>,
}

impl<'a, R: AsyncRead + Unpin> RsReaderStream<'a, R> {
    fn new(reader: &'a mut R) -> Self {
        RsReaderStream {
            reader,
            buf: vec![0; 4096], // Adjust the buffer size as needed
        }
    }
}

impl<'a, R: AsyncRead + Unpin> Stream for RsReaderStream<'a, R> {
    type Item = io::Result<Vec<u8>>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let self_mut = Pin::into_inner(self);
        let mut buf = ReadBuf::new(&mut self_mut.buf);

        match ready!(Pin::new(&mut self_mut.reader).poll_read(cx, &mut buf)) {
            Ok(()) => {
                let n = buf.filled().len();
                if n == 0 {
                    Poll::Ready(None) // EOF
                } else {
                    Poll::Ready(Some(Ok(buf.filled().to_vec())))
                }
            }
            Err(e) => Poll::Ready(Some(Err(e))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        StagedUploadCleanup, UploadWriter, until_finished, wait_for_upload_with_idle_timeout,
    };
    use crate::Error;
    use std::sync::{Arc, atomic::AtomicBool};
    use std::time::Duration;
    use tokio::io::AsyncWriteExt;
    use tokio::sync::watch;
    use tokio_stream::StreamExt;

    /// What the upload's stream gives when the writer is shut down or only dropped.
    async fn upload_stream(shut_down: bool) -> Vec<std::io::Result<bytes::Bytes>> {
        let (writer, reader) = tokio::io::duplex(64);
        let finished = Arc::new(AtomicBool::new(false));
        let mut writer = UploadWriter {
            inner: writer,
            finished: finished.clone(),
        };
        let stream = until_finished(tokio_util::io::ReaderStream::new(reader), finished);
        writer.write_all(b"part").await.unwrap();
        if shut_down {
            writer.shutdown().await.unwrap();
        }
        drop(writer);
        stream.collect().await
    }

    #[tokio::test]
    async fn only_a_writer_shut_down_finishes_an_upload() {
        let finished = upload_stream(true).await;
        assert!(finished.iter().all(|chunk| chunk.is_ok()));

        // A write stopped early ends the stream too: the upload fails instead.
        let stopped = upload_stream(false).await;
        assert!(stopped.first().is_some_and(|chunk| chunk.is_ok()));
        assert_eq!(
            stopped.last().unwrap().as_ref().unwrap_err().kind(),
            std::io::ErrorKind::UnexpectedEof
        );
    }

    #[test]
    fn staged_upload_cleanup_removes_partial_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("partial-upload");
        std::fs::write(&path, b"partial").unwrap();

        drop(StagedUploadCleanup(path.clone()));

        assert!(!path.exists());
    }

    #[tokio::test]
    async fn upload_watchdog_times_out_while_body_is_backpressured() {
        let (_progress_tx, progress_rx) = watch::channel(());
        let upload = std::future::pending::<crate::error::RsResult<()>>();

        let error =
            wait_for_upload_with_idle_timeout(upload, progress_rx, Duration::from_millis(10))
                .await
                .unwrap_err();

        assert!(matches!(
            error,
            Error::Io(ref error) if error.kind() == std::io::ErrorKind::TimedOut
        ));
    }
}
