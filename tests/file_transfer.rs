#![cfg(unix)]
use serde_json::{json, Value};
use std::{
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    process::{Command, Stdio},
};

#[test]
fn transfer_selected_files_over_pull_only_route() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    // Run the real worker scripts locally. Only scp pull can succeed.
    for (name, script) in [
        ("ssh", "exec /bin/sh"),
        ("rsync", "exit 127"),
        (
            "scp",
            r#"
while [ "$#" -gt 2 ]; do shift; done
echo attempt >> "$HOME/routes"
case "$2" in dst:*) exit 1;; esac
cp "${1#src:}" "$2"
"#,
        ),
    ] {
        let bin = root.join(name);
        fs::write(&bin, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(bin, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let config = root.join("config.toml");
    let mut settings = format!(
        "[server]\nruntime_dir={:?}\n[activity]\nenabled=false\n",
        root.join("runtime")
    );
    for name in ["src", "dst"] {
        settings.push_str(&format!(
            r#"
[targets.{name}]
kind="ssh"
enabled=true
host="{name}"
control_master=false
[targets.{name}.policy]
allow_file_read=true
allow_file_write=true
allowed_roots=[{:?}]
"#,
            root.join(name)
        ));
    }
    fs::write(&config, settings).unwrap();
    let src = root.join("src");
    let dst = root.join("dst");
    let files = [
        "height.pdf",
        "up/图 1.pdf",
        "up/simple.pdf",
        "down/test.pdf",
    ];
    for (i, file) in files.iter().enumerate() {
        let path = src.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, vec![i as u8; 153866]).unwrap();
    }

    let call = |paths: Value, overwrite: bool| {
        let mut args = json!({"source_target":"ssh:src","destination_target":"ssh:dst",
            "source_path":src,"destination_path":dst,"overwrite":overwrite});
        if paths.is_null() {
            args["source_path"] = json!(src.join("height.pdf"));
            args["destination_path"] = json!(dst.join("single.pdf"));
        } else {
            args["files"] = paths;
        }
        let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"file_transfer","arguments":args}});
        let mut child = Command::new(env!("CARGO_BIN_EXE_mcp-target-ops"))
            .arg("--config")
            .arg(&config)
            .env("HOME", root)
            .env("PATH", format!("{}:/usr/bin:/bin", root.display()))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(child.stdin.take().unwrap(), "{request}").unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        serde_json::from_slice::<Value>(&output.stdout).unwrap()["result"].take()
    };

    assert_eq!(
        call(json!(["height.pdf", "../escape"]), false)["isError"],
        true
    );
    assert!(!dst.exists());
    std::os::unix::fs::symlink(src.join("up"), src.join("alias")).unwrap();
    assert_eq!(
        call(json!(["height.pdf", "alias/simple.pdf"]), false)["isError"],
        true
    );
    assert!(!dst.exists());
    assert_eq!(
        call(json!(files), false)["structuredContent"],
        json!({"transferred":true,"count":4})
    );
    for file in files {
        assert_eq!(
            fs::read(src.join(file)).unwrap(),
            fs::read(dst.join(file)).unwrap()
        );
    }
    assert_eq!(
        fs::read_to_string(root.join("routes"))
            .unwrap()
            .lines()
            .count(),
        5
    );
    assert_eq!(call(json!(files), false)["isError"], true);
    let partial = call(json!(["height.pdf", "missing"]), true);
    assert!(partial
        .to_string()
        .contains("copied 1/2 files, stopped at missing"));
    assert_eq!(
        call(Value::Null, false)["structuredContent"],
        json!({"transferred":true})
    );
}
