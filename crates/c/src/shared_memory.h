
// Values in shared memory (`--shared-memory`)
//
// The layout is the one of the canonical ABI for 32 bit memories, except that lists and strings
// are located by an offset relative to their own position. So the data is independent of its address
// and gets accessed in place. Don't copy a value containing lists or strings by assignment.
//
// Each type passed in shared memory has a prefix (written as `T` here) with these functions:
// - `T_create`, then fill in the value, then `T_publish` creates an immutable block
// - `T_read` attaches (or copies) and checks a block, then use the value, then `$w_shm_close`
// - `T_receive` gets the result of an imported function
// - `T_fill` or `T_forward` create the result of an exported function

typedef uint8_t $w_shm_status_t;
#define $W_SHM_OK 0
// The host couldn't attach, lease or read the block, `error` is one of $X_ERROR_*.
// The error BUSY for a buffer means that a block created from it is still in use.
#define $W_SHM_HOST_ERROR(error) ((error) + 1)
// the value doesn't fit into the buffer
#define $W_SHM_TOO_SMALL 64
// the contents are not a valid value of this type
#define $W_SHM_INVALID 65
// The buffer is too small for the result and the callee didn't provide a larger one
#define $W_SHM_OVERFLOW 66

// Read access to a block, until `$w_shm_close`
typedef struct $w_shm_reader_t {
  $x_borrow_memory_block_t block;
  void *copy;
  bool attached;
} $w_shm_reader_t;

void $w_shm_close($w_shm_reader_t *reader);

// Creates a value in place. New elements are zero initialized, which is a valid value for every
// type: empty, no value, false, 0, or the first case. An error is remembered in `status`, so it is sufficient to
// check the pointers returned by `T_allocate`.
typedef struct $w_shm_writer_t {
  $x_borrow_memory_block_t block;
  uint8_t *start;
  uint32_t size;
  uint32_t used;
  $w_shm_status_t status;
} $w_shm_writer_t;

// Used by `T_allocate`: `list` is part of the value
void *$w_shm_allocate($w_shm_writer_t *writer, void *list, size_t count, size_t size, size_t align);

// always UTF-8, not terminated by a zero
typedef struct $w_flat_string_t {
  uint32_t offset;
  uint32_t len;
} $w_flat_string_t;

static inline const char *$w_flat_string_data(const $w_flat_string_t *string) {
  return (const char *) string + string->offset;
}

bool $w_flat_string_set($w_shm_writer_t *writer, $w_flat_string_t *string, const char *text, size_t len);
