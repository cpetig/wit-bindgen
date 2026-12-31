// Values in shared memory blocks: the runtime part of the `--shared-memory` option of the
// C++ generator of wit-bindgen.
//
// `wit::flat` describes the layout: the one of the canonical ABI for 32 bit memories, except that
// lists and strings are located by an offset relative to their own position. So the data is
// independent of its address and gets accessed in place.
//
// `wit::shm` attaches, checks, writes and publishes blocks. The generated code defines
// `Block<T>`, `Buffer`, `Input<T>`, `Output<T>` and `Reply<T>` next to the `MemoryBlock` of the host
// interface, these are the names to use.
#pragma once
#include <algorithm>
#include <array>
#include <bit>
#include <concepts>
#include <cstddef>
#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <expected>
#include <functional>
#include <memory>
#include <span>
#include <string_view>
#include <tuple>
#include <type_traits>
#include <utility>
#include <variant>

namespace wit {
namespace flat {
static_assert(std::endian::native == std::endian::little,
              "values in shared memory are little endian");

namespace detail {
/// Checks for well-formed UTF-8: no overlong encodings, surrogates or values above 0x10ffff
inline bool valid_utf8(const uint8_t *p, size_t len) {
  const uint8_t *const end = p + len;
  while (p != end) {
    const uint8_t first = *p++;
    if (first < 0x80)
      continue;
    size_t more;
    uint8_t low = 0x80, high = 0xbf; // range of the second byte
    if (first >= 0xc2 && first <= 0xdf) {
      more = 1;
    } else if (first >= 0xe0 && first <= 0xef) {
      more = 2;
      if (first == 0xe0)
        low = 0xa0;
      if (first == 0xed)
        high = 0x9f;
    } else if (first >= 0xf0 && first <= 0xf4) {
      more = 3;
      if (first == 0xf0)
        low = 0x90;
      if (first == 0xf4)
        high = 0x8f;
    } else {
      return false;
    }
    if (static_cast<size_t>(end - p) < more || *p < low || *p > high)
      return false;
    for (size_t i = 1; i < more; ++i) {
      if (p[i] < 0x80 || p[i] > 0xbf)
        return false;
    }
    p += more;
  }
  return true;
}

template <class T> constexpr bool always_valid_impl() {
  if constexpr (std::is_same_v<T, bool> || std::is_same_v<T, char32_t> || std::is_enum_v<T>) {
    return false;
  } else if constexpr (std::is_arithmetic_v<T>) {
    return true;
  } else {
    return T::kAlwaysValid;
  }
}

template <size_t... N> constexpr auto concat(const std::array<uint8_t, N> &...parts) {
  std::array<uint8_t, (N + ... + 0)> result{};
  auto out = result.begin();
  ((out = std::copy(parts.begin(), parts.end(), out)), ...);
  return result;
}

constexpr auto bytes(std::convertible_to<int> auto... values) {
  return std::array<uint8_t, sizeof...(values)>{static_cast<uint8_t>(values)...};
}

/// LEB128
template <size_t N> constexpr auto number() {
  if constexpr (N < 0x80) {
    return bytes(static_cast<int>(N));
  } else {
    return concat(bytes(static_cast<int>(N & 0x7f) | 0x80), number<(N >> 7)>());
  }
}

/// Description of a type for the host, see `SharedMemory::schema` of wit-bindgen
template <class T> constexpr auto schema() {
  if constexpr (std::is_same_v<T, bool>) {
    return bytes(0x7f);
  } else if constexpr (std::is_same_v<T, char32_t>) {
    return bytes(0x74);
  } else if constexpr (std::is_enum_v<T>) {
    // generated next to the type
    return FlatSchema(T{});
  } else if constexpr (std::is_floating_point_v<T>) {
    return bytes(sizeof(T) == 4 ? 0x76 : 0x75);
  } else if constexpr (std::is_integral_v<T>) {
    // s8 to u64
    return bytes(0x7e - 2 * std::countr_zero(sizeof(T)) - (std::is_unsigned_v<T> ? 1 : 0));
  } else {
    return T::Schema();
  }
}
template <class T> constexpr auto optional_schema() {
  if constexpr (std::is_void_v<T>) {
    return bytes(0);
  } else {
    return concat(bytes(1), schema<T>());
  }
}
} // namespace detail

/// Is every bit pattern a valid value?
template <class T> inline constexpr bool always_valid = detail::always_valid_impl<T>();

/// Checks a value and everything it refers to once, so that it can be accessed by plain pointers
/// afterwards. The contents must not change any more, so the block has to be leased before.
class Checker {
  const uint8_t *end_;
  // The data of lists and strings must not overlap. This limits the time to check a block.
  size_t budget_;

public:
  Checker(const uint8_t *begin, size_t size) : end_(begin + size), budget_(size) {}

  /// Start with the value at the beginning of the block
  template <class T> bool Root(const uint8_t *p) {
    if (budget_ < sizeof(T) || reinterpret_cast<uintptr_t>(p) % alignof(T) != 0)
      return false;
    budget_ -= sizeof(T);
    return Check<T>(p);
  }

  /// Check a `T` whose own bytes are known to be inside of the block
  template <class T> bool Check(const uint8_t *p) {
    if constexpr (always_valid<T>) {
      return true;
    } else if constexpr (std::is_same_v<T, bool>) {
      return *p <= 1;
    } else if constexpr (std::is_same_v<T, char32_t>) {
      uint32_t c;
      std::memcpy(&c, p, sizeof(c));
      return c < 0xd800 || (c >= 0xe000 && c <= 0x10ffff);
    } else if constexpr (std::is_enum_v<T>) {
      // `enum` or `flags`, this function is generated next to the type
      T value;
      std::memcpy(&value, p, sizeof(value));
      return FlatValid(value);
    } else {
      return T::Check(*this, p);
    }
  }

  /// The elements of the list (or string) at `p`, `nullptr` if they are not valid
  const uint8_t *Elements(const uint8_t *p, uint32_t offset, uint32_t length, size_t size,
                          size_t align) {
    if (length == 0)
      return p; // the offset has no meaning
    const size_t available = static_cast<size_t>(end_ - p);
    const uint64_t bytes = static_cast<uint64_t>(length) * size;
    if (offset < 2 * sizeof(uint32_t) || offset > available || bytes > available - offset ||
        bytes > budget_ || reinterpret_cast<uintptr_t>(p + offset) % align != 0)
      return nullptr;
    budget_ -= static_cast<size_t>(bytes);
    return p + offset;
  }
};

class Writer;

/// `string`, always UTF-8
class String {
  uint32_t offset_;
  uint32_t length_;
  friend class Writer;

public:
  static constexpr bool kAlwaysValid = false;
  String() = default;
  // the data is located relative to this object
  String(const String &) = delete;
  String &operator=(const String &) = delete;

  size_t size() const { return length_; }
  bool empty() const { return length_ == 0; }
  std::string_view view() const {
    return {reinterpret_cast<const char *>(this) + offset_, length_};
  }
  operator std::string_view() const { return view(); }

  static bool Check(Checker &c, const uint8_t *p) {
    const String *self = reinterpret_cast<const String *>(p);
    const uint8_t *data = c.Elements(p, self->offset_, self->length_, 1, 1);
    return data != nullptr && detail::valid_utf8(data, self->length_);
  }
  static constexpr auto Schema() { return detail::bytes(0x73); }
};

/// `list<T>`
template <class T> class List {
  uint32_t offset_;
  uint32_t length_;
  friend class Writer;

public:
  static constexpr bool kAlwaysValid = false;
  List() = default;
  // the data is located relative to this object
  List(const List &) = delete;
  List &operator=(const List &) = delete;

  size_t size() const { return length_; }
  bool empty() const { return length_ == 0; }
  const T *data() const {
    return length_ == 0
               ? nullptr
               : reinterpret_cast<const T *>(reinterpret_cast<const uint8_t *>(this) + offset_);
  }
  const T *begin() const { return data(); }
  const T *end() const { return data() + length_; }
  const T &operator[](size_t index) const { return data()[index]; }
  std::span<const T> span() const { return {data(), size()}; }
  operator std::span<const T>() const { return span(); }

  static bool Check(Checker &c, const uint8_t *p) {
    const List *self = reinterpret_cast<const List *>(p);
    const uint8_t *data = c.Elements(p, self->offset_, self->length_, sizeof(T), alignof(T));
    if (data == nullptr)
      return false;
    if constexpr (!always_valid<T>) {
      for (uint32_t i = 0; i < self->length_; ++i) {
        if (!c.Check<T>(data + i * sizeof(T)))
          return false;
      }
    }
    return true;
  }
  static constexpr auto Schema() { return detail::concat(detail::bytes(0x70), detail::schema<T>()); }
};

/// `list<T, N>`: a fixed length, the elements are stored in place
template <class T, size_t N> class Array {
  static_assert(N > 0);
  T items_[N];

public:
  static constexpr bool kAlwaysValid = always_valid<T>;
  Array() = default;
  // lists are located relative to this object
  Array(const Array &) = delete;
  Array &operator=(const Array &) = delete;

  static constexpr size_t size() { return N; }
  const T *data() const { return items_; }
  T *data() { return items_; }
  const T *begin() const { return items_; }
  const T *end() const { return items_ + N; }
  T *begin() { return items_; }
  T *end() { return items_ + N; }
  const T &operator[](size_t index) const { return items_[index]; }
  T &operator[](size_t index) { return items_[index]; }
  std::span<const T, N> span() const { return std::span<const T, N>(items_); }
  std::span<T, N> span() { return std::span<T, N>(items_); }

  static bool Check(Checker &c, const uint8_t *p) {
    for (size_t i = 0; i < N; ++i) {
      if (!c.Check<T>(p + i * sizeof(T)))
        return false;
    }
    return true;
  }
  static constexpr auto Schema() {
    return detail::concat(detail::bytes(0x67), detail::schema<T>(), detail::number<N>());
  }
};

/// `option<T>`, without a value unless you call `emplace`
template <class T> class Option {
  uint8_t some_;
  T value_;

public:
  static constexpr bool kAlwaysValid = false;
  Option() = default;
  Option(const Option &) = delete;
  Option &operator=(const Option &) = delete;

  bool has_value() const { return some_ != 0; }
  explicit operator bool() const { return has_value(); }
  const T &operator*() const { return value_; }
  const T *operator->() const { return &value_; }

  /// Returns the value to fill in, it is zero initialized
  T &emplace() {
    some_ = 1;
    std::memset(static_cast<void *>(&value_), 0, sizeof(value_));
    return value_;
  }
  void reset() { some_ = 0; }

  static bool Check(Checker &c, const uint8_t *p) {
    return *p == 0 || (*p == 1 && c.Check<T>(p + offsetof(Option, value_)));
  }
  static constexpr auto Schema() { return detail::concat(detail::bytes(0x6b), detail::schema<T>()); }
};

namespace detail {
// a missing payload doesn't take any space
template <class T, class E> struct ResultStorage {
  uint8_t is_err;
  union {
    T ok;
    E err;
  };
};
template <class T> struct ResultStorage<T, void> {
  uint8_t is_err;
  T ok;
};
template <class E> struct ResultStorage<void, E> {
  uint8_t is_err;
  E err;
};
template <> struct ResultStorage<void, void> {
  uint8_t is_err;
};
} // namespace detail

/// `result<T, E>`, `void` is a missing payload. It is `ok` unless you call `emplace_error`.
template <class T, class E> class Result {
  using Storage = detail::ResultStorage<T, E>;
  Storage storage_;

public:
  static constexpr bool kAlwaysValid = false;
  Result() = default;
  Result(const Result &) = delete;
  Result &operator=(const Result &) = delete;

  bool has_value() const { return storage_.is_err == 0; }
  explicit operator bool() const { return has_value(); }
  std::add_lvalue_reference_t<const T> value() const {
    if constexpr (!std::is_void_v<T>)
      return storage_.ok;
  }
  std::add_lvalue_reference_t<const E> error() const {
    if constexpr (!std::is_void_v<E>)
      return storage_.err;
  }

  /// Returns the value to fill in, it is zero initialized
  std::add_lvalue_reference_t<T> emplace() {
    std::memset(static_cast<void *>(&storage_), 0, sizeof(storage_));
    if constexpr (!std::is_void_v<T>)
      return storage_.ok;
  }
  /// Returns the error to fill in, it is zero initialized
  std::add_lvalue_reference_t<E> emplace_error() {
    std::memset(static_cast<void *>(&storage_), 0, sizeof(storage_));
    storage_.is_err = 1;
    if constexpr (!std::is_void_v<E>)
      return storage_.err;
  }

  static bool Check(Checker &c, const uint8_t *p) {
    if (*p == 0) {
      if constexpr (!std::is_void_v<T>)
        return c.Check<T>(p + offsetof(Storage, ok));
      return true;
    }
    if (*p == 1) {
      if constexpr (!std::is_void_v<E>)
        return c.Check<E>(p + offsetof(Storage, err));
      return true;
    }
    return false;
  }
  static constexpr auto Schema() {
    return detail::concat(detail::bytes(0x6a), detail::optional_schema<T>(),
                          detail::optional_schema<E>());
  }
};

/// `tuple<...>`, use `Get<0>()` or a structured binding (by reference: `auto &[a, b] = tuple`)
template <class... Ts> class Tuple {
  static constexpr size_t kSize = sizeof...(Ts);
  static constexpr size_t kAlign = std::max({alignof(Ts)...});
  // the additional element is the end
  static constexpr std::array<size_t, kSize + 1> kOffsets = [] {
    constexpr size_t sizes[] = {sizeof(Ts)...}, aligns[] = {alignof(Ts)..., kAlign};
    std::array<size_t, kSize + 1> result{};
    size_t position = 0;
    for (size_t i = 0; i <= kSize; ++i) {
      result[i] = position = (position + aligns[i] - 1) / aligns[i] * aligns[i];
      if (i < kSize)
        position += sizes[i];
    }
    return result;
  }();
  alignas(kAlign) uint8_t storage_[kOffsets[kSize]];

public:
  template <size_t I> using Element = std::tuple_element_t<I, std::tuple<Ts...>>;
  static constexpr bool kAlwaysValid = (always_valid<Ts> && ...);
  Tuple() = default;
  // lists are located relative to this object
  Tuple(const Tuple &) = delete;
  Tuple &operator=(const Tuple &) = delete;

  template <size_t I> const Element<I> &Get() const {
    return *reinterpret_cast<const Element<I> *>(storage_ + kOffsets[I]);
  }
  template <size_t I> Element<I> &Get() {
    return *reinterpret_cast<Element<I> *>(storage_ + kOffsets[I]);
  }
  // for structured bindings
  template <size_t I> const Element<I> &get() const { return Get<I>(); }
  template <size_t I> Element<I> &get() { return Get<I>(); }

  static bool Check(Checker &c, const uint8_t *p) {
    return [&]<size_t... I>(std::index_sequence<I...>) {
      return (c.Check<Ts>(p + kOffsets[I]) && ...);
    }(std::index_sequence_for<Ts...>());
  }
  static constexpr auto Schema() {
    static_assert(kSize < 128);
    return detail::concat(detail::bytes(0x72, static_cast<int>(kSize)), detail::schema<Ts>()...);
  }
};

/// Creates a value in place. New elements are zero initialized, which is a valid value for every
/// type: empty, `none`, `false`, 0, or the first case.
///
/// An error is remembered, so it is sufficient to check the pointer returned by `Allocate`.
class Writer {
public:
  enum class Status : uint8_t {
    kOk,
    kTooSmall,
    /// text which isn't UTF-8, or a list outside of this buffer
    kInvalid,
  };

  Writer(void *start, size_t size) : start_(static_cast<uint8_t *>(start)), size_(size) {}
  Writer(const Writer &) = delete;
  Writer &operator=(const Writer &) = delete;

  /// The value at the start of the buffer, `nullptr` if it doesn't fit
  template <class T> T *Root() { return reinterpret_cast<T *>(Reserve(1, sizeof(T), alignof(T))); }

  /// Allocate the elements of a list, returns the first of `count` elements or `nullptr`
  template <class T> [[nodiscard]] T *Allocate(List<T> &list, size_t count) {
    return reinterpret_cast<T *>(
        Attach(&list, list.offset_, list.length_, count, sizeof(T), alignof(T)));
  }

  /// Copy numbers into a list
  template <class T> bool Copy(List<T> &list, std::span<const std::type_identity_t<T>> values) {
    static_assert(std::is_arithmetic_v<T> || std::is_same_v<T, char32_t>,
                  "only for lists of numbers, use Allocate");
    T *dest = Allocate(list, values.size());
    if (dest != nullptr && !values.empty())
      std::memcpy(dest, values.data(), values.size_bytes());
    return dest != nullptr;
  }

  bool Set(String &string, std::string_view value) {
    if (!detail::valid_utf8(reinterpret_cast<const uint8_t *>(value.data()), value.size()))
      return Fail(Status::kInvalid) != nullptr;
    uint8_t *dest = Attach(&string, string.offset_, string.length_, value.size(), 1, 1);
    if (dest != nullptr && !value.empty())
      std::memcpy(dest, value.data(), value.size());
    return dest != nullptr;
  }

  Status status() const { return status_; }
  /// number of bytes written
  size_t size() const { return used_; }

private:
  uint8_t *Fail(Status status) {
    if (status_ == Status::kOk)
      status_ = status;
    return nullptr;
  }

  uint8_t *Reserve(size_t count, size_t size, size_t align) {
    if (status_ != Status::kOk)
      return nullptr;
    const size_t padding = -(reinterpret_cast<uintptr_t>(start_) + used_) % align;
    const size_t available = size_ - used_;
    if (padding > available || count > (available - padding) / size)
      return Fail(Status::kTooSmall);
    std::memset(start_ + used_, 0, padding + count * size);
    uint8_t *result = start_ + used_ + padding;
    used_ += padding + count * size;
    return result;
  }

  uint8_t *Attach(void *object, uint32_t &offset, uint32_t &length, size_t count, size_t size,
                  size_t align) {
    const uintptr_t position =
        reinterpret_cast<uintptr_t>(object) - reinterpret_cast<uintptr_t>(start_);
    if (position >= used_)
      return Fail(Status::kInvalid);
    uint8_t *data = Reserve(count, size, align);
    if (data != nullptr) {
      offset = static_cast<uint32_t>(data - static_cast<uint8_t *>(object));
      length = static_cast<uint32_t>(count);
    }
    return data;
  }

  uint8_t *start_;
  size_t size_;
  size_t used_ = 0;
  Status status_ = Status::kOk;
};
/// Describes a type for the host, which checks the contents after writing
template <class T> inline constexpr auto schema = detail::schema<T>();
} // namespace flat

namespace shm {

/// What can go wrong when passing data in shared memory
struct CallError {
  enum class Kind : uint8_t {
    /// The host couldn't attach, lease or read the block, `value` is its error code. `kBusy` for a
    /// `Buffer` means that a `Block` created from it is still in use.
    kHost,
    /// the value doesn't fit into the buffer
    kTooSmall,
    /// The contents are not a valid value of this type
    kInvalid,
    /// The buffer is too small for the result and the callee didn't provide a larger one,
    /// `value` is a sufficient size.
    kOverflow,
  };
  Kind kind;
  uint32_t value = 0;

  /// compare with an error of the host interface
  template <class E> bool Is(E error) const {
    return kind == Kind::kHost && value == static_cast<uint32_t>(error);
  }
};

template <class T> using Expected = std::expected<T, CallError>;

namespace detail {
inline std::unexpected<CallError> fail(CallError::Kind kind, uint32_t value = 0) {
  return std::unexpected<CallError>(CallError{kind, value});
}
template <class E> std::unexpected<CallError> host_error(E error) {
  return fail(CallError::Kind::kHost, static_cast<uint32_t>(error));
}

// `address` is a resource only to get its size right, the handle is the address itself.
// It must never be dropped.
template <class X> typename X::MemoryArea area(void *start, uint32_t size) {
  using Handle = decltype(std::declval<typename X::Address &>().into_handle());
  Handle handle;
  if constexpr (std::is_pointer_v<Handle>) {
    handle = static_cast<Handle>(start);
  } else {
    handle = static_cast<Handle>(reinterpret_cast<uintptr_t>(start));
  }
  return {typename X::Address(typename X::ResourceBase{handle}), size};
}

template <class X> uint8_t *take_address(typename X::MemoryArea &area) {
  auto handle = area.addr.into_handle();
  if constexpr (std::is_pointer_v<decltype(handle)>) {
    return static_cast<uint8_t *>(handle);
  } else {
    return reinterpret_cast<uint8_t *>(
        static_cast<uintptr_t>(static_cast<std::make_unsigned_t<decltype(handle)>>(handle)));
  }
}

/// The classes for imported resources can't be assigned to while they own a handle
template <class M> void replace(M &dest, M &&source) {
  if (&dest != &source) {
    std::destroy_at(&dest);
    std::construct_at(&dest, std::move(source));
  }
}

struct Attached {
  uint8_t *start;
  uint32_t size;
};

/// The host needs a position in linear memory to attach a block. If the component didn't donate
/// enough (`AddStorage`), the linear memory grows, bypassing the allocator. The host uses it again
/// after `Detach`, so this ends once there is room for all simultaneous attachments.
template <class X>
Expected<Attached> attach(const typename X::MemoryBlock &block, typename X::AttachOptions options) {
  auto result = block.Attach(options);
#ifdef __wasm__
  if (!result.has_value() && result.error() == X::Error::kNoStorage) {
    constexpr size_t kPage = 65536;
    const size_t pages = (static_cast<size_t>(block.MinimumSize()) + kPage - 1) / kPage;
    const size_t previous = __builtin_wasm_memory_grow(0, pages);
    if (previous == static_cast<size_t>(-1))
      return host_error(X::Error::kNoStorage);
    auto added = X::MemoryBlock::AddStorage(area<X>(reinterpret_cast<void *>(previous * kPage),
                                                    static_cast<uint32_t>(pages * kPage)));
    if (!added.has_value())
      return host_error(added.error());
    result = block.Attach(options);
  }
#endif
  if (!result.has_value())
    return host_error(result.error());
  const uint32_t size = result->size;
  return Attached{take_address<X>(*result), size};
}

/// Write a value to the start of the block and detach it, the host remembers its size
template <class T, class X, class F>
Expected<void> write(const typename X::MemoryBlock &block, F &f) {
  static_assert(std::is_invocable_r_v<bool, F &, flat::Writer &, T &>,
                "expected a function bool(wit::flat::Writer&, T&)");
  auto area = attach<X>(block, X::AttachOptions::kWrite | X::AttachOptions::kShared);
  if (!area.has_value())
    return std::unexpected<CallError>(area.error());
  flat::Writer writer(area->start, area->size);
  T *root = writer.template Root<T>();
  const bool success = root != nullptr && f(writer, *root);
  const auto status = writer.status();
  const bool complete = success && status == flat::Writer::Status::kOk;
  if (complete) {
    // the host checks the contents, so that the readers don't have to
    auto checked = block.DetachChecked(static_cast<uint32_t>(writer.size()), flat::schema<T>);
    if (checked.has_value())
      return {};
    if (checked.error() == X::Error::kInvalid)
      return fail(CallError::Kind::kInvalid);
    return host_error(checked.error());
  }
  block.Detach(0);
  return fail(status == flat::Writer::Status::kTooSmall ? CallError::Kind::kTooSmall
                                                        : CallError::Kind::kInvalid);
}
} // namespace detail

/// Read access to a value, until this object is destroyed. The block is either attached or copied
/// (whatever the host expects to be faster), and its contents have been checked.
/// The block has to exist longer than this object.
template <class T, class X> class Access {
  using MemoryBlock = typename X::MemoryBlock;
  const MemoryBlock *attached_ = nullptr;
  void *copy_ = nullptr;
  const T *value_ = nullptr;
  Access() = default;

public:
  Access(Access &&other) noexcept
      : attached_(std::exchange(other.attached_, nullptr)),
        copy_(std::exchange(other.copy_, nullptr)), value_(std::exchange(other.value_, nullptr)) {}
  Access &operator=(Access &&other) noexcept {
    std::swap(attached_, other.attached_);
    std::swap(copy_, other.copy_);
    std::swap(value_, other.value_);
    return *this;
  }
  ~Access() {
    if (attached_ != nullptr)
      attached_->Detach(0); // shared: nothing gets consumed
    std::free(copy_);
  }

  const T &operator*() const { return *value_; }
  const T *operator->() const { return value_; }

  static Expected<Access> Open(const MemoryBlock &block) {
    const auto layout = block.Layout();
    // a copy of a less aligned partition would have a different alignment
    const bool can_copy = layout.alignment >= 8;
    Access result;
    const uint8_t *start = nullptr;
    size_t size = 0;
    bool copy = can_copy && !layout.prefer_attach;
    if (!copy) {
      auto area = detail::attach<X>(block, X::AttachOptions::kShared);
      if (area.has_value()) {
        result.attached_ = &block;
        start = area->start;
        size = area->size;
      } else if (can_copy && area.error().Is(X::Error::kBusy)) {
        // the host limits the number of attached blocks, a copy doesn't count
        copy = true;
      } else {
        return std::unexpected<CallError>(area.error());
      }
    }
    if (copy) {
      size = layout.valid;
      result.copy_ = std::malloc(size == 0 ? 1 : size);
      if (result.copy_ == nullptr)
        return detail::host_error(X::Error::kNoStorage);
      auto read =
          block.Read(detail::area<X>(result.copy_, static_cast<uint32_t>(size)));
      if (!read.has_value())
        return detail::host_error(read.error());
      start = static_cast<const uint8_t *>(result.copy_);
    }
    // perhaps the host did this already, see `write`
    if (!block.IsChecked(flat::schema<T>) && !flat::Checker(start, size).template Root<T>(start))
      return detail::fail(CallError::Kind::kInvalid);
    result.value_ = reinterpret_cast<const T *>(start);
    return result;
  }
};

/// Read-only shared memory containing a `T`. The storage belongs to whoever created the `Buffer`,
/// which can't be written to before all of its blocks are gone.
template <class T, class X> class Block {
  using MemoryBlock = typename X::MemoryBlock;
  MemoryBlock block_;

public:
  /// The contents are checked by `Read`
  explicit Block(MemoryBlock &&block) : block_(std::move(block)) {}
  Block(Block &&) = default;
  /// Drops the previous block
  Block &operator=(Block &&other) noexcept {
    detail::replace(block_, std::move(other.block_));
    return *this;
  }

  Expected<Access<T, X>> Read() const { return Access<T, X>::Open(block_); }
  /// Doesn't copy the contents
  Block Clone() const { return Block(block_.Clone()); }

  const MemoryBlock &get() const { return block_; }
  MemoryBlock into_memory_block() && { return std::move(block_); }
};

/// Shared memory to write to
template <class X> class Buffer {
  using MemoryBlock = typename X::MemoryBlock;
  MemoryBlock block_;

public:
  explicit Buffer(uint32_t size) : block_(size) {}
  explicit Buffer(MemoryBlock &&block) : block_(std::move(block)) {}
  Buffer(Buffer &&) = default;
  Buffer &operator=(Buffer &&other) noexcept {
    detail::replace(block_, std::move(other.block_));
    return *this;
  }

  /// Write a value in place and publish it. `f` is a `bool(wit::flat::Writer &, T &)`, the result
  /// `false` gives up. This buffer can be used again as soon as the block (and all of its
  /// clones) is destroyed, until then the error is `kBusy`.
  template <class T, class F> Expected<Block<T, X>> Fill(F &&f) {
    auto written = detail::write<T, X>(block_, f);
    if (!written.has_value())
      return std::unexpected<CallError>(written.error());
    return Lease<T>();
  }

  /// Wait until this buffer can be used again
  auto Released() const { return block_.Released(); }

  const MemoryBlock &get() const { return block_; }
  MemoryBlock into_memory_block() && { return std::move(block_); }

  /// Used by generated code: the result of a call which got this buffer
  template <class T> Expected<Block<T, X>> Receive(typename X::Returned &&returned) {
    using Returned = typename X::Returned;
    if (auto *other = std::get_if<typename Returned::Other>(&returned.variants))
      return Block<T, X>(std::move(other->value));
    if (auto *overflow = std::get_if<typename Returned::Overflow>(&returned.variants))
      return detail::fail(CallError::Kind::kOverflow, overflow->value);
    // this checks that the callee doesn't write any longer
    return Lease<T>();
  }

private:
  template <class T> Expected<Block<T, X>> Lease() {
    auto lease = block_.Lease();
    if (!lease.has_value())
      return detail::host_error(lease.error());
    return Block<T, X>(std::move(*lease));
  }
};

/// An argument of an exported function, only valid during the call.
/// Nothing is attached or copied before `Read`.
template <class T, class X> class Input {
  using MemoryBlock = typename X::MemoryBlock;
  const MemoryBlock *block_;

public:
  explicit Input(const MemoryBlock &block) : block_(&block) {}

  Expected<Access<T, X>> Read() const { return Access<T, X>::Open(*block_); }
  /// Keep the argument after the call, or pass it on, without copying the contents.
  /// The caller can't reuse its buffer before this block is destroyed.
  Block<T, X> ToBlock() const { return Block<T, X>(block_->Clone()); }

  const MemoryBlock &get() const { return *block_; }
};

/// The result of an exported function. Create it with `Output::Fill`, or from any `Block` to
/// forward existing data.
template <class T, class X> class Reply {
  using Returned = typename X::Returned;
  Returned returned_;

public:
  explicit Reply(Returned &&returned) : returned_(std::move(returned)) {}
  Reply(Block<T, X> &&block)
      : returned_{typename Returned::Other{std::move(block).into_memory_block()}} {}
  /// Used by generated code
  Returned into_returned() && { return std::move(returned_); }
};

/// Where an exported function creates its result: the buffer of the caller, which is lent
/// exclusively for the duration of the call.
template <class T, class X> class Output {
  using MemoryBlock = typename X::MemoryBlock;
  using Returned = typename X::Returned;
  const MemoryBlock *block_;

public:
  explicit Output(const MemoryBlock &block) : block_(&block) {}

  /// Size of the buffer
  uint32_t capacity() const { return block_->Layout().size; }

  /// Write the result in place, `f` is a `bool(wit::flat::Writer &, T &)`. If the buffer of the
  /// caller is too small `f` is called again with larger ones, so it should only write the value
  /// and do nothing else.
  template <class F> Expected<Reply<T, X>> Fill(F &&f) const {
    auto written = detail::write<T, X>(*block_, f);
    if (written.has_value())
      return Reply<T, X>(Returned{typename Returned::InPlace{}});
    uint32_t size = capacity();
    if (size < 2048)
      size = 2048;
    while (written.error().kind == CallError::Kind::kTooSmall && size <= UINT32_MAX / 2) {
      size *= 2;
      // only the lease remains, the storage is freed when the receiver drops it
      auto block = Buffer<X>(size).template Fill<T>(f);
      if (block.has_value())
        return Reply<T, X>(std::move(*block));
      written = std::unexpected<CallError>(block.error());
    }
    return std::unexpected<CallError>(written.error());
  }

  /// Refuse to create the result, `required` is the size of a sufficient buffer
  Reply<T, X> Overflow(uint32_t required) const {
    return Reply<T, X>(Returned{typename Returned::Overflow{required}});
  }

  /// Pass the buffer of the caller on to a different function
  Buffer<X> AsBuffer() const { return Buffer<X>(block_->Clone()); }

  const MemoryBlock &get() const { return *block_; }
};

namespace detail {
/// Used by generated code. Errors of the interface are part of the result, so a failure is a bug
/// (or a lack of resources) as in the copying case.
template <class T, class X>
typename X::Returned into_returned(Expected<Reply<T, X>> &&reply) {
  if (!reply.has_value())
    std::abort();
  return std::move(*reply).into_returned();
}
} // namespace detail
} // namespace shm
} // namespace wit

template <class... Ts>
struct std::tuple_size<wit::flat::Tuple<Ts...>> : std::integral_constant<size_t, sizeof...(Ts)> {};
template <size_t I, class... Ts> struct std::tuple_element<I, wit::flat::Tuple<Ts...>> {
  using type = std::tuple_element_t<I, std::tuple<Ts...>>;
};
