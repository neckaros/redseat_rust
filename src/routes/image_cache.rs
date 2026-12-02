//! HTTP caching of image responses, see `docs/MEDIA_FILES.md` "Caching of images".
//!
//! - A request whose `v` query parameter is the image's current version gets
//!   `Cache-Control: private, max-age=31536000, immutable`: a new image has a new
//!   version, so a new URL.
//! - Any other request gets `Cache-Control: private, no-cache` and an `ETag` (a hash
//!   of the image's bytes), and `304 Not Modified` without body when its
//!   `If-None-Match` names that `ETag`.
//!
//! Images need authentication and belong to their user: never `public`.

use async_trait::async_trait;
use axum::{
    body::Body,
    extract::{FromRequestParts, Query},
    http::{
        header::{CACHE_CONTROL, CONTENT_LENGTH, ETAG, IF_NONE_MATCH, VARY},
        request::Parts,
        HeaderMap, HeaderValue, StatusCode,
    },
    response::{IntoResponse, Response},
};
use rs_plugin_common_interfaces::{domain::rs_ids::RsIds, ImageType};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use tokio_util::io::ReaderStream;

use crate::{
    model::{image_files, users::ConnectedUser, ModelController},
    plugins::sources::{AsyncReadPinBox, FileStreamResult},
    Error, Result,
};

pub const IMMUTABLE: &str = "private, max-age=31536000, immutable";
pub const REVALIDATE: &str = "private, no-cache";
/// The request headers that carry who asks (`mw_auth`): a browser never reuses one
/// user's cached image for another signed in with other headers.
const VARY_CREDENTIALS: &str = "authorization, sharetoken";

/// Adds [`VARY_CREDENTIALS`] beside any `Vary` already there.
fn vary_by_credentials(headers: &mut HeaderMap) {
    headers.append(VARY, HeaderValue::from_static(VARY_CREDENTIALS));
}

/// An image that has a version, and so can be cached as immutable under it.
pub enum VersionedImage<'a> {
    /// `thumbv` of the media.
    Media(&'a str),
    /// `posterv`, `backgroundv` or `cardv` of the serie, by kind (`Poster` when
    /// none). Other kinds have no version.
    Serie(&'a str, &'a Option<ImageType>),
    /// `posterv`, `backgroundv` or `cardv` of the movie, like a serie.
    Movie(&'a str, &'a Option<ImageType>),
    /// `posterv` of the person, raised by a new image of any kind.
    Person(&'a str),
    /// `posterv` of the channel, raised by a new image of any kind.
    Channel(&'a str),
}

#[derive(Deserialize)]
struct VersionQuery {
    v: Option<String>,
}

/// What an image request says about the copy the client may have: the version in
/// its URL (`v`) and its `If-None-Match`.
#[derive(Debug, Default, Clone)]
pub struct ImageCache {
    requested_version: Option<String>,
    if_none_match: Option<String>,
}

#[async_trait]
impl<S: Send + Sync> FromRequestParts<S> for ImageCache {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self> {
        let requested_version = Query::<VersionQuery>::try_from_uri(&parts.uri)
            .ok()
            .and_then(|Query(query)| query.v)
            .filter(|v| !v.is_empty());
        let if_none_match = parts
            .headers
            .get(IF_NONE_MATCH)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        Ok(ImageCache {
            requested_version,
            if_none_match,
        })
    }
}

impl ImageCache {
    /// The current version of `image`, looked up only when the request names a
    /// version. Read it before the image: a new image is written before its
    /// version is raised, so the bytes read after are never older than it.
    pub async fn version_of(
        &self,
        mc: &ModelController,
        library_id: &str,
        image: VersionedImage<'_>,
        user: &ConnectedUser,
    ) -> Option<String> {
        self.requested_version.as_ref()?;
        let kind_version =
            |kind: &Option<ImageType>, poster: u64, background: u64, card: u64| match kind
                .as_ref()
                .unwrap_or(&ImageType::Poster)
            {
                ImageType::Poster => Some(poster),
                ImageType::Background => Some(background),
                ImageType::Card => Some(card),
                _ => None,
            };
        let version = match image {
            VersionedImage::Media(id) => mc
                .get_media(library_id, id.to_string(), user)
                .await
                .ok()??
                .item
                .thumbv
                .unwrap_or(0) as u64,
            VersionedImage::Serie(id, kind) if !RsIds::is_id(id) => {
                let serie = mc
                    .get_serie(library_id, id.to_string(), user)
                    .await
                    .ok()??
                    .item;
                kind_version(kind, serie.posterv, serie.backgroundv, serie.cardv)?
            }
            VersionedImage::Movie(id, kind) if !RsIds::is_id(id) => {
                let movie = mc.get_movie(library_id, id.to_string(), user).await.ok()?;
                kind_version(kind, movie.posterv, movie.backgroundv, movie.cardv)?
            }
            VersionedImage::Person(id) if !RsIds::is_id(id) => {
                mc.get_person(library_id, id.to_string(), user)
                    .await
                    .ok()??
                    .posterv as u64
            }
            VersionedImage::Channel(id) => mc
                .get_channel(library_id, id, user)
                .await
                .ok()?
                .posterv
                .unwrap_or(0) as u64,
            _ => return None,
        };
        Some(version.to_string())
    }

    /// The response of a streamed image whose current version is `current_version`
    /// (`None`: no version, or not looked up).
    pub async fn respond(
        &self,
        image: FileStreamResult<AsyncReadPinBox>,
        current_version: Option<String>,
    ) -> Result<Response> {
        self.respond_within(image, current_version, image_files::MAX_IMAGE_BYTES)
            .await
    }

    /// [`Self::respond`], reading at most `limit` bytes in memory to hash them: a
    /// larger image is sent as it streams, revalidated with no `ETag`. The declared
    /// size is not trusted (a client-encrypted library's thumbnail size is the
    /// uploader's).
    async fn respond_within(
        &self,
        mut image: FileStreamResult<AsyncReadPinBox>,
        current_version: Option<String>,
        limit: u64,
    ) -> Result<Response> {
        let mut headers = image.hearders().map_err(|_| Error::GenericRedseatError)?;
        if self.is_current(current_version.as_deref()) {
            headers.insert(CACHE_CONTROL, HeaderValue::from_static(IMMUTABLE));
            vary_by_credentials(&mut headers);
            let body = Body::from_stream(ReaderStream::new(image.stream));
            return Ok((headers, body).into_response());
        }
        let hint = image.size.unwrap_or(0).min(limit).min(1024 * 1024) as usize;
        let mut bytes = Vec::with_capacity(hint);
        (&mut image.stream)
            .take(limit + 1)
            .read_to_end(&mut bytes)
            .await?;
        if bytes.len() as u64 > limit {
            // Its length is unknown: the declared one may be the uploader's.
            headers.remove(CONTENT_LENGTH);
            headers.insert(CACHE_CONTROL, HeaderValue::from_static(REVALIDATE));
            vary_by_credentials(&mut headers);
            let rest = std::io::Cursor::new(bytes).chain(image.stream);
            return Ok((headers, Body::from_stream(ReaderStream::new(rest))).into_response());
        }
        Ok(self.respond_bytes(headers, bytes))
    }

    /// The response of an image read in memory, revalidated with its `ETag`.
    pub fn respond_bytes(&self, mut headers: HeaderMap, bytes: Vec<u8>) -> Response {
        let etag = image_etag(&bytes);
        headers.insert(CACHE_CONTROL, HeaderValue::from_static(REVALIDATE));
        vary_by_credentials(&mut headers);
        if let Ok(value) = HeaderValue::from_str(&etag) {
            headers.insert(ETAG, value);
        }
        if self.client_has(&etag) {
            let mut not_modified = HeaderMap::new();
            for name in [CACHE_CONTROL, ETAG] {
                if let Some(value) = headers.remove(&name) {
                    not_modified.insert(name, value);
                }
            }
            vary_by_credentials(&mut not_modified);
            return (StatusCode::NOT_MODIFIED, not_modified).into_response();
        }
        headers.insert(CONTENT_LENGTH, HeaderValue::from(bytes.len()));
        (headers, Body::from(bytes)).into_response()
    }

    fn is_current(&self, current_version: Option<&str>) -> bool {
        matches!(
            (self.requested_version.as_deref(), current_version),
            (Some(requested), Some(current)) if requested == current
        )
    }

    /// Whether `If-None-Match` names `etag` (weak comparison, as for a `GET`).
    fn client_has(&self, etag: &str) -> bool {
        let Some(if_none_match) = &self.if_none_match else {
            return false;
        };
        let opaque = |tag: &str| tag.trim().trim_start_matches("W/").to_string();
        if_none_match
            .split(',')
            .any(|tag| tag.trim() == "*" || opaque(tag) == opaque(etag))
    }
}

/// A strong `ETag` of the image's bytes.
pub fn image_etag(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    format!("\"{}\"", hex::encode(&digest[..16]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::header::CONTENT_TYPE;
    use std::io::Cursor;

    fn cache(version: Option<&str>, if_none_match: Option<&str>) -> ImageCache {
        ImageCache {
            requested_version: version.map(str::to_string),
            if_none_match: if_none_match.map(str::to_string),
        }
    }

    fn image(bytes: &[u8]) -> FileStreamResult<AsyncReadPinBox> {
        FileStreamResult {
            stream: Box::pin(Cursor::new(bytes.to_vec())),
            size: Some(bytes.len() as u64),
            accept_range: false,
            range: None,
            mime: Some("image/webp".to_string()),
            name: None,
            cleanup: None,
        }
    }

    fn header(response: &Response, name: axum::http::HeaderName) -> Option<String> {
        response
            .headers()
            .get(name)
            .map(|value| value.to_str().unwrap().to_string())
    }

    async fn body(response: Response) -> Vec<u8> {
        axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec()
    }

    #[tokio::test]
    async fn the_current_version_is_immutable() {
        let response = cache(Some("3"), None)
            .respond(image(b"poster"), Some("3".to_string()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(header(&response, CACHE_CONTROL).as_deref(), Some(IMMUTABLE));
        assert_eq!(
            header(&response, CONTENT_TYPE).as_deref(),
            Some("image/webp")
        );
        assert_eq!(body(response).await, b"poster");
    }

    #[tokio::test]
    async fn responses_vary_with_the_credentials() {
        for response in [
            cache(Some("3"), None)
                .respond(image(b"poster"), Some("3".to_string()))
                .await
                .unwrap(),
            cache(None, None)
                .respond(image(b"poster"), None)
                .await
                .unwrap(),
        ] {
            let vary: Vec<String> = response
                .headers()
                .get_all(VARY)
                .iter()
                .map(|value| value.to_str().unwrap().to_string())
                .collect();
            assert!(vary.iter().any(|v| v == VARY_CREDENTIALS), "{vary:?}");
        }
    }

    #[tokio::test]
    async fn a_lying_size_or_a_large_image_is_streamed_without_an_etag() {
        // A declared size far beyond the bytes is not allocated.
        let mut lying = image(b"thumb");
        lying.size = Some(u64::MAX);
        let response = cache(None, None).respond(lying, None).await.unwrap();
        assert!(header(&response, ETAG).is_some());
        assert_eq!(body(response).await, b"thumb");

        // Past the limit: sent whole as it streams, revalidated, no ETag to compute.
        let response = cache(None, None)
            .respond_within(image(b"a large poster"), None, 4)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            header(&response, CACHE_CONTROL).as_deref(),
            Some(REVALIDATE)
        );
        assert!(header(&response, ETAG).is_none());
        assert!(header(&response, CONTENT_LENGTH).is_none());
        assert_eq!(body(response).await, b"a large poster");
    }

    #[tokio::test]
    async fn a_missing_or_other_version_revalidates_with_an_etag() {
        for (requested, current) in [
            (None, Some("3")),
            (Some("2"), Some("3")),
            (Some("3"), None),
            (None, None),
        ] {
            let response = cache(requested, None)
                .respond(image(b"poster"), current.map(str::to_string))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                header(&response, CACHE_CONTROL).as_deref(),
                Some(REVALIDATE)
            );
            assert_eq!(
                header(&response, ETAG).as_deref(),
                Some(image_etag(b"poster").as_str())
            );
            assert_eq!(header(&response, CONTENT_LENGTH).as_deref(), Some("6"));
            assert_eq!(body(response).await, b"poster");
        }
    }

    #[tokio::test]
    async fn a_matching_if_none_match_is_not_modified_without_body() {
        let etag = image_etag(b"poster");
        for if_none_match in [
            etag.clone(),
            format!("W/{etag}"),
            format!("\"other\", {etag}"),
            "*".to_string(),
        ] {
            let response = cache(Some("2"), Some(&if_none_match))
                .respond(image(b"poster"), Some("3".to_string()))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
            assert_eq!(
                header(&response, CACHE_CONTROL).as_deref(),
                Some(REVALIDATE)
            );
            assert_eq!(header(&response, ETAG), Some(etag.clone()));
            assert_eq!(header(&response, CONTENT_TYPE), None);
            assert!(body(response).await.is_empty());
        }
    }

    #[tokio::test]
    async fn a_changed_image_has_another_etag_and_is_sent_again() {
        let old = image_etag(b"old poster");
        assert_ne!(old, image_etag(b"new poster"));
        let response = cache(None, Some(&old))
            .respond(image(b"new poster"), None)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(header(&response, ETAG), Some(image_etag(b"new poster")));
        assert_eq!(body(response).await, b"new poster");
    }

    #[tokio::test]
    async fn the_version_and_if_none_match_are_read_from_the_request() {
        let request = axum::http::Request::builder()
            .uri("/libraries/l/medias/m/image?size=thumb&v=4")
            .header(IF_NONE_MATCH, "\"abc\"")
            .body(())
            .unwrap();
        let (mut parts, _) = request.into_parts();
        let cache = ImageCache::from_request_parts(&mut parts, &())
            .await
            .unwrap();
        assert_eq!(cache.requested_version.as_deref(), Some("4"));
        assert_eq!(cache.if_none_match.as_deref(), Some("\"abc\""));

        let request = axum::http::Request::builder()
            .uri("/libraries/l/medias/m/image?v=")
            .body(())
            .unwrap();
        let (mut parts, _) = request.into_parts();
        let cache = ImageCache::from_request_parts(&mut parts, &())
            .await
            .unwrap();
        assert_eq!(cache.requested_version, None);
    }
}
