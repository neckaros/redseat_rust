use std::path::PathBuf;

pub use redseat_gallery_dl::{CHECK_REQUIRED, GalleryDlError, GalleryDlResult, sites};

async fn local_dir() -> GalleryDlResult<PathBuf> {
    crate::server::get_server_local_path()
        .await
        .map_err(GalleryDlError::internal)
}

pub async fn initialize() -> GalleryDlResult<()> {
    let dir = local_dir().await?;
    redseat_gallery_dl::initialize(&dir).await
}

pub async fn load_saved_sites() {
    if let Ok(dir) = local_dir().await {
        redseat_gallery_dl::load_saved_sites(&dir).await;
    }
}

pub mod binary {
    use std::path::PathBuf;

    pub use redseat_gallery_dl::binary::{
        execution_guard, generation, supported, try_execution_guard,
    };
    use rs_plugin_common_interfaces::domain::server_tool::ServerToolError;

    use super::{GalleryDlResult, local_dir};

    pub async fn initialize() -> GalleryDlResult<()> {
        let dir = local_dir().await?;
        redseat_gallery_dl::binary::initialize(&dir).await
    }

    /// Updates gallery-dl whatever its age, as an admin asked.
    pub async fn update_now() -> Result<(), ServerToolError> {
        let dir = local_dir().await.map_err(|_| ServerToolError::Install)?;
        redseat_gallery_dl::binary::update_now(&dir).await
    }

    pub async fn path() -> GalleryDlResult<PathBuf> {
        let dir = local_dir().await?;
        redseat_gallery_dl::binary::binary_path(&dir).await
    }

    pub async fn load_saved_sites() {
        if let Ok(dir) = local_dir().await {
            redseat_gallery_dl::binary::load_saved_sites(&dir).await;
        }
    }

    pub async fn ensure_ready() -> GalleryDlResult<PathBuf> {
        let dir = local_dir().await?;
        redseat_gallery_dl::binary::ensure_ready(&dir).await
    }

    pub async fn ensure_binary() -> GalleryDlResult<PathBuf> {
        let dir = local_dir().await?;
        redseat_gallery_dl::binary::ensure_binary(&dir).await
    }

    pub async fn ready_now() -> GalleryDlResult<PathBuf> {
        let dir = local_dir().await?;
        redseat_gallery_dl::binary::ready_now(&dir).await
    }
}

pub mod credentials {
    use rs_plugin_common_interfaces::{
        PluginCredential,
        domain::{blocker::SiteSession, gallery_dl::GalleryDlSite},
    };

    pub use redseat_gallery_dl::credentials::{
        netscape_cookies, with_session_cookies, write_private,
    };

    use super::{GalleryDlResult, local_dir};

    pub async fn credential_options(
        site: &GalleryDlSite,
        credential: Option<&PluginCredential>,
        file_id: &str,
        session: Option<&SiteSession>,
    ) -> GalleryDlResult<Vec<(String, String)>> {
        let dir = local_dir().await?;
        redseat_gallery_dl::credentials::credential_options(
            &dir, site, credential, file_id, session,
        )
        .await
    }

    pub async fn remove_cookies(credential_id: &str) -> GalleryDlResult<()> {
        let dir = local_dir().await?;
        redseat_gallery_dl::credentials::remove_cookies(&dir, credential_id).await
    }

    pub async fn remove_domain_cookies(domain: &str) -> GalleryDlResult<()> {
        let dir = local_dir().await?;
        redseat_gallery_dl::credentials::remove_domain_cookies(&dir, domain).await
    }
}

pub mod matcher {
    use rs_plugin_common_interfaces::{domain::gallery_dl::GalleryDlSite, url::RsLink};

    pub use redseat_gallery_dl::matcher::{Extractor, shutdown, stop};

    use super::{GalleryDlResult, local_dir};

    pub async fn site_of(url: &str) -> Option<GalleryDlSite> {
        let dir = local_dir().await.ok()?;
        redseat_gallery_dl::matcher::site_of(&dir, url).await
    }

    pub async fn site_reads(site: &GalleryDlSite, url: &str) -> bool {
        let Ok(dir) = local_dir().await else {
            return false;
        };
        redseat_gallery_dl::matcher::site_reads(&dir, site, url).await
    }

    pub async fn account_link(url: &str) -> GalleryDlResult<Option<RsLink>> {
        let dir = local_dir().await?;
        redseat_gallery_dl::matcher::account_link(&dir, url).await
    }

    pub async fn category(url: &str) -> Option<String> {
        let dir = local_dir().await.ok()?;
        redseat_gallery_dl::matcher::category(&dir, url).await
    }

    pub async fn try_extractor(url: &str) -> GalleryDlResult<Option<Extractor>> {
        let dir = local_dir().await?;
        redseat_gallery_dl::matcher::try_extractor(&dir, url).await
    }
}

pub mod run {
    pub use redseat_gallery_dl::run::{
        GalleryDlFile, GalleryDlOutput, GalleryDlPost, GalleryDlRun, MessageReader, RUN_TIMEOUT,
        SiteTurn, ends_reads, error_code, is_rate_limit_wait, site_turn,
    };

    use super::{GalleryDlResult, local_dir};

    pub async fn run(turn: &SiteTurn, run: &GalleryDlRun) -> GalleryDlResult<GalleryDlOutput> {
        let dir = local_dir().await?;
        redseat_gallery_dl::run::run(&dir, turn, run).await
    }
}
