#![cfg_attr(debug_assertions, allow(dead_code, unused_imports))]
#![allow(warnings)]

use std::{
    fs,
    net::{IpAddr, Ipv6Addr, SocketAddr},
    path::PathBuf,
    str::FromStr,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{Router, extract::DefaultBodyLimit, http::Method, middleware, serve};
use axum_server::tls_rustls::RustlsConfig;

use domain::ffmpeg;
use error::RsError;
use http::{StatusCode, Uri};
use hyper::header::{
    ACCEPT_RANGES, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG,
};
use model::{ModelController, server::AuthMessage, store::SqliteStore};
use plugins::{
    PluginManager,
    medias::{imdb::ImdbContext, trakt::TraktContext},
};
use routes::{mw_auth, mw_range};

pub use self::error::{Error, Result};
use crate::{
    server::get_config,
    tools::{
        auth::{ClaimsLocal, init_local_keys, verify_local},
        log::log_info,
    },
};
use server::{get_home, get_server_id, get_server_port};
use tokio::net::TcpListener;
use tools::{
    auth::{Claims, sign_local},
    image_tools::has_image_magick,
    log::{LogServiceType, log_error},
    video_tools::{VideoCommandBuilder, ytdl::YydlContext},
};
use tower::ServiceBuilder;
use tower_http::{
    compression::{
        CompressionLayer,
        predicate::{Predicate, SizeAbove},
    },
    cors::{AllowHeaders, Any, CorsLayer},
    trace::TraceLayer,
};

mod direct;
mod domain;
mod error;
mod model;
mod plugins;
mod routes;
mod server;
mod tools;
mod webrtc;

/// Target soft limit on open files; capped by the process hard limit.
const OPEN_FILES_LIMIT: u64 = 65_536;

#[tokio::main(flavor = "multi_thread")]
async fn main() -> Result<()> {
    // Rustls 0.23+ requires an explicit crypto provider when both aws-lc-rs and ring are available.
    // aws-lc-rs offers the post-quantum hybrid key exchange X25519MLKEM768 (preferred, see the
    // `prefer-post-quantum` feature), for direct HTTPS and outgoing requests alike.
    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .expect("Failed to install rustls crypto provider");

    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;
    log_info(
        tools::log::LogServiceType::Register,
        format!("Architecture: {}-{}", os, arch),
    );

    // Containers commonly start with a 1024 soft limit on open files. Every
    // WebRTC peer holds several UDP sockets, so raise it toward the hard limit.
    match rlimit::increase_nofile_limit(OPEN_FILES_LIMIT) {
        Ok(limit) => log_info(
            LogServiceType::Register,
            format!("Open files limit: {limit}"),
        ),
        Err(error) => log_error(
            LogServiceType::Register,
            format!("Unable to raise the open files limit: {error}"),
        ),
    }

    log_info(
        tools::log::LogServiceType::Register,
        "Starting redseat server".to_string(),
    );
    log_info(
        tools::log::LogServiceType::Register,
        "Initializing config".to_string(),
    );

    // Before the configuration and the databases are opened.
    let folder = server::get_server_local_path().await?;
    match model::restore::apply_staged_server(&folder) {
        Ok(true) => log_info(
            LogServiceType::Register,
            "The server was restored from its backup".to_string(),
        ),
        Ok(false) => {}
        // It may have taken only a part of it: never one server with the identity of another.
        Err(error) => {
            log_error(
                LogServiceType::Register,
                format!(
                    "The restored server can't take its place in {}, the server stops: start it again once this is solved: {error}",
                    folder.display()
                ),
            );
            return Err(error.into());
        }
    }

    extism::set_log_callback(
        |line| {
            println!("Extism Log: {}", line);
        },
        // Plugins tell each call at `info`: a conversion's status, every 2 seconds.
        if tools::log::debug_enabled() {
            "info"
        } else {
            "warn"
        },
    )?;

    tools::video_tools::remove_replaced_binaries().await;
    let ffmpeg_version = VideoCommandBuilder::version().await?;
    if let Some(ffmpeg_version) = ffmpeg_version {
        log_info(
            tools::log::LogServiceType::Register,
            format!("FFMPEG version {:?}", ffmpeg_version),
        );
    } else {
        log_info(tools::log::LogServiceType::Register, "No FFMPEG found, downloading latest version in background. Video operations won't be available in the meantime".to_string());
        tokio::spawn(async {
            let downloading = match server::get_server_folder_path_array(vec![".cache"]).await {
                Ok(cache_dir) => VideoCommandBuilder::download_in(&cache_dir)
                    .await
                    .map_err(RsError::from),
                Err(error) => Err(error),
            };

            if let Err(e) = downloading {
                log_error(
                    tools::log::LogServiceType::Register,
                    format!("We were not able to download FFMPEG: {}", e),
                );
                return Ok::<(), RsError>(());
            }

            let ffmpeg_version = VideoCommandBuilder::version().await?;
            if let Some(ffmpeg_version) = ffmpeg_version {
                log_info(
                    tools::log::LogServiceType::Register,
                    format!("FFMPEG version {:?}", ffmpeg_version),
                );
            } else {
                log_error(
                    tools::log::LogServiceType::Register,
                    "We were not able to confirm FFMPEG installation".to_string(),
                );
            }
            Ok::<(), RsError>(())
        });
    }

    let config = server::initialize_config().await;

    tokio::spawn(async {
        if let Err(error) = YydlContext::initialize().await {
            log_error(
                tools::log::LogServiceType::Register,
                format!("We were not able to prepare YT-DLP: {}", error),
            );
        }
    });

    if !config.imagesUseIm {
        log_info(
            tools::log::LogServiceType::Register,
            "Will use native libraries for image conversions".to_string(),
        );
    } else {
        log_info(
            tools::log::LogServiceType::Register,
            "Will use ImageMagick for image conversions".to_string(),
        );
    }

    register().await?;
    let (app, mc) = app().await?;
    let config = server::get_config().await;
    let signaling = webrtc::start_from_config(&config, app.clone());
    let local_port = get_server_port().await;

    // The direct `*.<label>.servers.redseat.cloud` certificate, chosen by SNI and
    // hot-reloaded when renewed.
    let resolver = Arc::new(direct::tls::SniResolver::default());
    let direct_enabled = direct::is_enabled(&config);
    // IPv6 gets its own listener (IPv6-only, so it never conflicts with the IPv4 one) for
    // the global IPv6 addresses reported to direct HTTPS clients.
    let ipv6_listener = if direct_enabled {
        match bind_ipv6_only(local_port) {
            Ok(listener) => Some(listener),
            Err(error) => {
                log_info(
                    LogServiceType::Register,
                    format!("Not listening on IPv6: {}", error),
                );
                None
            }
        }
    } else {
        None
    };
    let direct_https = direct::start(&config, resolver.clone(), mc, ipv6_listener.is_some()).await;

    if direct_https {
        log_info(
            tools::log::LogServiceType::Register,
            format!(
                "Starting HTTP/HTTPS server, TLS serves: {}",
                resolver.describe()
            ),
        );

        let tls_config = RustlsConfig::from_config(Arc::new(direct::tls::server_config(resolver)));

        //let addr = format!("[::]:{}", local_port).parse::<SocketAddr>().unwrap();
        let addr = SocketAddr::from(([0, 0, 0, 0], local_port));
        log_info(
            tools::log::LogServiceType::Register,
            format!("->> LISTENING HTTP/HTTPS on {:?}\n", addr),
        );

        let server = axum_server_dual_protocol::bind_dual_protocol(addr, tls_config.clone())
            .serve(app.clone().into_make_service());
        let server_ipv6 = async {
            match ipv6_listener {
                Some(listener) => {
                    log_info(
                        tools::log::LogServiceType::Register,
                        format!("->> LISTENING HTTP/HTTPS on [::]:{}\n", local_port),
                    );
                    axum_server_dual_protocol::from_tcp_dual_protocol(listener, tls_config)
                        .serve(app.into_make_service())
                        .await
                }
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            result = server => result.unwrap(),
            result = server_ipv6 => result.unwrap(),
            _ = tokio::signal::ctrl_c() => {}
        }
    } else {
        log_info(
            tools::log::LogServiceType::Register,
            format!("Starting HTTP server only (direct HTTPS disabled)"),
        );
        let addr = SocketAddr::from(([0, 0, 0, 0], local_port));
        let listener = TcpListener::bind(addr).await.unwrap();
        log_info(
            LogServiceType::Register,
            format!("->> LISTENING on {:?}\n", listener.local_addr()),
        );

        let server = axum::serve(listener, app);
        tokio::select! {
            result = server => result.unwrap(),
            _ = tokio::signal::ctrl_c() => {}
        }
    }

    if let Some(signaling) = signaling {
        signaling.shutdown().await;
    }
    tools::gallery_dl::matcher::shutdown().await;

    // endregion: --- Start Server

    Ok(())
}

fn bind_ipv6_only(port: u16) -> std::io::Result<std::net::TcpListener> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_only_v6(true)?;
    #[cfg(unix)]
    socket.set_reuse_address(true)?;
    socket.bind(&SocketAddr::from((Ipv6Addr::UNSPECIFIED, port)).into())?;
    socket.listen(1024)?;
    socket.set_nonblocking(true)?;
    Ok(socket.into())
}

async fn app() -> Result<(Router, ModelController)> {
    let store = SqliteStore::new().await.unwrap();
    let plugin_manager = PluginManager::new().await?;
    let mut mc = ModelController::new(store, plugin_manager).await?;

    let cors: CorsLayer = CorsLayer::new()
        .max_age(Duration::from_secs(3600))
        .allow_methods(vec![
            Method::GET,
            Method::PATCH,
            Method::DELETE,
            Method::HEAD,
            Method::OPTIONS,
            Method::POST,
            Method::PUT,
        ])
        // Echo requested headers: the web app sends Authorization, SHARETOKEN, Range…
        // (a `*` wildcard never covers Authorization).
        .allow_headers(AllowHeaders::mirror_request())
        .expose_headers([
            ACCEPT_RANGES,
            CONTENT_DISPOSITION,
            CONTENT_LENGTH,
            CONTENT_RANGE,
            CONTENT_TYPE,
            ETAG,
        ])
        // Private Network Access: lets the public web app call this server on a LAN address.
        .allow_private_network(true)
        // Allow any origin: auth is token/session-based (not cookies),
        // and Chromecast HLS playback requires CORS from Google's receiver domain
        .allow_origin(Any);

    let server_id = get_server_id().await;
    let admin_users = mc
        .get_users(&model::users::ConnectedUser::ServerAdmin)
        .await?
        .into_iter()
        .filter(|u| u.is_admin())
        .collect::<Vec<_>>();
    if admin_users.is_empty() || server_id.is_none() {
        log_info(
            LogServiceType::Register,
            format!(
                "Register your server at: http://127.0.0.1:{}/infos/install",
                get_server_port().await
            ),
        );
    }
    let router = Router::new()
        .nest("/ping", routes::ping::routes())
        .nest("/infos", routes::infos::routes(mc.clone()))
        .nest("/libraries", routes::libraries::routes(mc.clone()))
        .nest(
            "/libraries/:libraryid/medias",
            routes::medias::routes(mc.clone()),
        )
        .nest(
            "/libraries/:libraryid/tags",
            routes::tags::routes(mc.clone()),
        )
        .nest(
            "/libraries/:libraryid/people",
            routes::people::routes(mc.clone()),
        )
        .nest(
            "/libraries/:libraryid/series",
            routes::series::routes(mc.clone()),
        )
        .nest(
            "/libraries/:libraryid/movies",
            routes::movies::routes(mc.clone()),
        )
        .nest(
            "/libraries/:libraryid/books",
            routes::books::routes(mc.clone()),
        )
        .nest(
            "/libraries/:libraryid/channels",
            routes::channels::routes(mc.clone()),
        )
        .nest(
            "/libraries/:libraryid/plugins",
            routes::library_plugins::routes(mc.clone()),
        )
        .nest("/libraries/:libraryid", routes::search::routes(mc.clone()))
        .nest("/library", routes::libraries::routes(mc.clone())) // duplicate for legacy
        .nest("/users", routes::users::routes(mc.clone()))
        .nest("/credentials", routes::credentials::routes(mc.clone()))
        .nest("/sessions", routes::sessions::routes(mc.clone()))
        .nest("/blockers", routes::blockers::routes(mc.clone()))
        .nest("/uploadkeys", routes::upload_keys::routes(mc.clone()))
        .nest("/backups", routes::backups::routes(mc.clone()))
        .nest("/plugins", routes::plugins::routes(mc.clone()))
        .nest("/tools", routes::server_tools::routes(mc.clone()))
        .nest(
            "/convert-samples",
            routes::convert_samples::routes(mc.clone()),
        )
        .nest("/sse", routes::sse::routes(mc.clone()))
        .route("/socket.io/", axum::routing::any(socket_io_fallback))
        .fallback(fallback)
        .layer(middleware::from_fn(mw_range::mw_range))
        .layer(json_compression())
        //.layer(middleware::map_response(main_response_mapper))
        .layer(middleware::from_fn_with_state(
            mc.clone(),
            mw_auth::mw_token_resolver,
        ))
        .layer(DefaultBodyLimit::disable())
        .layer(ServiceBuilder::new().layer(cors))
        .layer(TraceLayer::new_for_http());
    Ok((router, mc))
}
/// Compresses JSON answers of 1 KB or more with zstd or gzip, as the client's
/// `Accept-Encoding` picks. Only `application/json`: media files, images, subtitles, SSE
/// and range answers go out as they are.
fn json_compression() -> CompressionLayer<impl Predicate> {
    CompressionLayer::new().compress_when(SizeAbove::new(1024).and(
        |_, _, headers: &http::HeaderMap, _: &_| {
            headers
                .get(CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| value.starts_with("application/json"))
        },
    ))
}

async fn fallback(uri: Uri) -> (StatusCode, &'static str) {
    log_info(LogServiceType::Other, format!("Route not found: {}", uri));
    (StatusCode::NOT_FOUND, "Not Found")
}

/// Silent 404 for deprecated socket.io endpoint (old clients still call it)
async fn socket_io_fallback() -> StatusCode {
    StatusCode::NOT_FOUND
}
async fn register() -> Result<()> {
    log_info(
        tools::log::LogServiceType::Register,
        "Checking registration".to_string(),
    );
    let config = get_config().await;
    if let Some(id) = config.id.clone() {
        log_info(
            tools::log::LogServiceType::Register,
            format!("Server ID: {}", id),
        );
    }
    if let Err(error) = init_local_keys().await {
        log_error(
            tools::log::LogServiceType::Register,
            format!("Unable to load the token signing key: {error:?}"),
        );
    }

    if config.id.is_some() && config.token.is_some() {
        server::spawn_domain_reporter();
        if let Some(domain) = &config.domain {
            log_info(
                tools::log::LogServiceType::Register,
                format!(
                    "Custom domain {}: TLS must be handled in front of the server",
                    domain
                ),
            );
        } else if config.noCert {
            log_info(
                tools::log::LogServiceType::Register,
                "No Certificate option activated we will only expose http".to_string(),
            );
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Body,
        http::{self, Request, StatusCode, header},
    };
    use http_body_util::BodyExt;
    // for `collect`
    use serde_json::{Value, json};
    use tower::ServiceExt; // for `call`, `oneshot`, and `ready`

    /// The tests that start the app share the tests' configuration directory, and
    /// its databases: one at a time.
    static APP: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[tokio::test]
    async fn routes() {
        let _app = APP.lock().await;
        let (router, _) = app().await.unwrap();

        // Test ping returns success JSON with CORS
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(http::Method::GET)
                    .uri("/ping")
                    .header(http::header::CONTENT_TYPE, mime::APPLICATION_JSON.as_ref())
                    .header(http::header::ORIGIN, "http://localhost:3000")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        // Any origin is allowed: see the CORS layer in `app`.
        assert_eq!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .unwrap(),
            "*",
        );
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body, json!({ "result": {"success": true} }));

        // Test unknown route returns 404
        let response = router
            .oneshot(
                Request::builder()
                    .uri("/does-not-exist")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    /// A router with the server's range and compression layers and one answer of each kind.
    fn compression_router() -> Router {
        use axum::response::sse::{Event, Sse};
        use axum::routing::get;
        let medias: Vec<Value> = (0..200)
            .map(|i| json!({ "id": format!("media-{i}"), "name": format!("IMG_{i:04}.jpg"), "mimetype": "image/jpeg" }))
            .collect();
        let listing = json!(medias);
        Router::new()
            .route(
                "/listing",
                get(move || async move { axum::Json(listing.clone()) }),
            )
            .route(
                "/small",
                get(|| async { axum::Json(json!({ "result": { "success": true } })) }),
            )
            .route(
                "/file",
                get(|| async { ([(CONTENT_TYPE, "video/mp4")], vec![0u8; 64 * 1024]) }),
            )
            .route(
                "/range",
                get(|range: mw_range::RangeDefinition| async move {
                    let (start, end) = range.resolve(1_000_000).unwrap();
                    (
                        StatusCode::PARTIAL_CONTENT,
                        [
                            (CONTENT_TYPE, "application/octet-stream".to_owned()),
                            (CONTENT_RANGE, format!("bytes {start}-{end}/1000000")),
                        ],
                        vec![0u8; (end - start + 1) as usize],
                    )
                }),
            )
            .route(
                "/sse",
                get(|| async {
                    let event = Event::default().event("medias").data("x".repeat(4096));
                    Sse::new(futures::stream::iter([Ok::<_, std::convert::Infallible>(
                        event,
                    )]))
                }),
            )
            .layer(middleware::from_fn(mw_range::mw_range))
            .layer(json_compression())
    }

    async fn fetch(uri: &str, encoding: &str, range: Option<&str>) -> axum::response::Response {
        let mut request = Request::builder()
            .uri(uri)
            .header(header::ACCEPT_ENCODING, encoding);
        if let Some(range) = range {
            request = request.header(header::RANGE, range);
        }
        compression_router()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn compresses_json_listings_with_zstd_or_gzip() {
        let plain = fetch("/listing", "identity", None).await;
        assert!(plain.headers().get(header::CONTENT_ENCODING).is_none());
        let plain = plain.into_body().collect().await.unwrap().to_bytes();

        let zstd = fetch("/listing", "zstd", None).await;
        assert_eq!(zstd.headers()[header::CONTENT_ENCODING], "zstd");
        assert_eq!(zstd.headers()[header::VARY], "accept-encoding");
        let zstd = zstd.into_body().collect().await.unwrap().to_bytes();
        assert!(
            zstd.len() * 5 < plain.len(),
            "{} vs {}",
            zstd.len(),
            plain.len()
        );
        assert_eq!(zstd::decode_all(&zstd[..]).unwrap(), plain);

        let gzip = fetch("/listing", "gzip", None).await;
        assert_eq!(gzip.headers()[header::CONTENT_ENCODING], "gzip");
        let gzip = gzip.into_body().collect().await.unwrap().to_bytes();
        let mut decoded = Vec::new();
        std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(&gzip[..]), &mut decoded)
            .unwrap();
        assert_eq!(decoded, plain);
    }

    #[tokio::test]
    async fn leaves_small_json_files_ranges_and_sse_as_they_are() {
        for (uri, range) in [
            ("/small", None),
            ("/file", None),
            ("/range", Some("bytes=0-65535")),
            ("/sse", None),
        ] {
            let response = fetch(uri, "zstd, gzip", range).await;
            assert!(response.status().is_success(), "{uri}");
            assert!(
                response.headers().get(header::CONTENT_ENCODING).is_none(),
                "{uri} was compressed"
            );
        }
        let range = fetch("/range", "gzip", Some("bytes=0-65535")).await;
        assert_eq!(range.headers()[CONTENT_RANGE], "bytes 0-65535/1000000");
        assert_eq!(
            range.into_body().collect().await.unwrap().to_bytes().len(),
            65536
        );
    }

    #[tokio::test]
    async fn preflight_allows_private_network_and_range() {
        let _app = APP.lock().await;
        let (router, _) = app().await.unwrap();

        let response = router
            .oneshot(
                Request::builder()
                    .method(http::Method::OPTIONS)
                    .uri("/libraries/lib/medias/media")
                    .header(header::ORIGIN, "https://www.redseat.cloud")
                    .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
                    .header(
                        header::ACCESS_CONTROL_REQUEST_HEADERS,
                        "authorization,range,sharetoken",
                    )
                    .header("Access-Control-Request-Private-Network", "true")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert!(response.status().is_success());
        let headers = response.headers();
        assert_eq!(
            headers.get("Access-Control-Allow-Private-Network").unwrap(),
            "true"
        );
        assert_eq!(
            headers.get(header::ACCESS_CONTROL_ALLOW_HEADERS).unwrap(),
            "authorization,range,sharetoken"
        );
    }
}
