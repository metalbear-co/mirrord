use itertools::Itertools;
use rstest::rstest;

use crate::config::ContainerRuntimeCommand;

/// A `run` command with `runtime_args`.
fn run(runtime_args: &[&str]) -> ContainerRuntimeCommand {
    ContainerRuntimeCommand::Run {
        runtime_args: runtime_args.iter().map(|arg| (*arg).to_owned()).collect(),
    }
}

#[rstest]
#[case::separate_value(&["--rm", "--entrypoint", "/bin/sh", "debian"], true)]
#[case::joined_value(&["--entrypoint=/bin/sh", "debian"], true)]
#[case::none(&["-it", "--rm", "debian", "sh"], false)]
#[case::after_the_separator(&["--rm", "--", "debian", "--entrypoint"], false)]
#[case::the_programs_argument(&["debian", "/bin/echo", "--entrypoint=x"], false)]
#[case::after_options_with_values(
    &["-e", "A=1", "-v=/a:/a", "--name", "app", "debian", "/bin/echo", "--entrypoint", "x"],
    false
)]
#[case::after_short_flags(&["-dit", "debian", "/bin/echo", "--entrypoint=x"], false)]
#[case::after_a_short_option_with_its_value(&["-itp80:80", "--entrypoint=x", "debian"], true)]
#[case::after_a_flag_with_a_value(&["--rm=false", "--entrypoint=x", "debian"], true)]
#[case::after_an_unknown_option(&["--new-option", "debian", "--entrypoint=x", "img"], true)]
#[case::after_podmans_global_flag(&["--noout", "--entrypoint=x", "debian"], true)]
#[case::after_podmans_global_short_flag(&["-r", "--entrypoint=x", "debian"], true)]
fn finds_the_entrypoint_option_before_the_image(
    #[case] runtime_args: &[&str],
    #[case] expected: bool,
) {
    assert_eq!(run(runtime_args).options().has("entrypoint"), expected);
}

#[rstest]
#[case::with_a_command(&["-it", "--rm", "debian", "sh", "-c", "true"], Some(&["sh", "-c", "true"][..]))]
#[case::without_a_command(&["-d", "--name", "app", "debian"], Some(&[][..]))]
#[case::after_the_separator(&["--rm", "--", "debian", "sh"], Some(&["sh"][..]))]
#[case::after_a_global_flag(&["--insecure-registry", "debian", "sh"], Some(&["sh"][..]))]
#[case::without_an_image(&["-it", "--rm"], None)]
fn finds_the_command_after_the_image(
    #[case] runtime_args: &[&str],
    #[case] expected: Option<&[&str]>,
) {
    let command = run(runtime_args);
    let image_command = command
        .options()
        .image_command()
        .map(|command| command.iter().map(String::as_str).collect_vec());

    assert_eq!(image_command.as_deref(), expected);
}

#[test]
fn names_the_options_by_their_long_names() {
    let command = run(&[
        "-itu",
        "root",
        "-e=A=1",
        "--cap-add=SYS_ADMIN",
        "--rm",
        "--",
        "debian",
        "sh",
    ]);

    let options = command.options();
    assert_eq!(
        options.names,
        ["interactive", "tty", "user", "env", "cap-add", "rm"]
    );
    assert_eq!(options.image_and_command, ["debian", "sh"]);
}
