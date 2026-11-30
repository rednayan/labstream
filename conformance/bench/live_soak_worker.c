/* Vendor-agnostic long-duration live EEG hardware soak worker.
 *
 * Runs a direct labstream inlet (with local comp/1 probe and cross-PC clock
 * offset tracking) alongside a live dual-stream SyncGroup (primary ExG +
 * secondary orientation stream) for multi-hour unattended soak testing.
 * Flushes one anonymized JSONL checkpoint per interval with zero per-loop
 * heap allocations.
 *
 * Usage:
 *   live_soak_worker <hours> <interval_sec> <out_jsonl>
 */
#define _GNU_SOURCE
#include <dirent.h>
#include <dlfcn.h>
#include <math.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <time.h>
#include <unistd.h>

#include "lsl_c.h"

typedef void *labstream_sync_group;
typedef labstream_sync_group (*fn_sync_create)(
    const lsl_streaminfo *, uint32_t, double, uint32_t, int32_t, double);
typedef uint32_t (*fn_sync_total_ch)(labstream_sync_group);
typedef int32_t (*fn_sync_pull)(
    labstream_sync_group, double *, double *, uint64_t *, uint32_t, double);
typedef void (*fn_sync_destroy)(labstream_sync_group);
typedef double (*fn_inlet_comp_ratio)(lsl_inlet);

static volatile sig_atomic_t g_stop = 0;

static void on_sig(int sig) {
    (void)sig;
    g_stop = 1;
}

static double mono_sec(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (double)ts.tv_sec + ts.tv_nsec * 1e-9;
}

static double cpu_sec(void) {
    struct rusage ru;
    getrusage(RUSAGE_SELF, &ru);
    return (double)ru.ru_utime.tv_sec + ru.ru_utime.tv_usec * 1e-6 +
           (double)ru.ru_stime.tv_sec + ru.ru_stime.tv_usec * 1e-6;
}

static double rss_mb(void) {
    FILE *f = fopen("/proc/self/status", "r");
    if (!f) return 0.0;
    char line[256];
    double mb = 0.0;
    while (fgets(line, sizeof(line), f)) {
        if (strncmp(line, "VmRSS:", 6) == 0) {
            long kb = 0;
            if (sscanf(line + 6, "%ld", &kb) == 1) mb = kb / 1024.0;
            break;
        }
    }
    fclose(f);
    return mb;
}

static int open_fd_count(void) {
    DIR *d = opendir("/proc/self/fd");
    if (!d) return -1;
    int cnt = 0;
    struct dirent *e;
    while ((e = readdir(d)) != NULL) {
        if (e->d_name[0] != '.') cnt++;
    }
    closedir(d);
    return cnt > 0 ? cnt - 1 : 0;
}

static void utc_iso(char *buf, size_t n) {
    time_t now = time(NULL);
    struct tm tm;
    gmtime_r(&now, &tm);
    strftime(buf, n, "%Y-%m-%dT%H:%M:%SZ", &tm);
}

static int cmp_dbl(const void *a, const void *b) {
    double x = *(const double *)a;
    double y = *(const double *)b;
    return (x > y) - (x < y);
}

static double pct(const double *sorted, size_t n, double p) {
    if (n == 0) return 0.0;
    size_t idx = (size_t)(p * (double)(n - 1));
    if (idx >= n) idx = n - 1;
    return sorted[idx];
}

int main(int argc, char **argv) {
    double hours = argc >= 2 ? atof(argv[1]) : 8.0;
    double interval_s = argc >= 3 ? atof(argv[2]) : 60.0;
    const char *out_path = argc >= 4 ? argv[3] : "soak-timeseries.jsonl";
    if (hours <= 0.0) hours = 8.0;
    if (interval_s < 5.0) interval_s = 5.0;

    signal(SIGINT, on_sig);
    signal(SIGTERM, on_sig);

    lsl_streaminfo found[32];
    int n_found = lsl_resolve_all(found, 32, 5.0);
    if (n_found <= 0) {
        fprintf(stderr, "[soak] no active LSL streams found on LAN\n");
        return 1;
    }

    int primary_idx = -1;
    int secondary_idx = -1;
    double best_sr = -1.0;
    for (int i = 0; i < n_found; i++) {
        double sr = lsl_get_nominal_srate(found[i]);
        if (sr > best_sr && lsl_get_channel_format(found[i]) != cft_string) {
            best_sr = sr;
            primary_idx = i;
        }
    }
    for (int i = 0; i < n_found; i++) {
        if (i != primary_idx && lsl_get_nominal_srate(found[i]) > 0.0 &&
            lsl_get_channel_format(found[i]) != cft_string) {
            secondary_idx = i;
            break;
        }
    }
    if (primary_idx < 0) {
        fprintf(stderr, "[soak] no regular numeric stream found\n");
        return 1;
    }

    lsl_streaminfo primary = found[primary_idx];
    int ch = lsl_get_channel_count(primary);
    double srate = lsl_get_nominal_srate(primary);
    double sec_srate = secondary_idx >= 0 ? lsl_get_nominal_srate(found[secondary_idx]) : 0.0;

    int32_t ec = 0;
    lsl_inlet hw_in = lsl_create_inlet(primary, 360, 0, 1);
    lsl_open_stream(hw_in, 10.0, &ec);
    if (ec != 0) {
        fprintf(stderr, "[soak] failed to open primary inlet (ec=%d)\n", ec);
        return 1;
    }

    /* Local comp/1 loopback probe to monitor live compression ratio over 8 hours. */
    char relay_name[64];
    snprintf(relay_name, sizeof(relay_name), "ls_soak_comp_%d", (int)getpid());
    lsl_streaminfo r_info = lsl_create_streaminfo(relay_name, "CompProbe", ch, srate, cft_float32, relay_name);
    lsl_outlet r_out = lsl_create_outlet(r_info, 0, 60);
    lsl_streaminfo r_res[2];
    lsl_inlet r_in = NULL;
    if (r_out && lsl_resolve_byprop(r_res, 2, "name", relay_name, 1, 3.0) > 0) {
        r_in = lsl_create_inlet(r_res[0], 60, 0, 1);
        lsl_open_stream(r_in, 5.0, &ec);
        lsl_destroy_streaminfo(r_res[0]);
    }

    fn_sync_create f_sg_create = (fn_sync_create)dlsym(RTLD_DEFAULT, "labstream_sync_create");
    fn_sync_total_ch f_sg_ch = (fn_sync_total_ch)dlsym(RTLD_DEFAULT, "labstream_sync_total_channels");
    fn_sync_pull f_sg_pull = (fn_sync_pull)dlsym(RTLD_DEFAULT, "labstream_sync_pull");
    fn_sync_destroy f_sg_destroy = (fn_sync_destroy)dlsym(RTLD_DEFAULT, "labstream_sync_destroy");
    fn_inlet_comp_ratio f_ratio = (fn_inlet_comp_ratio)dlsym(RTLD_DEFAULT, "labstream_inlet_compression_ratio");

    lsl_streaminfo sg_infos[2];
    sg_infos[0] = primary;
    uint32_t sg_cnt = 1;
    if (secondary_idx >= 0) {
        sg_infos[1] = found[secondary_idx];
        sg_cnt = 2;
    }
    labstream_sync_group sg = NULL;
    uint32_t sg_tch = 0;
    if (f_sg_create && f_sg_pull) {
        sg = f_sg_create(sg_infos, sg_cnt, srate, 16, 1, 8.0);
        if (sg) sg_tch = f_sg_ch(sg);
    }

    FILE *out_f = fopen(out_path, "w");
    if (!out_f) {
        fprintf(stderr, "[soak] cannot open %s for writing\n", out_path);
        return 1;
    }

    /* Fixed pre-allocated buffers (zero per-loop malloc). */
    const size_t max_chunk = 2048;
    float *fbuf = (float *)malloc(max_chunk * (size_t)ch * sizeof(float));
    double *tbuf = (double *)malloc(max_chunk * sizeof(double));
    float *rbuf = (float *)malloc(max_chunk * (size_t)ch * sizeof(float));
    double *rtbuf = (double *)malloc(max_chunk * sizeof(double));

    const uint32_t sg_cap = 256;
    double *sg_data = sg_tch ? (double *)malloc((size_t)(sg_cap * sg_tch) * sizeof(double)) : NULL;
    double *sg_ts = sg_tch ? (double *)malloc((size_t)sg_cap * sizeof(double)) : NULL;
    uint64_t *sg_mask = sg_tch ? (uint64_t *)malloc((size_t)sg_cap * sizeof(uint64_t)) : NULL;

    const size_t dt_cap = 16384;
    double *dt_ms = (double *)malloc(dt_cap * sizeof(double));
    size_t n_dt = 0;

    double total_sec = hours * 3600.0;
    double t_start = mono_sec();
    double win_t0 = t_start;
    double win_cpu0 = cpu_sec();
    double next_flush = t_start + 15.0; /* Early 15 s sanity checkpoint, then every interval_s. */
    double prev_chunk_w = -1.0;

    uint64_t samples_total = 0, samples_win = 0;
    uint64_t vals_win = 0, finite_win = 0;
    uint64_t sync_rows_total = 0, sync_rows_win = 0;
    uint64_t sync_gaps_total = 0, sync_gaps_win = 0;
    uint64_t checkpoints = 0;

    fprintf(stderr, "[soak] started %.2f h soak | primary: %d ch @ %.1f Hz | secondary: %.1f Hz | sync_streams=%u\n",
            hours, ch, srate, sec_srate, sg ? sg_cnt : 0);
    fflush(stderr);

    while (!g_stop && (mono_sec() - t_start) < total_sec) {
        /* 1. Drain primary direct inlet (non-blocking) + feed comp/1 probe. */
        unsigned long elems = lsl_pull_chunk_f(
            hw_in, fbuf, tbuf, (unsigned long)(max_chunk * (size_t)ch), (unsigned long)max_chunk, 0.0, &ec);
        unsigned long ns = elems / (unsigned long)ch;
        if (ns > 0) {
            double now_w = mono_sec();
            if (prev_chunk_w >= 0.0 && n_dt < dt_cap) {
                dt_ms[n_dt++] = (now_w - prev_chunk_w) * 1000.0;
            }
            prev_chunk_w = now_w;
            samples_total += ns;
            samples_win += ns;
            for (unsigned long k = 0; k < elems; k++) {
                vals_win++;
                if (isfinite(fbuf[k])) finite_win++;
            }
            if (r_out && r_in) {
                lsl_push_chunk_ftnp(r_out, fbuf, elems, tbuf, 1);
                lsl_pull_chunk_f(r_in, rbuf, rtbuf, (unsigned long)(max_chunk * (size_t)ch), (unsigned long)max_chunk, 0.0, &ec);
            }
        }

        /* 2. Pull dual-stream SyncGroup (20 ms wait paces the loop at low CPU). */
        if (sg) {
            int32_t got = f_sg_pull(sg, sg_data, sg_ts, sg_mask, sg_cap, 0.02);
            if (got > 0) {
                sync_rows_total += (uint64_t)got;
                sync_rows_win += (uint64_t)got;
                for (int32_t r = 0; r < got; r++) {
                    if ((sg_mask[r] & 1ULL) != 0) {
                        sync_gaps_total++;
                        sync_gaps_win++;
                    }
                }
            }
        } else {
            usleep(20000);
        }

        /* 3. Periodic checkpoint flush. */
        double now_w = mono_sec();
        if (now_w >= next_flush) {
            double win_dt = now_w - win_t0;
            double win_cpu = cpu_sec() - win_cpu0;
            double cpu_pct = win_dt > 0.0 ? (win_cpu / win_dt) * 100.0 : 0.0;
            double eff_hz = win_dt > 0.0 ? (double)samples_win / win_dt : 0.0;
            double fin_pct = vals_win > 0 ? (100.0 * (double)finite_win / (double)vals_win) : 100.0;
            double comp_ratio = (r_in && f_ratio) ? f_ratio(r_in) : 1.0;

            int32_t tc_ec = 0;
            double tc_s = lsl_time_correction(hw_in, 1.0, &tc_ec);
            double tc_ms = (tc_ec == 0 && isfinite(tc_s)) ? tc_s * 1000.0 : 0.0;

            qsort(dt_ms, n_dt, sizeof(double), cmp_dbl);
            double dt_p95 = pct(dt_ms, n_dt, 0.95);
            double dt_max = pct(dt_ms, n_dt, 1.00);

            char utc[32];
            utc_iso(utc, sizeof(utc));
            double rss = rss_mb();
            int fds = open_fd_count();

            fprintf(out_f,
                    "{\"elapsed_s\":%.1f,\"utc\":\"%s\",\"channels\":%d,"
                    "\"nominal_srate\":%.1f,\"secondary_srate\":%.1f,\"sync_streams\":%u,"
                    "\"samples_win\":%llu,\"samples_total\":%llu,\"eff_srate\":%.2f,"
                    "\"finite_pct\":%.2f,\"chunk_dt_p95_ms\":%.2f,\"chunk_dt_max_ms\":%.2f,"
                    "\"time_corr_ms\":%.4f,\"time_corr_ok\":%d,\"comp_ratio\":%.4f,"
                    "\"sync_rows_win\":%llu,\"sync_rows_total\":%llu,"
                    "\"sync_gaps_win\":%llu,\"sync_gaps_total\":%llu,"
                    "\"cpu_pct\":%.2f,\"rss_mb\":%.2f,\"open_fds\":%d}\n",
                    now_w - t_start, utc, ch, srate, sec_srate, sg ? sg_cnt : 0,
                    (unsigned long long)samples_win, (unsigned long long)samples_total, eff_hz,
                    fin_pct, dt_p95, dt_max, tc_ms, tc_ec == 0 ? 1 : 0, comp_ratio,
                    (unsigned long long)sync_rows_win, (unsigned long long)sync_rows_total,
                    (unsigned long long)sync_gaps_win, (unsigned long long)sync_gaps_total,
                    cpu_pct, rss, fds);
            fflush(out_f);

            checkpoints++;
            samples_win = 0;
            vals_win = 0;
            finite_win = 0;
            sync_rows_win = 0;
            sync_gaps_win = 0;
            n_dt = 0;
            win_t0 = mono_sec();
            win_cpu0 = cpu_sec();
            next_flush = t_start + (double)checkpoints * interval_s;
            if (next_flush <= win_t0 + 5.0) next_flush = win_t0 + interval_s;
        }
    }

    fclose(out_f);
    if (sg) f_sg_destroy(sg);
    if (r_in) lsl_destroy_inlet(r_in);
    if (r_out) lsl_destroy_outlet(r_out);
    lsl_destroy_streaminfo(r_info);
    lsl_destroy_inlet(hw_in);
    for (int i = 0; i < n_found; i++) lsl_destroy_streaminfo(found[i]);
    free(fbuf);
    free(tbuf);
    free(rbuf);
    free(rtbuf);
    free(sg_data);
    free(sg_ts);
    free(sg_mask);
    free(dt_ms);
    fprintf(stderr, "[soak] finished cleanly after %.1f s (%llu checkpoints)\n",
            mono_sec() - t_start, (unsigned long long)checkpoints);
    return 0;
}
