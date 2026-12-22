#include "storage.h"
#include "board_log.h"
#include "led.h"
#include "display.h"
#include <Arduino.h>
#include <SD_MMC.h>
#include <esp_heap_caps.h>
#include <esp_system.h>
#include <ff.h>
#include <string.h>

static const char* PATH_HEADER     = "/vault.hdr";
static const char* PATH_HEADER_TMP = "/vault.hdr.tmp";
static const char* PATH_VAULT_DIR  = "/vault";
static const char* PATH_DATA_DIR   = "/vault/d";
static const char* PATH_INDEX      = "/vault/index.enc";
static const char* PATH_INDEX_TMP  = "/vault/index.enc.tmp";

static const uint8_t INDEX_MAGIC_V1[4] = {'E','V','I','1'};
static const uint8_t INDEX_MAGIC_V2[4] = {'E','V','I','2'};
static const uint8_t FILE_MAGIC[4]     = {'E','V','F','1'};

// 4-byte aligned for direct ESP32 SDMMC DMA transfers where sector alignment permits.
alignas(4) static uint8_t read_io_buf[2 + proto::CHUNK_SIZE + crypto::TAG_LEN];
alignas(4) static uint8_t write_batch_buf[proto::WRITE_BATCH_CHUNKS * (2 + proto::CHUNK_SIZE + crypto::TAG_LEN)];
alignas(4) static uint8_t rewrite_plain_buf[proto::CHUNK_SIZE];

static bool is_valid_vault_path(const std::string& p) {
    if (p.empty() || p.size() > 240) return false;
    if (p.front() == '/' || p.back() == '/') return false;
    size_t start = 0;
    while (start <= p.size()) {
        size_t slash = p.find('/', start);
        size_t end = (slash == std::string::npos) ? p.size() : slash;
        size_t seg_len = end - start;
        if (seg_len == 0) return false; // empty segment ("//")
        if (seg_len == 1 && p[start] == '.') return false;
        if (seg_len == 2 && p[start] == '.' && p[start + 1] == '.') return false;
        for (size_t i = start; i < end; ++i) {
            unsigned char c = static_cast<unsigned char>(p[i]);
            if (c < 0x20 || c == '\\') return false;
        }
        if (slash == std::string::npos) break;
        start = slash + 1;
    }
    return true;
}

VaultStorage::VaultStorage()
    : sd_mounted_(false),
      state_(proto::STATE_NO_SD),
      last_lock_reason_(LOCK_REASON_BOOT),
      failed_attempts_(0),
      usage_cached_(false),
      sd_total_bytes_(0),
      sd_used_bytes_(0),
      next_id_(1),
      write_buf_slot_(-1),
      write_buf_chunks_(0),
      write_buf_disk_len_(0),
      last_err_write_pos_(0),
      rewrite_active_(false),
      rewrite_file_id_(0),
      rewrite_old_size_(0),
      rewrite_new_size_(0),
      rewrite_next_chunk_(0),
      rewrite_pending_chunk_(-1),
      rewrite_old_chunks_(0),
      rewrite_new_chunks_(0),
      rewrite_batch_buf_(nullptr),
      rewrite_batch_len_(0),
      rewrite_batch_chunks_(0),
      rewrite_batch_capacity_(0),
      rewrite_mode_(0600),
      rewrite_mtime_(0),
      read_active_(false),
      read_file_id_(0) {
    memset(last_err_write_fids_, 0, sizeof(last_err_write_fids_));
    crypto::zeroize(dek_, sizeof(dek_));
    crypto::zeroize(read_base_nonce_, sizeof(read_base_nonce_));
    crypto::zeroize(rewrite_base_nonce_, sizeof(rewrite_base_nonce_));
    crypto::zeroize(rewrite_old_base_nonce_, sizeof(rewrite_old_base_nonce_));
}

bool VaultStorage::is_io_active() const {
    if (rewrite_active_) return true;
    for (uint8_t i = 0; i < MAX_WRITE_SLOTS; ++i) {
        if (write_slots_[i].active) return true;
    }
    return false;
}

int VaultStorage::find_write_slot(uint32_t file_id) const {
    for (uint8_t i = 0; i < MAX_WRITE_SLOTS; ++i) {
        if (write_slots_[i].active && write_slots_[i].file_id == file_id) return static_cast<int>(i);
    }
    return -1;
}

int VaultStorage::alloc_write_slot() const {
    for (uint8_t i = 0; i < MAX_WRITE_SLOTS; ++i) {
        if (!write_slots_[i].active) return static_cast<int>(i);
    }
    return -1;
}

void VaultStorage::clear_write_slot_state(int slot) {
    if (slot < 0 || slot >= MAX_WRITE_SLOTS) return;
    WriteSlot& s = write_slots_[slot];
    s.active = false;
    s.file_id = 0;
    s.path.clear();
    s.mode = 0600;
    s.mtime = 0;
    s.expected_chunk = 0;
    s.total_bytes = 0;
    crypto::zeroize(s.base_nonce, sizeof(s.base_nonce));
    if (write_buf_slot_ == slot) {
        write_buf_slot_ = -1;
        write_buf_chunks_ = 0;
        write_buf_disk_len_ = 0;
        crypto::zeroize(write_batch_buf, sizeof(write_batch_buf));
    }
}

void VaultStorage::abort_write_slot(int slot) {
    if (slot < 0 || slot >= MAX_WRITE_SLOTS) return;
    WriteSlot& s = write_slots_[slot];
    if (s.active) {
        s.file.close();
        std::string tmp = data_file_path(s.file_id, true);
        SD_MMC.remove(tmp.c_str());
    }
    clear_write_slot_state(slot);
}

void VaultStorage::record_err_write_fid(uint32_t fid) {
    if (fid == 0) return;
    for (uint8_t i = 0; i < MAX_WRITE_SLOTS; ++i) {
        if (last_err_write_fids_[i] == fid) return;
    }
    last_err_write_fids_[last_err_write_pos_] = fid;
    last_err_write_pos_ = static_cast<uint8_t>((last_err_write_pos_ + 1) % MAX_WRITE_SLOTS);
}

void VaultStorage::clear_err_write_fid(uint32_t fid) {
    if (fid == 0) return;
    for (uint8_t i = 0; i < MAX_WRITE_SLOTS; ++i) {
        if (last_err_write_fids_[i] == fid) last_err_write_fids_[i] = 0;
    }
}

bool VaultStorage::was_err_write_fid(uint32_t fid) const {
    if (fid == 0) return false;
    for (uint8_t i = 0; i < MAX_WRITE_SLOTS; ++i) {
        if (last_err_write_fids_[i] == fid) return true;
    }
    return false;
}

void VaultStorage::abort_all_writes() {
    for (uint8_t i = 0; i < MAX_WRITE_SLOTS; ++i) {
        abort_write_slot(static_cast<int>(i));
    }
    write_buf_slot_ = -1;
    write_buf_chunks_ = 0;
    write_buf_disk_len_ = 0;
    memset(last_err_write_fids_, 0, sizeof(last_err_write_fids_));
    last_err_write_pos_ = 0;
    crypto::zeroize(write_batch_buf, sizeof(write_batch_buf));
}

void VaultStorage::abort_rewrite() {
    if (!rewrite_active_) return;
    rewrite_old_file_.close();
    rewrite_new_file_.close();
    std::string tmp = data_file_path(rewrite_file_id_, true);
    SD_MMC.remove(tmp.c_str());
    rewrite_active_ = false;
    rewrite_file_id_ = 0;
    rewrite_old_size_ = 0;
    rewrite_new_size_ = 0;
    rewrite_next_chunk_ = 0;
    rewrite_pending_chunk_ = -1;
    rewrite_old_chunks_ = 0;
    rewrite_new_chunks_ = 0;
    if (rewrite_batch_buf_) {
        if (write_buf_chunks_ == 0) {
            crypto::zeroize(write_batch_buf, sizeof(write_batch_buf));
        }
        rewrite_batch_buf_ = nullptr;
    }
    rewrite_batch_len_ = 0;
    rewrite_batch_chunks_ = 0;
    rewrite_batch_capacity_ = 0;
    crypto::zeroize(rewrite_base_nonce_, sizeof(rewrite_base_nonce_));
    crypto::zeroize(rewrite_old_base_nonce_, sizeof(rewrite_old_base_nonce_));
    crypto::zeroize(rewrite_plain_buf, sizeof(rewrite_plain_buf));
}

void VaultStorage::adjust_cached_usage(int64_t delta) {
    if (!usage_cached_) return;
    if (delta >= 0) {
        sd_used_bytes_ = min<uint64_t>(sd_total_bytes_, sd_used_bytes_ + static_cast<uint64_t>(delta));
    } else {
        uint64_t sub = static_cast<uint64_t>(-delta);
        sd_used_bytes_ = (sd_used_bytes_ > sub) ? (sd_used_bytes_ - sub) : 0;
    }
}

uint64_t VaultStorage::estimate_encrypted_size(uint32_t plain_size) {
    if (plain_size == 0) return 16;
    uint64_t chunks = (static_cast<uint64_t>(plain_size) + proto::CHUNK_SIZE - 1) / proto::CHUNK_SIZE;
    return 16 + static_cast<uint64_t>(plain_size) + chunks * (2 + crypto::TAG_LEN);
}

void VaultStorage::backoff_sleep(uint32_t ms) {
    uint32_t start = millis();
    while (millis() - start < ms) {
        StatusLed::tick();
        delay(10);
    }
}

bool VaultStorage::init_sd() {
    SdActivityLed led(25);
    usage_cached_ = false;
    sd_total_bytes_ = 0;
    sd_used_bytes_ = 0;

    // Ensure GPIO 13 (SD DAT3/CS) is released HIGH before SD_MMC.begin() so the microSD
    // card enters SD mode instead of SPI mode!
    Ws2812Strip::suspend_for_sd_init();
    Display::before_sd_init();
    delay(10);

    // 1-bit SDMMC mode frees GPIO 4 (white flash LED) and GPIO 13 after card init.
    // Use rock-solid 20 MHz default clock (~2.5 MB/s, 27x faster than 921600 baud UART)
    // to eliminate 40 MHz signal-integrity glitches and peak power droops on ESP32-CAM.
    // VFS max_files must cover 8 write slots + read cache + 2 rewrite files +
    // index/log files; 8 was too low and caused ERR_IO when a VM kept several files
    // open. Each slot costs ~4 KB of heap (per-file sector cache), so cap at 14 to
    // leave enough RAM for the unlocked index and rewrite buffers.
    static constexpr uint8_t SD_MAX_OPEN_FILES = 13;
    bool mounted = SD_MMC.begin("/sdcard", true, false, SDMMC_FREQ_DEFAULT, SD_MAX_OPEN_FILES);
    if (!mounted) {
        SD_MMC.end();
        delay(40);
        mounted = SD_MMC.begin("/sdcard", true, false, SDMMC_FREQ_DEFAULT, SD_MAX_OPEN_FILES);
    }
    if (!mounted || SD_MMC.cardType() == CARD_NONE) {
        SD_MMC.end();
        sd_mounted_ = false;
        BoardLog::set_sd_ready(false);
        BoardLog::log("SD", "microSD card not detected");
        state_ = proto::STATE_NO_SD;
        StatusLed::set_vault_state(VaultLedState::NoSd);
        Ws2812Strip::resume_after_sd_init();
        Display::after_sd_init();
        return false;
    }

    sd_mounted_ = true;
    BoardLog::set_sd_ready(true);
    failed_attempts_ = crypto::load_failed_attempts();

    crypto::VaultHeader hdr;
    if (SD_MMC.exists(PATH_HEADER) && read_vault_header(hdr)) {
        state_ = proto::STATE_LOCKED;
        StatusLed::set_vault_state(VaultLedState::Locked);
    } else {
        state_ = proto::STATE_UNINITIALIZED;
        StatusLed::set_vault_state(VaultLedState::Uninitialized);
    }

    // Now that the SD card is locked into 1-bit SD mode, GPIO 13 (DAT3) is unused by SD_MMC
    Ws2812Strip::resume_after_sd_init();
    Display::after_sd_init();
    return true;
}

void VaultStorage::unmount_sd() {
    lock();
    BoardLog::set_sd_ready(false);
    if (sd_mounted_) {
        SD_MMC.end();
        sd_mounted_ = false;
    }
}

StorageStatus VaultStorage::get_status() {
    StorageStatus st{};
    if (!sd_mounted_) {
        init_sd();
    }
    st.sd_present = sd_mounted_;
    if (sd_mounted_) {
        if (!usage_cached_) {
            SdActivityLed led(15);
            sd_total_bytes_ = SD_MMC.totalBytes();
            sd_used_bytes_ = SD_MMC.usedBytes();
            usage_cached_ = true;
        }
        st.sd_total_bytes = sd_total_bytes_;
        st.sd_used_bytes = sd_used_bytes_;
    }
    st.state = state_;
    st.failed_attempts = failed_attempts_;
    st.file_count = (state_ == proto::STATE_UNLOCKED) ? static_cast<uint32_t>(index_.size()) : 0;
    st.lock_reason = static_cast<uint8_t>(last_lock_reason_);
    st.reset_reason = static_cast<uint8_t>(esp_reset_reason());
    return st;
}

void VaultStorage::close_read_cache() {
    if (read_active_) {
        read_file_.close();
        read_active_ = false;
        read_file_id_ = 0;
        crypto::zeroize(read_base_nonce_, sizeof(read_base_nonce_));
    }
}

bool VaultStorage::read_vault_header(crypto::VaultHeader& out_hdr) {
    SdActivityLed led;
    File f = SD_MMC.open(PATH_HEADER, FILE_READ);
    if (!f) return false;
    uint8_t raw[crypto::VAULT_HEADER_SIZE];
    size_t n = f.read(raw, sizeof(raw));
    f.close();
    if (n != sizeof(raw)) return false;
    return crypto::deserialize_header(raw, out_hdr);
}

bool VaultStorage::write_vault_header(const crypto::VaultHeader& hdr) {
    SdActivityLed led;
    uint8_t raw[crypto::VAULT_HEADER_SIZE];
    crypto::serialize_header(hdr, raw);

    File f = SD_MMC.open(PATH_HEADER_TMP, FILE_WRITE);
    if (!f) return false;
    size_t n = f.write(raw, sizeof(raw));
    f.flush();
    f.close();
    if (n != sizeof(raw)) {
        SD_MMC.remove(PATH_HEADER_TMP);
        return false;
    }
    if (SD_MMC.exists(PATH_HEADER)) {
        SD_MMC.remove(PATH_HEADER);
    }
    return SD_MMC.rename(PATH_HEADER_TMP, PATH_HEADER);
}

std::string VaultStorage::generate_volume_id() {
    uint8_t raw[8];
    crypto::random_bytes(raw, sizeof(raw));
    static const char hex[] = "0123456789abcdef";
    char out[17];
    for (int i = 0; i < 8; ++i) {
        out[i * 2]     = hex[(raw[i] >> 4) & 0x0F];
        out[i * 2 + 1] = hex[raw[i] & 0x0F];
    }
    out[16] = '\0';
    return std::string(out, 16);
}

int VaultStorage::find_volume_by_id(const std::string& vol_id) const {
    for (size_t i = 0; i < volumes_.size(); ++i) {
        if (volumes_[i].id == vol_id) {
            return static_cast<int>(i);
        }
    }
    return -1;
}

namespace {

constexpr size_t INDEX_STREAM_CHUNK = 256;

// Writes index bytes directly into the requested [start, end) window of the caller's buffer.
struct IndexSliceSink {
    uint8_t* buf;
    uint32_t start;
    uint32_t end;
    uint32_t pos;

    void write(const uint8_t* data, size_t len) {
        if (len == 0) return;
        uint32_t seg_start = pos;
        uint32_t seg_end = pos + static_cast<uint32_t>(len);
        pos = seg_end;
        if (seg_end <= start || seg_start >= end) return;
        uint32_t from = (start > seg_start) ? (start - seg_start) : 0;
        uint32_t to = (end < seg_end) ? (end - seg_start) : static_cast<uint32_t>(len);
        if (to > from) {
            memcpy(buf + (seg_start + from - start), data + from, to - from);
        }
    }
    void write_u8(uint8_t v) { write(&v, 1); }
    void write_u16(uint16_t v) { uint8_t b[2]; proto::write_u16_le(b, v); write(b, 2); }
    void write_u32(uint32_t v) { uint8_t b[4]; proto::write_u32_le(b, v); write(b, 4); }
    void write_u64(uint64_t v) { uint8_t b[8]; proto::write_u64_le(b, v); write(b, 8); }
};

// EVI2: magic(4) + next_id(4) + vol_count(4) + volumes[] + entry_count(4) + entries[]
template <typename Sink, typename Entries>
void emit_index_plain(const std::vector<VaultVolume>& volumes,
                      const Entries& entries,
                      uint32_t next_id,
                      Sink& sink) {
    static const uint8_t magic[4] = {'E','V','I','2'};
    sink.write(magic, 4);
    sink.write_u32(next_id);
    sink.write_u32(static_cast<uint32_t>(volumes.size()));
    for (const auto& v : volumes) {
        uint16_t ilen = static_cast<uint16_t>(v.id.size());
        sink.write_u16(ilen);
        sink.write(reinterpret_cast<const uint8_t*>(v.id.data()), ilen);
        uint16_t llen = static_cast<uint16_t>(v.label.size());
        sink.write_u16(llen);
        sink.write(reinterpret_cast<const uint8_t*>(v.label.data()), llen);
    }
    sink.write_u32(static_cast<uint32_t>(entries.size()));
    for (const auto& e : entries) {
        sink.write_u32(e.id);
        sink.write_u8(e.is_dir ? 1 : 0);
        sink.write_u32(e.mode);
        sink.write_u32(e.size);
        sink.write_u64(e.mtime);
        uint16_t plen = static_cast<uint16_t>(e.path.size());
        sink.write_u16(plen);
        sink.write(reinterpret_cast<const uint8_t*>(e.path.data()), plen);
    }
}

template <typename Entries>
uint64_t index_plain_size(const std::vector<VaultVolume>& volumes,
                          const Entries& entries) {
    uint64_t n = 4 + 4 + 4 + 4;
    for (const auto& v : volumes) {
        n += 2 + v.id.size() + 2 + v.label.size();
    }
    for (const auto& e : entries) {
        n += 4 + 1 + 4 + 4 + 8 + 2 + e.path.size();
    }
    return n;
}

// Streams encrypted index plaintext into a file using fixed-size buffers (no heap allocation).
struct IndexEncryptSink {
    File* f;
    crypto::AesGcmSession* gcm;
    uint8_t plain_buf[INDEX_STREAM_CHUNK];
    uint8_t cipher_buf[INDEX_STREAM_CHUNK];
    size_t used = 0;
    bool ok = true;

    void flush_full_block() {
        if (!ok || used == 0) return;
        if (!gcm->encrypt_stream_update(plain_buf, used, cipher_buf)) {
            ok = false;
            return;
        }
        if (f->write(cipher_buf, used) != used) {
            ok = false;
            return;
        }
        crypto::zeroize(plain_buf, used);
        crypto::zeroize(cipher_buf, used);
        used = 0;
    }

    void write(const uint8_t* data, size_t len) {
        if (!ok) return;
        while (len > 0) {
            size_t space = sizeof(plain_buf) - used;
            size_t take = (len < space) ? len : space;
            memcpy(plain_buf + used, data, take);
            used += take;
            data += take;
            len -= take;
            if (used == sizeof(plain_buf)) {
                flush_full_block();
                if (!ok) return;
            }
        }
    }
    void write_u8(uint8_t v) { write(&v, 1); }
    void write_u16(uint16_t v) { uint8_t b[2]; proto::write_u16_le(b, v); write(b, 2); }
    void write_u32(uint32_t v) { uint8_t b[4]; proto::write_u32_le(b, v); write(b, 4); }
    void write_u64(uint64_t v) { uint8_t b[8]; proto::write_u64_le(b, v); write(b, 8); }

    bool finish(uint8_t out_tag[crypto::TAG_LEN]) {
        if (!ok) {
            wipe();
            return false;
        }
        if (used > 0) {
            if (!gcm->encrypt_stream_update(plain_buf, used, cipher_buf)) {
                ok = false;
                wipe();
                return false;
            }
            if (f->write(cipher_buf, used) != used) {
                ok = false;
                wipe();
                return false;
            }
            crypto::zeroize(plain_buf, used);
            crypto::zeroize(cipher_buf, used);
            used = 0;
        }
        if (!gcm->encrypt_stream_finish(out_tag)) {
            ok = false;
            wipe();
            return false;
        }
        wipe();
        return true;
    }

    void wipe() {
        crypto::zeroize(plain_buf, sizeof(plain_buf));
        crypto::zeroize(cipher_buf, sizeof(cipher_buf));
        used = 0;
    }
};

// Incrementally decrypts and reads index bytes from SD without holding the whole index in RAM.
struct IndexDecryptReader {
    File* f;
    crypto::AesGcmSession* gcm;
    size_t ct_remaining;
    uint8_t ct_buf[INDEX_STREAM_CHUNK];
    uint8_t pt_buf[INDEX_STREAM_CHUNK];
    size_t pos = 0;
    size_t len = 0;
    bool ok = true;

    bool fill() {
        if (!ok) return false;
        if (pos < len) return true;
        if (ct_remaining == 0) {
            ok = false;
            return false;
        }
        size_t want = (ct_remaining < sizeof(ct_buf)) ? ct_remaining : sizeof(ct_buf);
        if (f->read(ct_buf, want) != want) {
            ok = false;
            return false;
        }
        ct_remaining -= want;
        if (!gcm->decrypt_stream_update(ct_buf, want, pt_buf)) {
            ok = false;
            return false;
        }
        pos = 0;
        len = want;
        return true;
    }

    bool read_bytes(uint8_t* out, size_t n) {
        while (n > 0) {
            if (pos >= len) {
                if (!fill()) return false;
            }
            size_t take = (n < (len - pos)) ? n : (len - pos);
            memcpy(out, pt_buf + pos, take);
            pos += take;
            out += take;
            n -= take;
        }
        return true;
    }
    bool read_u8(uint8_t& v) { return read_bytes(&v, 1); }
    bool read_u16(uint16_t& v) {
        uint8_t b[2];
        if (!read_bytes(b, 2)) return false;
        v = proto::read_u16_le(b);
        return true;
    }
    bool read_u32(uint32_t& v) {
        uint8_t b[4];
        if (!read_bytes(b, 4)) return false;
        v = proto::read_u32_le(b);
        return true;
    }
    bool read_u64(uint64_t& v) {
        uint8_t b[8];
        if (!read_bytes(b, 8)) return false;
        v = proto::read_u64_le(b);
        return true;
    }
    bool read_string(std::string& out, uint16_t n) {
        if (n > 1024) return false;
        out.resize(n);
        if (n == 0) return true;
        return read_bytes(reinterpret_cast<uint8_t*>(&out[0]), n);
    }
    bool read_compact_path(CompactPath& out, uint16_t n) {
        if (n > 1024) return false;
        if (!out.resize_uninit(n)) return false;
        if (n == 0) return true;
        return read_bytes(reinterpret_cast<uint8_t*>(out.mutable_data()), n);
    }
    bool drain_remaining() {
        if (!ok) return false;
        pos = len;
        while (ct_remaining > 0) {
            size_t want = (ct_remaining < sizeof(ct_buf)) ? ct_remaining : sizeof(ct_buf);
            if (f->read(ct_buf, want) != want) {
                ok = false;
                return false;
            }
            ct_remaining -= want;
            if (!gcm->decrypt_stream_update(ct_buf, want, pt_buf)) {
                ok = false;
                return false;
            }
        }
        return ok;
    }
    void wipe() {
        crypto::zeroize(ct_buf, sizeof(ct_buf));
        crypto::zeroize(pt_buf, sizeof(pt_buf));
    }
};

bool parse_index_stream(IndexDecryptReader& r,
                        std::vector<VaultVolume>& parsed_vols,
                        std::deque<VaultEntry>& parsed,
                        uint32_t& out_next_id,
                        bool& out_is_v1) {
    out_is_v1 = false;
    uint8_t magic[4];
    if (!r.read_bytes(magic, 4)) return false;

    bool is_v2 = (memcmp(magic, INDEX_MAGIC_V2, 4) == 0);
    bool is_v1 = (memcmp(magic, INDEX_MAGIC_V1, 4) == 0);
    if (!is_v2 && !is_v1) return false;
    out_is_v1 = is_v1;

    uint32_t nid = 0;
    if (!r.read_u32(nid)) return false;

    if (is_v2) {
        uint32_t vcnt = 0;
        if (!r.read_u32(vcnt) || vcnt > 256) return false;
        for (uint32_t i = 0; i < vcnt; ++i) {
            uint16_t ilen = 0;
            if (!r.read_u16(ilen)) return false;
            VaultVolume v;
            if (!r.read_string(v.id, ilen)) return false;
            uint16_t llen = 0;
            if (!r.read_u16(llen)) return false;
            if (!r.read_string(v.label, llen)) return false;
            parsed_vols.push_back(std::move(v));
        }
    }

    uint32_t cnt = 0;
    if (!r.read_u32(cnt) || cnt > 65535) return false;

    for (uint32_t i = 0; i < cnt; ++i) {
        VaultEntry e;
        uint8_t is_dir = 0;
        uint32_t raw_mode = 0;
        uint16_t plen = 0;
        if (!r.read_u32(e.id) || !r.read_u8(is_dir) ||
            !r.read_u32(raw_mode) || !r.read_u32(e.size) || !r.read_u64(e.mtime) ||
            !r.read_u16(plen)) {
            return false;
        }
        e.is_dir = (is_dir != 0);
        e.mode = static_cast<uint16_t>(raw_mode & 0xFFFFu);
        if (!r.read_compact_path(e.path, plen)) return false;
        parsed.push_back(std::move(e));
    }

    out_next_id = (nid == 0) ? 1 : nid;
    return true;
}

} // namespace

bool VaultStorage::save_index() {
    SdActivityLed led;

    uint8_t nonce[crypto::NONCE_LEN];
    uint8_t tag[crypto::TAG_LEN];
    crypto::random_bytes(nonce, sizeof(nonce));

    static const uint8_t aad[] = {'I','N','D','E','X','1'};
    if (!gcm_.encrypt_stream_begin(nonce, aad, sizeof(aad))) {
        return false;
    }

    File f = SD_MMC.open(PATH_INDEX_TMP, FILE_WRITE);
    if (!f) {
        BoardLog::log("INDEX", "open tmp err");
        return false;
    }
    if (f.write(nonce, sizeof(nonce)) != sizeof(nonce)) {
        f.close();
        SD_MMC.remove(PATH_INDEX_TMP);
        BoardLog::log("INDEX", "SD full or nonce write err");
        return false;
    }

    IndexEncryptSink sink;
    sink.f = &f;
    sink.gcm = &gcm_;
    emit_index_plain(volumes_, index_, next_id_, sink);

    if (!sink.finish(tag)) {
        sink.wipe();
        f.close();
        SD_MMC.remove(PATH_INDEX_TMP);
        BoardLog::log("INDEX", "SD full or index write err");
        return false;
    }
    sink.wipe();

    if (f.write(tag, sizeof(tag)) != sizeof(tag)) {
        f.close();
        SD_MMC.remove(PATH_INDEX_TMP);
        BoardLog::log("INDEX", "SD full or tag write err");
        return false;
    }
    f.flush();
    f.close();

    if (SD_MMC.exists(PATH_INDEX)) {
        SD_MMC.remove(PATH_INDEX);
    }
    if (!SD_MMC.rename(PATH_INDEX_TMP, PATH_INDEX)) {
        BoardLog::log("INDEX", "index rename err");
        return false;
    }
    return true;
}

bool VaultStorage::load_index() {
    SdActivityLed led;

    File f = SD_MMC.open(PATH_INDEX, FILE_READ);
    if (!f) return false;
    size_t fsize = f.size();
    if (fsize < crypto::NONCE_LEN + crypto::TAG_LEN) {
        f.close();
        return false;
    }
    uint8_t nonce[crypto::NONCE_LEN];
    uint8_t tag[crypto::TAG_LEN];
    size_t ct_len = fsize - crypto::NONCE_LEN - crypto::TAG_LEN;

    if (f.read(nonce, sizeof(nonce)) != sizeof(nonce)) {
        f.close();
        return false;
    }
    if (!f.seek(crypto::NONCE_LEN + ct_len) || f.read(tag, sizeof(tag)) != sizeof(tag)) {
        f.close();
        return false;
    }
    if (!f.seek(crypto::NONCE_LEN)) {
        f.close();
        return false;
    }

    static const uint8_t aad[] = {'I','N','D','E','X','1'};

    // Pass 1: authenticate the whole encrypted index before touching any plaintext data.
    uint8_t ct[INDEX_STREAM_CHUNK];
    uint8_t pt[INDEX_STREAM_CHUNK];
    bool ok = gcm_.decrypt_stream_begin(nonce, aad, sizeof(aad));
    size_t remaining = ct_len;
    while (ok && remaining > 0) {
        size_t want = (remaining < sizeof(ct)) ? remaining : sizeof(ct);
        if (f.read(ct, want) != want || !gcm_.decrypt_stream_update(ct, want, pt)) {
            ok = false;
            break;
        }
        remaining -= want;
    }
    if (ok) {
        ok = gcm_.decrypt_stream_finish(tag);
    }
    crypto::zeroize(ct, sizeof(ct));
    crypto::zeroize(pt, sizeof(pt));
    if (!ok) {
        f.close();
        return false;
    }

    // Pass 2: decrypt and parse incrementally without allocating the full index buffer.
    if (!f.seek(crypto::NONCE_LEN) || !gcm_.decrypt_stream_begin(nonce, aad, sizeof(aad))) {
        f.close();
        return false;
    }

    IndexDecryptReader reader;
    reader.f = &f;
    reader.gcm = &gcm_;
    reader.ct_remaining = ct_len;

    std::vector<VaultVolume> parsed_vols;
    std::deque<VaultEntry> parsed;
    uint32_t nid = 1;
    bool is_v1 = false;
    bool parsed_ok = parse_index_stream(reader, parsed_vols, parsed, nid, is_v1);
    if (parsed_ok) {
        if (!reader.drain_remaining() || !gcm_.decrypt_stream_finish(tag)) {
            parsed_ok = false;
        }
    }
    reader.wipe();
    f.close();

    if (!parsed_ok) {
        return false;
    }

    bool migrated = false;
    if (is_v1) {
        // Lossless automatic migration from EVI1 -> EVI2:
        // Create a Default Vault with a fresh hardware-TRNG ID and scope all existing entries under "<vol_id>/".
        VaultVolume def_vol;
        def_vol.id = generate_volume_id();
        def_vol.label = "Default Vault";
        std::string prefix = def_vol.id + "/";
        for (auto& e : parsed) {
            e.path = prefix + e.path.to_string();
        }
        parsed_vols.push_back(std::move(def_vol));
        migrated = true;
    } else if (parsed_vols.empty()) {
        VaultVolume def_vol;
        def_vol.id = generate_volume_id();
        def_vol.label = "Default Vault";
        parsed_vols.push_back(std::move(def_vol));
        migrated = true;
    }

    next_id_ = nid;
    volumes_ = std::move(parsed_vols);
    index_ = std::move(parsed);
    if (migrated) {
        if (!save_index()) {
            return false;
        }
    }
    return true;
}

proto::Status VaultStorage::init_vault(const uint8_t* pw, size_t pw_len) {
    if (!sd_mounted_ && !init_sd()) {
        return proto::STATUS_ERR_NO_SD;
    }
    if (state_ != proto::STATE_UNINITIALIZED) {
        return proto::STATUS_ERR_ALREADY_INIT;
    }
    if (!pw || pw_len < 4 || pw_len > 256) {
        return proto::STATUS_ERR_INVALID_ARGS;
    }

    uint8_t pepper[crypto::PEPPER_LEN];
    if (!crypto::load_or_create_pepper(pepper)) {
        return proto::STATUS_ERR_CRYPTO;
    }

    crypto::random_bytes(dek_, sizeof(dek_));
    StatusLed::set_vault_state(VaultLedState::Unlocking);

    crypto::VaultHeader hdr{};
    bool ok = crypto::create_vault_header(pw, pw_len, pepper, dek_, hdr);
    crypto::zeroize(pepper, sizeof(pepper));
    if (!ok || !gcm_.set_key(dek_)) {
        gcm_.clear();
        crypto::zeroize(dek_, sizeof(dek_));
        StatusLed::set_vault_state(VaultLedState::Uninitialized);
        return proto::STATUS_ERR_CRYPTO;
    }

    {
        SdActivityLed led(30);
        if (!SD_MMC.exists(PATH_VAULT_DIR)) SD_MMC.mkdir(PATH_VAULT_DIR);
        if (!SD_MMC.exists(PATH_DATA_DIR)) SD_MMC.mkdir(PATH_DATA_DIR);
    }

    if (!write_vault_header(hdr)) {
        gcm_.clear();
        crypto::zeroize(dek_, sizeof(dek_));
        StatusLed::set_vault_state(VaultLedState::Uninitialized);
        return proto::STATUS_ERR_IO;
    }

    index_.clear();
    volumes_.clear();
    VaultVolume def_vol;
    def_vol.id = generate_volume_id();
    def_vol.label = "Default Vault";
    volumes_.push_back(std::move(def_vol));
    next_id_ = 1;
    if (!save_index()) {
        gcm_.clear();
        crypto::zeroize(dek_, sizeof(dek_));
        StatusLed::set_vault_state(VaultLedState::Uninitialized);
        return proto::STATUS_ERR_IO;
    }

    if (failed_attempts_ != 0) {
        failed_attempts_ = 0;
        crypto::save_failed_attempts(0);
    }
    state_ = proto::STATE_UNLOCKED;
    StatusLed::set_vault_state(VaultLedState::Unlocked);
    StatusLed::blink(2, 55, 55);
    return proto::STATUS_OK;
}

proto::Status VaultStorage::unlock(const uint8_t* pw, size_t pw_len) {
    if (!sd_mounted_ && !init_sd()) {
        return proto::STATUS_ERR_NO_SD;
    }
    if (state_ == proto::STATE_UNINITIALIZED) {
        return proto::STATUS_ERR_NOT_INITIALIZED;
    }
    // Idempotent: a retried UNLOCK after a lost ACK must not derive/reload the
    // index a second time (that requires extra heap and used to panic with bad_alloc).
    if (state_ == proto::STATE_UNLOCKED) {
        return proto::STATUS_OK;
    }
    if (!pw || pw_len == 0 || pw_len > 256) {
        return proto::STATUS_ERR_INVALID_ARGS;
    }

    crypto::VaultHeader hdr{};
    if (!read_vault_header(hdr)) {
        return proto::STATUS_ERR_IO;
    }

    uint8_t pepper[crypto::PEPPER_LEN];
    if (!crypto::load_pepper(pepper)) {
        return proto::STATUS_ERR_AUTH_FAILED;
    }

    uint8_t candidate_dek[crypto::KEY_LEN];
    StatusLed::set_vault_state(VaultLedState::Unlocking);
    bool ok = crypto::unwrap_dek(hdr, pw, pw_len, pepper, candidate_dek);
    crypto::zeroize(pepper, sizeof(pepper));

    if (!ok) {
        crypto::zeroize(candidate_dek, sizeof(candidate_dek));
        failed_attempts_++;
        crypto::save_failed_attempts(failed_attempts_);
        BoardLog::logf("AUTH", "unlock failed (attempts=%lu)", static_cast<unsigned long>(failed_attempts_));
        StatusLed::set_vault_state(VaultLedState::AuthError);
        // Capped persistent anti-bruteforce penalty (max 2.5s so UART never hits host timeout)
        uint32_t backoff = min<uint32_t>(failed_attempts_ * 400, 2500);
        backoff_sleep(backoff);
        return proto::STATUS_ERR_AUTH_FAILED;
    }

    memcpy(dek_, candidate_dek, sizeof(dek_));
    crypto::zeroize(candidate_dek, sizeof(candidate_dek));

    if (!gcm_.set_key(dek_) || !load_index()) {
        gcm_.clear();
        crypto::zeroize(dek_, sizeof(dek_));
        StatusLed::set_vault_state(VaultLedState::Locked);
        BoardLog::log("AUTH", "unlock index/key error");
        return proto::STATUS_ERR_CRYPTO;
    }

    // Only write NVS if there were prior failed attempts (saves NVS flash wear & ~15ms latency)
    if (failed_attempts_ != 0) {
        failed_attempts_ = 0;
        crypto::save_failed_attempts(0);
    }
    state_ = proto::STATE_UNLOCKED;
    last_lock_reason_ = LOCK_REASON_BOOT;
    StatusLed::set_vault_state(VaultLedState::Unlocked);
    StatusLed::blink(2, 45, 45);
    BoardLog::logf(
        "VAULT",
        "unlocked entries=%lu heap=%lu",
        static_cast<unsigned long>(index_.size()),
        static_cast<unsigned long>(ESP.getFreeHeap())
    );
    return proto::STATUS_OK;
}

proto::Status VaultStorage::lock(LockReason reason) {
    abort_rewrite();
    abort_all_writes();
    close_read_cache();
    gcm_.clear();
    crypto::zeroize(dek_, sizeof(dek_));
    crypto::zeroize(read_io_buf, sizeof(read_io_buf));
    crypto::zeroize(write_batch_buf, sizeof(write_batch_buf));
    index_.clear();
    volumes_.clear();
    next_id_ = 1;
    if (sd_mounted_ && state_ == proto::STATE_UNLOCKED) {
        state_ = proto::STATE_LOCKED;
        last_lock_reason_ = reason;
        StatusLed::set_vault_state(VaultLedState::Locked);
        BoardLog::logf("VAULT", "locked reason=%d", static_cast<int>(reason));
    }
    StatusLed::blink(1, 80, 0);
    return proto::STATUS_OK;
}

proto::Status VaultStorage::change_password(const uint8_t* old_pw, size_t old_len,
                                            const uint8_t* new_pw, size_t new_len) {
    if (!sd_mounted_ && !init_sd()) {
        return proto::STATUS_ERR_NO_SD;
    }
    if (state_ == proto::STATE_UNINITIALIZED) {
        return proto::STATUS_ERR_NOT_INITIALIZED;
    }
    if (!old_pw || old_len == 0 || !new_pw || new_len < 4 || new_len > 256) {
        return proto::STATUS_ERR_INVALID_ARGS;
    }

    crypto::VaultHeader old_hdr{};
    if (!read_vault_header(old_hdr)) {
        return proto::STATUS_ERR_IO;
    }

    uint8_t pepper[crypto::PEPPER_LEN];
    if (!crypto::load_pepper(pepper)) {
        return proto::STATUS_ERR_AUTH_FAILED;
    }

    uint8_t unwrapped_dek[crypto::KEY_LEN];
    bool ok = crypto::unwrap_dek(old_hdr, old_pw, old_len, pepper, unwrapped_dek);
    if (!ok) {
        crypto::zeroize(pepper, sizeof(pepper));
        crypto::zeroize(unwrapped_dek, sizeof(unwrapped_dek));
        failed_attempts_++;
        crypto::save_failed_attempts(failed_attempts_);
        backoff_sleep(min<uint32_t>(failed_attempts_ * 400, 2500));
        return proto::STATUS_ERR_AUTH_FAILED;
    }

    crypto::VaultHeader new_hdr{};
    ok = crypto::create_vault_header(new_pw, new_len, pepper, unwrapped_dek, new_hdr);
    crypto::zeroize(pepper, sizeof(pepper));
    crypto::zeroize(unwrapped_dek, sizeof(unwrapped_dek));
    if (!ok) {
        return proto::STATUS_ERR_CRYPTO;
    }

    if (!write_vault_header(new_hdr)) {
        return proto::STATUS_ERR_IO;
    }

    if (failed_attempts_ != 0) {
        failed_attempts_ = 0;
        crypto::save_failed_attempts(0);
    }
    StatusLed::blink(3, 45, 45);
    return proto::STATUS_OK;
}

bool VaultStorage::wipe_dir_recursive(const char* dir_path, bool remove_self) {
    yield();
    File dir = SD_MMC.open(dir_path);
    if (!dir || !dir.isDirectory()) {
        if (dir) dir.close();
        return false;
    }

    std::vector<std::string> files;
    std::vector<std::string> subdirs;
    File entry = dir.openNextFile();
    while (entry) {
        yield();
        std::string full_path = entry.path();
        if (entry.isDirectory()) {
            subdirs.push_back(full_path);
        } else {
            files.push_back(full_path);
        }
        entry.close();
        entry = dir.openNextFile();
    }
    dir.close();

    for (const auto& f : files) {
        yield();
        SD_MMC.remove(f.c_str());
    }
    for (const auto& d : subdirs) {
        wipe_dir_recursive(d.c_str(), true);
    }
    if (remove_self) {
        SD_MMC.rmdir(dir_path);
    }
    return true;
}

proto::Status VaultStorage::format_sd(bool regen_pepper) {
    abort_rewrite();
    abort_all_writes();
    close_read_cache();
    gcm_.clear();
    crypto::zeroize(dek_, sizeof(dek_));
    crypto::zeroize(read_io_buf, sizeof(read_io_buf));
    crypto::zeroize(write_batch_buf, sizeof(write_batch_buf));
    index_.clear();
    volumes_.clear();
    next_id_ = 1;
    usage_cached_ = false;
    if (failed_attempts_ != 0) {
        failed_attempts_ = 0;
        crypto::save_failed_attempts(0);
    }

    if (!sd_mounted_ && !init_sd()) {
        return proto::STATUS_ERR_NO_SD;
    }

    {
        SdActivityLed led(40);
        // Fast FAT/FAT32 quick format via FatFs f_mkfs() (~1-2s regardless of file count).
        bool formatted = false;
        uint8_t* work = static_cast<uint8_t*>(malloc(4096));
        if (work) {
            FRESULT fr = f_mkfs("0:", FM_ANY, 0, work, 4096);
            free(work);
            if (fr == FR_OK) {
                formatted = true;
                SD_MMC.end();
                delay(40);
                init_sd();
            }
        }
        if (!formatted) {
            wipe_dir_recursive("/", false);
            usage_cached_ = false;
        }
    }

    if (regen_pepper) {
        uint8_t new_pepper[crypto::PEPPER_LEN];
        crypto::regenerate_pepper(new_pepper);
        crypto::zeroize(new_pepper, sizeof(new_pepper));
    }

    state_ = sd_mounted_ ? proto::STATE_UNINITIALIZED : proto::STATE_NO_SD;
    StatusLed::set_vault_state(
        sd_mounted_ ? VaultLedState::Uninitialized : VaultLedState::NoSd
    );
    StatusLed::blink(3, 60, 50);
    return sd_mounted_ ? proto::STATUS_OK : proto::STATUS_ERR_IO;
}

int VaultStorage::find_entry_by_path(const std::string& path) const {
    const size_t plen = path.size();
    for (size_t i = 0; i < index_.size(); ++i) {
        if (index_[i].path.size() == plen && index_[i].path == path) {
            return static_cast<int>(i);
        }
    }
    return -1;
}

int VaultStorage::find_entry_by_id(uint32_t id) const {
    for (size_t i = 0; i < index_.size(); ++i) {
        if (!index_[i].is_dir && index_[i].id == id) return static_cast<int>(i);
    }
    return -1;
}

std::string VaultStorage::data_file_path(uint32_t id, bool tmp) {
    char buf[40];
    snprintf(buf, sizeof(buf), "/vault/d/%08lu.enc%s",
             static_cast<unsigned long>(id), tmp ? ".tmp" : "");
    return std::string(buf);
}

void VaultStorage::make_chunk_nonce(const uint8_t base[crypto::NONCE_LEN],
                                    uint32_t chunk_idx,
                                    uint8_t out[crypto::NONCE_LEN]) {
    memcpy(out, base, crypto::NONCE_LEN);
    out[8]  ^= static_cast<uint8_t>(chunk_idx & 0xFF);
    out[9]  ^= static_cast<uint8_t>((chunk_idx >> 8) & 0xFF);
    out[10] ^= static_cast<uint8_t>((chunk_idx >> 16) & 0xFF);
    out[11] ^= static_cast<uint8_t>((chunk_idx >> 24) & 0xFF);
}

void VaultStorage::make_chunk_aad(uint32_t file_id, uint32_t chunk_idx, uint8_t out[8]) {
    proto::write_u32_le(out, file_id);
    proto::write_u32_le(out + 4, chunk_idx);
}

proto::Status VaultStorage::serialize_index_slice(uint32_t offset, uint8_t* out_buf,
                                                  uint16_t max_len, uint16_t& out_len,
                                                  uint32_t& out_total, uint8_t& out_more) {
    if (state_ != proto::STATE_UNLOCKED) return proto::STATUS_ERR_LOCKED;
    uint64_t total64 = index_plain_size(volumes_, index_);
    if (total64 > 0xFFFFFFFFULL) {
        return proto::STATUS_ERR_INVALID_ARGS;
    }
    uint32_t total = static_cast<uint32_t>(total64);
    out_total = total;
    if (offset >= total) {
        out_len = 0;
        out_more = 0;
        return proto::STATUS_OK;
    }
    uint32_t rem = total - offset;
    uint32_t take = (rem < max_len) ? rem : max_len;
    IndexSliceSink sink{out_buf, offset, offset + take, 0};
    emit_index_plain(volumes_, index_, next_id_, sink);
    out_len = static_cast<uint16_t>(take);
    out_more = (offset + take < total) ? 1 : 0;
    return proto::STATUS_OK;
}

proto::Status VaultStorage::read_and_decrypt_chunk(uint32_t file_id, uint32_t chunk_idx,
                                                   uint32_t total_size, uint8_t* out_data,
                                                   uint16_t& out_data_len, uint8_t& out_is_last) {
    uint32_t total_chunks = (total_size + proto::CHUNK_SIZE - 1) / proto::CHUNK_SIZE;
    if (chunk_idx >= total_chunks) {
        out_data_len = 0;
        out_is_last = 1;
        return proto::STATUS_OK;
    }

    SdActivityLed led(25);
    const size_t full_chunk_disk = 2 + proto::CHUNK_SIZE + crypto::TAG_LEN;
    size_t seek_pos = 16 + static_cast<size_t>(chunk_idx) * full_chunk_disk;
    if (read_file_.position() != seek_pos && !read_file_.seek(seek_pos)) {
        return proto::STATUS_ERR_IO;
    }

    uint8_t len_buf[2];
    if (read_file_.read(len_buf, 2) != 2) {
        return proto::STATUS_ERR_IO;
    }
    uint16_t ct_len = proto::read_u16_le(len_buf);
    if (ct_len > proto::CHUNK_SIZE) {
        return proto::STATUS_ERR_IO;
    }

    size_t to_read = static_cast<size_t>(ct_len) + crypto::TAG_LEN;
    if (read_file_.read(read_io_buf, to_read) != to_read) {
        return proto::STATUS_ERR_IO;
    }

    uint8_t nonce[crypto::NONCE_LEN];
    uint8_t aad[8];
    make_chunk_nonce(read_base_nonce_, chunk_idx, nonce);
    make_chunk_aad(file_id, chunk_idx, aad);

    bool ok = gcm_.decrypt(
        nonce,
        aad, sizeof(aad),
        read_io_buf, ct_len,
        read_io_buf + ct_len, out_data
    );
    if (!ok) {
        return proto::STATUS_ERR_CRYPTO;
    }
    out_data_len = ct_len;
    out_is_last = (chunk_idx + 1 >= total_chunks) ? 1 : 0;
    return proto::STATUS_OK;
}

proto::Status VaultStorage::read_chunk(uint32_t file_id, uint32_t chunk_idx,
                                       uint8_t* out_data, uint16_t& out_data_len,
                                       uint32_t& out_total_size, uint8_t& out_is_last) {
    if (state_ != proto::STATE_UNLOCKED) return proto::STATUS_ERR_LOCKED;
    int idx = find_entry_by_id(file_id);
    if (idx < 0) return proto::STATUS_ERR_NOT_FOUND;

    out_total_size = index_[idx].size;
    if (out_total_size == 0) {
        out_data_len = 0;
        out_is_last = 1;
        return proto::STATUS_OK;
    }

    uint32_t total_chunks = (out_total_size + proto::CHUNK_SIZE - 1) / proto::CHUNK_SIZE;
    if (chunk_idx >= total_chunks) {
        out_data_len = 0;
        out_is_last = 1;
        return proto::STATUS_OK;
    }

    if (!read_active_ || read_file_id_ != file_id) {
        close_read_cache();
        SdActivityLed led;
        std::string fpath = data_file_path(file_id, false);
        File f = SD_MMC.open(fpath.c_str(), FILE_READ);
        if (!f) return proto::STATUS_ERR_IO;

        uint8_t hdr[16];
        if (f.read(hdr, 16) != 16 || memcmp(hdr, FILE_MAGIC, 4) != 0) {
            f.close();
            return proto::STATUS_ERR_IO;
        }
        memcpy(read_base_nonce_, hdr + 4, crypto::NONCE_LEN);
        read_file_ = f;
        read_file_id_ = file_id;
        read_active_ = true;
    }

    proto::Status st = read_and_decrypt_chunk(
        file_id, chunk_idx, out_total_size, out_data, out_data_len, out_is_last
    );
    if (st != proto::STATUS_OK) {
        close_read_cache();
        BoardLog::logf("READ", "err=%d fid=%lu chunk=%lu", static_cast<int>(st),
                       static_cast<unsigned long>(file_id), static_cast<unsigned long>(chunk_idx));
        return st;
    }
    if (out_is_last) {
        close_read_cache();
    }
    return proto::STATUS_OK;
}

proto::Status VaultStorage::append_chunk_to_buffer(int slot, uint32_t file_id, uint32_t chunk_idx,
                                                   const uint8_t* data, uint16_t len) {
    if (slot < 0 || slot >= MAX_WRITE_SLOTS) return proto::STATUS_ERR_INVALID_ARGS;
    WriteSlot& s = write_slots_[slot];
    if (!s.active || s.file_id != file_id) return proto::STATUS_ERR_INVALID_ARGS;
    if (rewrite_active_ && rewrite_batch_len_ > 0) {
        if (!rewrite_flush_batch()) {
            uint32_t rw_fid = rewrite_file_id_;
            abort_rewrite();
            BoardLog::logf("REWRITE", "SD full or flush err fid=%lu", static_cast<unsigned long>(rw_fid));
            return proto::STATUS_ERR_IO;
        }
    }
    if (write_buf_chunks_ > 0 && write_buf_slot_ != slot) return proto::STATUS_ERR_INVALID_ARGS;
    if (write_buf_chunks_ >= proto::WRITE_BATCH_CHUNKS) {
        return proto::STATUS_ERR_INVALID_ARGS;
    }
    size_t disk_bytes = 2 + static_cast<size_t>(len) + crypto::TAG_LEN;
    if (write_buf_disk_len_ + disk_bytes > sizeof(write_batch_buf)) {
        return proto::STATUS_ERR_INVALID_ARGS;
    }

    uint8_t nonce[crypto::NONCE_LEN];
    uint8_t aad[8];
    make_chunk_nonce(s.base_nonce, chunk_idx, nonce);
    make_chunk_aad(file_id, chunk_idx, aad);

    uint8_t* dst = write_batch_buf + write_buf_disk_len_;
    proto::write_u16_le(dst, len);
    bool ok = gcm_.encrypt(
        nonce,
        aad, sizeof(aad),
        data, len,
        dst + 2,
        dst + 2 + len
    );
    if (!ok) {
        return proto::STATUS_ERR_CRYPTO;
    }
    if (write_buf_chunks_ == 0) write_buf_slot_ = slot;
    write_buf_disk_len_ += disk_bytes;
    write_buf_chunks_++;
    return proto::STATUS_OK;
}

proto::Status VaultStorage::flush_write_buffer() {
    if (write_buf_chunks_ == 0) {
        write_buf_slot_ = -1;
        return proto::STATUS_OK;
    }
    int slot = write_buf_slot_;
    if (slot < 0 || slot >= MAX_WRITE_SLOTS || !write_slots_[slot].active) {
        write_buf_slot_ = -1;
        write_buf_chunks_ = 0;
        write_buf_disk_len_ = 0;
        crypto::zeroize(write_batch_buf, sizeof(write_batch_buf));
        return proto::STATUS_ERR_IO;
    }
    SdActivityLed led(25);
    size_t disk_bytes = write_buf_disk_len_;
    proto::Status st = proto::STATUS_OK;
    if (write_slots_[slot].file.write(write_batch_buf, disk_bytes) != disk_bytes) {
        st = proto::STATUS_ERR_IO;
    }
    write_buf_slot_ = -1;
    write_buf_chunks_ = 0;
    write_buf_disk_len_ = 0;
    crypto::zeroize(write_batch_buf, sizeof(write_batch_buf));
    return st;
}

proto::Status VaultStorage::write_begin(const std::string& path, uint32_t mode,
                                        uint64_t mtime, uint32_t& out_file_id) {
    if (state_ != proto::STATE_UNLOCKED) return proto::STATUS_ERR_LOCKED;
    if (!is_valid_vault_path(path)) return proto::STATUS_ERR_INVALID_ARGS;

    close_read_cache();

    int existing = find_entry_by_path(path);
    uint32_t fid = 0;
    if (existing >= 0) {
        if (index_[existing].is_dir) return proto::STATUS_ERR_ALREADY_EXISTS;
        fid = index_[existing].id;
        if (rewrite_active_ && rewrite_file_id_ == fid) abort_rewrite();
        int old_slot = find_write_slot(fid);
        if (old_slot >= 0) abort_write_slot(old_slot);
    } else {
        // Guard DMA-capable heap reserve so SDMMC bounce/descriptor allocations
        // never fail mid-stream with ESP_ERR_NO_MEM (257).
        if (heap_caps_get_largest_free_block(MALLOC_CAP_DMA) < 4096 || ESP.getFreeHeap() < 8192) {
            BoardLog::logf("WRITE", "RAM index limit err (%lu files)",
                           static_cast<unsigned long>(index_.size()));
            return proto::STATUS_ERR_IO;
        }
        fid = next_id_++;
    }

    int slot = alloc_write_slot();
    if (slot < 0) {
        BoardLog::logf("WRITE", "no free write slots fid=%lu", static_cast<unsigned long>(fid));
        return proto::STATUS_ERR_IO;
    }

    SdActivityLed led;
    std::string tmp_path = data_file_path(fid, true);
    File f = SD_MMC.open(tmp_path.c_str(), FILE_WRITE);
    if (!f) {
        BoardLog::logf("WRITE", "open tmp err fid=%lu", static_cast<unsigned long>(fid));
        return proto::STATUS_ERR_IO;
    }

    WriteSlot& ws = write_slots_[slot];
    crypto::random_bytes(ws.base_nonce, sizeof(ws.base_nonce));
    uint8_t hdr[16];
    memcpy(hdr, FILE_MAGIC, 4);
    memcpy(hdr + 4, ws.base_nonce, crypto::NONCE_LEN);
    if (f.write(hdr, 16) != 16) {
        f.close();
        SD_MMC.remove(tmp_path.c_str());
        BoardLog::logf("WRITE", "SD full or hdr write err fid=%lu", static_cast<unsigned long>(fid));
        return proto::STATUS_ERR_IO;
    }

    clear_err_write_fid(fid);
    ws.active = true;
    ws.file_id = fid;
    ws.path = path;
    ws.mode = mode;
    ws.mtime = mtime;
    ws.expected_chunk = 0;
    ws.total_bytes = 0;
    ws.file = f;
    out_file_id = fid;
    return proto::STATUS_OK;
}

proto::Status VaultStorage::write_chunk_prepare(uint32_t file_id, uint32_t chunk_idx,
                                                uint16_t len, bool& needs_commit) {
    needs_commit = false;
    if (state_ != proto::STATE_UNLOCKED) return proto::STATUS_ERR_LOCKED;
    int slot = find_write_slot(file_id);
    if (slot < 0) {
        if (was_err_write_fid(file_id)) {
            return proto::STATUS_ERR_IO;
        }
        return proto::STATUS_ERR_INVALID_ARGS;
    }
    WriteSlot& s = write_slots_[slot];
    // Idempotent handling if the host retransmitted the last chunk after a lost ACK
    if (s.expected_chunk > 0 && chunk_idx == s.expected_chunk - 1) {
        return proto::STATUS_OK;
    }
    if (chunk_idx != s.expected_chunk || len > proto::CHUNK_SIZE) {
        return proto::STATUS_ERR_INVALID_ARGS;
    }
    if (s.total_bytes > 0xFFFF0000UL - len) {
        abort_write_slot(slot);
        return proto::STATUS_ERR_INVALID_ARGS;
    }
    // Global write batch buffer is shared with `rewrite_batch_buf_` to avoid
    // 32 KB heap allocations: flush any pending rewrite batch or other file's batch first.
    if (rewrite_active_ && rewrite_batch_len_ > 0) {
        if (!rewrite_flush_batch()) {
            uint32_t rw_fid = rewrite_file_id_;
            abort_rewrite();
            BoardLog::logf("REWRITE", "SD full or flush err fid=%lu", static_cast<unsigned long>(rw_fid));
            return proto::STATUS_ERR_IO;
        }
    }
    if (write_buf_chunks_ > 0 && write_buf_slot_ != slot) {
        int prev = write_buf_slot_;
        uint32_t prev_fid = (prev >= 0 && prev < MAX_WRITE_SLOTS) ? write_slots_[prev].file_id : 0;
        proto::Status fst = flush_write_buffer();
        if (fst != proto::STATUS_OK) {
            record_err_write_fid(prev_fid);
            record_err_write_fid(file_id);
            abort_write_slot(prev);
            abort_write_slot(slot);
            BoardLog::logf("WRITE", "SD full or batch flush err fid=%lu",
                           static_cast<unsigned long>(prev_fid ? prev_fid : file_id));
            return fst;
        }
    }
    if (write_buf_chunks_ >= proto::WRITE_BATCH_CHUNKS ||
        write_buf_disk_len_ + 2 + len + crypto::TAG_LEN > sizeof(write_batch_buf)) {
        abort_write_slot(slot);
        return proto::STATUS_ERR_INVALID_ARGS;
    }
    needs_commit = true;
    return proto::STATUS_OK;
}

proto::Status VaultStorage::write_chunk_commit(uint32_t file_id, uint32_t chunk_idx,
                                               const uint8_t* data, uint16_t len) {
    int slot = find_write_slot(file_id);
    if (slot < 0) return proto::STATUS_ERR_INVALID_ARGS;
    WriteSlot& s = write_slots_[slot];
    proto::Status st = append_chunk_to_buffer(slot, file_id, chunk_idx, data, len);
    if (st == proto::STATUS_OK) {
        s.expected_chunk++;
        s.total_bytes += len;
        if (write_buf_chunks_ >= proto::WRITE_BATCH_CHUNKS) {
            st = flush_write_buffer();
        }
    }
    if (st != proto::STATUS_OK) {
        record_err_write_fid(file_id);
        abort_write_slot(slot);
        BoardLog::logf("WRITE", "SD full or chunk err=%d fid=%lu c=%lu", static_cast<int>(st),
                       static_cast<unsigned long>(file_id), static_cast<unsigned long>(chunk_idx));
    }
    return st;
}

proto::Status VaultStorage::write_end(uint32_t file_id, uint32_t total_size) {
    if (state_ != proto::STATE_UNLOCKED) return proto::STATUS_ERR_LOCKED;
    int slot = find_write_slot(file_id);
    if (slot < 0) {
        if (was_err_write_fid(file_id)) {
            return proto::STATUS_ERR_IO;
        }
        return proto::STATUS_ERR_INVALID_ARGS;
    }
    WriteSlot& s = write_slots_[slot];
    if (total_size != s.total_bytes) {
        abort_write_slot(slot);
        return proto::STATUS_ERR_INVALID_ARGS;
    }

    if (write_buf_chunks_ > 0 && write_buf_slot_ == slot) {
        proto::Status flush_st = flush_write_buffer();
        if (flush_st != proto::STATUS_OK) {
            abort_write_slot(slot);
            BoardLog::logf("WRITE", "end flush err fid=%lu", static_cast<unsigned long>(file_id));
            return flush_st;
        }
    }

    std::string path = s.path;
    uint32_t mode = s.mode;
    uint64_t mtime = s.mtime;
    SdActivityLed led;
    s.file.flush();
    s.file.close();
    // A parallel reader may have reopened `final_path` in the read cache between chunks;
    // FatFs/VFS refuses to remove/rename an open file, so close the read cache first.
    close_read_cache();

    std::string tmp_path = data_file_path(file_id, true);
    std::string final_path = data_file_path(file_id, false);
    if (SD_MMC.exists(final_path.c_str())) {
        SD_MMC.remove(final_path.c_str());
    }
    if (!SD_MMC.rename(tmp_path.c_str(), final_path.c_str())) {
        SD_MMC.remove(tmp_path.c_str());
        clear_write_slot_state(slot);
        BoardLog::logf("WRITE", "rename err fid=%lu", static_cast<unsigned long>(file_id));
        return proto::STATUS_ERR_IO;
    }

    uint64_t new_disk = estimate_encrypted_size(total_size);
    int existing = find_entry_by_path(path);
    if (existing >= 0) {
        uint64_t old_disk = estimate_encrypted_size(index_[existing].size);
        index_[existing].size = total_size;
        index_[existing].mode = static_cast<uint16_t>(mode & 0xFFFFu);
        index_[existing].mtime = mtime;
        adjust_cached_usage(static_cast<int64_t>(new_disk) - static_cast<int64_t>(old_disk));
    } else {
        VaultEntry e;
        e.id = file_id;
        e.is_dir = false;
        e.mode = static_cast<uint16_t>(mode & 0xFFFFu);
        e.size = total_size;
        e.mtime = mtime;
        if (!e.path.assign(path.data(), path.size())) {
            clear_write_slot_state(slot);
            BoardLog::logf("WRITE", "RAM index limit err fid=%lu", static_cast<unsigned long>(file_id));
            return proto::STATUS_ERR_IO;
        }
        index_.push_back(std::move(e));
        adjust_cached_usage(static_cast<int64_t>(new_disk));
    }

    clear_write_slot_state(slot);
    return save_index() ? proto::STATUS_OK : proto::STATUS_ERR_IO;
}

proto::Status VaultStorage::write_abort(uint32_t file_id) {
    if (state_ != proto::STATE_UNLOCKED) return proto::STATUS_ERR_LOCKED;
    clear_err_write_fid(file_id);
    int slot = find_write_slot(file_id);
    if (slot < 0) return proto::STATUS_OK; // idempotent after timeout/retry
    abort_write_slot(slot);
    return proto::STATUS_OK;
}

static uint32_t rewrite_chunk_count(uint32_t size) {
    return (size + proto::CHUNK_SIZE - 1) / proto::CHUNK_SIZE;
}

static uint16_t rewrite_chunk_len(uint32_t total_size, uint32_t chunk_idx) {
    uint32_t rem = total_size - chunk_idx * proto::CHUNK_SIZE;
    return static_cast<uint16_t>(rem > proto::CHUNK_SIZE ? proto::CHUNK_SIZE : rem);
}

bool VaultStorage::rewrite_flush_batch() {
    if (rewrite_batch_len_ == 0) return true;
    if (!rewrite_batch_buf_) return false;
    bool ok = rewrite_new_file_.write(rewrite_batch_buf_, rewrite_batch_len_) == rewrite_batch_len_;
    crypto::zeroize(rewrite_batch_buf_, rewrite_batch_len_);
    rewrite_batch_len_ = 0;
    rewrite_batch_chunks_ = 0;
    return ok;
}

bool VaultStorage::rewrite_write_chunk_plain(uint32_t chunk_idx, const uint8_t* plain, uint16_t len) {
    if (!rewrite_batch_buf_ || rewrite_batch_capacity_ == 0) return false;
    if (write_buf_chunks_ > 0) {
        int prev = write_buf_slot_;
        uint32_t prev_fid = (prev >= 0 && prev < MAX_WRITE_SLOTS) ? write_slots_[prev].file_id : 0;
        if (flush_write_buffer() != proto::STATUS_OK) {
            record_err_write_fid(prev_fid);
            abort_write_slot(prev);
            BoardLog::logf("WRITE", "SD full or batch flush err fid=%lu", static_cast<unsigned long>(prev_fid));
            return false;
        }
    }
    size_t disk_bytes = 2 + static_cast<size_t>(len) + crypto::TAG_LEN;
    if (rewrite_batch_chunks_ >= rewrite_batch_capacity_ ||
        rewrite_batch_len_ + disk_bytes > static_cast<size_t>(rewrite_batch_capacity_) * (2 + proto::CHUNK_SIZE + crypto::TAG_LEN)) {
        if (!rewrite_flush_batch()) return false;
    }
    uint8_t nonce[crypto::NONCE_LEN];
    uint8_t aad[8];
    make_chunk_nonce(rewrite_base_nonce_, chunk_idx, nonce);
    make_chunk_aad(rewrite_file_id_, chunk_idx, aad);
    uint8_t* dst = rewrite_batch_buf_ + rewrite_batch_len_;
    proto::write_u16_le(dst, len);
    if (!gcm_.encrypt(nonce, aad, sizeof(aad), plain, len, dst + 2, dst + 2 + len)) {
        return false;
    }
    rewrite_batch_len_ += disk_bytes;
    rewrite_batch_chunks_++;
    if (rewrite_batch_chunks_ >= rewrite_batch_capacity_) {
        return rewrite_flush_batch();
    }
    return true;
}

bool VaultStorage::rewrite_load_old_chunk_plain(uint32_t chunk_idx) {
    const size_t full_chunk_disk = 2 + proto::CHUNK_SIZE + crypto::TAG_LEN;
    memset(rewrite_plain_buf, 0, proto::CHUNK_SIZE);
    if (chunk_idx >= rewrite_old_chunks_) return true;
    SdActivityLed led(15);
    size_t seek_pos = 16 + static_cast<size_t>(chunk_idx) * full_chunk_disk;
    if (rewrite_old_file_.position() != seek_pos && !rewrite_old_file_.seek(seek_pos)) {
        return false;
    }
    uint8_t len_buf[2];
    if (rewrite_old_file_.read(len_buf, 2) != 2) return false;
    uint16_t ct_len = proto::read_u16_le(len_buf);
    if (ct_len > proto::CHUNK_SIZE) return false;
    size_t to_read = static_cast<size_t>(ct_len) + crypto::TAG_LEN;
    if (rewrite_old_file_.read(read_io_buf, to_read) != to_read) return false;
    uint8_t nonce[crypto::NONCE_LEN];
    uint8_t aad[8];
    make_chunk_nonce(rewrite_old_base_nonce_, chunk_idx, nonce);
    make_chunk_aad(rewrite_file_id_, chunk_idx, aad);
    if (!gcm_.decrypt(nonce, aad, sizeof(aad), read_io_buf, ct_len,
                      read_io_buf + ct_len, rewrite_plain_buf)) {
        return false;
    }
    return true;
}

bool VaultStorage::rewrite_finalize_pending() {
    if (rewrite_pending_chunk_ < 0) return true;
    uint32_t cidx = static_cast<uint32_t>(rewrite_pending_chunk_);
    uint16_t target_len = rewrite_chunk_len(rewrite_new_size_, cidx);
    bool ok = rewrite_write_chunk_plain(cidx, rewrite_plain_buf, target_len);
    crypto::zeroize(rewrite_plain_buf, sizeof(rewrite_plain_buf));
    if (!ok) return false;
    rewrite_next_chunk_ = cidx + 1;
    rewrite_pending_chunk_ = -1;
    return true;
}

bool VaultStorage::rewrite_copy_old_chunk(uint32_t chunk_idx) {
    if (!rewrite_load_old_chunk_plain(chunk_idx)) return false;
    uint16_t target_len = rewrite_chunk_len(rewrite_new_size_, chunk_idx);
    bool ok = rewrite_write_chunk_plain(chunk_idx, rewrite_plain_buf, target_len);
    crypto::zeroize(rewrite_plain_buf, sizeof(rewrite_plain_buf));
    return ok;
}

proto::Status VaultStorage::rewrite_begin(uint32_t file_id, uint32_t new_size,
                                          uint32_t mode, uint64_t mtime) {
    if (state_ != proto::STATE_UNLOCKED) return proto::STATUS_ERR_LOCKED;
    abort_rewrite();
    int idx = find_entry_by_id(file_id);
    if (idx < 0) return proto::STATUS_ERR_NOT_FOUND;
    if (index_[idx].is_dir) return proto::STATUS_ERR_INVALID_ARGS;
    if (find_write_slot(file_id) >= 0) return proto::STATUS_ERR_INVALID_ARGS;
    close_read_cache();

    SdActivityLed led;
    std::string final_path = data_file_path(file_id, false);
    std::string tmp_path = data_file_path(file_id, true);
    File old_f = SD_MMC.open(final_path.c_str(), FILE_READ);
    if (!old_f) {
        BoardLog::logf("REWRITE", "open src err fid=%lu", static_cast<unsigned long>(file_id));
        return proto::STATUS_ERR_IO;
    }
    uint8_t hdr[16];
    if (old_f.read(hdr, 16) != 16 || memcmp(hdr, FILE_MAGIC, 4) != 0) {
        old_f.close();
        BoardLog::logf("REWRITE", "bad header err fid=%lu", static_cast<unsigned long>(file_id));
        return proto::STATUS_ERR_IO;
    }
    uint8_t old_nonce[crypto::NONCE_LEN];
    memcpy(old_nonce, hdr + 4, crypto::NONCE_LEN);

    File new_f = SD_MMC.open(tmp_path.c_str(), FILE_WRITE);
    if (!new_f) {
        old_f.close();
        BoardLog::logf("REWRITE", "open tmp err fid=%lu", static_cast<unsigned long>(file_id));
        return proto::STATUS_ERR_IO;
    }
    uint8_t new_nonce[crypto::NONCE_LEN];
    crypto::random_bytes(new_nonce, sizeof(new_nonce));
    memcpy(hdr, FILE_MAGIC, 4);
    memcpy(hdr + 4, new_nonce, crypto::NONCE_LEN);
    if (new_f.write(hdr, 16) != 16) {
        new_f.close();
        old_f.close();
        SD_MMC.remove(tmp_path.c_str());
        BoardLog::logf("REWRITE", "SD full or hdr err fid=%lu", static_cast<unsigned long>(file_id));
        return proto::STATUS_ERR_IO;
    }

    // Reuse the static 32 KB `write_batch_buf` instead of `malloc()` so rewrites
    // never fail with out-of-memory when the encrypted index holds hundreds of entries.
    if (write_buf_chunks_ > 0) {
        int prev = write_buf_slot_;
        uint32_t prev_fid = (prev >= 0 && prev < MAX_WRITE_SLOTS) ? write_slots_[prev].file_id : 0;
        proto::Status fst = flush_write_buffer();
        if (fst != proto::STATUS_OK) {
            record_err_write_fid(prev_fid);
            abort_write_slot(prev);
            new_f.close();
            old_f.close();
            SD_MMC.remove(tmp_path.c_str());
            BoardLog::logf("WRITE", "SD full or batch flush err fid=%lu", static_cast<unsigned long>(prev_fid));
            return fst;
        }
    }
    rewrite_batch_buf_ = write_batch_buf;
    rewrite_batch_capacity_ = proto::WRITE_BATCH_CHUNKS;
    rewrite_batch_len_ = 0;
    rewrite_batch_chunks_ = 0;

    rewrite_active_ = true;
    rewrite_file_id_ = file_id;
    rewrite_old_size_ = index_[idx].size;
    rewrite_new_size_ = new_size;
    rewrite_next_chunk_ = 0;
    rewrite_pending_chunk_ = -1;
    rewrite_old_chunks_ = rewrite_chunk_count(rewrite_old_size_);
    rewrite_new_chunks_ = rewrite_chunk_count(new_size);
    rewrite_mode_ = mode;
    rewrite_mtime_ = mtime;
    memcpy(rewrite_base_nonce_, new_nonce, crypto::NONCE_LEN);
    memcpy(rewrite_old_base_nonce_, old_nonce, crypto::NONCE_LEN);
    rewrite_old_file_ = old_f;
    rewrite_new_file_ = new_f;
    return proto::STATUS_OK;
}

proto::Status VaultStorage::rewrite_chunk(uint32_t file_id, uint32_t chunk_idx,
                                          const uint8_t* data, uint16_t len) {
    if (state_ != proto::STATE_UNLOCKED) return proto::STATUS_ERR_LOCKED;
    if (!rewrite_active_ || rewrite_file_id_ != file_id) return proto::STATUS_ERR_INVALID_ARGS;
    if (chunk_idx < rewrite_next_chunk_ || chunk_idx >= rewrite_new_chunks_) {
        return proto::STATUS_ERR_INVALID_ARGS;
    }
    uint16_t expected = rewrite_chunk_len(rewrite_new_size_, chunk_idx);
    if (len != expected) return proto::STATUS_ERR_INVALID_ARGS;
    while (rewrite_next_chunk_ < chunk_idx) {
        if (!rewrite_copy_old_chunk(rewrite_next_chunk_)) {
            uint32_t bad_c = rewrite_next_chunk_;
            abort_rewrite();
            BoardLog::logf("REWRITE", "SD full or copy err fid=%lu c=%lu",
                           static_cast<unsigned long>(file_id), static_cast<unsigned long>(bad_c));
            return proto::STATUS_ERR_IO;
        }
        rewrite_next_chunk_++;
    }
    if (!rewrite_write_chunk_plain(chunk_idx, data, len)) {
        abort_rewrite();
        BoardLog::logf("REWRITE", "SD full or write err fid=%lu c=%lu",
                       static_cast<unsigned long>(file_id), static_cast<unsigned long>(chunk_idx));
        return proto::STATUS_ERR_IO;
    }
    rewrite_next_chunk_ = chunk_idx + 1;
    return proto::STATUS_OK;
}

proto::Status VaultStorage::rewrite_patch(uint32_t file_id, uint32_t chunk_idx,
                                           uint16_t offset, const uint8_t* data,
                                           uint16_t len, bool final_for_chunk) {
    if (state_ != proto::STATE_UNLOCKED) return proto::STATUS_ERR_LOCKED;
    if (!rewrite_active_ || rewrite_file_id_ != file_id) return proto::STATUS_ERR_INVALID_ARGS;
    if (chunk_idx < rewrite_next_chunk_ || chunk_idx >= rewrite_new_chunks_) {
        return proto::STATUS_ERR_INVALID_ARGS;
    }
    uint16_t target_len = rewrite_chunk_len(rewrite_new_size_, chunk_idx);
    if (static_cast<uint32_t>(offset) + len > target_len) {
        return proto::STATUS_ERR_INVALID_ARGS;
    }
    if (rewrite_pending_chunk_ >= 0 &&
        static_cast<uint32_t>(rewrite_pending_chunk_) != chunk_idx) {
        if (!rewrite_finalize_pending()) {
            abort_rewrite();
            BoardLog::logf("REWRITE", "SD full or patch flush err fid=%lu c=%lu",
                           static_cast<unsigned long>(file_id), static_cast<unsigned long>(chunk_idx));
            return proto::STATUS_ERR_IO;
        }
    }
    if (rewrite_pending_chunk_ < 0) {
        while (rewrite_next_chunk_ < chunk_idx) {
            if (!rewrite_copy_old_chunk(rewrite_next_chunk_)) {
                uint32_t bad_c = rewrite_next_chunk_;
                abort_rewrite();
                BoardLog::logf("REWRITE", "SD full or copy err fid=%lu c=%lu",
                               static_cast<unsigned long>(file_id), static_cast<unsigned long>(bad_c));
                return proto::STATUS_ERR_IO;
            }
            rewrite_next_chunk_++;
        }
        if (!rewrite_load_old_chunk_plain(chunk_idx)) {
            abort_rewrite();
            BoardLog::logf("REWRITE", "read old chunk err fid=%lu c=%lu",
                           static_cast<unsigned long>(file_id), static_cast<unsigned long>(chunk_idx));
            return proto::STATUS_ERR_IO;
        }
        rewrite_pending_chunk_ = static_cast<int32_t>(chunk_idx);
    }
    if (len > 0) {
        memcpy(rewrite_plain_buf + offset, data, len);
    }
    if (final_for_chunk) {
        if (!rewrite_finalize_pending()) {
            abort_rewrite();
            BoardLog::logf("REWRITE", "SD full or patch write err fid=%lu c=%lu",
                           static_cast<unsigned long>(file_id), static_cast<unsigned long>(chunk_idx));
            return proto::STATUS_ERR_IO;
        }
    }
    return proto::STATUS_OK;
}

proto::Status VaultStorage::rewrite_copy(uint32_t file_id, uint16_t max_chunks,
                                         uint32_t& out_next_chunk) {
    if (state_ != proto::STATE_UNLOCKED) return proto::STATUS_ERR_LOCKED;
    if (!rewrite_active_ || rewrite_file_id_ != file_id) return proto::STATUS_ERR_INVALID_ARGS;
    if (max_chunks == 0 || max_chunks > 8) return proto::STATUS_ERR_INVALID_ARGS;
    if (rewrite_pending_chunk_ >= 0) {
        if (!rewrite_finalize_pending()) {
            abort_rewrite();
            BoardLog::logf("REWRITE", "SD full or copy flush err fid=%lu",
                           static_cast<unsigned long>(file_id));
            return proto::STATUS_ERR_IO;
        }
    }
    uint16_t copied = 0;
    while (copied < max_chunks && rewrite_next_chunk_ < rewrite_new_chunks_) {
        if (!rewrite_copy_old_chunk(rewrite_next_chunk_)) {
            uint32_t bad_c = rewrite_next_chunk_;
            abort_rewrite();
            BoardLog::logf("REWRITE", "SD full or copy err fid=%lu c=%lu",
                           static_cast<unsigned long>(file_id), static_cast<unsigned long>(bad_c));
            return proto::STATUS_ERR_IO;
        }
        rewrite_next_chunk_++;
        copied++;
    }
    out_next_chunk = rewrite_next_chunk_;
    return proto::STATUS_OK;
}

proto::Status VaultStorage::rewrite_finalize() {
    uint32_t rw_fid = rewrite_file_id_;
    if (!rewrite_flush_batch()) {
        abort_rewrite();
        BoardLog::logf("REWRITE", "SD full or flush err fid=%lu", static_cast<unsigned long>(rw_fid));
        return proto::STATUS_ERR_IO;
    }

    SdActivityLed led;
    rewrite_new_file_.flush();
    rewrite_new_file_.close();
    rewrite_old_file_.close();
    // A parallel reader may have opened `final_path` between rewrite steps; FatFs/VFS
    // fails rename() on an open file with EBUSY/EIO unless we close the read cache first.
    close_read_cache();
    std::string tmp_path = data_file_path(rw_fid, true);
    std::string final_path = data_file_path(rw_fid, false);
    std::string bak_path = final_path + ".bak";
    // Replace the old file atomically-ish: keep a backup until the new file is
    // in place so a failed rename never destroys the only copy.
    if (SD_MMC.exists(bak_path.c_str())) {
        SD_MMC.remove(bak_path.c_str());
    }
    if (SD_MMC.exists(final_path.c_str())) {
        if (!SD_MMC.rename(final_path.c_str(), bak_path.c_str())) {
            abort_rewrite();
            BoardLog::logf("REWRITE", "bak rename err fid=%lu", static_cast<unsigned long>(rw_fid));
            return proto::STATUS_ERR_IO;
        }
    }
    if (!SD_MMC.rename(tmp_path.c_str(), final_path.c_str())) {
        if (SD_MMC.exists(bak_path.c_str()) && !SD_MMC.exists(final_path.c_str())) {
            SD_MMC.rename(bak_path.c_str(), final_path.c_str());
        }
        abort_rewrite();
        BoardLog::logf("REWRITE", "final rename err fid=%lu", static_cast<unsigned long>(rw_fid));
        return proto::STATUS_ERR_IO;
    }
    if (SD_MMC.exists(bak_path.c_str())) {
        SD_MMC.remove(bak_path.c_str());
    }

    int idx = find_entry_by_id(rewrite_file_id_);
    if (idx < 0) {
        abort_rewrite();
        return proto::STATUS_ERR_NOT_FOUND;
    }
    uint64_t old_disk = estimate_encrypted_size(index_[idx].size);
    uint64_t new_disk = estimate_encrypted_size(rewrite_new_size_);
    index_[idx].size = rewrite_new_size_;
    index_[idx].mode = static_cast<uint16_t>(rewrite_mode_ & 0xFFFFu);
    index_[idx].mtime = rewrite_mtime_;
    adjust_cached_usage(static_cast<int64_t>(new_disk) - static_cast<int64_t>(old_disk));

    rewrite_active_ = false;
    rewrite_file_id_ = 0;
    rewrite_old_size_ = 0;
    rewrite_new_size_ = 0;
    rewrite_next_chunk_ = 0;
    rewrite_pending_chunk_ = -1;
    rewrite_old_chunks_ = 0;
    rewrite_new_chunks_ = 0;
    if (rewrite_batch_buf_) {
        if (write_buf_chunks_ == 0) {
            crypto::zeroize(write_batch_buf, sizeof(write_batch_buf));
        }
        rewrite_batch_buf_ = nullptr;
    }
    rewrite_batch_len_ = 0;
    rewrite_batch_chunks_ = 0;
    rewrite_batch_capacity_ = 0;
    crypto::zeroize(rewrite_base_nonce_, sizeof(rewrite_base_nonce_));
    crypto::zeroize(rewrite_old_base_nonce_, sizeof(rewrite_old_base_nonce_));
    crypto::zeroize(rewrite_plain_buf, sizeof(rewrite_plain_buf));

    return save_index() ? proto::STATUS_OK : proto::STATUS_ERR_IO;
}

proto::Status VaultStorage::rewrite_end_step(uint32_t file_id, uint16_t max_chunks,
                                             bool& out_done, uint32_t& out_next_chunk) {
    out_done = false;
    out_next_chunk = 0;
    if (state_ != proto::STATE_UNLOCKED) return proto::STATUS_ERR_LOCKED;
    if (!rewrite_active_ || rewrite_file_id_ != file_id) return proto::STATUS_ERR_INVALID_ARGS;
    if (max_chunks == 0 || max_chunks > 16) return proto::STATUS_ERR_INVALID_ARGS;
    if (rewrite_pending_chunk_ >= 0) {
        if (!rewrite_finalize_pending()) {
            abort_rewrite();
            BoardLog::logf("REWRITE", "SD full or end flush err fid=%lu",
                           static_cast<unsigned long>(file_id));
            return proto::STATUS_ERR_IO;
        }
    }
    uint16_t copied = 0;
    while (copied < max_chunks && rewrite_next_chunk_ < rewrite_new_chunks_) {
        if (!rewrite_copy_old_chunk(rewrite_next_chunk_)) {
            uint32_t bad_c = rewrite_next_chunk_;
            abort_rewrite();
            BoardLog::logf("REWRITE", "SD full or end copy err fid=%lu c=%lu",
                           static_cast<unsigned long>(file_id), static_cast<unsigned long>(bad_c));
            return proto::STATUS_ERR_IO;
        }
        rewrite_next_chunk_++;
        copied++;
    }
    out_next_chunk = rewrite_next_chunk_;
    if (rewrite_next_chunk_ < rewrite_new_chunks_) {
        return proto::STATUS_OK;
    }
    proto::Status st = rewrite_finalize();
    if (st == proto::STATUS_OK) out_done = true;
    return st;
}

proto::Status VaultStorage::rewrite_end(uint32_t file_id) {
    // Legacy single-call semantics: loop bounded steps internally until done.
    bool done = false;
    uint32_t next = 0;
    while (!done) {
        proto::Status st = rewrite_end_step(file_id, 4, done, next);
        if (st != proto::STATUS_OK) return st;
    }
    return proto::STATUS_OK;
}

proto::Status VaultStorage::rewrite_abort(uint32_t file_id) {
    if (state_ != proto::STATE_UNLOCKED) return proto::STATUS_ERR_LOCKED;
    if (rewrite_active_ && rewrite_file_id_ != file_id) return proto::STATUS_ERR_INVALID_ARGS;
    abort_rewrite();
    return proto::STATUS_OK;
}

proto::Status VaultStorage::mkdir_entry(const std::string& path, uint32_t mode, uint64_t mtime) {
    if (state_ != proto::STATE_UNLOCKED) return proto::STATUS_ERR_LOCKED;
    if (!is_valid_vault_path(path)) return proto::STATUS_ERR_INVALID_ARGS;
    if (find_entry_by_path(path) >= 0) return proto::STATUS_ERR_ALREADY_EXISTS;
    if (heap_caps_get_largest_free_block(MALLOC_CAP_DMA) < 4096 || ESP.getFreeHeap() < 8192) {
        BoardLog::logf("WRITE", "RAM index limit err (%lu files)",
                       static_cast<unsigned long>(index_.size()));
        return proto::STATUS_ERR_IO;
    }

    VaultEntry e;
    e.id = 0;
    e.is_dir = true;
    e.mode = static_cast<uint16_t>(mode & 0xFFFFu);
    e.size = 0;
    e.mtime = mtime;
    if (!e.path.assign(path.data(), path.size())) {
        BoardLog::log("WRITE", "RAM index limit err");
        return proto::STATUS_ERR_IO;
    }
    index_.push_back(std::move(e));
    return save_index() ? proto::STATUS_OK : proto::STATUS_ERR_IO;
}

proto::Status VaultStorage::delete_entry(const std::string& path) {
    if (state_ != proto::STATE_UNLOCKED) return proto::STATUS_ERR_LOCKED;
    int idx = find_entry_by_path(path);
    if (idx < 0) return proto::STATUS_ERR_NOT_FOUND;

    if (!index_[idx].is_dir && rewrite_active_ && rewrite_file_id_ == index_[idx].id) {
        abort_rewrite();
    }
    if (index_[idx].is_dir) {
        std::string prefix = path + "/";
        for (const auto& e : index_) {
            if (e.path.size() > prefix.size() && e.path.compare(0, prefix.size(), prefix) == 0) {
                return proto::STATUS_ERR_NOT_EMPTY;
            }
        }
    } else {
        close_read_cache();
        SdActivityLed led;
        uint64_t removed_disk = estimate_encrypted_size(index_[idx].size);
        std::string fpath = data_file_path(index_[idx].id, false);
        SD_MMC.remove(fpath.c_str());
        adjust_cached_usage(-static_cast<int64_t>(removed_disk));
    }

    index_.erase(index_.begin() + idx);
    return save_index() ? proto::STATUS_OK : proto::STATUS_ERR_IO;
}

proto::Status VaultStorage::rename_entry(const std::string& old_path, const std::string& new_path) {
    if (state_ != proto::STATE_UNLOCKED) return proto::STATUS_ERR_LOCKED;
    if (!is_valid_vault_path(old_path) || !is_valid_vault_path(new_path)) {
        return proto::STATUS_ERR_INVALID_ARGS;
    }
    if (new_path.size() > old_path.size() &&
        new_path.compare(0, old_path.size(), old_path) == 0 &&
        new_path[old_path.size()] == '/') {
        return proto::STATUS_ERR_INVALID_ARGS;
    }
    int src = find_entry_by_path(old_path);
    if (src < 0) return proto::STATUS_ERR_NOT_FOUND;

    // If destination exists and is a file, replace it (POSIX rename semantics)
    int dst = find_entry_by_path(new_path);
    if (dst >= 0 && dst != src) {
        if (index_[dst].is_dir) {
            return proto::STATUS_ERR_ALREADY_EXISTS;
        }
        close_read_cache();
        SdActivityLed led;
        uint64_t removed_disk = estimate_encrypted_size(index_[dst].size);
        SD_MMC.remove(data_file_path(index_[dst].id, false).c_str());
        adjust_cached_usage(-static_cast<int64_t>(removed_disk));
        index_.erase(index_.begin() + dst);
        src = find_entry_by_path(old_path);
    }

    bool is_dir = index_[src].is_dir;
    index_[src].path = new_path;

    if (is_dir) {
        std::string old_prefix = old_path + "/";
        std::string new_prefix = new_path + "/";
        for (auto& e : index_) {
            if (e.path.size() > old_prefix.size() &&
                e.path.compare(0, old_prefix.size(), old_prefix) == 0) {
                e.path = new_prefix + e.path.substr(old_prefix.size());
            }
        }
    }
    return save_index() ? proto::STATUS_OK : proto::STATUS_ERR_IO;
}

proto::Status VaultStorage::setattr_entry(const std::string& path, uint32_t mode, uint64_t mtime) {
    if (state_ != proto::STATE_UNLOCKED) return proto::STATUS_ERR_LOCKED;
    int idx = find_entry_by_path(path);
    if (idx < 0) return proto::STATUS_ERR_NOT_FOUND;
    index_[idx].mode = static_cast<uint16_t>(mode & 0xFFFFu);
    index_[idx].mtime = mtime;
    return save_index() ? proto::STATUS_OK : proto::STATUS_ERR_IO;
}

static bool is_valid_volume_label(const std::string& label) {
    if (label.empty() || label.size() > 64) return false;
    for (char c : label) {
        unsigned char uc = static_cast<unsigned char>(c);
        if (uc < 0x20) return false;
    }
    return true;
}

proto::Status VaultStorage::create_volume(const std::string& label, std::string& out_id) {
    if (state_ != proto::STATE_UNLOCKED) return proto::STATUS_ERR_LOCKED;
    if (!is_valid_volume_label(label)) return proto::STATUS_ERR_INVALID_ARGS;
    if (volumes_.size() >= 64) return proto::STATUS_ERR_INVALID_ARGS;

    std::string id;
    for (int attempt = 0; attempt < 8; ++attempt) {
        id = generate_volume_id();
        if (find_volume_by_id(id) < 0) break;
    }
    if (find_volume_by_id(id) >= 0) return proto::STATUS_ERR_CRYPTO;

    VaultVolume v;
    v.id = id;
    v.label = label;
    volumes_.push_back(std::move(v));
    if (!save_index()) {
        volumes_.pop_back();
        return proto::STATUS_ERR_IO;
    }
    out_id = id;
    return proto::STATUS_OK;
}

proto::Status VaultStorage::rename_volume(const std::string& vol_id, const std::string& new_label) {
    if (state_ != proto::STATE_UNLOCKED) return proto::STATUS_ERR_LOCKED;
    if (!is_valid_volume_label(new_label)) return proto::STATUS_ERR_INVALID_ARGS;
    int idx = find_volume_by_id(vol_id);
    if (idx < 0) return proto::STATUS_ERR_NOT_FOUND;

    std::string old_label = volumes_[idx].label;
    volumes_[idx].label = new_label;
    if (!save_index()) {
        volumes_[idx].label = old_label;
        return proto::STATUS_ERR_IO;
    }
    return proto::STATUS_OK;
}

proto::Status VaultStorage::delete_volume(const std::string& vol_id) {
    if (state_ != proto::STATE_UNLOCKED) return proto::STATUS_ERR_LOCKED;
    int vidx = find_volume_by_id(vol_id);
    if (vidx < 0) return proto::STATUS_ERR_NOT_FOUND;

    abort_rewrite();
    abort_all_writes();
    close_read_cache();

    std::string prefix = vol_id + "/";
    std::deque<VaultEntry> kept;
    {
        SdActivityLed led;
        for (auto& e : index_) {
            if (e.path.size() > prefix.size() &&
                e.path.compare(0, prefix.size(), prefix) == 0) {
                if (!e.is_dir) {
                    uint64_t removed_disk = estimate_encrypted_size(e.size);
                    std::string fpath = data_file_path(e.id, false);
                    SD_MMC.remove(fpath.c_str());
                    adjust_cached_usage(-static_cast<int64_t>(removed_disk));
                }
            } else {
                kept.push_back(std::move(e));
            }
        }
    }
    index_ = std::move(kept);
    volumes_.erase(volumes_.begin() + vidx);
    return save_index() ? proto::STATUS_OK : proto::STATUS_ERR_IO;
}
