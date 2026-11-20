/* A C interface to the OpenJPH encoder for 8-bit planar YCbCr 4:2:2 frames. */
#ifndef HTJ2K_SHIM_ENCODER_H
#define HTJ2K_SHIM_ENCODER_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct htj2k_encoder htj2k_encoder;

/* Returns NULL when the allocation fails. */
htj2k_encoder *htj2k_encoder_new(uint32_t width, uint32_t height, float qstep,
                                 uint32_t decompositions);

/* Encodes one frame. The planes hold width * height luma samples and
 * width / 2 * height samples of each chroma component. On success returns 0
 * and points *data at the codestream, which stays valid until the next call;
 * on failure returns -1 and leaves the message in htj2k_encoder_error. */
int htj2k_encoder_encode(htj2k_encoder *encoder, const uint8_t *luma,
                         const uint8_t *cb, const uint8_t *cr,
                         const uint8_t **data, size_t *length);

/* The message of the last failure, valid until the next call. */
const char *htj2k_encoder_error(const htj2k_encoder *encoder);

void htj2k_encoder_free(htj2k_encoder *encoder);

#ifdef __cplusplus
}
#endif

#endif
