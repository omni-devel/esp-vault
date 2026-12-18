#pragma once
#include <mbedtls/gcm.h>
#include <stdint.h>
#include <stddef.h>

namespace crypto {

constexpr size_t KEY_LEN = 32;
constexpr size_t SALT_LEN = 32;
constexpr size_t NONCE_LEN = 12;
constexpr size_t TAG_LEN = 16;
constexpr size_t PEPPER_LEN = 32;
constexpr uint32_t DEFAULT_KDF_ITERS = 60000;

// Persistent anti-bruteforce counter in ESP32 NVS (survives power-cycle / reset)
uint32_t load_failed_attempts();
void save_failed_attempts(uint32_t count);

constexpr size_t VAULT_HEADER_SIZE = 108;

struct VaultHeader {
    uint8_t  magic[8];       // "ESPVAULT"
    uint16_t version;        // 1
    uint16_t flags;          // 0
    uint32_t kdf_iters;
    uint8_t  salt[SALT_LEN];
    uint8_t  nonce[NONCE_LEN];
    uint8_t  wrapped_dek[KEY_LEN];
    uint8_t  tag[TAG_LEN];
};

// Reusable AES-256-GCM session context so key schedule & GHASH tables are built once per session
// rather than re-initialized on every 8 KB SD chunk transfer.
class AesGcmSession {
public:
    AesGcmSession();
    ~AesGcmSession();

    bool set_key(const uint8_t key[KEY_LEN]);
    void clear();
    bool is_ready() const { return ready_; }

    bool encrypt(
        const uint8_t nonce[NONCE_LEN],
        const uint8_t* aad, size_t aad_len,
        const uint8_t* plaintext, size_t len,
        uint8_t* ciphertext,
        uint8_t out_tag[TAG_LEN]
    );

    bool decrypt(
        const uint8_t nonce[NONCE_LEN],
        const uint8_t* aad, size_t aad_len,
        const uint8_t* ciphertext, size_t len,
        const uint8_t tag[TAG_LEN],
        uint8_t* plaintext
    );

    // Streaming GCM (all update calls except the last before finish must be multiples of 16)
    bool encrypt_stream_begin(const uint8_t nonce[NONCE_LEN], const uint8_t* aad, size_t aad_len);
    bool encrypt_stream_update(const uint8_t* plaintext, size_t len, uint8_t* ciphertext);
    bool encrypt_stream_finish(uint8_t out_tag[TAG_LEN]);

    bool decrypt_stream_begin(const uint8_t nonce[NONCE_LEN], const uint8_t* aad, size_t aad_len);
    bool decrypt_stream_update(const uint8_t* ciphertext, size_t len, uint8_t* plaintext);
    bool decrypt_stream_finish(const uint8_t expected_tag[TAG_LEN]);

private:
    mbedtls_gcm_context ctx_;
    bool ready_;
};

void random_bytes(uint8_t* out, size_t len);
void zeroize(void* buf, size_t len);

// Device pepper stored in ESP32 NVS (provides hardware 2FA binding to this specific ESP32).
bool load_or_create_pepper(uint8_t out_pepper[PEPPER_LEN]);
bool load_pepper(uint8_t out_pepper[PEPPER_LEN]);
bool regenerate_pepper(uint8_t out_pepper[PEPPER_LEN]);
void clear_pepper();

// Optimized PBKDF2-HMAC-SHA256(password || pepper, salt, iters) -> 32-byte KEK
// Precomputes HMAC ipad/opad SHA-256 midstates and yields periodically to prevent WDT resets.
bool derive_kek(
    const uint8_t* password, size_t pw_len,
    const uint8_t pepper[PEPPER_LEN],
    const uint8_t salt[SALT_LEN],
    uint32_t iters,
    uint8_t out_kek[KEY_LEN]
);

bool aes_gcm_encrypt(
    const uint8_t key[KEY_LEN],
    const uint8_t nonce[NONCE_LEN],
    const uint8_t* aad, size_t aad_len,
    const uint8_t* plaintext, size_t len,
    uint8_t* ciphertext,
    uint8_t out_tag[TAG_LEN]
);

bool aes_gcm_decrypt(
    const uint8_t key[KEY_LEN],
    const uint8_t nonce[NONCE_LEN],
    const uint8_t* aad, size_t aad_len,
    const uint8_t* ciphertext, size_t len,
    const uint8_t tag[TAG_LEN],
    uint8_t* plaintext
);

void serialize_header(const VaultHeader& h, uint8_t out[VAULT_HEADER_SIZE]);
bool deserialize_header(const uint8_t in[VAULT_HEADER_SIZE], VaultHeader& out);

// Wrap/unwrap DEK into VaultHeader
bool create_vault_header(
    const uint8_t* password, size_t pw_len,
    const uint8_t pepper[PEPPER_LEN],
    const uint8_t dek[KEY_LEN],
    VaultHeader& out_hdr
);

bool unwrap_dek(
    const VaultHeader& hdr,
    const uint8_t* password, size_t pw_len,
    const uint8_t pepper[PEPPER_LEN],
    uint8_t out_dek[KEY_LEN]
);

} // namespace crypto
