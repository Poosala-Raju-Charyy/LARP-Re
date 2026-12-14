//! Environment-variable feature flags for GPU CPU-overhead optimizations.
//! Every optimization defaults to ON; set `<FLAG>=0` or `<FLAG>=off` to
//! disable it for A/B testing without rebuilding.

use std::sync::OnceLock;

const EARLY_UPLOADS: &str = "LARP_EARLY_UPLOADS";

#[inline]
pub(crate) fn env_bool(cell: &OnceLock<bool>, var: &str, label: &str) -> bool {
    *cell.get_or_init(|| {
        let on = flag_on(std::env::var_os(var).as_deref());
        tracing::info!(on, "perf: {label} ({var})");
        on
    })
}

/// Whether a flag's value leaves its optimization on: unset, or anything but
/// `0` / `off`. The value is trimmed first: `set LARP_OPT_COPY_BATCH=0 ` in a
/// `.cmd` keeps the space, and the switch must still turn the path off.
fn flag_on(value: Option<&std::ffi::OsStr>) -> bool {
    value
        .and_then(|v| v.to_str())
        .map(str::trim)
        .is_none_or(|v| v != "0" && !v.eq_ignore_ascii_case("off"))
}

#[inline]
pub(crate) fn fast_heap_tables() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "LARP_FAST_HEAP_TABLES", "fast heap table cache")
}

#[inline]
pub(crate) fn opt_copy_batch() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "LARP_OPT_COPY_BATCH", "copy-upload batching & coalescing")
}

/// Whether COPY uploads are submitted before texture uploads. The default is
/// early; setting `LARP_EARLY_UPLOADS=0` (or an off word) restores texture-first
/// order for matched A/B captures without rebuilding.
#[inline]
pub(crate) fn early_uploads() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os(EARLY_UPLOADS).is_none() || larp_core::switch::on(EARLY_UPLOADS);
        tracing::info!(on, "perf: early COPY queue uploads ({EARLY_UPLOADS})");
        on
    })
}

#[inline]
pub(crate) fn opt_view_mirror() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "LARP_OPT_VIEW_MIRROR", "descriptor view mirror fast path")
}

#[inline]
pub(crate) fn opt_list_reuse() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "LARP_OPT_LIST_REUSE", "command-list reset/recycle fast path")
}

#[inline]
pub(crate) fn opt_release_held() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(
        &ON,
        "LARP_OPT_RELEASE_HELD",
        "non-blocking release_held + bounded COM reaper",
    )
}

/// Whether to install the title's native fence wait detour on supported builds.
pub fn opt_fence_wait() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "LARP_OPT_FENCE_WAIT", "title fence wait")
}

#[inline]
pub(crate) fn opt_skip_untouched_lists() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(
        &ON,
        "LARP_OPT_SKIP_UNTOUCHED_LISTS",
        "skip submitting untouched title command lists",
    )
}

/// `LARP_OPT_RECORD_PRIORITY` (opt-in, unlike the flags above): 1 (`1` or
/// `on`) raises the title's recording threads to `THREAD_PRIORITY_HIGHEST`
/// (`crate::list`'s `recording_priority`); 2 (`ab`) switches that at every
/// frame-rate line, for a measurement in one run; 0 (unset or anything
/// else) leaves them as the title made them.
///
/// Windows only, as the docs say: off Windows the setting is not read here
/// at all and every reader reports 0, so raising the threads and the `ab`
/// line are silent no-ops.
pub(crate) fn opt_record_priority() -> u8 {
    #[cfg(windows)]
    {
        *RECORD_PRIORITY.get_or_init(|| {
            let mode = record_priority_mode(std::env::var_os("LARP_OPT_RECORD_PRIORITY").as_deref());
            if let Some(what) = record_priority_text(mode) {
                tracing::info!(mode, "perf: {what} (LARP_OPT_RECORD_PRIORITY)");
            }
            mode
        })
    }
    #[cfg(not(windows))]
    {
        0
    }
}

/// [`opt_record_priority`]'s mode, read once.
#[cfg(windows)]
static RECORD_PRIORITY: OnceLock<u8> = OnceLock::new();

/// [`opt_record_priority`]'s mode if it has been read (at the first reset of
/// a title list), else 0, without reading it: a report line asks this and
/// says nothing of the setting before the title has recorded anything.
/// Off Windows this is 0 without reading, like [`opt_record_priority`].
pub(crate) fn record_priority_if_read() -> u8 {
    #[cfg(windows)]
    {
        RECORD_PRIORITY.get().copied().unwrap_or(0)
    }
    #[cfg(not(windows))]
    {
        0
    }
}

/// The mode a value of `LARP_OPT_RECORD_PRIORITY` asks for, through the
/// shared switch parser (`larp_core::switch::word_in`): the listed words
/// (`0`, `off`, `1`, `on`, `ab`, case-insensitive, padding ignored) map to
/// 0/0/1/1/2; unset or empty is 0, and any other spelling warns and is 0.
/// See [`opt_record_priority`]. Compiled where it is used: Windows builds
/// read it; tests anywhere exercise the parser (off Windows no reader calls
/// it, so a non-Windows build without tests would leave it dead).
#[cfg(any(windows, test))]
fn record_priority_mode(value: Option<&std::ffi::OsStr>) -> u8 {
    match larp_core::switch::word_in(
        "LARP_OPT_RECORD_PRIORITY",
        value,
        &["0", "off", "1", "on", "ab"],
    ) {
        Some("1" | "on") => 1,
        Some("ab") => 2,
        _ => 0,
    }
}

/// What a [`record_priority_mode`] does, for its line at the first read:
/// none for 0, which leaves the threads as the title made them, so a run
/// without the setting says nothing of a priority it never set.
#[cfg(any(windows, test))]
fn record_priority_text(mode: u8) -> Option<&'static str> {
    match mode {
        1 => Some("title recording threads at HIGHEST priority"),
        2 => Some("title recording threads priority switched at every frame-rate line (ab)"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{early_uploads, flag_on, EARLY_UPLOADS};
    use std::ffi::OsStr;
    use std::io::{Read, Write};
    use std::process::{Command, Output, Stdio};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    fn drain_pipe<R: Read + Send + 'static>(mut pipe: R) -> JoinHandle<Vec<u8>> {
        thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = pipe.read_to_end(&mut bytes);
            bytes
        })
    }

    fn run_child(command: &mut Command, timeout: Duration) -> Result<Output, String> {
        command.stdin(Stdio::null());
        let deadline = Instant::now() + timeout;
        run_child_until(command, timeout, || Instant::now() >= deadline)
    }

    fn run_child_until(
        command: &mut Command,
        timeout: Duration,
        mut past_deadline: impl FnMut() -> bool,
    ) -> Result<Output, String> {
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| format!("failed to spawn child: {error}"))?;
        let stdout = drain_pipe(child.stdout.take().expect("piped stdout"));
        let stderr = drain_pipe(child.stderr.take().expect("piped stderr"));
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if !past_deadline() => {
                    thread::sleep(Duration::from_millis(10));
                }
                Ok(None) => {
                    let kill = child.kill();
                    drop(child.stdin.take());
                    let status = child.wait().ok();
                    let stdout = stdout.join().unwrap_or_default();
                    let stderr = stderr.join().unwrap_or_default();
                    return Err(format!(
                        "child timed out after {timeout:?} (kill result: {kill:?}, exit status: {status:?}); stdout: {}; stderr: {}",
                        String::from_utf8_lossy(&stdout),
                        String::from_utf8_lossy(&stderr)
                    ));
                }
                Err(error) => {
                    let kill = child.kill();
                    drop(child.stdin.take());
                    let status = child.wait().ok();
                    let stdout = stdout.join().unwrap_or_default();
                    let stderr = stderr.join().unwrap_or_default();
                    return Err(format!(
                        "child wait failed: {error} (kill result: {kill:?}, exit status: {status:?}); stdout: {}; stderr: {}",
                        String::from_utf8_lossy(&stdout),
                        String::from_utf8_lossy(&stderr)
                    ));
                }
            }
        };
        Ok(Output {
            status,
            stdout: stdout.join().unwrap_or_default(),
            stderr: stderr.join().unwrap_or_default(),
        })
    }

    #[test]
    fn unset_or_other_values_leave_the_optimization_on() {
        assert!(flag_on(None));
        assert!(flag_on(Some(OsStr::new("1"))));
        assert!(flag_on(Some(OsStr::new("on"))));
        assert!(flag_on(Some(OsStr::new(""))));
    }

    #[test]
    fn zero_or_off_turn_it_off_even_with_spaces() {
        for v in ["0", "off", "OFF", "Off", "0 ", " 0", "off ", "\t0\r\n"] {
            assert!(
                !flag_on(Some(OsStr::new(v))),
                "{v:?} should turn the flag off"
            );
        }
    }

    const EARLY_EXPECT: &str = "LARP_EARLY_UPLOADS_EXPECT";
    const EARLY_TEST_BLOCK: &str = "LARP_EARLY_UPLOADS_TEST_BLOCK";
    const EARLY_TEST_OUTPUT: &str = "LARP_EARLY_UPLOADS_TEST_OUTPUT";

    #[test]
    fn early_uploads_is_on_unless_switched_off() {
        if std::env::var_os(EARLY_TEST_BLOCK).is_some() {
            // Block on the parent-held stdin pipe instead of sleeping so the
            // child stays alive deterministically until the runner kills it.
            let mut sink = [0u8; 1];
            let _ = std::io::stdin().read(&mut sink);
            return;
        }
        if std::env::var_os(EARLY_TEST_OUTPUT).is_some() {
            println!("child stdout marker");
            eprintln!("child stderr marker");
            let _ = std::io::stdout().flush();
            let _ = std::io::stderr().flush();
            return;
        }
        if let Ok(expected) = std::env::var(EARLY_EXPECT) {
            assert_eq!(early_uploads(), expected == "on");
            return;
        }
        for (value, expected) in [
            (None, true),
            (Some("1"), true),
            (Some("on"), true),
            (Some("true"), true),
            (Some("yes"), true),
            (Some("0"), false),
            (Some("off"), false),
            (Some("false"), false),
            (Some("no"), false),
            (Some(""), false),
        ] {
            let mut child = Command::new(std::env::current_exe().unwrap());
            child.args([
                "--exact",
                "perf_flags::tests::early_uploads_is_on_unless_switched_off",
                "--test-threads=1",
                "--nocapture",
            ]);
            if let Some(value) = value {
                child.env(EARLY_UPLOADS, value);
            } else {
                child.env_remove(EARLY_UPLOADS);
            }
            child.env(EARLY_EXPECT, if expected { "on" } else { "off" });
            let output = run_child(&mut child, Duration::from_secs(20))
                .unwrap_or_else(|error| panic!("LARP_EARLY_UPLOADS={value:?}: {error}"));
            assert!(
                output.status.success(),
                "LARP_EARLY_UPLOADS={value:?}: child exited with {}; stdout: {}\nstderr: {}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                stdout.contains("1 passed;"),
                "LARP_EARLY_UPLOADS={value:?}: {stdout}; stderr: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    #[test]
    fn early_uploads_child_runner_times_out_deterministically() {
        let mut child = Command::new(std::env::current_exe().unwrap());
        child.args([
            "--exact",
            "perf_flags::tests::early_uploads_is_on_unless_switched_off",
            "--test-threads=1",
            "--nocapture",
        ]);
        child.env(EARLY_TEST_BLOCK, "1");
        child.stdin(Stdio::piped());
        let error = run_child_until(&mut child, Duration::ZERO, || true)
            .expect_err("pipe-blocked child must be terminated when the deadline is reached");
        assert!(error.contains("timed out"), "{error}");
        assert!(error.contains("kill result: Ok(())"), "{error}");
        assert!(error.contains("exit status: Some("), "{error}");
    }

    #[test]
    fn early_uploads_child_runner_captures_stdout_and_stderr() {
        let mut child = Command::new(std::env::current_exe().unwrap());
        child.args([
            "--exact",
            "perf_flags::tests::early_uploads_is_on_unless_switched_off",
            "--test-threads=1",
            "--nocapture",
        ]);
        child.env(EARLY_TEST_OUTPUT, "1");
        let output = run_child(&mut child, Duration::from_secs(20))
            .expect("marker child should exit cleanly");
        assert!(output.status.success(), "child status: {}", output.status);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stdout.contains("child stdout marker"), "stdout: {stdout}");
        assert!(stderr.contains("child stderr marker"), "stderr: {stderr}");
    }

    #[test]
    fn record_priority_is_opt_in() {
        use super::record_priority_mode;
        for (v, mode) in [
            (None, 0),
            (Some(""), 0),
            (Some("0"), 0),
            (Some("off"), 0),
            (Some("yes"), 0),
            (Some("1"), 1),
            (Some(" on "), 1),
            (Some("ON"), 1),
            (Some("ab"), 2),
            (Some("AB\r\n"), 2),
        ] {
            assert_eq!(record_priority_mode(v.map(std::ffi::OsStr::new)), mode, "{v:?}");
        }
    }

    #[test]
    fn record_priority_says_what_each_mode_does() {
        use super::{record_priority_mode, record_priority_text};
        let text = |v: &str| record_priority_text(record_priority_mode(Some(OsStr::new(v))));
        // Off: the threads keep the title's priority, so no line claims one.
        for v in ["0", "off", ""] {
            assert_eq!(text(v), None, "{v:?} sets no priority and says none");
        }
        assert_eq!(record_priority_text(0), None);
        let on = text("on").expect("mode 1 says what it sets");
        assert!(on.contains("HIGHEST"), "mode 1 names the priority: {on:?}");
        let ab = text("ab").expect("mode 2 says what it does");
        assert!(ab.contains("every frame-rate line"), "mode 2 says it switches: {ab:?}");
        assert_ne!(on, ab, "the two modes say different things");
    }
}
