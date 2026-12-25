//! The `read_doc` tool: serves one page of the embedded docs, guides and skills in full, by the
//! path `search_docs` returns, or lists every page.

use schemars::JsonSchema;
use serde::Deserialize;
use thiserror::Error;

use crate::{
    corpus::PAGES,
    tools::explain_config_option::{OPTION_PAGES, read_option},
};

/// How many paths an unknown path suggests.
const SUGGESTIONS: usize = 5;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadDocArgs {
    /// The page's path, as `search_docs` returns it, e.g. `docs/using-mirrord/targetless.md`, or
    /// `config/<file>/<option>` for a config option, e.g. `config/mirrord.json/agent.ttl`. Leave
    /// out to list every page.
    #[serde(default)]
    path: Option<String>,
}

#[derive(Debug, Error)]
pub enum ReadDocError {
    #[error("unknown page `{path}`, the closest pages are: {closest}")]
    UnknownPage { path: String, closest: String },
}

/// Answers in markdown: a page goes out as text, once, where structured output would also carry it
/// serialized as text, escaped.
pub fn read_doc(args: ReadDocArgs) -> Result<String, ReadDocError> {
    let Some(path) = args.path else {
        return Ok(PAGES
            .iter()
            .map(|(path, page)| format!("- `{path}`: {}\n", page.title))
            .collect());
    };

    if let Some(option) = read_option(&path) {
        return Ok(option);
    }
    let Some(page) = PAGES.get(path.as_str()) else {
        return Err(ReadDocError::UnknownPage {
            closest: closest(&path),
            path,
        });
    };
    Ok(format!(
        "Title: {}\nSource: {}\n\n{}",
        page.title, page.source_url, page.body
    ))
}

/// The known paths closest to `asked`, pages and config options alike: those ending with it first
/// (`targetless.md` for `docs/using-mirrord/targetless.md`), then by edit distance, then by path.
fn closest(asked: &str) -> String {
    let options = OPTION_PAGES.iter().map(|option| option.path.as_str());
    let mut ranked: Vec<(bool, f64, &str)> = PAGES
        .keys()
        .copied()
        .chain(options)
        .map(|path| {
            (
                path.ends_with(asked),
                strsim::normalized_levenshtein(asked, path),
                path,
            )
        })
        .collect();
    ranked.sort_by(
        |(suffix_a, similarity_a, path_a), (suffix_b, similarity_b, path_b)| {
            suffix_b
                .cmp(suffix_a)
                .then(similarity_b.total_cmp(similarity_a))
                .then(path_a.cmp(path_b))
        },
    );
    ranked
        .into_iter()
        .take(SUGGESTIONS)
        .map(|(_, _, path)| format!("`{path}`"))
        .collect::<Vec<_>>()
        .join(", ")
}
