#pragma once
#include "crypto.h"
#include "protocol.h"
#include <FS.h>
#include <freertos/FreeRTOS.h>
#include <freertos/queue.h>
#include <freertos/semphr.h>
#include <freertos/task.h>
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

struct StorageStatus {
    bool sd_present;
    uint64_t sd_total_bytes;
    uint64_t sd_used_bytes;
    proto::VaultState state;
    uint32_t failed_attempts;
    uint32_t file_count;
};

class VaultStorage {
public:
    VaultStorage();

    bool init_sd();
    void unmount_sd();
    StorageStatus get_status();
    bool is_unlocked() const { return state_ == proto::STATE_UNLOCKED; }
    bool is_io_active() const { return write_active_ || write_pending_ > 0 || ra_busy_; }
    void start_io_worker();

    proto::Status init_vault(const uint8_t* pw, size_t pw_len);
    proto::Status unlock(const uint8_t* pw, size_t pw_len);
    proto::Status lock();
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
    proto::Status write_chunk(uint32_t file_id, uint32_t chunk_idx,
                              const uint8_t* data, uint16_t len);
    proto::Status write_end(uint32_t file_id, uint32_t total_size);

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
    uint8_t dek_[crypto::KEY_LEN];
    crypto::AesGcmSession gcm_;
    uint32_t failed_attempts_;

    // Cached SD capacity to avoid full FAT32 table scans on every GET_STATUS
    bool usage_cached_;
    uint64_t sd_total_bytes_;
    uint64_t sd_used_bytes_;

    uint32_t next_id_;
    std::vector<VaultVolume> volumes_;
    std::vector<VaultEntry> index_;
    std::vector<uint8_t> index_cache_;
    bool index_cache_valid_;

    // Active streaming write state
    bool write_active_;
    uint32_t write_file_id_;
    std::string write_path_;
    uint32_t write_mode_;
    uint64_t write_mtime_;
    uint8_t write_base_nonce_[crypto::NONCE_LEN];
    uint32_t write_expected_chunk_;
    uint32_t write_total_bytes_;
    File write_file_;

    // Cached read handle for fast sequential chunk reads
    bool read_active_;
    uint32_t read_file_id_;
    uint8_t read_base_nonce_[crypto::NONCE_LEN];
    File read_file_;

    // Dual-core FreeRTOS async I/O pipeline (Core 0: AES-256-GCM + SD_MMC, Core 1: UART)
    struct WriteSlot {
        uint32_t file_id;
        uint32_t chunk_idx;
        uint16_t len;
        uint8_t data[proto::CHUNK_SIZE];
    };
    struct ReadAheadReq {
        uint32_t file_id;
        uint32_t chunk_idx;
        uint32_t total_size;
    };
    struct ReadAheadBuf {
        volatile bool valid;
        proto::Status status;
        uint32_t file_id;
        uint32_t chunk_idx;
        uint16_t data_len;
        uint32_t total_size;
        uint8_t is_last;
        uint8_t data[proto::CHUNK_SIZE];
    };

    crypto::AesGcmSession io_gcm_;
    TaskHandle_t io_task_;
    QueueHandle_t write_free_q_;
    QueueHandle_t write_work_q_;
    QueueHandle_t ra_req_q_;
    SemaphoreHandle_t io_done_sem_;
    portMUX_TYPE io_spinlock_;
    volatile int write_pending_;
    volatile proto::Status write_err_;
    volatile bool ra_busy_;
    WriteSlot write_slots_[2];
    ReadAheadBuf ra_;

    static void io_worker_trampoline(void* arg);
    void io_worker_loop();
    proto::Status encrypt_and_write_chunk(uint32_t file_id, uint32_t chunk_idx,
                                          const uint8_t* data, uint16_t len);
    proto::Status read_and_decrypt_chunk(uint32_t file_id, uint32_t chunk_idx,
                                         uint32_t total_size, uint8_t* out_data,
                                         uint16_t& out_data_len, uint8_t& out_is_last,
                                         crypto::AesGcmSession& gcm_sess);
    void drain_write_pipeline();
    void wait_ra_idle();
    void invalidate_read_ahead();
    void schedule_read_ahead(uint32_t file_id, uint32_t chunk_idx, uint32_t total_size);

    void clear_index_cache();
    void adjust_cached_usage(int64_t delta);
    static void backoff_sleep(uint32_t ms);

    void abort_active_write();
    void close_read_cache();
    bool read_vault_header(crypto::VaultHeader& out_hdr);
    bool write_vault_header(const crypto::VaultHeader& hdr);
    bool load_index();
    bool save_index();
    std::vector<uint8_t> serialize_index_plain() const;
    bool deserialize_index_plain(const uint8_t* buf, size_t len, bool& out_migrated);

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
