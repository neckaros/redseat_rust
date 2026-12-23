use axum::Router;

pub use redseat_webrtc::{
    DispatcherSink, EstablishedPeer, EstablishedPeerSink, PeerRegistry, SignalingHandle,
    start_signaling,
};

use crate::server::ServerConfig;

pub fn start_from_config(config: &ServerConfig, router: Router) -> Option<SignalingHandle> {
    let server_id = config.id.clone().filter(|value| !value.is_empty())?;
    let token = config.token.clone().filter(|value| !value.is_empty())?;
    let url = config.get_signaling_url();
    start_signaling(server_id, token, url, router)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn signaling_url_comes_from_config_without_token() {
        let config: ServerConfig = serde_json::from_value(json!({
            "id": "server-1",
            "token": "a-secret-token-value",
            "redseat_home": "cloud.example",
            "signaling_url": "ws://127.0.0.1:9999/signaling"
        }))
        .unwrap();
        assert_eq!(config.get_signaling_url(), "ws://127.0.0.1:9999/signaling");
        assert!(!config.get_signaling_url().contains("a-secret-token-value"));
    }
}
