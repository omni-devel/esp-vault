#pragma once
#include "crypto.h"
#include "protocol.h"
#include <FS.h>
#include <deque>
#include <stdint.h>
#include <string>
#include <vector>

struct VaultVolume {
    std::string id;    // Unique random 16-char hex ID generated via hardware TRNG
    std::string label; // Human-readable label stored inside encrypted index
};

struct VaultEntry {
    uint32_t id;
    bool     is_dir;
    uint32_t mode;
    uint32_t size;
    uint64_t mtime;
    std::string path;  // "<vol_id>/<relative_path>"
};

enum LockReason : uint8_t {
    LOCK_REASON_BOOT      = 0,
    LOCK_REASON_HOST_CMD  = 1,
    LOCK_REASON_HW_BUTTON = 2,
    LOCK_REASON_SD_ERROR  = 3,
};

struct StorageStatus {
    bool sd_present;
    uint64_t sd_total_bytes;
    uint64_t sd_used_bytes;
    proto::VaultState state;
    uint32_t failed_attempts;
    uint32_t file_count;
    uint8_t lock_reason;
    uint8_t reset_reason;
};

class VaultStorage {
public:
    VaultStorage();

    bool init_sd();
    void unmount_sd();
    StorageStatus get_status();
    bool is_unlocked() const { return state_ == proto::STATE_UNLOCKED; }
    bool is_io_active() const;

    proto::Status init_vault(const uint8_t* pw, size_t pw_len);
    proto::Status unlock(const uint8_t* pw, size_t pw_len);
    proto::Status lock(LockReason reason = LOCK_REASON_HOST_CMD);
    proto::Status change_password(const uint8_t* old_pw, size_t old_len,
                                  const uint8_t* new_pw, size_t new_len);
    proto::Status format_sd(bool regen_pepper);

    // Index & file operations (require UNLOCKED)
    proto::Status serialize_index_slice(uint32_t offset, uint8_t* out_buf,
                                        uint16_t max_len, uint16_t& out_len,
                                        uint32_t& out_total, uint8_t& out_more);

    proto::Status read_chunk(uint32_t file_id, uint32_t chunk_idx,
                             uint8_t* out_data, uint16_t& out_data_len,
                             uint32_t& out_total_size, uint8_t& out_is_last);

    proto::Status write_begin(const std::string& path, uint32_t mode, uint64_t mtime,
                              uint32_t& out_file_id);
    // Split write into validation (ACK fast) and commit (encrypt + optional SD flush)
    // so the host can start transmitting the next frame while the ESP32 processes this one.
    proto::Status write_chunk_prepare(uint32_t file_id, uint32_t chunk_idx, uint16_t len,
                                      bool& needs_commit);
    proto::Status write_chunk_commit(uint32_t file_id, uint32_t chunk_idx,
                                     const uint8_t* data, uint16_t len);
    proto::Status write_end(uint32_t file_id, uint32_t total_size);
    proto::Status write_abort(uint32_t file_id);
    proto::Status rewrite_begin(uint32_t file_id, uint32_t new_size, uint32_t mode, uint64_t mtime);
    proto::Status rewrite_chunk(uint32_t file_id, uint32_t chunk_idx, const uint8_t* data, uint16_t len);
    proto::Status rewrite_patch(uint32_t file_id, uint32_t chunk_idx, uint16_t offset,
                                const uint8_t* data, uint16_t len, bool final_for_chunk);
    proto::Status rewrite_end(uint32_t file_id);
    // Bounded incremental rewrite steps so the device never blocks the UART for
    // more than a couple of chunks at a time (keeps reads/other files responsive
    // and prevents the host-link timeout / LED red during large rewrites).
    proto::Status rewrite_copy(uint32_t file_id, uint16_t max_chunks, uint32_t& out_next_chunk);
    proto::Status rewrite_end_step(uint32_t file_id, uint16_t max_chunks,
                                   bool& out_done, uint32_t& out_next_chunk);
    proto::Status rewrite_abort(uint32_t file_id);

    proto::Status mkdir_entry(const std::string& path, uint32_t mode, uint64_t mtime);
    proto::Status delete_entry(const std::string& path);
    proto::Status rename_entry(const std::string& old_path, const std::string& new_path);
    proto::Status setattr_entry(const std::string& path, uint32_t mode, uint64_t mtime);

    // Multi-volume management (stored inside encrypted /vault/index.enc)
    proto::Status create_volume(const std::string& label, std::string& out_id);
    proto::Status rename_volume(const std::string& vol_id, const std::string& new_label);
    proto::Status delete_volume(const std::string& vol_id);

private:
    bool sd_mounted_;
    proto::VaultState state_;
    LockReason last_lock_reason_;
    uint8_t dek_[crypto::KEY_LEN];
    crypto::AesGcmSession gcm_;
    uint32_t failed_attempts_;

    // Cached SD capacity to avoid full FAT32 table scans on every GET_STATUS
    bool usage_cached_;
    uint64_t sd_total_bytes_;
    uint64_t sd_used_bytes_;

    uint32_t next_id_;
    std::vector<VaultVolume> volumes_;
    // deque avoids large contiguous vector reallocations (which failed with bad_alloc
    // on the ESP32 once the encrypted index reached ~330 entries).
    std::deque<VaultEntry> index_;

    // Multiple simultaneous streaming writes (one slot per open file) so a host
    // keeping one file open (e.g. a VM disk or log) never blocks writes to another.
    static constexpr uint8_t MAX_WRITE_SLOTS = 8;
    struct WriteSlot {
        bool active = false;
        uint32_t file_id = 0;
        std::string path;
        uint32_t mode = 0600;
        uint64_t mtime = 0;
        uint8_t base_nonce[crypto::NONCE_LEN] = {};
        uint32_t expected_chunk = 0;
        uint32_t total_bytes = 0;
        File file;
    };
    WriteSlot write_slots_[MAX_WRITE_SLOTS];
    int write_buf_slot_;
    uint16_t write_buf_chunks_;
    size_t write_buf_disk_len_;

    // Device-side full-file rekey/rewrite with host patch chunks (preserves EVF1 format,
    // avoids sending unchanged chunks over UART for random writes).
    bool rewrite_active_;
    uint32_t rewrite_file_id_;
    uint32_t rewrite_old_size_;
    uint32_t rewrite_new_size_;
    uint32_t rewrite_next_chunk_;
    int32_t rewrite_pending_chunk_;
    uint32_t rewrite_old_chunks_;
    uint32_t rewrite_new_chunks_;
    uint8_t* rewrite_batch_buf_;
    size_t rewrite_batch_len_;
    uint8_t rewrite_batch_chunks_;
    uint8_t rewrite_batch_capacity_;
    uint32_t rewrite_mode_;
    uint64_t rewrite_mtime_;
    std::string rewrite_path_;
    uint8_t rewrite_base_nonce_[crypto::NONCE_LEN];
    uint8_t rewrite_old_base_nonce_[crypto::NONCE_LEN];
    File rewrite_old_file_;
    File rewrite_new_file_;

    // Cached read handle for fast sequential chunk reads
    bool read_active_;
    uint32_t read_file_id_;
    uint8_t read_base_nonce_[crypto::NONCE_LEN];
    File read_file_;

    proto::Status append_chunk_to_buffer(int slot, uint32_t file_id, uint32_t chunk_idx,
                                         const uint8_t* data, uint16_t len);
    proto::Status flush_write_buffer();
    proto::Status read_and_decrypt_chunk(uint32_t file_id, uint32_t chunk_idx,
                                         uint32_t total_size, uint8_t* out_data,
                                         uint16_t& out_data_len, uint8_t& out_is_last);

    void adjust_cached_usage(int64_t delta);
    static void backoff_sleep(uint32_t ms);

    int find_write_slot(uint32_t file_id) const;
    int alloc_write_slot() const;
    void clear_write_slot_state(int slot);
    void abort_write_slot(int slot);
    void abort_all_writes();
    void abort_rewrite();
    bool rewrite_write_chunk_plain(uint32_t chunk_idx, const uint8_t* plain, uint16_t len);
    bool rewrite_flush_batch();
    bool rewrite_load_old_chunk_plain(uint32_t chunk_idx);
    bool rewrite_finalize_pending();
    bool rewrite_copy_old_chunk(uint32_t chunk_idx);
    proto::Status rewrite_finalize();
    void close_read_cache();
    bool read_vault_header(crypto::VaultHeader& out_hdr);
    bool write_vault_header(const crypto::VaultHeader& hdr);
    bool load_index();
    bool save_index();

    int find_volume_by_id(const std::string& id) const;
    static std::string generate_volume_id();
    int find_entry_by_path(const std::string& path) const;
    int find_entry_by_id(uint32_t id) const;
    static uint64_t estimate_encrypted_size(uint32_t plain_size);
    static std::string data_file_path(uint32_t id, bool tmp = false);
    static void make_chunk_nonce(const uint8_t base[crypto::NONCE_LEN],
                                 uint32_t chunk_idx,
                                 uint8_t out[crypto::NONCE_LEN]);
    static void make_chunk_aad(uint32_t file_id, uint32_t chunk_idx, uint8_t out[8]);
    static bool wipe_dir_recursive(const char* dir_path, bool remove_self);
};
