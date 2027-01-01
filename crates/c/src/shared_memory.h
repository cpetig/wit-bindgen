
// Values in shared memory (`--shared-memory`)
//
// The layout is the one of the canonical ABI for 32 bit memories, except that lists and strings
// are located by an offset relative to their own position. So the data is independent of its address
// and gets accessed in place. Don't copy a value containing lists or strings by assignment.
//
// Each type passed in shared memory has a prefix (written as `T` here) and two kinds of handles:
// - `T_block_t` is a lease: shared read access, the contents can't change while it exists. This is used
//   for arguments (as `T_borrow_t`) and for the elements of streams and futures.
// - `T_owned_t` hands over the memory together with the value, this is the result of a function. In
//   exchange the caller hands over an empty block, see `$w_shm_pool_t`.
// These are the most important functions:
// - `T_create`, then fill in the value, then either `T_publish` (creates a lease, the memory remains ours)
//   or `T_complete` (the memory becomes a part of the value)
// - `T_read` or `T_read_owned` attach (or copy) and check a block, then use the value,
//   then `$w_shm_close`
// - `T_receive` gets the result of an imported function
// - `T_fill` and `T_return` create the result of an exported function

typedef uint8_t $w_shm_status_t;
#define $W_SHM_OK 0
// The host couldn't attach, lease or read the block, `error` is one of $X_ERROR_*.
// The error BUSY for a buffer means that a lease created from it is still in use.
#define $W_SHM_HOST_ERROR(error) ((error) + 1)
// the value doesn't fit into the buffer
#define $W_SHM_TOO_SMALL 64
// the contents are not a valid value of this type
#define $W_SHM_INVALID 65
// The callee refuses a buffer which has the size it asks for
#define $W_SHM_OVERFLOW 66

// Read access to a block, until `$w_shm_close`
typedef struct $w_shm_reader_t {
  $HANDLE handle;
  // otherwise it is a memory block
  bool is_lease;
  bool attached;
  void *copy;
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

// Empty buffers for the results of functions. A call hands over one of them and returns a different one
// with the result, so after some calls there are enough buffers of a sufficient size, independent
// of the order. Initialize it with the size in bytes of a typical result: `$w_shm_pool_t pool = { 1024 };`
#define $W_SHM_POOL_BUFFERS 16
typedef struct $w_shm_pool_t {
  // of new buffers, smaller ones aren't kept. This grows if it isn't sufficient.
  uint32_t size;
  uint32_t count;
  $x_own_memory_block_t free[$W_SHM_POOL_BUFFERS];
} $w_shm_pool_t;

// A buffer which nobody reads any more, or a new one
$x_own_memory_block_t $w_shm_pool_take($w_shm_pool_t *pool);
void $w_shm_pool_put($w_shm_pool_t *pool, $x_own_memory_block_t buffer);
// drop all buffers
void $w_shm_pool_clear($w_shm_pool_t *pool);

// The result of an exported function: `buffer` is too small and the function hasn't done anything yet, so
// the caller repeats the call with a buffer of the size `required`
void $w_shm_overflow($x_own_memory_block_t buffer, uint32_t required, $x_returned_t *ret);
