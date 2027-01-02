use derive_more::From;
use hyper::StatusCode;
use rs_plugin_common_interfaces::{
    RsRequest, domain::request_processing::MediaReadiness, request::RsRequestStatus,
};
use serde::Serialize;
use serde_with::{DisplayFromStr, serde_as};

use crate::{
    domain::{MediaElement, blocker::BlockerNeed, library::LibraryRole, media::Media},
    error::{ClientError, DuplicateClientError},
    plugins::sources::error::SourcesError,
    tools::image_tools::ImageError,
};

use super::{
    libraries::ServerLibraryForUpdate,
    users::{ConnectedUser, ServerUser, ServerUserForUpdate, UserRole},
};

pub type Result<T> = core::result::Result<T, Error>;

#[serde_as]
#[derive(Debug, Serialize, From, strum_macros::AsRefStr)]
pub enum Error {
    Other(String),

    //media
    InvalidIdForAction(String, String),
    UnableToConvertToRsIds(String, String),
    NoSourceForMedia,
    UnsupportedTypeForThumb,

    Duplicate(String, MediaElement),
    DuplicateMedia(Media),

    UnableToSignShareToken,

    UnableToParseEnum,

    ServiceError(String, Option<String>),

    NotFound(String),
    LibraryStoreNotFound,
    UserNotFound(String),
    TagNotFound(String),
    LibraryNotFound(String),
    LibraryNotFoundFor(String, String),
    LibraryStoreNotFoundFor(String, String),
    MediaNotFound(String),
    PersonNotFound(String),
    LibraryDeletionInProgress(String),
    /// Removing a model's tags from a library while the model is still assigned to it:
    /// the model's name.
    TaggingModelStillAssigned(String),
    /// The tag list of a tagging model can't be read: the model's name, and why.
    TaggingModelTagListUnavailable(String, String),
    /// A request on a tagging model's tags that can't be done: what is wrong.
    InvalidModelTag(String),
    /// Assigning a tagging model to a library that already has a model of the same id
    /// prefix (the same path or the same prefix): the name of the model already there.
    TaggingModelPrefixAssigned(String),
    LibraryEncryptionInProgress(String),
    LibraryEncryptionUnavailable(String),
    /// A conversion that would save less than its request's `min_gain`: the percent it
    /// saves. Its `canceled` progress is sent already.
    ConvertGainTooSmall(f32),
    InvalidLibraryEncryptionRequest(String),
    /// Something a client encrypted that the library can't take: the name of the error in
    /// the format (`WrongKey`, `WrongObject`...), or what is missing or in clear.
    InvalidEncryption(String),
    /// A change based on what another device changed meanwhile (a library's keyring, a
    /// media's record or file): the id.
    ChangedSinceRead(String),
    /// The id a client chose for a new media is another one's.
    MediaIdTaken(String),
    InvalidLibrarySettings(String),
    InvalidBackupSchedule(String),
    /// A password a backup can't be encrypted with: why.
    InvalidBackupPassword(String),
    /// A restore that can't be done: why.
    RestoreRefused(String),
    /// The same restore is at work.
    RestoreInProgress,
    /// What stopped a restore, for its status.
    RestoreFailed(crate::domain::backup::RestoreFailure, String),
    /// A site session that can't be stored: what is wrong with it.
    InvalidSiteSession(String),
    InvalidPaginationLimit {
        requested: u32,
        maximum: u32,
    },

    HeaderParseFail,
    UnableToGetFileStream,
    FileNotFound(String),

    //RsRequest
    UnableToFormatHeaders,
    InvalidRsRequestStatus(RsRequestStatus),
    /// A request a client asked to share that can't be (see `shared_requests`).
    RequestNotShareable(String),
    NeedFileSelection(RsRequest),
    /// Not readable now: a service must fetch it first, a person must act first, or it
    /// is being prepared. Answers 409 with the readiness as its body.
    NotReady(MediaReadiness),
    /// The work met something only a person can do (an anti-bot check, a sign-in): it
    /// waits for it (see `model::blockers`). A check answers 409 as a request waiting
    /// for the user does ([`Error::NotReady`]).
    Blocked(BlockerNeed),
    /// A link to store that isn't permanent, and no plugin can make it permanent.
    LinkCantBeKept(RsRequest),
    RequestNeedsModelControllerForResolution(RsRequest),
    RequestNeedsLibraryIdForResolution(RsRequest),

    CannotOpenDatabase,
    TxnCantCommitNoOpenTxn,
    CannotBeginTxnWithTxnFalse,
    CannotCommitTxnWithTxnFalse,

    NotServerConnected,
    ShareTokenInsufficient,
    InsufficientUserRole {
        user: ConnectedUser,
        role: UserRole,
    },
    InsufficientLibraryRole {
        user: ConnectedUser,
        library_id: String,
        role: LibraryRole,
    },
    UserGetNotAuth {
        user: ConnectedUser,
        requested_user: String,
    },
    UserListNotAuth {
        user: ConnectedUser,
    },
    UserUpdateNotAuthorized {
        user: ServerUser,
        update_user: ServerUserForUpdate,
    },
    UserRoleUpdateNotAuthOnlyAdmin,
    LibraryUpdateNotAuthorized {
        user: ServerUser,
        update_library: ServerLibraryForUpdate,
    },

    // -- Externals
    #[from]
    TokioRusqlite(#[serde_as(as = "DisplayFromStr")] tokio_rusqlite::Error),

    #[from]
    TokioIo(#[serde_as(as = "DisplayFromStr")] tokio::io::Error),
    #[from]
    Rusqlite(#[serde_as(as = "DisplayFromStr")] rusqlite::Error),
    #[from]
    Serde(#[serde_as(as = "DisplayFromStr")] serde_json::Error),
    #[from]
    Source(#[serde_as(as = "DisplayFromStr")] SourcesError),

    #[from]
    Image(#[serde_as(as = "DisplayFromStr")] ImageError),

    #[from]
    Reqwest(#[serde_as(as = "DisplayFromStr")] reqwest::Error),

    #[from]
    HeaderToStrError(#[serde_as(as = "DisplayFromStr")] http::header::ToStrError),
}

// region:    --- Error Boilerplate

impl core::fmt::Display for Error {
    fn fmt(&self, fmt: &mut core::fmt::Formatter) -> core::result::Result<(), core::fmt::Error> {
        write!(fmt, "{self:?}")
    }
}

impl std::error::Error for Error {}

// endregion: --- Error Boilerplate

/// What a failed request says, without its link: it can hold a token.
pub(super) fn request_message(error: &reqwest::Error) -> String {
    let message = error.to_string();
    match error.url() {
        Some(url) => message.replace(url.as_str(), "its link"),
        None => message,
    }
}

impl Error {
    /// What the error says to everyone who may see it (an event every reader of a
    /// library gets): an error holding a request says what its HTTP answer says, so the
    /// request's link, headers and cookies never leave the server; any other, its text.
    pub fn public_message(&self) -> String {
        match self {
            Error::NeedFileSelection(_)
            | Error::NotReady(_)
            | Error::LinkCantBeKept(_)
            | Error::RequestNeedsModelControllerForResolution(_)
            | Error::RequestNeedsLibraryIdForResolution(_) => {
                match self.client_status_and_error().1 {
                    ClientError::Custom { message } => message,
                    _ => "The request could not be processed".to_owned(),
                }
            }
            Error::Blocked(need) => super::blockers::waiting_message(need),
            Error::Reqwest(error) => request_message(error),
            other => format!("{other:#}"),
        }
    }

    pub fn client_status_and_error(&self) -> (StatusCode, ClientError) {
        #[allow(unreachable_patterns)]
        match self {
            Error::NotFound(_) => (StatusCode::NOT_FOUND, ClientError::NOT_FOUND),
            Error::FileNotFound(_) => (StatusCode::NOT_FOUND, ClientError::NOT_FOUND),
            Error::MediaNotFound(_) => (StatusCode::NOT_FOUND, ClientError::NOT_FOUND),
            Error::LibraryNotFound(_) => (StatusCode::NOT_FOUND, ClientError::NOT_FOUND),
            Error::TagNotFound(_) => (StatusCode::NOT_FOUND, ClientError::NOT_FOUND),
            Error::UserNotFound(_) => (StatusCode::NOT_FOUND, ClientError::NOT_FOUND),
            Error::LibraryDeletionInProgress(_) => (
                StatusCode::CONFLICT,
                ClientError::Custom {
                    message: "Library deletion already in progress".to_string(),
                },
            ),
            Error::TaggingModelStillAssigned(name) => (
                StatusCode::CONFLICT,
                ClientError::Custom {
                    message: format!(
                        "{name} is still assigned to this library: take it off the library first, then remove its tags"
                    ),
                },
            ),
            Error::TaggingModelTagListUnavailable(name, reason) => (
                StatusCode::CONFLICT,
                ClientError::Custom {
                    message: format!("The tag list of {name} can't be read: {reason}"),
                },
            ),
            Error::TaggingModelPrefixAssigned(name) => (
                StatusCode::CONFLICT,
                ClientError::Custom {
                    message: format!(
                        "{name}, a model writing the same tags, is already assigned to this library: take it off the library first"
                    ),
                },
            ),
            Error::InvalidModelTag(message) => (
                StatusCode::BAD_REQUEST,
                ClientError::Custom {
                    message: message.clone(),
                },
            ),
            Error::LibraryEncryptionInProgress(_) => (
                StatusCode::CONFLICT,
                ClientError::Custom {
                    message: "Library encryption migration already in progress".to_string(),
                },
            ),
            Error::LibraryEncryptionUnavailable(_) => (
                StatusCode::CONFLICT,
                ClientError::Custom {
                    message:
                        "Library files are temporarily unavailable during encryption maintenance"
                            .to_string(),
                },
            ),
            Error::InvalidLibraryEncryptionRequest(message) => (
                StatusCode::BAD_REQUEST,
                ClientError::Custom {
                    message: message.clone(),
                },
            ),
            Error::InvalidEncryption(reason) => (
                StatusCode::BAD_REQUEST,
                ClientError::INVALID_ENCRYPTION {
                    reason: reason.clone(),
                },
            ),
            Error::ChangedSinceRead(id) => (
                StatusCode::CONFLICT,
                ClientError::CHANGED_SINCE_READ { id: id.clone() },
            ),
            Error::MediaIdTaken(id) => (
                StatusCode::CONFLICT,
                ClientError::MEDIA_ID_TAKEN { id: id.clone() },
            ),
            Error::RequestNotShareable(message) => (
                StatusCode::BAD_REQUEST,
                ClientError::Custom {
                    message: message.clone(),
                },
            ),
            Error::InvalidLibrarySettings(message) => (
                StatusCode::BAD_REQUEST,
                ClientError::Custom {
                    message: message.clone(),
                },
            ),
            Error::InvalidSiteSession(message) => (
                StatusCode::BAD_REQUEST,
                ClientError::Custom {
                    message: message.clone(),
                },
            ),
            Error::InvalidBackupPassword(reason) => (
                StatusCode::BAD_REQUEST,
                ClientError::Custom {
                    message: format!("Invalid backup password: {reason}"),
                },
            ),
            Error::RestoreRefused(reason) => (
                StatusCode::BAD_REQUEST,
                ClientError::Custom {
                    message: format!("Unable to restore: {reason}"),
                },
            ),
            Error::RestoreInProgress => (
                StatusCode::CONFLICT,
                ClientError::Custom {
                    message: "The library is being restored".to_string(),
                },
            ),
            Error::InvalidBackupSchedule(schedule) => (
                StatusCode::BAD_REQUEST,
                ClientError::Custom {
                    message: format!(
                        "Invalid backup schedule '{schedule}'. Use five-field cron syntax in UTC"
                    ),
                },
            ),
            Error::InvalidPaginationLimit { requested, maximum } => (
                StatusCode::BAD_REQUEST,
                ClientError::Custom {
                    message: format!(
                        "Pagination limit {} exceeds the maximum of {}",
                        requested, maximum
                    ),
                },
            ),

            // Adding a source already in the library answers the media instead
            // (`download_library_url`): a duplicate left is a conflict.
            Self::Duplicate(id, element) => (
                StatusCode::CONFLICT,
                ClientError::DUPLICATE(DuplicateClientError {
                    id: id.to_string(),
                    element: element.to_owned(),
                }),
            ),

            Error::InvalidIdForAction(action, id) => (
                StatusCode::BAD_REQUEST,
                ClientError::Custom {
                    message: format!("Invalid id {} for {}", id, action),
                },
            ),

            Error::NeedFileSelection(_) => (
                StatusCode::CONFLICT,
                ClientError::Custom {
                    message: "File selection required".to_string(),
                },
            ),
            Error::Blocked(need) => (
                StatusCode::CONFLICT,
                ClientError::Custom {
                    message: super::blockers::waiting_message(need),
                },
            ),
            Error::NotReady(_) => (
                StatusCode::CONFLICT,
                ClientError::Custom {
                    message: "Not ready to read".to_string(),
                },
            ),
            Error::LinkCantBeKept(_) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                ClientError::Custom {
                    message: "This link can't be kept: no plugin can make it permanent".to_string(),
                },
            ),

            Error::ServiceError(_, _) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                ClientError::SERVICE_ERROR,
            ),
            Error::UnableToParseEnum => (
                StatusCode::INTERNAL_SERVER_ERROR,
                ClientError::SERVICE_ERROR,
            ),

            Error::NotServerConnected => (StatusCode::FORBIDDEN, ClientError::FORBIDDEN),
            Self::UserGetNotAuth {
                user: _,
                requested_user: _,
            } => (StatusCode::FORBIDDEN, ClientError::FORBIDDEN),
            Error::CannotOpenDatabase => (
                StatusCode::INTERNAL_SERVER_ERROR,
                ClientError::SERVICE_ERROR,
            ),
            Error::TxnCantCommitNoOpenTxn => (
                StatusCode::INTERNAL_SERVER_ERROR,
                ClientError::SERVICE_ERROR,
            ),
            Error::CannotBeginTxnWithTxnFalse => (
                StatusCode::INTERNAL_SERVER_ERROR,
                ClientError::SERVICE_ERROR,
            ),
            Error::CannotCommitTxnWithTxnFalse => (
                StatusCode::INTERNAL_SERVER_ERROR,
                ClientError::SERVICE_ERROR,
            ),
            Error::InsufficientUserRole { user: _, role: _ } => {
                (StatusCode::FORBIDDEN, ClientError::FORBIDDEN)
            }
            Error::InsufficientLibraryRole {
                user: _,
                library_id: _,
                role: _,
            } => (StatusCode::FORBIDDEN, ClientError::FORBIDDEN),
            Error::UserGetNotAuth {
                user: _,
                requested_user: _,
            } => (StatusCode::FORBIDDEN, ClientError::FORBIDDEN),
            Error::UserListNotAuth { user: _ } => (StatusCode::FORBIDDEN, ClientError::FORBIDDEN),
            Error::ShareTokenInsufficient => (StatusCode::FORBIDDEN, ClientError::FORBIDDEN),
            Error::UserUpdateNotAuthorized {
                user: _,
                update_user: _,
            } => (StatusCode::FORBIDDEN, ClientError::FORBIDDEN),
            Error::UserRoleUpdateNotAuthOnlyAdmin => {
                (StatusCode::FORBIDDEN, ClientError::FORBIDDEN)
            }
            Error::LibraryUpdateNotAuthorized {
                user: _,
                update_library: _,
            } => (StatusCode::FORBIDDEN, ClientError::FORBIDDEN),

            Error::Rusqlite(_) | Error::TokioRusqlite(_) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                ClientError::SERVICE_ERROR,
            ),
            Error::Serde(_) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                ClientError::SERVICE_ERROR,
            ),
            Error::Source(s) => s.client_status_and_error(),
            Error::Image(_) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                ClientError::SERVICE_ERROR,
            ),

            _ => (
                StatusCode::INTERNAL_SERVER_ERROR,
                ClientError::SERVICE_ERROR,
            ),
        }
    }
}
