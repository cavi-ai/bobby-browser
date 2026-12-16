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
    Ambiguous(Named),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NamedTab {
    pub(crate) target: TargetId,
    pub(crate) site: String,
}

/// The open sites a window's text named when it was read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum Named {
    #[default]
    Nothing,
    /// One open site and how many open tabs are on it.
    Site { site: String, tabs: usize },
    /// Several open sites, sorted.
    Sites(Vec<String>),
}

impl Named {
    fn suffix(&self) -> String {
        match self {
            Self::Nothing => String::new(),
            Self::Site { site, tabs: 1 } => format!(" (it names {site})"),
            Self::Site { site, tabs } => format!(" (it names {site}, open in {tabs} tabs)"),
            Self::Sites(sites) => format!(" (it names {})", sites.join(", ")),
        }
    }
}

/// Why a listed extension window stays hidden from a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Hidden {
    OpenedBeforeAttach,
    NamesNoSite,
    Unconfirmed,
    Locked,
    NotThisSession,
    Ambiguous,
    OtherSession,
    ChangedSite,
    /// Chromium links the window to an opener tab this session does not own.
    OpenerElsewhere,
}

/// A hidden window's reason and the open sites it named. Hosts only: never a
/// title, address, page id or text of a tab outside the session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HiddenWindow {
    pub(crate) reason: Hidden,
    pub(crate) named: Named,
}

impl From<Hidden> for HiddenWindow {
    fn from(reason: Hidden) -> Self {
        Self {
            reason,
            named: Named::Nothing,
        }
    }
}

impl HiddenWindow {
    pub(crate) fn new(reason: Hidden, named: Named) -> Self {
        Self { reason, named }
    }

    pub(crate) fn message(&self) -> String {
        match (self.reason, &self.named) {
            (Hidden::NotThisSession, Named::Site { site, .. }) => format!(
                "the extension window names {site}, a site this session has no page on, so it stays hidden"
            ),
            (Hidden::Ambiguous, Named::Site { site, tabs }) => format!(
                "the extension window names {site}, which is open in {tabs} tabs, so it stays hidden"
            ),
            (Hidden::Ambiguous, Named::Sites(sites)) => format!(
                "the extension window names several open sites: {}, so it stays hidden",
                sites.join(", ")
            ),
            (Hidden::OpenedBeforeAttach, named) => format!(
                "the extension window was already open before this runtime saw it open, so it stays hidden; close it so the extension opens a new one{}",
                named.suffix()
            ),
            (Hidden::ChangedSite, named) => format!(
                "the extension window no longer names the tab and site it was bound to{}",
                named.suffix()
            ),
            (Hidden::NamesNoSite, _) => {
                "the extension window names no site open in this browser, so it stays hidden".into()
            }
            (Hidden::Unconfirmed, named) => format!(
                "the extension window is still waiting for its tab to be confirmed{}",
                named.suffix()
            ),
            (Hidden::Locked, _) => {
                "the extension window is locked: a person must unlock it in Chrome; bobby does not enter its password".into()
            }
            (Hidden::NotThisSession, _) => {
                "the extension window names a site this session has no page on, so it stays hidden".into()
            }
            (Hidden::Ambiguous, _) => {
                "the extension window names a site open in several tabs, or several open sites, so it stays hidden".into()
            }
            (Hidden::OtherSession, _) => "the extension window belongs to another session".into(),
            (Hidden::OpenerElsewhere, _) => {
                "the extension window was opened by a tab this session does not own".into()
            }
        }
    }

    pub(crate) fn error(&self) -> CommandError {
        CommandError {
            code: ErrorCode::PolicyDenied,
            message: self.message(),
            layer: ErrorLayer::Driver,
            retryable: false,
        }
    }
}

/// A click opened no window while listed extension windows stayed hidden,
/// such as an extension showing the request in a window it already had open.
pub(crate) fn no_new_window_error(timeout_ms: u64, hidden: &[HiddenWindow]) -> CommandError {
    let reasons = hidden
        .iter()
        .map(HiddenWindow::message)
        .collect::<Vec<_>>()
        .join("; ");
    CommandError {
        code: ErrorCode::PolicyDenied,
        message: format!(
            "no new window opened within {timeout_ms}ms, and the open window of a listed extension is hidden: {reasons}"
        ),
        layer: ErrorLayer::Driver,
        retryable: false,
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
    ) -> Result<(), HiddenWindow> {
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
                    Err(Hidden::ChangedSite.into())
                }
            }
            Some(Window::Bound { .. }) => Err(Hidden::OtherSession.into()),
            Some(Window::Ambiguous(named)) => {
                Err(HiddenWindow::new(Hidden::Ambiguous, named.clone()))
            }
            Some(Window::Preexisting) | None => Err(Hidden::OpenedBeforeAttach.into()),
        }
    }

    /// Marks an opened window ambiguous for good, keeping what it named.
    pub(crate) fn ambiguous(&self, target: &TargetId, named: Named) {
        if let Some(window @ Window::Opened { .. }) = self.windows().get_mut(target) {
            *window = Window::Ambiguous(named);
        }
    }

    /// The tab a bound window must continue to name before it can be driven.
    pub(crate) fn bound_tab(
        &self,
        target: &TargetId,
        session: &SessionId,
    ) -> Result<NamedTab, HiddenWindow> {
        match self.window(target) {
            Some(Window::Bound {
                session: owner,
                tab,
            }) if &owner == session => Ok(tab),
            Some(Window::Bound { .. }) => Err(Hidden::OtherSession.into()),
            Some(Window::Opened { .. }) => Err(Hidden::NamesNoSite.into()),
            Some(Window::Ambiguous(named)) => Err(HiddenWindow::new(Hidden::Ambiguous, named)),
            Some(Window::Preexisting) | None => Err(Hidden::OpenedBeforeAttach.into()),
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
            Err(Hidden::ChangedSite.into())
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
