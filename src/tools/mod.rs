use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub mod array_tools;
pub mod auth;
pub mod cache;
pub mod convert;
pub mod encryption;
pub mod file_tools;
pub mod http_tools;
pub mod image_tools;
pub use redseat_log as log;
pub use redseat_onnx::{model_files, onnx};
pub use redseat_process as process_tree;
pub use redseat_recognition as recognition;
pub mod scheduler;
pub mod serialization;
pub mod shared_runs;
pub use redseat_tagging as tagging;
pub mod video_tools;

pub mod text_tools;

pub mod serialization_tools;

pub mod clock;
pub use redseat_video::compression;
pub mod download_external_libs;
pub use redseat_embedding as embedding;
pub mod gallery_dl;
pub mod hls_session;
pub mod m3u_parser;
pub mod media_hls_session;
pub mod rar;
pub mod stream_slots;
pub mod temp_files;
pub mod test_sample;
pub mod zip_range;

pub fn get_time() -> Duration {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn theic() {
        assert_eq!(4284, 4284);
    }
}
