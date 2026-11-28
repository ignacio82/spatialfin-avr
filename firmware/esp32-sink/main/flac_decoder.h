#ifndef SFIN_FLAC_DECODER_H
#define SFIN_FLAC_DECODER_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define SFIN_FLAC_RING_BYTES 65536

typedef struct sfin_flac_decoder sfin_flac_decoder_t;

sfin_flac_decoder_t *sfin_flac_decoder_create(void);
void sfin_flac_decoder_destroy(sfin_flac_decoder_t *dec);

/**
 * Resets decoder state and discards any buffered bytes (call on `stream_clear`).
 */
void sfin_flac_decoder_reset(sfin_flac_decoder_t *dec);

/**
 * Initializes persistent `dr_flac` streaming state from a `0x03` `fLaC` + `STREAMINFO` packet.
 * Returns 0 on success, negative on error.
 */
int sfin_flac_decoder_on_streaminfo(sfin_flac_decoder_t *dec, const uint8_t *header, size_t len);

/**
 * Feeds one `0x02` (`codec_tag=1`) FLAC frame into the persistent decoder and writes
 * interleaved 24-in-32 MSB-aligned PCM frames into `out_s32`.
 * Returns decoded frame count (>= 0) or negative error.
 */
int sfin_flac_decoder_decode_frame(
    sfin_flac_decoder_t *dec,
    const uint8_t *frame_bytes,
    size_t len,
    int32_t *out_s32,
    size_t max_frames
);

uint32_t sfin_flac_decoder_channels(const sfin_flac_decoder_t *dec);
uint32_t sfin_flac_decoder_sample_rate(const sfin_flac_decoder_t *dec);

#ifdef __cplusplus
}
#endif

#endif /* SFIN_FLAC_DECODER_H */
