# MODEL LAYER - AGENTS.md

Business logic hub. Central `ModelController` orchestrates stores, plugins, and schedulers.

## STRUCTURE

```
model/
├── mod.rs              # ModelController: central state
├── medias.rs           # Media lifecycle: uploads, processing, encryption
├── people.rs           # Face recognition orchestration
├── store.rs            # SqliteStore wrapper
├── store/sql/          # Query builders, migrations
│   ├── mod.rs          # RsQueryBuilder, SqlWhereType abstractions
│   └── library/        # Per-library schema, numbered migrations
└── plugins/            # WASM plugin model definitions
```

## KEY FILES

| File | Purpose |
|------|---------|
| `people.rs` | Face detection pipeline, clustering (Chinese Whispers), person image fallback |
| `medias.rs` | `add_library_file`, `process_media`, encryption streams, deduplication |
| `store/sql/library/people.rs` | Face embedding storage, weighted search, cluster promotion |

## FACE RECOGNITION FLOW

```
Media Upload → process_media_faces()
    ├── Photo: detect faces directly
    └── Video: sample frames at strategic timestamps
           ↓
    Face Detection (ONNX) → Embedding Generation
           ↓
    Match against known people OR stage for clustering
           ↓
    cluster_unassigned_faces() [Chinese Whispers]
           ↓
    Auto-promote clusters (≥10 unique media) to Person
```

## MEDIA LIFECYCLE

```
Upload → written to the source → MD5 dedup check → Store
    ↓
process_media() spawns:
    ├── Thumbnail generation
    ├── FFprobe metadata extraction
    ├── Face detection (photos/videos)
    └── AI tag prediction
```

## DATABASE PATTERNS

- **Multi-DB**: Main `database.db` + per-library `db-{id}.db`
- **Migrations**: `include_bytes!`, `user_version` pragma tracking
- **Query Builder**: `RsQueryBuilder` with `SqlWhereType` enum (Equal, Like, In, Between, Custom)
- **Row Mapping**: Manual `row_to_*` functions, no ORM

## CONVENTIONS

- `*WithAction` wrappers for SSE sync events
- `*ForAdd`, `*ForUpdate`, `*ForInsert` variants for CRUD
- Pipe-separated strings for lists (`alt` names)
- `tokio::spawn` for background processing (watch for `.unwrap()`)

## GOTCHAS

- `FaceRecognitionService` is shared; each of its three model sessions has its own mutex, so concurrent scans queue per model
- `person_image` has recursive resolution (local → external → face crop)
- Encryption sits in the I/O paths: the server encrypts the libraries it protects (`library_crypt.rs`); files of a `crypt` library arrive already encrypted by the client
- 512-float embeddings stored in DB - can grow rapidly
