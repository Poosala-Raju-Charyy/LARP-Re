//! The Defender-exclusion launcher (`docs/launchers/2b-...RunAsAdmin.bat`)
//! hands the pipeline cache path to an elevated PowerShell. Its PowerShell
//! lines are run here through `cmd`, as the launcher runs them, with the
//! `*-MpPreference` call swapped for `Write-Output`: a path with spaces,
//! quotes, `&`, `%` or `$(...)` must come out as the same one path.
#![cfg(windows)]

use std::io::{self, Read};
use std::os::windows::process::CommandExt;
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const LAUNCHER: &str =
    include_str!("../../../docs/launchers/2b-Optional-Defender-Exclusion-RunAsAdmin.bat");

#[test]
fn the_pipeline_path_comes_from_config_get() {
    let lines: Vec<&str> = LAUNCHER.lines().collect();
    let data_default = lines
        .iter()
        .position(|l| l.contains("LARP_DATA_DIR") && l.contains(r"%LARP_ROOT%\data"))
        .expect("the LARP_DATA_DIR default for settings.ini overrides");
    let call = lines
        .iter()
        .position(|l| l.starts_with("for /f") && l.contains("larp.exe"))
        .expect("the larp.exe call");
    assert!(
        data_default < call,
        "LARP_DATA_DIR default must precede larp.exe config"
    );
    let line = lines[call];
    assert!(line.contains("config --get pipelines"), "{line}");
    assert!(
        line.contains("\"delims=\""),
        "the whole line is the path: {line}"
    );
}

#[test]
fn larp_exe_output_is_read_as_utf_8() {
    // larp.exe prints the path as UTF-8, so `for /f` must read it before the
    // console code page is put back.
    let lines: Vec<&str> = LAUNCHER.lines().collect();
    let at = |what: &dyn Fn(&str) -> bool| lines.iter().position(|l| what(l)).expect("line");
    let utf8 = at(&|l| l.starts_with("chcp 65001"));
    let call = at(&|l| l.starts_with("for /f") && l.contains("larp.exe"));
    let restore = at(&|l| l.contains("chcp %LARP_OLD_CP%"));
    assert!(
        utf8 < call && call < restore,
        "chcp 65001 at {utf8}, larp.exe at {call}, restore at {restore}"
    );
}

#[test]
fn the_elevated_powershell_gets_the_cache_path_whole() {
    let lines: Vec<&str> = LAUNCHER
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("powershell "))
        .collect();
    assert_eq!(lines.len(), 2, "the add and remove lines");

    let mut shown_lines = Vec::with_capacity(lines.len());
    for (line, target) in lines.iter().zip([
        "Remove-MpPreference -ExclusionPath $env:PIPELINES",
        "Add-MpPreference -ExclusionPath $env:PIPELINES",
    ]) {
        assert!(
            line.contains("powershell -NoProfile -Command"),
            "expected `powershell -NoProfile -Command` in: {line}"
        );
        assert!(
            line.contains("$env:PIPELINES"),
            "expected `$env:PIPELINES` in: {line}"
        );
        // Passing %PIPELINES% through cmd would expand spaces, quotes, &, %, or $(...).
        assert!(
            !line.contains("%PIPELINES%"),
            "must not expand `%PIPELINES%` in cmd: {line}"
        );
        assert!(line.contains(target), "expected `{target}` in: {line}");

        let shown = line
            .replace("Add-MpPreference -ExclusionPath", "Write-Output")
            .replace("Remove-MpPreference -ExclusionPath", "Write-Output");
        assert_ne!(shown, *line, "a *-MpPreference call");
        shown_lines.push((*line, shown));
    }

    let mut probe = Command::new("powershell");
    probe.args(["-NoProfile", "-Command", "Write-Output ok"]);
    let powershell_available =
        match powershell_probe_available(larp_core::wine::on_wine(), run_bounded(probe)) {
            Ok(available) => available,
            Err(error) => panic!("{error}"),
        };
    if !powershell_available {
        eprintln!("skipped: PowerShell is unavailable under Wine");
        return;
    }

    // The launcher invokes PowerShell through cmd; probe that exact capture path too.
    let mut cmd_probe = Command::new("cmd");
    cmd_probe
        .raw_arg("/d /c")
        .raw_arg(r#"powershell -NoProfile -Command "Write-Output ok""#);
    let cmd_powershell_available =
        match powershell_probe_available(larp_core::wine::on_wine(), run_bounded(cmd_probe)) {
            Ok(available) => available,
            Err(error) => panic!("{error}"),
        };
    if !cmd_powershell_available {
        eprintln!("skipped: Wine cmd cannot capture PowerShell output");
        return;
    }

    let path = r"C:\Games\It's a $(Write-Output pwned) & 50%\Game.larp-cache\pipelines";
    for (line, shown) in shown_lines {
        let mut cmd = Command::new("cmd");
        cmd.raw_arg("/d /c").raw_arg(&shown).env("PIPELINES", path);
        let out = run_bounded(cmd).expect("cmd");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "powershell failed for `{line}` with status {}: {stderr}",
            out.status
        );
        let said = String::from_utf8_lossy(&out.stdout);
        assert_eq!(said.trim_end(), path, "{line}\nstderr: {stderr}");
    }
}

fn powershell_probe_available(wine: bool, probe: io::Result<Output>) -> Result<bool, String> {
    match probe {
        Ok(out) if out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == "ok" => {
            Ok(true)
        }
        Ok(out)
            if wine
                && out.status.success()
                && out.stdout.is_empty()
                && out.stderr.is_empty() =>
        {
            Ok(false)
        }
        Ok(out) => Err(format!(
            "PowerShell availability probe failed with status {}: stdout={:?}, stderr={:?}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )),
        Err(err) if wine && err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(format!(
            "failed to run the PowerShell availability probe: {err}"
        )),
    }
}

#[cfg(test)]
mod powershell_probe_tests {
    use super::powershell_probe_available;
    use std::io;
    use std::os::windows::process::ExitStatusExt;
    use std::process::{ExitStatus, Output};

    fn output(code: u32, stdout: &[u8]) -> Output {
        Output {
            status: ExitStatus::from_raw(code),
            stdout: stdout.to_vec(),
            stderr: Vec::new(),
        }
    }

    #[test]
    fn only_empty_success_or_missing_wine_powershell_is_skipped() {
        assert_eq!(
            powershell_probe_available(false, Ok(output(0, b"ok\n"))),
            Ok(true)
        );
        assert_eq!(
            powershell_probe_available(true, Ok(output(0, b""))),
            Ok(false)
        );
        assert!(powershell_probe_available(true, Ok(output(1, b""))).is_err());
        assert!(powershell_probe_available(true, Ok(output(0, b"unexpected"))).is_err());
        assert!(powershell_probe_available(false, Ok(output(1, b""))).is_err());
        assert!(powershell_probe_available(false, Ok(output(0, b""))).is_err());

        let missing = || io::Error::new(io::ErrorKind::NotFound, "missing");
        assert_eq!(powershell_probe_available(true, Err(missing())), Ok(false));
        assert!(powershell_probe_available(false, Err(missing())).is_err());
        let timeout = || io::Error::new(io::ErrorKind::TimedOut, "timeout");
        assert!(powershell_probe_available(true, Err(timeout())).is_err());
    }
}

const SUBPROCESS_TIMEOUT: Duration = Duration::from_secs(20);

fn drain_pipe(pipe: Option<impl Read + Send + 'static>) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut reader) = pipe {
            let _ = reader.read_to_end(&mut buf);
        }
        buf
    })
}

fn run_bounded(mut cmd: Command) -> io::Result<Output> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout_reader = drain_pipe(child.stdout.take());
    let stderr_reader = drain_pipe(child.stderr.take());
    let deadline = Instant::now() + SUBPROCESS_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    break Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "subprocess timed out",
                    ));
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(err) => break Err(err),
        }
    };
    let status = match status {
        Ok(status) => status,
        Err(err) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(err);
        }
    };
    let stdout = stdout_reader
        .join()
        .map_err(|_| io::Error::other("stdout reader thread panicked"))?;
    let stderr = stderr_reader
        .join()
        .map_err(|_| io::Error::other("stderr reader thread panicked"))?;
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}
