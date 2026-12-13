# Contributing to dnglab

Thanks for helping with dnglab and rawler. Please read these guidelines before
you open a pull request. The pull request template asks you to confirm that your
contribution follows them.

To contribute raw samples, see [CONTRIBUTE_SAMPLES.md](CONTRIBUTE_SAMPLES.md).

## License
dnglab and rawler are licensed under the [LGPL-2.1](LICENSE). Your contribution
is published under the same license. Only submit code that you wrote yourself,
or code whose license allows its use under the LGPL-2.1. If you take code from
another project, name the project and its license in the pull request.

## File headers
Start new source files with the license and the copyright of the dnglab
authors:

```rust
// SPDX-License-Identifier: LGPL-2.1-only
// Copyright The dnglab Authors
```

Don't add a copyright line with your name to a file header, also not when you
change a file. The git history records who wrote what. Leave existing copyright
lines as they are. If you take code from another project, keep its copyright
lines and add the project to [AUTHORS](AUTHORS).

## Patents
Your contribution must not be based on a patent: don't take an algorithm or its
implementation from the description or the claims of a patent. When you confirm
in the pull request that you follow these guidelines, you also state that your
change was not created based on a patent. See [License and legal
considerations](README.md#license-and-legal-considerations).

## AI-assisted contributions
This project accepts contributions made with the help of AI. However, your PR
description must clearly communicate that you fully understand the change, can
answer questions about it, and are prepared to maintain the code in the future.
When in doubt, it's very likely that your PR will be closed without further
response.

## Samples
A change to how raw files are decoded needs samples to test it. Check
[rawdb.dnglab.org](https://rawdb.dnglab.org) for samples of the cameras and
modes your change affects, and name them in the pull request. If there are none,
upload them first (see [CONTRIBUTE_SAMPLES.md](CONTRIBUTE_SAMPLES.md)). A
maintainer starts the rawdb tests for pull requests that need them. If your
change alters the output for existing samples, say so in the pull request.

## Code
- Format the code with `cargo fmt` and keep `cargo clippy` free of warnings.
- `cargo test` must pass.
- Panics on corrupt files are no bug by themselves, see [A note about processing
  of untrusted files](README.md#a-note-about-processing-of-untrusted-files).
- If you change the render pipeline, update [docs/render.md](docs/render.md).

## Commits and pull requests
- Keep one topic per pull request and one logical change per commit.
- Start the commit subject with the crate for code changes, e.g.
  `rawler: decode 8-bit lossless JPEG raw data`.
- Fill in the pull request template.
