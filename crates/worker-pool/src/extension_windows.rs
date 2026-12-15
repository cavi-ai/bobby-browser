//! Windows an installed extension opens for approval (connect, sign, add a
//! network, send) on a browser several sessions share. Such a window has no
//! opener, so it belongs to the one session that was running a page command
//! when it opened. When that is unclear the window stays hidden from every session.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use chromiumoxide::cdp::browser_protocol::target::TargetId;
use types::{CommandError, ErrorCode, ErrorLayer, SessionId};

/// How long after a session's command ends a window it caused may still open.
const ATTRIBUTION_GRACE: Duration = Duration::from_secs(5);

const EXTENSION_SCHEME: &str = "chrome-extension://";

/// Whether `url` is a page an extension serves.
pub(crate) fn is_extension_url(url: &str) -> bool {
    url.starts_with(EXTENSION_SCHEME)
}

fn extension_id(url: &str) -> Option<&str> {
    url.strip_prefix(EXTENSION_SCHEME)?.split('/').next()
}

/// Who a window without an opener belongs to, decided once when it opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Opening {
    Owned { session: SessionId },
    Hidden(HiddenReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HiddenReason {
    NoSessionActed,
    SeveralSessionsActed,
    OpenedBeforeAttach,
}

impl HiddenReason {
    pub(crate) fn error(self) -> CommandError {
        let message = match self {
            Self::NoSessionActed => {
                "an extension window opened while no session was acting on a page, so it stays hidden"
            }
            Self::SeveralSessionsActed => {
                "an extension window opened while several sessions were acting, so it stays hidden; retry when this session acts alone"
            }
            Self::OpenedBeforeAttach => {
                "an extension window was already open before this runtime saw it open, so it stays hidden"
            }
        };
        CommandError {
            code: ErrorCode::PolicyDenied,
            message: message.into(),
            layer: ErrorLayer::Driver,
            retryable: false,
        }
    }
}

struct Activity {
    in_flight: usize,
    ended: Option<Instant>,
}

#[derive(Default)]
struct State {
    activity: HashMap<SessionId, Activity>,
    openings: HashMap<TargetId, Opening>,
}

/// One per shared browser: the extensions whose windows sessions may drive,
/// what each session is doing, and who each new window belongs to.
pub struct ExtensionWindows {
    allowed: Vec<String>,
    state: Mutex<State>,
}

impl ExtensionWindows {
    pub(crate) fn new(allowed: Vec<String>) -> Self {
        Self {
            allowed,
            state: Mutex::default(),
        }
    }

    /// Whether `url` is a page of a listed extension.
    pub(crate) fn allows(&self, url: &str) -> bool {
        extension_id(url).is_some_and(|id| self.allowed.iter().any(|allowed| allowed == id))
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A page command of `session` started.
    pub(crate) fn begin(&self, session: &SessionId) {
        self.state()
            .activity
            .entry(session.clone())
            .or_insert(Activity {
                in_flight: 0,
                ended: None,
            })
            .in_flight += 1;
    }

    /// A command of `session` finished.
    pub(crate) fn end(&self, session: &SessionId) {
        if let Some(activity) = self.state().activity.get_mut(session) {
            activity.in_flight = activity.in_flight.saturating_sub(1);
            activity.ended = Some(Instant::now());
        }
    }

    pub(crate) fn forget_session(&self, session: &SessionId) {
        self.state().activity.remove(session);
    }

    /// Decides, the first time it is seen, who a window without an opener
    /// belongs to: the one session acting when it opened, or nobody.
    pub(crate) fn opened(&self, target: &TargetId) -> Opening {
        let now = Instant::now();
        let mut state = self.state();
        if let Some(opening) = state.openings.get(target) {
            return opening.clone();
        }
        let mut acting = state.activity.iter().filter(|(_, activity)| {
            activity.in_flight > 0
                || activity
                    .ended
                    .is_some_and(|ended| now.saturating_duration_since(ended) <= ATTRIBUTION_GRACE)
        });
        let opening = match (acting.next(), acting.next()) {
            (None, _) => Opening::Hidden(HiddenReason::NoSessionActed),
            (Some((session, _)), None) => Opening::Owned {
                session: session.clone(),
            },
            (Some(_), Some(_)) => Opening::Hidden(HiddenReason::SeveralSessionsActed),
        };
        state.openings.insert(target.clone(), opening.clone());
        opening
    }

    /// Windows already open when a connection attached: nobody can tell who
    /// opened them.
    pub(crate) fn already_open(&self, targets: impl IntoIterator<Item = TargetId>) {
        let mut state = self.state();
        for target in targets {
            state
                .openings
                .entry(target)
                .or_insert(Opening::Hidden(HiddenReason::OpenedBeforeAttach));
        }
    }

    pub(crate) fn closed(&self, target: &TargetId) {
        self.state().openings.remove(target);
    }

    pub(crate) fn opening(&self, target: &TargetId) -> Option<Opening> {
        self.state().openings.get(target).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(id: &str) -> TargetId {
        TargetId::new(id.to_owned())
    }

    #[test]
    fn a_window_opened_while_two_sessions_act_belongs_to_neither() {
        let windows = ExtensionWindows::new(Vec::new());
        let (first, second) = (SessionId::new(), SessionId::new());
        windows.begin(&first);
        windows.begin(&second);
        assert_eq!(
            windows.opened(&target("w")),
            Opening::Hidden(HiddenReason::SeveralSessionsActed)
        );
        windows.end(&second);
        windows.forget_session(&second);
        assert_eq!(
            windows.opened(&target("w")),
            Opening::Hidden(HiddenReason::SeveralSessionsActed),
            "a window is decided once, when it opens"
        );
    }

    #[test]
    fn a_window_opened_after_the_grace_belongs_to_nobody() {
        let windows = ExtensionWindows::new(Vec::new());
        let session = SessionId::new();
        windows.begin(&session);
        windows.end(&session);
        windows.state().activity.get_mut(&session).unwrap().ended =
            Some(Instant::now() - ATTRIBUTION_GRACE - Duration::from_millis(1));
        assert_eq!(
            windows.opened(&target("late")),
            Opening::Hidden(HiddenReason::NoSessionActed)
        );
    }
}
