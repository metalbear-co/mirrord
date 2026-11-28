//! How the tests start an app under the seccomp layer, see [`run_wrapper`].

use std::{collections::HashMap, path::Path};

use mirrord_config::{
    LayerConfig, MIRRORD_LAYER_INTPROXY_ADDR, MIRRORD_TEST_INTPROXY_ADDR, config::ConfigContext,
};
use mirrord_test_utils::{TestProcess, python_path, run_command::run_mirrord};

/// Runs `cmdline` under `mirrord layer-linux wrapper`, with the environment that `mirrord exec`
/// would give the seccomp layer. [`MIRRORD_TEST_INTPROXY_ADDR`] in `env` must hold the address of a
/// test intproxy. The wrapper gets the configuration that `exec` would resolve from `env` and from
/// the file at `config_path`, and the intproxy's address.
///
/// The tests run the wrapper themselves, rather than `mirrord exec` with
/// `experimental.seccomp_layer`, so that a test runs under both layers with the same configuration.
pub(crate) async fn run_wrapper(
    cmdline: Vec<String>,
    mut env: HashMap<String, String>,
    config_path: Option<&Path>,
) -> TestProcess {
    let mut context = ConfigContext::default()
        .override_envs(&env)
        .override_env_opt(LayerConfig::FILE_PATH_ENV, config_path)
        .strict_env(true);
    let config = LayerConfig::resolve(&mut context).expect("resolve the configuration");

    env.insert(
        LayerConfig::RESOLVED_CONFIG_ENV.to_owned(),
        config.encode().expect("encode the configuration"),
    );
    env.insert(
        MIRRORD_LAYER_INTPROXY_ADDR.to_owned(),
        env.get(MIRRORD_TEST_INTPROXY_ADDR)
            .expect("the environment has the intproxy's address")
            .clone(),
    );
    if let Some(python_path) = python_path() {
        env.insert("PYTHONPATH".to_owned(), python_path.to_owned());
    }

    let args = ["layer-linux", "wrapper", "--"]
        .into_iter()
        .chain(cmdline.iter().map(String::as_str))
        .collect();
    let env = env
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();

    run_mirrord(args, env, None).await
}
