/*
    The bridge performs the following tasks:
    1. Receives the NEF file data from Rust.
    2. Passes the data to LibRaw.
    3. Requests RAW image unpacking and decoding.
    4. Returns the decoded pixel data and dimensions to Rust.
    5. Releases allocated memory.
*/


#include <libraw/libraw.h>
#include <cstdint>
#include <cstdlib>
#include <cstring>

extern "C" {

int rapidraw_decode_nef_he(
    const uint8_t* input,
    size_t input_len,
    uint16_t** output,
    uint32_t* width,
    uint32_t* height
) {
    if (!input || !output || !width || !height)
        return -1;

    LibRaw raw;

    int result = raw.open_buffer(
        const_cast<uint8_t*>(input),
        input_len
    );

    if (result != LIBRAW_SUCCESS)
        return result;

    result = raw.unpack();

    if (result != LIBRAW_SUCCESS)
        return result;

    const auto w = raw.imgdata.sizes.raw_width;
    const auto h = raw.imgdata.sizes.raw_height;
    const auto* pixels = raw.imgdata.rawdata.raw_image;

    if (!pixels || !w || !h)
        return -2;

    const size_t count = static_cast<size_t>(w) * h;

    auto* buffer = static_cast<uint16_t*>(
        std::malloc(count * sizeof(uint16_t))
    );

    if (!buffer)
        return -3;

    std::memcpy(buffer, pixels, count * sizeof(uint16_t));

    *output = buffer;
    *width = w;
    *height = h;

    return LIBRAW_SUCCESS;
}

void rapidraw_free_nef_he(uint16_t* pixels) {
    std::free(pixels);
}

}