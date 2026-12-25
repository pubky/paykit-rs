//! What a wallet does at its user's Homeserver while it is idle (Paykit spec 6.1).

use paykit_sdk::{HistoryWork, Paykit};
use pubky_dispatch_client::app::HistoryHomeserver;

use crate::common::World;

/// `app` reads its feed to the end.
async fn read(app: &mut Paykit) {
    for _ in 0..100 {
        let summary = app.receive(None).await.unwrap();
        let ended = !summary.report.more && !summary.report.stopped;
        if ended && summary.records_unlisted.is_none() {
            return;
        }
    }
    panic!("the feed doesn't end");
}

/// The host is idle: `app` does what it has to do at the user's Homeserver.
pub(crate) async fn idle(w: &World, app: &mut Paykit) {
    idle_at(&*w.homeserver, app).await;
}

/// [`idle`], with `homeserver` for the user's.
async fn idle_at(homeserver: &dyn HistoryHomeserver, app: &mut Paykit) {
    read(app).await;
    works(homeserver, app, HistoryWork::idle()).await;
}

/// `app` does `work` at `homeserver`.
async fn works(homeserver: &dyn HistoryHomeserver, app: &mut Paykit, mut work: HistoryWork) {
    while let Some(step) = app.next_history_step(&mut work).await.unwrap() {
        let answer = step.run(homeserver).await;
        app.finish_history_step(&mut work, answer).await.unwrap();
    }
}
