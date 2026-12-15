#pragma once
#include "transmog/models.h"
#include <cstddef>
#include <cstdint>
#include <new>
#include <optional>
#include <span>
#include <stdexcept>
#include <string_view>
namespace transmog_sdk_rust {
enum class Failure { none, allocation, exception, unknown, null_handle };
inline Failure failure = Failure::none;
inline int applications = 0, results = 0, operations = 0, creations = 0;
inline int subscriptions = 0;
inline std::uintptr_t update_callback = 0, update_context = 0;
inline std::uint8_t storage = 0;
inline std::uint8_t *allocate() {
  switch (failure) {
  case Failure::allocation:
    throw std::bad_alloc();
  case Failure::exception:
    throw std::runtime_error("injected");
  case Failure::unknown:
    throw 42;
  case Failure::null_handle:
    return nullptr;
  default:
    return &storage;
  }
}
inline std::uint8_t *application_create() {
  ++creations;
  auto *result = allocate();
  if (result)
    ++applications;
  return result;
}
inline std::uint8_t *application_create_with_body_store(std::string_view) {
  return application_create();
}
inline std::int32_t application_valid(std::uint8_t *) noexcept { return 1; }
inline void application_release(std::uint8_t *) noexcept { --applications; }
inline std::uint8_t *operation() {
  ++operations;
  auto *result = allocate();
  if (result)
    ++results;
  return result;
}
#define FAKE_OPERATION(name)                                                   \
  inline std::uint8_t *name(std::uint8_t *) { return operation(); }
FAKE_OPERATION(status)
FAKE_OPERATION(product_state)
FAKE_OPERATION(stop_proxy)
FAKE_OPERATION(shutdown)
FAKE_OPERATION(session_updates_status)
#undef FAKE_OPERATION
inline std::uint8_t *save_product_state(std::uint8_t *, const std::uint8_t *) {
  return operation();
}
inline std::uint8_t *start_proxy(std::uint8_t *, const std::uint8_t *) {
  return operation();
}
inline std::uint8_t *query_sessions(std::uint8_t *, const std::uint8_t *) {
  return operation();
}
inline std::uint8_t *session_detail(std::uint8_t *, std::string_view) {
  return operation();
}
inline std::uint8_t *query_traffic_view(std::uint8_t *, const std::uint8_t *) {
  return operation();
}
inline std::uint8_t *release_traffic_view(std::uint8_t *, std::string_view) {
  return operation();
}
inline std::uint8_t *read_body_range(std::uint8_t *, std::string_view,
                                     std::string_view, std::uint64_t,
                                     std::size_t) {
  return operation();
}
inline std::int32_t body_page_succeeded(std::uint8_t *) noexcept { return 1; }
inline void body_page_release(std::uint8_t *) noexcept { --results; }
struct BodyView {
  std::span<const std::uint8_t> bytes;
  std::uint64_t offset, total_bytes;
  std::size_t read_limit;
  bool length_known;
  std::string_view exchange_id, boundary;
  std::uint64_t observed_bytes;
  std::optional<std::uint64_t> wire_body_bytes;
  std::uint64_t retained_bytes;
  std::uint32_t availability;
  std::optional<std::string_view> media_type, charset;
  std::size_t content_coding_count;
  std::optional<std::string_view> sha256, reason;
};
struct BodyError {
  std::uint32_t category;
  std::string_view message;
  bool retryable;
};
inline BodyView body_page_view(std::uint8_t *) noexcept {
  static constexpr std::uint8_t binary[]{0, 255, 1};
  constexpr auto size = 9007199254741009ULL;
  return {binary,
          9007199254740994ULL,
          size,
          65536,
          true,
          "exchange",
          "client-response",
          size,
          size,
          size,
          2,
          "application/octet-stream",
          std::string_view{},
          1,
          std::nullopt,
          std::nullopt};
}
inline BodyError body_page_error(std::uint8_t *) noexcept { return {}; }
inline std::string_view body_page_coding(std::uint8_t *,
                                         std::size_t index) noexcept {
  return index == 0 ? "gzip" : "";
}
inline std::uint8_t *traffic_view_rows(std::uint8_t *, std::string_view,
                                       std::size_t, std::size_t) {
  return operation();
}
inline std::uint8_t *subscribe_session_updates(std::uint8_t *,
                                               std::uintptr_t callback,
                                               std::uintptr_t context) {
  ++operations;
  auto *result = allocate();
  if (result) {
    ++subscriptions;
    update_callback = callback;
    update_context = context;
  }
  return result;
}
inline std::int32_t session_updates_valid(std::uint8_t *) noexcept { return 1; }
inline void session_updates_release(std::uint8_t *) noexcept {
  --subscriptions;
}
inline void release(std::uint8_t *) noexcept { --results; }
inline std::int32_t succeeded(std::uint8_t *) noexcept { return 1; }
inline std::uint8_t *default_proxy_start_request() { return operation(); }
inline std::uint8_t *default_session_query_input() { return operation(); }
inline const std::uint8_t *result_model(std::uint8_t *,
                                        std::uint32_t kind) noexcept {
  static const transmog_sdk_app_status status{};
  return kind == 1 ? reinterpret_cast<const std::uint8_t *>(&status) : nullptr;
}
inline std::size_t model_layout(std::size_t index) noexcept {
  switch (index) {
#include "model_layout.inc"
  default:
    return 0;
  }
}
} // namespace transmog_sdk_rust
