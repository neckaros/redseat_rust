use crate::{
    model::{ModelController, tags::TagQuery},
    tools::log::{LogServiceType, log_info},
};
use rusqlite::{
    ToSql, params,
    types::{FromSql, FromSqlError, FromSqlResult, ToSqlOutput, ValueRef},
};
use std::path::PathBuf;
use tokio_rusqlite::Connection;

use super::Result;

pub mod account_people;
pub mod books;
pub mod channels;
pub mod deleted;
pub mod embeddings;
pub mod entity_people;
pub mod episodes;
pub mod gps_repair;
pub mod media_progress;
pub mod media_ratings;
pub mod medias;
pub mod movie;
pub mod people;
pub mod person_follows;
pub mod person_lookups;
pub mod request_processing;
pub mod series;
pub mod stats;
pub mod tagging;
pub mod tags;

pub struct SqliteLibraryStore {
    connection: Connection,
}

/// Undoes migration 78, for the tests that bring a library back to an older version: a column
/// can't be added twice.
#[cfg(test)]
pub(crate) const UNDO_MEDIA_RECORD: &str = concat!(
    "DROP TRIGGER modified_medias;
     ALTER TABLE medias DROP COLUMN record;
     ALTER TABLE medias DROP COLUMN recordv;",
    include_str!("060 - OPTIONAL MOVIE MEDIA DELETE.sql")
);

// Constructor
impl SqliteLibraryStore {
    /// Runs `sql` as it is. For tests only.
    #[cfg(test)]
    pub async fn execute_batch(&self, sql: &'static str) -> Result<()> {
        Ok(self
            .connection
            .call(move |conn| Ok(conn.execute_batch(sql)?))
            .await?)
    }

    pub async fn new(connection: Connection) -> Result<Self> {
        let new = Self { connection };
        new.migrate().await?;
        Ok(new)
    }

    pub(crate) async fn create_database_snapshot(&self, path: PathBuf) -> Result<()> {
        let snapshot_path = path.to_string_lossy().into_owned();
        self.connection
            .call(move |connection| {
                connection.execute("VACUUM INTO ?1", [snapshot_path])?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    pub async fn migrate(&self) -> Result<usize> {
        let (initial_version, version) = self
            .connection
            .call(|conn| {
                let mut version =
                    conn.query_row("SELECT user_version FROM pragma_user_version;", [], |row| {
                        let version: usize = row.get(0)?;
                        Ok(version)
                    })?;
                let initial_version = version.clone();
                if version < 28 {
                    let initial = String::from_utf8_lossy(include_bytes!("001 - INITIAL.sql"));
                    conn.execute_batch(&initial)?;
                    version = 28;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }
                if version < 29 {
                    let initial = String::from_utf8_lossy(include_bytes!("029 - TAGPATH.sql"));
                    conn.execute_batch(&initial)?;
                    version = 29;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }

                if version < 30 {
                    let initial =
                        String::from_utf8_lossy(include_bytes!("030 - INSERT TRIGGERS.sql"));
                    conn.execute_batch(&initial)?;
                    version = 30;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }

                if version < 31 {
                    let initial = String::from_utf8_lossy(include_bytes!("031 - MEDIAS INDEX.sql"));
                    conn.execute_batch(&initial)?;
                    version = 31;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }

                if version < 32 {
                    let initial = String::from_utf8_lossy(include_bytes!("032 - PROGRESS.sql"));
                    conn.execute_batch(&initial)?;
                    version = 32;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }

                if version < 33 {
                    let initial = String::from_utf8_lossy(include_bytes!("033 - ORIGINAL.sql"));
                    conn.execute_batch(&initial)?;
                    version = 33;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }

                if version < 34 {
                    let initial = String::from_utf8_lossy(include_bytes!("034 - PEOPLE IDS.sql"));
                    conn.execute_batch(&initial)?;
                    version = 34;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }

                if version < 35 {
                    let initial =
                        String::from_utf8_lossy(include_bytes!("035 - FACE RECOGNITION.sql"));
                    conn.execute_batch(&initial)?;
                    version = 35;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }

                if version < 36 {
                    let initial =
                        String::from_utf8_lossy(include_bytes!("036 - PEOPLE FACE REF.sql"));
                    conn.execute_batch(&initial)?;
                    version = 36;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }

                if version < 37 {
                    let initial = String::from_utf8_lossy(include_bytes!(
                        "037 - ADD SIMILARITY TO PEOPLE FACES.sql"
                    ));
                    conn.execute_batch(&initial)?;
                    version = 37;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }

                if version < 38 {
                    let initial = String::from_utf8_lossy(include_bytes!(
                        "038 - ADD FACE RECOGNITION ERROR.sql"
                    ));
                    conn.execute_batch(&initial)?;
                    version = 38;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }

                if version < 39 {
                    let initial =
                        String::from_utf8_lossy(include_bytes!("039 - REQUEST PROCESSING.sql"));
                    conn.execute_batch(&initial)?;
                    version = 39;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }

                if version < 40 {
                    let initial = String::from_utf8_lossy(include_bytes!("040 - BOOK IDS.sql"));
                    conn.execute_batch(&initial)?;
                    version = 40;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }
                if version < 41 {
                    let initial = String::from_utf8_lossy(include_bytes!("041 - BOOKS.sql"));
                    conn.execute_batch(&initial)?;
                    version = 41;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }

                if version < 42 {
                    let initial =
                        String::from_utf8_lossy(include_bytes!("042 - BOOK OTHERIDS.sql"));
                    conn.execute_batch(&initial)?;
                    version = 42;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }

                if version < 43 {
                    let initial =
                        String::from_utf8_lossy(include_bytes!("043 - PEOPLE OTHERIDS.sql"));
                    conn.execute_batch(&initial)?;
                    version = 43;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }

                if version < 44 {
                    let initial = String::from_utf8_lossy(include_bytes!("044 - TAG OTHERIDS.sql"));
                    conn.execute_batch(&initial)?;
                    version = 44;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }

                if version < 45 {
                    let initial =
                        String::from_utf8_lossy(include_bytes!("045 - BOOK RELATIONS.sql"));
                    conn.execute_batch(&initial)?;
                    version = 45;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }

                if version < 46 {
                    let initial = String::from_utf8_lossy(include_bytes!("046 - RATINGS TYPE.sql"));
                    conn.execute_batch(&initial)?;
                    version = 46;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }

                if version < 47 {
                    let initial =
                        String::from_utf8_lossy(include_bytes!("047 - IPTV CHANNELS.sql"));
                    conn.execute_batch(&initial)?;
                    version = 47;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }
                if version < 48 {
                    let initial =
                        String::from_utf8_lossy(include_bytes!("048 - CHANNEL POSTERV.sql"));
                    conn.execute_batch(&initial)?;
                    version = 48;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }
                if version < 49 {
                    let initial = String::from_utf8_lossy(include_bytes!("049 - CHANNEL TAGS.sql"));
                    conn.execute_batch(&initial)?;
                    version = 49;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }
                if version < 50 {
                    let initial =
                        String::from_utf8_lossy(include_bytes!("050 - CHANNEL VARIANT NAME.sql"));
                    conn.execute_batch(&initial)?;
                    version = 50;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }
                if version < 51 {
                    let initial =
                        String::from_utf8_lossy(include_bytes!("051 - CASCADE DELETE.sql"));
                    conn.execute_batch(&initial)?;
                    version = 51;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }
                if version < 52 {
                    let initial =
                        String::from_utf8_lossy(include_bytes!("052 - CLEAN PLUGIN IDS.sql"));
                    conn.execute_batch(&initial)?;
                    version = 52;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }
                if version < 53 {
                    let initial =
                        String::from_utf8_lossy(include_bytes!("053 - EPISODE MODIFIED.sql"));
                    conn.execute_batch(&initial)?;
                    version = 53;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }
                if version < 54 {
                    let initial = String::from_utf8_lossy(include_bytes!("054 - SYNC INDEXES.sql"));
                    conn.execute_batch(&initial)?;
                    version = 54;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }

                if version < 55 {
                    let migration =
                        String::from_utf8_lossy(include_bytes!("055 - ENTITY PEOPLE.sql"));
                    conn.execute_batch(&migration)?;
                    version = 55;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }

                if version < 56 {
                    let migration =
                        String::from_utf8_lossy(include_bytes!("056 - ENTITY PEOPLE SYNC.sql"));
                    conn.execute_batch(&migration)?;
                    version = 56;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }

                if version < 57 {
                    conn.execute_batch(&String::from_utf8_lossy(include_bytes!(
                        "057 - PEOPLE ROLES.sql"
                    )))?;
                    version = 57;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }

                if version < 58 {
                    conn.execute_batch(&String::from_utf8_lossy(include_bytes!(
                        "058 - CREDIT RANK.sql"
                    )))?;
                    version = 58;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }

                if version < 59 {
                    conn.execute_batch(&String::from_utf8_lossy(include_bytes!(
                        "059 - OPTIONAL BOOK MEDIA DELETE.sql"
                    )))?;
                    version = 59;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }

                if version < 60 {
                    conn.execute_batch(&String::from_utf8_lossy(include_bytes!(
                        "060 - OPTIONAL MOVIE MEDIA DELETE.sql"
                    )))?;
                    version = 60;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }

                if version < 61 {
                    conn.execute_batch(&String::from_utf8_lossy(include_bytes!(
                        "061 - TITLE RELATIONS.sql"
                    )))?;
                    version = 61;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }

                if version < 62 {
                    conn.execute_batch(&String::from_utf8_lossy(include_bytes!(
                        "062 - MEDIA EMBEDDINGS.sql"
                    )))?;
                    version = 62;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }

                if version < 63 {
                    conn.execute_batch(&String::from_utf8_lossy(include_bytes!(
                        "063 - CHANNEL IMPORT KEY.sql"
                    )))?;
                    version = 63;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }

                if version < 64 {
                    conn.execute_batch(&String::from_utf8_lossy(include_bytes!(
                        "064 - MEDIA EMBEDDING MODIFIED.sql"
                    )))?;
                    version = 64;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }

                if version < 65 {
                    conn.execute_batch(&String::from_utf8_lossy(include_bytes!(
                        "065 - PERSON FOLLOWS.sql"
                    )))?;
                    version = 65;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }

                if version < 66 {
                    conn.execute_batch(&String::from_utf8_lossy(include_bytes!(
                        "066 - PERSON QUEUE.sql"
                    )))?;
                    version = 66;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }
                if version < 67 {
                    conn.execute_batch(&String::from_utf8_lossy(include_bytes!(
                        "067 - CHANNEL REAL CHANGES.sql"
                    )))?;
                    version = 67;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }

                if version < 68 {
                    conn.execute_batch(&String::from_utf8_lossy(include_bytes!(
                        "068 - PERSON LOOKUPS.sql"
                    )))?;
                    version = 68;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }
                if version < 69 {
                    conn.execute_batch(&String::from_utf8_lossy(include_bytes!(
                        "069 - ORIGIN USER NAME.sql"
                    )))?;
                    version = 69;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }
                if version < 70 {
                    // AI tag ids move from the alternative names to `otherids`.
                    let tx = conn.transaction()?;
                    tx.execute_batch(&String::from_utf8_lossy(include_bytes!(
                        "070 - AI TAG IDS IN OTHERIDS.sql"
                    )))?;
                    let moved = tags::move_ai_ids_to_otherids(&tx)?;
                    version = 70;
                    tx.pragma_update(None, "user_version", version)?;
                    tx.commit()?;
                    log_info(
                        LogServiceType::Database,
                        format!(
                            "Update Library Database to version: {} ({} AI tags given their ids in otherids)",
                            version, moved
                        ),
                    );
                }

                if version < 71 {
                    conn.execute_batch(&String::from_utf8_lossy(include_bytes!(
                        "071 - RENAMED PEOPLE NOT GENERATED.sql"
                    )))?;
                    version = 71;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }

                if version < 72 {
                    // Tracking of the tagging models. A library that held medias before
                    // is marked: its medias were tagged at import by the models it had,
                    // which `apply_tagging_legacy` records once the plugins are known.
                    let tx = conn.transaction()?;
                    tx.execute_batch(&String::from_utf8_lossy(include_bytes!(
                        "072 - MEDIA TAGGING.sql"
                    )))?;
                    if initial_version > 0 {
                        tx.execute("INSERT INTO tagging_legacy_pending (pending) VALUES (1)", [])?;
                    }
                    version = 72;
                    tx.pragma_update(None, "user_version", version)?;
                    tx.commit()?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }

                if version < 73 {
                    conn.execute_batch(&String::from_utf8_lossy(include_bytes!(
                        "073 - TAG DELETE.sql"
                    )))?;
                    version = 73;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }

                if version < 74 {
                    // Each mapping names the model that gave its score.
                    let tx = conn.transaction()?;
                    let has_model: bool = tx.query_row(
                        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('media_tag_mapping')
                         WHERE name = 'model')",
                        [],
                        |row| row.get(0),
                    )?;
                    if !has_model {
                        tx.execute("ALTER TABLE media_tag_mapping ADD COLUMN model TEXT", [])?;
                    }
                    tx.execute_batch(&String::from_utf8_lossy(include_bytes!(
                        "074 - MAPPING MODEL.sql"
                    )))?;
                    // A library older than version 72 learns which models tagged its
                    // medias only once the plugins are known: `apply_tagging_legacy`
                    // runs the backfill then, with every model known. Run now, a model
                    // not known yet would leave a tag holding its ids looking like a
                    // tag of one other model.
                    let legacy_pending: bool = tx.query_row(
                        "SELECT EXISTS (SELECT 1 FROM tagging_legacy_pending)",
                        [],
                        |row| row.get(0),
                    )?;
                    let filled = if legacy_pending {
                        0
                    } else {
                        tagging::backfill_mapping_models(&tx)?
                    };
                    version = 74;
                    tx.pragma_update(None, "user_version", version)?;
                    tx.commit()?;
                    log_info(
                        LogServiceType::Database,
                        format!(
                            "Update Library Database to version: {} ({} scores given their model)",
                            version, filled
                        ),
                    );
                }

                if version < 75 {
                    conn.execute_batch(&String::from_utf8_lossy(include_bytes!(
                        "075 - MEDIA POSITION.sql"
                    )))?;
                    version = 75;
                    conn.pragma_update(None, "user_version", version)?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }

                if version < 76 {
                    // The photos of a library that held medias before get their
                    // position checked again (`gps_repair`).
                    let tx = conn.transaction()?;
                    tx.execute_batch(&String::from_utf8_lossy(include_bytes!(
                        "076 - GPS HEMISPHERE REPAIR.sql"
                    )))?;
                    if initial_version > 0 {
                        tx.execute("INSERT INTO gps_repair_pending (after) VALUES ('')", [])?;
                    }
                    version = 76;
                    tx.pragma_update(None, "user_version", version)?;
                    tx.commit()?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }

                if version < 77 {
                    let tx = conn.transaction()?;
                    tx.execute_batch(&String::from_utf8_lossy(include_bytes!(
                        "077 - PEOPLE TAGS.sql"
                    )))?;
                    version = 77;
                    tx.pragma_update(None, "user_version", version)?;
                    tx.commit()?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }

                if version < 78 {
                    let tx = conn.transaction()?;
                    tx.execute_batch(&String::from_utf8_lossy(include_bytes!(
                        "078 - MEDIA RECORD.sql"
                    )))?;
                    version = 78;
                    tx.pragma_update(None, "user_version", version)?;
                    tx.commit()?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }

                if version < 79 {
                    let tx = conn.transaction()?;
                    tx.execute_batch(&String::from_utf8_lossy(include_bytes!(
                        "079 - ONE MEDIA PER FILE.sql"
                    )))?;
                    version = 79;
                    tx.pragma_update(None, "user_version", version)?;
                    tx.commit()?;
                    log_info(
                        LogServiceType::Database,
                        format!("Update Library Database to version: {}", version),
                    );
                }

                // VACUUM is expensive on large media libraries; schema startup
                // should be read-only once the database is current.
                if initial_version != version {
                    conn.execute("VACUUM;", params![])?;
                }
                Ok((initial_version, version))
            })
            .await?;

        /*self.connection.call( |conn| {

            conn.execute("ALTER TABLE people ADD COLUMN generated INTEGER NOT NULL DEFAULT 0;", params![])?;

            Ok(())
        }).await?;*/

        if initial_version == 30 {
            log_info(
                LogServiceType::Database,
                format!("Update Library Database adding tag paths"),
            );
            let tags = self.get_tags(TagQuery::new_empty()).await?;
            let tags = ModelController::fill_tags_paths(None, "/", &tags);
            self.connection
                .call(|conn| {
                    for tag in tags {
                        conn.execute(
                            "UPDATE tags SET path = ? WHERE id = ?",
                            params![tag.path, tag.id],
                        )?;
                    }
                    Ok(())
                })
                .await?;
            log_info(
                LogServiceType::Database,
                format!("Update Library Database adding tag paths / Done"),
            );
        }

        Ok(version)
    }
}

#[cfg(test)]
mod tests {
    use super::SqliteLibraryStore;
    use crate::model::{
        books::BookQuery, deleted::DeletedQuery, movies::MovieQuery, people::PeopleQuery,
        series::SerieQuery, tags::TagQuery,
    };

    /// The highest number among the migration files of this directory.
    fn latest_migration() -> usize {
        let directory =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/model/store/sql/library");
        std::fs::read_dir(directory)
            .unwrap()
            .filter_map(|entry| {
                let name = entry.unwrap().file_name().into_string().unwrap();
                name.strip_suffix(".sql")?.split(' ').next()?.parse().ok()
            })
            .max()
            .unwrap()
    }

    #[tokio::test]
    async fn cascade_delete_triggers() {
        let connection = tokio_rusqlite::Connection::open_in_memory().await.unwrap();
        let store = SqliteLibraryStore::new(connection).await.unwrap();
        // A migration file that `migrate` does not apply would leave the version behind.
        let version = store.migrate().await.unwrap();
        assert_eq!(version, latest_migration());

        // Set up: insert a book and a media attached to it
        store
            .connection
            .call(|conn| {
                conn.execute(
                    "INSERT INTO books (id, name) VALUES ('book-1', 'Test Book')",
                    [],
                )?;
                conn.execute(
                    "INSERT INTO medias (id, name, type, mimetype, book) VALUES ('m1', 'media-1', 'archive', 'application/octet-stream', 'book-1')",
                    [],
                )?;
                // Insert a movie and a media attached to it
                conn.execute(
                    "INSERT INTO movies (id, name) VALUES ('movie-1', 'Test Movie')",
                    [],
                )?;
                conn.execute(
                    "INSERT INTO medias (id, name, type, mimetype, movie) VALUES ('m2', 'media-2', 'video', 'video/mp4', 'movie-1')",
                    [],
                )?;
                conn.execute(
                    "UPDATE medias SET modified = 4000000000000 WHERE id IN ('m1', 'm2')",
                    [],
                )?;
                Ok(())
            })
            .await
            .unwrap();

        // Verify medias exist
        assert!(store.get_media("m1", None).await.unwrap().is_some());
        assert!(store.get_media("m2", None).await.unwrap().is_some());

        // Keeping book media must preserve the entry and detach the deleted book.
        store.remove_book("book-1".to_string()).await.unwrap();
        let media = store.get_media("m1", None).await.unwrap().unwrap();
        assert!(
            media
                .relations
                .and_then(|relations| relations.books)
                .is_none(),
            "kept media must be detached"
        );
        assert!(
            media.item.modified.unwrap() > 4_000_000_000_000,
            "book detachment must advance a future sync timestamp"
        );

        // Keeping movie media must preserve the entry and detach the deleted movie.
        store.remove_movie("movie-1".to_string()).await.unwrap();
        let media = store.get_media("m2", None).await.unwrap().unwrap();
        assert!(
            media
                .relations
                .and_then(|relations| relations.movies)
                .is_none(),
            "kept media must be detached"
        );
        assert!(
            media.item.modified.unwrap() > 4_000_000_000_000,
            "movie detachment must advance a future sync timestamp"
        );
    }

    #[tokio::test]
    async fn cascade_delete_series_keeps_media() {
        let connection = tokio_rusqlite::Connection::open_in_memory().await.unwrap();
        let store = SqliteLibraryStore::new(connection).await.unwrap();
        store.connection.call(|conn| {
            conn.execute("INSERT INTO series (id, name) VALUES ('show', 'Show')", [])?;
            conn.execute("INSERT INTO episodes (serie_ref, season, number) VALUES ('show', 1, 1)", [])?;
            conn.execute("INSERT INTO medias (id, name, type, mimetype) VALUES ('episode-media', 'Episode', 'video', 'video/mp4')", [])?;
            conn.execute("INSERT INTO media_serie_mapping (media_ref, serie_ref, season, episode) VALUES ('episode-media', 'show', 1, 1)", [])?;
            Ok(())
        }).await.unwrap();

        store.remove_serie("show".to_string()).await.unwrap();
        assert!(
            store
                .get_media("episode-media", None)
                .await
                .unwrap()
                .is_some()
        );
        store
            .connection
            .call(|conn| {
                let episodes: i64 = conn.query_row(
                    "SELECT count(*) FROM episodes WHERE serie_ref = 'show'",
                    [],
                    |row| row.get(0),
                )?;
                let mappings: i64 = conn.query_row(
                    "SELECT count(*) FROM media_serie_mapping WHERE serie_ref = 'show'",
                    [],
                    |row| row.get(0),
                )?;
                assert_eq!(episodes, 0);
                assert_eq!(mappings, 0);
                Ok(())
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn paginated_sync_queries_prepare() {
        let connection = tokio_rusqlite::Connection::open_in_memory().await.unwrap();
        let store = SqliteLibraryStore::new(connection).await.unwrap();

        store
            .get_people(PeopleQuery {
                limit: Some(1),
                offset: Some(0),
                ..Default::default()
            })
            .await
            .unwrap();
        store
            .get_tags(TagQuery {
                limit: Some(1),
                offset: Some(0),
                ..Default::default()
            })
            .await
            .unwrap();
        store
            .get_series(SerieQuery {
                limit: Some(1),
                offset: Some(0),
                ..Default::default()
            })
            .await
            .unwrap();
        store
            .get_movies(MovieQuery {
                limit: Some(1),
                offset: Some(0),
                ..Default::default()
            })
            .await
            .unwrap();
        store
            .get_books(BookQuery {
                limit: Some(1),
                offset: Some(0),
                ..Default::default()
            })
            .await
            .unwrap();
        store
            .get_deleted(DeletedQuery {
                limit: Some(1),
                offset: Some(0),
                ..Default::default()
            })
            .await
            .unwrap();
        store
            .get_channels(None, None, Some(1), Some(0))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn paginated_tags_and_people_have_stable_tiebreakers() {
        let connection = tokio_rusqlite::Connection::open_in_memory().await.unwrap();
        let store = SqliteLibraryStore::new(connection).await.unwrap();

        store
            .connection
            .call(|conn| {
                conn.execute_batch(
                    "DROP TRIGGER inserted_tags;
                     DROP TRIGGER modified_tags;
                     DROP TRIGGER inserted_people;
                     DROP TRIGGER modified_people;
                     INSERT INTO tags (id, name, modified, added) VALUES
                         ('tag-b', 'Same', 10, 10),
                         ('tag-a', 'Same', 10, 10);
                     INSERT INTO people (id, name, modified, added) VALUES
                         ('person-b', 'Same', 10, 10),
                         ('person-a', 'Same', 10, 10);",
                )?;
                Ok(())
            })
            .await
            .unwrap();

        let tags = store
            .get_tags(TagQuery {
                offset: Some(1),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            tags.iter().map(|tag| tag.id.as_str()).collect::<Vec<_>>(),
            vec!["tag-b"]
        );

        let people = store
            .get_people(PeopleQuery {
                limit: Some(1),
                offset: Some(1),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(people[0].id, "person-b");
    }
}
