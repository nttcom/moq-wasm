#include <emscripten.h>
#include <cstdint>
#include <cstring>
#include "ojph_codestream.h"
#include "ojph_file.h"
#include "ojph_mem.h"
#include "ojph_params.h"

// Decodes one HTJ2K codestream into planar 8-bit components.
// out_dims receives width and height of each component (3 pairs).
// Returns the number of bytes written to out, or -1 on failure.
extern "C" EMSCRIPTEN_KEEPALIVE
int decode_frame(const uint8_t* data, int size, int skip_res,
                 uint8_t* out, int out_capacity, int* out_dims) {
  try {
    ojph::mem_infile infile;
    infile.open(data, size);
    ojph::codestream cs;
    cs.read_headers(&infile);
    cs.restrict_input_resolution(skip_res, skip_res);
    cs.set_planar(true);
    ojph::param_siz siz = cs.access_siz();
    int comps = siz.get_num_components();
    int offset = 0;
    int comp_offset[4];
    for (int c = 0; c < comps; ++c) {
      int w = siz.get_recon_width(c), h = siz.get_recon_height(c);
      out_dims[2 * c] = w; out_dims[2 * c + 1] = h;
      comp_offset[c] = offset; offset += w * h;
    }
    if (offset > out_capacity) return -1;
    cs.create();
    for (int c = 0; c < comps; ++c) {
      int w = out_dims[2 * c], h = out_dims[2 * c + 1];
      for (int y = 0; y < h; ++y) {
        ojph::ui32 comp;
        ojph::line_buf* line = cs.pull(comp);
        uint8_t* dst = out + comp_offset[comp] + y * w;
        const int32_t* src = line->i32;
        for (int x = 0; x < w; ++x) {
          int v = src[x];
          dst[x] = (uint8_t)(v < 0 ? 0 : (v > 255 ? 255 : v));
        }
      }
    }
    cs.close();
    return offset;
  } catch (...) {
    return -1;
  }
}
