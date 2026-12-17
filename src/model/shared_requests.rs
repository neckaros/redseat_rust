//! Processed requests shared for a player: a user's client sends the request it
//! processed (`POST /libraries/:id/plugins/requests/sharetoken`), the server keeps it
//! here and signs a share token naming it (`ClaimsLocalType::SharedRequest`, bound to
//! the library); `GET /libraries/:id/plugins/requests/shared/stream?sharetoken=` reads
//! that request as it is (url, headers, cookies, manifest), no plugin run again.
//!
//! A client's request is untrusted: only a processed one (`finalPrivate`,
//! `finalPublic`) whose link, and its manifest's fallback, are `http(s)` and whose
//! manifest yt-dlp may read (`check_manifest`: its size, its links) is kept
//! ([`check_shareable`]); yt-dlp's own rules (http(s) links only, a manifest's data as
//! a `data:` URL) apply when it is read. In memory, as long as its token is valid, at
//! most [`CAPACITY`] requests (the least recently read goes first): a restart forgets
//! them, their tokens then answer 404.

use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

use nanoid::nanoid;
use rs_plugin_common_interfaces::request::{RsRequest, RsRequestStatus};

use crate::tools::video_tools::ytdl::{check_manifest, is_http_link};

use super::error::{Error, Result};

/// At most this many requests kept.
pub const CAPACITY: usize = 256;

/// The requests shared by the server.
pub static SHARED_REQUESTS: LazyLock<SharedRequests> =
    LazyLock::new(|| SharedRequests::new(CAPACITY));

struct SharedRequest {
    library: String,
    request: RsRequest,
    expires: Instant,
    /// When it was last read (or kept): the least recently read goes first.
    used: Instant,
}

pub struct SharedRequests {
    capacity: usize,
    entries: Mutex<HashMap<String, SharedRequest>>,
}

/// Whether a client's request may be shared: processed (`finalPrivate`,
/// `finalPublic`: no plugin runs when it is read), its link and its manifest's fallback
/// `http(s)` (never a `file:` URL or a server path), its manifest one yt-dlp reads
/// (`check_manifest`).
pub fn check_shareable(request: &RsRequest) -> Result<()> {
    if !matches!(
        request.status,
        RsRequestStatus::FinalPrivate | RsRequestStatus::FinalPublic
    ) {
        return Err(Error::RequestNotShareable(format!(
            "Only a processed request can be shared, not a {:?} one",
            request.status
        )));
    }
    let fallback = request
        .manifest
        .as_ref()
        .and_then(|manifest| manifest.fallback.as_deref());
    for link in std::iter::once(request.url.as_str()).chain(fallback) {
        if !is_http_link(link) {
            return Err(Error::RequestNotShareable(format!(
                "Only http(s) links can be shared, not {link}"
            )));
        }
    }
    if let Some(manifest) = &request.manifest {
        check_manifest(manifest).map_err(|reason| {
            Error::RequestNotShareable(format!(
                "Only a readable manifest can be shared, not {reason}"
            ))
        })?;
    }
    Ok(())
}

impl SharedRequests {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: Default::default(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, SharedRequest>> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Keeps the request of the library for `valid`: its id, for its token.
    pub fn insert(&self, library: &str, request: RsRequest, valid: Duration) -> String {
        let id = nanoid!();
        let now = Instant::now();
        let mut entries = self.lock();
        entries.retain(|_, entry| entry.expires > now);
        while entries.len() >= self.capacity {
            let first = entries
                .iter()
                .min_by_key(|(_, entry)| entry.used)
                .map(|(id, _)| id.clone());
            let Some(first) = first else {
                break;
            };
            entries.remove(&first);
        }
        entries.insert(
            id.clone(),
            SharedRequest {
                library: library.to_string(),
                request,
                expires: now + valid,
                used: now,
            },
        );
        id
    }

    /// The request `id` of the library while it is valid, marked as read.
    fn read<R>(&self, library: &str, id: &str, read: impl FnOnce(&RsRequest) -> R) -> Option<R> {
        let now = Instant::now();
        let mut entries = self.lock();
        let entry = entries
            .get_mut(id)
            .filter(|entry| entry.library == library && entry.expires > now)?;
        entry.used = now;
        Some(read(&entry.request))
    }

    /// Whether `request` is the request `id` of the library, valid.
    pub fn is(&self, library: &str, id: &str, request: &RsRequest) -> bool {
        self.read(library, id, |kept| kept == request)
            .unwrap_or(false)
    }

    /// The request `id` of the library, while it is valid.
    pub fn get(&self, library: &str, id: &str) -> Option<RsRequest> {
        self.read(library, id, RsRequest::clone)
    }
}

#[cfg(test)]
mod tests {
    use rs_plugin_common_interfaces::request::{RsManifestKind, RsRequestManifest};

    use super::*;

    fn processed(url: &str) -> RsRequest {
        RsRequest {
            url: url.into(),
            status: RsRequestStatus::FinalPrivate,
            headers: Some(vec![("User-Agent".into(), "Mozilla/5.0".into())]),
            manifest: Some(RsRequestManifest {
                kind: RsManifestKind::Dash,
                data: Some("<MPD/>".into()),
                fallback: Some("https://cdn.site.example/720.mp4".into()),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn only_a_processed_http_request_is_shared() {
        assert!(check_shareable(&processed("https://www.site.example/p/abc/1.mp4")).is_ok());
        let unprocessed = RsRequest {
            status: RsRequestStatus::Unprocessed,
            ..processed("https://www.site.example/p/abc/")
        };
        assert!(check_shareable(&unprocessed).is_err());
        for link in [
            "file:///etc/passwd",
            "C:/Users/a/video.mp4",
            "/data/video.mp4",
        ] {
            assert!(check_shareable(&processed(link)).is_err(), "{link}");
            let mut request = processed("https://www.site.example/p/abc/1.mp4");
            request.manifest.as_mut().unwrap().fallback = Some(link.into());
            assert!(check_shareable(&request).is_err(), "{link}");
        }
    }

    #[test]
    fn a_shared_request_is_read_only_in_its_library_while_valid() {
        let shared = SharedRequests::new(8);
        let request = processed("https://www.site.example/p/abc/1.mp4");
        let id = shared.insert("lib", request.clone(), Duration::from_secs(60));
        // The whole request, its manifest and headers with it.
        assert_eq!(shared.get("lib", &id), Some(request.clone()));
        assert!(shared.is("lib", &id, &request));
        // Its token reads nothing else.
        assert!(!shared.is("lib", &id, &processed("https://other.example/1.mp4")));
        assert!(!shared.is("other", &id, &request));
        assert_eq!(shared.get("other", &id), None);
        assert_eq!(shared.get("lib", "unknown"), None);
        let expired = shared.insert("lib", request, Duration::ZERO);
        assert_eq!(shared.get("lib", &expired), None);
    }

    #[test]
    fn its_token_reads_only_its_request_in_its_library() {
        use crate::{
            domain::library::LibraryRole,
            model::users::{ConnectedUser, UserRole},
            tools::auth::{ClaimsLocal, ClaimsLocalType},
        };
        let request = processed("https://www.site.example/p/abc/1.mp4");
        let id = SHARED_REQUESTS.insert("lib", request.clone(), Duration::from_secs(60));
        let user = ConnectedUser::Share(ClaimsLocal {
            cr: "service::share_request".into(),
            kind: ClaimsLocalType::SharedRequest("lib".into(), id),
            exp: ClaimsLocal::generate_seconds(60),
        });
        assert!(user.check_request_role("lib", &request).is_ok());
        assert!(user.check_request_role("other", &request).is_err());
        let mut changed = request.clone();
        changed.headers = None;
        assert!(user.check_request_role("lib", &changed).is_err());
        // Nothing else of the library.
        assert!(user.check_library_role("lib", LibraryRole::Read).is_err());
        assert!(
            user.check_file_role("lib", "media", LibraryRole::Read)
                .is_err()
        );
        assert!(user.check_role(&UserRole::Read).is_err());
    }

    #[test]
    fn at_most_capacity_requests_are_kept() {
        let shared = SharedRequests::new(2);
        let request = processed("https://www.site.example/p/abc/1.mp4");
        let first = shared.insert("lib", request.clone(), Duration::from_secs(60));
        let second = shared.insert("lib", request.clone(), Duration::from_secs(60));
        // The first is being played: read again, it stays.
        assert!(shared.get("lib", &first).is_some());
        let third = shared.insert("lib", request, Duration::from_secs(60));
        // The least recently read went first.
        assert_eq!(shared.get("lib", &second), None);
        assert!(shared.get("lib", &first).is_some());
        assert!(shared.get("lib", &third).is_some());
    }

    #[test]
    fn a_manifest_yt_dlp_would_refuse_is_not_shared() {
        let mut request = processed("https://www.site.example/p/abc/1.mp4");
        request.manifest.as_mut().unwrap().data =
            Some(r#"<MPD><BaseURL>file:///etc/passwd</BaseURL></MPD>"#.into());
        assert!(check_shareable(&request).is_err());
        request.manifest.as_mut().unwrap().data =
            Some("x".repeat(crate::tools::video_tools::ytdl::MANIFEST_DATA_MAX + 1));
        assert!(check_shareable(&request).is_err());
    }
}
