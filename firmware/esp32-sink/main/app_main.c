#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "esp_event.h"
#include "esp_heap_caps.h"
#include "esp_log.h"
#include "esp_netif.h"
#include "esp_timer.h"
#include "esp_wifi.h"
#include "freertos/FreeRTOS.h"
#include "freertos/event_groups.h"
#include "freertos/semphr.h"
#include "freertos/task.h"

#include "config_store.h"
#include "flac_decoder.h"
#include "i2s_output.h"
#include "kalman_jitter.h"
#include "noise_client.h"

static const char *TAG = "sfin_main";

#define WIFI_CONNECTED_BIT BIT0
#define RENDER_BLOCK_FRAMES 240 /* 5 ms DMA slice @ 48 kHz */

static EventGroupHandle_t s_wifi_ev;
static sfin_sink_config_t s_cfg;
static sfin_psk_config_t s_psk;
static sfin_kalman_clock_t s_kalman;
static sfin_jitter_buf_t s_jitter;
static sfin_i2s_output_t *s_i2s;
static sfin_flac_decoder_t *s_flac;
static SemaphoreHandle_t s_audio_mutex;

static void wifi_event_handler(void *arg, esp_event_base_t base, int32_t id, void *data) {
    (void)arg;
    (void)data;
    if (base == WIFI_EVENT && id == WIFI_EVENT_STA_START) {
        esp_wifi_connect();
    } else if (base == WIFI_EVENT && id == WIFI_EVENT_STA_DISCONNECTED) {
        xEventGroupClearBits(s_wifi_ev, WIFI_CONNECTED_BIT);
        esp_wifi_connect();
    } else if (base == IP_EVENT && id == IP_EVENT_STA_GOT_IP) {
        xEventGroupSetBits(s_wifi_ev, WIFI_CONNECTED_BIT);
    }
}

static void wifi_init_sta(const sfin_sink_config_t *cfg) {
    s_wifi_ev = xEventGroupCreate();
    ESP_ERROR_CHECK(esp_netif_init());
    ESP_ERROR_CHECK(esp_event_loop_create_default());
    esp_netif_create_default_wifi_sta();

    wifi_init_config_t init_cfg = WIFI_INIT_CONFIG_DEFAULT();
    ESP_ERROR_CHECK(esp_wifi_init(&init_cfg));

    ESP_ERROR_CHECK(esp_event_handler_instance_register(WIFI_EVENT, ESP_EVENT_ANY_ID, wifi_event_handler, NULL, NULL));
    ESP_ERROR_CHECK(esp_event_handler_instance_register(IP_EVENT, IP_EVENT_STA_GOT_IP, wifi_event_handler, NULL, NULL));

    wifi_config_t wc = {0};
    snprintf((char *)wc.sta.ssid, sizeof(wc.sta.ssid), "%s", cfg->wifi_ssid);
    snprintf((char *)wc.sta.password, sizeof(wc.sta.password), "%s", cfg->wifi_pass);
    wc.sta.threshold.authmode = WIFI_AUTH_WPA2_PSK;

    ESP_ERROR_CHECK(esp_wifi_set_mode(WIFI_MODE_STA));
    ESP_ERROR_CHECK(esp_wifi_set_config(WIFI_IF_STA, &wc));
    ESP_ERROR_CHECK(esp_wifi_start());
    /* Mandatory for deterministic Sendspin clock sync: disable 802.11 modem sleep. */
    ESP_ERROR_CHECK(esp_wifi_set_ps(WIFI_PS_NONE));
}

static void i2s_render_task(void *arg) {
    (void)arg;
    int32_t out_block[RENDER_BLOCK_FRAMES * SFIN_MAX_CHANNELS];
    memset(out_block, 0, sizeof(out_block));

    /* Prime DMA with 20 ms of silence before releasing DAC hardware mute (XSMT). */
    for (int i = 0; i < 4; i++) {
        sfin_i2s_output_write(s_i2s, out_block, RENDER_BLOCK_FRAMES, 100);
    }
    sfin_i2s_output_set_mute(s_i2s, false);

    for (;;) {
        int64_t now_us = esp_timer_get_time();
        if (xSemaphoreTake(s_audio_mutex, pdMS_TO_TICKS(5)) == pdTRUE) {
            sfin_jitter_render(&s_jitter, now_us, &s_kalman, out_block, RENDER_BLOCK_FRAMES);
            xSemaphoreGive(s_audio_mutex);
        } else {
            memset(out_block, 0, sizeof(int32_t) * RENDER_BLOCK_FRAMES * s_cfg.channels);
        }
        sfin_i2s_output_write(s_i2s, out_block, RENDER_BLOCK_FRAMES, 100);
    }
}

static void noise_network_task(void *arg) {
    (void)arg;
    sfin_noise_client_ctx_t ctx = {
        .cfg = &s_cfg,
        .psk = &s_psk,
        .kalman = &s_kalman,
        .jitter = &s_jitter,
        .flac = s_flac,
        .audio_mutex = s_audio_mutex,
    };

    for (;;) {
        xEventGroupWaitBits(s_wifi_ev, WIFI_CONNECTED_BIT, pdFALSE, pdTRUE, portMAX_DELAY);
        int rc = sfin_noise_client_run_once(&ctx);
        ESP_LOGW(TAG, "Noise session ended (rc=%d); reconnecting in 1 s", rc);
        if (xSemaphoreTake(s_audio_mutex, pdMS_TO_TICKS(20)) == pdTRUE) {
            sfin_jitter_stream_clear(&s_jitter);
            xSemaphoreGive(s_audio_mutex);
        }
        vTaskDelay(pdMS_TO_TICKS(1000));
    }
}

void app_main(void) {
    ESP_LOGI(TAG, "SpatialFin Unified ESP32-C5/S3 Sendspin Sink starting");

    if (sfin_config_load(&s_cfg, &s_psk) != 0) {
        ESP_LOGE(TAG, "Provisioning incomplete (check NVS 'sfin_sink' and /littlefs/sink_psk.json)");
        return;
    }

    s_i2s = sfin_i2s_output_init(&s_cfg);
    if (!s_i2s) {
        ESP_LOGE(TAG, "I2S initialization failed; halting");
        return;
    }

    /* 200 ms jitter buffer (9600 frames @ 48 kHz): internal SRAM for 2ch, PSRAM for 8ch TDM. */
    size_t cap_frames = 9600;
    size_t ring_bytes = cap_frames * s_cfg.channels * sizeof(int32_t);
    uint32_t caps = (s_cfg.output_mode == SFIN_OUTPUT_I2S_TDM_8CH)
        ? (MALLOC_CAP_SPIRAM | MALLOC_CAP_8BIT)
        : (MALLOC_CAP_INTERNAL | MALLOC_CAP_8BIT);
    int32_t *ring_mem = (int32_t *)heap_caps_calloc(1, ring_bytes, caps);
    if (!ring_mem) {
        ESP_LOGE(TAG, "Failed to allocate %u-byte jitter buffer", (unsigned)ring_bytes);
        return;
    }

    sfin_kalman_init(&s_kalman);
    sfin_jitter_init(&s_jitter, s_cfg.channels, cap_frames, ring_mem);
    s_flac = sfin_flac_decoder_create();
    s_audio_mutex = xSemaphoreCreateMutex();

    wifi_init_sta(&s_cfg);

#if CONFIG_FREERTOS_UNICORE
    xTaskCreate(i2s_render_task, "sfin_i2s", 4096, NULL, configMAX_PRIORITIES - 2, NULL);
    xTaskCreate(noise_network_task, "sfin_noise", 12288, NULL, configMAX_PRIORITIES - 4, NULL);
#else
    xTaskCreatePinnedToCore(i2s_render_task, "sfin_i2s", 4096, NULL, configMAX_PRIORITIES - 2, NULL, 1);
    xTaskCreatePinnedToCore(noise_network_task, "sfin_noise", 12288, NULL, configMAX_PRIORITIES - 4, NULL, 0);
#endif
}
