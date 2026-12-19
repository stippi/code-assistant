//! A session's browsers through the service, for a browser panel (see
//! [`crate::session::browsers`]).

use super::*;
use crate::session::browsers::{BrowserEntry, BrowserKey, BrowserView, SessionBrowsers};

impl SessionService {
    /// The session's browsers now; from then on every change is published
    /// as [`UiEvent::BrowsersChanged`]. An unloaded session has none.
    pub async fn watch_browsers(&self, session_id: String) -> Result<Vec<BrowserEntry>> {
        self.call_io(move |ctx| async move {
            let Some(browsers) = session_browsers(&ctx, &session_id).await else {
                return Ok(Vec::new());
            };
            browsers.publish_to(ctx.events.clone(), session_id);
            Ok(browsers.listing())
        })
        .await
    }

    /// Watch tab `tab_id` (the active tab if `None`) of a session's browser,
    /// frames at most `max_size` large. The browser stays open while the
    /// view lives.
    pub async fn browser_view(
        &self,
        session_id: String,
        key: BrowserKey,
        tab_id: Option<String>,
        max_size: (u32, u32),
    ) -> Result<BrowserView> {
        self.call_io(move |ctx| async move {
            session_browsers(&ctx, &session_id)
                .await
                .ok_or_else(|| anyhow!("Session {session_id} not loaded"))?
                .view(&key, tab_id.as_deref(), max_size)
        })
        .await
    }

    /// Hand a browser to the user (`true`) or back to the agent. While the
    /// user has it, the agent's browser tools refuse to act on it.
    ///
    /// The session's agent is told when control changes hands, as a
    /// notification (see [`crate::session::monitor`]): taking control
    /// reaches a running agent at its next step (an idle one learns of it
    /// when a browser tool refuses); handing back also starts a turn when
    /// the session is idle, so an agent waiting for the user goes on. A
    /// sub-agent's browser sends nothing; its next browser call says that
    /// the user had it.
    pub async fn set_browser_control(
        &self,
        session_id: String,
        key: BrowserKey,
        user: bool,
    ) -> Result<()> {
        let notice = self
            .call_control({
                let session_id = session_id.clone();
                let key = key.clone();
                move |ctx| async move {
                    session_browsers(&ctx, &session_id)
                        .await
                        .ok_or_else(|| anyhow!("Session {session_id} not loaded"))?
                        .set_user_control(&key, user)
                }
            })
            .await?;
        let Some(notice) = notice else {
            return Ok(());
        };
        let own_agent = key.sub_agent.is_none()
            && crate::persistence::layout::sub_agent_parent(&session_id).is_none();
        if !own_agent {
            return Ok(());
        }
        self.tell_agent_browser_control(session_id, key.profile, user, notice)
            .await
    }

    /// Give the session's agent the `notice` that control of its browser
    /// `profile` changed hands (to the user if `user`). The last change
    /// wins: a notice of the opposite change that still waits in the queue
    /// is dropped, in the session's lane and under the queue's lock, so it
    /// is either already read or never. A "taken over" the agent never read
    /// leaves the "handed back", which says that the page may have changed.
    async fn tell_agent_browser_control(
        &self,
        session_id: String,
        profile: String,
        user: bool,
        notice: String,
    ) -> Result<()> {
        use crate::session::monitor::{NotificationKind, is_browser_notice};
        let stale = if user {
            NotificationKind::BrowserHandedBack
        } else {
            NotificationKind::BrowserTakenOver
        };
        self.call_session(session_id.clone(), move |ctx| async move {
            {
                let manager = ctx.manager.lock().await;
                if manager.get_session(&session_id).is_none() {
                    return Ok(());
                }
                manager.withdraw_notifications(&session_id, |message| {
                    is_browser_notice(message, stale, &profile)
                })?;
                if user {
                    manager.queue_notification_while_running(&session_id, &notice)?;
                    return Ok(());
                }
            }
            send_or_queue_notification_impl(&ctx, &session_id, &notice).await?;
            Ok(())
        })
        .await
    }
}

/// The browsers of the session `session_id`; for a running sub-agent's
/// transcript, the sub-agent's.
async fn session_browsers(ctx: &ServiceCtx, session_id: &str) -> Option<Arc<SessionBrowsers>> {
    let manager = ctx.manager.lock().await;
    let sub_agent = crate::persistence::layout::sub_agent_parent(session_id)
        .and_then(|(parent, _)| manager.get_session(parent))
        .and_then(|parent| parent.browsers.transcript(session_id));
    sub_agent.or_else(|| {
        manager
            .get_session(session_id)
            .map(|instance| instance.browsers.clone())
    })
}

#[cfg(test)]
mod tests {
    use super::super::tests::test_service_with_llm;
    use super::*;
    use crate::mocks::{MockLLMProvider, PendingLLMProvider, create_test_response_text};
    use crate::session::monitor::{
        browser_handed_back_message, browser_taken_over_message, job_exited_message,
    };

    /// A factory whose first run never gets an answer (`stuck` tells when
    /// it asked); later runs get `answers`.
    fn stuck_then(stuck: &PendingLLMProvider, answers: MockLLMProvider) -> LlmClientFactory {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let stuck = stuck.clone();
        Arc::new(move |_| {
            if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                Ok(Box::new(stuck.clone()))
            } else {
                Ok(Box::new(answers.clone()))
            }
        })
    }

    async fn until_idle(service: &SessionService, id: &str) {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while service.is_session_busy(id.to_string()).await.unwrap() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the session did not go idle");
    }

    /// The texts of the queued notifications.
    async fn queued(manager: &Arc<Mutex<SessionManager>>, id: &str) -> Vec<String> {
        let manager = manager.lock().await;
        let instance = manager.get_session(id).unwrap();
        let pending = instance.pending_notifications.lock().unwrap();
        pending
            .iter()
            .flatten()
            .filter_map(|block| match block {
                llm::ContentBlock::Text { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn handing_back_drops_a_taken_over_notice_a_stopped_run_left() {
        let tmp = tempfile::tempdir().unwrap();
        let stuck = PendingLLMProvider::default();
        let answers = MockLLMProvider::new(vec![Ok(create_test_response_text("going on"))]);
        let (service, manager) =
            test_service_with_llm(tmp.path(), stuck_then(&stuck, answers.clone()));
        let id = service.create_session(None, None).await.unwrap();
        service
            .send_user_message(id.clone(), "Log in for me".into(), vec![], None)
            .await
            .unwrap();
        stuck.entered.notified().await;

        let taken = browser_taken_over_message("default");
        service
            .tell_agent_browser_control(id.clone(), "default".into(), true, taken.clone())
            .await
            .unwrap();
        service.request_stop(id.clone()).await.unwrap();
        until_idle(&service, &id).await;
        assert_eq!(queued(&manager, &id).await, [taken], "a stop leaves it");

        let back = browser_handed_back_message("default", None);
        service
            .tell_agent_browser_control(id.clone(), "default".into(), false, back)
            .await
            .unwrap();
        until_idle(&service, &id).await;

        let requests = answers.get_requests();
        let request = format!("{:?}", requests.last().unwrap().messages);
        assert!(
            request.contains("[browser handed back] default"),
            "{request}"
        );
        assert!(!request.contains("[browser taken over]"), "{request}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_last_change_of_hands_wins_among_queued_notices() {
        let tmp = tempfile::tempdir().unwrap();
        let stuck = PendingLLMProvider::default();
        let (service, manager) = test_service_with_llm(tmp.path(), stuck.clone().into_factory());
        let id = service.create_session(None, None).await.unwrap();
        service
            .send_user_message(id.clone(), "Log in for me".into(), vec![], None)
            .await
            .unwrap();
        stuck.entered.notified().await;
        let job = job_exited_message(1, "make", Some(0));
        service
            .inject_notification(id.clone(), job.clone())
            .await
            .unwrap();
        let other = browser_taken_over_message("other");
        service
            .tell_agent_browser_control(id.clone(), "other".into(), true, other.clone())
            .await
            .unwrap();

        let taken = browser_taken_over_message("default");
        let back = browser_handed_back_message("default", None);
        service
            .tell_agent_browser_control(id.clone(), "default".into(), true, taken.clone())
            .await
            .unwrap();
        service
            .tell_agent_browser_control(id.clone(), "default".into(), false, back.clone())
            .await
            .unwrap();
        // Never read, the "taken over" notice goes; the agent still reads
        // that the page may have changed.
        assert_eq!(
            queued(&manager, &id).await,
            [job.clone(), other.clone(), back.clone()]
        );
        assert!(back.contains("The page may have changed"));

        service
            .tell_agent_browser_control(id.clone(), "default".into(), true, taken.clone())
            .await
            .unwrap();
        assert_eq!(queued(&manager, &id).await, [job, other, taken]);

        service.terminate_agent(id).await.unwrap();
    }
}
