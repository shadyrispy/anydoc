/*
 * Flat C ABI around lw.PPOCR.C's full-OCR pipeline, for dlopen from Rust.
 *
 * The upstream lw_ocr API carries nested option structs and a packed UTF-8
 * text buffer; mirroring those layouts in Rust would tie anydoc to the exact
 * header revision. This shim keeps that knowledge in C (compiled against the
 * upstream header) and exposes three functions with plain scalars/arrays.
 *
 * Build: lw-bridge/build.sh (needs the lw.PPOCR.C source tree and a C
 * compiler for the target; the resulting liblw_anydoc.so is a build artifact,
 * not checked in).
 */

#include "lw_infer.h"

#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

void lw_anydoc_shutdown(void);

static lw_ocr* g_ocr = NULL;
static lw_ocr_line* g_lines = NULL;
static char* g_text = NULL;
static uint32_t g_line_cap = 0;
static uint64_t g_text_cap = 0;

static int fail(char* err, int err_cap, const char* what, const lw_error* error) {
    if (err != NULL && err_cap > 0) {
        if (error != NULL && error->message[0] != '\0') {
            snprintf(err, (size_t)err_cap, "%s: %s", what, error->message);
        } else {
            snprintf(err, (size_t)err_cap, "%s", what);
        }
    }
    return -1;
}

/* Loads the three models once. `cls` may be NULL/empty to skip CLS.
 * `workers` 0 keeps the runtime default, `target_width` 0 keeps 960. */
int lw_anydoc_init(const char* det, const char* cls, const char* rec, const char* dict,
                   unsigned workers, unsigned target_width, char* err, int err_cap) {
    lw_error error;
    lw_ocr_options options;
    lw_ocr_info info;
    lw_status status;

    lw_anydoc_shutdown();
    lw_error_init(&error);
    lw_ocr_options_init(&options);
    if (workers != 0u) {
        options.worker_count = workers;
    }
    if (target_width != 0u) {
        options.recognizer.target_width = target_width;
    }
    if (cls == NULL || cls[0] == '\0') {
        options.use_direction_classification = 0u;
    }
    status = lw_ocr_create(det, cls, rec, dict, &options, &g_ocr, &error);
    if (status != LW_STATUS_OK) {
        return fail(err, err_cap, lw_status_string(status), &error);
    }
    lw_ocr_info_init(&info);
    status = lw_ocr_get_info(g_ocr, &info);
    if (status != LW_STATUS_OK) {
        fail(err, err_cap, lw_status_string(status), &error);
        lw_anydoc_shutdown();
        return -1;
    }
    g_line_cap = info.max_line_capacity;
    g_text_cap = info.max_text_capacity;
    g_lines = (lw_ocr_line*)calloc(g_line_cap, sizeof(*g_lines));
    g_text = (char*)malloc((size_t)g_text_cap);
    if (g_lines == NULL || g_text == NULL) {
        fail(err, err_cap, "out of memory allocating OCR buffers", NULL);
        lw_anydoc_shutdown();
        return -1;
    }
    return 0;
}

void lw_anydoc_shutdown(void) {
    if (g_ocr != NULL) {
        lw_ocr_free(g_ocr);
        g_ocr = NULL;
    }
    free(g_lines);
    g_lines = NULL;
    free(g_text);
    g_text = NULL;
    g_line_cap = 0;
    g_text_cap = 0;
}

/* Runs full DET/CLS/REC over one RGB page.
 *
 * Outputs: `quads` holds 8 floats per line (x1,y1,...,x4,y4) in source pixels,
 * `scores` one CTC score per line, `text_out` the lines joined by '\n' (UTF-8,
 * NUL-terminated). Returns 0 on success and writes the line count/text length.
 * A line whose text would not fit leaves `text_truncated` set. */
int lw_anydoc_run(const uint8_t* rgb, unsigned width, unsigned height, float* quads,
                  unsigned quad_capacity, float* scores, char* text_out,
                  unsigned long long text_capacity, unsigned* line_count,
                  unsigned long long* text_length, int* text_truncated, char* err,
                  int err_cap) {
    lw_error error;
    lw_ocr_result result;
    lw_status status;
    uint8_t* bgr;
    size_t pixels;
    size_t i;
    unsigned emitted = 0;
    unsigned long long used = 0;
    int truncated = 0;

    if (g_ocr == NULL) {
        return fail(err, err_cap, "lw_anydoc_init was not called", NULL);
    }
    if (rgb == NULL || width == 0u || height == 0u || quads == NULL || scores == NULL ||
        text_out == NULL || text_capacity == 0u || line_count == NULL || text_length == NULL) {
        return fail(err, err_cap, "invalid arguments", NULL);
    }
    pixels = (size_t)width * (size_t)height * 3u;
    if (pixels / 3u != (size_t)width * (size_t)height) {
        return fail(err, err_cap, "page dimensions overflow", NULL);
    }
    bgr = (uint8_t*)malloc(pixels);
    if (bgr == NULL) {
        return fail(err, err_cap, "out of memory converting to BGR", NULL);
    }
    for (i = 0; i + 2 < pixels; i += 3) {
        bgr[i] = rgb[i + 2u];
        bgr[i + 1u] = rgb[i + 1u];
        bgr[i + 2u] = rgb[i];
    }

    lw_error_init(&error);
    lw_ocr_result_init(&result);
    status = lw_ocr_run_bgr_u8(g_ocr, bgr, (uint64_t)pixels, width, height, width * 3u, g_lines,
                               g_line_cap, g_text, g_text_cap, &result, &error);
    free(bgr);
    if (status != LW_STATUS_OK) {
        return fail(err, err_cap, lw_status_string(status), &error);
    }

    for (i = 0; i < result.line_count && emitted < quad_capacity; ++i) {
        const lw_ocr_line* line = &g_lines[i];
        const char* piece = g_text + line->text_offset;
        unsigned long long piece_len = line->text_length;
        if (used + piece_len + 2u > text_capacity) {
            truncated = 1;
            break;
        }
        quads[emitted * 8u + 0u] = line->box.x1;
        quads[emitted * 8u + 1u] = line->box.y1;
        quads[emitted * 8u + 2u] = line->box.x2;
        quads[emitted * 8u + 3u] = line->box.y2;
        quads[emitted * 8u + 4u] = line->box.x3;
        quads[emitted * 8u + 5u] = line->box.y3;
        quads[emitted * 8u + 6u] = line->box.x4;
        quads[emitted * 8u + 7u] = line->box.y4;
        scores[emitted] = line->recognition_score;
        memcpy(text_out + used, piece, (size_t)piece_len);
        used += piece_len;
        text_out[used++] = '\n';
        ++emitted;
    }
    if (result.line_count > emitted) {
        truncated = 1;
    }
    text_out[used] = '\0';
    *line_count = emitted;
    *text_length = used;
    if (text_truncated != NULL) {
        *text_truncated = truncated;
    }
    return 0;
}
