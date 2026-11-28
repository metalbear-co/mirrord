use super::*;

#[test]
fn parse_state_reads_the_field_after_the_comm() {
    assert_eq!(
        parse_state(b"42 (cat) S 1 42 42 0"),
        Some(ProcState::Sleeping)
    );
    assert_eq!(parse_state(b"42 (a) b) D 1 42"), Some(ProcState::Waiting));
    assert_eq!(parse_state(b"42 (cat"), None);
    assert_eq!(parse_state(b""), None);
}

#[test]
fn next_sample_follows_the_schedule() {
    let epoch = Instant::now();
    let ms = Duration::from_millis;
    let since = epoch + ms(3);
    assert_eq!(next_sample(since, since, epoch), since + ms(10));
    assert_eq!(next_sample(since, since + ms(3), epoch), since + ms(10));
    assert_eq!(next_sample(since, since + ms(10), epoch), epoch + ms(20));
    assert_eq!(
        next_sample(since, since + ms(1500), epoch),
        epoch + ms(1550)
    );
}

/// The holds that started at different times are sampled at the same instants, so that one
/// wakeup of the runtime serves all of them.
#[test]
fn holds_share_their_samples() {
    let epoch = Instant::now();
    let ms = Duration::from_millis;
    let now = epoch + ms(5000);
    let samples: Vec<Instant> = [ms(1200), ms(2017), ms(3999)]
        .into_iter()
        .map(|since| next_sample(epoch + since, now, epoch))
        .collect();
    assert_eq!(samples, [epoch + ms(5050); 3]);
}
