#include "decoder.h"

#include <exception>
#include <new>
#include <string>
#include <vector>

#include "ojph_codestream.h"
#include "ojph_file.h"
#include "ojph_mem.h"
#include "ojph_params.h"

struct htj2k_decoder {
  std::vector<uint8_t> planes;
  std::string error;
};

extern "C" htj2k_decoder *htj2k_decoder_new(void) {
  return new (std::nothrow) htj2k_decoder();
}

extern "C" int htj2k_decoder_decode(htj2k_decoder *decoder,
                                    const uint8_t *codestream, size_t length,
                                    uint32_t skip_resolutions, uint32_t *dims,
                                    uint32_t *components, const uint8_t **data,
                                    size_t *data_length) {
  try {
    ojph::mem_infile input;
    input.open(codestream, length);
    ojph::codestream stream;
    stream.read_headers(&input);
    stream.restrict_input_resolution(skip_resolutions, skip_resolutions);
    stream.set_planar(true);
    ojph::param_siz siz = stream.access_siz();
    uint32_t count = siz.get_num_components();
    if (count != 1 && count != 3) {
      decoder->error = "codestream of " + std::to_string(count) + " components";
      return -1;
    }
    size_t offsets[3] = {0, 0, 0};
    size_t total = 0;
    for (uint32_t c = 0; c < count; ++c) {
      dims[2 * c] = siz.get_recon_width(c);
      dims[2 * c + 1] = siz.get_recon_height(c);
      offsets[c] = total;
      total += static_cast<size_t>(dims[2 * c]) * dims[2 * c + 1];
    }
    decoder->planes.resize(total);
    stream.create();
    for (uint32_t c = 0; c < count; ++c) {
      for (uint32_t y = 0; y < dims[2 * c + 1]; ++y) {
        ojph::ui32 component = 0;
        ojph::line_buf *line = stream.pull(component);
        uint8_t *row = decoder->planes.data() + offsets[component] +
                       static_cast<size_t>(y) * dims[2 * component];
        const int32_t *samples = line->i32;
        for (uint32_t x = 0; x < dims[2 * component]; ++x) {
          int32_t value = samples[x];
          row[x] = static_cast<uint8_t>(value < 0 ? 0 : (value > 255 ? 255 : value));
        }
      }
    }
    stream.close();
    *components = count;
    *data = decoder->planes.data();
    *data_length = total;
    return 0;
  } catch (const std::exception &error) {
    decoder->error = error.what();
  } catch (...) {
    decoder->error = "OpenJPH failed without a message";
  }
  return -1;
}

extern "C" const char *htj2k_decoder_error(const htj2k_decoder *decoder) {
  return decoder->error.c_str();
}

extern "C" void htj2k_decoder_free(htj2k_decoder *decoder) { delete decoder; }
