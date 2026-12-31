#include <assert.h>
#include "runner.h"

static test_resource_borrow_imported_test_own_thing_t thing;
static test_resource_borrow_imported_test_borrow_thing_t borrows[2];
static uint32_t result = 0;
static runner_waitable_set_t set;

static runner_callback_code_t finish(void) {
    assert(result == 3 * 42);
    // this traps if somebody still has a borrow
    test_resource_borrow_imported_test_thing_drop_own(thing);
    exports_runner_run_return();
    return RUNNER_CALLBACK_CODE_EXIT;
}

runner_callback_code_t exports_runner_run(void) {
    thing = test_resource_borrow_imported_test_constructor_thing();
    assert(thing.__handle != 0);

    test_resource_borrow_imported_borrow_thing_do_borrow(
        test_resource_borrow_imported_test_borrow_thing(thing)
    );

    test_resource_borrow_imported_autodrop_borrow_thing_do_borrow(
        test_resource_borrow_imported_test_borrow_thing(thing)
    );

    borrows[0] = borrows[1] = test_resource_borrow_imported_test_borrow_thing(thing);
    test_resource_borrow_imported_autodrop_borrow_thing_list_borrow_thing_t list = { borrows, 2 };
    runner_subtask_status_t status = test_resource_borrow_imported_autodrop_borrow_thing_do_borrow_async(
        borrows[0], list, &result);
    if (RUNNER_SUBTASK_STATE(status) == RUNNER_SUBTASK_RETURNED) {
        return finish();
    }
    set = runner_waitable_set_new();
    runner_waitable_join(RUNNER_SUBTASK_HANDLE(status), set);
    return RUNNER_CALLBACK_CODE_WAIT(set);
}

runner_callback_code_t exports_runner_run_callback(runner_event_t *event) {
    assert(event->event == RUNNER_EVENT_SUBTASK);
    if (RUNNER_SUBTASK_STATE(event->code) != RUNNER_SUBTASK_RETURNED) {
        return RUNNER_CALLBACK_CODE_WAIT(set);
    }
    runner_waitable_join(event->waitable, 0);
    runner_subtask_drop(event->waitable);
    runner_waitable_set_drop(set);
    return finish();
}
