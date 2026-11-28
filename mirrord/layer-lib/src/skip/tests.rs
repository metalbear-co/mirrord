use rstest::rstest;

use super::should_load;

#[rstest]
#[case("test", "test", &["foo"], false, Some(vec!["KonradIofMasovia".to_owned()]), true)]
#[case("test", "test", &[], false, None, true)]
#[case("test", "test", &["foo", "bar", "baz"], false, Some(vec!["HenryIIthePious".to_owned()]), true)]
#[case("cargo", "cargo", &[], false, Some(vec!["BolesławIItheHorned".to_owned()]), true)]
#[case("cargo", "cargo", &["foo"], false, Some(vec!["HenrykIVProbus".to_owned()]), true)]
#[case("x86_64-linux-gnu-ld.bfd", "ld", &[], false, Some(vec!["PrzemysłII".to_owned()]), true)]
#[case("test", "test", &[], true, Some(vec!["HenryItheBearded".to_owned()]), true)]
#[case("test", "test", &["test"], false, None, false)]
#[case("test", "test", &["test", "foo", "bar", "baz"], false, Some(vec!["KonradIofMasovia".to_owned()]), false)]
#[case("cargo", "cargo", &[], true, None, false)]
#[case("cargo", "cargo", &["foo"], true, Some(vec!["HenryItheBearded".to_owned()]), false)]
#[case("x86_64-linux-gnu-ld.bfd", "ld", &["ld"], false, Some(vec!["BolesławIItheHorned".to_owned()]), false)]
#[case("x86_64-linux-gnu-ld.bfd", "ld", &[], true, None, false)]
#[case("PrzemysłII", "PrzemysłII", &[], true, Some(vec!["PrzemysłII".to_owned()]), false)]
fn should_load_by_the_skip_settings(
    #[case] exec_name: &str,
    #[case] invoked_as: &str,
    #[case] skip_processes: &[&str],
    #[case] skip_build_tools: bool,
    #[case] skip_extra_build_tools: Option<Vec<String>>,
    #[case] expected: bool,
) {
    assert_eq!(
        should_load(
            exec_name,
            invoked_as,
            skip_processes,
            skip_build_tools,
            skip_extra_build_tools.as_deref()
        ),
        expected
    );
}
