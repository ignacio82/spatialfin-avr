#include "kalman_jitter.h"

#include <string.h>

static int64_t clamp_i64(int64_t v, int64_t lo, int64_t hi) {
    if (v < lo) return lo;
    if (v > hi) return hi;
    return v;
}

static int32_t clamp_i32(int64_t v) {
    if (v > INT32_MAX) return INT32_MAX;
    if (v < INT32_MIN) return INT32_MIN;
    return (int32_t)v;
}

void sfin_kalman_init(sfin_kalman_clock_t *k) {
    if (!k) return;
    memset(k, 0, sizeof(*k));
}

bool sfin_kalman_update(
    sfin_kalman_clock_t *k,
    int64_t t1_local_us,
    int64_t avr_rx_us,
    int64_t avr_tx_us,
    int64_t t4_local_us
) {
    if (!k) return false;

    int64_t rtt_us = (t4_local_us - t1_local_us) - (avr_tx_us - avr_rx_us);
    if (rtt_us < 1) rtt_us = 1;

    /* Reject Wi-Fi retry/beacon spikes where RTT exceeds 2x minimum observed RTT. */
    if (k->initialized && k->min_rtt_us > 0 && rtt_us > (2 * k->min_rtt_us)) {
        k->rejected_outliers++;
        /* Slowly relax min_rtt_us if link baseline genuinely shifted upward. */
        k->min_rtt_us += (k->min_rtt_us / 64) + 1;
        return false;
    }

    if (!k->initialized || rtt_us < k->min_rtt_us) {
        k->min_rtt_us = rtt_us;
    } else {
        /* Gentle upward drift tracking (0.2% per sample) so min_rtt stays fresh over hours. */
        k->min_rtt_us += (rtt_us - k->min_rtt_us) / 512;
    }

    int64_t measured_offset_us = ((avr_rx_us - t1_local_us) + (avr_tx_us - t4_local_us)) / 2;
    int64_t measured_q16 = measured_offset_us << 16;

    if (!k->initialized) {
        k->offset_q16 = measured_q16;
        k->drift_ppm_q16 = 0;
        k->last_local_us = t4_local_us;
        k->initialized = true;
        k->accepted_samples = 1;
        return true;
    }

    int64_t dt_us = t4_local_us - k->last_local_us;
    if (dt_us < 1000) dt_us = 1000;

    /* Predicted offset: offset_q16 + drift_ppm_q16 * (dt_us / 1_000_000) */
    int64_t predicted_q16 = k->offset_q16 + ((k->drift_ppm_q16 * dt_us) / 1000000LL);
    int64_t innovation_q16 = measured_q16 - predicted_q16;

    /* Kalman gains: alpha = 0.15 (~39/256), beta = 0.02 (~5/256) */
    k->offset_q16 = predicted_q16 + ((innovation_q16 * 39LL) >> 8);
    int64_t drift_step_q16 = ((innovation_q16 * 5LL) >> 8) * 1000000LL / dt_us;
    int64_t max_drift_q16 = (int64_t)SFIN_ASRC_MAX_PPM << 16;
    k->drift_ppm_q16 = clamp_i64(k->drift_ppm_q16 + drift_step_q16, -max_drift_q16, max_drift_q16);

    k->last_local_us = t4_local_us;
    k->accepted_samples++;
    return true;
}

int64_t sfin_kalman_local_to_avr_us(const sfin_kalman_clock_t *k, int64_t local_us) {
    if (!k || !k->initialized) return local_us;
    int64_t dt_us = local_us - k->last_local_us;
    int64_t off_q16 = k->offset_q16 + ((k->drift_ppm_q16 * dt_us) / 1000000LL);
    return local_us + ((off_q16 + (1LL << 15)) >> 16);
}

int64_t sfin_kalman_drift_ppm(const sfin_kalman_clock_t *k) {
    if (!k || !k->initialized) return 0;
    return (k->drift_ppm_q16 + (k->drift_ppm_q16 >= 0 ? (1LL << 15) : -(1LL << 15))) >> 16;
}

int sfin_jitter_init(sfin_jitter_buf_t *jb, uint8_t channels, size_t capacity_frames, int32_t *backing_mem) {
    if (!jb || !backing_mem || channels == 0 || channels > SFIN_MAX_CHANNELS || capacity_frames < 64) {
        return -1;
    }
    memset(jb, 0, sizeof(*jb));
    jb->ring = backing_mem;
    jb->capacity_frames = capacity_frames;
    jb->channels = channels;
    return 0;
}

static bool pop_one_frame(sfin_jitter_buf_t *jb, int32_t dst[SFIN_MAX_CHANNELS]) {
    if (jb->count_frames == 0) {
        memset(dst, 0, sizeof(int32_t) * jb->channels);
        return false;
    }
    const int32_t *src = &jb->ring[jb->read_idx * jb->channels];
    memcpy(dst, src, sizeof(int32_t) * jb->channels);
    jb->read_idx = (jb->read_idx + 1) % jb->capacity_frames;
    jb->count_frames--;
    if (jb->count_frames == 0) {
        jb->has_head_ts = false;
    } else if (jb->has_head_ts) {
        /* Advance head timestamp by 1 frame (1_000_000 / 48_000 ~= 20.8333 us). */
        jb->head_play_at_avr_us += 21;
    }
    return true;
}

void sfin_jitter_push(sfin_jitter_buf_t *jb, int64_t play_at_avr_us, const int32_t *samples_s32, size_t frames) {
    if (!jb || !samples_s32 || frames == 0) return;
    const uint8_t ch = jb->channels;

    if (jb->count_frames == 0 || !jb->has_head_ts) {
        jb->head_play_at_avr_us = play_at_avr_us;
        jb->has_head_ts = true;
    }

    for (size_t f = 0; f < frames; f++) {
        if (jb->count_frames >= jb->capacity_frames) {
            jb->read_idx = (jb->read_idx + 1) % jb->capacity_frames;
            jb->count_frames--;
            jb->head_play_at_avr_us += 21;
        }
        memcpy(&jb->ring[jb->write_idx * ch], &samples_s32[f * ch], sizeof(int32_t) * ch);
        jb->write_idx = (jb->write_idx + 1) % jb->capacity_frames;
        jb->count_frames++;
    }
}

void sfin_jitter_stream_clear(sfin_jitter_buf_t *jb) {
    if (!jb) return;
    jb->read_idx = 0;
    jb->write_idx = 0;
    jb->count_frames = 0;
    jb->has_head_ts = false;
    jb->frac_phase_q16 = 0;
    jb->current_ppm = 0;
    jb->history_primed = false;
    /* Ramp smoothly over 5 ms (240 frames @ 48 kHz) from last output sample to zero. */
    jb->fade_out_remaining = SFIN_CLEAR_RAMP_FRAMES;
}

/* 4-point Catmull-Rom / Hermite fixed-point interpolation (Q16 fractional t in [0, 65535]). */
static int32_t hermite_q16(int32_t xm1, int32_t x0, int32_t x1, int32_t x2, uint32_t t_q16) {
    int64_t y0 = (int64_t)xm1;
    int64_t y1 = (int64_t)x0;
    int64_t y2 = (int64_t)x1;
    int64_t y3 = (int64_t)x2;

    int64_t c0 = y1;
    int64_t c1 = (y2 - y0) >> 1;
    int64_t c2 = y0 - ((5 * y1) >> 1) + (2 * y2) - (y3 >> 1);
    int64_t c3 = ((3 * (y1 - y2)) >> 1) + ((y3 - y0) >> 1);

    int64_t t = (int64_t)t_q16;
    int64_t acc = (c3 * t) >> 16;
    acc = ((acc + c2) * t) >> 16;
    acc = ((acc + c1) * t) >> 16;
    acc += c0;
    return clamp_i32(acc);
}

static void shift_history(sfin_jitter_buf_t *jb) {
    memmove(jb->history[0], jb->history[1], sizeof(jb->history[0]) * 3);
    if (!pop_one_frame(jb, jb->history[3])) {
        jb->underruns++;
    }
}

void sfin_jitter_render(
    sfin_jitter_buf_t *jb,
    int64_t now_local_us,
    const sfin_kalman_clock_t *clock,
    int32_t *out_s32,
    size_t out_frames
) {
    if (!jb || !out_s32 || out_frames == 0) return;
    const uint8_t ch = jb->channels;

    /* Handle active 5 ms ramp-to-silence after stream_clear. */
    if (jb->fade_out_remaining > 0) {
        for (size_t f = 0; f < out_frames; f++) {
            if (jb->fade_out_remaining > 0) {
                int64_t gain_num = (int64_t)jb->fade_out_remaining;
                for (uint8_t c = 0; c < ch; c++) {
                    out_s32[f * ch + c] = (int32_t)(((int64_t)jb->fade_last_sample[c] * gain_num) / SFIN_CLEAR_RAMP_FRAMES);
                }
                jb->fade_out_remaining--;
            } else {
                memset(&out_s32[f * ch], 0, sizeof(int32_t) * ch);
            }
        }
        return;
    }

    int64_t now_avr_us = sfin_kalman_local_to_avr_us(clock, now_local_us);

    /* Drop severely late frames (> 25 ms behind AVR schedule). */
    while (jb->has_head_ts && jb->count_frames > 0 && (now_avr_us - jb->head_play_at_avr_us) > 25000) {
        int32_t discard[SFIN_MAX_CHANNELS];
        pop_one_frame(jb, discard);
        jb->history_primed = false;
    }

    /* Hold silence if next audio frame is due more than 2 ms in the future. */
    if (!jb->has_head_ts || jb->count_frames < 4 || (jb->head_play_at_avr_us - now_avr_us) > 2000) {
        memset(out_s32, 0, sizeof(int32_t) * out_frames * ch);
        return;
    }

    /* Compute timing error (positive => playback is behind schedule -> speed up). */
    int64_t err_us = now_avr_us - jb->head_play_at_avr_us;
    jb->last_error_us = err_us;

    int32_t target_ppm = (int32_t)sfin_kalman_drift_ppm(clock);
    if (err_us > SFIN_DEADBAND_US) {
        target_ppm += (int32_t)((err_us - SFIN_DEADBAND_US) / 40);
    } else if (err_us < -SFIN_DEADBAND_US) {
        target_ppm += (int32_t)((err_us + SFIN_DEADBAND_US) / 40);
    }
    if (target_ppm > SFIN_ASRC_MAX_PPM) target_ppm = SFIN_ASRC_MAX_PPM;
    if (target_ppm < -SFIN_ASRC_MAX_PPM) target_ppm = -SFIN_ASRC_MAX_PPM;

    /* Slew-limit rate changes (max +-5 ppm per render block) to keep pitch modulation inaudible. */
    if (target_ppm > jb->current_ppm + 5) jb->current_ppm += 5;
    else if (target_ppm < jb->current_ppm - 5) jb->current_ppm -= 5;
    else jb->current_ppm = target_ppm;

    if (!jb->history_primed) {
        for (int i = 0; i < 4; i++) {
            pop_one_frame(jb, jb->history[i]);
        }
        jb->history_primed = true;
    }

    /* Step per output sample in Q16.16: 65536 * (1 + current_ppm / 1_000_000). */
    int64_t step_q16 = 65536LL + (((int64_t)jb->current_ppm * 65536LL) / 1000000LL);
    if (step_q16 < 65520LL) step_q16 = 65520LL;
    if (step_q16 > 65552LL) step_q16 = 65552LL;

    for (size_t f = 0; f < out_frames; f++) {
        uint32_t frac = jb->frac_phase_q16 & 0xFFFFU;
        for (uint8_t c = 0; c < ch; c++) {
            int32_t s = hermite_q16(
                jb->history[0][c],
                jb->history[1][c],
                jb->history[2][c],
                jb->history[3][c],
                frac
            );
            out_s32[f * ch + c] = s;
            jb->fade_last_sample[c] = s;
        }
        uint64_t next_phase = (uint64_t)jb->frac_phase_q16 + (uint64_t)step_q16;
        uint32_t advance = (uint32_t)(next_phase >> 16);
        jb->frac_phase_q16 = (uint32_t)(next_phase & 0xFFFFU);
        for (uint32_t a = 0; a < advance; a++) {
            shift_history(jb);
        }
    }
}
