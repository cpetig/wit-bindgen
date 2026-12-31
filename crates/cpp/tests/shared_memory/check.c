// Access to the checks of the C runtime, which are private to the generated file
#include "c/w.c"

bool c_check(const uint8_t *start, size_t size) {
  w_shm_checker_t checker = { start + size, size - sizeof(w_flat_list_a_b_i_1_0_0_item_t) };
  return size >= sizeof(w_flat_list_a_b_i_1_0_0_item_t) &&
         w_flat_list_a_b_i_1_0_0_item_check(&checker, start);
}

const uint8_t *c_schema(size_t *size) {
  *size = sizeof(w_flat_list_a_b_i_1_0_0_item_schema);
  return w_flat_list_a_b_i_1_0_0_item_schema;
}
