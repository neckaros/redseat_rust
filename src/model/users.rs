use std::{cmp::Ordering, str::FromStr};

use rs_plugin_common_interfaces::{MediaType, RsRequest, domain::rs_ids::RsIds};
use rusqlite::{
    ToSql,
    types::{FromSql, FromSqlError, FromSqlResult, ValueRef},
};
use serde::{Deserialize, Serialize};
use strum_macros::EnumString;

use crate::{
    domain::{
        library::{LibraryLimits, LibraryRole, LibraryType},
        view_progress::{ViewProgress, ViewProgressForAdd},
        watched::{Unwatched, Watched, WatchedForAdd, WatchedForDelete},
    },
    error::RsResult,
    routes::sse::SseEvent,
    tools::{
        auth::{ClaimsLocal, ClaimsLocalType},
        clock::now,
    },
};

use super::{
    ModelController,
    error::{Error, Result},
    history::{direct_history_ids, normalize_history_id},
    libraries::ServerLibraryForRead,
    medias::RsSort,
    store::sql::{SqlOrder, users::WatchedQuery},
};

#[derive(Debug, Serialize, Deserialize, PartialEq, Clone)]
#[serde(rename_all = "camelCase")]
pub enum ConnectedUser {
    Server(ServerUser),
    Guest(GuestUser),
    Share(ClaimsLocal),
    UploadKey(UploadKey),
    Anonymous,
    ServerAdmin,
}

impl ConnectedUser {
    pub fn is_registered(&self) -> bool {
        matches!(&self, ConnectedUser::Server(_))
    }
    pub fn check_registered(&self) -> Result<ServerUser> {
        if let ConnectedUser::Server(user) = &self {
            Ok(user.clone())
        } else {
            Err(Error::NotServerConnected)
        }
    }

    pub fn is_admin(&self) -> bool {
        if self == &ConnectedUser::ServerAdmin {
            true
        } else if let ConnectedUser::Server(user) = &self {
            user.is_admin()
        } else if let ConnectedUser::Share(claims) = &self {
            if claims.kind == ClaimsLocalType::Admin {
                true
            } else if let ClaimsLocalType::UserRole(role) = &claims.kind {
                role == &UserRole::Admin
            } else {
                false
            }
        } else {
            false
        }
    }

    pub fn check_upload_key(&self, library_id: &str) -> Result<&UploadKey> {
        if let ConnectedUser::UploadKey(key) = &self {
            if key.library == library_id {
                Ok(key)
            } else {
                Err(Error::ShareTokenInsufficient)
            }
        } else {
            Err(Error::NotServerConnected)
        }
    }

    pub fn user_id(&self) -> Result<String> {
        if let ConnectedUser::Server(user) = &self {
            Ok(user.id.clone())
        } else if let ConnectedUser::ServerAdmin = &self {
            Ok("admin".to_string())
        } else if let ConnectedUser::Guest(user) = &self {
            Ok(user.id.clone())
        } else {
            Err(Error::NotServerConnected)
        }
    }

    pub fn user_name(&self) -> Result<String> {
        if let ConnectedUser::Server(user) = &self {
            Ok(user.name.clone())
        } else if let ConnectedUser::Guest(user) = &self {
            Ok(user.name.clone())
        } else {
            Err(Error::NotServerConnected)
        }
    }
    pub fn check_role(&self, role: &UserRole) -> Result<()> {
        if self.is_admin() {
            Ok(())
        } else if let ConnectedUser::Share(claims) = &self {
            match &claims.kind {
                // The link of one file has no role: `check_file_role`.
                ClaimsLocalType::File(_, _) => Err(Error::ShareTokenInsufficient),
                ClaimsLocalType::RequestUrl(_) => Err(Error::ShareTokenInsufficient),
                ClaimsLocalType::SharedRequest(..) => Err(Error::ShareTokenInsufficient),
                ClaimsLocalType::UserRole(_) => Err(Error::ShareTokenInsufficient),
                ClaimsLocalType::Admin => Ok(()),
            }
        } else if let ConnectedUser::Server(user) = &self {
            if user.has_role(role) {
                Ok(())
            } else {
                Err(Error::InsufficientUserRole {
                    user: self.clone(),
                    role: role.clone(),
                })
            }
        } else {
            Err(Error::InsufficientUserRole {
                user: self.clone(),
                role: role.clone(),
            })
        }
    }
    pub fn check_library_role(&self, library_id: &str, role: LibraryRole) -> Result<LibraryLimits> {
        if self.is_admin() {
            Ok(LibraryLimits::init_with_user(self.user_id().ok()))
        } else if let ConnectedUser::Server(user) = &self {
            if let Some(limits) = user.has_library_role(&library_id, &role) {
                Ok(limits)
            } else {
                Err(Error::InsufficientLibraryRole {
                    user: self.clone(),
                    library_id: library_id.to_string(),
                    role: role.clone(),
                })
            }
        } else if let ConnectedUser::Share(_) = &self {
            // The link of one file has no role on its library: `check_file_role`.
            Err(Error::ShareTokenInsufficient)
        } else if let ConnectedUser::UploadKey(key) = &self {
            if key.library == library_id && role == LibraryRole::Write {
                Ok(LibraryLimits::default())
            } else {
                Err(Error::ShareTokenInsufficient)
            }
        } else {
            Err(Error::NotServerConnected)
        }
    }

    /// Replacing the file of a media: a user of the library. An upload key only adds.
    pub fn check_file_replacement(&self, library_id: &str) -> Result<()> {
        if let ConnectedUser::UploadKey(_) = self {
            return Err(Error::ShareTokenInsufficient);
        }
        self.check_library_role(library_id, LibraryRole::Write)?;
        Ok(())
    }

    /// The role on one file: also what a share link of that file is checked with, which
    /// only reads it.
    pub fn check_file_role(
        &self,
        library_id: &str,
        file_id: &str,
        role: LibraryRole,
    ) -> Result<()> {
        if self.is_admin() {
            Ok(())
        } else if let ConnectedUser::Server(user) = &self {
            if user.has_library_role(&library_id, &role).is_some() {
                Ok(())
            } else {
                Err(Error::InsufficientLibraryRole {
                    user: self.clone(),
                    library_id: library_id.to_string(),
                    role: role.clone(),
                })
            }
        } else if let ConnectedUser::Share(claims) = &self {
            match &claims.kind {
                ClaimsLocalType::File(library, id) => {
                    if library == library_id && id == file_id && role <= LibraryRole::Read {
                        Ok(())
                    } else {
                        Err(Error::ShareTokenInsufficient)
                    }
                }
                _ => Err(Error::ShareTokenInsufficient),
            }
        } else {
            Err(Error::NotServerConnected)
        }
    }

    /// [`Self::check_request_role`] for the request a file is stored as (a virtual
    /// library, a plugin's source), the file itself checked before: a share link of a file
    /// reads it too.
    pub fn check_file_request_role(&self, library_id: &str, request: &RsRequest) -> Result<()> {
        match self {
            ConnectedUser::Share(ClaimsLocal {
                kind: ClaimsLocalType::File(library, _),
                ..
            }) if library == library_id => Ok(()),
            _ => self.check_request_role(library_id, request),
        }
    }

    pub fn check_request_role(&self, library_id: &str, request: &RsRequest) -> Result<()> {
        if self.is_admin() {
            Ok(())
        } else if let ConnectedUser::Server(user) = &self {
            if user
                .has_library_role(library_id, &LibraryRole::Read)
                .is_some()
            {
                Ok(())
            } else {
                Err(Error::InsufficientLibraryRole {
                    user: self.clone(),
                    library_id: library_id.to_string(),
                    role: LibraryRole::Read,
                })
            }
        } else if let ConnectedUser::Share(claims) = &self {
            match &claims.kind {
                ClaimsLocalType::RequestUrl(url) => {
                    if *url == request.url {
                        Ok(())
                    } else {
                        Err(Error::ShareTokenInsufficient)
                    }
                }
                // Only the request it names, in its library.
                ClaimsLocalType::SharedRequest(library, id) => {
                    if library == library_id
                        && super::shared_requests::SHARED_REQUESTS.is(library, id, request)
                    {
                        Ok(())
                    } else {
                        Err(Error::ShareTokenInsufficient)
                    }
                }
                _ => Err(Error::ShareTokenInsufficient),
            }
        } else {
            Err(Error::NotServerConnected)
        }
    }

    pub fn has_hidden_library(&self, library_id: String) -> bool {
        match self {
            ConnectedUser::Server(user) => user.preferences.hidden_libraries.contains(&library_id),
            _ => false,
        }
    }
}

// region:    --- User Role
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, EnumString, Default)]
#[serde(rename_all = "camelCase")]
#[strum(serialize_all = "camelCase")]
pub enum UserRole {
    Admin,
    Read,
    Write,
    #[default]
    None,
}
impl From<u8> for &UserRole {
    fn from(level: u8) -> Self {
        if level < 9 {
            return &UserRole::None;
        } else if level < 20 {
            return &UserRole::Read;
        } else if level < 30 {
            return &UserRole::Write;
        } else if level == 254 {
            return &UserRole::Admin;
        }
        return &UserRole::None;
    }
}
impl From<&UserRole> for u8 {
    fn from(role: &UserRole) -> Self {
        match role {
            &UserRole::Admin => 254,
            &UserRole::Write => 20,
            &UserRole::Read => 10,
            &UserRole::None => 0,
        }
    }
}

impl PartialOrd for UserRole {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        let a = u8::from(self);
        let b = u8::from(other);
        Some(a.cmp(&b))
    }
}

impl FromSql for UserRole {
    fn column_result(value: ValueRef) -> FromSqlResult<Self> {
        String::column_result(value).and_then(|as_string| {
            let r = UserRole::from_str(&as_string).map_err(|_| FromSqlError::InvalidType);
            r
        })
    }
}

impl ToSql for UserRole {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        match self {
            UserRole::Admin => "admin".to_sql(),
            UserRole::Read => "read".to_sql(),
            UserRole::Write => "write".to_sql(),
            UserRole::None => "none".to_sql(),
        }
    }
}
// endregion: --- User Role

// region:    --- Preferences
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct ServerUserPreferences {
    #[serde(default = "default_hidden_libraries")]
    pub hidden_libraries: Vec<String>,
}
fn default_hidden_libraries() -> Vec<String> {
    Vec::new()
}
// endregion:    --- Preferences

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub struct ServerUserLibrariesRights {
    pub id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub kind: LibraryType,
    pub roles: Vec<LibraryRole>,
    pub limits: LibraryLimits,
}

impl ServerUserLibrariesRights {
    pub fn has_role(&self, role: &LibraryRole) -> bool {
        self.roles.iter().any(|r| r >= role)
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ServerUserLibrariesRightsWithUser {
    pub id: String,
    pub user_id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub kind: LibraryType,
    pub roles: Vec<LibraryRole>,
    pub limits: LibraryLimits,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ServerLibrariesRightsForAdd {
    pub library_id: String,
    pub user_id: String,
    pub roles: Vec<LibraryRole>,
    pub limits: LibraryLimits,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Default)]
pub struct ServerUser {
    pub id: String,
    pub name: String,
    pub role: UserRole,
    pub preferences: ServerUserPreferences,
    pub libraries: Vec<ServerUserLibrariesRights>,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Default)]
pub struct GuestUser {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub struct UploadKey {
    pub id: String,
    pub library: String,
    pub expiry: Option<i64>,
    #[serde(default)]
    pub tags: bool,
    #[serde(default)]
    pub people: bool,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct UploadKeyForCreate {
    pub library: String,
    pub expiry: Option<i64>,
    #[serde(default)]
    pub tags: bool,
    #[serde(default)]
    pub people: bool,
}

impl ServerUser {
    pub fn is_admin(&self) -> bool {
        matches!(&self.role, UserRole::Admin)
    }
    pub fn has_role(&self, role: &UserRole) -> bool {
        &self.role >= role
    }
    pub fn has_library_role(&self, library_id: &str, role: &LibraryRole) -> Option<LibraryLimits> {
        let libraries = &self.libraries.clone();
        let found = libraries.into_iter().find(|l| l.id == library_id);
        if let Some(found) = found {
            if found.has_role(role) {
                Some(found.limits.clone())
            } else {
                None
            }
        } else {
            None
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct InvitationRedeemer {
    pub code: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ServerUserForUpdate {
    pub id: String,
    pub name: Option<String>,
    pub role: Option<UserRole>,
    pub preferences: Option<ServerUserPreferences>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct HistoryQuery {
    #[serde(default)]
    pub sort: RsSort,
    #[serde(default)]
    pub order: SqlOrder,

    pub before: Option<i64>,
    pub after: Option<i64>,
    #[serde(default)]
    pub types: Vec<MediaType>,

    pub id: Option<RsIds>,

    pub page_key: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct ViewProgressQuery {
    #[serde(rename = "type")]
    pub kind: String,
    pub id: String,
}

impl ModelController {
    pub async fn hide_library(&self, library_id: String, user: &ConnectedUser) -> RsResult<()> {
        let server_user = user.check_registered()?;
        let mut preferences = server_user.preferences.clone();
        if !preferences.hidden_libraries.contains(&library_id) {
            preferences.hidden_libraries.push(library_id);
        }
        let update = ServerUserForUpdate {
            id: server_user.id.clone(),
            name: None,
            role: None,
            preferences: Some(preferences),
        };
        self.store.update_user(&server_user, update).await?;
        Ok(())
    }

    pub async fn unhide_library(&self, library_id: String, user: &ConnectedUser) -> RsResult<()> {
        let server_user = user.check_registered()?;
        let mut preferences = server_user.preferences.clone();
        preferences.hidden_libraries.retain(|id| id != &library_id);
        let update = ServerUserForUpdate {
            id: server_user.id.clone(),
            name: None,
            role: None,
            preferences: Some(preferences),
        };
        self.store.update_user(&server_user, update).await?;
        Ok(())
    }

    pub async fn get_watched(
        &self,
        query: HistoryQuery,
        user: &ConnectedUser,
        library_id: Option<String>,
    ) -> RsResult<Vec<Watched>> {
        user.check_role(&UserRole::Read)?;
        if matches!(user, ConnectedUser::ServerAdmin) {
            return Ok(vec![]);
        }
        let user_id = user.user_id()?;
        let progress_user = self
            .get_optional_library_mapped_user(library_id.as_deref(), user.user_id()?)
            .await
            .ok()
            .unwrap_or(user_id);
        let watcheds = self.store.get_watched(query, progress_user, vec![]).await?;
        Ok(watcheds)
    }

    pub async fn get_all_watched(&self, user: &ConnectedUser) -> RsResult<Vec<Watched>> {
        user.check_role(&UserRole::Admin)?;

        let watcheds = self.store.get_all_watched().await?;
        Ok(watcheds)
    }

    pub fn send_watched(&self, watched: Watched) {
        self.broadcast_sse(SseEvent::Watched(watched));
    }

    pub async fn add_watched(
        &self,
        mut watched: WatchedForAdd,
        user: &ConnectedUser,
        library_id: Option<String>,
    ) -> RsResult<()> {
        user.check_role(&UserRole::Read)?;
        watched.id = normalize_history_id(&watched.kind, watched.id);
        if watched.date <= 0 {
            return self
                .remove_watched(
                    WatchedForDelete {
                        kind: watched.kind,
                        ids: vec![watched.id],
                    },
                    user,
                    library_id,
                )
                .await;
        }

        let user_id = user.user_id()?;
        let modified = now().timestamp_millis() as u64;

        if let Some(library_id) = library_id {
            let all_ids = self
                .get_library_progress_merged_users(&library_id, user_id)
                .await?;
            for id in all_ids {
                let cleared = self.store.add_watched(watched.clone(), id.clone()).await?;
                self.send_watched(Watched {
                    kind: watched.kind.clone(),
                    id: watched.id.clone(),
                    user_ref: Some(id),
                    date: watched.date,
                    modified,
                });
                self.send_view_progress_cleared(cleared, modified);
            }
        } else {
            let cleared = self
                .store
                .add_watched(watched.clone(), user_id.clone())
                .await?;
            self.send_watched(Watched {
                kind: watched.kind.clone(),
                id: watched.id.clone(),
                user_ref: Some(user_id),
                date: watched.date,
                modified,
            });
            self.send_view_progress_cleared(cleared, modified);
        }
        Ok(())
    }

    /// Marking as watched removes the resume position: tell the user's devices
    /// with a `view_progress` event whose `progress` is 0.
    fn send_view_progress_cleared(&self, cleared: Option<ViewProgress>, modified: u64) {
        if let Some(cleared) = cleared {
            self.send_view_progress(ViewProgress {
                progress: 0,
                modified,
                ..cleared
            });
        }
    }

    pub fn send_unwatched(&self, unwatched: Unwatched) {
        self.broadcast_sse(SseEvent::Unwatched(unwatched));
    }

    /// Removes watched entries. Tries all provided IDs and emits a single SSE event with all IDs.
    pub async fn remove_watched(
        &self,
        mut watched: WatchedForDelete,
        user: &ConnectedUser,
        library_id: Option<String>,
    ) -> RsResult<()> {
        user.check_role(&UserRole::Read)?;
        watched.ids = watched
            .ids
            .into_iter()
            .map(|id| normalize_history_id(&watched.kind, id))
            .collect();
        let user_id = user.user_id()?;
        let modified = now().timestamp_millis() as u64;

        if let Some(library_id) = library_id {
            let all_user_ids = self
                .get_library_progress_merged_users(&library_id, user_id)
                .await?;
            for uid in all_user_ids {
                self.store
                    .delete_watched(watched.kind.clone(), watched.ids.clone(), uid.clone())
                    .await?;
                // Emit single SSE with all IDs for client matching
                self.send_unwatched(Unwatched {
                    kind: watched.kind.clone(),
                    ids: watched.ids.clone(),
                    user_ref: Some(uid.clone()),
                    modified,
                });
            }
        } else {
            self.store
                .delete_watched(watched.kind.clone(), watched.ids.clone(), user_id.clone())
                .await?;
            // Emit single SSE with all IDs for client matching
            self.send_unwatched(Unwatched {
                kind: watched.kind.clone(),
                ids: watched.ids.clone(),
                user_ref: Some(user_id.clone()),
                modified,
            });
        }
        Ok(())
    }

    pub fn send_view_progress(&self, progress: ViewProgress) {
        self.broadcast_sse(SseEvent::ViewProgress(progress));
    }

    pub async fn add_view_progress(
        &self,
        mut progress: ViewProgressForAdd,
        user: &ConnectedUser,
        library_id: Option<String>,
    ) -> RsResult<()> {
        user.check_role(&UserRole::Read)?;
        progress.id = normalize_history_id(&progress.kind, progress.id);

        let user_id = user.user_id()?;
        if let Some(library_id) = library_id {
            let all_ids = self
                .get_library_progress_merged_users(&library_id, user_id)
                .await?;
            for id in all_ids {
                let saved = self.store.add_view_progress(progress.clone(), id).await?;
                self.send_view_progress(saved);
            }
        } else {
            let saved = self
                .store
                .add_view_progress(progress.clone(), user_id)
                .await?;
            self.send_view_progress(saved);
        }
        Ok(())
    }

    pub async fn get_view_progress(
        &self,
        ids: RsIds,
        user: &ConnectedUser,
        library_id: Option<String>,
    ) -> RsResult<Option<ViewProgress>> {
        if matches!(user, ConnectedUser::ServerAdmin) {
            return Ok(None);
        }

        user.check_role(&UserRole::Read)?;
        let user_id = user.user_id()?;
        let progress_user = self
            .get_optional_library_mapped_user(library_id.as_deref(), user.user_id()?)
            .await
            .ok()
            .unwrap_or(user_id);
        let progress = self.store.get_view_progess(ids, progress_user).await?;
        Ok(progress)
    }

    pub async fn get_view_progress_by_id(
        &self,
        id: String,
        user: &ConnectedUser,
    ) -> RsResult<Option<ViewProgress>> {
        let media_id = direct_history_ids(id)?;
        self.get_view_progress(media_id, user, None).await
    }

    pub async fn get_all_view_progress(
        &self,
        query: HistoryQuery,
        user: &ConnectedUser,
        library_id: Option<String>,
    ) -> RsResult<Vec<ViewProgress>> {
        if matches!(user, ConnectedUser::ServerAdmin) {
            return Ok(vec![]);
        }

        user.check_role(&UserRole::Read)?;
        let user_id = user.user_id()?;
        let progress_user = self
            .get_optional_library_mapped_user(library_id.as_deref(), user.user_id()?)
            .await
            .ok()
            .unwrap_or(user_id);
        let progresses = self
            .store
            .get_all_view_progress(query, progress_user)
            .await?;
        Ok(progresses)
    }

    pub async fn get_upload_key(&self, key: String) -> RsResult<UploadKey> {
        Ok(self.store.get_upload_key(key).await?)
    }

    pub async fn get_upload_keys(
        &self,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Vec<UploadKey>> {
        requesting_user.check_role(&UserRole::Admin)?;
        Ok(self.store.get_upload_keys().await?)
    }

    pub async fn add_upload_key(
        &self,
        params: UploadKeyForCreate,
        requesting_user: &ConnectedUser,
    ) -> RsResult<UploadKey> {
        requesting_user.check_role(&UserRole::Admin)?;
        let key = UploadKey {
            id: nanoid::nanoid!(),
            library: params.library,
            expiry: params.expiry,
            tags: params.tags,
            people: params.people,
        };
        self.store.add_upload_key(key.clone()).await?;
        Ok(key)
    }

    pub async fn remove_upload_key(
        &self,
        key_id: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<()> {
        requesting_user.check_role(&UserRole::Admin)?;
        self.store.remove_upload_key(key_id.to_string()).await?;
        Ok(())
    }

    pub async fn redeem_invitation(&self, code: String, user: ConnectedUser) -> RsResult<String> {
        let connected_user = match user {
            ConnectedUser::Server(u) => Ok(u),
            ConnectedUser::Guest(u) => {
                let creation_user = ServerUser {
                    id: u.id,
                    name: u.name,
                    role: UserRole::Read,
                    ..Default::default()
                };
                self.add_user(creation_user, &ConnectedUser::ServerAdmin)
                    .await
            }
            _ => Err(Error::UserGetNotAuth {
                user: user.clone(),
                requested_user: "Connected".to_string(),
            }),
        }?;
        let invitation = self
            .store
            .get_library_invitation(code.clone())
            .await?
            .ok_or(Error::NotFound(format!(
                "Library invitation not found: {}",
                code
            )))?;
        let library_id = invitation.library.clone();
        self.store
            .add_library_rights(
                invitation.library,
                connected_user.id,
                invitation.roles,
                invitation.limits,
            )
            .await?;

        self.store.remove_library_invitation(code).await?;

        Ok(library_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_role() {
        assert_eq!(UserRole::Read < UserRole::Write, true);
        assert_eq!(UserRole::Write < UserRole::Admin, true);
        assert_eq!(UserRole::None < UserRole::Read, true);
        assert_eq!(UserRole::Admin > UserRole::Write, true);
        assert_eq!(UserRole::Write > UserRole::Read, true);
        assert_eq!(UserRole::Read > UserRole::None, true);
    }

    #[test]
    fn the_share_link_of_a_file_only_reads_that_file() {
        let share = |kind| {
            ConnectedUser::Share(ClaimsLocal {
                cr: "test".to_string(),
                kind,
                exp: 0,
            })
        };
        let file = share(ClaimsLocalType::File("library".into(), "media".into()));
        for role in [UserRole::Read, UserRole::Write, UserRole::Admin] {
            assert!(file.check_role(&role).is_err());
        }
        for role in [LibraryRole::Read, LibraryRole::Write, LibraryRole::Admin] {
            assert!(file.check_library_role("library", role.clone()).is_err());
            let own = file.check_file_role("library", "media", role.clone());
            assert_eq!(own.is_ok(), role == LibraryRole::Read);
        }
        for (library, media) in [("library", "another"), ("another", "media")] {
            let other = file.check_file_role(library, media, LibraryRole::Read);
            assert!(other.is_err());
        }
        // The request its file is stored as, never one it is given.
        let request = RsRequest::from_url("https://files.example/1.mp4");
        assert!(file.check_request_role("library", &request).is_err());
        assert!(file.check_file_request_role("library", &request).is_ok());
        assert!(file.check_file_request_role("another", &request).is_err());
        let admin = share(ClaimsLocalType::Admin);
        assert!(admin.check_role(&UserRole::Admin).is_ok());
    }
}
