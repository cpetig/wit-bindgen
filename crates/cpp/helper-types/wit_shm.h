// Values in shared memory blocks: the runtime part of the `--shared-memory` option of the
// C++ generator of wit-bindgen.
//
// `wit::flat` describes the layout: the one of the canonical ABI for 32 bit memories, except that
// lists and strings are located by an offset relative to their own position. So the data is
// independent of its address and gets accessed in place.
//
// `wit::shm` attaches, checks, writes and publishes blocks. The generated code defines
// these classes next to the `MemoryBlock` and `Lease` of the host interface:
// - `Block<T>` is a lease: shared read access, the contents can't change while it exists. This is
//   used for arguments (create them with `Buffer::Fill`), streams and futures.
// - `Owned<T>` hands over the memory together with the value, this is the result of a function. In
//   exchange the caller hands over an empty `Buffer` of its `Pool`.
// - `Borrowed<T>` is the result of a method which lends a value of its resource
// - `Input<T>`, `Output<T>` and `Reply<T>` are the arguments and results of an exported function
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
#include <optional>
#include <span>
#include <string_view>
#include <tuple>
#include <type_traits>
#include <utility>
#include <vector>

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
    /// `Buffer` or `Owned` means that a `Block` created from it is still in use.
    kHost,
    /// the value doesn't fit into the buffer
    kTooSmall,
    /// The contents are not a valid value of this type
    kInvalid,
    /// The callee asks for a buffer of the size `value`, normally a larger one is provided
    /// automatically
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

// Read access is possible with both types of handles

template <class X> auto attach_read(const typename X::MemoryBlock &block) {
  return block.Attach(X::AttachOptions::kShared);
}
template <class X> auto attach_read(const typename X::Lease &lease) { return lease.Attach(); }
template <class X> void detach_read(const typename X::MemoryBlock &block) {
  block.Detach(0); // shared: nothing gets consumed
}
template <class X> void detach_read(const typename X::Lease &lease) { lease.Detach(); }

/// The host needs a position in linear memory to attach a block. If the component didn't donate
/// enough (`AddStorage`), the linear memory grows, bypassing the allocator. The host uses it again
/// after `Detach`, so this ends once there is room for all simultaneous attachments.
template <class X, class Handle, class F>
Expected<Attached> attach([[maybe_unused]] const Handle &block, F attach) {
  auto result = attach();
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
    result = attach();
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
  auto area = attach<X>(
      block, [&] { return block.Attach(X::AttachOptions::kWrite | X::AttachOptions::kShared); });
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
  /// a `MemoryBlock` or `Lease`, and how to detach it
  const void *attached_ = nullptr;
  void (*detach_)(const void *) = nullptr;
  void *copy_ = nullptr;
  const T *value_ = nullptr;
  Access() = default;

public:
  Access(Access &&other) noexcept
      : attached_(std::exchange(other.attached_, nullptr)), detach_(other.detach_),
        copy_(std::exchange(other.copy_, nullptr)), value_(std::exchange(other.value_, nullptr)) {}
  Access &operator=(Access &&other) noexcept {
    std::swap(attached_, other.attached_);
    std::swap(detach_, other.detach_);
    std::swap(copy_, other.copy_);
    std::swap(value_, other.value_);
    return *this;
  }
  ~Access() {
    if (attached_ != nullptr)
      detach_(attached_);
    std::free(copy_);
  }

  const T &operator*() const { return *value_; }
  const T *operator->() const { return value_; }

  /// `Handle` is either a `MemoryBlock` or a `Lease`
  template <class Handle> static Expected<Access> Open(const Handle &block) {
    const auto layout = block.Layout();
    // a copy of a less aligned partition would have a different alignment
    const bool can_copy = layout.alignment >= 8;
    Access result;
    const uint8_t *start = nullptr;
    size_t size = 0;
    bool copy = can_copy && !layout.prefer_attach;
    if (!copy) {
      auto area = detail::attach<X>(block, [&] { return detail::attach_read<X>(block); });
      if (area.has_value()) {
        result.attached_ = &block;
        result.detach_ = [](const void *handle) {
          detail::detach_read<X>(*static_cast<const Handle *>(handle));
        };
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
      auto read = block.Read(detail::area<X>(result.copy_, static_cast<uint32_t>(size)));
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

/// A lease of a block containing a `T`: shared read access, the contents can't change while it exists.
/// The storage belongs to whoever created the `Buffer`, which can't be written to before all of its
/// leases are gone.
template <class T, class X> class Block {
  using Lease = typename X::Lease;
  Lease lease_;

public:
  /// The contents are checked by `Read`
  explicit Block(Lease &&lease) : lease_(std::move(lease)) {}
  Block(Block &&) = default;
  /// Drops the previous block
  Block &operator=(Block &&other) noexcept {
    detail::replace(lease_, std::move(other.lease_));
    return *this;
  }

  Expected<Access<T, X>> Read() const { return Access<T, X>::Open(lease_); }
  /// Doesn't copy the contents
  Block Clone() const { return Block(lease_.Clone()); }

  const Lease &get() const { return lease_; }
  Lease into_lease() && { return std::move(lease_); }
  /// Used by generated code
  auto into_handle() { return lease_.into_handle(); }
};

/// The result `borrow<T>` of a method: read access to a value which belongs to the resource. So
/// destroy it before the resource, which can't change the value meanwhile.
template <class T, class X> class Borrowed {
  Block<T, X> block_;

public:
  // both are used by generated code
  Borrowed(typename X::Lease &&lease) : block_(std::move(lease)) {}
  Borrowed(typename X::ResourceBase &&handle) : block_(typename X::Lease(std::move(handle))) {}

  Expected<Access<T, X>> Read() const { return block_.Read(); }
  /// Pass the value to another function. Don't keep a clone of it: the resource needs its memory.
  const Block<T, X> &block() const { return block_; }
};

template <class T, class X> class Owned;

/// Memory to write to, it belongs to us until we hand it over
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

  /// Size in bytes
  uint32_t capacity() const { return block_.Layout().size; }

  /// Write a value in place and publish it, for example as an argument. `f` is a
  /// `bool(wit::flat::Writer &, T &)`, the result `false` gives up. This buffer can be used again as
  /// soon as the block (and all of its clones) is destroyed, until then the error is `kBusy`.
  template <class T, class F> Expected<Block<T, X>> Fill(F &&f) {
    auto written = detail::write<T, X>(block_, f);
    if (!written.has_value())
      return std::unexpected<CallError>(written.error());
    auto lease = block_.Lease();
    if (!lease.has_value())
      return detail::host_error(lease.error());
    return Block<T, X>(std::move(*lease));
  }

  /// Write a value in place. The value takes over the memory, but not after an error.
  template <class T, class F> Expected<Owned<T, X>> Write(F &&f) && {
    auto written = detail::write<T, X>(block_, f);
    if (!written.has_value())
      return std::unexpected<CallError>(written.error());
    return Owned<T, X>(std::move(block_));
  }

  /// Wait until this buffer can be used again, see `Fill`
  auto Released() const { return block_.Released(); }

  const MemoryBlock &get() const { return block_; }
  MemoryBlock into_memory_block() && { return std::move(block_); }
};

/// Buffers for the results of functions. A call hands over one of them and returns another one with
/// the result, which comes back to the pool when this `Owned` is destroyed. So after some calls there
/// are enough buffers of a sufficient size, independent of the order.
///
/// Copies refer to the same pool. It isn't synchronized, so use one for each thread.
template <class X> class Pool {
  using MemoryBlock = typename X::MemoryBlock;
  struct State {
    uint32_t size;
    std::vector<MemoryBlock> free;
  };
  std::shared_ptr<State> state_;

public:
  /// `size` in bytes of a typical result, buffers are created on demand
  explicit Pool(uint32_t size) : state_(std::make_shared<State>()) {
    state_->size = size == 0 ? 1 : size;
  }

  /// Get an empty buffer: one which nobody reads any more, or a new one
  Buffer<X> Take() const {
    auto &free = state_->free;
    for (size_t i = free.size(); i-- > 0;) {
      const bool too_small = free[i].Layout().size < state_->size;
      // fails while there is a lease
      if (!too_small && !free[i].Clear().has_value())
        continue;
      Buffer<X> buffer(std::move(free[i]));
      if (i + 1 < free.size())
        detail::replace(free[i], std::move(free.back()));
      free.pop_back();
      if (!too_small)
        return buffer;
    }
    return Buffer<X>(state_->size);
  }

  /// Keep a buffer for later
  void Put(Buffer<X> &&buffer) const {
    state_->free.push_back(std::move(buffer).into_memory_block());
  }

  /// Used by generated code: one call of an imported function. It is repeated with a larger
  /// buffer if the callee asks for one.
  class Call {
    Pool pool_;
    int attempts_ = 0;

  public:
    explicit Call(const Pool &pool) : pool_(pool) {}

    MemoryBlock Buffer() {
      ++attempts_;
      return pool_.Take().into_memory_block();
    }

    /// The result of a function which can't be repeated
    template <class T> Expected<Owned<T, X>> Receive(MemoryBlock &&block) {
      pool_.Grow(block.Layout().size);
      return Owned<T, X>(std::move(block), pool_);
    }
    /// An error if the buffer was too small, then the next call gets a larger one
    template <class T> Expected<Owned<T, X>> Check(typename X::Returned &&returned) {
      if (returned.has_value())
        return Receive<T>(std::move(*returned));
      auto &overflow = returned.error();
      const uint32_t required = overflow.required;
      pool_.Grow(required);
      pool_.Put(wit::shm::Buffer<X>(std::move(overflow.unused)));
      return detail::fail(CallError::Kind::kOverflow, required);
    }
    /// Empty: the call didn't happen, repeat it
    template <class T> std::optional<Expected<Owned<T, X>>> Finish(typename X::Returned &&returned) {
      // once is sufficient, unless the data changes meanwhile
      constexpr int kLimit = 4;
      auto result = Check<T>(std::move(returned));
      if (!result.has_value() && attempts_ < kLimit)
        return std::nullopt;
      return result;
    }
  };

  /// Used by generated code
  Call Begin() const { return Call(*this); }

  /// Number of buffers in the pool, some of them can still be leased
  size_t size() const { return state_->free.size(); }

private:
  /// From now on results need this size
  void Grow(uint32_t size) const {
    if (state_->size < size)
      state_->size = size;
  }
};

/// A value of type `T` together with the memory it is in. Nobody else can change it, or has access to
/// it unless we `Lease` it.
template <class T, class X> class Owned {
  using MemoryBlock = typename X::MemoryBlock;
  MemoryBlock block_;
  std::optional<Pool<X>> pool_;

public:
  /// The contents are checked by `Read`
  explicit Owned(MemoryBlock &&block) : block_(std::move(block)) {}
  /// The memory goes to the pool afterwards
  Owned(MemoryBlock &&block, const Pool<X> &pool) : block_(std::move(block)), pool_(pool) {}
  Owned(Owned &&other) noexcept
      : block_(std::move(other.block_)), pool_(std::exchange(other.pool_, std::nullopt)) {}
  Owned &operator=(Owned &&other) noexcept {
    detail::replace(*this, std::move(other));
    return *this;
  }
  ~Owned() {
    if (pool_.has_value())
      pool_->Put(Buffer<X>(std::move(block_)));
  }

  Expected<Access<T, X>> Read() const { return Access<T, X>::Open(block_); }
  /// Share the contents, for example to pass them to another function. The memory can be used for
  /// something else after the last lease is destroyed, a `Pool` takes care of this.
  Expected<Block<T, X>> Lease() const {
    auto lease = block_.Lease();
    if (!lease.has_value())
      return detail::host_error(lease.error());
    return Block<T, X>(std::move(*lease));
  }

  const MemoryBlock &get() const { return block_; }
  /// Hand over the value, for example as the result of a function
  MemoryBlock into_memory_block() && {
    pool_.reset();
    return std::move(block_);
  }
  /// Use the memory for something else
  Buffer<X> into_buffer() && { return Buffer<X>(std::move(*this).into_memory_block()); }
};

/// An argument of an exported function, only valid during the call.
/// Nothing is attached or copied before `Read`.
template <class T, class X> class Input {
  using Lease = typename X::Lease;
  const Lease *lease_;

public:
  explicit Input(const Lease &lease) : lease_(&lease) {}

  Expected<Access<T, X>> Read() const { return Access<T, X>::Open(*lease_); }
  /// Keep the argument after the call, or pass it on, without copying the contents.
  /// The caller can't reuse its buffer before this block is destroyed.
  Block<T, X> ToBlock() const { return Block<T, X>(lease_->Clone()); }

  const Lease &get() const { return *lease_; }
};

/// The result of an exported function. Create it with `Output::Fill`, or from any `Owned` value.
template <class T, class X> class Reply {
  using Returned = typename X::Returned;
  Returned returned_;

public:
  explicit Reply(Returned &&returned) : returned_(std::move(returned)) {}
  Reply(Owned<T, X> &&value) : returned_(std::move(value).into_memory_block()) {}
  /// Used by generated code
  Returned into_returned() && { return std::move(returned_); }
};

/// An empty buffer for the result of an exported function, it belongs to the function now. So use it
/// for the result with `Fill`, or keep it (`into_buffer`) and return any other `Owned` value.
template <class T, class X> class Output {
  using MemoryBlock = typename X::MemoryBlock;
  Buffer<X> buffer_;

public:
  explicit Output(MemoryBlock &&block) : buffer_(std::move(block)) {}
  Output(Output &&) = default;

  /// Size of the buffer
  uint32_t capacity() const { return buffer_.capacity(); }

  /// Write the result in place, `f` is a `bool(wit::flat::Writer &, T &)`. If the buffer of the
  /// caller is too small `f` is called again with larger ones, so it should only write the value
  /// and do nothing else. The caller keeps the larger one for its next calls.
  template <class F> Expected<Owned<T, X>> Fill(F &&f) {
    uint32_t size = capacity();
    if (size < 2048)
      size = 2048;
    while (true) {
      auto value = std::move(buffer_).template Write<T>(f);
      if (value.has_value() || value.error().kind != CallError::Kind::kTooSmall ||
          size > UINT32_MAX / 2)
        return value;
      size *= 2;
      buffer_ = Buffer<X>(size);
    }
  }

  /// Keep the buffer, for example to prepare the result of a later call
  Buffer<X> into_buffer() && { return std::move(buffer_); }

  /// The buffer is too small, `required` is the size of a sufficient one. The caller repeats the
  /// call with a larger one, so this function must not have changed anything yet.
  Reply<T, X> Overflow(uint32_t required) {
    return Reply<T, X>(typename X::Returned(std::unexpected(
        typename X::Overflow{std::move(buffer_).into_memory_block(), required})));
  }
};

namespace detail {
// Used by generated code. Errors of the interface are part of the result, so a failure is a bug
// (or a lack of resources) as in the copying case.
template <class T, class X>
typename X::Returned into_returned(Expected<Reply<T, X>> &&reply) {
  if (!reply.has_value())
    std::abort();
  return std::move(*reply).into_returned();
}
template <class T, class X>
typename X::MemoryBlock into_memory_block(Expected<Owned<T, X>> &&value) {
  if (!value.has_value())
    std::abort();
  return std::move(*value).into_memory_block();
}
} // namespace detail
} // namespace shm
} // namespace wit

template <class... Ts>
struct std::tuple_size<wit::flat::Tuple<Ts...>> : std::integral_constant<size_t, sizeof...(Ts)> {};
template <size_t I, class... Ts> struct std::tuple_element<I, wit::flat::Tuple<Ts...>> {
  using type = std::tuple_element_t<I, std::tuple<Ts...>>;
};
