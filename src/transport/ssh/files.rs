use super::{run_script, SshSessionRegistry};
use crate::core::{
    config::SshTargetConfig,
    error::{Error, Result},
    util::shell_quote,
};
use std::time::Duration;

const READ_FILE_BOUNDED_SCRIPT: &str = r#"
p=$1
max_bytes=$2
read_limit=$3
if [ ! -e "$p" ]; then
    printf "%s\n" "path does not exist: $p" >&2
    exit 2
fi
if [ ! -f "$p" ]; then
    printf "%s\n" "path is not a regular file: $p" >&2
    exit 3
fi
size=$(stat -L -c "%s" -- "$p" 2>/dev/null || stat -L -f "%z" -- "$p" 2>/dev/null || printf "")
case "$size" in
    ''|*[!0-9]*) ;;
    *)
        if [ "$size" -gt "$max_bytes" ]; then
            printf "%s\n" "file exceeds maximum readable size of $max_bytes bytes: $size bytes" >&2
            exit 4
        fi
        ;;
esac
head -c "$read_limit" < "$p"
"#;

const IS_REGULAR_FILE_SCRIPT: &str =
    r#"if [ -f "$1" ] && [ ! -L "$1" ]; then exit 0; else exit 1; fi"#;

pub fn read_file_bounded(
    sessions: &SshSessionRegistry,
    target_name: &str,
    ssh: &SshTargetConfig,
    path: &str,
    max_bytes: usize,
    timeout: Duration,
) -> Result<Vec<u8>> {
    let max_bytes_arg = max_bytes.to_string();
    let read_limit_arg = max_bytes.saturating_add(1).to_string();
    let output = run_script(
        sessions,
        target_name,
        ssh,
        READ_FILE_BOUNDED_SCRIPT,
        &[path, max_bytes_arg.as_str(), read_limit_arg.as_str()],
        timeout,
    )?;
    if output.timed_out {
        return Err(Error::Tool(format!("remote read timed out for {path}")));
    }
    match output.exit_code {
        Some(0) => {
            if output.stdout.len() > max_bytes {
                return Err(Error::Tool(format!(
                    "file exceeds maximum readable size of {max_bytes} bytes"
                )));
            }
            Ok(output.stdout)
        }
        Some(3) => Err(Error::Tool(format!("path is not a regular file: {path}"))),
        Some(4) => Err(Error::Tool(format!(
            "file exceeds maximum readable size of {max_bytes} bytes"
        ))),
        _ => Err(Error::Tool(format!(
            "remote read failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ))),
    }
}

const READ_REGULAR_FILE_LIMITED_SCRIPT: &str = r#"
p=$1
limit=$2
if [ ! -f "$p" ]; then
    printf "%s\n" "secret path is not a regular file: $p" >&2
    exit 3
fi
size=$(stat -L -c "%s" -- "$p" 2>/dev/null || stat -L -f "%z" -- "$p" 2>/dev/null || printf "")
if [ -n "$size" ] && [ "$size" -gt "$limit" ] 2>/dev/null; then
    printf "%s\n" "secret file exceeds maximum size ($limit bytes): $p" >&2
    exit 4
fi
cap=$((limit + 1))
if head -c "$cap" < "$p" 2>/dev/null; then
    exit 0
fi
blocks=$((limit / 4096 + 2))
dd if="$p" bs=4096 count="$blocks" 2>/dev/null
"#;

pub fn read_regular_file_limited(
    sessions: &SshSessionRegistry,
    target_name: &str,
    ssh: &SshTargetConfig,
    path: &str,
    max_bytes: usize,
    timeout: Duration,
) -> Result<Vec<u8>> {
    let limit_arg = max_bytes.to_string();
    let output = run_script(
        sessions,
        target_name,
        ssh,
        READ_REGULAR_FILE_LIMITED_SCRIPT,
        &[path, limit_arg.as_str()],
        timeout,
    )?;
    if output.exit_code != Some(0) {
        return Err(Error::Tool(format!(
            "remote secret read failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    if output.stdout.len() > max_bytes {
        return Err(Error::Tool(format!(
            "secret file {path} exceeds maximum size of {max_bytes} bytes"
        )));
    }
    Ok(output.stdout)
}

const FILE_MODE_SCRIPT: &str =
    r#"stat -c "%a" -- "$1" 2>/dev/null || stat -f "%Lp" -- "$1" 2>/dev/null"#;

const MOVE_PATH_SCRIPT: &str = r#"
src=$1
dst=$2
overwrite=$3
if [ ! -e "$src" ] && [ ! -L "$src" ]; then
    printf "%s\n" "source path does not exist: $src" >&2
    exit 2
fi
if [ "$overwrite" != 1 ] && { [ -e "$dst" ] || [ -L "$dst" ]; }; then
    printf "%s\n" "destination already exists: $dst" >&2
    exit 2
fi
if [ "$src" = "$dst" ] || { [ ! -L "$src" ] && [ ! -L "$dst" ] && [ "$src" -ef "$dst" ] 2>/dev/null; }; then
    exit 0
fi
if [ -d "$dst" ]; then
    printf "%s\n" "refusing to overwrite an existing directory: $dst" >&2
    exit 2
fi
mv -f -- "$src" "$dst" || exit 1
"#;

fn build_write_file_script(bytes: &[u8]) -> String {
    let mut script = r#"
p=$1
requested_mode=$2
if [ -d "$p" ]; then
    printf "%s\n" "refusing to overwrite an existing directory: $p" >&2
    exit 2
fi
parent=${p%/*}
if [ "$parent" = "$p" ]; then
    parent=.
fi
if [ -z "$parent" ]; then
    parent=/
fi
base=${p##*/}
if [ -z "$base" ]; then
    printf "%s\n" "refusing to write directory path: $p" >&2
    exit 1
fi
if [ -n "$requested_mode" ]; then
    final_mode=$requested_mode
elif [ -e "$p" ]; then
    final_mode=$(stat -L -c "%a" -- "$p" 2>/dev/null || stat -L -f "%Lp" -- "$p" 2>/dev/null || printf "")
    if [ -z "$final_mode" ]; then
        final_mode=644
    fi
else
    final_mode=644
fi
final_mode=$(printf '%o' $(( 0${final_mode} & 0777 )) 2>/dev/null || printf '644')
mkdir -p -- "$parent" || exit 1
tmp=$(mktemp -- "$parent/.$base.XXXXXX") || exit 1
cleanup() {
    rm -f -- "$tmp"
}
trap cleanup EXIT HUP INT TERM
: > "$tmp" || exit 1
"#
    .to_string();
    append_printf_chunks(&mut script, bytes);
    script.push_str(
        r#"
if [ -n "$final_mode" ]; then
    chmod -- "$final_mode" "$tmp" || exit 1
fi
mv -f -- "$tmp" "$p" || exit 1
trap - EXIT HUP INT TERM
"#,
    );
    script
}

pub fn write_file(
    sessions: &SshSessionRegistry,
    target_name: &str,
    ssh: &SshTargetConfig,
    path: &str,
    bytes: &[u8],
    mode: Option<u32>,
    timeout: Duration,
) -> Result<()> {
    let mode_arg = mode
        .map(|value| format!("{:o}", value & 0o777))
        .unwrap_or_default();
    let script = build_write_file_script(bytes);
    let output = run_script(
        sessions,
        target_name,
        ssh,
        &script,
        &[path, mode_arg.as_str()],
        timeout,
    )?;
    if output.exit_code == Some(0) {
        Ok(())
    } else {
        Err(Error::Tool(format!(
            "remote write failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )))
    }
}

pub fn file_mode(
    sessions: &SshSessionRegistry,
    target_name: &str,
    ssh: &SshTargetConfig,
    path: &str,
    timeout: Duration,
) -> Result<Option<u32>> {
    let output = run_script(
        sessions,
        target_name,
        ssh,
        FILE_MODE_SCRIPT,
        &[path],
        timeout,
    )?;
    if output.exit_code != Some(0) {
        return Err(Error::Tool(format!(
            "remote stat failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    u32::from_str_radix(text, 8)
        .map(Some)
        .map_err(|err| Error::Tool(format!("invalid remote file mode {text:?}: {err}")))
}

pub fn file_exists(
    sessions: &SshSessionRegistry,
    target_name: &str,
    ssh: &SshTargetConfig,
    path: &str,
    timeout: Duration,
) -> Result<bool> {
    let output = run_script(
        sessions,
        target_name,
        ssh,
        r#"if [ -e "$1" ] || [ -L "$1" ]; then exit 0; else exit 1; fi"#,
        &[path],
        timeout,
    )?;
    match output.exit_code {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(Error::Tool(format!(
            "remote existence check failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ))),
    }
}

pub fn is_regular_file(
    sessions: &SshSessionRegistry,
    target_name: &str,
    ssh: &SshTargetConfig,
    path: &str,
    timeout: Duration,
) -> Result<bool> {
    let output = run_script(
        sessions,
        target_name,
        ssh,
        IS_REGULAR_FILE_SCRIPT,
        &[path],
        timeout,
    )?;
    match output.exit_code {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(Error::Tool(format!(
            "remote file type check failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ))),
    }
}

pub fn move_path(
    sessions: &SshSessionRegistry,
    target_name: &str,
    ssh: &SshTargetConfig,
    source: &str,
    destination: &str,
    overwrite: bool,
    timeout: Duration,
) -> Result<()> {
    let overwrite_arg = if overwrite { "1" } else { "0" };
    let output = run_script(
        sessions,
        target_name,
        ssh,
        MOVE_PATH_SCRIPT,
        &[source, destination, overwrite_arg],
        timeout,
    )?;
    if output.exit_code == Some(0) {
        Ok(())
    } else {
        Err(Error::Tool(format!(
            "remote move failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )))
    }
}

pub fn remove_file(
    sessions: &SshSessionRegistry,
    target_name: &str,
    ssh: &SshTargetConfig,
    path: &str,
    timeout: Duration,
) -> Result<()> {
    let output = run_script(
        sessions,
        target_name,
        ssh,
        r#"if [ -d "$1" ] && [ ! -L "$1" ]; then
    printf "%s\n" "refusing to delete a directory: $1" >&2
    exit 2
fi
rm -- "$1""#,
        &[path],
        timeout,
    )?;
    if output.exit_code == Some(0) {
        Ok(())
    } else {
        Err(Error::Tool(format!(
            "remote delete failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )))
    }
}

fn append_printf_chunks(script: &mut String, bytes: &[u8]) {
    for chunk in bytes.chunks(4096) {
        let mut escaped = String::with_capacity(chunk.len() * 5);
        for byte in chunk {
            // Strict POSIX `printf '%b'` requires `\0ddd` (with leading 0) for octal escapes;
            // dash rejects/misinterprets 3-digit `\ddd` escapes.
            escaped.push_str("\\0");
            escaped.push(char::from(b'0' + (byte >> 6)));
            escaped.push(char::from(b'0' + ((byte >> 3) & 0o7)));
            escaped.push(char::from(b'0' + (byte & 0o7)));
        }
        script.push_str("printf '%b' ");
        script.push_str(&shell_quote(&escaped));
        script.push_str(" >> \"$tmp\" || exit 1\n");
    }
}

#[cfg(test)]
mod tests {
    use super::{
        build_write_file_script, FILE_MODE_SCRIPT, IS_REGULAR_FILE_SCRIPT, MOVE_PATH_SCRIPT,
        READ_FILE_BOUNDED_SCRIPT, READ_REGULAR_FILE_LIMITED_SCRIPT,
    };

    #[test]
    fn write_file_script_hardens_directory_guard_posix_printf_and_mode_mask() {
        let script = build_write_file_script(b"hi");
        assert!(script.contains(r#"if [ -d "$p" ]; then"#));
        assert!(!script.contains(r#"if [ -d "$p" ] && [ ! -L "$p" ]; then"#));
        assert!(script.contains("printf '%b' '\\0150\\0151'"));
        assert!(script.contains("0${final_mode} & 0777"));
        assert!(script.contains(r#"mkdir -p -- "$parent""#));
        assert!(script.contains(r#"mktemp -- "$parent/.$base.XXXXXX""#));
        assert!(script.contains(r#"rm -f -- "$tmp""#));
        assert!(script.contains(r#"chmod -- "$final_mode" "$tmp""#));
        assert!(script.contains(r#"mv -f -- "$tmp" "$p""#));
        assert!(script.contains(r#"stat -L -c "%a" -- "$p""#));
        assert!(script.contains(r#"stat -L -f "%Lp" -- "$p""#));
        assert!(script.contains("if [ -z \"$final_mode\" ]; then\n        final_mode=644"));
    }

    #[test]
    fn file_mode_and_move_scripts_use_option_delimiters_and_atomic_mv() {
        assert!(FILE_MODE_SCRIPT.contains(r#"stat -c "%a" -- "$1""#));
        assert!(FILE_MODE_SCRIPT.contains(r#"stat -f "%Lp" -- "$1""#));

        assert!(MOVE_PATH_SCRIPT.contains(r#"if [ ! -e "$src" ] && [ ! -L "$src" ]; then"#));
        assert!(MOVE_PATH_SCRIPT.contains(r#"[ "$src" = "$dst" ]"#));
        assert!(MOVE_PATH_SCRIPT.contains(r#"[ "$src" -ef "$dst" ]"#));
        assert!(MOVE_PATH_SCRIPT.contains(r#"if [ -d "$dst" ]; then"#));
        assert!(!MOVE_PATH_SCRIPT.contains(r#"if [ -d "$dst" ] && [ ! -L "$dst" ]; then"#));
        assert!(MOVE_PATH_SCRIPT.contains(r#"mv -f -- "$src" "$dst""#));
        assert!(
            !MOVE_PATH_SCRIPT.contains(r#"rm -f "$dst""#),
            "move script must not pre-delete destination before mv"
        );
    }

    #[cfg(unix)]
    #[test]
    fn ssh_scripts_execute_safely_on_unix_shell() {
        use std::{
            fs,
            os::unix::fs::{symlink, PermissionsExt},
            process::Command,
        };
        use tempfile::tempdir;

        let dir = tempdir().unwrap();

        // 1. write_file refuses overwriting an existing directory.
        let existing_dir = dir.path().join("target_dir");
        fs::create_dir(&existing_dir).unwrap();
        let write_script = build_write_file_script(b"payload");
        let output = Command::new("/bin/sh")
            .arg("-c")
            .arg(&write_script)
            .arg("sh")
            .arg(&existing_dir)
            .arg("")
            .output()
            .unwrap();
        assert!(
            !output.status.success(),
            "write_file must refuse directory target"
        );
        assert!(String::from_utf8_lossy(&output.stderr)
            .contains("refusing to overwrite an existing directory"));
        assert_eq!(
            fs::read_dir(&existing_dir).unwrap().count(),
            0,
            "write_file must not move temp file inside directory"
        );

        // 1b. write_file and move_path refuse symlinks pointing to directories (blocks root escape).
        let dir_link = dir.path().join("dir_link");
        symlink(&existing_dir, &dir_link).unwrap();
        let output = Command::new("/bin/sh")
            .arg("-c")
            .arg(&write_script)
            .arg("sh")
            .arg(&dir_link)
            .arg("")
            .output()
            .unwrap();
        assert!(
            !output.status.success(),
            "write_file must refuse symlink pointing to a directory"
        );
        assert_eq!(fs::read_dir(&existing_dir).unwrap().count(), 0);

        let move_src = dir.path().join("move_src.txt");
        fs::write(&move_src, b"moved").unwrap();
        let output = Command::new("/bin/sh")
            .arg("-c")
            .arg(MOVE_PATH_SCRIPT)
            .arg("sh")
            .arg(&move_src)
            .arg(&dir_link)
            .arg("1")
            .output()
            .unwrap();
        assert!(
            !output.status.success(),
            "move_path must refuse symlink pointing to a directory"
        );
        assert!(move_src.exists());
        assert_eq!(fs::read_dir(&existing_dir).unwrap().count(), 0);

        // 2. write_file replacing a dangling symlink falls back to 0644 instead of mktemp 0600.
        let dangling = dir.path().join("dangling.txt");
        symlink(dir.path().join("nonexistent-target"), &dangling).unwrap();
        let output = Command::new("/bin/sh")
            .arg("-c")
            .arg(&write_script)
            .arg("sh")
            .arg(&dangling)
            .arg("")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "write_file should replace dangling symlink: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(fs::read(&dangling).unwrap(), b"payload");
        let mode = fs::symlink_metadata(&dangling)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode, 0o644,
            "dangling symlink replacement must default to 0644"
        );

        // 2b. write_file strips special permission bits (setuid/setgid/sticky) down to 0o777.
        let special_file = dir.path().join("special.txt");
        fs::write(&special_file, b"old").unwrap();
        fs::set_permissions(&special_file, fs::Permissions::from_mode(0o1755)).unwrap();
        let output = Command::new("/bin/sh")
            .arg("-c")
            .arg(&write_script)
            .arg("sh")
            .arg(&special_file)
            .arg("")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "write_file must succeed on file with sticky bit: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let full_mode = fs::metadata(&special_file).unwrap().permissions().mode() & 0o7777;
        assert_eq!(
            full_mode, 0o755,
            "special permission bits must be stripped to 0o777 mask"
        );

        // 2c. POSIX printf %b with \0ddd round-trips all 256 byte values cleanly.
        let all_bytes: Vec<u8> = (0u8..=255u8).collect();
        let bin_file = dir.path().join("all-bytes.bin");
        let bin_script = build_write_file_script(&all_bytes);
        let output = Command::new("/bin/sh")
            .arg("-c")
            .arg(&bin_script)
            .arg("sh")
            .arg(&bin_file)
            .arg("600")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "binary write_file failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(fs::read(&bin_file).unwrap(), all_bytes);

        // 2d. read_regular_file_limited script enforces regular-file and byte-limit checks.
        let output = Command::new("/bin/sh")
            .arg("-c")
            .arg(READ_REGULAR_FILE_LIMITED_SCRIPT)
            .arg("sh")
            .arg(&existing_dir)
            .arg("64")
            .output()
            .unwrap();
        assert!(!output.status.success());

        let output = Command::new("/bin/sh")
            .arg("-c")
            .arg(READ_REGULAR_FILE_LIMITED_SCRIPT)
            .arg("sh")
            .arg(&bin_file)
            .arg("100")
            .output()
            .unwrap();
        assert!(!output.status.success());

        let output = Command::new("/bin/sh")
            .arg("-c")
            .arg(READ_REGULAR_FILE_LIMITED_SCRIPT)
            .arg("sh")
            .arg(&bin_file)
            .arg("256")
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, all_bytes);

        // 3. write_file and move_path handle dash-prefixed relative paths safely.
        let output = Command::new("/bin/sh")
            .current_dir(dir.path())
            .arg("-c")
            .arg(&write_script)
            .arg("sh")
            .arg("-dash-dir/-dash-file.txt")
            .arg("")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "write_file must handle dash-prefixed paths: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::read(dir.path().join("-dash-dir/-dash-file.txt")).unwrap(),
            b"payload"
        );

        // 4. move_path with missing source and overwrite=1 preserves destination.
        let keep = dir.path().join("-keep.txt");
        fs::write(&keep, b"original").unwrap();
        let output = Command::new("/bin/sh")
            .current_dir(dir.path())
            .arg("-c")
            .arg(MOVE_PATH_SCRIPT)
            .arg("sh")
            .arg("-missing.txt")
            .arg("-keep.txt")
            .arg("1")
            .output()
            .unwrap();
        assert!(
            !output.status.success(),
            "move_path must fail when source is missing"
        );
        assert!(String::from_utf8_lossy(&output.stderr).contains("source path does not exist"));
        assert_eq!(fs::read(&keep).unwrap(), b"original");

        // 5. move_path with source == destination (and equivalent path) preserves original file.
        let output = Command::new("/bin/sh")
            .current_dir(dir.path())
            .arg("-c")
            .arg(MOVE_PATH_SCRIPT)
            .arg("sh")
            .arg("-keep.txt")
            .arg("./-keep.txt")
            .arg("1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "move_path on same file should succeed as no-op: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(fs::read(&keep).unwrap(), b"original");

        // 6. move_path atomically replaces dash-prefixed destination.
        let output = Command::new("/bin/sh")
            .current_dir(dir.path())
            .arg("-c")
            .arg(MOVE_PATH_SCRIPT)
            .arg("sh")
            .arg("-dash-dir/-dash-file.txt")
            .arg("-keep.txt")
            .arg("1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "move_path should overwrite dash-prefixed file: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(fs::read(&keep).unwrap(), b"payload");

        // 7. is_regular_file accepts regular files and explicitly rejects symlinks and directories.
        let link_to_regular = dir.path().join("link-to-keep.txt");
        symlink(&keep, &link_to_regular).unwrap();
        let regular_check = Command::new("/bin/sh")
            .arg("-c")
            .arg(IS_REGULAR_FILE_SCRIPT)
            .arg("sh")
            .arg(&keep)
            .output()
            .unwrap();
        assert!(regular_check.status.success());

        let symlink_check = Command::new("/bin/sh")
            .arg("-c")
            .arg(IS_REGULAR_FILE_SCRIPT)
            .arg("sh")
            .arg(&link_to_regular)
            .output()
            .unwrap();
        assert_eq!(symlink_check.status.code(), Some(1));

        let dir_check = Command::new("/bin/sh")
            .arg("-c")
            .arg(IS_REGULAR_FILE_SCRIPT)
            .arg("sh")
            .arg(&existing_dir)
            .output()
            .unwrap();
        assert_eq!(dir_check.status.code(), Some(1));

        // 8. read_file_bounded enforces regular file check and byte limit without blocking on FIFOs.
        let ok_read = Command::new("/bin/sh")
            .arg("-c")
            .arg(READ_FILE_BOUNDED_SCRIPT)
            .arg("sh")
            .arg(&keep)
            .arg("16")
            .arg("17")
            .output()
            .unwrap();
        assert!(ok_read.status.success());
        assert_eq!(ok_read.stdout, b"payload");

        let oversized_read = Command::new("/bin/sh")
            .arg("-c")
            .arg(READ_FILE_BOUNDED_SCRIPT)
            .arg("sh")
            .arg(&keep)
            .arg("4")
            .arg("5")
            .output()
            .unwrap();
        assert_eq!(oversized_read.status.code(), Some(4));

        let fifo = dir.path().join("pipe.fifo");
        let mkfifo = Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(mkfifo.success());
        let fifo_read = Command::new("/bin/sh")
            .arg("-c")
            .arg(READ_FILE_BOUNDED_SCRIPT)
            .arg("sh")
            .arg(&fifo)
            .arg("16")
            .arg("17")
            .output()
            .unwrap();
        assert_eq!(fifo_read.status.code(), Some(3));
    }
}
