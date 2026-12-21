use crate::core::{
    config::{PolicyConfig, TargetConfig},
    error::{Error, Result},
    target::{TargetId, TargetSource},
};
use std::{
    collections::VecDeque,
    ffi::OsString,
    fs, io,
    path::{Component, Path, PathBuf},
};

const MAX_SYMLINK_HOPS: usize = 40;

#[derive(Debug, Clone, Copy)]
pub enum FileAccess {
    Read,
    Write,
}

pub fn target_policy(config: &TargetConfig) -> &PolicyConfig {
    match config {
        TargetConfig::Local(local) => &local.policy,
        TargetConfig::Ssh(ssh) => &ssh.policy,
    }
}

pub fn target_enabled(config: &TargetConfig) -> bool {
    match config {
        TargetConfig::Local(local) => local.enabled,
        TargetConfig::Ssh(ssh) => ssh.enabled,
    }
}

pub fn check_target_enabled(target: &TargetId, config: &TargetConfig) -> Result<()> {
    if target_enabled(config) {
        Ok(())
    } else {
        Err(Error::Policy(format!("target {target} is disabled")))
    }
}

pub fn check_select_active(target: &TargetId, config: &TargetConfig) -> Result<()> {
    let policy = target_policy(config);
    if policy.allow_select_active {
        Ok(())
    } else {
        Err(Error::Policy(format!(
            "target {target} is not allowed to become active"
        )))
    }
}

pub fn check_exec(target: &TargetId, config: &TargetConfig) -> Result<()> {
    check_target_enabled(target, config)?;
    let policy = target_policy(config);
    if policy.allow_exec {
        Ok(())
    } else {
        Err(Error::Policy(format!("exec is disabled for {target}")))
    }
}

pub fn check_terminal(target: &TargetId, config: &TargetConfig) -> Result<()> {
    check_target_enabled(target, config)?;
    let policy = target_policy(config);
    if policy.allow_terminal {
        Ok(())
    } else {
        Err(Error::Policy(format!("terminal is disabled for {target}")))
    }
}

pub fn check_path(target: &TargetId, config: &TargetConfig, path: &str) -> Result<()> {
    check_target_enabled(target, config)?;
    let policy = target_policy(config);
    if path.contains('\0') {
        return Err(Error::Policy("path contains NUL byte".to_string()));
    }
    if policy.allowed_roots.is_empty() {
        return Err(Error::Policy(format!(
            "no allowed_roots configured for {target}; refusing path access"
        )));
    }

    match target {
        TargetId::Local => check_local_path(path, &policy.allowed_roots),
        TargetId::Ssh(_) => check_remote_path(path, &policy.allowed_roots),
    }
}

pub fn check_file(
    target: &TargetId,
    config: &TargetConfig,
    path: &str,
    access: FileAccess,
    source: TargetSource,
) -> Result<()> {
    check_target_enabled(target, config)?;
    let policy = target_policy(config);

    match access {
        FileAccess::Read if !policy.allow_file_read => {
            return Err(Error::Policy(format!("file read is disabled for {target}")));
        }
        FileAccess::Write if !policy.allow_file_write => {
            return Err(Error::Policy(format!(
                "file write is disabled for {target}"
            )));
        }
        _ => {}
    }

    if matches!(access, FileAccess::Write)
        && policy.require_explicit_target_for_write
        && source != TargetSource::Explicit
    {
        return Err(Error::Policy(format!(
            "file write on {target} requires an explicit target argument"
        )));
    }

    check_path(target, config, path)
}

fn check_local_path(path: &str, allowed_roots: &[String]) -> Result<()> {
    if path.contains('\0') {
        return Err(Error::Policy("path contains NUL byte".to_string()));
    }

    let candidate = canonicalize_best_effort(Path::new(path))?;

    for root in allowed_roots {
        if root.contains('\0') {
            return Err(Error::Policy("allowed root contains NUL byte".to_string()));
        }
        let root_path = canonicalize_best_effort(Path::new(root))?;
        if candidate.starts_with(&root_path) {
            return Ok(());
        }
    }

    Err(Error::Policy(format!(
        "path {} is outside allowed_roots",
        candidate.display()
    )))
}

fn check_remote_path(path: &str, allowed_roots: &[String]) -> Result<()> {
    let normalized = normalize_remote_path(path)?;
    for root in allowed_roots {
        let root = normalize_remote_path(root)?;
        if remote_path_within_root(&normalized, &root) {
            return Ok(());
        }
    }

    Err(Error::Policy(format!(
        "remote path {normalized} is outside allowed_roots"
    )))
}

fn remote_path_within_root(normalized: &str, root: &str) -> bool {
    if root == "/" {
        return normalized.starts_with('/');
    }
    normalized == root
        || normalized
            .strip_prefix(root)
            .is_some_and(|rest| rest.starts_with('/'))
}

#[derive(Debug)]
enum PendingComponent {
    Prefix(OsString),
    RootDir,
    CurDir,
    ParentDir,
    Normal(OsString),
}

fn path_components(path: &Path) -> Vec<PendingComponent> {
    path.components()
        .map(|component| match component {
            Component::Prefix(prefix) => {
                PendingComponent::Prefix(prefix.as_os_str().to_os_string())
            }
            Component::RootDir => PendingComponent::RootDir,
            Component::CurDir => PendingComponent::CurDir,
            Component::ParentDir => PendingComponent::ParentDir,
            Component::Normal(part) => PendingComponent::Normal(part.to_os_string()),
        })
        .collect()
}

fn reject_nul_os_str(path: &Path) -> Result<()> {
    if path.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(Error::Policy("path contains NUL byte".to_string()));
    }
    Ok(())
}

fn canonicalize_best_effort(path: &Path) -> Result<PathBuf> {
    reject_nul_os_str(path)?;
    if path.as_os_str().is_empty() {
        return Err(Error::Policy("path must not be empty".to_string()));
    }

    let initial = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().map_err(Error::Io)?.join(path)
    };

    let mut resolved = PathBuf::new();
    let mut pending: VecDeque<PendingComponent> = path_components(&initial).into();
    let mut symlink_hops = 0usize;

    while let Some(component) = pending.pop_front() {
        match component {
            PendingComponent::Prefix(prefix) => {
                resolved.push(prefix);
            }
            PendingComponent::RootDir => {
                resolved.push(Component::RootDir.as_os_str());
            }
            PendingComponent::CurDir => {}
            PendingComponent::ParentDir => {
                resolved.pop();
            }
            PendingComponent::Normal(segment) => {
                let candidate = resolved.join(&segment);
                match fs::symlink_metadata(&candidate) {
                    Ok(metadata) if metadata.file_type().is_symlink() => {
                        symlink_hops += 1;
                        if symlink_hops > MAX_SYMLINK_HOPS {
                            return Err(Error::Policy(format!(
                                "too many levels of symbolic links while resolving {}",
                                path.display()
                            )));
                        }
                        let target = fs::read_link(&candidate).map_err(Error::Io)?;
                        reject_nul_os_str(&target)?;
                        if target.is_absolute() {
                            resolved.clear();
                        }
                        for next in path_components(&target).into_iter().rev() {
                            pending.push_front(next);
                        }
                    }
                    Ok(_) => {
                        resolved = fs::canonicalize(&candidate).map_err(Error::Io)?;
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {
                        resolved = candidate;
                    }
                    Err(err) => {
                        return Err(Error::Io(err));
                    }
                }
            }
        }
    }

    if resolved.as_os_str().is_empty() {
        return Err(Error::Policy(format!(
            "failed to resolve path {}",
            path.display()
        )));
    }

    Ok(resolved)
}

fn normalize_remote_path(path: &str) -> Result<String> {
    if path.contains('\0') {
        return Err(Error::Policy("path contains NUL byte".to_string()));
    }
    if path.is_empty() || !path.starts_with('/') {
        return Err(Error::Policy(format!(
            "remote path {path:?} must be an absolute path"
        )));
    }

    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }

    if parts.is_empty() {
        Ok("/".to_string())
    } else {
        Ok(format!("/{}", parts.join("/")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn local_path_allows_existing_and_multilevel_nonexistent_children() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("allowed");
        fs::create_dir(&root).unwrap();
        let existing = root.join("existing.txt");
        fs::write(&existing, b"ok").unwrap();
        let roots = vec![root.to_string_lossy().to_string()];

        assert!(check_local_path(&existing.to_string_lossy(), &roots).is_ok());

        let nested_new = root.join("a").join("b").join("c").join("new.txt");
        assert!(check_local_path(&nested_new.to_string_lossy(), &roots).is_ok());

        let normalized_inside = root
            .join("a")
            .join(".")
            .join("b")
            .join("..")
            .join("new.txt");
        assert!(check_local_path(&normalized_inside.to_string_lossy(), &roots).is_ok());
    }

    #[test]
    fn local_path_rejects_parent_traversal_through_nonexistent_dirs_and_prefix_collision() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("allowed");
        let sibling = dir.path().join("allowed-other");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&sibling).unwrap();
        let roots = vec![root.to_string_lossy().to_string()];

        let escape_to_sibling = format!(
            "{}/nonexistent/../../allowed-other/file.txt",
            root.display()
        );
        assert!(check_local_path(&escape_to_sibling, &roots).is_err());

        let escape_to_etc = format!(
            "{}/nonexistent/../../../../../../../../etc/passwd",
            root.display()
        );
        let resolved_escape = canonicalize_best_effort(Path::new(&escape_to_etc)).unwrap();
        assert!(
            resolved_escape.ends_with("etc/passwd"),
            "unexpected resolved path: {}",
            resolved_escape.display()
        );
        assert!(check_local_path(&escape_to_etc, &roots).is_err());

        let sibling_file = sibling.join("secret.txt");
        assert!(check_local_path(&sibling_file.to_string_lossy(), &roots).is_err());
    }

    #[test]
    fn local_path_rejects_nul_bytes_and_empty_path() {
        let dir = tempdir().unwrap();
        let roots = vec![dir.path().to_string_lossy().to_string()];

        let with_nul = format!("{}/bad\0name", dir.path().display());
        assert!(check_local_path(&with_nul, &roots).is_err());
        assert!(check_local_path("", &roots).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn local_path_rejects_dangling_symlinks_and_intermediate_symlinks_escaping_root() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let root = dir.path().join("allowed");
        let outside = dir.path().join("outside");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&outside).unwrap();
        let roots = vec![root.to_string_lossy().to_string()];

        // Direct dangling symlink pointing to a nonexistent file outside allowed_roots.
        let dangling_abs = root.join("dangling_abs");
        symlink(outside.join("future_secret.txt"), &dangling_abs).unwrap();
        assert!(check_local_path(&dangling_abs.to_string_lossy(), &roots).is_err());

        // Relative dangling symlink escaping via parent directory.
        let nested_dir = root.join("sub");
        fs::create_dir(&nested_dir).unwrap();
        let dangling_rel = nested_dir.join("dangling_rel");
        symlink("../../outside/missing.txt", &dangling_rel).unwrap();
        assert!(check_local_path(&dangling_rel.to_string_lossy(), &roots).is_err());

        // Intermediate dangling symlink on a directory segment.
        let dangling_dir = root.join("dangling_dir");
        symlink(outside.join("missing_subdir"), &dangling_dir).unwrap();
        let through_dangling_dir = dangling_dir.join("deep").join("new.txt");
        assert!(check_local_path(&through_dangling_dir.to_string_lossy(), &roots).is_err());

        // Chained dangling symlinks: link1 -> link2 -> outside.
        let link2 = root.join("link2");
        symlink(outside.join("chain_target.txt"), &link2).unwrap();
        let link1 = root.join("link1");
        symlink(&link2, &link1).unwrap();
        assert!(check_local_path(&link1.to_string_lossy(), &roots).is_err());

        // Dangling symlink pointing inside allowed_roots should be permitted.
        let internal_link = nested_dir.join("internal_dangling");
        symlink("../future_dir/new.txt", &internal_link).unwrap();
        assert!(check_local_path(&internal_link.to_string_lossy(), &roots).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn local_path_rejects_symlink_loops() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let root = dir.path().join("allowed");
        fs::create_dir(&root).unwrap();
        let roots = vec![root.to_string_lossy().to_string()];

        let loop_a = root.join("loop_a");
        let loop_b = root.join("loop_b");
        symlink(&loop_b, &loop_a).unwrap();
        symlink(&loop_a, &loop_b).unwrap();

        let err = check_local_path(&loop_a.to_string_lossy(), &roots).unwrap_err();
        assert!(
            err.to_string()
                .contains("too many levels of symbolic links"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn remote_path_normalizes_absolute_paths_and_enforces_root_boundaries() {
        assert_eq!(normalize_remote_path("/").unwrap(), "/");
        assert_eq!(normalize_remote_path("/a/b/../c/./d/").unwrap(), "/a/c/d");
        assert_eq!(
            normalize_remote_path("/a/../../etc/passwd").unwrap(),
            "/etc/passwd"
        );

        let prefix_roots = vec!["/prefix".to_string()];
        assert!(check_remote_path("/prefix", &prefix_roots).is_ok());
        assert!(check_remote_path("/prefix/", &prefix_roots).is_ok());
        assert!(check_remote_path("/prefix/sub/file.txt", &prefix_roots).is_ok());
        assert!(check_remote_path("/prefix/a/../b", &prefix_roots).is_ok());

        // Prefix collision and parent traversal outside root must fail.
        assert!(check_remote_path("/prefix-other", &prefix_roots).is_err());
        assert!(check_remote_path("/prefix-other/file.txt", &prefix_roots).is_err());
        assert!(check_remote_path("/prefix/../prefix-other/file.txt", &prefix_roots).is_err());
        assert!(check_remote_path("/prefix/..", &prefix_roots).is_err());
        assert!(check_remote_path("/", &prefix_roots).is_err());

        // Root "/" permits any normalized absolute path.
        let slash_roots = vec!["/".to_string()];
        assert!(check_remote_path("/", &slash_roots).is_ok());
        assert!(check_remote_path("/etc/hosts", &slash_roots).is_ok());
    }

    #[test]
    fn remote_path_rejects_relative_empty_and_nul_paths() {
        let slash_roots = vec!["/".to_string()];
        for invalid in [
            "",
            ".",
            "..",
            "relative/path",
            "./file",
            "../etc/passwd",
            "/a\0b",
        ] {
            assert!(
                check_remote_path(invalid, &slash_roots).is_err(),
                "expected remote path {invalid:?} to be rejected"
            );
        }

        // Non-absolute allowed_roots entry must not silently normalize to "/".
        assert!(check_remote_path("/etc/passwd", &["".to_string()]).is_err());
        assert!(check_remote_path("/etc/passwd", &["relative".to_string()]).is_err());
    }
}
