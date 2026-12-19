//! The browsers of one session, as a browser panel sees them.
//!
//! The session's agent keeps its browsers in one
//! [`web::BrowserSessionManager`]; each running sub-agent has its own (so
//! parallel sub-agents do not fight over the same tab) and registers it here
//! while it runs. [`SessionBrowsers`] lists them all, publishes their metadata
//! — never frames — on the session's [`EventStream`], and opens
//! [`BrowserView`]s for a panel.
//!
//! A sub-agent that keeps a transcript also gets a [`SessionBrowsers`] of its
//! own for the transcript's session, so a panel showing the transcript shows
//! the sub-agent's browsers as its agent's.

use crate::session::event_stream::EventStream;
use crate::ui::UiEvent;
use anyhow::{Result, anyhow};
use futures::FutureExt as _;
use futures::future::BoxFuture;
use std::sync::{Arc, Mutex, Weak};
use tokio::sync::{Notify, broadcast, mpsc};
use tokio::task::JoinHandle;
use web::{
    BrowserSession, BrowserSessionManager, LiveFrames, Point, Tab, TabInfo, UserInput, ViewGuard,
};

/// Which browser of a session: a profile of the agent's or of a sub-agent's.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BrowserKey {
    /// The tool id of the sub-agent that owns the browser; `None` for the
    /// session's own agent.
    pub sub_agent: Option<String>,
    pub profile: String,
}

/// One browser as listed for a panel.
#[derive(Debug, Clone, PartialEq)]
pub struct BrowserEntry {
    pub key: BrowserKey,
    /// Changes when the browser behind the key is closed and another one
    /// opened (whose tabs then have the same ids again).
    pub instance: u64,
    pub tabs: Vec<TabInfo>,
    /// The user has taken over; the agent's browser tools refuse to act.
    pub user_control: bool,
}

/// The browsers of one session.
pub struct SessionBrowsers {
    agent: Arc<BrowserSessionManager>,
    sub_agents: Mutex<Vec<SubAgentEntry>>,
    /// Rings when sub-agents come or go or a browser changes hands.
    changed: Arc<Notify>,
    publisher: Mutex<Option<Publisher>>,
}

/// A running sub-agent's browsers.
struct SubAgentEntry {
    tool_id: String,
    manager: Arc<BrowserSessionManager>,
    /// The sub-agent's browsers as its transcript's session sees them.
    transcript: Option<(String, Arc<SessionBrowsers>)>,
}

/// Where the listing is published.
struct Publisher {
    task: JoinHandle<()>,
    events: EventStream,
    session_id: String,
}

impl Default for SessionBrowsers {
    fn default() -> Self {
        Self::of(Arc::new(BrowserSessionManager::default()))
    }
}

impl Drop for SessionBrowsers {
    fn drop(&mut self) {
        // The browsers go with this; a panel still showing them learns so.
        if let Some(publisher) = self.publisher.lock().unwrap().take() {
            publisher.task.abort();
            publisher.events.publish_ui(
                &publisher.session_id,
                UiEvent::BrowsersChanged {
                    browsers: Vec::new(),
                },
            );
        }
    }
}

/// A sub-agent's browsers stay listed while this lives.
pub struct SubAgentBrowsers {
    browsers: Weak<SessionBrowsers>,
    tool_id: String,
}

impl Drop for SubAgentBrowsers {
    fn drop(&mut self) {
        if let Some(browsers) = self.browsers.upgrade() {
            browsers
                .sub_agents
                .lock()
                .unwrap()
                .retain(|entry| entry.tool_id != self.tool_id);
            browsers.changed.notify_one();
        }
    }
}

impl SessionBrowsers {
    /// The browsers of an agent whose browsers are kept in `agent`.
    fn of(agent: Arc<BrowserSessionManager>) -> Self {
        Self {
            agent,
            sub_agents: Mutex::default(),
            changed: Arc::new(Notify::new()),
            publisher: Mutex::default(),
        }
    }

    /// The browsers of the session's own agent.
    pub fn agent(&self) -> &Arc<BrowserSessionManager> {
        &self.agent
    }

    /// List the browsers of the sub-agent `tool_id` while the returned guard
    /// lives, also for its transcript's session `transcript` if it keeps one.
    pub fn register_sub_agent(
        self: &Arc<Self>,
        tool_id: impl Into<String>,
        manager: Arc<BrowserSessionManager>,
        transcript: Option<String>,
    ) -> SubAgentBrowsers {
        let tool_id = tool_id.into();
        let transcript = transcript.map(|id| (id, Arc::new(Self::of(manager.clone()))));
        self.sub_agents.lock().unwrap().push(SubAgentEntry {
            tool_id: tool_id.clone(),
            manager,
            transcript,
        });
        self.changed.notify_one();
        SubAgentBrowsers {
            browsers: Arc::downgrade(self),
            tool_id,
        }
    }

    /// The browsers of the running sub-agent whose transcript is the session
    /// `session_id`.
    pub fn transcript(&self, session_id: &str) -> Option<Arc<SessionBrowsers>> {
        self.sub_agents
            .lock()
            .unwrap()
            .iter()
            .find_map(|entry| match &entry.transcript {
                Some((id, browsers)) if id == session_id => Some(browsers.clone()),
                _ => None,
            })
    }

    /// Every manager with the sub-agent that owns it.
    fn managers(&self) -> Vec<(Option<String>, Arc<BrowserSessionManager>)> {
        std::iter::once((None, self.agent.clone()))
            .chain(
                self.sub_agents
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|entry| (Some(entry.tool_id.clone()), entry.manager.clone())),
            )
            .collect()
    }

    /// Every browser with its key, the agent's first, each owner's sorted by
    /// profile.
    fn sessions(&self) -> Vec<(BrowserKey, Arc<BrowserSession>)> {
        let mut out = Vec::new();
        for (sub_agent, manager) in self.managers() {
            let mut sessions = manager.sessions();
            sessions.sort_by(|a, b| a.0.cmp(&b.0));
            out.extend(sessions.into_iter().map(|(profile, session)| {
                (
                    BrowserKey {
                        sub_agent: sub_agent.clone(),
                        profile,
                    },
                    session,
                )
            }));
        }
        out
    }

    fn entry(key: BrowserKey, session: &BrowserSession) -> BrowserEntry {
        BrowserEntry {
            key,
            instance: session.instance(),
            tabs: session.watch_tabs().borrow().clone(),
            user_control: session.user_in_control(),
        }
    }

    /// The browsers as they are now.
    pub fn listing(&self) -> Vec<BrowserEntry> {
        self.sessions()
            .into_iter()
            .map(|(key, session)| Self::entry(key, &session))
            .collect()
    }

    fn find(&self, key: &BrowserKey) -> Result<(Arc<BrowserSessionManager>, Arc<BrowserSession>)> {
        let manager = self
            .managers()
            .into_iter()
            .find(|(sub_agent, _)| *sub_agent == key.sub_agent)
            .map(|(_, manager)| manager);
        manager
            .and_then(|manager| {
                let session = manager
                    .sessions()
                    .into_iter()
                    .find(|(profile, _)| *profile == key.profile)?
                    .1;
                Some((manager, session))
            })
            .ok_or_else(|| anyhow!("no browser for profile '{}'", key.profile))
    }

    /// Publish the listing on `events` from now on, whenever it changes.
    /// Starts at most one publisher per session; needs a tokio runtime.
    pub fn publish_to(self: &Arc<Self>, events: EventStream, session_id: String) {
        let mut publisher = self.publisher.lock().unwrap();
        if publisher.is_none() {
            *publisher = Some(Publisher {
                task: tokio::spawn(publish_changes(
                    Arc::downgrade(self),
                    self.changed.clone(),
                    events.clone(),
                    session_id.clone(),
                )),
                events,
                session_id,
            });
        }
    }

    /// Hand the browser `key` to the user (`true`) or back to the agent.
    /// Returns the notice that tells the agent, when control changed hands.
    pub fn set_user_control(&self, key: &BrowserKey, user: bool) -> Result<Option<String>> {
        use crate::session::monitor::{browser_handed_back_message, browser_taken_over_message};
        let session = self.find(key)?.1;
        let changed = session.set_user_control(user);
        self.changed.notify_one();
        if !changed {
            return Ok(None);
        }
        let notice = if user {
            browser_taken_over_message(&key.profile)
        } else {
            let tabs = session.watch_tabs().borrow().clone();
            let active = tabs.iter().find(|tab| tab.active);
            browser_handed_back_message(
                &key.profile,
                active.map(|tab| (tab.id.as_str(), tab.url.as_str(), tab.title.as_str())),
            )
        };
        Ok(Some(notice))
    }

    /// Watch tab `tab_id` (the active tab if `None`) of browser `key`, frames
    /// at most `max_size` large. The browser stays open while the view lives.
    /// Needs a tokio runtime.
    pub fn view(
        &self,
        key: &BrowserKey,
        tab_id: Option<&str>,
        max_size: (u32, u32),
    ) -> Result<BrowserView> {
        let (manager, session) = self.find(key)?;
        let guard = manager
            .view(&key.profile)
            .ok_or_else(|| anyhow!("the browser for '{}' closed", key.profile))?;
        let tab = session.tab(tab_id)?;
        Ok(BrowserView {
            key: key.clone(),
            tab_id: tab.id().to_string(),
            frames: tab.live_frames(max_size),
            presses: tab.watch_agent_presses(),
            input: ViewInput::spawn(session, tab, guard),
        })
    }
}

/// Publish the listing whenever it changes, until the browsers are gone.
async fn publish_changes(
    browsers: Weak<SessionBrowsers>,
    changed: Arc<Notify>,
    events: EventStream,
    session_id: String,
) {
    let mut last: Option<Vec<BrowserEntry>> = None;
    loop {
        let Some(this) = browsers.upgrade() else {
            return;
        };
        // Subscribe before reading, so no change slips between the two. (A
        // ring before the wait starts is kept as a permit.)
        let changed = changed.clone();
        let mut waits: Vec<BoxFuture<'static, ()>> =
            vec![async move { changed.notified().await }.boxed()];
        for (_, manager) in this.managers() {
            let mut changes = manager.watch_changes();
            waits.push(async move { changes.changed().await.unwrap_or(()) }.boxed());
        }
        let sessions = this.sessions();
        drop(this);
        for (_, session) in &sessions {
            let mut tabs = session.watch_tabs();
            waits.push(
                async move {
                    if tabs.changed().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                }
                .boxed(),
            );
        }
        let listing: Vec<BrowserEntry> = sessions
            .into_iter()
            .map(|(key, session)| SessionBrowsers::entry(key, &session))
            .collect();
        if last.as_ref() != Some(&listing) {
            events.publish_ui(
                &session_id,
                UiEvent::BrowsersChanged {
                    browsers: listing.clone(),
                },
            );
            last = Some(listing);
        }
        futures::future::select_all(waits).await;
    }
}

/// A panel's view of one tab: its frames, where the agent clicks, and (while
/// the user has control) a way to act on it. Keeps the browser open.
pub struct BrowserView {
    pub key: BrowserKey,
    pub tab_id: String,
    /// The newest frame of the tab.
    pub frames: LiveFrames,
    /// Where the agent presses the mouse, in CSS pixels.
    pub presses: broadcast::Receiver<Point>,
    pub input: ViewInput,
}

/// Acts on a viewed tab for the user. Clones share one queue, so events
/// arrive in the order they were sent; input while the agent has control is
/// dropped. The browser stays open while a clone lives.
#[derive(Clone)]
pub struct ViewInput {
    queue: mpsc::UnboundedSender<UserInput>,
    tab: Arc<Tab>,
    runtime: tokio::runtime::Handle,
    _guard: Arc<ViewGuard>,
}

impl ViewInput {
    /// Start forwarding to `tab`. Needs a tokio runtime.
    fn spawn(session: Arc<BrowserSession>, tab: Arc<Tab>, guard: ViewGuard) -> Self {
        let (queue, mut events) = mpsc::unbounded_channel();
        let runtime = tokio::runtime::Handle::current();
        runtime.spawn({
            let tab = tab.clone();
            async move {
                while let Some(input) = events.recv().await {
                    if !session.user_in_control() {
                        continue;
                    }
                    if let Err(e) = tab.user_input(input).await {
                        tracing::debug!("browser panel input failed: {e:#}");
                    }
                }
            }
        });
        Self {
            queue,
            tab,
            runtime,
            _guard: Arc::new(guard),
        }
    }

    /// Forward one event (dropped unless the user has control).
    pub fn send(&self, input: UserInput) {
        let _ = self.queue.send(input);
    }

    /// The text selected on the page, in a text field or the document.
    pub async fn selected_text(&self) -> Result<String> {
        let tab = self.tab.clone();
        self.runtime
            .spawn(async move { tab.javascript(SELECTED_TEXT_JS).await })
            .await?
    }
}

/// The selection inside a focused text field, else the document's.
const SELECTED_TEXT_JS: &str = "(() => { const el = document.activeElement; \
    if (el && typeof el.selectionStart === 'number' && el.value !== undefined) \
      return el.value.slice(el.selectionStart, el.selectionEnd); \
    return String(getSelection()); })()";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::event_stream::EventPayload;
    use std::time::Duration;
    use web::BrowserLaunchConfig;

    async fn open(manager: &BrowserSessionManager, profile: &str) -> Arc<BrowserSession> {
        let session = Arc::new(
            BrowserSession::open(BrowserLaunchConfig::default(), profile)
                .await
                .unwrap(),
        );
        manager.register(session.clone(), profile);
        session
    }

    fn agent_key(profile: &str) -> BrowserKey {
        BrowserKey {
            sub_agent: None,
            profile: profile.into(),
        }
    }

    /// The listing covers the agent's browsers and those of running
    /// sub-agents; a sub-agent's leave with it.
    #[tokio::test]
    async fn sub_agent_browsers_are_listed_while_they_run() {
        let browsers = Arc::new(SessionBrowsers::default());
        open(browsers.agent(), "default").await;
        let sub_manager = Arc::new(BrowserSessionManager::default());
        open(&sub_manager, "default").await;
        let registration = browsers.register_sub_agent("tool-7", sub_manager.clone(), None);

        let keys: Vec<BrowserKey> = browsers.listing().into_iter().map(|e| e.key).collect();
        assert_eq!(
            keys,
            [
                agent_key("default"),
                BrowserKey {
                    sub_agent: Some("tool-7".into()),
                    profile: "default".into()
                }
            ]
        );
        drop(registration);
        assert_eq!(browsers.listing().len(), 1);

        browsers.agent().close_all().await;
        sub_manager.close_all().await;
    }

    /// A sub-agent's transcript sees the sub-agent's browsers as its agent's,
    /// while the sub-agent runs.
    #[test]
    fn a_transcript_sees_its_sub_agents_browsers() {
        let browsers = Arc::new(SessionBrowsers::default());
        let sub_manager = Arc::new(BrowserSessionManager::default());
        let registration = browsers.register_sub_agent(
            "tool-7",
            sub_manager.clone(),
            Some("s/sub-agents/1".into()),
        );

        assert!(browsers.transcript("s/sub-agents/2").is_none());
        let transcript = browsers.transcript("s/sub-agents/1").expect("listed");
        assert!(Arc::ptr_eq(transcript.agent(), &sub_manager));
        drop(transcript);

        drop(registration);
        assert!(browsers.transcript("s/sub-agents/1").is_none());
    }

    /// Metadata reaches the event stream: a browser opening, a navigation,
    /// the user taking over.
    #[tokio::test]
    async fn changes_are_published_on_the_stream() {
        let events = EventStream::new();
        let mut subscription = events.subscribe();
        let browsers = Arc::new(SessionBrowsers::default());
        browsers.publish_to(events.clone(), "s1".into());
        let mut next = async || loop {
            let event = tokio::time::timeout(Duration::from_secs(10), subscription.recv())
                .await
                .expect("an event")
                .unwrap();
            assert_eq!(event.session_id.as_deref(), Some("s1"));
            if let EventPayload::Ui(UiEvent::BrowsersChanged { browsers }) = event.payload {
                return browsers;
            }
        };
        assert!(next().await.is_empty(), "the listing as publishing starts");

        let session = open(browsers.agent(), "default").await;
        let mut listing = next().await;
        while listing.first().is_none_or(|e| e.tabs.is_empty()) {
            listing = next().await;
        }
        assert_eq!(listing[0].key, agent_key("default"));

        session
            .active_tab()
            .unwrap()
            .navigate("data:text/html,<title>Hello</title>hi")
            .await
            .unwrap();
        while !next().await[0].tabs[0].title.contains("Hello") {}

        let notice = browsers
            .set_user_control(&agent_key("default"), true)
            .unwrap()
            .expect("a notice when control changes hands");
        assert!(
            notice.starts_with("[browser taken over] default"),
            "{notice}"
        );
        while !next().await[0].user_control {}
        assert_eq!(
            browsers
                .set_user_control(&agent_key("default"), true)
                .unwrap(),
            None,
            "no notice when nothing changed"
        );
        let notice = browsers
            .set_user_control(&agent_key("default"), false)
            .unwrap()
            .unwrap();
        assert!(
            notice.starts_with("[browser handed back] default") && notice.contains("Hello"),
            "the notice says what the tab shows: {notice}"
        );

        browsers.agent().close_all().await;
        while !next().await.is_empty() {}
    }

    /// A view shows the tab and keeps a throwaway browser open past the turn.
    #[tokio::test]
    async fn a_view_shows_the_tab_and_keeps_the_browser() {
        let browsers = Arc::new(SessionBrowsers::default());
        open(browsers.agent(), "default").await;
        assert!(
            browsers
                .view(&agent_key("other"), None, (640, 400))
                .is_err()
        );

        let mut view = browsers
            .view(&agent_key("default"), None, (640, 400))
            .unwrap();
        assert_eq!(view.tab_id, "t1");
        tokio::time::timeout(Duration::from_secs(5), view.frames.next())
            .await
            .unwrap()
            .expect("a frame");
        browsers.agent().close_ephemeral().await;
        assert_eq!(browsers.listing().len(), 1, "kept while viewed");
        drop(view);
        let closed = async {
            while !browsers.listing().is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), closed)
            .await
            .expect("closed once the view is gone");
    }

    /// Input from the panel reaches the page only while the user has
    /// control, in order; the selection can be read for copying.
    #[tokio::test]
    async fn input_reaches_the_page_while_the_user_has_control() {
        let browsers = Arc::new(SessionBrowsers::default());
        let session = open(browsers.agent(), "default").await;
        let tab = session.active_tab().unwrap();
        tab.navigate("data:text/html,<input id=f autofocus>")
            .await
            .unwrap();
        let view = browsers
            .view(&agent_key("default"), None, (640, 400))
            .unwrap();
        let typed = || async {
            tab.javascript("document.getElementById('f').value")
                .await
                .unwrap()
        };
        tab.javascript("document.getElementById('f').focus(); 0")
            .await
            .unwrap();

        view.input
            .send(web::UserInput::InsertText("agent's".into()));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(typed().await, "", "ignored while the agent has control");

        browsers
            .set_user_control(&agent_key("default"), true)
            .unwrap();
        let input = view.input.clone();
        for text in ["he", "llo"] {
            input.send(web::UserInput::InsertText(text.into()));
        }
        let arrived = async {
            while typed().await != "hello" {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), arrived)
            .await
            .expect("typed in order");

        tab.javascript("document.getElementById('f').select(); 0")
            .await
            .unwrap();
        assert_eq!(view.input.selected_text().await.unwrap(), "hello");
        browsers.agent().close_all().await;
    }

    /// A browser closed and opened again under the same profile is another
    /// instance, so a panel watching the old one notices.
    #[tokio::test]
    async fn a_reopened_browser_is_another_instance() {
        let browsers = Arc::new(SessionBrowsers::default());
        let listed = async |session: Arc<BrowserSession>| {
            let mut tabs = session.watch_tabs();
            tabs.wait_for(|tabs| !tabs.is_empty()).await.unwrap();
            browsers.listing().remove(0)
        };
        let first = listed(open(browsers.agent(), "default").await).await;
        browsers.agent().close_all().await;
        let second = listed(open(browsers.agent(), "default").await).await;
        assert_eq!(first.key, second.key);
        assert_eq!(first.tabs[0].id, second.tabs[0].id);
        assert_ne!(first.instance, second.instance);
        browsers.agent().close_all().await;
    }
}
