//! MCP tool-call and serialized JSON response-byte limits for fixture journeys.
//! Counts include error replies and the full JSON-RPC result, including text and
//! structured content. Handshakes, notifications, and line delimiters are excluded.
//! Measurements are bytes, not token estimates or latency guarantees.
use std::sync::Mutex;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Usage {
    pub calls: u64,
    pub response_bytes: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct Budget {
    pub calls: u64,
    pub response_bytes: u64,
}

impl Usage {
    pub fn since(self, earlier: Self) -> Result<Self, String> {
        Ok(Self {
            calls: self
                .calls
                .checked_sub(earlier.calls)
                .ok_or("tool-call counter regressed")?,
            response_bytes: self
                .response_bytes
                .checked_sub(earlier.response_bytes)
                .ok_or("response-byte counter regressed")?,
        })
    }

    pub fn check(self, budget: Option<Budget>) -> Result<(), String> {
        let budget = budget.ok_or("no journey budget declared")?;
        if self.calls == 0 || self.response_bytes == 0 {
            return Err("journey measurements are missing".into());
        }
        if self.calls > budget.calls {
            return Err(format!("tool calls {} exceed {}", self.calls, budget.calls));
        }
        if self.response_bytes > budget.response_bytes {
            return Err(format!(
                "response bytes {} exceed {}",
                self.response_bytes, budget.response_bytes
            ));
        }
        Ok(())
    }
}

/// One tool call's response, split by what a host can forward to the model.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CallSize {
    pub tool: String,
    /// `content` text: all a host that drops `structuredContent` shows the model.
    pub text_bytes: u64,
    pub structured_bytes: u64,
    pub image_base64_bytes: u64,
    pub response_bytes: u64,
}

impl CallSize {
    fn measure(tool: &str, response: &serde_json::Value) -> Self {
        let result = &response["result"];
        let mut size = Self {
            tool: tool.to_owned(),
            response_bytes: serde_json::to_vec(response)
                .expect("serialize MCP response")
                .len() as u64,
            ..Self::default()
        };
        for item in result["content"].as_array().into_iter().flatten() {
            let (field, total) = match item["type"].as_str() {
                Some("text") => ("text", &mut size.text_bytes),
                Some("image") => ("data", &mut size.image_base64_bytes),
                _ => continue,
            };
            *total += item[field].as_str().map_or(0, str::len) as u64;
        }
        if result["structuredContent"].is_object() {
            size.structured_bytes = serde_json::to_vec(&result["structuredContent"])
                .expect("serialize structured content")
                .len() as u64;
        }
        size
    }
}

#[derive(Default)]
pub struct Meter(Mutex<(Usage, Vec<CallSize>)>);

impl Meter {
    pub fn record(&self, tool: &str, response: &serde_json::Value) {
        let size = CallSize::measure(tool, response);
        let mut guard = self.0.lock().expect("journey meter lock");
        let (usage, calls) = &mut *guard;
        usage.calls = usage
            .calls
            .checked_add(1)
            .expect("tool-call counter overflow");
        usage.response_bytes = usage
            .response_bytes
            .checked_add(size.response_bytes)
            .expect("response-byte counter overflow");
        calls.push(size);
    }

    pub fn snapshot(&self) -> Usage {
        self.0.lock().expect("journey meter lock").0
    }

    /// Per-call sizes recorded after `before`.
    pub fn calls_since(&self, before: Usage) -> Vec<CallSize> {
        let guard = self.0.lock().expect("journey meter lock");
        guard.1[usize::try_from(before.calls).expect("call index")..].to_vec()
    }
}

/// Call ceilings stay fixed; byte ceilings allow bounded serialization variation.
/// Unknown engine/journey pairs have no fallback allowance.
pub fn limit(engine: &str, journey: &str) -> Option<Budget> {
    let (calls, response_bytes) = match (engine, journey) {
        ("chromium", "j1_sign_in_redirect_then_app") => (7, 16384),
        ("chromium", "j2_search_and_follow_result") => (8, 32768),
        ("chromium", "j3_form_validation_then_success") => (6, 28672),
        ("chromium", "j4_upload_hidden_and_visible") => (6, 16384),
        ("chromium", "j5_popup_and_frame") => (9, 28672),
        ("chromium", "j6_cross_site_navigation_recovery") => (8, 28672),
        ("chromium", "e2e_app") => (10, 22528),
        ("firefox", "j1_sign_in_redirect_then_app") => (7, 20480),
        ("firefox", "j2_search_and_follow_result") => (8, 32768),
        ("firefox", "j3_form_validation_then_success") => (6, 28672),
        ("firefox", "j4_upload_hidden_and_visible") => (6, 16384),
        ("firefox", "j5_popup_and_frame") => (9, 28672),
        ("firefox", "j6_cross_site_navigation_recovery") => (8, 32768),
        ("firefox", "j7_native_host_killed_mid_session") => (7, 16384),
        _ => return None,
    };
    Some(Budget {
        calls,
        response_bytes,
    })
}

/// A task-only measurement, independent of the existing total wire budgets.
/// Compare like-scoped observations of an unchanged page. A mutation without
/// an available post-state invalidates the previous observation.
#[derive(Default)]
pub struct Trial {
    pub structured_only: bool,
    pub calls: usize,
    pub text_bytes: usize,
    pub structured_bytes: usize,
    pub image_base64_bytes: usize,
    pub repeated_reads: usize,
    previous: Option<serde_json::Value>,
}

impl Trial {
    pub fn structured_only() -> Self {
        Self {
            structured_only: true,
            ..Self::default()
        }
    }

    pub fn record(&mut self, tool: &str, response: &serde_json::Value) {
        let result = &response["result"];
        self.calls += 1;
        if let Some(content) = result["content"].as_array() {
            for item in content {
                if item["type"] == "text" {
                    self.text_bytes += item["text"].as_str().unwrap().len();
                } else if item["type"] == "image" {
                    self.image_base64_bytes += item["data"].as_str().unwrap().len();
                }
            }
        }
        let data = &result["structuredContent"];
        if data.is_object() {
            self.structured_bytes += serde_json::to_vec(data).unwrap().len();
        }
        let observed = if tool == "workflow_observe" {
            Some(data)
        } else if data["postStateStatus"]["status"] == "available" {
            data.get("postState")
        } else {
            None
        };
        let view = observed
            .filter(|s| s["status"] == "completed" && s["pageId"].is_string())
            .map(|s| {
                // Command IDs, timings and handle rotations do not change page content.
                serde_json::json!([
                    s["sessionId"],
                    s["pageId"],
                    s["source"],
                    s["retainedAnswer"],
                    s["observationOutcome"]["evidence"],
                    s["formSnapshot"]
                ])
            });
        if tool == "workflow_observe" && view.is_some() && view == self.previous {
            self.repeated_reads += 1;
        }
        self.previous = view;
    }

    pub fn check(&self, max_calls: usize) -> Result<(), String> {
        if (self.structured_only && self.text_bytes != 0)
            || self.repeated_reads != 0
            || self.calls == 0
            || self.calls > max_calls
            || self.structured_bytes == 0
        {
            return Err(format!(
                "{} calls, {} redundant observations, {} structured bytes",
                self.calls, self.repeated_reads, self.structured_bytes
            ));
        }
        Ok(())
    }
}
