//@ args = '--autodrop-borrows=yes'

#include "autodropper.h"
#include <assert.h>

void exports_test_resource_borrow_imported_autodrop_borrow_thing_do_borrow(
    test_resource_borrow_imported_test_borrow_thing_t thing) {
    uint32_t result = test_resource_borrow_imported_test_method_thing_get_int(thing);
    assert(result == 42);
    // Intentionally do not drop the borrow, as it will be done automatically
}

// An async function can use its arguments until it returns the result, so it has to drop them by
// itself even with autodrop
static test_resource_borrow_imported_test_borrow_thing_t handle;
static exports_test_resource_borrow_imported_autodrop_borrow_thing_list_borrow_thing_t more;

autodropper_callback_code_t exports_test_resource_borrow_imported_autodrop_borrow_thing_do_borrow_async(
    test_resource_borrow_imported_test_borrow_thing_t h,
    exports_test_resource_borrow_imported_autodrop_borrow_thing_list_borrow_thing_t *m) {
    handle = h;
    more = *m;
    return AUTODROPPER_CALLBACK_CODE_YIELD;
}

autodropper_callback_code_t exports_test_resource_borrow_imported_autodrop_borrow_thing_do_borrow_async_callback(
    autodropper_event_t *event) {
    assert(event->event == AUTODROPPER_EVENT_NONE);
    uint32_t sum = test_resource_borrow_imported_test_method_thing_get_int(handle);
    test_resource_borrow_imported_test_thing_drop_borrow(handle);
    for (size_t i = 0; i < more.len; ++i) {
        sum += test_resource_borrow_imported_test_method_thing_get_int(more.ptr[i]);
        test_resource_borrow_imported_test_thing_drop_borrow(more.ptr[i]);
    }
    exports_test_resource_borrow_imported_autodrop_borrow_thing_list_borrow_thing_free(&more);
    exports_test_resource_borrow_imported_autodrop_borrow_thing_do_borrow_async_return(sum);
    return AUTODROPPER_CALLBACK_CODE_EXIT;
}
