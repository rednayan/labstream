#ifndef LABSTREAM_H
#define LABSTREAM_H

/*
 * labstream C extension API.
 *
 * This header declares the 33 labstream_* extension functions, structs, and
 * constants exported by the labstream shared library alongside the 165
 * standard liblsl C symbols. Include this header standalone or together with
 * lsl_c.h in either order.
 */

#if !defined(LABSTREAM_FFI)
#include <stdint.h>
#endif

#if defined(LABSTREAM_STATIC) || defined(LABSTREAM_FFI)
#define LABSTREAM_C_API
#elif defined(_WIN32) || defined(__CYGWIN__)
#define LABSTREAM_C_API __declspec(dllimport)
#else
#define LABSTREAM_C_API __attribute__((visibility("default")))
#endif

#ifdef __cplusplus
extern "C" {
#endif

/*
 * Opaque LSL handle types, identical to liblsl's lsl/types.h.
 */
#ifndef LSL_TYPES
#define LSL_TYPES
typedef struct lsl_streaminfo_struct_ *lsl_streaminfo;
typedef struct lsl_outlet_struct_ *lsl_outlet;
typedef struct lsl_inlet_struct_ *lsl_inlet;
typedef struct lsl_xml_ptr_struct_ *lsl_xml_ptr;
typedef struct lsl_continuous_resolver_ *lsl_continuous_resolver;
#endif

/*
 * Opaque labstream handle types.
 */
typedef struct labstream_ws_bridge_struct_ *labstream_ws_bridge;
typedef struct labstream_sync_group_struct_ *labstream_sync_group;

/*
 * Gap kind values for struct labstream_gap.
 */
#define LABSTREAM_GAP_LOST 0
#define LABSTREAM_GAP_DROPPED 1

/*
 * Opt-in post-processing flags for lsl_set_postprocessing.
 */
#define LABSTREAM_POST_DRIFT 16u
#define LABSTREAM_POST_DEVICE_DELAY 32u

/*
 * Health snapshot of an inlet.
 * Unknown floats are NaN. Unknown signed counts (lost, resent) are -1.
 */
struct labstream_inlet_health {
    double latency;
    double clock_uncertainty;
    int64_t lost;
    uint64_t dropped;
    int64_t resent;
    uint64_t recoveries;
    uint64_t buffered;
    uint64_t buffer_capacity;
    uint64_t gap_count;
    int32_t connected;
    int32_t on_udp;
};
typedef struct labstream_inlet_health labstream_inlet_health_t;

/*
 * One missing sample interval in a stream.
 */
struct labstream_gap {
    double start;
    double end;
    uint64_t count;
    int32_t kind;
};
typedef struct labstream_gap labstream_gap_t;

/*
 * Snapshot of one consumer queue on an outlet.
 */
struct labstream_consumer_health {
    uint64_t id;
    uint64_t fill;
    uint64_t capacity;
    uint64_t dropped;
};
typedef struct labstream_consumer_health labstream_consumer_health_t;

/*
 * Channel and rate selection (select/1).
 * Pass NULL for channels (or channel_count == 0) to keep every channel.
 * Pass decimate <= 1 to keep the full sample rate.
 * Free the returned handle with lsl_destroy_inlet.
 */
LABSTREAM_C_API lsl_inlet labstream_create_inlet_selected(
    lsl_streaminfo info,
    int max_buflen,
    int max_chunklen,
    int recover,
    const uint32_t *channels,
    uint32_t channel_count,
    uint32_t decimate);

/*
 * Sequence loss and resume resend counts (seq/1, resume/1).
 * Each function returns -1 when the count is unknown.
 */
LABSTREAM_C_API int64_t labstream_samples_lost(lsl_inlet inlet);
LABSTREAM_C_API int64_t labstream_samples_resent(lsl_inlet inlet);

/*
 * Stream health, gaps, and outlet history (docs/health.md).
 */
LABSTREAM_C_API int32_t labstream_inlet_health(
    lsl_inlet inlet,
    struct labstream_inlet_health *out);

LABSTREAM_C_API int32_t labstream_inlet_gaps(
    lsl_inlet inlet,
    struct labstream_gap *out,
    uint32_t max_gaps);

LABSTREAM_C_API int32_t labstream_inlet_take_gaps(
    lsl_inlet inlet,
    struct labstream_gap *out,
    uint32_t max_gaps);

LABSTREAM_C_API int32_t labstream_outlet_consumers(
    lsl_outlet outlet,
    struct labstream_consumer_health *out,
    uint32_t max_consumers);

LABSTREAM_C_API int64_t labstream_outlet_history_ram_bytes(lsl_outlet outlet);
LABSTREAM_C_API int64_t labstream_outlet_history_disk_bytes(lsl_outlet outlet);

/*
 * Transport and wire compression state (shm/1, comp/1).
 */
LABSTREAM_C_API int32_t labstream_inlet_on_shm(lsl_inlet inlet);
LABSTREAM_C_API int32_t labstream_inlet_compressed(lsl_inlet inlet);
LABSTREAM_C_API double labstream_inlet_compression_ratio(lsl_inlet inlet);

/*
 * Drift clock and device-delay calibration.
 */
LABSTREAM_C_API double labstream_inlet_clock_drift(lsl_inlet inlet);
LABSTREAM_C_API double labstream_inlet_smooth_time_correction(
    lsl_inlet inlet,
    double remote_ts);

LABSTREAM_C_API int32_t labstream_streaminfo_set_device_delay(
    lsl_streaminfo info,
    double delay_s,
    double rms_s);
LABSTREAM_C_API double labstream_streaminfo_device_delay(lsl_streaminfo info);

LABSTREAM_C_API int32_t labstream_inlet_set_device_delay(
    lsl_inlet inlet,
    double delay_s);
LABSTREAM_C_API double labstream_inlet_device_delay(lsl_inlet inlet);

/*
 * In-band live metadata (meta/1).
 */
LABSTREAM_C_API int32_t labstream_outlet_push_metadata(
    lsl_outlet outlet,
    const char *key,
    const char *value,
    double timestamp);

LABSTREAM_C_API int32_t labstream_inlet_has_live_metadata(lsl_inlet inlet);
LABSTREAM_C_API int64_t labstream_inlet_metadata_count(lsl_inlet inlet);

LABSTREAM_C_API int32_t labstream_inlet_pull_metadata(
    lsl_inlet inlet,
    char *key_buf,
    uint32_t key_buf_len,
    char *val_buf,
    uint32_t val_buf_len,
    double *timestamp_out,
    uint64_t *seq_out);

/*
 * Stream relay detection.
 */
LABSTREAM_C_API int32_t labstream_streaminfo_is_relayed(lsl_streaminfo info);

/*
 * Opt-in WebSocket bridge.
 * Free a non-NULL handle with labstream_ws_bridge_stop.
 */
LABSTREAM_C_API labstream_ws_bridge labstream_ws_bridge_start(
    const char *bind_addr,
    const char *allow_csv,
    const char *session_id);
LABSTREAM_C_API uint16_t labstream_ws_bridge_port(labstream_ws_bridge bridge);
LABSTREAM_C_API void labstream_ws_bridge_stop(labstream_ws_bridge bridge);

/*
 * Opt-in transport encryption (enc/1).
 */
LABSTREAM_C_API int32_t labstream_set_encryption(
    int32_t enabled,
    int32_t required,
    const char *psk);
LABSTREAM_C_API int32_t labstream_inlet_encrypted(lsl_inlet inlet);

/*
 * Multi-stream real-time sync and resampler (SyncGroup).
 * Free a non-NULL handle with labstream_sync_destroy.
 */
LABSTREAM_C_API labstream_sync_group labstream_sync_create(
    const lsl_streaminfo *infos,
    uint32_t count,
    double output_rate,
    uint32_t half_width,
    int32_t auto_postprocess,
    double timeout);

LABSTREAM_C_API uint32_t labstream_sync_total_channels(labstream_sync_group sync);

LABSTREAM_C_API int32_t labstream_sync_pull(
    labstream_sync_group sync,
    double *data_out,
    double *ts_out,
    uint64_t *gap_mask_out,
    uint32_t max_samples,
    double timeout);

LABSTREAM_C_API void labstream_sync_destroy(labstream_sync_group sync);

/*
 * Network and discovery diagnostics (JSON report).
 * Free the returned string with lsl_destroy_string.
 */
LABSTREAM_C_API char *labstream_doctor_json(const char *peers, double timeout);

#ifdef __cplusplus
}
#endif

#endif /* LABSTREAM_H */
