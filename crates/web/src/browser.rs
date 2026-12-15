//! Browser launching with selectable profiles.
//!
//! The `web` crate historically launched a throwaway headless Chromium per
//! [`WebClient`](crate::WebClient). Browser *agency* — an agent that logs in
//! and acts across many steps — needs two more things:
//!
//! - a **persistent** profile, so an authenticated login survives between
//!   launches and can be reused ("act as me"), and
//! - a **headful** window, so a human can perform the login the model must
//!   never do itself.
//!
//! Both live behind one [`BrowserLaunchConfig`]; the ephemeral + headless
//! default preserves the old behavior.

use crate::profile_lock::ProfileClaim;
use anyhow::Result;
use chromiumoxide::handler::viewport::Viewport;
use chromiumoxide::{Browser, BrowserConfig};
use futures::StreamExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tempfile::TempDir;
use tokio::task::JoinHandle;

/// Where a browser stores cookies / localStorage / session data between
/// launches.
#[derive(Debug, Clone, Default)]
pub enum BrowserProfile {
    /// Throwaway profile in a fresh temp dir, deleted when the launch drops.
    /// The default: right for one-shot research and stateless testing.
    #[default]
    Ephemeral,
    /// A persistent, named user-data-dir. Cookies and logged-in sessions
    /// survive across launches, so an authenticated login can be reused.
    /// The directory is created if it does not exist.
    Persistent(PathBuf),
}

/// How to launch a browser: which profile, and headless vs. headful.
#[derive(Debug, Clone, Default)]
pub struct BrowserLaunchConfig {
    pub profile: BrowserProfile,
    /// Show a real window. Required for the human-in-the-loop login handoff;
    /// headless (the default) is right for autonomous operation.
    pub headful: bool,
}

impl BrowserLaunchConfig {
    /// Persistent, headless — autonomous operation on a reusable profile.
    pub fn persistent(dir: impl Into<PathBuf>) -> Self {
        Self {
            profile: BrowserProfile::Persistent(dir.into()),
            headful: false,
        }
    }

    /// Headful variant of this config (for a login handoff).
    pub fn headful(mut self) -> Self {
        self.headful = true;
        self
    }
}

/// Resolve a profile to the concrete user-data-dir Chromium should use.
///
/// Returns the directory path plus, for an ephemeral profile, the [`TempDir`]
/// guard that must be kept alive for the browser's lifetime (dropping it
/// deletes the profile). A persistent profile returns `None` and is created on
/// disk if missing.
pub(crate) fn resolve_user_data_dir(
    profile: &BrowserProfile,
) -> Result<(PathBuf, Option<TempDir>)> {
    match profile {
        BrowserProfile::Ephemeral => {
            let dir = tempfile::tempdir()?;
            Ok((dir.path().to_path_buf(), Some(dir)))
        }
        BrowserProfile::Persistent(path) => {
            std::fs::create_dir_all(path)?;
            Ok((path.clone(), None))
        }
    }
}

/// Viewport of a headless browser in CSS pixels: a common laptop size, so
/// pages lay out as for a desktop user (chromiumoxide defaults to 800×600).
/// The device scale factor stays 1, so screenshot pixels are CSS pixels.
pub const DEFAULT_VIEWPORT: (u32, u32) = (1280, 800);

/// How long a graceful [`LaunchedBrowser::close`] may take before the process
/// is killed.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a starting browser may take to announce its DevTools endpoint.
/// chromiumoxide's 20 s are too short for a cold first start on a busy
/// machine (a fresh CI runner starting several browsers at once missed it).
const LAUNCH_TIMEOUT: Duration = Duration::from_secs(60);

/// A launched browser plus the resources that must outlive it: the temp-dir
/// guard for an ephemeral profile, the claim on its profile and process, and
/// the background CDP handler task that drives the connection (aborted on
/// drop).
pub struct LaunchedBrowser {
    pub browser: Browser,
    _user_data_dir: Option<TempDir>,
    /// Released once the process is gone (or on drop), so the profile can be
    /// opened again.
    claim: Option<ProfileClaim>,
    handler: JoinHandle<()>,
    /// Set once the connection to the browser is gone: the browser exited
    /// or crashed.
    disconnected: Arc<AtomicBool>,
}

impl LaunchedBrowser {
    /// Launch a Chromium instance for the given config. A persistent profile
    /// already open elsewhere fails with a
    /// [`ProfileInUse`](crate::ProfileInUse) error.
    pub async fn launch(config: BrowserLaunchConfig) -> Result<Self> {
        let (data_dir, temp_guard) = resolve_user_data_dir(&config.profile)?;
        let mut claim = match &config.profile {
            BrowserProfile::Persistent(_) => ProfileClaim::persistent(&data_dir).await?,
            BrowserProfile::Ephemeral => ProfileClaim::default(),
        };

        let mut builder = BrowserConfig::builder()
            .user_data_dir(&data_dir)
            .launch_timeout(LAUNCH_TIMEOUT);
        if config.headful {
            // A window a human uses: let the page fill it instead of emulating
            // a fixed viewport inside it.
            builder = builder
                .with_head()
                .viewport(None)
                .window_size(DEFAULT_VIEWPORT.0, DEFAULT_VIEWPORT.1 + 100);
        } else {
            builder = builder.viewport(Viewport {
                width: DEFAULT_VIEWPORT.0,
                height: DEFAULT_VIEWPORT.1,
                device_scale_factor: Some(1.0),
                ..Viewport::default()
            });
        }
        let browser_config = builder.build().map_err(|e| anyhow::anyhow!("{e}"))?;

        let (mut browser, mut handler) = Browser::launch(browser_config).await?;
        if let Some(pid) = browser.get_mut_child().and_then(|child| child.inner.id()) {
            claim.launched(pid);
        }
        // Drain the handler stream to drive the CDP connection. We do not log
        // per-event errors: chromiumoxide already emits them via `tracing`
        // (unparseable frames are `debug` on `chromiumoxide::conn` plus one
        // `warn` on `chromiumoxide::handler`), and recent Chrome versions send
        // CDP events whose shape drifted from the bundled protocol
        // (`Network.requestWillBeSentExtraInfo` as of chromiumoxide 0.9 /
        // Chrome 152) — benign noise we must not duplicate to stderr.
        // The stream ends when the connection does.
        let disconnected = Arc::new(AtomicBool::new(false));
        let handler = tokio::spawn({
            let disconnected = disconnected.clone();
            async move {
                while handler.next().await.is_some() {}
                disconnected.store(true, Ordering::Relaxed);
            }
        });

        Ok(Self {
            browser,
            _user_data_dir: temp_guard,
            claim: Some(claim),
            handler,
            disconnected,
        })
    }

    /// Set once the connection to the browser is gone.
    pub(crate) fn disconnected(&self) -> Arc<AtomicBool> {
        self.disconnected.clone()
    }

    /// Close the browser gracefully and wait for the process to exit, so a
    /// persistent profile flushes its cookie store to disk. Chromium only
    /// persists cookies on a clean shutdown, and the flush happens as the
    /// process exits — hence the `wait` after `close`. Best-effort and
    /// bounded: a browser that does not exit in time is killed (losing that
    /// flush) rather than hanging the caller.
    pub async fn close(&mut self) {
        let graceful = async {
            let _ = self.browser.close().await;
            let _ = self.browser.wait().await;
        };
        if tokio::time::timeout(CLOSE_TIMEOUT, graceful).await.is_err() {
            let _ = self.browser.kill().await;
        }
        self.claim = None;
    }
}

impl Drop for LaunchedBrowser {
    fn drop(&mut self) {
        self.handler.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ephemeral_profile_yields_a_fresh_existing_dir_with_a_guard() {
        let (path_a, guard_a) = resolve_user_data_dir(&BrowserProfile::Ephemeral).unwrap();
        assert!(path_a.exists(), "temp profile dir should be created");
        assert!(
            guard_a.is_some(),
            "ephemeral profile must return a TempDir guard"
        );

        // A second ephemeral profile is a distinct directory.
        let (path_b, _guard_b) = resolve_user_data_dir(&BrowserProfile::Ephemeral).unwrap();
        assert_ne!(path_a, path_b, "each ephemeral profile is its own dir");

        // Dropping the guard removes the directory.
        drop(guard_a);
        assert!(!path_a.exists(), "dropping the guard deletes the profile");
    }

    #[test]
    fn persistent_profile_creates_and_reuses_the_named_dir() {
        let base = tempfile::tempdir().unwrap();
        let profile_dir = base.path().join("profiles").join("elster");
        let profile = BrowserProfile::Persistent(profile_dir.clone());

        let (path, guard) = resolve_user_data_dir(&profile).unwrap();
        assert_eq!(path, profile_dir);
        assert!(path.exists(), "persistent dir should be created if missing");
        assert!(guard.is_none(), "persistent profile has no temp guard");

        // Resolving again returns the same path (reuse, not a fresh dir).
        let (path_again, _) = resolve_user_data_dir(&profile).unwrap();
        assert_eq!(path, path_again);
    }
}
