use itertools::Itertools;

use super::*;

/// No syscall matches two checks of [`build`], which can then come in any order.
#[test]
fn checks_are_disjoint() {
    let all = [NOTIFY_PATHS, LEGACY_PATHS, DENY].concat();
    assert!(all.iter().all_unique());
}
