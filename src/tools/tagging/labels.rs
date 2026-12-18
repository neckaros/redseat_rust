//! Reading of the tag list (one tag per output score) and of a per tag thresholds file.

use std::collections::VecDeque;

use super::{
    PredictionTag, PredictionTagKind, TaggingError, TaggingResult, description::TagListFormat,
};

/// The tags of a model, at the index of their output score. A line that names nothing
/// keeps its place as `None`.
pub fn parse_tag_list(
    content: &str,
    format: TagListFormat,
    id_prefix: &str,
) -> Vec<Option<PredictionTag>> {
    match format {
        TagListFormat::WdCsv => parse_wd_csv(content, id_prefix),
        TagListFormat::PlainList => content
            .lines()
            .enumerate()
            .map(|(index, line)| {
                let line = line.trim();
                (!line.is_empty()).then(|| {
                    tag(
                        index,
                        format!("{id_prefix}:{index}"),
                        line,
                        PredictionTagKind::Tag,
                    )
                })
            })
            .collect(),
    }
}

fn parse_wd_csv(content: &str, id_prefix: &str) -> Vec<Option<PredictionTag>> {
    let mut lines = content.lines().peekable();
    // A header (`tag_id,name,category,count`) has a word for an id. An empty first row
    // is not one: it holds the place of the first output score.
    if let Some(first) = lines.peek() {
        let fields = split_csv_line(first);
        if fields.first().is_some_and(|id| {
            let id = id.trim();
            !id.is_empty() && id.parse::<i64>().is_err()
        }) {
            lines.next();
        }
    }
    lines
        .enumerate()
        .map(|(index, line)| {
            let fields = split_csv_line(line);
            let id = fields.first()?.trim();
            let name = fields.get(1)?.trim();
            if id.is_empty() || name.is_empty() {
                return None;
            }
            let kind = match fields.get(2).map(|kind| kind.trim()) {
                Some("9") => PredictionTagKind::Category,
                Some("4") => PredictionTagKind::Character,
                _ => PredictionTagKind::Tag,
            };
            Some(tag(index, format!("{id_prefix}:{id}"), name, kind))
        })
        .collect()
}

/// `name` may hold alternative names after `|`; `_` stands for a space.
fn tag(index: usize, id: String, name: &str, kind: PredictionTagKind) -> PredictionTag {
    let name = name.replace('_', " ").replace('"', "");
    let mut names: VecDeque<String> = name.split('|').map(|t| t.trim().to_string()).collect();
    let name = names.pop_front().unwrap_or(name);
    PredictionTag {
        index,
        id,
        name,
        alts: names.into_iter().filter(|alt| !alt.is_empty()).collect(),
        kind,
    }
}

/// Fields of a CSV line; a field in double quotes may hold commas (`""` is a quote).
fn split_csv_line(line: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                field.push('"');
                chars.next();
            }
            '"' => quoted = !quoted,
            ',' if !quoted => fields.push(std::mem::take(&mut field)),
            c => field.push(c),
        }
    }
    fields.push(field);
    fields
}

/// One threshold per line, at the index of the tag it applies to. An empty line has
/// none (the tag's category or the global threshold applies).
pub fn parse_thresholds(content: &str) -> TaggingResult<Vec<Option<f32>>> {
    content
        .lines()
        .enumerate()
        .map(|(index, line)| {
            let line = line.trim();
            if line.is_empty() {
                return Ok(None);
            }
            line.parse::<f32>().map(Some).map_err(|_| {
                TaggingError::InvalidInput(format!(
                    "threshold of line {} is not a number: {line}",
                    index + 1
                ))
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(tags: &[Option<PredictionTag>]) -> Vec<Option<&str>> {
        tags.iter()
            .map(|tag| tag.as_ref().map(|tag| tag.name.as_str()))
            .collect()
    }

    #[test]
    fn wd_csv_without_header() {
        let tags = parse_tag_list(
            "9999999,general,9,1\n212816,1girl,0,4\n1,hatsune_miku,4,10\n",
            TagListFormat::WdCsv,
            "wd-v1-4-tags",
        );
        assert_eq!(
            names(&tags),
            [Some("general"), Some("1girl"), Some("hatsune miku")]
        );
        let miku = tags[2].as_ref().unwrap();
        assert_eq!(miku.index, 2);
        assert_eq!(miku.id, "wd-v1-4-tags:1");
        assert_eq!(miku.kind, PredictionTagKind::Character);
        assert_eq!(tags[0].as_ref().unwrap().kind, PredictionTagKind::Category);
        assert_eq!(tags[1].as_ref().unwrap().kind, PredictionTagKind::Tag);
    }

    #[test]
    fn wd_csv_header_is_skipped() {
        let tags = parse_tag_list(
            "tag_id,name,category,count\n9999999,general,9,1\n212816,1girl,0,4\n",
            TagListFormat::WdCsv,
            "wd-v3",
        );
        assert_eq!(names(&tags), [Some("general"), Some("1girl")]);
        assert_eq!(tags[0].as_ref().unwrap().index, 0);
        assert_eq!(tags[1].as_ref().unwrap().id, "wd-v3:212816");
    }

    #[test]
    fn wd_csv_empty_first_row_keeps_its_place() {
        for first in ["", ",,,"] {
            let tags = parse_tag_list(
                &format!("{first}\n9999999,general,9,1\n212816,1girl,0,4\n"),
                TagListFormat::WdCsv,
                "wd-v3",
            );
            assert_eq!(names(&tags), [None, Some("general"), Some("1girl")]);
            assert_eq!(tags[1].as_ref().unwrap().index, 1);
        }
    }

    #[test]
    fn wd_csv_quotes_and_alternative_names() {
        let tags = parse_tag_list(
            "1,\"one, two\",0,3\n2,cat|kitty,0,1\n\n3,dog,1,1",
            TagListFormat::WdCsv,
            "p",
        );
        assert_eq!(
            names(&tags),
            [Some("one, two"), Some("cat"), None, Some("dog")]
        );
        assert_eq!(tags[1].as_ref().unwrap().alts, ["kitty"]);
        // Categories other than rating and character are general tags.
        assert_eq!(tags[3].as_ref().unwrap().kind, PredictionTagKind::Tag);
        assert_eq!(tags[3].as_ref().unwrap().index, 3);
    }

    #[test]
    fn plain_list() {
        let tags = parse_tag_list("cat\n\n  dog house \n", TagListFormat::PlainList, "ram");
        assert_eq!(names(&tags), [Some("cat"), None, Some("dog house")]);
        let dog = tags[2].as_ref().unwrap();
        assert_eq!(dog.id, "ram:2");
        assert_eq!(dog.index, 2);
        assert_eq!(dog.kind, PredictionTagKind::Tag);
    }

    #[test]
    fn thresholds_file() {
        assert_eq!(
            parse_thresholds("0.65\n\n0.9\n").unwrap(),
            [Some(0.65), None, Some(0.9)]
        );
        assert!(parse_thresholds("0.5\nhigh\n").is_err());
    }
}
