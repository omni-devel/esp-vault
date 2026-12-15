#include "crypto.h"
#include "protocol.h"
#include <Arduino.h>
#include <Preferences.h>
#include <esp_system.h>
#include <mbedtls/gcm.h>
#include <mbedtls/md.h>
#include <mbedtls/pkcs5.h>
#include <mbedtls/platform_util.h>
#include <string.h>

namespace crypto {

static const char* NVS_NS = "espvault";
static const char* NVS_KEY_PEPPER = "pepper";
static const char* NVS_KEY_FAILS = "fails";
static const uint8_t VAULT_MAGIC[8] = {'E','S','P','V','A','U','L','T'};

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
    mbedtls_platform_zeroize(buf, len);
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

bool derive_kek(
    const uint8_t* password, size_t pw_len,
    const uint8_t pepper[PEPPER_LEN],
    const uint8_t salt[SALT_LEN],
    uint32_t iters,
    uint8_t out_kek[KEY_LEN]
) {
    // Combine password || pepper
    size_t combined_len = pw_len + PEPPER_LEN;
    uint8_t* combined = static_cast<uint8_t*>(malloc(combined_len));
    if (!combined) return false;

    if (pw_len > 0) {
        memcpy(combined, password, pw_len);
    }
    memcpy(combined + pw_len, pepper, PEPPER_LEN);

    mbedtls_md_context_t md_ctx;
    mbedtls_md_init(&md_ctx);
    const mbedtls_md_info_t* md_info = mbedtls_md_info_from_type(MBEDTLS_MD_SHA256);
    int rc = mbedtls_md_setup(&md_ctx, md_info, 1);
    if (rc == 0) {
        rc = mbedtls_pkcs5_pbkdf2_hmac(
            &md_ctx,
            combined, combined_len,
            salt, SALT_LEN,
            iters,
            KEY_LEN, out_kek
        );
    }
    mbedtls_md_free(&md_ctx);
    zeroize(combined, combined_len);
    free(combined);
    return rc == 0;
}

bool aes_gcm_encrypt(
    const uint8_t key[KEY_LEN],
    const uint8_t nonce[NONCE_LEN],
    const uint8_t* aad, size_t aad_len,
    const uint8_t* plaintext, size_t len,
    uint8_t* ciphertext,
    uint8_t out_tag[TAG_LEN]
) {
    mbedtls_gcm_context ctx;
    mbedtls_gcm_init(&ctx);
    int rc = mbedtls_gcm_setkey(&ctx, MBEDTLS_CIPHER_ID_AES, key, 256);
    if (rc == 0) {
        rc = mbedtls_gcm_crypt_and_tag(
            &ctx, MBEDTLS_GCM_ENCRYPT,
            len, nonce, NONCE_LEN,
            aad, aad_len,
            plaintext, ciphertext,
            TAG_LEN, out_tag
        );
    }
    mbedtls_gcm_free(&ctx);
    return rc == 0;
}

bool aes_gcm_decrypt(
    const uint8_t key[KEY_LEN],
    const uint8_t nonce[NONCE_LEN],
    const uint8_t* aad, size_t aad_len,
    const uint8_t* ciphertext, size_t len,
    const uint8_t tag[TAG_LEN],
    uint8_t* plaintext
) {
    mbedtls_gcm_context ctx;
    mbedtls_gcm_init(&ctx);
    int rc = mbedtls_gcm_setkey(&ctx, MBEDTLS_CIPHER_ID_AES, key, 256);
    if (rc == 0) {
        rc = mbedtls_gcm_auth_decrypt(
            &ctx, len,
            nonce, NONCE_LEN,
            aad, aad_len,
            tag, TAG_LEN,
            ciphertext, plaintext
        );
    }
    mbedtls_gcm_free(&ctx);
    return rc == 0;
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
