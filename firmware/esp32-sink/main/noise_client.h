#ifndef SFIN_NOISE_CLIENT_H
#define SFIN_NOISE_CLIENT_H

#include <stdbool.h>
#include <stdint.h>

#include "config_store.h"
#include "flac_decoder.h"
#include "kalman_jitter.h"

#ifdef __cplusplus
extern "C" {
#endif

typedef struct {
    const sfin_sink_config_t *cfg;
    const sfin_psk_config_t *psk;
    sfin_kalman_clock_t *kalman;
    sfin_jitter_buf_t *jitter;
    sfin_flac_decoder_t *flac;
    void *audio_mutex; /* FreeRTOS SemaphoreHandle_t protecting kalman + jitter */
} sfin_noise_client_ctx_t;

/**
 * Runs one full TCP + Noise KKpsk2 (:8937) session until disconnect or error.
 * Caller runs this in a reconnect loop with backoff.
 */
int sfin_noise_client_run_once(sfin_noise_client_ctx_t *ctx);

#ifdef __cplusplus
}
#endif

#endif /* SFIN_NOISE_CLIENT_H */
