/*
 * C smoke program for the marauders C ABI .
 *
 * Built and run by crates/marauders-ffi/tests/c_smoke.rs, which passes the
 * page URL as argv[1]. It exercises every allocating function and its free
 * function, including the error paths, so a leak checker sees every allocation.
 * Exit status 0 means every call returned what the header promises.
 */
#include <stdio.h>
#include <string.h>
#include <stdint.h>
#include "marauders.h"

#define CHECK(call)                                                          \
    do {                                                                     \
        int rc_ = (call);                                                    \
        if (rc_ != MM_OK) {                                                  \
            fprintf(stderr, "%s:%d: %s returned %d: %s\n", __FILE__,         \
                    __LINE__, #call, rc_, mm_last_error());                  \
            return 1;                                                        \
        }                                                                    \
    } while (0)

#define EXPECT(cond)                                                         \
    do {                                                                     \
        if (!(cond)) {                                                       \
            fprintf(stderr, "%s:%d: expectation failed: %s\n", __FILE__,    \
                    __LINE__, #cond);                                        \
            return 1;                                                        \
        }                                                                    \
    } while (0)

static const char *SCHEMA =
    "{\"name\":\"smoke\",\"fields\":{\"title\":{\"css\":\"h1\",\"type\":\"str\",\"required\":true}}}";

int main(int argc, char **argv) {
    if (argc != 2) {
        fprintf(stderr, "usage: ffi_smoke URL\n");
        return 2;
    }
    const char *url = argv[1];

    /* Config: set values, fetch, read the result, free everything. */
    mm_config_t *cfg = NULL;
    CHECK(mm_config_new(&cfg));
    CHECK(mm_config_set_bool(cfg, "ssrf_block", false));
    CHECK(mm_config_set_bool(cfg, "robots_respect", false));
    CHECK(mm_config_set_u64(cfg, "max_body_bytes", 1024 * 1024));
    CHECK(mm_config_set_str(cfg, "user_agent", "ffi-smoke/1"));

    mm_result_t *res = NULL;
    CHECK(mm_fetch(cfg, url, &res));
    uint16_t status = 0;
    CHECK(mm_result_status(res, &status));
    EXPECT(status == 200);
    const char *body = NULL;
    CHECK(mm_result_body(res, &body));
    EXPECT(body != NULL && strstr(body, "Smoke title") != NULL);
    const char *kind = NULL;
    CHECK(mm_result_kind(res, &kind));
    EXPECT(kind != NULL);
    const char *text = NULL;
    CHECK(mm_result_plan(res, &text));
    EXPECT(text != NULL);
    CHECK(mm_result_stop_reason(res, &text));
    EXPECT(text == NULL);
    int64_t retry_after = 0;
    CHECK(mm_result_retry_after(res, &retry_after));
    EXPECT(retry_after == -1);
    CHECK(mm_result_final_url(res, &text));
    EXPECT(text != NULL && strcmp(text, url) == 0);
    size_t warnings = 0;
    CHECK(mm_result_warning_count(res, &warnings));
    EXPECT(warnings > 0);
    for (size_t i = 0; i < warnings; i++) {
        CHECK(mm_result_warning(res, i, &text));
        EXPECT(text != NULL);
    }
    CHECK(mm_result_warning(res, warnings, &text));
    EXPECT(text == NULL);
    EXPECT(mm_result_plan(NULL, &text) == MM_ERR_NULL_POINTER);

    /* Extraction: the result of mm_extract_json is its own allocation. */
    mm_extracted_t *ex = NULL;
    CHECK(mm_extract_json(SCHEMA, url, body, &ex));
    const char *json = NULL;
    CHECK(mm_extracted_json(ex, &json));
    EXPECT(strstr(json, "Smoke title") != NULL);
    mm_extracted_free(ex);
    mm_result_free(res);

    /* Error paths: each failing call leaves its out-pointer untouched. */
    res = NULL;
    EXPECT(mm_fetch(NULL, url, &res) == MM_ERR_NULL_POINTER);
    EXPECT(mm_fetch(cfg, "http://[bad/", &res) == MM_ERR_INVALID_URL);
    EXPECT(res == NULL);
    EXPECT(mm_config_set_u64(cfg, "no_such_key", 1) == MM_ERR_UNKNOWN_KEY);
    EXPECT(mm_error_code() == MM_ERR_UNKNOWN_KEY);
    EXPECT(strlen(mm_last_error()) > 0);

    mm_config_free(cfg);

    /* Freeing NULL is always safe. */
    mm_config_free(NULL);
    mm_result_free(NULL);
    mm_extracted_free(NULL);

    printf("ffi smoke ok\n");
    return 0;
}
