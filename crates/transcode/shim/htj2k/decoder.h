/* A C interface to the OpenJPH decoder for 8-bit codestreams. */
#ifndef HTJ2K_SHIM_DECODER_H
#define HTJ2K_SHIM_DECODER_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct htj2k_decoder htj2k_decoder;

/* Returns NULL when the allocation fails. */
htj2k_decoder *htj2k_decoder_new(void);

/* Decodes a codestream with `skip_resolutions` of its finest resolutions
 * left out, into planar 8-bit components one after another. On success
 * returns 0, writes each component's width and height to dims (two values
 * per component, up to three components) and the component count to
 * components, and points *data at the planes, valid until the next call; on
 * failure returns -1 and leaves the message in htj2k_decoder_error. */
int htj2k_decoder_decode(htj2k_decoder *decoder, const uint8_t *codestream,
                         size_t length, uint32_t skip_resolutions,
                         uint32_t *dims, uint32_t *components,
                         const uint8_t **data, size_t *data_length);

/* The message of the last failure, valid until the next call. */
const char *htj2k_decoder_error(const htj2k_decoder *decoder);

void htj2k_decoder_free(htj2k_decoder *decoder);

#ifdef __cplusplus
}
#endif

#endif
