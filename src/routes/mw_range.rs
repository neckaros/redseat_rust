use axum::async_trait;
use axum::extract::{FromRequestParts, Query, Request, State};
use axum::http::request::Parts;
use axum::http::HeaderMap;
use axum::middleware::Next;
use axum::response::Response;
use serde::{Deserialize, Serialize};

use crate::model::users::{ConnectedUser, UserRole};

use crate::{error::Error, Result};

const BEARER: &str = "Bearer ";

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct RangeParam {
    range: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct RangeDefinition {
    pub start: Option<u64>,
    pub end: Option<u64>,
}

impl RangeDefinition {
    /// The first and last byte (inclusive) this range asks of a file of `total` bytes:
    /// `start-end` (the end clamped to the file), `start-` (to the end) or `-n` (the
    /// last `n` bytes). `None` when no byte of the file is asked for.
    pub fn resolve(&self, total: u64) -> Option<(u64, u64)> {
        let last = total.checked_sub(1)?;
        let (start, end) = match (self.start, self.end) {
            (Some(start), end) => (start, end.unwrap_or(last).min(last)),
            (None, Some(count)) if count > 0 => (total.saturating_sub(count), last),
            (None, Some(_)) => return None,
            (None, None) => (0, last),
        };
        (start <= end).then_some((start, end))
    }

    /// The same request for a part of the file that starts `offset` bytes in and runs
    /// to its end, `len` bytes long when known: an encrypted media's data after its
    /// header and thumbnail, or a password-encrypted file after its nonce. A suffix
    /// range stays a suffix, kept within the part when its length is known. Sums
    /// saturate: a huge end reaches the end of the file, a huge start nothing.
    pub fn within(&self, offset: u64, len: Option<u64>) -> RangeDefinition {
        match (self.start, self.end, len) {
            (None, Some(count), Some(len)) => RangeDefinition {
                start: Some(offset.saturating_add(len.saturating_sub(count))),
                end: None,
            },
            (None, Some(_), None) => self.clone(),
            (start, end, _) => RangeDefinition {
                start: Some(offset.saturating_add(start.unwrap_or(0))),
                end: end.map(|end| end.saturating_add(offset)),
            },
        }
    }

    /// Whether this is a suffix range (`bytes=-n`, the last bytes).
    pub fn is_suffix(&self) -> bool {
        self.start.is_none() && self.end.is_some()
    }

    pub fn header(&self) -> (reqwest::header::HeaderName, reqwest::header::HeaderValue) {
        let value = format!(
            "bytes={}-{}",
            self.start
                .and_then(|s| Some(s.to_string()))
                .unwrap_or("".to_string()),
            self.end
                .and_then(|s| Some(s.to_string()))
                .unwrap_or("".to_string())
        );
        (
            reqwest::header::RANGE,
            reqwest::header::HeaderValue::from_str(&value).unwrap(),
        )
    }
}

pub async fn mw_range(
    headers: HeaderMap,
    query: Query<RangeParam>,
    mut req: Request,
    next: Next,
) -> Result<Response> {
    let range: Option<String> = match headers.get("range").and_then(|t| t.to_str().ok()) {
        Some(range) => Some(range.to_string()),
        None => match &query.range {
            Some(range) => Some(range.to_string()),
            None => None,
        },
    };

    if let Some(range) = range {
        let range_definition = parse_range(range)?;
        req.extensions_mut().insert(range_definition);
    }
    Ok(next.run(req).await)
}

pub fn parse_range(range: String) -> Result<RangeDefinition> {
    if !range.contains("bytes=") {
        return Err(Error::InvalidRangeHeader);
    }
    let range: Vec<Option<u64>> = range
        .replace("bytes=", "")
        .split("-")
        .map(|e| e.parse::<u64>().ok())
        .collect();
    Ok(RangeDefinition {
        start: range.get(0).unwrap_or(&None).clone(),
        end: range.get(1).unwrap_or(&None).clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::{parse_range, RangeDefinition};

    fn range(start: Option<u64>, end: Option<u64>) -> RangeDefinition {
        RangeDefinition { start, end }
    }

    #[test]
    fn resolves_ranges_against_the_file_size() {
        // Bounded, with its end past the file clamped: a range in the second half of
        // the file used to be served to the end with a wrong Content-Range.
        assert_eq!(
            range(Some(1500), Some(1999)).resolve(2000),
            Some((1500, 1999))
        );
        assert_eq!(
            range(Some(1500), Some(5000)).resolve(2000),
            Some((1500, 1999))
        );
        assert_eq!(range(Some(0), Some(99)).resolve(2000), Some((0, 99)));
        // Open, suffix, whole.
        assert_eq!(range(Some(100), None).resolve(2000), Some((100, 1999)));
        assert_eq!(range(None, Some(500)).resolve(2000), Some((1500, 1999)));
        assert_eq!(range(None, Some(5000)).resolve(2000), Some((0, 1999)));
        assert_eq!(range(None, None).resolve(2000), Some((0, 1999)));
        // Nothing to serve.
        assert_eq!(range(Some(2000), None).resolve(2000), None);
        assert_eq!(range(Some(10), Some(5)).resolve(2000), None);
        assert_eq!(range(None, Some(0)).resolve(2000), None);
        assert_eq!(range(Some(0), None).resolve(0), None);
        let parsed = parse_range("bytes=-500".to_owned()).unwrap();
        assert_eq!(parsed.resolve(2000), Some((1500, 1999)));
    }

    #[test]
    fn moves_ranges_into_a_part_of_the_file() {
        let moved = range(Some(10), Some(19)).within(400, Some(1000));
        assert_eq!((moved.start, moved.end), (Some(410), Some(419)));
        let moved = range(Some(10), None).within(400, None);
        assert_eq!((moved.start, moved.end), (Some(410), None));
        // A suffix stays at the end of the file, never reaching before the part.
        let moved = range(None, Some(100)).within(400, Some(1000));
        assert_eq!((moved.start, moved.end), (Some(1300), None));
        let moved = range(None, Some(5000)).within(400, Some(1000));
        assert_eq!((moved.start, moved.end), (Some(400), None));
        let moved = range(None, Some(100)).within(16, None);
        assert_eq!((moved.start, moved.end), (None, Some(100)));
        assert!(range(None, Some(100)).is_suffix());
        assert!(!range(Some(0), Some(100)).is_suffix());
    }

    #[test]
    fn huge_ranges_saturate_instead_of_overflowing() {
        // `bytes=0-18446744073709551615`: the end reaches the end of the file.
        let moved = range(Some(0), Some(u64::MAX)).within(400, Some(1000));
        assert_eq!((moved.start, moved.end), (Some(400), Some(u64::MAX)));
        assert_eq!(moved.resolve(1400), Some((400, 1399)));
        // A start past everything asks for nothing (416), never wraps into the file.
        let moved = range(Some(u64::MAX - 10), None).within(400, Some(1000));
        assert_eq!(moved.start, Some(u64::MAX));
        assert_eq!(moved.resolve(1400), None);
    }
}

#[async_trait]
impl<S: Send + Sync> FromRequestParts<S> for RangeDefinition {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self> {
        let range = parts
            .extensions
            .get::<RangeDefinition>()
            .ok_or(Error::NoRangeHeader)?
            .clone();

        return Ok(range);
    }
}
