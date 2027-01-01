# TOOLS LAYER - AGENTS.md

Low-level utilities: AI inference, video processing, encryption, scheduling.

## STRUCTURE

```
tools/
├── recognition.rs      # ONNX face detection/embedding
├── video_tools.rs      # FFmpeg builder pattern
├── encryption.rs       # Re-exports the shared `redseat-crypto` crate
├── image_tools.rs      # Native + ImageMagick hybrid
├── scheduler/          # Background task engine
│   ├── mod.rs          # RsScheduler: 15s tick loop
│   ├── backup.rs       # Full/incremental backups
│   ├── face_recognition.rs  # Chunked processing
│   └── refresh.rs      # Trakt/IMDb metadata sync
├── convert/            # Format converters (HEIC, JXL, RAW)
├── gallery_dl/         # gallery-dl binary, site list, runs (docs/GALLERY_DL.md)
├── tagging/            # AI image tagging models (docs/TAGGING.md)
├── model_files.rs      # Pinned, SHA-256 checked model downloads (embedding, tagging)
└── video_tools/ytdl.rs # YT-DLP integration
```

## KEY FILES

| File | Purpose |
|------|---------|
| `recognition.rs` | ONNX sessions (Detection/Alignment/Recognition), model auto-download |
| `video_tools.rs` | `VideoCommandBuilder`, NVENC/libx264, progress parsing |

## FACE RECOGNITION ENGINE

```rust
FaceRecognitionService {
    detection_session: Arc<Mutex<DeviceSession>>,    // SCRFD model
    alignment_session: Arc<Mutex<DeviceSession>>,    // Face alignment
    recognition_session: Arc<Mutex<DeviceSession>>,  // ArcFace embedding
}
```

- **Model Provisioning**: Auto-downloads from Hugging Face (Buffalo_L)
- **Math**: Manual similarity transform, bilinear interpolation for ArcFace alignment
- **Threading**: `intra_threads(1)` to prevent CPU thrashing

## VIDEO TOOLS

```rust
let mut builder = VideoCommandBuilder::new(path).await;
builder.set_progress(sender);
builder.set_video_codec(codec, crf).await;  // NVENC when available
builder.add_overlay(overlay);
builder.run_file(dest).await?;
```

- **Hardware Accel**: `nvenc_support()` probes NVENC and CUDA once
- **Progress**: Parses `frame=` from FFmpeg stdout
- **Global Lock**: `FFMPEG_LOCK` protects binary path updates

## ENCRYPTION FORMAT (code in the shared `redseat-crypto` crate; change it there)

```
[16-byte IV][4-byte thumb_size][4-byte meta_size][32-byte mime][256-byte mime2][encrypted_data]
```

- Above: files of a `crypt` library, encrypted by the client, AES-256-CBC with PKCS7 padding
- Libraries the server protects: objects of the second version (`redseat_crypto::v2`, see `src/model/library_crypt.rs`); files of earlier servers, only read: a CTR nonce, then the data (`CtrDecryptReader`)

## SCHEDULER

```rust
RsScheduler {
    state: Arc<Mutex<RsSchedulerState>>,  // queue, running tasks and their tokens
    token: Arc<RwLock<Option<CancellationToken>>>,
}
// Ticks every 15 seconds
```

| Task | Notes |
|------|-------|
| BackupTask | Handles `.db` files + media |
| FaceRecognitionTask | Detection + clustering |
| RefreshTask | Incremental: tracks last update in `.txt` files |

## EXTERNAL BINARIES

| Binary | Auto-download | Sources |
|--------|---------------|---------|
| FFmpeg | Yes, when missing at startup | Newest release, never a fixed version: FFmpeg-Builds `latest` release, formerly BtbN (Win/Linux, asset picked from the GitHub API), evermeet.cx info JSON (macOS) |
| FFprobe | Yes | Same as FFmpeg |
| YT-DLP | Yes | GitHub releases |
| gallery-dl | Yes (weekly) | gdl-org/builds releases; site list from Codeberg |
| ONNX models | Yes | Hugging Face (Buffalo_L, embedding and tagging models) |

## GOTCHAS

- `FFMPEG_LOCK` is held for writing only while the binaries download; transcodes do not block each other
- Manual vision math in `recognition.rs` - error-prone vs OpenCV
- First run requires internet for model downloads
- `unsafe` blocks in `convert/heic.rs` for libheif bindings
