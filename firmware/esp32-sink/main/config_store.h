#ifndef SFIN_CONFIG_STORE_H
#define SFIN_CONFIG_STORE_H

#include <stdbool.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef enum {
    SFIN_OUTPUT_I2S_STD_2CH = 0,
    SFIN_OUTPUT_I2S_TDM_8CH = 1,
} sfin_output_mode_t;

typedef struct {
    char wifi_ssid[64];
    char wifi_pass[64];
    char avr_host[128];
    uint16_t avr_port;
    sfin_output_mode_t output_mode;
    uint8_t channels;
    char wire_codec[16]; /* "bin_flac" (default) or "bin_pcm24" */
    int gpio_mclk;
    int gpio_bclk;
    int gpio_ws;
    int gpio_dout;
    int gpio_mute; /* optional active-high DAC unmute (e.g. PCM5102A XSMT); -1 = unused */
} sfin_sink_config_t;

typedef struct {
    char client_id[64];
    uint8_t server_noise_pub[32];
    uint8_t client_noise_priv[32];
    uint8_t client_noise_pub[32];
    uint8_t psk[32];
} sfin_psk_config_t;

/**
 * Loads sink configuration from NVS namespace `sfin_sink` (with MCU-safe default GPIOs)
 * and loads Noise KKpsk2 credentials from LittleFS `/littlefs/sink_psk.json`.
 * Returns 0 on success, negative error code on failure.
 */
int sfin_config_load(sfin_sink_config_t *cfg_out, sfin_psk_config_t *psk_out);

#ifdef __cplusplus
}
#endif

#endif /* SFIN_CONFIG_STORE_H */
