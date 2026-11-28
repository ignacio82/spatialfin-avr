#ifndef SFIN_I2S_OUTPUT_H
#define SFIN_I2S_OUTPUT_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#include "config_store.h"

#ifdef __cplusplus
extern "C" {
#endif

typedef struct sfin_i2s_output sfin_i2s_output_t;

/**
 * Initializes ESP-IDF v5.3+ I2S TX driver in either:
 *  - `SFIN_OUTPUT_I2S_STD_2CH` (Philips 24-in-32-bit stereo @ 48 kHz)
 *  - `SFIN_OUTPUT_I2S_TDM_8CH` (8-slot 32-bit TDM @ 48 kHz; enforces >= 2 MB PSRAM)
 */
sfin_i2s_output_t *sfin_i2s_output_init(const sfin_sink_config_t *cfg);
void sfin_i2s_output_deinit(sfin_i2s_output_t *out);

/**
 * Sets optional hardware DAC mute pin (e.g. PCM5102A XSMT with external 10k pull-down).
 * `muted = true` pulls pin LOW; `muted = false` pulls pin HIGH.
 */
void sfin_i2s_output_set_mute(sfin_i2s_output_t *out, bool muted);

/**
 * Blocking DMA write of `frames` interleaved 24-in-32 MSB-aligned samples.
 * Returns 0 on success, negative on error.
 */
int sfin_i2s_output_write(sfin_i2s_output_t *out, const int32_t *samples_s32, size_t frames, uint32_t timeout_ms);

#ifdef __cplusplus
}
#endif

#endif /* SFIN_I2S_OUTPUT_H */
