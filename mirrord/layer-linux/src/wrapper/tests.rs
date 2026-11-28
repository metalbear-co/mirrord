use std::ffi::{OsStr, OsString};

use rstest::rstest;

use super::*;

/// The supervisor gives each hidden variable back its own name, including a variable whose own name
/// starts with the prefix of the hidden names, and a variable of the user's keeps its name.
#[rstest]
#[case::loader_variable("LD_LIBRARY_PATH", true)]
#[case::tunables("GLIBC_TUNABLES", true)]
#[case::named_like_a_hidden_variable("MIRRORD_LAYER_LINUX_HIDDEN_LD_LIBRARY_PATH", true)]
#[case::prefix_alone("MIRRORD_LAYER_LINUX_HIDDEN_", true)]
#[case::other_variable("PATH", false)]
fn hidden_names_are_revealed(#[case] name: &str, #[case] hidden: bool) {
    let name = OsStr::new(name);
    let hidden_name = hidden_loader_variable(name);
    assert_eq!(hidden_name.is_some(), hidden, "{name:?} -> {hidden_name:?}");

    let passed_name = hidden_name.unwrap_or_else(|| name.to_owned());
    let revealed = revealed_loader_variable(&passed_name).unwrap_or(&passed_name);
    assert_eq!(revealed, name);
}

/// A name with the prefix of the hidden names that no variable is hidden under keeps its name.
#[rstest]
#[case::prefix_alone("MIRRORD_LAYER_LINUX_HIDDEN_")]
#[case::other_variable("MIRRORD_LAYER_LINUX_HIDDEN_PATH")]
fn other_names_with_the_prefix_are_kept(#[case] name: &str) {
    assert_eq!(revealed_loader_variable(&OsString::from(name)), None);
}
