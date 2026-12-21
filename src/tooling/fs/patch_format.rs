use crate::core::error::{Error, Result};

#[derive(Debug, Clone)]
pub(super) struct UnifiedFilePatch {
    old_path: String,
    new_path: String,
    pub(super) patch: String,
}

pub(super) fn split(patch: &str) -> Result<Vec<UnifiedFilePatch>> {
    let lines: Vec<&str> = patch.split_inclusive('\n').collect();
    let mut sections = Vec::new();
    let mut index = 0;

    while index < lines.len() {
        let is_header = lines[index].starts_with("--- ")
            && index + 1 < lines.len()
            && lines[index + 1].starts_with("+++ ");
        if !is_header {
            index += 1;
            continue;
        }

        let old_path = parse_header_path(lines[index], "--- ")?;
        let new_path = parse_header_path(lines[index + 1], "+++ ")?;
        let start = index;
        index += 2;

        let mut remaining_old = 0usize;
        let mut remaining_new = 0usize;

        while index < lines.len() {
            let line = lines[index];
            if remaining_old > 0 || remaining_new > 0 {
                if let Some(first) = line.as_bytes().first().copied() {
                    match first {
                        b' ' => {
                            remaining_old = remaining_old.saturating_sub(1);
                            remaining_new = remaining_new.saturating_sub(1);
                        }
                        b'-' => {
                            remaining_old = remaining_old.saturating_sub(1);
                        }
                        b'+' => {
                            remaining_new = remaining_new.saturating_sub(1);
                        }
                        b'\\' => {
                            // "\ No newline at end of file" does not consume hunk lines.
                        }
                        b'\r' | b'\n' => {
                            // Blank line representing a trailing-space-trimmed context line.
                            remaining_old = remaining_old.saturating_sub(1);
                            remaining_new = remaining_new.saturating_sub(1);
                        }
                        _ => {
                            // Unexpected line outside hunk markers: exit active hunk tracking so
                            // subsequent headers are still recognized safely.
                            remaining_old = 0;
                            remaining_new = 0;
                            continue;
                        }
                    }
                }
                index += 1;
                continue;
            }

            if let Some((old_count, new_count)) = parse_hunk_counts(line) {
                remaining_old = old_count;
                remaining_new = new_count;
                index += 1;
                continue;
            }

            if line.starts_with("diff --git ")
                || (line.starts_with("--- ")
                    && index + 1 < lines.len()
                    && lines[index + 1].starts_with("+++ "))
            {
                break;
            }
            index += 1;
        }
        sections.push(UnifiedFilePatch {
            old_path,
            new_path,
            patch: lines[start..index].concat(),
        });
    }

    Ok(sections)
}

fn parse_hunk_counts(line: &str) -> Option<(usize, usize)> {
    let rest = line.strip_prefix("@@ ")?;
    let end = rest.find(" @@")?;
    let header = &rest[..end];
    let mut parts = header.split_whitespace();
    let old_part = parts.next()?.strip_prefix('-')?;
    let new_part = parts.next()?.strip_prefix('+')?;
    if parts.next().is_some() {
        return None;
    }
    let old_count = parse_range_count(old_part)?;
    let new_count = parse_range_count(new_part)?;
    Some((old_count, new_count))
}

fn parse_range_count(range: &str) -> Option<usize> {
    match range.split_once(',') {
        Some((start, count)) => {
            start.parse::<usize>().ok()?;
            count.parse::<usize>().ok()
        }
        None => {
            range.parse::<usize>().ok()?;
            Some(1)
        }
    }
}

pub(super) fn resolve_path(base_dir: &str, section: &UnifiedFilePatch) -> Result<String> {
    if section.old_path == "/dev/null" || section.new_path == "/dev/null" {
        return Err(Error::Tool(
            "multi-file patch does not yet support creating or deleting files".to_string(),
        ));
    }

    let old_path = strip_git_prefix(&section.old_path);
    let candidate = strip_git_prefix(&section.new_path);
    if old_path != candidate {
        return Err(Error::Tool(
            "multi-file patch does not yet support file renames".to_string(),
        ));
    }
    if candidate.is_empty() {
        return Err(Error::Tool(
            "multi-file patch contains an empty target path".to_string(),
        ));
    }
    if candidate.starts_with('/')
        || candidate.contains('\0')
        || candidate
            .split('/')
            .any(|segment| segment == ".." || segment.is_empty())
    {
        return Err(Error::Tool(format!(
            "multi-file patch path {candidate:?} must be a relative path contained under the base directory"
        )));
    }

    Ok(format!(
        "{}/{}",
        base_dir.trim_end_matches('/'),
        candidate.trim_start_matches("./")
    ))
}

fn parse_header_path(line: &str, prefix: &str) -> Result<String> {
    let raw = line
        .strip_prefix(prefix)
        .ok_or_else(|| Error::Tool(format!("invalid unified patch header: {line:?}")))?
        .trim_end_matches(['\r', '\n']);
    let value = if raw.starts_with('"') {
        unquote_git_c_path(raw)?
    } else {
        raw.split('\t').next().unwrap_or("").trim().to_string()
    };
    if value.is_empty() {
        return Err(Error::Tool(
            "unified patch header has an empty path".to_string(),
        ));
    }
    if value.contains('\0') || value.contains('\n') || value.contains('\r') {
        return Err(Error::Tool(format!(
            "unified patch header contains control characters: {value:?}"
        )));
    }
    Ok(value)
}

fn unquote_git_c_path(raw: &str) -> Result<String> {
    let bytes = raw.as_bytes();
    if bytes.first() != Some(&b'"') {
        return Ok(raw.to_string());
    }
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 1usize;
    let mut closed = false;
    while i < bytes.len() {
        let byte = bytes[i];
        if byte == b'"' {
            i += 1;
            closed = true;
            break;
        }
        if byte == b'\\' {
            i += 1;
            if i >= bytes.len() {
                return Err(Error::Tool(format!(
                    "unterminated escape sequence in quoted patch path: {raw:?}"
                )));
            }
            match bytes[i] {
                b'\\' => {
                    out.push(b'\\');
                    i += 1;
                }
                b'"' => {
                    out.push(b'"');
                    i += 1;
                }
                b'a' => {
                    out.push(0x07);
                    i += 1;
                }
                b'b' => {
                    out.push(0x08);
                    i += 1;
                }
                b'f' => {
                    out.push(0x0c);
                    i += 1;
                }
                b'n' => {
                    out.push(b'\n');
                    i += 1;
                }
                b'r' => {
                    out.push(b'\r');
                    i += 1;
                }
                b't' => {
                    out.push(b'\t');
                    i += 1;
                }
                b'v' => {
                    out.push(0x0b);
                    i += 1;
                }
                d @ b'0'..=b'7' => {
                    if i + 2 >= bytes.len() {
                        return Err(Error::Tool(format!(
                            "incomplete octal escape in quoted patch path: {raw:?}"
                        )));
                    }
                    let d1 = d - b'0';
                    let d2 = bytes[i + 1];
                    let d3 = bytes[i + 2];
                    if !matches!(d2, b'0'..=b'7') || !matches!(d3, b'0'..=b'7') {
                        return Err(Error::Tool(format!(
                            "invalid octal escape in quoted patch path: {raw:?}"
                        )));
                    }
                    let value =
                        (u16::from(d1) << 6) | (u16::from(d2 - b'0') << 3) | u16::from(d3 - b'0');
                    let byte = u8::try_from(value).map_err(|_| {
                        Error::Tool(format!(
                            "octal escape out of byte range in quoted patch path: {raw:?}"
                        ))
                    })?;
                    out.push(byte);
                    i += 3;
                }
                other => {
                    return Err(Error::Tool(format!(
                        "unsupported escape \\{} in quoted patch path: {raw:?}",
                        other as char
                    )));
                }
            }
        } else {
            out.push(byte);
            i += 1;
        }
    }
    if !closed {
        return Err(Error::Tool(format!(
            "unterminated quoted patch path: {raw:?}"
        )));
    }
    let trailing = &raw[i..];
    if !trailing.is_empty() && !trailing.starts_with('\t') && !trailing.trim().is_empty() {
        return Err(Error::Tool(format!(
            "unexpected trailing content after quoted patch path: {raw:?}"
        )));
    }
    String::from_utf8(out)
        .map_err(|err| Error::Tool(format!("quoted patch path is not valid UTF-8: {err}")))
}

fn strip_git_prefix(path: &str) -> &str {
    path.strip_prefix("a/")
        .or_else(|| path.strip_prefix("b/"))
        .unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_multi_file_diff_and_strips_git_metadata() {
        let patch = "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1 +1 @@\n-old a\n+new a\ndiff --git a/src/b.rs b/src/b.rs\n--- a/src/b.rs\n+++ b/src/b.rs\n@@ -1 +1 @@\n-old b\n+new b\n";
        let sections = split(patch).expect("patch splits");
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].new_path, "b/src/a.rs");
        assert!(!sections[0].patch.contains("diff --git"));
        assert_eq!(
            resolve_path("/repo", &sections[1]).expect("path resolves"),
            "/repo/src/b.rs"
        );
    }

    #[test]
    fn does_not_split_body_lines_starting_with_triple_dash_and_plus() {
        let patch = concat!(
            "diff --git a/doc.md b/doc.md\n",
            "--- a/doc.md\n",
            "+++ b/doc.md\n",
            "@@ -1,3 +1,3 @@\n",
            " title\n",
            "--- old divider\n",
            "+++ new divider\n",
            " end\n",
            "diff --git a/other.txt b/other.txt\n",
            "--- a/other.txt\n",
            "+++ b/other.txt\n",
            "@@ -1 +1 @@\n",
            "-a\n",
            "+b\n",
        );
        let sections = split(patch).expect("patch splits");
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].old_path, "a/doc.md");
        assert!(sections[0]
            .patch
            .contains("--- old divider\n+++ new divider\n"));
        assert_eq!(sections[1].old_path, "a/other.txt");
    }

    #[test]
    fn unquotes_git_c_quoted_paths_with_spaces_and_chinese() {
        // "中文/测试 文件.txt" in UTF-8 octal:
        // 中 = E4 B8 AD = \344\270\255
        // 文 = E6 96 87 = \346\226\207
        // 测 = E6 B5 8B = \346\265\213
        // 试 = E8 AF 95 = \350\257\225
        // 文 = E6 96 87 = \346\226\207
        // 件 = E4 BB B6 = \344\273\266
        let patch = concat!(
            "diff --git \"a/\\344\\270\\255\\346\\226\\207/\\346\\265\\213\\350\\257\\225 \\346\\226\\207\\344\\273\\266.txt\" \"b/\\344\\270\\255\\346\\226\\207/\\346\\265\\213\\350\\257\\225 \\346\\226\\207\\344\\273\\266.txt\"\n",
            "--- \"a/\\344\\270\\255\\346\\226\\207/\\346\\265\\213\\350\\257\\225 \\346\\226\\207\\344\\273\\266.txt\"\t2026-01-01 00:00:00\n",
            "+++ \"b/\\344\\270\\255\\346\\226\\207/\\346\\265\\213\\350\\257\\225 \\346\\226\\207\\344\\273\\266.txt\"\t2026-01-01 00:00:01\n",
            "@@ -1 +1 @@\n",
            "-old\n",
            "+new\n",
        );
        let sections = split(patch).expect("quoted patch splits");
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].old_path, "a/中文/测试 文件.txt");
        assert_eq!(sections[0].new_path, "b/中文/测试 文件.txt");
        assert_eq!(
            resolve_path("/repo", &sections[0]).expect("quoted path resolves"),
            "/repo/中文/测试 文件.txt"
        );
    }

    #[test]
    fn handles_no_newline_marker_inside_hunk() {
        let patch = concat!(
            "--- a/a.txt\n",
            "+++ b/a.txt\n",
            "@@ -1,2 +1,2 @@\n",
            "--- line1\n",
            "+++ line1b\n",
            " last\n",
            "\\ No newline at end of file\n",
            "--- a/b.txt\n",
            "+++ b/b.txt\n",
            "@@ -1 +1 @@\n",
            "-x\n",
            "+y\n",
        );
        let sections = split(patch).expect("splits cleanly");
        assert_eq!(sections.len(), 2);
        assert!(sections[0].patch.contains("\\ No newline at end of file"));
        assert_eq!(sections[1].old_path, "a/b.txt");
    }

    #[test]
    fn rejects_create_delete_sections() {
        let section = UnifiedFilePatch {
            old_path: "/dev/null".to_string(),
            new_path: "b/new.txt".to_string(),
            patch: String::new(),
        };
        assert!(resolve_path("/repo", &section).is_err());
    }

    #[test]
    fn rejects_escape_and_rename_paths() {
        let escape = UnifiedFilePatch {
            old_path: "a/../outside.txt".to_string(),
            new_path: "b/../outside.txt".to_string(),
            patch: String::new(),
        };
        assert!(resolve_path("/repo", &escape).is_err());

        let rename = UnifiedFilePatch {
            old_path: "a/old.txt".to_string(),
            new_path: "b/new.txt".to_string(),
            patch: String::new(),
        };
        assert!(resolve_path("/repo", &rename).is_err());
    }
}
