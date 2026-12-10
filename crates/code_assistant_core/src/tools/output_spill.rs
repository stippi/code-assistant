//! Large tool results go to a file instead of into the conversation.
//!
//! A tool result becomes part of the conversation history, and the whole
//! history is sent to the model again on every request. One command that
//! prints megabytes therefore costs its full size on every later turn and
//! can push the prompt past the provider's limit. (Storing large results in
//! session `blobs/` does not help: that only keeps the session record small;
//! the agent still sends the full text to the model.)
//!
//! [`OutputSpill`] is the agent runtime's [`agent_core::hooks::ToolOutputSpill`]:
//! when the text the model would get from any tool is larger than the
//! configured threshold (`large_tool_output.threshold_bytes` in
//! `tools.json`), the complete text goes to a spill file below the data
//! directory, outside every project and every git checkout, and the model
//! sees only a short stub: the size, the file's path, how to read it, and
//! the first and last lines. The UI still shows the full output.
//!
//! Spill files live in `<data_dir>/tool-output/<session id>/`. The file
//! tools read the files of their own session without asking the user (see
//! [`OutputSpill::is_session_file`]); every other path outside the project
//! still needs approval. A session's folder is removed with the session,
//! and files older than `large_tool_output.retention_days` are swept.

use crate::tools::core::ToolContext;
use agent_core::{SpilledToolOutput, ToolRequest};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tracing::{debug, warn};

/// Name of the spill folder below the data directory.
pub const SPILL_DIR_NAME: &str = "tool-output";
/// Spill files of tool calls that do not belong to a session.
const NO_SESSION_DIR: &str = "_no-session";
/// Lines shown from the start and from the end of a spilled output.
const PREVIEW_LINES: usize = 20;
/// Longer preview lines are cut, so a single huge line (minified files,
/// base64 data) cannot blow up the stub.
const MAX_PREVIEW_LINE_CHARS: usize = 200;
/// Longer lines are broken up in the spill file, so that reading a line
/// range of it never brings back a huge line whole.
const MAX_FILE_LINE_CHARS: usize = 1000;
/// Sweep old spill files at most this often per process.
const SWEEP_INTERVAL: Duration = Duration::from_secs(60 * 60);
/// Above this total size, the oldest spill files are removed even before
/// their retention time is over.
const MAX_TOTAL_BYTES: u64 = 2 * 1024 * 1024 * 1024;

pub const DEFAULT_THRESHOLD_BYTES: usize = 32 * 1024;
pub const DEFAULT_RETENTION_DAYS: u64 = 7;

/// Where and from which size tool outputs are spilled to files.
#[derive(Debug, Clone)]
pub struct OutputSpill {
    /// The spill folder, `<data_dir>/tool-output` outside tests.
    pub root: PathBuf,
    /// Outputs larger than this many bytes are spilled; `0` never spills.
    pub threshold_bytes: usize,
    /// Spill files older than this are removed.
    pub retention: Duration,
}

impl OutputSpill {
    /// The default spill folder, below the data directory. Unit tests use
    /// a folder in the temporary directory instead, so they never write to
    /// the user's data.
    pub fn default_root() -> PathBuf {
        if cfg!(test) {
            return std::env::temp_dir().join("code-assistant-test-tool-output");
        }
        crate::config_dir::data_dir().join(SPILL_DIR_NAME)
    }

    /// Settings from `tools.json`, spilling into [`Self::default_root`].
    /// Unit tests use the default settings, whatever the user configured.
    pub fn from_config() -> Self {
        let config = if cfg!(test) {
            Default::default()
        } else {
            crate::tools::core::ToolsConfig::load_raw()
                .map(|config| config.large_tool_output)
                .unwrap_or_default()
        };
        Self {
            root: Self::default_root(),
            threshold_bytes: config.threshold_bytes,
            retention: Duration::from_secs(config.retention_days.saturating_mul(24 * 60 * 60)),
        }
    }

    /// The settings a tool call uses: those its services carry (tests
    /// point them at a temporary folder), else [`Self::from_config`].
    pub fn for_context(context: &ToolContext<'_>) -> Arc<Self> {
        context
            .extension::<crate::tools::ToolServices>()
            .and_then(|services| services.output_spill.clone())
            .unwrap_or_else(|| Arc::new(Self::from_config()))
    }

    /// The folder holding the spill files of `session_id`.
    pub fn session_dir(&self, session_id: Option<&str>) -> PathBuf {
        match session_id.and_then(session_path) {
            Some(relative) => self.root.join(relative),
            None => self.root.join(NO_SESSION_DIR),
        }
    }

    /// Whether `text` is too large to go into the conversation.
    pub fn is_large(&self, text: &str) -> bool {
        self.threshold_bytes > 0 && text.len() > self.threshold_bytes
    }

    /// Write `text` to a spill file when it is too large for the
    /// conversation, and build the stub the model sees instead. `None` when
    /// it is small enough to keep. When writing fails, the result has no
    /// path, and the stub says so: the full text still stays out of the
    /// conversation.
    pub fn spill_text(
        &self,
        session_id: Option<&str>,
        tool_name: &str,
        tool_id: Option<&str>,
        text: &str,
    ) -> Option<SpilledToolOutput> {
        if !self.is_large(text) {
            return None;
        }
        let file_text = break_long_lines(text);
        let path = match self.write(session_id, tool_name, tool_id, &file_text) {
            Ok(path) => Some(path),
            Err(e) => {
                warn!("Could not write the large output of {tool_name} to a file: {e}");
                None
            }
        };
        self.sweep_now_and_then();
        let bytes = text.len();
        let lines = file_text.lines().count();
        let broken_up = matches!(file_text, std::borrow::Cow::Owned(_));
        Some(SpilledToolOutput {
            stub: render_stub(path.as_deref(), bytes, lines, broken_up, text),
            path,
            bytes,
            lines,
        })
    }

    fn write(
        &self,
        session_id: Option<&str>,
        tool_name: &str,
        tool_id: Option<&str>,
        text: &str,
    ) -> std::io::Result<PathBuf> {
        let dir = self.session_dir(session_id);
        create_private_dir(&self.root)?;
        std::fs::create_dir_all(&dir)?;
        let now = chrono::Utc::now();
        let id = match tool_id {
            Some(id) => sanitize(id),
            // Without a tool id, the time down to the nanosecond keeps the
            // names apart.
            None => now.format("%f").to_string(),
        };
        let name = format!(
            "{}-{}-{}.txt",
            now.format("%Y%m%d-%H%M%S"),
            sanitize(tool_name),
            id
        );
        let path = dir.join(name);
        write_private_file(&path, text.as_bytes())?;
        // The canonical path, so it matches what the file tools resolve.
        Ok(path.canonicalize().unwrap_or(path))
    }

    /// Whether `path` (already resolved, as the file tools resolve paths
    /// outside the project) is a spill file of `session_id`, which the file
    /// tools may read without asking. Only files directly in the session's
    /// own spill folder qualify: not the folder itself, not other sessions'
    /// files, and not anything a symlink leads to elsewhere.
    pub fn is_session_file(&self, session_id: Option<&str>, path: &Path) -> bool {
        let Ok(dir) = self.session_dir(session_id).canonicalize() else {
            return false;
        };
        let Ok(path) = path.canonicalize() else {
            return false;
        };
        path.parent() == Some(dir.as_path()) && path.is_file()
    }

    /// Remove the spill files of a deleted session.
    pub fn remove_session(&self, session_id: &str) {
        Self::remove_session_in(&self.root, session_id);
    }

    /// Remove the spill files of a deleted session from the spill folder
    /// `root`.
    pub fn remove_session_in(root: &Path, session_id: &str) {
        let Some(relative) = session_path(session_id) else {
            return;
        };
        let dir = root.join(relative);
        if dir.exists()
            && let Err(e) = std::fs::remove_dir_all(&dir)
        {
            warn!("Could not remove the spill files in {}: {e}", dir.display());
        }
        remove_empty_parents(root, &dir);
    }

    /// [`Self::sweep`], at most once per [`SWEEP_INTERVAL`] per process.
    fn sweep_now_and_then(&self) {
        static LAST_SWEEP: Mutex<Option<Instant>> = Mutex::new(None);
        {
            let mut last = LAST_SWEEP.lock().unwrap_or_else(|e| e.into_inner());
            if last.is_some_and(|last| last.elapsed() < SWEEP_INTERVAL) {
                return;
            }
            *last = Some(Instant::now());
        }
        self.sweep();
    }

    /// Remove spill files older than the retention time, then the oldest
    /// ones while all of them together exceed [`MAX_TOTAL_BYTES`], and
    /// finally the folders left empty.
    pub fn sweep(&self) {
        let mut files = Vec::new();
        collect_files(&self.root, &mut files);
        let now = SystemTime::now();
        files.sort_by_key(|(_, modified, _)| *modified);
        let mut total: u64 = files.iter().map(|(_, _, size)| size).sum();
        for (path, modified, size) in files {
            let expired = now
                .duration_since(modified)
                .is_ok_and(|age| age > self.retention);
            if !expired && total <= MAX_TOTAL_BYTES {
                continue;
            }
            match std::fs::remove_file(&path) {
                Ok(()) => {
                    debug!("Removed spill file {}", path.display());
                    total = total.saturating_sub(size);
                }
                Err(e) => warn!("Could not remove spill file {}: {e}", path.display()),
            }
        }
        remove_empty_dirs(&self.root, &self.root);
    }
}

impl agent_core::hooks::ToolOutputSpill for OutputSpill {
    fn spill(
        &self,
        session_id: Option<&str>,
        request: &ToolRequest,
        text: &str,
    ) -> Option<SpilledToolOutput> {
        self.spill_text(session_id, &request.name, Some(&request.id), text)
    }
}

/// The stub the model sees instead of a spilled result: the size, where
/// the complete result is, how to read it, and its first and last lines.
fn render_stub(
    path: Option<&Path>,
    bytes: usize,
    file_lines: usize,
    broken_up: bool,
    text: &str,
) -> String {
    let mut stub = format!(
        "[This tool result is too large to show in full: {bytes} bytes, {file_lines} lines. "
    );
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() > 2 * PREVIEW_LINES {
        stub.push_str(&format!(
            "Showing the first and last {PREVIEW_LINES} lines.]\n"
        ));
        push_lines(&mut stub, &lines[..PREVIEW_LINES]);
        stub.push_str(&format!(
            "[... {} lines omitted ...]\n",
            lines.len() - 2 * PREVIEW_LINES
        ));
        push_lines(&mut stub, &lines[lines.len() - PREVIEW_LINES..]);
    } else {
        stub.push_str("Showing every line, long lines cut.]\n");
        push_lines(&mut stub, &lines);
    }
    match path {
        Some(path) => {
            let path = path.display();
            let broken_up = if broken_up {
                format!(
                    " Lines longer than {MAX_FILE_LINE_CHARS} characters are broken up in the file."
                )
            } else {
                String::new()
            };
            stub.push_str(&format!(
                "[The complete result is saved in the file {path}\n\
                 Read it with read_files, using line ranges such as \"{path}:1-200\" \
                 (any project name works for this absolute path, and it needs no permission), \
                 or find the lines you need first with search_files, passing this path in `paths`. \
                 If the file no longer exists, run the tool again.{broken_up}]"
            ));
        }
        None => stub.push_str(
            "[Saving the complete result to a file failed. To see more of it, run the tool \
             again with a narrower request (for a command, filter its output with grep, head \
             or tail).]",
        ),
    }
    stub
}

fn push_lines(out: &mut String, lines: &[&str]) {
    for line in lines {
        let chars = line.chars().count();
        if chars > MAX_PREVIEW_LINE_CHARS {
            out.extend(line.chars().take(MAX_PREVIEW_LINE_CHARS));
            out.push_str(&format!(
                " [... {} more characters]",
                chars - MAX_PREVIEW_LINE_CHARS
            ));
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
}

/// `text` with every line longer than [`MAX_FILE_LINE_CHARS`] broken up
/// into lines of at most that many characters.
fn break_long_lines(text: &str) -> std::borrow::Cow<'_, str> {
    if !text
        .lines()
        .any(|line| line.chars().count() > MAX_FILE_LINE_CHARS)
    {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + text.len() / MAX_FILE_LINE_CHARS + 1);
    for line in text.split_inclusive('\n') {
        let (content, ending) = match line.strip_suffix('\n') {
            Some(content) => (content, "\n"),
            None => (line, ""),
        };
        let mut chars = 0;
        for c in content.chars() {
            if chars == MAX_FILE_LINE_CHARS {
                out.push('\n');
                chars = 0;
            }
            out.push(c);
            chars += 1;
        }
        out.push_str(ending);
    }
    std::borrow::Cow::Owned(out)
}

/// A session id (`<project-slug>/<date>-<n>`) as a relative path below
/// the spill folder. Parts that could leave the folder are dropped; `None`
/// when nothing usable is left.
fn session_path(session_id: &str) -> Option<PathBuf> {
    let path: PathBuf = Path::new(session_id)
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(sanitize(&part.to_string_lossy())),
            _ => None,
        })
        .filter(|part| !part.is_empty() && part != NO_SESSION_DIR)
        .collect();
    (path.components().next().is_some()).then_some(path)
}

/// `name` reduced to characters that are safe in a file name.
fn sanitize(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect::<String>()
        .trim_matches('.')
        .to_string()
}

/// Spilled outputs can hold anything a command printed, secrets included,
/// so only the user can read them.
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn write_private_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)
}

/// Every file below `dir`, with its modification time and size. Symlinks
/// are skipped, so the sweep never touches anything outside the folder.
fn collect_files(dir: &Path, files: &mut Vec<(PathBuf, SystemTime, u64)>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if meta.is_dir() {
            collect_files(&entry.path(), files);
        } else if meta.is_file() {
            let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            files.push((entry.path(), modified, meta.len()));
        }
    }
}

/// Remove the empty folders below `dir` (never `root` itself).
fn remove_empty_dirs(root: &Path, dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if std::fs::symlink_metadata(entry.path()).is_ok_and(|meta| meta.is_dir()) {
            remove_empty_dirs(root, &entry.path());
        }
    }
    if dir != root {
        // Fails, as intended, while the folder still has files.
        let _ = std::fs::remove_dir(dir);
    }
}

/// Remove the folders between `dir` and `root` that are empty now.
fn remove_empty_parents(root: &Path, dir: &Path) {
    let mut current = dir.parent();
    while let Some(parent) = current {
        if parent == root || !parent.starts_with(root) || std::fs::remove_dir(parent).is_err() {
            break;
        }
        current = parent.parent();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spill_in(dir: &Path, threshold_bytes: usize) -> OutputSpill {
        OutputSpill {
            root: dir.join(SPILL_DIR_NAME),
            threshold_bytes,
            retention: Duration::from_secs(7 * 24 * 60 * 60),
        }
    }

    fn numbered_lines(count: usize) -> String {
        (1..=count).map(|n| format!("line {n}\n")).collect()
    }

    #[test]
    fn small_outputs_stay_in_the_conversation() {
        let temp = tempfile::tempdir().unwrap();
        let spill = spill_in(temp.path(), 1024);
        assert_eq!(
            spill.spill_text(Some("p/1"), "execute_command", Some("t1"), "short"),
            None
        );
        assert!(!spill.root.exists());
    }

    #[test]
    fn a_zero_threshold_never_spills() {
        let temp = tempfile::tempdir().unwrap();
        let spill = spill_in(temp.path(), 0);
        let text = numbered_lines(10_000);
        assert_eq!(spill.spill_text(None, "execute_command", None, &text), None);
    }

    #[test]
    fn large_outputs_go_to_a_session_file_and_the_stub_points_there() {
        let temp = tempfile::tempdir().unwrap();
        let spill = spill_in(temp.path(), 1024);
        let text = numbered_lines(1000);

        let request = ToolRequest {
            id: "toolu_01".into(),
            name: "execute_command".into(),
            input: serde_json::json!({}),
            start_offset: None,
            end_offset: None,
        };
        let spilled = agent_core::hooks::ToolOutputSpill::spill(
            &spill,
            Some("my-project/2026-12-09-001"),
            &request,
            &text,
        )
        .expect("large output is spilled");
        let path = spilled.path.clone().expect("spill file written");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        assert_eq!(spilled.bytes, text.len());
        assert_eq!(spilled.lines, 1000);
        let session_dir = spill
            .session_dir(Some("my-project/2026-12-09-001"))
            .canonicalize()
            .unwrap();
        assert_eq!(path.parent(), Some(session_dir.as_path()));
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        assert!(name.ends_with("-execute_command-toolu_01.txt"), "{name}");

        let stub = &spilled.stub;
        assert!(stub.contains(&path.display().to_string()), "{stub}");
        assert!(
            stub.contains(&format!("{} bytes, 1000 lines", text.len())),
            "{stub}"
        );
        assert!(
            stub.contains("line 1\n") && stub.contains("line 20\n"),
            "{stub}"
        );
        assert!(!stub.contains("line 21\n"), "{stub}");
        assert!(stub.contains("[... 960 lines omitted ...]"), "{stub}");
        assert!(
            stub.contains("line 981\n") && stub.contains("line 1000\n"),
            "{stub}"
        );
        assert!(!stub.contains("line 980\n"), "{stub}");
        assert!(
            stub.contains("read_files") && stub.contains("no permission"),
            "{stub}"
        );
        assert!(
            stub.len() < 3 * 1024,
            "stub stays small: {} bytes",
            stub.len()
        );
    }

    #[test]
    fn the_preview_cuts_huge_lines() {
        let text = "x".repeat(1_000_000);
        let stub = render_stub(None, text.len(), 1, false, &text);
        assert!(stub.len() < 2 * 1024, "{} bytes", stub.len());
        assert!(stub.contains("[... 999800 more characters]"), "{stub}");
        assert!(
            stub.contains("Saving the complete result to a file failed"),
            "{stub}"
        );
    }

    #[test]
    fn the_file_breaks_up_huge_lines_so_line_ranges_stay_small() {
        // Minified files or base64 data come as a few huge lines; a line
        // range of the file must not bring them back whole.
        let temp = tempfile::tempdir().unwrap();
        let spill = spill_in(temp.path(), 1024);
        let huge = "é".repeat(2_500);
        let text = format!("short\n{huge}\nend\n");

        let spilled = spill
            .spill_text(Some("p/1"), "execute_command", Some("a"), &text)
            .unwrap();
        let saved = std::fs::read_to_string(spilled.path.unwrap()).unwrap();

        let lines: Vec<&str> = saved.lines().collect();
        assert!(
            lines
                .iter()
                .all(|line| line.chars().count() <= MAX_FILE_LINE_CHARS),
            "{:?}",
            lines.iter().map(|l| l.chars().count()).collect::<Vec<_>>()
        );
        assert_eq!(lines.len(), 5);
        assert_eq!(lines[1..4].concat(), huge);
        assert_eq!(spilled.lines, 5, "the line count is the file's");
        assert_eq!(spilled.bytes, text.len());
        assert!(spilled.stub.contains("broken up"), "{}", spilled.stub);
    }

    #[test]
    fn only_files_of_the_own_session_are_readable_without_asking() {
        let temp = tempfile::tempdir().unwrap();
        let spill = spill_in(temp.path(), 10);
        let text = "0123456789abcdef";
        let own = spill
            .spill_text(Some("p/1"), "execute_command", Some("a"), text)
            .and_then(|s| s.path)
            .unwrap();
        let other = spill
            .spill_text(Some("p/2"), "execute_command", Some("b"), text)
            .and_then(|s| s.path)
            .unwrap();

        assert!(spill.is_session_file(Some("p/1"), &own));
        assert!(!spill.is_session_file(Some("p/1"), &other));
        assert!(!spill.is_session_file(None, &own));
        // The folder itself, and paths that leave it, are not spill files.
        let dir = spill.session_dir(Some("p/1"));
        assert!(!spill.is_session_file(Some("p/1"), &dir));
        assert!(!spill.is_session_file(
            Some("p/1"),
            &dir.join("../2").join(other.file_name().unwrap())
        ));
        // A symlink in the folder that leads elsewhere is not one either.
        let secret = temp.path().join("secret.txt");
        std::fs::write(&secret, "secret").unwrap();
        #[cfg(unix)]
        {
            let link = dir.join("link.txt");
            std::os::unix::fs::symlink(&secret, &link).unwrap();
            assert!(!spill.is_session_file(Some("p/1"), &link));
        }
    }

    #[test]
    fn session_ids_cannot_leave_the_spill_folder() {
        let temp = tempfile::tempdir().unwrap();
        let spill = spill_in(temp.path(), 10);
        assert_eq!(spill.session_dir(Some("../../etc")), spill.root.join("etc"));
        assert_eq!(spill.session_dir(Some("/abs/1")), spill.root.join("abs/1"));
        assert_eq!(
            spill.session_dir(Some("..")),
            spill.root.join(NO_SESSION_DIR)
        );
        assert_eq!(spill.session_dir(None), spill.root.join(NO_SESSION_DIR));
    }

    #[test]
    fn deleting_a_session_removes_its_spill_files() {
        let temp = tempfile::tempdir().unwrap();
        let spill = spill_in(temp.path(), 10);
        let text = "0123456789abcdef";
        spill.spill_text(Some("p/1"), "execute_command", Some("a"), text);
        let kept = spill
            .spill_text(Some("q/1"), "execute_command", Some("b"), text)
            .and_then(|s| s.path)
            .unwrap();

        spill.remove_session("p/1");
        assert!(!spill.root.join("p").exists());
        assert!(kept.exists());
        assert!(spill.root.exists());
    }

    #[test]
    fn the_sweep_removes_expired_files_and_empty_folders() {
        let temp = tempfile::tempdir().unwrap();
        let mut spill = spill_in(temp.path(), 10);
        let text = "0123456789abcdef";
        let path = spill
            .spill_text(Some("p/1"), "execute_command", Some("a"), text)
            .and_then(|s| s.path)
            .unwrap();

        spill.sweep();
        assert!(path.exists(), "fresh files stay");

        spill.retention = Duration::ZERO;
        std::thread::sleep(Duration::from_millis(20));
        spill.sweep();
        assert!(!path.exists());
        assert!(!spill.root.join("p").exists());
        assert!(spill.root.exists());
    }
}
