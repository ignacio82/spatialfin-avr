#define DR_FLAC_IMPLEMENTATION
#define DR_FLAC_NO_STDIO
#define DR_FLAC_NO_OGG
#define DR_FLAC_NO_CRC
#include "dr_flac.h"

#include "flac_decoder.h"

#include <stdlib.h>
#include <string.h>

struct sfin_flac_decoder {
    drflac *flac;
    uint8_t ring[SFIN_FLAC_RING_BYTES];
    size_t head;
    size_t tail;
    size_t avail;
};

static size_t ring_write(sfin_flac_decoder_t *dec, const uint8_t *src, size_t len) {
    size_t space = SFIN_FLAC_RING_BYTES - dec->avail;
    if (len > space) return 0;
    size_t first = SFIN_FLAC_RING_BYTES - dec->tail;
    if (first > len) first = len;
    memcpy(&dec->ring[dec->tail], src, first);
    if (len > first) {
        memcpy(&dec->ring[0], src + first, len - first);
    }
    dec->tail = (dec->tail + len) % SFIN_FLAC_RING_BYTES;
    dec->avail += len;
    return len;
}

static size_t on_drflac_read(void *pUserData, void *pBufferOut, size_t bytesToRead) {
    sfin_flac_decoder_t *dec = (sfin_flac_decoder_t *)pUserData;
    if (!dec || dec->avail == 0) return 0;
    size_t n = bytesToRead < dec->avail ? bytesToRead : dec->avail;
    size_t first = SFIN_FLAC_RING_BYTES - dec->head;
    if (first > n) first = n;
    memcpy(pBufferOut, &dec->ring[dec->head], first);
    if (n > first) {
        memcpy((uint8_t *)pBufferOut + first, &dec->ring[0], n - first);
    }
    dec->head = (dec->head + n) % SFIN_FLAC_RING_BYTES;
    dec->avail -= n;
    return n;
}

sfin_flac_decoder_t *sfin_flac_decoder_create(void) {
    return (sfin_flac_decoder_t *)calloc(1, sizeof(sfin_flac_decoder_t));
}

void sfin_flac_decoder_reset(sfin_flac_decoder_t *dec) {
    if (!dec) return;
    if (dec->flac) {
        drflac_close(dec->flac);
        dec->flac = NULL;
    }
    dec->head = 0;
    dec->tail = 0;
    dec->avail = 0;
}

void sfin_flac_decoder_destroy(sfin_flac_decoder_t *dec) {
    if (!dec) return;
    sfin_flac_decoder_reset(dec);
    free(dec);
}

int sfin_flac_decoder_on_streaminfo(sfin_flac_decoder_t *dec, const uint8_t *header, size_t len) {
    if (!dec || !header || len < 42) return -1;
    sfin_flac_decoder_reset(dec);
    if (ring_write(dec, header, len) != len) return -2;
    dec->flac = drflac_open(on_drflac_read, NULL, NULL, dec, NULL);
    if (!dec->flac) {
        sfin_flac_decoder_reset(dec);
        return -3;
    }
    return 0;
}

int sfin_flac_decoder_decode_frame(
    sfin_flac_decoder_t *dec,
    const uint8_t *frame_bytes,
    size_t len,
    int32_t *out_s32,
    size_t max_frames
) {
    if (!dec || !dec->flac || !frame_bytes || !out_s32 || len == 0 || max_frames == 0) {
        return -1;
    }
    if (ring_write(dec, frame_bytes, len) != len) {
        return -2;
    }
    drflac_uint64 decoded = drflac_read_pcm_frames_s32(dec->flac, (drflac_uint64)max_frames, out_s32);
    return (int)decoded;
}

uint32_t sfin_flac_decoder_channels(const sfin_flac_decoder_t *dec) {
    return (dec && dec->flac) ? dec->flac->channels : 0;
}

uint32_t sfin_flac_decoder_sample_rate(const sfin_flac_decoder_t *dec) {
    return (dec && dec->flac) ? dec->flac->sampleRate : 0;
}
