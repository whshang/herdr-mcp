use crate::child_process;
#[cfg(not(target_os = "macos"))]
use crate::paths::RuntimePaths;
use std::path::{Path, PathBuf};
use std::process::Command;
#[cfg(not(target_os = "macos"))]
use std::process::Stdio;
#[cfg(not(target_os = "macos"))]
use std::thread;
use std::time::Duration;
#[cfg(not(target_os = "macos"))]
use std::time::Instant;

#[cfg(not(target_os = "macos"))]
const SERVER_START_BUDGET: Duration = Duration::from_secs(15);

pub(crate) fn prepare_for_service_install() -> Result<PathBuf, String> {
    prepare_existing_herdr_for_tui(crate::workstation::find_herdr_executable())
}

pub(crate) fn prepare_existing_herdr_for_tui(binary: Option<PathBuf>) -> Result<PathBuf, String> {
    let binary = binary.ok_or_else(|| {
        "runtime.backend is 'tui', but no Herdr executable was found in PATH or standard install locations; install Herdr first, or set runtime.backend to 'none' (or 'herdr-core') in config.json and rerun `herdr-mcp install`"
            .to_owned()
    })?;
    verify_cli(&binary)?;
    Ok(binary)
}

pub(crate) fn ensure_server_ready_after_install() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        crate::herdr_supervisor::ensure_ready_for_service()
    }

    #[cfg(not(target_os = "macos"))]
    {
        let binary = crate::workstation::find_herdr_executable().ok_or_else(|| {
            "Herdr executable disappeared after dependency preparation; rerun herdr-mcp install to repair the dependency"
                .to_owned()
        })?;
        ensure_server_running_direct(&binary)
    }
}

fn verify_cli(binary: &Path) -> Result<(), String> {
    run_success(
        binary,
        &["--version"],
        Duration::from_secs(5),
        "Herdr version probe",
    )?;
    run_success(
        binary,
        &["api", "schema"],
        Duration::from_secs(8),
        "Herdr API schema probe",
    )?;
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn server_reports_running(binary: &Path) -> Result<bool, String> {
    let paths = RuntimePaths::discover()?;
    let socket = paths
        .herdr_socket
        .as_deref()
        .ok_or_else(|| "Herdr dependency requires a local API endpoint".to_owned())?;
    let mut command = Command::new(binary);
    command
        .args(["status", "server", "--json"])
        .env("HERDR_SOCKET_PATH", socket);
    let Some(output) =
        child_process::run_bounded_output(&mut command, Duration::from_secs(4), 32 * 1024)
            .map_err(|error| format!("cannot query Herdr server status: {error}"))?
    else {
        return Ok(false);
    };
    if !output.status.success() || output.truncated {
        return Ok(false);
    }
    let value: serde_json::Value = serde_json::from_slice(&output.stdout)
        .map_err(|_| "Herdr server status returned invalid JSON".to_owned())?;
    Ok(value.get("running").and_then(serde_json::Value::as_bool) == Some(true))
}

#[cfg(not(target_os = "macos"))]
fn ensure_server_running_direct(binary: &Path) -> Result<(), String> {
    let paths = RuntimePaths::discover()?;
    let socket = paths
        .herdr_socket
        .as_deref()
        .ok_or_else(|| "Herdr dependency requires a local API endpoint".to_owned())?;

    if herdr_reachable(socket) {
        return Ok(());
    }

    if server_reports_running(binary)? {
        return wait_for_server(socket, None);
    }

    let mut command = Command::new(binary);
    command
        .arg("server")
        .env("HERDR_SOCKET_PATH", socket)
        .env_remove("CLOUDFLARE_API_TOKEN")
        .env_remove("HERDR_EDGE_TOKEN")
        .env_remove("HERDR_LINK_TOKEN")
        .env_remove("HERDR_MCP_CLIENT_SECRET")
        .env_remove("HERDR_MCP_TOKEN")
        .env_remove("LINK_SHARED_SECRET")
        .env_remove("STATIC_MCP_BEARER_SECRET")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(unix)]
    child_process::configure_process_group(&mut command);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }

    let child = command.spawn().map_err(|error| {
        format!(
            "cannot start installed Herdr server {}: {error}",
            binary.display()
        )
    })?;
    wait_for_server(socket, Some(child))
}

#[cfg(not(target_os = "macos"))]
fn wait_for_server(socket: &Path, mut child: Option<std::process::Child>) -> Result<(), String> {
    let deadline = Instant::now() + SERVER_START_BUDGET;
    loop {
        if herdr_reachable(socket) {
            return Ok(());
        }
        if let Some(child) = child.as_mut()
            && let Some(status) = child
                .try_wait()
                .map_err(|error| format!("cannot inspect started Herdr server: {error}"))?
        {
            return Err(format!(
                "started Herdr server exited before its API became reachable: {status}"
            ));
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "Herdr server did not make {} reachable within {} seconds",
                socket.display(),
                SERVER_START_BUDGET.as_secs()
            ));
        }
        thread::sleep(Duration::from_millis(250));
    }
}

#[cfg(not(target_os = "macos"))]
fn herdr_reachable(socket: &Path) -> bool {
    crate::herdr::HerdrClient::new(socket)
        .call_with_timeout("ping", serde_json::json!({}), Duration::from_millis(500))
        .is_ok()
}

fn run_success(binary: &Path, args: &[&str], timeout: Duration, label: &str) -> Result<(), String> {
    let mut command = Command::new(binary);
    command.args(args);
    let Some(output) = child_process::run_bounded_output(&mut command, timeout, 128 * 1024)
        .map_err(|error| format!("{label} failed to start: {error}"))?
    else {
        return Err(format!(
            "{label} timed out after {} seconds",
            timeout.as_secs()
        ));
    };
    if output.status.success() && !output.truncated {
        return Ok(());
    }
    let detail = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    Err(if detail.is_empty() {
        format!("{label} failed with status {}", output.status)
    } else {
        format!("{label} failed: {detail}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_tui_missing_herdr_returns_actionable_error_without_download() {
        let err = prepare_existing_herdr_for_tui(None)
            .expect_err("explicit tui backend with missing herdr must fail without downloading");
        assert!(err.contains("tui"), "unexpected error: {err}");
        assert!(
            err.contains("no Herdr executable"),
            "unexpected error: {err}"
        );
        assert!(err.contains("none"), "unexpected error: {err}");
    }

    #[cfg(unix)]
    #[test]
    fn verify_cli_probes_success_failure_and_timeout() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!(
            "herdr-dep-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();

        let write_exe = |name: &str, body: &str| -> PathBuf {
            let p = root.join(name);
            std::fs::write(&p, body).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        };

        let ok_bin = write_exe(
            "herdr-ok",
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'herdr 0.9.5'; exit 0; fi\nif [ \"$1\" = \"api\" ] && [ \"$2\" = \"schema\" ]; then echo '{}'; exit 0; fi\nexit 1\n",
        );
        assert_eq!(
            prepare_existing_herdr_for_tui(Some(ok_bin.clone())).unwrap(),
            ok_bin
        );

        let bad_ver = write_exe("herdr-bad-ver", "#!/bin/sh\necho 'boom' >&2\nexit 1\n");
        let err = prepare_existing_herdr_for_tui(Some(bad_ver)).unwrap_err();
        assert!(err.contains("Herdr version probe failed: boom"), "{err}");

        let bad_schema = write_exe(
            "herdr-bad-schema",
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then exit 0; fi\nexit 2\n",
        );
        let err = prepare_existing_herdr_for_tui(Some(bad_schema)).unwrap_err();
        assert!(err.contains("Herdr API schema probe failed"), "{err}");

        let slow_bin = write_exe("herdr-slow", "#!/bin/sh\nsleep 2\n");
        let err = run_success(&slow_bin, &[], Duration::from_millis(50), "Slow probe").unwrap_err();
        assert!(err.contains("timed out"), "{err}");

        let missing_bin = root.join("does-not-exist");
        let err =
            run_success(&missing_bin, &[], Duration::from_secs(1), "Missing probe").unwrap_err();
        assert!(err.contains("failed to start"), "{err}");

        let _ = std::fs::remove_dir_all(&root);
    }
}
