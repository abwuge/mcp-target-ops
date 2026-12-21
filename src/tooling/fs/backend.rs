use crate::{
    core::{
        config::TargetConfig,
        error::{Error, Result},
        state::AppState,
        target::TargetId,
    },
    transport::ssh,
};
use std::{
    fs,
    io::{Read, Write},
    path::Path,
    time::Duration,
};

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

const SAFE_FILE_MODE_MASK: u32 = 0o777;

pub(crate) fn read_bytes_bounded(
    state: &AppState,
    target: &TargetId,
    config: &TargetConfig,
    path: &str,
    timeout: Duration,
    max_bytes: usize,
) -> Result<Vec<u8>> {
    match (target, config) {
        (TargetId::Local, TargetConfig::Local(_)) => read_local_bytes_bounded(path, max_bytes),
        (TargetId::Ssh(name), TargetConfig::Ssh(ssh_config)) => ssh::read_file_bounded(
            &state.ssh_sessions,
            name,
            ssh_config,
            path,
            max_bytes,
            timeout,
        ),
        _ => Err(Error::Target(format!(
            "target {target} has mismatched config"
        ))),
    }
}

pub(crate) fn read_local_bytes_bounded(path: &str, max_bytes: usize) -> Result<Vec<u8>> {
    let link_meta = fs::symlink_metadata(path)?;
    if !link_meta.is_file() && !link_meta.file_type().is_symlink() {
        return Err(Error::Tool(format!("path is not a regular file: {path}")));
    }
    if link_meta.file_type().is_symlink() {
        let target_meta = fs::metadata(path)?;
        if !target_meta.is_file() {
            return Err(Error::Tool(format!("path is not a regular file: {path}")));
        }
    }

    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(Error::Tool(format!("path is not a regular file: {path}")));
    }
    if meta.len() > max_bytes as u64 {
        return Err(Error::Tool(format!(
            "file exceeds maximum readable size of {max_bytes} bytes: {} bytes",
            meta.len()
        )));
    }

    let capacity = usize::try_from(meta.len()).unwrap_or(0).min(max_bytes);
    let mut bytes = Vec::with_capacity(capacity);
    let read_limit = (max_bytes as u64).saturating_add(1);
    file.take(read_limit).read_to_end(&mut bytes)?;
    if bytes.len() > max_bytes {
        return Err(Error::Tool(format!(
            "file exceeds maximum readable size of {max_bytes} bytes"
        )));
    }
    Ok(bytes)
}

pub(crate) fn write_bytes(
    state: &AppState,
    target: &TargetId,
    config: &TargetConfig,
    path: &str,
    bytes: &[u8],
    mode: Option<u32>,
    timeout: Duration,
) -> Result<()> {
    let safe_mode = mode.map(|value| value & SAFE_FILE_MODE_MASK);
    match (target, config) {
        (TargetId::Local, TargetConfig::Local(_)) => write_local_atomic(path, bytes, safe_mode),
        (TargetId::Ssh(name), TargetConfig::Ssh(ssh_config)) => ssh::write_file(
            &state.ssh_sessions,
            name,
            ssh_config,
            path,
            bytes,
            safe_mode,
            timeout,
        ),
        _ => Err(Error::Target(format!(
            "target {target} has mismatched config"
        ))),
    }
}

pub(crate) fn file_mode(
    state: &AppState,
    target: &TargetId,
    config: &TargetConfig,
    path: &str,
    timeout: Duration,
) -> Result<Option<u32>> {
    match (target, config) {
        (TargetId::Local, TargetConfig::Local(_)) => {
            #[cfg(unix)]
            {
                Ok(Some(
                    fs::metadata(path)?.permissions().mode() & SAFE_FILE_MODE_MASK,
                ))
            }
            #[cfg(not(unix))]
            {
                let _ = path;
                Ok(None)
            }
        }
        (TargetId::Ssh(name), TargetConfig::Ssh(ssh_config)) => {
            Ok(
                ssh::file_mode(&state.ssh_sessions, name, ssh_config, path, timeout)?
                    .map(|value| value & SAFE_FILE_MODE_MASK),
            )
        }
        _ => Err(Error::Target(format!(
            "target {target} has mismatched config"
        ))),
    }
}

pub(crate) fn file_exists(
    state: &AppState,
    target: &TargetId,
    config: &TargetConfig,
    path: &str,
    timeout: Duration,
) -> Result<bool> {
    match (target, config) {
        (TargetId::Local, TargetConfig::Local(_)) => Ok(Path::new(path).exists()),
        (TargetId::Ssh(name), TargetConfig::Ssh(ssh_config)) => {
            ssh::file_exists(&state.ssh_sessions, name, ssh_config, path, timeout)
        }
        _ => Err(Error::Target(format!(
            "target {target} has mismatched config"
        ))),
    }
}

fn write_local_atomic(path: &str, bytes: &[u8], mode: Option<u32>) -> Result<()> {
    let path = Path::new(path);
    let parent = path
        .parent()
        .ok_or_else(|| Error::Tool(format!("path {} has no parent", path.display())))?;
    fs::create_dir_all(parent)?;
    let existing_permissions = fs::metadata(path).ok().map(|meta| meta.permissions());
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(bytes)?;
    tmp.flush()?;

    #[cfg(unix)]
    {
        let selected_mode =
            mode.or_else(|| existing_permissions.as_ref().map(PermissionsExt::mode));
        let selected_mode = selected_mode.unwrap_or(0o644) & SAFE_FILE_MODE_MASK;
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(selected_mode))?;
    }
    #[cfg(not(unix))]
    if let Some(permissions) = existing_permissions {
        tmp.as_file().set_permissions(permissions)?;
    }

    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|err| Error::Io(err.error))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn atomic_write_preserves_existing_mode_and_strips_special_bits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("script.sh");
        fs::write(&path, b"old\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        write_local_atomic(path.to_str().unwrap(), b"new\n", None).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o755);

        // Even if caller passes special bits (e.g. sticky/SUID/SGID), write_local_atomic strips 0o7000.
        write_local_atomic(path.to_str().unwrap(), b"safe\n", Some(0o4755)).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o755);

        // Sticky bit on an existing file is also stripped when preserving permissions.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o1755)).unwrap();
        write_local_atomic(path.to_str().unwrap(), b"safe2\n", None).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o755);
    }

    #[test]
    fn read_local_bytes_bounded_enforces_size_and_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sample.bin");
        fs::write(&file, b"hello world").unwrap();

        assert_eq!(
            read_local_bytes_bounded(file.to_str().unwrap(), 11).unwrap(),
            b"hello world"
        );
        let err = read_local_bytes_bounded(file.to_str().unwrap(), 5).unwrap_err();
        assert!(err.to_string().contains("exceeds maximum readable size"));

        let dir_err = read_local_bytes_bounded(dir.path().to_str().unwrap(), 1024).unwrap_err();
        assert!(dir_err.to_string().contains("not a regular file"));
    }

    #[cfg(unix)]
    #[test]
    fn read_local_bytes_bounded_rejects_fifo_without_blocking() {
        use std::process::Command;
        use std::time::Instant;

        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("test.fifo");
        let status = Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(status.success());

        let started = Instant::now();
        let err = read_local_bytes_bounded(fifo.to_str().unwrap(), 1024).unwrap_err();
        assert!(err.to_string().contains("not a regular file"));
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
