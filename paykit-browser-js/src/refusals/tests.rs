use super::*;
use crate::error::PaymentRefusal;
use crate::views::refusal::RefusalView;
use paykit_sdk::PaymentDoubt;

/// A refusal a user may confirm, one for each `obligation`.
fn refusal(obligation: usize) -> Refusal {
    let mut doubt = PaymentDoubt::default();
    doubt.obligation[..8].copy_from_slice(&obligation.to_be_bytes());
    Refusal::MayBePaid {
        reason: "outside text".into(),
        doubt: Some(Box::new(doubt)),
    }
}

fn refused(refusals: &Refusals, reference: &str) -> String {
    refusals
        .get(reference, "confirmed")
        .unwrap_err()
        .to_string()
}

#[test]
fn test_refusals_reference_gives_the_exact_refusal_each_time() {
    let mut refusals = Refusals::default();
    let references = [1, 2].map(|n| refusals.keep(&refusal(n)).unwrap());
    for _ in 0..2 {
        for (reference, n) in references.iter().zip([1, 2]) {
            assert_eq!(refusals.get(reference, "confirmed").unwrap(), &refusal(n));
        }
    }
}

#[test]
fn test_refusals_refuse_what_names_none() {
    let mut refusals = Refusals::default();
    let reference = refusals.keep(&refusal(1)).unwrap();
    let never_given = bytes_text(&[7; 16]);
    let longer = format!("{reference}AA");
    for other in [
        "",
        "1",
        "not a reference",
        never_given.as_str(),
        &reference[1..],
        longer.as_str(),
    ] {
        assert_eq!(refused(&refusals, other), "invalid confirmed", "{other}");
    }
    let given = fixed_bytes::<16>(&reference, "confirmed").unwrap();
    for at in 0..given.len() {
        let mut other = given;
        other[at] ^= 1;
        assert_eq!(refused(&refusals, &bytes_text(&other)), "invalid confirmed");
    }
}

#[test]
fn test_refusals_reference_from_an_earlier_session_names_none() {
    let mut earlier = Refusals::default();
    let reference = earlier.keep(&refusal(1)).unwrap();
    // The same refusal is shown again, first of its session as before.
    let mut refusals = Refusals::default();
    let again = refusals.keep(&refusal(1)).unwrap();
    assert_ne!(again, reference);
    assert_eq!(refused(&refusals, &reference), "invalid confirmed");
}

#[test]
fn test_refusals_equal_ones_share_a_reference_and_others_do_not() {
    let mut refusals = Refusals::default();
    let reference = refusals.keep(&refusal(1)).unwrap();
    assert_ne!(refusals.keep(&refusal(2)).unwrap(), reference);
    assert_eq!(refusals.keep(&refusal(1)).unwrap(), reference);
    assert_eq!(refusals.kept.len(), 2);
}

#[test]
fn test_refusals_drop_the_one_shown_longest_ago_for_a_new_one() {
    let mut refusals = Refusals::default();
    let references: Vec<String> = (0..MAX_REFUSALS)
        .map(|n| refusals.keep(&refusal(n)).unwrap())
        .collect();
    // Shown again, the first isn't the one shown longest ago. Nothing is dropped for it.
    assert_eq!(refusals.keep(&refusal(0)).unwrap(), references[0]);
    for (n, reference) in references.iter().enumerate() {
        assert_eq!(refusals.get(reference, "confirmed").unwrap(), &refusal(n));
    }
    let new = refusals.keep(&refusal(MAX_REFUSALS)).unwrap();
    assert_eq!(refused(&refusals, &references[1]), "invalid confirmed");
    let left = references.iter().chain([&new]).enumerate();
    for (n, reference) in left.filter(|(n, _)| *n != 1) {
        assert_eq!(refusals.get(reference, "confirmed").unwrap(), &refusal(n));
    }
    assert_eq!(refusals.kept.len(), MAX_REFUSALS);
    // Shown again after it was dropped, it gets another reference.
    assert_ne!(refusals.keep(&refusal(1)).unwrap(), references[1]);
}

#[test]
fn test_refusals_keep_only_what_a_user_may_confirm() {
    let mut refusals = Refusals::default();
    let view = RefusalView::new(&PaymentRefusal::from(Refusal::AlreadyPaid), &mut refusals);
    assert!(view.reference.is_none());
    assert!(refusals.kept.is_empty());
    let view = RefusalView::new(&PaymentRefusal::from(refusal(1)), &mut refusals);
    let reference = view.reference.unwrap();
    assert_eq!(refusals.get(&reference, "confirmed").unwrap(), &refusal(1));
}

#[test]
fn test_refusals_debug_shows_only_how_many() {
    let mut refusals = Refusals::default();
    refusals.keep(&refusal(1)).unwrap();
    assert_eq!(format!("{refusals:?}"), "Refusals { kept: 1 }");
}
