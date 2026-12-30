// MoQT over plain QUIC or over WebTransport, for interop tests. Not a part of
// QUICHE.
//
// raw_moqt --role=server|client
//          --action=subscribe|fetch|track_status|publish|
//                   publish_namespace|subscribe_namespace ...
//
// A server always serves the track, accepts a PUBLISH and prints its objects.
// It also prints the namespaces that the peer publishes, and tells it of some.
// A client either subscribes or fetches and prints, or asks for the status, or
// publishes, or does the same with namespaces.

#include <algorithm>
#include <cstddef>
#include <cstdint>
#include <cstdio>
#include <map>
#include <memory>
#include <optional>
#include <string>
#include <utility>
#include <variant>
#include <vector>

#include "absl/algorithm/container.h"
#include "absl/container/flat_hash_set.h"
#include "absl/status/status.h"
#include "absl/status/statusor.h"
#include "absl/strings/str_cat.h"
#include "absl/strings/str_split.h"
#include "absl/strings/string_view.h"
#include "quiche/quic/core/crypto/quic_crypto_server_config.h"
#include "quiche/quic/core/crypto/quic_random.h"
#include "quiche/quic/core/deterministic_connection_id_generator.h"
#include "quiche/quic/core/io/quic_default_event_loop.h"
#include "quiche/quic/core/io/quic_event_loop.h"
#include "quiche/quic/core/io/quic_server_io_harness.h"
#include "quiche/quic/core/io/socket.h"
#include "quiche/quic/core/quic_default_clock.h"
#include "quiche/quic/core/quic_default_connection_helper.h"
#include "quiche/quic/core/quic_dispatcher.h"
#include "quiche/quic/core/quic_generic_session.h"
#include "quiche/quic/core/quic_server_id.h"
#include "quiche/quic/core/quic_version_manager.h"
#include "quiche/quic/moqt/moqt_fetch_task.h"
#include "quiche/quic/moqt/moqt_known_track_publisher.h"
#include "quiche/quic/moqt/moqt_messages.h"
#include "quiche/quic/moqt/moqt_object.h"
#include "quiche/quic/moqt/moqt_publisher.h"
#include "quiche/quic/moqt/moqt_quic_config.h"
#include "quiche/quic/moqt/moqt_session.h"
#include "quiche/quic/moqt/moqt_session_callbacks.h"
#include "quiche/quic/moqt/moqt_session_interface.h"
#include "quiche/quic/moqt/moqt_types.h"
#include "quiche/quic/moqt/tools/moqt_client.h"
#include "quiche/quic/moqt/tools/moqt_server.h"
#include "quiche/quic/tools/fake_proof_verifier.h"
#include "quiche/quic/tools/quic_client_base.h"
#include "quiche/quic/tools/quic_client_default_network_helper.h"
#include "quiche/quic/tools/quic_simple_crypto_server_stream_helper.h"
#include "quiche/common/platform/api/quiche_command_line_flags.h"
#include "quiche/common/platform/api/quiche_default_proof_providers.h"
#include "quiche/common/platform/api/quiche_logging.h"
#include "quiche/common/quiche_mem_slice.h"

DEFINE_QUICHE_COMMAND_LINE_FLAG(std::string, role, "server", "server|client");
DEFINE_QUICHE_COMMAND_LINE_FLAG(std::string, action, "subscribe",
                                "Of a client: subscribe|fetch|track_status|"
                                "publish|publish_namespace|"
                                "subscribe_namespace");
DEFINE_QUICHE_COMMAND_LINE_FLAG(bool, web_transport, false,
                                "WebTransport instead of plain QUIC");
DEFINE_QUICHE_COMMAND_LINE_FLAG(int32_t, port, 9700, "UDP port on 127.0.0.1");
DEFINE_QUICHE_COMMAND_LINE_FLAG(std::string, versions, "moqt-22,moqt-18",
                                "ALPNs, the best one first");
DEFINE_QUICHE_COMMAND_LINE_FLAG(std::string, mode, "spg", "spg|spo|datagram");
DEFINE_QUICHE_COMMAND_LINE_FLAG(std::string, path, "/live", "Path in SETUP");
DEFINE_QUICHE_COMMAND_LINE_FLAG(std::string, ns, "moq-date",
                                "Namespace, its fields separated by /");
DEFINE_QUICHE_COMMAND_LINE_FLAG(
    bool, until_cancelled, false,
    "publish_namespace: until the peer cancels it, not until its answers");
DEFINE_QUICHE_COMMAND_LINE_FLAG(
    int32_t, namespaces, 0,
    "subscribe_namespace: unsubscribe after so many messages, or send "
    "--new_prefix. Otherwise go on until the end");
DEFINE_QUICHE_COMMAND_LINE_FLAG(std::string, new_prefix, "",
                                "subscribe_namespace: see --namespaces");
DEFINE_QUICHE_COMMAND_LINE_FLAG(
    bool, cancel_namespaces, false,
    "Server: cancel each namespace of the peer soon after its OK");
DEFINE_QUICHE_COMMAND_LINE_FLAG(
    bool, end_namespaces, false,
    "Server: end the answer to SUBSCRIBE_NAMESPACE after the last message");
DEFINE_QUICHE_COMMAND_LINE_FLAG(std::string, name, "date", "Track");
DEFINE_QUICHE_COMMAND_LINE_FLAG(
    std::string, filter, "next",
    "Subscriber: none|next|relative|start|group_end|range. They begin at 2/3, "
    "or 2 groups back, and end with group 4 or at 5/1. FETCH takes group_end "
    "and range, and the whole track otherwise");
DEFINE_QUICHE_COMMAND_LINE_FLAG(
    bool, fill, false, "Subscriber: ask for a fill, one group back");
DEFINE_QUICHE_COMMAND_LINE_FLAG(
    bool, complete, false,
    "Publisher: the track has all of its objects from the beginning");
DEFINE_QUICHE_COMMAND_LINE_FLAG(
    int32_t, notify_after, 0,
    "Publisher: PUBLISH_STATE_NOTIFY after so many objects");
DEFINE_QUICHE_COMMAND_LINE_FLAG(
    bool, parameters, false,
    "Subscriber: send priority 7, newest group first, timeouts of 700 and 900 "
    "ms, and a token");
DEFINE_QUICHE_COMMAND_LINE_FLAG(
    bool, properties, false,
    "Publisher: the track has priority 200, odd groups have 201, and each "
    "object has the properties 0x100 and 0x101");
DEFINE_QUICHE_COMMAND_LINE_FLAG(int32_t, goaway_after, 0,
                                "Send GOAWAY after so many objects");
DEFINE_QUICHE_COMMAND_LINE_FLAG(int32_t, groups, 3, "Groups to publish");
DEFINE_QUICHE_COMMAND_LINE_FLAG(int32_t, big, 0, "Bytes of every object 2");
DEFINE_QUICHE_COMMAND_LINE_FLAG(int32_t, interval, 60,
                                "Publisher: milliseconds between two objects");
DEFINE_QUICHE_COMMAND_LINE_FLAG(int32_t, seconds, 20, "Stop after that");
DEFINE_QUICHE_COMMAND_LINE_FLAG(int32_t, pause_after, 0,
                                "Subscriber: forward=0 after so many objects");
DEFINE_QUICHE_COMMAND_LINE_FLAG(int32_t, objects, 0,
                                "Subscriber: unsubscribe after so many");

namespace {

using quiche::GetQuicheCommandLineFlag;
using namespace moqt;  // NOLINT

constexpr uint64_t kObjectsPerGroup = 5;

template <typename... T>
void Print(const T&... parts) {
  std::printf("%s\n", absl::StrCat(parts...).c_str());
  std::fflush(stdout);
}

std::vector<std::string> Versions() {
  return absl::StrSplit(GetQuicheCommandLineFlag(FLAGS_versions), ',');
}

constexpr uint64_t kIntegerProperty = 0x100;
constexpr uint64_t kBytesProperty = 0x101;

std::string Text(const LocationFilter& filter) {
  if (filter.is_next_object()) return "next object";
  if (filter.relative_start_offset().has_value()) {
    return absl::StrCat("relative start ", *filter.relative_start_offset());
  }
  return absl::StrCat("from ", filter.start(), " to ", filter.end().group, "/",
                      filter.end().object == kMaxObjectId
                          ? "end"
                          : absl::StrCat(filter.end().object));
}

// What a subscriber wants, without the filter.
std::string Text(const MessageParameters& p) {
  std::string text = absl::StrCat("forward ", p.forward());
  if (p.subscriber_priority.has_value()) {
    absl::StrAppend(&text, " priority ",
                    static_cast<int>(*p.subscriber_priority));
  }
  if (p.group_order.has_value()) {
    absl::StrAppend(&text, " order ", static_cast<int>(*p.group_order));
  }
  if (p.object_delivery_timeout.has_value()) {
    absl::StrAppend(&text, " object timeout ",
                    p.object_delivery_timeout->ToMilliseconds());
  }
  if (p.subgroup_delivery_timeout.has_value()) {
    absl::StrAppend(&text, " subgroup timeout ",
                    p.subgroup_delivery_timeout->ToMilliseconds());
  }
  for (const AuthToken& token : p.authorization_tokens) {
    absl::StrAppend(&text, " token ", token.value.value_or("none"));
  }
  return text;
}

std::string Text(const MoqtProperties& properties) {
  std::string text;
  properties.ForEach(
      [&](uint64_t key, std::variant<uint64_t, absl::string_view> value) {
        absl::StrAppend(&text, " ", absl::Hex(key), "=");
        if (std::holds_alternative<uint64_t>(value)) {
          absl::StrAppend(&text, std::get<uint64_t>(value));
        } else {
          absl::StrAppend(&text, std::get<absl::string_view>(value));
        }
        return true;
      });
  return text;
}

MessageParameters SubscribeParameters() {
  MessageParameters p;
  const std::string filter = GetQuicheCommandLineFlag(FLAGS_filter);
  const Location start(2, 3);
  if (filter == "next") {
    p.location_filter = LocationFilter::NextObjectFilter();
  } else if (filter == "relative") {
    p.location_filter = LocationFilter::RelativeStartFilter(2);
  } else if (filter == "start") {
    p.location_filter = LocationFilter::AbsoluteStartFilter(start);
  } else if (filter == "group_end") {
    p.location_filter = LocationFilter::AbsoluteStartGroupEndFilter(start, 4);
  } else if (filter == "range") {
    p.location_filter =
        LocationFilter::AbsoluteRangeFilter(start, Location(5, 1));
  }
  if (GetQuicheCommandLineFlag(FLAGS_fill)) {
    p.fill_parameters.emplace();
    p.fill_parameters->location_filter = LocationFilter::RelativeStartFilter(1);
  }
  if (GetQuicheCommandLineFlag(FLAGS_parameters)) {
    p.subscriber_priority = 7;
    p.group_order = MoqtGroupOrder::kDescending;
    p.object_delivery_timeout = quic::QuicTimeDelta::FromMilliseconds(700);
    p.subgroup_delivery_timeout = quic::QuicTimeDelta::FromMilliseconds(900);
    p.authorization_tokens.emplace_back(AuthTokenType::kOutOfBand, "secret");
  }
  return p;
}

TrackNamespace Namespace(const std::string& text) {
  TrackNamespace made;
  for (absl::string_view field : absl::StrSplit(text, '/')) {
    QUICHE_CHECK(made.AddElement(field));
  }
  return made;
}

FullTrackName TrackName() {
  return FullTrackName(Namespace(GetQuicheCommandLineFlag(FLAGS_ns)),
                       GetQuicheCommandLineFlag(FLAGS_name));
}

// "a/b", and not as the drafts write it.
std::string Text(const TrackNamespace& name) {
  std::string text;
  for (size_t i = 0; i < name.number_of_elements(); ++i) {
    absl::StrAppend(&text, i == 0 ? "" : "/", name.tuple()[i]);
  }
  return text;
}

quic::QuicTime Now() { return quic::QuicDefaultClock::Get()->Now(); }

// The answer to a request.
void PrintAnswer(
    absl::string_view what,
    const std::variant<MessageParameters, MoqtRequestErrorInfo>& answer) {
  if (answer.index() == 0) {
    Print("ns: ", what, " accepted");
  } else {
    Print("ns: ", what, " refused, code ",
          static_cast<uint64_t>(std::get<1>(answer).error_code));
  }
}

void PrintObject(absl::string_view who, const PublishedObjectMetadata& metadata,
                 absl::string_view payload) {
  Print(who, ": object ", metadata.location, " subgroup ",
        metadata.subgroup.has_value() ? absl::StrCat(*metadata.subgroup)
                                      : "datagram",
        " status ", static_cast<uint64_t>(metadata.status), " length ",
        metadata.payload_length, " [", payload, "] priority ",
        static_cast<int>(metadata.publisher_priority), " properties",
        Text(metadata.properties));
}

// Objects that are all there.
class FetchTask : public MoqtFetchTask {
 public:
  explicit FetchTask(std::vector<PublishedObject> objects)
      : objects_(std::move(objects)) {}

  GetNextObjectResult GetNextObject(PublishedObject& output) override {
    if (next_ == objects_.size()) return kEof;
    output = std::move(objects_[next_++]);
    return kSuccess;
  }
  void SetObjectAvailableCallback(ObjectsAvailableCallback callback) override {
    callback();
  }
  absl::Status GetStatus() override { return absl::OkStatus(); }

 private:
  std::vector<PublishedObject> objects_;
  size_t next_ = 0;
};

// Five objects a group and then the end of the group, "g<group>-o<object>".
class TestTrack : public MoqtTrackPublisher {
 public:
  explicit TestTrack(std::string mode)
      : name_(TrackName()), mode_(std::move(mode)) {
    if (GetQuicheCommandLineFlag(FLAGS_properties)) {
      properties_ = TrackProperties({KeyValuePair(
          static_cast<uint64_t>(PropertyType::kDefaultPublisherPriority),
          uint64_t{200})});
    }
  }

  const FullTrackName& GetTrackName() const override { return name_; }
  std::optional<PublishedObject> GetCachedObject(
      uint64_t group, std::optional<uint64_t> subgroup, uint64_t min_object,
      uint64_t offset) const override {
    for (auto it = objects_.lower_bound(Location(group, min_object));
         it != objects_.end() && it->first.group == group; ++it) {
      if (it->second->metadata().subgroup == subgroup) {
        return it->second->ToPublishedObject(offset);
      }
    }
    return std::nullopt;
  }
  void AddObjectListener(MoqtObjectListener* listener,
                         const MessageParameters& p) override {
    listeners_.insert(listener);
    Print("track: a subscriber, filter ",
          p.location_filter.has_value() ? Text(*p.location_filter) : "none",
          ", ", Text(p));
    listener->OnSubscribeAccepted();
  }
  void RemoveObjectListener(MoqtObjectListener* listener) override {
    listeners_.erase(listener);
  }
  absl::Status UpdateObjectListener(MoqtObjectListener*,
                                    const MessageParameters& p) override {
    Print("track: updated, forward ", p.forward());
    return absl::OkStatus();
  }
  std::optional<Location> largest_location() const override {
    if (objects_.empty()) return std::nullopt;
    return objects_.rbegin()->first;
  }
  const TrackProperties& properties() const override { return properties_; }
  std::optional<quic::QuicTimeDelta> expiration() const override {
    return quic::QuicTimeDelta::Zero();
  }
  std::unique_ptr<MoqtFetchTask> StandaloneFetch(
      Location start, Location end, MoqtGroupOrder order,
      FetchResponseCallback callback) override {
    Print("track: FETCH from ", start, " to ", end.group, "/",
          end.object == kMaxObjectId ? "end" : absl::StrCat(end.object),
          ", order ", static_cast<int>(order));
    if (objects_.empty() || start > *largest_location()) {
      std::move(callback)(MoqtRequestErrorInfo{RequestErrorCode::kInvalidRange,
                                               std::nullopt, "nothing there"});
      return nullptr;
    }
    std::vector<Location> locations;
    for (auto it = objects_.lower_bound(start);
         it != objects_.end() && it->first <= end; ++it) {
      if (it->second->metadata().status == MoqtObjectStatus::kNormal) {
        locations.push_back(it->first);
      }
    }
    if (order == MoqtGroupOrder::kDescending) {
      absl::c_stable_sort(locations, [](const Location& a, const Location& b) {
        return a.group > b.group;
      });
    }
    std::vector<PublishedObject> objects;
    for (const Location& location : locations) {
      objects.push_back(objects_.at(location)->ToPublishedObject(0));
    }
    const Location last = std::min(end, *largest_location());
    std::move(callback)(FetchOkData{ended_ && last == *largest_location(), last,
                                    MessageParameters(), properties_});
    return std::make_unique<FetchTask>(std::move(objects));
  }

  void Complete() {
    while (!ended_) Tick();
  }

  bool has_listeners() const { return !listeners_.empty(); }
  int32_t published() const { return static_cast<int32_t>(objects_.size()); }

  // The next object, or the end of the track.
  void Tick() {
    if (ended_) return;
    if (next_.group >=
        static_cast<uint64_t>(GetQuicheCommandLineFlag(FLAGS_groups))) {
      ended_ = true;
      Print("track: ended");
      while (!listeners_.empty()) {
        MoqtObjectListener* listener = *listeners_.begin();
        listeners_.erase(listener);
        listener->OnTrackPublisherGone();
      }
      return;
    }
    const bool is_end = next_.object == kObjectsPerGroup;
    std::string payload;
    if (!is_end) {
      payload = absl::StrCat("g", next_.group, "-o", next_.object);
      const size_t big = GetQuicheCommandLineFlag(FLAGS_big);
      if (next_.object == 2 && big > payload.size() && mode_ != "datagram") {
        payload.resize(big, '.');
      }
    }
    std::optional<uint64_t> subgroup = 0;
    if (mode_ == "spo") subgroup = next_.object;
    if (mode_ == "datagram") subgroup = std::nullopt;
    const bool fin = subgroup.has_value() && (is_end || mode_ == "spo");
    PublishedObjectMetadata metadata;
    metadata.location = next_;
    metadata.subgroup = subgroup;
    metadata.status =
        is_end ? MoqtObjectStatus::kEndOfGroup : MoqtObjectStatus::kNormal;
    metadata.publisher_priority = properties_.default_publisher_priority();
    if (GetQuicheCommandLineFlag(FLAGS_properties)) {
      metadata.publisher_priority += next_.group % 2;
      if (!is_end) {
        metadata.properties = ObjectProperties(
            {KeyValuePair(kIntegerProperty, 1000 + next_.object),
             KeyValuePair(kBytesProperty, absl::StrCat("p", next_.object))});
      }
    }
    metadata.first_object_in_subgroup = next_.object == 0 || mode_ == "spo";
    metadata.payload_length = payload.size();
    metadata.arrival_time = quic::QuicDefaultClock::Get()->ApproximateNow();
    objects_[next_] = std::make_unique<CachedObject>(
        metadata,
        payload.empty() ? quiche::QuicheMemSlice()
                        : quiche::QuicheMemSlice::Copy(payload),
        fin);
    const Location location = next_;
    next_ = is_end ? Location(next_.group + 1, 0) : next_.Next();
    for (MoqtObjectListener* listener : std::vector<MoqtObjectListener*>(
             listeners_.begin(), listeners_.end())) {
      listener->OnNewObjectAvailable(location, subgroup,
                                     metadata.publisher_priority);
    }
  }

 private:
  FullTrackName name_;
  std::string mode_;
  TrackProperties properties_;
  absl::flat_hash_set<MoqtObjectListener*> listeners_;
  std::map<Location, std::unique_ptr<CachedObject>> objects_;
  Location next_;
  bool ended_ = false;
};

// What the peer gets when it asks for namespaces: "a" and "b/c", a little later
// the end of "a", and "d" for each new prefix.
class ServedNamespaces : public MoqtNamespaceTask {
 public:
  explicit ServedNamespaces(const TrackNamespace& prefix)
      : prefix_(prefix), started_(Now()) {
    Add("a", TransactionType::kAdd);
    Add("b/c", TransactionType::kAdd);
    all().insert(this);
  }
  ~ServedNamespaces() override {
    all().erase(this);
    Print("ns: the subscriber of ", Text(prefix_), " has gone");
  }

  static absl::flat_hash_set<ServedNamespaces*>& all() {
    static auto* set = new absl::flat_hash_set<ServedNamespaces*>();
    return *set;
  }

  void Step() {
    if (is_a_gone_ ||
        Now() - started_ < quic::QuicTimeDelta::FromMilliseconds(100)) {
      return;
    }
    is_a_gone_ = true;
    Add("a", TransactionType::kDelete);
    is_ended_ = GetQuicheCommandLineFlag(FLAGS_end_namespaces);
    if (callback_ != nullptr) callback_();
  }

  void SetObjectsAvailableCallback(ObjectsAvailableCallback absl_nullable
                                       callback) override {
    callback_ = std::move(callback);
    if (callback_ != nullptr) callback_();
  }
  GetNextResult GetNextSuffix(TrackNamespace& suffix,
                              TransactionType& type) override {
    if (next_ == messages_.size()) return is_ended_ ? kEof : kPending;
    suffix = messages_[next_].first;
    type = messages_[next_++].second;
    return kSuccess;
  }
  std::optional<webtransport::StreamErrorCode> GetStatus() override {
    return std::nullopt;
  }
  void Update(const MessageParameters& parameters,
              MoqtResponseCallback respond) override {
    Print("ns: new prefix ",
          parameters.track_namespace_prefix.has_value()
              ? Text(*parameters.track_namespace_prefix)
              : "none");
    std::move(respond)(MessageParameters());
    Add("d", TransactionType::kAdd);
    if (callback_ != nullptr) callback_();
  }
  const TrackNamespace& prefix() override { return prefix_; }

 private:
  void Add(const std::string& suffix, TransactionType type) {
    messages_.emplace_back(Namespace(suffix), type);
  }

  const TrackNamespace prefix_;
  const quic::QuicTime started_;
  std::vector<std::pair<TrackNamespace, TransactionType>> messages_;
  size_t next_ = 0;
  bool is_a_gone_ = false;
  bool is_ended_ = false;
  ObjectsAvailableCallback absl_nullable callback_ = nullptr;
};

// Prints what a subscription gets.
class Printer : public SubscribeVisitor {
 public:
  void OnReply(const FullTrackName& name,
               std::variant<SubscribeOkData, MoqtRequestErrorInfo> response)
      override {
    if (std::holds_alternative<MoqtRequestErrorInfo>(response)) {
      const auto& error = std::get<MoqtRequestErrorInfo>(response);
      Print("sub: refused, code ", static_cast<uint64_t>(error.error_code),
            ", ", error.reason_phrase);
      done = true;
      return;
    }
    const auto& ok = std::get<SubscribeOkData>(response);
    Print("sub: accepted ", name, ", largest ",
          ok.parameters.largest_object.has_value()
              ? absl::StrCat(*ok.parameters.largest_object)
              : "none",
          ", properties", Text(ok.properties));
  }
  void OnCanAckObjects(MoqtObjectAckFunction) override {}
  void OnObjectFragment(const FullTrackName&,
                        const PublishedObjectMetadata& metadata,
                        absl::string_view object, uint64_t offset) override {
    if (offset + object.size() < metadata.payload_length) return;
    ++received;
    PrintObject("sub", metadata,
                offset == 0 ? object.substr(0, 40) : "in pieces");
  }
  void OnPublishDone(FullTrackName) override {
    Print("sub: publish done");
    done = true;
  }
  void OnMalformedTrack(const FullTrackName&) override {
    Print("sub: MALFORMED TRACK");
    done = true;
  }
  void OnStreamFin(const FullTrackName&, DataStreamIndex index) override {
    Print("sub: fin ", index.group, "/", index.subgroup);
  }
  void OnStreamReset(const FullTrackName&, DataStreamIndex index) override {
    Print("sub: reset ", index.group, "/", index.subgroup);
  }

  int32_t received = 0;
  bool done = false;
};

struct App {
  std::unique_ptr<quic::QuicEventLoop> own_event_loop =
      quic::GetDefaultEventLoop()->Create(quic::QuicDefaultClock::Get());
  // The server for WebTransport brings another one.
  quic::QuicEventLoop* event_loop = own_event_loop.get();
  std::shared_ptr<TestTrack> track =
      std::make_shared<TestTrack>(GetQuicheCommandLineFlag(FLAGS_mode));
  MoqtKnownTrackPublisher tracks;
  Printer printer;
  MoqtSession* session = nullptr;
  bool established = false;
  bool closed = false;

  MoqtSessionCallbacks Callbacks() {
    MoqtSessionCallbacks callbacks;
    callbacks.session_established_callback = [this] {
      Print("session: established");
      established = true;
    };
    callbacks.session_terminated_callback = [this](absl::string_view reason) {
      Print("session: closed [", reason, "]");
      closed = true;
    };
    callbacks.session_deleted_callback = [this] { session = nullptr; };
    callbacks.goaway_received_callback = [this](absl::string_view uri,
                                                quic::QuicTimeDelta timeout) {
      Print("session: GOAWAY [", uri, "] timeout ", timeout.ToMilliseconds());
      going_away = true;
    };
    callbacks.incoming_publish_callback =
        [this](const FullTrackName& name, const MessageParameters& parameters,
               const TrackProperties&,
               MoqtResponseCallback respond) -> SubscribeVisitor* {
      Print("sub: PUBLISH of ", name, ", largest ",
            parameters.largest_object.has_value()
                ? absl::StrCat(*parameters.largest_object)
                : "none");
      std::move(respond)(MessageParameters());
      return &printer;
    };
    callbacks.incoming_publish_namespace_callback =
        [this](const TrackNamespace& name,
               const MessageParameters* absl_nullable parameters,
               MoqtResponseCallback absl_nullable respond) {
      if (parameters == nullptr) {
        Print("ns: PUBLISH_NAMESPACE_DONE ", Text(name));
        return;
      }
      Print("ns: PUBLISH_NAMESPACE ", Text(name), ", ", Text(*parameters));
      std::move(respond)(MessageParameters());
      if (GetQuicheCommandLineFlag(FLAGS_cancel_namespaces)) {
        to_cancel.emplace_back(Now(), name);
      }
    };
    callbacks.incoming_subscribe_namespace_callback =
        [](const TrackNamespace& prefix, const MessageParameters& parameters,
           MoqtResponseCallback respond) {
      Print("ns: SUBSCRIBE_NAMESPACE ", Text(prefix), ", ", Text(parameters));
      std::move(respond)(MessageParameters());
      return std::make_unique<ServedNamespaces>(prefix);
    };
    return callbacks;
  }

  // The visitor of a new connection.
  std::unique_ptr<webtransport::SessionVisitor> NewSession(
      webtransport::Session& transport, quic::Perspective perspective,
      std::string alpn) {
    MoqtSessionParameters parameters(
        perspective, GetQuicheCommandLineFlag(FLAGS_path),
        absl::StrCat("localhost:", GetQuicheCommandLineFlag(FLAGS_port)));
    parameters.versions = {std::move(alpn)};
    auto made = std::make_unique<MoqtSession>(
        &transport, parameters, event_loop->CreateAlarmFactory(), Callbacks());
    made->set_publisher(&tracks);
    session = made.get();
    return made;
  }

  void Step() {
    event_loop->RunEventLoopOnce(quic::QuicTimeDelta::FromMilliseconds(5));
    const quic::QuicTime now = quic::QuicDefaultClock::Get()->Now();
    if (track->has_listeners() &&
        now - last_tick >= quic::QuicTimeDelta::FromMilliseconds(
                               GetQuicheCommandLineFlag(FLAGS_interval))) {
      last_tick = now;
      track->Tick();
    }
    for (ServedNamespaces* served : std::vector<ServedNamespaces*>(
             ServedNamespaces::all().begin(), ServedNamespaces::all().end())) {
      served->Step();
    }
    // A reset may overtake the OK and destroy it, so not at once.
    if (session != nullptr && !to_cancel.empty() &&
        now - to_cancel[0].first >=
            quic::QuicTimeDelta::FromMilliseconds(100)) {
      const TrackNamespace name = to_cancel[0].second;
      to_cancel.erase(to_cancel.begin());
      session->PublishNamespaceCancel(name, kResetCodeTooFarBehind);
    }
    const int32_t pause = GetQuicheCommandLineFlag(FLAGS_pause_after);
    if (session != nullptr && pause > 0 && !paused &&
        printer.received >= pause) {
      paused = true;
      MessageParameters parameters;
      parameters.set_forward(false);
      const bool sent = session->SubscribeUpdate(
          TrackName(), parameters,
          [](std::variant<MessageParameters, MoqtRequestErrorInfo> answer) {
            Print("sub: update answered, ok ", answer.index() == 0);
          });
      Print("sub: update sent ", sent);
    }
    const int32_t notify = GetQuicheCommandLineFlag(FLAGS_notify_after);
    if (session != nullptr && notify > 0 && !notified &&
        track->published() >= notify) {
      notified = true;
      MessageParameters parameters;
      parameters.set_forward(true);
      const bool sent = session->PublishUpdate(
          TrackName(), parameters,
          [](std::variant<MessageParameters, MoqtRequestErrorInfo>) {});
      Print("track: PUBLISH_STATE_NOTIFY sent ", sent);
    }
    const int32_t goaway = GetQuicheCommandLineFlag(FLAGS_goaway_after);
    if (session != nullptr && goaway > 0 && !sent_goaway &&
        printer.received + track->published() >= goaway) {
      sent_goaway = true;
      Print("session: sends GOAWAY");
      session->GoAway("");
    }
    const int32_t most = GetQuicheCommandLineFlag(FLAGS_objects);
    if (session != nullptr && most > 0 && printer.received >= most &&
        !printer.done) {
      printer.done = true;
      Print("sub: unsubscribes");
      session->Unsubscribe(TrackName());
    }
  }

  quic::QuicTime last_tick = quic::QuicTime::Zero();
  bool paused = false;
  bool notified = false;
  bool going_away = false;
  bool sent_goaway = false;
  std::vector<std::pair<quic::QuicTime, TrackNamespace>> to_cancel;
};

class Dispatcher : public quic::QuicDispatcher {
 public:
  using QuicDispatcher::QuicDispatcher;
  App* app = nullptr;

  std::unique_ptr<quic::QuicSession> CreateQuicSession(
      quic::QuicConnectionId id, const quic::QuicSocketAddress& self,
      const quic::QuicSocketAddress& peer, absl::string_view,
      const quic::ParsedQuicVersion& version,
      const quic::ParsedClientHello& hello,
      quic::ConnectionIdGeneratorInterface& generator) override {
    std::string chosen;
    for (const std::string& ours : Versions()) {
      if (absl::c_linear_search(hello.alpns, ours)) {
        chosen = ours;
        break;
      }
    }
    Print("server: a client with ", hello.alpns.size(), " ALPNs, chosen [",
          chosen, "]");
    // An ALPN that nobody has offered fails the handshake.
    if (chosen.empty()) chosen = Versions()[0];
    auto connection = std::make_unique<quic::QuicConnection>(
        id, self, peer, helper(), alarm_factory(), writer(),
        /*owns_writer=*/false, quic::Perspective::IS_SERVER,
        quic::ParsedQuicVersionVector{version}, generator);
    auto create = [&](webtransport::Session& transport) {
      return app->NewSession(transport, quic::Perspective::IS_SERVER, chosen);
    };
    auto session = std::make_unique<quic::QuicGenericServerSession>(
        connection.release(), /*owns_connection=*/true, this, config(), chosen,
        create, nullptr, crypto_config(), compressed_certs_cache());
    session->Initialize();
    return session;
  }
};

class Client : public quic::QuicClientBase {
 public:
  Client(App* app, quic::QuicSocketAddress address, quic::QuicServerId id,
         std::string alpn)
      : QuicClientBase(id, quic::GetQuicVersionsForGenericSession(),
                       GenerateQuicConfig(),
                       new quic::QuicDefaultConnectionHelper(),
                       app->event_loop->CreateAlarmFactory().release(),
                       std::make_unique<quic::QuicClientDefaultNetworkHelper>(
                           app->event_loop, this),
                       std::make_unique<quic::FakeProofVerifier>(), nullptr),
        app_(app),
        alpn_(std::move(alpn)) {
    set_server_address(address);
  }
  ~Client() override { ResetSession(); }

 protected:
  void InitializeSession() override {
    session()->Initialize();
    static_cast<quic::QuicGenericClientSession*>(session())->CryptoConnect();
  }
  bool EarlyDataAccepted() override { return false; }
  bool ReceivedInchoateReject() override { return false; }
  int GetNumSentClientHellosFromSession() override { return 1; }
  int GetNumReceivedServerConfigUpdatesFromSession() override { return 0; }
  bool HasActiveRequests() override { return false; }
  std::unique_ptr<quic::QuicSession> CreateQuicClientSession(
      const quic::ParsedQuicVersionVector&,
      quic::QuicConnection* connection) override {
    auto create = [&](webtransport::Session& transport) {
      return app_->NewSession(transport, quic::Perspective::IS_CLIENT, alpn_);
    };
    return std::make_unique<quic::QuicGenericClientSession>(
        connection, /*owns_connection=*/true, nullptr, *config(),
        server_id().host(), server_id().port(), alpn_, create, nullptr,
        crypto_config());
  }

 private:
  App* app_;
  std::string alpn_;
};

quic::QuicSocketAddress Address() {
  return quic::QuicSocketAddress(quic::QuicIpAddress::Loopback4(),
                                 GetQuicheCommandLineFlag(FLAGS_port));
}

quic::QuicTime Deadline() {
  return quic::QuicDefaultClock::Get()->Now() +
         quic::QuicTimeDelta::FromSeconds(
             GetQuicheCommandLineFlag(FLAGS_seconds));
}

int Serve(App& app) {
  Print("server: listening");
  const quic::QuicTime deadline = Deadline();
  while (!app.closed && quic::QuicDefaultClock::Get()->Now() < deadline) {
    app.Step();
  }
  Print("server: ", app.closed ? "finished" : "TIMEOUT", ", received ",
        app.printer.received);
  return app.closed ? 0 : 3;
}

int RunWebTransportServer(App& app) {
  MoqtSessionParameters parameters(quic::Perspective::IS_SERVER);
  parameters.versions = Versions();
  MoqtServer server(
      quiche::CreateDefaultProofSource(),
      [&app](absl::string_view path)
          -> absl::StatusOr<MoqtConfigureSessionCallback> {
        Print("server: a client for ", path);
        return [&app](MoqtSession* session) {
          session->callbacks() = app.Callbacks();
          session->set_publisher(&app.tracks);
          app.session = session;
        };
      },
      parameters);
  app.event_loop = server.event_loop();
  QUICHE_CHECK_OK(server.CreateUDPSocketAndListen(Address()));
  return Serve(app);
}

int RunServer(App& app) {
  quic::QuicConfig config = GenerateQuicConfig();
  quic::QuicCryptoServerConfig crypto(
      "a secret of a test, 32 bytes....", quic::QuicRandom::GetInstance(),
      quiche::CreateDefaultProofSource(), quic::KeyExchangeSource::Default());
  quic::QuicVersionManager versions(quic::GetQuicVersionsForGenericSession());
  quic::DeterministicConnectionIdGenerator generator(
      quic::kQuicDefaultConnectionIdLength);
  Dispatcher dispatcher(
      &config, &crypto, &versions,
      std::make_unique<quic::QuicDefaultConnectionHelper>(),
      std::make_unique<quic::QuicSimpleCryptoServerStreamHelper>(),
      app.event_loop->CreateAlarmFactory(),
      quic::kQuicDefaultConnectionIdLength, generator);
  dispatcher.app = &app;
  absl::StatusOr<quic::OwnedSocketFd> fd =
      quic::CreateAndBindServerSocket(Address());
  QUICHE_CHECK_OK(fd.status());
  auto io = quic::QuicServerIoHarness::Create(app.event_loop, &dispatcher,
                                              **fd);
  QUICHE_CHECK_OK(io.status());
  (*io)->InitializeWriter();
  const int result = Serve(app);
  dispatcher.Shutdown();
  return result;
}

// One namespace, with an update, until its end.
template <typename InTime>
void PublishNamespace(App& app, InTime in_time) {
  const TrackNamespace name = Namespace(GetQuicheCommandLineFlag(FLAGS_ns));
  // Each of them says whether the peer has accepted it.
  std::optional<bool> answer, update;
  bool ended = false;
  const bool sent = app.session->PublishNamespace(
      name, MessageParameters(),
      [&](std::variant<MessageParameters, MoqtRequestErrorInfo> response) {
        PrintAnswer("PUBLISH_NAMESPACE", response);
        answer = response.index() == 0;
      },
      [&] { ended = true; });
  Print("ns: PUBLISH_NAMESPACE sent ", sent);
  while (in_time() && !answer.has_value()) app.Step();
  if (!answer.value_or(false)) return;
  MessageParameters parameters;
  parameters.authorization_tokens.emplace_back(AuthTokenType::kOutOfBand,
                                               "secret");
  app.session->PublishNamespaceUpdate(
      name, parameters,
      [&](std::variant<MessageParameters, MoqtRequestErrorInfo> response) {
        PrintAnswer("REQUEST_UPDATE", response);
        update = response.index() == 0;
      });
  while (in_time() && !update.has_value()) app.Step();
  if (!GetQuicheCommandLineFlag(FLAGS_until_cancelled)) {
    app.session->PublishNamespaceDone(name);
    return;
  }
  while (in_time() && !ended) app.Step();
  Print("ns: PUBLISH_NAMESPACE cancelled ", ended);
}

// Prints the namespaces of the peer.
template <typename InTime>
void SubscribeNamespace(App& app, InTime in_time) {
  TrackNamespace prefix = Namespace(GetQuicheCommandLineFlag(FLAGS_ns));
  std::optional<bool> answer;
  std::unique_ptr<MoqtNamespaceTask> task = app.session->SubscribeNamespace(
      prefix, SubscribeParameters(),
      [&](std::variant<MessageParameters, MoqtRequestErrorInfo> response) {
        PrintAnswer("SUBSCRIBE_NAMESPACE", response);
        answer = response.index() == 0;
      });
  Print("ns: SUBSCRIBE_NAMESPACE sent ", task != nullptr);
  const std::string new_prefix = GetQuicheCommandLineFlag(FLAGS_new_prefix);
  const int32_t most = GetQuicheCommandLineFlag(FLAGS_namespaces);
  int32_t messages = 0;
  while (in_time() && task != nullptr && answer.value_or(true)) {
    app.Step();
    TrackNamespace suffix;
    TransactionType type;
    switch (task->GetNextSuffix(suffix, type)) {
      case kPending:
        continue;
      case kEof:
        Print("ns: end");
        return;
      case kError:
        Print("ns: failed");
        return;
      case kSuccess:
        break;
    }
    Print(type == TransactionType::kAdd ? "ns: NAMESPACE " :
                                          "ns: NAMESPACE_DONE ",
          Text(suffix));
    if (++messages != most) continue;
    if (new_prefix.empty()) {
      Print("ns: unsubscribes");
      return;
    }
    MessageParameters parameters;
    parameters.track_namespace_prefix = Namespace(new_prefix);
    task->Update(
        parameters,
        [](std::variant<MessageParameters, MoqtRequestErrorInfo> response) {
          PrintAnswer("REQUEST_UPDATE", response);
        });
  }
}

// The end is inclusive. Without an object it is the whole group.
std::unique_ptr<MoqtFetchTask> Fetch(MoqtSession& session) {
  Location start(0, 0);
  uint64_t end_group = GetQuicheCommandLineFlag(FLAGS_groups);
  std::optional<uint64_t> end_object;
  const std::string filter = GetQuicheCommandLineFlag(FLAGS_filter);
  if (filter == "group_end" || filter == "range") {
    start = Location(2, 3);
    end_group = filter == "range" ? 5 : 4;
    if (filter == "range") end_object = 1;
  }
  MessageParameters parameters;
  if (GetQuicheCommandLineFlag(FLAGS_parameters)) {
    parameters.subscriber_priority = 7;
    parameters.group_order = MoqtGroupOrder::kDescending;
  }
  return session.Fetch(
      TrackName(),
      [](std::variant<FetchOkData, MoqtRequestErrorInfo> answer) {
        if (answer.index() == 1) {
          const auto& error = std::get<1>(answer);
          Print("fetch: refused, code ",
                static_cast<uint64_t>(error.error_code), ", ",
                error.reason_phrase);
          return;
        }
        const auto& ok = std::get<0>(answer);
        Print("fetch: accepted, end ", ok.end_location, ", of track ",
              ok.end_of_track, ", properties", Text(ok.properties));
      },
      start, end_group, end_object, parameters);
}

// Prints what has come. Returns true when there is no more.
bool PrintFetched(MoqtFetchTask& task) {
  PublishedObject object;
  while (true) {
    switch (task.GetNextObject(object)) {
      case MoqtFetchTask::kSuccess: {
        std::string payload;
        for (const quiche::QuicheMemSlice& slice : object.payload) {
          absl::StrAppend(&payload, slice.AsStringView());
        }
        PrintObject("fetch", object.metadata, payload.substr(0, 40));
        object = PublishedObject();
        break;
      }
      case MoqtFetchTask::kPending:
        return false;
      case MoqtFetchTask::kEof:
        Print("fetch: end");
        return true;
      case MoqtFetchTask::kError:
        Print("fetch: failed, ", task.GetStatus().ToString());
        return true;
    }
  }
}

int RunClient(App& app) {
  const quic::QuicServerId server("localhost",
                                  GetQuicheCommandLineFlag(FLAGS_port));
  std::unique_ptr<Client> client;
  std::unique_ptr<MoqtClient> web_client;
  if (GetQuicheCommandLineFlag(FLAGS_web_transport)) {
    MoqtSessionParameters parameters(quic::Perspective::IS_CLIENT);
    parameters.versions = Versions();
    web_client = std::make_unique<MoqtClient>(
        Address(), server, std::make_unique<quic::FakeProofVerifier>(),
        app.event_loop, parameters);
    web_client->Connect(GetQuicheCommandLineFlag(FLAGS_path), app.Callbacks());
    app.session = web_client->session();
    if (app.session != nullptr) app.session->set_publisher(&app.tracks);
  } else {
    client = std::make_unique<Client>(&app, Address(), server, Versions()[0]);
    if (!client->Initialize() || !client->Connect()) app.session = nullptr;
  }
  if (app.session == nullptr) {
    Print("client: no connection");
    return 2;
  }
  const quic::QuicTime deadline = Deadline();
  auto in_time = [&] {
    return !app.closed && quic::QuicDefaultClock::Get()->Now() < deadline;
  };
  while (!app.established && in_time()) app.Step();
  if (!app.established) {
    Print("client: no SETUP");
    return 2;
  }
  const std::string action = GetQuicheCommandLineFlag(FLAGS_action);
  bool answered = false;
  if (action == "publish_namespace") {
    PublishNamespace(app, in_time);
  } else if (action == "subscribe_namespace") {
    SubscribeNamespace(app, in_time);
  } else if (action == "fetch") {
    std::unique_ptr<MoqtFetchTask> task = Fetch(*app.session);
    Print("fetch: FETCH sent ", task != nullptr);
    while (in_time() && task != nullptr && !PrintFetched(*task)) app.Step();
  } else if (action == "track_status") {
    app.session->TrackStatus(
        TrackName(), MessageParameters(),
        [&](std::variant<TrackStatusOkData, MoqtRequestErrorInfo> answer) {
          answered = true;
          if (answer.index() == 1) {
            const auto& error = std::get<1>(answer);
            Print("status: refused, code ",
                  static_cast<uint64_t>(error.error_code), ", ",
                  error.reason_phrase);
            return;
          }
          const auto& ok = std::get<0>(answer);
          Print("status: largest ",
                ok.parameters.largest_object.has_value()
                    ? absl::StrCat(*ok.parameters.largest_object)
                    : "none",
                ", properties", Text(ok.properties));
        });
    while (in_time() && !answered) app.Step();
  } else if (action == "publish") {
    const bool sent = app.session->Publish(
        app.track, MessageParameters(), app.track->properties(),
        [&](std::variant<MessageParameters, MoqtRequestErrorInfo> answer) {
          answered = true;
          const bool ok = answer.index() == 0;
          Print("pub: answered, ok ", ok,
                ok ? ""
                   : absl::StrCat(" ", std::get<1>(answer).reason_phrase));
        });
    Print("pub: PUBLISH sent ", sent);
    while (in_time() && !(answered && !app.track->has_listeners())) app.Step();
  } else {
    Print("sub: SUBSCRIBE sent ",
          app.session->Subscribe(TrackName(), &app.printer,
                                 SubscribeParameters()));
    while (in_time() && !app.printer.done) app.Step();
  }
  // Let the last packets out, also those that say why the session is closed.
  const quic::QuicTime end = quic::QuicDefaultClock::Get()->Now() +
                             quic::QuicTimeDelta::FromMilliseconds(400);
  while (quic::QuicDefaultClock::Get()->Now() < end) app.Step();
  const bool lost = app.closed;
  if (!lost) app.session->Close();
  Print("client: ", lost ? "THE PEER CLOSED" : "finished", ", received ",
        app.printer.received);
  return lost ? 3 : 0;
}

}  // namespace

int main(int argc, char* argv[]) {
  quiche::QuicheParseCommandLineFlags("raw_moqt [options]", argc, argv);
  App app;
  app.tracks.Add(app.track);
  if (GetQuicheCommandLineFlag(FLAGS_complete)) app.track->Complete();
  if (GetQuicheCommandLineFlag(FLAGS_role) != "server") return RunClient(app);
  return GetQuicheCommandLineFlag(FLAGS_web_transport)
             ? RunWebTransportServer(app)
             : RunServer(app);
}
