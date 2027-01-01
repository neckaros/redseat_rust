//! The `ETag` of media files, and the `If-Range` that names it: a download cut short goes
//! on from where it was, if its file is still the same (`docs/MEDIA_FILES.md` "Resuming a
//! download").

use axum::{
    http::{
        HeaderMap, HeaderValue, StatusCode,
        header::{CONTENT_LENGTH, CONTENT_RANGE, ETAG, IF_RANGE},
    },
    response::Response,
};

use super::{image_cache::image_etag, mw_range::RangeDefinition};
use crate::Result;

/// The `ETag` of the file `response` serves, whole or a part of it: from what names its
/// content (`version`) and its whole size. None for an answer that is not the file (a
/// redirect, an error of its host) or that does not say its size.
fn file_etag(version: &str, response: &Response) -> Option<HeaderValue> {
    let headers = response.headers();
    let size = match response.status() {
        StatusCode::OK => headers.get(CONTENT_LENGTH)?.to_str().ok()?,
        StatusCode::PARTIAL_CONTENT => {
            (headers.get(CONTENT_RANGE)?.to_str().ok()?)
                .rsplit_once('/')?
                .1
        }
        _ => return None,
    };
    let size: u64 = size.parse().ok()?;
    HeaderValue::from_str(&image_etag(format!("{version}\n{size}").as_bytes())).ok()
}

/// Answers a file read by `read`, with its `ETag` when `version` names its content. The
/// range is left out, so the whole file is sent, when `If-Range` names another file than
/// the one there now.
pub async fn respond<F>(
    version: Option<&str>,
    headers: &HeaderMap,
    range: Option<RangeDefinition>,
    read: impl Fn(Option<RangeDefinition>) -> F,
) -> Result<Response>
where
    F: Future<Output = Result<Response>>,
{
    let tagged = async |range| {
        let mut response = read(range).await?;
        if let Some(etag) = version.and_then(|version| file_etag(version, &response)) {
            response.headers_mut().insert(ETAG, etag);
        }
        Ok(response)
    };
    let Some(asked) = headers.get(IF_RANGE).filter(|_| range.is_some()) else {
        return tagged(range).await;
    };
    let is_asked = |response: &Response| response.headers().get(ETAG) == Some(asked);
    let part = tagged(range).await;
    if part.as_ref().is_ok_and(is_asked) {
        return part;
    }
    // Closed before the file is opened again: it holds the library's lock.
    let refused = part.err();
    let whole = tagged(None).await?;
    match refused {
        // The same file, and a range past its end.
        Some(error) if is_asked(&whole) => Err(error),
        _ => Ok(whole),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        domain::library::{LibraryType, ServerLibrary},
        model::{ModelController, library_crypt::FileKeys, users::ConnectedUser},
        routes::{medias, mw_range::mw_range},
    };
    use axum::{Router, body::Body, http::Request, middleware};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    const LIBRARY: &str = "library";

    /// A library (`protected` by the server) with a file of these `bytes`, and its id.
    async fn library(
        root: &std::path::Path,
        protected: bool,
        bytes: &[u8],
    ) -> (ModelController, String) {
        let mc = ModelController::for_tests(LIBRARY).await;
        let library = ServerLibrary {
            id: LIBRARY.into(),
            name: "Library".into(),
            source: "PathProvider".into(),
            root: Some(root.to_string_lossy().to_string()),
            kind: LibraryType::Movies,
            password: protected.then(|| FileKeys::generate(None).unwrap().stored().unwrap()),
            ..Default::default()
        };
        mc.store.add_library(library.clone()).await.unwrap();
        mc.cache_update_library(library).await;
        let media = mc
            .add_library_file(
                LIBRARY,
                "file.bin",
                None,
                std::io::Cursor::new(bytes.to_vec()),
                &ConnectedUser::ServerAdmin,
            )
            .await
            .unwrap();
        (mc, media.id)
    }

    /// The status, `ETag` and body of a read of the file.
    async fn get(
        mc: &ModelController,
        id: &str,
        headers: &[(&str, &str)],
    ) -> (StatusCode, Option<String>, Vec<u8>) {
        let mut request = Request::get(format!("/libraries/{LIBRARY}/medias/{id}"));
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = Router::new()
            .nest("/libraries/:libraryid/medias", medias::routes(mc.clone()))
            .layer(axum::Extension(ConnectedUser::ServerAdmin))
            .layer(middleware::from_fn(mw_range))
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let etag = (response.headers().get(ETAG)).map(|etag| etag.to_str().unwrap().to_owned());
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, etag, body.to_vec())
    }

    #[tokio::test]
    async fn a_download_goes_on_while_its_file_is_the_same() {
        for protected in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let bytes: Vec<u8> = (0..100).collect();
            let (mc, id) = library(root.path(), protected, &bytes).await;

            let (status, etag, body) = get(&mc, &id, &[]).await;
            assert_eq!((status, &body), (StatusCode::OK, &bytes));
            let etag = etag.unwrap();
            let rest = [("range", "bytes=40-"), ("if-range", etag.as_str())];
            let (status, same, body) = get(&mc, &id, &rest).await;
            assert_eq!(status, StatusCode::PARTIAL_CONTENT);
            assert_eq!(same.as_ref(), Some(&etag));
            assert_eq!(body, bytes[40..]);

            // Another file's: the whole file, also for a range past its end.
            for range in ["bytes=40-", "bytes=4000-"] {
                let (status, same, body) =
                    get(&mc, &id, &[("range", range), ("if-range", "\"other\"")]).await;
                assert_eq!((status, &body), (StatusCode::OK, &bytes));
                assert_eq!(same.as_ref(), Some(&etag));
            }
            // The same file, or no If-Range: a range past the end is refused.
            let past = ("range", "bytes=4000-");
            for headers in [vec![past], vec![past, ("if-range", etag.as_str())]] {
                let (status, ..) = get(&mc, &id, &headers).await;
                assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE);
            }
        }
    }

    #[tokio::test]
    async fn a_share_link_reads_its_file_and_nothing_else() {
        use crate::tools::auth::{ClaimsLocal, ClaimsLocalType};
        let root = tempfile::tempdir().unwrap();
        let (mc, id) = library(root.path(), false, b"shared").await;
        let other = mc
            .add_library_file(
                LIBRARY,
                "other.bin",
                None,
                std::io::Cursor::new(b"not shared".to_vec()),
                &ConnectedUser::ServerAdmin,
            )
            .await
            .unwrap()
            .id;
        let share = ConnectedUser::Share(ClaimsLocal {
            cr: "test".into(),
            kind: ClaimsLocalType::File(LIBRARY.into(), id.clone()),
            exp: u64::MAX,
        });
        let send = async |method: &str, path: String, body: &'static str| {
            let request = Request::builder()
                .method(method)
                .uri(format!("/libraries/{LIBRARY}{path}"))
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap();
            let response = Router::new()
                .nest("/libraries/:libraryid/medias", medias::routes(mc.clone()))
                .nest(
                    "/libraries/:libraryid/plugins",
                    crate::routes::library_plugins::routes(mc.clone()),
                )
                .layer(axum::Extension(share.clone()))
                .layer(middleware::from_fn(mw_range))
                .oneshot(request)
                .await
                .unwrap();
            let status = response.status();
            (
                status,
                response.into_body().collect().await.unwrap().to_bytes(),
            )
        };
        let (status, body) = send("GET", format!("/medias/{id}"), "").await;
        assert_eq!((status, &body[..]), (StatusCode::OK, &b"shared"[..]));
        let (status, _) = send("GET", format!("/medias/{id}/readiness"), "").await;
        assert_eq!(status, StatusCode::OK);
        // The rights pass: it has no picture.
        let (status, _) = send("GET", format!("/medias/{id}/image"), "").await;
        assert_ne!(status, StatusCode::FORBIDDEN);

        let url = "url=https%3A%2F%2Ffiles.example%2F1";
        for (method, path, body) in [
            ("GET", format!("/medias/{other}"), ""),
            ("GET", format!("/medias/{id}/metadata"), ""),
            ("GET", format!("/medias/{other}/metadata"), ""),
            ("GET", format!("/medias/{other}/image"), ""),
            ("GET", format!("/medias/{other}/sharetoken"), ""),
            ("GET", format!("/medias/{id}/sharetoken"), ""),
            ("PATCH", format!("/medias/{id}"), "{}"),
            ("DELETE", format!("/medias/{id}"), ""),
            ("DELETE", format!("/medias/{other}"), ""),
            ("GET", format!("/plugins/requests/url?{url}"), ""),
            ("GET", format!("/plugins/requests/url/stream?{url}"), ""),
        ] {
            let (status, _) = send(method, path.clone(), body).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}");
        }
        for id in [&id, &other] {
            assert_eq!(get(&mc, id, &[]).await.0, StatusCode::OK);
        }
    }

    #[tokio::test]
    async fn a_file_written_again_has_another_etag() {
        let root = tempfile::tempdir().unwrap();
        let (mc, id) = library(root.path(), false, b"before").await;
        let (_, before, _) = get(&mc, &id, &[]).await;
        let source = (mc.store.get_library_store(LIBRARY).unwrap())
            .get_media_source(&id)
            .await
            .unwrap()
            .unwrap()
            .source;
        let file = std::fs::File::options()
            .write(true)
            .open(root.path().join(source))
            .unwrap();
        file.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(5))
            .unwrap();
        let (_, after, _) = get(&mc, &id, &[]).await;
        assert!(before.is_some() && after.is_some());
        assert_ne!(before, after);
    }

    #[tokio::test]
    async fn the_part_of_another_file_is_closed_before_the_whole_is_opened() {
        let lock = std::sync::Arc::new(tokio::sync::Mutex::new(()));
        let read = async |range: Option<RangeDefinition>| {
            let guard = (lock.clone().try_lock_owned()).expect("the part is closed");
            let body = Body::from_stream(futures::stream::once(async move {
                drop(guard);
                Ok::<_, std::convert::Infallible>("file")
            }));
            let response = match range {
                Some(_) => (Response::builder().status(206)).header(CONTENT_RANGE, "bytes 0-3/4"),
                None => Response::builder().header(CONTENT_LENGTH, "4"),
            };
            Ok(response.body(body).unwrap())
        };
        let range = mw_range_of("bytes=0-");
        for version in [Some("v"), None] {
            let headers = HeaderMap::from_iter([(IF_RANGE, HeaderValue::from_static("\"other\""))]);
            let response = respond(version, &headers, range.clone(), read)
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers().contains_key(ETAG), version.is_some());
        }
    }

    fn mw_range_of(range: &str) -> Option<RangeDefinition> {
        crate::routes::mw_range::parse_range(range.to_owned()).ok()
    }

    #[test]
    fn only_a_file_whose_size_is_known_has_an_etag() {
        let response = |status: u16, headers: &[(&str, &str)]| {
            let mut response = Response::builder().status(status);
            for (name, value) in headers {
                response = response.header(*name, *value);
            }
            response.body(Body::empty()).unwrap()
        };
        let whole = file_etag("v", &response(200, &[("content-length", "100")]));
        assert!(whole.is_some());
        let part = [("content-length", "10"), ("content-range", "bytes 0-9/100")];
        assert_eq!(file_etag("v", &response(206, &part)), whole);
        let other = [("content-length", "10"), ("content-range", "bytes 0-9/101")];
        assert_ne!(file_etag("v", &response(206, &other)), whole);
        let unknown = [("content-range", "bytes 0-9/*")];
        for none in [
            response(206, &unknown),
            response(200, &[]),
            response(303, &[("content-length", "0")]),
            response(404, &[("content-length", "100")]),
        ] {
            assert_eq!(file_etag("v", &none), None);
        }
    }
}
