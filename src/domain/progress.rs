use tokio::sync::mpsc::Sender;

pub use rs_plugin_common_interfaces::domain::progress::{RsProgress, RsProgressType};

pub type RsProgressCallback = Option<Sender<RsProgress>>;
