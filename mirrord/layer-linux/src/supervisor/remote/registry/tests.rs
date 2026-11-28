use rstest::rstest;

use super::*;

#[rstest]
#[case::dummy("/memfd:mirrord-remote-17 (deleted)", Some(17))]
#[case::first_id("/memfd:mirrord-remote-0 (deleted)", Some(0))]
#[case::not_deleted("/memfd:mirrord-remote-17", None)]
#[case::no_id("/memfd:mirrord-remote- (deleted)", None)]
#[case::not_a_number("/memfd:mirrord-remote-1x (deleted)", None)]
#[case::other_memfd("/memfd:other-17 (deleted)", None)]
#[case::not_a_memfd("/remote/mirrord-remote-17 (deleted)", None)]
#[case::socket("socket:[123]", None)]
#[case::too_large("/memfd:mirrord-remote-99999999999999999999999 (deleted)", None)]
fn parses_the_ids_of_dummy_links(#[case] link: &str, #[case] id: Option<u64>) {
    assert_eq!(parse_dummy_link(link.as_bytes()), id.map(DummyId));
}
