//! The text of an observed file: an action's totals, marks and calls in order, built from
//! what [`crate::calls::Calls`] recorded. The same calls always give the same text: IDs are
//! replaced by names or by stable placeholders, query values are left out, and nothing
//! depends on wall time.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use crate::calls::{ActionSpan, Call, CallKind, Callee, NetAnswer, NetCall, Stamp, StoreMethod};
use crate::virtual_time::LATENCY_MS;

/// An action whose cost is counted, and the name of its observed file.
#[derive(Clone, Copy, Debug)]
pub struct Action {
    /// The file's name, without `.txt`.
    pub name: &'static str,
    /// What the action is, for the reader of the file.
    pub what: &'static str,
    /// Whether it is a window of time, such as idling in the foreground, rather than one
    /// call: a window has no rounds, and counts its requests per minute.
    pub window: bool,
    /// Whether its store bytes vary from run to run, so that its file leaves them out (see
    /// request_counts.rs, "The observed files").
    pub store_bytes_vary: bool,
}

/// What a file says in place of store bytes that vary from run to run.
const BYTES_VARY: &str = "not compared: they vary from run to run";

/// The names of the IDs a scenario uses, as the harness names them: Pubky IDs by the
/// identity's name, App IDs as `identity/app`.
#[derive(Clone, Debug, Default)]
pub struct Names {
    by_id: BTreeMap<String, String>,
}

impl Names {
    /// Call `id` `name` from now on.
    pub fn add(&mut self, id: String, name: String) {
        self.by_id.insert(id, name);
    }

    /// `path` with each `/`-separated segment that is a known ID replaced by `{name}`, as
    /// the harness writes the paths of its trace.
    pub fn named(&self, path: &str) -> String {
        path.split('/')
            .map(|segment| match self.by_id.get(segment) {
                Some(name) => format!("{{{name}}}"),
                None => segment.to_owned(),
            })
            .collect::<Vec<_>>()
            .join("/")
    }
}

/// Whether `segment` of a path is an ID no name stands for: a record key, a claim key or
/// another long base64url or z-base-32 string. Words of the API, such as `pubky-dispatch`
/// or `identity.json`, are shorter or hold other characters.
fn is_unnamed_id(segment: &str) -> bool {
    segment.len() >= 16
        && segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// Route templates for one action: known IDs by name, other IDs as `{id1}`, `{id2}` in
/// order of first appearance, so that two requests to one record show the same template.
pub struct Routes<'a> {
    names: &'a Names,
    seen: Vec<String>,
}

impl<'a> Routes<'a> {
    /// Routes that name the IDs `names` knows, with no other ID seen yet.
    pub fn new(names: &'a Names) -> Self {
        Self {
            names,
            seen: Vec::new(),
        }
    }

    /// The template of `path` and `query`: the query's keys only, without their values. A
    /// file named for an ID, `<id>.json`, as a Homeserver's app record, is named or
    /// templated by its stem: `{name}.json` or `{id1}.json`.
    pub fn template(&mut self, path: &str, query: &str) -> String {
        let named = self.names.named(path);
        let mut route = named
            .split('/')
            .map(|segment| {
                let (stem, suffix) = segment
                    .strip_suffix(".json")
                    .map_or((segment, ""), |stem| (stem, ".json"));
                if let Some(name) = self.names.by_id.get(stem) {
                    return format!("{{{name}}}{suffix}");
                }
                if !is_unnamed_id(stem) {
                    return segment.to_owned();
                }
                let number = match self.seen.iter().position(|seen| seen == stem) {
                    Some(at) => at + 1,
                    None => {
                        self.seen.push(stem.to_owned());
                        self.seen.len()
                    }
                };
                format!("{{id{number}}}{suffix}")
            })
            .collect::<Vec<_>>()
            .join("/");
        let keys: Vec<&str> = query
            .split('&')
            .filter(|pair| !pair.is_empty())
            .map(|pair| pair.split_once('=').map_or(pair, |(key, _)| key))
            .collect();
        if !keys.is_empty() {
            route.push('?');
            route.push_str(&keys.join("&"));
        }
        route
    }
}

/// The harness's own line of a Dispatch request: its method and path, IDs named, and the
/// name of the service call it routes to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HarnessRequest {
    /// `METHOD path`, as the harness labels it after its caller.
    pub label: String,
    pub call: Option<&'static str>,
}

/// The Dispatch requests of `calls`, as `METHOD path` with IDs named: what the harness
/// labels them.
pub fn dispatch_labels(calls: &[Call], names: &Names) -> Vec<String> {
    calls
        .iter()
        .filter_map(|call| match &call.kind {
            CallKind::Net(net) if net.callee.is_dispatch() => {
                Some(format!("{} {}", net.method, names.named(&net.path)))
            }
            _ => None,
        })
        .collect()
}

/// Check that the decorators' Dispatch requests are the harness's own, one for one, in
/// order. The harness records every Dispatch request of the world; Homeserver requests and
/// the store are outside it, and a signer's requests are outside the decorators unless its
/// own are recorded too ([`crate::lab::Lab::enroll_with_recorded_signer`]), so only Dispatch
/// requests are compared, over actions in which no unrecorded signer sends anything.
pub fn agree(ours: &[String], harness: &[HarnessRequest]) -> Result<(), String> {
    let theirs: Vec<&str> = harness.iter().map(|line| line.label.as_str()).collect();
    if ours.iter().map(String::as_str).eq(theirs.iter().copied()) {
        return Ok(());
    }
    Err(format!(
        "the decorators counted {} Dispatch requests and the harness {}:\n  decorators: {ours:#?}\n  harness: {theirs:#?}",
        ours.len(),
        theirs.len()
    ))
}

/// The rounds `ms` of virtual time take, rounded up.
pub fn rounds(ms: u64) -> u64 {
    ms.div_ceil(LATENCY_MS)
}

/// The text of the observed file of `action`, from its `span` and `calls`. `harness` gives
/// each Dispatch request, in order, the name of its service call. Nothing in it names the
/// backend, so that the backends can share the file where their counts agree.
pub fn render(
    action: &Action,
    span: &ActionSpan,
    calls: &[Call],
    names: &Names,
    harness: &[HarnessRequest],
) -> String {
    let start = span.start;
    let end = span.end.unwrap_or(start);
    let marks = marks(action, calls, start, end);
    let mut out = format!(
        "# Request counts of one action, as Paykit spec 14 measures its targets: written by\n\
         # `cargo test -p paykit-sdk --test request_counts` (see request_counts.rs). Update it\n\
         # only for an intended change, with PAYKIT_WRITE_REQUEST_COUNTS=1, and explain the\n\
         # change in the pull request.\n\n\
         action: {}\nwhat: {}\nlatency: {LATENCY_MS} ms per request\n",
        action.name, action.what
    );
    totals(&mut out, action, calls, start, end);
    marks_section(&mut out, action, calls, &marks, start);
    scanned(&mut out, action, calls);
    in_order(&mut out, action, calls, &marks, names, harness, start, end);
    out
}

/// The requests of `calls`.
fn requests(calls: &[Call]) -> impl Iterator<Item = (&Call, &NetCall)> {
    calls.iter().filter_map(|call| match &call.kind {
        CallKind::Net(net) => Some((call, net)),
        _ => None,
    })
}

/// The answer of `net`, if it came before `end`.
fn answered_by(net: &NetCall, end: Stamp) -> Option<&NetAnswer> {
    net.answer.as_ref().filter(|answer| answer.at.seq < end.seq)
}

/// The `totals` section: requests by callee, rounds or rate, bytes, store calls, timers
/// and rail calls.
fn totals(out: &mut String, action: &Action, calls: &[Call], start: Stamp, end: Stamp) {
    let count = requests(calls).count();
    let by_callee: Vec<String> = Callee::ALL
        .iter()
        .map(|callee| {
            let of_callee = requests(calls)
                .filter(|(_, net)| net.callee == *callee)
                .count();
            format!("{} {of_callee}", callee.name())
        })
        .collect();
    let open = requests(calls)
        .filter(|(_, net)| answered_by(net, end).is_none())
        .count();
    let elapsed = end.ms.saturating_sub(start.ms);
    let _ = write!(
        out,
        "\ntotals\n  requests: {count}\n  requests by callee: {}\n  \
         requests still open at the end: {open}\n  virtual time: {elapsed} ms\n",
        by_callee.join(", ")
    );
    if action.window {
        let long_polls = requests(calls)
            .filter(|(_, net)| net.long_poll_s.is_some())
            .count();
        let _ = writeln!(
            out,
            "  long-polls: {long_polls}, {} per minute\n  other requests: {}",
            per_minute(long_polls, elapsed),
            count - long_polls
        );
    } else {
        let _ = writeln!(out, "  rounds: {}", rounds(elapsed));
    }
    let up: usize = requests(calls).map(|(_, net)| net.up).sum();
    let down: usize = requests(calls)
        .filter_map(|(_, net)| answered_by(net, end).map(|answer| answer.down))
        .sum();
    let _ = writeln!(out, "  wire bytes: up {up}, down {down}");

    // Each method's calls and bytes.
    let mut store: BTreeMap<StoreMethod, (u64, u64)> = BTreeMap::new();
    for call in calls {
        if let CallKind::Store(call) = &call.kind {
            let entry = store.entry(call.method).or_default();
            entry.0 += 1;
            entry.1 += call.bytes;
        }
    }
    let of = |method| store.get(&method).copied().unwrap_or_default();
    let counts: Vec<String> = StoreMethod::ALL
        .iter()
        .map(|method| format!("{} {}", method.name(), of(*method).0))
        .collect();
    let _ = writeln!(out, "  store calls: {}", counts.join(", "));
    let _ = if action.store_bytes_vary {
        writeln!(out, "  store bytes: {BYTES_VARY}")
    } else {
        writeln!(
            out,
            "  store bytes: read {}, scanned {}, written {}",
            of(StoreMethod::Get).1,
            of(StoreMethod::Scan).1,
            of(StoreMethod::Commit).1 + of(StoreMethod::CommitIf).1
        )
    };

    let mut timers = Vec::new();
    let mut rail = Vec::new();
    for call in calls {
        match &call.kind {
            CallKind::Timer { ms, fired } => {
                let fired = fired.is_some_and(|at| at.seq < end.seq);
                timers.push(format!(
                    "{ms} ms ({})",
                    if fired { "fired" } else { "not fired" }
                ));
            }
            CallKind::Rail { method, .. } => rail.push((*method).to_owned()),
            _ => {}
        }
    }
    let _ = writeln!(
        out,
        "  timers armed: {}\n  rail calls: {}",
        list_or_none(&timers),
        list_or_none(&rail)
    );
}

/// The `marks` section: each mark's time, and the rounds and requests up to it.
fn marks_section(
    out: &mut String,
    action: &Action,
    calls: &[Call],
    marks: &[(&str, Stamp)],
    start: Stamp,
) {
    out.push_str("\nmarks\n");
    for (name, at) in marks {
        let before = requests(calls)
            .filter(|(call, _)| call.at.seq < at.seq)
            .count();
        let ms = at.ms.saturating_sub(start.ms);
        let _ = if action.window {
            writeln!(out, "  {name}: {ms} ms, requests {before}")
        } else {
            writeln!(
                out,
                "  {name}: {ms} ms, rounds {}, requests {before}",
                rounds(ms)
            )
        };
    }
}

/// The `store bytes scanned by key family` section: each family's bytes, or only its name
/// where they vary from run to run.
fn scanned(out: &mut String, action: &Action, calls: &[Call]) {
    let mut families: BTreeMap<&str, u64> = BTreeMap::new();
    for call in calls {
        if let CallKind::Store(store) = &call.kind {
            if store.method == StoreMethod::Scan {
                *families.entry(store.family.as_str()).or_default() += store.bytes;
            }
        }
    }
    out.push_str("\nstore bytes scanned by key family\n");
    if families.is_empty() {
        out.push_str("  none\n");
    }
    for (family, bytes) in families {
        let family = if family.is_empty() {
            "(all keys)"
        } else {
            family
        };
        let _ = if action.store_bytes_vary {
            writeln!(out, "  {family}: {BYTES_VARY}")
        } else {
            writeln!(out, "  {family}: {bytes}")
        };
    }
}

/// The `calls in order` section: each request, rail call, timer and mark, one per line,
/// as `<place> | <call>`. A mark comes before a call of the same stamp.
#[allow(clippy::too_many_arguments)] // Each is a separate input of the one section.
fn in_order(
    out: &mut String,
    action: &Action,
    calls: &[Call],
    marks: &[(&str, Stamp)],
    names: &Names,
    harness: &[HarnessRequest],
    start: Stamp,
    end: Stamp,
) {
    out.push_str("\ncalls in order\n");
    let mut routes = Routes::new(names);
    let mut services = harness.iter().map(|line| line.call);
    let mut lines: Vec<((u64, bool), String)> = Vec::new();
    for call in calls {
        let ms = call.at.ms.saturating_sub(start.ms);
        let line = match &call.kind {
            CallKind::Net(net) => {
                let service = if net.callee.is_dispatch() {
                    services.next().flatten()
                } else {
                    None
                };
                let place = if action.window {
                    format!("{ms} ms")
                } else {
                    format!("round {}, {ms} ms", ms / LATENCY_MS + 1)
                };
                format!(
                    "  {place} | {}",
                    request_line(net, &mut routes, service, end)
                )
            }
            CallKind::Rail { method, .. } => format!("  {ms} ms | rail {method}"),
            CallKind::Timer { ms: armed, .. } => format!("  {ms} ms | timer {armed} ms armed"),
            CallKind::Store(_) => continue,
        };
        lines.push(((call.at.seq, true), line));
    }
    for (name, at) in marks {
        let ms = at.ms.saturating_sub(start.ms);
        lines.push(((at.seq, false), format!("  {ms} ms | mark {name}")));
    }
    lines.sort_by_key(|(place, _)| *place);
    for (_, line) in lines {
        out.push_str(&line);
        out.push('\n');
    }
}

/// The marks of an action (see request_counts.rs, "Marks"), in order: `start`; for a
/// payment, `money_can_move` when the rail's `pay` is entered; `user_sees_result` when
/// `pay` returns, or when the call returns for an action that pays nothing; and
/// `background_done` when the call returns. A window has `start` and `background_done`.
pub fn marks(
    action: &Action,
    calls: &[Call],
    start: Stamp,
    end: Stamp,
) -> Vec<(&'static str, Stamp)> {
    let mut marks = vec![("start", start)];
    if !action.window {
        let pay = calls.iter().find_map(|call| match &call.kind {
            CallKind::Rail {
                method: "pay",
                returned,
            } => Some((call.at, *returned)),
            _ => None,
        });
        if let Some((entered, _)) = pay {
            marks.push(("money_can_move", entered));
        }
        let seen = pay.and_then(|(_, returned)| returned).unwrap_or(end);
        marks.push(("user_sees_result", seen));
    }
    marks.push(("background_done", end));
    marks
}

/// One request's line: who sent it to whom, its route, and its answer.
fn request_line(
    net: &NetCall,
    routes: &mut Routes<'_>,
    service: Option<&'static str>,
    end: Stamp,
) -> String {
    let mut line = format!(
        "{} -> {} {} {}",
        net.caller,
        net.callee.name(),
        net.method,
        routes.template(&net.path, &net.query)
    );
    if let Some(service) = service {
        let _ = write!(line, " [{service}]");
    }
    if let Some(seconds) = net.long_poll_s {
        let _ = write!(line, " (held up to {seconds} s)");
    }
    if net.first_send {
        line.push_str(" (first send)");
    }
    let _ = match answered_by(net, end) {
        Some(answer) => write!(
            line,
            " -> {}, up {}, down {}",
            answer.outcome, net.up, answer.down
        ),
        None => write!(line, " -> open at the end, up {}", net.up),
    };
    line
}

fn list_or_none<T: AsRef<str>>(items: &[T]) -> String {
    if items.is_empty() {
        "none".to_owned()
    } else {
        items
            .iter()
            .map(AsRef::as_ref)
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// `count` events in `ms` milliseconds, per minute, to one decimal place.
fn per_minute(count: usize, ms: u64) -> String {
    if ms == 0 {
        return "0.0".to_owned();
    }
    let tenths = (count as u64 * 600_000).div_ceil(ms);
    format!("{}.{}", tenths / 10, tenths % 10)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calls::StoreCall;

    fn names() -> Names {
        let mut names = Names::default();
        names.add("payerpubkyid0000000000000000".into(), "payer".into());
        names.add("sellerpubkyid000000000000000".into(), "seller".into());
        names
    }

    fn stamp(seq: u64, ms: u64) -> Stamp {
        Stamp { seq, ms }
    }

    fn request(seq: u64, ms: u64, callee: Callee, method: &str, path: &str) -> Call {
        Call {
            action: Some(0),
            at: stamp(seq, ms),
            kind: CallKind::Net(NetCall {
                caller: "wallet".into(),
                callee,
                method: method.into(),
                path: path.into(),
                query: String::new(),
                long_poll_s: None,
                first_send: false,
                up: 10,
                answer: Some(NetAnswer {
                    at: stamp(seq + 100, ms + LATENCY_MS),
                    outcome: "200".into(),
                    down: 20,
                }),
            }),
        }
    }

    const PAY: Action = Action {
        name: "pay",
        what: "a payment",
        window: false,
        store_bytes_vary: false,
    };

    #[test]
    fn test_request_counts_routes_name_ids_and_drop_query_values() {
        let names = names();
        let mut routes = Routes::new(&names);
        let record = "woW27lp5Fg8ANDtZ4rHsaY1Qx5C_aHNEdIt1PnYpD98";
        let other = "bSNFpFIDg6yXML06Lzuunh14V98NsEBiKKOUgJyp6qs";
        assert_eq!(
            routes.template(
                &format!("/v1/payerpubkyid0000000000000000/records/{record}"),
                ""
            ),
            "/v1/{payer}/records/{id1}"
        );
        assert_eq!(
            routes.template(
                &format!("/v1/payerpubkyid0000000000000000/claims/{other}"),
                ""
            ),
            "/v1/{payer}/claims/{id2}"
        );
        // The same record again keeps its placeholder.
        assert_eq!(
            routes.template(
                &format!("/v1/payerpubkyid0000000000000000/records/{record}"),
                ""
            ),
            "/v1/{payer}/records/{id1}"
        );
        assert_eq!(
            routes.template(
                "/v1/sellerpubkyid000000000000000/feed",
                "after=AAAA&limit=50&wait"
            ),
            "/v1/{seller}/feed?after&limit&wait"
        );
    }

    #[test]
    fn test_request_counts_routes_keep_the_words_of_the_api() {
        let names = names();
        let mut routes = Routes::new(&names);
        let path = "/payerpubkyid0000000000000000/pub/pubky-dispatch/v1/identity.json";
        assert_eq!(
            routes.template(path, ""),
            "/{payer}/pub/pubky-dispatch/v1/identity.json"
        );
        // A short segment that is not a known name is kept as it is.
        assert_eq!(routes.template("/v1/enroll", ""), "/v1/enroll");
    }

    #[test]
    fn test_request_counts_routes_name_the_id_of_a_json_file() {
        let mut names = names();
        names.add("wq9ipbano93d4tz3ymgjrks16r".into(), "seller/shop".into());
        let mut routes = Routes::new(&names);
        let apps = "/sellerpubkyid000000000000000/pub/pubky-dispatch/v1/apps";
        assert_eq!(
            routes.template(&format!("{apps}/wq9ipbano93d4tz3ymgjrks16r.json"), ""),
            "/{seller}/pub/pubky-dispatch/v1/apps/{seller/shop}.json"
        );
        // An ID no name stands for is a placeholder, the same one for the same ID.
        let unnamed = "ybndrfg8ejkmcpqxot1uwisza3";
        assert_eq!(
            routes.template(&format!("{apps}/{unnamed}.json"), ""),
            "/{seller}/pub/pubky-dispatch/v1/apps/{id1}.json"
        );
        assert_eq!(
            routes.template(
                &format!("/v1/payerpubkyid0000000000000000/records/{unnamed}"),
                ""
            ),
            "/v1/{payer}/records/{id1}"
        );
        // A file named by a word of the API keeps its name.
        assert_eq!(
            routes.template(&format!("{apps}/signer-backup.json"), ""),
            "/{seller}/pub/pubky-dispatch/v1/apps/signer-backup.json"
        );
    }

    #[test]
    fn test_request_counts_render_counts_rounds_and_marks() {
        let names = names();
        let payer = "/v1/payerpubkyid0000000000000000";
        let seller = "/v1/sellerpubkyid000000000000000";
        let calls = vec![
            request(1, 0, Callee::OwnDispatch, "GET", &format!("{payer}/allow")),
            // Two requests sent together share round 2.
            request(2, 80, Callee::OwnDispatch, "POST", &format!("{payer}/ops")),
            request(
                3,
                80,
                Callee::PeerDispatch,
                "GET",
                &format!("{seller}/identity"),
            ),
            Call {
                action: Some(0),
                at: stamp(4, 160),
                kind: CallKind::Rail {
                    method: "pay",
                    returned: Some(stamp(5, 160)),
                },
            },
            Call {
                action: Some(0),
                at: stamp(6, 160),
                kind: CallKind::Store(StoreCall {
                    method: StoreMethod::Scan,
                    family: "p/paykit/j/".into(),
                    bytes: 7,
                    entries: 1,
                }),
            },
            request(
                7,
                160,
                Callee::PeerDispatch,
                "POST",
                &format!("{seller}/inbox"),
            ),
        ];
        let span = ActionSpan {
            start: stamp(0, 0),
            end: Some(stamp(200, 240)),
        };
        let harness = [
            HarnessRequest {
                label: "GET /v1/{payer}/allow".into(),
                call: Some("get_allow"),
            },
            HarnessRequest {
                label: "POST /v1/{payer}/ops".into(),
                call: Some("ops"),
            },
        ];
        let text = render(&PAY, &span, &calls, &names, &harness);
        for expected in [
            "  requests: 4\n",
            "  requests by callee: own-dispatch 2, peer-dispatch 2, own-homeserver 0, peer-homeserver 0\n",
            "  rounds: 3\n",
            "  wire bytes: up 40, down 80\n",
            "  store calls: get 0, scan 1, commit 0, commit_if 0, acquire 0\n",
            "  rail calls: pay\n",
            "  money_can_move: 160 ms, rounds 2, requests 3\n",
            "  user_sees_result: 160 ms, rounds 2, requests 3\n",
            "  background_done: 240 ms, rounds 3, requests 4\n",
            "  p/paykit/j/: 7\n",
            "  round 1, 0 ms | wallet -> own-dispatch GET /v1/{payer}/allow [get_allow] -> 200, up 10, down 20\n",
            "  round 2, 80 ms | wallet -> peer-dispatch GET /v1/{seller}/identity -> 200, up 10, down 20\n",
            "  160 ms | mark money_can_move\n  160 ms | rail pay\n  160 ms | mark user_sees_result\n",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in:\n{text}");
        }
    }

    #[test]
    fn test_request_counts_render_shows_a_request_still_open() {
        let names = names();
        let mut open = request(
            1,
            0,
            Callee::OwnDispatch,
            "GET",
            "/v1/payerpubkyid0000000000000000/feed",
        );
        if let CallKind::Net(net) = &mut open.kind {
            net.answer = None;
        }
        let span = ActionSpan {
            start: stamp(0, 0),
            end: Some(stamp(5, 0)),
        };
        let text = render(&PAY, &span, &[open], &names, &[]);
        assert!(
            text.contains("  requests still open at the end: 1\n"),
            "{text}"
        );
        assert!(text.contains("-> open at the end, up 10"), "{text}");
        assert!(text.contains("  rounds: 0\n"), "{text}");
    }

    #[test]
    fn test_request_counts_agree_accepts_the_same_requests() {
        let ours = vec!["GET /v1/{payer}/feed".to_owned()];
        let harness = [HarnessRequest {
            label: "GET /v1/{payer}/feed".into(),
            call: Some("feed"),
        }];
        assert_eq!(agree(&ours, &harness), Ok(()));
    }

    #[test]
    fn test_request_counts_agree_refuses_a_request_the_harness_lacks() {
        let ours = vec![
            "GET /v1/{payer}/feed".to_owned(),
            "POST /v1/{payer}/ops".to_owned(),
        ];
        let harness = [HarnessRequest {
            label: "GET /v1/{payer}/feed".into(),
            call: Some("feed"),
        }];
        let error = agree(&ours, &harness).expect_err("a missing request was accepted");
        assert!(
            error.contains("the decorators counted 2 Dispatch requests and the harness 1"),
            "{error}"
        );
    }

    #[test]
    fn test_request_counts_per_minute_rounds_up_to_a_tenth() {
        assert_eq!(per_minute(24, 602_000), "2.4");
        assert_eq!(per_minute(0, 0), "0.0");
        assert_eq!(per_minute(1, 60_000), "1.0");
    }
}
