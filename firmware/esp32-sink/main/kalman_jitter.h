#ifndef SFIN_KALMAN_JITTER_H
#define SFIN_KALMAN_JITTER_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define SFIN_SAMPLE_RATE_HZ 48000
#define SFIN_MAX_CHANNELS   8
#define SFIN_ASRC_MAX_PPM   150
#define SFIN_DEADBAND_US    100
#define SFIN_CLEAR_RAMP_FRAMES 240 /* 5 ms @ 48 kHz */

/**
 * Fixed-point (Q16.16) 2D Kalman offset/skew tracker with RTT outlier gating.
 * Zero floating-point instructions so single-core no-FPU ESP32-C5 stays deterministic.
 */
typedef struct {
    int64_t offset_q16;       /* AVR_us - local_us, scaled by 2^16 */
    int64_t drift_ppm_q16;    /* clock drift in ppm, scaled by 2^16, clamped to +-150 ppm */
    int64_t last_local_us;
    int64_t min_rtt_us;
    uint32_t accepted_samples;
    uint32_t rejected_outliers;
    bool initialized;
} sfin_kalman_clock_t;

void sfin_kalman_init(sfin_kalman_clock_t *k);

/**
 * Feeds one clock_ping/clock_pong exchange into the filter.
 * Rejects RTT outliers where `rtt_us > 2 * min_rtt_us`.
 * Returns true if the sample was accepted, false if rejected as an outlier.
 */
bool sfin_kalman_update(
    sfin_kalman_clock_t *k,
    int64_t t1_local_us,
    int64_t avr_rx_us,
    int64_t avr_tx_us,
    int64_t t4_local_us
);

int64_t sfin_kalman_local_to_avr_us(const sfin_kalman_clock_t *k, int64_t local_us);
int64_t sfin_kalman_drift_ppm(const sfin_kalman_clock_t *k);

/**
 * Timed jitter ring buffer with continuous fixed-point Hermite fractional ASRC
 * (+-150 ppm slew, +-100 us deadband) and 5 ms ramp-to-silence on stream_clear.
 */
typedef struct {
    int32_t *ring;           /* interleaved 24-in-32 MSB-aligned samples */
    size_t capacity_frames;
    uint8_t channels;
    size_t read_idx;
    size_t write_idx;
    size_t count_frames;
    int64_t head_play_at_avr_us;
    bool has_head_ts;

    /* Fixed-point Q16.16 fractional read phase & slew-limited rate */
    uint32_t frac_phase_q16;
    int32_t current_ppm;
    int32_t history[4][SFIN_MAX_CHANNELS];
    bool history_primed;

    /* 5 ms ramp-to-silence on stream_clear */
    uint32_t fade_out_remaining;
    int32_t fade_last_sample[SFIN_MAX_CHANNELS];

    /* Telemetry counters */
    uint32_t underruns;
    int64_t last_error_us;
} sfin_jitter_buf_t;

int sfin_jitter_init(sfin_jitter_buf_t *jb, uint8_t channels, size_t capacity_frames, int32_t *backing_mem);
void sfin_jitter_push(sfin_jitter_buf_t *jb, int64_t play_at_avr_us, const int32_t *samples_s32, size_t frames);
void sfin_jitter_stream_clear(sfin_jitter_buf_t *jb);

/**
 * Renders `out_frames` of time-aligned, Hermite-resampled 24-in-32 MSB-aligned PCM into `out_s32`.
 */
void sfin_jitter_render(
    sfin_jitter_buf_t *jb,
    int64_t now_local_us,
    const sfin_kalman_clock_t *clock,
    int32_t *out_s32,
    size_t out_frames
);

#ifdef __cplusplus
}
#endif

#endif /* SFIN_KALMAN_JITTER_H */
