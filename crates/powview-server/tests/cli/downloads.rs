//! Exports and downloads to files, links, full disks and closed pipes.

use super::*;
use std::process::Stdio;

/// Writes a key file with the shape the server writes, holding a known local key.
fn write_local_key(folder: &std::path::Path) {
    std::fs::write(
        folder.join("auth.json"),
        r#"{"admin":null,"secret":"secret-for-tests","localKey":"key-for-tests","tokens":[]}"#,
    )
    .expect("the key file is written");
}

/// A CSV body of about 1.2 MB, more than a pipe holds, so a write to a closed
/// pipe or a full disk happens during the copy.
fn large_csv() -> String {
    "1,a\n".repeat(300_000)
}

/// The names of the download temporary files left in `folder`.
fn leftover_downloads(folder: &std::path::Path) -> Vec<String> {
    std::fs::read_dir(folder)
        .expect("the folder is read")
        .map(|entry| {
            entry
                .expect("the entry is read")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .filter(|name| name.starts_with(".powview-download-"))
        .collect()
}

#[tokio::test]
async fn a_download_that_breaks_off_keeps_nothing_new() {
    let fake = fake::start(vec![Route {
        method: "GET",
        path: "/api/export/table",
        status: 200,
        body: "id,name\n1,a\n2,b\n".into(),
        truncate: true,
        stall: false,
    }]);
    let data = TestDir::new("download");
    write_local_key(data.path());
    let target = data.path().join("out.csv");
    std::fs::write(&target, "previous content").expect("the target exists");
    let cli = common::Cli {
        url: fake.url.clone(),
        data: data.path().to_owned(),
        token: None,
    };
    let run = cli
        .run(&[
            "export",
            "c",
            "t",
            "--output",
            target.to_str().expect("UTF-8 path"),
        ])
        .await;
    assert_eq!(run.code, Some(1), "{run:?}");
    assert_eq!(run.stdout, "");
    assert_eq!(
        std::fs::read_to_string(&target).expect("the target is still there"),
        "previous content",
        "{run:?}"
    );
    assert_eq!(leftover_downloads(data.path()), Vec::<String>::new());
}

#[cfg(unix)]
#[tokio::test]
async fn a_download_replaces_the_file_behind_a_link_and_keeps_the_link() {
    let fake = fake::start(vec![Route {
        method: "GET",
        path: "/api/export/table",
        status: 200,
        body: "id,name\n1,a\n".into(),
        truncate: false,
        stall: false,
    }]);
    let data = TestDir::new("link");
    write_local_key(data.path());
    let real = data.path().join("real.csv");
    std::fs::write(&real, "old").expect("the file exists");
    let link = data.path().join("link.csv");
    std::os::unix::fs::symlink(&real, &link).expect("the link is made");
    let cli = common::Cli {
        url: fake.url.clone(),
        data: data.path().to_owned(),
        token: None,
    };
    let link_text = link.to_str().expect("UTF-8 path");
    cli.run(&["export", "c", "t", "--output", link_text])
        .await
        .replace(link_text, "<link>")
        .expect(0, "", "Saved <link> (<size>)\n");
    assert!(
        link.symlink_metadata()
            .expect("the link is read")
            .file_type()
            .is_symlink(),
        "the link was replaced by a file"
    );
    assert_eq!(
        std::fs::read_to_string(&real).expect("the file is read"),
        "id,name\n1,a\n"
    );
    assert_eq!(leftover_downloads(data.path()), Vec::<String>::new());
}

#[cfg(unix)]
#[tokio::test]
async fn a_download_keeps_the_permissions_of_the_file_it_replaces() {
    use std::os::unix::fs::PermissionsExt as _;

    let fake = fake::start(vec![Route {
        method: "GET",
        path: "/api/export/table",
        status: 200,
        body: "id,name\n1,a\n".into(),
        truncate: false,
        stall: false,
    }]);
    let data = TestDir::new("mode");
    write_local_key(data.path());
    let target = data.path().join("private.csv");
    std::fs::write(&target, "old").expect("the file exists");
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600))
        .expect("the mode is set");
    let cli = common::Cli {
        url: fake.url.clone(),
        data: data.path().to_owned(),
        token: None,
    };
    let target_text = target.to_str().expect("UTF-8 path");
    cli.run(&["export", "c", "t", "--output", target_text])
        .await
        .replace(target_text, "<target>")
        .expect(0, "", "Saved <target> (<size>)\n");
    let mode = std::fs::metadata(&target)
        .expect("the file is read")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}
/// Starts an export to a file, waits until it writes the file, sends `signal` to the program and
/// returns the exit code. The target keeps its content, the program prints only the one line that
/// says so, and no temporary file is left.
#[cfg(unix)]
async fn stop_a_download_with(signal: &str) -> Option<i32> {
    let fake = fake::start(vec![Route {
        method: "GET",
        path: "/api/export/table",
        status: 200,
        body: "id,name\n1,a\n2,b\n".into(),
        truncate: false,
        stall: true,
    }]);
    let data = TestDir::new("stop");
    write_local_key(data.path());
    let target = data.path().join("out.csv");
    std::fs::write(&target, "previous content").expect("the target exists");
    let cli = common::Cli {
        url: fake.url.clone(),
        data: data.path().to_owned(),
        token: None,
    };
    let target_text = target.to_str().expect("UTF-8 path");
    let child = cli
        .command(&["export", "c", "t", "--output", target_text], &[])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the command starts");
    let pid = child.id().expect("the command has a process id");
    // The temporary file exists once the answer's head has arrived, and the program is then
    // writing it.
    support::wait_until("the download writes its file", async || {
        !leftover_downloads(data.path()).is_empty()
    })
    .await;
    let sent = std::process::Command::new("kill")
        .args(["-s", signal, &pid.to_string()])
        .status()
        .expect("kill runs");
    assert!(sent.success(), "kill -s {signal} {pid} failed");
    let output = tokio::time::timeout(std::time::Duration::from_secs(30), child.wait_with_output())
        .await
        .expect("the command ends after the signal")
        .expect("the command's output is read");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "Stopped before the command was finished.\n"
    );
    assert_eq!(
        std::fs::read_to_string(&target).expect("the target is still there"),
        "previous content"
    );
    assert_eq!(leftover_downloads(data.path()), Vec::<String>::new());
    output.status.code()
}

#[cfg(unix)]
#[tokio::test]
async fn ctrl_c_during_a_download_leaves_nothing_behind() {
    assert_eq!(stop_a_download_with("INT").await, Some(130));
}

#[cfg(unix)]
#[tokio::test]
async fn sigterm_during_a_download_leaves_nothing_behind() {
    assert_eq!(stop_a_download_with("TERM").await, Some(143));
}

/// Runs `powview <args>` in `folder`, so that a relative `--output` starts there.
#[cfg(unix)]
async fn run_in(cli: &common::Cli, folder: &std::path::Path, args: &[&str]) -> common::Run {
    let output = cli
        .command(args, &[])
        .current_dir(folder)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the command starts")
        .wait_with_output()
        .await
        .expect("the command ends");
    common::Run {
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_download_to_a_link_without_a_target_is_refused_before_it_starts() {
    use std::os::unix::fs::symlink;

    let fake = fake::start(vec![Route {
        method: "GET",
        path: "/api/export/table",
        status: 200,
        body: "id,name\n1,a\n".into(),
        truncate: false,
        stall: false,
    }]);
    let data = TestDir::new("dangling");
    write_local_key(data.path());
    let cli = common::Cli {
        url: fake.url.clone(),
        data: data.path().to_owned(),
        token: None,
    };
    // In the current folder.
    symlink("missing.csv", data.path().join("link.csv")).expect("the link is made");
    run_in(
        &cli,
        data.path(),
        &["export", "c", "t", "--output", "link.csv"],
    )
    .await
    .expect(
        1,
        "",
        "Could not write link.csv: it is a symbolic link to a file that does not exist\n",
    );
    // In a subfolder.
    std::fs::create_dir(data.path().join("sub")).expect("the folder is made");
    symlink("../missing.csv", data.path().join("sub/link.csv")).expect("the link is made");
    run_in(
        &cli,
        data.path(),
        &["export", "c", "t", "--output", "sub/link.csv"],
    )
    .await
    .expect(
        1,
        "",
        "Could not write sub/link.csv: it is a symbolic link to a file that does not exist\n",
    );

    // Both links are still there, and nothing was written to the file they name.
    for link in [
        data.path().join("link.csv"),
        data.path().join("sub/link.csv"),
    ] {
        assert!(link.is_symlink(), "{}", link.display());
        assert!(!link.exists(), "{}", link.display());
    }
    assert!(!data.path().join("missing.csv").exists());
    assert_eq!(leftover_downloads(data.path()), Vec::<String>::new());
}

#[cfg(unix)]
#[tokio::test]
async fn a_download_through_a_relative_link_to_a_file_keeps_the_link() {
    use std::os::unix::fs::symlink;

    let fake = fake::start(vec![Route {
        method: "GET",
        path: "/api/export/table",
        status: 200,
        body: "id,name\n1,a\n".into(),
        truncate: false,
        stall: false,
    }]);
    let data = TestDir::new("relative-link");
    write_local_key(data.path());
    std::fs::write(data.path().join("real.csv"), "old").expect("the file exists");
    symlink("real.csv", data.path().join("link.csv")).expect("the link is made");
    std::fs::create_dir(data.path().join("sub")).expect("the folder is made");
    symlink("../real.csv", data.path().join("sub/link.csv")).expect("the link is made");
    let cli = common::Cli {
        url: fake.url.clone(),
        data: data.path().to_owned(),
        token: None,
    };
    run_in(
        &cli,
        data.path(),
        &["export", "c", "t", "--output", "link.csv"],
    )
    .await
    .replace("link.csv", "<link>")
    .expect(0, "", "Saved <link> (<size>)\n");
    run_in(
        &cli,
        data.path(),
        &["export", "c", "t", "--output", "sub/link.csv"],
    )
    .await
    .replace("sub/link.csv", "<link>")
    .expect(0, "", "Saved <link> (<size>)\n");

    for link in [
        data.path().join("link.csv"),
        data.path().join("sub/link.csv"),
    ] {
        assert!(link.is_symlink(), "{}", link.display());
    }
    assert_eq!(
        std::fs::read_to_string(data.path().join("real.csv")).expect("the file is read"),
        "id,name\n1,a\n"
    );
    assert_eq!(leftover_downloads(data.path()), Vec::<String>::new());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_full_disk_on_stdout_fails_the_export() {
    let fake = fake::start(vec![Route {
        method: "GET",
        path: "/api/export/table",
        status: 200,
        body: large_csv(),
        truncate: false,
        stall: false,
    }]);
    let data = TestDir::new("full-disk");
    write_local_key(data.path());
    let cli = common::Cli {
        url: fake.url.clone(),
        data: data.path().to_owned(),
        token: None,
    };
    let full = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .expect("/dev/full opens");
    for (target, stdout, named) in [
        ("-", Stdio::from(full), "the output"),
        ("/dev/full", Stdio::null(), "/dev/full"),
    ] {
        let child = cli
            .command(&["export", "c", "t", "--output", target], &[])
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(Stdio::piped())
            .spawn()
            .expect("the command starts");
        let output = child.wait_with_output().await.expect("the command ends");
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            format!("Could not write {named}: No space left on device (os error 28)\n")
        );
    }
}

#[tokio::test]
async fn a_closed_pipe_on_stdout_ends_quietly() {
    let fake = fake::start(vec![Route {
        method: "GET",
        path: "/api/export/table",
        status: 200,
        body: large_csv(),
        truncate: false,
        stall: false,
    }]);
    let data = TestDir::new("closed-pipe");
    write_local_key(data.path());
    let cli = common::Cli {
        url: fake.url.clone(),
        data: data.path().to_owned(),
        token: None,
    };
    let mut child = cli
        .command(&["export", "c", "t", "--output", "-"], &[])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the command starts");
    // The reader goes away before the answer arrives, as with `| head`.
    drop(child.stdout.take());
    let output = child.wait_with_output().await.expect("the command ends");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");
}
