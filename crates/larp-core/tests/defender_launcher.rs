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

const LAUNCHER: &str = include_str!("../../../docs/launchers/2b-Optional-Defender-Exclusion-RunAsAdmin.bat");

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
    assert!(data_default < call, "LARP_DATA_DIR default must precede larp.exe config");
    let line = lines[call];
    assert!(line.contains("config --get pipelines"), "{line}");
    assert!(line.contains("\"delims=\""), "the whole line is the path: {line}");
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
    assert!(utf8 < call && call < restore, "chcp 65001 at {utf8}, larp.exe at {call}, restore at {restore}");
}

#[test]
fn the_elevated_powershell_gets_the_cache_path_whole() {
    let lines: Vec<&str> =
        LAUNCHER.lines().map(str::trim).filter(|l| l.starts_with("powershell ")).collect();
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
        assert!(line.contains("$env:PIPELINES"), "expected `$env:PIPELINES` in: {line}");
        // Passing %PIPELINES% through cmd would expand spaces, quotes, &, %, or $(...).
        assert!(!line.contains("%PIPELINES%"), "must not expand `%PIPELINES%` in cmd: {line}");
        assert!(line.contains(target), "expected `{target}` in: {line}");

        let shown = line
            .replace("Add-MpPreference -ExclusionPath", "Write-Output")
            .replace("Remove-MpPreference -ExclusionPath", "Write-Output");
        assert_ne!(shown, *line, "a *-MpPreference call");
        shown_lines.push((*line, shown));
    }

    let mut probe = Command::new("powershell");
    probe.args(["-NoProfile", "-Command", "Write-Output ok"]);
    let powershell_available = match run_bounded(probe) {
        Ok(out) => out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == "ok",
        Err(_) => false,
    };
    if !powershell_available {
        eprintln!("skipped: powershell unavailable in this environment (Wine/minimal host)");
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
    Ok(Output { status, stdout, stderr })
}
