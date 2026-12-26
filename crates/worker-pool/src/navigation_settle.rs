//! The in-page probe both engines use to decide a navigation has settled.

use std::time::{Duration, Instant};

use async_trait::async_trait;

/// Longest a navigation waits for the document to stop changing.
pub const NAVIGATION_SETTLE_CAP: Duration = Duration::from_secs(5);
/// Time without a content change that counts as settled.
pub const NAVIGATION_QUIET_MS: u64 = 300;
/// Quiet time required when the navigation was redirected. A script that
/// bounces a sign-in page back to the app (`location.replace`) mutates no DOM,
/// so the shorter window cannot tell a settled sign-in page from a pending
/// bounce. Only redirected navigations pay for it.
pub const REDIRECTED_QUIET_MS: u64 = 1_800;
/// Quiet time required once the document has changed its URL in place
/// (`pushState`): a single-page app can start its data request, or set its
/// title, up to this long after its last DOM change.
pub const SAME_DOCUMENT_QUIET_MS: u64 = 1_000;
/// How often a settle re-checks the page's in-flight script and fetch/XHR loads.
pub const LOAD_POLL: Duration = Duration::from_millis(50);
/// Most changed attribute names a capped probe reports.
const CHURN_TOP_ATTRIBUTES: usize = 5;
/// Longest attribute name a capped probe reports; longer names are dropped.
const CHURN_ATTRIBUTE_NAME_CHARS: usize = 40;
/// Distinct attribute names a probe counts.
const CHURN_TRACKED_ATTRIBUTE_NAMES: usize = 64;

/// A promise that resolves to a JSON string `{url, title, quiet, begin}` once
/// the document has loaded (`readyState` is `complete`, so every script it
/// parsed has run) and then had no content change for the quiet window
/// (`quiet: true`), or after `cap_ms` (`quiet: false`). A content change is
/// any DOM mutation except a node moved within the document and a node's
/// repeated `class`/`style` changes or text edits (animations, counters,
/// clocks); a node's first one in a probe still counts. Repeated replacements
/// of a single integer text node outside the title can be ignored even on a counter-only page.
/// Other text updates count until a heading, form, link, or control is present,
/// looked for inside the main landmark when the page has one.
/// `begin` is the URL
/// and title the probe started on. The window is [`REDIRECTED_QUIET_MS`] when
/// the document was reached through a server redirect (`performance`
/// navigation timing), sits on a URL other than `requested_url`, or the
/// adapter observed a redirect earlier in this settle. Otherwise it uses
/// [`SAME_DOCUMENT_QUIET_MS`] when its URL (fragment aside) differs from the
/// one it loaded at, and [`NAVIGATION_QUIET_MS`] otherwise. Scripts and
/// fetch/XHR the page loads after its load are the caller's to wait for: each
/// engine sees them in its network tracker and runs the probe again. A capped
/// result adds `churn`: the counted changes by kind, whether they were inside
/// or outside `main`, and the most changed attribute names with counts.
pub fn navigation_settle_expression(cap_ms: u128, requested_url: &str, redirected: bool) -> String {
    settle_expression(cap_ms, requested_url, false, redirected)
}

/// The same quiet-window probe without waiting for images or other load blockers.
pub(crate) fn interactive_settle_expression(cap_ms: u128, requested_url: &str) -> String {
    settle_expression(cap_ms, requested_url, true, false)
}

fn settle_expression(
    cap_ms: u128,
    requested_url: &str,
    interactive: bool,
    redirected: bool,
) -> String {
    let requested = serde_json::to_string(requested_url).unwrap_or_else(|_| "\"\"".into());
    let ready = if interactive {
        "document.readyState!=='loading'"
    } else {
        "document.readyState==='complete'"
    };
    format!(
        "new Promise(resolve=>{{let timer;let done=false;\
const page=()=>({{url:location.href,title:document.title}});const begin=page();\
const tally={{added:0,removed:0,attributes:0,characterData:0,insideMain:0,outsideMain:0}};const names=new Map();\
const churn=()=>({{...tally,topAttributes:[...names].sort((a,b)=>b[1]-a[1]).slice(0,{CHURN_TOP_ATTRIBUTES})}});\
const finish=quiet=>{{if(done)return;done=true;observer.disconnect();document.removeEventListener('readystatechange',restart);clearTimeout(timer);clearTimeout(cap);resolve(JSON.stringify(quiet?{{...page(),quiet,begin}}:{{...page(),quiet,begin,churn:churn()}}));}};\
const entry=performance.getEntriesByType('navigation')[0];\
let moved={redirected}||!!entry&&entry.redirectCount>0;\
try{{moved=moved||new URL({requested}).href!==location.href;}}catch(e){{}}\
const bare=url=>String(url).split('#')[0];\
const inPlace=!!entry&&bare(entry.name)!==bare(location.href);\
const quietMs=moved?{REDIRECTED_QUIET_MS}:inPlace?{SAME_DOCUMENT_QUIET_MS}:{NAVIGATION_QUIET_MS};\
const restart=()=>{{clearTimeout(timer);if({ready})timer=setTimeout(()=>finish(true),quietMs);}};\
const edited=new WeakSet();const textEdited=new WeakSet();const counterEdited=new WeakSet();\
const hasContent=()=>{{const main=document.querySelector('main,[role=main]');return !!(main||document).querySelector('form,h1,h2,h3,h4,h5,h6,[role=heading],a[href],button,input,select,textarea');}};\
const integerText=node=>/^[+-]?[0-9]+$/.test(node.data.trim());\
const restyle=r=>r.type==='characterData'||r.attributeName==='class'||r.attributeName==='style';\
const note=r=>{{try{{const node=r.target.nodeType===1?r.target:r.target.parentElement;\
if(node&&node.closest('main,[role=main]'))tally.insideMain+=1;else tally.outsideMain+=1;\
if(r.type==='attributes'){{tally.attributes+=1;const name=r.attributeName;\
if(name.length<={CHURN_ATTRIBUTE_NAME_CHARS}&&(names.has(name)||names.size<{CHURN_TRACKED_ATTRIBUTE_NAMES}))names.set(name,(names.get(name)||0)+1);}}\
else if(r.type==='characterData')tally.characterData+=1;}}catch(e){{}}return true;}};\
const counted=(r,relocated)=>{{if(r.type==='childList'){{\
const add=[...r.addedNodes].filter(n=>!relocated(n)),rem=[...r.removedNodes].filter(n=>!relocated(n));\
const added=add.length,removed=rem.length;\
if(added+removed===0)return false;\
const textOnly=added>0&&removed>0&&add.every(n=>n.nodeType===3)&&rem.every(n=>n.nodeType===3);\
const counterTick=textOnly&&r.target.localName!=='title'&&added===1&&removed===1&&integerText(add[0])&&integerText(rem[0]);\
if(counterTick&&(counterEdited.has(r.target)||!counterEdited.add(r.target)))return false;\
if(textOnly&&!counterTick&&hasContent()&&(textEdited.has(r.target)||!textEdited.add(r.target)))return false;\
tally.added+=added;tally.removed+=removed;return note(r);}}\
if(restyle(r)&&(r.type!=='characterData'||hasContent())&&(edited.has(r.target)||!edited.add(r.target)))return false;return note(r);}};\
const changes=records=>{{const added=new Set(),removed=new Set();\
records.forEach(r=>{{r.addedNodes.forEach(n=>added.add(n));r.removedNodes.forEach(n=>removed.add(n));}});\
const relocated=n=>added.has(n)&&removed.has(n);\
return records.filter(r=>counted(r,relocated)).length>0;}};\
const observer=new MutationObserver(records=>{{if(changes(records))restart();}});\
observer.observe(document,{{subtree:true,childList:true,attributes:true,characterData:true}});\
document.addEventListener('readystatechange',restart);\
restart();const cap=setTimeout(()=>finish(false),{cap_ms});}})"
    )
}

/// One probe result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeRead {
    /// The URL and title when the probe resolved.
    pub page: (String, String),
    /// `false` when the probe's cap fired before the document went quiet.
    pub quiet: bool,
    /// The URL and title the probe started on.
    pub begin: (String, String),
    /// What kept a capped probe from going quiet; `None` for a quiet one.
    pub churn: Option<SettleChurn>,
}

/// The changes that restarted a capped probe's quiet window.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SettleChurn {
    /// Nodes inserted, moves within the document aside.
    pub added: u64,
    /// Nodes removed, moves within the document aside.
    pub removed: u64,
    /// Attribute changes.
    pub attributes: u64,
    /// Text edits.
    pub character_data: u64,
    /// Whether any change was inside `main`.
    pub inside_main: bool,
    /// Whether any change was outside `main`.
    pub outside_main: bool,
    /// The five most changed attribute names of at most 40 characters, with
    /// their counts.
    pub top_attributes: Vec<(String, u64)>,
}

impl SettleChurn {
    /// `name=count` pairs separated by spaces; an attribute name holds neither.
    fn top_attributes_field(&self) -> String {
        self.top_attributes
            .iter()
            .map(|(name, count)| format!("{name}={count}"))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Decodes the probe's result.
pub fn parse_settled(encoded: &str) -> Option<ProbeRead> {
    let value: serde_json::Value = serde_json::from_str(encoded).ok()?;
    let page = |value: &serde_json::Value| {
        Some((
            value.get("url")?.as_str()?.to_owned(),
            value.get("title")?.as_str()?.to_owned(),
        ))
    };
    Some(ProbeRead {
        page: page(&value)?,
        quiet: value.get("quiet")?.as_bool()?,
        begin: page(value.get("begin")?)?,
        churn: value.get("churn").and_then(parse_churn),
    })
}

/// Decodes a capped probe's `churn`, keeping at most [`CHURN_TOP_ATTRIBUTES`]
/// attribute names that are short and contain no whitespace, control or `=`.
fn parse_churn(value: &serde_json::Value) -> Option<SettleChurn> {
    let count = |key: &str| value.get(key)?.as_u64();
    let top_attributes = value
        .get("topAttributes")?
        .as_array()?
        .iter()
        .filter_map(|pair| {
            let name = pair.get(0)?.as_str()?;
            let count = pair.get(1)?.as_u64()?;
            let traceable = !name.is_empty()
                && name.chars().count() <= CHURN_ATTRIBUTE_NAME_CHARS
                && !name
                    .chars()
                    .any(|c| c.is_whitespace() || c.is_control() || c == '=');
            traceable.then(|| (name.to_owned(), count))
        })
        .take(CHURN_TOP_ATTRIBUTES)
        .collect();
    Some(SettleChurn {
        added: count("added")?,
        removed: count("removed")?,
        attributes: count("attributes")?,
        character_data: count("characterData")?,
        inside_main: count("insideMain")? > 0,
        outside_main: count("outsideMain")? > 0,
        top_attributes,
    })
}

/// How a settle ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettleExit {
    /// The document went quiet with no script or fetch/XHR load in flight.
    Quiet,
    /// The budget ran out first.
    Cap,
    /// The page could not be read.
    Unreadable,
}

impl SettleExit {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Quiet => "quiet",
            Self::Cap => "cap",
            Self::Unreadable => "unreadable",
        }
    }
}

/// What a settle does once a probe resolves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AfterProbe {
    /// No script or fetch/XHR load is pending: the settle ends.
    Settled,
    /// Loads are in flight: wait for them, then probe again.
    AwaitLoads,
    /// The loads are unknown: probe once more before ending.
    ProbeAgain,
}

/// Decides the step after a probe from the page's pending loads (`None` when
/// unknown) and whether a load `landed` while the probe ran. Unknown loads
/// never count as none. An unknown read or a landed load costs one more probe,
/// once per settle: `extra_probe_spent` records it.
pub fn after_probe(
    pending: Option<usize>,
    landed: bool,
    extra_probe_spent: &mut bool,
) -> AfterProbe {
    match pending {
        Some(0) if !landed => AfterProbe::Settled,
        Some(0) | None => {
            if std::mem::replace(extra_probe_spent, true) {
                AfterProbe::Settled
            } else {
                AfterProbe::ProbeAgain
            }
        }
        Some(_) => AfterProbe::AwaitLoads,
    }
}

/// Logs one line per settle. URL and title stay out of the log; only whether
/// each changed between the first probe's start and the settled read. A settle
/// that ends at the cap also logs the last capped probe's `churn`.
pub fn trace_settle(
    engine: &'static str,
    exit: SettleExit,
    started: Instant,
    pending_page_loads: Option<usize>,
    begin: Option<&(String, String)>,
    settled: Option<&(String, String)>,
    churn: Option<&SettleChurn>,
) {
    let (url_changed, title_changed) = match (begin, settled) {
        (Some(begin), Some(settled)) => (begin.0 != settled.0, begin.1 != settled.1),
        _ => (false, false),
    };
    let pending_page_loads =
        pending_page_loads.map_or_else(|| "unknown".to_owned(), |count| count.to_string());
    let churn = churn.filter(|_| exit == SettleExit::Cap);
    let top_attributes = churn.map(SettleChurn::top_attributes_field);
    tracing::info!(
        engine,
        exit = exit.as_str(),
        elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        %pending_page_loads,
        url_changed,
        title_changed,
        nodes_added = churn.map(|churn| churn.added),
        nodes_removed = churn.map(|churn| churn.removed),
        attribute_changes = churn.map(|churn| churn.attributes),
        text_changes = churn.map(|churn| churn.character_data),
        inside_main = churn.map(|churn| churn.inside_main),
        outside_main = churn.map(|churn| churn.outside_main),
        top_attributes = top_attributes.as_deref(),
        "navigation settle"
    );
}

/// A probe finished, or the document moved underneath it.
pub enum ProbeStep {
    /// The document changed while the probe was in flight. Probe again immediately.
    Replaced,
    /// The page closed while the probe was in flight. Stop settling immediately.
    Closed,
    /// The probe returned. `None` when the page could not be read.
    Finished(Option<ProbeRead>),
}

/// What an engine adapter supplies to the shared settle loop.
#[async_trait]
pub trait SettleSession: Send {
    async fn probe(&mut self, remaining: Duration, requested_url: &str) -> ProbeStep;
    async fn current_page(&mut self) -> Option<(String, String)>;
    async fn landed_loads(&mut self) -> u64;
    async fn pending_loads(&mut self) -> Option<usize>;
}

/// Runs the settle loop. Adapters only read the page and report loads in flight.
pub async fn run_settle(
    engine: &'static str,
    budget: Duration,
    requested_url: &str,
    session: &mut impl SettleSession,
) -> Option<(String, String)> {
    let started = Instant::now();
    let deadline = started + budget;
    let mut begin = None;
    let mut settled = None;
    let mut churn = None;
    let mut extra_probe_spent = false;
    let exit = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            settled = session.current_page().await.or(settled);
            break if settled.is_some() {
                SettleExit::Cap
            } else {
                SettleExit::Unreadable
            };
        }
        let landed_before = session.landed_loads().await;
        match session.probe(remaining, requested_url).await {
            ProbeStep::Replaced => continue,
            ProbeStep::Closed => {
                settled = None;
                break SettleExit::Unreadable;
            }
            ProbeStep::Finished(None) => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            ProbeStep::Finished(Some(read)) => {
                begin.get_or_insert(read.begin);
                settled = Some(read.page);
                churn = read.churn;
                let exit = if read.quiet {
                    SettleExit::Quiet
                } else {
                    SettleExit::Cap
                };
                let pending = session.pending_loads().await;
                let landed = session.landed_loads().await != landed_before;
                match after_probe(pending, landed, &mut extra_probe_spent) {
                    AfterProbe::Settled => break exit,
                    AfterProbe::ProbeAgain => continue,
                    AfterProbe::AwaitLoads => {
                        while session
                            .pending_loads()
                            .await
                            .is_some_and(|pending| pending > 0)
                            && Instant::now() < deadline
                        {
                            tokio::time::sleep(LOAD_POLL).await;
                        }
                        continue;
                    }
                }
            }
        }
    };
    let pending = session.pending_loads().await;
    trace_settle(
        engine,
        exit,
        started,
        pending,
        begin.as_ref(),
        settled.as_ref(),
        churn.as_ref(),
    );
    settled
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_settled_reads_the_page_quiet_flag_and_start() {
        let read = parse_settled(
            r#"{"url":"https://a.test/b","title":"B","quiet":false,"begin":{"url":"https://a.test/a","title":"A"}}"#,
        )
        .expect("probe result parses");
        assert_eq!(read.page, ("https://a.test/b".into(), "B".into()));
        assert!(!read.quiet);
        assert_eq!(read.begin, ("https://a.test/a".into(), "A".into()));
        assert_eq!(parse_settled(r#"{"url":"u","title":"t"}"#), None);
    }

    fn read_with_churn(churn: serde_json::Value) -> ProbeRead {
        let encoded = serde_json::json!({
            "url": "u", "title": "t", "quiet": false,
            "begin": {"url": "u", "title": "t"}, "churn": churn,
        });
        parse_settled(&encoded.to_string()).expect("probe result parses")
    }

    #[test]
    fn a_capped_probe_reports_its_churn_and_a_quiet_one_none() {
        let read = read_with_churn(serde_json::json!({
            "added": 3, "removed": 1, "attributes": 40, "characterData": 2,
            "insideMain": 46, "outsideMain": 0,
            "topAttributes": [["data-progress", 38], ["aria-busy", 2]],
        }));
        let churn = read.churn.expect("capped probe carries churn");
        assert_eq!(
            churn,
            SettleChurn {
                added: 3,
                removed: 1,
                attributes: 40,
                character_data: 2,
                inside_main: true,
                outside_main: false,
                top_attributes: vec![("data-progress".into(), 38), ("aria-busy".into(), 2)],
            }
        );
        assert_eq!(churn.top_attributes_field(), "data-progress=38 aria-busy=2");
        let quiet = parse_settled(
            r#"{"url":"u","title":"t","quiet":true,"begin":{"url":"u","title":"t"}}"#,
        )
        .expect("probe result parses");
        assert_eq!(quiet.churn, None);
        assert_eq!(
            read_with_churn(serde_json::json!({"added": "3"})).churn,
            None,
            "a malformed churn keeps the read and drops the churn"
        );
    }

    #[test]
    fn churn_keeps_at_most_five_short_attribute_names() {
        let forty = "e".repeat(40);
        let names = [
            "d".repeat(41),
            "a b".into(),
            "x=y".into(),
            "tab\t".into(),
            String::new(),
            forty.clone(),
            "n1".into(),
            "n2".into(),
            "n3".into(),
            "n4".into(),
            "n5".into(),
        ];
        let pairs: Vec<_> = names
            .iter()
            .map(|name| serde_json::json!([name, 7]))
            .collect();
        let churn = read_with_churn(serde_json::json!({
            "added": 0, "removed": 0, "attributes": 77, "characterData": 0,
            "insideMain": 0, "outsideMain": 77, "topAttributes": pairs,
        }))
        .churn
        .expect("capped probe carries churn");
        let kept: Vec<&str> = churn
            .top_attributes
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        assert_eq!(kept, [forty.as_str(), "n1", "n2", "n3", "n4"]);
        assert!(churn.outside_main && !churn.inside_main);
    }

    #[test]
    fn unknown_loads_cost_one_more_probe_and_never_count_as_none() {
        let mut spent = false;
        assert_eq!(
            after_probe(Some(2), false, &mut spent),
            AfterProbe::AwaitLoads
        );
        assert_eq!(after_probe(None, false, &mut spent), AfterProbe::ProbeAgain);
        assert_eq!(
            after_probe(Some(1), false, &mut spent),
            AfterProbe::AwaitLoads
        );
        assert_eq!(after_probe(None, false, &mut spent), AfterProbe::Settled);
        assert_eq!(after_probe(Some(0), false, &mut false), AfterProbe::Settled);
    }

    #[test]
    fn a_landed_load_and_an_unknown_read_share_one_extra_probe() {
        let mut spent = false;
        assert_eq!(
            after_probe(Some(0), true, &mut spent),
            AfterProbe::ProbeAgain
        );
        assert_eq!(after_probe(Some(0), true, &mut spent), AfterProbe::Settled);
        assert_eq!(after_probe(None, false, &mut spent), AfterProbe::Settled);
        assert_eq!(
            after_probe(Some(1), true, &mut spent),
            AfterProbe::AwaitLoads
        );
    }

    struct Scripted {
        probes: Vec<ProbeStep>,
        current: Option<(String, String)>,
        pending: Option<usize>,
        landed: u64,
    }

    #[async_trait]
    impl SettleSession for Scripted {
        async fn probe(&mut self, _remaining: Duration, _requested_url: &str) -> ProbeStep {
            self.probes.remove(0)
        }

        async fn current_page(&mut self) -> Option<(String, String)> {
            self.current.clone()
        }

        async fn landed_loads(&mut self) -> u64 {
            self.landed
        }

        async fn pending_loads(&mut self) -> Option<usize> {
            self.pending
        }
    }

    fn quiet_page() -> ProbeRead {
        ProbeRead {
            page: ("https://a.test/b".into(), "B".into()),
            quiet: true,
            begin: ("https://a.test/a".into(), "A".into()),
            churn: None,
        }
    }

    #[tokio::test]
    async fn a_quiet_probe_with_no_pending_loads_returns_the_page() {
        let mut session = Scripted {
            probes: vec![ProbeStep::Finished(Some(quiet_page()))],
            current: None,
            pending: Some(0),
            landed: 0,
        };
        let settled = run_settle(
            "test",
            Duration::from_secs(1),
            "https://a.test/a",
            &mut session,
        )
        .await
        .expect("page");
        assert_eq!(settled, ("https://a.test/b".into(), "B".into()));
        assert!(session.probes.is_empty());
    }

    #[tokio::test]
    async fn a_replaced_document_probes_again_without_ending() {
        let mut session = Scripted {
            probes: vec![ProbeStep::Replaced, ProbeStep::Finished(Some(quiet_page()))],
            current: None,
            pending: Some(0),
            landed: 0,
        };
        let settled = run_settle(
            "test",
            Duration::from_secs(1),
            "https://a.test/a",
            &mut session,
        )
        .await
        .expect("page");
        assert_eq!(settled.0, "https://a.test/b");
        assert!(session.probes.is_empty());
    }

    #[tokio::test]
    async fn an_exhausted_budget_returns_the_current_page() {
        let mut session = Scripted {
            probes: Vec::new(),
            current: Some(("https://a.test/now".into(), "Now".into())),
            pending: Some(0),
            landed: 0,
        };
        let settled = run_settle("test", Duration::ZERO, "https://a.test/a", &mut session)
            .await
            .expect("page");
        assert_eq!(settled, ("https://a.test/now".into(), "Now".into()));
        assert!(session.probes.is_empty());
    }

    #[tokio::test]
    async fn closed_probe_exits_unreadable_immediately() {
        let mut session = Scripted {
            probes: vec![ProbeStep::Closed, ProbeStep::Finished(Some(quiet_page()))],
            current: Some(("https://a.test/stale".into(), "Stale".into())),
            pending: Some(0),
            landed: 0,
        };
        let settled = run_settle(
            "test",
            Duration::from_secs(5),
            "https://a.test/a",
            &mut session,
        )
        .await;
        assert_eq!(settled, None);
        assert_eq!(
            session.probes.len(),
            1,
            "run_settle must stop immediately on ProbeStep::Closed"
        );
    }

    #[tokio::test]
    async fn closed_probe_discards_an_earlier_read() {
        let mut session = Scripted {
            probes: vec![ProbeStep::Finished(Some(quiet_page())), ProbeStep::Closed],
            current: None,
            pending: None,
            landed: 0,
        };
        assert_eq!(
            run_settle(
                "test",
                Duration::from_secs(1),
                "https://a.test/a",
                &mut session
            )
            .await,
            None
        );
    }

    #[test]
    fn settle_expression_deduplicates_pure_text_child_list_replacements() {
        let js = navigation_settle_expression(5_000, "https://a.test/", false);
        assert!(js.contains("textEdited=new WeakSet()"));
        assert!(js.contains("nodeType===3"));
        assert!(js.contains("textEdited.has(r.target)||!textEdited.add(r.target)"));
    }
}
