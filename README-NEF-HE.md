# NEF HE / HE★ Support for Rawler

This fork adds NEF HE/HE★ decoding support to the Rawler RAW processing library through an externally installed, HE-enabled **LibRaw** build.

## Architecture

LibRaw performs the actual decoding. A small C++ bridge connects it to Rawler through Rust FFI.

```text
RAW / NEF file
      |
      v
  Rawler (Rust)
      |
      v
   nefmod.rs
      |
      v
nikon_he_bridge.cpp
      |
      v
 External LibRaw
      |
      v
Decoded pixel buffer
      |
      v
  Rawler → RapidRAW
```

## Requirements

- Rust toolchain and C++ compiler
- HE/HE★-enabled LibRaw installation
- LibRaw development headers and library
- `LIBRAW_HE_PREFIX` pointing to the LibRaw installation

LibRaw is not bundled or redistributed.

## Building

For example, with LibRaw installed under `$HOME/.local`:

```bash
export LIBRAW_HE_PREFIX="$HOME/.local"
cargo build --features nikon-he
```

The `nikon-he` feature enables compilation of the C++ bridge and linking against LibRaw.

## Modified Files

| File | Purpose |
|---|---|
| `rawler/Cargo.toml` | Feature and build dependency |
| `rawler/data/join.rs` | Compiles and links the bridge |
| `rawler/src/decoders/nef.rs` | Detects and routes HE/HE★ decoding |
| `rawler/src/decoders/nefmod.rs` | Rust FFI interface |
| `rawler/src/decoders/nikon_he_bridge.cpp` | C++ interface to LibRaw |

## RapidRAW Integration

Used by the [RapidRAW NEF HE/HE★ support fork](https://github.com/VdueHub/RapidRAW/tree/nef-he-support).

## Status

Experimental independent fork, successfully built and tested with NEF HE files in RapidRAW. Not part of the official DngLab or RapidRAW projects.
