//! Windows a listed extension opens for approval on a shared Chrome. A window
//! Chrome links to an opener tab belongs to that tab's session. A window with
//! no opener belongs to a session only when it names the site of exactly one
//! open tab and that session owns the tab; anything less certain stays hidden.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use chromiumoxide::cdp::browser_protocol::target::TargetId;
use types::{CommandError, ErrorCode, ErrorLayer, SessionId};

const EXTENSION_SCHEME: &str = "chrome-extension://";

/// How long after an openerless window opens a page listing waits for it to
/// name a site.
const TEXT_WAIT: Duration = Duration::from_secs(2);

pub(crate) fn is_extension_url(url: &str) -> bool {
    url.starts_with(EXTENSION_SCHEME)
}

/// The site of a web tab: its host name, lowercased. Ports are ignored, so two
/// tabs on one host are always the same site.
pub(crate) fn site_of(url: &str) -> Option<String> {
    let url = url::Url::parse(url).ok()?;
    matches!(url.scheme(), "http" | "https")
        .then(|| url.host_str().map(str::to_ascii_lowercase))
        .flatten()
}

/// Whether lowercased `text` names `site` as a whole host name, not as part of
/// a longer one such as `site.example` or `my-site`.
pub(crate) fn names_site(text: &str, site: &str) -> bool {
    let bytes = text.as_bytes();
    let host_byte = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_';
    text.match_indices(site).any(|(start, found)| {
        let end = start + found.len();
        let before = start
            .checked_sub(1)
            .map(|index| bytes[index])
            .is_none_or(|byte| !host_byte(byte) && byte != b'.');
        let after = match bytes.get(end) {
            None => true,
            Some(b'.') => bytes.get(end + 1).is_none_or(|byte| !host_byte(*byte)),
            Some(byte) => !host_byte(*byte),
        };
        before && after
    })
}

/// Who an openerless window belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Window {
    /// Open before this runtime watched the browser: nobody can tell why.
    Preexisting,
    /// Opened while watched, not bound yet.
    Opened { at: Instant },
    /// Bound to the session and the exact tab and site it named.
    Bound { session: SessionId, tab: NamedTab },
    /// Named a site open in several tabs, or several open sites.
    Ambiguous,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NamedTab {
    pub(crate) target: TargetId,
    pub(crate) site: String,
}

/// Why an openerless window stays hidden from a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Hidden {
    OpenedBeforeAttach,
    NamesNoSite,
    Locked,
    NotThisSession,
    Ambiguous,
    OtherSession,
    ChangedSite,
}

impl Hidden {
    pub(crate) fn error(self) -> CommandError {
        let message = match self {
            Self::OpenedBeforeAttach => {
                "the extension window was already open before this runtime saw it open, so it stays hidden"
            }
            Self::NamesNoSite => {
                "the extension window names no site open in this browser, so it stays hidden"
            }
            Self::Locked => {
                "the extension window is locked: a person must unlock it in Chrome; bobby does not enter its password"
            }
            Self::NotThisSession => {
                "the extension window names a site this session has no page on, so it stays hidden"
            }
            Self::Ambiguous => {
                "the extension window names a site open in several tabs, or several open sites, so it stays hidden"
            }
            Self::OtherSession => "the extension window belongs to another session",
            Self::ChangedSite => "the extension window no longer names the tab and site it was bound to",
        };
        CommandError {
            code: ErrorCode::PolicyDenied,
            message: message.into(),
            layer: ErrorLayer::Driver,
            retryable: false,
        }
    }
}

/// One per shared browser: the extensions sessions may drive and who each of
/// their openerless windows belongs to.
pub(crate) struct ExtensionWindows {
    allowed: Vec<String>,
    windows: Mutex<HashMap<TargetId, Window>>,
}

impl ExtensionWindows {
    pub(crate) fn new(allowed: Vec<String>) -> Self {
        Self {
            allowed,
            windows: Mutex::default(),
        }
    }

    pub(crate) fn allows(&self, url: &str) -> bool {
        url.strip_prefix(EXTENSION_SCHEME)
            .and_then(|path| path.split('/').next())
            .is_some_and(|id| self.allowed.iter().any(|allowed| allowed == id))
    }

    fn windows(&self) -> std::sync::MutexGuard<'_, HashMap<TargetId, Window>> {
        self.windows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Pages open when a connection attached; a window among them belongs to nobody.
    pub(crate) fn already_open(&self, targets: impl IntoIterator<Item = TargetId>) {
        let mut windows = self.windows();
        for target in targets {
            windows.entry(target).or_insert(Window::Preexisting);
        }
    }

    pub(crate) fn opened(&self, target: &TargetId) {
        self.windows()
            .entry(target.clone())
            .or_insert(Window::Opened { at: Instant::now() });
    }

    pub(crate) fn closed(&self, target: &TargetId) {
        self.windows().remove(target);
    }

    pub(crate) fn window(&self, target: &TargetId) -> Option<Window> {
        self.windows().get(target).cloned()
    }

    /// Until when a listing waits for `target` to name a site.
    pub(crate) fn text_deadline(&self, target: &TargetId) -> Instant {
        let now = Instant::now();
        match self.window(target) {
            Some(Window::Opened { at }) => (at + TEXT_WAIT).max(now),
            _ => now,
        }
    }

    /// Binds an opened window to `session`; a window is bound once.
    pub(crate) fn bind(
        &self,
        target: &TargetId,
        session: &SessionId,
        tab: NamedTab,
    ) -> Result<(), Hidden> {
        let mut windows = self.windows();
        match windows.get(target) {
            Some(Window::Opened { .. }) => {
                windows.insert(
                    target.clone(),
                    Window::Bound {
                        session: session.clone(),
                        tab,
                    },
                );
                Ok(())
            }
            Some(Window::Bound {
                session: owner,
                tab: original,
            }) if owner == session => {
                if original == &tab {
                    Ok(())
                } else {
                    Err(Hidden::ChangedSite)
                }
            }
            Some(Window::Bound { .. }) => Err(Hidden::OtherSession),
            Some(Window::Ambiguous) => Err(Hidden::Ambiguous),
            Some(Window::Preexisting) | None => Err(Hidden::OpenedBeforeAttach),
        }
    }

    pub(crate) fn ambiguous(&self, target: &TargetId) {
        if let Some(window @ Window::Opened { .. }) = self.windows().get_mut(target) {
            *window = Window::Ambiguous;
        }
    }

    /// The tab a bound window must continue to name before it can be driven.
    pub(crate) fn bound_tab(
        &self,
        target: &TargetId,
        session: &SessionId,
    ) -> Result<NamedTab, Hidden> {
        match self.window(target) {
            Some(Window::Bound {
                session: owner,
                tab,
            }) if &owner == session => Ok(tab),
            Some(Window::Bound { .. }) => Err(Hidden::OtherSession),
            Some(Window::Opened { .. }) => Err(Hidden::NamesNoSite),
            Some(Window::Ambiguous) => Err(Hidden::Ambiguous),
            Some(Window::Preexisting) | None => Err(Hidden::OpenedBeforeAttach),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bound_window_keeps_its_original_tab_and_site() {
        let windows = ExtensionWindows::new(Vec::new());
        let target = TargetId::new("approval");
        let session = SessionId::new();
        let request = NamedTab {
            target: TargetId::new("first"),
            site: "first.example".into(),
        };
        windows.opened(&target);
        windows.bind(&target, &session, request.clone()).unwrap();

        let changed = NamedTab {
            site: "second.example".into(),
            ..request.clone()
        };
        assert_eq!(
            windows.bind(&target, &session, changed),
            Err(Hidden::ChangedSite)
        );
        assert_eq!(windows.bound_tab(&target, &session), Ok(request));
    }

    #[test]
    fn a_site_is_named_only_as_a_whole_host() {
        for text in [
            "request from example.com",
            "requested by https://example.com:8443",
            "connect to example.com.",
            "(example.com)",
        ] {
            assert!(names_site(text, "example.com"), "{text}");
        }
        for text in [
            "request from myexample.com",
            "request from my-example.com",
            "request from sub.example.com",
            "request from example.com.evil.net",
            "request from example.community",
        ] {
            assert!(!names_site(text, "example.com"), "{text}");
        }
    }
}
