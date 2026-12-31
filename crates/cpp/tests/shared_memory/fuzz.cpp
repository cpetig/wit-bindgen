// Damages valid blocks and compares the checks of the C and the C++ runtime. Whatever they accept
// has to be readable without leaving the block (address sanitizer), and quickly.
//
// This runs natively, without the functions of the host.
#include "w_cpp.h"
#include <algorithm>
#include <cstdio>
#include <memory>
#include <random>
#include <vector>

extern "C" bool c_check(const uint8_t *start, size_t size);
extern "C" const uint8_t *c_schema(size_t *size);

using namespace wit::flat;
using flat_types::a_b_i_1_0_0::Item;
using flat_types::a_b_i_1_0_0::Plain;
using flat_types::a_b_i_1_0_0::E;
using flat_types::a_b_i_1_0_0::F12;
using flat_types::a_b_i_1_0_0::OnlyNames;
using flat_types::a_b_i_1_0_0::Shape;
using Root = List<Item>;

static size_t sum = 0;

// a block of exactly this size, so that the sanitizer detects any access behind it
struct Free {
  void operator()(uint8_t *p) const { std::free(p); }
};
static std::unique_ptr<uint8_t, Free> allocate(size_t size) {
  return std::unique_ptr<uint8_t, Free>(static_cast<uint8_t *>(std::malloc(size)));
}

static void visit(std::string_view text) {
  for (char c : text)
    sum += static_cast<unsigned char>(c);
}

static void visit(const Root &root) {
  for (const Item &item : root) {
    visit(item.string);
    for (double d : item.numbers)
      sum += d > 1;
    for (bool b : item.flags)
      sum += b;
    sum += item.letter;
    if (item.comment)
      visit(*item.comment);
    for (const auto &list : item.nested)
      for (const String &s : list)
        visit(s);
    for (const Plain &p : item.plain)
      sum += p.a + p.b + static_cast<size_t>(p.c);
    if (item.outcome)
      sum += item.outcome.value();
    else
      visit(item.outcome.error());
    sum += item.done.has_value();
    if (!item.failed)
      for (uint16_t n : item.failed.error())
        sum += n;
    if (item.value)
      visit(item.value.value());
    // the checker guarantees that these are known values
    if (item.kind > E::kSelf || static_cast<unsigned>(item.allowed) >= 1u << 12)
      std::abort();
    for (const Shape &shape : item.shapes) {
      if (auto *circle = shape.get_circle())
        sum += *circle > 1;
      if (auto *label = shape.get_label())
        visit(*label);
      if (auto *points = shape.get_points()) {
        for (const auto &[x, y, z] : *points)
          sum += static_cast<size_t>(x + y) + static_cast<size_t>(z);
      }
      if (auto *kind = shape.get_kind(); kind != nullptr && *kind > E::kSelf)
        std::abort();
      if (auto *nested = shape.get_nested())
        sum += nested->b;
      if (shape.which() > Shape::Case::kNested)
        std::abort();
    }
    const auto &[text, kind, list, number] = item.pair;
    visit(text);
    for (F12 f : list)
      sum += static_cast<size_t>(f);
    sum += static_cast<size_t>(kind) + number;
    for (const auto &[id, name] : item.names) {
      sum += id;
      visit(name);
    }
    for (const String &label : item.labels)
      visit(label);
    for (const auto &row : item.matrix)
      for (bool b : row)
        sum += b;
    sum += item.raw[199];
    if (item.name_only && item.name_only->which() > OnlyNames::Case::kB)
      std::abort();
  }
}

static bool fill(Writer &w, Root &root) {
  Item *items = w.Allocate(root, 3);
  if (items == nullptr)
    return false;
  for (uint32_t i = 0; i < 3; ++i) {
    Item &item = items[i];
    item.id = i;
    w.Set(item.string, "Grüße €𝄞");
    w.Copy(item.numbers, std::vector<double>(i, 1.5));
    if (bool *flags = w.Allocate(item.flags, 3))
      flags[i] = true;
    item.letter = U'€';
    if (i > 0)
      w.Set(item.comment.emplace(), "comment");
    List<String> *lists = w.Allocate(item.nested, 2);
    if (lists == nullptr)
      return false;
    String *strings = w.Allocate(lists[1], 2);
    if (strings == nullptr)
      return false;
    w.Set(strings[0], "a");
    w.Set(strings[1], "bc");
    if (Plain *plain = w.Allocate(item.plain, 2))
      plain[1].b = i;
    if (i == 0)
      item.outcome.emplace() = 5;
    else
      w.Set(item.outcome.emplace_error(), "error");
    if (i == 1)
      item.done.emplace_error();
    w.Copy(item.failed.emplace_error(), std::vector<uint16_t>{1, 2, 3});
    w.Set(item.value.emplace(), "value");
    item.kind = E::kSelf;
    item.allowed = F12::kF0 | F12::kF11;
    Shape *shapes = w.Allocate(item.shapes, 6);
    if (shapes == nullptr)
      return false;
    shapes[1].emplace_circle() = 1.5;
    w.Set(shapes[2].emplace_label(), "label");
    if (auto *points = w.Allocate(shapes[3].emplace_points(), 2))
      points[1].Get<2>() = -5;
    shapes[4].emplace_kind() = E::kY;
    shapes[5].emplace_nested().b = 7;
    w.Set(item.pair.Get<0>(), "pair");
    item.pair.Get<1>() = E::kY;
    if (F12 *f = w.Allocate(item.pair.Get<2>(), 3))
      f[2] = F12::kF11;
    item.pair.Get<3>() = 9;
    item.name_only.emplace().emplace_b();
    auto *names = w.Allocate(item.names, 2);
    if (names == nullptr)
      return false;
    names[1].Get<0>() = 7;
    w.Set(names[1].Get<1>(), "seven");
    w.Set(item.labels[1], "label");
    item.matrix[1][2] = true;
    item.raw[199] = 1;
  }
  return true;
}

#define CHECK(condition)                                                                           \
  if (!(condition)) {                                                                              \
    std::fprintf(stderr, "line %d: failed: %s\n", __LINE__, #condition);                           \
    return 1;                                                                                      \
  }

static bool cpp_check(const uint8_t *start, size_t size) {
  return Checker(start, size).Root<Root>(start);
}

int main() {
  alignas(8) uint8_t buffer[4096];
  Writer writer(buffer, sizeof(buffer));
  Root *root = writer.Root<Root>();
  CHECK(root != nullptr && fill(writer, *root) && writer.status() == Writer::Status::kOk);
  const size_t size = writer.size();
  CHECK(cpp_check(buffer, size) && c_check(buffer, size));
  CHECK(root->size() == 3 && (*root)[2].string.view() == "Grüße €𝄞");
  CHECK((*root)[1].nested[1][1].view() == "bc" && !(*root)[1].done);
  // the host compares the descriptions
  size_t schema_size;
  const uint8_t *c_bytes = c_schema(&schema_size);
  CHECK(std::ranges::equal(schema<Root>, std::span(c_bytes, schema_size)));
  const Shape *shapes = (*root)[0].shapes.data();
  CHECK(shapes[0].which() == Shape::Case::kEmpty && shapes[1].get_label() == nullptr);
  CHECK(shapes[2].get_label()->view() == "label");
  CHECK((*shapes[3].get_points())[1].Get<2>() == -5 && *shapes[4].get_kind() == E::kY);
  visit(*root);

  // every smaller buffer is an error, and nothing gets written behind it
  for (size_t small = 0; small < size; ++small) {
    auto exact = allocate(small);
    Writer w(exact.get(), small);
    Root *r = w.Root<Root>();
    CHECK(r == nullptr || !fill(w, *r) || w.status() == Writer::Status::kTooSmall);
  }

  // mistakes of the writer
  {
    alignas(8) uint8_t other[64];
    Writer w(other, sizeof(other));
    String *s = w.Root<String>();
    CHECK(!w.Set(*s, "\xc0\x80") && w.status() == Writer::Status::kInvalid);
  }
  {
    alignas(8) uint8_t other[64];
    Writer w(other, sizeof(other));
    w.Root<String>();
    String elsewhere;
    CHECK(!w.Set(elsewhere, "a") && w.status() == Writer::Status::kInvalid);
  }

  // UTF-8, as defined by the Unicode standard
  for (const char *bad : {"\x80", "\xc1\xbf", "\xe0\x9f\xbf", "\xed\xa0\x80", "\xf0\x8f\xbf\xbf",
                          "\xf4\x90\x80\x80", "\xf5\x80\x80\x80", "\xe2\x82", "a\xff"})
    CHECK(!detail::valid_utf8(reinterpret_cast<const uint8_t *>(bad), std::strlen(bad)));
  for (const char *good : {"", "\x7f", "\xc2\x80", "\xe0\xa0\x80", "\xed\x9f\xbf", "\xee\x80\x80",
                           "\xf0\x90\x80\x80", "\xf4\x8f\xbf\xbf"})
    CHECK(detail::valid_utf8(reinterpret_cast<const uint8_t *>(good), std::strlen(good)));

  // many lists sharing the same elements would take a time of n^2 to check
  {
    constexpr uint32_t kLists = 20000;
    std::vector<uint64_t> block(1 + 2 * kLists);
    uint32_t *words = reinterpret_cast<uint32_t *>(block.data());
    words[0] = 8;
    words[1] = kLists;
    for (uint32_t i = 0; i < kLists; ++i) {
      words[2 + 2 * i] = 8 * (kLists - i);
      words[3 + 2 * i] = 8 * kLists;
    }
    const uint8_t *start = reinterpret_cast<const uint8_t *>(block.data());
    CHECK(!Checker(start, block.size() * 8).Root<List<List<bool>>>(start));
    CHECK(!Checker(start, block.size() * 8).Root<List<String>>(start));
  }

  std::mt19937 random(1);
  size_t accepted = 0, rejected = 0;
  for (int round = 0; round < 300000; ++round) {
    const size_t length = random() % 8 == 0 ? random() % (size + 1) : size;
    auto copy = allocate(length);
    uint8_t *start = copy.get();
    std::memcpy(start, buffer, length);
    for (int changes = 1 + static_cast<int>(random() % 3); changes > 0 && length > 0; --changes) {
      const size_t at = random() % length;
      switch (random() % 3) {
      case 0:
        start[at] = static_cast<uint8_t>(random());
        break;
      case 1:
        start[at] ^= static_cast<uint8_t>(1u << random() % 8);
        break;
      default: {
        // a small change of an offset or length
        const uint32_t delta = static_cast<uint32_t>(random() % 65) - 32;
        uint32_t word;
        if ((at | 3) < length) {
          std::memcpy(&word, start + (at & ~size_t{3}), 4);
          word += delta;
          std::memcpy(start + (at & ~size_t{3}), &word, 4);
        }
      }
      }
    }
    const bool valid = cpp_check(start, length);
    CHECK(valid == c_check(start, length));
    if (valid) {
      visit(*reinterpret_cast<const Root *>(start));
      ++accepted;
    } else {
      ++rejected;
    }
  }
  // both have to occur, otherwise this doesn't test anything
  CHECK(accepted > 10000 && rejected > 10000);
  std::printf("%zu accepted, %zu rejected (%zu)\n", accepted, rejected, sum);
  return 0;
}
