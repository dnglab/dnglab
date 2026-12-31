# Rawler
Digital camera raw format library

## What is Rawler?
Rawler parses raw file formats and provides access to the pixels
and all metadata.

## Why is it named rawler?
It's a (c)rawler, just for raw file structures.

## Why another raw library?

 * There are libraries dealing with metadata (exiv2) and for pixels (rawspeed,
   libraw), but not for both. Each library ships their own file structure
   parsers.
 * rawloader, which is basically the fundament of this library, is a pretty good
   library, but lacks of support for metadata.
 * For fun.

## Examples and sample files

The examples in `examples/` use sample files of
[rawdb.dnglab.org](https://rawdb.dnglab.org). The `rawler::rawdb` module
downloads them into a local cache when they are used the first time. It
is part of the `rawdb` feature, which is off by default and on for the
examples, tests and benchmarks of rawler. Other crates enable it with
`features = ["rawdb"]`.

```sh
cargo run -p rawler --release --example <name>
```

* `develop`: develops a Canon EOS 5D Mark III CR2 to a JPEG image.
* `simple_render`: like `develop`, with `render()` of the render module
  instead of `RawDevelop`.
* `full_render`: like `develop`, with `plan()` and `execute()` of the render
  module and all render options.
* `exif`: prints the camera, exposure time, ISO and aperture of the CR2, or
  of a raw file given as argument.
* `makernote`: prints the Canon makernote of the CR2.
* `linearize`: writes the linear camera RGB values of the CR2 to a 16-bit
  TIFF image.
* `dng_opcodes`: prints the opcode lists of a Google Pixel 6 Pro DNG, applies
  its OpcodeList2 and develops it to a JPEG image.

The cache is the directory in the environment variable `RAWDB_CACHE`, or
`dnglab/rawdb` in the cache directory of the user: `~/.cache/dnglab/rawdb`
on Linux, `~/Library/Caches/dnglab/rawdb` on macOS and
`%LOCALAPPDATA%\dnglab\rawdb` on Windows. Downloads keep 5% of the file
system free.

## Limits

The decoders allocate the image of the size a file declares. A size that
can't be allocated is a `RawlerError::Limit` error. To refuse images larger
than an application wants to process before they are allocated, set
`Limits` in `RawDecodeParams`; there are none by default:

```rust,ignore
use rawler::decoders::RawDecodeParams;
use rawler::limits::Limits;

let params = RawDecodeParams {
  limits: Limits::default().with_max_pixels(1 << 28).with_max_alloc_bytes(2 << 30),
  ..Default::default()
};
let decoder = rawler::get_decoder(&rawfile)?;
// The size of the raw image, without allocating its pixels
let size = decoder.raw_image(&rawfile, &params, true)?;
let image = decoder.raw_image(&rawfile, &params, false)?;
```

See [A note about processing of untrusted files][untrusted] in the dnglab
README: the limits are no protection against every malformed file.

[untrusted]: https://github.com/dnglab/dnglab#a-note-about-processing-of-untrusted-files

## Testing

`cargo test` runs the tests that need no sample files. The `rawdb-tests`
feature adds the tests of all rawdb samples against the snapshots in
`data/testdata/rawdb`. They download about 100 GiB, so `RAWDB_CACHE`
should point to a directory with enough space:

```sh
RAWDB_CACHE=/path/to/rawdb cargo test -p rawler --release --features rawdb-tests
```

## License

Rawler is licensed under the [GNU Lesser General Public License version
2.1](https://github.com/dnglab/dnglab/blob/main/rawler/LICENSE) (LGPL-2.1).
See [License and legal considerations][legal] in the dnglab README for patents
and DNG.

[legal]: https://github.com/dnglab/dnglab#license-and-legal-considerations

**This product includes DNG technology under license by Adobe.**
