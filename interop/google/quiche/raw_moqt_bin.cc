// MoQT over plain QUIC, for interop tests. Not a part of QUICHE.
//
// raw_moqt --role=server|client --action=serve|subscribe|publish ...
//
// A server always serves the track, accepts a PUBLISH and prints its objects.
// A client either subscribes and prints, or publishes.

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
#include "quiche/quic/moqt/moqt_known_track_publisher.h"
#include "quiche/quic/moqt/moqt_messages.h"
#include "quiche/quic/moqt/moqt_object.h"
#include "quiche/quic/moqt/moqt_publisher.h"
#include "quiche/quic/moqt/moqt_quic_config.h"
#include "quiche/quic/moqt/moqt_session.h"
#include "quiche/quic/moqt/moqt_session_callbacks.h"
#include "quiche/quic/moqt/moqt_session_interface.h"
#include "quiche/quic/moqt/moqt_types.h"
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
                                "Of a client: subscribe|publish");
DEFINE_QUICHE_COMMAND_LINE_FLAG(int32_t, port, 9700, "UDP port on 127.0.0.1");
DEFINE_QUICHE_COMMAND_LINE_FLAG(std::string, versions, "moqt-22,moqt-18",
                                "ALPNs, the best one first");
DEFINE_QUICHE_COMMAND_LINE_FLAG(std::string, mode, "spg", "spg|spo|datagram");
DEFINE_QUICHE_COMMAND_LINE_FLAG(std::string, path, "/live", "Path in SETUP");
DEFINE_QUICHE_COMMAND_LINE_FLAG(std::string, ns, "moq-date", "Namespace");
DEFINE_QUICHE_COMMAND_LINE_FLAG(std::string, name, "date", "Track");
DEFINE_QUICHE_COMMAND_LINE_FLAG(bool, filter, true,
                                "Subscriber: send the filter Next Object");
DEFINE_QUICHE_COMMAND_LINE_FLAG(int32_t, groups, 3, "Groups to publish");
DEFINE_QUICHE_COMMAND_LINE_FLAG(int32_t, big, 0, "Bytes of every object 2");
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

FullTrackName TrackName() {
  return FullTrackName({GetQuicheCommandLineFlag(FLAGS_ns)},
                       GetQuicheCommandLineFlag(FLAGS_name));
}

// Five objects a group and then the end of the group, "g<group>-o<object>".
class TestTrack : public MoqtTrackPublisher {
 public:
  explicit TestTrack(std::string mode)
      : name_(TrackName()), mode_(std::move(mode)) {}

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
          !p.location_filter.has_value() ? "none"
          : p.location_filter->is_next_object() ? "next object"
          : p.location_filter->relative_start_offset().has_value()
              ? absl::StrCat("relative start ",
                             *p.location_filter->relative_start_offset())
              : absl::StrCat("from ", p.location_filter->start()));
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
      Location, Location, MoqtGroupOrder,
      FetchResponseCallback callback) override {
    std::move(callback)(MoqtRequestErrorInfo{RequestErrorCode::kNotSupported,
                                             std::nullopt, "no FETCH here"});
    return nullptr;
  }

  bool has_listeners() const { return !listeners_.empty(); }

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
              : "none");
  }
  void OnCanAckObjects(MoqtObjectAckFunction) override {}
  void OnObjectFragment(const FullTrackName&,
                        const PublishedObjectMetadata& metadata,
                        absl::string_view object, uint64_t offset) override {
    if (offset + object.size() < metadata.payload_length) return;
    ++received;
    Print("sub: object ", metadata.location, " subgroup ",
          metadata.subgroup.has_value() ? absl::StrCat(*metadata.subgroup)
                                        : "datagram",
          " status ", static_cast<uint64_t>(metadata.status), " length ",
          metadata.payload_length, " [",
          offset == 0 ? object.substr(0, 40) : "in pieces", "]");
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
  std::unique_ptr<quic::QuicEventLoop> event_loop =
      quic::GetDefaultEventLoop()->Create(quic::QuicDefaultClock::Get());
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
        now - last_tick >= quic::QuicTimeDelta::FromMilliseconds(60)) {
      last_tick = now;
      track->Tick();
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
                           app->event_loop.get(), this),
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
  auto io = quic::QuicServerIoHarness::Create(app.event_loop.get(),
                                              &dispatcher, **fd);
  QUICHE_CHECK_OK(io.status());
  (*io)->InitializeWriter();
  Print("server: listening");
  const quic::QuicTime deadline = Deadline();
  while (!app.closed && quic::QuicDefaultClock::Get()->Now() < deadline) {
    app.Step();
  }
  Print("server: ", app.closed ? "finished" : "TIMEOUT", ", received ",
        app.printer.received);
  dispatcher.Shutdown();
  return app.closed ? 0 : 3;
}

int RunClient(App& app) {
  Client client(&app, Address(),
                quic::QuicServerId("localhost",
                                   GetQuicheCommandLineFlag(FLAGS_port)),
                Versions()[0]);
  if (!client.Initialize() || !client.Connect()) {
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
  const bool publishes =
      GetQuicheCommandLineFlag(FLAGS_action) == "publish";
  bool answered = false;
  if (publishes) {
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
    MessageParameters parameters;
    if (GetQuicheCommandLineFlag(FLAGS_filter)) {
      parameters.location_filter = LocationFilter::NextObjectFilter();
    }
    Print("sub: SUBSCRIBE sent ",
          app.session->Subscribe(TrackName(), &app.printer, parameters));
    while (in_time() && !app.printer.done) app.Step();
  }
  // Let the last packets out.
  const quic::QuicTime end = quic::QuicDefaultClock::Get()->Now() +
                             quic::QuicTimeDelta::FromMilliseconds(400);
  while (!app.closed && quic::QuicDefaultClock::Get()->Now() < end) app.Step();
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
  return GetQuicheCommandLineFlag(FLAGS_role) == "server" ? RunServer(app)
                                                          : RunClient(app);
}
