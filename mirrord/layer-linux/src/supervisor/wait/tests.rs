use super::*;

#[test]
fn next_sample_follows_the_schedule() {
    let since = Instant::now();
    let ms = Duration::from_millis;
    assert_eq!(next_sample(since, since), since + ms(10));
    assert_eq!(next_sample(since, since + ms(3)), since + ms(10));
    assert_eq!(next_sample(since, since + ms(10)), since + ms(20));
    assert_eq!(next_sample(since, since + ms(1500)), since + ms(1550));
}
