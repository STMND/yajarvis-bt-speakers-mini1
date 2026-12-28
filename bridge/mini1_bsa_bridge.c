/*
 * 32-bit ARMhf helper bridge for Yandex Station Mini 1 (YNDX-0004).
 *
 * Bridges the ARM64 YaJarvis Rust plugin to Mini 1's 32-bit Broadcom BSA
 * stack (/system/workdir/lib/libbsa.so) and 32-bit ALSA userland
 * (/system/vendor/quasar/libs/libasound.so.2) via dlopen — zero BlueZ/D-Bus.
 *
 * Subcommands:
 *   mini1-bsa-bridge bsa <pcm_sock_path>
 *   mini1-bsa-bridge play <alsa_device> <sample_rate>
 *   mini1-bsa-bridge master [0..32]
 *   mini1-bsa-bridge probe <alsa_device>
 */

#define _GNU_SOURCE
#include <arpa/inet.h>
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <signal.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ipc.h>
#include <sys/select.h>
#include <sys/sem.h>
#include <sys/shm.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>

/* ============================================================================
 * Broadcom BSA ABI definitions verified against YNDX-0004 libbsa.so
 * ==========================================================================*/

typedef int16_t bsa_status_t;
typedef uint8_t bd_addr_t[6];

#define BSA_SUCCESS                     0

#define BSA_MGT_DISCONNECT_EVT          0
#define BSA_MGT_STATUS_EVT              1

#define BSA_DISC_NEW_EVT                0
#define BSA_DISC_CMPL_EVT               1
#define BSA_DISC_DEV_INFO_EVT           2
#define BSA_DISC_REMOTE_NAME_EVT        3

#define BSA_DM_GENERAL_INQUIRY          1
#define BSA_DISC_UPDATE_END             0
#define BSA_DISC_UPDATE_ANY             1

#define BSA_SEC_LINK_UP_EVT             0
#define BSA_SEC_LINK_DOWN_EVT           1
#define BSA_SEC_PIN_REQ_EVT             2
#define BSA_SEC_AUTH_CMPL_EVT           3
#define BSA_SEC_BOND_CANCEL_CMPL_EVT    4
#define BSA_SEC_AUTHORIZE_EVT           5
#define BSA_SEC_SP_CFM_REQ_EVT          6

#define BSA_SEC_IO_CAP_NONE             3
#define BSA_SEC_AUTH_PERM               2
#define BSA_A2DP_SERVICE_MASK           0x00010000u
#define BSA_AVRCP_SERVICE_MASK          0x00020000u

#define BSA_AV_OPEN_EVT                 0
#define BSA_AV_CLOSE_EVT                1
#define BSA_AV_START_EVT                2
#define BSA_AV_STOP_EVT                 3
#define BSA_AV_RC_OPEN_EVT              4
#define BSA_AV_RC_CLOSE_EVT             5
#define BSA_AV_VENDOR_RSP_EVT           9
#define BSA_AV_PENDING_EVT              16
#define BSA_AV_DELAY_RPT_EVT            20

#define BSA_AV_CHNL_AUDIO               0x40
#define BSA_AV_CODEC_PCM                0x05
#define BSA_AV_FEEDING_ASYNCHRONOUS     0
#define BSA_AV_FEEDING_SYNCHRONOUS      1

#define BSA_AV_FEAT_RCTG                0x0001
#define BSA_AV_FEAT_RCCT                0x0002
#define BSA_AV_FEAT_VENDOR              0x0008
#define BSA_AV_FEAT_METADATA            0x0040

#define BSA_AV_CMD_CTRL                 0
#define AVRC_PDU_SET_ABSOLUTE_VOLUME    0x50
#define AVRC_RSP_ACCEPT                 9
#define AVRC_RSP_INTERIM                15

#define UIPC_CH_ID_BAD                  0xFF
#define UIPC_WRITE_BLOCK                3
#define UIPC_WRITE_NONBLOCK             4
#define UIPC_READ_ERROR                 10
#define UIPC_ENOMEM                     1

typedef void (*bsa_mgt_cback_t)(uint8_t event, void *p_data);
typedef void (*bsa_disc_cback_t)(int event, void *p_data);
typedef void (*bsa_sec_cback_t)(int event, void *p_data);
typedef void (*bsa_av_cback_t)(uint8_t event, void *p_data);

typedef struct {
    char uipc_path[100];
    bsa_mgt_cback_t callback;
} bsa_mgt_open_t;

typedef struct {
    int dummy;
} bsa_mgt_close_t;

typedef struct {
    uint32_t config_mask;
    uint8_t enable;
    uint8_t discoverable;
    uint8_t connectable;
    bd_addr_t bd_addr;
    char name[249];
    uint8_t class_of_device[3];
    uint8_t first_disabled_channel;
    uint8_t last_disabled_channel;
    uint8_t _reserved[720 - 267];
} bsa_dm_config_t;

typedef struct {
    int duration;
    bsa_disc_cback_t cback;
    int nb_devices;
    uint8_t filter_type;
    uint8_t filter_cond[6];
    uint8_t _pad0;
    uint32_t services;
    uint8_t mode;
    uint8_t device_info;
    uint8_t brcm_filter;
    uint8_t skip_name_request;
    uint8_t update;
    int8_t inq_tx_power;
    uint8_t _pad1[2];
} bsa_disc_start_t;

typedef struct {
    int dummy;
} bsa_disc_abort_t;

typedef struct {
    bd_addr_t bd_addr;
    uint8_t class_of_device[3];
    char name[249];
    uint8_t _pad0[2];
    int rssi;
    uint32_t services;
    uint8_t _rest[524 - 268];
} bsa_disc_new_msg_t;

typedef struct {
    uint8_t simple_pairing_io_cap;
    uint8_t _pad0[3];
    bsa_sec_cback_t sec_cback;
    uint8_t ssp_debug;
    uint8_t _pad1[3];
} bsa_sec_set_security_t;

typedef struct {
    bd_addr_t bd_addr;
} bsa_sec_bond_t;

typedef struct {
    bd_addr_t bd_addr;
    uint8_t accept;
} bsa_sec_sp_cfm_reply_t;

typedef struct {
    bd_addr_t bd_addr;
    uint8_t pin_code[16];
    uint8_t pin_len;
    uint8_t _rest[9];
} bsa_sec_pin_code_reply_t;

typedef struct {
    bd_addr_t bd_addr;
    uint8_t trusted_service;
    uint8_t auth;
} bsa_sec_auth_reply_t;

typedef struct {
    bd_addr_t bd_addr;
    uint8_t class_of_device[3];
    uint8_t link_key[16];
    uint8_t link_key_present;
    uint8_t _pad0[2];
    uint32_t trusted_services;
    uint8_t is_trusted;
    uint8_t key_type;
    uint8_t io_cap;
    char bd_name[249];
    uint8_t features[8];
    uint8_t ble_addr_type;
    uint8_t device_type;
    uint8_t _rest[384 - 294];
} bsa_sec_add_dev_t;

typedef struct {
    bd_addr_t bd_addr;
    char bd_name[249];
    uint8_t key_present;
    uint8_t key[16];
    uint8_t key_type;
    uint8_t success;
    uint8_t fail_reason;
} bsa_sec_auth_cmpl_t;

typedef struct {
    bd_addr_t bd_addr;
    char bd_name[249];
    uint8_t service;
} bsa_sec_authorize_t;

typedef struct {
    bd_addr_t bd_addr;
    uint8_t status;
} bsa_sec_link_down_t;

typedef struct {
    uint8_t sec_mask;
    uint8_t _pad0;
    uint16_t features;
    uint8_t aptx_caps[11];
    uint8_t sec_caps[11];
    uint8_t _pad1[2];
    bsa_av_cback_t p_cback;
} bsa_av_enable_t;

typedef struct {
    uint16_t dummy;
} bsa_av_disable_t;

typedef struct {
    uint8_t channel;
    uint8_t lt_addr;
    uint8_t handle;
    uint8_t uipc_channel;
    char service_name[128];
} bsa_av_register_t;

typedef struct {
    uint8_t handle;
} bsa_av_deregister_t;

typedef struct {
    bd_addr_t bd_addr;
    uint8_t handle;
    uint8_t use_rc;
    uint8_t sec_mask;
} bsa_av_open_t;

typedef struct {
    uint8_t handle;
} bsa_av_close_t;

typedef struct {
    uint8_t format;
    uint8_t _pad0[3];
    uint16_t sampling_freq;
    uint16_t num_channel;
    uint8_t bit_per_sample;
    uint8_t _cfg_pad[7];
    uint8_t feeding_mode;
    uint8_t _pad1[3];
    uint32_t latency;
    uint16_t cp_id;
    uint8_t scmst_flag;
    uint8_t uipc_channel;
} bsa_av_start_t;

typedef struct {
    uint8_t pause;
    uint8_t uipc_channel;
} bsa_av_stop_t;

typedef struct {
    uint8_t rc_handle;
    uint8_t ctype;
    uint8_t label;
    uint8_t data[502];
    uint8_t _pad0;
    uint16_t length;
} bsa_av_ven_cmd_t;

typedef struct {
    bsa_status_t status;
    uint8_t channel;
    uint8_t handle;
    bd_addr_t bd_addr;
    uint8_t cp_supported;
    uint8_t aptx_supported;
    uint8_t aptx_cp_supported;
    uint8_t sec_supported;
} bsa_av_open_msg_t;

typedef struct {
    bsa_status_t status;
    uint8_t channel;
    uint8_t handle;
} bsa_av_close_msg_t;

typedef struct {
    bsa_status_t status;
    uint8_t channel;
    uint8_t uipc_channel;
    uint8_t format;
    uint8_t _pad0[3];
    uint16_t sampling_freq;
    uint16_t num_channel;
    uint8_t bit_per_sample;
} bsa_av_start_msg_t;

typedef struct {
    bsa_status_t status;
    uint8_t channel;
    uint8_t pause;
    uint8_t uipc_channel;
} bsa_av_stop_msg_t;

typedef struct {
    bsa_status_t status;
    uint8_t rc_handle;
    uint8_t _pad0;
    uint16_t peer_features;
    bd_addr_t peer_addr;
} bsa_av_rc_open_msg_t;

typedef struct {
    uint8_t rc_handle;
    bd_addr_t peer_addr;
} bsa_av_rc_close_msg_t;

typedef struct {
    uint8_t rc_handle;
    uint8_t _pad0;
    uint16_t len;
    uint8_t label;
    uint8_t code;
    uint8_t _pad1[2];
    uint32_t company_id;
    uint8_t data[16];
} bsa_av_vendor_rsp_msg_t;

typedef struct {
    uint8_t channel;
    uint8_t handle;
    uint16_t delay;
} bsa_av_delay_msg_t;

/* Compile-time ABI guards matching disassembled YNDX-0004 libbsa.so (32-bit ARM). */
#if defined(__arm__)
_Static_assert(sizeof(bsa_mgt_open_t) == 104, "BSA_MgtOpen size mismatch");
_Static_assert(offsetof(bsa_mgt_open_t, callback) == 100, "BSA_MgtOpen callback offset mismatch");
_Static_assert(sizeof(bsa_dm_config_t) == 720, "BSA_DmConfig size mismatch");
_Static_assert(sizeof(bsa_disc_start_t) == 32, "BSA_DiscStart size mismatch");
_Static_assert(offsetof(bsa_disc_start_t, cback) == 4, "BSA_DiscStart cback offset mismatch");
_Static_assert(offsetof(bsa_disc_start_t, mode) == 24, "BSA_DiscStart mode offset mismatch");
_Static_assert(sizeof(bsa_disc_new_msg_t) == 524, "BSA_DiscNewMsg size mismatch");
_Static_assert(sizeof(bsa_sec_set_security_t) == 12, "BSA_SecSetSecurity size mismatch");
_Static_assert(sizeof(bsa_sec_sp_cfm_reply_t) == 7, "BSA_SecSpCfmReply size mismatch");
_Static_assert(sizeof(bsa_sec_pin_code_reply_t) == 32, "BSA_SecPinCodeReply size mismatch");
_Static_assert(offsetof(bsa_sec_pin_code_reply_t, pin_len) == 22, "BSA_SecPinCodeReply pin_len offset mismatch");
_Static_assert(sizeof(bsa_sec_auth_reply_t) == 8, "BSA_SecAuthReply size mismatch");
_Static_assert(sizeof(bsa_sec_add_dev_t) == 384, "BSA_SecAddDev size mismatch");
_Static_assert(offsetof(bsa_sec_add_dev_t, device_type) == 293, "BSA_SecAddDev device_type offset mismatch");
_Static_assert(sizeof(bsa_av_enable_t) == 32, "BSA_AvEnable size mismatch");
_Static_assert(offsetof(bsa_av_enable_t, p_cback) == 28, "BSA_AvEnable p_cback offset mismatch");
_Static_assert(sizeof(bsa_av_register_t) == 132, "BSA_AvRegister size mismatch");
_Static_assert(sizeof(bsa_av_open_t) == 9, "BSA_AvOpen size mismatch");
_Static_assert(sizeof(bsa_av_close_t) == 1, "BSA_AvClose size mismatch");
_Static_assert(sizeof(bsa_av_start_t) == 28, "BSA_AvStart size mismatch");
_Static_assert(offsetof(bsa_av_start_t, sampling_freq) == 4, "BSA_AvStart freq offset mismatch");
_Static_assert(offsetof(bsa_av_start_t, feeding_mode) == 16, "BSA_AvStart feeding_mode offset mismatch");
_Static_assert(offsetof(bsa_av_start_t, latency) == 20, "BSA_AvStart latency offset mismatch");
_Static_assert(sizeof(bsa_av_stop_t) == 2, "BSA_AvStop size mismatch");
_Static_assert(sizeof(bsa_av_ven_cmd_t) == 508, "BSA_AvVenCmd size mismatch");
_Static_assert(offsetof(bsa_av_rc_open_msg_t, peer_addr) == 6, "BSA_AvRcOpen peer_addr offset mismatch");
#endif

/* ============================================================================
 * Dynamic function pointers for libbsa.so
 * ==========================================================================*/

typedef struct {
    void *dl;
    bsa_status_t (*MgtOpenInit)(bsa_mgt_open_t *);
    bsa_status_t (*MgtOpen)(bsa_mgt_open_t *);
    bsa_status_t (*MgtCloseInit)(bsa_mgt_close_t *);
    bsa_status_t (*MgtClose)(bsa_mgt_close_t *);
    bsa_status_t (*DmGetConfigInit)(bsa_dm_config_t *);
    bsa_status_t (*DmGetConfig)(bsa_dm_config_t *);
    bsa_status_t (*DiscStartInit)(bsa_disc_start_t *);
    bsa_status_t (*DiscStart)(bsa_disc_start_t *);
    bsa_status_t (*DiscAbortInit)(bsa_disc_abort_t *);
    bsa_status_t (*DiscAbort)(bsa_disc_abort_t *);
    bsa_status_t (*SecSetSecurityInit)(bsa_sec_set_security_t *);
    bsa_status_t (*SecSetSecurity)(bsa_sec_set_security_t *);
    bsa_status_t (*SecBondInit)(bsa_sec_bond_t *);
    bsa_status_t (*SecBond)(bsa_sec_bond_t *);
    bsa_status_t (*SecSpCfmReplyInit)(bsa_sec_sp_cfm_reply_t *);
    bsa_status_t (*SecSpCfmReply)(bsa_sec_sp_cfm_reply_t *);
    bsa_status_t (*SecPinCodeReplyInit)(bsa_sec_pin_code_reply_t *);
    bsa_status_t (*SecPinCodeReply)(bsa_sec_pin_code_reply_t *);
    bsa_status_t (*SecAuthorizeReplyInit)(bsa_sec_auth_reply_t *);
    bsa_status_t (*SecAuthorizeReply)(bsa_sec_auth_reply_t *);
    bsa_status_t (*SecAddDeviceInit)(bsa_sec_add_dev_t *);
    bsa_status_t (*SecAddDevice)(bsa_sec_add_dev_t *);
    bsa_status_t (*SecRemoveDeviceInit)(bsa_sec_bond_t *);
    bsa_status_t (*SecRemoveDevice)(bsa_sec_bond_t *);
    bsa_status_t (*AvEnableInit)(bsa_av_enable_t *);
    bsa_status_t (*AvEnable)(bsa_av_enable_t *);
    bsa_status_t (*AvDisableInit)(bsa_av_disable_t *);
    bsa_status_t (*AvDisable)(bsa_av_disable_t *);
    bsa_status_t (*AvRegisterInit)(bsa_av_register_t *);
    bsa_status_t (*AvRegister)(bsa_av_register_t *);
    bsa_status_t (*AvDeregisterInit)(bsa_av_deregister_t *);
    bsa_status_t (*AvDeregister)(bsa_av_deregister_t *);
    bsa_status_t (*AvOpenInit)(bsa_av_open_t *);
    bsa_status_t (*AvOpen)(bsa_av_open_t *);
    bsa_status_t (*AvCloseInit)(bsa_av_close_t *);
    bsa_status_t (*AvClose)(bsa_av_close_t *);
    bsa_status_t (*AvStartInit)(bsa_av_start_t *);
    bsa_status_t (*AvStart)(bsa_av_start_t *);
    bsa_status_t (*AvStopInit)(bsa_av_stop_t *);
    bsa_status_t (*AvStop)(bsa_av_stop_t *);
    bsa_status_t (*AvVendorCmdInit)(bsa_av_ven_cmd_t *);
    bsa_status_t (*AvVendorCmd)(bsa_av_ven_cmd_t *);
    uint8_t (*UipcOpen)(uint8_t ch_id, void *p_cback);
    void (*UipcClose)(uint8_t ch_id);
    uint8_t (*UipcSend)(uint8_t ch_id, uint16_t msg_evt, uint8_t *p_buf, uint16_t msglen);
    uint8_t (*UipcIoctl)(uint8_t ch_id, uint32_t request, void *param);
} bsa_api_t;

static bsa_api_t g_bsa;
static pthread_mutex_t g_emit_mu = PTHREAD_MUTEX_INITIALIZER;
static int g_out_fd = STDOUT_FILENO;

static uint8_t g_av_handle = 0;
static uint8_t g_uipc_ch = UIPC_CH_ID_BAD;
static bool g_uipc_opened = false;
static uint8_t g_rc_handle = 0xFF;
static bool g_rc_open = false;
static uint8_t g_avrc_label = 1;
static volatile bool g_streaming = false;
static volatile bool g_quit = false;
static char g_pcm_sock_path[108] = {0};
static pthread_t g_pcm_thread;
static bool g_pcm_thread_started = false;

/* ============================================================================
 * Minimal JSON event writer & command parser helpers
 * ==========================================================================*/

static void emit_raw_line(const char *line) {
    pthread_mutex_lock(&g_emit_mu);
    size_t len = strlen(line);
    size_t pos = 0;
    while (pos < len) {
        ssize_t n = write(g_out_fd, line + pos, len - pos);
        if (n <= 0) {
            if (n < 0 && errno == EINTR) continue;
            break;
        }
        pos += (size_t)n;
    }
    if (len == 0 || line[len - 1] != '\n') {
        (void)!write(g_out_fd, "\n", 1);
    }
    pthread_mutex_unlock(&g_emit_mu);
}

static void emit_jsonf(const char *fmt, ...) {
    char buf[1536];
    va_list ap;
    va_start(ap, fmt);
    int n = vsnprintf(buf, sizeof(buf) - 1, fmt, ap);
    va_end(ap);
    if (n <= 0) return;
    if ((size_t)n >= sizeof(buf) - 1) n = (int)(sizeof(buf) - 2);
    buf[n] = '\n';
    buf[n + 1] = '\0';
    emit_raw_line(buf);
}

static void json_escape(const char *in, char *out, size_t out_sz) {
    size_t o = 0;
    for (size_t i = 0; in && in[i] && o + 6 < out_sz; ++i) {
        unsigned char c = (unsigned char)in[i];
        if (c == '"' || c == '\\') {
            out[o++] = '\\';
            out[o++] = (char)c;
        } else if (c < 0x20) {
            int n = snprintf(out + o, out_sz - o, "\\u%04x", c);
            if (n > 0) o += (size_t)n;
        } else {
            out[o++] = (char)c;
        }
    }
    out[o] = '\0';
}

static void fmt_mac(const bd_addr_t mac, char out[18]) {
    snprintf(out, 18, "%02X:%02X:%02X:%02X:%02X:%02X",
             mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]);
}

static void fmt_hex(const uint8_t *data, size_t len, char *out) {
    static const char hex[] = "0123456789ABCDEF";
    for (size_t i = 0; i < len; ++i) {
        out[i * 2] = hex[(data[i] >> 4) & 0x0F];
        out[i * 2 + 1] = hex[data[i] & 0x0F];
    }
    out[len * 2] = '\0';
}

static int hex_val(char c) {
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'f') return c - 'a' + 10;
    if (c >= 'A' && c <= 'F') return c - 'A' + 10;
    return -1;
}

static bool parse_mac(const char *s, bd_addr_t out) {
    int vals[12];
    int n = 0;
    for (; s && *s && n < 12; ++s) {
        int v = hex_val(*s);
        if (v >= 0) vals[n++] = v;
    }
    if (n != 12) return false;
    for (int i = 0; i < 6; ++i) out[i] = (uint8_t)((vals[i * 2] << 4) | vals[i * 2 + 1]);
    return true;
}

static bool parse_hex(const char *s, uint8_t *out, size_t bytes) {
    if (!s || strlen(s) < bytes * 2) return false;
    for (size_t i = 0; i < bytes; ++i) {
        int hi = hex_val(s[i * 2]);
        int lo = hex_val(s[i * 2 + 1]);
        if (hi < 0 || lo < 0) return false;
        out[i] = (uint8_t)((hi << 4) | lo);
    }
    return true;
}

static bool json_get_str(const char *json, const char *key, char *out, size_t out_sz) {
    char pat[64];
    snprintf(pat, sizeof(pat), "\"%s\"", key);
    const char *p = strstr(json, pat);
    if (!p) return false;
    p += strlen(pat);
    while (*p == ' ' || *p == '\t' || *p == ':') ++p;
    if (*p != '"') return false;
    ++p;
    size_t o = 0;
    while (*p && *p != '"' && o + 1 < out_sz) {
        if (*p == '\\' && p[1]) {
            ++p;
            out[o++] = *p++;
        } else {
            out[o++] = *p++;
        }
    }
    out[o] = '\0';
    return true;
}

static bool json_get_int(const char *json, const char *key, int *out) {
    char pat[64];
    snprintf(pat, sizeof(pat), "\"%s\"", key);
    const char *p = strstr(json, pat);
    if (!p) return false;
    p += strlen(pat);
    while (*p == ' ' || *p == '\t' || *p == ':') ++p;
    if (*p == 't') { *out = 1; return true; }
    if (*p == 'f') { *out = 0; return true; }
    char *end = NULL;
    long v = strtol(p, &end, 10);
    if (end == p) return false;
    *out = (int)v;
    return true;
}

/* ============================================================================
 * BSA Callbacks
 * ==========================================================================*/

static void on_mgt_event(uint8_t event, void *p_data) {
    if (event == BSA_MGT_DISCONNECT_EVT) {
        uint8_t reason = p_data ? *(uint8_t *)p_data : 0;
        g_streaming = false;
        emit_jsonf("{\"ev\":\"mgt_disconnect\",\"reason\":%u}", (unsigned)reason);
    } else if (event == BSA_MGT_STATUS_EVT) {
        uint8_t enable = p_data ? *(uint8_t *)p_data : 0;
        emit_jsonf("{\"ev\":\"mgt_status\",\"enable\":%s}", enable ? "true" : "false");
    }
}

static void on_disc_event(int event, void *p_data) {
    if (event == BSA_DISC_NEW_EVT && p_data) {
        const bsa_disc_new_msg_t *d = (const bsa_disc_new_msg_t *)p_data;
        char mac[18], cod[7], name_raw[250], name_esc[520];
        fmt_mac(d->bd_addr, mac);
        fmt_hex(d->class_of_device, 3, cod);
        memcpy(name_raw, d->name, 249);
        name_raw[249] = '\0';
        json_escape(name_raw, name_esc, sizeof(name_esc));
        emit_jsonf("{\"ev\":\"disc\",\"mac\":\"%s\",\"name\":\"%s\",\"cod\":\"%s\",\"rssi\":%d,\"services\":%u}",
                   mac, name_esc, cod, d->rssi, (unsigned)d->services);
    } else if (event == BSA_DISC_CMPL_EVT) {
        emit_jsonf("{\"ev\":\"disc_done\"}");
    }
}

static void on_sec_event(int event, void *p_data) {
    switch (event) {
    case BSA_SEC_LINK_UP_EVT:
        if (p_data) {
            char mac[18];
            fmt_mac((const uint8_t *)p_data, mac);
            emit_jsonf("{\"ev\":\"link_up\",\"mac\":\"%s\"}", mac);
        }
        break;
    case BSA_SEC_LINK_DOWN_EVT:
        if (p_data) {
            const bsa_sec_link_down_t *ld = (const bsa_sec_link_down_t *)p_data;
            char mac[18];
            fmt_mac(ld->bd_addr, mac);
            emit_jsonf("{\"ev\":\"link_down\",\"mac\":\"%s\",\"status\":%u}", mac, (unsigned)ld->status);
        }
        break;
    case BSA_SEC_SP_CFM_REQ_EVT:
        if (p_data && g_bsa.SecSpCfmReplyInit && g_bsa.SecSpCfmReply) {
            bsa_sec_sp_cfm_reply_t rep;
            g_bsa.SecSpCfmReplyInit(&rep);
            memcpy(rep.bd_addr, p_data, 6);
            rep.accept = 1;
            g_bsa.SecSpCfmReply(&rep);
        }
        break;
    case BSA_SEC_PIN_REQ_EVT:
        if (p_data && g_bsa.SecPinCodeReplyInit && g_bsa.SecPinCodeReply) {
            bsa_sec_pin_code_reply_t rep;
            g_bsa.SecPinCodeReplyInit(&rep);
            memcpy(rep.bd_addr, p_data, 6);
            memcpy(rep.pin_code, "0000", 4);
            rep.pin_len = 4;
            g_bsa.SecPinCodeReply(&rep);
        }
        break;
    case BSA_SEC_AUTHORIZE_EVT:
        if (p_data && g_bsa.SecAuthorizeReplyInit && g_bsa.SecAuthorizeReply) {
            const bsa_sec_authorize_t *a = (const bsa_sec_authorize_t *)p_data;
            bsa_sec_auth_reply_t rep;
            g_bsa.SecAuthorizeReplyInit(&rep);
            memcpy(rep.bd_addr, a->bd_addr, 6);
            rep.trusted_service = a->service;
            rep.auth = BSA_SEC_AUTH_PERM;
            g_bsa.SecAuthorizeReply(&rep);
        }
        break;
    case BSA_SEC_AUTH_CMPL_EVT:
        if (p_data) {
            const bsa_sec_auth_cmpl_t *ac = (const bsa_sec_auth_cmpl_t *)p_data;
            char mac[18], key_hex[33], name_raw[250], name_esc[520];
            fmt_mac(ac->bd_addr, mac);
            if (ac->key_present) fmt_hex(ac->key, 16, key_hex);
            else key_hex[0] = '\0';
            memcpy(name_raw, ac->bd_name, 249);
            name_raw[249] = '\0';
            json_escape(name_raw, name_esc, sizeof(name_esc));
            emit_jsonf("{\"ev\":\"auth\",\"mac\":\"%s\",\"name\":\"%s\",\"ok\":%s,\"fail_reason\":%u,\"key_present\":%s,\"link_key\":\"%s\",\"key_type\":%u}",
                       mac, name_esc, ac->success ? "true" : "false", (unsigned)ac->fail_reason,
                       ac->key_present ? "true" : "false", key_hex, (unsigned)ac->key_type);
        }
        break;
    default:
        break;
    }
}

static void on_av_event(uint8_t event, void *p_data) {
    switch (event) {
    case BSA_AV_OPEN_EVT:
        if (p_data) {
            const bsa_av_open_msg_t *m = (const bsa_av_open_msg_t *)p_data;
            char mac[18];
            fmt_mac(m->bd_addr, mac);
            emit_jsonf("{\"ev\":\"av_open\",\"ok\":%s,\"status\":%d,\"handle\":%u,\"mac\":\"%s\"}",
                       m->status == BSA_SUCCESS ? "true" : "false", (int)m->status,
                       (unsigned)m->handle, mac);
        }
        break;
    case BSA_AV_CLOSE_EVT:
        if (p_data) {
            const bsa_av_close_msg_t *m = (const bsa_av_close_msg_t *)p_data;
            g_streaming = false;
            emit_jsonf("{\"ev\":\"av_close\",\"status\":%d,\"handle\":%u}",
                       (int)m->status, (unsigned)m->handle);
        }
        break;
    case BSA_AV_START_EVT:
        if (p_data) {
            const bsa_av_start_msg_t *m = (const bsa_av_start_msg_t *)p_data;
            if (m->channel == BSA_AV_CHNL_AUDIO) {
                g_streaming = (m->status == BSA_SUCCESS);
                emit_jsonf("{\"ev\":\"av_start\",\"ok\":%s,\"status\":%d,\"uipc_ch\":%u,\"rate\":%u,\"channels\":%u,\"bits\":%u}",
                           m->status == BSA_SUCCESS ? "true" : "false", (int)m->status,
                           (unsigned)m->uipc_channel, (unsigned)m->sampling_freq,
                           (unsigned)m->num_channel, (unsigned)m->bit_per_sample);
            }
        }
        break;
    case BSA_AV_STOP_EVT:
        if (p_data) {
            const bsa_av_stop_msg_t *m = (const bsa_av_stop_msg_t *)p_data;
            g_streaming = false;
            emit_jsonf("{\"ev\":\"av_stop\",\"status\":%d,\"pause\":%s,\"uipc_ch\":%u}",
                       (int)m->status, m->pause ? "true" : "false", (unsigned)m->uipc_channel);
        }
        break;
    case BSA_AV_RC_OPEN_EVT:
        if (p_data) {
            const bsa_av_rc_open_msg_t *m = (const bsa_av_rc_open_msg_t *)p_data;
            char mac[18];
            fmt_mac(m->peer_addr, mac);
            if (m->status == BSA_SUCCESS) {
                g_rc_handle = m->rc_handle;
                g_rc_open = true;
            }
            emit_jsonf("{\"ev\":\"rc_open\",\"ok\":%s,\"status\":%d,\"rc_handle\":%u,\"features\":%u,\"mac\":\"%s\"}",
                       m->status == BSA_SUCCESS ? "true" : "false", (int)m->status,
                       (unsigned)m->rc_handle, (unsigned)m->peer_features, mac);
        }
        break;
    case BSA_AV_RC_CLOSE_EVT:
        if (p_data) {
            const bsa_av_rc_close_msg_t *m = (const bsa_av_rc_close_msg_t *)p_data;
            g_rc_open = false;
            emit_jsonf("{\"ev\":\"rc_close\",\"rc_handle\":%u}", (unsigned)m->rc_handle);
        }
        break;
    case BSA_AV_VENDOR_RSP_EVT:
        if (p_data) {
            const bsa_av_vendor_rsp_msg_t *m = (const bsa_av_vendor_rsp_msg_t *)p_data;
            bool ok = (m->code == AVRC_RSP_ACCEPT || m->code == AVRC_RSP_INTERIM);
            emit_jsonf("{\"ev\":\"vol_rsp\",\"code\":%u,\"accepted\":%s}",
                       (unsigned)m->code, ok ? "true" : "false");
        }
        break;
    case BSA_AV_DELAY_RPT_EVT:
        if (p_data) {
            const bsa_av_delay_msg_t *m = (const bsa_av_delay_msg_t *)p_data;
            emit_jsonf("{\"ev\":\"delay_rpt\",\"delay_ms\":%u}", (unsigned)(m->delay / 10));
        }
        break;
    case BSA_AV_PENDING_EVT:
        if (p_data) {
            char mac[18];
            fmt_mac((const uint8_t *)p_data, mac);
            emit_jsonf("{\"ev\":\"av_pending\",\"mac\":\"%s\"}", mac);
        }
        break;
    default:
        break;
    }
}

/* ============================================================================
 * Dedicated PCM TX thread: reads framed S16_LE stereo from Unix socket
 * and feeds bsa_server's A2DP UIPC shared-memory ring buffer.
 * ==========================================================================*/

static void *pcm_tx_worker(void *arg) {
    (void)arg;
    unlink(g_pcm_sock_path);
    int srv = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (srv < 0) {
        fprintf(stderr, "mini1-bsa-bridge: pcm socket failed: %s\n", strerror(errno));
        return NULL;
    }
    struct sockaddr_un addr;
    memset(&addr, 0, sizeof(addr));
    addr.sun_family = AF_UNIX;
    strncpy(addr.sun_path, g_pcm_sock_path, sizeof(addr.sun_path) - 1);
    if (bind(srv, (struct sockaddr *)&addr, sizeof(addr)) < 0 || listen(srv, 2) < 0) {
        fprintf(stderr, "mini1-bsa-bridge: pcm bind/listen failed: %s\n", strerror(errno));
        close(srv);
        return NULL;
    }
    chmod(g_pcm_sock_path, 0666);

    uint8_t buf[3840]; /* 20 ms at 48 kHz stereo S16_LE */
    while (!g_quit) {
        fd_set rfds;
        FD_ZERO(&rfds);
        FD_SET(srv, &rfds);
        struct timeval tv = { .tv_sec = 0, .tv_usec = 200000 };
        int sel = select(srv + 1, &rfds, NULL, NULL, &tv);
        if (sel <= 0) continue;

        int cli = accept(srv, NULL, NULL);
        if (cli < 0) continue;

        while (!g_quit) {
            size_t got = 0;
            while (got < sizeof(buf) && !g_quit) {
                ssize_t n = read(cli, buf + got, sizeof(buf) - got);
                if (n > 0) {
                    got += (size_t)n;
                } else if (n == 0) {
                    break;
                } else if (errno == EINTR) {
                    continue;
                } else {
                    got = 0;
                    break;
                }
            }
            if (got == 0) break;
            if (!g_streaming || !g_uipc_opened || g_uipc_ch == UIPC_CH_ID_BAD) {
                continue;
            }
            /* Non-blocking send with bounded backoff prevents deadlock on BT drop. */
            int retries = 0;
            while (g_streaming && !g_quit) {
                if (g_bsa.UipcSend(g_uipc_ch, 0, buf, (uint16_t)got)) {
                    break;
                }
                uint8_t uerr = 0;
                if (g_bsa.UipcIoctl && g_bsa.UipcIoctl(g_uipc_ch, UIPC_READ_ERROR, &uerr) && uerr == UIPC_ENOMEM) {
                    if (++retries > 30) {
                        /* Drop this stale 20ms frame instead of building latency. */
                        break;
                    }
                    usleep(5000);
                } else {
                    emit_jsonf("{\"ev\":\"uipc_err\",\"err\":%u}", (unsigned)uerr);
                    usleep(10000);
                    break;
                }
            }
        }
        close(cli);
    }

    close(srv);
    unlink(g_pcm_sock_path);
    return NULL;
}

/* ============================================================================
 * BSA library loader & command dispatcher
 * ==========================================================================*/

#define LOAD_BSA(field, sym) do { \
    g_bsa.field = dlsym(g_bsa.dl, sym); \
    if (!g_bsa.field) { \
        fprintf(stderr, "mini1-bsa-bridge: missing %s: %s\n", sym, dlerror()); \
        return false; \
    } \
} while (0)

static bool load_libbsa(void) {
    const char *paths[] = {
        "/system/workdir/lib/libbsa.so",
        "libbsa.so",
        NULL
    };
    for (int i = 0; paths[i]; ++i) {
        g_bsa.dl = dlopen(paths[i], RTLD_NOW | RTLD_GLOBAL);
        if (g_bsa.dl) break;
    }
    if (!g_bsa.dl) {
        fprintf(stderr, "mini1-bsa-bridge: dlopen libbsa.so failed: %s\n", dlerror());
        return false;
    }
    LOAD_BSA(MgtOpenInit, "BSA_MgtOpenInit");
    LOAD_BSA(MgtOpen, "BSA_MgtOpen");
    LOAD_BSA(MgtCloseInit, "BSA_MgtCloseInit");
    LOAD_BSA(MgtClose, "BSA_MgtClose");
    LOAD_BSA(DmGetConfigInit, "BSA_DmGetConfigInit");
    LOAD_BSA(DmGetConfig, "BSA_DmGetConfig");
    LOAD_BSA(DiscStartInit, "BSA_DiscStartInit");
    LOAD_BSA(DiscStart, "BSA_DiscStart");
    LOAD_BSA(DiscAbortInit, "BSA_DiscAbortInit");
    LOAD_BSA(DiscAbort, "BSA_DiscAbort");
    LOAD_BSA(SecSetSecurityInit, "BSA_SecSetSecurityInit");
    LOAD_BSA(SecSetSecurity, "BSA_SecSetSecurity");
    LOAD_BSA(SecBondInit, "BSA_SecBondInit");
    LOAD_BSA(SecBond, "BSA_SecBond");
    LOAD_BSA(SecSpCfmReplyInit, "BSA_SecSpCfmReplyInit");
    LOAD_BSA(SecSpCfmReply, "BSA_SecSpCfmReply");
    LOAD_BSA(SecPinCodeReplyInit, "BSA_SecPinCodeReplyInit");
    LOAD_BSA(SecPinCodeReply, "BSA_SecPinCodeReply");
    LOAD_BSA(SecAuthorizeReplyInit, "BSA_SecAuthorizeReplyInit");
    LOAD_BSA(SecAuthorizeReply, "BSA_SecAuthorizeReply");
    LOAD_BSA(SecAddDeviceInit, "BSA_SecAddDeviceInit");
    LOAD_BSA(SecAddDevice, "BSA_SecAddDevice");
    LOAD_BSA(SecRemoveDeviceInit, "BSA_SecRemoveDeviceInit");
    LOAD_BSA(SecRemoveDevice, "BSA_SecRemoveDevice");
    LOAD_BSA(AvEnableInit, "BSA_AvEnableInit");
    LOAD_BSA(AvEnable, "BSA_AvEnable");
    LOAD_BSA(AvDisableInit, "BSA_AvDisableInit");
    LOAD_BSA(AvDisable, "BSA_AvDisable");
    LOAD_BSA(AvRegisterInit, "BSA_AvRegisterInit");
    LOAD_BSA(AvRegister, "BSA_AvRegister");
    LOAD_BSA(AvDeregisterInit, "BSA_AvDeregisterInit");
    LOAD_BSA(AvDeregister, "BSA_AvDeregister");
    LOAD_BSA(AvOpenInit, "BSA_AvOpenInit");
    LOAD_BSA(AvOpen, "BSA_AvOpen");
    LOAD_BSA(AvCloseInit, "BSA_AvCloseInit");
    LOAD_BSA(AvClose, "BSA_AvClose");
    LOAD_BSA(AvStartInit, "BSA_AvStartInit");
    LOAD_BSA(AvStart, "BSA_AvStart");
    LOAD_BSA(AvStopInit, "BSA_AvStopInit");
    LOAD_BSA(AvStop, "BSA_AvStop");
    LOAD_BSA(AvVendorCmdInit, "BSA_AvVendorCmdInit");
    LOAD_BSA(AvVendorCmd, "BSA_AvVendorCmd");
    LOAD_BSA(UipcOpen, "UIPC_Open");
    LOAD_BSA(UipcClose, "UIPC_Close");
    LOAD_BSA(UipcSend, "UIPC_Send");
    LOAD_BSA(UipcIoctl, "UIPC_Ioctl");
    return true;
}

static void handle_bsa_command(const char *line) {
    char cmd[32] = {0};
    if (!json_get_str(line, "cmd", cmd, sizeof(cmd))) return;

    if (!strcmp(cmd, "open")) {
        char uipc_path[96] = "/tmp/";
        json_get_str(line, "uipc_path", uipc_path, sizeof(uipc_path));

        bsa_mgt_open_t mo;
        g_bsa.MgtOpenInit(&mo);
        strncpy(mo.uipc_path, uipc_path, sizeof(mo.uipc_path) - 1);
        mo.callback = on_mgt_event;
        bsa_status_t st = g_bsa.MgtOpen(&mo);
        if (st != BSA_SUCCESS) {
            emit_jsonf("{\"ev\":\"open_err\",\"stage\":\"mgt\",\"status\":%d}", (int)st);
            return;
        }

        bsa_sec_set_security_t sec;
        g_bsa.SecSetSecurityInit(&sec);
        sec.simple_pairing_io_cap = BSA_SEC_IO_CAP_NONE;
        sec.sec_cback = on_sec_event;
        sec.ssp_debug = 0;
        st = g_bsa.SecSetSecurity(&sec);
        if (st != BSA_SUCCESS) {
            fprintf(stderr, "mini1-bsa-bridge: SecSetSecurity returned %d (continuing)\n", (int)st);
        }

        bsa_av_enable_t ave;
        g_bsa.AvEnableInit(&ave);
        ave.sec_mask = 0;
        ave.features = BSA_AV_FEAT_RCTG | BSA_AV_FEAT_RCCT | BSA_AV_FEAT_VENDOR | BSA_AV_FEAT_METADATA;
        ave.p_cback = on_av_event;
        st = g_bsa.AvEnable(&ave);
        if (st != BSA_SUCCESS) {
            emit_jsonf("{\"ev\":\"open_err\",\"stage\":\"av_enable\",\"status\":%d}", (int)st);
            return;
        }

        bsa_av_register_t avr;
        g_bsa.AvRegisterInit(&avr);
        avr.channel = BSA_AV_CHNL_AUDIO;
        strncpy(avr.service_name, "YaJarvis Audio Source", sizeof(avr.service_name) - 1);
        st = g_bsa.AvRegister(&avr);
        if (st != BSA_SUCCESS) {
            emit_jsonf("{\"ev\":\"open_err\",\"stage\":\"av_register\",\"status\":%d}", (int)st);
            return;
        }
        g_av_handle = avr.handle;
        g_uipc_ch = avr.uipc_channel;

        if (!g_uipc_opened && g_uipc_ch != UIPC_CH_ID_BAD) {
            if (g_bsa.UipcOpen(g_uipc_ch, NULL)) {
                g_uipc_opened = true;
                g_bsa.UipcIoctl(g_uipc_ch, UIPC_WRITE_NONBLOCK, NULL);
            } else {
                fprintf(stderr, "mini1-bsa-bridge: UIPC_Open(%u) failed\n", (unsigned)g_uipc_ch);
            }
        }

        char local_mac[18] = "00:00:00:00:00:00";
        bsa_dm_config_t dm;
        g_bsa.DmGetConfigInit(&dm);
        if (g_bsa.DmGetConfig(&dm) == BSA_SUCCESS) {
            fmt_mac(dm.bd_addr, local_mac);
        }

        if (!g_pcm_thread_started && g_pcm_sock_path[0]) {
            if (pthread_create(&g_pcm_thread, NULL, pcm_tx_worker, NULL) == 0) {
                g_pcm_thread_started = true;
            }
        }

        emit_jsonf("{\"ev\":\"ready\",\"handle\":%u,\"uipc_ch\":%u,\"uipc_ok\":%s,\"local_mac\":\"%s\"}",
                   (unsigned)g_av_handle, (unsigned)g_uipc_ch,
                   g_uipc_opened ? "true" : "false", local_mac);
        return;
    }

    if (!strcmp(cmd, "scan")) {
        int duration = 7;
        json_get_int(line, "duration", &duration);
        if (duration < 2) duration = 2;
        if (duration > 20) duration = 20;

        bsa_disc_start_t ds;
        g_bsa.DiscStartInit(&ds);
        ds.duration = duration;
        ds.cback = on_disc_event;
        ds.nb_devices = 0;
        ds.services = 0;
        ds.mode = BSA_DM_GENERAL_INQUIRY;
        ds.skip_name_request = 0;
        ds.update = BSA_DISC_UPDATE_ANY;
        bsa_status_t st = g_bsa.DiscStart(&ds);
        emit_jsonf("{\"ev\":\"cmd_rsp\",\"cmd\":\"scan\",\"status\":%d}", (int)st);
        return;
    }

    if (!strcmp(cmd, "scan_abort")) {
        bsa_disc_abort_t da;
        g_bsa.DiscAbortInit(&da);
        bsa_status_t st = g_bsa.DiscAbort(&da);
        emit_jsonf("{\"ev\":\"cmd_rsp\",\"cmd\":\"scan_abort\",\"status\":%d}", (int)st);
        return;
    }

    if (!strcmp(cmd, "add_dev")) {
        char mac_s[32] = {0}, name[249] = {0}, key_s[64] = {0}, cod_s[16] = {0};
        int key_type = 0;
        json_get_str(line, "mac", mac_s, sizeof(mac_s));
        json_get_str(line, "name", name, sizeof(name));
        json_get_str(line, "link_key", key_s, sizeof(key_s));
        json_get_str(line, "cod", cod_s, sizeof(cod_s));
        json_get_int(line, "key_type", &key_type);

        bsa_sec_add_dev_t ad;
        g_bsa.SecAddDeviceInit(&ad);
        if (!parse_mac(mac_s, ad.bd_addr)) {
            emit_jsonf("{\"ev\":\"cmd_rsp\",\"cmd\":\"add_dev\",\"status\":-1}");
            return;
        }
        if (parse_hex(cod_s, ad.class_of_device, 3)) {
            /* parsed */
        }
        if (parse_hex(key_s, ad.link_key, 16)) {
            ad.link_key_present = 1;
            ad.key_type = (uint8_t)key_type;
        }
        ad.trusted_services = BSA_A2DP_SERVICE_MASK | BSA_AVRCP_SERVICE_MASK;
        ad.is_trusted = 1;
        ad.io_cap = BSA_SEC_IO_CAP_NONE;
        strncpy(ad.bd_name, name, sizeof(ad.bd_name) - 1);
        bsa_status_t st = g_bsa.SecAddDevice(&ad);
        emit_jsonf("{\"ev\":\"cmd_rsp\",\"cmd\":\"add_dev\",\"status\":%d}", (int)st);
        return;
    }

    if (!strcmp(cmd, "remove_dev")) {
        char mac_s[32] = {0};
        json_get_str(line, "mac", mac_s, sizeof(mac_s));
        bsa_sec_bond_t rd;
        g_bsa.SecRemoveDeviceInit(&rd);
        if (!parse_mac(mac_s, rd.bd_addr)) {
            emit_jsonf("{\"ev\":\"cmd_rsp\",\"cmd\":\"remove_dev\",\"status\":-1}");
            return;
        }
        bsa_status_t st = g_bsa.SecRemoveDevice(&rd);
        emit_jsonf("{\"ev\":\"cmd_rsp\",\"cmd\":\"remove_dev\",\"status\":%d}", (int)st);
        return;
    }

    if (!strcmp(cmd, "bond")) {
        char mac_s[32] = {0};
        json_get_str(line, "mac", mac_s, sizeof(mac_s));
        bsa_sec_bond_t b;
        g_bsa.SecBondInit(&b);
        if (!parse_mac(mac_s, b.bd_addr)) {
            emit_jsonf("{\"ev\":\"cmd_rsp\",\"cmd\":\"bond\",\"status\":-1}");
            return;
        }
        bsa_status_t st = g_bsa.SecBond(&b);
        emit_jsonf("{\"ev\":\"cmd_rsp\",\"cmd\":\"bond\",\"status\":%d}", (int)st);
        return;
    }

    if (!strcmp(cmd, "connect")) {
        char mac_s[32] = {0};
        int use_rc = 1, sec_mask = 0;
        json_get_str(line, "mac", mac_s, sizeof(mac_s));
        json_get_int(line, "use_rc", &use_rc);
        json_get_int(line, "sec_mask", &sec_mask);
        bsa_av_open_t op;
        g_bsa.AvOpenInit(&op);
        if (!parse_mac(mac_s, op.bd_addr)) {
            emit_jsonf("{\"ev\":\"cmd_rsp\",\"cmd\":\"connect\",\"status\":-1}");
            return;
        }
        op.handle = g_av_handle;
        op.use_rc = use_rc ? 1 : 0;
        op.sec_mask = (uint8_t)sec_mask;
        bsa_status_t st = g_bsa.AvOpen(&op);
        emit_jsonf("{\"ev\":\"cmd_rsp\",\"cmd\":\"connect\",\"status\":%d}", (int)st);
        return;
    }

    if (!strcmp(cmd, "start")) {
        int rate = 48000, channels = 2, bits = 16;
        json_get_int(line, "rate", &rate);
        json_get_int(line, "channels", &channels);
        json_get_int(line, "bits", &bits);

        bsa_av_start_t stp;
        g_bsa.AvStartInit(&stp);
        stp.format = BSA_AV_CODEC_PCM;
        stp.sampling_freq = (uint16_t)rate;
        stp.num_channel = (uint16_t)channels;
        stp.bit_per_sample = (uint8_t)bits;
        stp.feeding_mode = BSA_AV_FEEDING_ASYNCHRONOUS;
        stp.latency = 20;
        stp.cp_id = 0;
        if (g_uipc_ch != UIPC_CH_ID_BAD) stp.uipc_channel = g_uipc_ch;

        bsa_status_t st = g_bsa.AvStart(&stp);
        emit_jsonf("{\"ev\":\"cmd_rsp\",\"cmd\":\"start\",\"status\":%d}", (int)st);
        return;
    }

    if (!strcmp(cmd, "stop")) {
        int pause = 0;
        json_get_int(line, "pause", &pause);
        g_streaming = false;
        bsa_av_stop_t sp;
        g_bsa.AvStopInit(&sp);
        sp.pause = pause ? 1 : 0;
        if (g_uipc_ch != UIPC_CH_ID_BAD) sp.uipc_channel = g_uipc_ch;
        bsa_status_t st = g_bsa.AvStop(&sp);
        emit_jsonf("{\"ev\":\"cmd_rsp\",\"cmd\":\"stop\",\"status\":%d}", (int)st);
        return;
    }

    if (!strcmp(cmd, "disconnect")) {
        g_streaming = false;
        bsa_av_close_t cl;
        g_bsa.AvCloseInit(&cl);
        cl.handle = g_av_handle;
        bsa_status_t st = g_bsa.AvClose(&cl);
        emit_jsonf("{\"ev\":\"cmd_rsp\",\"cmd\":\"disconnect\",\"status\":%d}", (int)st);
        return;
    }

    if (!strcmp(cmd, "volume")) {
        int level = 127;
        json_get_int(line, "level", &level);
        if (level < 0) level = 0;
        if (level > 127) level = 127;
        if (!g_rc_open) {
            emit_jsonf("{\"ev\":\"cmd_rsp\",\"cmd\":\"volume\",\"status\":-2}");
            return;
        }
        bsa_av_ven_cmd_t vc;
        g_bsa.AvVendorCmdInit(&vc);
        vc.rc_handle = g_rc_handle;
        vc.ctype = BSA_AV_CMD_CTRL;
        vc.label = g_avrc_label++;
        vc.data[0] = AVRC_PDU_SET_ABSOLUTE_VOLUME;
        vc.data[1] = 0;
        vc.data[2] = 0;
        vc.data[3] = 1;
        vc.data[4] = (uint8_t)(level & 0x7F);
        vc.length = 5;
        bsa_status_t st = g_bsa.AvVendorCmd(&vc);
        emit_jsonf("{\"ev\":\"cmd_rsp\",\"cmd\":\"volume\",\"status\":%d}", (int)st);
        return;
    }

    if (!strcmp(cmd, "close")) {
        g_quit = true;
        return;
    }
}

static int run_bsa_mode(const char *pcm_sock_path) {
    /* Reserve real stdout fd so libbsa/ALSA stray prints never corrupt JSON IPC. */
    g_out_fd = dup(STDOUT_FILENO);
    if (g_out_fd < 0) return 1;
    dup2(STDERR_FILENO, STDOUT_FILENO);
    signal(SIGPIPE, SIG_IGN);

    if (pcm_sock_path && pcm_sock_path[0]) {
        strncpy(g_pcm_sock_path, pcm_sock_path, sizeof(g_pcm_sock_path) - 1);
    }

    if (!load_libbsa()) {
        emit_jsonf("{\"ev\":\"fatal\",\"msg\":\"libbsa_load_failed\"}");
        return 1;
    }

    char line[2048];
    while (!g_quit && fgets(line, sizeof(line), stdin) != NULL) {
        handle_bsa_command(line);
    }

    g_quit = true;
    g_streaming = false;

    if (g_pcm_thread_started) {
        pthread_join(g_pcm_thread, NULL);
    }
    if (g_uipc_opened && g_uipc_ch != UIPC_CH_ID_BAD) {
        g_bsa.UipcClose(g_uipc_ch);
        g_uipc_opened = false;
    }
    if (g_bsa.AvDeregisterInit && g_bsa.AvDeregister) {
        bsa_av_deregister_t dr;
        g_bsa.AvDeregisterInit(&dr);
        dr.handle = g_av_handle;
        g_bsa.AvDeregister(&dr);
    }
    if (g_bsa.AvDisableInit && g_bsa.AvDisable) {
        bsa_av_disable_t dis;
        g_bsa.AvDisableInit(&dis);
        g_bsa.AvDisable(&dis);
    }
    if (g_bsa.MgtCloseInit && g_bsa.MgtClose) {
        bsa_mgt_close_t mc;
        g_bsa.MgtCloseInit(&mc);
        g_bsa.MgtClose(&mc);
    }
    close(g_out_fd);
    return 0;
}

/* ============================================================================
 * 32-bit ALSA helpers: play (stereo S16_LE), master (0..32), probe (<device>)
 * ==========================================================================*/

typedef struct snd_pcm alsa_pcm_t;
typedef struct snd_mixer alsa_mixer_t;
typedef struct snd_mixer_elem alsa_elem_t;

enum {
    ALSA_PLAYBACK = 0,
    ALSA_FMT_S16_LE = 2,
    ALSA_RW_INTERLEAVED = 3
};

static volatile sig_atomic_t g_alsa_stop = 0;

static void on_alsa_sig(int sig) {
    (void)sig;
    g_alsa_stop = 1;
    alarm(2);
}

static void *open_libasound(void) {
    const char *paths[] = {
        "/system/vendor/quasar/libs/libasound.so.2",
        "libasound.so.2",
        NULL
    };
    for (int i = 0; paths[i]; ++i) {
        void *h = dlopen(paths[i], RTLD_NOW);
        if (h) return h;
    }
    fprintf(stderr, "mini1-bsa-bridge: dlopen libasound.so.2 failed: %s\n", dlerror());
    return NULL;
}

static void cleanup_abandoned_dmix_shm(void) {
    const key_t keys[] = { 0x400, 0x401 };
    for (size_t i = 0; i < 2; ++i) {
        struct shmid_ds ds;
        int id = shmget(keys[i], 0, 0);
        if (id < 0 || shmctl(id, IPC_STAT, &ds) != 0) continue;
        if (ds.shm_nattch != 0 || time(NULL) - ds.shm_ctime <= 1) continue;
        usleep(20000);
        if (shmget(keys[i], 0, 0) != id || shmctl(id, IPC_STAT, &ds) != 0 || ds.shm_nattch != 0) {
            continue;
        }
        int sem = semget(keys[i], 0, 0);
        shmctl(id, IPC_RMID, NULL);
        if (sem >= 0) semctl(sem, 0, IPC_RMID);
    }
}

#define LOAD_ALSA(lib, var) do { \
    var = dlsym(lib, #var); \
    if (!var) { fprintf(stderr, "mini1-bsa-bridge: missing %s\n", #var); return 1; } \
} while (0)

static int run_alsa_play(const char *device, long rate) {
    if (rate < 8000 || rate > 192000) return 2;
    /* Redirect stdout -> stderr to suppress Linkplay ShareContextCreate noise. */
    dup2(STDERR_FILENO, STDOUT_FILENO);
    void *lib = open_libasound();
    if (!lib) return 1;

    int (*snd_pcm_open)(alsa_pcm_t **, const char *, int, int);
    int (*snd_pcm_set_params)(alsa_pcm_t *, int, int, unsigned, unsigned, int, unsigned);
    long (*snd_pcm_writei)(alsa_pcm_t *, const void *, unsigned long);
    int (*snd_pcm_recover)(alsa_pcm_t *, int, int);
    int (*snd_pcm_drain)(alsa_pcm_t *);
    int (*snd_pcm_drop)(alsa_pcm_t *);
    int (*snd_pcm_close)(alsa_pcm_t *);
    const char *(*snd_strerror)(int);

    LOAD_ALSA(lib, snd_pcm_open);
    LOAD_ALSA(lib, snd_pcm_set_params);
    LOAD_ALSA(lib, snd_pcm_writei);
    LOAD_ALSA(lib, snd_pcm_recover);
    LOAD_ALSA(lib, snd_pcm_drain);
    LOAD_ALSA(lib, snd_pcm_drop);
    LOAD_ALSA(lib, snd_pcm_close);
    LOAD_ALSA(lib, snd_strerror);

    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = on_alsa_sig;
    sigaction(SIGINT, &sa, NULL);
    sigaction(SIGTERM, &sa, NULL);

    cleanup_abandoned_dmix_shm();

    alsa_pcm_t *pcm = NULL;
    int err = snd_pcm_open(&pcm, device, ALSA_PLAYBACK, 0);
    if (err < 0) {
        fprintf(stderr, "mini1-bsa-bridge: open %s: %s\n", device, snd_strerror(err));
        return 1;
    }
    err = snd_pcm_set_params(pcm, ALSA_FMT_S16_LE, ALSA_RW_INTERLEAVED, 2, (unsigned)rate, 1, 100000);
    if (err < 0) {
        fprintf(stderr, "mini1-bsa-bridge: set_params %s: %s\n", device, snd_strerror(err));
        snd_pcm_close(pcm);
        return 1;
    }

    int16_t stereo[960 * 2]; /* 20 ms stereo @ 48 kHz */
    while (!g_alsa_stop) {
        size_t frames = fread(stereo, sizeof(int16_t) * 2, 960, stdin);
        if (frames == 0) break;
        size_t pos = 0;
        while (pos < frames && !g_alsa_stop) {
            long w = snd_pcm_writei(pcm, stereo + pos * 2, frames - pos);
            if (w > 0) {
                pos += (size_t)w;
            } else {
                err = w ? snd_pcm_recover(pcm, (int)w, 1) : -EIO;
                if (err < 0) goto out;
            }
        }
    }
    if (!g_alsa_stop) {
        err = ferror(stdin) ? -EIO : snd_pcm_drain(pcm);
    }
out:
    if (g_alsa_stop) {
        snd_pcm_drop(pcm);
        err = 0;
    }
    snd_pcm_close(pcm);
    return err < 0 ? 1 : 0;
}

static int run_alsa_probe(const char *device) {
    alarm(3);
    dup2(STDERR_FILENO, STDOUT_FILENO);
    void *lib = open_libasound();
    if (!lib) return 1;

    int (*snd_pcm_open)(alsa_pcm_t **, const char *, int, int);
    int (*snd_pcm_set_params)(alsa_pcm_t *, int, int, unsigned, unsigned, int, unsigned);
    int (*snd_pcm_close)(alsa_pcm_t *);
    const char *(*snd_strerror)(int);

    LOAD_ALSA(lib, snd_pcm_open);
    LOAD_ALSA(lib, snd_pcm_set_params);
    LOAD_ALSA(lib, snd_pcm_close);
    LOAD_ALSA(lib, snd_strerror);

    alsa_pcm_t *pcm = NULL;
    int err = snd_pcm_open(&pcm, device, ALSA_PLAYBACK, 0);
    if (err < 0) {
        fprintf(stderr, "mini1-bsa-bridge: probe open %s: %s\n", device, snd_strerror(err));
        return 1;
    }
    err = snd_pcm_set_params(pcm, ALSA_FMT_S16_LE, ALSA_RW_INTERLEAVED, 2, 48000, 1, 100000);
    snd_pcm_close(pcm);
    if (err < 0) {
        fprintf(stderr, "mini1-bsa-bridge: probe params %s: %s\n", device, snd_strerror(err));
        return 1;
    }
    return 0;
}

static int run_alsa_master(const char *set_arg) {
    alarm(3);
    int real_out = dup(STDOUT_FILENO);
    if (real_out >= 0) dup2(STDERR_FILENO, STDOUT_FILENO);
    void *lib = open_libasound();
    if (!lib) {
        if (real_out >= 0) close(real_out);
        return 1;
    }

    int (*snd_mixer_open)(alsa_mixer_t **, int);
    int (*snd_mixer_close)(alsa_mixer_t *);
    int (*snd_mixer_attach)(alsa_mixer_t *, const char *);
    int (*snd_mixer_selem_register)(alsa_mixer_t *, void *, void **);
    int (*snd_mixer_load)(alsa_mixer_t *);
    alsa_elem_t *(*snd_mixer_first_elem)(alsa_mixer_t *);
    alsa_elem_t *(*snd_mixer_elem_next)(alsa_elem_t *);
    const char *(*snd_mixer_selem_get_name)(alsa_elem_t *);
    unsigned (*snd_mixer_selem_get_index)(alsa_elem_t *);
    int (*snd_mixer_selem_has_playback_volume)(alsa_elem_t *);
    int (*snd_mixer_selem_get_playback_volume_range)(alsa_elem_t *, long *, long *);
    int (*snd_mixer_selem_get_playback_volume)(alsa_elem_t *, int, long *);
    int (*snd_mixer_selem_set_playback_volume_all)(alsa_elem_t *, long);

    LOAD_ALSA(lib, snd_mixer_open);
    LOAD_ALSA(lib, snd_mixer_close);
    LOAD_ALSA(lib, snd_mixer_attach);
    LOAD_ALSA(lib, snd_mixer_selem_register);
    LOAD_ALSA(lib, snd_mixer_load);
    LOAD_ALSA(lib, snd_mixer_first_elem);
    LOAD_ALSA(lib, snd_mixer_elem_next);
    LOAD_ALSA(lib, snd_mixer_selem_get_name);
    LOAD_ALSA(lib, snd_mixer_selem_get_index);
    LOAD_ALSA(lib, snd_mixer_selem_has_playback_volume);
    LOAD_ALSA(lib, snd_mixer_selem_get_playback_volume_range);
    LOAD_ALSA(lib, snd_mixer_selem_get_playback_volume);
    LOAD_ALSA(lib, snd_mixer_selem_set_playback_volume_all);

    long req_val = -1;
    if (set_arg) {
        char *end = NULL;
        req_val = strtol(set_arg, &end, 10);
        if (end == set_arg || *end || req_val < 0 || req_val > 32) {
            if (real_out >= 0) close(real_out);
            return 2;
        }
    }

    int rc = 1;
    for (int pass = set_arg ? 0 : 1; pass < 2; ++pass) {
        alsa_mixer_t *mx = NULL;
        if (snd_mixer_open(&mx, 0) < 0) break;
        bool ok = false;
        if (snd_mixer_attach(mx, "hw:0") >= 0 &&
            snd_mixer_selem_register(mx, NULL, NULL) >= 0 &&
            snd_mixer_load(mx) >= 0) {
            for (alsa_elem_t *el = snd_mixer_first_elem(mx); el; el = snd_mixer_elem_next(el)) {
                if (strcmp(snd_mixer_selem_get_name(el), "Master") != 0 ||
                    snd_mixer_selem_get_index(el) != 0 ||
                    !snd_mixer_selem_has_playback_volume(el)) {
                    continue;
                }
                long lo = -1, hi = -1, cur = -1;
                if (snd_mixer_selem_get_playback_volume_range(el, &lo, &hi) < 0 || lo != 0 || hi != 32) {
                    break;
                }
                if (pass == 0) {
                    ok = snd_mixer_selem_set_playback_volume_all(el, req_val) >= 0;
                } else if (snd_mixer_selem_get_playback_volume(el, 0, &cur) >= 0 && cur >= 0 && cur <= 32) {
                    char out[16];
                    int len = snprintf(out, sizeof(out), "%ld\n", cur);
                    ok = (real_out >= 0 && len > 0 && write(real_out, out, (size_t)len) == len);
                }
                break;
            }
        }
        snd_mixer_close(mx);
        if (!ok) { rc = 1; break; }
        rc = 0;
    }
    if (real_out >= 0) close(real_out);
    return rc;
}

int main(int argc, char **argv) {
    if (argc >= 2 && !strcmp(argv[1], "bsa")) {
        return run_bsa_mode(argc >= 3 ? argv[2] : "/tmp/bt-speakers-mini1-pcm.sock");
    }
    if (argc == 4 && !strcmp(argv[1], "play")) {
        return run_alsa_play(argv[2], strtol(argv[3], NULL, 10));
    }
    if (argc == 3 && !strcmp(argv[1], "probe")) {
        return run_alsa_probe(argv[2]);
    }
    if ((argc == 2 || argc == 3) && !strcmp(argv[1], "master")) {
        return run_alsa_master(argc == 3 ? argv[2] : NULL);
    }
    fprintf(stderr, "usage: %s bsa <pcm_sock> | play <dev> <rate> | probe <dev> | master [0..32]\n", argv[0]);
    return 2;
}
