/* A C smoke test for the tachyon.h ABI: builds, evaluates, calls, catches,
 * walks objects and runs a RegExp. */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "../include/tachyon.h"

static int failures = 0;

#define CHECK(cond) do { \
    if (!(cond)) { \
        fprintf(stderr, "FAIL %s:%d: %s\n", __FILE__, __LINE__, #cond); \
        failures += 1; \
    } \
} while (0)

static TachyonStr_t str(const char *text) {
    TachyonStr_t view;
    view.ptr = (const uint8_t *)text;
    view.len = strlen(text);
    return view;
}

static TachyonVal_t eval_ok(void *runtime, const char *source) {
    TachyonVal_t out = tachyon_val_undefined();
    TachyonStatus_t status = tachyon_eval(runtime, str(source), str("smoke.js"), &out);
    if (status != TACHYON_STATUS_OK) {
        char *error = tachyon_error(runtime);
        fprintf(stderr, "eval failed (%d): %s\n", (int)status, error);
        tachyon_string_free(error);
        failures += 1;
        return tachyon_val_undefined();
    }
    return out;
}

int main(void) {
    void *runtime = tachyon_runtime_new();
    CHECK(runtime != NULL);

    /* Arithmetic and a string round trip. */
    TachyonVal_t value = eval_ok(runtime, "6 * 7");
    CHECK(value.bits == 0xFFF900000000002Aull); /* int32 42 */
    value = eval_ok(runtime, "'hello'.toUpperCase()");
    TachyonBuffer_t buffer = {0};
    CHECK(tachyon_val_to_string(runtime, value, &buffer) == TACHYON_STATUS_OK);
    CHECK(buffer.len == 5 && memcmp(buffer.ptr, "HELLO", 5) == 0);
    tachyon_buffer_free(buffer);

    /* An object through the property entries. */
    TachyonVal_t object = eval_ok(runtime, "({ answer: 40 })");
    CHECK(tachyon_val_is_object(runtime, object));
    TachyonVal_t answer = tachyon_val_undefined();
    CHECK(tachyon_object_get(runtime, object, str("answer"), &answer) == TACHYON_STATUS_OK);
    CHECK(answer.bits == 0xFFF9000000000028ull); /* int32 40 */
    TachyonVal_t extra = tachyon_val_undefined();
    CHECK(tachyon_eval(runtime, str("2"), str("smoke.js"), &extra) == TACHYON_STATUS_OK);
    CHECK(tachyon_object_set(runtime, object, str("two"), extra) == TACHYON_STATUS_OK);
    TachyonVal_t two = tachyon_val_undefined();
    CHECK(tachyon_object_get(runtime, object, str("two"), &two) == TACHYON_STATUS_OK);
    CHECK(two.bits == 0xFFF9000000000002ull); /* int32 2 */
    _Bool found = 0;
    CHECK(tachyon_object_has(runtime, object, str("answer"), &found) == TACHYON_STATUS_OK);
    CHECK(found == 1);

    /* An array. */
    TachyonVal_t items[3];
    items[0] = tachyon_val_int32(1);
    items[1] = tachyon_val_int32(2);
    items[2] = tachyon_val_int32(3);
    TachyonVal_t array = tachyon_val_undefined();
    CHECK(tachyon_array_new(runtime, items, 3, &array) == TACHYON_STATUS_OK);
    CHECK(tachyon_array_length(runtime, array) == 3);

    /* A JavaScript function called from C. */
    TachyonVal_t function = eval_ok(runtime, "(function (a, b) { return a + b; })");
    TachyonVal_t result = tachyon_val_undefined();
    CHECK(tachyon_call(runtime, function, tachyon_val_undefined(), items, 2, &result)
          == TACHYON_STATUS_OK);
    CHECK(result.bits == 0xFFF9000000000003ull); /* int32 3 */

    /* A thrown exception. */
    TachyonVal_t thrown = eval_ok(runtime, "(function () { throw new RangeError('nope'); })");
    TachyonStatus_t status = tachyon_call(runtime, thrown, tachyon_val_undefined(), NULL, 0, &result);
    CHECK(status == TACHYON_STATUS_THREW);
    TachyonVal_t exception = tachyon_exception(runtime);
    TachyonBuffer_t message = {0};
    CHECK(tachyon_val_to_string(runtime, exception, &message) == TACHYON_STATUS_OK);
    CHECK(message.len >= 4 && memcmp(message.ptr, "Range", 5) == 0);
    tachyon_buffer_free(message);

    /* A syntax error is a SyntaxError the script threw. */
    status = tachyon_eval(runtime, str("let = ;"), str("bad.js"), &result);
    CHECK(status == TACHYON_STATUS_THREW);
    {
        TachyonVal_t syntax = tachyon_exception(runtime);
        TachyonBuffer_t text = {0};
        CHECK(tachyon_val_to_string(runtime, syntax, &text) == TACHYON_STATUS_OK);
        CHECK(text.len >= 9 && memcmp(text.ptr, "SyntaxError", 11) == 0);
        tachyon_buffer_free(text);
    }

    /* A RegExp compiled and run from C. */
    void *regexp = tachyon_regexp_compile(runtime, str("(\\d+)-(\\d+)"), str("g"));
    CHECK(regexp != NULL);
    const uint16_t input[] = u"ab 12-34 cd";
    int64_t ranges[8];
    size_t captures = 0;
    status = tachyon_regexp_exec(runtime, regexp, input, 11, 0, ranges, 8, &captures);
    CHECK(status == TACHYON_STATUS_OK);
    CHECK(captures == 3);
    CHECK(ranges[0] == 3 && ranges[1] == 8);
    CHECK(ranges[2] == 3 && ranges[3] == 5);
    CHECK(ranges[4] == 6 && ranges[5] == 8);
    tachyon_regexp_free(regexp);

    /* GC keeps what the C side holds. */
    tachyon_gc(runtime);
    CHECK(tachyon_object_get(runtime, object, str("answer"), &answer) == TACHYON_STATUS_OK);
    CHECK(answer.bits == 0xFFF9000000000028ull); /* int32 40 */

    /* Compiled scripts run again. */
    void *script = tachyon_compile(runtime, str("40 + 2"), str("compiled.js"));
    CHECK(script != NULL);
    TachyonVal_t scripted = tachyon_val_undefined();
    CHECK(tachyon_execute(runtime, script, &scripted) == TACHYON_STATUS_OK);
    CHECK(scripted.bits == 0xFFF900000000002Aull); /* int32 42 */
    tachyon_script_free(script);

    tachyon_runtime_free(runtime);
    if (failures == 0) {
        printf("tachyon-ffi smoke: ok\n");
        return 0;
    }
    printf("tachyon-ffi smoke: %d failure(s)\n", failures);
    return 1;
}
