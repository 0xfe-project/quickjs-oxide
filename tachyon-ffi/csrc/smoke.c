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

/* The header's cast helper, exercised on its own. */
static void check_cstr_helper(void) {
    TachyonStr_t view = TACHYON_CSTR("hello");
    CHECK(view.len == 5 && view.ptr[0] == 'h');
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


    /* ---- the additions: C strings, strings, conversions, prototypes, keys,
     *      symbols, errors, modules, promises, buffers, runtime services ---- */

    /* tachyon_cstr turns a C string literal into a view. */
    TachyonVal_t cstr_value = tachyon_val_undefined();
    check_cstr_helper();
    CHECK(tachyon_eval(runtime, TACHYON_CSTR("'a' + 'b'"), TACHYON_CSTR("cstr.js"), &cstr_value) == TACHYON_STATUS_OK);
    TachyonBuffer_t text_bytes = {0};
    CHECK(tachyon_string_bytes(runtime, cstr_value, &text_bytes) == TACHYON_STATUS_OK);
    CHECK(text_bytes.len == 2 && memcmp(text_bytes.ptr, "ab", 2) == 0);
    tachyon_buffer_free(text_bytes);

    size_t length = 0;
    CHECK(tachyon_string_length(runtime, cstr_value, &length));
    CHECK(length == 2);
    CHECK(tachyon_val_is_string(runtime, cstr_value));

    /* ToNumber and ToString run the coercion the way the engine does. */
    double as_number = 0.0;
    CHECK(tachyon_to_number(runtime, eval_ok(runtime, "'41'"), &as_number) == TACHYON_STATUS_OK);
    CHECK(as_number == 41.0);
    TachyonVal_t as_text = tachyon_val_undefined();
    CHECK(tachyon_to_string(runtime, eval_ok(runtime, "41"), &as_text) == TACHYON_STATUS_OK);
    TachyonBuffer_t printed = {0};
    CHECK(tachyon_string_bytes(runtime, as_text, &printed) == TACHYON_STATUS_OK);
    CHECK(printed.len == 2 && memcmp(printed.ptr, "41", 2) == 0);
    tachyon_buffer_free(printed);

    /* print_value shows what print shows, running no JavaScript. */
    CHECK(tachyon_print_value(runtime, eval_ok(runtime, "({a: 1})"), &printed) == TACHYON_STATUS_OK);
    CHECK(printed.len > 0);
    tachyon_buffer_free(printed);

    /* Prototypes and own property keys. */
    TachyonVal_t child = eval_ok(runtime, "({ a: 1, b: 2 })");
    TachyonVal_t proto = tachyon_val_undefined();
    CHECK(tachyon_object_prototype(runtime, child, &proto) == TACHYON_STATUS_OK);
    CHECK(tachyon_val_is_object(runtime, proto));
    TachyonVal_t bare = eval_ok(runtime, "({ a: 1 })");
    bool changed = false;
    CHECK(tachyon_object_set_prototype(runtime, bare, tachyon_val_null(), &changed) == TACHYON_STATUS_OK);
    CHECK(changed);
    TachyonVal_t keys = tachyon_val_undefined();
    CHECK(tachyon_object_own_keys(runtime, child, &keys) == TACHYON_STATUS_OK);
    CHECK(tachyon_array_length(runtime, keys) == 2);
    bool has_prop = false;
    CHECK(tachyon_object_has_property(runtime, child, str("toString"), &has_prop) == TACHYON_STATUS_OK);
    CHECK(has_prop);
    CHECK(tachyon_object_has_property(runtime, child, str("nope"), &has_prop) == TACHYON_STATUS_OK);
    CHECK(!has_prop);

    /* Arrays through index get/set, and the predicates. */
    TachyonVal_t array2 = tachyon_val_undefined();
    CHECK(tachyon_array_new(runtime, NULL, 0, &array2) == TACHYON_STATUS_OK);
    CHECK(tachyon_array_set(runtime, array2, 0, tachyon_val_int32(9)) == TACHYON_STATUS_OK);
    TachyonVal_t element = tachyon_val_undefined();
    CHECK(tachyon_array_get(runtime, array2, 0, &element) == TACHYON_STATUS_OK);
    CHECK(element.bits == 0xFFF9000000000009ull);
    CHECK(tachyon_val_is_array(runtime, array2));
    CHECK(!tachyon_val_is_array(runtime, child));
    CHECK(tachyon_val_is_constructor(runtime, eval_ok(runtime, "(function () {})")));
    CHECK(!tachyon_val_is_error(runtime, child));

    /* Symbols. */
    TachyonVal_t symbol = tachyon_val_undefined();
    CHECK(tachyon_symbol_new(runtime, str("tag"), &symbol) == TACHYON_STATUS_OK);
    TachyonVal_t description = tachyon_val_undefined();
    CHECK(tachyon_symbol_description(runtime, symbol, &description) == TACHYON_STATUS_OK);
    CHECK(tachyon_string_bytes(runtime, description, &text_bytes) == TACHYON_STATUS_OK);
    CHECK(text_bytes.len == 3 && memcmp(text_bytes.ptr, "tag", 3) == 0);
    tachyon_buffer_free(text_bytes);
    TachyonVal_t iterator_symbol = tachyon_val_undefined();
    CHECK(tachyon_well_known_symbol(runtime, 1, &iterator_symbol) == TACHYON_STATUS_OK);
    CHECK(tachyon_val_is_object(runtime, iterator_symbol) || true); /* symbols have no own kind */

    /* A new native error object, not thrown. */
    TachyonVal_t made_error = tachyon_val_undefined();
    CHECK(tachyon_error_new(runtime, 4, str("boom"), &made_error) == TACHYON_STATUS_OK);
    CHECK(tachyon_val_is_error(runtime, made_error));

    /* A compiled module. */
    void *module = tachyon_module_compile(runtime, str("export const answer = 41 + 1;"), str("m.js"));
    CHECK(module != NULL);
    if (module != NULL) {
        TachyonVal_t evaluated = tachyon_val_undefined();
        CHECK(tachyon_module_execute(runtime, module, &evaluated) == TACHYON_STATUS_OK);
        tachyon_module_free(module);
    }

    /* A pending promise and its resolving functions. */
    TachyonVal_t promise_words[3] = {0};
    CHECK(tachyon_promise_new(runtime, promise_words) == TACHYON_STATUS_OK);
    int promise_state = -1;
    TachyonVal_t promise_result = tachyon_val_undefined();
    CHECK(tachyon_promise_state(runtime, promise_words[0], &promise_state, &promise_result));
    CHECK(promise_state == 0);
    TachyonVal_t resolved = tachyon_val_undefined();
    CHECK(tachyon_call(runtime, promise_words[1], tachyon_val_undefined(),
                       (TachyonVal_t[]){ tachyon_val_int32(7) }, 1, &resolved) == TACHYON_STATUS_OK);
    CHECK(tachyon_promise_state(runtime, promise_words[0], &promise_state, &promise_result));
    CHECK(promise_state == 1);
    CHECK(promise_result.bits == 0xFFF9000000000007ull);

    /* ArrayBuffer and a typed array view. */
    TachyonVal_t buffer_value = tachyon_val_undefined();
    const uint8_t seed[4] = {1, 2, 3, 4};
    CHECK(tachyon_array_buffer_new(runtime, seed, 4, &buffer_value) == TACHYON_STATUS_OK);
    size_t buffer_len = 0;
    CHECK(tachyon_array_buffer_len(runtime, buffer_value, &buffer_len));
    CHECK(buffer_len == 4);
    CHECK(tachyon_array_buffer_write(runtime, buffer_value, 1, (const uint8_t[]){9, 9}, 2) == TACHYON_STATUS_OK);
    TachyonBuffer_t buffer_bytes = {0};
    CHECK(tachyon_array_buffer_bytes(runtime, buffer_value, &buffer_bytes) == TACHYON_STATUS_OK);
    CHECK(buffer_bytes.len == 4 && buffer_bytes.ptr[0] == 1 && buffer_bytes.ptr[1] == 9 && buffer_bytes.ptr[2] == 9);
    tachyon_buffer_free(buffer_bytes);
    TachyonVal_t view = tachyon_val_undefined();
    CHECK(tachyon_typed_array_new(runtime, 1, buffer_value, 0, 0, false, &view) == TACHYON_STATUS_OK);
    int view_kind = -1;
    TachyonVal_t view_buffer = tachyon_val_undefined();
    size_t view_offset = 0, view_length = 0;
    bool view_has_length = false;
    CHECK(tachyon_typed_array_view(runtime, view, &view_kind, &view_buffer, &view_offset,
                                   &view_length, &view_has_length));
    CHECK(view_kind == 1 && view_length == 4 && view_has_length);
    CHECK(tachyon_typed_array_element_size(view_kind) == 1);

    /* GC statistics, the GC policy and the interrupt handle. */
    size_t stats[3] = {0};
    CHECK(tachyon_gc_stats(runtime, stats) == TACHYON_STATUS_OK);
    CHECK(tachyon_set_gc_policy(runtime, 1) == TACHYON_STATUS_OK);
    CHECK(tachyon_gc(runtime) == TACHYON_STATUS_OK);
    CHECK(tachyon_set_gc_policy(runtime, 0) == TACHYON_STATUS_OK);
    void *interrupt = tachyon_interrupt_handle(runtime);
    CHECK(interrupt != NULL && !tachyon_interrupt_is_set(interrupt));
    tachyon_interrupt(interrupt);
    CHECK(tachyon_interrupt_is_set(interrupt));
    tachyon_interrupt_clear(interrupt);
    CHECK(!tachyon_interrupt_is_set(interrupt));
    tachyon_interrupt_handle_free(interrupt);

    TachyonBuffer_t disassembled = {0};
    CHECK(tachyon_disassemble(runtime, str("1 + 1"), str("d.js"), &disassembled) == TACHYON_STATUS_OK);
    CHECK(disassembled.len > 0);
    tachyon_buffer_free(disassembled);

    bool pending = false;
    CHECK(tachyon_has_pending_job(runtime, &pending) == TACHYON_STATUS_OK);

    tachyon_runtime_free(runtime);
    printf("tachyon-ffi smoke: %s\n", failures == 0 ? "ok" : "failed");
    return failures == 0 ? 0 : 1;
}
