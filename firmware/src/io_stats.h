#pragma once
#include <stdint.h>

// Lock-free UART traffic counters shared by protocol.cpp (producer) and display.h (consumer).
// TX bytes = ESP32 -> host (host file reads), RX bytes = host -> ESP32 (host file writes).
struct IoCounters {
    volatile uint32_t rx_bytes;
    volatile uint32_t tx_bytes;
};

inline IoCounters& io_counters() {
    static IoCounters c = {0, 0};
    return c;
}

inline void io_add_rx(uint32_t n) { io_counters().rx_bytes += n; }
inline void io_add_tx(uint32_t n) { io_counters().tx_bytes += n; }
