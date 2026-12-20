<p align="center">
  <img src="assets/esp-vault.svg" alt="ESP-Vault Logo" width="128" height="128" />
</p>

<h1 align="center">ESP-Vault</h1>

<p align="center">
  <strong>Hardware-bound encrypted microSD vault &amp; Linux FUSE Manager powered by ESP32-CAM AI-Thinker.</strong>
</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-MIT-10B981.svg" alt="MIT License"></a>
  <img src="https://img.shields.io/badge/Host-Rust%20%2B%20egui%20%2B%20FUSE-F97316.svg" alt="Rust + egui + FUSE">
  <img src="https://img.shields.io/badge/Firmware-ESP32--CAM%20(Arduino)-3B82F6.svg" alt="ESP32-CAM Firmware">
</p>

> [!WARNING]
> **AI-Assisted Project Disclaimer:** This project (firmware, FUSE driver, GUI manager, and documentation) was created with the assistance of Artificial Intelligence. Although security best practices (AES-256-GCM, PBKDF2-HMAC-SHA256, `zeroize`, `SO_PEERCRED`) were applied, **the code has not undergone a formal third-party cryptographic audit**. Review the source code yourself before trusting it with mission-critical production secrets, and always keep an offline backup of your SSH keys.

---

**ESP-Vault** turns an inexpensive **ESP32-CAM AI-Thinker** board with a microSD card into a hardware encrypted USB key-vault for Linux (ideal for SSH keys, GPG keys, `.env` secrets, and credentials).

When you plug in the module (or boot your PC with it connected), the background driver daemon detects the ESP32-CAM automatically, opens a sleek **Unlock Prompt** dialog, verifies your master password on the microcontroller, and mounts the decrypted vault as a native Linux directory (e.g. `~/.ssh/esp-vault`) via **FUSE** for a configurable session duration.

Decrypted files **never touch your PC's disk** — they live strictly in zeroized RAM while mounted, and the microSD card only ever stores AES-256-GCM encrypted blocks and an encrypted filename index.

---

## ✨ Features

- **Zero-Hardcode Setup Wizard**: Set your master password interactively from the Manager — no passwords or keys are ever compiled into the firmware.
- **Hardware-Bound 2FA**: Key derivation combines your master password with a 256-bit hardware TRNG `pepper` stored inside ESP32 NVS (`esp_fill_random`). Reading the microSD card in another PC's card reader yields only encrypted blobs.
- **Envelope Encryption (`AES-256-GCM` + `PBKDF2-HMAC-SHA256`)**:
  - 60,000 PBKDF2 iterations on ESP32 hardware SHA-256 with precomputed HMAC midstates + persistent NVS anti-bruteforce counter (survives board resets, capped 2.5s penalty).
  - Instant password changes (re-wraps the 256-bit DEK in `/vault.hdr` without re-encrypting files).
  - Encrypted metadata index (`/vault/index.enc`) hides filenames, folder hierarchy, and sizes on the FAT32 microSD card.
- **Fast Serial & SD Transfer**: `921.6 Kbaud` UART (with automatic `1.5 Mbaud` legacy negotiation & frame retransmission), 40 MHz 1-bit `SD_MMC`, 8 KB authenticated chunks, non-blocking SD activity LED (`GPIO 33`), and fast FAT32 formatting (`f_mkfs` in 1–2s).
- **Automatic COM Port Discovery with Caching**:
  - Scans `/dev/ttyUSB*` and `/dev/ttyACM*`, caches the detected ESP-Vault port, and shows the resolved device address in the Manager.
  - Manual port override is also available in Settings.
- **Background Driver Daemon (`esp-vaultd.service`) & Auto-Mount**:
  - Runs as a `systemd --user` service starting automatically at login.
  - Detects ESP32-CAM at boot and on USB hotplug, pops up the **Unlock Prompt** window, mounts FUSE (`0700` permissions, zero `/etc/fuse.conf` edits required), and automatically unmounts & locks when the session timer expires or USB is unplugged.
  - Secured with `0600` Unix domain socket + Linux `SO_PEERCRED` UID verification.

---

## 📋 Step-by-Step Installation Guide

### Step 1: Hardware Preparation
You will need:
1. **ESP32-CAM AI-Thinker** board + **ESP32-CAM-MB** USB programmer (or an external 3.3V/5V USB–UART adapter).
2. A **microSD card** formatted as **FAT32** (up to 32 GB recommended), inserted into the ESP32-CAM slot.
3. *(Optional)* A **2-LED WS2812B RGB strip** for the classic live status indication, split into TX/RX activity (smooth colour crossfades & breathing via ESP32 hardware RMT):
   - **`5V` (VCC)** → ESP32-CAM **`5V`**
   - **`GND`** → ESP32-CAM **`GND`**
   - **`DIN`** → ESP32-CAM **`GPIO 12`** (`IO12`, optional 330 Ω series resistor; **add a 10 kΩ pull-down from DIN to GND** so GPIO12 stays LOW at reset — it is a boot strapping pin)
   - **LED 1 (index 0 — TX / PC Link)**: classic PC-link breathing — Electric Cyan-Blue = connected to PC daemon, Warm Amber/Red = waiting/disconnected. Additionally flashes bright cyan-blue whenever ESP32 transmits UART data to the PC.
   - **LED 2 (index 1 — RX / Vault Status)**: classic vault-status breathing — Crimson = no SD, Violet = uninitialized, Ruby Red/Amber = locked, Sky Blue = verifying password, Emerald Green = unlocked, Scarlet = wrong password. Additionally flashes bright emerald green whenever ESP32 receives UART data from the PC.
   - TX/RX flash duration follows the real wire time of each frame at the current baud rate; daemon keepalive frames are silent, so idle shows only the smooth breathing indication.
   - Both LEDs show a fast magenta heartbeat during the 5 s Flash-Mode hold and a calm violet-magenta wave while waiting for `esp-vault flash`.

   The **built-in red LED (`GPIO 33`)** keeps its classic event-only role (hardware LEDC PWM for smooth edges): short blinks on boot, lock/unlock, format and password change; no continuous pulsing.
4. *(Optional)* An **external hardware push-button** (momentary push-button, no resistor needed):
   - Wire between **`GPIO 16` (`IO16`)** and **`GND`** on ESP32-CAM.
   - **Short click**: open the OLED menu / move to the next item in the menu.
   - **Hold 1 s** (while the menu is open): activate the selected item.
   - **Double click**: lock storage immediately (wipe key, arm FUSE gatekeepers, `< 1s`).
   - **Hold 5 s** (menu closed, fallback): enter USB Flash Mode; Flash Mode is also available as a menu item.
5. *(Optional)* **0.96" SSD1306 or 1.3" SH1106 I2C OLED (128×64)** — live dashboard, menu, animations and GIF gallery:
   - Wire **`VCC` → 3V3**, **`GND` → GND**, **`SDA` → GPIO 13 (`IO13`)**, **`SCL` → GPIO 0 (`IO0`)**. On the AI-Thinker 16-pin header IO32 is NOT exposed; IO13 is SD DATA3 (free in 1-bit SD mode, has an onboard 47 kΩ pull-up) and IO0 is the boot strapping pin (must be HIGH at boot — satisfied by the OLED pull-ups; never pull it low externally at power-on). Most modules already have I2C pull-ups; otherwise add 4.7 kΩ resistors to 3.3 V.
   - Because IO13 is used for OLED SDA, WS2812 `DIN` moves to **GPIO 12** (`IO12`). Do not use IO12 for anything pulled HIGH at reset; if you don't use the WS2812 strip, simply leave IO12 unconnected.
   - Firmware auto-probes I2C addresses `0x3C`/`0x3D` and supports **SSD1306** and **SH1106** (switchable in the on-device menu or from the PC constructor). I2C pins and WS2812 pin can be changed via PlatformIO build flags `-DDISPLAY_SDA_PIN=… -DDISPLAY_SCL_PIN=… -DWS2812_PIN=…`.
   - The dashboard shows full/free/used microSD volume, live host read/write speed (UART TX/RX) and animated graphs. Everything shown is customizable from the **OLED Display** tab in the manager: live WYSIWYG constructor (drag/resize widgets, presets, panel type, contrast, invert, idle slideshow timeout) and a gallery converter for PNG/JPEG/WebP/BMP/GIF (fit, brightness, contrast, threshold, invert, Floyd–Steinberg / Atkinson / Bayer 4×4 / threshold dithering, FPS, frame limit) uploaded to the 1.4 MB LittleFS partition. Gallery assets and settings remain available even when the vault is locked.
   - On-device menu items: **Gallery · Lock Vault · Flash Mode · Contrast · LED Bright · Panel · Exit**.

### Step 2: Install System Dependencies (Linux)
Make sure **Rust**, **FUSE3**, and **PlatformIO** are installed:

- **Fedora**:
  ```bash
  sudo dnf install fuse3 gcc pkg-config
  ```
- **Ubuntu / Debian**:
  ```bash
  sudo apt update && sudo apt install fuse3 build-essential pkg-config
  ```
- **Arch Linux**:
  ```bash
  sudo pacman -S fuse3 base-devel pkgconf
  ```
- **Rust** (if not installed):
  ```bash
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
  ```
- **PlatformIO CLI** (to compile & flash ESP32 firmware):
  ```bash
  pip install --user platformio
  ```

### Step 3: Clone the Repository
```bash
git clone https://github.com/omni-devel/esp-vault.git
cd esp-vault
```

### Step 4: Allow Non-Root USB Serial Access (One-Time)
Install the included `udev` rule so Linux allows your user to open `/dev/ttyUSB*` without `sudo`:

```bash
sudo cp udev/70-esp-vault.rules /etc/udev/rules.d/
sudo udevadm control --reload-rules
sudo udevadm trigger -s tty
```
*(Why `70-`? On `systemd` distros like Fedora, `73-seat-late.rules` processes `TAG+="uaccess"`, so the rule number must be `< 73`.)*

Verify permissions (you should see a `+` sign at the end of `crw-rw----+`):
```bash
ls -la /dev/ttyUSB*
```

### Step 5: Flash the ESP32-CAM Firmware
Plug in your ESP32-CAM (check which `/dev/ttyUSB*` port appeared, e.g. `/dev/ttyUSB0` or `/dev/ttyUSB1`):

```bash
cd firmware
pio run -t upload --upload-port /dev/ttyUSB1
cd ..
```
> **Note:** If you are reflashing a board while `esp-vaultd.service` is already running, stop the daemon first:
> ```bash
> systemctl --user stop esp-vaultd.service
> pio run -d firmware -t upload --upload-port /dev/ttyUSB1
> systemctl --user start esp-vaultd.service
> ```
> After booting, the built-in red LED on the back of the ESP32-CAM (`GPIO 33`) blinks twice.

### Step 6: Build & Install ESP-Vault Manager + Background Driver
Build the optimized release binary and install it into your desktop environment:

```bash
cargo build --release
./target/release/esp-vault install
```
This automatically installs:
- **Binary**: `~/.local/bin/esp-vault`
- **Desktop Launcher**: `~/.local/share/applications/esp-vault.desktop`
- **SVG Icon**: `~/.local/share/icons/hicolor/scalable/apps/esp-vault.svg`
- **Auto-Mount Background Service**: `~/.config/systemd/user/esp-vaultd.service` (enabled and started)

### Step 7: Initial Setup Wizard
1. Open **ESP-Vault Manager** from your application launcher (or run `~/.local/bin/esp-vault`).
2. Your ESP32-CAM is detected automatically. On an uninitialized microSD card, the **Initial Setup Wizard** opens automatically:
   - Choose a strong **Master Password** (12+ characters recommended).
   - Select your **Mount Directory** (default: `~/.ssh/esp-vault`).
   - Click **Initialize Vault** — your encrypted vault is created and mounted immediately!

---

## 🔑 Using with OpenSSH

```bash
# Generate a new SSH key directly inside the encrypted ESP32-CAM vault
ssh-keygen -t ed25519 -f ~/.ssh/esp-vault/id_ed25519

# Or copy an existing key with strict permissions
cp ~/.ssh/id_ed25519 ~/.ssh/esp-vault/
chmod 600 ~/.ssh/esp-vault/id_ed25519

# Connect using your hardware-backed key
ssh -i ~/.ssh/esp-vault/id_ed25519 user@example.com
```

Add to `~/.ssh/config`:
```sshconfig
Host prod
    HostName 10.0.0.10
    User admin
    IdentityFile ~/.ssh/esp-vault/id_ed25519
```

---

## 🖥 CLI Reference

```bash
esp-vault                  # Launch ESP-Vault Manager GUI
esp-vault install          # Install binary, SVG icon, .desktop & systemd user daemon
esp-vault uninstall        # Remove system installation & stop daemon
esp-vault daemon           # Run background auto-discovery & hotplug daemon
esp-vault unlock-prompt    # Open standalone password unlock dialog
esp-vault discover         # Auto-discover ESP-Vault across all COM ports
esp-vault ports            # List available serial ports
esp-vault status           # Show device, SD card & vault status
esp-vault init             # Initialize vault (prompts password securely without echo)
esp-vault mount            # Unlock & mount vault (prompts password securely)
esp-vault change-password  # Rotate master password (prompts passwords securely)
esp-vault format --yes     # Quick FAT32 format & reset vault
```

---

## 🏗 Project Structure

```text
esp-vault/
├── assets/
│   └── esp-vault.svg          # Vector application logo
├── firmware/                  # ESP32-CAM AI-Thinker firmware (PlatformIO / Arduino)
│   ├── platformio.ini
│   └── src/
│       ├── main.cpp           # Binary UART command dispatcher
│       ├── protocol.{h,cpp}   # Framed serial protocol (921.6 Kbaud) + table IEEE CRC-32
│       ├── crypto.{h,cpp}     # TRNG, NVS pepper/fails, PBKDF2-HMAC-SHA256, AES-256-GCM
│       ├── storage.{h,cpp}    # 1-bit SD_MMC, encrypted index, 8 KB chunks & f_mkfs
│       ├── led.h              # Built-in red LED (GPIO 33) event-blink engine via LEDC PWM
│       ├── ws2812.h           # Hardware RMT WS2812B: classic status breathing + TX/RX flashes (GPIO 13)
│       ├── display.{h,cpp}    # SSD1306/SH1106 I2C OLED, widgets, menu, animations, gallery, LittleFS
│       ├── display_font.h     # Classic 5x7 bitmap font for the OLED
│       ├── io_stats.h         # Lock-free UART byte counters for live read/write speed
│       └── button.h           # Debounced external button (GPIO 16 -> GND)
├── host/
│   ├── esp-vault-core/        # Serial protocol, display config schema, PortCache, config & IPC
│   ├── esp-vault-fuse/        # Pure-Rust FUSE driver (fuser, no libfuse3-dev needed)
│   └── esp-vault-app/         # egui Manager (incl. OLED constructor), Unlock Prompt, Daemon, CLI
├── udev/
│   └── 70-esp-vault.rules     # Non-root USB serial udev rules
├── Cargo.toml
└── LICENSE
```

---

## ❓ Troubleshooting

- **`Could not open /dev/ttyUSB1` when flashing**: Stop the background daemon first (`systemctl --user stop esp-vaultd.service`) because it holds the serial port exclusively.
- **No permission on `/dev/ttyUSB*`**: Re-apply `udev/70-esp-vault.rules` (Step 4) and unplug/replug the USB cable.
- **View background daemon logs**:
  ```bash
  journalctl --user -u esp-vaultd.service -f
  ```
- **Hardware security note**: For protection against physical flash dumps (`esptool.py read_flash`), enable **ESP32 Flash Encryption** via ESP-IDF / `espefuse.py` and use a strong 12+ character master password.

---

## 📄 License

Distributed under the [MIT License](LICENSE).
