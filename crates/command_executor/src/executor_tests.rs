//! The same cases against every local executor: a stop, a dropped call,
//! and output that is not valid UTF-8.
//!
//! Commands report their pids (`pids=<shell>,<child>`), so the test can
//! check that they are gone, and end them by pid if a test fails first.

use crate::driver::tests::Recorder;
use crate::{
    CommandExecutor, DefaultCommandExecutor, Interruption, PtyCommandExecutor, StreamingCallback,
};
use std::time::{Duration, Instant};

/// The shell starts a child in the background and waits for it.
pub(crate) const SHELL_AND_CHILD: &str = "sleep 30 & echo pids=$$,$!; wait";

fn executors() -> Vec<(&'static str, Box<dyn CommandExecutor>)> {
    executors_writing_to(None)
}

/// The executors; a sandboxed one may write to `writable`.
fn executors_writing_to(
    #[allow(unused)] writable: Option<&std::path::Path>,
) -> Vec<(&'static str, Box<dyn CommandExecutor>)> {
    #[allow(unused_mut)]
    let mut executors: Vec<(&'static str, Box<dyn CommandExecutor>)> = vec![
        ("default", Box::new(DefaultCommandExecutor)),
        ("pty", Box::new(PtyCommandExecutor)),
    ];
    #[cfg(target_os = "macos")]
    executors.push((
        "sandboxed",
        Box::new(crate::SandboxedCommandExecutor::new(
            Box::new(DefaultCommandExecutor),
            match writable {
                Some(root) => sandbox::SandboxPolicy::WorkspaceWrite {
                    writable_roots: vec![root.to_path_buf()],
                    network_access: false,
                    exclude_tmpdir_env_var: true,
                    exclude_slash_tmp: true,
                },
                None => sandbox::SandboxPolicy::ReadOnly,
            },
            None,
            None,
        )),
    ));
    executors
}

#[cfg(target_family = "unix")]
fn alive(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}

/// Processes a test started; whichever is still alive when the test ends
/// (it failed) is killed by its pid.
#[cfg(target_family = "unix")]
pub(crate) struct Pids(pub Vec<i32>);

#[cfg(target_family = "unix")]
impl Drop for Pids {
    fn drop(&mut self) {
        for &pid in &self.0 {
            if alive(pid) {
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        }
    }
}

#[cfg(target_family = "unix")]
impl Pids {
    pub async fn wait_reported(recorder: &Recorder) -> Self {
        recorder.wait_for_text("pids=").await;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let text = recorder.plain();
            let reported = text
                .split("pids=")
                .nth(1)
                .and_then(|rest| rest.lines().next())
                .filter(|line| text.contains(&format!("{line}\n")))
                .map(|line| {
                    line.trim()
                        .split(',')
                        .filter_map(|pid| pid.parse().ok())
                        .collect::<Vec<i32>>()
                });
            if let Some(pids) = reported.filter(|pids| pids.len() == 2) {
                return Self(pids);
            }
            assert!(Instant::now() < deadline, "no pids in {text:?}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Whether all are gone within a few seconds.
    pub async fn gone(&self) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.0.iter().any(|&pid| alive(pid)) {
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        true
    }
}

#[cfg(target_family = "unix")]
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_ends_the_command_and_its_children_at_once() {
    for (name, executor) in executors() {
        let recorder = Recorder::default();
        let run = executor.execute_streaming(SHELL_AND_CHILD, None, Some(&recorder), None);
        let stop = async {
            let pids = Pids::wait_reported(&recorder).await;
            recorder.stop();
            (pids, Instant::now())
        };
        let (result, (pids, stopped_at)) =
            tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(run, stop) })
                .await
                .unwrap_or_else(|_| panic!("{name}: the stop did not end the command"));
        let took = stopped_at.elapsed();
        let result = result.unwrap();
        assert!(took < Duration::from_secs(2), "{name}: took {took:?}");
        assert_eq!(result.interruption, Some(Interruption::Stop), "{name}");
        assert!(
            result.output.contains("pids="),
            "{name}: {:?}",
            result.output
        );
        assert!(pids.gone().await, "{name}: {:?} survived the stop", pids.0);
    }
}

#[cfg(target_family = "unix")]
#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_call_leaves_no_process_behind() {
    for (name, executor) in executors() {
        let recorder = Recorder::default();
        let pids = {
            let run = executor.execute_streaming(SHELL_AND_CHILD, None, Some(&recorder), None);
            tokio::select! {
                result = run => panic!("{name}: ended early: {:?}", result.map(|r| r.output)),
                pids = Pids::wait_reported(&recorder) => pids,
            }
        };
        assert!(pids.gone().await, "{name}: {:?} survived the drop", pids.0);
    }
}

#[cfg(target_family = "unix")]
#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_call_without_a_callback_leaves_no_process_behind() {
    // Format-on-save runs `execute`, without a callback: the pids go to a
    // file instead of the stream.
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path().canonicalize().unwrap();
    for (name, executor) in executors_writing_to(Some(&dir)) {
        let file = dir.join(format!("{name}.pids"));
        let command = format!("sleep 30 & echo $$,$! > {}; wait", file.display());
        let pids = {
            let run = executor.execute(&command, Some(&dir), None);
            let reported = async {
                loop {
                    let text = std::fs::read_to_string(&file).unwrap_or_default();
                    let pids: Vec<i32> = text
                        .trim()
                        .split(',')
                        .filter_map(|pid| pid.parse().ok())
                        .collect();
                    if text.ends_with('\n') && pids.len() == 2 {
                        return Pids(pids);
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            };
            tokio::select! {
                result = run => panic!("{name}: ended early: {result:?}"),
                pids = reported => pids,
            }
        };
        assert!(pids.gone().await, "{name}: {:?} survived the drop", pids.0);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn invalid_utf8_is_replaced_not_dropped() {
    for (name, executor) in executors() {
        let recorder = Recorder::default();
        let streamed = executor
            .execute_streaming(
                "printf 'a\\377b\\n'; printf 'c\\n'",
                None,
                Some(&recorder as &dyn StreamingCallback),
                None,
            )
            .await
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(streamed.output.trim_end(), "a\u{fffd}b\nc", "{name}");
        let plain = executor
            .execute("printf 'a\\377b\\n'", None, None)
            .await
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(plain.output.trim_end(), "a\u{fffd}b", "{name}");
    }
}
