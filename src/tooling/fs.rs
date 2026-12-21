mod backend;
mod patch_format;
mod types;

pub(crate) use self::backend::{file_exists, file_mode, read_bytes_bounded, write_bytes};
pub use self::types::*;

use super::edit::{apply_text_edits, unified_diff, EditOutcome};
use crate::{
    core::{
        config::{TargetConfig, FILE_TRANSFER_HARD_MAX_BYTES},
        error::{Error, Result},
        policy::{self, FileAccess},
        state::AppState,
        target::{TargetId, TargetSource},
        util::{revision_matches, sha256_hex, truncate_bytes},
    },
    transport::ssh,
};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use std::{collections::HashSet, fs, time::Duration};

const MAX_BATCH_FILE_READS: usize = 32;
const MAX_FS_READ_BYTES: usize = 16 * 1024 * 1024;

fn max_fs_read_bytes(config: &TargetConfig) -> usize {
    policy::target_policy(config)
        .max_output_bytes
        .clamp(MAX_FS_READ_BYTES, FILE_TRANSFER_HARD_MAX_BYTES)
}

#[derive(Debug)]
struct PreparedFilePatch {
    path: String,
    original: String,
    text: String,
    old_sha256: String,
    new_sha256: String,
    changed: bool,
}

pub fn read(state: &AppState, req: FileReadRequest) -> Result<FileReadResponse> {
    if req.path.is_some() && !req.files.is_empty() {
        return Err(Error::Tool(
            "read accepts either path or files, not both".to_string(),
        ));
    }
    if req.path.is_none() && req.files.is_empty() {
        return Err(Error::Tool(
            "read requires path or at least one files entry".to_string(),
        ));
    }
    if req.files.len() > MAX_BATCH_FILE_READS {
        return Err(Error::Tool(format!(
            "read accepts at most {MAX_BATCH_FILE_READS} files per batch"
        )));
    }
    if !req.files.is_empty() && (req.start_line.is_some() || req.end_line.is_some()) {
        return Err(Error::Tool(
            "top-level start_line/end_line are only valid with path; put line ranges on each files entry"
                .to_string(),
        ));
    }

    let (target, source) = state.resolve_target(req.target.as_deref())?;
    let config = state.get_target_config(&target)?;
    let target_policy = policy::target_policy(config);
    let timeout = Duration::from_millis(req.timeout_ms.unwrap_or(target_policy.default_timeout_ms));
    let resolved_target = state.resolved_target_value(target.clone(), source);

    // Single-path reads and multi-file reads are both first-class API modes.
    // while newer callers migrate to files[] batch requests.
    if let Some(path) = req.path {
        let spec = FileReadSpec {
            path,
            max_bytes: req.max_bytes,
            start_line: req.start_line,
            end_line: req.end_line,
        };
        let max_bytes = spec
            .max_bytes
            .unwrap_or(target_policy.max_output_bytes)
            .min(target_policy.max_output_bytes);
        let (file, _) = read_file_item(state, &target, config, source, spec, timeout, max_bytes)?;
        return Ok(FileReadResponse::Single(FileReadSingleResponse {
            resolved_target,
            file,
        }));
    }

    let requested_count = req.files.len();
    let mut remaining = req
        .max_bytes
        .unwrap_or(target_policy.max_output_bytes)
        .min(target_policy.max_output_bytes);
    let mut files = Vec::with_capacity(requested_count);

    for (index, spec) in req.files.into_iter().enumerate() {
        let path = spec.path.clone();
        let max_bytes = spec
            .max_bytes
            .unwrap_or(target_policy.max_output_bytes)
            .min(target_policy.max_output_bytes)
            .min(remaining);
        match read_file_item(state, &target, config, source, spec, timeout, max_bytes) {
            Ok((file, returned_bytes)) => {
                remaining = remaining.saturating_sub(returned_bytes);
                files.push(FileReadBatchItemResponse {
                    index,
                    path: file.path,
                    success: true,
                    encoding: Some(file.encoding),
                    content: Some(file.content),
                    sha256: Some(file.sha256),
                    bytes: Some(file.bytes),
                    truncated: file.truncated,
                    start_line: file.start_line,
                    end_line: file.end_line,
                    error: None,
                });
            }
            Err(error) => files.push(FileReadBatchItemResponse {
                index,
                path,
                success: false,
                encoding: None,
                content: None,
                sha256: None,
                bytes: None,
                truncated: false,
                start_line: None,
                end_line: None,
                error: Some(error.to_string()),
            }),
        }
    }

    let succeeded = files.iter().filter(|file| file.success).count();
    let truncated = files.iter().any(|file| file.truncated);
    Ok(FileReadResponse::Batch(FileReadBatchResponse {
        resolved_target,
        requested_count,
        succeeded,
        failed: requested_count.saturating_sub(succeeded),
        truncated,
        files,
    }))
}

fn read_file_item(
    state: &AppState,
    target: &TargetId,
    config: &TargetConfig,
    source: TargetSource,
    spec: FileReadSpec,
    timeout: Duration,
    max_bytes: usize,
) -> Result<(FileReadItemResponse, usize)> {
    policy::check_file(target, config, &spec.path, FileAccess::Read, source)?;
    let bytes = read_bytes_bounded(
        state,
        target,
        config,
        &spec.path,
        timeout,
        max_fs_read_bytes(config),
    )?;
    let sha256 = sha256_hex(&bytes);
    let original_len = bytes.len();
    let (selected, start_line, end_line) =
        select_line_range(bytes, spec.start_line, spec.end_line)?;
    let (selected, truncated) = truncate_bytes(selected, Some(max_bytes));
    let returned_bytes = selected.len();
    let (encoding, content) = match String::from_utf8(selected.clone()) {
        Ok(text) => ("utf-8".to_string(), text),
        Err(_) => ("base64".to_string(), BASE64.encode(&selected)),
    };

    Ok((
        FileReadItemResponse {
            path: spec.path,
            encoding,
            content,
            sha256,
            bytes: original_len,
            truncated,
            start_line,
            end_line,
        },
        returned_bytes,
    ))
}

fn require_revision(
    actual_sha256: &str,
    expected_revision: Option<&str>,
    operation: &str,
) -> Result<()> {
    if let Some(expected) = expected_revision {
        if !revision_matches(actual_sha256, expected) {
            return Err(Error::Tool(format!(
                "file changed before {operation}: expected revision {expected} no longer matches"
            )));
        }
    }
    Ok(())
}

pub fn edit(state: &AppState, req: FileEditRequest) -> Result<FileEditResponse> {
    let (target, source) = state.resolve_target(req.target.as_deref())?;
    let config = state.get_target_config(&target)?;
    policy::check_file(&target, config, &req.path, FileAccess::Read, source)?;
    policy::check_file(&target, config, &req.path, FileAccess::Write, source)?;

    let timeout = Duration::from_millis(
        req.timeout_ms
            .unwrap_or_else(|| policy::target_policy(config).default_timeout_ms),
    );
    let original_bytes = read_bytes_bounded(
        state,
        &target,
        config,
        &req.path,
        timeout,
        max_fs_read_bytes(config),
    )?;
    let original = String::from_utf8(original_bytes).map_err(|_| {
        Error::Tool("file_edit currently supports UTF-8 text files only".to_string())
    })?;

    if req.expected_revision.is_some() {
        let existing_hash = sha256_hex(original.as_bytes());
        require_revision(&existing_hash, req.expected_revision.as_deref(), "edit")?;
    }

    let EditOutcome {
        changed,
        old_sha256,
        new_sha256,
        diff,
        text,
    } = apply_text_edits(&original, &req.edits)?;

    if changed && !req.dry_run {
        write_bytes(
            state,
            &target,
            config,
            &req.path,
            text.as_bytes(),
            None,
            timeout,
        )?;
    }

    Ok(FileEditResponse {
        resolved_target: state.resolved_target_value(target, source),
        path: req.path,
        changed,
        written: changed && !req.dry_run,
        old_sha256,
        new_sha256,
        diff,
    })
}

pub fn write(state: &AppState, req: FileWriteRequest) -> Result<FileWriteResponse> {
    let (target, source) = state.resolve_target(req.target.as_deref())?;
    let config = state.get_target_config(&target)?;
    policy::check_file(&target, config, &req.path, FileAccess::Write, source)?;

    let can_read = policy::check_file(&target, config, &req.path, FileAccess::Read, source).is_ok();
    if req.expected_revision.is_some() && !can_read {
        policy::check_file(&target, config, &req.path, FileAccess::Read, source)?;
    }

    let timeout = Duration::from_millis(
        req.timeout_ms
            .unwrap_or_else(|| policy::target_policy(config).default_timeout_ms),
    );
    let mode = req.mode.as_deref().map(parse_mode).transpose()?;
    let content = match req.encoding {
        FileContentEncoding::Utf8 => req.content.into_bytes(),
        FileContentEncoding::Base64 => BASE64
            .decode(req.content.as_bytes())
            .map_err(|err| Error::Tool(format!("invalid base64 file content: {err}")))?,
    };

    let exists = file_exists(state, &target, config, &req.path, timeout)?;
    if exists && !req.overwrite && req.expected_revision.is_none() {
        return Err(Error::Tool(
            "file already exists; supply expected_revision or overwrite=true".to_string(),
        ));
    }

    let old_bytes = if exists && can_read {
        if req.expected_revision.is_some() {
            Some(read_bytes_bounded(
                state,
                &target,
                config,
                &req.path,
                timeout,
                max_fs_read_bytes(config),
            )?)
        } else {
            read_bytes_bounded(
                state,
                &target,
                config,
                &req.path,
                timeout,
                max_fs_read_bytes(config),
            )
            .ok()
        }
    } else {
        None
    };
    let old_sha256 = old_bytes.as_deref().map(sha256_hex);

    if let Some(expected) = req.expected_revision.as_deref() {
        match old_sha256.as_deref() {
            Some(actual) => require_revision(actual, Some(expected), "write")?,
            None => {
                return Err(Error::Tool(
                    "file does not exist but expected_revision was supplied".into(),
                ))
            }
        }
    }

    let new_sha256 = sha256_hex(&content);
    let new_text = std::str::from_utf8(&content).ok();
    let diff = if can_read {
        old_bytes
            .as_deref()
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .zip(new_text)
            .map(|(old, new)| unified_diff(old, new))
            .unwrap_or_default()
    } else {
        String::new()
    };
    let encoding = if new_text.is_some() {
        "utf-8"
    } else {
        "base64"
    };

    write_bytes(state, &target, config, &req.path, &content, mode, timeout)?;

    Ok(FileWriteResponse {
        resolved_target: state.resolved_target_value(target, source),
        path: req.path,
        created: !exists,
        written: true,
        old_sha256,
        new_sha256,
        bytes: content.len(),
        encoding: encoding.to_string(),
        diff,
    })
}

pub fn delete(state: &AppState, req: FileDeleteRequest) -> Result<FileDeleteResponse> {
    let (target, source) = state.resolve_target(req.target.as_deref())?;
    let config = state.get_target_config(&target)?;
    policy::check_file(&target, config, &req.path, FileAccess::Write, source)?;

    let can_read = policy::check_file(&target, config, &req.path, FileAccess::Read, source).is_ok();
    if !can_read && (req.dry_run || req.expected_revision.is_some()) {
        policy::check_file(&target, config, &req.path, FileAccess::Read, source)?;
    }

    let timeout = Duration::from_millis(
        req.timeout_ms
            .unwrap_or_else(|| policy::target_policy(config).default_timeout_ms),
    );

    let (old_sha256, bytes_len, encoding, content) = if can_read {
        let bytes = read_bytes_bounded(
            state,
            &target,
            config,
            &req.path,
            timeout,
            max_fs_read_bytes(config),
        )?;
        let old_sha256 = sha256_hex(&bytes);
        require_revision(&old_sha256, req.expected_revision.as_deref(), "delete")?;
        let (encoding, content) = match String::from_utf8(bytes.clone()) {
            Ok(text) => ("utf-8".to_string(), text),
            Err(_) => ("base64".to_string(), BASE64.encode(&bytes)),
        };
        (
            Some(old_sha256),
            Some(bytes.len()),
            Some(encoding),
            Some(content),
        )
    } else {
        (None, None, None, None)
    };

    if !req.dry_run {
        match (target.clone(), config) {
            (TargetId::Local, TargetConfig::Local(_)) => fs::remove_file(&req.path)?,
            (TargetId::Ssh(name), TargetConfig::Ssh(ssh_config)) => {
                ssh::remove_file(&state.ssh_sessions, &name, ssh_config, &req.path, timeout)?
            }
            _ => {
                return Err(Error::Target(format!(
                    "target {target} has mismatched config"
                )))
            }
        }
    }

    Ok(FileDeleteResponse {
        resolved_target: state.resolved_target_value(target, source),
        path: req.path,
        deleted: !req.dry_run,
        written: !req.dry_run,
        old_sha256,
        bytes: bytes_len,
        encoding,
        content,
    })
}

pub fn patch(state: &AppState, req: FilePatchRequest) -> Result<FilePatchResponse> {
    let (target, source) = state.resolve_target(req.target.as_deref())?;
    let config = state.get_target_config(&target)?;
    let timeout = Duration::from_millis(
        req.timeout_ms
            .unwrap_or_else(|| policy::target_policy(config).default_timeout_ms),
    );

    let sections = patch_format::split(&req.patch)?;
    if sections.len() <= 1 {
        policy::check_file(&target, config, &req.path, FileAccess::Read, source)?;
        policy::check_file(&target, config, &req.path, FileAccess::Write, source)?;
        let patch_text = sections
            .first()
            .map(|section| section.patch.as_str())
            .unwrap_or(req.patch.as_str());
        let prepared = prepare_file_patch(
            state,
            &target,
            config,
            &req.path,
            patch_text,
            req.expected_revision.as_deref(),
            timeout,
        )?;
        if prepared.changed && !req.dry_run {
            write_bytes(
                state,
                &target,
                config,
                &prepared.path,
                prepared.text.as_bytes(),
                None,
                timeout,
            )?;
        }
        let changed = prepared.changed;
        let old_sha256 = prepared.old_sha256.clone();
        let new_sha256 = prepared.new_sha256.clone();
        let files = vec![patch_file_response(&prepared, !req.dry_run)];
        return Ok(FilePatchResponse {
            resolved_target: state.resolved_target_value(target, source),
            path: req.path,
            changed,
            written: changed && !req.dry_run,
            old_sha256: Some(old_sha256),
            new_sha256: Some(new_sha256),
            files,
        });
    }

    if req.expected_revision.is_some() {
        return Err(Error::Tool(
            "expected_revision is only valid for single-file patches".to_string(),
        ));
    }

    let mut prepared_files = Vec::with_capacity(sections.len());
    let mut seen = HashSet::new();
    for section in &sections {
        let patch_path = patch_format::resolve_path(&req.path, section)?;
        if !seen.insert(patch_path.clone()) {
            return Err(Error::Tool(format!(
                "multi-file patch contains duplicate target path {patch_path:?}"
            )));
        }
        policy::check_file(&target, config, &patch_path, FileAccess::Read, source)?;
        policy::check_file(&target, config, &patch_path, FileAccess::Write, source)?;
        prepared_files.push(prepare_file_patch(
            state,
            &target,
            config,
            &patch_path,
            &section.patch,
            None,
            timeout,
        )?);
    }

    let changed = prepared_files.iter().any(|file| file.changed);
    if !req.dry_run {
        let mut written = Vec::new();
        for (index, prepared) in prepared_files.iter().enumerate() {
            if !prepared.changed {
                continue;
            }
            if let Err(write_err) = write_bytes(
                state,
                &target,
                config,
                &prepared.path,
                prepared.text.as_bytes(),
                None,
                timeout,
            ) {
                let mut rollback_errors = Vec::new();
                for previous_index in written.into_iter().rev() {
                    let previous: &PreparedFilePatch = &prepared_files[previous_index];
                    if let Err(rollback_err) = write_bytes(
                        state,
                        &target,
                        config,
                        &previous.path,
                        previous.original.as_bytes(),
                        None,
                        timeout,
                    ) {
                        rollback_errors.push(format!("{}: {rollback_err}", previous.path));
                    }
                }
                let rollback_note = if rollback_errors.is_empty() {
                    "previous writes were rolled back".to_string()
                } else {
                    format!("rollback also failed for {}", rollback_errors.join(", "))
                };
                return Err(Error::Tool(format!(
                    "multi-file patch write failed for {}: {write_err}; {rollback_note}",
                    prepared.path
                )));
            }
            written.push(index);
        }
    }
    let files = prepared_files
        .iter()
        .map(|prepared| patch_file_response(prepared, !req.dry_run))
        .collect();

    Ok(FilePatchResponse {
        resolved_target: state.resolved_target_value(target, source),
        path: req.path,
        changed,
        written: changed && !req.dry_run,
        old_sha256: None,
        new_sha256: None,
        files,
    })
}

fn prepare_file_patch(
    state: &AppState,
    target: &TargetId,
    config: &TargetConfig,
    path: &str,
    patch_text: &str,
    expected_revision: Option<&str>,
    timeout: Duration,
) -> Result<PreparedFilePatch> {
    let original_bytes = read_bytes_bounded(
        state,
        target,
        config,
        path,
        timeout,
        max_fs_read_bytes(config),
    )?;
    let original = String::from_utf8(original_bytes).map_err(|_| {
        Error::Tool(format!(
            "write patch currently supports UTF-8 text files only: {path}"
        ))
    })?;
    let old_sha256 = sha256_hex(original.as_bytes());
    require_revision(&old_sha256, expected_revision, "patch")?;
    let patch = diffy::Patch::from_str(patch_text)
        .map_err(|err| Error::Tool(format!("invalid unified patch for {path}: {err}")))?;
    let text = diffy::apply(&original, &patch)
        .map_err(|err| Error::Tool(format!("patch does not apply to {path}: {err}")))?;
    let changed = text != original;
    let new_sha256 = sha256_hex(text.as_bytes());

    Ok(PreparedFilePatch {
        path: path.to_string(),
        original,
        text,
        old_sha256,
        new_sha256,
        changed,
    })
}

fn patch_file_response(
    prepared: &PreparedFilePatch,
    writes_enabled: bool,
) -> FilePatchFileResponse {
    FilePatchFileResponse {
        path: prepared.path.clone(),
        changed: prepared.changed,
        written: prepared.changed && writes_enabled,
        old_sha256: prepared.old_sha256.clone(),
        new_sha256: prepared.new_sha256.clone(),
    }
}

pub fn move_path(state: &AppState, req: FileMoveRequest) -> Result<FileMoveResponse> {
    let (target, source_kind) = state.resolve_target(req.target.as_deref())?;
    let config = state.get_target_config(&target)?;
    policy::check_file(&target, config, &req.source, FileAccess::Write, source_kind)?;
    policy::check_file(
        &target,
        config,
        &req.destination,
        FileAccess::Write,
        source_kind,
    )?;
    let timeout = Duration::from_millis(
        req.timeout_ms
            .unwrap_or_else(|| policy::target_policy(config).default_timeout_ms),
    );

    match (target.clone(), config) {
        (TargetId::Local, TargetConfig::Local(_)) => {
            move_local_path(&req.source, &req.destination, req.overwrite)?;
        }
        (TargetId::Ssh(name), TargetConfig::Ssh(ssh_config)) => ssh::move_path(
            &state.ssh_sessions,
            &name,
            ssh_config,
            &req.source,
            &req.destination,
            req.overwrite,
            timeout,
        )?,
        _ => {
            return Err(Error::Target(format!(
                "target {target} has mismatched config"
            )))
        }
    }

    Ok(FileMoveResponse {
        resolved_target: state.resolved_target_value(target, source_kind),
        source: req.source,
        destination: req.destination,
        moved: true,
    })
}

fn move_local_path(source: &str, destination: &str, overwrite: bool) -> Result<()> {
    let src_meta = fs::symlink_metadata(source).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            Error::Tool(format!("source path does not exist: {source}"))
        } else {
            Error::Io(err)
        }
    })?;
    let dst_meta = match fs::symlink_metadata(destination) {
        Ok(meta) => Some(meta),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(Error::Io(err)),
    };

    if let Some(dst_meta) = &dst_meta {
        if !overwrite {
            return Err(Error::Tool(
                "destination already exists; set overwrite=true to replace it".to_string(),
            ));
        }
        if is_same_local_path(source, destination, &src_meta, dst_meta) {
            return Ok(());
        }
        if dst_meta.is_dir() && !dst_meta.file_type().is_symlink() {
            return Err(Error::Tool(
                "refusing to overwrite an existing directory".to_string(),
            ));
        }
    }

    fs::rename(source, destination)?;
    Ok(())
}

fn is_same_local_path(
    source: &str,
    destination: &str,
    src_meta: &fs::Metadata,
    dst_meta: &fs::Metadata,
) -> bool {
    if std::path::Path::new(source) == std::path::Path::new(destination) {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if src_meta.dev() == dst_meta.dev() && src_meta.ino() == dst_meta.ino() {
            return true;
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (src_meta, dst_meta);
        if let (Ok(src_canon), Ok(dst_canon)) =
            (fs::canonicalize(source), fs::canonicalize(destination))
        {
            return src_canon == dst_canon;
        }
    }
    false
}

fn select_line_range(
    bytes: Vec<u8>,
    start_line: Option<usize>,
    end_line: Option<usize>,
) -> Result<(Vec<u8>, Option<usize>, Option<usize>)> {
    if start_line.is_none() && end_line.is_none() {
        return Ok((bytes, None, None));
    }
    let text = String::from_utf8(bytes)
        .map_err(|_| Error::Tool("line-range reads require a UTF-8 text file".to_string()))?;
    let start = start_line.unwrap_or(1);
    if start == 0 {
        return Err(Error::Tool(
            "start_line is 1-based and must be at least 1".to_string(),
        ));
    }
    let end = end_line.unwrap_or(usize::MAX);
    if end < start {
        return Err(Error::Tool(
            "end_line must be greater than or equal to start_line".to_string(),
        ));
    }

    let mut selected = String::new();
    let mut actual_end = None;
    for (index, line) in text.split_inclusive('\n').enumerate() {
        let line_no = index + 1;
        if line_no < start {
            continue;
        }
        if line_no > end {
            break;
        }
        selected.push_str(line);
        actual_end = Some(line_no);
    }
    Ok((
        selected.into_bytes(),
        Some(start),
        actual_end.or(Some(start.saturating_sub(1))),
    ))
}

fn parse_mode(value: &str) -> Result<u32> {
    let value = value.trim();
    if value.is_empty() || value.len() > 4 || !value.chars().all(|ch| matches!(ch, '0'..='7')) {
        return Err(Error::Tool(format!(
            "invalid file mode {value:?}; use an octal string such as 0644 or 0755"
        )));
    }
    let parsed = u32::from_str_radix(value, 8)
        .map_err(|err| Error::Tool(format!("invalid file mode {value:?}: {err}")))?;
    if (parsed & !0o777) != 0 {
        return Err(Error::Tool(format!(
            "invalid file mode {value:?}; special permission bits (SUID/SGID/sticky) are not allowed"
        )));
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_range_is_one_based_and_preserves_newlines() {
        let (bytes, start, end) =
            select_line_range(b"one\ntwo\nthree\n".to_vec(), Some(2), Some(3)).unwrap();
        assert_eq!(bytes, b"two\nthree\n");
        assert_eq!(start, Some(2));
        assert_eq!(end, Some(3));
    }

    #[test]
    fn parses_octal_modes_and_rejects_special_bits() {
        assert_eq!(parse_mode("0755").unwrap(), 0o755);
        assert_eq!(parse_mode("644").unwrap(), 0o644);
        assert_eq!(parse_mode("0000").unwrap(), 0o000);
        assert!(parse_mode("0899").is_err());
        assert!(parse_mode("4755").is_err());
        assert!(parse_mode("2755").is_err());
        assert!(parse_mode("1777").is_err());
        assert!(parse_mode("6755").is_err());
    }

    #[test]
    fn write_only_policy_blocks_read_oracles_and_allows_blind_write_delete() {
        use crate::core::config::{Config, TargetConfig};
        use crate::tooling::edit::TextEdit;
        use tempfile::tempdir;

        let temp = tempdir().unwrap();
        let root = temp.path().join("files");
        fs::create_dir_all(&root).unwrap();
        let secret_file = root.join("secret.txt");
        fs::write(&secret_file, b"TOP_SECRET_DATA\n").unwrap();

        let mut config = Config::default();
        let local = match config.targets.get_mut("local").unwrap() {
            TargetConfig::Local(local) => local,
            _ => unreachable!(),
        };
        local.enabled = true;
        local.policy.allow_file_read = false;
        local.policy.allow_file_write = true;
        local.policy.allowed_roots = vec![root.to_string_lossy().to_string()];
        config.server.runtime_dir = temp.path().join("runtime");
        config.server.oauth_state_file = None;
        config.activity.enabled = false;
        let state = AppState::new(config).unwrap();

        let path = secret_file.to_string_lossy().to_string();

        // edit (even dry_run) must be refused when allow_file_read = false.
        let edit_err = edit(
            &state,
            FileEditRequest {
                target: Some("local".to_string()),
                path: path.clone(),
                expected_revision: None,
                edits: vec![TextEdit {
                    old: "TOP_SECRET_DATA".to_string(),
                    new: "REDACTED".to_string(),
                    replace_all: false,
                }],
                dry_run: true,
                timeout_ms: None,
            },
        )
        .unwrap_err();
        assert!(matches!(edit_err, Error::Policy(_)));

        // patch (even dry_run) must be refused when allow_file_read = false.
        let patch_err = patch(
            &state,
            FilePatchRequest {
                target: Some("local".to_string()),
                path: path.clone(),
                patch: "--- a/secret.txt\n+++ b/secret.txt\n@@ -1 +1 @@\n-TOP_SECRET_DATA\n+X\n"
                    .to_string(),
                expected_revision: None,
                dry_run: true,
                timeout_ms: None,
            },
        )
        .unwrap_err();
        assert!(matches!(patch_err, Error::Policy(_)));

        // delete dry_run must be refused when allow_file_read = false (no content leak).
        let delete_dry_err = delete(
            &state,
            FileDeleteRequest {
                target: Some("local".to_string()),
                path: path.clone(),
                expected_revision: None,
                dry_run: true,
                timeout_ms: None,
            },
        )
        .unwrap_err();
        assert!(matches!(delete_dry_err, Error::Policy(_)));
        assert!(secret_file.exists());

        // write with expected_revision must be refused when allow_file_read = false.
        let write_rev_err = write(
            &state,
            FileWriteRequest {
                target: Some("local".to_string()),
                path: path.clone(),
                content: "new\n".to_string(),
                encoding: FileContentEncoding::Utf8,
                expected_revision: Some("000000000000".to_string()),
                overwrite: true,
                mode: None,
                timeout_ms: None,
            },
        )
        .unwrap_err();
        assert!(matches!(write_rev_err, Error::Policy(_)));

        // blind write with overwrite=true succeeds without reading or leaking old content/diff.
        let written = write(
            &state,
            FileWriteRequest {
                target: Some("local".to_string()),
                path: path.clone(),
                content: "replaced\n".to_string(),
                encoding: FileContentEncoding::Utf8,
                expected_revision: None,
                overwrite: true,
                mode: None,
                timeout_ms: None,
            },
        )
        .unwrap();
        assert!(written.written);
        assert!(written.old_sha256.is_none());
        assert!(written.diff.is_empty());
        assert_eq!(fs::read(&secret_file).unwrap(), b"replaced\n");

        // blind delete succeeds without returning content/old_sha256/bytes/encoding.
        let deleted = delete(
            &state,
            FileDeleteRequest {
                target: Some("local".to_string()),
                path,
                expected_revision: None,
                dry_run: false,
                timeout_ms: None,
            },
        )
        .unwrap();
        assert!(deleted.deleted);
        assert!(deleted.content.is_none());
        assert!(deleted.old_sha256.is_none());
        assert!(deleted.bytes.is_none());
        assert!(deleted.encoding.is_none());
        assert!(!secret_file.exists());
    }

    #[test]
    fn move_local_path_preserves_destination_on_missing_source_and_same_path() {
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let existing = dir.path().join("important.txt");
        let missing = dir.path().join("does-not-exist.txt");
        fs::write(&existing, b"keep-me").unwrap();

        // Missing source with overwrite=true must fail and NOT delete destination.
        let err = move_local_path(
            &missing.to_string_lossy(),
            &existing.to_string_lossy(),
            true,
        )
        .unwrap_err();
        assert!(
            matches!(err, Error::Tool(_)),
            "expected Tool error, got {err:?}"
        );
        assert_eq!(fs::read(&existing).unwrap(), b"keep-me");

        // source == destination with overwrite=true must preserve the file intact.
        move_local_path(
            &existing.to_string_lossy(),
            &existing.to_string_lossy(),
            true,
        )
        .unwrap();
        assert_eq!(fs::read(&existing).unwrap(), b"keep-me");

        // Equivalent path (dir/./important.txt) with overwrite=true must also preserve the file.
        let alias = dir.path().join(".").join("important.txt");
        move_local_path(&existing.to_string_lossy(), &alias.to_string_lossy(), true).unwrap();
        assert_eq!(fs::read(&existing).unwrap(), b"keep-me");

        // Refusing to overwrite an existing non-symlink directory still holds.
        let target_dir = dir.path().join("subdir");
        fs::create_dir(&target_dir).unwrap();
        let dir_err = move_local_path(
            &existing.to_string_lossy(),
            &target_dir.to_string_lossy(),
            true,
        )
        .unwrap_err();
        assert!(
            matches!(dir_err, Error::Tool(_)),
            "expected Tool error when overwriting dir, got {dir_err:?}"
        );
        assert!(target_dir.is_dir());
        assert_eq!(fs::read(&existing).unwrap(), b"keep-me");

        // Moving a directory onto an existing regular file with overwrite=true must fail
        // without first deleting the destination regular file.
        #[cfg(unix)]
        {
            let dir_to_file = move_local_path(
                &target_dir.to_string_lossy(),
                &existing.to_string_lossy(),
                true,
            );
            assert!(dir_to_file.is_err());
            assert_eq!(
                fs::read(&existing).unwrap(),
                b"keep-me",
                "failed rename must not destroy existing destination"
            );
        }

        // Atomic overwrite of an existing regular file succeeds and replaces content.
        let replacement = dir.path().join("new.txt");
        fs::write(&replacement, b"updated").unwrap();
        move_local_path(
            &replacement.to_string_lossy(),
            &existing.to_string_lossy(),
            true,
        )
        .unwrap();
        assert!(!replacement.exists());
        assert_eq!(fs::read(&existing).unwrap(), b"updated");
    }
}
