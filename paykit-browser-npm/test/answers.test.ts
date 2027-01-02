import assert from "node:assert/strict";
import { test } from "node:test";
import type * as paykit from "../src/index.js";
import type {
  Amount,
  OneTimeRequest,
  WalletError,
  WalletEvent,
  WalletReceiveReport,
} from "../src/index.js";
import * as samples from "./answers.gen.js";
import { same, type Unseen } from "./typing.js";

// answers.gen.ts compiles only if each sample has the type of its list, with every member and no other.
// The tests here hold the types to the samples. Most of them fail where they are compiled.

type SampleTypes = samples.SampleTypes;
type Sample<List extends keyof SampleTypes> = (typeof samples)[List][number];

/** The names that the member `Member` has in the samples of a list. */
type Names<List extends keyof SampleTypes, Member extends PropertyKey> = Extract<
  Sample<List>,
  Record<Member, unknown>
>[Member];

type EventOf<Kind> = Extract<WalletEvent, { kind: Kind }>;

type UnseenInLists = { [List in keyof SampleTypes]: Unseen<SampleTypes[List], Sample<List>> };

/** Compiles only if no list leaves anything unseen. An error names the list and what it lacks. */
function complete(unseen: Record<keyof SampleTypes, never>): string[] {
  return Object.keys(unseen);
}

function onlyNumber(value: number): number {
  return value;
}

test("the types allow nothing that the wallet never gives", () => {
  assert.deepEqual(complete({} as UnseenInLists), []);
});

test("every list of samples is checked", () => {
  assert(same<keyof SampleTypes, keyof typeof samples>(true));
});

test("the types have exactly the names that the wallet gives", () => {
  const checks = [
    same<WalletError["kind"], Names<"walletErrors", "kind">>(true),
    same<WalletError["quotaLimit"], Names<"walletErrors", "quotaLimit">>(true),
    same<WalletError["settlementWarning"], Names<"walletErrors", "settlementWarning">>(true),
    same<paykit.RefusalEvidence["kind"], Names<"refusalEvidence", "kind">>(true),
    same<paykit.Divergence["collection"], Names<"divergences", "collection">>(true),
    same<paykit.MessageDelivery["kind"], Names<"messageDeliveries", "kind">>(true),
    same<paykit.CursorStatus["kind"], Names<"cursorStatuses", "kind">>(true),
    same<paykit.FeedEnd, Sample<"feedEnds">>(true),
    same<WalletEvent["family"], Names<"walletEvents", "family">>(true),
    same<WalletEvent["kind"], Names<"walletEvents", "kind">>(true),
    same<EventOf<"RecordBaseUnread">["cause"], Names<"walletEvents", "cause">>(true),
    same<EventOf<"ListsUnverified">["leftOut"], Names<"walletEvents", "leftOut">>(true),
    same<paykit.WalletRecoveryNotice["reason"], Names<"walletRecoveryNotices", "reason">>(true),
    same<paykit.DropReason["kind"], Names<"dropReasons", "kind">>(true),
    same<paykit.WaitingReason["kind"], Names<"waitingReasons", "kind">>(true),
    same<paykit.DispatchAlarm["kind"], Names<"dispatchAlarms", "kind">>(true),
    same<paykit.CertificateRefusal["kind"], Names<"certificateRefusals", "kind">>(true),
    same<paykit.WalletNotice["kind"], Names<"walletNotices", "kind">>(true),
    same<paykit.WalletNotice["requestCount"], Names<"walletNotices", "requestCount">>(true),
    same<paykit.NoticeSubject["kind"], Names<"noticeSubjects", "kind">>(true),
    same<paykit.StopSubject["kind"], Names<"stopSubjects", "kind">>(true),
    same<paykit.KeptPeer, Sample<"keptPeers">>(true),
    same<paykit.ReplyOrigin["kind"], Names<"replyOrigins", "kind">>(true),
    same<OneTimeRequest["status"], Names<"oneTimeRequests", "status">>(true),
    same<OneTimeRequest["stoppedBy"], Names<"oneTimeRequests", "stoppedBy">>(true),
    same<paykit.RequestConversion["kind"], Names<"requestConversions", "kind">>(true),
    same<paykit.PaymentOutcome["kind"], Names<"paymentOutcomes", "kind">>(true),
    same<paykit.PaymentOutcome["paid"], Names<"paymentOutcomes", "paid">>(true),
    same<paykit.PublicEndpointFailure["kind"], Names<"publicEndpointFailures", "kind">>(true),
    same<paykit.PaymentEntry["stage"], Names<"paymentEntries", "stage">>(true),
    same<paykit.PayeeRequest["status"], Names<"payeeRequests", "status">>(true),
    same<paykit.PayeeRequest["stoppedBy"], Names<"payeeRequests", "stoppedBy">>(true),
    same<paykit.RequestDestination["kind"], Names<"requestDestinations", "kind">>(true),
  ];
  assert(checks.every((check) => check));
});

test("a name that is missing, made up or any text is found", () => {
  type Ends = Sample<"feedEnds">;
  assert(!same<"Stopped" | "NotTaken", Ends>(false));
  assert(!same<Ends | "Ended", Ends>(false));
  assert(!same<string, Ends>(false));
});

test("what no sample has is found", () => {
  type Seen = { kind: "A"; n: 1 | "2"; of: readonly ["x"] | readonly [] } | { kind: "B"; n: null };
  type A = { kind: "A"; n: number | string; of: readonly string[] };
  type B = { kind: "B"; n: null };
  const checks = [
    same<Unseen<A | B, Seen>, never>(true),
    // A case, and a member's `null`, number, name, entry or absence.
    same<Unseen<A | B | { kind: "C" }, Seen>, { unseen: { kind: "C" } }>(true),
    same<Unseen<A | { kind: "B"; n: null | number }, Seen>, { unseen: number }>(true),
    same<Unseen<Omit<A, "n"> & { n: number | string | null }, Seen>, { unseen: null }>(true),
    same<Unseen<Omit<A, "kind"> & { kind: "A" | "D" }, Seen>, { unseen: "D" }>(true),
    same<Unseen<Omit<A, "of"> & { of: readonly (string | number)[] }, Seen>, { unseen: number }>(true),
    same<Unseen<{ kind: "B"; n?: null }, Seen>, { unseen: undefined }>(true),
  ];
  assert(checks.every((check) => check));
});

test("a sample of another form doesn't compile", () => {
  const amount = { asset: "btc", value: "0.001" };
  assert(amount satisfies Amount);
  // @ts-expect-error The type has no such member.
  assert({ asset: "btc", value: "0.001", unit: "sat" } as const satisfies Amount);
  // @ts-expect-error A member is missing.
  assert({ asset: "btc" } as const satisfies Amount);
  // @ts-expect-error An amount is text.
  assert({ asset: "btc", value: 0.001 } as const satisfies Amount);
  // @ts-expect-error An event has only the members of its kind.
  assert({ id: null, family: "Inbox", kind: "Held", seq: 1 } as const satisfies WalletEvent);
  // @ts-expect-error An event has all the members of its kind.
  assert({ id: null, family: "Delivery", kind: "DeliveryUnknown" } as const satisfies WalletEvent);
  // @ts-expect-error A kind is in one family only.
  assert({ id: null, family: "Key", kind: "Held" } as const satisfies WalletEvent);
});

test("a whole number isn't taken for a number, nor a member for one that is never null", () => {
  const report: WalletReceiveReport = samples.walletReceiveReports[0];
  // @ts-expect-error Above 2^53 - 1 it is text.
  onlyNumber(report.sequence);
  assert.equal(BigInt(report.sequence), 5n);
  assert.equal(onlyNumber(report.heldMessages.released), 2);
  const request: OneTimeRequest = samples.oneTimeRequests[0];
  // @ts-expect-error It may be `null`.
  assert.equal(request.label.length, 4);
});

test("an event is told by its kind, and one the page doesn't know keeps its id", () => {
  const events: readonly WalletEvent[] = samples.walletEvents;
  const toStore = (event: WalletEvent): string | null => {
    switch (event.kind) {
      case "MessageReceived":
        return event.msgId;
      case "StoreFailing":
        return event.failure.error.code;
      default:
        return event.id;
    }
  };
  const ids = events.filter((event) => event.id !== null);
  assert(ids.length > 0);
  for (const event of ids) assert.equal(toStore(event), "text");
});

test("only an outcome that was not paid is offered again", () => {
  const outcomes: readonly paykit.PaymentOutcome[] = samples.paymentOutcomes;
  const unpaid = outcomes.filter((outcome) => outcome.paid === "No");
  assert(same<(typeof unpaid)[number]["kind"], "Failed">(true));
  assert.deepEqual(
    unpaid.map((outcome) => outcome.kind),
    ["Failed"],
  );
});
