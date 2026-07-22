//! Folder-path encoding for linkding's flat tag namespace.

pub const FOLDER_PREFIX: &str = "folder.";
const SEP: char = '.';

pub fn slug_segment(s: &str) -> String {
    s.trim()
        .to_lowercase()
        .chars()
        .filter_map(|c| match c {
            '.' => Some('_'),
            c if c.is_whitespace() => Some('-'),
            c if c.is_control() => None,
            c => Some(c),
        })
        .collect()
}

pub fn encode_folder(path: &[String]) -> Option<String> {
    let segs: Vec<String> = path
        .iter()
        .map(|s| slug_segment(s))
        .filter(|s| !s.is_empty())
        .collect();
    (!segs.is_empty()).then(|| format!("{FOLDER_PREFIX}{}", segs.join(".")))
}

pub fn decode_folder(tag: &str) -> Option<Vec<String>> {
    let segs: Vec<String> = tag
        .strip_prefix(FOLDER_PREFIX)?
        .split(SEP)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    (!segs.is_empty()).then_some(segs)
}

pub fn is_folder_tag(tag: &str) -> bool {
    tag.starts_with(FOLDER_PREFIX)
}

pub fn partition_tags(tags: &[String]) -> (Option<Vec<String>>, Vec<String>) {
    let mut folder = None;
    let mut user = Vec::new();
    for tag in tags {
        match decode_folder(tag) {
            Some(path)
                if folder
                    .as_ref()
                    .is_none_or(|current: &Vec<String>| path.len() > current.len()) =>
            {
                folder = Some(path);
            }
            Some(_) => {}
            None => user.push(tag.clone()),
        }
    }
    (folder, user)
}
