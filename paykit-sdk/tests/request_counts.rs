//! Request counts: what each user action costs on the network and in the store, counted the
//! way Paykit spec 14 measures its performance targets ("Targets are measured by counting
//! requests per action"). Each action's cost is kept in a committed text file, and every run
//! compares its counts with that file, so a change that adds a request or a sequential round
//! to an action fails here, and the file's diff shows which call it added.
//!
//! `request_counts/README.md` is the practical guide: how to run this target with and
//! without PostgreSQL, a walk through one observed file, and what to do when it fails.
//!
//! # What is counted
//!
//! A Paykit app takes its collaborators as trait objects: the Dispatch client's
//! [`pubky_dispatch_client::app::AppEnv`] holds its transport, its store and its Homeserver
//! reader and writer, and the SDK takes a payment method ([`paykit_sdk::Rail`]) and a timer
//! ([`paykit_sdk::Timer`]). Each test app here gets every one of them wrapped in a recording
//! decorator (`decorators.rs`): a small type that implements the same trait, notes each call,
//! and forwards it. For each action this gives:
//!
//! - each request, in order: who it went to (the app's own Dispatch, a counterparty's
//!   Dispatch, its own Homeserver or another identity's), its method and route, with IDs
//!   replaced by names or by placeholders such as `{id1}`, the round it ran in, and the bytes
//!   of its body sent and received;
//! - the store calls, by method (`get`, `scan`, `commit`, `commit_if`, `acquire`), the bytes
//!   they read, scanned and wrote, and the bytes scanned per key family (`dir/`,
//!   `p/paykit/j/`);
//! - the timers the app armed, and the calls to the payment method.
//!
//! # Both backends
//!
//! Each scenario runs on both backends, each on a fresh world: the client's scripted Dispatch
//! services and the Dispatch service on PostgreSQL, as the journeys do, and a failure names
//! its backend. The service backend needs `PUBKY_DISPATCH_TEST_DATABASE_URL`. Without it the
//! service run is skipped, as in the other service tests, unless `PUBKY_DISPATCH_REQUIRE_DB`
//! is set, which CI sets; with it, a database that can't be reached fails the test. Four
//! counts are the scripted backend's only: the growth with history (`growth.rs`), the
//! growth with earlier Allowance payments (`allowance_growth.rs`), the read of one request
//! (`one_request_growth.rs`) and the idle window (see "Outside the count").
//!
//! # Rounds and the virtual clock
//!
//! A round is one sequential network round trip. The scripted Dispatch answers at once, so
//! wall time can't show which requests overlapped. Instead every request takes a fixed 80 ms
//! on the world's own test clock (`virtual_time.rs`), the host's timer sleeps on that same
//! clock, and the clock only moves when everything is waiting. Requests sent together then
//! end together and share a round, and an action's rounds are the virtual time it took
//! divided by 80 ms. The timer has to be on the same clock: the SDK races the payee's
//! Dispatch lookup against a 2 s timer, and a timer that fires at once, or a real sleep
//! against a clock that stands still, changes which side wins.
//!
//! The service does real work for each request, on a task of its own and in PostgreSQL, so
//! "everything is waiting" has one more condition there: no request is in flight. Each
//! request goes to a task of its own (`decorators.rs` says which can't), and the clock moves
//! only once every request sent has its answer, whether or not the caller is polling it; its
//! 80 ms count from when it was sent. A request sent is always delivered, even when the app
//! drops it before its answer, as over a network. The service's answers then come at the same virtual times as the scripted ones, and
//! the files hold the same rounds and marks for both.
//!
//! # Marks
//!
//! Each action is bracketed by named marks, so its time can later be read off the same way:
//! `start`; for a payment, `money_can_move`, when the rail's `pay` is entered;
//! `user_sees_result`, when `pay` returns, or when the call returns for an action that pays
//! nothing; and `background_done`, when the call returns with its follow-ups done. Each
//! mark shows the virtual time, the rounds and the requests up to it.
//!
//! # Agreement with the harness
//!
//! The harness's `World` records every Dispatch request of the world itself. For each action
//! the decorators' Dispatch requests must be the harness's own, one for one and in order;
//! the files take the service call names (`[append]`, `[get_claim]`) from the harness. The
//! harness doesn't see Homeserver requests, so those are checked only by the Homeserver's
//! own count of `identity.json` reads. Both are read at the start of the action and at its
//! end, each time only once every request sent on a task of its own has its answer, at no
//! cost in virtual time: a request the action sent and didn't wait for is still seen within
//! the action, and one a step before it sent is seen before it.
//!
//! # The observed files
//!
//! `request_counts/observed/<action>.txt` holds one action each: its totals, its marks, the
//! bytes it scanned per key family and then its calls in order, one per line. A run compares
//! its text with the file exactly: the requests, their order, rounds and wire bytes, and the
//! store call counts and bytes. On a mismatch the test names each call added or removed and
//! shows the changed lines.
//!
//! Both backends' runs match that one file. Where the service answers differently, the
//! service has a file of its own, `request_counts/observed/service/<action>.txt`, and a diff
//! of the two files shows the difference. The service's refusals carry a longer `message`
//! than the scripted Dispatch's (a `404` to a claim read, a `403` to a sender not admitted),
//! so the actions that meet one have their own service file: their requests, statuses and
//! rounds are the same, and only those answers' bytes, and the store bytes of a refusal the
//! app keeps, differ.
//!
//! Nothing in a file depends on wall time or on the random values a run makes: record and
//! claim keys in routes show as placeholders, a query shows only its keys, and every byte
//! count of these actions is the same in every run on either backend. One source of
//! variation lies outside them: a payee crediting a settlement stores the settlement's bucket
//! number (Paykit wire 1.5), derived from the random settlement ID, as a decimal, so its
//! store bytes vary by a byte or two between runs. And a value that holds random bytes as a
//! JSON array of numbers, as the state of a Private Payment List, of an Allowance or of the
//! signer does, varies in length. An action whose store bytes vary so says
//! `store_bytes_vary` (`report.rs`): its file shows its store calls and the key families it
//! scanned, and leaves out their bytes, "not compared: they vary from run to run".
//!
//! Fix the code that changed a count; if the change is intended, write the files again with
//!
//! ```text
//! PAYKIT_WRITE_REQUEST_COUNTS=1 PUBKY_DISPATCH_TEST_DATABASE_URL=<url> \
//!     cargo test -p paykit-sdk --test request_counts
//! ```
//!
//! and explain the change in the pull request. Never write them again only to make CI pass.
//! Writing needs the test database: it writes both backends' files, and without the database
//! it refuses before writing any. The growth with history refuses too, though it runs on
//! the scripted backend only, so the rule is the same for every file. A scenario that fails
//! writes none of its files. One that wrote them and then missed a target still has the
//! service write its own, so they never stay behind the shared ones.
//!
//! # The spec's targets
//!
//! Each action also has a row in `request_counts/targets.rs`: the ceiling Paykit spec 14 sets
//! for it, in requests and sequential rounds up to the mark the spec judges (for a payment,
//! until money can move), or the reason the spec sets none. Every run checks each action
//! against its row, writing the files included. Where the code costs more than the spec
//! allows today, the row records the cost as a known gap. The check fails when its requests
//! or its rounds grow above both the recorded cost and the ceiling, and also when the cost
//! changes in any other way: the gap closed or shrank, so the row is updated with the change
//! that closed it.
//!
//! # The summary table
//!
//! `request_counts/summary.rs` builds a Markdown table of every action in the targets
//! table: its requests and rounds up to the mark it is judged at, or, for an action that
//! counts background work, until that work is done, as its observed file holds them, its
//! spec ceiling and whether it has a known gap. A run with
//! `PAYKIT_REQUEST_COUNTS_SUMMARY` set to a file's path appends the table to that file; CI
//! points it at the step summary of its run.
//!
//! On a pull request, CI also copies the base branch's `observed/` folder out and names it in
//! `PAYKIT_REQUEST_COUNTS_BASE`: `request_counts/base.rs` then adds a section to the table
//! that lists each file that differs from that copy, and writes GitHub annotations to the
//! file `PAYKIT_REQUEST_COUNTS_ANNOTATIONS` names, a warning where an action got more
//! expensive or a record is gone, a notice for any other change.
//!
//! # Cache states
//!
//! What an action costs depends on what the app holds and on how much time has passed (Paykit
//! spec 14): a new peer or a warm one, copies of the peer's `identity.json` or of the lists
//! older than 10 minutes, no service time taken in the last minute, a recipient that rotated
//! its receive key, a handle just loaded. `request_counts/cache_states.rs` counts sending,
//! receiving and paying in each of these states that changes them, and each action's `what:`
//! line states its clock schedule.
//!
//! # Growth with history
//!
//! What sending, receiving and paying a request cost must not grow with the wallet's
//! history. `request_counts/growth.rs` counts them, and `Paykit::load`, at a history of N
//! and of 8N items on three axes, records held, messages sent and payment journal entries,
//! and checks that their requests and rounds stay the same and that the store work of an
//! action on one record doesn't grow with unrelated history, a known growth recorded as
//! such. Its files are `request_counts/observed/growth/<action>.txt`.
//! `request_counts/allowance_growth.rs` pays six requests one after another under one
//! Allowance and checks that from the second on, each costs the same requests, rounds and
//! claim reads before money moves, whatever was paid under it before (Paykit spec 8.3, 14);
//! it writes no file. `request_counts/one_request_growth.rs` reads one one-time request with
//! 2 and with 16 requests held, checks that the store calls and the entries they read are the
//! same, and writes no file either.
//! `request_counts/many_at_once.rs` makes one call for 1, 20 and 70 contacts, and checks how
//! many requests and rounds adding, removing, sharing lists and withdrawing them take, and that
//! the store calls of one contact don't grow with the others. It writes no file either.
//!
//! # The other journeys
//!
//! `request_counts/journeys.rs` counts the rest of a wallet's journeys: public Payment
//! Endpoints published and paid, with and without the payee's Dispatch lookup and with the
//! payer's own Dispatch unreachable; a Private Payment List published; an Allowance
//! proposed, accepted and paid under, once and for a Billing Period; the payer's follow-ups
//! until the receipt is visible; a restore; and an app's enrolment, its signer's approval
//! counted too (`approve_app`). It also counts the join of an app that publishes its app
//! record, and a payee with three apps whose public endpoints are read and then paid.
//!
//! # Outside the count
//!
//! - The signer's requests, but for `approve_app`: approving an app and the identity's own
//!   management go through the signer, not the app, and happen before the measured
//!   actions.
//! - Homeserver traffic the app doesn't make, such as the signer's writes of
//!   `identity.json`, and the work of the services themselves.
//! - Compute and wall time: a count says how many requests and rounds an action needs, not
//!   how long its code runs.
//! - Idling in the foreground on the service backend: its feed reads ask the Dispatch to hold
//!   them (Dispatch wire 7.4.4), and the service holds one on a real timer, up to 25 s, which
//!   the virtual clock can't move. The 10 minute window would take 10 minutes of wall time,
//!   so `idle_foreground_10_minutes` is counted on the scripted backend only, and a run on the
//!   service fails at once if any other action sends such a read.
#![recursion_limit = "256"]

#[path = "request_counts/allowance_growth.rs"]
mod allowance_growth;
#[path = "request_counts/base.rs"]
mod base;
#[path = "request_counts/cache_states.rs"]
mod cache_states;
#[path = "request_counts/calls.rs"]
mod calls;
#[path = "request_counts/decorators.rs"]
mod decorators;
#[path = "request_counts/growth.rs"]
mod growth;
#[path = "request_counts/journeys.rs"]
mod journeys;
#[path = "request_counts/lab.rs"]
mod lab;
#[path = "request_counts/many_at_once.rs"]
mod many_at_once;
#[path = "request_counts/names.rs"]
mod names;
#[path = "request_counts/observed.rs"]
mod observed;
#[path = "request_counts/one_request_growth.rs"]
mod one_request_growth;
#[path = "request_counts/report.rs"]
mod report;
#[path = "request_counts/scenarios.rs"]
mod scenarios;
#[path = "request_counts/summary.rs"]
mod summary;
#[path = "request_counts/targets.rs"]
mod targets;
#[path = "request_counts/virtual_time.rs"]
mod virtual_time;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
