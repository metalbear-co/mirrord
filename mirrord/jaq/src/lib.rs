#[cfg(target_os = "linux")]
pub mod sandbox;
#[cfg(not(target_os = "linux"))]
#[path = "sandbox_in_process.rs"]
pub mod sandbox;

use thiserror::Error;

#[derive(Error, Debug)]
pub enum JqError {
    #[error("jq filter could not be parsed. Code: {jq_code}.{}", error.as_ref().map(|e| format!(" Parse error: {e}")).unwrap_or_default())]
    Load {
        jq_code: String,
        error: Option<String>,
    },
    #[error("jq filter does not compile. Code: {jq_code}. Compile error: {error}")]
    Compile { jq_code: String, error: String },
}

pub type Result<T> = std::result::Result<T, JqError>;

type CompileError<'a> = Vec<(
    jaq_core::load::File<&'a str, ()>,
    Vec<(&'a str, jaq_core::compile::Undefined)>,
)>;

const FILE_PREFIX: &str = "In code: ";
const UNDEFINED_PREFIX: &str = "Undefined ";
const BETWEEN_SYMBOL_TYPE_AND_IDENTIFIER: &str = ": ";

const fn symbol_type_name_len(symbol_type: &jaq_core::compile::Undefined) -> usize {
    match symbol_type {
        jaq_core::compile::Undefined::Var => "variable".len(),
        jaq_core::compile::Undefined::Mod => "module".len(),
        jaq_core::compile::Undefined::Label => "label".len(),
        jaq_core::compile::Undefined::Filter(_) => "filter".len(),
        _ => 8, // arbitrary capacity for future symbol types.
    }
}

// dumb optimization just for fun: avoiding unnecessary allocations when creating
// the compile error string by estimating the final string length and pre-allocating
// a String with that capacity.
fn estimated_string_len(error: &CompileError) -> usize {
    let mut capacity = FILE_PREFIX.len() * error.len();
    capacity += error.len(); // for the newline after the file code.
    for (file, undefineds) in error {
        capacity += file.code.len();
        capacity += UNDEFINED_PREFIX.len() * undefineds.len();
        capacity += BETWEEN_SYMBOL_TYPE_AND_IDENTIFIER.len() * undefineds.len();
        capacity += undefineds.len(); // for the newline after each undefined symbol.
        for (identifier, symbol_type) in undefineds {
            capacity += symbol_type_name_len(symbol_type);
            capacity += identifier.len();
        }
    }
    capacity
}

fn compiler_error_to_string(error: CompileError) -> String {
    let capacity = estimated_string_len(&error);
    let mut compile_error = String::with_capacity(capacity);
    for (file, undefineds) in error {
        compile_error += FILE_PREFIX;
        compile_error += file.code;
        compile_error.push('\n');
        for (identifier, symbol_type) in undefineds {
            compile_error += UNDEFINED_PREFIX;
            compile_error += symbol_type.as_str();
            compile_error += BETWEEN_SYMBOL_TYPE_AND_IDENTIFIER;
            compile_error += identifier;
            compile_error.push('\n');
        }
    }
    compile_error
}

/// Builtins of `jaq_std` that reach outside the program.
///
/// * `env` reads the environment of the process that runs it,
/// * `halt` and `halt_error` exit that process in jaq 2, which agents and operators of older
///   releases run. jaq 3 only ends the program's output, but a filter that a newer CLI accepts
///   still reaches those.
///
/// Filters are written by user, and a user-defined program should not be able to call these
/// in a shared environment. Such program should fail to compile.
pub(crate) const DENIED_BUILTINS: &[&str] = &["env", "halt", "halt_error"];

/// Definitions of jaq 2's library that jaq 3 dropped, so that every filter mirrord accepted on
/// jaq 2 still compiles, with the same results:
///
/// * `@csv` and `@tsv`, which jaq 3 moved out of its standard library,
/// * `path_values`, jaq 2's own helper, every `[path, value]` pair below the input,
/// * `input` and `inputs`, which read further inputs, and a filter never has any: they produce
///   nothing.
const COMPAT_DEFS: &str = r#"
def @csv: .[] |= if . >= "" then "\"\(split("\"") | join("\"\""))\"" elif . == null then "" else "\(.)" end | join(",");
def @tsv: .[] |= if . >= "" then split("\\") | join("\\\\") | split("\n") | join("\\n") | split("\r") | join("\\r") | split("\t") | join("\\t") | split("\u0000") | join("\\0") elif . == null then "" else "\(.)" end | join("\t");
def path_values: skip(1; path_value(..));
def input: empty;
def inputs: empty;
"#;

/// Every definition a filter can call: jaq's library and [`COMPAT_DEFS`], minus
/// [`DENIED_BUILTINS`].
pub(crate) fn library_defs() -> impl Iterator<Item = jaq_core::load::parse::Def<&'static str>> {
    // `COMPAT_DEFS` is a constant, so this fails on every call or on none, and the tests call it.
    let compat = jaq_core::load::parse(COMPAT_DEFS, |parser| parser.defs())
        .expect("`COMPAT_DEFS` should parse");
    jaq_core::defs()
        .chain(jaq_std::defs())
        .chain(jaq_json::defs())
        .chain(compat)
        .filter(|def| !DENIED_BUILTINS.contains(&def.name))
}

/// Every native function a filter can call: jaq's, minus [`DENIED_BUILTINS`].
pub(crate) fn library_funs() -> impl Iterator<Item = jaq_core::native::Fun<Data>> {
    jaq_core::funs()
        .chain(jaq_std::funs())
        .chain(jaq_json::funs())
        .filter(|(name, ..)| !DENIED_BUILTINS.contains(name))
}

type Data = jaq_core::data::JustLut<jaq_json::Val>;

/// A compiled jq program, as [`compile_jq`] returns it. Not to be confused with `sandbox::Filter`,
/// the source of a program the sandbox has checked.
pub type CompiledFilter = jaq_core::Filter<Data>;

/// Compiles a jq program in this process, with the standard library minus [`DENIED_BUILTINS`].
///
/// Nothing bounds the compile: a deeply nested program can overflow this thread's stack. Use it
/// only to check a filter on the machine of the user who wrote it, as the CLI's config checks do.
/// A service that runs other people's filters uses `sandbox::Sandbox`.
pub fn compile_jq(code: &str) -> Result<CompiledFilter> {
    let file = jaq_core::load::File { code, path: () };
    let loader = jaq_core::load::Loader::new(library_defs());
    let arena = jaq_core::load::Arena::default();
    let modules = loader.load(&arena, file).map_err(|errors| {
        // Since we only load 1 file, there should only be 1 error, take first.
        JqError::Load {
            jq_code: code.to_owned(),
            error: errors.first().map(|err| format!("{:?}", err.1)),
        }
    })?;

    let filter = jaq_core::Compiler::default().with_funs(library_funs());

    // Convert the compile errors into a human-readable string using our helper.
    filter.compile(modules).map_err(|errors| JqError::Compile {
        jq_code: code.to_owned(),
        error: compiler_error_to_string(errors),
    })
}

#[cfg(test)]
mod tests {
    use jaq_core::compile::Undefined;

    use super::*;

    #[test]
    fn jq_verification_valid_programs() {
        assert!(compile_jq(".snow").is_ok());
        assert!(compile_jq("{snow, wind}").is_ok());
        assert!(compile_jq(".[]").is_ok());
        assert!(compile_jq(".[] | select(.snow > 25)").is_ok());
    }

    #[test]
    fn jq_verification_fails_on_invalid_programs() {
        assert!(compile_jq("snow").is_err());
        assert!(compile_jq("").is_err());
        assert!(compile_jq("idk | whatever").is_err());
    }

    #[test]
    fn jq_verification_rejects_denied_builtins() {
        for (program, builtin) in [
            ("env | has(\"PATH\")", "env"),
            (".a or (env.HOME == \"/root\")", "env"),
            ("halt", "halt"),
            ("halt_error", "halt_error"),
            ("halt_error(1)", "halt_error"),
        ] {
            match compile_jq(program) {
                Err(JqError::Compile { error, .. }) => assert!(
                    error.contains(&format!("Undefined filter: {builtin}")),
                    "{program:?} failed with an unexpected error: {error}"
                ),
                Ok(_) => panic!("{program:?} should fail to compile"),
                Err(other) => panic!("{program:?} failed with an unexpected error: {other:?}"),
            }
        }
    }

    #[test]
    fn test_estimate_string_len() {
        // This error doesn't make sens (complains about undefined symbols that don't appear in the
        // code) but that doesn't matter, we're just testing the string conversion and the
        // length estimation.
        let err = vec![
            (
                jaq_core::load::File {
                    code: "whatever whatever | whatever",
                    path: (),
                },
                vec![
                    ("var1", Undefined::Var),
                    ("mod1", Undefined::Mod),
                    ("lbl", Undefined::Label),
                    ("fltr", Undefined::Filter(0)),
                ],
            ),
            (
                jaq_core::load::File {
                    code: "some more jq code I guess",
                    path: (),
                },
                vec![("x", Undefined::Var)],
            ),
        ];

        let estimated = estimated_string_len(&err);
        let compile_error_string = compiler_error_to_string(err);
        println!("{compile_error_string}");
        let actual = compile_error_string.len();
        assert_eq!(
            estimated, actual,
            "estimated capacity should match actual generated string length"
        );

        // Additional simple case: single file, single undefined
        let minimal_err = vec![(
            jaq_core::load::File {
                code: "wow | such jq | much filter",
                path: (),
            },
            vec![("tomato_counter", Undefined::Var)],
        )];

        assert_eq!(
            estimated_string_len(&minimal_err),
            compiler_error_to_string(minimal_err).len()
        );
    }
}
