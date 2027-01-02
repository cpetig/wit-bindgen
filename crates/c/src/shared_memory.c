
// Values in shared memory

// Checks a value and everything it refers to once, so that it can be accessed by plain pointers
// afterwards. The contents must not change any more, so the block has to be leased before.
typedef struct {
  const uint8_t *end;
  // The data of lists and strings must not overlap. This limits the time to check a block.
  size_t budget;
} $w_shm_checker_t;

typedef bool (*$w_shm_check_t)($w_shm_checker_t *checker, const uint8_t *p);

// The elements of the list (or string) at `p`, NULL if they are not valid
static const uint8_t *$w_shm_elements($w_shm_checker_t *checker, const uint8_t *p, size_t size, size_t align) {
  const $w_flat_string_t *list = (const $w_flat_string_t *) p;
  if (list->len == 0) {
    return p; // the offset has no meaning
  }
  size_t available = (size_t) (checker->end - p);
  uint64_t bytes = (uint64_t) list->len * size;
  if (list->offset < sizeof(*list) || list->offset > available || bytes > available - list->offset ||
      bytes > checker->budget || (uintptr_t) (p + list->offset) % align != 0) {
    return NULL;
  }
  checker->budget -= (size_t) bytes;
  return p + list->offset;
}

__attribute__((unused))
static bool $w_shm_check_list($w_shm_checker_t *checker, const uint8_t *p, size_t size, size_t align, $w_shm_check_t check) {
  uint32_t len = ((const $w_flat_string_t *) p)->len;
  const uint8_t *data = $w_shm_elements(checker, p, size, align);
  if (data == NULL) {
    return false;
  }
  for (uint32_t i = 0; check != NULL && i < len; ++i) {
    if (!check(checker, data + i * size)) {
      return false;
    }
  }
  return true;
}

// `list` with a fixed length
__attribute__((unused))
static bool $w_shm_check_array($w_shm_checker_t *checker, const uint8_t *p, uint32_t len, size_t size, $w_shm_check_t check) {
  for (uint32_t i = 0; i < len; ++i) {
    if (!check(checker, p + i * size)) {
      return false;
    }
  }
  return true;
}

// Well-formed UTF-8: no overlong encodings, surrogates or values above 0x10ffff
static bool $w_shm_valid_utf8(const uint8_t *p, size_t len) {
  const uint8_t *end = p + len;
  while (p != end) {
    uint8_t first = *p++;
    uint8_t low = 0x80, high = 0xbf; // range of the second byte
    size_t more;
    if (first < 0x80) {
      continue;
    } else if (first >= 0xc2 && first <= 0xdf) {
      more = 1;
    } else if (first >= 0xe0 && first <= 0xef) {
      more = 2;
      if (first == 0xe0) low = 0xa0;
      if (first == 0xed) high = 0x9f;
    } else if (first >= 0xf0 && first <= 0xf4) {
      more = 3;
      if (first == 0xf0) low = 0x90;
      if (first == 0xf4) high = 0x8f;
    } else {
      return false;
    }
    if ((size_t) (end - p) < more || *p < low || *p > high) {
      return false;
    }
    for (size_t i = 1; i < more; ++i) {
      if (p[i] < 0x80 || p[i] > 0xbf) {
        return false;
      }
    }
    p += more;
  }
  return true;
}

__attribute__((unused))
static bool $w_flat_bool_check($w_shm_checker_t *checker, const uint8_t *p) {
  (void) checker;
  return *p <= 1;
}

__attribute__((unused))
static bool $w_flat_char_check($w_shm_checker_t *checker, const uint8_t *p) {
  uint32_t c = *(const uint32_t *) p;
  (void) checker;
  return c < 0xd800 || (c >= 0xe000 && c <= 0x10ffff);
}

__attribute__((unused))
static bool $w_flat_string_check($w_shm_checker_t *checker, const uint8_t *p) {
  uint32_t len = ((const $w_flat_string_t *) p)->len;
  const uint8_t *data = $w_shm_elements(checker, p, 1, 1);
  return data != NULL && $w_shm_valid_utf8(data, len);
}

// The host needs a position in linear memory to attach a block. If the component didn't donate
// enough (`add-storage`), the linear memory grows, bypassing the allocator. The host uses it again
// after `detach`, so this ends once there is room for all simultaneous attachments.
//
// `address` is a resource only to get its size right, the handle is the address itself. This is
// correct for wasm32 and the symmetric ABI, but handles are still 32 bits wide with a 64 bit memory.
#ifdef __wasm__
_Static_assert(sizeof($HANDLE) >= sizeof(void *),
               "shared memory doesn't support wasm64: a handle can't contain an address");
#endif
static $w_shm_status_t $w_shm_grow(uint32_t size) {
#ifdef __wasm__
  const size_t page = 65536;
  size_t pages = ((size_t) size + page - 1) / page;
  size_t previous = __builtin_wasm_memory_grow(0, pages);
  if (previous != (size_t) -1) {
    $x_memory_area_t storage;
    storage.addr.__handle = ($HANDLE) (previous * page);
    storage.size = (uint32_t) (pages * page);
    return $w_shm_host_add_storage(&storage);
  }
#else
  (void) size;
#endif
  return $W_SHM_HOST_ERROR($X_ERROR_NO_STORAGE);
}

static $w_shm_status_t $w_shm_attach($x_borrow_memory_block_t block, $x_attach_options_t options, $x_memory_area_t *area) {
  $w_shm_status_t status = $w_shm_host_attach(block, options, area);
  if (status == $W_SHM_HOST_ERROR($X_ERROR_NO_STORAGE)) {
    status = $w_shm_grow($x_method_memory_block_minimum_size(block));
    if (status == $W_SHM_OK) {
      status = $w_shm_host_attach(block, options, area);
    }
  }
  return status;
}

static $w_shm_status_t $w_shm_attach_lease($x_borrow_lease_t lease, $x_memory_area_t *area) {
  $w_shm_status_t status = $w_shm_host_attach_lease(lease, area);
  if (status == $W_SHM_HOST_ERROR($X_ERROR_NO_STORAGE)) {
    status = $w_shm_grow($x_method_lease_minimum_size(lease));
    if (status == $W_SHM_OK) {
      status = $w_shm_host_attach_lease(lease, area);
    }
  }
  return status;
}

void $w_shm_close($w_shm_reader_t *reader) {
  if (reader->attached && reader->is_lease) {
    $x_method_lease_detach(($x_borrow_lease_t) { reader->handle });
  } else if (reader->attached) {
    // shared: nothing gets consumed
    $x_method_memory_block_detach(($x_borrow_memory_block_t) { reader->handle }, 0);
  }
  free(reader->copy);
  reader->attached = false;
  reader->copy = NULL;
}

// `check` can be NULL
static $w_shm_status_t $w_shm_read($HANDLE handle, bool is_lease, $w_shm_reader_t *reader, const void **value, size_t size, size_t align, $w_shm_check_t check, const uint8_t *schema, size_t schema_len) {
  $w_shm_status_t status = $W_SHM_OK;
  $x_memory_area_t area;
  $x_block_layout_t layout;
  // only one of them is used
  $x_borrow_lease_t lease = { handle };
  $x_borrow_memory_block_t block = { handle };
  reader->handle = handle;
  reader->is_lease = is_lease;
  reader->copy = NULL;
  reader->attached = false;
  *value = NULL;
  if (is_lease) {
    $x_method_lease_layout(lease, &layout);
  } else {
    $x_method_memory_block_layout(block, &layout);
  }
  // a copy of a less aligned partition would have a different alignment
  bool can_copy = layout.alignment >= 8;
  bool copy = can_copy && !layout.prefer_attach;
  if (!copy) {
    status = is_lease ? $w_shm_attach_lease(lease, &area) : $w_shm_attach(block, $X_ATTACH_OPTIONS_SHARED, &area);
    if (status == $W_SHM_OK) {
      reader->attached = true;
    } else if (can_copy && status == $W_SHM_HOST_ERROR($X_ERROR_BUSY)) {
      // the host limits the number of attached blocks, a copy doesn't count
      copy = true;
    } else {
      return status;
    }
  }
  if (copy) {
    reader->copy = malloc(layout.valid == 0 ? 1 : layout.valid);
    if (reader->copy == NULL) {
      return $W_SHM_HOST_ERROR($X_ERROR_NO_STORAGE);
    }
    area.addr.__handle = ($HANDLE) (uintptr_t) reader->copy;
    area.size = layout.valid;
    status = is_lease ? $w_shm_host_read_lease(lease, &area) : $w_shm_host_read(block, &area);
  }
  if (status == $W_SHM_OK) {
    const uint8_t *start = (const uint8_t *) (uintptr_t) area.addr.__handle;
    $w_shm_checker_t checker;
    if (area.size >= size && (uintptr_t) start % align == 0) {
      checker.end = start + area.size;
      checker.budget = area.size - size;
      // perhaps the host did this already, see `$w_shm_finish`
      $w_list_u8_t type = { (uint8_t *) schema, schema_len };
      if (check == NULL ||
          (is_lease ? $x_method_lease_is_checked(lease, &type) : $x_method_memory_block_is_checked(block, &type)) ||
          check(&checker, start)) {
        *value = start;
        return $W_SHM_OK;
      }
    }
    status = $W_SHM_INVALID;
  }
  $w_shm_close(reader);
  return status;
}

static void *$w_shm_reserve($w_shm_writer_t *writer, size_t count, size_t size, size_t align) {
  if (writer->status != $W_SHM_OK) {
    return NULL;
  }
  size_t padding = -((uintptr_t) writer->start + writer->used) % align;
  size_t available = writer->size - writer->used;
  if (padding > available || count > (available - padding) / size) {
    writer->status = $W_SHM_TOO_SMALL;
    return NULL;
  }
  uint8_t *result = writer->start + writer->used + padding;
  memset(writer->start + writer->used, 0, padding + count * size);
  writer->used += (uint32_t) (padding + count * size);
  return result;
}

void *$w_shm_allocate($w_shm_writer_t *writer, void *list, size_t count, size_t size, size_t align) {
  $w_flat_string_t *dest = ($w_flat_string_t *) list;
  if ((uintptr_t) list - (uintptr_t) writer->start >= writer->used) {
    // the list isn't part of this value
    if (writer->status == $W_SHM_OK) {
      writer->status = $W_SHM_INVALID;
    }
    return NULL;
  }
  uint8_t *data = (uint8_t *) $w_shm_reserve(writer, count, size, align);
  if (data != NULL) {
    dest->offset = (uint32_t) (data - (uint8_t *) list);
    dest->len = (uint32_t) count;
  }
  return data;
}

bool $w_flat_string_set($w_shm_writer_t *writer, $w_flat_string_t *string, const char *text, size_t len) {
  if (!$w_shm_valid_utf8((const uint8_t *) text, len)) {
    if (writer->status == $W_SHM_OK) {
      writer->status = $W_SHM_INVALID;
    }
    return false;
  }
  void *dest = $w_shm_allocate(writer, string, len, 1, 1);
  if (dest != NULL && len > 0) {
    memcpy(dest, text, len);
  }
  return dest != NULL;
}

static $w_shm_status_t $w_shm_create($w_shm_writer_t *writer, $x_borrow_memory_block_t buffer, void **value, size_t size, size_t align) {
  $x_memory_area_t area;
  $w_shm_status_t status = $w_shm_attach(buffer, $X_ATTACH_OPTIONS_WRITE | $X_ATTACH_OPTIONS_SHARED, &area);
  *value = NULL;
  writer->block = buffer;
  writer->start = NULL;
  writer->size = 0;
  writer->used = 0;
  writer->status = status;
  if (status != $W_SHM_OK) {
    return status;
  }
  writer->start = (uint8_t *) (uintptr_t) area.addr.__handle;
  writer->size = area.size;
  *value = $w_shm_reserve(writer, 1, size, align);
  if (*value == NULL) {
    $x_method_memory_block_detach(buffer, 0);
    writer->start = NULL;
  }
  return writer->status;
}

// The host checks the contents, so that the readers don't have to
static $w_shm_status_t $w_shm_finish($w_shm_writer_t *writer, const uint8_t *schema, size_t schema_len) {
  if (writer->start != NULL && writer->status == $W_SHM_OK) {
    $w_list_u8_t type = { (uint8_t *) schema, schema_len };
    writer->status = $w_shm_host_detach_checked(writer->block, writer->used, &type);
    if (writer->status == $W_SHM_HOST_ERROR($X_ERROR_INVALID)) {
      writer->status = $W_SHM_INVALID;
    }
  } else if (writer->start != NULL) {
    $x_method_memory_block_detach(writer->block, 0);
  }
  writer->start = NULL;
  return writer->status;
}

static $w_shm_status_t $w_shm_publish($w_shm_writer_t *writer, const uint8_t *schema, size_t schema_len, $x_own_lease_t *lease) {
  $w_shm_status_t status = $w_shm_finish(writer, schema, schema_len);
  return status == $W_SHM_OK ? $w_shm_host_lease(writer->block, lease) : status;
}

$x_own_memory_block_t $w_shm_pool_take($w_shm_pool_t *pool) {
  for (uint32_t i = pool->count; i-- > 0;) {
    $x_own_memory_block_t buffer = pool->free[i];
    $x_block_layout_t layout;
    $x_method_memory_block_layout($x_borrow_memory_block(buffer), &layout);
    bool too_small = layout.size < pool->size;
    // fails while there is a lease
    if (too_small || $w_shm_host_clear($x_borrow_memory_block(buffer)) == $W_SHM_OK) {
      pool->free[i] = pool->free[--pool->count];
      if (!too_small) {
        return buffer;
      }
      $x_memory_block_drop_own(buffer);
    }
  }
  return $x_constructor_memory_block(pool->size == 0 ? 1 : pool->size);
}

void $w_shm_pool_put($w_shm_pool_t *pool, $x_own_memory_block_t buffer) {
  if (pool->count < $W_SHM_POOL_BUFFERS) {
    pool->free[pool->count++] = buffer;
  } else {
    $x_memory_block_drop_own(buffer);
  }
}

void $w_shm_pool_clear($w_shm_pool_t *pool) {
  while (pool->count > 0) {
    $x_memory_block_drop_own(pool->free[--pool->count]);
  }
}

// from now on results need the size of this buffer
__attribute__((unused))
static void $w_shm_pool_grow($w_shm_pool_t *pool, $x_own_memory_block_t buffer) {
  $x_block_layout_t layout;
  $x_method_memory_block_layout($x_borrow_memory_block(buffer), &layout);
  if (pool->size < layout.size) {
    pool->size = layout.size;
  }
}

void $w_shm_overflow($x_own_memory_block_t buffer, uint32_t required, $x_returned_t *ret) {
  ret->is_err = true;
  ret->val.err.unused = buffer;
  ret->val.err.required = required;
}

__attribute__((unused))
static bool $w_shm_receive($w_shm_pool_t *pool, $x_returned_t *returned, $x_own_memory_block_t *block, $w_shm_status_t *status) {
  *status = $W_SHM_OK;
  if (!returned->is_err) {
    *block = returned->val.ok;
    $w_shm_pool_grow(pool, *block);
    return false;
  }
  $x_overflow_t *overflow = &returned->val.err;
  $x_block_layout_t layout;
  $x_method_memory_block_layout($x_borrow_memory_block(overflow->unused), &layout);
  if (pool->size < overflow->required) {
    pool->size = overflow->required;
  }
  $w_shm_pool_put(pool, overflow->unused);
  if (layout.size < overflow->required) {
    return true;
  }
  // it wouldn't help to try it again
  *status = $W_SHM_OVERFLOW;
  return false;
}

typedef bool (*$w_shm_fill_t)($w_shm_writer_t *writer, void *value, void *context);

// Returns a block containing the value: either `buffer` or a larger one, the other one is dropped
__attribute__((unused))
static $w_shm_status_t $w_shm_fill($x_own_memory_block_t buffer, size_t size, size_t align, const uint8_t *schema, size_t schema_len, $w_shm_fill_t fill, void *context, $x_own_memory_block_t *result) {
  $x_block_layout_t layout;
  $x_method_memory_block_layout($x_borrow_memory_block(buffer), &layout);
  uint32_t capacity = layout.size < 2048 ? 2048 : layout.size;
  while (true) {
    $w_shm_writer_t writer;
    void *value;
    $w_shm_status_t status = $w_shm_create(&writer, $x_borrow_memory_block(buffer), &value, size, align);
    if (status == $W_SHM_OK && !fill(&writer, value, context) && writer.status == $W_SHM_OK) {
      writer.status = $W_SHM_INVALID;
    }
    status = $w_shm_finish(&writer, schema, schema_len);
    if (status == $W_SHM_OK) {
      *result = buffer;
      return status;
    }
    $x_memory_block_drop_own(buffer);
    if (status != $W_SHM_TOO_SMALL || capacity > UINT32_MAX / 2) {
      return status;
    }
    capacity *= 2;
    buffer = $x_constructor_memory_block(capacity);
  }
}
