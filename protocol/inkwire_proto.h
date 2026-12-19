/* Inkwire wire protocol v0.1 — constants and fixed-size structs.
 * Normative description: docs/PROTOCOL.md. All fields little-endian, packed.
 * Variable-length parts (strings, arrays, payload data) follow the structs
 * as described in the doc. Readers must ignore trailing bytes they don't know.
 */
#ifndef INKWIRE_PROTO_H
#define INKWIRE_PROTO_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define INKW_MAGIC "INKW"
#define INKW_PROTO_MAJOR 0
#define INKW_PROTO_MINOR 1
#define INKW_DEFAULT_PORT 47820
#define INKW_MAX_PAYLOAD (32u * 1024u * 1024u)

#define INKW_AOA_MANUFACTURER "Inkwire"
#define INKW_AOA_MODEL "InkwireDesktop"
#define INKW_AOA_VERSION "0.1"

enum inkw_msg_type {
    INKW_HELLO_DEVICE = 0x0001,
    INKW_HELLO_HOST = 0x0002,
    INKW_CONFIGURE = 0x0003,
    INKW_CONFIGURE_ACK = 0x0004,
    INKW_PING = 0x0005,
    INKW_PONG = 0x0006,
    INKW_BYE = 0x0007,
    INKW_STATS = 0x0008,
    INKW_SET_REFRESH = 0x0009,
    INKW_PREFERENCES = 0x000A,
    INKW_DISPLAY_MODES = 0x000B,
    INKW_HOST_STATS = 0x000C,
    INKW_FRAME_BEGIN = 0x0010,
    INKW_TILE = 0x0011,
    INKW_PYROWAVE = 0x0012,
    INKW_FRAME_END = 0x0013,
    INKW_FRAME_ACK = 0x0014,
    INKW_FILL = 0x0015,
    INKW_COPY = 0x0016,
    INKW_HALF_TILE = 0x0017,
    INKW_TOUCH = 0x0020,
    INKW_PEN = 0x0021,
    INKW_KEY = 0x0022,
    INKW_DEVICE_EVENT = 0x0023,
    INKW_MOUSE = 0x0024,
    INKW_AUX_OFFER = 0x0030,
    INKW_AUX_HELLO = 0x0031,
    INKW_REFINE = 0x0032,
    INKW_AUX_PROMOTE = 0x0033,
    INKW_STRIPE = 0x0034,
    INKW_STRIPE_LATE = 0x0035,
};

enum inkw_codec_bits {
    INKW_CODEC_TILE_RAW = 1u << 0,
    INKW_CODEC_TILE_LZ4 = 1u << 1,
    INKW_CODEC_TILE_ZSTD = 1u << 2,
    INKW_CODEC_PYROWAVE_420 = 1u << 3,
    INKW_CODEC_PYROWAVE_444 = 1u << 4,
    INKW_CODEC_TILE_HALF = 1u << 5, /* HALF_TILE (PROTOCOL.md 5.10) */
    INKW_CODEC_TILE_GDIFF = 1u << 6, /* INKW_FMT_GDIFF tiles (PROTOCOL.md 5.3) */
};

enum inkw_input_caps {
    INKW_INPUT_TOUCH = 1u << 0,
    INKW_INPUT_PEN = 1u << 1,
    INKW_INPUT_PEN_PRESSURE = 1u << 2,
    INKW_INPUT_PEN_TILT = 1u << 3,
    INKW_INPUT_PEN_HOVER = 1u << 4,
    INKW_INPUT_PEN_ERASER = 1u << 5,
    INKW_INPUT_PEN_BUTTONS = 1u << 6,
    INKW_INPUT_KEYBOARD = 1u << 7,
    INKW_INPUT_MOUSE = 1u << 8,
};

enum inkw_tile_encoding { INKW_ENC_RAW = 0, INKW_ENC_LZ4 = 1, INKW_ENC_ZSTD = 2 };
/* GDIFF: planes G, R-G, B-G (mod 256), w*h bytes each; raw_len = w*h*3. */
enum inkw_tile_format { INKW_FMT_RGB888 = 0, INKW_FMT_GDIFF = 1 };
enum inkw_frame_flags { INKW_FRAME_FULL = 1u << 0 };

enum inkw_pen_tool { INKW_PEN_TOOL_NONE = 0, INKW_PEN_TOOL_PEN = 1, INKW_PEN_TOOL_ERASER = 2 };
enum inkw_pen_buttons {
    INKW_PEN_IN_RANGE = 1u << 0,
    INKW_PEN_TOUCHING = 1u << 1,
    INKW_PEN_BUTTON1 = 1u << 2,
    INKW_PEN_BUTTON2 = 1u << 3,
    INKW_PEN_BUTTON3 = 1u << 4,
};
enum inkw_touch_state { INKW_TOUCH_LIFTED = 0, INKW_TOUCH_DOWN = 1, INKW_TOUCH_CANCELLED = 2 };
enum inkw_device_event { INKW_DEV_BACKGROUND = 1, INKW_DEV_FOREGROUND = 2, INKW_DEV_ROTATED = 3 };
enum inkw_bye_reason {
    INKW_BYE_NORMAL = 0,
    INKW_BYE_USER = 1,
    INKW_BYE_VERSION = 2,
    INKW_BYE_ERROR = 3,
    INKW_BYE_HOST_SUSPEND = 4,
    INKW_BYE_REPLACED = 5,
};

/* PREFERENCES.preset (PROTOCOL.md 4.7). */
enum inkw_preset { INKW_PRESET_RESPONSIVENESS = 0, INKW_PRESET_QUALITY = 1 };
/* Prefer quality never steps below this (or the panel's lowest rate, if higher). */
#define INKW_QUALITY_MIN_REFRESH_MHZ 60000
/* PREFERENCES.flags (host to device only). */
enum inkw_pref_flags { INKW_PREF_PANEL_FOLLOWS = 1u << 0 };

/* Liveness (PROTOCOL.md 1.1). */
#define INKW_PING_INTERVAL_MS 1000
#define INKW_LINK_TIMEOUT_MS 3000
#define INKW_RECONNECT_GRACE_MS 30000
#define INKW_SLEEP_GRACE_MS 600000

#pragma pack(push, 1)

struct inkw_header {
    uint16_t type;
    uint16_t flags;
    uint32_t length;
};

/* Followed by uint32_t refresh_mhz[num_refresh], string name, string app_version. */
struct inkw_hello_device {
    char magic[4];
    uint16_t proto_major;
    uint16_t proto_minor;
    uint32_t panel_width;
    uint32_t panel_height;
    uint32_t physical_width_um;
    uint32_t physical_height_um;
    uint32_t codecs;
    uint32_t input_caps;
    uint16_t max_touch_points;
    uint16_t pen_max_tilt_deg;
    uint32_t max_rx_kbps;
    uint8_t num_refresh;
    uint8_t reserved[3];
};

/* Followed by string host_name, string host_version. */
struct inkw_hello_host {
    char magic[4];
    uint16_t proto_major;
    uint16_t proto_minor;
};

struct inkw_configure {
    uint32_t config_id;
    uint32_t width;
    uint32_t height;
    uint32_t refresh_mhz;
    uint32_t codecs;
    uint16_t tile_size;
    uint8_t color;
    uint8_t scale_mode;
    uint32_t link_budget_kbps;
};

struct inkw_configure_ack {
    uint32_t config_id;
    uint32_t status;
};

struct inkw_ping {
    uint32_t seq;
    uint32_t reserved;
    uint64_t host_us;
};

struct inkw_pong {
    uint32_t seq;
    uint32_t reserved;
    uint64_t host_us;
    uint64_t device_us;
};

/* SET_REFRESH: informational, the rate the host now streams at. The device
 * keeps its panel mode; the host follows the tablet's refresh. */
struct inkw_set_refresh {
    uint32_t refresh_mhz;
};

struct inkw_preferences {
    uint8_t preset; /* enum inkw_preset */
    uint8_t reserved[3];
};

/* DISPLAY_MODES: header below, then uint32_t refresh_mhz[num_refresh];
 * refresh_mhz[0] is the native target (also in HELLO_DEVICE). */
struct inkw_display_modes {
    uint8_t num_refresh;
    uint8_t reserved[3];
};

/* Receivers treat missing trailing fields as 0 and ignore extra ones. */
struct inkw_stats {
    uint32_t frames;
    uint32_t mean_decode_us;
    uint32_t max_decode_us;
    uint32_t refresh_mhz; /* panel's actual rate; also sent on change and after CONFIGURE */
    uint32_t frames_presented;
    uint32_t latency_mean_us; /* capture to present; 0 until the first HOST_STATS */
    uint32_t latency_max_us;
    uint32_t primary_rx_kbps;
    uint32_t aux_rx_kbps;
    /* GPU time of PyroWave decodes in this window, and the rect pixels they
       decoded (thousands): the host's 4:2:0 / 4:4:4 choice uses the ratio. */
    uint32_t pyrowave_gpu_us;
    uint32_t pyrowave_kpx;
};

struct inkw_host_stats {
    uint32_t primary_budget_kbps;
    uint32_t aux_budget_kbps;
    uint32_t rtt_us;
    uint32_t frames_captured;
    int64_t clock_offset_us; /* device clock minus host clock */
    uint32_t frames_sent;
    uint32_t frames_skipped;
    uint32_t encode_mean_us; /* capture to last byte queued */
    uint32_t input_mean_us;  /* device input time_us to host injection */
    uint32_t primary_tx_kbps;
    uint32_t aux_tx_kbps;
    uint32_t compressed_frames;
    uint32_t refresh_mhz;
    /* Mean per frame, µs (optional, added later): encoder CPU time, and the
       parts of it spent on pan search, lossless compression and PyroWave. */
    uint32_t encode_cpu_us;
    uint32_t pan_us;
    uint32_t lossless_us;
    uint32_t pyrowave_us;
};

struct inkw_frame_begin {
    uint32_t frame_id;
    uint32_t config_id;
    uint64_t capture_us;
    uint32_t num_updates;     /* TILE + PYROWAVE messages on this stream */
    uint32_t aux_updates;     /* sent as STRIPE over the aux stream (§8.3) */
    uint32_t aux_wait_us;     /* how long to wait for them after FRAME_END */
};

/* Followed by compressed data. */
struct inkw_tile {
    uint16_t x, y, w, h;
    uint8_t encoding;
    uint8_t format;
    uint16_t reserved;
    uint32_t raw_len;
};

/* Followed by num_packets x (uint32_t size, size bytes) PyroWave packets. */
struct inkw_pyrowave {
    uint16_t x, y, w, h;
    uint8_t chroma; /* 0 = 4:2:0, 1 = 4:4:4 */
    uint8_t reserved[3];
    uint32_t num_packets;
    /* Then num_packets x (uint32_t size, bytes), then the tile mask:
     * one bit per CONFIGURE tile the rect overlaps, row-major, LSB first,
     * ceil(n/8) bytes. Write only tiles whose bit is set. */
};

/* HALF_TILE (PROTOCOL.md 5.10): followed by sw*sh RGB888 half-res pixels
 * (compressed per encoding), the block (sx, sy, sw, sh) of the stream's
 * half-res grid; the device upscales it 2x with the fixed integer Lanczos-3
 * filter into the stream rect (x, y, w, h). Lossy until refined. */
struct inkw_half_tile {
    uint16_t x, y, w, h;
    uint8_t encoding;
    uint8_t format;
    uint16_t reserved;
    uint16_t sx, sy, sw, sh;
    uint32_t raw_len; /* sw * sh * 3 */
};
/* Filter taps for an odd stream pixel (half-res position i + 0.25): half
 * pixels i-2 .. i+3; even pixels mirror (i+2 .. i-3). Sum 256. */
#define INKW_HALF_WEIGHTS {8, -34, 228, 69, -17, 2}

/* COPY: move the device's own pixels (memmove semantics), applied in order
 * inside a frame. Used for lossless panning/scrolling. */
struct inkw_copy {
    uint16_t src_x, src_y, w, h;
    int16_t dx, dy;
};

struct inkw_frame_end {
    uint32_t frame_id;
    uint32_t bytes;
};

struct inkw_frame_ack {
    uint32_t frame_id;
    uint32_t aux_missing;     /* striped updates that missed the deadline */
    uint64_t received_us;
    uint64_t decoded_us;
    uint64_t presented_us;
    uint64_t aux_done_us;     /* when the last striped update arrived, 0 = none */
};

struct inkw_touch_contact {
    uint16_t id;
    uint8_t state;
    uint8_t reserved;
    float x, y;
    float pressure;
    float major;
};

/* Followed by struct inkw_touch_contact[count]. */
struct inkw_touch {
    uint64_t time_us;
    uint8_t count;
    uint8_t reserved[3];
};

struct inkw_pen {
    uint64_t time_us;
    uint8_t tool;
    uint8_t buttons;
    uint16_t reserved;
    float x, y;
    float pressure;
    float tilt_x_deg;
    float tilt_y_deg;
    float distance;
    float rotation_deg;
};

struct inkw_key {
    uint64_t time_us;
    uint32_t code;
    uint8_t pressed;
};

enum inkw_mouse_buttons {
    INKW_MOUSE_LEFT = 1u << 0,
    INKW_MOUSE_RIGHT = 1u << 1,
    INKW_MOUSE_MIDDLE = 1u << 2,
    INKW_MOUSE_BACK = 1u << 3,
    INKW_MOUSE_FORWARD = 1u << 4,
};

/* Relative motion in mouse counts; wheels in notches (fractions allowed),
 * positive = up / right. */
struct inkw_mouse {
    uint64_t time_us;
    uint8_t buttons;
    uint8_t reserved[3];
    float dx;
    float dy;
    float wheel_v;
    float wheel_h;
};

struct inkw_device_event_msg {
    uint32_t kind;
};

/* Followed by string addresses. */
struct inkw_aux_offer {
    uint16_t port;
    uint16_t reserved;
    uint8_t token[16];
};

struct inkw_aux_hello {
    uint8_t token[16];
};

/* Followed by struct inkw_tile + data. */
struct inkw_refine {
    uint32_t base_frame_id;
    uint32_t config_id;
};

/* STRIPE (aux, §8.3): followed by one whole TILE or PYROWAVE message
 * (inkw_header + payload) belonging to frame_id. */
struct inkw_stripe {
    uint32_t frame_id;
    uint32_t config_id;
};

/* FRAME_ACK header flags */
#define INKW_ACK_REPORTS_LATE 0x0001u /* late STRIPEs of this frame get STRIPE_LATE */

struct inkw_stripe_late {
    uint32_t frame_id;
    uint8_t applied;          /* 1 = shown, 0 = dropped */
    uint8_t reserved[3];
};

#pragma pack(pop)

#ifdef __cplusplus
}
#endif

#endif /* INKWIRE_PROTO_H */
