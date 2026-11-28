use super::*;

#[test]
fn take_front_splits_segments() {
    let segments: Segments = vec![(100, 3), (200, 0), (300, 4)];
    let mut queue: VecDeque<_> = segments.into();
    assert_eq!(take_front(&mut queue, 2), vec![(100, 2)]);
    assert_eq!(take_front(&mut queue, 3), vec![(102, 1), (300, 2)]);
    assert_eq!(take_front(&mut queue, 10), vec![(302, 2)]);
    assert!(take_front(&mut queue, 10).is_empty());
}
