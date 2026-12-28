# DNGLab - A camera RAW to DNG file format converter

[![CI][ci-badge]][ci]
[![Matrix][matrix]][element]

[ci-badge]: https://github.com/dnglab/dnglab/actions/workflows/ci.yaml/badge.svg
[ci]: https://github.com/dnglab/dnglab/actions/workflows/ci.yaml
[matrix]: https://img.shields.io/matrix/dnglab:matrix.org?server_fqdn=matrix.org
[element]: https://app.element.io/#/room/#dnglab:matrix.org

Command line tool to convert camera RAW files to Digital Negative Format (DNG).


 It is currently in alpha state, so don't expect a polished and bugfree
 application. Please report bugs in our
 [issue tracker](https://github.com/dnglab/dnglab/issues).

 Rawler crate is now published to crates.io, but please notice that the API is
 not yet stable and thus rawler is not following SemVer.


## Installation

There are pre-built binary packages for each release which can be downloaded
from the asset section under
[latest release](https://github.com/dnglab/dnglab/releases/latest). The **.deb**
packages are for Debian based systems (amd64 and arm64), which can be installed
with `dpkg -i dnglab_x.x.x_amd64.deb`. For non-Debian systems, you can use the
single-binary file, for example
`./dnglab_linux_x64 convert IMG_1234.CR2 IMG_1234.dng`.

Windows is not officially supported, but the release assets contains a
**dnglab-win-x64_vx.x.x.zip** file with pre-built Windows binary. Please be
aware that this build is untested.

### Shell completions

The **.deb** packages install the man pages and the completions for bash, zsh
and fish. For the other builds, `dnglab completions <shell>` prints the
completion script for bash, elvish, fish, powershell or zsh, for example:

````
dnglab completions bash > ~/.local/share/bash-completion/completions/dnglab
dnglab completions fish > ~/.config/fish/completions/dnglab.fish
````

### JPEG XL compression

JPEG XL compression (`-c jxl` or the profile `builtin_jxl`) requires libjxl 0.11
or later, which is loaded at runtime. Without it, all other features work as
usual.

 * Linux: install the libjxl package of your distribution, e.g. `libjxl0.11` on
   Debian 13 (trixie).
 * macOS: install `jpeg-xl` with Homebrew.
 * Windows: place `jxl.dll` and the DLLs it depends on next to `dnglab.exe` or
   in a directory of `PATH`.

To use a specific library file, set the environment variable `RAWLER_LIBJXL` to
its path.

## Build from source
Dnglab is written in Rust, so you can compile it by your own on your target
machine. You need the Rust toolchain installed on your machine, see
https://rustup.rs/ for that. Once the toolchain is installed, you can simply
compile Dnglab with:

````
git clone https://github.com/dnglab/dnglab.git
cd dnglab
cargo build --release
````

The dnglab binary is found at `./target/release/dnglab`.


## Examples

**Convert a single file:**

    dnglab convert IMG_1234.CR3 IMG_1234.DNG

**Convert whole directory:**

    dnglab convert ~/DCIM/100EOS ~/filmrolls/photos-france


## Supported cameras and file formats

For a list of supported cameras please see
[SUPPORTED_CAMERAS.md](SUPPORTED_CAMERAS.md).

### Supported raw file formats

|Manufacturer | Format | Supported                         | Remarks                                |
|-------------|--------|-----------------------------------|----------------------------------------|
|ARRI         | ARI    | ✅ Yes                            |                                        |
|Canon        | CR3    | ✅ Yes                            | [CR3_STATE.md](CR3_STATE.md)           |
|Canon        | CR2    | ✅ Yes                            |                                        |
|Canon        | CRW    | ✅ Yes                            |                                        |
|Epson        | ERF    | ✅ Yes                            |                                        |
|Fujifilm     | RAF    | ✅ Yes                            |                                        |
|GoPro        | GPR    | ✅ Yes                            |                                        |
|Hasselblad   | 3FR    | ✅ Yes                            |                                        |
|Hasselblad   | FFF    | ✅ Yes                            |                                        |
|Kodak        | KDC    | ✅ Yes                            |                                        |
|Kodak        | DCS    | ✅ Yes                            |                                        |
|Kodak        | DCR    | ✅ Yes                            |                                        |
|Leaf         | IIQ    | ✅ Yes                            |                                        |
|Leaf         | MOS    | ✅ Yes                            |                                        |
|Mamiya       | MEF    | ✅ Yes                            |                                        |
|Minolta      | MRW    | ✅ Yes                            |                                        |
|Nikon        | NEF    | ✅ Yes                            |                                        |
|Nikon        | NRW    | ✅ Yes                            |                                        |
|Olympus      | ORF    | ✅ Yes                            |                                        |
|Panasonic/Leica| RW2  | ✅ Yes                            |                                        |
|Pentax/Ricoh | PEF    | ✅ Yes                            |                                        |
|Phase One    | IIQ    | ✅ Yes                            |                                        |
|Samsung      | SRW    | ✅ Yes                            |                                        |
|Sinar        | STI    | ✅ Yes                            | Single-shot files                      |
|Sony         | ARW    | ✅ Yes                            |                                        |
|Sony         | ARQ    | ✅ Yes                            | Pixel shift (Imaging Edge), converted to RGB |
|Sony         | SRF    | ✅ Yes                            |                                        |
|Sony         | SR2    | ✅ Yes                            |                                        |

### Supported DNG features

 * DNG lossless compression (LJPEG-92)
 * DNG lossy compression (JPEG, DNG 1.4), the raw data is demosaiced and stored
   as 8 bit
 * DNG JPEG XL compression (DNG 1.7.1), lossless or lossy, for CFA and
   demosaiced data

## Command line help

### convert subcommand

````
dnglab-convert
Convert raw image(s) into dng format

USAGE:
    dnglab convert [OPTIONS] <INPUT> <OUTPUT>

ARGS:
    <INPUT>     Input file or directory
    <OUTPUT>    Output file or existing directory

OPTIONS:
        --artist <artist>
            Set the artist tag

    -c, --compression <compression>
            Compression for raw image [default: lossless] [possible values: lossless, lossy, jxl, deflate, uncompressed]

        --crop <crop>
            DNG default crop [default: best] [possible values: best, activearea, none]

    -d
            turns on debugging mode

        --dng-preview <preview>
            DNG include preview image [default: true]

        --dng-thumbnail <thumbnail>
            DNG include thumbnail image [default: true]

        --embed-raw <embedded>
            Embed the raw file into DNG [default: true]

    -f, --override
            Override existing files

    -h, --help
            Print help information

        --image-index <index>
            Select a specific image index (or 'all') if file is a image container [default: 0]

        --jxl-decode-speed <speed>
            JPEG XL decoding speed for lossy compression (1-4) [default: 4]

        --jxl-distance <distance>
            JPEG XL distance (0-25), 0 is lossless [default: 0]

        --jxl-effort <effort>
            JPEG XL encoder effort (1-9) [default: 7]

        --ljpeg92-predictor <predictor>
            LJPEG-92 predictor [default: 1] [possible values: 1, 2, 3, 4, 5, 6, 7]

        --lossy-jpeg-quality <quality>
            JPEG quality for lossy compression (1-100) [default: 94]

    -r, --recursive
            Process input directory recursive

    -v
            Print more messages

        --verify-digest
            Verify the raw image digest of DNG input files
````

### analyze subcommand

````
dnglab-analyze
Analyze raw image

USAGE:
    dnglab analyze [OPTIONS] <FILE>

ARGS:
    <FILE>    Input file

OPTIONS:
        --camera-profiles       Write camera profiles to STDOUT (plain text, JSON or YAML)
    -d                          turns on debugging mode
        --export-dcp <FILE>     Write the as-shot camera profile as DCP file
        --export-dcp-all <DIR>  Write all camera profiles as DCP files to DIR
    -f, --override              Override existing DCP files
        --full-pixel            Write uncompressed full pixel data to STDOUT
    -h, --help                  Print help information
        --json                  Format metadata as JSON
        --meta                  Write metadata to STDOUT
        --preview-checksum      Write MD5 checksum of preview pixels to STDOUT
        --preview-pixel         Write uncompressed preview pixel data to STDOUT
        --raw-checksum          Write MD5 checksum of raw pixels to STDOUT
        --raw-pixel
        --srgb                  Write sRGB 16-bit TIFF to STDOUT
        --structure             Write file structure to STDOUT
        --summary               Write summary information for file to STDOUT
        --thumbnail-checksum    Write MD5 checksum of thumbnail pixels to STDOUT
        --thumbnail-pixel       Write uncompressed preview pixel data to STDOUT
    -v                          Print more messages
        --yaml                  Format metadata as YAML

````

With **analyze**, you can get a full dump of the internal file structure
as YAML or JSON. With JSON output, it's possible to filter and transform
the data with **jq**.
For example, to get the *cfa_layout* from the CMP1 box for CR3 files, you can
write:

````
find /cr3samples/ -type f -name "*.CR3" -exec dnglab analyze --structure '{}' --json \; | \
  jq ". | { file: .file.fileName, cfa_layout: .data.fileStructure.cr3.filebox.moov.trak[2].mdia.minf.stbl.stsd.craw.cfa_layout}"
````

The output is:

```json
{
  "file": "Canon EOS 90D_CRAW_ISO_250_nocrop_nodual.CR3",
  "cfa_layout": 1
}
{
  "file": "Canon EOS 90D_CRAW_ISO_100_nocrop_nodual.CR3",
  "cfa_layout": 1
}
```

With **--camera-profiles**, analyze shows the camera profiles used for color
processing: the profiles of a DNG file, or the color matrices of the camera
definition for other formats. The output is plain text, or JSON/YAML with
**--json** or **--yaml**. Large tables (HueSatMap, LookTable, RGBTables, ...)
are summarized by their dimensions.

````
$ dnglab analyze --camera-profiles sample.dng
File:                       sample.dng
AnalogBalance:              [ 1.3995  1.0000  2.6773 ]
CameraCalibrationSignature: com.adobe
...

Camera profile 1 of 1 (primary, as shot)
  Name:                  Adobe Standard
  Calibration signature: com.adobe
  Embed policy:          Allow copying
  Color planes:          3
  Slot 1: A (2850 K)
    ColorMatrix1 (XYZ → camera, 3 × 3)
      ⎡  0.7234  -0.1413  -0.0600 ⎤
      ⎢ -0.3631   1.1150   0.2850 ⎥
      ⎣ -0.0382   0.1335   0.6437 ⎦
    ForwardMatrix1 (camera → XYZ D50, 3 × 3)
      ⎡  0.7868   0.0092   0.1683 ⎤
      ⎢  0.2291   0.8615  -0.0906 ⎥
      ⎣  0.0027  -0.4752   1.2976 ⎦
    ProfileHueSatMapData1: 90 × 30 × 1, Linear
  Slot 2: D65 (6500 K)
    ...
  LookTable: 36 × 8 × 16, Linear
````

### Camera profiles (DCP)

DNG camera profiles (.dcp files) can replace the color matrices of the camera
definitions.

**convert** embeds them into the DNG: the profile of **--dcp-file** replaces
the primary camera profile, **--extra-dcp-file** adds extra camera profiles and
can be repeated. Extra camera profiles of a DNG input are kept.

````
dnglab convert --dcp-file "Canon EOS 100D Standard.dcp" \
  --extra-dcp-file "Canon EOS 100D Portrait.dcp" IMG_1234.CR2 IMG_1234.dng
````

**process-raw** renders the image with the profile of **--dcp-file**, including
its tone curve, look table and hue/saturation map:

````
dnglab process-raw --dcp-file "Canon EOS 100D Portrait.dcp" IMG_1234.CR2 IMG_1234.tif
````

**analyze** writes the as-shot camera profile of a file with **--export-dcp**,
or all its camera profiles with **--export-dcp-all**. For files other than
DNG, this is the profile of the camera definition.

````
dnglab analyze --export-dcp profile.dcp IMG_1234.dng
dnglab analyze --export-dcp-all profiles/ IMG_1234.dng
````

### extract subcommand

````
dnglab-extract
Extract embedded original Raw from DNG

USAGE:
    dnglab extract [OPTIONS] <FILE> <INPUT> <OUTPUT>

ARGS:
    <FILE>      Input file
    <INPUT>     Input file or directory
    <OUTPUT>    Output file or existing directory

OPTIONS:
    -d                  turns on debugging mode
    -f, --override      Override existing files
    -h, --help          Print help information
    -r, --recursive     Process input directory recursive
        --skipchecks    Skip integrity checks
    -v                  Print more messages
````

### makedng subcommand
````
Lowlevel command to make a DNG file

Usage: dnglab makedng [OPTIONS] --input <INPUT>...

Options:
  -d...
          turns on debugging mode

  -o, --output <OUTPUT>
          Output DNG file path

  -i, --input <INPUT>...
          Input files to merge into a single DNG file. Usually only a single input file is used.
          If multiple input files are given, --map should be used to specifiy how to interpret each intput file.

  -v
          Print more messages

      --map <map>...
          When multiple input files given, each input file should be mapped to a specific type of data.
          First input file starts with index 0. Possible types are 'raw', 'preview', 'thumbnail', 'exif', 'xmp'.
          Input files which are not mapped are ignored.

          [default: 0:raw 0:preview 0:thumbnail 0:exif 0:xmp]

      --dng-backward-version <version>
          DNG specification version

          [default: 1.4]
          [possible values: 1.0, 1.1, 1.2, 1.3, 1.4, 1.5, 1.6]

      --colorimetric-reference <reference>
          Reference for XYZ values

          [default: scene]
          [possible values: scene, output]

      --unique-camera-model <id>
          Unique camera model

      --artist <artist>
          Set the Artist tag

      --make <make>
          Set the Make tag

      --model <model>
          Set the Model tag

      --matrix1 <MATRIX>
          Matrix 1

          [possible values: XYZ_sRGB_D50, XYZ_sRGB_D65, XYZ_AdobeRGB_D50, XYZ_AdobeRGB_D65, "custom 3x3 matrix (comma seperated)"]

      --matrix2 <MATRIX>
          Matrix 2

          [possible values: XYZ_sRGB_D50, XYZ_sRGB_D65, XYZ_AdobeRGB_D50, XYZ_AdobeRGB_D65, "custom 3x3 matrix (comma seperated)"]

      --matrix3 <MATRIX>
          Matrix 3

          [possible values: XYZ_sRGB_D50, XYZ_sRGB_D65, XYZ_AdobeRGB_D50, XYZ_AdobeRGB_D65, "custom 3x3 matrix (comma seperated)"]

      --illuminant1 <ILLUMINANT>
          Illuminant 1

          [possible values: Unknown, A, B, C, D50, D55, D65, D75]

      --illuminant2 <ILLUMINANT>
          Illuminant 2

          [possible values: Unknown, A, B, C, D50, D55, D65, D75]

      --illuminant3 <ILLUMINANT>
          Illuminant 3

          [possible values: Unknown, A, B, C, D50, D55, D65, D75]

      --linearization <TABLE>
          Linearization table

          [possible values: 8bit_sRGB, 8bit_sRGB_invert, 16bit_sRGB, 16bit_sRGB_invert, 8bit_gamma1.8, 8bit_gamma1.8_invert, 8bit_gamma2.0, 8bit_gamma2.0_invert, 8bit_gamma2.2, 8bit_gamma2.2_invert, 8bit_gamma2.4, 8bit_gamma2.4_invert, 16bit_gamma1.8, 16bit_gamma1.8_invert, 16bit_gamma2.0, 16bit_gamma2.0_invert, 16bit_gamma2.2, 16bit_gamma2.2_invert, 16bit_gamma2.4, 16bit_gamma2.4_invert, "custom table (comma seperated)"]

      --wb <R,G,B>
          Whitebalance as-shot

      --white-xy <x,y>
          Whitebalance as-shot encoded as xy chromaticity coordinates

          [possible values: D50, D65, "custom x,y value (comma seperated)"]

  -f, --override
          Override existing files

  -h, --help
          Print help (see a summary with '-h')

````

## Contributing
Please read the [contribution guidelines](CONTRIBUTING.md) before you open a
pull request. To contribute raw samples, see
[CONTRIBUTE_SAMPLES.md](CONTRIBUTE_SAMPLES.md).

## A note about processing of untrusted files
This project receives no support from camera manufacturers. Most of the
development effort goes into understanding compression algorithms and file
formats — largely through debugging. Avoiding panics is generally good practice
(e.g. using `x.saturating_sub(y)` instead of `x - y`). But a panic on `x - y`
points directly at a misunderstanding of the algorithm (or a corrupt file),
whereas the saturating variant silently hides it — so the panicking version is
often far more useful. Because maintainable, debuggable code takes priority over
panic-freedom here, PRs whose only purpose is to keep a fuzzer happy are
unlikely to be merged. If you need to process untrusted files in an environment
that could be harmed by malformed input, or where panics/aborts are
unacceptable, we recommend **not** using dnglab/rawler at all. Instead, ask your
camera vendor for support, official libraries and documentation.

## FAQ

### Why a DNG tool if there is already something from Adobe?
The DNG converter from Adobe is free (at cost), but not free in terms of free
software. Nobody can add or fix camera support except of Adobe. And it has no
support for Linux. That's why I've started writing my own little DNG swiss army
knife.

### Why should I use DNG instead of RAW?
Never ask. If you need DNG you will know.


### Will camera/format (...) be added?
Well, depends on developer resources.

### Is a GUI in planning?
Yes, DNGLab should get a GUI in near future.

### How can I donate to this project?
I don't have any sponsoring or donation account like Patreon or Paypal. If you
want to surprise me, please have a look at my [Amazon wish
list](https://www.amazon.de/hz/wishlist/ls/DJ87KTFQUK8D?ref_=wl_share).


## License and legal considerations
dnglab and rawler are open-source software under the
[GNU Lesser General Public License version 2.1](LICENSE) (LGPL-2.1). The project
is private and non-commercial: no company stands behind it, nothing is sold and
it has no income. Everyone works on it in their spare time. "Non-commercial"
describes how the project is run. It does not restrict the license: what you may
do with the code is defined by the LGPL alone.

dnglab is not affiliated with or endorsed by any camera manufacturer. Camera and
brand names are trademarks of their owners.

### Patents
Camera manufacturers don't publish their raw formats, and the project gets no
help from them. Decoders are written by analyzing sample files, from the little
public documentation there is and with knowledge shared by other open-source
projects (see [Credits](#credits)). Patents are never a source: the code of
dnglab and rawler is not based on patents. Contributors confirm this for each
pull request (see the [contribution guidelines](CONTRIBUTING.md)).

Raw files contain compression and image processing methods developed by camera
manufacturers, and some of them may be covered by patents in some countries. We
don't check our code against patents, so we can't say whether this affects any
part of dnglab or rawler. If it matters for your use, for example because you
ship dnglab or rawler in a product, you have to check it yourself. dnglab and
rawler come without any warranty, as sections 15 and 16 of the LGPL state.
Nothing in this section is legal advice.

### DNG
dnglab and rawler read and write DNG files as described in the DNG
specification. Adobe, the publisher of the specification, grants a royalty-free
patent license to implementations that comply with it. That license requires
this notice:

**This product includes DNG technology under license by Adobe.**


## Credits

Special thanks goes to:

 * Darktable developer team [www.darktable.org](https://www.darktable.org)
 * Laurent Clévy [CR3 documentation](https://github.com/lclevy/canon_cr3)
 * Kostya Shishkov
 * Hubert Kowalski
 * Rawloader development team [rawloader](https://github.com/pedrocr/rawloader)
 * All volunteers who have contributed samples.

Without the support and engagement from these people the development of
dnglab would not have been possible.
