# REDSEAT-RUST KNOWLEDGE BASE

@AGENTS.md

## OVERVIEW

Media server with face recognition, WASM plugins, and encrypted library support. Rust/Axum/SQLite/ONNX stack. Daemon-supervised architecture with auto-restart on crash.

## STRUCTURE

```
redseat-rust/
├── src/
│   ├── main.rs           # Axum server entry, router composition
│   ├── daemon/main.rs    # Watchdog process (restarts on exit 101/201)
│   ├── server.rs         # Config (JSON/env/CLI hierarchy)
│   ├── model/            # Business logic, ModelController hub
│   ├── routes/           # Axum handlers, REST + SSE
│   ├── domain/           # Re-exports the shared DTOs, server-only `*Ext` helpers
│   ├── plugins/          # WASM (Extism) + internal providers
│   └── tools/            # Recognition, video, encryption, scheduler
├── test_data/            # Sample images for tests
├── .github/workflows/    # CI: multi-platform builds + Docker
└── Cargo.toml            # vcpkg integration for native libs
```

## WHERE TO LOOK

| Task | Location | Notes |
|------|----------|-------|
| Add API endpoint | `src/routes/` | Nest under existing entity router |
| Modify media processing | `src/model/medias.rs` | Spawns background tasks |
| Face recognition logic | `src/model/people.rs` + `src/tools/recognition.rs` | ONNX inference (GPU in a `gpu` build, `DeviceSession` in `src/tools/onnx.rs`, see `docs/TAGGING.md` "CPU or GPU"), clustering |
| Database schema | `src/model/store/sql/library/*.sql` | Numbered migrations, triggers |
| Plugin development | `src/plugins/` | WASM via Extism, `Source` trait. See `docs/PLUGINS.md` (instances, `rs_cache_*` and `rs_http_request` host functions, provider errors), keep it updated |
| External tool wrappers | `src/tools/video_tools.rs` | FFmpeg builder pattern |
| Config/env variables | `src/server.rs` | `REDSEAT_*` env vars |
| Encryption | `redseat-crypto` crate (`../redseat-interfaces/redseat-crypto`) | Shared with clients; `src/tools/encryption.rs` only re-exports it. Change the format there, never here |
| API data types (DTOs, SSE events) | `rs-plugin-common-interfaces/src/domain` (`../redseat-interfaces`) | Shared with the Rust client `redseat-api`; `src/domain/*` re-exports them and keeps server-only helpers as `*Ext` traits. A new API type goes in the shared crate |
| Scheduled tasks | `src/tools/scheduler/` | 15s tick loop |
| Library update and settings | `src/model/libraries.rs` + `src/domain/library.rs` | See `docs/LIBRARIES.md`; a new setting goes in both `ServerLibrarySettings` and `ServerLibrarySettingsPatch` |
| Backups: passwords and their keys, what an encrypted file says it is, files sent again, versions kept | `src/model/backups.rs` + `src/model/backup_crypt.rs` + `src/tools/scheduler/backup.rs` | See `docs/BACKUPS.md`, keep it updated; a file names its key, so a new password never makes former files unreadable |
| Restoring a lost server from its backup's place and password, and each library from its own backup | `src/model/restore.rs` + `src/model/restore/` | See `docs/BACKUPS.md` "Restore", keep it updated; a library to restore may have no database (`toRestore`, `mc.restores.is_waiting`); never an empty database or file in the place of one to come |
| Direct HTTPS (label, certificate, addresses) | `src/direct/` | See `docs/DIRECT_HTTPS.md`, keep it updated |
| Requests: statuses, what reading one takes, the fallback, `permanent`, readiness of virtual medias | `src/plugins/url.rs` (`PluginManager::request`) + `src/plugins/sources/mod.rs` (`into_reader`, `into_response`) | See `docs/PLUGINS.md` "Requests" and `docs/MEDIA_FILES.md` "Virtual libraries: readiness", keep them updated |
| Media files, ranges, encrypted files | `src/model/medias.rs` (`library_file`) + `src/routes/mw_range.rs` | See `docs/MEDIA_FILES.md`, keep it updated |
| Libraries protected by the server (its own key, never a prompt): keys, files and images written, read by ranges, the conversion of the files (those of the first version; all of them when the protection is turned on or off, the library staying usable) | `src/model/library_crypt.rs` + `src/model/library_crypt_upgrade.rs` + `src/tools/scheduler/encryption_upgrade.rs` | See `docs/MEDIA_FILES.md` "Libraries protected by the server" and `docs/LIBRARIES.md` "Protection by the server", keep them updated; every write goes through `library_writer` with `library_writing_keys` and the subject of the file, every read through the functions of `library_crypt`; a write without a key is an error, never a file in clear |
| Libraries encrypted by their clients, second version (`keyring`, a media's `record`): keyring, uploads, record changes, replacing a media's file | `src/model/encrypted_medias.rs` | See `docs/MEDIA_FILES.md` "Libraries with a keyring" and `docs/LIBRARIES.md` "The keyring of a library", keep them updated; the server never has the keys: everything about such a media it can't check is refused, and a new `MediaForUpdate` field is put on a side in `names_in_clear` |
| Video conversions: queue, encoders (NVENC capabilities probed once), target quality (`vmaf`: the `crf` found on samples scored with libvmaf; a plugin's conversion estimated here, then tried on the plugin) | `convert`/`convert_element` in `src/model/medias.rs` + `set_video_codec` in `src/tools/video_tools.rs` + `src/tools/video_tools/vmaf.rs` + `src/model/convert_quality.rs` + `src/model/convert_progress.rs` (time left) + `src/model/convert_saves.rs` (a plugin's file saved in the library, beside the other jobs) | See `docs/MEDIA_FILES.md` "Video conversions", keep it updated; the samples are encoded with the conversion's own settings |
| Files written to a library and not saved as a media (removed whatever stops the write), temporary folders swept hourly | `UnsavedFile` in `src/plugins/sources/mod.rs` + `src/tools/temp_files.rs` + `src/tools/scheduler/temp_files.rs` | See `docs/MEDIA_FILES.md` "A file written but not saved" and "Temporary files", keep them updated; a writer of a library or backup is always shut down (a plugin's upload sends only a finished file) |
| Stored images (thumbnails, posters, faces, cache), WebP and the AVIF conversion | `src/model/image_files.rs` + `src/tools/scheduler/webp_images.rs` | See `docs/MEDIA_FILES.md` "Stored images"; write slots through `update_library_image`, never AVIF; a write of a versioned slot raises its version (HTTP caching, `src/routes/image_cache.rs`) |
| People followed on a plugin (daily checks; new posts or titles queued or auto imported) and the people import queue | `src/model/person_follows.rs` + `src/tools/scheduler/person_follows.rs` | See `docs/SSE.md` "People followed on a lookup plugin" and "People import queue", and `docs/PLUGINS.md`; checks stay few (once a day, one per plugin per pass, 429 pauses the plugin) |
| Blockers: an anti-bot check (`verify`) or a sign-in (`signIn`) only a person can do, the work waiting on each (downloads, queue and auto imports, follow checks, person searches), restarted once solved | `src/model/blockers.rs` + `src/model/store/sql/blockers.rs` + `PluginManager::request` and `LoadedPlugin::call_get_error_code` (detection) | See `docs/PLUGINS.md` "Blockers" (the 428 contract, solving, the no-redirect rule) and `docs/SSE.md` "Blockers", keep them updated; one signal (`Error::Blocked`, read by `blocker_need`), from few places; a new kind of work waits with a `BlockedJob` that runs it again through its usual code |
| Links of people: read as accounts of their site, again when the plugins or gallery-dl's sites change | `src/model/person_links.rs` + `src/tools/scheduler/person_links.rs` | See `docs/GALLERY_DL.md` "Links of people", keep it updated |
| The account a media comes from (`origin.user`, `user_name`) and the people it tags, also when a person gets the account later | `src/model/store/sql/library/account_people.rs` | See `docs/MEDIA_FILES.md` "The account a media comes from", keep it updated; a person id is never a name |
| Tags of people, and the medias a tag filter finds through them | `people_tag_mapping`, `people_fields` in `src/model/store/sql/library/people.rs` + `build_media_query` in `src/model/store/sql/library/medias.rs` | See `docs/MEDIA_FILES.md` "Tags of people", keep it updated; read by the query, never copied on the medias |
| Site sessions (a site's anti-bot check passed in a browser: its cookies and exact user agent, per domain), `/sessions` | `src/model/site_sessions.rs` + `src/routes/sessions.rs` | See `docs/PLUGINS.md` "Site sessions", keep it updated; plugins never see a session, they get one only through `rs_http_request` (`src/plugins/host/http.rs`) for the `domains` their infos declare; every server read applies them through `with_site_session` (reqwest `add_request_headers`, yt-dlp) or `credential_options` (gallery-dl): the session's cookies added, the request's own winning, the session's user agent always |
| Medias of a person found online, kept 26 hours with their pictures (`refresh`, `savedPicture`) | `src/model/person_lookups.rs` | See `docs/PLUGINS.md` "Medias of a person, kept", keep it updated; the follow checks fill it too |
| Photo map: medias grouped into map cells (`/medias/geo`), the area filter `gpsSquare` | `get_medias_geo` + `build_media_query` in `src/model/store/sql/library/medias.rs` | See `docs/MAP.md`, keep it updated |
| Photo positions: the EXIF read (signed by its references) and the one-time repair of positions read before their hemisphere was kept | `exif_gps` + `read_exif_gps` in `src/tools/image_tools.rs` + `src/model/gps_repair.rs` + `src/tools/scheduler/gps_repair.rs` | See `docs/MAP.md` "Where positions come from", keep it updated; the repair reads only the EXIF, never decodes a picture |
| SSE and events | `docs/SSE.md` | don't forget to update the SSE.md file if you do modification or add events |
| Library stats (counts, storage, backlog) | `src/model/library_stats.rs` + `src/model/store/sql/library/stats.rs` | See `docs/LIBRARY_STATS.md`, keep it updated |
| Versions and updates of FFmpeg, yt-dlp and gallery-dl (`/tools`, admins) | `src/model/server_tools.rs` + `update_in` in `crates/redseat-video/src/lib.rs` + `update_now` in `src/tools/video_tools/ytdl.rs` and `crates/redseat-gallery-dl/src/binary.rs` | See `docs/SERVER_TOOLS.md`, keep it updated; an update never waits for or stops a conversion |
| gallery-dl sites (plugins run by the server, the fallback for their links) | `src/tools/gallery_dl/` + `src/plugins/gallery_dl.rs` | See `docs/GALLERY_DL.md`, keep it updated; `src/tools/gallery_dl/` must stay free of `crate::model`, routes and store imports |
| Media embeddings and semantic search | `src/tools/embedding/` + `src/model/embeddings.rs` | See `docs/EMBEDDINGS.md`; `src/tools/embedding/` must stay free of `crate::model`, routes and store imports |
| AI image tagging (models, built-in models and their downloads, preprocessing, tag lists, thresholds), the tagging pass (what each model did, versions, start dates, status, re-tagging, removing a model's tags), the model of each score (`media_tag_mapping.model`) and managing a model's tags (list, move an id, copy another model's choices) | `src/tools/tagging/` + `src/plugins/taggers.rs` + `src/model/tagging.rs` + `src/model/model_tags.rs` + `src/tools/scheduler/tagging.rs` + `prediction_with_video_images` in `src/model/medias.rs` | See `docs/TAGGING.md`, keep it updated; a score with a `model` is that model's, everything else a person's; a downloaded model file is pinned to a commit and its SHA-256 (`src/tools/model_files.rs`); a model writes a done row only for a media it really tagged; `src/tools/tagging/` must stay free of `crate::model`, routes and store imports |

## ARCHITECTURE

### Binary Targets
- `redseat-rust`: Main server (Axum, port 8080)
- `redseat-daemon`: Watchdog that supervises main server
  - Exit 101 (panic) → restart with retry limit
  - Exit 201 → controlled restart (for updates)

### Core Components
- **ModelController** (`src/model/mod.rs`): Central state, injected via Axum State
- **SqliteStore**: Multi-DB (main `database.db` + per-library `db-{id}.db`)
- **PluginManager**: WASM plugins via Extism + internal metadata providers
- **RsScheduler**: Background tasks (backup, face scan, metadata refresh)

### Data Flow
```
Request → mw_auth (token resolution) → Handler → ModelController → SqliteStore
                                                      ↓
                                              PluginManager/Source
```

## CONVENTIONS

### Rust Patterns
- **Error handling**: Central `Error` enum in `src/error.rs`, implements `IntoResponse`
- **Async traits**: `#[async_trait]` for `Source` and other interfaces
- **Module organization**: No `lib.rs`, all modules under `main.rs`

### Serialization
- All DTOs use `#[serde(rename_all = "camelCase")]`
- `#[serde(skip_serializing_if = "Option::is_none")]` for sparse JSON
- Field `kind` renamed to `type` in JSON output

### Database
- Migrations: `include_bytes!` embedded, tracked via `user_version` pragma
- Triggers manage `modified`/`added` timestamps automatically
- Lists stored as pipe-separated strings (e.g., `alt` names)

### API
- RESTful with nested routes: `/libraries/:libraryid/medias/:id`
- Auth via `Authorization: Bearer`, `SHARETOKEN` header, or `token` query param
- Range requests supported for streaming
- JSON answers of 1 KB or more are compressed, zstd or gzip as `Accept-Encoding` picks (`json_compression` in `src/main.rs`); every other content type (files, images, SSE) never is

## ANTI-PATTERNS (DO NOT)

| Pattern | Why |
|---------|-----|
| `.unwrap()` in spawned tasks | It fails silently; return or log the error |
| Swallowed errors | Use `?` operator, log errors via `log_error()` |
| Commit secrets | Keys come from the environment, as `REDSEAT_TRAKT_CLIENT_ID` does |
| `std::sync::Mutex` across `.await` | Use `tokio::sync::Mutex` for async code |
| Panic in background tasks | Always handle errors, don't crash silently |

## GOTCHAS

1. **`.unwrap()` calls** - Many in background tasks, can cause silent failures
2. **libheif unsafe code** - `src/tools/convert/heic.rs` has manual memory management
3. **Runtime binary downloads** - FFmpeg/ONNX models downloaded on first run
4. **Global locks** - `FFMPEG_LOCK` is an `RwLock`, held for writing only while the first binaries download (an update only tries it, `docs/SERVER_TOOLS.md`); transcodes do not block each other
5. **No `lib.rs`** - Code sharing between binaries requires re-declaration
6. **vcpkg required** - Run `cargo vcpkg build` before `cargo build` on dev machines

## EXTERNAL DEPENDENCIES

| Tool | Purpose | Auto-download |
|------|---------|---------------|
| FFmpeg/FFprobe | Video processing | Yes (platform-specific), then updated by an admin (`docs/SERVER_TOOLS.md`) |
| YT-DLP | Remote video streaming | Yes |
| gallery-dl | Posts and files of social sites (`docs/GALLERY_DL.md`) | Yes (weekly) |
| ONNX models | Face recognition (Buffalo_L), embeddings, AI tagging | Yes (Hugging Face) |
| ImageMagick | Image conversion (optional) | No, manual install |

## COMMANDS

```bash
# Development
cargo vcpkg build                    # One-time: fetch native deps
cargo watch -c -w src -x "run --bin redseat-rust"

# Build
cargo build --release
cargo build --release --features gpu # Embeddings, tagging and face models on the GPU, see docs/EMBEDDINGS.md and docs/TAGGING.md

# Test
cargo test                           # Some tests need ffmpeg/yt-dlp

# Docker
docker pull neckaros/redseat-rust
docker run -v redseat_config:/root/.config/redseat -p 8080:8080 neckaros/redseat-rust
```

## ENV VARIABLES

| Variable | Purpose |
|----------|---------|
| `REDSEAT_SERVERID` | Force server ID |
| `REDSEAT_HOME` | Override cloud server URL |
| `REDSEAT_PORT` | Server port (default: 8080) |
| `REDSEAT_DIR` | Config directory |
| `REDSEAT_DOMAIN` | Custom domain `host[:port]` (disables direct HTTPS, reported to the cloud) |
| `REDSEAT_EXP_PORT` | Public port when it differs from the listening port |
| `REDSEAT_NOCERT` | Disable direct HTTPS (TLS handled by a proxy); plain HTTP only |
| `REDSEAT_PORT_FORWARDED` | Port forwarded manually: report public IPv4 for direct HTTPS |
| `REDSEAT_LAN_IPS` | Comma-separated LAN addresses to report for direct HTTPS (Docker) |
| `REDSEAT_EMBEDDINGS_CPU` | `true` keeps media embeddings on the CPU in a `gpu` build |
| `REDSEAT_EMBEDDINGS_THREADS` | CPU threads of the embedding model (default: up to 4) |
| `REDSEAT_TAGGING_CPU` | `true` keeps the AI tagging models on the CPU in a `gpu` build |
| `REDSEAT_FACES_CPU` | `true` keeps the face recognition models on the CPU in a `gpu` build |
| `REDSEAT_LOG_DEBUG` | `true` also prints what only helps to find a problem (`log_debug`): each call of a converter plugin, the `info` lines of plugins, FFmpeg commands and progress |
| `REDSEAT_TRAKT_CLIENT_ID` | Trakt application client ID; metadata requests to Trakt fail without it |

## SUBDIRECTORY AGENTS

- `src/model/AGENTS.md` - Face recognition, media lifecycle, store patterns
- `src/tools/AGENTS.md` - Recognition engine, video tools, encryption
