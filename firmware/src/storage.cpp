#include "storage.h"
#include "led.h"
#include <Arduino.h>
#include <SD_MMC.h>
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

static uint8_t read_io_buf[2 + proto::CHUNK_SIZE + crypto::TAG_LEN];
static uint8_t write_io_buf[2 + proto::CHUNK_SIZE + crypto::TAG_LEN];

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
      failed_attempts_(0),
      usage_cached_(false),
      sd_total_bytes_(0),
      sd_used_bytes_(0),
      next_id_(1),
      index_cache_valid_(false),
      write_active_(false),
      write_file_id_(0),
      write_mode_(0600),
      write_mtime_(0),
      write_expected_chunk_(0),
      write_total_bytes_(0),
      read_active_(false),
      read_file_id_(0),
      io_task_(nullptr),
      write_free_q_(nullptr),
      write_work_q_(nullptr),
      ra_req_q_(nullptr),
      io_done_sem_(nullptr),
      io_spinlock_(portMUX_INITIALIZER_UNLOCKED),
      write_pending_(0),
      write_err_(proto::STATUS_OK),
      ra_busy_(false) {
    crypto::zeroize(dek_, sizeof(dek_));
    crypto::zeroize(write_base_nonce_, sizeof(write_base_nonce_));
    crypto::zeroize(read_base_nonce_, sizeof(read_base_nonce_));
    memset(&ra_, 0, sizeof(ra_));
    memset(write_slots_, 0, sizeof(write_slots_));
}

void VaultStorage::start_io_worker() {
    if (io_task_ != nullptr) return;
    write_free_q_ = xQueueCreate(2, sizeof(WriteSlot*));
    write_work_q_ = xQueueCreate(2, sizeof(WriteSlot*));
    ra_req_q_     = xQueueCreate(1, sizeof(ReadAheadReq));
    io_done_sem_  = xSemaphoreCreateBinary();
    for (int i = 0; i < 2; ++i) {
        WriteSlot* slot = &write_slots_[i];
        xQueueSend(write_free_q_, &slot, 0);
    }
    // Pin AES-256-GCM + SD_MMC worker to Core 0 while UART framing runs on Core 1.
    // Stack 8192B (FatFs + SDMMC + mbedTLS) and priority 1 with explicit yield so IDLE0 WDT never starves.
    xTaskCreatePinnedToCore(
        io_worker_trampoline,
        "vault_io",
        8192,
        this,
        1,
        &io_task_,
        0
    );
}

void VaultStorage::io_worker_trampoline(void* arg) {
    static_cast<VaultStorage*>(arg)->io_worker_loop();
}

void VaultStorage::io_worker_loop() {
    WriteSlot* wslot = nullptr;
    ReadAheadReq rreq{};
    for (;;) {
        // Prioritize pipelined write chunks
        if (xQueueReceive(write_work_q_, &wslot, 0) == pdTRUE) {
            proto::Status st = proto::STATUS_OK;
            if (write_err_ == proto::STATUS_OK && write_active_ && wslot->file_id == write_file_id_) {
                st = encrypt_and_write_chunk(wslot->file_id, wslot->chunk_idx, wslot->data, wslot->len);
                if (st != proto::STATUS_OK) {
                    write_err_ = st;
                }
            }
            crypto::zeroize(wslot->data, wslot->len);
            xQueueSend(write_free_q_, &wslot, portMAX_DELAY);

            portENTER_CRITICAL(&io_spinlock_);
            if (write_pending_ > 0) write_pending_--;
            bool drained = (write_pending_ == 0);
            portEXIT_CRITICAL(&io_spinlock_);
            if (drained) {
                xSemaphoreGive(io_done_sem_);
            }
            // Yield 1 tick so IDLE0 (Task Watchdog) and SDMMC system tasks on Core 0 never starve!
            vTaskDelay(1);
            continue;
        }

        // Next, check read-ahead prefetch requests
        if (xQueueReceive(ra_req_q_, &rreq, pdMS_TO_TICKS(5)) == pdTRUE) {
            if (read_active_ && read_file_id_ == rreq.file_id && state_ == proto::STATE_UNLOCKED) {
                uint16_t dlen = 0;
                uint8_t is_last = 0;
                proto::Status st = read_and_decrypt_chunk(
                    rreq.file_id,
                    rreq.chunk_idx,
                    rreq.total_size,
                    ra_.data,
                    dlen,
                    is_last,
                    io_gcm_
                );
                ra_.status = st;
                ra_.file_id = rreq.file_id;
                ra_.chunk_idx = rreq.chunk_idx;
                ra_.data_len = dlen;
                ra_.total_size = rreq.total_size;
                ra_.is_last = is_last;
                ra_.valid = (st == proto::STATUS_OK);
            }
            portENTER_CRITICAL(&io_spinlock_);
            ra_busy_ = false;
            portEXIT_CRITICAL(&io_spinlock_);
            xSemaphoreGive(io_done_sem_);
        }
    }
}

void VaultStorage::drain_write_pipeline() {
    if (!io_task_) return;
    while (true) {
        portENTER_CRITICAL(&io_spinlock_);
        int pending = write_pending_;
        portEXIT_CRITICAL(&io_spinlock_);
        if (pending == 0) break;
        xSemaphoreTake(io_done_sem_, pdMS_TO_TICKS(10));
        StatusLed::tick();
    }
}

void VaultStorage::wait_ra_idle() {
    if (!io_task_) return;
    while (true) {
        portENTER_CRITICAL(&io_spinlock_);
        bool busy = ra_busy_;
        portEXIT_CRITICAL(&io_spinlock_);
        if (!busy) break;
        xSemaphoreTake(io_done_sem_, pdMS_TO_TICKS(10));
        StatusLed::tick();
    }
}

void VaultStorage::invalidate_read_ahead() {
    wait_ra_idle();
    ra_.valid = false;
    crypto::zeroize(ra_.data, sizeof(ra_.data));
}

void VaultStorage::schedule_read_ahead(uint32_t file_id, uint32_t chunk_idx, uint32_t total_size) {
    if (!io_task_ || !ra_req_q_) return;
    portENTER_CRITICAL(&io_spinlock_);
    if (ra_busy_) {
        portEXIT_CRITICAL(&io_spinlock_);
        return;
    }
    ra_busy_ = true;
    ra_.valid = false;
    portEXIT_CRITICAL(&io_spinlock_);

    ReadAheadReq req{file_id, chunk_idx, total_size};
    if (xQueueSend(ra_req_q_, &req, 0) != pdTRUE) {
        portENTER_CRITICAL(&io_spinlock_);
        ra_busy_ = false;
        portEXIT_CRITICAL(&io_spinlock_);
    }
}

void VaultStorage::clear_index_cache() {
    if (!index_cache_.empty()) {
        crypto::zeroize(index_cache_.data(), index_cache_.size());
        index_cache_.clear();
        index_cache_.shrink_to_fit();
    }
    index_cache_valid_ = false;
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
    delay(10);

    // 1-bit SDMMC mode frees GPIO 4 (white flash LED) and GPIO 13 after card init.
    // Try 40 MHz High-Speed clock first (~2x faster SD throughput), cleanly calling SD_MMC.end()
    // before falling back to 20 MHz default if needed.
    bool mounted = SD_MMC.begin("/sdcard", true, false, SDMMC_FREQ_HIGHSPEED, 8);
    if (!mounted) {
        SD_MMC.end();
        delay(20);
        mounted = SD_MMC.begin("/sdcard", true, false, SDMMC_FREQ_DEFAULT, 8);
    }
    if (!mounted || SD_MMC.cardType() == CARD_NONE) {
        SD_MMC.end();
        sd_mounted_ = false;
        state_ = proto::STATE_NO_SD;
        Ws2812Strip::set_vault_state(VaultLedState::NoSd);
        Ws2812Strip::resume_after_sd_init();
        return false;
    }

    sd_mounted_ = true;
    failed_attempts_ = crypto::load_failed_attempts();

    crypto::VaultHeader hdr;
    if (SD_MMC.exists(PATH_HEADER) && read_vault_header(hdr)) {
        state_ = proto::STATE_LOCKED;
        Ws2812Strip::set_vault_state(VaultLedState::Locked);
    } else {
        state_ = proto::STATE_UNINITIALIZED;
        Ws2812Strip::set_vault_state(VaultLedState::Uninitialized);
    }

    // Now that the SD card is locked into 1-bit SD mode, GPIO 13 (DAT3) is unused by SD_MMC
    Ws2812Strip::resume_after_sd_init();
    return true;
}

void VaultStorage::unmount_sd() {
    lock();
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
    return st;
}

void VaultStorage::abort_active_write() {
    drain_write_pipeline();
    if (write_active_) {
        write_file_.close();
        std::string tmp = data_file_path(write_file_id_, true);
        SD_MMC.remove(tmp.c_str());
        write_active_ = false;
        write_file_id_ = 0;
        write_err_ = proto::STATUS_OK;
        write_path_.clear();
        crypto::zeroize(write_base_nonce_, sizeof(write_base_nonce_));
    }
}

void VaultStorage::close_read_cache() {
    invalidate_read_ahead();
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

std::vector<uint8_t> VaultStorage::serialize_index_plain() const {
    std::vector<uint8_t> out;
    out.reserve(16 + volumes_.size() * 40 + index_.size() * 56);

    // EVI2: magic(4) + next_id(4) + vol_count(4) + volumes[] + entry_count(4) + entries[]
    out.insert(out.end(), INDEX_MAGIC_V2, INDEX_MAGIC_V2 + 4);
    uint8_t buf8[8];
    proto::write_u32_le(buf8, next_id_);
    out.insert(out.end(), buf8, buf8 + 4);
    proto::write_u32_le(buf8, static_cast<uint32_t>(volumes_.size()));
    out.insert(out.end(), buf8, buf8 + 4);

    for (const auto& v : volumes_) {
        uint16_t ilen = static_cast<uint16_t>(v.id.size());
        proto::write_u16_le(buf8, ilen);
        out.insert(out.end(), buf8, buf8 + 2);
        out.insert(out.end(), v.id.begin(), v.id.end());

        uint16_t llen = static_cast<uint16_t>(v.label.size());
        proto::write_u16_le(buf8, llen);
        out.insert(out.end(), buf8, buf8 + 2);
        out.insert(out.end(), v.label.begin(), v.label.end());
    }

    proto::write_u32_le(buf8, static_cast<uint32_t>(index_.size()));
    out.insert(out.end(), buf8, buf8 + 4);

    for (const auto& e : index_) {
        proto::write_u32_le(buf8, e.id);
        out.insert(out.end(), buf8, buf8 + 4);
        out.push_back(e.is_dir ? 1 : 0);
        proto::write_u32_le(buf8, e.mode);
        out.insert(out.end(), buf8, buf8 + 4);
        proto::write_u32_le(buf8, e.size);
        out.insert(out.end(), buf8, buf8 + 4);
        proto::write_u64_le(buf8, e.mtime);
        out.insert(out.end(), buf8, buf8 + 8);
        uint16_t plen = static_cast<uint16_t>(e.path.size());
        proto::write_u16_le(buf8, plen);
        out.insert(out.end(), buf8, buf8 + 2);
        out.insert(out.end(), e.path.begin(), e.path.end());
    }
    return out;
}

bool VaultStorage::deserialize_index_plain(const uint8_t* buf, size_t len, bool& out_migrated) {
    out_migrated = false;
    if (len < 12) return false;

    bool is_v2 = (memcmp(buf, INDEX_MAGIC_V2, 4) == 0);
    bool is_v1 = (memcmp(buf, INDEX_MAGIC_V1, 4) == 0);
    if (!is_v2 && !is_v1) {
        return false;
    }

    size_t o = 4;
    uint32_t nid = proto::read_u32_le(buf + o); o += 4;

    std::vector<VaultVolume> parsed_vols;
    if (is_v2) {
        if (o + 4 > len) return false;
        uint32_t vcnt = proto::read_u32_le(buf + o); o += 4;
        if (vcnt > 256) return false;
        parsed_vols.reserve(vcnt);
        for (uint32_t i = 0; i < vcnt; ++i) {
            if (o + 2 > len) return false;
            uint16_t ilen = proto::read_u16_le(buf + o); o += 2;
            if (o + ilen + 2 > len) return false;
            VaultVolume v;
            v.id.assign(reinterpret_cast<const char*>(buf + o), ilen);
            o += ilen;
            uint16_t llen = proto::read_u16_le(buf + o); o += 2;
            if (o + llen > len) return false;
            v.label.assign(reinterpret_cast<const char*>(buf + o), llen);
            o += llen;
            parsed_vols.push_back(std::move(v));
        }
    }

    if (o + 4 > len) return false;
    uint32_t cnt = proto::read_u32_le(buf + o); o += 4;

    std::vector<VaultEntry> parsed;
    parsed.reserve(min<uint32_t>(cnt, 4096));

    for (uint32_t i = 0; i < cnt; ++i) {
        if (o + 23 > len) return false;
        VaultEntry e;
        e.id = proto::read_u32_le(buf + o); o += 4;
        e.is_dir = (buf[o++] != 0);
        e.mode = proto::read_u32_le(buf + o); o += 4;
        e.size = proto::read_u32_le(buf + o); o += 4;
        e.mtime = proto::read_u64_le(buf + o); o += 8;
        uint16_t plen = proto::read_u16_le(buf + o); o += 2;
        if (o + plen > len) return false;
        e.path.assign(reinterpret_cast<const char*>(buf + o), plen);
        o += plen;
        parsed.push_back(std::move(e));
    }

    if (is_v1) {
        // Lossless automatic migration from EVI1 -> EVI2:
        // Create a Default Vault with a fresh hardware-TRNG ID and scope all existing entries under "<vol_id>/".
        VaultVolume def_vol;
        def_vol.id = generate_volume_id();
        def_vol.label = "Default Vault";
        std::string prefix = def_vol.id + "/";
        for (auto& e : parsed) {
            e.path = prefix + e.path;
        }
        parsed_vols.push_back(std::move(def_vol));
        out_migrated = true;
    } else if (parsed_vols.empty()) {
        VaultVolume def_vol;
        def_vol.id = generate_volume_id();
        def_vol.label = "Default Vault";
        parsed_vols.push_back(std::move(def_vol));
        out_migrated = true;
    }

    next_id_ = (nid == 0) ? 1 : nid;
    volumes_ = std::move(parsed_vols);
    index_ = std::move(parsed);
    return true;
}

bool VaultStorage::save_index() {
    wait_ra_idle();
    drain_write_pipeline();
    SdActivityLed led;
    clear_index_cache();
    index_cache_ = serialize_index_plain();
    index_cache_valid_ = true;

    uint8_t nonce[crypto::NONCE_LEN];
    uint8_t tag[crypto::TAG_LEN];
    crypto::random_bytes(nonce, sizeof(nonce));

    std::vector<uint8_t> ct(index_cache_.size());
    static const uint8_t aad[] = {'I','N','D','E','X','1'};
    bool ok = gcm_.encrypt(
        nonce,
        aad, sizeof(aad),
        index_cache_.data(), index_cache_.size(),
        ct.data(), tag
    );
    if (!ok) return false;

    File f = SD_MMC.open(PATH_INDEX_TMP, FILE_WRITE);
    if (!f) return false;
    size_t w1 = f.write(nonce, sizeof(nonce));
    size_t w2 = ct.empty() ? 0 : f.write(ct.data(), ct.size());
    size_t w3 = f.write(tag, sizeof(tag));
    f.flush();
    f.close();

    if (w1 != sizeof(nonce) || w2 != ct.size() || w3 != sizeof(tag)) {
        SD_MMC.remove(PATH_INDEX_TMP);
        return false;
    }
    if (SD_MMC.exists(PATH_INDEX)) {
        SD_MMC.remove(PATH_INDEX);
    }
    return SD_MMC.rename(PATH_INDEX_TMP, PATH_INDEX);
}

bool VaultStorage::load_index() {
    SdActivityLed led;
    clear_index_cache();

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
    std::vector<uint8_t> ct(ct_len);
    std::vector<uint8_t> plain(ct_len);

    size_t r1 = f.read(nonce, sizeof(nonce));
    size_t r2 = ct_len ? f.read(ct.data(), ct_len) : 0;
    size_t r3 = f.read(tag, sizeof(tag));
    f.close();

    if (r1 != sizeof(nonce) || r2 != ct_len || r3 != sizeof(tag)) {
        return false;
    }

    static const uint8_t aad[] = {'I','N','D','E','X','1'};
    bool ok = gcm_.decrypt(
        nonce,
        aad, sizeof(aad),
        ct.data(), ct_len,
        tag, plain.data()
    );
    if (!ok) {
        crypto::zeroize(plain.data(), plain.size());
        return false;
    }
    bool migrated = false;
    bool parsed = deserialize_index_plain(plain.data(), plain.size(), migrated);
    if (parsed) {
        if (migrated) {
            crypto::zeroize(plain.data(), plain.size());
            // Atomically persist upgraded EVI2 index (also refreshes index_cache_)
            if (!save_index()) {
                return false;
            }
        } else {
            index_cache_ = std::move(plain);
            index_cache_valid_ = true;
        }
    } else {
        crypto::zeroize(plain.data(), plain.size());
    }
    return parsed;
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
    Ws2812Strip::set_vault_state(VaultLedState::Unlocking);

    crypto::VaultHeader hdr{};
    bool ok = crypto::create_vault_header(pw, pw_len, pepper, dek_, hdr);
    crypto::zeroize(pepper, sizeof(pepper));
    if (!ok || !gcm_.set_key(dek_) || !io_gcm_.set_key(dek_)) {
        gcm_.clear();
        io_gcm_.clear();
        crypto::zeroize(dek_, sizeof(dek_));
        Ws2812Strip::set_vault_state(VaultLedState::Uninitialized);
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
        Ws2812Strip::set_vault_state(VaultLedState::Uninitialized);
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
        Ws2812Strip::set_vault_state(VaultLedState::Uninitialized);
        return proto::STATUS_ERR_IO;
    }

    if (failed_attempts_ != 0) {
        failed_attempts_ = 0;
        crypto::save_failed_attempts(0);
    }
    state_ = proto::STATE_UNLOCKED;
    Ws2812Strip::set_vault_state(VaultLedState::Unlocked);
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
    Ws2812Strip::set_vault_state(VaultLedState::Unlocking);
    bool ok = crypto::unwrap_dek(hdr, pw, pw_len, pepper, candidate_dek);
    crypto::zeroize(pepper, sizeof(pepper));

    if (!ok) {
        crypto::zeroize(candidate_dek, sizeof(candidate_dek));
        failed_attempts_++;
        crypto::save_failed_attempts(failed_attempts_);
        Ws2812Strip::set_vault_state(VaultLedState::AuthError);
        // Capped persistent anti-bruteforce penalty (max 2.5s so UART never hits host timeout)
        uint32_t backoff = min<uint32_t>(failed_attempts_ * 400, 2500);
        backoff_sleep(backoff);
        return proto::STATUS_ERR_AUTH_FAILED;
    }

    memcpy(dek_, candidate_dek, sizeof(dek_));
    crypto::zeroize(candidate_dek, sizeof(candidate_dek));

    if (!gcm_.set_key(dek_) || !io_gcm_.set_key(dek_) || !load_index()) {
        gcm_.clear();
        io_gcm_.clear();
        crypto::zeroize(dek_, sizeof(dek_));
        Ws2812Strip::set_vault_state(VaultLedState::Locked);
        return proto::STATUS_ERR_CRYPTO;
    }

    // Only write NVS if there were prior failed attempts (saves NVS flash wear & ~15ms latency)
    if (failed_attempts_ != 0) {
        failed_attempts_ = 0;
        crypto::save_failed_attempts(0);
    }
    state_ = proto::STATE_UNLOCKED;
    Ws2812Strip::set_vault_state(VaultLedState::Unlocked);
    StatusLed::blink(2, 45, 45);
    return proto::STATUS_OK;
}

proto::Status VaultStorage::lock() {
    abort_active_write();
    close_read_cache();
    clear_index_cache();
    gcm_.clear();
    io_gcm_.clear();
    crypto::zeroize(dek_, sizeof(dek_));
    crypto::zeroize(read_io_buf, sizeof(read_io_buf));
    crypto::zeroize(write_io_buf, sizeof(write_io_buf));
    index_.clear();
    volumes_.clear();
    next_id_ = 1;
    if (sd_mounted_ && state_ == proto::STATE_UNLOCKED) {
        state_ = proto::STATE_LOCKED;
        Ws2812Strip::set_vault_state(VaultLedState::Locked);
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
    abort_active_write();
    close_read_cache();
    clear_index_cache();
    gcm_.clear();
    io_gcm_.clear();
    crypto::zeroize(dek_, sizeof(dek_));
    crypto::zeroize(read_io_buf, sizeof(read_io_buf));
    crypto::zeroize(write_io_buf, sizeof(write_io_buf));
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
    Ws2812Strip::set_vault_state(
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
    if (!index_cache_valid_) {
        index_cache_ = serialize_index_plain();
        index_cache_valid_ = true;
    }
    out_total = static_cast<uint32_t>(index_cache_.size());
    if (offset >= index_cache_.size()) {
        out_len = 0;
        out_more = 0;
        return proto::STATUS_OK;
    }
    size_t rem = index_cache_.size() - offset;
    size_t take = min<size_t>(rem, max_len);
    memcpy(out_buf, index_cache_.data() + offset, take);
    out_len = static_cast<uint16_t>(take);
    out_more = (offset + take < index_cache_.size()) ? 1 : 0;
    return proto::STATUS_OK;
}

proto::Status VaultStorage::read_and_decrypt_chunk(uint32_t file_id, uint32_t chunk_idx,
                                                   uint32_t total_size, uint8_t* out_data,
                                                   uint16_t& out_data_len, uint8_t& out_is_last,
                                                   crypto::AesGcmSession& gcm_sess) {
    uint32_t total_chunks = (total_size + proto::CHUNK_SIZE - 1) / proto::CHUNK_SIZE;
    if (chunk_idx >= total_chunks) {
        out_data_len = 0;
        out_is_last = 1;
        return proto::STATUS_OK;
    }

    // Thread-safe activity pulse (safe from both Core 0 read-ahead and Core 1 direct read)
    Ws2812Strip::pulse_activity(120);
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

    bool ok = gcm_sess.decrypt(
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

    // Wait for any in-flight Core 0 read-ahead AND queued write chunks before touching SD_MMC
    wait_ra_idle();
    drain_write_pipeline();
    if (ra_.valid && ra_.file_id == file_id && ra_.chunk_idx == chunk_idx) {
        memcpy(out_data, ra_.data, ra_.data_len);
        out_data_len = ra_.data_len;
        out_is_last = ra_.is_last;
        ra_.valid = false;
        crypto::zeroize(ra_.data, out_data_len);
        if (out_is_last) {
            close_read_cache();
        } else {
            schedule_read_ahead(file_id, chunk_idx + 1, out_total_size);
        }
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
        file_id, chunk_idx, out_total_size, out_data, out_data_len, out_is_last, gcm_
    );
    if (st != proto::STATUS_OK) {
        close_read_cache();
        return st;
    }
    if (out_is_last) {
        close_read_cache();
    } else if (!write_active_) {
        // Kick Core 0 to read & decrypt chunk_idx + 1 in parallel while Core 1 transmits this chunk
        // (skip read-ahead while a concurrent stream write is open so Core 0 stays free for writes).
        schedule_read_ahead(file_id, chunk_idx + 1, out_total_size);
    }
    return proto::STATUS_OK;
}

proto::Status VaultStorage::encrypt_and_write_chunk(uint32_t file_id, uint32_t chunk_idx,
                                                    const uint8_t* data, uint16_t len) {
    uint8_t nonce[crypto::NONCE_LEN];
    uint8_t aad[8];
    make_chunk_nonce(write_base_nonce_, chunk_idx, nonce);
    make_chunk_aad(file_id, chunk_idx, aad);

    proto::write_u16_le(write_io_buf, len);
    bool ok = io_gcm_.encrypt(
        nonce,
        aad, sizeof(aad),
        data, len,
        write_io_buf + 2,
        write_io_buf + 2 + len
    );
    if (!ok) {
        return proto::STATUS_ERR_CRYPTO;
    }

    // Thread-safe activity pulse (safe from Core 0 write worker; never touches RMT directly)
    Ws2812Strip::pulse_activity(120);
    size_t disk_bytes = 2 + static_cast<size_t>(len) + crypto::TAG_LEN;
    if (write_file_.write(write_io_buf, disk_bytes) != disk_bytes) {
        return proto::STATUS_ERR_IO;
    }
    return proto::STATUS_OK;
}

proto::Status VaultStorage::write_begin(const std::string& path, uint32_t mode,
                                        uint64_t mtime, uint32_t& out_file_id) {
    if (state_ != proto::STATE_UNLOCKED) return proto::STATUS_ERR_LOCKED;
    if (!is_valid_vault_path(path)) return proto::STATUS_ERR_INVALID_ARGS;

    abort_active_write();
    close_read_cache();

    int existing = find_entry_by_path(path);
    uint32_t fid = 0;
    if (existing >= 0) {
        if (index_[existing].is_dir) return proto::STATUS_ERR_ALREADY_EXISTS;
        fid = index_[existing].id;
    } else {
        fid = next_id_++;
    }

    SdActivityLed led;
    std::string tmp_path = data_file_path(fid, true);
    File f = SD_MMC.open(tmp_path.c_str(), FILE_WRITE);
    if (!f) return proto::STATUS_ERR_IO;

    crypto::random_bytes(write_base_nonce_, sizeof(write_base_nonce_));
    uint8_t hdr[16];
    memcpy(hdr, FILE_MAGIC, 4);
    memcpy(hdr + 4, write_base_nonce_, crypto::NONCE_LEN);
    if (f.write(hdr, 16) != 16) {
        f.close();
        SD_MMC.remove(tmp_path.c_str());
        return proto::STATUS_ERR_IO;
    }

    write_active_ = true;
    write_file_id_ = fid;
    write_path_ = path;
    write_mode_ = mode;
    write_mtime_ = mtime;
    write_expected_chunk_ = 0;
    write_total_bytes_ = 0;
    write_err_ = proto::STATUS_OK;
    write_file_ = f;
    out_file_id = fid;
    return proto::STATUS_OK;
}

proto::Status VaultStorage::write_chunk(uint32_t file_id, uint32_t chunk_idx,
                                        const uint8_t* data, uint16_t len) {
    if (state_ != proto::STATE_UNLOCKED) return proto::STATUS_ERR_LOCKED;
    if (!write_active_ || write_file_id_ != file_id) {
        return proto::STATUS_ERR_INVALID_ARGS;
    }
    if (write_err_ != proto::STATUS_OK) {
        proto::Status err = write_err_;
        abort_active_write();
        return err;
    }
    // Idempotent handling if the host retransmitted the last chunk after a lost ACK
    if (write_expected_chunk_ > 0 && chunk_idx == write_expected_chunk_ - 1) {
        return proto::STATUS_OK;
    }
    if (chunk_idx != write_expected_chunk_ || len > proto::CHUNK_SIZE) {
        return proto::STATUS_ERR_INVALID_ARGS;
    }
    if (write_total_bytes_ > 0xFFFF0000UL - len) {
        abort_active_write();
        return proto::STATUS_ERR_INVALID_ARGS;
    }

    if (io_task_ && write_free_q_ && write_work_q_) {
        StatusLed::pulse_async(25);
        WriteSlot* slot = nullptr;
        if (xQueueReceive(write_free_q_, &slot, pdMS_TO_TICKS(5000)) != pdTRUE || !slot) {
            abort_active_write();
            return proto::STATUS_ERR_IO;
        }
        if (write_err_ != proto::STATUS_OK) {
            xQueueSend(write_free_q_, &slot, 0);
            proto::Status err = write_err_;
            abort_active_write();
            return err;
        }
        slot->file_id = file_id;
        slot->chunk_idx = chunk_idx;
        slot->len = len;
        if (len > 0) {
            memcpy(slot->data, data, len);
        }
        portENTER_CRITICAL(&io_spinlock_);
        write_pending_++;
        portEXIT_CRITICAL(&io_spinlock_);
        xQueueSend(write_work_q_, &slot, portMAX_DELAY);
    } else {
        proto::Status st = encrypt_and_write_chunk(file_id, chunk_idx, data, len);
        if (st != proto::STATUS_OK) {
            abort_active_write();
            return st;
        }
    }

    write_expected_chunk_++;
    write_total_bytes_ += len;
    return proto::STATUS_OK;
}

proto::Status VaultStorage::write_end(uint32_t file_id, uint32_t total_size) {
    if (state_ != proto::STATE_UNLOCKED) return proto::STATUS_ERR_LOCKED;
    if (!write_active_ || write_file_id_ != file_id || total_size != write_total_bytes_) {
        abort_active_write();
        return proto::STATUS_ERR_INVALID_ARGS;
    }

    // Wait for Core 0 to finish encrypting and writing the last queued chunk(s)
    drain_write_pipeline();
    if (write_err_ != proto::STATUS_OK) {
        proto::Status err = write_err_;
        abort_active_write();
        return err;
    }

    SdActivityLed led;
    write_file_.flush();
    write_file_.close();

    std::string tmp_path = data_file_path(file_id, true);
    std::string final_path = data_file_path(file_id, false);
    if (SD_MMC.exists(final_path.c_str())) {
        SD_MMC.remove(final_path.c_str());
    }
    if (!SD_MMC.rename(tmp_path.c_str(), final_path.c_str())) {
        SD_MMC.remove(tmp_path.c_str());
        write_active_ = false;
        return proto::STATUS_ERR_IO;
    }

    uint64_t new_disk = estimate_encrypted_size(total_size);
    int existing = find_entry_by_path(write_path_);
    if (existing >= 0) {
        uint64_t old_disk = estimate_encrypted_size(index_[existing].size);
        index_[existing].size = total_size;
        index_[existing].mode = write_mode_;
        index_[existing].mtime = write_mtime_;
        adjust_cached_usage(static_cast<int64_t>(new_disk) - static_cast<int64_t>(old_disk));
    } else {
        VaultEntry e;
        e.id = file_id;
        e.is_dir = false;
        e.mode = write_mode_;
        e.size = total_size;
        e.mtime = write_mtime_;
        e.path = write_path_;
        index_.push_back(std::move(e));
        adjust_cached_usage(static_cast<int64_t>(new_disk));
    }

    write_active_ = false;
    write_file_id_ = 0;
    write_path_.clear();
    crypto::zeroize(write_base_nonce_, sizeof(write_base_nonce_));

    return save_index() ? proto::STATUS_OK : proto::STATUS_ERR_IO;
}

proto::Status VaultStorage::mkdir_entry(const std::string& path, uint32_t mode, uint64_t mtime) {
    if (state_ != proto::STATE_UNLOCKED) return proto::STATUS_ERR_LOCKED;
    if (!is_valid_vault_path(path)) return proto::STATUS_ERR_INVALID_ARGS;
    if (find_entry_by_path(path) >= 0) return proto::STATUS_ERR_ALREADY_EXISTS;

    VaultEntry e;
    e.id = 0;
    e.is_dir = true;
    e.mode = mode;
    e.size = 0;
    e.mtime = mtime;
    e.path = path;
    index_.push_back(std::move(e));
    return save_index() ? proto::STATUS_OK : proto::STATUS_ERR_IO;
}

proto::Status VaultStorage::delete_entry(const std::string& path) {
    if (state_ != proto::STATE_UNLOCKED) return proto::STATUS_ERR_LOCKED;
    int idx = find_entry_by_path(path);
    if (idx < 0) return proto::STATUS_ERR_NOT_FOUND;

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
    index_[idx].mode = mode;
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

    abort_active_write();
    close_read_cache();

    std::string prefix = vol_id + "/";
    std::vector<VaultEntry> kept;
    kept.reserve(index_.size());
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
