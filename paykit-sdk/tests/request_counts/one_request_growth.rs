//! Reading one one-time request doesn't grow with the other requests the wallet holds: it
//! makes no request, and the same store calls reading the same entries whether the wallet
//! holds 2 requests or 16. A host that shows or refreshes one payment reads it by itself,
//! not the whole list. Counted on the scripted backend only: the read never leaves the app.

use std::collections::BTreeMap;

use paykit_sdk::RequestStatus;

use crate::calls::CallKind;
use crate::lab::{on_scripted_backend, Lab};
use crate::report::Action;
use crate::scenarios::request_received;
use crate::TestResult;

/// The requests held at each of the two sizes.
const SIZES: [usize; 2] = [2, 16];

const READ: Action = Action {
    name: "read_one_request",
    what: "the wallet reads one one-time request it holds",
    window: false,
    store_bytes_vary: false,
};

#[tokio::test]
async fn test_request_counts_one_request_read_does_not_grow_with_requests() -> TestResult {
    on_scripted_backend(one_request).await
}

/// The calls to the store and the entries they read, by the calls' method and key family.
type Reads = BTreeMap<String, (u64, u64)>;

async fn one_request(lab: &Lab) -> TestResult {
    let mut checkout = Box::pin(lab.checkout(true)).await?;
    let (wallet, shop) = (&mut checkout.wallet, &mut checkout.shop);
    let read = Box::pin(request_received(wallet, shop, "order-0")).await?;
    let mut held = 1;
    let mut seen = Vec::new();
    for size in SIZES {
        while held < size {
            Box::pin(request_received(wallet, shop, &format!("order-{held}"))).await?;
            held += 1;
        }
        assert_eq!(Box::pin(wallet.requests()).await?.len(), size);
        let (view, _, calls) = Box::pin(
            lab.measure_unfiled(&READ, async { Ok(Box::pin(wallet.request(&read)).await?) }),
        )
        .await?;
        assert_eq!(view.status, RequestStatus::Open);
        let mut reads = Reads::new();
        for call in &calls {
            let CallKind::Store(store) = &call.kind else {
                return Err(format!("a read of one request left the app: {call:?}").into());
            };
            let read = reads
                .entry(format!("{:?} {}", store.method, store.family))
                .or_default();
            read.0 += 1;
            read.1 += store.entries;
        }
        println!("{size} requests: {} store calls: {reads:?}", calls.len());
        seen.push(reads);
    }
    assert!(!seen[0].is_empty());
    assert_eq!(seen[0], seen[1]);
    Ok(())
}
