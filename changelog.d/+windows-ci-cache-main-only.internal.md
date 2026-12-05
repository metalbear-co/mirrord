The Windows test and lint jobs save their Rust build cache from `main` only, so other branches no longer push `main`'s cache out of the repository's cache storage.
