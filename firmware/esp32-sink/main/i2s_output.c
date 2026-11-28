#include "i2s_output.h"

#include <stdlib.h>
#include <string.h>

#include "driver/gpio.h"
#include "driver/i2s_std.h"
#include "driver/i2s_tdm.h"
#include "esp_err.h"
#include "esp_log.h"
#include "esp_psram.h"
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"

static const char *TAG = "sfin_i2s";

struct sfin_i2s_output {
    i2s_chan_handle_t tx_chan;
    sfin_output_mode_t mode;
    uint8_t channels;
    int gpio_mute;
};

void sfin_i2s_output_set_mute(sfin_i2s_output_t *out, bool muted) {
    if (!out || out->gpio_mute < 0) return;
    gpio_set_level((gpio_num_t)out->gpio_mute, muted ? 0 : 1);
}

sfin_i2s_output_t *sfin_i2s_output_init(const sfin_sink_config_t *cfg) {
    if (!cfg) return NULL;

    if (cfg->output_mode == SFIN_OUTPUT_I2S_TDM_8CH) {
        size_t psram_bytes = esp_psram_get_size();
        if (psram_bytes < (2 * 1024 * 1024)) {
            ESP_LOGE(
                TAG,
                "i2s_tdm_8ch requires >= 2 MB PSRAM (detected %u bytes); refusing to start",
                (unsigned)psram_bytes
            );
            return NULL;
        }
    }

    sfin_i2s_output_t *out = (sfin_i2s_output_t *)calloc(1, sizeof(*out));
    if (!out) return NULL;
    out->mode = cfg->output_mode;
    out->channels = (cfg->output_mode == SFIN_OUTPUT_I2S_TDM_8CH) ? 8 : 2;
    out->gpio_mute = cfg->gpio_mute;

    if (out->gpio_mute >= 0) {
        gpio_config_t io = {
            .pin_bit_mask = (1ULL << out->gpio_mute),
            .mode = GPIO_MODE_OUTPUT,
            .pull_up_en = GPIO_PULLUP_DISABLE,
            .pull_down_en = GPIO_PULLDOWN_ENABLE,
            .intr_type = GPIO_INTR_DISABLE,
        };
        gpio_config(&io);
        gpio_set_level((gpio_num_t)out->gpio_mute, 0); /* Keep DAC muted while DMA primes */
    }

    i2s_chan_config_t chan_cfg = I2S_CHANNEL_DEFAULT_CONFIG(I2S_NUM_0, I2S_ROLE_MASTER);
    chan_cfg.dma_desc_num = 8;
    chan_cfg.dma_frame_num = 240; /* 5 ms per DMA descriptor @ 48 kHz */
    chan_cfg.auto_clear = true;

    esp_err_t err = i2s_new_channel(&chan_cfg, &out->tx_chan, NULL);
    if (err != ESP_OK) {
        ESP_LOGE(TAG, "i2s_new_channel failed: %s", esp_err_to_name(err));
        free(out);
        return NULL;
    }

    if (cfg->output_mode == SFIN_OUTPUT_I2S_TDM_8CH) {
        i2s_tdm_config_t tdm_cfg = {
            .clk_cfg = I2S_TDM_CLK_DEFAULT_CONFIG(48000),
            .slot_cfg = I2S_TDM_PHILIPS_SLOT_DEFAULT_CONFIG(
                I2S_DATA_BIT_WIDTH_32BIT,
                I2S_SLOT_MODE_STEREO,
                I2S_TDM_SLOT0 | I2S_TDM_SLOT1 | I2S_TDM_SLOT2 | I2S_TDM_SLOT3 |
                I2S_TDM_SLOT4 | I2S_TDM_SLOT5 | I2S_TDM_SLOT6 | I2S_TDM_SLOT7
            ),
            .gpio_cfg = {
                .mclk = cfg->gpio_mclk >= 0 ? (gpio_num_t)cfg->gpio_mclk : I2S_GPIO_UNUSED,
                .bclk = (gpio_num_t)cfg->gpio_bclk,
                .ws   = (gpio_num_t)cfg->gpio_ws,
                .dout = (gpio_num_t)cfg->gpio_dout,
                .din  = I2S_GPIO_UNUSED,
                .invert_flags = { .mclk_inv = false, .bclk_inv = false, .ws_inv = false },
            },
        };
        tdm_cfg.clk_cfg.mclk_multiple = I2S_MCLK_MULTIPLE_256;
        err = i2s_channel_init_tdm_mode(out->tx_chan, &tdm_cfg);
    } else {
        i2s_std_config_t std_cfg = {
            .clk_cfg = I2S_STD_CLK_DEFAULT_CONFIG(48000),
            .slot_cfg = I2S_STD_PHILIPS_SLOT_DEFAULT_CONFIG(
                I2S_DATA_BIT_WIDTH_32BIT,
                I2S_SLOT_MODE_STEREO
            ),
            .gpio_cfg = {
                .mclk = cfg->gpio_mclk >= 0 ? (gpio_num_t)cfg->gpio_mclk : I2S_GPIO_UNUSED,
                .bclk = (gpio_num_t)cfg->gpio_bclk,
                .ws   = (gpio_num_t)cfg->gpio_ws,
                .dout = (gpio_num_t)cfg->gpio_dout,
                .din  = I2S_GPIO_UNUSED,
                .invert_flags = { .mclk_inv = false, .bclk_inv = false, .ws_inv = false },
            },
        };
        std_cfg.clk_cfg.mclk_multiple = I2S_MCLK_MULTIPLE_256;
        err = i2s_channel_init_std_mode(out->tx_chan, &std_cfg);
    }

    if (err != ESP_OK) {
        ESP_LOGE(TAG, "I2S mode init failed: %s", esp_err_to_name(err));
        i2s_del_channel(out->tx_chan);
        free(out);
        return NULL;
    }

    err = i2s_channel_enable(out->tx_chan);
    if (err != ESP_OK) {
        ESP_LOGE(TAG, "i2s_channel_enable failed: %s", esp_err_to_name(err));
        i2s_del_channel(out->tx_chan);
        free(out);
        return NULL;
    }

    ESP_LOGI(
        TAG,
        "I2S TX enabled: mode=%s ch=%u mclk=%d bclk=%d ws=%d dout=%d mute=%d",
        cfg->output_mode == SFIN_OUTPUT_I2S_TDM_8CH ? "i2s_tdm_8ch" : "i2s_std_2ch",
        out->channels,
        cfg->gpio_mclk,
        cfg->gpio_bclk,
        cfg->gpio_ws,
        cfg->gpio_dout,
        cfg->gpio_mute
    );
    return out;
}

void sfin_i2s_output_deinit(sfin_i2s_output_t *out) {
    if (!out) return;
    sfin_i2s_output_set_mute(out, true);
    if (out->tx_chan) {
        i2s_channel_disable(out->tx_chan);
        i2s_del_channel(out->tx_chan);
    }
    free(out);
}

int sfin_i2s_output_write(sfin_i2s_output_t *out, const int32_t *samples_s32, size_t frames, uint32_t timeout_ms) {
    if (!out || !out->tx_chan || !samples_s32 || frames == 0) return -1;
    size_t total_bytes = frames * out->channels * sizeof(int32_t);
    size_t written = 0;
    esp_err_t err = i2s_channel_write(
        out->tx_chan,
        samples_s32,
        total_bytes,
        &written,
        pdMS_TO_TICKS(timeout_ms)
    );
    if (err != ESP_OK || written != total_bytes) {
        return -2;
    }
    return 0;
}
