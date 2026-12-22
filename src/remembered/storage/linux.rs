use super::{anyhow, ensure, ResultType, INVALID, SERVICE, UNAVAILABLE};
use std::{
    io::Write,
    process::{Command, Stdio},
};

pub(super) const TOOL: &str = "/usr/bin/secret-tool";

fn run(action: &str, key: &str, input: Option<&[u8]>) -> ResultType<Option<Vec<u8>>> {
    let mut command = Command::new(TOOL);
    command.arg(action);
    if let Some(bytes) = input {
        // libsecret's secret-tool reads at most 8192 bytes from a pipe.
        ensure!(bytes.len() < 8192, INVALID);
        command
            .arg("--label=TcDesk remembered connection")
            .stdin(Stdio::piped());
    } else {
        command.stdin(Stdio::null());
    }
    let mut child = command
        .args(["application", SERVICE, "target", key])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| anyhow!(UNAVAILABLE))?;
    let written = match (input, child.stdin.take()) {
        (Some(bytes), Some(mut stdin)) => stdin.write_all(bytes).is_ok(),
        (None, None) => true,
        _ => false,
    };
    let output = child.wait_with_output().map_err(|_| anyhow!(UNAVAILABLE))?;
    ensure!(written, UNAVAILABLE);
    if output.status.success() {
        Ok(Some(output.stdout))
    } else if input.is_none() && output.status.code() == Some(1) && output.stderr.is_empty() {
        Ok(None)
    } else {
        Err(anyhow!(UNAVAILABLE))
    }
}

pub(super) fn load(key: &str) -> ResultType<Option<Vec<u8>>> {
    run("lookup", key, None)
}

pub(super) fn save(key: &str, bytes: &[u8]) -> ResultType<()> {
    run("store", key, Some(bytes)).map(|_| ())
}

pub(super) fn forget(key: &str) -> ResultType<()> {
    run("clear", key, None).map(|_| ())
}
