#include "config_store.h"

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "cJSON.h"
#include "esp_err.h"
#include "esp_littlefs.h"
#include "esp_log.h"
#include "mbedtls/base64.h"
#include "nvs.h"
#include "nvs_flash.h"

static const char *TAG = "sfin_cfg";

/* Safe default I2S pinouts per MCU (avoiding boot strapping, JTAG, and ESP32-S3 Octal PSRAM 26-37). */
#if defined(CONFIG_IDF_TARGET_ESP32C5)
#define DEFAULT_GPIO_MCLK 0
#define DEFAULT_GPIO_BCLK 4
#define DEFAULT_GPIO_WS   5
#define DEFAULT_GPIO_DOUT 6
#define DEFAULT_GPIO_MUTE 7
#else /* ESP32-S3 default */
#define DEFAULT_GPIO_MCLK 4
#define DEFAULT_GPIO_BCLK 5
#define DEFAULT_GPIO_WS   6
#define DEFAULT_GPIO_DOUT 7
#define DEFAULT_GPIO_MUTE 8
#endif

static void load_nvs_str(nvs_handle_t h, const char *key, char *dst, size_t dst_len, const char *fallback) {
    size_t len = dst_len;
    esp_err_t err = nvs_get_str(h, key, dst, &len);
    if (err != ESP_OK) {
        snprintf(dst, dst_len, "%s", fallback ? fallback : "");
    }
}

static int load_nvs_i32(nvs_handle_t h, const char *key, int fallback) {
    int32_t v = fallback;
    if (nvs_get_i32(h, key, &v) != ESP_OK) {
        return fallback;
    }
    return (int)v;
}

static int decode_b64_32(const cJSON *root, const char *field, uint8_t out[32]) {
    const cJSON *item = cJSON_GetObjectItemCaseSensitive(root, field);
    if (!cJSON_IsString(item) || !item->valuestring) {
        ESP_LOGE(TAG, "sink_psk.json missing string field '%s'", field);
        return -1;
    }
    size_t out_len = 0;
    uint8_t tmp[48] = {0};
    int rc = mbedtls_base64_decode(
        tmp, sizeof(tmp), &out_len,
        (const unsigned char *)item->valuestring,
        strlen(item->valuestring)
    );
    if (rc != 0 || out_len != 32) {
        ESP_LOGE(TAG, "sink_psk.json field '%s' invalid base64 (rc=%d len=%u)", field, rc, (unsigned)out_len);
        return -2;
    }
    memcpy(out, tmp, 32);
    return 0;
}

static int load_littlefs_psk(sfin_psk_config_t *psk_out) {
    esp_vfs_littlefs_conf_t conf = {
        .base_path = "/littlefs",
        .partition_label = "littlefs",
        .format_if_mount_failed = false,
        .dont_mount = false,
    };
    esp_err_t err = esp_vfs_littlefs_register(&conf);
    if (err != ESP_OK) {
        ESP_LOGE(TAG, "Failed to mount LittleFS partition 'littlefs': %s", esp_err_to_name(err));
        return -10;
    }

    FILE *f = fopen("/littlefs/sink_psk.json", "rb");
    if (!f) {
        ESP_LOGE(TAG, "Missing /littlefs/sink_psk.json — provision from spatialfin-avr");
        return -11;
    }
    fseek(f, 0, SEEK_END);
    long fsize = ftell(f);
    fseek(f, 0, SEEK_SET);
    if (fsize <= 0 || fsize > 8192) {
        fclose(f);
        ESP_LOGE(TAG, "Unexpected /littlefs/sink_psk.json size: %ld", fsize);
        return -12;
    }

    char *buf = (char *)calloc(1, (size_t)fsize + 1);
    if (!buf) {
        fclose(f);
        return -13;
    }
    size_t nread = fread(buf, 1, (size_t)fsize, f);
    fclose(f);
    if (nread != (size_t)fsize) {
        free(buf);
        return -14;
    }

    cJSON *root = cJSON_Parse(buf);
    free(buf);
    if (!root) {
        ESP_LOGE(TAG, "Invalid JSON in /littlefs/sink_psk.json");
        return -15;
    }

    int rc = 0;
    const cJSON *cid = cJSON_GetObjectItemCaseSensitive(root, "client_id");
    if (!cJSON_IsString(cid) || !cid->valuestring || cid->valuestring[0] == '\0') {
        ESP_LOGE(TAG, "sink_psk.json missing client_id");
        rc = -16;
    } else {
        snprintf(psk_out->client_id, sizeof(psk_out->client_id), "%s", cid->valuestring);
    }

    if (rc == 0) rc = decode_b64_32(root, "server_noise_pub_b64", psk_out->server_noise_pub);
    if (rc == 0) rc = decode_b64_32(root, "client_noise_priv_b64", psk_out->client_noise_priv);
    if (rc == 0) rc = decode_b64_32(root, "client_noise_pub_b64", psk_out->client_noise_pub);
    if (rc == 0) rc = decode_b64_32(root, "psk_b64", psk_out->psk);

    cJSON_Delete(root);
    return rc;
}

int sfin_config_load(sfin_sink_config_t *cfg_out, sfin_psk_config_t *psk_out) {
    if (!cfg_out || !psk_out) return -1;
    memset(cfg_out, 0, sizeof(*cfg_out));
    memset(psk_out, 0, sizeof(*psk_out));

    esp_err_t err = nvs_flash_init();
    if (err == ESP_ERR_NVS_NO_FREE_PAGES || err == ESP_ERR_NVS_NEW_VERSION_FOUND) {
        ESP_ERROR_CHECK(nvs_flash_erase());
        err = nvs_flash_init();
    }
    if (err != ESP_OK) {
        ESP_LOGE(TAG, "nvs_flash_init failed: %s", esp_err_to_name(err));
        return -2;
    }

    nvs_handle_t h = 0;
    err = nvs_open("sfin_sink", NVS_READONLY, &h);
    if (err != ESP_OK) {
        ESP_LOGW(TAG, "NVS namespace 'sfin_sink' not found (%s); using compile defaults", esp_err_to_name(err));
        cfg_out->avr_port = 8937;
        cfg_out->output_mode = SFIN_OUTPUT_I2S_STD_2CH;
        cfg_out->channels = 2;
        snprintf(cfg_out->wire_codec, sizeof(cfg_out->wire_codec), "bin_flac");
        cfg_out->gpio_mclk = DEFAULT_GPIO_MCLK;
        cfg_out->gpio_bclk = DEFAULT_GPIO_BCLK;
        cfg_out->gpio_ws = DEFAULT_GPIO_WS;
        cfg_out->gpio_dout = DEFAULT_GPIO_DOUT;
        cfg_out->gpio_mute = DEFAULT_GPIO_MUTE;
    } else {
        load_nvs_str(h, "wifi_ssid", cfg_out->wifi_ssid, sizeof(cfg_out->wifi_ssid), "");
        load_nvs_str(h, "wifi_pass", cfg_out->wifi_pass, sizeof(cfg_out->wifi_pass), "");
        load_nvs_str(h, "avr_host", cfg_out->avr_host, sizeof(cfg_out->avr_host), "");
        int port = load_nvs_i32(h, "avr_port", 8937);
        cfg_out->avr_port = (uint16_t)((port > 0 && port <= 65535) ? port : 8937);

        char mode_str[24] = {0};
        load_nvs_str(h, "output_mode", mode_str, sizeof(mode_str), "i2s_std_2ch");
        if (strcmp(mode_str, "i2s_tdm_8ch") == 0) {
            cfg_out->output_mode = SFIN_OUTPUT_I2S_TDM_8CH;
            cfg_out->channels = 8;
        } else {
            cfg_out->output_mode = SFIN_OUTPUT_I2S_STD_2CH;
            cfg_out->channels = 2;
        }
        int ch = load_nvs_i32(h, "channels", (int)cfg_out->channels);
        if (ch == 2 || ch == 8) {
            cfg_out->channels = (uint8_t)ch;
        }
        load_nvs_str(h, "wire_codec", cfg_out->wire_codec, sizeof(cfg_out->wire_codec), "bin_flac");
        cfg_out->gpio_mclk = load_nvs_i32(h, "gpio_mclk", DEFAULT_GPIO_MCLK);
        cfg_out->gpio_bclk = load_nvs_i32(h, "gpio_bclk", DEFAULT_GPIO_BCLK);
        cfg_out->gpio_ws = load_nvs_i32(h, "gpio_ws", DEFAULT_GPIO_WS);
        cfg_out->gpio_dout = load_nvs_i32(h, "gpio_dout", DEFAULT_GPIO_DOUT);
        cfg_out->gpio_mute = load_nvs_i32(h, "gpio_mute", DEFAULT_GPIO_MUTE);
        nvs_close(h);
    }

    return load_littlefs_psk(psk_out);
}
