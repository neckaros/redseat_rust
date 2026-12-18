//! Reading of the tag list (one tag per output score) and of a per tag thresholds file.

use super::{
    PredictionTag, PredictionTagKind, TaggingError, TaggingResult, description::TagListFormat,
};

/// A file saved on Windows may start with a byte order mark: it is not part of the text.
fn without_bom(content: &str) -> &str {
    content.strip_prefix('\u{feff}').unwrap_or(content)
}

/// The tags of a model, at the index of their output score. A line that names nothing
/// keeps its place as `None`.
pub fn parse_tag_list(
    content: &str,
    format: TagListFormat,
    id_prefix: &str,
) -> Vec<Option<PredictionTag>> {
    let content = without_bom(content);
    match format {
        TagListFormat::WdCsv => parse_wd_csv(content, id_prefix),
        TagListFormat::PlainList => content
            .lines()
            .enumerate()
            .map(|(index, line)| {
                tag(
                    index,
                    format!("{id_prefix}:{index}"),
                    line,
                    PredictionTagKind::Tag,
                )
            })
            .collect(),
    }
}

fn parse_wd_csv(content: &str, id_prefix: &str) -> Vec<Option<PredictionTag>> {
    let mut lines = content.lines().peekable();
    // The header is `tag_id,name,category,count`: its second column is the word `name`.
    // Any other first row, an empty one or one whose id is not a number, is a tag.
    if let Some(first) = lines.peek() {
        let fields = split_csv_line(first);
        if fields
            .get(1)
            .is_some_and(|name| name.trim().eq_ignore_ascii_case("name"))
        {
            lines.next();
        }
    }
    lines
        .enumerate()
        .map(|(index, line)| {
            let fields = split_csv_line(line);
            let id = fields.first()?.trim();
            let name = fields.get(1)?;
            if id.is_empty() {
                return None;
            }
            let kind = match fields.get(2).map(|kind| kind.trim()) {
                Some("9") => PredictionTagKind::Category,
                Some("4") => PredictionTagKind::Character,
                _ => PredictionTagKind::Tag,
            };
            tag(index, format!("{id_prefix}:{id}"), name, kind)
        })
        .collect()
}

/// `name` may hold alternative names after `|`; `_` stands for a space. A name left
/// empty once they are read (such as `|_|`) gives no tag.
fn tag(index: usize, id: String, name: &str, kind: PredictionTagKind) -> Option<PredictionTag> {
    let name = name.replace('_', " ").replace('"', "");
    let mut names = name
        .split('|')
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    let first = names.next()?;
    Some(PredictionTag {
        index,
        id,
        name: first,
        alts: names.collect(),
        kind,
    })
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
    without_bom(content)
        .lines()
        .enumerate()
        .map(|(index, line)| {
            let line = line.trim();
            if line.is_empty() {
                return Ok(None);
            }
            match line.parse::<f32>() {
                Ok(value) if value.is_finite() => Ok(Some(value)),
                _ => Err(TaggingError::InvalidInput(format!(
                    "threshold of line {} is not a number: {line}",
                    index + 1
                ))),
            }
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
    fn wd_csv_first_row_with_a_word_for_an_id_is_a_tag() {
        let tags = parse_tag_list(
            "n01440764,tench,0\nn01443537,goldfish,0\n",
            TagListFormat::WdCsv,
            "imagenet",
        );
        assert_eq!(names(&tags), [Some("tench"), Some("goldfish")]);
        assert_eq!(tags[0].as_ref().unwrap().id, "imagenet:n01440764");
    }

    #[test]
    fn a_byte_order_mark_is_not_text() {
        let tags = parse_tag_list(
            "\u{feff}9999999,general,9,1\n212816,1girl,0,4\n",
            TagListFormat::WdCsv,
            "wd",
        );
        assert_eq!(names(&tags), [Some("general"), Some("1girl")]);
        let tags = parse_tag_list(
            "\u{feff}tag_id,name,category,count\n1,cat,0,1\n",
            TagListFormat::WdCsv,
            "wd",
        );
        assert_eq!(names(&tags), [Some("cat")]);
        let tags = parse_tag_list("\u{feff}cat\ndog\n", TagListFormat::PlainList, "ram");
        assert_eq!(names(&tags), [Some("cat"), Some("dog")]);
        assert_eq!(
            parse_thresholds("\u{feff}0.65\n0.9\n").unwrap(),
            [Some(0.65), Some(0.9)]
        );
    }

    #[test]
    fn a_name_left_empty_gives_no_tag() {
        let tags = parse_tag_list(
            "1,|_|,0,1\n2,|kitty,0,1\n3,\"\",0,1\n",
            TagListFormat::WdCsv,
            "wd",
        );
        assert_eq!(names(&tags), [None, Some("kitty"), None]);
        let tags = parse_tag_list("_\n|cat\n", TagListFormat::PlainList, "ram");
        assert_eq!(names(&tags), [None, Some("cat")]);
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
        for value in ["NaN", "inf", "-inf"] {
            assert!(parse_thresholds(value).is_err());
        }
    }
}
