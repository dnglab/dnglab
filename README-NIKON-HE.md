# Nikon NEF HE / HE★ Support for Rawler

This fork adds Nikon NEF High Efficiency (HE) and High Efficiency★ (HE★) decoding support to the Rawler RAW processing library.

The implementation connects Rawler to an externally installed, HE-enabled version of **LibRaw**, which performs the actual decoding of Nikon HE and HE★ image data.

## Overview

Nikon's HE and HE★ compression modes are used in cameras such as the Nikon Z8 and Z9. These files require a decoder that understands Nikon's High Efficiency compression format.

This implementation provides an integration path between Rawler and an external LibRaw build with Nikon HE support.

The design separates the responsibilities:

- **LibRaw:** Performs the actual Nikon HE / HE★ decoding.
- **C++ bridge:** Provides a small interface between LibRaw and Rust.
- **Rawler:** Detects Nikon HE / HE★ files, passes the original file data to the bridge, and receives the decoded pixel buffer.
- **RapidRAW:** Uses the modified Rawler dependency to load and process the resulting image.

## Architecture

```text
Nikon NEF HE / HE★ file
          |
          v
      Rawler (Rust)
          |
          v
    nefmod.rs (FFI)
          |
          v
 nikon_he_bridge.cpp
          |
          v
 External HE-enabled LibRaw
          |
          v
   Decoded pixel buffer
          |
          v
      Rawler (Rust)
          |
          v
       RapidRAW
```

The bridge does not implement the Nikon compression algorithm. It delegates decoding to LibRaw and returns the decoded pixel data to Rawler.

## Requirements

- Rust toolchain compatible with the DngLab project.
- A C++ compiler supported by the Rust `cc` build dependency.
- An externally installed LibRaw build with Nikon HE / HE★ decoding support.
- The LibRaw development headers and library.
- The `LIBRAW_HE_PREFIX` environment variable pointing to the LibRaw installation prefix.

The LibRaw installation is a separate prerequisite and is not included in this repository.

## Building

Set `LIBRAW_HE_PREFIX` to the prefix of your HE-enabled LibRaw installation.

For example:

```bash
export LIBRAW_HE_PREFIX="$HOME/.local"
```

Then build the project with the Nikon HE feature enabled:

```bash
cargo build --features nikon-he
```

The build integration uses the `cc` crate to compile the C++ bridge and links against the external LibRaw library.

## Modified Files

| File | Purpose |
|---|---|
| `rawler/Cargo.toml` | Adds the `nikon-he` feature and C++ build dependency |
| `rawler/data/join.rs` | Compiles and links the external LibRaw bridge |
| `rawler/src/decoders/nef.rs` | Detects Nikon HE / HE★ files and routes decoding through the bridge |
| `rawler/src/decoders/nefmod.rs` | Contains the Rust FFI declarations and bridge wrapper |
| `rawler/src/decoders/nikon_he_bridge.cpp` | Implements the C++ interface to LibRaw |

## Scope and Limitations

- This fork adds the integration required for Nikon NEF HE / HE★ decoding through LibRaw.
- Actual decoding depends on the externally installed LibRaw build.
- This repository does not bundle or redistribute LibRaw.
- The `nikon-he` feature must be enabled when building the integration.
- Other camera formats and decoding paths remain handled by the existing Rawler implementation.

## Relationship to RapidRAW

This fork is intended to be used as a Git dependency by the corresponding RapidRAW Nikon HE support fork.

The RapidRAW integration is maintained separately:

https://github.com/VdueHub/RapidRAW

The current development branch is `nikon-he-support`.

## Project Status

Experimental independent development fork.

The implementation has been built and tested with Nikon NEF HE files in RapidRAW. It is not yet part of the official DngLab or RapidRAW projects.
