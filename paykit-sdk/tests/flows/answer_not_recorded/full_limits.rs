//! The user's answer a full limit of the Dispatch refused: it is kept, stops every automatic
//! payment, and is recorded and sent by itself once there is room, unless an attempt was made
//! on the request since (Paykit spec 8.1, "An answer not recorded yet").

use paykit_lib::records::ActivityRecord;
use paykit_sdk::{PayeeStatus, RequestedScopes};

use super::*;
use crate::certificate::{list_for, renew_for};
use crate::periods::writes_value;

impl Setup {
    /// The Dispatch refuses the batch after the next ones scripted with `code`.
    fn refuses(&self, code: ErrorCode) {
        let current = match code {
            ErrorCode::QuotaExceeded => serde_json::json!({ "limit": "storage" }),
            _ => serde_json::Value::Null,
        };
        self.w.alice.dispatch().fail_next(Fault::Error {
            path: "/ops".into(),
            code,
            current,
        });
    }

    /// The user answers `stop`, and a full limit refuses it.
    async fn refused_full(&mut self, stop: Stop) {
        self.refuses(ErrorCode::QuotaExceeded);
        let error = stop.send(self).await.unwrap_err();
        assert_eq!(error.code(), Some(ErrorCode::QuotaExceeded), "{error:?}");
        assert!(error.kept_batch().is_none(), "{error:?}");
    }

    /// The operation batches sent to alice's Dispatch so far.
    fn batches(&self) -> usize {
        let ops = format!("POST {} ", self.w.alice.origin());
        let log = self.w.router.log();
        log.iter()
            .filter(|line| line.starts_with(&ops) && line.ends_with("/ops"))
            .count()
    }

    /// The phone marks the request to be paid only by hand, as one that came back after its
    /// payee was unblocked is, and the wallet reads it.
    async fn left_to_the_user_before(&mut self) {
        let mut record = request_record(&self.w, &self.phone, &self.request).await;
        record.manual_only = true;
        let natural = natural_key::request_record(&self.request.payee, &self.request.request_hash);
        write_payer_record(&mut self.phone, &natural, &record).await;
        self.receive().await;
        assert!(self.record().await.manual_only);
    }

    /// The wallet's certificate is renewed with `scopes`, issued `after_ms` from now.
    async fn renewed(&mut self, scopes: &RequestedScopes, after_ms: u64) {
        let (app_id, old) = (self.wallet.app_id(), self.wallet.app().cert().clone());
        let (w, signer) = (&self.w, &self.w.alice);
        let renewed = renew_for(w, signer, "wallet", app_id, scopes, after_ms);
        Box::pin(self.wallet.receive(None)).await.unwrap();
        list_for(signer, app_id, &old, &renewed);
        Box::pin(self.wallet.receive(None)).await.unwrap();
    }

    async fn record(&self) -> ActivityRecord {
        request_record(&self.w, &self.wallet, &self.request).await
    }

    /// The answer `stop` is recorded, nothing of it is kept, and the payee has it.
    async fn is_recorded(&mut self, stop: Stop, case: &str) {
        let view = self.wallet.request(&self.request).await.unwrap();
        assert_eq!(view.status, stop.status(), "{case}");
        assert_eq!(self.kept_answers().await, 0, "{case}");
        assert_eq!(self.markers().await, 0, "{case}");
        assert!(self.pay_automatically().await.is_err(), "{case}");
        assert!(self.w.rail.all_pay_calls().is_empty(), "{case}");
        Box::pin(self.shop.receive(None)).await.unwrap();
        let sold = self.shop.payee_activity().await.unwrap();
        let hash = Some(self.request.request_hash);
        let sold = sold.iter().find(|sold| sold.request_hash == hash).unwrap();
        assert_eq!(sold.status, stop.payee_status(), "{case}");
        let again = self.batches();
        self.receive().await;
        assert_eq!(self.batches(), again, "{case}: it was written again");
    }

    /// How many IDs of batches of the user's answers the wallet keeps.
    async fn markers(&self) -> usize {
        let kept = self.wallet.app().protocol_scan("paykit", b"eb/").await;
        kept.unwrap().len()
    }
}

impl Stop {
    fn payee_status(self) -> PayeeStatus {
        match self {
            Self::Rejection => PayeeStatus::Rejected,
            Self::Cancellation => PayeeStatus::Cancelled,
        }
    }
}

#[tokio::test]
async fn test_answer_refused_for_a_full_limit_is_recorded_once_there_is_room() {
    // Refused in its own call, or once a batch kept without an answer goes again. While the
    // limit stays full, each receive tries it once.
    for stop in Stop::BOTH {
        for kept_first in [false, true] {
            for reload in [false, true] {
                let case = format!("{stop:?}, kept first: {kept_first}, reload: {reload}");
                let mut s = Setup::new().await;
                if kept_first {
                    stop.kept(&mut s).await;
                    s.refuses(ErrorCode::QuotaExceeded);
                    s.refuses(ErrorCode::QuotaExceeded);
                    s.receive().await;
                } else {
                    s.refused_full(stop).await;
                }
                if reload {
                    s = s.reload().await;
                }
                s.only_by_hand(&case).await;
                let sent = s.batches();
                s.refuses(ErrorCode::QuotaExceeded);
                s.receive().await;
                assert_eq!(s.batches(), sent + 1, "{case}");
                s.only_by_hand(&case).await;
                s.receive().await;
                s.is_recorded(stop, &case).await;
            }
        }
    }
}

#[tokio::test]
async fn test_answer_refused_for_a_full_limit_goes_over_a_request_already_left_to_the_user() {
    // The record held `manual_only` before the user answered, so the mark says nothing of the
    // answer: it is recorded and sent once there is room, as any other.
    for (stop, recurring) in [
        (Stop::Rejection, false),
        (Stop::Cancellation, false),
        (Stop::Rejection, true),
    ] {
        for kept_first in [false, true] {
            let case = format!("{stop:?}, recurring: {recurring}, kept first: {kept_first}");
            let mut s = Setup::with(recurring).await;
            s.left_to_the_user_before().await;
            if kept_first {
                stop.kept(&mut s).await;
                s.refuses(ErrorCode::QuotaExceeded);
                s.refuses(ErrorCode::QuotaExceeded);
                s.receive().await;
            } else {
                s.refused_full(stop).await;
            }
            assert_eq!(s.kept_answers().await, 1, "{case}");
            s.receive().await;
            s.is_recorded(stop, &case).await;
        }
    }
}

#[tokio::test]
async fn test_answer_whose_later_write_is_refused_otherwise_is_a_stop_alone() {
    // A full limit refused it, and its next write gets no answer and is refused for good
    // afterwards: that ends the tries. A refusal of the record as it was then doesn't.
    for stop in Stop::BOTH {
        for (code, ends) in [
            (ErrorCode::PermissionMissing, true),
            (ErrorCode::Conflict, false),
            (ErrorCode::QuotaExceeded, false),
        ] {
            let case = format!("{stop:?}, {code}");
            let mut s = Setup::new().await;
            s.refused_full(stop).await;
            s.unanswered(0);
            s.receive().await;
            s.only_by_hand(&case).await;
            s.refuses(code);
            s.wallet.flush().await.unwrap();
            if !ends {
                s.receive().await;
                s.is_recorded(stop, &case).await;
                continue;
            }
            let sent = s.batches();
            for _ in 0..2 {
                s.receive().await;
                s.only_by_hand(&case).await;
            }
            assert_eq!(s.batches(), sent, "{case}: it is still written again");
            stop.send(&mut s).await.unwrap();
            s.is_recorded(stop, &case).await;
        }
    }
}

#[tokio::test]
async fn test_answer_behind_an_unrelated_batch_refused_is_still_recorded() {
    // The batch of an answer to another request is kept ahead, and gets no answer again: this
    // one is saved behind it, not sent. A refusal of the one ahead says nothing of this one,
    // whether it ends that batch or, being about the caller, leaves it to go again.
    for stop in Stop::BOTH {
        for by_hand_before in [false, true] {
            for (code, ends) in [
                (ErrorCode::BadSignature, false),
                (ErrorCode::PermissionMissing, true),
            ] {
                let case = format!("{stop:?}, by hand before: {by_hand_before}, {code}");
                let mut s = Setup::new().await;
                if by_hand_before {
                    s.left_to_the_user_before().await;
                }
                let asked = draft("5", s.w.clock.now_ms());
                let other = Box::pin(request_from(&mut s.shop, s.w.alice_id(), asked)).await;
                s.receive().await;
                s.refused_full(stop).await;
                let first = std::mem::replace(&mut s.request, other);
                stop.kept(&mut s).await;
                let other = std::mem::replace(&mut s.request, first);

                s.unanswered(0);
                let sent = s.batches();
                s.receive().await;
                assert_eq!(s.batches(), sent + 1, "{case}: only the one ahead goes");
                assert_eq!(s.kept_answers().await, 2, "{case}");
                assert_eq!(s.markers().await, 2, "{case}: each has its own batch");
                assert!(s.pay_automatically().await.is_err(), "{case}");

                s.refuses(code);
                let sent = s.batches();
                s.receive().await;
                if ends {
                    assert_eq!(s.batches(), sent + 2, "{case}: this one goes after it");
                } else {
                    assert_eq!(s.batches(), sent + 1, "{case}: both wait");
                    assert_eq!(s.kept_answers().await, 2, "{case}");
                    assert!(s.pay_automatically().await.is_err(), "{case}");
                    s.receive().await;
                    assert_eq!(s.batches(), sent + 3, "{case}: each goes once");
                }

                // The answer ahead that was refused for good stops automatic payment alone.
                let ahead = if ends {
                    RequestStatus::Open
                } else {
                    stop.status()
                };
                let left = usize::from(ends);
                for (request, status) in [(&s.request, stop.status()), (&other, ahead)] {
                    let view = s.wallet.request(request).await.unwrap();
                    assert_eq!(view.status, status, "{case}");
                    let paid = s.wallet.pay_under_allowance(request, &s.allowance);
                    assert!(Box::pin(paid).await.outcome.is_err(), "{case}");
                }
                assert_eq!(s.kept_answers().await, left, "{case}");

                // Its message waits for the next flush, and one is enough.
                s.wallet.flush().await.unwrap();
                Box::pin(s.shop.receive(None)).await.unwrap();
                let sold = s.shop.payee_activity().await.unwrap();
                let hash = Some(s.request.request_hash);
                let sold = sold.iter().find(|sold| sold.request_hash == hash).unwrap();
                assert_eq!(sold.status, stop.payee_status(), "{case}");

                let sent = s.batches();
                s.receive().await;
                assert_eq!(s.batches(), sent, "{case}: one is written again");
                assert_eq!(s.kept_answers().await, left, "{case}");
                assert!(s.w.rail.all_pay_calls().is_empty(), "{case}");
            }
        }
    }
}

#[tokio::test]
async fn test_answer_refused_for_a_full_limit_waits_while_the_app_may_not_pay() {
    // A renewal leaves `paykit_pay` out, and a later one gives it back.
    for stop in Stop::BOTH {
        let case = format!("{stop:?}");
        let mut s = Setup::new().await;
        s.left_to_the_user_before().await;
        s.refused_full(stop).await;
        // The limit is still full at the last receive that may pay.
        s.refuses(ErrorCode::QuotaExceeded);
        let without = AppScopes::new().allowance().contacts();
        s.renewed(&without.build().unwrap(), 1_000).await;
        s.receive().await;
        assert_eq!(s.kept_answers().await, 1, "{case}");
        let with = AppScopes::new().allowance_execute();
        s.renewed(&with.build().unwrap(), 2_000).await;
        s.receive().await;
        s.is_recorded(stop, &case).await;
    }
}

#[tokio::test]
async fn test_answer_restored_is_written_again_only_if_the_wallet_knew_it_refused_for_a_full_limit()
{
    // The backup is made while the client keeps the answer's batch, or after a receive that
    // noted the full limit. A restore carries no batch, nor what became of one: in the first
    // case the request stays open and paid only by hand, until its user answers again.
    for stop in Stop::BOTH {
        for noted in [false, true] {
            for in_place in [false, true] {
                let case = format!("{stop:?}, noted: {noted}, in place: {in_place}");
                let mut s = Setup::new().await;
                stop.kept(&mut s).await;
                if noted {
                    s.refuses(ErrorCode::QuotaExceeded);
                    s.refuses(ErrorCode::QuotaExceeded);
                    s.receive().await;
                }
                let backup = s.wallet.backup().await.unwrap();
                s = s.restore(in_place, &backup).await;
                assert!(s.pay_automatically().await.is_err(), "{case}");
                if !noted {
                    for _ in 0..2 {
                        s.receive().await;
                        let view = s.wallet.request(&s.request).await.unwrap();
                        assert_eq!(view.status, RequestStatus::Open, "{case}");
                        assert!(view.manual_only, "{case}");
                        assert_eq!(s.kept_answers().await, 1, "{case}");
                        assert!(s.pay_automatically().await.is_err(), "{case}");
                    }
                    stop.send(&mut s).await.unwrap();
                }
                s.receive().await;
                s.is_recorded(stop, &case).await;
            }
        }
    }
}

#[tokio::test]
async fn test_answer_whose_refusal_was_taken_before_the_app_ended_is_recorded() {
    // The kept batch is refused, and the app ends before it notes that the answer is to be
    // written again: the answer still stops the payment, and the next receive finds the
    // refusal.
    for stop in Stop::BOTH {
        let case = format!("{stop:?}");
        let mut s = Setup::new().await;
        stop.kept(&mut s).await;
        s.refuses(ErrorCode::QuotaExceeded);
        s.wallet.flush().await.unwrap();
        s = s.reload().await;
        s.only_by_hand(&case).await;
        s.receive().await;
        s.is_recorded(stop, &case).await;
    }
}

#[tokio::test]
async fn test_answer_refused_for_a_full_limit_goes_at_a_resume_and_from_a_backup() {
    for restore in [None, Some(false), Some(true)] {
        let case = format!("restored in place: {restore:?}");
        let mut s = Setup::new().await;
        s.refused_full(Stop::Rejection).await;
        match restore {
            Some(in_place) => {
                let backup = s.wallet.backup().await.unwrap();
                s = s.restore(in_place, &backup).await;
                assert_eq!(s.kept_answers().await, 1, "{case}");
                s.receive().await;
            }
            None => drop(Box::pin(s.wallet.resume_payments()).await.unwrap()),
        }
        s.is_recorded(Stop::Rejection, &case).await;
    }
}

#[tokio::test]
async fn test_answer_refused_for_a_full_limit_goes_over_a_record_that_changed() {
    // Another own app writes the record as the answer goes again: it is read and written once
    // more.
    for stop in Stop::BOTH {
        let case = format!("{stop:?}");
        let mut s = Setup::new().await;
        s.refused_full(stop).await;
        s.refuses(ErrorCode::Conflict);
        s.receive().await;
        s.only_by_hand(&case).await;
        s.receive().await;
        s.is_recorded(stop, &case).await;
    }
}

/// Who attempts a payment after the user's answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Attempt {
    /// The user, on the app that keeps the answer.
    ByHandHere,
    /// The user, on another own app.
    ByHandElsewhere,
    /// Another own app under the Allowance, which can't know of the answer yet.
    AutomaticElsewhere,
}

#[tokio::test]
async fn test_answer_refused_for_a_full_limit_is_not_recorded_over_a_later_attempt() {
    // The attempt fails: the earlier answer isn't recorded by itself, and a new one is. One
    // by hand leaves the request to the user on every own app, so it settles the answer.
    // After an automatic one the answer stays as a stop.
    for stop in Stop::BOTH {
        for (attempt, by_hand_before) in [
            (Attempt::ByHandHere, false),
            (Attempt::ByHandHere, true),
            (Attempt::ByHandElsewhere, false),
            (Attempt::ByHandElsewhere, true),
            (Attempt::AutomaticElsewhere, false),
        ] {
            let case = format!("{stop:?}, {attempt:?}, by hand before: {by_hand_before}");
            let automatic = attempt == Attempt::AutomaticElsewhere;
            let mut s = Setup::new().await;
            if by_hand_before {
                s.left_to_the_user_before().await;
            }
            if automatic {
                // The executor is the other app here.
                std::mem::swap(&mut s.wallet, &mut s.phone);
            }
            s.refused_full(stop).await;
            s.w.rail.next(Behaviour::Hang);
            let payer = match attempt {
                Attempt::ByHandHere => &mut s.wallet,
                _ => &mut s.phone,
            };
            let paid = if automatic {
                Box::pin(payer.pay_under_allowance(&s.request, &s.allowance)).await
            } else {
                Box::pin(payer.pay_request(&s.request, PayOptions::default())).await
            };
            let paid = paid.outcome.unwrap();
            s.w.rail.settle(&paid.attempt_id(), false);
            Box::pin(payer.resume_payments()).await.unwrap();
            for _ in 0..2 {
                s.receive().await;
                let record = s.record().await;
                assert!(record.cancellation.is_none(), "{case}");
                let response = record.response.as_ref().map(|r| r.message().kind.clone());
                assert_ne!(
                    response.as_deref(),
                    Some("paykit.payment_request_rejection"),
                    "{case}"
                );
                assert_eq!(record.manual_only, !automatic, "{case}");
                assert_eq!(s.kept_answers().await, usize::from(automatic), "{case}");
                assert!(s.pay_automatically().await.is_err(), "{case}");
            }
            let sent = s.batches();
            s.receive().await;
            assert_eq!(s.batches(), sent, "{case}: it is still written again");
            Stop::Cancellation.send(&mut s).await.unwrap();
            assert_eq!(s.kept_answers().await, 0, "{case}");
            assert!(s.record().await.cancellation.is_some(), "{case}");
        }
    }
}

#[tokio::test]
async fn test_answer_refused_for_a_full_limit_is_a_stop_alone_after_a_provider_loss() {
    // The claim's step can't tell any more whether an attempt was made since: the user answers
    // again.
    let mut s = Setup::new().await;
    s.refused_full(Stop::Rejection).await;
    declare_loss(&s.w);
    follow_loss(&mut s.wallet).await;
    follow_loss(&mut s.phone).await;
    for _ in 0..2 {
        s.receive().await;
        assert!(s.record().await.response.is_none());
        assert_eq!(s.kept_answers().await, 1);
        assert!(s.pay_automatically().await.is_err());
    }
    Stop::Rejection.send(&mut s).await.unwrap();
    assert_eq!(s.kept_answers().await, 0);
    assert!(s.record().await.response.is_some());
    assert!(s.w.rail.all_pay_calls().is_empty());
}

#[tokio::test]
async fn test_later_answer_takes_the_place_of_one_refused_for_a_full_limit() {
    // One a full limit refuses too takes its place. One refused otherwise in its call keeps
    // nothing, and leaves the earlier one to be recorded.
    for (code, recorded) in [
        (ErrorCode::QuotaExceeded, Stop::Cancellation),
        (ErrorCode::Conflict, Stop::Rejection),
    ] {
        let case = format!("{code}");
        let mut s = Setup::new().await;
        s.refused_full(Stop::Rejection).await;
        s.refuses(code);
        let error = Stop::Cancellation.send(&mut s).await.unwrap_err();
        assert!(error.kept_batch().is_none(), "{case}: {error:?}");
        s.only_by_hand(&case).await;
        s.receive().await;
        s.is_recorded(recorded, &case).await;
    }
}

#[tokio::test]
async fn test_rejection_of_a_subscription_refused_for_a_full_limit() {
    // It is recorded once there is room, unless the user accepts the subscription after all.
    for accepts in [false, true] {
        let mut s = Setup::with(true).await;
        s.refused_full(Stop::Rejection).await;
        let error = s.accept_automatically().await.unwrap_err();
        assert!(left_to_the_user(&error), "{error:?}");
        if accepts {
            Box::pin(s.wallet.accept_subscription(&s.request))
                .await
                .unwrap();
        }
        s.receive().await;
        assert_eq!(s.kept_answers().await, 0, "accepts: {accepts}");
        let view = s.wallet.request(&s.request).await.unwrap();
        let rejected = view.status == RequestStatus::Rejected;
        assert_eq!(rejected, !accepts, "{view:?}");
    }
}

#[tokio::test]
async fn test_answer_waits_out_a_request_record_that_does_not_read() {
    // The wallet is restored, and another own app left a value no reader reads in the
    // request's record. It may hold anything, so nothing is written over it, and that ends the
    // tries of the answer no more than a full limit does: once the record reads again, the
    // answer is recorded.
    for stop in Stop::BOTH {
        let case = format!("{stop:?}");
        let mut s = Setup::new().await;
        s.refused_full(stop).await;
        let backup = s.wallet.backup().await.unwrap();
        let good = request_record(&s.w, &s.phone, &s.request).await;
        let natural = natural_key::request_record(&s.request.payee, &s.request.request_hash);
        let target = natural_target(&natural);
        writes_value(&mut s.phone, &target, br#"{"v":99}"#).await;
        s = s.restore(false, &backup).await;
        for _ in 0..2 {
            s.receive().await;
            Box::pin(s.wallet.resume_payments()).await.unwrap();
            let error = stop.send(&mut s).await.unwrap_err();
            assert!(
                matches!(
                    error.refusal(),
                    Some(Refusal::HeldForUser(HeldForUserReason::RecordUnreadable(_)))
                ),
                "{case}: {error:?}"
            );
            assert_eq!(s.kept_answers().await, 1, "{case}");
            assert!(s.pay_automatically().await.is_err(), "{case}");
        }
        write_payer_record(&mut s.phone, &natural, &good).await;
        s.receive().await;
        s.is_recorded(stop, &case).await;
    }
}

#[tokio::test]
async fn test_answer_takes_the_place_of_an_earlier_one_with_its_batch_id() {
    // The earlier answer's batch is kept and then refused, and the user answers again. The
    // later answer applies, at once or from a batch kept as well, or is kept and refused too:
    // the ID of the earlier one's batch is gone each time.
    for stop in Stop::BOTH {
        for (kept, applies) in [(false, true), (true, true), (true, false)] {
            let case = format!("{stop:?}, kept: {kept}, applies: {applies}");
            let mut s = Setup::new().await;
            stop.kept(&mut s).await;
            s.phone_writes().await;
            s.wallet.flush().await.unwrap();
            assert_eq!(s.markers().await, 1, "{case}");
            if kept {
                stop.kept(&mut s).await;
                assert_eq!(s.markers().await, 1, "{case}");
                if !applies {
                    s.phone_writes().await;
                }
                s.receive().await;
            } else {
                stop.send(&mut s).await.unwrap();
            }
            assert_eq!(s.markers().await, 0, "{case}");
            if applies {
                // The message of an answer that waited goes with the next flush.
                s.wallet.flush().await.unwrap();
                s.is_recorded(stop, &case).await;
            } else {
                s.only_by_hand(&case).await;
            }
        }
    }
}

#[tokio::test]
async fn test_answer_that_comes_to_nothing_leaves_the_earlier_one_with_its_batch_id() {
    // A full limit refused the earlier answer's batch once it went again, which the app hasn't
    // noted yet, and the later answer is refused for good. The next receive finds what became
    // of the earlier one by its batch's ID, and records it.
    for stop in Stop::BOTH {
        let case = format!("{stop:?}");
        let mut s = Setup::new().await;
        stop.kept(&mut s).await;
        s.refuses(ErrorCode::QuotaExceeded);
        s.wallet.flush().await.unwrap();
        s.refuses(ErrorCode::PermissionMissing);
        let error = stop.send(&mut s).await.unwrap_err();
        assert_eq!(error.code(), Some(ErrorCode::PermissionMissing), "{case}");
        assert_eq!(s.kept_answers().await, 1, "{case}");
        assert_eq!(s.markers().await, 1, "{case}");
        s.receive().await;
        s.is_recorded(stop, &case).await;
    }
}
