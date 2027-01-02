// Written by the tests of paykit-browser-js. Never edit it by hand.
import type {
  Amount,
  FixedConversion,
  KnownPaymentOutcome,
  PaymentOptions,
  PreviewOptions,
  PrivateListEndpoint,
  ReceiptOptions,
  RequestDestination,
  RequestDraft,
  RequestEndpoint,
  RequestId,
  ShownDestination,
  WalletScopes,
} from "../src/index.js";

export const walletScopes = [
  {"allowance":true,"allowanceExecute":true,"contacts":true,"extensions":["paykit-cap"],"manageContacts":true,"pay":true,"recovery":true,"request":true,"requestLabels":["shop1"]},
  {"allowance":false,"allowanceExecute":false,"contacts":false,"extensions":["paykit-cap"],"manageContacts":false,"pay":false,"recovery":false,"request":false,"requestLabels":["shop1"]},
  {},
  {"allowance":null,"allowanceExecute":null,"contacts":null,"extensions":null,"manageContacts":null,"pay":null,"recovery":null,"request":null,"requestLabels":null},
] as const satisfies readonly WalletScopes[];

export const requestIds = [
  {"payee":"ycbogyadycbogyadycbogyadycbogyadycbogyadycbogyadycbo","requestHash":"BAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQ"},
] as const satisfies readonly RequestId[];

export const previewOptions = [
  {"confirmed":["CQkJCQkJCQkJCQkJCQkJCQ"],"publicEndpoints":true,"unconfirmedIdentity":true},
  {"confirmed":["CQkJCQkJCQkJCQkJCQkJCQ"],"publicEndpoints":false,"unconfirmedIdentity":false},
  {},
  {"confirmed":null,"publicEndpoints":null,"unconfirmedIdentity":null},
] as const satisfies readonly PreviewOptions[];

export const paymentOptions = [
  {"confirmed":["CQkJCQkJCQkJCQkJCQkJCQ"],"destination":{"amount":{"asset":"btc","value":"0.001"},"appId":"AQEBAQEBAQEBAQEBAQEBAQ","confirmations":[{"attemptFailed":false,"code":"may_be_paid","evidence":{"doubt":{"afterDistrust":false,"beforeLoss":null,"claimDeletedByAge":false,"divergent":false,"earlyPin":false,"mayBeMoved":false,"nextPossiblyDuplicate":false,"obligation":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA","orphaned":[],"otherAppFailed":[],"pendingAtMethod":[],"restored":[],"step":null,"unknown":[],"unverifiedHistory":false},"kind":"MayBePaid"},"reason":"may_be_paid: the user must see this and decide","ref":"CQkJCQkJCQkJCQkJCQkJCQ"}],"identifier":"btc-lightning-bolt11","payload":"lnbc1invoice","payloadHash":"zSN3RLKLlPgf5Y-UT1ZDeZA1SdbIC-O_iI0FtEVkrYs","publicEndpoints":false},"unconfirmedIdentity":true},
  {"confirmed":["CQkJCQkJCQkJCQkJCQkJCQ"],"destination":{"amount":{"asset":"btc","value":"0.001"},"appId":"AQEBAQEBAQEBAQEBAQEBAQ","confirmations":[{"attemptFailed":false,"code":"may_be_paid","evidence":{"doubt":{"afterDistrust":false,"beforeLoss":null,"claimDeletedByAge":false,"divergent":false,"earlyPin":false,"mayBeMoved":false,"nextPossiblyDuplicate":false,"obligation":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA","orphaned":[],"otherAppFailed":[],"pendingAtMethod":[],"restored":[],"step":null,"unknown":[],"unverifiedHistory":false},"kind":"MayBePaid"},"reason":"may_be_paid: the user must see this and decide","ref":"CQkJCQkJCQkJCQkJCQkJCQ"}],"identifier":"btc-lightning-bolt11","payload":"lnbc1invoice","payloadHash":"zSN3RLKLlPgf5Y-UT1ZDeZA1SdbIC-O_iI0FtEVkrYs","publicEndpoints":false},"unconfirmedIdentity":false},
  {"destination":{"amount":{"asset":"btc","value":"0.001"},"appId":"AQEBAQEBAQEBAQEBAQEBAQ","confirmations":[{"attemptFailed":false,"code":"may_be_paid","evidence":{"doubt":{"afterDistrust":false,"beforeLoss":null,"claimDeletedByAge":false,"divergent":false,"earlyPin":false,"mayBeMoved":false,"nextPossiblyDuplicate":false,"obligation":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA","orphaned":[],"otherAppFailed":[],"pendingAtMethod":[],"restored":[],"step":null,"unknown":[],"unverifiedHistory":false},"kind":"MayBePaid"},"reason":"may_be_paid: the user must see this and decide","ref":"CQkJCQkJCQkJCQkJCQkJCQ"}],"identifier":"btc-lightning-bolt11","payload":"lnbc1invoice","payloadHash":"zSN3RLKLlPgf5Y-UT1ZDeZA1SdbIC-O_iI0FtEVkrYs","publicEndpoints":false}},
  {"confirmed":null,"destination":{"amount":{"asset":"btc","value":"0.001"},"appId":"AQEBAQEBAQEBAQEBAQEBAQ","confirmations":[{"attemptFailed":false,"code":"may_be_paid","evidence":{"doubt":{"afterDistrust":false,"beforeLoss":null,"claimDeletedByAge":false,"divergent":false,"earlyPin":false,"mayBeMoved":false,"nextPossiblyDuplicate":false,"obligation":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA","orphaned":[],"otherAppFailed":[],"pendingAtMethod":[],"restored":[],"step":null,"unknown":[],"unverifiedHistory":false},"kind":"MayBePaid"},"reason":"may_be_paid: the user must see this and decide","ref":"CQkJCQkJCQkJCQkJCQkJCQ"}],"identifier":"btc-lightning-bolt11","payload":"lnbc1invoice","payloadHash":"zSN3RLKLlPgf5Y-UT1ZDeZA1SdbIC-O_iI0FtEVkrYs","publicEndpoints":false},"unconfirmedIdentity":null},
] as const satisfies readonly PaymentOptions[];

export const shownDestinations = [
  {"amount":{"asset":"btc","value":"0.001"},"appId":"AQEBAQEBAQEBAQEBAQEBAQ","confirmations":[{"attemptFailed":false,"code":"may_be_paid","evidence":{"doubt":{"afterDistrust":false,"beforeLoss":null,"claimDeletedByAge":false,"divergent":false,"earlyPin":false,"mayBeMoved":false,"nextPossiblyDuplicate":false,"obligation":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA","orphaned":[],"otherAppFailed":[],"pendingAtMethod":[],"restored":[],"step":null,"unknown":[],"unverifiedHistory":false},"kind":"MayBePaid"},"reason":"may_be_paid: the user must see this and decide","ref":"CQkJCQkJCQkJCQkJCQkJCQ"}],"identifier":"btc-lightning-bolt11","payload":"lnbc1invoice","payloadHash":"zSN3RLKLlPgf5Y-UT1ZDeZA1SdbIC-O_iI0FtEVkrYs","publicEndpoints":false},
  {"amount":{"asset":"btc","value":"0.001"},"appId":"AQEBAQEBAQEBAQEBAQEBAQ","confirmations":[{"attemptFailed":false,"code":"may_be_paid","evidence":{"doubt":{"afterDistrust":false,"beforeLoss":null,"claimDeletedByAge":false,"divergent":false,"earlyPin":false,"mayBeMoved":false,"nextPossiblyDuplicate":false,"obligation":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA","orphaned":[],"otherAppFailed":[],"pendingAtMethod":[],"restored":[],"step":null,"unknown":[],"unverifiedHistory":false},"kind":"MayBePaid"},"reason":"may_be_paid: the user must see this and decide","ref":"CQkJCQkJCQkJCQkJCQkJCQ"}],"identifier":"btc-lightning-bolt11","payload":"lnbc1invoice","payloadHash":"zSN3RLKLlPgf5Y-UT1ZDeZA1SdbIC-O_iI0FtEVkrYs","publicEndpoints":true},
] as const satisfies readonly ShownDestination[];

export const paymentOutcomes = [
  {"attemptId":"AQEBAQEBAQEBAQEBAQEBAQ","kind":"Paid","paid":"Yes","proofMessageId":"message-1"},
  {"attemptId":"AQEBAQEBAQEBAQEBAQEBAQ","kind":"Paid","paid":"Yes","proofMessageId":null},
  {"attemptId":"AQEBAQEBAQEBAQEBAQEBAQ","kind":"PaidUnreported","paid":"Yes"},
  {"attemptId":"AQEBAQEBAQEBAQEBAQEBAQ","kind":"Failed","paid":"No","reason":"not sent"},
  {"attemptId":"AQEBAQEBAQEBAQEBAQEBAQ","kind":"Pending","paid":"Maybe"},
  {"attemptId":"AQEBAQEBAQEBAQEBAQEBAQ","kind":"Uncertain","paid":"Maybe"},
  {"attemptId":"AQEBAQEBAQEBAQEBAQEBAQ","kind":"PaidOutcomeUnwritten","paid":"Yes"},
  {"attemptId":"AQEBAQEBAQEBAQEBAQEBAQ","kind":"RecordHeld","paid":"Yes"},
  {"attemptId":"AQEBAQEBAQEBAQEBAQEBAQ","kind":"RecordDivergent","paid":"Yes","record":"AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI"},
  {"attemptId":"AQEBAQEBAQEBAQEBAQEBAQ","kind":"Resolved","paid":"Maybe"},
] as const satisfies readonly KnownPaymentOutcome[];

export const requestDrafts = [
  {"acceptedEndpointIdentifiers":["btc-lightning-bolt11","btc-onchain"],"amount":{"asset":"btc","value":"0.001"},"conversion":{"kind":"Fixed","rates":[{"asset":"usdt","value":"9000"}]},"destination":{"endpoints":[{"identifier":"btc-lightning-bolt11","payload":"lnbc1invoice"}],"kind":"Endpoints"},"inviteCode":"invite-1","metadataJson":"{\"order\":\"1\"}","paymentDeadlineMs":1767229200000,"paymentReference":"order-1","proposalExpiresAtMs":1767225600000},
  {"amount":{"asset":"btc","value":"0.001"},"destination":{"endpoints":[{"identifier":"btc-lightning-bolt11","payload":"lnbc1invoice"}],"kind":"Endpoints"},"paymentReference":"order-1"},
  {"acceptedEndpointIdentifiers":null,"amount":{"asset":"btc","value":"0.001"},"conversion":null,"destination":{"endpoints":[{"identifier":"btc-lightning-bolt11","payload":"lnbc1invoice"}],"kind":"Endpoints"},"inviteCode":null,"metadataJson":null,"paymentDeadlineMs":1767229200000,"paymentReference":"order-1","proposalExpiresAtMs":1767225600000},
  {"acceptedEndpointIdentifiers":["btc-lightning-bolt11","btc-onchain"],"amount":{"asset":"btc","value":"0.001"},"conversion":{"kind":"Fixed","rates":[{"asset":"usdt","value":"9000"}]},"destination":{"appId":"AQEBAQEBAQEBAQEBAQEBAQ","kind":"RequiredApp"},"inviteCode":"invite-1","metadataJson":"{\"order\":\"1\"}","paymentDeadlineMs":1767229200000,"paymentReference":"order-1","proposalExpiresAtMs":1767225600000},
  {"acceptedEndpointIdentifiers":["btc-lightning-bolt11","btc-onchain"],"amount":{"asset":"btc","value":"0.001"},"conversion":{"kind":"Fixed","rates":[{"asset":"usdt","value":"9000"}]},"destination":{"kind":"Any"},"inviteCode":"invite-1","metadataJson":"{\"order\":\"1\"}","paymentDeadlineMs":1767229200000,"paymentReference":"order-1","proposalExpiresAtMs":1767225600000},
] as const satisfies readonly RequestDraft[];

export const amounts = [
  {"asset":"btc","value":"0.001"},
] as const satisfies readonly Amount[];

export const fixedConversions = [
  {"kind":"Fixed","rates":[{"asset":"usdt","value":"9000"}]},
] as const satisfies readonly FixedConversion[];

export const requestDestinations = [
  {"endpoints":[{"identifier":"btc-lightning-bolt11","payload":"lnbc1invoice"}],"kind":"Endpoints"},
  {"appId":"AQEBAQEBAQEBAQEBAQEBAQ","kind":"RequiredApp"},
  {"kind":"Any"},
] as const satisfies readonly RequestDestination[];

export const requestEndpoints = [
  {"identifier":"btc-lightning-bolt11","payload":"lnbc1invoice"},
] as const satisfies readonly RequestEndpoint[];

export const privateListEndpoints = [
  {"identifier":"btc-lightning-bolt11","payload":"lnbc1invoice","singleUse":true},
  {"identifier":"btc-lightning-bolt11","payload":"lnbc1invoice","singleUse":false},
] as const satisfies readonly PrivateListEndpoint[];

export const receiptOptions = [
  {"maybeCreditedConfirmed":true,"metadataJson":"{\"sale\":\"1\"}","paymentReference":"sale-1","storeOnly":true,"unmarkedCreditConfirmed":true},
  {"maybeCreditedConfirmed":false,"metadataJson":"{\"sale\":\"1\"}","paymentReference":"sale-1","storeOnly":false,"unmarkedCreditConfirmed":false},
  {},
  {"maybeCreditedConfirmed":null,"metadataJson":null,"paymentReference":null,"storeOnly":null,"unmarkedCreditConfirmed":null},
] as const satisfies readonly ReceiptOptions[];

/** The type of the entries of each list. */
export interface SampleTypes {
  walletScopes: WalletScopes;
  requestIds: RequestId;
  previewOptions: PreviewOptions;
  paymentOptions: PaymentOptions;
  shownDestinations: ShownDestination;
  paymentOutcomes: KnownPaymentOutcome;
  requestDrafts: RequestDraft;
  amounts: Amount;
  fixedConversions: FixedConversion;
  requestDestinations: RequestDestination;
  requestEndpoints: RequestEndpoint;
  privateListEndpoints: PrivateListEndpoint;
  receiptOptions: ReceiptOptions;
}

/** Whether each member of an object may be left out, and whether it may be `null`. */
export interface InputMembers {
  walletScopes: {
    allowance: { leftOut: true; null: true };
    allowanceExecute: { leftOut: true; null: true };
    contacts: { leftOut: true; null: true };
    extensions: { leftOut: true; null: true };
    manageContacts: { leftOut: true; null: true };
    pay: { leftOut: true; null: true };
    recovery: { leftOut: true; null: true };
    request: { leftOut: true; null: true };
    requestLabels: { leftOut: true; null: true };
  };
  requestIds: {
    payee: { leftOut: false; null: false };
    requestHash: { leftOut: false; null: false };
  };
  previewOptions: {
    confirmed: { leftOut: true; null: true };
    publicEndpoints: { leftOut: true; null: true };
    unconfirmedIdentity: { leftOut: true; null: true };
  };
  paymentOptions: {
    confirmed: { leftOut: true; null: true };
    destination: { leftOut: false; null: false };
    unconfirmedIdentity: { leftOut: true; null: true };
  };
  shownDestinations: {
    amount: { leftOut: false; null: false };
    appId: { leftOut: false; null: false };
    confirmations: { leftOut: false; null: false };
    identifier: { leftOut: false; null: false };
    payload: { leftOut: false; null: false };
    payloadHash: { leftOut: false; null: false };
    publicEndpoints: { leftOut: false; null: false };
  };
  requestDrafts: {
    acceptedEndpointIdentifiers: { leftOut: true; null: true };
    amount: { leftOut: false; null: false };
    conversion: { leftOut: true; null: true };
    destination: { leftOut: false; null: false };
    inviteCode: { leftOut: true; null: true };
    metadataJson: { leftOut: true; null: true };
    paymentDeadlineMs: { leftOut: true; null: false };
    paymentReference: { leftOut: false; null: false };
    proposalExpiresAtMs: { leftOut: true; null: false };
  };
  amounts: {
    asset: { leftOut: false; null: false };
    value: { leftOut: false; null: false };
  };
  fixedConversions: {
    kind: { leftOut: false; null: false };
    rates: { leftOut: false; null: false };
  };
  requestEndpoints: {
    identifier: { leftOut: false; null: false };
    payload: { leftOut: false; null: false };
  };
  privateListEndpoints: {
    identifier: { leftOut: false; null: false };
    payload: { leftOut: false; null: false };
    singleUse: { leftOut: false; null: false };
  };
  receiptOptions: {
    maybeCreditedConfirmed: { leftOut: true; null: true };
    metadataJson: { leftOut: true; null: true };
    paymentReference: { leftOut: true; null: true };
    storeOnly: { leftOut: true; null: true };
    unmarkedCreditConfirmed: { leftOut: true; null: true };
  };
}
