Added an optional `index_manifests` parameter to `image_targets` in `bazel/image.bzl` so callers can gate image index and push targets behind a `select()` build flag.
