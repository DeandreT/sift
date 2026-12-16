use super::*;

#[test]
fn interrupted_review_is_cancellation_not_invalid_input() {
    let error = reviewed::<()>(Err("Review cancelled."), true).expect_err("cancelled");
    assert_eq!(error.kind.exit(), 130);
    let error = reviewed::<()>(Err("bad input"), false).expect_err("invalid");
    assert_eq!(error.kind.exit(), 2);
}

#[test]
fn final_wave_interruptions_preserve_review_and_possible_effects() {
    for (reason, sent, unknown, exit) in [
        (StopReason::Cancelled, 0, 0, 130),
        (StopReason::Cancelled, 1, 0, 6),
        (StopReason::Retired, 0, 0, 4),
        (StopReason::Retired, 1, 0, 6),
        (StopReason::Unknown, 0, 1, 6),
        (StopReason::Unknown, 1, 1, 6),
        (StopReason::Journal, 1, 0, 6),
    ] {
        let report = Report {
            reason: Some(reason),
            sent,
            unknown,
            not_started: 1,
            ..Report::default()
        };
        let result = outcome("fixture", report);
        assert_eq!(result.items[0]["review"], "fixture");
        assert_eq!(result.items[0]["applied"].is_null(), unknown > 0);
        assert_eq!(result.could_have_written(), exit == 6);
        assert_eq!(result.error.expect("incomplete").kind.exit(), exit);
    }
    let report = Report {
        not_started: 1,
        ..Report::default()
    };
    assert_eq!(
        outcome("fixture", report)
            .error
            .expect("incomplete")
            .kind
            .exit(),
        4
    );
}
