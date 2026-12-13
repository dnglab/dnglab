# Agent instructions

## Examples

Every example in an `examples/` directory of the workspace must have a step
in `.github/workflows/ci-rawdb.yaml` that runs it. `cargo test` only compiles
examples; that job runs them with the rawdb sample cache and the API key.
Steps write the output of examples to `$RUNNER_TEMP`, not into the checkout.

## rawdb tests of pull requests

The rawdb tests run only for pull requests with the `ci:rawdb` label. The
workflow sets the commit status `rawdb` that the ruleset of `main` requires:
success without the label, otherwise the result of the tests.

A pull request that changes only camera definitions, rawdb snapshots and the
generated rawdb test files runs only the rawdb tests of the samples it touches.
`.github/scripts/select_rawdb_tests.py` decides that from the paths of the
changed files. Update its path rules in the same change when you move these
files or add new kinds of test data.

## Render pipeline documentation

`docs/render.md` describes the render pipeline from raw data to the output
files. Update it in the same change when you modify or extend the pipeline:
the plan and its operations in `rawler/src/imgop/render/`, the camera profile
render in `rawler/src/dng/profile_render/`, the processing steps and
`RenderOptions`, the color map, the highlight and HDR handling, the TIFF and
JPEG output in `rawler/src/imgop/develop.rs`, and the rendering for DNG
LinearRaw data and previews in `rawler/src/dng/convert.rs`. Keep the order of
the steps, the options table and the process-raw switches in it matching the
code.

## File headers

New source files start with `// SPDX-License-Identifier: LGPL-2.1-only` and
`// Copyright The dnglab Authors`. Don't add personal copyright lines and don't
change existing ones.

