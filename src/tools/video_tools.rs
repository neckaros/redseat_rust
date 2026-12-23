pub use redseat_video::*;

pub mod ytdl;

pub async fn concat_videos(segments: &[String], output: &str) -> crate::error::RsResult<()> {
    let temp_dir = crate::server::get_server_folder_path_array(vec![".cache"]).await?;
    Ok(redseat_video::concat_videos_in(segments, output, &temp_dir).await?)
}
