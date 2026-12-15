//! Profile allowlist for extension windows with a browser-reported opener.

const EXTENSION_SCHEME: &str = "chrome-extension://";

pub(crate) fn is_extension_url(url: &str) -> bool {
    url.starts_with(EXTENSION_SCHEME)
}

pub(crate) struct ExtensionWindows {
    allowed: Vec<String>,
}

impl ExtensionWindows {
    pub(crate) fn new(allowed: Vec<String>) -> Self {
        Self { allowed }
    }

    pub(crate) fn allows(&self, url: &str) -> bool {
        url.strip_prefix(EXTENSION_SCHEME)
            .and_then(|path| path.split('/').next())
            .is_some_and(|id| self.allowed.iter().any(|allowed| allowed == id))
    }
}
