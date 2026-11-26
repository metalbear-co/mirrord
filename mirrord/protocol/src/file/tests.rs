use super::nanos_since_epoch;

/// A time whose seconds alone are beyond the nanoseconds that an `i64` holds still converts
/// exactly when the time with its nanoseconds fits, and a time that doesn't fit gets the nearest
/// one that does.
#[test]
fn nanos_since_epoch_at_the_limits() {
    assert_eq!(nanos_since_epoch(-9_223_372_037, 145_224_192), i64::MIN);
    assert_eq!(nanos_since_epoch(-9_223_372_037, 0), i64::MIN);
    assert_eq!(nanos_since_epoch(9_223_372_036, 854_775_807), i64::MAX);
    assert_eq!(nanos_since_epoch(9_223_372_037, 0), i64::MAX);
}
