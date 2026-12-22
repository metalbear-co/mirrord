//! The mirrord docs, guides and skills compiled into this binary, which `mirrord mcp` answers from
//! without network access.
//!
//! The build packs them from `docs/docs`, `guides/guides` and `skills/skills` at the repository
//! root, so a binary serves those of the checkout it is built from. The tests below are the checks
//! the content has to pass to ship, so a pull request that breaks a page or a skill fails them.

use std::{collections::BTreeMap, io::Read, ops::Not, sync::LazyLock};

use flate2::read::GzDecoder;
use serde_json::Value;
use thiserror::Error;

/// The docs, guides and skills as a gzipped tar, which Bazel packs (`:corpus` in `BUILD.bazel`),
/// with each file at its path in the repository, e.g. `skills/skills/mirrord-up/SKILL.md`.
///
/// A Cargo build gets an empty placeholder from `.cargo/config.toml`, so that it compiles, and then
/// has nothing to serve.
static ARCHIVE: &[u8] = include_bytes!(env!("MIRRORD_BUNDLED_MCP_CORPUS"));

/// Every packed file, keyed by its path in `docs/`, `guides/` or `skills/`, e.g.
/// `skills/mirrord-up/SKILL.md` for `skills/skills/mirrord-up/SKILL.md`, which is the file's path
/// in the repository it was imported from, `metalbear-co/docs` or `metalbear-co/skills`.
pub(crate) static FILES: LazyLock<BTreeMap<String, String>> = LazyLock::new(|| {
    if ARCHIVE.is_empty() {
        return BTreeMap::new();
    }

    let mut archive = tar::Archive::new(GzDecoder::new(ARCHIVE));
    let entries = archive.entries().expect("the build packs a valid archive");
    entries
        .map(|entry| entry.expect("the build packs a valid archive"))
        // The archive also has an entry for each directory.
        .filter(|entry| entry.header().entry_type().is_file())
        .map(|mut entry| {
            let path = entry
                .path()
                .expect("the build packs valid paths")
                .components()
                .skip(1)
                .map(|component| component.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            let mut contents = Vec::with_capacity(entry.size() as usize);
            entry
                .read_to_end(&mut contents)
                .expect("the build packs a valid archive");
            let contents = String::from_utf8(contents)
                .unwrap_or_else(|_| panic!("the build packs only UTF-8 files, but `{path}` isn't"));
            (path, contents)
        })
        .collect()
});

/// A skill from `skills/skills`, served by `get_skill` and as an MCP prompt and resource.
pub(crate) struct Skill<'a> {
    /// From the `SKILL.md` front matter; tells the agent when to use the skill.
    pub(crate) description: String,
    /// The `SKILL.md`, front matter included.
    pub(crate) body: &'a str,
    /// The skill's other files, keyed by their path in its directory, e.g.
    /// `references/known-issues.md`.
    pub(crate) files: BTreeMap<&'a str, &'a str>,
}

impl Skill<'_> {
    /// The skill `name` as one message, for `get_skill` and the prompts: its `SKILL.md`, followed
    /// by where to get the files it bundles, which the skill refers to by path.
    pub(crate) fn text(&self, name: &str) -> String {
        let mut text = self.body.to_owned();
        if self.files.is_empty().not() {
            text.push_str(&format!(
                "\n\nThis skill bundles these files, which the `get_skill` tool returns given \
                `name: \"{name}\"` and the file's path as `file`: {}\n",
                list(self.files.keys()),
            ));
        }
        text
    }
}

/// Every skill that loads, keyed by name. Skills that don't are left out rather than failing the
/// server; the tests below keep them from shipping.
pub(crate) static SKILLS: LazyLock<BTreeMap<&'static str, Skill<'static>>> =
    LazyLock::new(|| load_skills(&FILES).0);

/// The skill `name`, for `get_skill`, the prompts and the resources alike.
pub(crate) fn skill<'s, 'a>(
    skills: &'s BTreeMap<&'a str, Skill<'a>>,
    name: &str,
) -> Result<&'s Skill<'a>, UnknownSkill> {
    skills.get(name).ok_or_else(|| UnknownSkill {
        name: name.to_owned(),
        available: list(skills.keys()),
    })
}

/// Names the available skills, so the agent can retry with one of them.
#[derive(Debug, Error)]
#[error("unknown skill `{name}`, the available skills are: {available}")]
pub struct UnknownSkill {
    name: String,
    available: String,
}

/// Names for a message, e.g. `` `mirrord-up`, `mirrord-ci` ``.
pub(crate) fn list<'a>(names: impl Iterator<Item = &'a &'a str>) -> String {
    names
        .map(|name| format!("`{name}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Loads the skills in `files`: every directory under `skills/` is one, and needs a `SKILL.md`
/// whose front matter names it and describes it. Returns the skills that load, and why the others
/// don't.
pub(crate) fn load_skills(
    files: &BTreeMap<String, String>,
) -> (BTreeMap<&str, Skill<'_>>, Vec<String>) {
    let mut dirs: BTreeMap<&str, BTreeMap<&str, &str>> = BTreeMap::new();
    for (path, contents) in files {
        if let Some((skill, file)) = path
            .strip_prefix("skills/")
            .and_then(|path| path.split_once('/'))
        {
            dirs.entry(skill).or_default().insert(file, contents);
        }
    }

    let mut skills = BTreeMap::new();
    let mut issues = Vec::new();
    for (name, mut files) in dirs {
        let skill = match files.remove("SKILL.md") {
            Some(body) => parse_skill(name, body, files),
            None => Err("missing".to_owned()),
        };
        match skill {
            Ok(skill) => {
                skills.insert(name, skill);
            }
            Err(issue) => issues.push(format!("skills/{name}/SKILL.md: {issue}")),
        }
    }
    (skills, issues)
}

/// Reads the skill `name` from its `SKILL.md` (`body`) and the other files in its directory.
fn parse_skill<'a>(
    name: &str,
    body: &'a str,
    files: BTreeMap<&'a str, &'a str>,
) -> Result<Skill<'a>, String> {
    let front_matter = front_matter(body).ok_or("no front matter")?;
    let front_matter: Value = serde_saphyr::from_str(front_matter)
        .map_err(|error| format!("invalid front matter: {error}"))?;
    let field = |field| {
        front_matter
            .get(field)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| value.is_empty().not())
    };
    if field("name") != Some(name) {
        return Err(format!("`name` must be `{name}`"));
    }
    let description = field("description").ok_or("no `description`")?;
    Ok(Skill {
        description: description.to_owned(),
        body,
        files,
    })
}

/// A file of the docs, guides or skills, as `search_docs`, `read_doc` and the resources serve it.
pub(crate) struct Page {
    pub(crate) title: String,
    /// Where the page is published, for linking the user to it.
    pub(crate) source_url: String,
    pub(crate) resource_uri: String,
    pub(crate) body: &'static str,
}

/// Every page served, keyed by its path in [`FILES`], e.g. `docs/using-mirrord/targetless.md`. A
/// guide that isn't in the sidebar is left out, because GitBook doesn't publish it.
pub(crate) static PAGES: LazyLock<BTreeMap<&'static str, Page>> = LazyLock::new(|| {
    let guide_urls = FILES
        .get("guides/SUMMARY.md")
        .map(|sidebar| guide_urls(sidebar))
        .unwrap_or_default();
    FILES
        .iter()
        .filter_map(|(path, body)| {
            let source_url = match path.strip_prefix("guides/") {
                Some(guide) => guide_urls.get(guide)?.clone(),
                None => source_url(path),
            };
            let page = Page {
                title: title(path, body),
                source_url,
                resource_uri: resource_uri(path),
                body,
            };
            Some((path.as_str(), page))
        })
        .collect()
});

/// The `title` (docs and guides) or `name` (skills) in the front matter, else the first heading,
/// else the file name.
fn title(path: &str, body: &str) -> String {
    let from_front_matter = front_matter(body)
        .and_then(|front_matter| serde_saphyr::from_str::<Value>(front_matter).ok())
        .and_then(|front_matter| {
            ["title", "name"].into_iter().find_map(|field| {
                front_matter
                    .get(field)?
                    .as_str()
                    .map(str::trim)
                    .filter(|title| title.is_empty().not())
                    .map(str::to_owned)
            })
        });
    from_front_matter
        .or_else(|| {
            body.lines()
                .find_map(|line| line.strip_prefix("# "))
                .map(|heading| heading.trim().to_owned())
        })
        .unwrap_or_else(|| path.rsplit('/').next().unwrap_or(path).to_owned())
}

/// The published URL of every guide in `sidebar`, the guides' `SUMMARY.md`, keyed by the guide's
/// path next to it, e.g. `ci/claude-ship.md`.
///
/// GitBook builds a page's URL from its place in the sidebar rather than from its directory: the
/// title of its group, the file names of the pages it is nested under, and its own file name. Docs
/// don't need this, because the site redirects the URLs that follow from their paths. Those of the
/// guides return a 404.
fn guide_urls(sidebar: &str) -> BTreeMap<String, String> {
    let mut group = String::new();
    // The indentation and URL segment of the current page and the pages it is nested under.
    let mut ancestors: Vec<(usize, &str)> = Vec::new();
    let mut urls = BTreeMap::new();
    for line in sidebar.lines() {
        if let Some(title) = line.strip_prefix("## ") {
            group = title
                .split(|character: char| character.is_ascii_alphanumeric().not())
                .filter(|word| word.is_empty().not())
                .collect::<Vec<_>>()
                .join("-")
                .to_lowercase();
            continue;
        }
        // An entry is `* [Title](path.md "Sidebar title")`, with the sidebar title optional.
        let Some((indentation, page)) = line.split_once("* [").and_then(|(indentation, link)| {
            let (_, target) = link.split_once("](")?;
            let page = target.split([' ', ')']).next()?.strip_suffix(".md")?;
            Some((indentation.len(), page))
        }) else {
            continue;
        };
        // A directory's `README.md` is published under the directory's name.
        let segment = page
            .rsplit('/')
            .find(|segment| *segment != "README")
            .unwrap_or_default();
        ancestors.retain(|(ancestor, _)| *ancestor < indentation);
        ancestors.push((indentation, segment));

        let url = ["https://metalbear.com/mirrord/docs/guides", group.as_str()]
            .into_iter()
            .chain(ancestors.iter().map(|(_, segment)| *segment))
            .filter(|segment| segment.is_empty().not())
            .collect::<Vec<_>>()
            .join("/");
        urls.insert(format!("{page}.md"), url);
    }
    urls
}

/// The URL of a docs page or a skill file; [`guide_urls`] has those of the guides.
///
/// Docs are published on `metalbear.com`, a directory's `README.md` at the directory's URL. Skills
/// link to their file in `skills/skills` of the mirrord repository, at the release tag of this
/// version, which holds the files a release binary embeds. A build between releases links to the
/// last release, whose file may be older, or missing if that release predates `skills/` in the
/// repository. The build can't name its own commit, since a Docker build from a Git context has no
/// `.git`, and a link to `main` would drift from what the binary serves and break when a file
/// moves.
fn source_url(path: &str) -> String {
    match path.strip_prefix("docs/") {
        Some(page) => {
            let page = page.strip_suffix(".md").unwrap_or(page);
            let page = match page.strip_suffix("README") {
                Some(directory) => directory.to_owned(),
                None => format!("{page}/"),
            };
            format!("https://metalbear.com/mirrord/docs/{page}")
        }
        // `path` is the skill file's path in `skills/` (see `FILES`).
        None => format!(
            "https://github.com/metalbear-co/mirrord/blob/{}/skills/{path}",
            env!("CARGO_PKG_VERSION")
        ),
    }
}

/// `mirrord://docs/<path>` for docs and `mirrord://guides/<path>` for guides. A skill's `SKILL.md`
/// is the skill's own resource, `mirrord://skills/<name>`, and its other files are under it.
fn resource_uri(path: &str) -> String {
    match path.strip_prefix("skills/") {
        Some(file) => {
            let file = file.strip_suffix("/SKILL.md").unwrap_or(file);
            format!("mirrord://skills/{file}")
        }
        None => format!("mirrord://{path}"),
    }
}

/// The YAML between the `---` lines that open a page, if it has any.
pub(crate) fn front_matter(page: &str) -> Option<&str> {
    let rest = page.strip_prefix("---\n")?;
    let end = rest.find("\n---\n")?;
    rest.get(..end)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::Value;

    use super::{FILES, front_matter, load_skills};

    /// Pages whose front matter isn't valid YAML.
    fn page_issues(files: &BTreeMap<String, String>) -> Vec<String> {
        files
            .iter()
            .filter_map(|(path, page)| {
                let error = serde_saphyr::from_str::<Value>(front_matter(page)?).err()?;
                Some(format!("{path}: invalid front matter: {error}"))
            })
            .collect()
    }

    #[test]
    fn pages_parse() {
        let issues = page_issues(&FILES);
        assert!(issues.is_empty(), "{}", issues.join("\n"));
    }

    #[test]
    fn skills_load() {
        let (_, issues) = load_skills(&FILES);
        assert!(issues.is_empty(), "{}", issues.join("\n"));
    }

    #[test]
    fn broken_corpus_is_caught() {
        let files: BTreeMap<String, String> = [
            ("docs/page.md", "---\ntitle: [unclosed\n---\n# Page\n"),
            ("skills/no-skill-md/README.md", "# Readme\n"),
            (
                "skills/misnamed/SKILL.md",
                "---\nname: other\ndescription: d\n---\n",
            ),
            (
                "skills/good/SKILL.md",
                "---\nname: good\ndescription: d\n---\n",
            ),
        ]
        .into_iter()
        .map(|(path, page)| (path.to_owned(), page.to_owned()))
        .collect();

        assert_eq!(page_issues(&files).len(), 1);
        let (skills, issues) = load_skills(&files);
        assert_eq!(skills.into_keys().collect::<Vec<_>>(), ["good"]);
        assert_eq!(
            issues,
            [
                "skills/misnamed/SKILL.md: `name` must be `misnamed`",
                "skills/no-skill-md/SKILL.md: missing",
            ]
        );
    }
}
