//! A storage that isn't on this machine, as the one of a plugin. For tests only.

use std::{path::PathBuf, pin::Pin};

use axum::async_trait;
use tokio::io::AsyncWrite;

use super::{
    AsyncSeekableWrite, BoxedStringFuture, Source, SourceRead, SourcesResult,
    path_provider::PathProvider,
};
use crate::{
    domain::{
        backup::Backup,
        library::{LibraryStorage, ServerLibrary},
        media::MediaForUpdate,
    },
    error::RsResult,
    model::ModelController,
    routes::mw_range::RangeDefinition,
};

/// Keeps its files in the library's `root`, and never says where they are.
pub struct TestRemote {
    files: PathProvider,
    root: PathBuf,
}

impl TestRemote {
    pub const NAME: &str = "TestRemote";
    /// With this file in its root, the storage cuts what is uploaded, and says it is done.
    pub const CUTS: &str = "cuts-uploads";
}

#[async_trait]
impl Source for TestRemote {
    async fn new(library: ServerLibrary, mc: ModelController) -> RsResult<Self> {
        Ok(Self {
            root: PathBuf::from(library.root.clone().unwrap_or_default()),
            files: PathProvider::new(library, mc).await?,
        })
    }

    async fn new_from_backup(_: Backup, _: ModelController) -> RsResult<Self> {
        unreachable!()
    }

    async fn init(&self) -> SourcesResult<()> {
        Ok(())
    }

    async fn exists(&self, name: &str) -> bool {
        self.files.exists(name).await
    }

    async fn remove(&self, name: &str) -> RsResult<()> {
        self.files.remove(name).await
    }

    async fn fill_infos(&self, _: &str, _: &mut MediaForUpdate) -> RsResult<()> {
        Ok(())
    }

    fn local_path(&self, _: &str) -> Option<PathBuf> {
        None
    }

    async fn get_file(&self, source: &str, range: Option<RangeDefinition>) -> RsResult<SourceRead> {
        self.files.get_file(source, range).await
    }

    async fn writer(
        &self,
        name: &str,
        length: Option<u64>,
        mime: Option<String>,
    ) -> RsResult<(BoxedStringFuture, Pin<Box<dyn AsyncWrite + Send>>)> {
        let (written, file) = self.files.writer(name, length, mime).await?;
        let root = self.root.clone();
        let written: BoxedStringFuture = Box::pin(async move {
            let source = written.await?;
            if let (Ok(source), true) = (&source, root.join(Self::CUTS).exists()) {
                let file = std::fs::File::options()
                    .write(true)
                    .open(root.join(source))?;
                file.set_len(file.metadata()?.len() - 1)?;
            }
            Ok(source)
        });
        Ok((written, file))
    }

    async fn writerseek(
        &self,
        name: &str,
    ) -> RsResult<(String, Pin<Box<dyn AsyncSeekableWrite + Send>>)> {
        self.files.writerseek(name).await
    }

    async fn clean(&self, _: Vec<String>) -> RsResult<Vec<(String, u64)>> {
        unreachable!()
    }

    async fn storage(&self) -> RsResult<Option<LibraryStorage>> {
        Ok(None)
    }
}
