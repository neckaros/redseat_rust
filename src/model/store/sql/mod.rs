pub mod backups;
pub mod blockers;
pub mod credentials;
pub mod libraries;
pub mod library;
pub mod library_encryption;
pub mod plugin_convert_queue;
pub mod plugins;
pub mod restores;
pub mod site_sessions;
pub mod users;

use std::fmt::Display;

use rusqlite::{
    ParamsFromIter, Row, ToSql, params, params_from_iter,
    types::{FromSql, FromSqlError, FromSqlResult, ToSqlOutput, ValueRef},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use strum::additional_attributes;
use strum_macros::EnumString;
use tokio_rusqlite::Connection;

use super::{Error, Result};

pub const MAX_PAGINATION_LIMIT: u32 = 5000;

pub fn pagination_clause(limit: Option<u32>, offset: Option<u32>) -> Result<String> {
    match (limit, offset) {
        (Some(limit), _) if limit > MAX_PAGINATION_LIMIT => Err(Error::InvalidPaginationLimit {
            requested: limit,
            maximum: MAX_PAGINATION_LIMIT,
        }),
        (Some(limit), offset) => Ok(format!(
            " LIMIT {} OFFSET {}",
            limit,
            offset.unwrap_or_default()
        )),
        (None, Some(offset)) => Ok(format!(" LIMIT -1 OFFSET {}", offset)),
        (None, None) => Ok(String::new()),
    }
}

/// The version of the server database, the one of its last migration.
pub const DATABASE_VERSION: usize = 21;

pub async fn migrate_database(connection: &Connection) -> Result<usize> {
    let version = connection
        .call(|conn| {
            let version =
                conn.query_row("SELECT user_version FROM pragma_user_version;", [], |row| {
                    let version: usize = row.get(0)?;
                    Ok(version)
                })?;

            if version < 2 {
                let initial = String::from_utf8_lossy(include_bytes!("001 - INITIAL.sql"));
                conn.execute_batch(&initial)?;

                conn.pragma_update(None, "user_version", 2)?;
                println!("Update SQL to verison 2")
            }
            if version < 3 {
                let update = String::from_utf8_lossy(include_bytes!("003 - AI MODELS.sql"));
                conn.execute_batch(&update)?;

                conn.pragma_update(None, "user_version", 3)?;
                println!("Update SQL to verison 3 (AI Models)")
            }

            if version < 4 {
                let update = String::from_utf8_lossy(include_bytes!("004 - SHARE OPTIONS.sql"));
                conn.execute_batch(&update)?;

                conn.pragma_update(None, "user_version", 4)?;
                println!("Update SQL to verison 4 (share options)")
            }

            if version < 5 {
                let update = String::from_utf8_lossy(include_bytes!("005 - BACKUP PLUGIN.sql"));
                conn.execute_batch(&update)?;

                conn.pragma_update(None, "user_version", 5)?;
                println!("Update SQL to verison 5 (share backup plugin)")
            }

            if version < 6 {
                let update = String::from_utf8_lossy(include_bytes!("006 - BACKUP ERRORS.sql"));
                conn.execute_batch(&update)?;

                conn.pragma_update(None, "user_version", 6)?;
                println!("Update SQL to verison 6 (backup error management)")
            }

            if version < 7 {
                let update = String::from_utf8_lossy(include_bytes!("007 - PLUGIN REPO.sql"));
                conn.execute_batch(&update)?;

                conn.pragma_update(None, "user_version", 7)?;
                println!("Update SQL to verison 7 (add repo info to plugins)")
            }

            if version < 8 {
                let update = String::from_utf8_lossy(include_bytes!("008 - LIBRARY PASSWORD.sql"));
                conn.execute_batch(&update)?;

                conn.pragma_update(None, "user_version", 8)?;
                println!("Update SQL to verison 8 (library password)")
            }

            if version < 9 {
                let update = String::from_utf8_lossy(include_bytes!("009 - PLUGIN PARAMS.sql"));
                conn.execute_batch(&update)?;

                conn.pragma_update(None, "user_version", 9)?;
                println!("Update SQL to verison 9 (plugin params)")
            }

            if version < 10 {
                let update = String::from_utf8_lossy(include_bytes!("010 - UPLOAD KEY PEOPLE.sql"));
                conn.execute_batch(&update)?;

                conn.pragma_update(None, "user_version", 10)?;
                println!("Update SQL to version 10 (upload key people)")
            }

            if version < 11 {
                let update =
                    String::from_utf8_lossy(include_bytes!("011 - PLUGIN CONVERT QUEUE.sql"));
                conn.execute_batch(&update)?;

                conn.pragma_update(None, "user_version", 11)?;
                println!("Update SQL to version 11 (plugin convert queue)")
            }

            if version < 12 {
                let update =
                    String::from_utf8_lossy(include_bytes!("012 - LIBRARY ENCRYPTION JOBS.sql"));
                conn.execute_batch(&update)?;

                conn.pragma_update(None, "user_version", 12)?;
                println!("Update SQL to version 12 (durable library encryption jobs)")
            }

            if version < 13 {
                let update =
                    String::from_utf8_lossy(include_bytes!("013 - BACKUP MAX VERSIONS.sql"));
                conn.execute_batch(&update)?;

                conn.pragma_update(None, "user_version", 13)?;
                println!("Update SQL to version 13 (backup max versions)")
            }

            if version < 14 {
                let update =
                    String::from_utf8_lossy(include_bytes!("014 - PROGRESS TIMESTAMPS.sql"));
                conn.execute_batch(&update)?;

                conn.pragma_update(None, "user_version", 14)?;
                println!("Update SQL to version 14 (per-user progress timestamps)")
            }

            if version < 15 {
                let update =
                    String::from_utf8_lossy(include_bytes!("015 - CREDENTIAL REFUSED.sql"));
                conn.execute_batch(&update)?;

                conn.pragma_update(None, "user_version", 15)?;
                println!("Update SQL to version 15 (credentials refused by a plugin)")
            }

            if version < 16 {
                let update =
                    String::from_utf8_lossy(include_bytes!("016 - CREDENTIAL LOGIN OPTIONAL.sql"));
                // One transaction: a failure midway never leaves the table dropped.
                let tx = conn.transaction()?;
                tx.execute_batch(&update)?;
                tx.pragma_update(None, "user_version", 16)?;
                tx.commit()?;
                println!("Update SQL to version 16 (credential login and password optional)")
            }

            if version < 17 {
                let update = String::from_utf8_lossy(include_bytes!("017 - SITE SESSIONS.sql"));
                conn.execute_batch(&update)?;

                conn.pragma_update(None, "user_version", 17)?;
                println!("Update SQL to version 17 (site sessions)")
            }

            if version < 18 {
                let update = String::from_utf8_lossy(include_bytes!("018 - BLOCKERS.sql"));
                conn.execute_batch(&update)?;

                conn.pragma_update(None, "user_version", 18)?;
                println!("Update SQL to version 18 (blockers)")
            }

            if version < 19 {
                let update = String::from_utf8_lossy(include_bytes!("019 - LIBRARY KEYRING.sql"));
                let tx = conn.transaction()?;
                tx.execute_batch(&update)?;
                tx.pragma_update(None, "user_version", 19)?;
                tx.commit()?;
                println!("Update SQL to version 19 (library keyring)")
            }

            if version < 20 {
                let update = String::from_utf8_lossy(include_bytes!("020 - BACKUP KEYS.sql"));
                let tx = conn.transaction()?;
                tx.execute_batch(&update)?;
                tx.pragma_update(None, "user_version", 20)?;
                tx.commit()?;
                println!("Update SQL to version 20 (backup keys)")
            }

            if version < 21 {
                let update =
                    String::from_utf8_lossy(include_bytes!("021 - LIBRARIES RESTORES.sql"));
                let tx = conn.transaction()?;
                tx.execute_batch(&update)?;
                tx.pragma_update(None, "user_version", 21)?;
                tx.commit()?;
                println!("Update SQL to version 21 (libraries to restore)")
            }

            conn.execute("VACUUM;", params![])?;
            Ok(DATABASE_VERSION)
        })
        .await?;

    Ok(version)
}

pub fn add_for_sql_update<'a, T: ToSql + 'a>(
    optional: Option<T>,
    name: &str,
    columns: &mut Vec<String>,
    values: &mut Vec<Box<dyn ToSql + 'a>>,
) {
    if let Some(value) = optional {
        let r = format!("{} = ?", name.to_string());
        columns.push(r);
        values.push(Box::new(value));
    }
}

pub enum SqlWhereType {
    Like(String, Box<dyn ToSql>),
    Equal(String, Box<dyn ToSql>),
    After(String, Box<dyn ToSql>),
    Before(String, Box<dyn ToSql>),
    GreaterOrEqual(String, Box<dyn ToSql>),
    SmallerOrEqual(String, Box<dyn ToSql>),
    Between(String, Box<dyn ToSql>, Box<dyn ToSql>),
    Custom(String, Box<dyn ToSql>),
    In(String, Vec<Box<dyn ToSql>>),
    NotIn(String, Vec<Box<dyn ToSql>>),
    Static(String),
    SeparatedContain(String, String, Box<dyn ToSql>),
    InStringList(String, String, Box<dyn ToSql>),
    EqualWithAlt(String, String, String, Box<dyn ToSql>),
    Or(Vec<SqlWhereType>),
    And(Vec<SqlWhereType>),
}

impl SqlWhereType {
    pub fn expand(&self) -> Result<(String, Vec<&Box<dyn ToSql>>)> {
        let mut values: Vec<&Box<dyn ToSql>> = vec![];
        let text = match self {
            SqlWhereType::Equal(name, value) => {
                values.push(value);
                format!("{} = ?", name)
            }
            SqlWhereType::Like(name, value) => {
                values.push(value);
                format!("{} like ?", name)
            }
            SqlWhereType::Custom(custom, value) => {
                values.push(value);
                custom.to_string()
            }
            SqlWhereType::After(name, value) => {
                values.push(value);
                format!("{} > ?", name)
            }
            SqlWhereType::Before(name, value) => {
                values.push(value);
                format!("{} < ?", name)
            }
            SqlWhereType::GreaterOrEqual(name, value) => {
                values.push(value);
                format!("{} >= ?", name)
            }
            SqlWhereType::SmallerOrEqual(name, value) => {
                values.push(value);
                format!("{} <= ?", name)
            }

            SqlWhereType::Between(name, down, up) => {
                values.push(down);
                values.push(up);
                format!("{} BETWEEN ? and ?", name)
            }
            SqlWhereType::In(name, ins) => {
                for value in ins {
                    values.push(value);
                }
                format!(
                    "{} in ({})",
                    name,
                    ins.iter().map(|_| "?").collect::<Vec<_>>().join(", ")
                )
            }
            SqlWhereType::NotIn(name, ins) => {
                for value in ins {
                    values.push(value);
                }
                format!(
                    "{} not in ({})",
                    name,
                    ins.iter().map(|_| "?").collect::<Vec<_>>().join(", ")
                )
            }

            SqlWhereType::InStringList(name, separator, value) => {
                values.push(value);

                format!(
                    "('{}' || {} || '{}' LIKE '%{}' || ? || '{}%')",
                    separator, name, separator, separator, separator
                )
            }
            SqlWhereType::EqualWithAlt(name, alt, separator, value) => {
                values.push(value);
                values.push(value);

                format!(
                    "( {} = ? COLLATE NOCASE or  '{}' || {} || '{}' LIKE '%{}' || ? || '{}%')",
                    name, separator, alt, separator, separator, separator
                )
            }
            SqlWhereType::SeparatedContain(name, separator, value) => {
                values.push(value);

                format!(
                    "'{}' || {} || '{}' LIKE '%{}' || ? || '{}%'",
                    separator, name, separator, separator, separator
                )
            }
            SqlWhereType::Static(s) => s.to_string(),
            SqlWhereType::Or(sub_queries) => {
                let mut texts: Vec<String> = vec![];
                for query in sub_queries {
                    let (t, mut v) = query.expand()?;
                    texts.push(t);
                    values.append(&mut v);
                }
                format!("({})", texts.join(" or "))
            }
            SqlWhereType::And(sub_queries) => {
                let mut texts: Vec<String> = vec![];
                for query in sub_queries {
                    let (t, mut v) = query.expand()?;
                    texts.push(t);
                    values.append(&mut v);
                }
                format!("({})", texts.join(" and "))
            }
        };
        Ok((text, values))
    }
}

pub enum QueryWhereType<'a> {
    Like(&'a str, &'a dyn ToSql),
    Equal(&'a str, &'a dyn ToSql),
    After(&'a str, &'a dyn ToSql),
    Before(&'a str, &'a dyn ToSql),
    Custom(&'a str, &'a dyn ToSql),
    In(&'a str, Vec<&'a dyn ToSql>),
    NotIn(&'a str, Vec<&'a dyn ToSql>),
    Static(String),
    SeparatedContain(&'a str, String, &'a dyn ToSql),
    InStringList(&'a str, &'a str, &'a dyn ToSql),
    EqualWithAlt(&'a str, &'a str, &'a str, &'a dyn ToSql),
    Or(Vec<QueryWhereType<'a>>),
    And(Vec<QueryWhereType<'a>>),
}

impl<'a> QueryWhereType<'a> {
    pub fn expand(&'a self) -> Result<(String, Vec<&'a dyn ToSql>)> {
        let mut values: Vec<&'a dyn ToSql> = vec![];
        let text = match self {
            QueryWhereType::Equal(name, value) => {
                values.push(value);
                format!("{} = ?", name)
            }
            QueryWhereType::Like(name, value) => {
                values.push(value);
                format!("{} like ?", name)
            }
            QueryWhereType::Custom(custom, value) => {
                values.push(value);
                custom.to_string()
            }
            QueryWhereType::After(name, value) => {
                values.push(value);
                format!("{} > ?", name)
            }
            QueryWhereType::Before(name, value) => {
                values.push(value);
                format!("{} < ?", name)
            }
            QueryWhereType::In(name, ins) => {
                for value in ins {
                    values.push(value);
                }
                format!(
                    "{} in ({})",
                    name,
                    ins.iter().map(|_| "?").collect::<Vec<_>>().join(", ")
                )
            }
            QueryWhereType::NotIn(name, ins) => {
                for value in ins {
                    values.push(value);
                }
                format!(
                    "{} not in ({})",
                    name,
                    ins.iter().map(|_| "?").collect::<Vec<_>>().join(", ")
                )
            }

            QueryWhereType::InStringList(name, separator, value) => {
                values.push(value);

                format!(
                    "('{}' || {} || '{}' LIKE '%{}' || ? || '{}%')",
                    separator, name, separator, separator, separator
                )
            }
            QueryWhereType::EqualWithAlt(name, alt, separator, value) => {
                values.push(value);
                values.push(value);

                // `instr`, not LIKE: `_` and `%` in the value are no wildcards. Both sides
                // lowered: case-insensitive for ASCII, as LIKE and NOCASE are.
                format!(
                    "( {} = ? COLLATE NOCASE or instr('{}' || lower({}) || '{}', '{}' || lower(?) || '{}') > 0)",
                    name, separator, alt, separator, separator, separator
                )
            }
            QueryWhereType::SeparatedContain(name, separator, value) => {
                values.push(value);

                format!(
                    "'{}' || {} || '{}' LIKE '%{}' || ? || '{}%'",
                    separator, name, separator, separator, separator
                )
            }
            QueryWhereType::Static(s) => s.to_string(),
            QueryWhereType::Or(sub_queries) => {
                let mut texts: Vec<String> = vec![];
                for query in sub_queries {
                    let (t, mut v) = query.expand()?;
                    texts.push(t);
                    values.append(&mut v);
                }
                format!("({})", texts.join(" or "))
            }
            QueryWhereType::And(sub_queries) => {
                let mut texts: Vec<String> = vec![];
                for query in sub_queries {
                    let (t, mut v) = query.expand()?;
                    texts.push(t);
                    values.append(&mut v);
                }
                format!("({})", texts.join(" and "))
            }
        };
        Ok((text, values))
    }
}

pub use rs_plugin_common_interfaces::domain::media::SqlOrder;

#[derive(Debug)]
pub struct OrderBuilder {
    column: String,
    order: SqlOrder,
}

impl OrderBuilder {
    pub fn new(column: String, order: SqlOrder) -> Self {
        OrderBuilder { column, order }
    }
    pub fn format(&self) -> String {
        match self.order {
            SqlOrder::ASC => self.column.clone(),
            SqlOrder::DESC => format!("{} DESC", self.column),
        }
    }
}

#[derive(Default)]
pub struct RsQueryBuilder {
    wheres: Vec<SqlWhereType>,

    columns_recursive: Vec<String>,
    values_recursive: Vec<Box<dyn ToSql>>,

    columns_update: Vec<String>,
    values_update: Vec<Box<dyn ToSql>>,

    columns_orders: Vec<OrderBuilder>,
}

impl RsQueryBuilder {
    pub fn new() -> Self {
        RsQueryBuilder::default()
    }
    pub fn add_where(&mut self, kind: SqlWhereType) {
        self.wheres.push(kind);
    }
    pub fn add_update<T: ToSql>(&mut self, optional: Option<Box<dyn ToSql>>, column: &str) {
        if let Some(value) = optional {
            self.columns_update.push(format!("{} = ?", column));
            self.values_update.push(value);
        }
    }

    pub fn add_nullify(&mut self, column: &str) {
        self.columns_update.push(format!("{} = NULL", column));
    }

    /// A row `id` of `table` and every row under it (by `parent`), as a table of the query
    /// (`WITH RECURSIVE`) whose name is answered, for a condition to read.
    pub fn add_subtree(&mut self, table: &str, id: Box<dyn ToSql>) -> String {
        // Named by position: an id is text from the request, never part of the SQL.
        let name = format!("{}_{}", table, self.columns_recursive.len());
        self.columns_recursive.push(format!(
            "{name}(n) AS (
            VALUES(?)
            UNION
            SELECT id FROM {table}, {name}
             WHERE {table}.parent={name}.n)"
        ));
        self.values_recursive.push(id);
        name
    }

    pub fn format_recursive(&self) -> String {
        if !self.columns_recursive.is_empty() {
            format!("WITH RECURSIVE {} ", self.columns_recursive.join(", "))
        } else {
            "".to_string()
        }
    }

    pub fn format(&self) -> String {
        if !self.wheres.is_empty() {
            let mut columns = vec![];
            for w in &self.wheres {
                let (t, _) = w.expand().unwrap();
                columns.push(t);
            }
            format!("WHERE {}", columns.join(" and "))
        } else {
            "".to_string()
        }
    }
    pub fn values(&mut self) -> ParamsFromIter<Vec<&Box<dyn ToSql>>> {
        let mut all_values = vec![];
        all_values.append(&mut self.values_recursive.iter().collect());
        //all_values.append(&mut self.values_update);

        for w in &self.wheres {
            let r = w.expand();
            let (_, mut v) = r.unwrap();
            all_values.append(&mut v);
        }
        /*for value in &mut *all_values {
            println!("{:?}", value.to_sql())
        }*/
        params_from_iter(all_values)
    }

    pub fn add_oder(&mut self, order: OrderBuilder) {
        self.columns_orders.push(order);
    }
    pub fn format_order(&self) -> String {
        if self.columns_orders.len() > 0 {
            format!(
                " ORDER BY {}",
                self.columns_orders
                    .iter()
                    .map(|o| o.format())
                    .collect::<Vec<String>>()
                    .join(", ")
            )
        } else {
            "".to_string()
        }
    }
}

pub struct QueryBuilder<'a> {
    wheres: Vec<QueryWhereType<'a>>,

    columns_recursive: Vec<String>,
    values_recursive: Vec<&'a (dyn ToSql + 'a)>,
    columns_update: Vec<String>,
    values_update: Vec<&'a dyn ToSql>,

    columns_orders: Vec<OrderBuilder>,
}

impl<'a> QueryBuilder<'a> {
    pub fn new() -> Self {
        Self {
            wheres: Vec::new(),
            columns_recursive: Vec::new(),
            values_recursive: Vec::new(),
            columns_update: Vec::new(),
            values_update: Vec::new(),
            columns_orders: Vec::new(),
        }
    }

    pub fn add_recursive<T: ToSql + Display>(
        &mut self,
        table: &str,
        mapping_table: &str,
        map_key: &str,
        map_field: &str,
        id: &'a T,
    ) {
        // Named by position: an id is text from the request, never part of the SQL.
        let table_name = format!("{}_{}", table, self.columns_recursive.len());

        let sql = format!(
            "{}(n) AS (
                VALUES(?)
                UNION
                SELECT id FROM {}, {}
                 WHERE {}.parent={}.n)",
            table_name, table, table_name, table, table_name
        );
        self.columns_recursive.push(sql);
        self.values_recursive.push(id);
        self.wheres.push(QueryWhereType::Static(format!(
            "id IN (SELECT tm.{} FROM {} tm WHERE {} IN {})",
            map_key, mapping_table, map_field, table_name
        )));
        //self.columns_where.push(format!("id IN (SELECT tm.{} FROM {} tm WHERE {} IN {})", map_key, mapping_table, map_field, table_name))
    }

    pub fn add_update<T: ToSql>(&mut self, optional: &'a Option<T>, column: &str) {
        if let Some(value) = optional {
            self.columns_update.push(format!("{} = ?", column));
            self.values_update.push(value);
        }
    }

    pub fn add_nullify(&mut self, column: &str) {
        self.columns_update.push(format!("{} = NULL", column));
    }

    pub fn add_where(&mut self, kind: QueryWhereType<'a>) {
        self.wheres.push(kind);
    }

    pub fn format_update(&self) -> String {
        if self.columns_update.len() > 0 {
            self.columns_update.join(", ")
        } else {
            "".to_string()
        }
    }

    pub fn format(&self) -> String {
        if self.wheres.len() > 0 {
            let mut columns = vec![];
            for w in &self.wheres {
                let (t, _) = w.expand().unwrap();
                columns.push(t);
            }
            format!("WHERE {}", columns.join(" and "))
        } else {
            "".to_string()
        }
    }

    pub fn add_oder(&mut self, order: OrderBuilder) {
        self.columns_orders.push(order);
    }

    pub fn format_order(&self) -> String {
        if self.columns_orders.len() > 0 {
            format!(
                " ORDER BY {}",
                self.columns_orders
                    .iter()
                    .map(|o| o.format())
                    .collect::<Vec<String>>()
                    .join(", ")
            )
        } else {
            "".to_string()
        }
    }

    pub fn format_recursive(&self) -> String {
        if self.columns_recursive.len() > 0 {
            format!("WITH RECURSIVE {} ", self.columns_recursive.join(", "))
        } else {
            "".to_string()
        }
    }

    pub fn values(&'a mut self) -> ParamsFromIter<&Vec<&'a (dyn ToSql + 'a)>> {
        let all_values = &mut self.values_recursive;
        all_values.append(&mut self.values_update);

        for w in &self.wheres {
            let r = w.expand();
            let (_, mut v) = r.unwrap();
            all_values.append(&mut v);
        }
        /*for value in &mut *all_values {
            println!("{:?}", value.to_sql())
        }*/
        params_from_iter(all_values)
    }
    pub fn values_raw(&'a mut self) -> &Vec<&'a (dyn ToSql + 'a)> {
        let all_values = &mut self.values_recursive;
        all_values.append(&mut self.values_update);

        for w in &self.wheres {
            let r = w.expand();
            let (_, mut v) = r.unwrap();
            all_values.append(&mut v);
        }
        /*for value in &mut *all_values {
            println!("{:?}", value.to_sql())
        }*/
        all_values
    }
    pub fn values_twice(&'a mut self) -> ParamsFromIter<&Vec<&'a (dyn ToSql + 'a)>> {
        let all_values = &mut self.values_recursive;
        all_values.append(&mut self.values_update);

        for w in &self.wheres {
            let r = w.expand();
            let (_, mut v) = r.unwrap();
            all_values.append(&mut v);
        }
        for w in &self.wheres {
            let r = w.expand();
            let (_, mut v) = r.unwrap();
            all_values.append(&mut v);
        }
        /*for value in &mut *all_values {
            println!("{:?}", value.to_sql())
        }*/
        params_from_iter(all_values)
    }
}

pub fn deserialize_from_row<T: DeserializeOwned>(
    row: &Row,
    index: usize,
) -> std::result::Result<T, FromSqlError> {
    let value: Value = row
        .get(index)
        .map_err(|e| FromSqlError::Other(Box::new(e)))?;

    let u = serde_json::from_value::<T>(value).map_err(|e| FromSqlError::Other(Box::new(e)))?;
    Ok(u)
}

#[cfg(test)]
mod tests {
    use super::{MAX_PAGINATION_LIMIT, migrate_database, pagination_clause};
    use crate::model::error::Error;
    use tokio_rusqlite::Connection;

    #[test]
    fn pagination_clause_preserves_requested_pages() {
        assert_eq!(
            pagination_clause(Some(250), Some(500)).unwrap(),
            " LIMIT 250 OFFSET 500"
        );
        assert_eq!(
            pagination_clause(None, Some(500)).unwrap(),
            " LIMIT -1 OFFSET 500"
        );
        assert_eq!(pagination_clause(None, None).unwrap(), "");
    }

    #[test]
    fn pagination_clause_rejects_oversized_limits() {
        let error = pagination_clause(Some(MAX_PAGINATION_LIMIT + 1), None).unwrap_err();
        assert_eq!(
            error.client_status_and_error().0,
            hyper::StatusCode::BAD_REQUEST
        );
        assert!(matches!(
            error,
            Error::InvalidPaginationLimit {
                requested: 5001,
                maximum: 5000
            }
        ));
    }

    #[tokio::test]
    async fn credential_login_migration_keeps_credentials_and_accepts_none() {
        let connection = Connection::open_in_memory().await.unwrap();
        connection
            .call(|connection| {
                connection.execute_batch(
                    "CREATE TABLE Libraries (id TEXT PRIMARY KEY);
                     CREATE TABLE Backups_Files (id TEXT, backup TEXT, file TEXT);
                     CREATE TABLE Credentials (id TEXT PRIMARY KEY, name TEXT NOT NULL, source TEXT NOT NULL, type TEXT NOT NULL, login TEXT NOT NULL, password TEXT NOT NULL, preferences TEXT NOT NULL, user_ref TEXT, refreshtoken TEXT, expires INTEGER, refused INTEGER, refused_reason TEXT);
                     INSERT INTO Credentials VALUES ('c', 'Site', 'plugin:site.wasm', 'token', 'me', 'secret', '{}', 'u', 'r', 9, 42, 'session ended');
                     PRAGMA user_version = 15;",
                )?;
                Ok(())
            })
            .await
            .unwrap();

        migrate_database(&connection).await.unwrap();
        let (kept, added) = connection
            .call(|connection| {
                let kept: (String, String, String, String, String, String, String, i64, i64, String) =
                    connection.query_row(
                        "SELECT name, source, type, login, password, user_ref, refreshtoken, expires, refused, refused_reason FROM Credentials WHERE id = 'c'",
                        [],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?, row.get(7)?, row.get(8)?, row.get(9)?)),
                    )?;
                connection.execute(
                    "INSERT INTO Credentials (id, name, source, type, preferences) VALUES ('d', 'Cookies', 'gallery-dl:site', 'cookies', '{}')",
                    [],
                )?;
                let added: (Option<String>, Option<String>) = connection.query_row(
                    "SELECT login, password FROM Credentials WHERE id = 'd'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                Ok((kept, added))
            })
            .await
            .unwrap();
        assert_eq!(kept.3, "me");
        assert_eq!(kept.4, "secret");
        assert_eq!((kept.7, kept.8, kept.9.as_str()), (9, 42, "session ended"));
        assert_eq!(added, (None, None));
    }

    #[tokio::test]
    async fn backup_max_versions_migration_backfills_one() {
        let connection = Connection::open_in_memory().await.unwrap();
        connection
            .call(|connection| {
                connection.execute_batch(
                    "CREATE TABLE Libraries (id TEXT PRIMARY KEY);
                     CREATE TABLE Backups_Files (id TEXT, backup TEXT, file TEXT);
                     CREATE TABLE Backups (id TEXT PRIMARY KEY);
                     CREATE TABLE Credentials (id TEXT PRIMARY KEY, name TEXT NOT NULL, source TEXT NOT NULL, type TEXT NOT NULL, login TEXT NOT NULL, password TEXT NOT NULL, preferences TEXT NOT NULL, user_ref TEXT, refreshtoken TEXT, expires INTEGER);
                     INSERT INTO Backups (id) VALUES ('existing');
                     CREATE TABLE progress (type TEXT, id TEXT, user_ref TEXT, parent TEXT, progress INTEGER, modified INTEGER DEFAULT 0, PRIMARY KEY (type, id, user_ref)) WITHOUT ROWID;
                     PRAGMA user_version = 12;",
                )?;
                Ok(())
            })
            .await
            .unwrap();

        migrate_database(&connection).await.unwrap();
        let (max_versions, max_database_versions) = connection
            .call(|connection| {
                Ok(connection.query_row(
                    "SELECT maxVersions, maxDatabaseVersions FROM Backups WHERE id = 'existing'",
                    [],
                    |row| Ok((row.get::<_, u32>(0)?, row.get::<_, u32>(1)?)),
                )?)
            })
            .await
            .unwrap();

        assert_eq!(max_versions, 1);
        assert_eq!(max_database_versions, 3);
    }
}
