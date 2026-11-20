#include "encoder.h"

#include <exception>
#include <new>
#include <string>

#include "ojph_codestream.h"
#include "ojph_file.h"
#include "ojph_mem.h"
#include "ojph_params.h"

struct htj2k_encoder {
  uint32_t width;
  uint32_t height;
  float qstep;
  uint32_t decompositions;
  ojph::mem_outfile output;
  std::string error;
};

extern "C" htj2k_encoder *htj2k_encoder_new(uint32_t width, uint32_t height,
                                            float qstep,
                                            uint32_t decompositions) {
  htj2k_encoder *encoder = new (std::nothrow) htj2k_encoder();
  if (encoder == nullptr) {
    return nullptr;
  }
  encoder->width = width;
  encoder->height = height;
  encoder->qstep = qstep;
  encoder->decompositions = decompositions;
  return encoder;
}

static void push_plane(ojph::codestream &codestream, ojph::line_buf *&line,
                       ojph::ui32 &next_component, const uint8_t *plane,
                       uint32_t width, uint32_t height) {
  for (uint32_t y = 0; y < height; ++y) {
    const uint8_t *row = plane + static_cast<size_t>(y) * width;
    for (uint32_t x = 0; x < width; ++x) {
      line->i32[x] = row[x];
    }
    line = codestream.exchange(line, next_component);
  }
}

extern "C" int htj2k_encoder_encode(htj2k_encoder *encoder,
                                    const uint8_t *luma, const uint8_t *cb,
                                    const uint8_t *cr, const uint8_t **data,
                                    size_t *length) {
  try {
    ojph::codestream codestream;
    ojph::param_siz siz = codestream.access_siz();
    siz.set_image_extent(ojph::point(encoder->width, encoder->height));
    siz.set_tile_size(ojph::size(encoder->width, encoder->height));
    siz.set_num_components(3);
    siz.set_component(0, ojph::point(1, 1), 8, false);
    siz.set_component(1, ojph::point(2, 1), 8, false);
    siz.set_component(2, ojph::point(2, 1), 8, false);
    ojph::param_cod cod = codestream.access_cod();
    cod.set_num_decomposition(encoder->decompositions);
    cod.set_block_dims(64, 64);
    cod.set_progression_order("RPCL");
    cod.set_color_transform(false);
    cod.set_reversible(false);
    codestream.access_qcd().set_irrev_quant(encoder->qstep);
    codestream.set_planar(true);
    codestream.set_tilepart_divisions(true, false);
    codestream.request_tlm_marker(true);

    encoder->output.close();
    encoder->output.open();
    codestream.write_headers(&encoder->output);
    ojph::ui32 next_component = 0;
    ojph::line_buf *line = codestream.exchange(nullptr, next_component);
    uint32_t chroma_width = encoder->width / 2;
    push_plane(codestream, line, next_component, luma, encoder->width,
               encoder->height);
    push_plane(codestream, line, next_component, cb, chroma_width,
               encoder->height);
    push_plane(codestream, line, next_component, cr, chroma_width,
               encoder->height);
    codestream.flush();
    *data = encoder->output.get_data();
    *length = static_cast<size_t>(encoder->output.tell());
    return 0;
  } catch (const std::exception &error) {
    encoder->error = error.what();
  } catch (...) {
    encoder->error = "OpenJPH failed without a message";
  }
  return -1;
}

extern "C" const char *htj2k_encoder_error(const htj2k_encoder *encoder) {
  return encoder->error.c_str();
}

extern "C" void htj2k_encoder_free(htj2k_encoder *encoder) { delete encoder; }
