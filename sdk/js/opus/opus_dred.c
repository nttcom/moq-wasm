// The libopus calls src/media/internal/opusDred.ts makes. build.sh links the
// encoder functions into opus_dred_encoder.wasm and the decoder functions into
// opus_dred_decoder.wasm, so each module carries only its own DNN weights.
#include <stdlib.h>
#include <opus.h>

#define SAMPLE_RATE 48000

OpusEncoder *dred_encoder_create(int channels, int bitrate, int dred_duration_10ms, int packet_loss_percent) {
  int error;
  OpusEncoder *encoder = opus_encoder_create(SAMPLE_RATE, channels, OPUS_APPLICATION_VOIP, &error);
  if (error != OPUS_OK) {
    return NULL;
  }
  opus_encoder_ctl(encoder, OPUS_SET_BITRATE(bitrate));
  opus_encoder_ctl(encoder, OPUS_SET_COMPLEXITY(10));
  // In-band FEC (LBRR) recovers the frame before a packet, and libopus
  // budgets more bits for DRED with it (3x the loss rate plus 20 kbps).
  opus_encoder_ctl(encoder, OPUS_SET_INBAND_FEC(1));
  // The encoder gives DRED no bits while it expects no loss.
  opus_encoder_ctl(encoder, OPUS_SET_PACKET_LOSS_PERC(packet_loss_percent));
  opus_encoder_ctl(encoder, OPUS_SET_DRED_DURATION(dred_duration_10ms));
  return encoder;
}

int dred_encoder_encode(OpusEncoder *encoder, const float *pcm, int frame_size, unsigned char *packet, int max_bytes) {
  return opus_encode_float(encoder, pcm, frame_size, packet, max_bytes);
}

void dred_encoder_destroy(OpusEncoder *encoder) { opus_encoder_destroy(encoder); }

typedef struct {
  OpusDecoder *decoder;
  OpusDREDDecoder *dred_decoder;
  OpusDRED *dred;
} DredDecoder;

void dred_decoder_destroy(DredDecoder *decoder) {
  opus_dred_free(decoder->dred);
  opus_dred_decoder_destroy(decoder->dred_decoder);
  opus_decoder_destroy(decoder->decoder);
  free(decoder);
}

DredDecoder *dred_decoder_create(int channels) {
  int error;
  DredDecoder *decoder = calloc(1, sizeof(DredDecoder));
  if (!decoder) {
    return NULL;
  }
  decoder->decoder = opus_decoder_create(SAMPLE_RATE, channels, &error);
  decoder->dred_decoder = opus_dred_decoder_create(&error);
  decoder->dred = opus_dred_alloc(&error);
  if (!decoder->decoder || !decoder->dred_decoder || !decoder->dred) {
    dred_decoder_destroy(decoder);
    return NULL;
  }
  // Complexity 5 and above conceals with the deep PLC that DRED decodes through.
  opus_decoder_ctl(decoder->decoder, OPUS_SET_COMPLEXITY(10));
  return decoder;
}

int dred_packet_samples(const unsigned char *packet, int length) {
  return opus_packet_get_nb_samples(packet, length, SAMPLE_RATE);
}

int dred_packet_has_lbrr(const unsigned char *packet, int length) {
  return opus_packet_has_lbrr(packet, length);
}

int dred_decoder_decode(DredDecoder *decoder, const unsigned char *packet, int length, float *pcm, int max_frame_size) {
  return opus_decode_float(decoder->decoder, packet, length, pcm, max_frame_size, 0);
}

// Decodes the frame just before `packet` from its LBRR; `frame_size` is that
// frame's samples per channel.
int dred_decoder_decode_fec(DredDecoder *decoder, const unsigned char *packet, int length, float *pcm, int frame_size) {
  return opus_decode_float(decoder->decoder, packet, length, pcm, frame_size, 1);
}

int dred_decoder_conceal(DredDecoder *decoder, float *pcm, int frame_size) {
  return opus_decode_float(decoder->decoder, NULL, 0, pcm, frame_size, 0);
}

// Reads the DRED of `packet` and returns how many samples before it the
// redundancy reaches, 0 when it carries none.
int dred_decoder_parse(DredDecoder *decoder, const unsigned char *packet, int length) {
  int dred_end = 0;
  int reach = opus_dred_parse(decoder->dred_decoder, decoder->dred, packet, length, SAMPLE_RATE, SAMPLE_RATE, &dred_end, 0);
  return reach > 0 ? reach : 0;
}

// Decodes the frame that starts `offset` samples before the packet last given
// to dred_decoder_parse.
int dred_decoder_recover(DredDecoder *decoder, int offset, float *pcm, int frame_size) {
  return opus_decoder_dred_decode_float(decoder->decoder, decoder->dred, offset, pcm, frame_size);
}
