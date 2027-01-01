use std::{
    sync::{Arc, PoisonError},
    time::SystemTimeError,
};

use crate::{
    domain::MediaElement,
    plugins::sources::error::SourcesError,
    tools::{
        image_tools,
        log::{LogServiceType, log_error},
    },
};
use axum::{
    Json,
    extract::multipart,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use derive_more::From;
use nanoid::nanoid;
use ndarray::ShapeError;
use rs_plugin_common_interfaces::{CredentialType, ImageType};
use serde::{Deserialize, Serialize};
use serde_json::json;
use serde_with::{DisplayFromStr, serde_as};
use webp::WebPEncodingError;

pub type Result<T> = core::result::Result<T, Error>;
pub type RsResult<T> = Result<T>;
pub type RsError = Error;

#[serde_as]
#[derive(Debug, Serialize, From, strum_macros::AsRefStr)]
#[serde(tag = "type", content = "data")]
pub enum Error {
    Error(String),
    Message(String),
    InvalidParams(String),
    LoginFail,

    NotFound(String),
    NotFoundPerson(String),

    NotImplemented(String),

    UnavailableForCryptedLibraries,
    CryptError(String),
    TimeCreationError,
    TraktTooManyUpdates,

    // Server Error
    InvalidPublicKey,
    InvalidPrivateKey,

    // Range Error
    InvalidRangeHeader,
    NoRangeHeader,
    /// The range asks for no byte of the file, of this size.
    RangeNotSatisfiable(u64),

    BackupProcessNotFound(String),

    BackupNotFound(String, String),
    BackupFileNotFound(String),

    CorruptedImage,
    HeifErrorCode(i32),

    // Prediction Error
    NoModelFound,
    ModelMappingNotFound,
    ModelNotFound(String),

    // Plugins Error
    PluginNotFound(String),
    PluginUnsupportedCall(String, String),
    PluginUnsupportedCredentialType(CredentialType, Option<CredentialType>),
    PluginError(i32, String),
    PluginTimeout(String, String),

    // -- Convert
    CouldNotFindConvertor(String, String),
    ConversionFailed(String, String),

    // -- Auth errors.
    Forbiden,
    AuthFail,
    ServerNotYetRegistered,
    ServerAlreadyRegistered,
    ServerAlreadyOwned,
    AuthFailNoAuthTokenCookie,
    AuthFailTokenWrongFormat,
    AuthFailInvalidToken,
    AuthFailExpiredToken,
    AuthFailNotForThisServer,

    // -- Model errors.
    TicketDeleteFailIdNotFound {
        id: u64,
    },

    // -- Database errors.
    UnableToOpenDatabase,
    StoreError,

    // -- Backup errors.
    LibraryIdNeededForMediaBackup,

    // -- Servers errors.
    ChannelStreamUnavailable(String),
    /// Not available yet (a download still to finish): 503 with the message.
    ServiceUnavailable(String),
    ServerNoServerId,
    ServerMalformatedConfigFile,
    ServerUnableToAccessServerLocalFolder,
    ServerFileNotFound,

    ServerInvalidUrl,

    GenericRedseatError,

    //Images
    ImageNotFound(String, String),
    ImageRemoteNotFound(String, String, String),
    ImageRemoteKindNotAvailable(ImageType, String, String),

    // -- Externals
    #[from]
    Model(#[serde_as(as = "DisplayFromStr")] crate::model::error::Error),

    #[from]
    Io(#[serde_as(as = "DisplayFromStr")] std::io::Error),

    #[from]
    Source(#[serde_as(as = "DisplayFromStr")] SourcesError),

    #[from]
    Serde(#[serde_as(as = "DisplayFromStr")] serde_json::Error),

    #[from]
    ORT(#[serde_as(as = "DisplayFromStr")] ort::Error),

    #[from]
    Image(#[serde_as(as = "DisplayFromStr")] image::ImageError),

    #[from]
    RsImage(#[serde_as(as = "DisplayFromStr")] image_tools::ImageError),

    #[from]
    Multipart(#[serde_as(as = "DisplayFromStr")] multipart::MultipartError),
    #[from]
    Reqwest(#[serde_as(as = "DisplayFromStr")] reqwest::Error),

    #[from]
    NdShapeError(#[serde_as(as = "DisplayFromStr")] ShapeError),

    #[from]
    YtDl(#[serde_as(as = "DisplayFromStr")] youtube_dl::Error),

    #[from]
    SystemnTime(#[serde_as(as = "DisplayFromStr")] SystemTimeError),

    #[from]
    Extism(#[serde_as(as = "DisplayFromStr")] extism::Error),

    #[from]
    Zip(#[serde_as(as = "DisplayFromStr")] zip::result::ZipError),

    #[from]
    Trash(#[serde_as(as = "DisplayFromStr")] trash::Error),

    #[from]
    InvalidHeaderValue(#[serde_as(as = "DisplayFromStr")] http::header::InvalidHeaderValue),
    #[from]
    ExifError(#[serde_as(as = "DisplayFromStr")] exif::Error),

    #[from]
    ChronoParseError(#[serde_as(as = "DisplayFromStr")] chrono::ParseError),

    #[from]
    TryFromSlideError(#[serde_as(as = "DisplayFromStr")] std::array::TryFromSliceError),

    #[from]
    TaskJoinError(#[serde_as(as = "DisplayFromStr")] tokio::task::JoinError),

    #[from]
    RsIdsError(
        #[serde_as(as = "DisplayFromStr")] rs_plugin_common_interfaces::domain::rs_ids::RsIdsError,
    ),
}

impl From<WebPEncodingError> for RsError {
    fn from(error: WebPEncodingError) -> Self {
        image_tools::ImageError::UnableToEncodeWebp((error as i32).to_string()).into()
    }
}

impl From<redseat_crypto::Error> for Error {
    fn from(error: redseat_crypto::Error) -> Self {
        Error::Error(format!("Encryption error: {error}"))
    }
}

impl From<&str> for Error {
    fn from(error: &str) -> Self {
        Error::Error(error.to_string())
    }
}

// region:    --- Error Boilerplate
impl core::fmt::Display for Error {
    fn fmt(&self, fmt: &mut core::fmt::Formatter) -> core::result::Result<(), core::fmt::Error> {
        write!(fmt, "{self:?}")
    }
}

impl std::error::Error for Error {}
// endregion: --- Error Boilerplate
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let nanoid = nanoid!();
        log_error(LogServiceType::Other, format!("{:?}", self));
        // Not ready to read: the readiness itself is the body.
        if let Self::Model(crate::model::error::Error::NotReady(readiness)) = &self {
            let mut response = (StatusCode::CONFLICT, Json(json!(readiness))).into_response();
            response.extensions_mut().insert(Arc::new(self));
            return response;
        }
        // Waiting for an anti-bot check: as a request waiting for the user to pass it,
        // the check's link alone.
        if let Self::Model(crate::model::error::Error::Blocked(
            crate::domain::blocker::BlockerNeed::Verify { url, .. },
        )) = &self
        {
            let request = crate::model::blockers::waiting_for_check(
                rs_plugin_common_interfaces::RsRequest::from_url(url),
                url,
            );
            let readiness = rs_plugin_common_interfaces::domain::request_processing::MediaReadiness::RequireUser { request };
            let mut response = (StatusCode::CONFLICT, Json(json!(readiness))).into_response();
            response.extensions_mut().insert(Arc::new(self));
            return response;
        }
        let (status_code, client_error) = self.client_status_and_error();

        // -- If client error, build the new reponse.
        let error_json = json!({
            "error": {
                "value": client_error,
                "reqUuid": nanoid.to_string(),
            }
        });

        let mut error_response = (status_code, Json(error_json)).into_response();

        // Insert the Error into the reponse.
        error_response.extensions_mut().insert(Arc::new(self));

        error_response
    }
}

// Session builder methods hand the builder back inside their error.
impl From<ort::Error<ort::session::builder::SessionBuilder>> for Error {
    fn from(error: ort::Error<ort::session::builder::SessionBuilder>) -> Self {
        Self::ORT(error.into())
    }
}

impl From<crate::tools::embedding::EmbeddingError> for Error {
    fn from(error: crate::tools::embedding::EmbeddingError) -> Self {
        Self::Error(error.to_string())
    }
}

impl From<crate::tools::tagging::TaggingError> for Error {
    fn from(error: crate::tools::tagging::TaggingError) -> Self {
        match error {
            crate::tools::tagging::TaggingError::TagListNotFound(_) => Self::ModelMappingNotFound,
            error => Self::Error(error.to_string()),
        }
    }
}

impl From<redseat_recognition::RecognitionError> for Error {
    fn from(error: redseat_recognition::RecognitionError) -> Self {
        match error {
            redseat_recognition::RecognitionError::Io(error) => Self::Io(error),
            redseat_recognition::RecognitionError::Reqwest(error) => Self::Reqwest(error),
            redseat_recognition::RecognitionError::Shape(error) => Self::NdShapeError(error),
            error => Self::Error(error.to_string()),
        }
    }
}

impl From<redseat_direct::DirectError> for Error {
    fn from(error: redseat_direct::DirectError) -> Self {
        Self::Error(error.to_string())
    }
}

impl From<redseat_video::VideoToolsError> for Error {
    fn from(error: redseat_video::VideoToolsError) -> Self {
        match error {
            redseat_video::VideoToolsError::InvalidParams(message) => Self::InvalidParams(message),
            redseat_video::VideoToolsError::Io(error) => Self::Io(error),
            redseat_video::VideoToolsError::Reqwest(error) => Self::Reqwest(error),
            redseat_video::VideoToolsError::SerdeJson(error) => Self::Serde(error),
            redseat_video::VideoToolsError::Join(error) => Self::TaskJoinError(error),
            error => Self::Error(error.to_string()),
        }
    }
}

impl Error {
    pub fn client_status_and_error(&self) -> (StatusCode, ClientError) {
        #[allow(unreachable_patterns)]
        match self {
            Self::NotFound(_) => (StatusCode::NOT_FOUND, ClientError::NOT_FOUND),

            Self::InvalidParams(message) => (
                StatusCode::BAD_REQUEST,
                ClientError::Custom {
                    message: message.clone(),
                },
            ),

            Self::UnavailableForCryptedLibraries => (
                StatusCode::UNPROCESSABLE_ENTITY,
                ClientError::NOT_FOR_CRYPTED_LIBRARY,
            ),

            Self::RangeNotSatisfiable(size) => (
                StatusCode::RANGE_NOT_SATISFIABLE,
                ClientError::Custom {
                    message: format!("The range is outside the file ({size} bytes)"),
                },
            ),

            Self::LoginFail => (StatusCode::FORBIDDEN, ClientError::LOGIN_FAIL),
            Self::Model(err) => err.client_status_and_error(),
            // -- Auth.
            Self::ServerAlreadyRegistered => (
                StatusCode::FORBIDDEN,
                ClientError::SERVER_ALREADY_REGISTERED,
            ),
            Self::ServerAlreadyOwned => (StatusCode::FORBIDDEN, ClientError::SERVER_ALREADY_OWNED),
            Self::Forbiden => (StatusCode::FORBIDDEN, ClientError::FORBIDDEN),
            Self::AuthFailNoAuthTokenCookie
            | Self::AuthFail
            | Self::AuthFailTokenWrongFormat
            | Self::AuthFailInvalidToken
            | Self::AuthFailNotForThisServer => (StatusCode::UNAUTHORIZED, ClientError::NO_AUTH),
            Self::AuthFailExpiredToken => (StatusCode::UNAUTHORIZED, ClientError::TOKEN_EXPIRED),

            Self::ChannelStreamUnavailable(message) => (
                StatusCode::BAD_GATEWAY,
                ClientError::Custom {
                    message: message.clone(),
                },
            ),
            Self::ServiceUnavailable(message) => (
                StatusCode::SERVICE_UNAVAILABLE,
                ClientError::Custom {
                    message: message.clone(),
                },
            ),

            // -- Model.
            Self::TicketDeleteFailIdNotFound { .. } => {
                (StatusCode::BAD_REQUEST, ClientError::INVALID_PARAMS)
            }
            // -- Plugin
            Self::PluginError(code, error) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                ClientError::PLUGIN {
                    code: code.clone(),
                    message: error.to_string(),
                },
            ),
            Self::PluginTimeout(plugin, function) => (
                StatusCode::GATEWAY_TIMEOUT,
                ClientError::Custom {
                    message: format!("Plugin {plugin} timed out while calling {function}"),
                },
            ),
            // -- Prediction
            Self::NoModelFound => (StatusCode::NOT_FOUND, ClientError::NOT_FOUND),
            Self::Model(model_error) => model_error.client_status_and_error(),
            Self::Source(source_error) => source_error.client_status_and_error(),
            // -- Fallback.
            _ => (
                StatusCode::INTERNAL_SERVER_ERROR,
                ClientError::SERVICE_ERROR,
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_stream_unavailable_is_reported_as_bad_gateway() {
        let (status, client_error) =
            Error::ChannelStreamUnavailable("source failed".to_string()).client_status_and_error();

        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert!(matches!(
            client_error,
            ClientError::Custom { message } if message == "source failed"
        ));
    }

    #[test]
    fn plugin_timeout_is_reported_as_gateway_timeout() {
        let (status, client_error) =
            Error::PluginTimeout("pcloud".to_string(), "download_request".to_string())
                .client_status_and_error();

        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
        assert!(matches!(
            client_error,
            ClientError::Custom { message }
                if message == "Plugin pcloud timed out while calling download_request"
        ));
    }

    #[tokio::test]
    async fn a_duplicate_is_a_conflict_with_its_duplicate_body() {
        let existing = crate::domain::media::Media {
            id: "m1".to_string(),
            ..Default::default()
        };
        let error: Error =
            crate::model::error::Error::Duplicate("m1".to_string(), MediaElement::Media(existing))
                .into();
        let response = error.into_response();

        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let value = &body["error"]["value"];
        assert_eq!(value["type"], "DUPLICATE");
        assert_eq!(value["id"], "m1");
        assert_eq!(value["element"]["media"]["id"], "m1");
    }

    #[tokio::test]
    async fn waiting_for_a_check_answers_as_a_request_waiting_for_the_user() {
        let error: Error =
            crate::model::error::Error::Blocked(crate::domain::blocker::BlockerNeed::Verify {
                domain: "a.example".into(),
                url: "https://www.a.example/check".into(),
            })
            .into();
        let response = error.into_response();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["state"], "requireUser");
        let request = &body["request"];
        assert_eq!(request["status"], "requireUser");
        assert_eq!(request["url"], "https://www.a.example/check");
        assert_eq!(request["requireUser"]["action"], "verify");
        assert_eq!(request["requireUser"]["url"], "https://www.a.example/check");

        // A sign-in says what it waits for.
        let error: Error =
            crate::model::error::Error::Blocked(crate::domain::blocker::BlockerNeed::SignIn {
                plugin: "p1".into(),
                credential: None,
                reason: None,
            })
            .into();
        let (status, client_error) = error.client_status_and_error();
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(matches!(
            client_error,
            ClientError::Custom { message } if message == "Waiting for a sign-in for the plugin p1"
        ));
    }
}

#[derive(Debug, Serialize, Deserialize, strum_macros::AsRefStr)]
#[serde(tag = "type")]
#[allow(non_camel_case_types)]
pub enum ClientError {
    LOGIN_FAIL,
    NO_AUTH,
    TOKEN_EXPIRED,
    FORBIDDEN,
    SERVER_ALREADY_REGISTERED,
    SERVER_ALREADY_OWNED,
    NOT_FOUND,
    NOT_FOR_CRYPTED_LIBRARY,
    INVALID_PARAMS,
    SERVICE_ERROR,
    Custom {
        message: String,
    },
    DUPLICATE(DuplicateClientError),
    PLUGIN {
        code: i32,
        message: String,
    },
    /// What was sent isn't encrypted as the library's keyring says.
    INVALID_ENCRYPTION {
        reason: String,
    },
    /// Another device changed it first: to read again before the change.
    CHANGED_SINCE_READ {
        id: String,
    },
    MEDIA_ID_TAKEN {
        id: String,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DuplicateClientError {
    pub id: String,
    pub element: MediaElement,
}

impl Error {
    pub fn from_code(code: i32) -> Error {
        if code != 404 {
            Error::NotFound("Unable to find".to_string())
        } else if code != 401 {
            Error::AuthFailExpiredToken
        } else if code != 403 {
            Error::Forbiden
        } else {
            Error::Error(format!("Plugin error: {}", code))
        }
    }
}
