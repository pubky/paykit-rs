# Request counts

Paykit spec 14 sets performance targets for each user action, such as sending a request or
paying one, and measures them by counting requests. The `request_counts` test target runs
each action in a test world and records every request it sends, in order: to which Dispatch
or Homeserver, which route, in which round, and how many bytes went each way. It also
records the state store calls, the timers and the payment rail calls. Each action's record
is committed as a text file under `observed/`. Every run compares what it counts with those
files, and checks each action against its spec 14 target in `targets.rs`. So a change that
adds a request or a round to an action fails the test, and the failure names the call.

The module docs of `../request_counts.rs` explain how the counting works; this page is the
practical guide.

## Run it

Without PostgreSQL, only the scripted Dispatch runs, and the service half is skipped:

```text
cargo test -p paykit-sdk --test request_counts
```

With PostgreSQL, each scenario also runs on the Dispatch service. The database user must be
allowed to `CREATE DATABASE`: each test creates a database of its own and drops it.

```text
PUBKY_DISPATCH_TEST_DATABASE_URL=postgres://user:password@127.0.0.1:5432/postgres \
    cargo test -p paykit-sdk --test request_counts
```

CI runs it with PostgreSQL, so both backends run, and also sets `PUBKY_DISPATCH_REQUIRE_DB=1`,
which fails the run when the database can't be reached. Don't set it without the URL: then
every scenario fails.

To run one scenario, add part of its test name, for example `sending_and_receiving`. To
write the summary table CI shows, name a file to append it to:

```text
PAYKIT_REQUEST_COUNTS_SUMMARY=/tmp/request-counts.md cargo test -p paykit-sdk --test request_counts summary
```

## Read an observed file

This is `observed/send_request_warm.txt`, a shop sending a request to a payer it has sent to
before:

```text
action: send_request_warm
what: the shop sends a request to a payer it has sent to before
latency: 80 ms per request
```

The file's name, what the action is, and the virtual time each request takes (see below).
The four `#` lines above them in the file say how the file was made.

```text
totals
  requests: 2
  requests by callee: own-dispatch 1, peer-dispatch 1, own-homeserver 0, peer-homeserver 0
  requests still open at the end: 0
  virtual time: 160 ms
  rounds: 2
  wire bytes: up 5640, down 1327
  store calls: get 94, scan 39, commit 9, commit_if 0, acquire 0
  store bytes: read 12525, scanned 44578, written 45472
  timers armed: none
  rail calls: none
```

Two requests: one to the shop's own Dispatch, one to the payer's. Both finished before the
action ended. They took 160 ms of virtual time, which is 2 rounds. Request and answer bodies
together were 5640 bytes sent and 1327 received. Then the calls to the app's local state
store, by method, and the bytes they read, scanned and wrote. The action armed no timer and
made no payment rail call.

```text
marks
  start: 0 ms, rounds 0, requests 0
  user_sees_result: 160 ms, rounds 2, requests 2
  background_done: 160 ms, rounds 2, requests 2
```

The cost up to each named moment: when the user sees the result, and when the background
follow-ups are done. A payment also has `money_can_move`, when the rail's `pay` starts.

Next, `store bytes scanned by key family` splits the scanned bytes by key prefix, such as
`chain/`, to spot a scan that grows.

```text
calls in order
  0 ms | mark start
  round 1, 0 ms | shop -> own-dispatch POST /v1/{seller}/ops [ops] -> 200, up 4616, down 1209
  round 2, 80 ms | shop -> peer-dispatch POST /v1/{payer}/inbox?apps_version [append] -> 200, up 1024, down 118
  160 ms | mark user_sees_result
  160 ms | mark background_done
```

Every request in order: the round and the virtual time it was sent at, the app that sent it,
where it went, the method and route (IDs show as names such as `{payer}` or placeholders
such as `{id1}`), the Dispatch call name in brackets, the answer's status, and its bytes up
and down. Here the shop writes its own record, and only then appends to the payer's inbox.
Spec 14 wants both in one round, so `targets.rs` records this action as a known gap.

`observed/service/` holds an action's file for the Dispatch service only where the
service's answers differ in bytes; diff it with the file of the same name. `observed/growth/`
holds the cost of the same actions at two sizes of wallet history.

## Rounds and virtual time

A round is one sequential network round trip: requests sent together, in parallel, share a
round, and a request that waits for another's answer starts a new one. The scripted Dispatch
answers at once, so wall time can't show which requests overlapped. Instead every request
takes a fixed 80 ms on a virtual clock, which moves only when everything is waiting and
every request sent has its answer. A request sent is always delivered, even when the app
stops waiting for it, as over a network. An action's rounds are its virtual time divided by
80 ms. This keeps the counts the same on
every machine and every run, so they can be compared exactly.

## When it fails

A failure names the action, each call added or removed, and the changed lines (`-` is the
committed file, `+` is this run). A failure against the targets says which ceiling or known
gap the action's cost no longer matches.

1. If the change wasn't meant to cost more, fix the code.
2. If it was meant, write the files again, with the test database, and commit them:

   ```text
   PAYKIT_WRITE_REQUEST_COUNTS=1 PUBKY_DISPATCH_TEST_DATABASE_URL=<url> \
       cargo test -p paykit-sdk --test request_counts
   ```

   Without the database it refuses and writes nothing, the growth files included. A
   scenario that fails writes none of its files. A scenario that writes its files and then
   misses a target still fails, after both backends wrote their files: when a known gap
   closed or shrank, update its row in `targets.rs` in the same pull request.

   Then add a `Performance impact` entry to the pull request: which action changed, by how
   many requests and rounds, and why.

Never write the files again, or edit a target, only to make CI pass.

## What a pull request shows

A pull request that writes the files again passes, so CI also compares them with the base
branch's copy. On a pull request the Tests job copies the base branch's `observed/` folder
out of the merge commit's first parent and sets two variables for the run:

- `PAYKIT_REQUEST_COUNTS_BASE` names that copy, in the same layout as `observed/`. A file it
  lacks is one the base branch has no record of.
- `PAYKIT_REQUEST_COUNTS_ANNOTATIONS` names a file the run writes GitHub annotations to, one
  workflow command per line, which the step then prints.

Each file that differs is listed under "Changed against the base branch" in the job summary,
after the table of counts. For an action, the list gives its requests and rounds on the base
branch and on the pull request, up to the mark it is judged at and until its background work
is done. The annotations are:

- a warning where any of those counts rose, or where one of the two files lacks a count;
- a warning where a file the base branch has is gone, or where a growth file changed: read
  its diff;
- a notice where the counts fell or stayed the same;
- one notice that counts the files recorded for the first time.

The Dispatch service's text of an action is its file under `observed/service/`, or, where
there is none, the shared file. That text is compared the same way, and its annotation says
"on the Dispatch service". A service file that appears or goes away is a change only where
that text changed. A service change is left out where the shared file changed in the same
way, and an action removed altogether gets one warning, for its shared file.

GitHub shows 10 annotations of each level per step, so the run writes at most 9 of each and
then one more that says how many are left out; the job summary lists them all. None of this
fails the job. Without `PAYKIT_REQUEST_COUNTS_BASE` the run writes the table alone, as
before. To see it locally, point the variable at a copy of another branch's folder:

```text
mkdir -p /tmp/base
git archive origin/master:paykit-sdk/tests/request_counts/observed | tar -x -f - -C /tmp/base
PAYKIT_REQUEST_COUNTS_BASE=/tmp/base PAYKIT_REQUEST_COUNTS_SUMMARY=/tmp/request-counts.md \
    PAYKIT_REQUEST_COUNTS_ANNOTATIONS=/tmp/annotations.txt \
    cargo test -p paykit-sdk --test request_counts summary
```

## The targets table and known gaps

`targets.rs` has one row per action: the ceiling spec 14 sets for it, in requests and rounds
up to the mark it is judged at (for a payment, until money can move), or the reason the spec
sets none. Each row quotes the spec. Where the code costs more than the ceiling today, the
row records that cost as a known gap, with the reason and the tracking issue, if there is
one. The test fails when the gap gets worse: the requests or the rounds go above both the
recorded cost and the ceiling, or the cost rises above the recorded one with neither the
requests nor the rounds lower. It also fails when the cost changes in any other way, so the
row is updated in the pull request that improved it. That includes a trade-off within the
ceiling, as an axis may grow up to its ceiling while the other improves: with a ceiling of
6 requests in 2 rounds and a gap of 5 in 5, a cost of 6 in 3 is a gap that shrank, while 6
in 5 is one that got worse.

A row changes only when Paykit spec 14 changes, or when a known gap closes or shrinks.

`GROWTH_GAPS` in `growth.rs` lists the actions on a single record whose store work still
grows with the wallet's history, with their store calls and entries at a small and at a
large history. The difference between the two is the growth. It may only shrink: no action
is added to the list, and a larger difference is fixed in the code. The part that is the
same at both sizes is a cost like those in the observed files: when it changes, update the
entry and give the old and the new numbers, and the reason, under `Performance impact`.

## Outside the count

- The signer's requests, except in `approve_app`.
- Homeserver traffic the app doesn't make, and the services' own work.
- Compute and wall time: a count says how many requests and rounds an action needs, not how
  long its code runs.
- Idling on the Dispatch service: `idle_foreground_10_minutes` runs on the scripted backend
  only, because the service holds each feed read on a real timer. `SCRIPTED_ONLY` in
  `targets.rs` lists such actions, and the scenarios read it to skip the service. None of
  them has a file under `observed/service/`.
