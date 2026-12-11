use crate::repository::GitRepository;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// Upper bound on the size (in bytes) of a single side of a diff we will load
/// into memory and hand to the UI. Larger blobs are reported as `too_large`
/// and their text is omitted.
const MAX_DIFF_BYTES: usize = 1_500_000;

/// How a file changed relative to the comparison base.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChangeStatus {
    Added,
    Modified,
    Deleted,
    Renamed,
    Copied,
    TypeChanged,
    Untracked,
}

/// A single changed file in a review listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedFile {
    /// Repo-relative path of the file in its new/current location
    /// (forward-slash separated).
    pub path: String,
    /// For renames/copies, the original repo-relative path; otherwise `None`.
    pub orig_path: Option<String>,
    /// The kind of change.
    pub status: ChangeStatus,
    /// Opaque token that changes whenever either side of this file's diff may
    /// have changed (blob ids in branch mode; `HEAD` plus the working-tree
    /// file's mtime/size in working-tree mode). Lets consumers detect that a
    /// previously loaded diff is stale without re-diffing. `None` when the
    /// listing came from a source without fingerprints (e.g. an old cache).
    #[serde(default)]
    pub fingerprint: Option<String>,
}

/// Aggregate line-change counts for a review listing (à la `git diff --stat`).
///
/// Untracked files are not included — `git diff --numstat` only covers
/// tracked content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DiffStats {
    pub additions: usize,
    pub deletions: usize,
}

/// The two whole-file sides of a diff, ready to be fed to the UI's unified
/// diff renderer. Either side may be `None` (pure add or delete). When
/// `is_binary` or `too_large` is set, the text sides are omitted and the UI
/// should show a placeholder instead.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileDiffContent {
    /// The old (base) content, or `None` if the file was added.
    pub old_text: Option<String>,
    /// The new (current) content, or `None` if the file was deleted.
    pub new_text: Option<String>,
    /// True if either side is not valid UTF-8 (i.e. a binary blob).
    pub is_binary: bool,
    /// True if either side exceeds [`MAX_DIFF_BYTES`].
    pub too_large: bool,
}

/// One side of a diff, before decoding.
enum Side {
    /// The side does not exist (pure add or delete).
    Absent,
    /// The side exists but is larger than [`MAX_DIFF_BYTES`].
    TooLarge,
    /// The raw bytes of the side.
    Bytes(Vec<u8>),
}

impl Side {
    fn from_bytes(bytes: Vec<u8>) -> Self {
        if bytes.len() > MAX_DIFF_BYTES {
            Side::TooLarge
        } else {
            Side::Bytes(bytes)
        }
    }
}

impl GitRepository {
    /// List files that differ between the working tree (including staged
    /// changes and untracked files) and `HEAD`.
    pub async fn changed_files_working_tree(&self) -> Result<Vec<ChangedFile>> {
        let (head, files) = self
            .with_repo(|repo| {
                let head = repo
                    .head_id()
                    .map(|id| id.to_string())
                    .unwrap_or_else(|_| "unborn".to_owned());
                let files = if requires_git_status(repo)? {
                    None
                } else {
                    Some(working_tree_status(repo)?)
                };
                Ok((head, files))
            })
            .await?;
        let mut files = match files {
            Some(files) => files,
            None => {
                let out = self
                    .git
                    .run_bytes(
                        self.workdir(),
                        &[
                            "-c",
                            "core.quotepath=false",
                            "status",
                            "--porcelain=v1",
                            "-z",
                            "--untracked-files=all",
                        ],
                    )
                    .await?;
                parse_status_z(&out)
            }
        };

        for file in &mut files {
            // HEAD is the old side of every diff; file metadata cheaply tracks
            // edits made while a diff is open.
            let new_side = match tokio::fs::metadata(self.workdir().join(&file.path)).await {
                Ok(meta) => {
                    let mtime = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_nanos())
                        .unwrap_or(0);
                    format!("{mtime}:{}", meta.len())
                }
                Err(_) => "absent".to_owned(),
            };
            file.fingerprint = Some(format!("{head}:{new_side}"));
        }
        Ok(files)
    }

    /// List files that differ between `base` and `HEAD` using three-dot
    /// (merge-base) semantics, matching what a pull request would show.
    pub async fn changed_files_vs_base(&self, base: &str) -> Result<Vec<ChangedFile>> {
        let base = base.to_owned();
        self.with_repo(move |repo| {
            let (old_tree, new_tree) = comparison_trees(repo, &base)?;
            tree_diff(repo, &old_tree, &new_tree)
        })
        .await
    }

    /// Load both sides of the diff for `file` in working-tree mode:
    /// old = the `HEAD` version, new = the current working-tree file.
    pub async fn file_diff_working_tree(&self, file: &ChangedFile) -> Result<FileDiffContent> {
        let old = if matches!(file.status, ChangeStatus::Added | ChangeStatus::Untracked) {
            Side::Absent
        } else {
            let old_ref_path = file.orig_path.clone().unwrap_or_else(|| file.path.clone());
            self.with_repo(move |repo| {
                let head_tree = repo.find_tree(repo.head_tree_id_or_empty()?)?;
                blob_side_at_path(repo, &head_tree, &old_ref_path)
            })
            .await?
        };

        let new = if matches!(file.status, ChangeStatus::Deleted) {
            Side::Absent
        } else {
            self.read_workdir_file(&file.path).await?
        };
        Ok(build_diff_content(old, new))
    }

    /// Load both sides of the diff for `file` in branch-vs-base mode:
    /// old = the version at `merge-base(base, HEAD)`, new = the `HEAD` version.
    pub async fn file_diff_vs_base(
        &self,
        base: &str,
        file: &ChangedFile,
    ) -> Result<FileDiffContent> {
        let base = base.to_owned();
        let file = file.clone();
        self.with_repo(move |repo| {
            let (old_tree, new_tree) = comparison_trees(repo, &base)?;
            let old_ref_path = file.orig_path.as_deref().unwrap_or(&file.path);
            let old = if matches!(file.status, ChangeStatus::Added) {
                Side::Absent
            } else {
                blob_side_at_path(repo, &old_tree, old_ref_path)
                    .with_context(|| format!("reading {old_ref_path} from merge base"))?
            };
            let new = if matches!(file.status, ChangeStatus::Deleted) {
                Side::Absent
            } else {
                blob_side_at_path(repo, &new_tree, &file.path)
                    .with_context(|| format!("reading {} from HEAD", file.path))?
            };
            Ok(build_diff_content(old, new))
        })
        .await
    }

    /// Aggregate added/deleted line counts of the working tree (staged +
    /// unstaged) vs `HEAD`. Untracked files are not counted.
    ///
    /// `files` is the listing [`Self::changed_files_working_tree`] returned,
    /// so the status is not computed twice.
    pub async fn diff_stats_working_tree(&self, files: &[ChangedFile]) -> Result<DiffStats> {
        let files = files.to_vec();
        let workdir = self.workdir().to_path_buf();
        let stats = self
            .with_repo(move |repo| {
                if requires_git_status(repo)? {
                    return Ok(None);
                }
                let head_tree = repo.find_tree(repo.head_tree_id_or_empty()?)?;
                let mut resources = repo.diff_resource_cache(
                    gix::diff::blob::pipeline::Mode::ToGit,
                    gix::diff::blob::pipeline::WorktreeRoots {
                        old_root: None,
                        new_root: Some(workdir.clone()),
                    },
                )?;
                working_tree_stats(repo, &head_tree, &files, &mut resources, &workdir).map(Some)
            })
            .await?;
        if let Some(stats) = stats {
            return Ok(stats);
        }
        let out = self
            .git
            .run_bytes(self.workdir(), &["diff", "--numstat", "-M", "HEAD"])
            .await?;
        Ok(parse_numstat(&out))
    }

    /// Aggregate added/deleted line counts of `base...HEAD` (merge-base
    /// semantics, matching [`Self::changed_files_vs_base`]).
    pub async fn diff_stats_vs_base(&self, base: &str) -> Result<DiffStats> {
        let base = base.to_owned();
        self.with_repo(move |repo| {
            let (old_tree, new_tree) = comparison_trees(repo, &base)?;
            let mut resources = repo.diff_resource_cache_for_tree_diff()?;
            tree_diff_stats(repo, &old_tree, &new_tree, &mut resources)
        })
        .await
    }

    /// Candidate base refs for branch-vs-base comparison: local branches plus
    /// remote-tracking branches (excluding `*/HEAD`), sorted and de-duplicated.
    pub fn list_base_candidates(&self) -> Result<Vec<String>> {
        let repo = self.repo.to_thread_local();
        let mut out = Vec::new();

        for reference in repo.references()?.local_branches()? {
            let reference = reference.map_err(|e| anyhow::anyhow!("{e}"))?;
            let name = reference.name().shorten().to_string();
            if !name.is_empty() {
                out.push(name);
            }
        }

        for reference in repo.references()?.remote_branches()? {
            let reference = reference.map_err(|e| anyhow::anyhow!("{e}"))?;
            let name = reference.name().shorten().to_string();
            if name.is_empty() || name.ends_with("/HEAD") {
                continue;
            }
            out.push(name);
        }

        out.sort();
        out.dedup();
        Ok(out)
    }

    /// Run gix work on tokio's blocking pool: a status or tree diff reads
    /// many files and objects and would otherwise hold an async worker.
    async fn with_repo<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&gix::Repository) -> Result<T> + Send + 'static,
    {
        let shared = self.repo.clone();
        tokio::task::spawn_blocking(move || f(&shared.to_thread_local()))
            .await
            .context("git task panicked")?
    }

    /// Read a working-tree file as a diff `Side`, mapping a missing file to
    /// `Absent` and an oversized file to `TooLarge` (without reading it).
    async fn read_workdir_file(&self, rel_path: &str) -> Result<Side> {
        let full = self.workdir().join(rel_path);
        match tokio::fs::metadata(&full).await {
            Ok(meta) if meta.len() > MAX_DIFF_BYTES as u64 => Ok(Side::TooLarge),
            Ok(_) => match tokio::fs::read(&full).await {
                Ok(bytes) => Ok(Side::from_bytes(bytes)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Side::Absent),
                Err(e) => Err(e).with_context(|| format!("reading {}", full.display())),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Side::Absent),
            Err(e) => Err(e).with_context(|| format!("stat {}", full.display())),
        }
    }
}

/// `HEAD` vs index vs working tree with gix, staged and unstaged changes
/// merged into one entry per path.
fn working_tree_status(repo: &gix::Repository) -> Result<Vec<ChangedFile>> {
    let status = repo
        .status(gix::progress::Discard)?
        .untracked_files(gix::status::UntrackedFiles::Files)
        .tree_index_track_renames(gix::status::tree_index::TrackRenames::AsConfigured)
        .into_iter(None)?;
    let mut files = std::collections::BTreeMap::new();

    for item in status {
        match item? {
            gix::status::Item::TreeIndex(change) => {
                let file = changed_file_from_index_change(change);
                files.insert(file.path.clone(), file);
            }
            gix::status::Item::IndexWorktree(change) => match change {
                gix::status::index_worktree::Item::Modification {
                    rela_path, status, ..
                } => {
                    use gix::status::plumbing::index_as_worktree::{Change, EntryStatus};
                    let status = match status {
                        EntryStatus::Conflict { .. } => ChangeStatus::Modified,
                        EntryStatus::IntentToAdd => ChangeStatus::Added,
                        EntryStatus::Change(Change::Removed) => ChangeStatus::Deleted,
                        EntryStatus::Change(Change::Type { .. }) => ChangeStatus::TypeChanged,
                        EntryStatus::Change(
                            Change::Modification { .. } | Change::SubmoduleModification(_),
                        ) => ChangeStatus::Modified,
                        _ => continue,
                    };
                    let path = path_string(rela_path.as_ref());
                    merge_worktree_change(&mut files, path, status);
                }
                change @ gix::status::index_worktree::Item::DirectoryContents {
                    entry:
                        gix::dir::Entry {
                            status: gix::dir::entry::Status::Untracked,
                            ..
                        },
                    ..
                } => {
                    let path = path_string(change.rela_path().as_ref());
                    files.entry(path.clone()).or_insert_with(|| ChangedFile {
                        path,
                        orig_path: None,
                        status: ChangeStatus::Untracked,
                        fingerprint: None,
                    });
                }
                _ => {}
            },
        }
    }
    Ok(files.into_values().collect())
}

/// One staged change (`HEAD` vs index). No fingerprint: the working-tree
/// listing sets it for every file afterwards (`HEAD` plus file metadata).
fn changed_file_from_index_change(change: gix::diff::index::Change) -> ChangedFile {
    use gix::diff::index::Change;

    let (path, orig_path, status) = match change {
        Change::Addition { location, .. } => {
            (path_string(location.as_ref()), None, ChangeStatus::Added)
        }
        Change::Deletion { location, .. } => {
            (path_string(location.as_ref()), None, ChangeStatus::Deleted)
        }
        Change::Modification {
            location,
            previous_entry_mode,
            entry_mode,
            ..
        } => (
            path_string(location.as_ref()),
            None,
            if previous_entry_mode
                .to_tree_entry_mode()
                .map(|mode| mode.kind())
                == entry_mode.to_tree_entry_mode().map(|mode| mode.kind())
            {
                ChangeStatus::Modified
            } else {
                ChangeStatus::TypeChanged
            },
        ),
        Change::Rewrite {
            source_location,
            location,
            copy,
            ..
        } => (
            path_string(location.as_ref()),
            Some(path_string(source_location.as_ref())),
            if copy {
                ChangeStatus::Copied
            } else {
                ChangeStatus::Renamed
            },
        ),
    };
    ChangedFile {
        path,
        orig_path,
        status,
        fingerprint: None,
    }
}

fn merge_worktree_change(
    files: &mut std::collections::BTreeMap<String, ChangedFile>,
    path: String,
    status: ChangeStatus,
) {
    let remove = matches!(
        files.get(&path),
        Some(existing)
            if existing.status == ChangeStatus::Added && status == ChangeStatus::Deleted
    );
    if remove {
        files.remove(&path);
        return;
    }

    if let Some(existing) = files.get_mut(&path) {
        match existing.status {
            ChangeStatus::Added | ChangeStatus::Renamed | ChangeStatus::Copied => {}
            _ => match status {
                ChangeStatus::Deleted => {
                    existing.status = ChangeStatus::Deleted;
                    existing.orig_path = None;
                }
                ChangeStatus::TypeChanged => existing.status = ChangeStatus::TypeChanged,
                ChangeStatus::Modified => existing.status = ChangeStatus::Modified,
                ChangeStatus::Untracked => {}
                ChangeStatus::Added | ChangeStatus::Renamed | ChangeStatus::Copied => {
                    existing.status = status;
                }
            },
        }
    } else {
        files.insert(
            path.clone(),
            ChangedFile {
                path,
                orig_path: None,
                status,
                fingerprint: None,
            },
        );
    }
}

fn path_string(path: &[u8]) -> String {
    String::from_utf8_lossy(path).into_owned()
}

/// Use Git's status path for repository features gix cannot handle
/// efficiently or reliably.
fn requires_git_status(repo: &gix::Repository) -> Result<bool> {
    let config = repo.config_snapshot();
    let fs_monitor = config.boolean("core.fsmonitor").unwrap_or(false);
    let reftables = config
        .string("extensions.refstorage")
        .is_some_and(|value| value.as_slice() == b"reftable");
    Ok(fs_monitor || reftables || repo.index_or_empty()?.is_sparse())
}

fn parse_status_z(bytes: &[u8]) -> Vec<ChangedFile> {
    let mut files = Vec::new();
    let mut chunks = bytes.split(|&byte| byte == 0);
    while let Some(chunk) = chunks.next() {
        if chunk.len() < 4 {
            continue;
        }
        let status = classify_status(chunk[0] as char, chunk[1] as char);
        let path = path_string(&chunk[3..]);
        let orig_path = if matches!(status, ChangeStatus::Renamed | ChangeStatus::Copied) {
            chunks.next().map(path_string)
        } else {
            None
        };
        files.push(ChangedFile {
            path,
            orig_path,
            status,
            fingerprint: None,
        });
    }
    files
}

fn classify_status(x: char, y: char) -> ChangeStatus {
    if x == '?' || y == '?' {
        ChangeStatus::Untracked
    } else if x == 'R' || y == 'R' {
        ChangeStatus::Renamed
    } else if x == 'C' || y == 'C' {
        ChangeStatus::Copied
    } else if x == 'A' || y == 'A' {
        ChangeStatus::Added
    } else if x == 'D' || y == 'D' {
        ChangeStatus::Deleted
    } else if x == 'T' || y == 'T' {
        ChangeStatus::TypeChanged
    } else {
        ChangeStatus::Modified
    }
}

fn parse_numstat(bytes: &[u8]) -> DiffStats {
    let mut stats = DiffStats::default();
    for line in bytes.split(|&byte| byte == b'\n') {
        let mut fields = line.split(|&byte| byte == b'\t');
        let (Some(additions), Some(deletions)) = (fields.next(), fields.next()) else {
            continue;
        };
        let parse = |field: &[u8]| std::str::from_utf8(field).ok()?.parse::<usize>().ok();
        if let (Some(additions), Some(deletions)) = (parse(additions), parse(deletions)) {
            stats.additions += additions;
            stats.deletions += deletions;
        }
    }
    stats
}
fn comparison_trees<'repo>(
    repo: &'repo gix::Repository,
    base: &str,
) -> Result<(gix::Tree<'repo>, gix::Tree<'repo>)> {
    let base_spec = format!("{base}^{{commit}}");
    let base_commit = repo.rev_parse_single(base_spec.as_bytes())?;
    let head_commit = repo.rev_parse_single(b"HEAD^{commit}")?;
    let merge_base = repo
        .merge_base(base_commit, head_commit)?
        .with_context(|| format!("no merge base between {base} and HEAD"))?;
    let old_tree = repo.find_commit(merge_base)?.tree()?;
    let new_tree = repo.find_commit(head_commit)?.tree()?;
    Ok((old_tree, new_tree))
}

fn changes_between_trees(
    repo: &gix::Repository,
    old_tree: &gix::Tree<'_>,
    new_tree: &gix::Tree<'_>,
) -> Result<Vec<gix::object::tree::diff::ChangeDetached>> {
    let mut options = gix::diff::Options::default();
    options.track_rewrites(Some(gix::diff::Rewrites::default()));
    Ok(repo.diff_tree_to_tree(Some(old_tree), Some(new_tree), options)?)
}

fn tree_diff(
    repo: &gix::Repository,
    old_tree: &gix::Tree<'_>,
    new_tree: &gix::Tree<'_>,
) -> Result<Vec<ChangedFile>> {
    use gix::object::tree::diff::ChangeDetached;

    let null_id = gix::ObjectId::null(repo.object_hash());
    let changes = changes_between_trees(repo, old_tree, new_tree)?;
    let mut files = Vec::with_capacity(changes.len());
    for change in changes {
        // The tree diff also reports every directory on the way to a changed
        // file; `git diff` lists files only. A path that turned from a file
        // into a directory (or back) is, like in `git diff`, the file's
        // deletion (or addition) — the directory's files come as additions
        // (deletions) of their own.
        let (path, orig_path, status, old_id, new_id) = match change {
            ChangeDetached::Addition { entry_mode, .. }
            | ChangeDetached::Deletion { entry_mode, .. }
                if entry_mode.is_tree() =>
            {
                continue;
            }
            ChangeDetached::Modification {
                previous_entry_mode,
                entry_mode,
                ..
            } if previous_entry_mode.is_tree() && entry_mode.is_tree() => continue,
            ChangeDetached::Modification {
                location,
                previous_entry_mode,
                previous_id,
                entry_mode,
                id,
            } if previous_entry_mode.is_tree() || entry_mode.is_tree() => {
                if entry_mode.is_tree() {
                    (
                        path_string(location.as_ref()),
                        None,
                        ChangeStatus::Deleted,
                        previous_id,
                        null_id,
                    )
                } else {
                    (
                        path_string(location.as_ref()),
                        None,
                        ChangeStatus::Added,
                        null_id,
                        id,
                    )
                }
            }
            ChangeDetached::Addition { location, id, .. } => (
                path_string(location.as_ref()),
                None,
                ChangeStatus::Added,
                null_id,
                id,
            ),
            ChangeDetached::Deletion { location, id, .. } => (
                path_string(location.as_ref()),
                None,
                ChangeStatus::Deleted,
                id,
                null_id,
            ),
            ChangeDetached::Modification {
                location,
                previous_entry_mode,
                previous_id,
                entry_mode,
                id,
            } => (
                path_string(location.as_ref()),
                None,
                if previous_entry_mode.kind() == entry_mode.kind() {
                    ChangeStatus::Modified
                } else {
                    ChangeStatus::TypeChanged
                },
                previous_id,
                id,
            ),
            ChangeDetached::Rewrite {
                source_location,
                source_id,
                location,
                id,
                copy,
                ..
            } => (
                path_string(location.as_ref()),
                Some(path_string(source_location.as_ref())),
                if copy {
                    ChangeStatus::Copied
                } else {
                    ChangeStatus::Renamed
                },
                source_id,
                id,
            ),
        };
        files.push(ChangedFile {
            path,
            orig_path,
            status,
            fingerprint: Some(format!("{old_id}:{new_id}")),
        });
    }
    // The tree diff walks breadth-first; list files in path order like `git diff`.
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(files)
}

fn blob_side_at_path(repo: &gix::Repository, tree: &gix::Tree<'_>, path: &str) -> Result<Side> {
    let Some(entry) = tree.lookup_entry_by_path(std::path::Path::new(path))? else {
        return Ok(Side::Absent);
    };
    if entry.mode().is_commit() {
        return Ok(Side::from_bytes(entry.object_id().to_string().into_bytes()));
    }
    blob_side(repo, entry.object_id())
}

fn blob_side(repo: &gix::Repository, id: gix::ObjectId) -> Result<Side> {
    let header = repo.find_header(id)?;
    if header.size() > MAX_DIFF_BYTES as u64 {
        return Ok(Side::TooLarge);
    }
    let mut blob = repo.find_object(id)?.try_into_blob()?;
    Ok(Side::from_bytes(blob.take_data()))
}

fn working_tree_stats(
    repo: &gix::Repository,
    head_tree: &gix::Tree<'_>,
    files: &[ChangedFile],
    resources: &mut gix::diff::blob::Platform,
    workdir: &std::path::Path,
) -> Result<DiffStats> {
    use gix::object::tree::EntryKind;
    use gix::object::tree::diff::{Change as TreeChange, ChangeDetached};

    let null_id = gix::ObjectId::null(repo.object_hash());
    let mut total = DiffStats::default();
    for file in files {
        if file.status == ChangeStatus::Untracked {
            continue;
        }
        let old_path = file.orig_path.as_deref().unwrap_or(&file.path);
        let old_entry = head_tree.lookup_entry_by_path(std::path::Path::new(old_path))?;
        if old_entry
            .as_ref()
            .is_some_and(|entry| !entry.mode().is_blob_or_symlink())
        {
            continue;
        }
        let old_id = old_entry
            .as_ref()
            .map(|entry| entry.object_id())
            .unwrap_or(null_id);
        let old_mode = old_entry
            .as_ref()
            .map(|entry| entry.mode())
            .unwrap_or_else(|| EntryKind::Blob.into());
        let new_kind = std::fs::symlink_metadata(workdir.join(&file.path))
            .ok()
            .filter(|meta| meta.file_type().is_symlink())
            .map(|_| EntryKind::Link)
            .unwrap_or(old_mode.kind());
        let new_mode = new_kind.into();
        let change = if old_path == file.path {
            ChangeDetached::Modification {
                location: file.path.as_bytes().into(),
                previous_entry_mode: old_mode,
                previous_id: old_id,
                entry_mode: new_mode,
                id: null_id,
            }
        } else {
            ChangeDetached::Rewrite {
                source_location: old_path.as_bytes().into(),
                source_relation: None,
                source_entry_mode: old_mode,
                source_id: old_id,
                similarity: None,
                entry_mode: new_mode,
                id: null_id,
                location: file.path.as_bytes().into(),
                relation: None,
                copy: false,
            }
        };
        let change = TreeChange::from_change_ref(change.to_ref(), repo, repo);
        if let Some(counts) = change.diff(resources)?.line_counts()? {
            total.additions += counts.insertions as usize;
            total.deletions += counts.removals as usize;
        }
        resources.clear_resource_cache_keep_allocation();
    }
    Ok(total)
}

fn tree_diff_stats(
    repo: &gix::Repository,
    old_tree: &gix::Tree<'_>,
    new_tree: &gix::Tree<'_>,
    resources: &mut gix::diff::blob::Platform,
) -> Result<DiffStats> {
    use gix::object::tree::diff::{Change as TreeChange, ChangeDetached};

    let changes = changes_between_trees(repo, old_tree, new_tree)?;
    let mut total = DiffStats::default();
    for change in changes {
        let modes_are_diffable = match &change {
            ChangeDetached::Addition { entry_mode, .. }
            | ChangeDetached::Deletion { entry_mode, .. } => entry_mode.is_blob_or_symlink(),
            ChangeDetached::Modification {
                previous_entry_mode,
                entry_mode,
                ..
            } => previous_entry_mode.is_blob_or_symlink() && entry_mode.is_blob_or_symlink(),
            ChangeDetached::Rewrite {
                source_entry_mode,
                entry_mode,
                ..
            } => source_entry_mode.is_blob_or_symlink() && entry_mode.is_blob_or_symlink(),
        };
        if !modes_are_diffable {
            continue;
        }
        let change = TreeChange::from_change_ref(change.to_ref(), repo, repo);
        if let Some(counts) = change.diff(resources)?.line_counts()? {
            total.additions += counts.insertions as usize;
            total.deletions += counts.removals as usize;
        }
        resources.clear_resource_cache_keep_allocation();
    }
    Ok(total)
}

/// Decode both raw sides into a [`FileDiffContent`], flagging binary and
/// oversized content.
fn build_diff_content(old: Side, new: Side) -> FileDiffContent {
    let mut is_binary = false;
    let mut too_large = false;

    let mut decode = |side: Side| -> Option<String> {
        match side {
            Side::Absent => None,
            Side::TooLarge => {
                too_large = true;
                None
            }
            Side::Bytes(bytes) => match String::from_utf8(bytes) {
                Ok(text) => Some(text),
                Err(_) => {
                    is_binary = true;
                    None
                }
            },
        }
    };

    let old_text = decode(old);
    let new_text = decode(new);

    FileDiffContent {
        old_text,
        new_text,
        is_binary,
        too_large,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::init_repo_with_commit;
    use std::path::Path;
    use tempfile::TempDir;

    /// Run a git command synchronously for test setup (staging, committing).
    fn git(dir: &Path, args: &[&str]) {
        let status = process_env::std_command("git")
            .args(args)
            .current_dir(dir)
            .status()
            .unwrap_or_else(|e| panic!("git {args:?}: {e}"));
        assert!(status.success(), "git {args:?} failed");
    }

    fn write(dir: &Path, rel: &str, content: &[u8]) {
        let full = dir.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(full, content).unwrap();
    }

    fn find<'a>(files: &'a [ChangedFile], path: &str) -> &'a ChangedFile {
        files
            .iter()
            .find(|f| f.path == path)
            .unwrap_or_else(|| panic!("no changed file with path {path} in {files:?}"))
    }

    #[test]
    fn fallback_status_parser_handles_renames_and_untracked_paths() {
        let raw = b"R  new name.txt\0old name.txt\0?? untracked file.txt\0 M modified.txt\0";
        let files = parse_status_z(raw);
        assert_eq!(files.len(), 3);
        assert_eq!(files[0].status, ChangeStatus::Renamed);
        assert_eq!(files[0].path, "new name.txt");
        assert_eq!(files[0].orig_path.as_deref(), Some("old name.txt"));
        assert_eq!(files[1].status, ChangeStatus::Untracked);
        assert_eq!(files[1].path, "untracked file.txt");
        assert_eq!(files[2].status, ChangeStatus::Modified);
    }

    #[test]
    fn fallback_numstat_ignores_binary_files() {
        assert_eq!(
            parse_numstat(b"3\t1\tsrc/a.rs\n-\t-\tblob.bin\n10\t0\tnew.txt\n"),
            DiffStats {
                additions: 13,
                deletions: 1,
            }
        );
    }

    #[test]
    fn fsmonitor_config_selects_git_status_fallback() {
        let dir = TempDir::new().unwrap();
        init_repo_with_commit(dir.path());
        git(dir.path(), &["config", "core.fsmonitor", "true"]);

        let repo = GitRepository::open(dir.path()).unwrap();
        assert!(requires_git_status(&repo.repo.to_thread_local()).unwrap());
    }

    #[tokio::test]
    async fn working_tree_fingerprint_tracks_content_changes() {
        let dir = TempDir::new().unwrap();
        init_repo_with_commit(dir.path());

        write(dir.path(), "a.txt", b"a\n");
        write(dir.path(), "b.txt", b"b\n");
        write(dir.path(), "gone.txt", b"gone\n");
        git(dir.path(), &["add", "."]);
        git(dir.path(), &["commit", "-m", "seed"]);

        write(dir.path(), "a.txt", b"a changed\n");
        write(dir.path(), "b.txt", b"b changed\n");
        std::fs::remove_file(dir.path().join("gone.txt")).unwrap();

        let repo = GitRepository::open(dir.path()).unwrap();
        let first = repo.changed_files_working_tree().await.unwrap();
        let a1 = find(&first, "a.txt")
            .fingerprint
            .clone()
            .expect("fingerprint");
        let b1 = find(&first, "b.txt")
            .fingerprint
            .clone()
            .expect("fingerprint");
        assert!(find(&first, "gone.txt").fingerprint.is_some());

        // Only a.txt changes again (different size, so mtime granularity is
        // irrelevant): its fingerprint moves, b.txt's stays put.
        write(dir.path(), "a.txt", b"a changed once more\n");
        let second = repo.changed_files_working_tree().await.unwrap();
        assert_ne!(
            find(&second, "a.txt").fingerprint.as_deref(),
            Some(a1.as_str())
        );
        assert_eq!(
            find(&second, "b.txt").fingerprint.as_deref(),
            Some(b1.as_str())
        );

        // A new HEAD changes the old side of every diff: b.txt is untouched in
        // the working tree, yet its fingerprint must move.
        git(dir.path(), &["add", "a.txt"]);
        git(dir.path(), &["commit", "-m", "a only"]);
        let third = repo.changed_files_working_tree().await.unwrap();
        assert_ne!(
            find(&third, "b.txt").fingerprint.as_deref(),
            Some(b1.as_str())
        );
    }

    #[tokio::test]
    async fn diff_stats_working_tree_counts_lines() {
        let dir = TempDir::new().unwrap();
        init_repo_with_commit(dir.path());

        write(dir.path(), "a.txt", b"one\ntwo\nthree\n");
        git(dir.path(), &["add", "."]);
        git(dir.path(), &["commit", "-m", "seed"]);

        // The index and worktree both change relative to HEAD (+2, -1 total).
        write(dir.path(), "a.txt", b"one\nTWO\nthree\n");
        git(dir.path(), &["add", "a.txt"]);
        write(dir.path(), "a.txt", b"one\nTWO\nthree\nfour\n");

        let repo = GitRepository::open(dir.path()).unwrap();
        let files = repo.changed_files_working_tree().await.unwrap();
        let stats = repo.diff_stats_working_tree(&files).await.unwrap();
        assert_eq!(
            stats,
            DiffStats {
                additions: 2,
                deletions: 1
            }
        );
    }

    #[tokio::test]
    async fn working_tree_add_modify_delete_untracked() {
        let dir = TempDir::new().unwrap();
        init_repo_with_commit(dir.path());

        // Seed two tracked files and commit them.
        write(dir.path(), "keep.txt", b"one\ntwo\n");
        write(dir.path(), "gone.txt", b"delete me\n");
        git(dir.path(), &["add", "."]);
        git(dir.path(), &["commit", "-m", "seed"]);

        // Modify keep.txt, delete gone.txt, add an untracked new.txt.
        write(dir.path(), "keep.txt", b"one\nchanged\n");
        std::fs::remove_file(dir.path().join("gone.txt")).unwrap();
        write(dir.path(), "new.txt", b"brand new\n");

        let repo = GitRepository::open(dir.path()).unwrap();
        let files = repo.changed_files_working_tree().await.unwrap();

        assert_eq!(find(&files, "keep.txt").status, ChangeStatus::Modified);
        assert_eq!(find(&files, "gone.txt").status, ChangeStatus::Deleted);
        assert_eq!(find(&files, "new.txt").status, ChangeStatus::Untracked);

        // Modified: both sides present.
        let d = repo
            .file_diff_working_tree(find(&files, "keep.txt"))
            .await
            .unwrap();
        assert_eq!(d.old_text.as_deref(), Some("one\ntwo\n"));
        assert_eq!(d.new_text.as_deref(), Some("one\nchanged\n"));
        assert!(!d.is_binary && !d.too_large);

        // Deleted: no new side.
        let d = repo
            .file_diff_working_tree(find(&files, "gone.txt"))
            .await
            .unwrap();
        assert_eq!(d.old_text.as_deref(), Some("delete me\n"));
        assert_eq!(d.new_text, None);

        // Untracked: no old side.
        let d = repo
            .file_diff_working_tree(find(&files, "new.txt"))
            .await
            .unwrap();
        assert_eq!(d.old_text, None);
        assert_eq!(d.new_text.as_deref(), Some("brand new\n"));
    }

    #[tokio::test]
    async fn working_tree_rename() {
        let dir = TempDir::new().unwrap();
        init_repo_with_commit(dir.path());

        write(dir.path(), "original.txt", b"stable content\n");
        git(dir.path(), &["add", "."]);
        git(dir.path(), &["commit", "-m", "seed"]);

        // Stage a rename so git detects it as R.
        git(dir.path(), &["mv", "original.txt", "renamed.txt"]);

        let repo = GitRepository::open(dir.path()).unwrap();
        let files = repo.changed_files_working_tree().await.unwrap();

        let renamed = find(&files, "renamed.txt");
        assert_eq!(renamed.status, ChangeStatus::Renamed);
        assert_eq!(renamed.orig_path.as_deref(), Some("original.txt"));

        let d = repo.file_diff_working_tree(renamed).await.unwrap();
        assert_eq!(d.old_text.as_deref(), Some("stable content\n"));
        assert_eq!(d.new_text.as_deref(), Some("stable content\n"));
    }

    #[tokio::test]
    async fn working_tree_binary_and_too_large() {
        let dir = TempDir::new().unwrap();
        init_repo_with_commit(dir.path());

        // Binary file (invalid UTF-8 bytes).
        write(dir.path(), "blob.bin", &[0u8, 159, 146, 150, 255]);
        // Oversized text file.
        let big = vec![b'a'; MAX_DIFF_BYTES + 10];
        write(dir.path(), "big.txt", &big);

        let repo = GitRepository::open(dir.path()).unwrap();
        let files = repo.changed_files_working_tree().await.unwrap();

        let d = repo
            .file_diff_working_tree(find(&files, "blob.bin"))
            .await
            .unwrap();
        assert!(d.is_binary);
        assert_eq!(d.new_text, None);

        let d = repo
            .file_diff_working_tree(find(&files, "big.txt"))
            .await
            .unwrap();
        assert!(d.too_large);
        assert_eq!(d.new_text, None);
    }

    #[tokio::test]
    async fn branch_vs_base_three_dot() {
        let dir = TempDir::new().unwrap();
        init_repo_with_commit(dir.path());

        // Base commit on the default branch.
        write(dir.path(), "shared.txt", b"base line\n");
        write(dir.path(), "old_name.txt", b"stable rename content\n");
        git(dir.path(), &["add", "."]);
        git(dir.path(), &["commit", "-m", "base"]);
        let base_branch = {
            let repo = GitRepository::open(dir.path()).unwrap();
            repo.current_branch().unwrap()
        };

        // Diverge onto a feature branch: modify shared, add a file, and rename one.
        git(dir.path(), &["checkout", "-b", "feature"]);
        git(dir.path(), &["mv", "old_name.txt", "renamed_name.txt"]);
        git(dir.path(), &["config", "diff.renames", "false"]);
        write(dir.path(), "shared.txt", b"feature line\n");
        write(dir.path(), "feature_only.txt", b"new on feature\n");
        git(dir.path(), &["add", "."]);
        git(dir.path(), &["commit", "-m", "feature work"]);

        let repo = GitRepository::open(dir.path()).unwrap();
        let files = repo.changed_files_vs_base(&base_branch).await.unwrap();

        assert_eq!(find(&files, "shared.txt").status, ChangeStatus::Modified);
        assert_eq!(find(&files, "feature_only.txt").status, ChangeStatus::Added);

        let renamed = find(&files, "renamed_name.txt");
        assert_eq!(renamed.status, ChangeStatus::Renamed);
        assert_eq!(renamed.orig_path.as_deref(), Some("old_name.txt"));

        assert_eq!(
            repo.diff_stats_vs_base(&base_branch).await.unwrap(),
            DiffStats {
                additions: 2,
                deletions: 1,
            }
        );

        let d = repo
            .file_diff_vs_base(&base_branch, find(&files, "shared.txt"))
            .await
            .unwrap();
        assert_eq!(d.old_text.as_deref(), Some("base line\n"));
        assert_eq!(d.new_text.as_deref(), Some("feature line\n"));

        let d = repo.file_diff_vs_base(&base_branch, renamed).await.unwrap();
        assert_eq!(d.old_text.as_deref(), Some("stable rename content\n"));
        assert_eq!(d.new_text.as_deref(), Some("stable rename content\n"));

        let d = repo
            .file_diff_vs_base(&base_branch, find(&files, "feature_only.txt"))
            .await
            .unwrap();
        assert_eq!(d.old_text, None);
        assert_eq!(d.new_text.as_deref(), Some("new on feature\n"));

        // Fingerprints follow the blobs: another commit touching only
        // shared.txt moves its fingerprint and leaves feature_only.txt's alone.
        let shared1 = find(&files, "shared.txt").fingerprint.clone().unwrap();
        let only1 = find(&files, "feature_only.txt")
            .fingerprint
            .clone()
            .unwrap();
        write(dir.path(), "shared.txt", b"feature line 2\n");
        git(dir.path(), &["add", "."]);
        git(dir.path(), &["commit", "-m", "more feature work"]);
        let files = repo.changed_files_vs_base(&base_branch).await.unwrap();
        assert_ne!(
            find(&files, "shared.txt").fingerprint.as_deref(),
            Some(shared1.as_str())
        );
        assert_eq!(
            find(&files, "feature_only.txt").fingerprint.as_deref(),
            Some(only1.as_str())
        );
    }

    #[tokio::test]
    async fn branch_vs_base_lists_only_files_sorted_by_path() {
        let dir = TempDir::new().unwrap();
        init_repo_with_commit(dir.path());
        write(dir.path(), "src/deep/inner.txt", b"base\n");
        write(dir.path(), "z_top.txt", b"base\n");
        write(dir.path(), "kind", b"a file\n");
        git(dir.path(), &["add", "."]);
        git(dir.path(), &["commit", "-m", "base"]);
        let base_branch = {
            let repo = GitRepository::open(dir.path()).unwrap();
            repo.current_branch().unwrap()
        };

        git(dir.path(), &["checkout", "-b", "feature"]);
        // A file that becomes a directory.
        git(dir.path(), &["rm", "-q", "kind"]);
        write(dir.path(), "kind/child.txt", b"in a directory now\n");
        write(dir.path(), "src/deep/inner.txt", b"feature\n");
        write(dir.path(), "src/new.txt", b"new\n");
        write(dir.path(), "z_top.txt", b"feature\n");
        git(dir.path(), &["add", "."]);
        git(dir.path(), &["commit", "-m", "feature work"]);

        let repo = GitRepository::open(dir.path()).unwrap();
        let files = repo.changed_files_vs_base(&base_branch).await.unwrap();
        let paths: Vec<_> = files.iter().map(|f| f.path.as_str()).collect();
        // Like `git diff`: files only (no `src` or `src/deep` tree entries),
        // in path order.
        assert_eq!(
            paths,
            [
                "kind",
                "kind/child.txt",
                "src/deep/inner.txt",
                "src/new.txt",
                "z_top.txt"
            ]
        );
        assert_eq!(find(&files, "kind").status, ChangeStatus::Deleted);
        assert_eq!(find(&files, "kind/child.txt").status, ChangeStatus::Added);
        assert_eq!(
            repo.diff_stats_vs_base(&base_branch).await.unwrap(),
            DiffStats {
                additions: 4,
                deletions: 3,
            }
        );
    }

    #[tokio::test]
    async fn branch_vs_unrelated_base_reports_missing_merge_base() {
        let dir = TempDir::new().unwrap();
        let gix_repo = init_repo_with_commit(dir.path());
        let empty_tree = gix::ObjectId::empty_tree(gix_repo.object_hash());
        gix_repo
            .commit(
                "refs/heads/unrelated",
                "unrelated root",
                empty_tree,
                [] as [gix::ObjectId; 0],
            )
            .unwrap();

        let repo = GitRepository::open(dir.path()).unwrap();
        let err = repo.changed_files_vs_base("unrelated").await.unwrap_err();
        assert!(err.to_string().contains("no merge base"), "{err}");
        let err = repo.diff_stats_vs_base("unrelated").await.unwrap_err();
        assert!(err.to_string().contains("no merge base"), "{err}");
    }

    #[tokio::test]
    async fn upstream_diff_lists_only_unpushed_commits() {
        let dir = TempDir::new().unwrap();
        let remote = dir.path().join("remote.git");
        let local = dir.path().join("local");
        git(
            dir.path(),
            &["init", "-q", "--bare", remote.to_str().unwrap()],
        );
        std::fs::create_dir(&local).unwrap();
        init_repo_with_commit(&local);
        git(
            &local,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );

        git(&local, &["checkout", "-q", "-b", "feature/x"]);
        let repo = GitRepository::open(&local).unwrap();
        assert_eq!(repo.head_upstream(), None, "not pushed yet");

        write(&local, "pushed.txt", b"pushed\n");
        git(&local, &["add", "."]);
        git(&local, &["commit", "-q", "-m", "pushed"]);
        git(&local, &["push", "-q", "-u", "origin", "feature/x"]);
        write(&local, "local.txt", b"local\n");
        git(&local, &["add", "."]);
        git(&local, &["commit", "-q", "-m", "not pushed"]);

        let repo = GitRepository::open(&local).unwrap();
        let upstream = repo.head_upstream().unwrap();
        assert_eq!(upstream, "origin/feature/x");

        let files = repo.changed_files_vs_base(&upstream).await.unwrap();
        let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["local.txt"]);

        // The remote branch was deleted and pruned: no ref left to diff with.
        git(
            &local,
            &["update-ref", "-d", "refs/remotes/origin/feature/x"],
        );
        let repo = GitRepository::open(&local).unwrap();
        assert_eq!(repo.head_upstream(), None);
    }

    #[tokio::test]
    async fn base_candidates_include_branches() {
        let dir = TempDir::new().unwrap();
        init_repo_with_commit(dir.path());
        git(dir.path(), &["checkout", "-b", "extra-branch"]);

        let repo = GitRepository::open(dir.path()).unwrap();
        let candidates = repo.list_base_candidates().unwrap();
        assert!(candidates.iter().any(|c| c == "extra-branch"));
    }
}
