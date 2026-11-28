#include "noise_client.h"

#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "cJSON.h"
#include "esp_log.h"
#include "esp_timer.h"
#include "freertos/FreeRTOS.h"
#include "freertos/semphr.h"
#include "lwip/netdb.h"
#include "lwip/sockets.h"
#include "sodium.h"

static const char *TAG = "sfin_noise";

#define SFIN_NOISE_PROTOCOL_NAME "Noise_KKpsk2_25519_ChaChaPoly_SHA256"
#define SFIN_MAX_NOISE_CHUNK     (56 * 1024)
#define SFIN_MAX_PACKET_BYTES    (128 * 1024)
#define SFIN_DSCP_AF41_TOS       0x88

#define WIRE_TAG_JSON            0x01
#define WIRE_TAG_BINARY_AUDIO    0x02
#define WIRE_TAG_FLAC_STREAMINFO 0x03
#define BINARY_CODEC_PCM24LE     0
#define BINARY_CODEC_FLAC_FRAME  1
#define BINARY_AUDIO_HEADER_LEN  19

typedef struct {
    uint8_t key[32];
    uint64_t nonce;
    bool has_key;
} noise_cipher_t;

typedef struct {
    uint8_t ck[32];
    uint8_t h[32];
    noise_cipher_t cs;
} noise_sym_t;

static void write_le64(uint8_t out[8], uint64_t v) {
    for (int i = 0; i < 8; i++) out[i] = (uint8_t)((v >> (8 * i)) & 0xFFU);
}

static int64_t read_le64_signed(const uint8_t in[8]) {
    uint64_t v = 0;
    for (int i = 0; i < 8; i++) v |= ((uint64_t)in[i]) << (8 * i);
    return (int64_t)v;
}

static void noise_nonce_bytes(uint8_t out[12], uint64_t n) {
    memset(out, 0, 4);
    write_le64(out + 4, n);
}

static void noise_mix_hash(noise_sym_t *s, const uint8_t *data, size_t len) {
    crypto_hash_sha256_state st;
    crypto_hash_sha256_init(&st);
    crypto_hash_sha256_update(&st, s->h, 32);
    if (len > 0) crypto_hash_sha256_update(&st, data, len);
    crypto_hash_sha256_final(&st, s->h);
}

static void noise_hkdf(
    const uint8_t ck[32],
    const uint8_t *ikm,
    size_t ikm_len,
    uint8_t out1[32],
    uint8_t out2[32],
    uint8_t out3[32] /* optional */
) {
    uint8_t temp_key[32];
    crypto_auth_hmacsha256_state st;

    crypto_auth_hmacsha256_init(&st, ck, 32);
    if (ikm_len > 0) crypto_auth_hmacsha256_update(&st, ikm, ikm_len);
    crypto_auth_hmacsha256_final(&st, temp_key);

    uint8_t c1 = 0x01;
    crypto_auth_hmacsha256_init(&st, temp_key, 32);
    crypto_auth_hmacsha256_update(&st, &c1, 1);
    crypto_auth_hmacsha256_final(&st, out1);

    uint8_t c2 = 0x02;
    crypto_auth_hmacsha256_init(&st, temp_key, 32);
    crypto_auth_hmacsha256_update(&st, out1, 32);
    crypto_auth_hmacsha256_update(&st, &c2, 1);
    crypto_auth_hmacsha256_final(&st, out2);

    if (out3) {
        uint8_t c3 = 0x03;
        crypto_auth_hmacsha256_init(&st, temp_key, 32);
        crypto_auth_hmacsha256_update(&st, out2, 32);
        crypto_auth_hmacsha256_update(&st, &c3, 1);
        crypto_auth_hmacsha256_final(&st, out3);
    }
    sodium_memzero(temp_key, sizeof(temp_key));
}

static void noise_mix_key(noise_sym_t *s, const uint8_t *ikm, size_t len) {
    uint8_t next_ck[32], next_k[32];
    noise_hkdf(s->ck, ikm, len, next_ck, next_k, NULL);
    memcpy(s->ck, next_ck, 32);
    memcpy(s->cs.key, next_k, 32);
    s->cs.nonce = 0;
    s->cs.has_key = true;
    sodium_memzero(next_ck, sizeof(next_ck));
    sodium_memzero(next_k, sizeof(next_k));
}

static void noise_mix_key_and_hash(noise_sym_t *s, const uint8_t *ikm, size_t len) {
    uint8_t next_ck[32], temp_h[32], next_k[32];
    noise_hkdf(s->ck, ikm, len, next_ck, temp_h, next_k);
    memcpy(s->ck, next_ck, 32);
    noise_mix_hash(s, temp_h, 32);
    memcpy(s->cs.key, next_k, 32);
    s->cs.nonce = 0;
    s->cs.has_key = true;
    sodium_memzero(next_ck, sizeof(next_ck));
    sodium_memzero(temp_h, sizeof(temp_h));
    sodium_memzero(next_k, sizeof(next_k));
}

static int noise_encrypt_and_hash(noise_sym_t *s, const uint8_t *pt, size_t pt_len, uint8_t *ct_out, size_t *ct_len_out) {
    if (!s->cs.has_key) {
        if (pt_len > 0) memcpy(ct_out, pt, pt_len);
        *ct_len_out = pt_len;
        noise_mix_hash(s, ct_out, pt_len);
        return 0;
    }
    uint8_t nonce[12];
    noise_nonce_bytes(nonce, s->cs.nonce++);
    unsigned long long clen = 0;
    if (crypto_aead_chacha20poly1305_ietf_encrypt(
            ct_out, &clen, pt, pt_len, s->h, 32, NULL, nonce, s->cs.key) != 0) {
        return -1;
    }
    *ct_len_out = (size_t)clen;
    noise_mix_hash(s, ct_out, *ct_len_out);
    return 0;
}

static int noise_decrypt_and_hash(noise_sym_t *s, const uint8_t *ct, size_t ct_len, uint8_t *pt_out, size_t *pt_len_out) {
    if (!s->cs.has_key) {
        if (ct_len > 0) memcpy(pt_out, ct, ct_len);
        *pt_len_out = ct_len;
        noise_mix_hash(s, ct, ct_len);
        return 0;
    }
    if (ct_len < 16) return -1;
    uint8_t nonce[12];
    noise_nonce_bytes(nonce, s->cs.nonce++);
    unsigned long long plen = 0;
    if (crypto_aead_chacha20poly1305_ietf_decrypt(
            pt_out, &plen, NULL, ct, ct_len, s->h, 32, nonce, s->cs.key) != 0) {
        return -2;
    }
    *pt_len_out = (size_t)plen;
    noise_mix_hash(s, ct, ct_len);
    return 0;
}

static int sock_write_all(int fd, const uint8_t *buf, size_t len) {
    size_t sent = 0;
    while (sent < len) {
        ssize_t n = send(fd, buf + sent, len - sent, 0);
        if (n <= 0) return -1;
        sent += (size_t)n;
    }
    return 0;
}

static int sock_read_exact(int fd, uint8_t *buf, size_t len) {
    size_t got = 0;
    while (got < len) {
        ssize_t n = recv(fd, buf + got, len - got, 0);
        if (n <= 0) return -1;
        got += (size_t)n;
    }
    return 0;
}

static int write_u16_frame(int fd, const uint8_t *data, size_t len) {
    if (len > 65535) return -1;
    uint8_t hdr[2] = { (uint8_t)(len >> 8), (uint8_t)(len & 0xFF) };
    if (sock_write_all(fd, hdr, 2) != 0) return -1;
    return len > 0 ? sock_write_all(fd, data, len) : 0;
}

static int read_u16_frame(int fd, uint8_t *buf, size_t cap, size_t *out_len) {
    uint8_t hdr[2];
    if (sock_read_exact(fd, hdr, 2) != 0) return -1;
    size_t len = ((size_t)hdr[0] << 8) | hdr[1];
    if (len > cap) return -2;
    if (len > 0 && sock_read_exact(fd, buf, len) != 0) return -3;
    *out_len = len;
    return 0;
}

static int noise_send_plaintext(int fd, noise_cipher_t *tx, const uint8_t *pt, size_t pt_len, uint8_t *scratch) {
    uint32_t chunks = (uint32_t)((pt_len + SFIN_MAX_NOISE_CHUNK - 1) / SFIN_MAX_NOISE_CHUNK);
    if (chunks == 0) chunks = 1;
    uint8_t hdr[4] = {
        (uint8_t)(chunks >> 24),
        (uint8_t)(chunks >> 16),
        (uint8_t)(chunks >> 8),
        (uint8_t)(chunks & 0xFF)
    };
    if (sock_write_all(fd, hdr, 4) != 0) return -1;

    size_t off = 0;
    for (uint32_t i = 0; i < chunks; i++) {
        size_t take = pt_len - off;
        if (take > SFIN_MAX_NOISE_CHUNK) take = SFIN_MAX_NOISE_CHUNK;
        uint8_t nonce[12];
        noise_nonce_bytes(nonce, tx->nonce++);
        unsigned long long ct_len = 0;
        if (crypto_aead_chacha20poly1305_ietf_encrypt(
                scratch, &ct_len, pt + off, take, NULL, 0, NULL, nonce, tx->key) != 0) {
            return -2;
        }
        if (write_u16_frame(fd, scratch, (size_t)ct_len) != 0) return -3;
        off += take;
    }
    return 0;
}

static int noise_recv_plaintext(
    int fd,
    noise_cipher_t *rx,
    uint8_t *pt_out,
    size_t pt_cap,
    size_t *pt_len_out,
    uint8_t *ct_scratch
) {
    uint8_t hdr[4];
    if (sock_read_exact(fd, hdr, 4) != 0) return -1;
    uint32_t chunks = ((uint32_t)hdr[0] << 24) | ((uint32_t)hdr[1] << 16) |
                      ((uint32_t)hdr[2] << 8)  | (uint32_t)hdr[3];
    if (chunks == 0 || chunks > 64) return -2;

    size_t total = 0;
    for (uint32_t i = 0; i < chunks; i++) {
        size_t ct_len = 0;
        if (read_u16_frame(fd, ct_scratch, SFIN_MAX_NOISE_CHUNK + 64, &ct_len) != 0) return -3;
        if (ct_len < 16 || total + (ct_len - 16) > pt_cap) return -4;
        uint8_t nonce[12];
        noise_nonce_bytes(nonce, rx->nonce++);
        unsigned long long plen = 0;
        if (crypto_aead_chacha20poly1305_ietf_decrypt(
                pt_out + total, &plen, NULL, ct_scratch, ct_len, NULL, 0, nonce, rx->key) != 0) {
            return -5;
        }
        total += (size_t)plen;
    }
    *pt_len_out = total;
    return 0;
}

static int noise_kkpsk2_initiator_handshake(
    int fd,
    const sfin_psk_config_t *psk,
    noise_cipher_t *tx_out,
    noise_cipher_t *rx_out
) {
    noise_sym_t sym;
    memset(&sym, 0, sizeof(sym));
    const char *proto = SFIN_NOISE_PROTOCOL_NAME;
    crypto_hash_sha256(sym.h, (const uint8_t *)proto, strlen(proto));
    memcpy(sym.ck, sym.h, 32);

    /* KK pre-messages: initiator static pub, then responder static pub. */
    noise_mix_hash(&sym, psk->client_noise_pub, 32);
    noise_mix_hash(&sym, psk->server_noise_pub, 32);

    /* Message 1: -> e, es, ss */
    uint8_t e_priv[32], e_pub[32], dh[32];
    randombytes_buf(e_priv, sizeof(e_priv));
    crypto_scalarmult_base(e_pub, e_priv);

    uint8_t msg1[64];
    memcpy(msg1, e_pub, 32);
    noise_mix_hash(&sym, e_pub, 32);

    if (crypto_scalarmult(dh, e_priv, psk->server_noise_pub) != 0) return -10;
    noise_mix_key(&sym, dh, 32);

    if (crypto_scalarmult(dh, psk->client_noise_priv, psk->server_noise_pub) != 0) return -11;
    noise_mix_key(&sym, dh, 32);

    size_t tag_len = 0;
    if (noise_encrypt_and_hash(&sym, NULL, 0, msg1 + 32, &tag_len) != 0) return -12;
    if (write_u16_frame(fd, msg1, 32 + tag_len) != 0) return -13;

    /* Message 2: <- e, ee, se, psk */
    uint8_t msg2[128];
    size_t msg2_len = 0;
    if (read_u16_frame(fd, msg2, sizeof(msg2), &msg2_len) != 0 || msg2_len < 48) return -14;

    const uint8_t *re_pub = msg2;
    noise_mix_hash(&sym, re_pub, 32);

    if (crypto_scalarmult(dh, e_priv, re_pub) != 0) return -15;
    noise_mix_key(&sym, dh, 32);

    if (crypto_scalarmult(dh, psk->client_noise_priv, re_pub) != 0) return -16;
    noise_mix_key(&sym, dh, 32);

    noise_mix_key_and_hash(&sym, psk->psk, 32);

    uint8_t payload_out[64];
    size_t payload_len = 0;
    if (noise_decrypt_and_hash(&sym, msg2 + 32, msg2_len - 32, payload_out, &payload_len) != 0) {
        return -17;
    }

    /* Split(): initiator sends with k1, receives with k2. */
    memset(tx_out, 0, sizeof(*tx_out));
    memset(rx_out, 0, sizeof(*rx_out));
    noise_hkdf(sym.ck, NULL, 0, tx_out->key, rx_out->key, NULL);
    tx_out->has_key = true;
    rx_out->has_key = true;

    sodium_memzero(e_priv, sizeof(e_priv));
    sodium_memzero(dh, sizeof(dh));
    sodium_memzero(&sym, sizeof(sym));
    return 0;
}

static void unpack_s24le_to_s32_msb(const uint8_t *src, size_t sample_count, int32_t *dst) {
    for (size_t i = 0; i < sample_count; i++) {
        uint32_t b0 = src[i * 3];
        uint32_t b1 = src[i * 3 + 1];
        uint32_t b2 = src[i * 3 + 2];
        /* Left-shift 24-bit signed sample into MSB-aligned 32-bit I2S slot. */
        uint32_t v = (b0 << 8) | (b1 << 16) | (b2 << 24);
        dst[i] = (int32_t)v;
    }
}

static int send_json_frame(int fd, noise_cipher_t *tx, const char *json, uint8_t *scratch) {
    return noise_send_plaintext(fd, tx, (const uint8_t *)json, strlen(json), scratch);
}

int sfin_noise_client_run_once(sfin_noise_client_ctx_t *ctx) {
    if (!ctx || !ctx->cfg || !ctx->psk || !ctx->kalman || !ctx->jitter) return -1;
    if (sodium_init() < 0) return -2;

    char port_str[8];
    snprintf(port_str, sizeof(port_str), "%u", (unsigned)ctx->cfg->avr_port);

    struct addrinfo hints = {0};
    hints.ai_family = AF_INET;
    hints.ai_socktype = SOCK_STREAM;
    struct addrinfo *res = NULL;
    if (getaddrinfo(ctx->cfg->avr_host, port_str, &hints, &res) != 0 || !res) {
        ESP_LOGW(TAG, "DNS lookup failed for %s:%s", ctx->cfg->avr_host, port_str);
        return -3;
    }

    int fd = socket(res->ai_family, res->ai_socktype, res->ai_protocol);
    if (fd < 0) {
        freeaddrinfo(res);
        return -4;
    }

    int nodelay = 1;
    setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &nodelay, sizeof(nodelay));
    int tos = SFIN_DSCP_AF41_TOS;
    setsockopt(fd, IPPROTO_IP, IP_TOS, &tos, sizeof(tos));
    struct timeval tv = { .tv_sec = 0, .tv_usec = 250000 };
    setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv));

    if (connect(fd, res->ai_addr, res->ai_addrlen) != 0) {
        ESP_LOGW(TAG, "TCP connect to %s:%s failed (errno=%d)", ctx->cfg->avr_host, port_str, errno);
        close(fd);
        freeaddrinfo(res);
        return -5;
    }
    freeaddrinfo(res);

    /* Unencrypted u16_be(len) || client_id_utf8 intro matching spatialfin-avr. */
    if (write_u16_frame(fd, (const uint8_t *)ctx->psk->client_id, strlen(ctx->psk->client_id)) != 0) {
        close(fd);
        return -6;
    }

    noise_cipher_t tx_cs, rx_cs;
    int hs_rc = noise_kkpsk2_initiator_handshake(fd, ctx->psk, &tx_cs, &rx_cs);
    if (hs_rc != 0) {
        ESP_LOGE(TAG, "Noise KKpsk2 handshake failed (%d)", hs_rc);
        close(fd);
        return hs_rc;
    }

    uint8_t *ct_scratch = (uint8_t *)malloc(SFIN_MAX_NOISE_CHUNK + 64);
    uint8_t *pt_buf = (uint8_t *)malloc(SFIN_MAX_PACKET_BYTES);
    int32_t *pcm_tmp = (int32_t *)malloc(2048 * SFIN_MAX_CHANNELS * sizeof(int32_t));
    if (!ct_scratch || !pt_buf || !pcm_tmp) {
        free(ct_scratch);
        free(pt_buf);
        free(pcm_tmp);
        close(fd);
        return -7;
    }

    char hello[256];
    snprintf(
        hello, sizeof(hello),
        "{\"kind\":\"hello\",\"client_id\":\"%s\",\"channels\":%u,\"sample_rate_hz\":%u,\"codec\":\"%s\"}",
        ctx->psk->client_id,
        (unsigned)ctx->cfg->channels,
        (unsigned)SFIN_SAMPLE_RATE_HZ,
        ctx->cfg->wire_codec[0] ? ctx->cfg->wire_codec : "bin_flac"
    );
    if (send_json_frame(fd, &tx_cs, hello, ct_scratch) != 0) {
        free(ct_scratch);
        free(pt_buf);
        free(pcm_tmp);
        close(fd);
        return -8;
    }

    ESP_LOGI(
        TAG,
        "Connected via Noise KKpsk2 to %s:%u (client_id=%s codec=%s ch=%u)",
        ctx->cfg->avr_host,
        (unsigned)ctx->cfg->avr_port,
        ctx->psk->client_id,
        ctx->cfg->wire_codec,
        (unsigned)ctx->cfg->channels
    );

    int64_t last_ping_us = 0;
    int rc = 0;

    for (;;) {
        int64_t now_us = esp_timer_get_time();
        if (now_us - last_ping_us >= 1000000LL) {
            last_ping_us = now_us;
            char ping[128];
            snprintf(ping, sizeof(ping), "{\"kind\":\"clock_ping\",\"client_local_us\":%lld}", (long long)now_us);
            if (send_json_frame(fd, &tx_cs, ping, ct_scratch) != 0) {
                rc = -20;
                break;
            }

            int64_t skew = 0;
            uint32_t underruns = 0;
            uint32_t buffered = 0;
            if (ctx->audio_mutex && xSemaphoreTake((SemaphoreHandle_t)ctx->audio_mutex, pdMS_TO_TICKS(10)) == pdTRUE) {
                skew = ctx->jitter->last_error_us;
                underruns = ctx->jitter->underruns;
                buffered = (uint32_t)ctx->jitter->count_frames;
                xSemaphoreGive((SemaphoreHandle_t)ctx->audio_mutex);
            }
            char hb[224];
            snprintf(
                hb, sizeof(hb),
                "{\"kind\":\"heartbeat\",\"client_id\":\"%s\",\"clock_skew_us\":%lld,\"underruns\":%u,\"buffered_frames\":%u}",
                ctx->psk->client_id,
                (long long)skew,
                (unsigned)underruns,
                (unsigned)buffered
            );
            if (send_json_frame(fd, &tx_cs, hb, ct_scratch) != 0) {
                rc = -21;
                break;
            }
        }

        size_t pt_len = 0;
        int rx_rc = noise_recv_plaintext(fd, &rx_cs, pt_buf, SFIN_MAX_PACKET_BYTES - 1, &pt_len, ct_scratch);
        if (rx_rc != 0) {
            if (errno == EAGAIN || errno == EWOULDBLOCK) {
                continue;
            }
            rc = rx_rc;
            break;
        }
        if (pt_len == 0) continue;

        uint8_t tag = pt_buf[0];
        if (tag == WIRE_TAG_FLAC_STREAMINFO) {
            if (ctx->flac) {
                int frc = sfin_flac_decoder_on_streaminfo(ctx->flac, pt_buf + 1, pt_len - 1);
                if (frc != 0) ESP_LOGW(TAG, "FLAC STREAMINFO init failed (%d)", frc);
            }
        } else if (tag == WIRE_TAG_BINARY_AUDIO) {
            if (pt_len < BINARY_AUDIO_HEADER_LEN) continue;
            int64_t play_at_avr_us = read_le64_signed(pt_buf + 9);
            uint8_t pkt_ch = pt_buf[17];
            uint8_t codec_tag = pt_buf[18];
            const uint8_t *payload = pt_buf + BINARY_AUDIO_HEADER_LEN;
            size_t payload_len = pt_len - BINARY_AUDIO_HEADER_LEN;

            size_t decoded_frames = 0;
            if (codec_tag == BINARY_CODEC_PCM24LE && pkt_ch > 0 && pkt_ch <= SFIN_MAX_CHANNELS) {
                size_t frame_bytes = (size_t)pkt_ch * 3;
                decoded_frames = payload_len / frame_bytes;
                if (decoded_frames > 2048) decoded_frames = 2048;
                unpack_s24le_to_s32_msb(payload, decoded_frames * pkt_ch, pcm_tmp);
            } else if (codec_tag == BINARY_CODEC_FLAC_FRAME && ctx->flac) {
                int df = sfin_flac_decoder_decode_frame(ctx->flac, payload, payload_len, pcm_tmp, 2048);
                if (df > 0) decoded_frames = (size_t)df;
            }

            if (decoded_frames > 0 && ctx->audio_mutex &&
                xSemaphoreTake((SemaphoreHandle_t)ctx->audio_mutex, pdMS_TO_TICKS(10)) == pdTRUE) {
                sfin_jitter_push(ctx->jitter, play_at_avr_us, pcm_tmp, decoded_frames);
                xSemaphoreGive((SemaphoreHandle_t)ctx->audio_mutex);
            }
        } else if (tag == '{' || tag == WIRE_TAG_JSON) {
            const char *json_start = (const char *)(tag == WIRE_TAG_JSON ? pt_buf + 1 : pt_buf);
            pt_buf[pt_len] = '\0';
            cJSON *msg = cJSON_Parse(json_start);
            if (!msg) continue;
            const cJSON *kind = cJSON_GetObjectItemCaseSensitive(msg, "kind");
            if (cJSON_IsString(kind) && kind->valuestring) {
                if (strcmp(kind->valuestring, "clock_pong") == 0) {
                    int64_t t4 = esp_timer_get_time();
                    int64_t t1 = (int64_t)cJSON_GetNumberValue(cJSON_GetObjectItemCaseSensitive(msg, "client_local_us"));
                    int64_t rx_us = (int64_t)cJSON_GetNumberValue(cJSON_GetObjectItemCaseSensitive(msg, "avr_rx_us"));
                    int64_t tx_us = (int64_t)cJSON_GetNumberValue(cJSON_GetObjectItemCaseSensitive(msg, "avr_tx_us"));
                    if (ctx->audio_mutex && xSemaphoreTake((SemaphoreHandle_t)ctx->audio_mutex, pdMS_TO_TICKS(10)) == pdTRUE) {
                        sfin_kalman_update(ctx->kalman, t1, rx_us, tx_us, t4);
                        xSemaphoreGive((SemaphoreHandle_t)ctx->audio_mutex);
                    }
                } else if (strcmp(kind->valuestring, "stream_clear") == 0) {
                    if (ctx->flac) sfin_flac_decoder_reset(ctx->flac);
                    if (ctx->audio_mutex && xSemaphoreTake((SemaphoreHandle_t)ctx->audio_mutex, pdMS_TO_TICKS(10)) == pdTRUE) {
                        sfin_jitter_stream_clear(ctx->jitter);
                        xSemaphoreGive((SemaphoreHandle_t)ctx->audio_mutex);
                    }
                    ESP_LOGI(TAG, "stream_clear flushed jitter buffer with 5 ms ramp");
                }
            }
            cJSON_Delete(msg);
        }
    }

    sodium_memzero(&tx_cs, sizeof(tx_cs));
    sodium_memzero(&rx_cs, sizeof(rx_cs));
    free(ct_scratch);
    free(pt_buf);
    free(pcm_tmp);
    close(fd);
    return rc;
}
