//! What this load's reads showed of the own feed, which a reconciliation's finish and the
//! gates on outgoing work judge by (Dispatch spec 8.3, 12.4, 12.6).

/// What the reads of this load showed of the feed, at one generation of the identity's
/// service. A provider loss a running handle follows starts another feed, which no earlier
/// read covered, so nothing here counts at another generation ([`FeedReads::at`]; Dispatch
/// spec 12.6). A restore makes a new handle, which starts with none.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct FeedReads {
    generation: u64,
    /// A read got a feed page and left no listing owed: the client made the one it owed at the
    /// load or since a provider loss, or none was owed (`Paykit::first_listing_owed`).
    pub(crate) listed: bool,
    /// A read got a feed page under the confirmed own identity (`Paykit::first_read_pending`).
    pub(crate) first_read_done: bool,
    /// The last read got to the end of the feed, with no listing owed
    /// (`crate::own_record::read_to_feed_end`). Until one did, a cancellation or an
    /// `allowance_end` may lie unread, so no automatic payment goes out
    /// (`Paykit::unjudged_message`). A read that failed, stopped or left more takes it back.
    pub(crate) all_read: bool,
    /// The last read got to that end, with no sender still to be asked
    /// (`Paykit::senders_all_asked`). Kept only for reconcile mode, whose end needs it
    /// (Dispatch spec 12.4 step 2.4).
    pub(crate) at_end: bool,
    /// The last read said that a listing waits for a scope key (Dispatch spec 3.5).
    pub(crate) key_awaited: bool,
    /// The reads in a row that stopped short of the feed: none of its pages was read, or a
    /// listing waits for a scope key. Reads that go on this way may never end the wait of a
    /// finish (`Paykit::refuse_while_reads_fall_short`).
    pub(crate) short: u32,
}

impl FeedReads {
    /// These reads as they count at `generation`: none of them at any other than theirs.
    pub(crate) fn at(self, generation: u64) -> Self {
        if self.generation == generation {
            return self;
        }
        Self {
            generation,
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::FeedReads;

    #[test]
    fn test_feed_reads_count_at_their_own_generation_only() {
        // A followed provider loss leaves the feed of the new generation unread (Dispatch
        // spec 12.6): neither the reads that got to an end nor those that fell short of one
        // say anything of it.
        let read = FeedReads {
            listed: true,
            first_read_done: true,
            all_read: true,
            at_end: true,
            key_awaited: true,
            short: 5,
            ..FeedReads::default().at(3)
        };
        assert_eq!(read.at(3), read);
        for other in [2, 4] {
            assert_eq!(read.at(other), FeedReads::default().at(other));
            assert_eq!(read.at(other).at(3), FeedReads::default().at(3));
        }
    }
}
