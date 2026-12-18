#include "crypto.h"
#include "led.h"
#include "protocol.h"
#include <Arduino.h>
#include <Preferences.h>
#include <esp_system.h>
#include <mbedtls/gcm.h>
#include <mbedtls/platform_util.h>
#include <mbedtls/sha256.h>
#include <string.h>

namespace crypto {

static const char* NVS_NS = "espvault";
static const char* NVS_KEY_PEPPER = "pepper";
static const char* NVS_KEY_FAILS = "fails";
static const uint8_t VAULT_MAGIC[8] = {'E','S','P','V','A','U','L','T'};

AesGcmSession::AesGcmSession() : ready_(false) {
    mbedtls_gcm_init(&ctx_);
}

AesGcmSession::~AesGcmSession() {
    clear();
}

bool AesGcmSession::set_key(const uint8_t key[KEY_LEN]) {
    clear();
    mbedtls_gcm_init(&ctx_);
    if (mbedtls_gcm_setkey(&ctx_, MBEDTLS_CIPHER_ID_AES, key, 256) == 0) {
        ready_ = true;
        return true;
    }
    mbedtls_gcm_free(&ctx_);
    return false;
}

void AesGcmSession::clear() {
    mbedtls_gcm_free(&ctx_);
    mbedtls_gcm_init(&ctx_);
    ready_ = false;
}

bool AesGcmSession::encrypt(
    const uint8_t nonce[NONCE_LEN],
    const uint8_t* aad, size_t aad_len,
    const uint8_t* plaintext, size_t len,
    uint8_t* ciphertext,
    uint8_t out_tag[TAG_LEN]
) {
    if (!ready_) return false;
    return mbedtls_gcm_crypt_and_tag(
        &ctx_, MBEDTLS_GCM_ENCRYPT,
        len, nonce, NONCE_LEN,
        aad, aad_len,
        plaintext, ciphertext,
        TAG_LEN, out_tag
    ) == 0;
}

bool AesGcmSession::decrypt(
    const uint8_t nonce[NONCE_LEN],
    const uint8_t* aad, size_t aad_len,
    const uint8_t* ciphertext, size_t len,
    const uint8_t tag[TAG_LEN],
    uint8_t* plaintext
) {
    if (!ready_) return false;
    return mbedtls_gcm_auth_decrypt(
        &ctx_, len,
        nonce, NONCE_LEN,
        aad, aad_len,
        tag, TAG_LEN,
        ciphertext, plaintext
    ) == 0;
}

bool AesGcmSession::encrypt_stream_begin(
    const uint8_t nonce[NONCE_LEN], const uint8_t* aad, size_t aad_len
) {
    if (!ready_) return false;
    return mbedtls_gcm_starts(
        &ctx_, MBEDTLS_GCM_ENCRYPT, nonce, NONCE_LEN, aad, aad_len
    ) == 0;
}

bool AesGcmSession::encrypt_stream_update(
    const uint8_t* plaintext, size_t len, uint8_t* ciphertext
) {
    if (!ready_) return false;
    if (len == 0) return true;
    return mbedtls_gcm_update(&ctx_, len, plaintext, ciphertext) == 0;
}

bool AesGcmSession::encrypt_stream_finish(uint8_t out_tag[TAG_LEN]) {
    if (!ready_) return false;
    return mbedtls_gcm_finish(&ctx_, out_tag, TAG_LEN) == 0;
}

bool AesGcmSession::decrypt_stream_begin(
    const uint8_t nonce[NONCE_LEN], const uint8_t* aad, size_t aad_len
) {
    if (!ready_) return false;
    return mbedtls_gcm_starts(
        &ctx_, MBEDTLS_GCM_DECRYPT, nonce, NONCE_LEN, aad, aad_len
    ) == 0;
}

bool AesGcmSession::decrypt_stream_update(
    const uint8_t* ciphertext, size_t len, uint8_t* plaintext
) {
    if (!ready_) return false;
    if (len == 0) return true;
    return mbedtls_gcm_update(&ctx_, len, ciphertext, plaintext) == 0;
}

bool AesGcmSession::decrypt_stream_finish(const uint8_t expected_tag[TAG_LEN]) {
    if (!ready_) return false;
    uint8_t computed[TAG_LEN];
    if (mbedtls_gcm_finish(&ctx_, computed, TAG_LEN) != 0) {
        zeroize(computed, sizeof(computed));
        return false;
    }
    uint8_t diff = 0;
    for (size_t i = 0; i < TAG_LEN; ++i) {
        diff |= static_cast<uint8_t>(computed[i] ^ expected_tag[i]);
    }
    zeroize(computed, sizeof(computed));
    return diff == 0;
}

uint32_t load_failed_attempts() {
    Preferences prefs;
    if (!prefs.begin(NVS_NS, true)) {
        return 0;
    }
    uint32_t val = prefs.getUInt(NVS_KEY_FAILS, 0);
    prefs.end();
    return val;
}

void save_failed_attempts(uint32_t count) {
    Preferences prefs;
    if (prefs.begin(NVS_NS, false)) {
        prefs.putUInt(NVS_KEY_FAILS, count);
        prefs.end();
    }
}

void random_bytes(uint8_t* out, size_t len) {
    esp_fill_random(out, len);
}

void zeroize(void* buf, size_t len) {
    if (buf && len > 0) {
        mbedtls_platform_zeroize(buf, len);
    }
}

bool load_pepper(uint8_t out_pepper[PEPPER_LEN]) {
    Preferences prefs;
    if (!prefs.begin(NVS_NS, true)) {
        return false;
    }
    size_t got = prefs.getBytes(NVS_KEY_PEPPER, out_pepper, PEPPER_LEN);
    prefs.end();
    return got == PEPPER_LEN;
}

bool regenerate_pepper(uint8_t out_pepper[PEPPER_LEN]) {
    random_bytes(out_pepper, PEPPER_LEN);
    Preferences prefs;
    if (!prefs.begin(NVS_NS, false)) {
        return false;
    }
    size_t written = prefs.putBytes(NVS_KEY_PEPPER, out_pepper, PEPPER_LEN);
    prefs.end();
    return written == PEPPER_LEN;
}

bool load_or_create_pepper(uint8_t out_pepper[PEPPER_LEN]) {
    if (load_pepper(out_pepper)) {
        return true;
    }
    return regenerate_pepper(out_pepper);
}

void clear_pepper() {
    Preferences prefs;
    if (prefs.begin(NVS_NS, false)) {
        prefs.remove(NVS_KEY_PEPPER);
        prefs.end();
    }
}

// Fast PBKDF2-HMAC-SHA256 for 32-byte output (1 block):
// Precomputes the SHA-256 midstate after the 64-byte HMAC ipad and opad key blocks ONCE,
// eliminating 50% of all SHA-256 compressions and avoiding mbedtls_md virtual dispatch,
// while calling yield() periodically so FreeRTOS Task Watchdog Timer never trips.
bool derive_kek(
    const uint8_t* password, size_t pw_len,
    const uint8_t pepper[PEPPER_LEN],
    const uint8_t salt[SALT_LEN],
    uint32_t iters,
    uint8_t out_kek[KEY_LEN]
) {
    if (iters == 0) return false;

    const size_t combined_len = pw_len + PEPPER_LEN;
    uint8_t* combined = static_cast<uint8_t*>(malloc(combined_len));
    if (!combined) return false;

    if (pw_len > 0) {
        memcpy(combined, password, pw_len);
    }
    memcpy(combined + pw_len, pepper, PEPPER_LEN);

    uint8_t key_block[64];
    memset(key_block, 0, sizeof(key_block));

    if (combined_len > sizeof(key_block)) {
        if (mbedtls_sha256_ret(combined, combined_len, key_block, 0) != 0) {
            zeroize(combined, combined_len);
            free(combined);
            return false;
        }
    } else {
        memcpy(key_block, combined, combined_len);
    }
    zeroize(combined, combined_len);
    free(combined);

    uint8_t ipad[64];
    uint8_t opad[64];
    for (size_t i = 0; i < 64; ++i) {
        ipad[i] = key_block[i] ^ 0x36U;
        opad[i] = key_block[i] ^ 0x5CU;
    }
    zeroize(key_block, sizeof(key_block));

    mbedtls_sha256_context ipad_mid, opad_mid, work;
    mbedtls_sha256_init(&ipad_mid);
    mbedtls_sha256_init(&opad_mid);
    mbedtls_sha256_init(&work);

    bool ok = false;
    uint8_t u[32];
    uint8_t acc[32];
    const uint8_t block_idx_be[4] = {0, 0, 0, 1};

    do {
        if (mbedtls_sha256_starts_ret(&ipad_mid, 0) != 0) break;
        if (mbedtls_sha256_update_ret(&ipad_mid, ipad, 64) != 0) break;

        if (mbedtls_sha256_starts_ret(&opad_mid, 0) != 0) break;
        if (mbedtls_sha256_update_ret(&opad_mid, opad, 64) != 0) break;

        // U_1 = HMAC(key, salt || INT_32_BE(1))
        mbedtls_sha256_clone(&work, &ipad_mid);
        if (mbedtls_sha256_update_ret(&work, salt, SALT_LEN) != 0) break;
        if (mbedtls_sha256_update_ret(&work, block_idx_be, 4) != 0) break;
        if (mbedtls_sha256_finish_ret(&work, u) != 0) break;

        mbedtls_sha256_clone(&work, &opad_mid);
        if (mbedtls_sha256_update_ret(&work, u, 32) != 0) break;
        if (mbedtls_sha256_finish_ret(&work, u) != 0) break;

        memcpy(acc, u, 32);

        // U_2 .. U_iters using cloned midstates (1 block inner + 1 block outer per iteration)
        bool iter_err = false;
        for (uint32_t i = 1; i < iters; ++i) {
            mbedtls_sha256_clone(&work, &ipad_mid);
            if (mbedtls_sha256_update_ret(&work, u, 32) != 0 ||
                mbedtls_sha256_finish_ret(&work, u) != 0) {
                iter_err = true;
                break;
            }

            mbedtls_sha256_clone(&work, &opad_mid);
            if (mbedtls_sha256_update_ret(&work, u, 32) != 0 ||
                mbedtls_sha256_finish_ret(&work, u) != 0) {
                iter_err = true;
                break;
            }

            // 32-bit word XOR accumulation
            uint32_t* acc32 = reinterpret_cast<uint32_t*>(acc);
            const uint32_t* u32 = reinterpret_cast<const uint32_t*>(u);
            acc32[0] ^= u32[0];
            acc32[1] ^= u32[1];
            acc32[2] ^= u32[2];
            acc32[3] ^= u32[3];
            acc32[4] ^= u32[4];
            acc32[5] ^= u32[5];
            acc32[6] ^= u32[6];
            acc32[7] ^= u32[7];

            if ((i & 1023U) == 0) {
                StatusLed::tick();
                yield();
            }
        }
        if (iter_err) break;

        memcpy(out_kek, acc, KEY_LEN);
        ok = true;
    } while (false);

    zeroize(ipad, sizeof(ipad));
    zeroize(opad, sizeof(opad));
    zeroize(u, sizeof(u));
    zeroize(acc, sizeof(acc));
    mbedtls_sha256_free(&work);
    mbedtls_sha256_free(&ipad_mid);
    mbedtls_sha256_free(&opad_mid);
    return ok;
}

bool aes_gcm_encrypt(
    const uint8_t key[KEY_LEN],
    const uint8_t nonce[NONCE_LEN],
    const uint8_t* aad, size_t aad_len,
    const uint8_t* plaintext, size_t len,
    uint8_t* ciphertext,
    uint8_t out_tag[TAG_LEN]
) {
    AesGcmSession s;
    if (!s.set_key(key)) return false;
    return s.encrypt(nonce, aad, aad_len, plaintext, len, ciphertext, out_tag);
}

bool aes_gcm_decrypt(
    const uint8_t key[KEY_LEN],
    const uint8_t nonce[NONCE_LEN],
    const uint8_t* aad, size_t aad_len,
    const uint8_t* ciphertext, size_t len,
    const uint8_t tag[TAG_LEN],
    uint8_t* plaintext
) {
    AesGcmSession s;
    if (!s.set_key(key)) return false;
    return s.decrypt(nonce, aad, aad_len, ciphertext, len, tag, plaintext);
}

void serialize_header(const VaultHeader& h, uint8_t out[VAULT_HEADER_SIZE]) {
    size_t o = 0;
    memcpy(out + o, h.magic, 8); o += 8;
    proto::write_u16_le(out + o, h.version); o += 2;
    proto::write_u16_le(out + o, h.flags); o += 2;
    proto::write_u32_le(out + o, h.kdf_iters); o += 4;
    memcpy(out + o, h.salt, SALT_LEN); o += SALT_LEN;
    memcpy(out + o, h.nonce, NONCE_LEN); o += NONCE_LEN;
    memcpy(out + o, h.wrapped_dek, KEY_LEN); o += KEY_LEN;
    memcpy(out + o, h.tag, TAG_LEN);
}

bool deserialize_header(const uint8_t in[VAULT_HEADER_SIZE], VaultHeader& out) {
    if (memcmp(in, VAULT_MAGIC, 8) != 0) {
        return false;
    }
    size_t o = 0;
    memcpy(out.magic, in + o, 8); o += 8;
    out.version = proto::read_u16_le(in + o); o += 2;
    out.flags = proto::read_u16_le(in + o); o += 2;
    out.kdf_iters = proto::read_u32_le(in + o); o += 4;
    memcpy(out.salt, in + o, SALT_LEN); o += SALT_LEN;
    memcpy(out.nonce, in + o, NONCE_LEN); o += NONCE_LEN;
    memcpy(out.wrapped_dek, in + o, KEY_LEN); o += KEY_LEN;
    memcpy(out.tag, in + o, TAG_LEN);
    return out.version == 1 && out.kdf_iters >= 1000 && out.kdf_iters <= 500000;
}

bool create_vault_header(
    const uint8_t* password, size_t pw_len,
    const uint8_t pepper[PEPPER_LEN],
    const uint8_t dek[KEY_LEN],
    VaultHeader& out_hdr
) {
    memcpy(out_hdr.magic, VAULT_MAGIC, 8);
    out_hdr.version = 1;
    out_hdr.flags = 0;
    out_hdr.kdf_iters = DEFAULT_KDF_ITERS;
    random_bytes(out_hdr.salt, SALT_LEN);
    random_bytes(out_hdr.nonce, NONCE_LEN);

    uint8_t kek[KEY_LEN];
    if (!derive_kek(password, pw_len, pepper, out_hdr.salt, out_hdr.kdf_iters, kek)) {
        zeroize(kek, KEY_LEN);
        return false;
    }

    // AAD = first 60 bytes of serialized header (magic..nonce)
    uint8_t raw[VAULT_HEADER_SIZE];
    serialize_header(out_hdr, raw);
    bool ok = aes_gcm_encrypt(
        kek, out_hdr.nonce,
        raw, 60,
        dek, KEY_LEN,
        out_hdr.wrapped_dek,
        out_hdr.tag
    );
    zeroize(kek, KEY_LEN);
    return ok;
}

bool unwrap_dek(
    const VaultHeader& hdr,
    const uint8_t* password, size_t pw_len,
    const uint8_t pepper[PEPPER_LEN],
    uint8_t out_dek[KEY_LEN]
) {
    uint8_t kek[KEY_LEN];
    if (!derive_kek(password, pw_len, pepper, hdr.salt, hdr.kdf_iters, kek)) {
        zeroize(kek, KEY_LEN);
        return false;
    }

    uint8_t raw[VAULT_HEADER_SIZE];
    serialize_header(hdr, raw);
    bool ok = aes_gcm_decrypt(
        kek, hdr.nonce,
        raw, 60,
        hdr.wrapped_dek, KEY_LEN,
        hdr.tag,
        out_dek
    );
    zeroize(kek, KEY_LEN);
    if (!ok) {
        zeroize(out_dek, KEY_LEN);
    }
    return ok;
}

} // namespace crypto
